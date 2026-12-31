# Server Mode Guide

NestWeaver's server mode turns a single daemon into a centralized code intelligence server. It indexes repos for your team, serves queries over gRPC and MCP-over-HTTP, and gives every AI agent instant access to an org-wide code graph.

**Key benefits:**
- Eliminate cold starts — agents connect to a pre-built graph instead of indexing from scratch
- Cross-repo blast radius and impact analysis across the entire org
- One-command onboarding for new developers
- Webhook-driven re-indexing keeps the graph fresh within seconds of a push

---

## Starting the Server

### CLI flags

```bash
nestweaver daemon --db ./brain.lbug run \
  --config ./nestweaver-instance.toml \
  --server \
  --bind 0.0.0.0:9378 \
  --auth-token "$NESTWEAVER_AUTH_TOKEN" \
  --admin-token "$NESTWEAVER_ADMIN_TOKEN"
```

| Flag | Description |
|------|-------------|
| `--server` | Enable server mode (TCP listener, webhook endpoint, MCP-over-HTTP) |
| `--bind <addr>` | gRPC bind address (default: `127.0.0.1:9378`) |
| `--auth-token <token>` | Bearer token for query authentication |
| `--admin-token <token>` | Bearer token for admin API endpoints |
| `--tls-cert <path>` | PEM-encoded TLS certificate |
| `--tls-key <path>` | PEM-encoded TLS private key |
| `--webhook-secret <secret>` | HMAC secret for webhook signature verification |
| `--webhook-secret-old <secret>` | Previous secret, accepted during rotation |
| `--snapshot <dir>` | Boot as a **read-only snapshot replica**: materialize this snapshot directory into a private working copy and serve it read-only. Requires `--server`; write RPCs, background indexing and `/webhook` are disabled |
| `--acme-domain <domain>` | Auto-provision a publicly-trusted TLS cert at runtime via Let's Encrypt TLS-ALPN-01. Requires `--server` and the `acme` build feature. TLS-ALPN-01 validates on **port 443**, so bind such that `:443` reaches the daemon (e.g. `--bind 0.0.0.0:443`) |
| `--acme-email <email>` | ACME account contact — recommended, for expiry notices |
| `--acme-production` | Use the Let's Encrypt **production** directory. The default is **staging** (untrusted certs, high rate limits), so issuance can be debugged without a rate-limit ban. Pass this only once the staging flow works end to end |
| `--port-file <path>` | Write the actual bound port to this file — the way to read an ephemeral `--bind …:0` port programmatically |

A replica refuses every UI write (saved perspectives, canvases and presentations) with HTTP 403 and a JSON body whose `error` is `read_only_replica` (a `message` field explains it), refuses `ServeUi` with `watch`, does not list the mutating tools in MCP `tools/list` over HTTP or through a stdio `nestweaver mcp` session attached to it (the replica also refuses mutation calls; its health reply carries `read_only`), and answers read tools without writing the clusters, summary and PageRank cache files or the `investigate` bundles file (its bundles are kept in memory and are lost when the replica restarts). The web UI reads `read_only` from `/api/v1/capabilities` and disables saving and deleting perspectives.

For a snapshot replica, keep using the original `--db` path for `daemon status`,
`daemon stop` and `ui`. The daemon manages its private materialized copy; its
endpoint identity remains bound to the selected path.
Reads such as `brain status`, `brain search` and stdio
`nestweaver mcp --db <anchor>` use that anchor while the verified replica is
running, whether or not a file exists at it. With no live local endpoint, an
absent anchor uses configured upstreams (CLI reads) or reports a missing
database; it never starts a daemon that creates an empty store.

Never point a client at the replica's working copy
(`replica-work-<id>/graph.lbug` beside the anchor). The replica holds that
copy's write lease for its whole life, so `mcp`, autostart and
`daemon start` refuse it while the replica runs and name the anchor to use
instead, and a direct writable open fails. The working copy is rebuilt from
the snapshot each time the replica starts.

Snapshot replicas require a resolver generation record. Rebuild an older
snapshot on its origin with `nestweaver snapshot build` before serving it.
Re-index stale repositories on the origin before building a replacement
snapshot for edge-dependent tools.

A replica refuses a snapshot whose resolver generation is newer than its
own binary understands, and names both generations in the error. When you
upgrade, upgrade every replica before its origin, or together with it: once an
upgraded origin force-indexes a repository, the snapshots it builds can carry
a newer generation, and an older replica stops at its next restart.

Snapshots can include verified Markdown derivation proof and its captured
graph generation when all vaults have complete current filesystem coverage.
Such replicas can serve `brain orphans`, `brain topic-clusters`,
`brain tag-graph` and `brain doc-stats` without mounting the producer's paths,
provided the configured note-size and ignore policy matches. Managed bare
providers are not certified by this portable proof. Older or uncertified
snapshots remain searchable; derived reads report that an upstream refresh is
required. A declared but invalid proof or generation rejects verification.
Readers must support the `markdown-derivation-proof-v1` capability to import
snapshots carrying it; older readers reject these snapshots.

A `--bind` that is not a literal socket address (`localhost:9378`, `0:9378`,
`myhost:9378`) is resolved once at startup, and both the gRPC and MCP HTTP
listeners bind exactly that validated address set (MCP on port + 1). If every resolved address is loopback it
is treated as loopback; if any is not, or the name cannot be resolved, it is
treated as non-loopback and requires both `--auth-token` and TLS.

`--acme-*` is a third TLS option alongside self-signed (`server init-tls`) and
bring-your-own (`--tls-cert`/`--tls-key`); see [TLS Setup](#tls-setup).

### Runtime directory and systemd

The daemon's socket, pidfile, and lock live in
`$XDG_RUNTIME_DIR/nestweaver/<instance>/`. When `XDG_RUNTIME_DIR` is unset
(a systemd **system** unit, cron, a sanitized launcher) on Linux, the daemon
uses `/run/user/<uid>/nestweaver/<instance>/` if that directory exists and is
owned by the same user (it is where an interactive session of that user
resolves `XDG_RUNTIME_DIR`), and otherwise
`~/.local/state/nestweaver/<instance>/`.

The daemon, CLI, and MCP stdio server share this resolution. On Linux, clients
probe the resolved runtime directory, the state directory, and the owned
`/run/user/<uid>/nestweaver/<instance>/` directory, without duplicates. A caller's
different `XDG_RUNTIME_DIR` therefore does not hide a system unit's socket. The
daemon binds only its primary directory; `daemon status` reports the actual
selected socket.

This system-unit example deliberately leaves `XDG_RUNTIME_DIR` unset. A
dedicated service account that never logs in has no `/run/user/<uid>`, so the
daemon uses the state fallback and needs no login session or lingering. If the
account can log in interactively, `/run/user/<uid>` exists while a session is
open, the daemon binds there, and logind removes that directory when the last
session ends unless lingering is enabled: run `loginctl enable-linger <user>`
for such an account, or the socket, pidfile and lock vanish under a running
daemon and clients fall through to the state directory and autostart a second
writer. Create the `nestweaver` user/group and configure Git credentials for
that account. Provide
the instance config and readable TLS files; put `NESTWEAVER_AUTH_TOKEN` and any
admin token in a root-owned, mode-0600 `/etc/nestweaver/server.env`:

```ini
# /etc/systemd/system/nestweaver-server.service
[Unit]
Description=NestWeaver server
Wants=network-online.target
After=network-online.target

[Service]
Type=simple
User=nestweaver
Group=nestweaver
Environment=HOME=/var/lib/nestweaver
EnvironmentFile=/etc/nestweaver/server.env
UnsetEnvironment=XDG_RUNTIME_DIR XDG_STATE_HOME
StateDirectory=nestweaver
StateDirectoryMode=0700
WorkingDirectory=/var/lib/nestweaver
UMask=0077
ExecStart=/usr/local/bin/nestweaver daemon --db /var/lib/nestweaver/brain.lbug run --config /etc/nestweaver/instance.toml --server --bind 0.0.0.0:9378 --tls-cert /etc/nestweaver/tls/server.pem --tls-key /etc/nestweaver/tls/server.key
KillSignal=SIGTERM
KillMode=mixed
TimeoutStopSec=infinity
SendSIGKILL=no
Restart=no

[Install]
WantedBy=multi-user.target
```

systemd creates the state directory with the configured ownership before
`ExecStart`. NestWeaver accepts `/run/user/<uid>` only when it is a real
directory owned by the service UID; let logind manage that directory. If an
operator instead pins that user runtime path explicitly, enable lingering for
the account and add `Requires=user@<uid>.service` and
`After=user@<uid>.service`, using its actual numeric UID. The default-fallback
example above needs neither dependency.

Run local clients as the same account with the same HOME/state configuration.
If the daemon started in the state directory before a user runtime directory
existed, later clients still find it through the state candidate. A deliberately
custom daemon runtime path outside these candidates must also be configured in
its clients.

There is no `ExecStop` wrapper: `systemctl stop nestweaver-server` sends SIGTERM
to the foreground daemon and waits for its drain. Merely queued/deferred jobs
persist for the next start and do not delay an otherwise idle stop. Genuine
in-flight writes or index jobs are allowed to finish without an automatic kill
deadline, even if the unit stays deactivating indefinitely. See
[Daemon shutdown](guide/daemon-shutdown.md) before changing this stop policy; a
finite 690 s or 720 s timeout is not a safe completion guarantee.

### Environment variables

All flags can be set via environment variables:

| Variable | Equivalent flag |
|----------|----------------|
| `NESTWEAVER_AUTH_TOKEN` | `--auth-token` |
| `NESTWEAVER_ADMIN_TOKEN` | `--admin-token` |
| `NESTWEAVER_WEBHOOK_SECRET` | `--webhook-secret` |
| `NESTWEAVER_WEBHOOK_SECRET_OLD` | `--webhook-secret-old` |
| `NESTWEAVER_BIND` | `--bind` |

### Instance config (instance.toml)

Server settings can also be declared in the instance config. Note that `bind`, `auth_token`,
`admin_token`, and `webhook_secret` are **not** config-file keys — they come from CLI flags
(`--bind`, `--auth-token`, `--admin-token`, `--webhook-secret`) or their corresponding
environment variables (see table above).

```toml
[server.indexing]
workers = 8
min_poll = "45s"
max_poll = "8h"
```

Durations accept only the units `ms`, `s`, `m` and `h` (for example `45s`, `5m`,
`8h`) — no `d`/`w`, fractions or bare numbers. An unparseable duration logs a
warning and the default is used. `workers` must be between 1 and 1024, and
`min_poll`/`max_poll` must each be greater than zero with `min_poll <= max_poll`;
otherwise config load (startup and reload) fails with an error.

### Embedding backend and readiness

The daemon uses `[embedding]` from the instance config. Local device selection
has three exact policies:

| `accelerator` | Behavior |
|---------------|----------|
| `auto` | Metal in a Metal-enabled build; CPU only when Metal is not compiled. A Metal failure is reported; `auto` does not retry on CPU. |
| `metal` | Requires compiled Metal support plus successful device creation and full model inference. It never selects CPU. |
| `cpu` | Selects CPU directly and never probes Metal. |

An `external_endpoint` is authoritative and never switches to a local model
after a failure. Daemon startup is still cache-only: boot does not contact
Hugging Face or download missing local model files, so a cold cache produces a
boot load that *fails* rather than a boot that blocks on a download.

Recovering from that no longer needs a stop/start. Run `nestweaver embed --db
<path>` against the **running** daemon: it seeds the configured cache in place
and reloads the backend without restarting the process. While the seed runs,
`state` reports `seeding` and `nestweaver brain status` renders a `Download:`
progress line. The daemon may also repair the cache on its own — see
[Bounded background auto-repair](#bounded-background-auto-repair).

The older
`nestweaver embed --db <path> --local --model-id <id> --cache-dir <path>` form
still pre-populates a cache while the daemon is stopped, and is still what an
explicit model or backend *switch* needs — that is a different operation from
filling a gap in the cache, and it is covered under
[Troubleshooting](#embedding-or-semantic-retrieval-unavailable).

On macOS, `daemon start` and client autostart register a launchd agent that owns
the foreground daemon process. An explicit `daemon run --server` remains in the
invoking foreground. Neither path forks or self-daemonizes. A bound socket is
not embedding readiness. The daemon publishes `state = "ready"` only after the
selected backend completes a real inference probe with a non-empty, finite
vector of the expected dimension. Non-semantic requests remain available while
embedding is loading or failed.

Inspect both binary capability and per-daemon runtime state:

```sh
nestweaver diagnostics capabilities --json
nestweaver daemon --db <path> status
nestweaver brain status --db <path> --json
```

Runtime status includes `state`, `backend`, `requested_device`,
`selected_device`, `model_id`, `error`, `metal_compiled`, and `fallback_used`,
plus the five `pass_*` fields documented under "Embedding pass progress" below.
For a ready local backend, `selected_device` is `metal` or `cpu` and
`fallback_used` remains `false`. A ready external backend has an empty
`selected_device` because it has no local device.

`state` is one of `disabled`, `loading`, `ready`, `failed`, `seeding`, or
`embedding`. `seeding` **takes precedence over every other state, including
`ready`**, for as long as `seed_active` is true, and a seeding daemon reports
`degraded_components: ["semantic"]`.

### Embedding pass progress

`state` reports `embedding` — not `ready` — while a daemon-route embedding
pass is in flight. It is a strictly narrower `ready`: the model is loaded and
usable. Treat `embedding` as ready for "can this daemon answer semantic
queries"; read the boolean `pass_active` when you want an unambiguous machine
signal rather than a string match.

`embedding` is computed at read time and substitutes for `ready` only. A pass
running while the underlying state is `loading` or `failed` still reports that
underlying state, so `pass_active` — not the state string — is the reliable
"is a pass running" signal.

While a pass runs, `embedding_status` also carries `pass_active`,
`pass_processed`, `pass_total`, `pass_started_at` (unix seconds), and
`pass_scope`. `pass_total` is the eligible-node count from the same preflight
`PlanEmbed` reports; it is `0` until that preflight finishes, which is
reported as "total not yet counted" rather than as a fabricated percentage.
Throughput and ETA are derived client-side from `pass_started_at`. All of
these are proto3 scalars, so a daemon older than 4.2 decodes as "no pass
running" instead of failing.

`nestweaver brain status` renders the same numbers as a `Progress:` line, and
`nestweaver embed` polls this status to print a live counter on the daemon
route.

### Model seed progress

A seed is a model download into the configured cache — started either by an
operator's `nestweaver embed` or by the daemon's own background repair (see
[Bounded background auto-repair](#bounded-background-auto-repair)). While one
is in flight, `state` reports `seeding` and `embedding_status` carries seven
more keys, on both the `--json` route and the typed proto:

| Key | Type | Meaning |
|---|---|---|
| `seed_active` | bool | A seed is in flight. This is the unambiguous machine signal, exactly as `pass_active` is for an embedding pass; do not match on the state string. |
| `seed_bytes_done` | int | Bytes fetched so far. |
| `seed_bytes_total` | int | A **growing lower bound**, not a fixed target. `0` means "not yet known". |
| `seed_origin` | string | `"auto_repair"`, `"embed"`, or `""` when nothing is in flight. |
| `seed_attempt` | int | Attempt number of the flight in progress. |
| `seed_max_attempts` | int | Attempt ceiling for that flight. |
| `seed_next_retry_at` | int | Unix seconds at which the next attempt is due. |

**`seed_bytes_total` is a lower bound that grows — this is the trap.** It
totals only the artifacts whose sizes are already known, so it can increase
while the download proceeds, and a percentage derived from it can go *down*
while the seed is making real progress. Render it as "N of at least M", and
treat `0` as "total not yet known" rather than as an empty or finished
download. It is the same convention `pass_total` uses, for the same reason.

**`seed_origin`, `seed_attempt` and `seed_max_attempts` describe whoever
STARTED the flight, not a joiner.** Downloads are single-flight, so an `embed`
call that joins an in-flight auto-repair still reports `seed_origin:
"auto_repair"` along with that repair's attempt counters. A client must not
read `seed_origin` as "what I asked for".

On the wire these are additions only — nothing was removed or renamed.
`EmbeddingStatus` gains fields 20-26 for the seven keys above, and
`EmbedResponse` gains fields 10-13: `model_seeded` (bool), `seeded_cache_dir`
(string), `loaded_device` (`"metal"`, `"cpu"`, or `""`), and `seeded_model_id`
(string). All are proto3 scalars, so an older daemon or client decodes them as
"no seed in flight" and "nothing seeded" rather than failing.

#### `embed` RPC status codes

The missing-model branch used to end in `FAILED_PRECONDITION` unconditionally.
Now that the same call can *recover* the model, it distinguishes recovery from
the ways recovery fails:

| Code | When |
|---|---|
| `OK` | The model was seeded — or an in-flight seed was joined — and the backend loaded. |
| `FAILED_PRECONDITION` | An external backend is configured; the cache directory could not be resolved; the download failed; or the download succeeded and the model still failed to load. |
| `UNAVAILABLE` | The daemon shut down during the seed, or the reload channel or the seed watch channel was closed. |
| `INTERNAL` | The seed thread could not be spawned, or the backend reported ready without publishing a model. |

`UNAVAILABLE` and `INTERNAL` are new. A client that treated every missing-model
failure as `FAILED_PRECONDITION` will now see a shutdown or a closed channel as
`UNAVAILABLE` — retryable against the next daemon — instead of as a
configuration error it can never fix by retrying.

### Bounded background auto-repair

A daemon whose boot load fails can repair its own model cache in the
background, within strict bounds. It is not a general download path, and it is
**never a first-time download**.

It starts only when all of the following hold:

- the boot load failed with a **typed missing-artifact cause** — not a generic
  load error, a device failure, or a failed inference probe;
- the backend is **local**. An `external_endpoint` is authoritative and is
  never repaired into a local model;
- `[embedding] auto_repair_cache` is not `false` in the instance config;
- the DB's **verified persisted embedding identity already names a model**.
  That is what makes this a repair of a cache that was populated before, rather
  than a first download of a model nothing has embedded with.

The repair thread is spawned **detached, after the socket is bound**, so it
cannot delay boot. Readiness is unchanged — still a real inference probe — and
non-semantic requests stay available throughout.

Its bounds:

- at most **5 attempts**;
- backoff **30s / 2m / 8m / 30m**, each jittered ±20%;
- it **stops early on permanent errors** — 404, 401, 403, permission denied,
  `ENOSPC` — instead of spending the remaining attempts on a failure that
  cannot resolve itself.

An operator `nestweaver embed` is always the override: it **joins** an
in-flight download rather than starting a second one, and when the repair is
merely waiting out its backoff it overrides that wait immediately. Downloads
are **single-flight keyed on `(model_id, cache_dir)`**, so a background attempt
and an operator attempt against the same model and cache converge on one
download — which is also why `seed_origin` reports the starter, not the joiner.

Two operational notes. hf-hub may leave a resumable `.incomplete` file in the
model cache when the seed thread is abandoned at process exit; that is a resume
point, not corruption, and the next attempt picks it up. And auto-repair
**only exists in builds with the `embed` feature** — elsewhere a failed boot
load stays failed until an operator acts.

### Write-path visibility

During indexing, JSON `brain status` can return the last completed graph
observation instead of waiting behind an atomic write. `status_observation`
reports its age, generation and whether it is stale or busy; the text command
labels those counts. Graph changes or a 30-second age limit trigger a refresh;
configuration annotations can lag until that refresh. Authorization and
operation-time configuration checks remain current. Owner, write queue, dirty
publication, derivation progress and reconciliation debt remain live. The
typed `BrainStatus` RPC returns retryable `Unavailable` when it cannot provide
current counts; use `BrainStatusJson` for disclosed last-observed counts.

`brain status` reports two different queues, and they are not
interchangeable:

- `queue_depth` — pending + running entries in the server-side **index job
  queue**. This is what the admin API and the `nestweaver_index_queue_depth`
  Prometheus gauge have always meant.
- `write_queue_depth` — **write RPCs blocked on the daemon write lock**, not
  counting the one holding it. A long `embed` holds that lock, so a queued
  `index` shows up here and never in `queue_depth`.

`write_holder` names what currently holds the write lock and
`write_holder_seconds` how long it has held it. Every writer in the daemon
process stamps it: RPC names for gRPC writers (`embed`, `index_repo`,
`remove_repo`, ...), `worker_commit` for the worker pool — the web admin
API's repo removal goes through the same `remove_repo` RPC, not a separate
name. An empty `write_holder` while `write_queue_depth` is non-zero means a
daemon older than 4.2, not an unidentifiable writer.

A CLI command blocked on the write lock prints a periodic stderr line naming
the holder and how long it has held it. That line is a **message, not a
timeout**: long-running write RPCs remain uncapped, and nothing in this path
cancels or shortens them.

The exception is small metadata writes (`set_extension`, `unset_extension`,
`interactions forget`). They wait at most
`NESTWEAVER_METADATA_WRITE_WAIT_SECS` (default 15, at most 3600; `0` refuses at
once when busy) for the write lock, then return a `write-busy` error that names
the holder and says nothing was written, so they no longer hang behind a long
index. A request cancelled while it waits is never applied.

---

## Network Architecture

The server listens on two ports: gRPC (:9378) and MCP-over-HTTP (:9379). The web UI (default :3000, :9377 in the macOS .app) is a separate optional process (`nestweaver ui`). Webhook and admin API endpoints are mounted as routes on the MCP HTTP server (:9379), not on separate ports.

```
┌─────────────────────────────────────────────────────────┐
│                   NestWeaver Server                       │
│                                                           │
│  :9378  gRPC    Query API (TCP + TLS)                     │
│  :9379  HTTP    MCP-over-HTTP (AI agents)                 │
│                  ├─ /webhook      (GitHub/GitLab/Gitea push) │
│                  └─ /admin/api/*  (repo & queue mgmt)     │
│                                                           │
│  ┌─────────────────────────────────────────────────┐      │
│  │            Daemon Core                           │      │
│  │  Single-writer + Index job queue                 │      │
│  │  LadybugDB + Tantivy + Embeddings                │      │
│  └─────────────────────────────────────────────────┘      │
└─────────────────────────────────────────────────────────┘
     ▲ gRPC         ▲ gRPC          ▲ MCP-over-HTTP
     │               │               │
  Dev A (local)   Dev B (local)   AI Agent (Claude/Cursor)
```

`daemon run --server` starts the gRPC (:9378) and MCP HTTP (:9379) listeners. The web UI (default :3000, :9377 in the macOS .app) is started separately via `nestweaver ui` and is not part of the server container default.

The MCP HTTP listener inherits the `--bind` IP and is **gRPC port + 1** for fixed binds. So `--bind 0.0.0.0:9378` exposes MCP-over-HTTP (with `/webhook`, `/admin/api/*`, and `/metrics`) on `0.0.0.0:9379` — relevant when publishing ports from Docker. Exception: with an ephemeral `--bind 127.0.0.1:0` the gRPC port is OS-assigned at runtime, so the MCP listener binds its own ephemeral port (`:0`) instead of gRPC + 1; read both actual ports from the daemon's port file or startup log.

The MCP endpoint is **`POST /mcp`** on the HTTP port.

Rate limits are per principal, not per `mcp-session-id`: the bucket is keyed by
the bearer token and its role (admin or query), so minting additional sessions,
or changing source address, does not add request budget. **All clients sharing
one query token share its 120 requests/minute**; a session is additionally
capped on its own. Admin-token requests are not rate limited.

Requests with a missing or wrong token are counted too, on every server
listener: `POST /mcp` and `DELETE /mcp`, `/admin/api/*`, `/metrics` and the
gRPC port. All four draw on one budget of 30 failed attempts per minute per
peer, where an IPv6 peer is its /64 and an IPv4-mapped IPv6 address is its
IPv4 address. Past that budget further failures are answered `429` (gRPC:
`RESOURCE_EXHAUSTED` with a `retry-after` metadata entry) instead of `401`.
The limiter tracks at most 4096 peers; while it is full, a failure from a new
peer is answered `429` as well. A valid token is never refused by these
failures. Every rate-limit `429` from `/mcp`, and every failed-authentication
`429` from `/admin/api` and `/metrics`, carries a `Retry-After` header with the
whole seconds to wait. (The
device-flow endpoints `/auth/device` and `/auth/token` have their own 60
requests/minute limit, and their `429` answers carry no `Retry-After` header.)

Tool calls are bounded to 30 seconds. A read-only tool past the deadline is
cancelled and reports `exceeded 30s timeout`. A **mutating** tool cannot be
aborted mid-write: past the deadline the response says it is still running and
may still commit. Check the result (for example with `brain_status`) before
re-issuing it.

### MCP request IDs and cancellation

All MCP transports accept string IDs, explicit `null`, and integer numeric IDs
in `-9223372036854775808..=18446744073709551615`. Floating-point and exponent
notation, and integers outside that range, are rejected before dispatch with
`-32600` and a null response ID. Use a string for larger identifiers. Accepted
IDs are echoed without numeric conversion. `tools/call` requires an ID;
omitting it never starts a tool or a mutation.

Core method parameters are validated separately from tool arguments.
`initialize` requires `protocolVersion`, an object `capabilities`, and
`clientInfo` with string `name` and `version`. `ping` and `tools/list` accept
omitted or null parameters; when present, parameters must be an object.
`tools/list.cursor` must be a string. Client `_meta` objects are accepted.
On stdio (direct, daemon-proxy and hybrid routes) `tools/list` and `tools/call` are refused with `-32600` ("server not initialized: send initialize first") until an `initialize` request on that connection has returned a result; `ping`, `initialize` and notifications are always served. HTTP sessions are unchanged.
Malformed method parameters return `-32602`, and so does a `tools/call` whose
`name` is missing or is not a registered tool (`Unknown tool: <name>`).
Arguments that fail a tool's schema are not a protocol error: they return a
tool result with `isError: true` and the schema message, as the MCP
specification (2025-11-25) requires for input-validation errors, so a client
model can read the message and correct the call.

A lookup tool whose target does not exist (`note_get`, `backlinks`,
`flow_trace`, `brain_impact`, `cross_repo_contracts`, `project_context`,
`brain_context`/`code_context` seeds, `read_symbols` when no target resolves,
`brain_memory_related`, `investigate_expand`/`investigate_hydrate` bundles,
`brain_diff` repo, `clusters` `cluster_id`, `brain_remove_source`) returns a tool result with `isError: true`. Its text
and `structuredContent` are the same JSON envelope the CLI prints with exit 2:
`{"status": "not_found", "error": "not found", <target key>, "message",
"did_you_mean"?}`. `did_you_mean` appears when close names exist. A search or
query tool that runs and matches nothing is not an error: it returns
`isError: false` with empty results. Behind a daemon with an upstream, a
two-tier `brain_impact` result carries the envelope at its top level when
neither tier found the symbol (or the upstream was unavailable).

`brain_remove_source` refuses an ambiguous target rather than guessing. A
name, path, URL or UID that matches more than one source (for example a vault
and a repo that share a name, including a repo's URL-derived name) is a tool
error listing each candidate's kind and UID, and nothing is removed; pass one
candidate's UID. Repo URLs match exactly, never by suffix. A source whose
stored name contains control characters is listed escaped and can be removed
by path or UID.

#### Input limits

Client-supplied lists and strings are bounded, and each limit is published in
the tool's `inputSchema` (`maxItems`, `maxLength`, `maximum`), so a client can
read it rather than discover it. A list over its limit is rejected, not
truncated; seed lists are deduplicated first.

| Input | Limit |
|---|---|
| `brain_context` / `code_context` `seeds` | 256 |
| `kinds` filters | 32 |
| `repos` / `tags` scope filters | 100 on the context tools (`hub_nodes` / `bridge_nodes` `repos`: 1000) |
| changed-file lists (`changed_files` / `files`) and `read_symbols` targets | 1000 |
| `count_patterns` `patterns` | 64 |
| `brain_add_source` `name` | 255 characters, no control characters |
| `set_extension` | `uid` 1 KiB, not blank, without control characters or invisible, separator or bidi characters (Unicode format characters, Hangul fillers, the Braille blank, Khmer inherent vowels and U+2028/U+2029; ZWJ/ZWNJ are allowed); `key` 256 bytes, not blank, without control characters or those invisible, separator or bidi characters, and not starting with a combining mark (ZWJ/ZWNJ are allowed; `unset_extension` and `query_extensions` can still name an existing odd key); `value` at most 64 KiB of compact JSON and 64 levels deep; at most 256 properties per node, 100,000 annotated nodes and a 32 MiB sidecar (written as compact JSON; an older pretty-printed sidecar still loads). `last_indexed_at` is a reserved key |
| One MCP stdio frame | 64 MiB |

`count_patterns` also has a whole-call `max_millis` budget (default 10,000 ms,
at most 600,000), shared by all patterns, and stops when the request is
cancelled or the client disconnects. A pattern cut by the budget is marked
`truncated: true` and reports lower-bound counts. The CLI twin takes
`count-patterns --max-millis` (same range) and exits **75** (`EX_TEMPFAIL`)
when any count is incomplete. Error messages and gRPC status details
that echo an input are bounded, so a long argument cannot overflow HTTP/2
trailers.

Send `notifications/cancelled` with `params.requestId` to cancel an in-flight
request. Stdio continues reading cancellation and ping frames while tool work
runs. Cancelled queued tools never start; active reads stop cooperatively and
their responses are suppressed. A dispatch that does not check cancellation
may take longer to finish. An admitted mutation retains its worker and write
ownership until completion: cancellation does **not** roll back a commit or
abort a blocking worker. Check the resulting state before retrying a write.

HTTP cancellation requires the established `mcp-session-id` returned by
`initialize`, using the same authenticated role as the target request. Equal
IDs in other sessions or roles are unaffected. Stateless cancellation is a
no-op. Cancelled HTTP requests return an empty `202`; a mutation may finish
before that response is returned. Cancellation notifications themselves never
produce a JSON-RPC response. Stdio bounds pending tool dispatches to 128 while
continuing to accept ping and cancellation controls.

NestWeaver's registry holds **43** tools. The number is derivable, not typed:
`all_tool_schemas_undecorated()` in `crates/nestweaver-mcp/src/tools.rs` is the
registry, and `tools::tool_doc_tests::all_tools_have_doc_categories` asserts the
documented table covers exactly `tool_list(false)["tools"].len()`. Read it back
with a `tools/list` call rather than trusting this paragraph.

| Transport | Tools advertised |
|---|---|
| Daemon-backed stdio, daemon proxy, hybrid, MCP-over-HTTP | 43 |
| Direct read-only mode | 36 — the registry minus the seven `MUTATING_TOOLS` |
| `--lite` | 6 — `brain_context`, `brain_search`, `brain_impact`, `brain_status`, `brain_guide`, `detect_changes` |

**Validation** *is* identical on every transport: all of them enforce the
`--tools`/`--lite` allowlists, and tool schemas reject unknown argument names and
out-of-range numeric values (e.g. `token_budget` outside 1–16000, `depth` outside
1–15) instead of silently ignoring them. **Tool exposure is not** — direct
read-only mode drops the seven mutating tools from both `tools/list` and
dispatch.

Every tool schema carries MCP `annotations` — `readOnlyHint`,
`destructiveHint`, `idempotentHint`, `openWorldHint` — derived from the same
`MUTATING_TOOLS` table rather than hand-written, so a client can distinguish
`prune_stale` from `brain_status` on the wire without a local table.

| Port | Protocol | Auth | Purpose |
|------|----------|------|---------|
| 9378 | gRPC | Bearer token (TLS recommended) | Primary query API for CLI clients and local daemons |
| 9379 | HTTP | Bearer token / HMAC | MCP-over-HTTP for AI agents, plus `/webhook` (HMAC), `/admin/api/*` (admin token), and `/metrics` (Prometheus) |

---

## Authentication

### Query authentication (bearer token)

All gRPC and MCP-over-HTTP requests require a bearer token when `auth_token` is set:

```bash
# gRPC (automatic when using `nestweaver connect`)
nestweaver connect grpcs://nestweaver.internal:9378 --token "$NESTWEAVER_AUTH_TOKEN"

# MCP-over-HTTP (set in AI tool config)
# Authorization: Bearer <token>
```

The token is a shared secret — all team members use the same token. This is intentional: NestWeaver assumes everyone in the org has code read access. Fine-grained ACLs are an enterprise feature.

`--auth-token` and `--admin-token` (and their `NESTWEAVER_AUTH_TOKEN` / `NESTWEAVER_ADMIN_TOKEN` equivalents) must be **at least 32 bytes**. The daemon refuses to start if a supplied token is shorter — short tokens are trivially brute-forceable. Generate one with `openssl rand -hex 32` (or `head -c 32 /dev/urandom | base64`).

### Admin authentication

Admin API endpoints require a separate `admin_token`. This token grants access to:

- Repo management (add, remove, force reindex)
- Job queue management (drain, resume, clear dead-letter)
- Backup operations
- Server configuration
- **Seven MCP tools.** A query token may only invoke read-only tools. The seven
  entries of `MUTATING_TOOLS` (`crates/nestweaver-mcp/src/http.rs` — the single
  canonical list, which both the HTTP gate and the daemon's gRPC gate consult)
  require the admin token: `brain_add_source`, `brain_remove_source`,
  `brain_memory_consolidate`, `set_extension`, `unset_extension`,
  `prune_stale`, `compact_embeddings`. If an agent gets a 403 from
  `prune_stale` over MCP-over-HTTP while every other tool works, this is why.

```bash
curl -H "Authorization: Bearer $NESTWEAVER_ADMIN_TOKEN" \
  http://nestweaver.internal:9379/admin/api/repos
```

---

## TLS Setup

### Quick setup with init-tls

```bash
# Generate a self-signed certificate (development/internal use)
nestweaver server init-tls --output-dir ./tls

# Custom validity (1-36500 days; default 365)
nestweaver server init-tls --output-dir ./tls --validity-days 90

# Start with TLS
nestweaver daemon --db ./brain.lbug run \
  --server \
  --bind 0.0.0.0:9378 \
  --tls-cert ./tls/server.pem \
  --tls-key ./tls/server-key.pem \
  --auth-token "$NESTWEAVER_AUTH_TOKEN"
```

The optional `--client` flag generates a client certificate and private key. NestWeaver listeners do not enforce mutual TLS or authenticate client certificates. Configure bearer tokens for client authentication.

#### Re-running is key rotation, not initialization

`init-tls` **refuses** to touch a directory that already holds any of `ca.pem`,
`ca-key.pem`, `server.pem`, `server-key.pem`, `client.pem` or `client-key.pem`.
It exits **64** (`EX_USAGE`) and prints the exact invocation that would perform
the replacement. Nothing on disk changes.

Through 8.x it printed a warning and overwrote anyway: the CA private key was
gone, `client.pem` was left behind signed by the CA that no longer existed, and
the command exited 0 over a directory whose client certificate failed with
`unable to get local issuer certificate`.

```bash
# Rotate the CA and everything under it, in one staged install.
nestweaver server init-tls --output-dir ./tls --san localhost --client --force
```

`--force`:

- replaces the **whole** bundle. Any managed file the new bundle does not
  provide is retired with the CA that signed it — dropping `--client` removes
  `client.pem` and `client-key.pem` rather than leaving them unverifiable. The
  refusal says so before you run it;
- stages the complete new bundle (final modes, fsynced) before touching
  anything, then installs by `rename` only. Files are retired leaf-first and
  installed root-first, so at no instant does the directory hold a leaf
  certificate signed by a CA other than the `ca.pem` beside it;
- keeps the replaced bundle in `<output-dir>/.nestweaver-tls.backup/` (mode
  0700), so a rotation you did not mean to perform is recoverable. Exactly one
  generation is kept;
- takes an exclusive lock on `<output-dir>/.nestweaver-tls.lock`. A second
  concurrent `init-tls` stands down with an error rather than interleaving its
  writes into a split bundle;
- replaces a symlinked member with a regular file instead of writing through
  it.

An install interrupted part way through (a kill, a crash, a full disk) leaves a
`.nestweaver-tls.journal`; the next `init-tls` rolls the directory back to the
bundle that preceded it and says so on stderr.

### Manual certificate setup

Provide any PEM-encoded certificate and key:

```bash
nestweaver daemon --db ./brain.lbug run \
  --server \
  --bind 0.0.0.0:9378 \
  --tls-cert /etc/nestweaver/tls/server.pem \
  --tls-key /etc/nestweaver/tls/server-key.pem
```

When TLS is enabled:
- The gRPC listener (`:9378`) requires TLS — plain TCP connections are refused
- Clients connect with `grpcs://` (not `grpc://`)
- The UDS (Unix domain socket) listener remains unencrypted (it's process-isolated)

---

## Repo Configuration

Repos are declared in the instance config. The server clones them as blobless bare repos (~90% smaller than full clones) and indexes them automatically. Each `[[repos]]` entry requires `url`; `name` is an optional display alias, and `type` is optional (`code` is the default, `vault` indexes Markdown). `exclude` and `unskip` apply to server-side indexing as they do locally (see [Excludes](guide/instance-config.md)); a change takes effect at the next indexed commit or a forced re-index.

```toml
[[repos]]
url = "https://github.com/acme/api-service"
name = "api"             # optional display alias

[[repos]]
url = "https://github.com/acme/web-client"
branch = "main"          # optional: track a specific branch (default: default branch)
poll = "2m"              # optional: override adaptive polling interval

[[repos]]
url = "https://github.com/acme/shared-vault"
type = "vault"           # index as markdown vault, not code
```


### How config changes are applied

- **Persistence.** Admin add/remove rewrite the instance config atomically (temp file, fsync, rename) under an in-process lock and a cross-process sidecar lock, so concurrent admin calls all persist and readers never see a partial file. A symlinked config is followed and stays a symlink. Because the write is a rename, the config's directory must be writable, and a single-file bind mount of the config cannot be updated (mount the directory instead). Only the file mode is preserved (not owner, ACLs or xattrs). Cooperating CLI and daemon writers also use a stable `<config>.lock` beside the canonical target; a competing process is refused with “config is being edited by another process” and can retry, rather than overwriting an acknowledged edit. External editors that ignore this lock are not serialized.
- **Reload and restart.** Newly declared repos are queued; a changed `branch` re-queues the repo; jobs (including dead letters) for repos no longer declared are cancelled, at reload and at startup. A dead-lettered repo stays quarantined across reload and restart until retried via `/admin/api/dead-letter/{id}/retry`; a corrected `branch` is recorded for that retry. A changed `type`, `exclude` or `unskip` policy takes effect on reload and queues a full repair even when the indexed Git SHA is unchanged; the reload reply says `N repos re-queued (branch or settings changed)`, or `N repos could NOT be queued` when the job queue was unavailable, and a settings change whose queueing failed is retried by the next reload even if the config file has not changed since (startup also compares the recorded eligibility policy and queues a repair if it differs). Code/vault strategy transitions replace the old graph and publish the new repo SHA/policy in one transaction; failed replacement preserves the prior graph. Authorization rule changes require a restart; reload refuses the entire configuration when the rules differ from those in force. Other boot settings, such as worker count, credentials and workspace root, still need a restart.

### Vault repos

A repo declared with `type = "vault"` is indexed as a **markdown vault** rather than source code: the server parses every `.md` file into `Note` / `Section` / `Heading` nodes (plus a `Vault` node and `Tag` links) instead of code symbols. This is the same model `nestweaver` uses for an Obsidian-style knowledge vault, applied to a cloned repo. Use it for design-doc repos, runbooks, ADR archives, or any markdown knowledge base you want queryable alongside code.

Once indexed, vault notes are queryable from any connected client just like local notes (except under `[authz]`, where only the admin token reads vault notes):

- `brain_search` / `note_get` find and read notes by title or keyword
- `brain_context` seeds from a note title to pull related notes and code
- `backlinks` finds what links to a note

In server mode these tools route to the server (merge or fallback), so a developer with no local copy of the vault still gets its notes in results, tagged `"server"` in `_meta.sources`.

For `note_get`, `word_count` counts whitespace-delimited words in the full note
body after YAML frontmatter. Section selection and pagination change how much
body text the call returns. The count continues to describe the full body.

`brain_search` and `nestweaver brain search` accept queries up to 4,096 Unicode
scalar values and 16,384 UTF-8 bytes. The limits apply to the raw query before
alias expansion.

`note_get` now has a CLI twin — `nestweaver note get <title|uid>` — so a note can be read from a shell without going through an MCP client. (`brain_diff` likewise has `nestweaver brain diff <repo>`.)

### Git credentials

Configure how the server authenticates to Git remotes:

```toml
[git]
credential_method = "gh"    # use `gh auth git-credential` (GitHub CLI)
# credential_method = "env" # use GIT_ASKPASS, or GH_TOKEN for github.com / $GH_HOST only
# credential_method = "ssh" # use SSH keys (ssh:// repo URLs)
```

Guarded SSH remotes use direct `/usr/bin/ssh` with a validated, pinned public
address and the original host and port for host-key verification. Effective
`ProxyJump`, `ProxyCommand`, custom Git SSH wrappers, hostname rewrites,
`Match exec`, `KnownHostsCommand`, connection multiplexing, forwarding, local
commands, different host-key aliases, and disabled host-key checking are
rejected. Configure a direct SSH connection and unambiguous known-hosts and
identity paths for the server process. Existing `ask`, `yes`, and `accept-new`
host-key policies are preserved. If Git rewrites a managed clone's SSH origin,
correct that origin to match the declared repository URL before retrying.


The method applies to the bare clone, fetch and the poll `ls-remote`, and is read at
startup (restart to change it). `credential-helper` means ambient git config, which
server mode withholds on purpose, so it authenticates nothing there.

### Clone root

Bare clones live under `[workspace] path` when set (`~` expands; a relative path is
relative to the database directory), else `workspace/` beside the database. The
daemon logs the effective root at startup (`bare clone root`). A backup restore puts
clones under `workspace/` beside the database; with a custom `path`, the worker
re-clones into the configured root after a restore.

---

## Webhook Setup

Webhooks provide near-instant re-indexing when code is pushed. The server also runs adaptive polling as a fallback (GitHub webhooks have zero retries).

### GitHub

1. In your repo or org settings, go to **Webhooks > Add webhook**
2. Set the payload URL to `http://nestweaver.internal:9379/webhook`
3. Set content type to `application/json`
4. Set the secret to your `NESTWEAVER_WEBHOOK_SECRET`
5. Select "Just the push event"

### GitLab

1. Go to **Settings > Webhooks**
2. Set URL to `http://nestweaver.internal:9379/webhook`
3. Set the secret token
4. Check "Push events"

### Gitea

1. In your repository settings, go to **Webhooks > Add Webhook > Gitea**
2. Set the target URL to `http://nestweaver.internal:9379/webhook`
3. Set the secret to your `NESTWEAVER_WEBHOOK_SECRET`
4. Trigger on **Push events**

Gitea signs the payload with its own `X-Gitea-Signature` header, carrying a raw hex HMAC-SHA256 of the body — without the `sha256=` prefix that GitHub's `X-Hub-Signature-256` uses. The server accepts a request that bears *either* a valid GitHub *or* a valid Gitea signature (it tries both), using the same `--webhook-secret` / `--webhook-secret-old` rotation pair. The repo URL is read from `repository.clone_url`, just like GitHub.

A webhook is matched to a configured repo by its normalized `host/path` across ssh, scp-like and https spellings (scheme, userinfo, `.git`, trailing slash and case are ignored): the `https://` clone URL a forge sends reaches a repo configured as `ssh://git@host/org/repo` or `git@host:org/repo`. A non-default port is part of the identity, so `ssh://git@host:2222/org/repo` does not match an `https://host/org/repo` payload. Only configured repos match (payloads with backslashes, percent-escapes, dot-segments or an ambiguous host are ignored), and the job is queued with the configured URL and branch, never the payload's.

### Which events reindex

After the signature (or token) check and the repo match, the server answers `200 ignored` and queues nothing for:

- **Non-push events**: GitHub `ping`, `issues`, `pull_request`, `create`, `delete`, `release` and the like; GitLab `object_kind` (or `event_name`) other than `push` (for example `tag_push`, `merge_request`); Gitea and Gogs non-push events. The payload kind wins over the header: `X-Gitlab-Event` (`Push Hook` is a push, `Tag Push Hook` is not) is consulted only when the payload carries neither `object_kind` nor `event_name`. Gitea sends `X-Gitea-Event` and `X-GitHub-Event`; the Gitea/Gogs header is checked first. Event names compare case-insensitively.
- **Tag pushes** (`ref` starting `refs/tags/`).
- **Branch deletions** (`deleted: true`, an all-zero `after`, or a null `checkout_sha` when `after` is absent or all zeros; a null `checkout_sha` next to a real `after` is a push).
- **Pushes to another branch**: a `refs/heads/<name>` push is ignored when the repo has a configured branch and `<name>` differs, and so is any other present ref (`refs/notes/*`, `refs/changes/*`, `refs/pull/*`) when a branch is configured. Branch names compare exactly (case-sensitive).

A repo with no configured branch cannot be branch-filtered (the server does not know its default branch), so a push to any branch still reindexes it; set the branch in the repo config to filter. Requests that carry no event header, or no `ref`, are not rejected for lacking them, so older or custom senders keep working; the tag, deletion and branch rules above still apply to them. A GitLab `System Hook` is judged by its payload.

### Webhook configuration

The webhook secret is set via CLI flag or environment variable (not the config file):

```bash
--webhook-secret "$NESTWEAVER_WEBHOOK_SECRET"
# or: export NESTWEAVER_WEBHOOK_SECRET=...
```

### Dual-secret rotation

NestWeaver supports two webhook secrets simultaneously for zero-downtime rotation:

1. Add `--webhook-secret-old "$CURRENT_SECRET"` (or set `NESTWEAVER_WEBHOOK_SECRET_OLD`)
2. Change `--webhook-secret` (or `NESTWEAVER_WEBHOOK_SECRET`) to the new secret
3. Restart the daemon, then update the secret on GitHub/GitLab/Gitea
4. Once all webhooks use the new secret, remove `--webhook-secret-old`

During rotation, the server checks the new secret first, falls back to the old secret, and logs a deprecation warning when the old secret matches.

```bash
# CLI flags
--webhook-secret "$NEW_SECRET" --webhook-secret-old "$OLD_SECRET"
```

---

## Adaptive Polling

The server automatically polls repos for changes using `git ls-remote`. Probes
run concurrently, at most eight at a time. Each read-only probe holds its slot
through DNS resolution and the bounded git command. A stalled resolver can
occupy a slot until the operating system returns, but does not retain Tokio's
blocking pool during foreground shutdown. Cancellation prevents a late DNS
result from starting git, and an active git probe is cancelled and reaped.
Scheduler commands and other available probe slots remain responsive. The
polling interval adapts based on repo activity:

```
base     = time_since_last_commit / 2
interval = clamp(base, floor, max_poll)
actual   = uniform in [interval / 2, interval * 1.5)   # jitter, anti-thundering-herd
```

Active repos are polled frequently; dormant repos back off. Source of truth:
`compute_interval` and `jittered` in `crates/nestweaver-engine/src/scheduler.rs`.

**The floor depends on webhook health**, which the earlier `min_poll` wording did
not say:

| Webhook state | Floor |
|---|---|
| healthy | **300s** (`WEBHOOK_HEALTHY_FLOOR`) — polling is only a safety net when pushes already arrive |
| unhealthy / not configured | `min_poll` (default 45s) |

So configuring `min_poll = "45s"` does **not** give you 45-second polling while
webhooks are working; you will see ~5 minutes as the floor, jittered. If the
floor exceeds `max_poll`, `max_poll` wins.

```toml
[server.indexing]
min_poll = "45s"    # floor only when webhooks are unhealthy
max_poll = "8h"     # maximum polling interval
workers = 8         # concurrent indexing workers
```

Per-repo overrides:

```toml
[[repos]]
url = "https://github.com/acme/monorepo"
poll = "30s"        # fixed interval — bypasses the adaptive formula and both floors
```

`poll` also accepts `"never"` and `"manual"`, which both disable scheduled
polling for that repo entirely (`PollOverride::Never | Manual`). Any other value
(for example `"Manual"` or `"nevr"`) is rejected by `nestweaver config validate`,
which names the repo and the value. The daemon warns about it at start and on
reload and falls back to adaptive polling, so a misspelled value never behaves
like `"manual"`. The two keywords differ only for webhooks:

- `"never"` disables scheduled polling and still accepts webhooks. Use it for a
  repo driven solely by webhooks.
- `"manual"` disables scheduled polling **and** webhooks. Use it only for a repo
  that is reindexed through `POST /admin/api/repos/{id}/reindex`, or that an
  org-wide webhook must never trigger. A signed push for a `manual` repo is
  answered `200` with `ignored: repository is poll = "manual", ...` and logged
  once per repo as a warning.

### Three-layer reindexing

1. **Webhooks** — near-instant (push to indexed in <60s)
2. **Adaptive polling** — catches missed webhooks, backs off for dormant repos
3. **Periodic full re-index** — whichever comes first:
   - `max(150, file_count * 0.5%)` incremental updates. The threshold is
     **proportional**, not a flat 150: a 100k-file monorepo needs 500, not 150
     (`ReindexTracker`, `crates/nestweaver-engine/src/scheduler.rs`).
   - a 7-day time backstop, stored as wall-clock so it survives a daemon restart
   - a 0.25% random spot-check per poll cycle

None of these detect a **resolver-generation** bump. A full re-index triggered by
any of the three does bring a repo up to the current generation, but nothing
schedules one because the generation changed — after upgrading NestWeaver, force
one: `POST /admin/api/repos/{id}/reindex`, or `nestweaver index --repo <path>
--force`.

---

## Client Connection

### Connect to a server

**Recommended — device flow (one command, no token to copy):**

```bash
# device-code onboarding (an administrator approves the code)
nestweaver connect grpcs://nestweaver.internal:9378 --device
```

This runs the OAuth 2.0 Device Authorization Grant (RFC 8628): the client prints a short user code and waits while an administrator approves it using `POST /auth/device/approve` with the admin token and JSON body `{"user_code":"<code>"}`. The MCP/admin listener, including the Docker deployment, does not host a browser approval page. On approval the issued token is written to your client config automatically — no token needs to be shared out-of-band. `--device` is implied when you omit `--token`, so `nestweaver connect <url>` alone triggers the same flow.

**Alternative — explicit token:**

```bash
# One-time setup: register a server with a pre-shared bearer token
nestweaver connect grpcs://nestweaver.internal:9378 --token "$NESTWEAVER_AUTH_TOKEN"
```

**Verify either way:**

```bash
nestweaver brain status
# => server_mode: true, repo_count: 200, indexing_active: false
```

### Configuration hierarchy

The client discovers upstream servers from (highest priority first):

1. `NESTWEAVER_UPSTREAM`, `NESTWEAVER_TOKEN` and `NESTWEAVER_CA_CERT` environment variables (`NESTWEAVER_CA_CERT` is the path to a CA PEM, for CI thin clients that must trust a private CA from `server init-tls` without a config file in the checkout)
2. `.nestweaver/server.toml` in the current repo (checked into source)
3. `~/.config/nestweaver/upstreams.toml` (user config, written by `nestweaver connect`)
4. `instance.toml` `[[upstream]]` section

### Repo-level config (.nestweaver/server.toml)

Check this file into your repo so every developer auto-connects:

```toml
[upstream]
url = "grpcs://nestweaver.internal:9378"
token = "${NESTWEAVER_TOKEN}"
mode = "fallback"
# ca_cert = "/path/to/ca.crt"   # optional, same as the other config files
```

### User-level config (~/.config/nestweaver/upstreams.toml)

`nestweaver connect` writes personal upstreams here:

```toml
[[upstream]]
name = "team-server"
url = "grpcs://nestweaver.internal:9378"
token = "..."
mode = "fallback"
```

### Instance config (upstream section)

```toml
[[upstream]]
name = "team-server"
url = "grpcs://nestweaver.internal:9378"
token = "${NESTWEAVER_TOKEN}"
mode = "fallback"
timeout = "1s"                # optional: upstream request ceiling (default 1s)
fallback_timeout = "200ms"    # optional: fallback-mode deadline cap (default 200ms, never above timeout)
ca_cert = "/path/to/ca.crt"   # optional: for self-signed certificates
```

When connecting to a server using self-signed TLS certificates (e.g., generated
by `nestweaver server init-tls`), set `ca_cert` (or `--ca-cert` on
`nestweaver connect`, or `NESTWEAVER_CA_CERT` for env discovery) to the path of
the CA certificate PEM file. When `ca_cert` is set, **only that CA** is trusted for the upstream
(it pins the server). With no `ca_cert`, a `grpcs://` URL verifies against the
operating system's trust store, so a server behind a publicly trusted
certificate (for example a reverse proxy with a Let's Encrypt certificate)
needs no extra configuration. If the host has no system CA roots and no
`ca_cert` is given, the connection fails with an error that names `--ca-cert`
and `NESTWEAVER_CA_CERT`.

---

## Routing Modes

When a local daemon is connected to an upstream server, each tool first gets a tool-specific routing category. The upstream mode can override merge/local-first/server-preferred categories, but local-only, two-tier, and combined tools keep their tool-specific behavior.

| Mode | Behavior | Best for |
|------|----------|----------|
| `fallback` | Prefer local-first routing where overridable; query the server when local results are missing, stale, or below the tool threshold | Default. Best for developers who work on a subset of repos |
| `merge` | Prefer parallel local + server routing where overridable; merge results with RRF (k=60) | Cross-repo search and analysis |
| `primary` | Prefer server-first routing where overridable; local remains fallback/overlay where supported | CI environments, thin clients |

```toml
[[upstream]]
name = "team-server"
url = "grpcs://nestweaver.internal:9378"
token = "${NESTWEAVER_TOKEN}"
mode = "fallback"    # fallback | merge | primary
```

### Per-tool routing

Different tools have different optimal routing:

| Tool category | Routing | Reason |
|--------------|---------|--------|
| `brain_search`, `brain_context` | merge | Combine local and org-wide results |
| `read_symbols`, `investigate` | local-first | Prefer exact local source spans, then server fallback |
| `blast_radius`, `brain_impact` | two-tier | Show local impact + org-wide impact separately |
| `flow_trace` | continuation | Start local, continue across repos on server |
| `hub_nodes`, `clusters` | server-preferred | Structural analysis needs the full graph |
| `brain_status`, `stale_check`, `brain_doc_stats` | combined | Preserve status/metadata shape while including both sources |
| `detect_changes`, memory/admin tools | local-only | These depend on local working-tree or personal state |

### `brain_search` count semantics

Every `brain_search` JSON response reports the display-independent match count
alongside the returned rows:

- `total_matches` counts distinct logical note/tag and symbol entities, not raw
  heading or section hits. A note and a symbol with the same title remain two
  entities.
- `total_matches_relation: "eq"` means `total_matches` is exact;
  `"gte"` means it is a safe lower bound because bounded counting or an
  incomplete source prevented an exact count.
- `returned_matches` is the number of rows in `results` after the requested
  display limit and any hybrid deduplication.
- `truncated` is true whenever the total is a lower bound or fewer rows were
  returned than the exact total.
- Every row, including `response_format: "concise"`, carries its canonical
  domain-qualified `uid`. Hybrid deduplication keys on that uid rather than on
  presentation fields such as title or location; the only use of a note's title
  is as a merge guard inside a corroborated cross-tier vault pair (see below).
- `semantic_applied` is always `false` and `degraded_components` always empty.
  `brain_search` is keyword/BM25-only and never requests a semantic leg, so
  neither can it be degraded. Both are reported rather than omitted so a
  caller checking them can distinguish "no semantic leg" from "field not
  implemented on this path". The direct gRPC daemon response, both MCP paths,
  and the hybrid merge below all agree on this. In a merge, `semantic_applied`
  is the AND across contributing tiers (only claimed when every tier applied
  it) and `degraded_components` is their deduplicated union (a component
  degraded in either tier is degraded in the merged answer). A tier that omits
  `semantic_applied` counts as `false`, and if NO contributing tier reports
  either field the merge omits both rather than inventing them — so on a merged
  response, absence means "no tier reported", not "`false`".
  `degraded_components` has exactly one value in the current vocabulary,
  `"semantic"`. The structured (`connected`-schema) merge used by
  `brain_context` / `project_context` applies the same rules. Those tools do
  have a semantic leg, so a merge there can mix a semantically ranked tier with
  a lexical one; the AND then reports `false`, which is correct for the merged
  row set but does not say which tier was which.

For a hybrid merge, NestWeaver reports an exact union only when both local and
server responses have valid, internally consistent exact-count metadata and
every returned row has a unique canonical identity within its source. RRF can
then deduplicate the complete logical union by UID. If either source is
incomplete or any row is unkeyed, the merged total is a conservative lower
bound derived from trustworthy source totals and proven distinct UIDs, never
from the raw merged-row length. Source totals are not summed because local and
server data can overlap.

The structured `brain_context` / `code_context` / `project_context` merge
follows the same rule for `total`: it is the exact union only when both tiers
sent every row they counted (not truncated, `total` equal to the rows sent)
and every row carries a unique canonical `uid`; otherwise it is the largest
tier total or the deduplicated merged-row count, whichever is greater (a lower
bound), never the sum. A seed resolved on both tiers counts once in
`seeds_expanded`.

Cross-tier identity for vault notes: a vault UID includes the instance and a
hash of its machine-local root path. Matching titles, relative paths or section
content do not prove that two vaults are the same: unrelated vaults can share a
template. To reconcile a local vault with its upstream copy, explicitly bind
their full vault UIDs in that upstream's configuration:

```toml
[[upstream]]
url = "grpcs://nestweaver.internal:9378"
vault_mappings = { "vlt:laptop:aaaaaaaaaaaa" = "vlt:server:bbbbbbbbbbbb" }
```

Discover the actual IDs before editing a binding:

```sh
nestweaver brain list --upstreams --config instance.toml
nestweaver brain list --upstreams --config instance.toml --json
```

This read-only command lists the verified existing local owner and **every**
configured upstream separately, regardless of routing mode. Each authenticated
peer supplies its own UID, name, root and note count. A forbidden, unavailable,
misconfigured or invalid-response source has no claimed vault count; it is not
an empty vault inventory. Discovery does not start a local daemon or read its
native database directly. Each source request has a five-second ceiling and
upstreams run concurrently. Endpoint URLs, bearer tokens and remote error
messages are omitted from the inventory. Listing still prints all available
sources when another fails and exits 1 for a partial inventory. `brain status`
retains its `upstreams` name/mode metadata; endpoint URLs are omitted there too.
Malformed vault rows make that source an invalid response, with an unknown
count. Older peers may omit note counts and timestamps; those remain unknown.

An upstream that enables `[authz]` reports its vault inventory as forbidden to a
query token, because only the admin token reads vaults there.

A hybrid client whose upstream token is restricted by `[authz]` gets no error
for vault queries, and no vault content from that upstream. Vault results come
from the local side only, so a note that exists only on the server reads as not
found (`note_get`) or is simply absent from merged results (`backlinks`,
`brain_search`). The response says so in `_meta.upstream_attempts[].outcome`,
which is `rejected` for that upstream, and each rejected call logs a warning
that the upstream refused the request for this token. To read server vaults
through a hybrid client, serve them from an instance without `[authz]` rules.

`brain status` includes the same per-source `vault_sources` inventory when
upstreams are configured and names unmapped upstream vaults in text output.
Text summaries include the configured peer name and mode, the vault-inventory
status, and its vault count. An available empty inventory reports `Vaults: 0`;
a forbidden or unavailable inventory reports `Vaults: unavailable`. Availability
records the authenticated vault-listing response. Text status no longer issues
separate version/health and repository-count probes for its peer summary.
`mapping_status` distinguishes explicit accepted bindings, identical full UIDs,
unmapped vaults, rejected mappings and an unavailable local inventory. Copy the
upstream UID from the suggested `vault_mappings` example, then replace
`<LOCAL_VAULT_UID>` with the chosen local UID. The placeholder is intentionally
not a working binding: matching roots, titles or content never select a vault
for you. Ambiguous bindings and destination collisions remain rejected under
the same rules used by merged queries. Counts remain per source; the command
never adds them into an asserted cross-tier union.

Use the actual vault UIDs reported by each graph. Bindings must be one-to-one;
invalid or ambiguous bindings cannot merge rows. The same setting is accepted
in instance.toml, upstreams.toml and .nestweaver/server.toml. Inside an authorized
pair, notes, headings, sections and tags use their canonical vault-relative
identity. The original result UIDs are preserved. Without a binding, distinct
vault scopes stay separate even when their root paths or contents coincide.
Their union cardinality is uncertain: search reports a `gte` lower bound from
the tier totals, which can be smaller than the number of returned copies. This
configuration does not change persisted UIDs or require an identity migration.

Upgrade note (12.2.5): earlier releases treated two vaults as the same when
their root paths matched, instance aside, so a mirrored vault at the same path
on a laptop and a server deduplicated by accident. That shortcut is gone: until
`vault_mappings` binds the pair, a merge returns the local copy and the
upstream copy of each note side by side, and the merged total is reported as a
`gte` lower bound so the duplication is visible rather than hidden. Add the
binding for every vault you mirror before relying on merged note counts.

A row whose `uid` is not a recognised canonical shape (for example `proj:` or
`contract:` rows) is keyed by its raw uid string, never by title, and never
counts as proof of a distinct set. On the structured merge the lower-bound
`total` carries no relation marker; `truncated` is the only signal that it is
not the exact union.

### Staleness detection

The client compares local `indexed_sha` against the server's `RepoStates` in a background task, matching repos by full canonical identity (`host/owner/name`; a same-named repo in another org never matches, and a path-only local checkout pairs with a server repo by unique directory name). A repo is stale only when the local index is **behind**:
- a local checkout that is ahead of (or already contains) the server's indexed commit is not stale. This is checked with a bounded (2 s), non-blocking `git merge-base --is-ancestor`; if it cannot be checked (git missing, commit not in the checkout, timeout), a differing SHA is conservatively treated as stale
- repositories registered by remote URL use the checkout path advertised by the **local** daemon for ancestry checks. Paths from upstream servers are never used as local paths. Older local daemons without this field retain the conservative differing-SHA verdict
- a non-git directory (SHA `local`) or an empty SHA is unknown, not stale

When a repo is stale:
- `brain_status` shows `stale_repos` in the response
- Results include `_meta.sources` indicating which data sources contributed
- Fallback mode routes the query to the server when any repo is genuinely stale; a query that names a repo (`repo`, `repos[0]`, `repo_url`) is matched to the stale list by canonical identity, `owner/name`, or bare name

### Upstream timeout

Each `[[upstream]]` entry takes an optional `timeout` key (default `1s`) that sets the **ceiling** for a single upstream request:

```toml
[[upstream]]
url = "grpcs://nestweaver.internal:9378"
timeout = "1s"    # ceiling; the live deadline is adaptive (see below)
```

The live per-query deadline is **adaptive and mode-aware**, not a fixed value. The client learns a separate rolling latency estimate for each tool on each upstream and clamps its deadline per routing mode. A fast search cannot shorten the first detail, note or impact query; a tool without observations starts at the mode ceiling:

- **`fallback`** keeps the deadline tight — the deadline is capped at **200ms** by default (`DEFAULT_FALLBACK_CAP` in `crates/nestweaver-federation/src/upstream.rs`, pinned by `effective_timeout_fallback_capped_at_200ms`) for the query after connection establishment. Set `fallback_timeout` on the upstream to raise or lower that cap (it is always bounded by `timeout`): with `timeout = "1s"` and `fallback_timeout = "750ms"` fallback mode waits up to 750ms. Use this when the upstream query itself needs more than 200ms. `fallback_timeout` is accepted in `upstreams.toml`, `.nestweaver/server.toml` and `instance.toml` `[[upstream]]`.
- **`merge`** and **`primary`** allow up to the configured `timeout` ceiling (default 1s) — the richer org-wide answer is the whole point of those modes.

A cold lazy channel is established with an authenticated health check under a
separate bounded five-second connection budget. The query deadline and latency
sample start after that check, so TLS setup does not consume the warm query
budget. An unreachable cold upstream can therefore add up to five seconds to
the first request; subsequent calls use the warm query deadline. With no query
latency samples yet, the mode ceiling is used directly. Query provenance includes
`_meta.upstream_attempts` with the outcome and ejection state; upstream status
includes `last_query_outcome`, `ejected` and effective `fallback_timeout_ms`.
The outcome is `unusable` when the upstream answered but its body was not that
tool's answer (for example a search reply with no `results` array), so the
client discarded it and used the local result. An `unusable` upstream is not
ejected and is not named in `_meta.sources`. A resolver-stale `affected_tests`
refusal (`refused: true` with a `recommendation`) is an answer, not an
`unusable` body.

A timeout does not by itself eject the upstream. A timed-out call raises that tool's latency estimate (so the next deadline widens instead of staying near the 50ms floor), and the upstream is passively ejected only after **two consecutive timeouts at the full mode ceiling**; any successful call resets the count. Connection failures and `Unavailable`/`DeadlineExceeded` statuses returned by the server still eject immediately; the client's own deadline always fires first (the transport backstop is above both the query and cold-connect ceilings), so a plain slow response is a timeout, not a `DeadlineExceeded` status. An upstream that rejects a query with some other status (for example a `note_get` for a note the server does not hold) is healthy and is not ejected; its real gRPC status is logged.

Tools with their own response shape (`regex_search`, `count_patterns`, `flow_trace`, and the other local-only, two-tier and combined tools) keep their tool-specific routing in every mode.

---

## Federated web UI

The optional web UI uses the daemon's startup `instance.toml` `[[upstream]]`
entries for symbol and note search, read-only symbol details, note bodies and
metadata, and the all-workspace impact lens. CLI environment or user connection
discovery alone does not configure web federation. Restart the daemon to change
these upstreams. Search shows source, freshness and partial-result notices.
The impact lens keeps local
and org-wide impact, affected tests and blast radius in separate tiers.

An unavailable upstream is reported as unavailable, rather than as a missing
symbol or note. A missing detail is reported only after the relevant sources
have answered; ambiguous lookups remain ambiguous. Remote symbol details can
show graph relationships, but remote file bytes, source editing and local-file
navigation are unavailable. Remote note headings, sections, backlinks and
wikilink navigation are not composed. Org-wide layered edges and uncommitted
overlays are also unsupported.

Workspace-scoped views use local workspace membership. Remote workspace
membership, overview and context views are not composed across upstreams; the
UI capability response describes these limits. Configure explicit vault
bindings as described above when the local and remote vaults represent the
same material.

### Graph labels and non-Latin names

Labels drawn on the graph canvas use only the Latin font bundled with the UI,
and the UI never fetches fonts from another host. Each unsupported character
(Unicode code point) is drawn as `?` on the canvas. That includes Greek,
Cyrillic, many accented Latin letters outside Latin-1 (such as `ł` or `š`),
CJK and emoji, including characters outside the Basic Multilingual Plane. Some
emoji are built from several code points, so one emoji can show as several `?`.
Graph labels therefore show `?` where the detail panels show the full name.
Everything outside the canvas (the detail panel, lists, search results and
tables) shows the full, unchanged name, rendered with the browser's own fonts.

## Impact Analysis

### Pre-push impact (local development)

Check what your uncommitted changes might break across the org:

```bash
nestweaver pre-push-impact --local-changes
```

This sends symbol-level diffs to the server, which queries the org-wide graph and returns:

```
local_impact:
  - billing/webhook.rs::handleRefund (3 callers in this repo)

org_wide_impact:
  - notification-service: RefundNotifier depends on handleRefund
  - admin-dashboard: RefundTable renders handleRefund output
  - billing-worker: RefundProcessor calls handleRefund

compatibility: BREAKING (function signature changed)
```

### CI integration (diff-based)

```bash
# In CI: analyze a PR diff against the server
nestweaver pre-push-impact --diff origin/main..HEAD --format json

# Post a formatted comment to the PR
nestweaver pre-push-impact --diff origin/main..HEAD --format json \
  | nestweaver format-comment --input - \
  | gh pr comment --body-file -
```

### Two-tier blast radius

When connected to a server, `blast_radius` returns a two-tier envelope. Each
tier is an **object**, not an array: `local_impact` is the full local blast
radius result (with its own `changed_symbols`, `affected_symbols`, `coverage`,
etc.), and `org_wide_impact` wraps the server's result under `results` alongside
the `source_server` it came from. Provenance is carried in `_meta.sources`.

```json
{
  "tier": "two_tier",
  "local_impact": {
    "changed_symbols": [...],
    "affected_symbols": [...],
    "risk": "medium",
    "coverage": { "...": "..." }
  },
  "org_wide_impact": {
    "source_server": "server",
    "results": {
      "changed_symbols": [...],
      "affected_symbols": [...]
    }
  },
  "_meta": {
    "scope": "hybrid",
    "sources": ["local", "<upstream name>"],
    "stale_repos": []
  }
}
```

`provenance()` always emits all three legs — see
`crates/nestweaver-schema/src/provenance.rs`. The `scope` vocabulary is `local`
(one local source), the single source's own name, or `hybrid` when more than one
contributed. The example above is the **CLI/hybrid** route's vocabulary; on the
daemon's own `/mcp` path `add_provenance_metadata` stamps `scope: "federated"`
with `sources: ["daemon", "<upstream>"]` when an upstream is healthy, and
`scope: "single-node"` with `sources: ["daemon"]` when not.

`_meta.stale_repos` reports federation staleness for contributed upstream data.
For local Git freshness, use `stale_check`, which compares the indexed commit
with the repository's current HEAD.

`_meta` also carries a `limits` leg when a safeguard clamped the request
(`add_limit_metadata` in `crates/nestweaver-mcp/src/http.rs`).

> ### Wire change in 9.0.0 — read this if you speak MCP-over-HTTP directly
>
> `_meta` used to be stamped on the **outer `tools/call` envelope** under
> `nestweaver.io/`-prefixed keys: `nestweaver.io/sources`, `nestweaver.io/scope`,
> `nestweaver.io/stale_repos`. It now lives on the **payload**, under the
> unprefixed key `_meta`, with the shape above. The prefixed envelope keys are
> gone.
>
> Clients that go through an MCP SDK are unaffected, since they read the tool
> result. A client that reached into the envelope for `nestweaver.io/sources`
> now reads `null` and will silently treat every federated answer as
> unattributed. Update to `payload._meta`.

When no healthy upstream is configured, the response degrades to
`tier: "local_only"` (the local result plus a `tier` marker, with no
`org_wide_impact`). When an upstream is configured but the org-wide query fails,
times out or answers with an unusable body, `tier` stays `"two_tier"` and
`org_wide_impact` becomes
`{ "source_server": ..., "status": "unavailable", "note": ... }`. An unusable
body records the `unusable` outcome in `_meta.upstream_attempts`.

---

## PageRank Cold-Start

Impact, repo-map, and the UI overview rank symbols by PageRank ("CodeRank").
NestWeaver keeps that computation off the critical path so ranks are served
immediately in normal operation.

> **This section is about *latency*, not *correctness*.** Everything below
> describes how fast ranks are served, and assumes the underlying edges are the
> ones the current resolver would write. **`RESOLVER_GENERATION` is 25**
> (12.2.8 and 12.2.9 used 24)
> (`crates/nestweaver-engine/src/resolver_generation.rs`), and compatibility is
> an exact match rather than a floor, so a graph indexed by any other release
> serves ranks *quickly* and *wrongly*. Through generation 4 that meant edges
> written before `.h` files were dispatched to the C++ grammar, before C/C++
> `MEMBER_OF` edges existed at all, and before C++ `#include` resolved to
> `IMPORTS`; generations 5 and 6 additionally changed which symbols are
> persisted as entry points, and generation 7 (nw-687) adds missing CALLS/
> definition edges for CommonJS `module.exports.X`/`exports.X` function
> definitions, and generation 8 (nw-688) renames JS/TS test-runner blocks so
> a test title no longer shadows a real definition. Generation 9 corrects
> binding-user imports, receiver/export resolution and exported executable
> roots. Generation 10 (nw-113) restricts a block-scoped JS/TS callable to
> its block, gives the calls a JS/TS/Python/PHP file makes at its top level a
> per-file `<module>` owner (parsed cache 6), and folds in JS/TS parser fixes:
> generators, `.js` bare-parameter arrows, `catch`/`for` scoping, import
> hoisting, TS `import x = require`, and per-grammar `.ts`/`.tsx` type
> bindings. Generation 11 (nw-787, nw-789) scopes nested JS/TS `function`
> declarations and nested Python `def`s to where they are visible, stops a
> bare JS/TS call binding a method or accessor, and gives a nested class's
> members their own class (parsed cache 7). Generation 12 resolves imports
> by package declaration (Go `go.mod`/`go.work`, Python relative imports and
> `__init__` re-exports, Kotlin/Java packages), resolves method calls on a
> call or `new` receiver, links `new Foo()` to its class in Java, C#, PHP,
> C++, Scala, Groovy and Dart, and attaches Go methods to their receiver type
> (parsed cache 8). Generations 13–17 repair Go receiver origins, slice ranges,
> incremental package-member recovery and initializer/case lifetimes (cache 11).
> Generation 18 and parsed cache 12 additionally invalidate
> Scala facts from before grammar 0.26.3, recovering declarations such as local
> case classes and Scala 2 `export` identifiers when each repo is force-reindexed.
> 12.2.4 generation 19 and parsed cache 13 add repo-wide PHP function
> namespace lookup, categorized function aliases and duplicate refusal.
> 12.2.5 generation 21 and parsed cache 15 cover PHP static-method ownership
> and Dart and PowerShell grammar changes. [Back up with the old binary first](guide/publication-rebuild.md#ladybugdb-022-storage-format-and-rollback)
> because the new engine can migrate storage format 47 to 49.
> 12.2.6 requires generation 22/cache 16 for anonymous JS/TS default
> callable ownership and Svelte/Vue/Astro destructured-parameter function spans.
> Force-reindex repositories once to replace existing ownership edges.
> 12.2.7 uses generation 23/cache 17 for Scala grammar 0.26.9;
> force-reindex once after upgrading from generation 22 as well. LadybugDB
> 0.22.3 retains the same storage format 49.
> 12.2.8 and 12.2.9 use generation 24/cache 18. Generation 25 and parsed cache 19 (12.3.0) change
> persisted symbols and edges (TypeScript constructor parameter properties,
> Rust format-string constant reads, trimmed symbol end lines, Go typed-slice
> and parenthesized-composite receivers, and no cross-language same-directory
> `CALLS` edges), so every repository needs `nestweaver index --repo <path>
> --force` once; a graph at generation 24 reads as stale until then.
> Markdown derivation version 3 separately refreshes eligible vault links for
> encoded URL paths and absolute paths contained within the registered root.
> Derivation version 5 re-derives heading-path wikilink anchors, duplicate
> heading slugs, tags and block references.
> Run `nestweaver brain refresh <vault>` for each vault after upgrading; a
> repository force index does not repair stored vault links.
> A graph indexed by any other generation must also be
> rebuilt:
> `stale-check` exits 2 and `dead-code` refuses until it matches. Re-index
> every repo — `nestweaver index --repo <path> --force` — before trusting any
> ranking on this server. If crossing the 12.2.4 Markdown derivation change,
> also run `nestweaver brain refresh <vault>` once for each vault.
>
> **`stale-check` detects this as of 9.0.0.** A generation-stale repo reports
> `status: "outdated_resolver"` with `resolver_stale: true` and
> `needs_reindex: true`, and the command exits 2. Through 8.x it did not: the
> ladder was `missing`/`incomplete`/SHA-behind-HEAD only and never read
> `<db>.resolver_generation.json`, so a generation-3 graph reported `ok` and
> exited 0. `hub_nodes`, `bridge_nodes`, `repo_map`, `ranking rank` and
> `get_summary` at hub level also disclose it, via the `rankings_stale` boolean
> and a top-level `stale_repos` array (distinct from `_meta.stale_repos`, which
> is federation staleness). `clusters`, `blast_radius`, `generate-guide`,
> PPR-backed context and the web UI still disclose nothing.

- **Computed at index time.** A full re-index (`index --force`) and every
  incremental update compute PageRank and persist it to `<db>.pagerank.json`.
  A normally-indexed DB therefore serves ranks straight from the sidecar with no
  compute on the first query.
- **Pre-warmed on server/UI startup (nw-029 T7).** When the daemon starts
  serving the UI it warms the rank cache up front, so the first impact request
  never pays a compute.
- **Lazy single-flight fallback.** A DB with no sidecar — an older DB, or one
  whose very first `index` fell back to a full pass without writing the sidecar
  — computes ranks once, on the first rank-consuming query. The compute is
  single-flight: concurrent first requests block on and share the one
  computation rather than each recomputing.
- **The impact UI degrades gracefully.** While ranks are computing it shows a
  loading state and auto-refreshes when ranks land via the `pagerank:recomputed`
  SSE event. A request that gets no answer within 30s is reported neutrally as
  a timeout (the read may simply be slow), not as a rank computation.

**Measured cost (release build).** On a 4-repo, ~32.8k-symbol DB, the cold
lazy compute completed in ~0.19s of total wall time (process start + store open
+ compute), and a warm query served from the sidecar in ~0.08s. PageRank is
cheap; index time is dominated by parsing, not ranking. Note the bug report that
prompted this work measured ~7 minutes for the first impact query — that was a
**debug** build, which is roughly two orders of magnitude slower than release
and not representative of deployed behavior.

---

## Backup and Restore

### WAL corruption recovery

When an unreadable WAL prevents the database from opening, first stop the
daemon, watcher, UI, and anything else opening that database. Client commands
will auto-start a daemon and log another failed start until recovery proceeds.
Copy `<db>.wal` if present and keep the copy. Move aside, without deleting, each
of these files that exists: `<db>.wal`, `<db>.wal.checkpoint`, `<db>.shadow`,
`<db>.checkpoint.apply.lock`, and `<db>.checkpoint.intent.lock`. Moving only
some may leave the same failure.

Reopen the database. Moving the WAL aside loses every commit since the last
checkpoint, including acknowledged writes. Graph-only state may not be
recoverable. Re-index every repository with `nestweaver index --repo <path>
--force` and refresh every vault with `nestweaver brain refresh <vault>`; status
may not reveal partial loss. `nestweaver brain status --db <db>` can identify an
entirely missing vault registration and provide its `brain add` command.

### Create a backup

```bash
# Save a snapshot of the current database (written to the exact path you pass).
# The archive is written beside that path and renamed into place, so a crash
# cannot leave a truncated file at the destination.
nestweaver backup save ./brain-backup.nwsnap.zst

# Re-running onto the same path requires --force. Without it the existing
# archive is left untouched.
nestweaver backup save ./brain-backup.nwsnap.zst --force
```

A relative destination is resolved against your working directory, also when
a running daemon writes the archive. A destination that is the database itself
or one of its files (`<db>`, `<db>.wal`, `<db>.tantivy/...`, a symlink or hard
link to one of them) is refused, even with `--force`. An archive named after
the database beside it, such as `brain.lbug.2026-10-21.nwsnap.zst`, is fine.
A save that was killed leaves `<archive>.partial.<pid>.<n>`; the next save into
the same directory removes those whose process is gone.

The archive includes the `instance.toml` beside the database, when present;
that file can contain credentials. Treat the archive like the configuration when
storing or transferring it. On Unix, both the temporary archive and the
published archive are created with mode 0600 (or more restrictive under the
writer's umask).

The backup process:
1. Quiesces graph publication (blocks new write transactions) and refuses to
   back up a dirty index publication
2. Compacts the embedding index and runs a LadybugDB CHECKPOINT; both are
   skipped for a database opened through the legacy read-only exemption,
   which is copied as it is
3. Copies the database + Tantivy index
4. Compresses into a `.nwsnap.zst` archive
5. Resumes writes

### Restore from backup

```bash
# Restore into an absent or empty directory.
nestweaver backup restore /backups/brain-2026-06-25T10-30-00.nwsnap.zst \
  --data-dir ./restored-brain

# A directory that already holds files needs --force and verified ownership.
# Restore retains the original until the replacement is validated; interrupted
# recovery can preserve additional copies at a reported sibling path.
nestweaver backup restore /backups/brain-2026-06-25T10-30-00.nwsnap.zst \
  --data-dir ./restored-brain --force
```

Restore leaves the namespace lock files `.<dir>.nestweaver-write-namespace.lock`
and `.<dir>.restoring.nestweaver-write-namespace.lock` beside the target.

Use `--start` to start a daemon for the restored database. The command succeeds
once that daemon responds to its readiness check. If startup fails, the command
reports failure and retains the restored data so you can correct the startup
problem and start that database directly.

`--data-dir` must be the real directory, not a symlink to one (a trailing `/`
does not change that): restore replaces the directory itself, so a symlinked
path is refused with the target to use instead.

Recovering from an earlier failed restore into a symlinked path (a real
directory now sits where the link was, `<dir>.restoring` is the old link, and
`<dir>.restoring.journal` exists, so every retry is refused): confirm the
link's real target holds no data you need, remove the new real directory, move
`<dir>.restoring` back to `<dir>` (restoring the link), delete
`<dir>.restoring.journal`, then re-run the restore against the link's real
target path.

`--force` requires a physically bound NestWeaver graph and a recognized layout.
A database filename, copied marker or `publication.json` alone does not
authorize deletion. Restore
takes namespace authority and exact writer leases for inventoried databases in
both the target and its `.restoring` copy before recovery or replacement.

Recovery writes local journal v4 with a mandatory replacement policy; recognized
legacy journals keep their conservative recovery rules. This does not change
the backup archive format. Normal restore validates archive content, prepares
its owned operational lock and durably binds the physical marker, then records immutable completion
witnesses before retiring the original. Only complete original-copy proof can
authorize promoting an aside copy back into the active target.

A quiet live dataset can contain freshly generated Markdown and search files
that are absent from its original archive. `--force` recognizes their bounded
typed layout only to preserve the **entire** superseded dataset, never to
authorize deleting those files. It retains the copy under a reserved sibling
such as `<data>.preserved-<id>/original` and reports every retained path. Each
successful live replacement can therefore retain one additional full dataset;
these copies remain for operator review. Unknown nested files, unrecognized
catalog entries and nonempty operational locks still refuse replacement.

An unvalidated target or unproven aside copy is retained outside the active
slots, for example at `<data>.preserved-*` or `<data>.restoring.preserved-*`.
Success output and later errors disclose the exact retained path. Keep that
copy for inspection and recovery; a retry does not automatically delete it.
Missing, older or changed journal proof can instead refuse with the target,
aside and journal retained. Recovery does not restamp unknown data to make it
pass ownership checks. Use the reported paths and original backup when
reviewing a refusal; do not infer deletion authority from a filename.

### Inspect a backup

```bash
nestweaver backup inspect /backups/brain-2026-06-25T10-30-00.nwsnap.zst
# => Repos: 200, Symbols: 480000, Uncompressed: 1.2 GB, Compressed: 210 MB,
#    Created: 2026-06-25T10:30:00Z
# (there is no separate notes count — symbol_count covers code; a vault's
# Note/Section/Heading nodes are not broken out in the manifest)
```

### Automatic backups

Backup configuration is planned for a future release. Use `nestweaver backup save` (CLI) for manual backups.

---

## Admin API

The admin API is mounted on the MCP HTTP server (`:9379`) under `/admin/api/` and requires the admin token.

| Endpoint | Method | Description |
|----------|--------|-------------|
| `/admin/api/repos` | GET | List all indexed repos with status |
| `/admin/api/repos` | POST | Add a new repo to the index |
| `/admin/api/repos/{id}` | DELETE | Remove a repo from the index and config. `{id}` is the graph uid, its config `name`, or its canonical URL (as shown in the dead-letter listing), which also works for a repo that never finished indexing. `{id}` may also name an indexed repo by name or URL (graph data is removed too). Unknown ids return 404; an id matching several repos returns 409 with the candidates |
| `/admin/api/repos/{id}/reindex` | POST | Force reindex of a specific repo |
| `/admin/api/reload` | POST | Reload server configuration. Newly declared repos are queued; jobs, including dead letters, for repos removed from config are cancelled; a changed `branch` re-queues the repo; dead-lettered repos stay quarantined until retried explicitly; branch/type/exclude/unskip changes are applied through one live repo snapshot and unchanged-SHA indexes heal |
| `/admin/api/queue` | GET | View the indexing job queue |
| `/admin/api/drain` | POST | Pause job processing |
| `/admin/api/resume` | POST | Resume job processing |
| `/admin/api/drain/status` | GET | Check drain state |
| `/admin/api/dead-letter` | GET | View failed jobs |
| `/admin/api/dead-letter/{id}/retry` | POST | Retry a failed job |
| `/admin/api/dead-letter/{id}` | DELETE | Dismiss a failed job |
| `/admin/api/status` | GET | Server status — what `nestweaver server status` reads |
| `/admin/api/metrics` | GET | Prometheus metrics, admin-token-gated (the same series as `/metrics`, so a single scrape target works on either port) |

The admin status and queue endpoints report pending and running jobs from
SQLite, even while workers are drained. Queue depth is pending plus running.
Both endpoints return HTTP 503 if the queue cannot be read. Repository
freshness uses the last recorded commits-behind observation.
`writer_operation` on admin status identifies the current write-gate
operation when one is held; a claimed job can still be waiting for the gate.

`GET /admin` issues a permanent redirect to `/admin/api/status`.

The OAuth 2.0 Device Authorization Grant (RFC 8628) flow is mounted at `/auth`
on the same listener. Route these four if NestWeaver is behind a reverse proxy:

| Endpoint | Method | Auth | Purpose |
|----------|--------|------|---------|
| `/auth/device` | POST | none (per-peer-IP rate limited) | Start the device flow; returns a user code |
| `/auth/token` | POST | none (per-peer-IP rate limited) | Poll for the issued token |
| `/auth/device/approve` | POST | admin token | Operator approves a pending device |
| `/metrics` | GET | Prometheus metrics (served by the daemon on the MCP HTTP port `:9379`; requires the admin token when authorization policy is enabled; otherwise accepts query or admin tokens, or an unauthenticated loopback dev bind. Authorization-rule changes require a daemon restart) |

"Per-IP" for `/auth/device`, `/auth/token` and unauthenticated MCP requests means
the direct TCP peer address, for both the plaintext listener and daemon-terminated
TLS (`--tls-cert`/ACME). `X-Forwarded-For` and `X-Real-IP` are ignored, so a client
cannot pick its own rate-limit bucket. IPv6 peers share a rate-limit bucket per
/64; IPv4-mapped IPv6 addresses use their IPv4 bucket. Each client key may hold
at most 16 pending device grants across listeners; creating another replaces
that key's oldest grant. Behind a reverse proxy, all of the proxy's
clients share the proxy's IP bucket (60 requests a minute for `/auth`, 120 for
unauthenticated MCP). Failed-authentication attempts from clients behind the
same proxy or NAT also share one budget of 30 per minute, so one noisy or
stale-token client there can make another client's mistyped or rotated token
receive `429` instead of `401` for up to a minute; a valid token is never
blocked by these failures. Authenticated MCP
requests are still limited per bearer token, not per IP.

```bash
# List repos
curl -H "Authorization: Bearer $NESTWEAVER_ADMIN_TOKEN" \
  http://localhost:9379/admin/api/repos

# Force reindex (use the repo UID from GET /admin/api/repos)
curl -X POST -H "Authorization: Bearer $NESTWEAVER_ADMIN_TOKEN" \
  http://localhost:9379/admin/api/repos/myinstance%3A%3Ahttps%3A%2F%2Fgithub.com%2Facme%2Fapi-service/reindex

# Drain the queue (pause indexing)
curl -X POST -H "Authorization: Bearer $NESTWEAVER_ADMIN_TOKEN" \
  http://localhost:9379/admin/api/drain
```

### Checking server status

`nestweaver server status` queries a running server's `GET /admin/api/status` endpoint and prints a concise, human-readable summary — no curl/jq needed:

```bash
nestweaver server status --url http://nestweaver.internal:9379 --token "$NESTWEAVER_ADMIN_TOKEN"
```

- `--url` is the admin/MCP HTTP base URL (the gRPC port + 1, e.g. `:9379`).
- `--token` is the admin bearer token; it defaults to the `NESTWEAVER_ADMIN_TOKEN` environment variable, so you can omit the flag when that is set.
- `--ca-cert` is the path to a CA PEM to trust, for an `https://` server whose certificate comes from `nestweaver server init-tls` or another private CA; it defaults to the `NESTWEAVER_CA_CERT` environment variable. Without it, a certificate failure names `--ca-cert` as the fix.

The output reports the instance ID, version, mode (`server`/`daemon`, plus `(drained)` when paused), repos indexed, total symbols, queue depth, indexing state (`active`/`idle`), and active read/write counts.

---

## Docker Deployment

### docker-compose.yml

A non-loopback bind (`0.0.0.0`) is rejected at startup without TLS
(`validate_bind_security`), so the compose file provisions self-signed certs via
a one-shot `init-tls` service before the server starts. For production, swap this
for your own PKI or terminate TLS at a reverse proxy and bind the daemon to
`127.0.0.1`.

```yaml
services:
  # One-shot: generate self-signed TLS certs into the shared volume. Idempotent —
  # only generates when absent, so restarts reuse the same cert.
  init-tls:
    build: .
    entrypoint: ["/bin/sh", "-c"]
    command:
      - |
        if [ ! -f /data/nestweaver/tls/server.pem ]; then
          nestweaver server init-tls \
            --output-dir /data/nestweaver/tls \
            --san localhost --san nestweaver --san 127.0.0.1
        fi
    volumes:
      - nestweaver-data:/data/nestweaver

  nestweaver:
    build: .
    # image: ghcr.io/kehl-io/nestweaver:latest  # when published
    depends_on:
      init-tls:
        condition: service_completed_successfully
    ports:
      - "9378:9378"   # gRPC
      - "9379:9379"   # MCP-over-HTTP + webhook + admin API
    volumes:
      - ./instance.toml:/etc/nestweaver/instance.toml:ro
      - nestweaver-data:/data/nestweaver
    environment:
      - NESTWEAVER_AUTH_TOKEN=${NESTWEAVER_AUTH_TOKEN}
      - NESTWEAVER_ADMIN_TOKEN=${NESTWEAVER_ADMIN_TOKEN}
      - NESTWEAVER_WEBHOOK_SECRET=${NESTWEAVER_WEBHOOK_SECRET}
    command:
      [
        "daemon", "run",
        "--server",
        "--bind", "0.0.0.0:9378",
        "--tls-cert", "/data/nestweaver/tls/server.pem",
        "--tls-key", "/data/nestweaver/tls/server-key.pem",
        "--db", "/data/nestweaver/brain.lbug",
        "--config", "/etc/nestweaver/instance.toml"
      ]
    restart: unless-stopped
    # Must exceed the drain ceiling (NESTWEAVER_DRAIN_TIMEOUT_SECS, default
    # 660s) or `docker compose stop` SIGKILLs the daemon mid-write, and should
    # exceed `daemon stop`'s own ceiling + 30s window so the kill never lands
    # while the CLI is still reporting. Docker enforces this deadline; the
    # daemon cannot extend it. See docs/guide/daemon-shutdown.md.
    stop_grace_period: 720s

volumes:
  nestweaver-data:
```

```bash
# Start
docker compose up -d

# Check logs
docker compose logs -f nestweaver

# Backup
docker compose exec nestweaver nestweaver backup save /data/backups/brain-backup.nwsnap.zst
```

### Resource requirements

| Scale | Repos | CPU | RAM | Disk |
|-------|-------|-----|-----|------|
| Small | 1-20 | 2 cores | 2 GB | 10 GB |
| Medium | 20-100 | 4 cores | 8 GB | 50 GB |
| Large | 100-500 | 8 cores | 16 GB | 200 GB |

Disk is primarily blobless bare clones (~90% smaller than full clones) plus the LadybugDB graph and Tantivy index.

---

## Troubleshooting

### Server won't start

```bash
# Check if the port is already in use
lsof -i :9378

# Check daemon logs
cat ~/.local/state/nestweaver/*/daemon.log

# Start with verbose logging
RUST_LOG=nestweaver_daemon=debug nestweaver daemon --db ./brain.lbug run --server
```

> In server mode a **malformed `--config`** is fatal: the daemon prints the TOML
> parse error to stderr and exits rather than silently starting with no repos
> and no webhook secret. A *missing* config file is non-fatal (built-in defaults).
> If the server exits immediately after "failed to parse --config", fix the TOML.

A boot that is refused because another process holds the store's **write lease**
now names the one case where waiting, not intervening, is correct:

> Stop it before starting a daemon — two writers against this store risk
> corruption — unless a `nestweaver backup restore` is in progress against this
> database, in which case wait for it to finish.

A restore legitimately holds the lease for its whole duration. Killing the
holder in that case is the corruption the message is warning about, not the fix
for it.

### The daemon crashed while answering

A command that ends with `nestweaver::daemon_engine_crashed` means the daemon
was killed by a fatal signal (SIGSEGV, SIGBUS, SIGABRT or SIGILL) while serving
that request. The usual cause is a corrupt database: under LadybugDB 0.21 a file
with damaged index pages still opens, and the engine faults when a later lookup
reads them. `status`, `search` and `context` can keep working on the same
database while `impact <uid>` crashes it every time.

```bash
nestweaver brain status          # Warning: the previous daemon (pid …) was killed by SIGSEGV …
nestweaver brain status --json   # warnings[]: kind "daemon_unclean_exit", exit, signal, at_unix, pid, count
```

Recover the database; do not retry the request, which will crash the daemon
again:

```bash
nestweaver backup restore <archive> --data-dir <directory>
# add --force when <directory> already exists and is not empty
# or, with an instance config, rebuild into a new database beside this one:
nestweaver publication rebuild --config <instance.toml>
```

How to read the warning:

- `exit: "engine_crashed"` with a `signal` means the daemon's own fatal-signal
  handler recorded the crash. Treat the database as corrupt.
- `exit: "exited_unexpectedly"` with `signal: null` means the daemon vanished
  without shutting down and without a recorded signal: `kill -9`, the
  out-of-memory killer or a power loss. Nothing is
  claimed about the storage engine.
- `count` is the number of unclean exits since the last clean shutdown.
- `daemon stop`, `daemon stop --force`, SIGTERM, Ctrl-C on a foreground
  `daemon run` and an idle exit are deliberate and leave no warning.
- A command blames the crash by recency: any connection that breaks within 60
  seconds of a recorded crash is reported as that crash. It says "while
  answering this request" only when the crash was recorded after the request
  started; otherwise it says the daemon crashed shortly before the request.
- `exit: "aborted"` (SIGABRT) is an abort inside the daemon, such as a panic or
  memory exhaustion. It is not evidence of a corrupt database: check the daemon
  log, and recover only if it repeats.
- The warning clears when a daemon next shuts down cleanly. A restore or rebuild
  does not clear it by itself; `nestweaver daemon stop` afterwards does.

The record is two small files beside the daemon log
(`~/.local/state/nestweaver/<instance>/daemon.running` and `daemon.crash`).
Recording never touches the database and never restarts the daemon. The
operating system's own crash report is still written.

### Client can't connect

```bash
# Test gRPC connectivity
grpcurl -plaintext nestweaver.internal:9378 list

# Check auth token
nestweaver connect grpcs://nestweaver.internal:9378 --token "$TOKEN"
nestweaver brain status   # should show server_mode: true

# If using TLS, verify the certificate
openssl s_client -connect nestweaver.internal:9378 </dev/null
```

### Webhooks not triggering reindex

```bash
# Check webhook delivery in GitHub (Settings > Webhooks > Recent Deliveries)
# Verify the HMAC secret matches
# Check the webhook endpoint is reachable
curl -v http://nestweaver.internal:9379/webhook

# Check the admin queue for failed jobs
curl -H "Authorization: Bearer $ADMIN_TOKEN" \
  http://localhost:9379/admin/api/dead-letter
```

### Embedding or semantic retrieval unavailable

First inspect `nestweaver diagnostics capabilities --json` and
`nestweaver daemon --db <path> status`.

| Observation | Meaning | Corrective action |
|-------------|---------|-------------------|
| `metal_compiled = false` | This binary does not contain the Metal backend. With `auto`, CPU is selected; explicit `metal` fails. | Install a Metal-enabled macOS release archive or rebuild with `cargo install --locked --path . --features metal`. |
| `selected_device = ""` | Expected for an external backend. For a local backend it means state is not ready. | Check `backend`, `state`, and `error`; do not infer a device until local state is `ready`. |
| Error reports a missing model cache artifact | The cache-only boot found no required model file in the configured cache. Background auto-repair may already be fetching it. | Run `nestweaver embed --db <path>` against the **running** daemon — no stop, no restart. It seeds the configured cache in place (or joins a download already running) and reloads the backend. Watch it with `nestweaver brain status --db <path>`: `state` reports `seeding` and a `Download:` line tracks `seed_bytes_done` against the growing `seed_bytes_total`. |
| `error` reads "automatic model download failed (attempt N of 5): {error}; retrying in Ns; run `nestweaver embed` to retry now" | Auto-repair hit a transient failure and is waiting out its jittered backoff. | Nothing is required — it retries on its own, up to 5 attempts. To skip the wait, run `nestweaver embed --db <path>`; it overrides the backoff immediately. |
| `error` reads "automatic model download stopped after N attempt(s): {error}; run `nestweaver embed` to retry" | Auto-repair gave up: it either exhausted its 5 attempts or hit a permanent error (404/401/403/permission denied/`ENOSPC`). | Nothing retries from here. Fix the named cause — model ID, credentials, cache-directory permissions, disk space — then run `nestweaver embed --db <path>`. |
| `error` reads "automatic model download could not start: failed to resolve the configured embedding cache directory: {error}; run `nestweaver embed` to retry" | Auto-repair never began, because the configured `[embedding]` cache directory could not be resolved. | Point `cache_dir` (or the environment it derives from) at a resolvable, writable directory, then run `nestweaver embed --db <path>`. |
| External endpoint readiness or request failure | The configured external backend is unavailable; no local model is attempted. | Restore the endpoint/credentials. To switch local, remove the external config, stop the daemon, direct-local re-embed with `--force`, then restart with the same `--config`. |
| Response contains `"semantic"` in `degraded_components` | Semantic retrieval was requested but the model was not ready, a seed is in flight, inference failed, or the DB has no embeddings. | Inspect embedding status and populate/fix the model or embeddings. Graph, PPR, and BM25 results remain available; `semantic_applied` is `false`. |

**Switching models or backends is a different operation, and still needs a
stop/start.** The recipe below is *not* the fix for a missing cache — that one
is `nestweaver embed` against the running daemon, in the table above. Use this
only when deliberately changing which model or backend the DB is embedded with:
`--force` re-embeds, rewriting the DB's embedding identity, rather than filling
a gap in the cache for the model that identity already names.

For an explicit external-to-local switch:

```sh
CONFIG=/absolute/path/to/nestweaver-instance.toml
DB=/absolute/path/to/brain.lbug
MODEL=sentence-transformers/all-MiniLM-L6-v2
CACHE="$HOME/.cache/nestweaver/models"
# First remove external_endpoint/external_model from "$CONFIG".
nestweaver daemon --db "$DB" stop
nestweaver embed --db "$DB" --local --model-id "$MODEL" --cache-dir "$CACHE" --force
nestweaver daemon --db "$DB" start --config "$CONFIG"
nestweaver brain status --db "$DB" --json
```

### Ranked reads during an index publication

Publication is the window in which a finished index swaps its results in. What
a ranked read does in that window depends on *which* publication is open:

- **`brain watcher batch` publication — ranked reads SUCCEED.** They return
  results with disclosure rather than erroring. This is the common case on a
  server running a vault watcher, and it used to fail.
- **Full `index` publication — ranked reads still fail closed.** After
  `NESTWEAVER_INDEX_PUBLICATION_WAIT_MS` (default 3000) the read errors instead
  of serving a half-published graph.
- **A wedged watcher marker still blocks.** A marker left behind by a watcher
  that died mid-publication is not mistaken for a live batch.

The fail-closed message names where progress is readable:

> check `brain status --json`'s `index_publication.dirty` /
> `index_publication.marker_age_s` for progress (the plain-text `brain status`
> does not print these field names)

While a watcher-batch publication is open, **every MCP tool except
`brain_status`** stamps four keys on its response:

| Key | Meaning |
|---|---|
| `publication_in_progress` | A watcher-batch publication was open when this response was produced |
| `marker_age_s` | How long the marker has been held |
| `in_flight_note_paths` | The note paths being published, **at most 20** |
| `in_flight_note_paths_truncated` | True when more than 20 were in flight |

**Known gap:** CLI `--json` verbs that reshape the daemon response into a typed
struct — `nestweaver hubs --json` is the clear example — drop all four keys
silently. A read through one of those can be served mid-publication with no
disclosure whatsoever. Read the MCP response, or `brain status --json`, when
the disclosure matters.

#### The `.index-dirty` marker payload

The `.index-dirty` marker written alongside the database gained an **optional
fourth `:`-delimited field**: a `1`/`0` truncation flag followed by up to 20
comma-separated in-flight note paths. That field is the source of
`in_flight_note_paths` / `in_flight_note_paths_truncated` above. It is
backward compatible — a legacy 2- or 3-field marker still parses and simply
yields no in-flight paths — and `"brain watcher batch"` is a new reason
constant carried in the same marker.

### High query latency

```bash
# Check Prometheus metrics
# The daemon serves /metrics on the MCP HTTP port (gRPC port + 1):
curl http://localhost:9379/metrics | grep nestweaver_query
# The same metrics are also exposed on :9377 when the web UI is running.

# Expected p95 latencies (LAN):
#   brain_search:    <50ms
#   brain_context:   <50ms
#   blast_radius:    <2s
#   flow_trace:      <2s

# If latency is high:
# 1. Check if indexing is active (steals CPU)
nestweaver brain status   # indexing_active field
# 2. Check worker count vs CPU cores
# 3. Check if Tantivy index needs rebuilding
nestweaver brain reindex-search
```

### Stale index

```bash
# Check which repos are behind HEAD.
# Exit: 0 = all fresh · 2 = at least one needs a re-index (behind HEAD,
# incomplete, missing, OR built by an older resolver generation) · 1 = the check
# itself failed · 64 = bad usage. Gate on 2, never on 1 — those demand opposite
# responses.
nestweaver brain stale-check

# As of 9.0.0 stale-check also reads <db>.resolver_generation.json: a graph
# built by an older NestWeaver reports status "outdated_resolver" and exits 2.
# To name just that subset (the remedy needs --force; plain `index` is
# incremental and a no-op on a repo already at HEAD):
nestweaver stale-check --json | jq '{any_needs_reindex, resolver_stale_repos}'

# Force reindex a specific repo (use UID from GET /admin/api/repos)
REPO_UID=$(curl -s -H "Authorization: Bearer $ADMIN_TOKEN" \
  http://localhost:9379/admin/api/repos | jq -r '.[0].id')
curl -X POST -H "Authorization: Bearer $ADMIN_TOKEN" \
  "http://localhost:9379/admin/api/repos/${REPO_UID}/reindex"

# Check indexed repos
curl -H "Authorization: Bearer $ADMIN_TOKEN" \
  http://localhost:9379/admin/api/repos | jq '.[].name'
```

### Local code watcher configuration changes

Live TypeScript configuration and custom extends-file events revisit affected
callers, including when an extends file has a source-code suffix. Package
manifest events retain their separate update policy.

After configuration-only edits made while a local code watcher was stopped,
run `nestweaver index --repo <checkout> --db <db> --force`. Restarting the
watcher alone does not refresh those saved configuration dependencies.
