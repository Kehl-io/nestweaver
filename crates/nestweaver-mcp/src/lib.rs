//! MCP server for the NestWeaver brain.
//!
//! Implements the three methods Claude Code's MCP client uses against a
//! stdio server (`initialize`, `tools/list`, `tools/call`) plus the
//! `notifications/initialized` notification. Wire format is line-delimited
//! JSON-RPC 2.0. `tracing` is configured by the caller to write to stderr
//! (CRITICAL — anything on stdout must be a valid MCP frame).

use std::io::Write;
use std::path::Path;

use anyhow::Context;
use nestweaver_store::{GraphStore, TantivyIndex};
use serde_json::{Value, json};

#[cfg(feature = "daemon")]
pub mod federation;
pub mod http;
pub mod output_budget;
pub mod protocol;
pub mod session;
pub mod tools;

use protocol::{ErrorResponse, PROTOCOL_VERSION, Response, error, error_code, success};

const SERVER_NAME: &str = "nestweaver-brain";
const SERVER_VERSION: &str = env!("CARGO_PKG_VERSION");

const SERVER_INSTRUCTIONS: &str = "\
NestWeaver is a code intelligence knowledge graph. Use it instead of grep/find for indexed repos.

## Quick Reference
- Explore a topic: brain_context (seed with a symbol name, note title or tag; for a repo-relative file path use code_context)
- Find a symbol: brain_search (keyword search across code + notes; no repo/tag/path filters)
- Check impact before changing code: brain_impact or blast_radius
- Trace execution flow: flow_trace (forward call graph)
- Read a symbol's source: read_symbols (cheaper than reading whole files)
- Read a vault note: note_get (by UID or title)
- Investigate unfamiliar code: investigate → investigate_expand → investigate_hydrate

## Naming symbols
- Pass a UID, a name, path::name, Class::method or path::Class::method; path::<module> is a file's top-level code
- A miss is not_found with did_you_mean suggestions; an ambiguous name lists candidates with file_path

## Query Efficiency
- Always query the graph before reading source files
- Filters differ per tool; read its schema. brain_context takes repos, kinds, tags, path_prefix
- Use response_format 'concise' unless you need full bodies
- Cut answers say so (truncated*, body_truncated, output_budget.cuts); narrow the query rather than raising limit
- In subagents/scripts: use CLI (nestweaver search --json) instead of MCP for fewer tokens

## Do NOT
- grep or find in indexed repos — use brain_search or regex_search
- Read entire files — use read_symbols for specific symbol spans
- Assume the index is current — run stale_check and follow its remedy (only a running watcher re-indexes on its own)

## Server Mode
When connected to a NestWeaver server (not a local daemon):
- brain_status adds indexing_active, indexing_repo, queue_depth, write_queue_depth, write_holder and server_mode
- read_symbols may return empty bodies with a server_note (bare clones)
- blast_radius returns local_impact + org_wide_impact when upstream is available
- Results include _meta.sources indicating which data sources contributed";

/// Canonical sidecar location for the Tantivy index. Lives next to the
/// LadybugDB file: `<db>.tantivy/`.
pub fn tantivy_sidecar_path(db_path: &Path) -> std::path::PathBuf {
    nestweaver_engine::sidecar_path(db_path, ".tantivy")
}

/// Open the graph for direct stdio serving without ever attempting to become
/// a writer. A direct MCP process is a read-only peer of the daemon/watcher;
/// briefly taking the writer lock first can race or block the actual owner.
fn open_direct_read_only_store(db_path: &Path) -> Result<GraphStore, anyhow::Error> {
    let store = GraphStore::open_read_only_without_migration(db_path)
        .with_context(|| format!("open read-only GraphStore at {}", db_path.display()))?;
    let missing = store.missing_schema_columns()?;
    if !missing.is_empty() {
        anyhow::bail!(
            "database {} requires a schema upgrade before direct read-only MCP serving (missing {}). Start the owning daemon once with `nestweaver daemon --db {} start`, then retry",
            db_path.display(),
            missing.join(", "),
            db_path.display()
        );
    }
    Ok(store)
}

/// Warm the in-memory PageRank cache from the `<db>.lbug.pagerank.json`
/// sidecar, RETURNING the loader's refusal instead of discarding it.
///
/// nw-391. Every front end did this — the CLI's `open_store`, the daemon's
/// boot, and the stdio server below — with the identical three lines, the last
/// of which was literally `let _ = store.load_pagerank_cache(&pr_path);`. The
/// loader is strict and correct: it validates the artifact envelope's brain
/// UUID, publication UUID, source graph generation, producer version,
/// algorithm fingerprint and payload BLAKE3, and on any mismatch it invalidates
/// the ranking caches and returns a message that names the file, names the
/// field that did not match, and prescribes a re-index. All three callers threw
/// that away — so a sidecar one generation behind, which is exactly what a
/// restored backup, a copied database or the 9.0.0 resolver-generation bump
/// leaves, was refused in total silence at exit 0 while every ranked surface
/// (`hubs`, `bridges`, `repo-map`, `context`, `investigate`) answered from
/// whatever the store did next.
///
/// WHAT IS FIXED HERE IS THE SILENCE, and the scope is worth stating precisely
/// because nw-391 reports a worse symptom than reproduced on this branch. The
/// item measured an 11-symbol graph collapsing to a uniform 0.0909 = 1/11 after
/// any one of three envelope fields was tampered with. Re-measuring 9.0.5 on a
/// scratch graph through `hubs` and `repo-map`, both routes returned ranks
/// byte-identical to the untampered baseline: the loader invalidates the cache
/// BEFORE it validates, so the next `pagerank_scores()` finds an empty cache
/// and recomputes from the graph. That is also why the item's own perverse
/// finding holds — an unparseable sidecar, a truncated one, a directory and a
/// `chmod 000` file all fail earlier in the same function and all rank
/// correctly. The recompute is therefore not something this change adds; it is
/// something the tests below now PIN, alongside the disclosure that was
/// missing.
///
/// Returns `None` when the sidecar loaded, when it is absent (the loader treats
/// that as a no-op), or during a dirty index publication (also a no-op, and
/// deliberately not an error — see `load_pagerank_cache`). `Some(message)` is
/// an operator-facing sentence; the caller chooses the channel, because a CLI
/// writes to stderr and a daemon writes to `tracing`.
///
/// It lives in this crate because it is the only one both the `nestweaver`
/// binary and `nestweaver-daemon` depend on, and a single function is the only
/// way three front ends can be made to AGREE rather than to each remember.
pub fn warm_pagerank_from_sidecar(store: &GraphStore, db_path: &Path) -> Option<String> {
    // nw-029: the canonical sidecar name. `with_extension` yielded
    // `<db>.pagerank.json` and the writers all produce `<db>.lbug.pagerank.json`,
    // so a front end that reinvents this path warm-loads nothing at all.
    nestweaver_engine::migrate_sidecar(db_path, "pagerank.json", ".pagerank.json");
    let pr_path = nestweaver_engine::sidecar_path(db_path, ".pagerank.json");
    // Canonical ranking is whole-brain on every producer and lazy refill.
    // A valid old code-only artifact is still the wrong canonical scope.
    let expected = nestweaver_store::ranking::pagerank_algorithm_fingerprint(
        nestweaver_store::ranking::PAGERANK_DAMPING,
        nestweaver_store::ranking::PAGERANK_ITERATIONS,
        &nestweaver_store::GraphScope::unified(),
    );
    match store.load_pagerank_cache_expecting(&pr_path, Some(&expected)) {
        Ok(()) => None,
        // The loader's own sentence is carried rather than paraphrased. It
        // already names the field that did not match and ends in a runnable
        // `nestweaver index --repo <path> --force`, and a paraphrase here is
        // how three front ends start describing the same file three different
        // ways again. Build-tree paths inside that sentence are redacted
        // (nw-285): a corrupt graph can trip an lbug `__FILE__` assertion
        // while loading the sidecar, and that warning is printed before
        // `into_diagnostic` ever runs.
        Err(error) => Some(ranking_sidecar_refusal(&pr_path, &error)),
    }
}

fn ranking_sidecar_refusal(pr_path: &Path, error: &impl std::fmt::Display) -> String {
    format!(
        "ranking sidecar {} was not loaded, so ranks are recomputed from \
         the graph and the sidecar stays stale: {}",
        pr_path.display(),
        nestweaver_store::redact_build_paths(&error.to_string()),
    )
}

/// Run the brain server on stdio until the client closes stdin or sends
/// no more lines. Returns Ok on clean shutdown; errors only on truly
/// unrecoverable conditions (the database failing to open, etc.). Per-call
/// errors are wrapped as MCP tool errors and the loop continues.
pub fn run_stdio_server(
    db_path: &Path,
    allow_add_sources: bool,
    lite: bool,
    track_interactions: bool,
    config_path: Option<&Path>,
) -> Result<(), anyhow::Error> {
    // Explicit configuration is an assertion. Validate it before opening the
    // graph or emitting any protocol frame; falling back to compiled defaults
    // can silently change identity, authorization, ranking, and limits.
    let explicit_config = config_path
        .map(|path| {
            let canonical = std::fs::canonicalize(path)
                .with_context(|| format!("canonicalize --config {}", path.display()))?;
            let display = canonical
                .to_str()
                .ok_or_else(|| {
                    anyhow::anyhow!("--config path is not valid UTF-8: {}", canonical.display())
                })?
                .to_string();
            let config = nestweaver_engine::InstanceConfig::from_file(&canonical)
                .with_context(|| format!("load --config {display}"))?;
            Ok::<_, anyhow::Error>((config, display))
        })
        .transpose()
        .map_err(abort_stdio_before_session)?;

    let store = open_direct_read_only_store(db_path).map_err(abort_stdio_before_session)?;
    // Pre-load the PageRank sidecar if present — same behaviour as the CLI.
    //
    // nw-391: and disclose a refusal. stderr is the only channel available
    // here that is not the MCP wire — stdout carries JSON-RPC frames and
    // NOTHING else may go there (see the module header), and this runs before
    // any request exists to attach a notification to. `tracing` is configured
    // by the caller to write to stderr, which is where an MCP client shows
    // server diagnostics.
    if let Some(disclosure) = warm_pagerank_from_sidecar(&store, db_path) {
        tracing::warn!("{disclosure}");
    }

    // Load interaction memory scores so PPR can apply a small bias toward
    // frequently-accessed nodes.
    if let Some(scores) = nestweaver_engine::load_interaction_scores(db_path) {
        store.load_interaction_cache(scores);
    }

    // nw-234: and the git-activity sidecar, which this path also skipped. The
    // comment above the PageRank load says "same behaviour as the CLI" — it was
    // not: the CLI loads three sidecars and this loaded two, so
    // `--with-git-activity` had no effect on anything an agent asked for.
    let ga_path = nestweaver_engine::sidecar_path(db_path, ".gitactivity.json");
    if let Err(error) = store.load_git_activity_sidecar(&ga_path) {
        tracing::debug!(error = %error, "git-activity sidecar not loaded; ranking stays neutral");
    }

    // Open the Tantivy index sidecar in read-only mode. The MCP server
    // only searches — it never writes to the index. Reader-only mode
    // avoids contending for the writer lock with a running brain watcher.
    let tantivy_path = tantivy_sidecar_path(db_path);
    let tantivy = match TantivyIndex::open_reader_only(&tantivy_path) {
        Ok(idx) => {
            tracing::info!(
                docs = idx.doc_count(),
                path = %tantivy_path.display(),
                "Tantivy index open (reader-only)"
            );
            Some(idx)
        }
        Err(e) => {
            tracing::warn!(
                error = %e,
                "could not open Tantivy index — brain_search will use substring fallback"
            );
            None
        }
    };

    // Make the DB path available to tool handlers that need to spawn
    // additional indexer invocations against the same DB.  Canonicalize
    // so that sidecar lookups (extensions, summaries, clusters) always
    // resolve to the correct location regardless of CWD changes.
    let canonical_db = std::fs::canonicalize(db_path).unwrap_or_else(|_| db_path.to_path_buf());
    tools::set_current_db_path(canonical_db);
    tools::set_allow_add_sources(allow_add_sources);
    tools::set_lite_mode(lite);
    tools::set_direct_read_only(true);

    // Load instance config so tools can read [limits], [response], [ranking], etc.
    // Try explicit --config path first, then auto-discover instance.toml next to the DB.
    let (instance_cfg, cfg_source) = if let Some((config, source)) = explicit_config {
        (Some(config), Some(source))
    } else {
        let sibling = db_path.parent().map(|d| d.join("instance.toml"));
        // A MISSING sibling is normal and stays silent. A sibling that exists
        // and fails to parse is an operator error and must not be.
        //
        // `.ok()` used to swallow both. That was survivable while unknown keys
        // were merely dropped: one typo cost you that key. With
        // `deny_unknown_fields` a single typo fails the WHOLE file, so every
        // setting — ranking priors, response tuning, cache sizing, the
        // configured result limit — silently reverted to defaults with nothing
        // logged anywhere. The explicit `--config` path fails loudly; this one
        // did not, so the strictness landed hardest exactly where it was
        // invisible.
        match sibling.as_deref() {
            Some(path)
                if match std::fs::symlink_metadata(path) {
                    Ok(_) => true,
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
                    Err(e) => {
                        return Err(abort_stdio_before_session(anyhow::anyhow!(
                            "cannot inspect discovered config {}: {e}",
                            path.display()
                        )));
                    }
                } =>
            {
                match nestweaver_engine::InstanceConfig::from_file(path) {
                    Ok(config) => (Some(config), Some(path.display().to_string())),
                    Err(error) => {
                        return Err(abort_stdio_before_session(anyhow::anyhow!(
                            "invalid discovered instance config {}: {error:#}",
                            path.display()
                        )));
                    }
                }
            }
            _ => (None, None),
        }
    };
    if let Some(cfg) = instance_cfg {
        tracing::info!(
            config = cfg_source.as_deref().unwrap_or("?"),
            limits.default_result_limit = cfg.limits.default_result_limit,
            "loaded instance config"
        );
        if cfg.cache.max_size_mb > 0 {
            tools::set_cache_max_size_mb(cfg.cache.max_size_mb);
        }
        tools::set_current_instance_config(Some(std::sync::Arc::new(cfg)));
    }

    let tracker: Option<nestweaver_engine::InteractionTracker> = if track_interactions {
        Some(nestweaver_engine::InteractionTracker::new(db_path))
    } else {
        None
    };

    tracing::info!(
        path = %db_path.display(),
        track_interactions,
        "brain MCP server ready on stdio"
    );

    let mut gate = session::InitGate::new();
    let result = session::run_stdio(|req, cancel| {
        gate.run(req, || {
            frame_value(dispatch_method_cancellable(
                &store,
                tantivy.as_ref(),
                req,
                tracker.as_ref(),
                Some(cancel),
            ))
        })
    });
    if let Some(tracker) = &tracker {
        maybe_record_terminal_success(tracker);
        if let Err(error) = tracker.flush() {
            tracing::warn!("failed to flush interaction tracker: {error}");
        }
    }
    tools::flush_response_cache();
    result
}

/// Run the brain server in daemon proxy mode: instead of opening the DB
/// directly, all tool calls are forwarded to the daemon via gRPC. The
/// `tools/list`, `initialize`, and `ping` methods are handled locally.
///
/// The caller must provide a connected `DaemonGrpcClient` (the inner tonic
/// client from `nestweaver_client::DaemonClient::inner_mut()`) and a tokio
/// `Runtime`. This avoids a dependency cycle: the MCP crate does not depend
/// on `nestweaver-client` (which depends on `nestweaver-daemon` which
/// depends on this crate).
#[cfg(feature = "daemon")]
pub fn run_stdio_server_daemon(
    mut grpc_client: tools::DaemonGrpcClient,
    rt: tokio::runtime::Runtime,
    lite: bool,
    track_interactions: bool,
    db_path: &std::path::Path,
) -> Result<(), anyhow::Error> {
    tools::set_lite_mode(lite);
    tools::set_stdio_daemon_db(db_path);
    // nw-730. Kept alive for the session so an idle timeout cannot reap the
    // daemon between tool calls. Dropped when this function returns.
    let _heartbeat = tools::spawn_mcp_daemon_heartbeat(db_path);

    let tracker: Option<nestweaver_engine::InteractionTracker> = if track_interactions {
        Some(nestweaver_engine::InteractionTracker::new(db_path))
    } else {
        None
    };

    // nw-1013: a read-only snapshot replica refuses every mutating tool, so
    // the catalogue must not offer them. Asked once: a replica stays one.
    let read_only = daemon_serves_read_only_replica(&mut grpc_client, &rt);

    tracing::info!(
        track_interactions,
        read_only,
        "brain MCP server ready on stdio (daemon proxy mode)"
    );

    let mut gate = session::InitGate::new();
    let result = session::run_stdio(|req, cancel| {
        gate.run(req, || {
            frame_value(dispatch_method_daemon_cancellable(
                &mut grpc_client,
                &rt,
                read_only,
                req,
                tracker.as_ref(),
                Some(cancel),
            ))
        })
    });
    if let Some(tracker) = &tracker {
        maybe_record_terminal_success(tracker);
        if let Err(error) = tracker.flush() {
            tracing::warn!("failed to flush interaction tracker: {error}");
        }
    }
    result
}

/// How long the one-time read-only probe waits for the daemon's health reply.
#[cfg(feature = "daemon")]
const READ_ONLY_PROBE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// nw-1013. Ask a connected daemon whether it serves a read-only snapshot
/// replica, so a stdio session can leave the mutating tools out of
/// `tools/list` the way HTTP MCP already does.
///
/// Reads the health reply's `read_only` field. An older daemon omits it and a
/// failed or slow probe proves nothing, so both read as writable: the
/// catalogue then lists every tool and a replica still refuses each mutating
/// call itself. This only narrows what is advertised, never what is allowed.
#[cfg(feature = "daemon")]
pub fn daemon_serves_read_only_replica(
    client: &mut tools::DaemonGrpcClient,
    rt: &tokio::runtime::Runtime,
) -> bool {
    // The timer must be created inside the runtime, so build it in the
    // future rather than before `block_on`.
    let reply = rt.block_on(async {
        tokio::time::timeout(
            READ_ONLY_PROBE_TIMEOUT,
            client.health_check(nestweaver_proto::HealthCheckRequest {}),
        )
        .await
    });
    match reply {
        Ok(Ok(health)) => health.into_inner().serves_read_only_replica(),
        Ok(Err(status)) => {
            tracing::warn!(
                error = %status.message(),
                "daemon health probe failed; listing every tool"
            );
            false
        }
        Err(_) => {
            tracing::warn!("daemon health probe timed out; listing every tool");
            false
        }
    }
}

#[cfg(feature = "daemon")]
fn dispatch_method_daemon_cancellable(
    client: &mut tools::DaemonGrpcClient,
    rt: &tokio::runtime::Runtime,
    read_only: bool,
    req: &protocol::Request,
    tracker: Option<&nestweaver_engine::InteractionTracker>,
    cancel: Option<&session::CancelFlag>,
) -> Frame {
    let id = req.id.clone().unwrap_or(Value::Null);
    if let Err(message) = protocol::validate_method_params(req) {
        return Frame::Error(error(id, error_code::INVALID_PARAMS, message));
    }
    match req.method.as_str() {
        "initialize" => Frame::Success(success(
            id,
            json!({
                "protocolVersion": PROTOCOL_VERSION,
                "capabilities": {
                    "tools": {}
                },
                "serverInfo": {
                    "name": SERVER_NAME,
                    "version": SERVER_VERSION,
                },
                "instructions": SERVER_INSTRUCTIONS
            }),
        )),

        "notifications/initialized" | "initialized" => Frame::Success(success(id, Value::Null)),

        "tools/list" => {
            let lite = tools::is_lite_mode();
            let cursor = req
                .params
                .as_ref()
                .and_then(|params| params.get("cursor"))
                .and_then(Value::as_str);
            match tools::tool_list_page(lite, read_only, cursor) {
                Ok(page) => Frame::Success(success(id, page)),
                Err(message) => Frame::Error(error(id, error_code::INVALID_PARAMS, message)),
            }
        }

        "tools/call" => {
            let params = req.params.as_ref().unwrap_or(&Value::Null);
            let Some(name) = params.get("name").and_then(Value::as_str) else {
                return Frame::Error(error(
                    id,
                    error_code::INVALID_PARAMS,
                    "tools/call: 'name' is required",
                ));
            };
            let arguments = params.get("arguments");
            if let Some(arguments) = arguments
                && let Err(error) = tools::validate_brain_search_query_argument(name, arguments)
            {
                let error = tools::enforce_tool_allowed(name)
                    .err()
                    .unwrap_or_else(|| error.into());
                return Frame::Success(success(id, tools::wrap_tool_failure(name, &error)));
            }
            let arguments = arguments
                .cloned()
                .unwrap_or(Value::Object(serde_json::Map::new()));

            // Isolate a panicking tool so one bad call can't unwind the stdio
            // read loop and kill the session (mirrors the HTTP path).
            // A session outlives many requests: restart the crash-attribution clock.
            nestweaver_store::daemon_exit::note_request_start();
            let _delivery =
                tools::scoped_tool_delivery(nestweaver_schema::ToolDeliveryProfile::BoundedMcp);
            let dispatched = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                tools::dispatch_via_daemon_cancellable(client, rt, name, arguments.clone(), cancel)
            }));
            match dispatched {
                Ok(Ok(result)) => {
                    if let Some(tracker) = tracker {
                        record_interaction(tracker, name, &arguments, &result);
                    }
                    Frame::Success(success(id, tools::wrap_tool_result(result)))
                }
                Ok(Err(e)) => Frame::Success(success(id, tools::wrap_tool_failure(name, &e))),
                Err(_) => Frame::Success(success(
                    id,
                    tools::wrap_tool_error(&format!("tool '{name}' panicked")),
                )),
            }
        }

        "ping" => Frame::Success(success(id, json!({}))),

        other => Frame::Error(error(
            id,
            error_code::METHOD_NOT_FOUND,
            crate::tools::method_not_implemented_message(other),
        )),
    }
}

fn frame_value(frame: Frame) -> Value {
    match frame {
        Frame::Success(response) => {
            serde_json::to_value(response).expect("response contains only JSON values")
        }
        Frame::Error(response) => {
            serde_json::to_value(response).expect("response contains only JSON values")
        }
    }
}

enum Frame {
    Success(Response),
    Error(ErrorResponse),
}

#[derive(Debug)]
pub struct StdoutWriteError(std::io::Error);

impl StdoutWriteError {
    pub fn kind(&self) -> std::io::ErrorKind {
        self.0.kind()
    }
}

impl std::fmt::Display for StdoutWriteError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "failed writing MCP response to stdout: {}",
            self.0
        )
    }
}

impl std::error::Error for StdoutWriteError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.0)
    }
}

/// Write a JSON-RPC 2.0 error frame to stdout before the stdio session starts.
///
/// MCP clients read stdout as the wire. A boot failure that only prints a
/// miette report on stderr leaves stdout empty and looks like a BrokenPipe.
pub fn write_stdio_boot_error(message: impl Into<String>) -> Result<(), StdoutWriteError> {
    write_stdio_boot_error_to(&mut std::io::stdout(), message)
}

fn write_stdio_boot_error_to(
    out: &mut impl Write,
    message: impl Into<String>,
) -> Result<(), StdoutWriteError> {
    let frame = error(Value::Null, error_code::INTERNAL_ERROR, message);
    let serialized = serde_json::to_string(&frame).expect("JSON-RPC error is valid JSON");
    write_stdout_frame(out, &serialized)
}

/// How long a boot failure waits for the client's first request before
/// exiting without a reply (nw-656 review M2).
pub const STDIO_BOOT_FAILURE_WAIT: std::time::Duration = std::time::Duration::from_secs(30);

/// Answer the client's first request with a JSON-RPC error carrying its `id`,
/// then return so the caller can exit.
///
/// nw-656: a boot failure that happens before the session exists (an invalid
/// `--config`) used to exit 1 with EMPTY stdout, so an MCP client saw the
/// process die with no reason it could show. Replying to the request the
/// client actually sent (normally `initialize`) with its own `id` is what a
/// client can match and surface. Notifications are skipped, an unparsable
/// line is answered with a `null` id, and a client that sends nothing before
/// closing stdin gets nothing: stdout stays clean. The wait is bounded by
/// [`STDIO_BOOT_FAILURE_WAIT`], so a client that never writes cannot hold the
/// failed process open; the caller prints the cause to stderr first.
pub fn answer_stdio_boot_failure(message: impl Into<String>) -> Result<(), StdoutWriteError> {
    answer_stdio_boot_failure_io(
        std::io::BufReader::new(std::io::stdin()),
        &mut std::io::stdout(),
        message,
        STDIO_BOOT_FAILURE_WAIT,
    )
}

fn answer_stdio_boot_failure_io(
    input: impl std::io::BufRead + Send + 'static,
    out: &mut impl Write,
    message: impl Into<String>,
    wait: std::time::Duration,
) -> Result<(), StdoutWriteError> {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut first = None;
        for line in input.lines() {
            let Ok(line) = line else { break };
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            match serde_json::from_str::<Value>(line) {
                Ok(value) => match value.get("id") {
                    Some(id) if !id.is_null() => {
                        first = Some(id.clone());
                        break;
                    }
                    // A notification expects no reply.
                    _ => continue,
                },
                Err(_) => {
                    first = Some(Value::Null);
                    break;
                }
            }
        }
        let _ = tx.send(first);
    });
    let Ok(Some(id)) = rx.recv_timeout(wait) else {
        return Ok(());
    };
    let frame = error(id, error_code::INTERNAL_ERROR, message);
    let serialized = serde_json::to_string(&frame).expect("JSON-RPC error is valid JSON");
    write_stdout_frame(out, &serialized)
}

fn abort_stdio_before_session(error: anyhow::Error) -> anyhow::Error {
    let _ = write_stdio_boot_error(format!("{error:#}"));
    error
}

/// nw-363. Every outbound JSON-RPC frame passes through here, and it is the
/// only place that can hold this property.
///
/// U+2028 and U+2029 are STRICTLY LEGAL in RFC 8259 and `serde_json` does not
/// escape them, so the raw bytes `E2 80 A8` land on stdout. "Legal" is not the
/// relevant bar for this surface: the framing below is newline-delimited, and a
/// consumer that frames by splitting on LINE SEPARATORS rather than by parsing
/// will cut a message in half — and a pre-ES2019 JS engine cannot put either
/// codepoint in a string literal at all. That is exactly the population of
/// naive clients an MCP stdio surface attracts. The reference vault carries two
/// U+2028 occurrences in one note today.
///
/// The escape is safe by construction, not by hope. It runs on ALREADY
/// SERIALISED JSON, where neither codepoint is structural: it can only appear
/// as a literal content character inside a string, and an occurrence that
/// `serde_json` had already escaped is six ASCII bytes containing no `E2 80 A8`.
/// So a blind replace cannot break syntax and cannot double-escape. It DOES
/// change the byte length, which is why the newline framing matters — under a
/// `Content-Length` transport the header would have to be computed after this,
/// and there is no header here.
///
/// The counterweight is the load-bearing half and is pinned by test: this is a
/// REPRESENTATION change and must never be a CONTENT change. A real parser must
/// get the original codepoints back, byte for byte.
///
/// Scope, stated so the next round does not discover it: the CLI's `--json`
/// output and the daemon's gRPC JSON are SEPARATE surfaces and are not covered.
/// Widening is a decision, not an oversight.
fn write_stdout_frame(out: &mut impl Write, serialized: &str) -> Result<(), StdoutWriteError> {
    let escaped = if serialized.contains('\u{2028}') || serialized.contains('\u{2029}') {
        serialized
            .replace('\u{2028}', "\\u2028")
            .replace('\u{2029}', "\\u2029")
    } else {
        serialized.to_string()
    };
    out.write_all(escaped.as_bytes())
        .map_err(StdoutWriteError)?;
    out.write_all(b"\n").map_err(StdoutWriteError)?;
    out.flush().map_err(StdoutWriteError)
}

#[cfg(test)]
fn dispatch_method(
    store: &GraphStore,
    tantivy: Option<&TantivyIndex>,
    req: &protocol::Request,
    tracker: Option<&nestweaver_engine::InteractionTracker>,
) -> Frame {
    dispatch_method_cancellable(store, tantivy, req, tracker, None)
}

fn dispatch_method_cancellable(
    store: &GraphStore,
    tantivy: Option<&TantivyIndex>,
    req: &protocol::Request,
    tracker: Option<&nestweaver_engine::InteractionTracker>,
    cancel: Option<&session::CancelFlag>,
) -> Frame {
    let id = req.id.clone().unwrap_or(Value::Null);
    if let Err(message) = protocol::validate_method_params(req) {
        return Frame::Error(error(id, error_code::INVALID_PARAMS, message));
    }
    match req.method.as_str() {
        "initialize" => Frame::Success(success(
            id,
            json!({
                "protocolVersion": PROTOCOL_VERSION,
                "capabilities": {
                    "tools": {}
                },
                "serverInfo": {
                    "name": SERVER_NAME,
                    "version": SERVER_VERSION,
                },
                "instructions": SERVER_INSTRUCTIONS
            }),
        )),

        "notifications/initialized" | "initialized" => {
            // Notification — never reaches a sent frame, but we still need
            // to return SOMETHING. Caller filters notifications above.
            Frame::Success(success(id, Value::Null))
        }

        "tools/list" => {
            let lite = tools::is_lite_mode();
            let cursor = req
                .params
                .as_ref()
                .and_then(|params| params.get("cursor"))
                .and_then(Value::as_str);
            match tools::tool_list_page(lite, false, cursor) {
                Ok(page) => Frame::Success(success(id, page)),
                Err(message) => Frame::Error(error(id, error_code::INVALID_PARAMS, message)),
            }
        }

        "tools/call" => {
            let params = req.params.as_ref().unwrap_or(&Value::Null);
            let Some(name) = params.get("name").and_then(Value::as_str) else {
                return Frame::Error(error(
                    id,
                    error_code::INVALID_PARAMS,
                    "tools/call: 'name' is required",
                ));
            };
            let arguments = params.get("arguments");
            if let Some(arguments) = arguments
                && let Err(error) = tools::validate_brain_search_query_argument(name, arguments)
            {
                let error = tools::enforce_tool_allowed(name)
                    .err()
                    .unwrap_or_else(|| error.into());
                return Frame::Success(success(id, tools::wrap_tool_failure(name, &error)));
            }
            let arguments = arguments
                .cloned()
                .unwrap_or(Value::Object(serde_json::Map::new()));

            // The stdio MCP server runs outside daemon context and has no
            // access to the lazily-loaded embedding model. Semantic search
            // falls back to keyword-only when embed_model is None.
            //
            // Isolate a panicking tool: catch_unwind so one bad call returns an
            // error result for THIS request instead of unwinding the stdio read
            // loop and killing the whole session (mirrors the HTTP path, which
            // maps a dispatch panic to an isError result via spawn_blocking).
            let _delivery =
                tools::scoped_tool_delivery(nestweaver_schema::ToolDeliveryProfile::BoundedMcp);
            let dispatched = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                tools::dispatch_cancellable(
                    store,
                    tantivy,
                    name,
                    arguments.clone(),
                    None,
                    cancel,
                    None,
                )
            }));
            match dispatched {
                Ok(Ok(result)) => {
                    if let Some(tracker) = tracker {
                        record_interaction(tracker, name, &arguments, &result);
                    }
                    Frame::Success(success(id, tools::wrap_tool_result(result)))
                }
                Ok(Err(e)) => {
                    // Tool errors come back inside the result envelope with
                    // isError=true — not as JSON-RPC errors — so the client
                    // can surface them to Claude rather than aborting the
                    // call sequence.
                    Frame::Success(success(id, tools::wrap_tool_failure(name, &e)))
                }
                Err(_) => Frame::Success(success(
                    id,
                    tools::wrap_tool_error(&format!("tool '{name}' panicked")),
                )),
            }
        }

        "ping" => Frame::Success(success(id, json!({}))),

        // Methods we don't implement (e.g. resources/list, prompts/list)
        // return method-not-found per JSON-RPC convention.
        other => Frame::Error(error(
            id,
            error_code::METHOD_NOT_FOUND,
            crate::tools::method_not_implemented_message(other),
        )),
    }
}

// ── interaction telemetry helpers ──────────────────────────────────────────

/// Tool names that count as "the agent is still searching". If the last
/// recorded tool call was one of these, we do NOT record a terminal-success
/// signal at shutdown — the agent was still looking when the session ended.
const SEARCH_TOOLS: &[&str] = &["brain_search", "brain_context", "project_context"];

/// Best-effort, shutdown-time heuristic: record a [`TerminalSuccess`] event
/// for the UIDs most recently surfaced this session, *unless* the agent's
/// last tool call was itself a search (which means it had not yet found what
/// it needed). Called at clean stdin-EOF shutdown.
///
/// This is intentionally simple and conservative:
/// - No last tool recorded → nothing happened, skip.
/// - Last tool was a search → agent was still looking, skip.
/// - Otherwise → reinforce the last surfaced UIDs the agent then used (a
///   follow-up access); results that were only shown are not reinforced.
///
/// `record_terminal_success` no-ops on an empty UID list, so this is safe
/// even when nothing was ever surfaced.
///
/// [`TerminalSuccess`]: nestweaver_engine::EventType::TerminalSuccess
fn maybe_record_terminal_success(tracker: &nestweaver_engine::InteractionTracker) {
    let last_tool = match tracker.last_tool_name() {
        Some(t) => t,
        None => return, // nothing happened this session
    };
    if SEARCH_TOOLS.contains(&last_tool.as_str()) {
        // Agent's last action was a search — it was still looking, so we do
        // not treat the session as a successful terminal retrieval.
        return;
    }
    // B3 review: only the surfaced results the agent then USED (followed
    // up). Reinforcing everything the last query showed gave shown-only
    // results the session floor that `record_query` withholds from them.
    let used = tracker.last_used_uids();
    tracker.record_terminal_success(&used);
}

/// Classify the tool call and record an appropriate interaction event.
fn record_interaction(
    tracker: &nestweaver_engine::InteractionTracker,
    name: &str,
    arguments: &Value,
    result: &Value,
) {
    match name {
        "brain_context"
        | "brain_search"
        | "project_context"
        | "investigate"
        | "investigate_expand"
        | "investigate_hydrate" => {
            let seeds = seed_node_uids(arguments, result);
            let results = extract_result_uids(result);
            tracker.record_query(name, &seeds, &results);
        }
        "note_get" | "backlinks" | "get_summary" | "read_symbols" | "hub_nodes"
        | "bridge_nodes" | "clusters" => {
            // Same property as `seed_node_uids`: `uid` here is also raw request
            // text. `backlinks` even accepts a `title` instead, so a caller can
            // put anything in this field.
            if let Some(uid) = arguments.get("uid").and_then(|v| v.as_str())
                && nestweaver_schema::uid::is_node_uid(uid)
            {
                tracker.record_access(name, uid);
            }
        }
        "brain_impact" | "blast_radius" | "affected_tests" | "dead_code" | "flow_trace" => {
            let seeds = seed_node_uids(arguments, result);
            tracker.record_impact(name, &seeds);
        }
        _ => {}
    }
}

/// The node UIDs a call actually seeded, for interaction accounting.
///
/// Prefers what the TOOL resolved (`result["seeds"][].uid`) over what the
/// caller asked for, and otherwise keeps only request seeds that could name a
/// node at all.
///
/// `record_interaction` sits outside the tool boundary, at the JSON-RPC
/// dispatch site, where only the unvalidated request and the serialised
/// response are in scope — so it reconstructed "what the agent asked for" from
/// the wire and used each raw string verbatim as a `node_scores` key. Note the
/// asymmetry it introduced inside a single match arm: results already went
/// through `extract_result_uids`, which reads real UIDs off the response.
///
/// Two consequences, both live (nw-296):
///   * `query_seed_count` carries the heaviest interaction weight and is the
///     only signal meaning "the agent deliberately chose this node". It had
///     never once been applied to a real node, so interaction bias ran on the
///     weak passive counters alone — degraded by OMISSION, not by phantoms
///     outranking anything (a non-UID key is never visited by the PPR loops,
///     which iterate the graph's own uids).
///   * The sidecar accumulated unbounded caller-controlled keys (1 MB observed)
///     in a store with no selective delete (nw-313).
///
/// The resolved-seed half only applies when the response carries the resolution
/// — `resp["seeds"]` is emitted on `include_seeds: true`, and its `uid` is
/// omitted in concise mode. On a default call the filter is what runs, which is
/// still strictly better than recording the request: a caller that seeded a
/// real UID gets its credit, and a caller that seeded a title gets nothing
/// instead of a phantom.
fn seed_node_uids(arguments: &Value, result: &Value) -> Vec<String> {
    if let Some(seeds) = result.get("seeds").and_then(|s| s.as_array()) {
        let resolved: Vec<String> = seeds
            .iter()
            .filter_map(|s| s.get("uid").and_then(|u| u.as_str()))
            .filter(|uid| nestweaver_schema::uid::is_node_uid(uid))
            .map(String::from)
            .collect();
        if !resolved.is_empty() {
            return resolved;
        }
    }
    extract_string_array(arguments, "seeds")
        .into_iter()
        .filter(|seed| nestweaver_schema::uid::is_node_uid(seed))
        .collect()
}

/// Extract a string array from a JSON object by key.
fn extract_string_array(args: &Value, key: &str) -> Vec<String> {
    args.get(key)
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(String::from))
                .collect()
        })
        .unwrap_or_default()
}

/// Try to extract UIDs from a tool result value.
///
/// The result is the raw structured JSON returned by `dispatch()` (before
/// `wrap_tool_result` wraps it). Different tools use different field names:
/// - `brain_context` / `project_context` → `connected[].uid`
/// - `brain_search` → `results[].uid`
fn extract_result_uids(result: &Value) -> Vec<String> {
    // brain_context / project_context: connected[].uid
    if let Some(connected) = result.get("connected").and_then(|c| c.as_array()) {
        let uids: Vec<String> = connected
            .iter()
            .filter_map(|n| n.get("uid").and_then(|u| u.as_str()).map(String::from))
            .collect();
        if !uids.is_empty() {
            return uids;
        }
    }
    // brain_search: results[].uid
    if let Some(results) = result.get("results").and_then(|r| r.as_array()) {
        return results
            .iter()
            .filter_map(|n| n.get("uid").and_then(|u| u.as_str()).map(String::from))
            .collect();
    }
    vec![]
}

// ── tests ──────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    /// 12.1.1 (O1): the server instructions name the lookup forms and the
    /// cut disclosures an agent cannot discover from the terse wire
    /// summaries, and stay short enough that a client truncating
    /// instructions at 2 KB keeps all of them.
    #[test]
    fn server_instructions_name_lookups_and_cut_disclosures() {
        for needle in [
            "path::name",
            "Class::method",
            "path::<module>",
            "did_you_mean",
            "body_truncated",
            "output_budget",
        ] {
            assert!(SERVER_INSTRUCTIONS.contains(needle), "{needle}");
        }
        assert!(
            SERVER_INSTRUCTIONS.len() <= 2048,
            "{} bytes",
            SERVER_INSTRUCTIONS.len()
        );
    }

    /// QA: the instructions told agents to seed `brain_context` with a FILE
    /// name (it does not expand paths), to filter `brain_search` (it takes no
    /// repo/tag/path filters), and that "the daemon handles re-indexing" (only
    /// a watcher does). Each claim must match what the tools accept.
    #[test]
    fn server_instructions_do_not_promise_what_the_tools_lack() {
        for wrong in [
            "symbol/file name",
            "the daemon handles re-indexing",
            "Filter with repos, tags, path_prefix, kinds",
        ] {
            assert!(!SERVER_INSTRUCTIONS.contains(wrong), "{wrong}");
        }
        for needle in ["code_context", "stale_check and follow its remedy"] {
            assert!(SERVER_INSTRUCTIONS.contains(needle), "{needle}");
        }
        let listed = tools::tool_list(false, false);
        let schema = |name: &str| {
            listed["tools"]
                .as_array()
                .and_then(|tools| tools.iter().find(|tool| tool["name"] == name))
                .cloned()
                .unwrap_or_else(|| panic!("{name} schema"))
        };
        let context = schema("brain_context");
        for filter in ["repos", "kinds", "tags", "path_prefix"] {
            assert!(
                context["inputSchema"]["properties"].get(filter).is_some(),
                "instructions name brain_context filter {filter} the schema lacks"
            );
        }
        let search = schema("brain_search");
        for filter in ["repos", "tags", "path_prefix"] {
            assert!(
                search["inputSchema"]["properties"].get(filter).is_none(),
                "brain_search gained {filter}; update SERVER_INSTRUCTIONS"
            );
        }
    }

    fn make_request(method: &str, id: u64, params: Value) -> protocol::Request {
        protocol::Request {
            jsonrpc: "2.0".to_string(),
            id: Some(json!(id)),
            method: method.to_string(),
            params: Some(params),
        }
    }

    #[test]
    fn initialize_returns_capabilities_and_server_info() {
        let store = GraphStore::in_memory().unwrap();
        let req = make_request(
            "initialize",
            1,
            json!({"protocolVersion":"2024-11-05","capabilities":{},"clientInfo":{"name":"test","version":"1"}}),
        );
        let frame = dispatch_method(&store, None, &req, None);
        match frame {
            Frame::Success(resp) => {
                assert_eq!(resp.id, json!(1));
                assert_eq!(resp.result["protocolVersion"], PROTOCOL_VERSION);
                assert!(resp.result["capabilities"]["tools"].is_object());
                assert_eq!(resp.result["serverInfo"]["name"], SERVER_NAME);
                assert!(resp.result["serverInfo"]["version"].is_string());
            }
            Frame::Error(e) => panic!("initialize should succeed: {}", e.error.message),
        }
    }

    /// nw-612: the real direct dispatcher behind the admission gate, over the
    /// in-memory stdio harness. The two stdio entry points wrap their
    /// dispatchers in the same `InitGate`.
    #[test]
    fn direct_dispatcher_refuses_tools_until_initialize() {
        #[derive(Clone)]
        struct Sink(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);
        impl std::io::Write for Sink {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(bytes);
                Ok(bytes.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let run = |lines: &[Value]| -> Vec<Value> {
            let store = GraphStore::in_memory().unwrap();
            let sink = Sink(Default::default());
            let input = lines.iter().map(|l| format!("{l}\n")).collect::<String>();
            let mut gate = session::InitGate::new();
            session::run_with_io(std::io::Cursor::new(input), sink.clone(), |req, cancel| {
                gate.run(req, || {
                    frame_value(dispatch_method_cancellable(
                        &store,
                        None,
                        req,
                        None,
                        Some(cancel),
                    ))
                })
            })
            .unwrap();
            let bytes = sink.0.lock().unwrap().clone();
            String::from_utf8(bytes)
                .unwrap()
                .lines()
                .map(|l| serde_json::from_str(l).unwrap())
                .collect()
        };
        let list = json!({"jsonrpc":"2.0","id":2,"method":"tools/list"});
        let status = json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"brain_status","arguments":{}}});
        let init = json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2024-11-05","capabilities":{},"clientInfo":{"name":"t","version":"1"}}});
        let notified = json!({"jsonrpc":"2.0","method":"notifications/initialized"});

        let frames = run(&[list.clone(), status.clone()]);
        assert_eq!(frames.len(), 2, "{frames:?}");
        assert_eq!(frames[0]["error"]["code"], -32600, "{frames:?}");
        assert_eq!(frames[1]["error"]["code"], -32600, "{frames:?}");

        let frames = run(&[init, notified, list, status]);
        assert_eq!(frames.len(), 3, "{frames:?}");
        assert!(frames[1]["result"]["tools"].is_array(), "{frames:?}");
        assert_eq!(frames[2]["result"]["isError"], false, "{frames:?}");
    }

    #[test]
    fn tools_list_returns_all_tools_in_bounded_intact_pages() {
        let store = GraphStore::in_memory().unwrap();
        let expected = tools::tool_list(false, false)["tools"]
            .as_array()
            .unwrap()
            .clone();
        let mut actual = Vec::new();
        let mut cursor = None;
        let mut cursors = std::collections::BTreeSet::new();
        for page in 0..100 {
            let params = cursor.as_ref().map_or(json!({}), |c| json!({"cursor":c}));
            let req = make_request("tools/list", page + 2, params);
            match dispatch_method(&store, None, &req, None) {
                Frame::Success(resp) => {
                    assert_eq!(resp.id, json!(page + 2));
                    let wire = serde_json::to_string(&resp.result)
                        .unwrap()
                        .replace('\u{2028}', "\\u2028")
                        .replace('\u{2029}', "\\u2029");
                    assert!(
                        wire.len() <= crate::output_budget::CATALOGUE_BYTES,
                        "catalogue page has {} bytes",
                        wire.len()
                    );
                    let listed = resp.result["tools"].as_array().expect("tools array");
                    assert_eq!(
                        listed.len(),
                        expected.len(),
                        "complete visible catalogue on first page"
                    );
                    actual.extend(listed.iter().cloned());
                    cursor = resp
                        .result
                        .get("nextCursor")
                        .and_then(Value::as_str)
                        .map(str::to_owned);
                    if let Some(next) = &cursor {
                        assert!(!listed.is_empty());
                        assert!(cursors.insert(next.clone()), "repeated cursor");
                    } else {
                        break;
                    }
                }
                Frame::Error(e) => panic!("tools/list should succeed: {}", e.error.message),
            }
        }
        assert_eq!(actual.len(), expected.len());
        for (wire, full) in actual.iter().zip(&expected) {
            tools::assert_wire_tool_contract(wire, full);
        }
        assert_eq!(actual.len(), 43);
    }

    #[test]
    fn tools_list_rejects_invalid_cursor_with_correlated_id() {
        let store = GraphStore::in_memory().unwrap();
        let req = make_request("tools/list", 77, json!({"cursor":"invalid-page"}));
        match dispatch_method(&store, None, &req, None) {
            Frame::Error(error) => {
                assert_eq!(error.id, json!(77));
                assert_eq!(error.error.code, error_code::INVALID_PARAMS);
            }
            Frame::Success(_) => panic!("invalid cursor must fail"),
        }
    }

    /// A gRPC daemon that answers only `HealthCheck`, with the given reply.
    /// Any other RPC is unimplemented, so a test that reaches one fails.
    #[cfg(feature = "daemon")]
    #[derive(Clone)]
    struct HealthOnlyDaemon(nestweaver_proto::HealthCheckResponse);

    #[cfg(feature = "daemon")]
    impl tonic::server::NamedService for HealthOnlyDaemon {
        const NAME: &'static str = "nestweaver.daemon.v1.NestWeaverDaemon";
    }

    #[cfg(feature = "daemon")]
    impl tower::Service<tonic::codegen::http::Request<tonic::body::Body>> for HealthOnlyDaemon {
        type Response = tonic::codegen::http::Response<tonic::body::Body>;
        type Error = std::convert::Infallible;
        type Future = std::pin::Pin<
            Box<dyn std::future::Future<Output = Result<Self::Response, Self::Error>> + Send>,
        >;
        fn poll_ready(
            &mut self,
            _: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Result<(), Self::Error>> {
            std::task::Poll::Ready(Ok(()))
        }
        fn call(
            &mut self,
            request: tonic::codegen::http::Request<tonic::body::Body>,
        ) -> Self::Future {
            struct Health(nestweaver_proto::HealthCheckResponse);
            impl tonic::server::UnaryService<nestweaver_proto::HealthCheckRequest> for Health {
                type Response = nestweaver_proto::HealthCheckResponse;
                type Future =
                    std::future::Ready<Result<tonic::Response<Self::Response>, tonic::Status>>;
                fn call(
                    &mut self,
                    _: tonic::Request<nestweaver_proto::HealthCheckRequest>,
                ) -> Self::Future {
                    std::future::ready(Ok(tonic::Response::new(self.0.clone())))
                }
            }
            let health = self.0.clone();
            Box::pin(async move {
                if request.uri().path() == "/nestweaver.daemon.v1.NestWeaverDaemon/HealthCheck" {
                    Ok(tonic::server::Grpc::new(tonic_prost::ProstCodec::default())
                        .unary(Health(health), request)
                        .await)
                } else {
                    Ok(tonic::Status::unimplemented(request.uri().path().to_string()).into_http())
                }
            })
        }
    }

    /// Serve `health` on a loopback port and return a client connected to it.
    #[cfg(feature = "daemon")]
    fn health_only_daemon(
        rt: &tokio::runtime::Runtime,
        health: nestweaver_proto::HealthCheckResponse,
    ) -> tools::DaemonGrpcClient {
        let listener = rt
            .block_on(tokio::net::TcpListener::bind("127.0.0.1:0"))
            .unwrap();
        let address = listener.local_addr().unwrap();
        let (sender, receiver) = tokio::sync::mpsc::channel(4);
        rt.spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                if sender.send(Ok::<_, std::io::Error>(stream)).await.is_err() {
                    break;
                }
            }
        });
        rt.spawn(
            tonic::transport::Server::builder()
                .add_service(HealthOnlyDaemon(health))
                .serve_with_incoming(tokio_stream::wrappers::ReceiverStream::new(receiver)),
        );
        let channel = rt
            .block_on(
                tonic::transport::Endpoint::from_shared(format!("http://{address}"))
                    .unwrap()
                    .connect(),
            )
            .unwrap();
        tools::DaemonGrpcClient::new(channel)
    }

    /// The tool names a daemon-proxy `tools/list` advertises, after the
    /// session's one-time read-only probe.
    #[cfg(feature = "daemon")]
    fn proxied_tool_names(health: nestweaver_proto::HealthCheckResponse) -> Vec<String> {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let mut client = health_only_daemon(&rt, health);
        let read_only = daemon_serves_read_only_replica(&mut client, &rt);
        let req = make_request("tools/list", 1, json!({}));
        match dispatch_method_daemon_cancellable(&mut client, &rt, read_only, &req, None, None) {
            Frame::Success(page) => {
                assert!(page.result.get("nextCursor").is_none(), "one page");
                page.result["tools"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|tool| tool["name"].as_str().unwrap().to_string())
                    .collect()
            }
            Frame::Error(error) => panic!("tools/list failed: {}", error.error.message),
        }
    }

    /// nw-1013: a stdio session proxying to a read-only snapshot replica must
    /// not offer the mutating tools the replica refuses at call time (HTTP MCP
    /// already hides them). A writable daemon, and an older daemon that sends
    /// no `read_only` field, keep the full catalogue.
    #[cfg(feature = "daemon")]
    #[test]
    fn daemon_proxy_tools_list_hides_mutating_tools_on_a_read_only_replica() {
        let replica = proxied_tool_names(nestweaver_proto::HealthCheckResponse {
            read_only: Some(true),
            ..Default::default()
        });
        for mutator in crate::http::MUTATING_TOOLS {
            assert!(
                !replica.iter().any(|name| name == mutator),
                "a replica proxy advertised {mutator}"
            );
        }
        assert!(replica.iter().any(|name| name == "brain_search"));
        assert_eq!(
            replica.len(),
            tools::tool_list(false, true)["tools"]
                .as_array()
                .unwrap()
                .len()
        );

        for health in [
            nestweaver_proto::HealthCheckResponse {
                read_only: Some(false),
                ..Default::default()
            },
            nestweaver_proto::HealthCheckResponse::default(),
        ] {
            let writable = proxied_tool_names(health);
            for mutator in crate::http::MUTATING_TOOLS {
                assert!(
                    writable.iter().any(|name| name == mutator),
                    "a writable proxy hid {mutator}"
                );
            }
            assert_eq!(
                writable.len(),
                replica.len() + crate::http::MUTATING_TOOLS.len()
            );
        }
    }

    /// nw-1013: a probe that cannot reach the daemon proves nothing, so the
    /// session falls back to the full catalogue instead of failing.
    #[cfg(feature = "daemon")]
    #[test]
    fn read_only_probe_of_an_unreachable_daemon_reads_as_writable() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let channel = {
            let _guard = rt.enter();
            tonic::transport::Endpoint::from_static("http://127.0.0.1:9").connect_lazy()
        };
        let mut client = tools::DaemonGrpcClient::new(channel);
        assert!(!daemon_serves_read_only_replica(&mut client, &rt));
    }

    #[test]
    fn tools_call_with_unknown_tool_returns_invalid_params() {
        let store = GraphStore::in_memory().unwrap();
        let req = make_request(
            "tools/call",
            3,
            json!({ "name": "no_such_tool", "arguments": {} }),
        );
        let frame = dispatch_method(&store, None, &req, None);
        // nw-576: an unknown tool is a protocol error (-32602), the same shape
        // as a missing name. Tool EXECUTION errors stay in-band isError results.
        match frame {
            Frame::Success(resp) => panic!("expected -32602, got result {}", resp.result),
            Frame::Error(e) => {
                assert_eq!(e.error.code, error_code::INVALID_PARAMS);
                assert_eq!(e.error.message, "Unknown tool: no_such_tool");
            }
        }
    }

    #[test]
    fn tools_call_with_invalid_arguments_returns_schema_error_envelope() {
        let store = GraphStore::in_memory().unwrap();
        let req = make_request(
            "tools/call",
            31,
            json!({ "name": "brain_search", "arguments": { "query": 42 } }),
        );

        match dispatch_method(&store, None, &req, None) {
            Frame::Success(resp) => {
                assert_eq!(resp.id, json!(31));
                assert_eq!(resp.result["isError"], json!(true));
                let result = resp.result.to_string();
                assert!(result.contains("invalid arguments for tool"), "{result}");
                assert!(result.contains("/query"), "{result}");
            }
            Frame::Error(e) => panic!(
                "invalid tool arguments must be an in-band MCP error, got {}",
                e.error.message
            ),
        }
    }

    #[test]
    fn unknown_method_returns_method_not_found() {
        let store = GraphStore::in_memory().unwrap();
        let req = make_request("not_a_real_method", 4, json!({}));
        let frame = dispatch_method(&store, None, &req, None);
        match frame {
            Frame::Error(e) => {
                assert_eq!(e.error.code, error_code::METHOD_NOT_FOUND);
            }
            Frame::Success(_) => panic!("expected method-not-found error"),
        }
    }

    #[test]
    fn brain_status_works_on_empty_store() {
        let store = GraphStore::in_memory().unwrap();
        let req = make_request(
            "tools/call",
            5,
            json!({ "name": "brain_status", "arguments": {} }),
        );
        let frame = dispatch_method(&store, None, &req, None);
        match frame {
            Frame::Success(resp) => {
                let structured = &resp.result["structuredContent"];
                assert_eq!(structured["notes"], json!(0));
                assert_eq!(structured["vault_count"], json!(0));
                assert_eq!(resp.result["isError"], json!(false));
                // Tantivy fields: no index passed → unavailable.
                assert_eq!(structured["tantivy_available"], json!(false));
                assert_eq!(structured["tantivy_doc_count"], json!(0));
            }
            Frame::Error(e) => panic!("brain_status should succeed: {}", e.error.message),
        }
    }

    #[test]
    fn batch_request_dispatch_round_trip() {
        // JSON-RPC 2.0 §6: a batch is an array of request objects. We
        // verify the same parse + dispatch pattern that run_stdio_server's
        // batch path uses — single line in, N responses out.
        let store = GraphStore::in_memory().unwrap();
        let batch_json = serde_json::json!([
            {
                "jsonrpc": "2.0",
                "id": 1,
                "method": "initialize",
                "params": {"protocolVersion":"2024-11-05","capabilities":{},"clientInfo":{"name":"test","version":"1"}}
            },
            {
                "jsonrpc": "2.0",
                "id": 2,
                "method": "tools/list"
            }
        ]);
        let arr = batch_json.as_array().expect("batch is an array");
        assert_eq!(arr.len(), 2, "batch should contain 2 requests");

        let mut responses: Vec<Value> = Vec::new();
        for item in arr {
            let req: protocol::Request = serde_json::from_value(item.clone()).unwrap();
            let outcome = dispatch_method(&store, None, &req, None);
            let val = match outcome {
                Frame::Success(r) => serde_json::to_value(r).unwrap(),
                Frame::Error(e) => serde_json::to_value(e).unwrap(),
            };
            responses.push(val);
        }
        assert_eq!(responses.len(), 2, "batch produces 2 responses");
        assert_eq!(responses[0]["id"], json!(1));
        assert_eq!(responses[1]["id"], json!(2));
        // Spot-check both are well-formed JSON-RPC responses.
        assert_eq!(responses[0]["jsonrpc"], json!("2.0"));
        assert!(responses[0].get("result").is_some());
        assert!(responses[1]["result"]["tools"].is_array());
    }

    #[test]
    fn batch_with_notification_omits_its_response() {
        // Per JSON-RPC 2.0 §6 / §4.1: notifications inside a batch do NOT
        // contribute responses. Our loop's notification short-circuit
        // implements this.
        let store = GraphStore::in_memory().unwrap();
        let mixed = serde_json::json!([
            {"jsonrpc": "2.0", "id": 7, "method": "initialize", "params": {"protocolVersion":"2024-11-05","capabilities":{},"clientInfo":{"name":"test","version":"1"}}},
            {"jsonrpc": "2.0",          "method": "notifications/initialized"}
        ]);
        let arr = mixed.as_array().unwrap();
        let mut responses: Vec<Value> = Vec::new();
        for item in arr {
            let req: protocol::Request = serde_json::from_value(item.clone()).unwrap();
            let is_notification = req.id.is_none();
            let outcome = dispatch_method(&store, None, &req, None);
            if is_notification {
                continue;
            }
            let val = match outcome {
                Frame::Success(r) => serde_json::to_value(r).unwrap(),
                Frame::Error(e) => serde_json::to_value(e).unwrap(),
            };
            responses.push(val);
        }
        assert_eq!(responses.len(), 1, "notification produces no response");
        assert_eq!(responses[0]["id"], json!(7));
    }

    #[test]
    fn brain_search_returns_empty_for_no_match() {
        let store = GraphStore::in_memory().unwrap();
        let req = make_request(
            "tools/call",
            6,
            json!({ "name": "brain_search", "arguments": { "query": "nope" } }),
        );
        let frame = dispatch_method(&store, None, &req, None);
        match frame {
            Frame::Success(resp) => {
                assert_eq!(resp.result["isError"], json!(false));
                assert_eq!(resp.result["structuredContent"]["total_matches"], json!(0));
            }
            Frame::Error(e) => panic!("brain_search should succeed: {}", e.error.message),
        }
    }

    #[test]
    fn brain_search_oversized_query_refuses_without_echoing_input() {
        let store = GraphStore::in_memory().unwrap();
        let query = format!("reject-this-input-{}", "x".repeat(200_000));
        let req = make_request(
            "tools/call",
            6,
            json!({"name": "brain_search", "arguments": {"query": query}}),
        );
        let Frame::Success(response) = dispatch_method(&store, None, &req, None) else {
            panic!("a tool argument refusal should use the in-band result");
        };
        assert_eq!(response.result["isError"], true);
        let wire = response.result.to_string();
        assert!(wire.contains("4096 Unicode scalar values"));
        assert!(wire.contains("16384 UTF-8 bytes"));
        assert!(!wire.contains("reject-this-input"));
        assert!(
            wire.len() < 1024,
            "bounded result, got {} bytes",
            wire.len()
        );
    }

    // ── interaction telemetry helper tests ────────────────────────────────

    #[test]
    fn extract_string_array_returns_strings() {
        let args = json!({ "seeds": ["a", "b", "c"] });
        let result = extract_string_array(&args, "seeds");
        assert_eq!(result, vec!["a", "b", "c"]);
    }

    #[test]
    fn extract_string_array_handles_missing_key() {
        let args = json!({});
        let result = extract_string_array(&args, "seeds");
        assert!(result.is_empty());
    }

    #[test]
    fn extract_string_array_handles_non_array() {
        let args = json!({ "seeds": "not_an_array" });
        let result = extract_string_array(&args, "seeds");
        assert!(result.is_empty());
    }

    #[test]
    fn extract_string_array_filters_non_strings() {
        let args = json!({ "seeds": ["a", 42, "b", null] });
        let result = extract_string_array(&args, "seeds");
        assert_eq!(result, vec!["a", "b"]);
    }

    #[test]
    fn extract_result_uids_from_brain_context_format() {
        let result = json!({
            "seeds_expanded": 1,
            "connected": [
                { "uid": "sym:repo:a:hash:1", "kind": "Symbol", "title": "foo" },
                { "uid": "note:vlt:b:hash:2", "kind": "Note", "title": "bar" },
            ],
            "tokens_used": 100,
        });
        let uids = extract_result_uids(&result);
        assert_eq!(uids, vec!["sym:repo:a:hash:1", "note:vlt:b:hash:2"]);
    }

    #[test]
    fn extract_result_uids_from_brain_search_format() {
        let result = json!({
            "query": "test",
            "engine": "bm25",
            "results": [
                { "uid": "note:vlt:x:hash:1", "kind": "note", "title": "Test" },
                { "uid": "note:vlt:x:hash:2", "kind": "note", "title": "Test2" },
            ],
            "total_matches": 2,
        });
        let uids = extract_result_uids(&result);
        assert_eq!(uids, vec!["note:vlt:x:hash:1", "note:vlt:x:hash:2"]);
    }

    #[test]
    fn extract_result_uids_returns_empty_for_unknown_format() {
        let result = json!({ "something_else": true });
        let uids = extract_result_uids(&result);
        assert!(uids.is_empty());
    }

    #[test]
    fn record_interaction_never_stores_a_raw_seed_string_as_a_node_key() {
        // nw-296: `extract_string_array(arguments, "seeds")` feeds the RAW
        // caller argument to record_query, which uses it verbatim as a
        // node_scores key. A title seed that the tool RESOLVED still lands as a
        // phantom, and the real node it resolved to gets no seed credit.
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("test.lbug");
        let tracker = nestweaver_engine::InteractionTracker::new(&db_path);

        let args = json!({ "seeds": ["Route All Write Operations Through Daemon RPC"] });
        let result = json!({
            "seeds": [{
                "uid": "note:vlt:v:abcd",
                "kind": "Note",
                "title": "Route All Write Operations Through Daemon RPC"
            }],
            "connected": [{ "uid": "sec:vlt:v:abcd:7", "kind": "Section", "title": "Body" }]
        });

        record_interaction(&tracker, "brain_context", &args, &result);
        tracker.flush().unwrap();

        assert!(
            nestweaver_engine::load_node_score(
                &db_path,
                "Route All Write Operations Through Daemon RPC"
            )
            .is_none(),
            "a raw seed string must never become an interaction key — it is not \
             a graph node and the store has no delete path (nw-313)"
        );

        let seeded = nestweaver_engine::load_node_score(&db_path, "note:vlt:v:abcd")
            .expect("the RESOLVED seed UID must receive the seed credit");
        assert_eq!(
            seeded.query_seed_count, 1,
            "query_seed_count is the heaviest interaction weight and has never \
             once landed on a real node"
        );
    }

    #[test]
    fn record_interaction_drops_an_oversized_seed_string() {
        // nw-296 / mcp.md:389 — a 1 MB `arguments.seeds[0]` was written into
        // the sidecar as a key. Unbounded and caller-controlled.
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("test.lbug");
        let tracker = nestweaver_engine::InteractionTracker::new(&db_path);

        let huge = "x".repeat(1_000_000);
        let args = json!({ "seeds": [huge.clone()] });
        let result = json!({ "connected": [{ "uid": "sym:a" }] });

        record_interaction(&tracker, "brain_context", &args, &result);
        tracker.flush().unwrap();

        assert!(
            nestweaver_engine::load_node_score(&db_path, &huge).is_none(),
            "an oversized caller-controlled string must never become a sidecar key"
        );
    }

    #[test]
    fn record_interaction_filters_non_uid_impact_seeds() {
        // The `brain_impact` arm takes the identical unresolved path.
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("test.lbug");
        let tracker = nestweaver_engine::InteractionTracker::new(&db_path);

        let args = json!({ "seeds": ["AuthService", "sym:repo:i:aabbccddeeff:aabbccddeeff:aabbccddeeff:12"] });
        let result = json!({ "target": "AuthService", "impact_nodes": [] });

        record_interaction(&tracker, "brain_impact", &args, &result);
        tracker.flush().unwrap();

        assert!(
            nestweaver_engine::load_node_score(&db_path, "AuthService").is_none(),
            "a raw symbol NAME is not a UID and must not become a key"
        );
        assert!(
            nestweaver_engine::load_node_score(
                &db_path,
                "sym:repo:i:aabbccddeeff:aabbccddeeff:aabbccddeeff:12"
            )
            .is_some(),
            "a genuine UID seed must still receive credit"
        );
    }

    #[test]
    fn record_interaction_records_query_for_brain_context() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("test.lbug");
        let tracker = nestweaver_engine::InteractionTracker::new(&db_path);

        // The seed is a raw TITLE, which is not a node UID. The event is still
        // recorded — the RESULT uids are real — but the title must not become a
        // key. Asserting only `pending_count == 1` is what let nw-296 look
        // covered while every seed credit landed on a phantom.
        let args = json!({ "seeds": ["AuthService"] });
        let result = json!({
            "connected": [
                { "uid": "sym:a", "kind": "Symbol", "title": "AuthService" }
            ]
        });

        record_interaction(&tracker, "brain_context", &args, &result);
        assert_eq!(tracker.pending_count(), 1);
        tracker.flush().unwrap();
        assert!(
            nestweaver_engine::load_node_score(&db_path, "AuthService").is_none(),
            "nw-296: an unresolvable raw seed must not be stored as a node key"
        );
        assert!(
            nestweaver_engine::load_node_score(&db_path, "sym:a").is_some(),
            "the result UIDs still earn their shown-credit"
        );
    }

    #[test]
    fn record_interaction_records_access_for_note_get() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("test.lbug");
        let tracker = nestweaver_engine::InteractionTracker::new(&db_path);

        let args = json!({ "uid": "note:vlt:x:hash:1" });
        let result = json!({ "uid": "note:vlt:x:hash:1", "title": "Test" });

        record_interaction(&tracker, "note_get", &args, &result);
        assert_eq!(tracker.pending_count(), 1);
    }

    #[test]
    fn record_interaction_records_impact_for_brain_impact() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("test.lbug");
        let tracker = nestweaver_engine::InteractionTracker::new(&db_path);

        let args = json!({ "seeds": ["sym:xyz"] });
        let result = json!({ "target": "sym:xyz", "impact_nodes": [] });

        record_interaction(&tracker, "brain_impact", &args, &result);
        assert_eq!(tracker.pending_count(), 1);
    }

    #[test]
    fn record_interaction_ignores_untracked_tools() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("test.lbug");
        let tracker = nestweaver_engine::InteractionTracker::new(&db_path);

        let args = json!({});
        let result = json!({});

        record_interaction(&tracker, "brain_status", &args, &result);
        assert_eq!(tracker.pending_count(), 0);
    }

    #[test]
    fn record_interaction_skips_access_when_no_uid() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("test.lbug");
        let tracker = nestweaver_engine::InteractionTracker::new(&db_path);

        // note_get called with title instead of uid — no uid to record.
        let args = json!({ "title": "My Note" });
        let result = json!({ "uid": "note:abc", "title": "My Note" });

        record_interaction(&tracker, "note_get", &args, &result);
        assert_eq!(tracker.pending_count(), 0);
    }

    #[test]
    fn terminal_success_recorded_when_last_call_was_not_search() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("test.lbug");
        let tracker = nestweaver_engine::InteractionTracker::new(&db_path);

        // Query surfaces a result, then the agent reads it (a non-search
        // tool) and stops — a successful terminal retrieval.
        record_interaction(
            &tracker,
            "brain_context",
            &json!({ "seeds": ["AuthService"] }),
            &json!({ "connected": [{ "uid": "sym:a", "kind": "Symbol" }] }),
        );
        record_interaction(
            &tracker,
            "note_get",
            &json!({ "uid": "sym:a" }),
            &json!({ "uid": "sym:a" }),
        );

        let before = tracker.pending_count();
        maybe_record_terminal_success(&tracker);
        assert_eq!(
            tracker.pending_count(),
            before + 1,
            "should record a terminal-success event"
        );
    }

    /// B3 review: terminal success reinforced every result the last query
    /// SHOWED, which gave shown-only noise the session floor through the
    /// back door. It now reinforces only the results the agent then used.
    #[test]
    fn terminal_success_reinforces_only_results_the_agent_used() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("test.lbug");
        let tracker = nestweaver_engine::InteractionTracker::new(&db_path);
        record_interaction(
            &tracker,
            "brain_context",
            &json!({ "seeds": ["AuthService"] }),
            &json!({ "connected": [
                { "uid": "sym:used", "kind": "Symbol" },
                { "uid": "sym:shown", "kind": "Symbol" }
            ] }),
        );
        record_interaction(
            &tracker,
            "read_symbols",
            &json!({ "uid": "sym:used" }),
            &json!({}),
        );
        maybe_record_terminal_success(&tracker);
        tracker.flush().unwrap();
        let score = |uid: &str| nestweaver_engine::interactions::load_node_score(&db_path, uid);
        assert!(score("sym:used").unwrap().distinct_sessions >= 1);
        assert_eq!(
            score("sym:shown").map_or(0, |s| s.distinct_sessions),
            0,
            "a shown-only result must not be reinforced"
        );

        // Nothing used: no terminal success at all.
        let tracker = nestweaver_engine::InteractionTracker::new(&db_path);
        record_interaction(
            &tracker,
            "brain_context",
            &json!({ "seeds": ["AuthService"] }),
            &json!({ "connected": [{ "uid": "sym:shown", "kind": "Symbol" }] }),
        );
        record_interaction(&tracker, "hub_nodes", &json!({}), &json!({}));
        let before = tracker.pending_count();
        maybe_record_terminal_success(&tracker);
        assert_eq!(tracker.pending_count(), before);
    }

    #[test]
    fn terminal_success_skipped_when_last_call_was_search() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("test.lbug");
        let tracker = nestweaver_engine::InteractionTracker::new(&db_path);

        // Agent's last action was a search — it was still looking.
        record_interaction(
            &tracker,
            "brain_search",
            &json!({ "query": "auth" }),
            &json!({ "results": [{ "uid": "sym:a", "kind": "Symbol" }] }),
        );

        let before = tracker.pending_count();
        maybe_record_terminal_success(&tracker);
        assert_eq!(
            tracker.pending_count(),
            before,
            "should NOT record terminal success after a search"
        );
    }

    #[test]
    fn terminal_success_skipped_when_no_activity() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("test.lbug");
        let tracker = nestweaver_engine::InteractionTracker::new(&db_path);
        maybe_record_terminal_success(&tracker);
        assert_eq!(tracker.pending_count(), 0);
    }

    #[test]
    fn boot_error_is_a_jsonrpc_error_frame() {
        let mut buf = Vec::new();
        write_stdio_boot_error_to(&mut buf, "database corruption (unreadable write-ahead log)")
            .unwrap();
        let frame: serde_json::Value =
            serde_json::from_str(std::str::from_utf8(&buf).unwrap().trim()).unwrap();
        assert_eq!(frame["jsonrpc"], "2.0");
        assert_eq!(frame["id"], serde_json::Value::Null);
        assert_eq!(frame["error"]["code"], -32603);
        assert!(
            frame["error"]["message"]
                .as_str()
                .unwrap()
                .contains("write-ahead")
        );
    }

    /// nw-656: the first REQUEST is answered with its own id; a preceding
    /// notification is not answered, and nothing follows the one reply.
    #[test]
    fn boot_failure_answers_the_first_request_by_id() {
        let input = concat!(
            "{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}\n",
            "{\"jsonrpc\":\"2.0\",\"id\":7,\"method\":\"initialize\"}\n",
            "{\"jsonrpc\":\"2.0\",\"id\":8,\"method\":\"tools/list\"}\n",
        );
        let mut buf = Vec::new();
        answer_stdio_boot_failure_io(
            std::io::Cursor::new(input.as_bytes().to_vec()),
            &mut buf,
            "loading --config bad.toml",
            STDIO_BOOT_FAILURE_WAIT,
        )
        .unwrap();
        let text = String::from_utf8(buf).unwrap();
        assert_eq!(text.lines().count(), 1, "{text}");
        let frame: serde_json::Value = serde_json::from_str(text.trim()).unwrap();
        assert_eq!(frame["id"], 7);
        assert_eq!(frame["error"]["code"], -32603);
        assert!(
            frame["error"]["message"]
                .as_str()
                .unwrap()
                .contains("bad.toml")
        );
    }

    /// Counterweight: a client that sends nothing gets nothing on stdout.
    #[test]
    fn boot_failure_with_no_request_writes_nothing() {
        let mut buf = Vec::new();
        answer_stdio_boot_failure_io(
            std::io::Cursor::new(Vec::new()),
            &mut buf,
            "boom",
            STDIO_BOOT_FAILURE_WAIT,
        )
        .unwrap();
        assert!(buf.is_empty());
    }

    /// nw-656 review (M2): a client that never writes cannot hold the failed
    /// process open; the wait ends at its bound with nothing on stdout.
    #[test]
    fn boot_failure_wait_is_bounded_when_the_client_never_writes() {
        struct Silent;
        impl std::io::Read for Silent {
            fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
                std::thread::sleep(std::time::Duration::from_secs(3600));
                Ok(0)
            }
        }
        let mut buf = Vec::new();
        let started = std::time::Instant::now();
        answer_stdio_boot_failure_io(
            std::io::BufReader::new(Silent),
            &mut buf,
            "boom",
            std::time::Duration::from_millis(200),
        )
        .unwrap();
        assert!(started.elapsed() < std::time::Duration::from_secs(5));
        assert!(buf.is_empty());
    }
}
#[test]
fn direct_stdio_explicit_config_fails_before_opening_the_graph() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("graph.lbug");
    let missing = dir.path().join("missing.toml");
    let error = run_stdio_server(&db, false, false, false, Some(&missing))
        .expect_err("missing explicit config must fail closed")
        .to_string();
    assert!(error.contains("canonicalize --config"), "{error}");
    assert!(!db.exists(), "config failure must precede graph creation");

    let malformed = dir.path().join("invalid.toml");
    std::fs::write(&malformed, "[instance\n").unwrap();
    let error = run_stdio_server(&db, false, false, false, Some(&malformed))
        .expect_err("malformed explicit config must fail closed")
        .to_string();
    assert!(error.contains("load --config"), "{error}");
    assert!(!db.exists(), "config failure must precede graph creation");
}

#[test]
fn direct_stdio_store_coexists_with_a_live_writer_without_taking_its_lock() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("graph.lbug");
    let writer = GraphStore::create(&db).expect("create live writer");

    let reader = open_direct_read_only_store(&db)
        .expect("direct MCP read-only store must coexist with the writer");

    drop(reader);
    drop(writer);
}

/// nw-363. U+2028 is STRICTLY LEGAL in RFC 8259 and still a hazard on a
/// newline-framed stdio transport: a consumer that frames JSON-RPC by splitting
/// on LINE SEPARATORS rather than by parsing will split a message in half, and
/// a pre-ES2019 JS engine cannot put it in a string literal at all — which is
/// exactly the population of naive clients an MCP surface attracts. One note in
/// the reference vault carries two of them.
#[cfg(test)]
mod line_separator_framing_tests {
    use super::*;

    #[test]
    fn line_separators_are_escaped_on_the_wire() {
        let frame = serde_json::to_string(&serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "result": { "text": "before\u{2028}after\u{2029}end" },
        }))
        .unwrap();
        assert!(
            frame.contains('\u{2028}'),
            "precondition: serde_json does NOT escape these, which is the whole \
             item — if this ever changes the fix below becomes a no-op and this \
             assertion is what says so"
        );

        let mut out: Vec<u8> = Vec::new();
        write_stdout_frame(&mut out, &frame).unwrap();

        assert!(
            !out.windows(3).any(|w| w == [0xE2, 0x80, 0xA8]),
            "raw U+2028 on the wire splits a naive line-framer's message in half"
        );
        assert!(!out.windows(3).any(|w| w == [0xE2, 0x80, 0xA9]));

        // The frame is still exactly ONE line: the escape must not itself
        // introduce a boundary, which would be the same bug wearing the fix.
        assert_eq!(out.iter().filter(|b| **b == b'\n').count(), 1);
        assert_eq!(out.last(), Some(&b'\n'));
    }

    /// The counterweight, and the one that matters: the escape is a
    /// REPRESENTATION change and must never be a CONTENT change. A real parser
    /// must see the original codepoints back, byte for byte.
    #[test]
    fn escaping_line_separators_is_byte_preserving_through_a_real_parser() {
        let original = "before\u{2028}after\u{2029}end";
        let frame = serde_json::to_string(&serde_json::json!({
            "jsonrpc": "2.0", "id": 1, "result": { "text": original },
        }))
        .unwrap();

        let mut out: Vec<u8> = Vec::new();
        write_stdout_frame(&mut out, &frame).unwrap();

        let line = std::str::from_utf8(&out).unwrap().trim_end_matches('\n');
        let parsed: serde_json::Value = serde_json::from_str(line).unwrap();
        assert_eq!(
            parsed["result"]["text"].as_str().unwrap(),
            original,
            "the escape must round-trip identically — a content change here \
             would be a worse bug than the one being fixed"
        );
    }

    /// And an already-escaped occurrence must not be escaped twice. The safety
    /// argument rests on this: the six ASCII characters of a `\u2028` escape
    /// contain no `E2 80 A8`, so the replace cannot see them.
    #[test]
    fn an_already_escaped_sequence_is_not_double_escaped() {
        // The literal six characters, as they would appear if some other
        // producer had escaped them itself.
        let frame = r#"{"jsonrpc":"2.0","id":1,"result":{"text":"a\u2028b"}}"#;
        let mut out: Vec<u8> = Vec::new();
        write_stdout_frame(&mut out, frame).unwrap();

        let line = std::str::from_utf8(&out).unwrap().trim_end_matches('\n');
        assert_eq!(line, frame, "an escaped sequence is left exactly as it was");
        let parsed: serde_json::Value = serde_json::from_str(line).unwrap();
        assert_eq!(parsed["result"]["text"].as_str().unwrap(), "a\u{2028}b");
    }
}

/// nw-391. The PageRank sidecar disclosure, and the counterweight that a VALID
/// sidecar still loads silently.
#[cfg(test)]
mod pagerank_sidecar_disclosure_tests {
    use nestweaver_schema::{EdgeType, ResolvedEdge, Symbol, SymbolKind, Visibility};
    use nestweaver_store::{GraphScope, GraphStore};

    use super::{ranking_sidecar_refusal, warm_pagerank_from_sidecar};

    fn symbol(uid: &str, name: &str) -> Symbol {
        Symbol {
            uid: uid.to_string(),
            name: name.to_string(),
            kind: SymbolKind::Function,
            repo_uid: "repo-1".to_string(),
            file_path: "src/lib.rs".to_string(),
            start_line: 1,
            end_line: 1,
            signature: format!("fn {name}()"),
            summary: None,
            content_hash: "hash".to_string(),
            embedding: None,
            pagerank_score: None,
            is_entry_point: false,
            entry_point_kind: None,
            visibility: Visibility::Inferred,
            type_info: None,
            framework_hint: None,
            canonical_id: None,
        }
    }

    fn calls(source: &str, target: &str) -> ResolvedEdge {
        ResolvedEdge {
            source_uid: source.to_string(),
            target_uid: target.to_string(),
            edge_type: EdgeType::Calls,
            confidence: 1.0,
            link_type: None,
            evidence: Vec::new(),
        }
    }

    /// A graph whose ranks are demonstrably NOT uniform, so "flat" is a
    /// detectable outcome rather than an assumption. `sink` is called by both
    /// of the others; `source` is called by nobody.
    fn seeded_store(db: &std::path::Path) -> GraphStore {
        let store = GraphStore::create(db).unwrap();
        for (uid, name) in [("A", "source"), ("B", "middle"), ("C", "sink")] {
            store.insert_symbol(&symbol(uid, name)).unwrap();
        }
        store.insert_edge(&calls("A", "B")).unwrap();
        store.insert_edge(&calls("B", "C")).unwrap();
        store.insert_edge(&calls("A", "C")).unwrap();
        store
    }

    fn spread(scores: &std::collections::HashMap<String, f64>) -> f64 {
        let max = scores.values().cloned().fold(f64::MIN, f64::max);
        let min = scores.values().cloned().fold(f64::MAX, f64::min);
        max - min
    }

    #[test]
    fn canonical_warmup_refuses_a_valid_code_only_artifact_and_refills_unified() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("graph.lbug");
        let sidecar = dir.path().join("graph.lbug.pagerank.json");
        let store = seeded_store(&db);
        store
            .compute_pagerank(0.85, 20, &GraphScope::code_only())
            .unwrap();
        store.save_pagerank_cache(&sidecar).unwrap();
        drop(store);
        let store = GraphStore::open(&db).unwrap();
        let warning = warm_pagerank_from_sidecar(&store, &db)
            .expect("a legacy canonical scope needs disclosure");
        assert!(warning.contains("fingerprint"), "{warning}");
        let scores = store.pagerank_scores().unwrap();
        assert_eq!(scores.len(), 3);
        assert_eq!(store.lazy_pagerank_computations(), 1);
        let envelope: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&sidecar).unwrap()).unwrap();
        assert_eq!(
            envelope["algorithm_fingerprint"],
            serde_json::json!(nestweaver_store::ranking::pagerank_algorithm_fingerprint(
                0.85,
                20,
                &GraphScope::unified()
            ))
        );
    }

    /// nw-391. The whole item in one test: a sidecar the loader REFUSES must
    /// not pass unremarked, and the ranks that come out must not be the flat
    /// 1/N the refusal used to leave behind.
    ///
    /// The tamper is `source_graph_generation`, which is the field a restored
    /// backup, a copied database and the 9.0.0 resolver-generation bump all
    /// change in the real world — the reason this is not an academic
    /// corruption case.
    #[test]
    fn a_generation_mismatched_sidecar_is_disclosed_and_does_not_yield_flat_ranks() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("graph.lbug");
        let sidecar = dir.path().join("graph.lbug.pagerank.json");

        let store = seeded_store(&db);
        store
            .compute_pagerank(0.85, 20, &GraphScope::unified())
            .unwrap();
        store.save_pagerank_cache(&sidecar).unwrap();
        drop(store);

        // COUNTERWEIGHT, and it runs FIRST so a disclosure that fires for every
        // sidecar cannot pass this test: the artifact just written is valid,
        // must load, and must say nothing at all.
        let store = GraphStore::open(&db).unwrap();
        assert_eq!(
            warm_pagerank_from_sidecar(&store, &db),
            None,
            "a valid sidecar must load silently — a warning on every open is \
             noise that trains the operator to ignore the real one"
        );
        let loaded = store.pagerank_scores().unwrap();
        assert!(
            spread(&loaded) > 1e-6,
            "the fixture must produce non-uniform ranks or the flat check below \
             asserts nothing: {loaded:?}"
        );
        drop(store);

        // Now the reported state: a well-formed envelope that does not match.
        let mut envelope: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&sidecar).unwrap()).unwrap();
        let generation = envelope["source_graph_generation"].as_u64().unwrap();
        envelope["source_graph_generation"] = serde_json::json!(generation + 7);
        std::fs::write(&sidecar, serde_json::to_vec_pretty(&envelope).unwrap()).unwrap();

        let store = GraphStore::open(&db).unwrap();
        let disclosure = warm_pagerank_from_sidecar(&store, &db)
            .expect("a refused sidecar must reach the caller, not `let _ =`");
        assert!(
            disclosure.contains("nestweaver index"),
            "the loader's own RUNNABLE remedy must survive the trip: {disclosure}"
        );
        assert!(
            disclosure.contains("generation"),
            "the disclosure must name what did not match: {disclosure}"
        );
        assert!(
            disclosure.contains("graph.lbug.pagerank.json"),
            "the disclosure must name the file it refused: {disclosure}"
        );

        // And the ranks themselves: 1/N for every symbol is the silent-wrong
        // -answer this item is about, and it is what the caller gets if the
        // refusal leaves an empty cache nobody refills.
        let after = store.pagerank_scores().unwrap();
        assert!(
            spread(&after) > 1e-6,
            "a refused sidecar collapsed ranking to uniform 1/N: {after:?}"
        );
    }

    /// The other two envelope fields nw-391 measured, checked because they fail
    /// at DIFFERENT validation stages — identity before the payload digest — and
    /// a fix that only reached one stage would look complete against a single
    /// tamper.
    #[test]
    fn a_foreign_brain_or_a_tampered_payload_is_disclosed_the_same_way() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("graph.lbug");
        let sidecar = dir.path().join("graph.lbug.pagerank.json");

        let store = seeded_store(&db);
        store
            .compute_pagerank(0.85, 20, &GraphScope::unified())
            .unwrap();
        store.save_pagerank_cache(&sidecar).unwrap();
        let valid = std::fs::read(&sidecar).unwrap();
        drop(store);

        for field in ["brain_uuid", "payload_blake3"] {
            let mut envelope: serde_json::Value = serde_json::from_slice(&valid).unwrap();
            // A well-FORMED value of the right shape, not garbage: an
            // unparseable file already behaved correctly before this fix.
            envelope[field] = serde_json::json!("00000000-0000-4000-8000-000000000000");
            std::fs::write(&sidecar, serde_json::to_vec_pretty(&envelope).unwrap()).unwrap();

            let store = GraphStore::open(&db).unwrap();
            assert!(
                warm_pagerank_from_sidecar(&store, &db).is_some(),
                "a mismatched `{field}` must be disclosed"
            );
            assert!(
                spread(&store.pagerank_scores().unwrap()) > 1e-6,
                "a mismatched `{field}` collapsed ranking to uniform 1/N"
            );
        }
    }

    /// nw-285. The ranking-sidecar disclosure is printed on stderr *before*
    /// `into_diagnostic` classifies the later query failure, so it is the
    /// message that must redact a cargo-registry `__FILE__` itself.
    #[test]
    fn ranking_sidecar_disclosure_redacts_engine_build_paths() {
        let error = nestweaver_store::StoreError::Query(
            "read publication identity: Query execution failed: Assertion failed in file \
             \"/home/runner/.cargo/registry/src/index.crates.io-1949cf8c6b5b557f/\
lbug-0.21.2/lbug-src/src/include/common/concurrent_vector.h\" on line 76: \
             index != nullptr"
                .to_string(),
        );
        let disclosure =
            ranking_sidecar_refusal(std::path::Path::new("/tmp/code.lbug.pagerank.json"), &error);
        assert!(
            !disclosure.contains(".cargo/registry"),
            "a dependency's build path reached the user: {disclosure}"
        );
        assert!(
            !disclosure.contains("/home/runner"),
            "the runner home reached the user: {disclosure}"
        );
        assert!(
            !disclosure.contains("Assertion failed in file \"/"),
            "a raw C++ assertion with an absolute path reached the user: {disclosure}"
        );
        assert!(
            disclosure.contains("<dep>/lbug-0.21.2/"),
            "the crate-relative remainder must survive: {disclosure}"
        );
    }
}
