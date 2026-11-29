// Process tracing: discovers execution flows from entry points and
// computes change-impact analysis across traced processes.

use std::collections::{HashSet, VecDeque};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use nestweaver_store::GraphStore;

use crate::blast_radius::{AnalysisStatus, GateState, Notification, NotificationLevel};

/// A traced execution process rooted at an entry-point symbol.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProcessResult {
    pub uid: String,
    pub name: String,
    pub entry_point_uid: String,
    pub repo_uid: String,
    pub depth: u32,
    pub symbol_count: u32,
    pub members: Vec<ProcessMember>,
}

/// A symbol participating in a traced process.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProcessMember {
    pub uid: String,
    pub name: String,
    pub file_path: String,
    pub call_depth: u32,
}

/// Impact of a set of changed files on the code graph.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChangeImpact {
    pub affected_symbols: Vec<AffectedSymbol>,
    pub affected_processes: Vec<AffectedProcess>,
    pub risk: RiskLevel,
    pub blast_radius: usize,
    #[serde(default)]
    pub status: AnalysisStatus,
    #[serde(default)]
    pub notifications: Vec<Notification>,
    /// nw-371: repo UIDs with generation-mismatched edges — distinct from
    /// `_meta.stale_repos` (federation lag) and from `stale_check`'s/
    /// `hub_nodes`'s own `stale_repos` (different tools, different
    /// populations under the same key name). See the glossary on
    /// `ResolverStaleness` in `src/main.rs` for the full list.
    #[serde(default)]
    pub resolver_stale_repos: Vec<String>,
    #[serde(default)]
    pub gate_state: GateState,
    #[serde(default)]
    pub work_budget_exceeded: bool,
    #[serde(default)]
    pub deadline_exceeded: bool,
    #[serde(default)]
    pub traversal_steps: usize,
    #[serde(default)]
    pub phase_millis: std::collections::BTreeMap<String, u64>,
    /// nw-698: true iff the ONLY thing that made the process leg incomplete
    /// was the traversal work budget (the leg was `Complete` until the budget
    /// ran out). The overrun is still disclosed (`status` stays `Partial`, a
    /// `change-impact-work-budget` warning is present), but it is process
    /// detail, not evidence the shared blast verdict depended on, so it does
    /// not downgrade the gate. Never set for a deadline, a store read
    /// failure, an incomplete symbol scan, resolver staleness or an
    /// unassessed changed file.
    #[serde(default)]
    pub budget_only_incomplete: bool,
    /// nw-698: transitive dependents of the changed symbols, the population
    /// `blast-radius` calls `affected_symbol_count` (copied from the shared
    /// blast verdict). Distinct from `affected_symbols`, which is the symbols
    /// DEFINED IN the changed files. `None` means blast radius produced no
    /// verdict (the read deadline failed the run).
    #[serde(default)]
    pub dependent_symbol_count: Option<usize>,
    /// nw-698: true when `dependent_symbol_count` is a floor: the blast
    /// verdict was not `Complete` (depth-bounded, cancelled, degraded, or a
    /// changed file it could not assess) or the read deadline expired.
    #[serde(default)]
    pub dependent_symbol_count_lower_bound: bool,
}

/// A symbol affected by a file change.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AffectedSymbol {
    pub uid: String,
    pub name: String,
    pub file_path: String,
}

/// A process affected by a file change.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AffectedProcess {
    pub name: String,
    pub uid: String,
    /// Changed symbols among the process's members. nw-113: a `<module>`
    /// owner is never a changed symbol, so a process affected only because
    /// a member file's top-level code changed counts 0 here and says so in
    /// [`Self::top_level_code_changed`].
    pub affected_symbol_count: u32,
    pub total_symbol_count: u32,
    /// nw-113: a member's file changed its top-level code (the process's
    /// own `<module>` entry, or an owner it reaches). Absent when false.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub top_level_code_changed: bool,
}

/// Risk level derived from the number of affected processes.
///
/// [`Self::Unknown`] is not a fourth severity band — it means the change
/// was not assessed (missing/unindexed source, empty graph, path drift).
/// Callers must not treat it as a green "nothing affected" finding.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub enum RiskLevel {
    Low,
    Medium,
    High,
    Unknown,
}

/// Heuristic entry-point names — symbols with these names are treated as
/// entry points when no explicit `is_entry_point` flag is present.
const ENTRY_POINT_NAMES: &[&str] = &[
    "main", "handler", "handle", "run", "start", "execute", "serve", "init",
];

/// Pre-computed suffixes for entry-point name matching (e.g. "_main", "_handler").
const ENTRY_POINT_SUFFIXES: &[&str] = &[
    "_main", "_handler", "_handle", "_run", "_start", "_execute", "_serve", "_init",
];

/// Trace all execution processes in the graph store.
///
/// An "entry point" is a symbol that has `is_entry_point == true`, matches
/// a heuristic name (main, handler, etc.), or has zero callers (root node).
///
/// For each entry point, performs BFS forward through `callees_of` to
/// discover all reachable symbols, producing a `ProcessResult`.
pub fn trace_processes(store: &GraphStore, max_depth: u32) -> Result<Vec<ProcessResult>> {
    let symbols = store
        .list_all_symbols()
        .context("list_all_symbols for process tracing")?;

    if symbols.is_empty() {
        return Ok(Vec::new());
    }

    let typed_edges = store
        .load_typed_edges()
        .context("load_typed_edges for process tracing")?;
    let (has_caller, has_callee) = call_endpoint_sets(&typed_edges);

    let entry_points: Vec<&nestweaver_schema::Symbol> = symbols
        .iter()
        .filter(|sym| symbol_is_entry_point(sym, &has_caller, &has_callee))
        .collect();

    let mut processes = Vec::new();
    for ep in entry_points {
        let process = trace_single_process(store, ep, max_depth)?;
        processes.push(process);
    }

    Ok(processes)
}

/// The CALLS endpoint sets [`symbol_is_entry_point`] gates on, from the
/// loaded edges: `(has_caller, has_callee)`, the CALLS targets and sources.
/// Shared by [`trace_processes`] and change impact so both apply one gate.
fn call_endpoint_sets(
    typed_edges: &[nestweaver_store::read::TypedEdge],
) -> (HashSet<String>, HashSet<String>) {
    let mut has_caller = HashSet::new();
    let mut has_callee = HashSet::new();
    for (src, dst, etype, _, _) in typed_edges {
        if etype == "CALLS" {
            has_caller.insert(dst.clone());
            has_callee.insert(src.clone());
        }
    }
    (has_caller, has_callee)
}

/// Whether a symbol is treated as a process entry point: explicitly flagged, a
/// heuristic entry name/suffix, or a root (no callers). `has_caller` is the set
/// of uids that appear as a callee somewhere (i.e. have at least one caller).
///
/// nw-113: a `<module>` owner is a process only when it calls something
/// (`has_callee`, the set of CALLS sources). An owner whose top-level calls
/// all go to packages would otherwise be a one-member process.
fn symbol_is_entry_point(
    sym: &nestweaver_schema::Symbol,
    has_caller: &HashSet<String>,
    has_callee: &HashSet<String>,
) -> bool {
    if sym.is_module_owner() {
        return has_callee.contains(&sym.uid);
    }
    if sym.is_entry_point {
        return true;
    }
    let name_lower = sym.name.to_lowercase();
    let is_heuristic_entry = ENTRY_POINT_NAMES.iter().any(|ep| name_lower == *ep)
        || ENTRY_POINT_SUFFIXES
            .iter()
            .any(|suffix| name_lower.ends_with(suffix));
    let is_root = !has_caller.contains(&sym.uid);
    is_heuristic_entry || is_root
}

/// Edge types that constitute a forward "process" step — the same set
/// `callees_of` traverses. The reverse-reachability that scopes change impact
/// MUST use the reverse of exactly this set, or it would miss entry points that
/// reach a changed symbol through a non-CALLS edge.
const PROCESS_EDGE_TYPES: [&str; 3] = ["CALLS", "IMPORTS", "CROSS_REPO_LINK"];

/// In-memory forward adjacency over [`PROCESS_EDGE_TYPES`]. Prebuilt once from a
/// bulk edge load so process tracing needs no per-node DB round-trips.
type Adjacency = std::collections::HashMap<String, Vec<String>>;

/// Breadth-first reachability over a prebuilt adjacency, from every seed up to
/// `max_depth` hops (seeds included at depth 0). Pure in-memory — O(edges).
/// Count edge inspections globally, including repeated visits from different
/// entry points. A display limit cannot bound this work.
fn reachable_in_memory(
    adj: &Adjacency,
    starts: &HashSet<String>,
    max_depth: u32,
    remaining_steps: &mut usize,
    deadline: std::time::Instant,
) -> Option<HashSet<String>> {
    let mut starts: Vec<_> = starts.iter().cloned().collect();
    starts.sort();
    let mut visited: HashSet<_> = starts.iter().cloned().collect();
    let mut queue: VecDeque<_> = starts.into_iter().map(|uid| (uid, 0)).collect();
    while let Some((uid, depth)) = queue.pop_front() {
        if *remaining_steps == 0 || std::time::Instant::now() >= deadline {
            return None;
        }
        *remaining_steps -= 1;
        if depth >= max_depth {
            continue;
        }
        if let Some(neighbors) = adj.get(&uid) {
            for next in neighbors {
                if *remaining_steps == 0 || std::time::Instant::now() >= deadline {
                    return None;
                }
                *remaining_steps -= 1;
                if visited.insert(next.clone()) {
                    queue.push_back((next.clone(), depth + 1));
                }
            }
        }
    }
    Some(visited)
}

/// BFS forward from a single entry point to build one `ProcessResult`.
fn trace_single_process(
    store: &GraphStore,
    entry_point: &nestweaver_schema::Symbol,
    max_depth: u32,
) -> Result<ProcessResult> {
    let mut visited: HashSet<String> = HashSet::new();
    visited.insert(entry_point.uid.clone());

    let mut queue: VecDeque<(String, u32)> = VecDeque::new();
    queue.push_back((entry_point.uid.clone(), 0));

    let mut members = Vec::new();
    let mut deepest: u32 = 0;

    // Entry point is member at depth 0.
    members.push(ProcessMember {
        uid: entry_point.uid.clone(),
        name: entry_point.name.clone(),
        file_path: entry_point.file_path.clone(),
        call_depth: 0,
    });

    while let Some((current_uid, depth)) = queue.pop_front() {
        if depth >= max_depth {
            continue;
        }

        let callees = store.callees_of(&current_uid).unwrap_or_default();
        for callee in callees {
            if visited.contains(&callee.uid) {
                continue;
            }
            visited.insert(callee.uid.clone());
            let member_depth = depth + 1;
            if member_depth > deepest {
                deepest = member_depth;
            }
            members.push(ProcessMember {
                uid: callee.uid.clone(),
                name: callee.name.clone(),
                file_path: callee.file_path.clone(),
                call_depth: member_depth,
            });
            queue.push_back((callee.uid.clone(), member_depth));
        }
    }

    // UID = hash of entry_point_uid for determinism.
    let uid = {
        let key = format!("process:{}", entry_point.uid);
        let hash = crate::hash::blake3_hex(&key);
        format!("proc:{}", &hash[..16])
    };

    let name = derive_process_name(entry_point);

    Ok(ProcessResult {
        uid,
        name,
        entry_point_uid: entry_point.uid.clone(),
        repo_uid: entry_point.repo_uid.clone(),
        depth: deepest,
        symbol_count: members.len() as u32,
        members,
    })
}

fn derive_process_name(entry_point: &nestweaver_schema::Symbol) -> String {
    use nestweaver_schema::EntryPointKind;
    match entry_point.entry_point_kind {
        Some(EntryPointKind::HttpHandler) => {
            let base = entry_point
                .file_path
                .rsplit('/')
                .next()
                .unwrap_or(&entry_point.file_path);
            format!("http:{base}::{}", entry_point.name)
        }
        Some(EntryPointKind::Main) => {
            let dir = entry_point.file_path.rsplit('/').nth(1).unwrap_or("root");
            format!("{dir}::main")
        }
        Some(EntryPointKind::TestEntry) => format!("test::{}", entry_point.name),
        Some(EntryPointKind::LambdaHandler) => format!("lambda::{}", entry_point.name),
        Some(EntryPointKind::EventListener) => format!("event::{}", entry_point.name),
        Some(EntryPointKind::CronJob) => format!("cron::{}", entry_point.name),
        Some(EntryPointKind::CliCommand) => format!("cli::{}", entry_point.name),
        // nw-113: the repo-relative path, so `index.js` and
        // `src/controllers/index.js` owners are two distinct names.
        Some(EntryPointKind::ModuleInit) if entry_point.is_module_owner() => {
            nestweaver_schema::module_owner_label(&entry_point.file_path)
        }
        Some(EntryPointKind::ModuleInit) => {
            let file = entry_point
                .file_path
                .rsplit('/')
                .next()
                .unwrap_or(&entry_point.file_path);
            format!("{file}::{}", entry_point.name)
        }
        None => format!("process::{}", entry_point.name),
    }
}

/// Detect the impact of changed files on traced processes.
///
/// 1. Maps changed file paths to affected symbols via `symbols_in_file`.
/// 2. Finds ONLY the processes whose entry point can reach an affected symbol
///    (reverse-BFS from the affected set, intersected with entry points), then
///    forward-traces just those — bounded by the blast radius, not the whole
///    graph. This is equivalent to tracing every process and keeping the ones
///    that overlap the affected set, but without the O(all-entry-points × BFS)
///    scan that made this hang on a large store.
/// 3. Cross-references to find which processes contain affected symbols.
/// 4. Takes `risk` and `gate_state` from [`crate::blast_radius::analyze_blast_radius`]
///    over the same files at its default options (see [`adopt_blast_verdict`]).
///
/// `db_path` locates the cluster and co-change sidecars that blast radius reads;
/// pass the same path the `blast_radius` route would, or the two verdicts can
/// differ by the cluster-count risk boost.
pub fn detect_changes_impact(
    store: &GraphStore,
    changed_files: &[String],
    max_depth: u32,
    db_path: Option<&std::path::Path>,
) -> Result<ChangeImpact> {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
    detect_changes_impact_until(store, changed_files, max_depth, db_path, deadline)
}

fn detect_changes_impact_until(
    store: &GraphStore,
    changed_files: &[String],
    max_depth: u32,
    db_path: Option<&std::path::Path>,
    deadline: std::time::Instant,
) -> Result<ChangeImpact> {
    detect_changes_impact_bounded(
        store,
        changed_files,
        max_depth,
        db_path,
        deadline,
        PROCESS_WORK_BUDGET,
    )
}

/// Process traversal step budget for one `detect_changes` call.
const PROCESS_WORK_BUDGET: usize = 2_000_000;

fn detect_changes_impact_bounded(
    store: &GraphStore,
    changed_files: &[String],
    max_depth: u32,
    db_path: Option<&std::path::Path>,
    deadline: std::time::Instant,
    work_budget: usize,
) -> Result<ChangeImpact> {
    // Validate before entering the timed operation so expiry never turns an
    // invalid/empty request into a successful partial response.
    let paths: Vec<std::path::PathBuf> =
        crate::changed_files::require_changed_files(changed_files)?
            .into_iter()
            .map(std::path::PathBuf::from)
            .collect();
    let result = store.with_read_deadline(deadline, || {
        let mut impact = detect_changes_impact_with_work_budget(
            store,
            changed_files,
            max_depth,
            work_budget,
            deadline,
        )?;
        let verdict = crate::blast_radius::analyze_blast_radius(
            store,
            &paths,
            &crate::blast_radius::BlastRadiusOptions::default(),
            None,
            db_path,
        )
        .context("blast radius verdict for change impact")?;
        adopt_blast_verdict(&mut impact, &verdict);
        Ok(impact)
    });
    match result {
        Ok(mut result) if std::time::Instant::now() >= deadline => {
            result.deadline_exceeded = true;
            result.budget_only_incomplete = false;
            result.dependent_symbol_count_lower_bound = true;
            result.status = result.status.max(AnalysisStatus::Partial);
            result.gate_state = GateState::DegradedUnknown;
            result.notifications.push(deadline_notification());
            Ok(result)
        }
        Err(error) if std::time::Instant::now() >= deadline => Ok(ChangeImpact {
            affected_symbols: vec![],
            affected_processes: vec![],
            risk: RiskLevel::Unknown,
            blast_radius: 0,
            status: AnalysisStatus::Partial,
            notifications: vec![
                deadline_notification(),
                Notification {
                    level: NotificationLevel::Error,
                    descriptor: "change-impact-read-failed".into(),
                    message: format!("database read did not complete: {error:#}"),
                },
            ],
            resolver_stale_repos: vec![],
            gate_state: GateState::DegradedUnknown,
            work_budget_exceeded: false,
            deadline_exceeded: true,
            traversal_steps: 0,
            phase_millis: std::collections::BTreeMap::new(),
            budget_only_incomplete: false,
            dependent_symbol_count: None,
            dependent_symbol_count_lower_bound: false,
        }),
        other => other,
    }
}

/// nw-544: `detect-changes` and `blast-radius` are two views of ONE question —
/// "how risky is this change set?" — and CI gates are built on either. They
/// used to answer it with two unrelated bucketings (affected-process count
/// here; affected-symbol count + centrality + clusters there), so the same
/// files read `high / risk-flagged` from one and `low / ok` from the other.
/// Per the sibling-gaps rule the verdict is now computed ONCE, by blast radius,
/// and copied here rather than re-derived; the process list stays as detail.
///
/// * `risk` is blast radius's `risk_level`, verbatim.
/// * `status` is the worse of the two analyses, and blast radius's
///   notifications are merged in (deduplicated), so every input the verdict
///   depended on is disclosed.
/// * `gate_state` is blast radius's, except that an incomplete PROCESS
///   analysis (unreadable symbol rows, resolver staleness, unassessed files)
///   forces `DegradedUnknown`: this report may never read safer than its own
///   evidence. The one exception (nw-698, recorded 2026-09-27) is a pure
///   traversal WORK-budget overrun (`budget_only_incomplete`): it bounds only
///   the process detail, not blast radius's evidence, so it is disclosed
///   (`status` partial, `change-impact-work-budget`) and the gate follows the
///   shared verdict. The 60-second read deadline is not that exception.
fn adopt_blast_verdict(
    impact: &mut ChangeImpact,
    verdict: &crate::blast_radius::BlastRadiusResult,
) {
    let process_status = impact.status;
    impact.dependent_symbol_count = Some(verdict.affected_symbol_count);
    impact.dependent_symbol_count_lower_bound = verdict.status != AnalysisStatus::Complete;
    impact.risk = verdict.risk_level;
    impact.status = impact.status.max(verdict.status);
    for notification in &verdict.notifications {
        if let Some(key) = changed_file_notification_key(notification)
            && let Some(existing) = impact
                .notifications
                .iter_mut()
                .find(|existing| changed_file_notification_key(existing).as_ref() == Some(&key))
        {
            // The process pass has the generic coverage warning; blast radius
            // has the user-facing diagnostic for the same file. Keep the more
            // specific version for that (descriptor, path) instead of
            // printing both.
            *existing = notification.clone();
            continue;
        }
        let already = impact.notifications.iter().any(|existing| {
            existing.descriptor == notification.descriptor
                && existing.message == notification.message
        });
        if !already {
            impact.notifications.push(notification.clone());
        }
    }
    // Only a pure traversal work-budget overrun is supplementary (nw-698); it
    // stays disclosed through `status` and the `change-impact-work-budget`
    // warning. Every other incomplete cause keeps the gate degraded.
    // Clamped like `derive_gate_state`'s `bounded_only`: the flag can only
    // excuse Partial.
    impact.gate_state = if process_status == AnalysisStatus::Complete
        || (impact.budget_only_incomplete && process_status <= AnalysisStatus::Partial)
    {
        verdict.gate_state
    } else {
        GateState::DegradedUnknown
    };
}

/// Identity of a per-file changed-file notification: its descriptor and the
/// normalised path it names. `None` for any other descriptor or an unparsable
/// message, which then dedupe by exact (descriptor, message).
fn changed_file_notification_key(notification: &Notification) -> Option<(String, String)> {
    if !notification.descriptor.starts_with("changed-file-") {
        return None;
    }
    let message = notification.message.as_str();
    let message = message
        .strip_prefix("changed source file ")
        .or_else(|| message.strip_prefix("changed file "))
        .unwrap_or(message);
    const MARKERS: [&str; 5] = [
        " has no indexed symbols",
        " is an execution/build/configuration dependency",
        " has an unsupported or unknown file type",
        " is only top-level code",
        " has no indexed symbols in the requested repo",
    ];
    let path = MARKERS
        .iter()
        .filter_map(|marker| message.find(marker))
        .min()
        .map(|at| &message[..at])?;
    let path = path.replace('\\', "/");
    let path = path.trim_start_matches("./");
    Some((notification.descriptor.clone(), path.to_string()))
}

fn deadline_notification() -> Notification {
    Notification { level: NotificationLevel::Warning, descriptor: "change-impact-deadline".into(),
        message: "change impact exceeded its 60-second database/read budget; all counts and risk are lower bounds and cannot justify skipping tests. Split the request or run the full suite.".into() }
}

fn detect_changes_impact_with_work_budget(
    store: &GraphStore,
    changed_files: &[String],
    max_depth: u32,
    work_budget: usize,
    deadline: std::time::Instant,
) -> Result<ChangeImpact> {
    let started = std::time::Instant::now();
    let mut phase_millis = std::collections::BTreeMap::new();
    let changed_files = crate::changed_files::require_changed_files(changed_files)?;

    // Step 1: collect all symbols in changed files.
    let mut affected_symbols = Vec::new();
    let mut affected_uids: HashSet<String> = HashSet::new();
    // nw-113: changed files' `<module>` owners: walk seeds, not changed symbols.
    let mut owner_seeds: HashSet<String> = HashSet::new();
    let mut status = AnalysisStatus::Complete;
    let mut notifications = Vec::new();
    // A stale repository degrades only when it owns or is linked to
    // a changed file; an unrelated one is disclosed without degrading.
    let incompatibility =
        crate::resolver_generation::incompatibility_for_changed_files(store, &changed_files)?;
    let resolver_stale_repos = incompatibility.all();
    incompatibility.apply(&mut status, &mut notifications);

    for file_path in &changed_files {
        GraphStore::check_read_deadline()?;
        let syms = match store.symbols_in_file(file_path) {
            Ok(syms) => syms,
            Err(e) => {
                notifications.push(Notification {
                    level: NotificationLevel::Error,
                    message: format!("mapping changed file {file_path} to symbols failed: {e}"),
                    descriptor: "store.symbols-in-file-failed".to_string(),
                });
                status = status.max(AnalysisStatus::Degraded);
                continue;
            }
        };
        let class = crate::changed_files::disclose_changed_file(
            std::path::Path::new(file_path),
            !syms.is_empty(),
            &mut status,
            &mut notifications,
        );
        if class == crate::changed_files::ChangedFileClass::DocumentationOnly {
            continue;
        }
        for sym in syms {
            GraphStore::check_read_deadline()?;
            // nw-113: a file's `<module>` owner is no changed symbol, but it
            // still seeds the walk so the file's own top-level process counts.
            if sym.is_module_owner() {
                owner_seeds.insert(sym.uid.clone());
                continue;
            }
            if affected_uids.insert(sym.uid.clone()) {
                affected_symbols.push(AffectedSymbol {
                    uid: sym.uid.clone(),
                    name: sym.name.clone(),
                    file_path: sym.file_path.clone(),
                });
            }
        }
    }
    // Early out: no changed file mapped to an indexed symbol → nothing to trace.
    if affected_uids.is_empty() && owner_seeds.is_empty() {
        // Risk is assigned by `adopt_blast_verdict` (nw-544); Unknown until
        // then so this leg can never be mistaken for a verdict on its own.
        // Traversal has not started, so any non-Complete status here reflects
        // drift, an undecodable row, or resolver staleness. The outer deadline
        // guard independently discloses an expired planning budget.
        let risk = RiskLevel::Unknown;
        let gate_state = crate::blast_radius::derive_gate_state(status, risk, false);
        return Ok(ChangeImpact {
            affected_symbols,
            affected_processes: Vec::new(),
            risk,
            blast_radius: 0,
            status,
            notifications,
            resolver_stale_repos,
            gate_state,
            work_budget_exceeded: false,
            deadline_exceeded: false,
            traversal_steps: 0,
            phase_millis,
            budget_only_incomplete: false,
            dependent_symbol_count: None,
            dependent_symbol_count_lower_bound: false,
        });
    }

    // Step 2 (scoped, in-memory): identify entry points that can reach an
    // affected symbol, then forward-trace only those. A process overlaps the
    // affected set iff its entry point reaches an affected symbol within
    // `max_depth` — exactly the entry points found by a reverse-BFS from the
    // affected symbols over the process edge set.
    //
    // The whole graph is loaded once via a handful of bulk queries and both the
    // reverse and forward walks run in memory, so cost is O(edges) and constant
    // in the number of processes — instead of the old O(entry-points × BFS) with
    // a DB round-trip per visited node, which hung on a large store.
    //
    // nw-354. The scan TOLERATES an undecodable row (nw-335) rather than losing
    // the whole corpus to it, so `Ok` does not mean "complete". Take the
    // integrity with the rows: a dropped symbol row removes an entry point,
    // which shrinks `affected_processes`, which lowers `RiskLevel` — and
    // `derive_gate_state` then reports `GateState::Ok`. A row nobody could read
    // must never make a change look SAFER. `74f82da0` wired the six callers
    // that make a completeness claim and named this one as the follow-up; this
    // is that follow-up, reusing its descriptor rather than minting a second
    // string for one condition.
    phase_millis.insert("planning".into(), started.elapsed().as_millis() as u64);
    let graph_started = std::time::Instant::now();
    let symbols = match store.list_all_symbols_with_integrity() {
        Ok((symbols, integrity)) => {
            if let Some(disclosure) = integrity.disclosure() {
                notifications.push(Notification {
                    level: NotificationLevel::Error,
                    message: format!(
                        "the symbol graph could not be read completely, so this \
                         blast radius is a FLOOR and cannot justify a merge: {disclosure}"
                    ),
                    descriptor: "store.list-symbols-incomplete".to_string(),
                });
                status = status.max(AnalysisStatus::Degraded);
            }
            symbols
        }
        // Unchanged behaviour: a scan that FAILED still fails the analysis.
        Err(e) => {
            return Err(anyhow::Error::new(e).context("list_all_symbols for change impact"));
        }
    };

    let typed_edges = store
        .load_typed_edges()
        .context("load_typed_edges for change impact")?;
    let mut fwd_adj: Adjacency = std::collections::HashMap::new();
    let mut rev_adj: Adjacency = std::collections::HashMap::new();
    // The same entry-point gate as `trace_processes` (nw-113: only an owner
    // that calls something is a process).
    let (has_caller, has_callee) = call_endpoint_sets(&typed_edges);
    for edge in &typed_edges {
        GraphStore::check_read_deadline()?;
        let (src, dst, etype) = (&edge.0, &edge.1, edge.2.as_str());
        if PROCESS_EDGE_TYPES.contains(&etype) {
            fwd_adj.entry(src.clone()).or_default().push(dst.clone());
            rev_adj.entry(dst.clone()).or_default().push(src.clone());
        }
    }

    // Stable entry-point order makes a bounded prefix reproducible for an
    // identical graph. Members need only counts here, not names, source text,
    // sorting or a retained ProcessResult per entry point.
    phase_millis.insert(
        "graph_load".into(),
        graph_started.elapsed().as_millis() as u64,
    );
    let traversal_started = std::time::Instant::now();
    let mut remaining_steps = work_budget;
    let seeds: HashSet<String> = affected_uids.union(&owner_seeds).cloned().collect();
    let ancestors =
        reachable_in_memory(&rev_adj, &seeds, max_depth, &mut remaining_steps, deadline);
    let mut work_budget_exceeded = ancestors.is_none();
    let mut affected_processes = Vec::new();
    if let Some(ancestors) = ancestors {
        let mut entries = Vec::new();
        for sym in &symbols {
            GraphStore::check_read_deadline()?;
            if ancestors.contains(&sym.uid) && symbol_is_entry_point(sym, &has_caller, &has_callee)
            {
                entries.push(sym);
            }
        }
        entries.sort_by(|a, b| a.uid.cmp(&b.uid));
        for ep in entries {
            GraphStore::check_read_deadline()?;
            let Some(members) = reachable_in_memory(
                &fwd_adj,
                &HashSet::from([ep.uid.clone()]),
                max_depth,
                &mut remaining_steps,
                deadline,
            ) else {
                work_budget_exceeded = true;
                break; // Never publish the counts of an unfinished process.
            };
            // A process whose only changed member is an owner (its file's
            // top-level code changed) is affected, with no changed SYMBOL.
            let overlap = affected_uids.intersection(&members).count();
            let top_level_code_changed = !owner_seeds.is_disjoint(&members);
            if overlap > 0 || top_level_code_changed {
                let hash = crate::hash::blake3_hex(&format!("process:{}", ep.uid));
                affected_processes.push(AffectedProcess {
                    name: derive_process_name(ep),
                    uid: format!("proc:{}", &hash[..16]),
                    affected_symbol_count: overlap as u32,
                    total_symbol_count: members.len() as u32,
                    top_level_code_changed,
                });
            }
        }
    }
    phase_millis.insert(
        "traversal".into(),
        traversal_started.elapsed().as_millis() as u64,
    );
    let sort_started = std::time::Instant::now();
    affected_processes.sort_by(|a, b| (&a.name, &a.uid).cmp(&(&b.name, &b.uid)));
    phase_millis.insert("sorting".into(), sort_started.elapsed().as_millis() as u64);
    // nw-698: decided BEFORE the bump, so a leg that was already incomplete
    // for a real reason (unreadable rows, staleness, unassessed files) never
    // counts as a pure budget overrun.
    let budget_only_incomplete =
        work_budget_exceeded && remaining_steps == 0 && status == AnalysisStatus::Complete;
    if work_budget_exceeded {
        status = status.max(AnalysisStatus::Partial);
    }
    if work_budget_exceeded && remaining_steps == 0 {
        notifications.push(Notification {
            level: NotificationLevel::Warning,
            descriptor: "change-impact-work-budget".into(),
            message: format!("process analysis reached its {work_budget}-step traversal budget; the affected-process list and process counts are lower bounds. Risk and gate_state come from the blast-radius verdict, which this budget does not bound. Split the changed-file request to list every affected process; raising the display limit does not raise this budget."),
        });
    }

    // Step 4: risk is NOT bucketed from the process count any more — nw-544
    // made it blast radius's verdict, assigned by `adopt_blast_verdict`.
    let risk = RiskLevel::Unknown;

    let blast_radius = affected_symbols.len() + affected_processes.len();
    // A bounded partial traversal is distinct from independent graph degradation.
    let gate_state = crate::blast_radius::derive_gate_state(status, risk, false);

    Ok(ChangeImpact {
        affected_symbols,
        affected_processes,
        risk,
        blast_radius,
        status,
        notifications,
        resolver_stale_repos,
        gate_state,
        work_budget_exceeded: work_budget_exceeded && remaining_steps == 0,
        deadline_exceeded: std::time::Instant::now() >= deadline,
        traversal_steps: work_budget - remaining_steps,
        phase_millis,
        budget_only_incomplete,
        dependent_symbol_count: None,
        dependent_symbol_count_lower_bound: false,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// nw-113: a file's top-level code is its own process, named after the
    /// file, not folded into the directory's `main` bucket.
    #[test]
    fn module_init_process_is_named_after_its_file() {
        use nestweaver_schema::{
            EntryPointKind, MODULE_OWNER_NAME, Symbol, SymbolKind, Visibility,
        };
        let symbol = Symbol {
            uid: "sym:module".to_string(),
            name: MODULE_OWNER_NAME.to_string(),
            kind: SymbolKind::Module,
            repo_uid: "repo:1".to_string(),
            file_path: "src/app/ownerless.ts".to_string(),
            start_line: 1,
            end_line: 2,
            signature: String::new(),
            summary: None,
            content_hash: "h".to_string(),
            embedding: None,
            pagerank_score: None,
            is_entry_point: true,
            entry_point_kind: Some(EntryPointKind::ModuleInit),
            visibility: Visibility::Private,
            type_info: None,
            framework_hint: None,
            canonical_id: None,
        };
        assert_eq!(
            derive_process_name(&symbol),
            "src/app/ownerless.ts::<module>"
        );
    }

    /// Index `files` under a fresh tempdir.
    fn indexed(files: &[(&str, &str)]) -> (tempfile::TempDir, GraphStore) {
        let dir = tempfile::tempdir().unwrap();
        for (rel, src) in files {
            let path = dir.path().join(rel);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, src).unwrap();
        }
        let (_r, store) = crate::index::index_directory_in_memory(
            dir.path(),
            "test",
            "https://example.com/r",
            "sha",
        )
        .unwrap();
        (dir, store)
    }

    /// nw-113: one helper derives the entry-point gate's CALLS endpoint sets
    /// from the loaded edges, for whole-graph tracing and change impact alike.
    #[test]
    fn call_endpoint_sets_read_only_calls_edges() {
        let edge = |a: &str, b: &str, kind: &str| {
            (
                a.to_string(),
                b.to_string(),
                kind.to_string(),
                1.0,
                String::new(),
            )
        };
        let edges = vec![edge("a", "b", "CALLS"), edge("c", "d", "IMPORTS")];
        let (has_caller, has_callee) = call_endpoint_sets(&edges);
        assert_eq!(has_caller, HashSet::from(["b".to_string()]));
        assert_eq!(has_callee, HashSet::from(["a".to_string()]));
    }

    /// nw-113: two `index.js` owners are two distinctly named processes, and
    /// an owner with no outgoing CALLS edge (its top-level calls all go to
    /// packages) is no process at all.
    #[test]
    fn owner_processes_carry_the_path_and_need_an_outgoing_call() {
        let (_dir, store) = indexed(&[
            (
                "index.js",
                "const { listen } = require('./src/server');\nlisten();\n",
            ),
            (
                "src/controllers/index.js",
                "const { listen } = require('../server');\nlisten();\n",
            ),
            (
                "src/server.js",
                "function listen() { return 1; }\nmodule.exports = { listen };\n",
            ),
            ("src/edgeless.js", "jest.mock('firebase-admin');\n"),
        ]);
        assert!(
            store
                .symbols_in_file("src/edgeless.js")
                .unwrap()
                .iter()
                .any(|s| s.is_module_owner()),
            "fixture mints an edgeless owner"
        );
        let impact = detect_changes_impact(
            &store,
            &["src/server.js".to_string(), "src/edgeless.js".to_string()],
            10,
            None,
        )
        .unwrap();
        let names: Vec<&str> = impact
            .affected_processes
            .iter()
            .map(|p| p.name.as_str())
            .collect();
        assert!(names.contains(&"index.js::<module>"), "{names:?}");
        assert!(
            names.contains(&"src/controllers/index.js::<module>"),
            "{names:?}"
        );
        assert!(
            !names.iter().any(|n| n.contains("edgeless")),
            "an owner with no outgoing call is no process: {names:?}"
        );

        // nw-113: a changed file's owner is no changed symbol.
        assert!(
            impact
                .affected_symbols
                .iter()
                .all(|s| s.name != nestweaver_schema::MODULE_OWNER_NAME),
            "{:?}",
            impact.affected_symbols
        );
        assert!(
            impact.affected_symbols.iter().any(|s| s.name == "listen"),
            "{:?}",
            impact.affected_symbols
        );
        let owner_only =
            detect_changes_impact(&store, &["index.js".to_string()], 10, None).unwrap();
        assert!(owner_only.affected_symbols.is_empty(), "{owner_only:?}");
        assert_eq!(
            owner_only
                .affected_processes
                .iter()
                .map(|p| p.name.as_str())
                .collect::<Vec<_>>(),
            ["index.js::<module>"],
            "a changed file's top-level code still affects its own process"
        );
        // nw-113 final round: owners are not changed symbols, so the count
        // stays 0, and the process says why it is listed.
        let process = &owner_only.affected_processes[0];
        assert_eq!(process.affected_symbol_count, 0, "{process:?}");
        assert!(process.top_level_code_changed, "{process:?}");
        let symbol_change = impact
            .affected_processes
            .iter()
            .find(|p| p.name == "src/controllers/index.js::<module>")
            .unwrap();
        assert!(
            !symbol_change.top_level_code_changed,
            "only server.js changed, which is a symbol change: {symbol_change:?}"
        );

        let traced: Vec<String> = trace_processes(&store, 10)
            .unwrap()
            .into_iter()
            .map(|p| p.name)
            .collect();
        assert!(
            traced.contains(&"index.js::<module>".to_string()),
            "{traced:?}"
        );
        assert!(!traced.iter().any(|n| n.contains("edgeless")), "{traced:?}");
    }

    #[test]
    fn expired_database_budget_is_unknown_not_empty_success_and_does_not_leak() {
        let store = GraphStore::in_memory().unwrap();
        let result = detect_changes_impact_until(
            &store,
            &["src/file.rs".into()],
            10,
            None,
            std::time::Instant::now(),
        )
        .unwrap();
        assert!(result.deadline_exceeded);
        assert_eq!(result.status, AnalysisStatus::Partial);
        assert_eq!(result.gate_state, GateState::DegradedUnknown);
        assert!(!result.notifications.is_empty());
        assert_eq!(store.count_symbols().unwrap(), 0);
        assert!(
            detect_changes_impact_until(&store, &[], 10, None, std::time::Instant::now()).is_err()
        );
    }

    #[test]
    fn fifty_six_file_analysis_returns_truthful_deterministic_bounded_prefix() {
        use nestweaver_schema::{EdgeType, ResolvedEdge, Symbol, SymbolKind, Visibility};
        let store = GraphStore::in_memory().unwrap();
        let mk = |uid: &str, name: &str, file: &str, entry: bool| Symbol {
            uid: uid.to_string(),
            name: name.to_string(),
            kind: SymbolKind::Function,
            repo_uid: "repo:1".to_string(),
            file_path: file.to_string(),
            start_line: 1,
            end_line: 1,
            signature: format!("fn {name}()"),
            summary: None,
            content_hash: uid.to_string(),
            embedding: None,
            pagerank_score: None,
            is_entry_point: entry,
            entry_point_kind: None,
            visibility: Visibility::Inferred,
            type_info: None,
            framework_hint: None,
            canonical_id: None,
        };
        let files: Vec<_> = (0..56).map(|n| format!("src/file{n:02}.rs")).collect();
        for (n, file) in files.iter().enumerate() {
            store
                .insert_symbol(&mk(
                    &format!("sym:{n:02}"),
                    &format!("entry{n:02}"),
                    file,
                    true,
                ))
                .unwrap();
            if n > 0 {
                store
                    .insert_edge(&ResolvedEdge {
                        source_uid: format!("sym:{:02}", n - 1),
                        target_uid: format!("sym:{n:02}"),
                        edge_type: EdgeType::Calls,
                        confidence: 1.0,
                        link_type: None,
                        evidence: vec![],
                    })
                    .unwrap();
            }
        }
        let complete = detect_changes_impact(&store, &files, 10, None).unwrap();
        assert_eq!(complete.affected_symbols.len(), 56);
        assert_eq!(complete.affected_processes.len(), 56);
        assert!(!complete.work_budget_exceeded);
        // nw-544: `status` now also carries blast radius's depth-bounded
        // `partial`; the process leg finishing is what keeps the gate `ok`.
        assert_eq!(complete.gate_state, GateState::Ok);
        let far = || std::time::Instant::now() + std::time::Duration::from_secs(60);
        let limited = detect_changes_impact_bounded(&store, &files, 10, None, far(), 150).unwrap();
        let repeated = detect_changes_impact_bounded(&store, &files, 10, None, far(), 150).unwrap();
        assert!(limited.work_budget_exceeded);
        assert_eq!(limited.traversal_steps, 150);
        assert_eq!(limited.status, AnalysisStatus::Partial);
        // nw-698: a pure work-budget overrun is disclosed, not a gate downgrade.
        assert!(limited.budget_only_incomplete);
        assert_eq!(limited.gate_state, complete.gate_state);
        assert_eq!(limited.gate_state, GateState::Ok);
        assert!(
            limited
                .notifications
                .iter()
                .any(|n| n.descriptor == "change-impact-work-budget"),
            "{:?}",
            limited.notifications
        );
        assert_eq!(
            serde_json::to_value(&limited.affected_processes).unwrap(),
            serde_json::to_value(&repeated.affected_processes).unwrap()
        );
        for phase in ["planning", "graph_load", "traversal", "sorting"] {
            assert!(limited.phase_millis.contains_key(phase));
        }
        // The traversal receives the caller's deadline, even when no native
        // read scope is installed: graph loading cannot reset its clock.
        let expired = detect_changes_impact_with_work_budget(
            &store,
            &files,
            10,
            2_000_000,
            std::time::Instant::now(),
        )
        .unwrap();
        assert!(expired.deadline_exceeded);
        assert!(!expired.work_budget_exceeded);
        assert_eq!(expired.traversal_steps, 0);
        assert_ne!(expired.gate_state, GateState::Ok);
        // A bounded request leaves the store responsive for an independent read.
        assert_eq!(store.count_symbols().unwrap(), 56);
    }

    #[test]
    fn trace_processes_returns_empty_for_empty_store() {
        let store = GraphStore::in_memory().expect("in_memory store");
        let result = trace_processes(&store, 10).expect("trace_processes");
        assert!(result.is_empty());
    }

    #[test]
    fn release_process_unassessed_inputs_never_clear() {
        let store = GraphStore::in_memory().expect("store");
        for file in [
            "Makefile",
            "Cargo.toml",
            ".github/workflows/ci.yml",
            "unknown.input",
            "src/計算.rs",
        ] {
            let impact = detect_changes_impact(&store, &[file.into()], 10, None).unwrap();
            // Degraded on this EMPTY store (blast radius's `index-empty`).
            assert!(impact.status >= AnalysisStatus::Partial, "{file}");
            assert_eq!(impact.risk, RiskLevel::Unknown, "{file}");
            assert_eq!(impact.gate_state, GateState::DegradedUnknown, "{file}");
        }
    }

    #[test]
    fn detect_changes_impact_marks_unknown_source_incomplete() {
        let store = GraphStore::in_memory().expect("in_memory store");
        let changed_files = [
            "nonexistent/a.rs".to_string(),
            "nonexistent/b.rs".to_string(),
        ];
        let impact =
            detect_changes_impact(&store, &changed_files, 10, None).expect("detect_changes_impact");
        assert_eq!(impact.risk, RiskLevel::Unknown);
        // nw-544: the empty store also trips blast radius's `index-empty`.
        assert_eq!(impact.status, AnalysisStatus::Degraded);
        assert_eq!(impact.gate_state, GateState::DegradedUnknown);
        let notices = impact
            .notifications
            .iter()
            .filter(|n| n.descriptor == "changed-file-no-symbols")
            .collect::<Vec<_>>();
        assert_eq!(
            notices.len(),
            2,
            "each changed source file needs one notice"
        );
        for file in &changed_files {
            let matching = notices
                .iter()
                .filter(|notice| notice.message.contains(file))
                .collect::<Vec<_>>();
            assert_eq!(matching.len(), 1, "expected one notice for {file}");
            assert!(
                matching[0].message.starts_with("changed source file "),
                "the blast-radius diagnostic should replace the generic process notice: {}",
                matching[0].message
            );
        }
        assert!(impact.affected_symbols.is_empty());
        assert!(impact.affected_processes.is_empty());
    }

    #[test]
    fn detect_changes_impact_explicitly_excludes_documentation() {
        let store = GraphStore::in_memory().expect("in_memory store");
        let impact = detect_changes_impact(&store, &["README.md".to_string()], 10, None)
            .expect("detect_changes_impact");

        assert!(
            impact
                .notifications
                .iter()
                .any(|n| n.descriptor == "docs-only-excluded")
        );
        assert_eq!(impact.status, AnalysisStatus::Complete);
        assert_eq!(impact.risk, RiskLevel::Low);
        assert_eq!(impact.gate_state, GateState::Ok);
        assert!(
            !impact
                .notifications
                .iter()
                .any(|n| n.descriptor == "changed-file-no-symbols")
        );
    }

    /// nw-472, second path: when SOME changed files map to symbols, the early
    /// out is skipped and risk is computed from process counts — which must
    /// still yield Unknown, not Low, while another changed file went unassessed.
    #[test]
    fn detect_changes_impact_mixed_assessed_and_unassessed_is_unknown_not_low() {
        use nestweaver_schema::{EdgeType, ResolvedEdge, Symbol, SymbolKind, Visibility};

        let store = GraphStore::in_memory().expect("in_memory store");
        let function = |uid: &str, name: &str, file_path: &str| Symbol {
            uid: uid.to_string(),
            name: name.to_string(),
            kind: SymbolKind::Function,
            repo_uid: "repo:1".to_string(),
            file_path: file_path.to_string(),
            start_line: 5,
            end_line: 5,
            signature: format!("fn {name}()"),
            summary: None,
            content_hash: format!("h-{name}"),
            embedding: None,
            pagerank_score: None,
            is_entry_point: false,
            entry_point_kind: None,
            visibility: Visibility::Inferred,
            type_info: None,
            framework_hint: None,
            canonical_id: None,
        };
        // A two-function call cycle: each has a caller and neither has an
        // entry-point name, so no process roots exist. That keeps the risk on
        // the zero-process (Low) branch this test is about — a lone function
        // would be a root and yield a Medium process instead.
        store
            .insert_symbol(&function("sym:helper", "helper", "src/lib.rs"))
            .expect("insert helper");
        store
            .insert_symbol(&function("sym:other", "other", "src/other.rs"))
            .expect("insert other");
        for (source, target) in [("sym:helper", "sym:other"), ("sym:other", "sym:helper")] {
            store
                .insert_edge(&ResolvedEdge {
                    source_uid: source.to_string(),
                    target_uid: target.to_string(),
                    edge_type: EdgeType::Calls,
                    confidence: 0.9,
                    link_type: None,
                    evidence: vec![],
                })
                .expect("insert cycle edge");
        }

        let mixed = detect_changes_impact(
            &store,
            &["src/lib.rs".to_string(), "src/missing.rs".to_string()],
            10,
            None,
        )
        .expect("detect_changes_impact");
        assert!(
            !mixed.affected_symbols.is_empty(),
            "the assessed file must take the non-early-out path"
        );
        assert!(mixed.affected_processes.is_empty());
        assert!(
            mixed
                .notifications
                .iter()
                .any(|n| n.descriptor == "changed-file-no-symbols")
        );
        assert_eq!(mixed.risk, RiskLevel::Unknown);
        assert_eq!(mixed.gate_state, GateState::DegradedUnknown);

        // COUNTERWEIGHT: the same assessed file alone is a confident Low, so
        // the assertion above cannot pass by marking every change Unknown.
        let assessed_only = detect_changes_impact(&store, &["src/lib.rs".to_string()], 10, None)
            .expect("detect_changes_impact");
        assert_eq!(assessed_only.risk, RiskLevel::Low);
        assert_ne!(assessed_only.gate_state, GateState::DegradedUnknown);
    }

    #[test]
    fn trace_processes_finds_entry_point_by_name() {
        use nestweaver_schema::{EdgeType, ResolvedEdge, Symbol, SymbolKind, Visibility};

        let store = GraphStore::in_memory().expect("in_memory store");

        // Create a "main" symbol and a callee.
        let main_sym = Symbol {
            uid: "sym:main".to_string(),
            name: "main".to_string(),
            kind: SymbolKind::Function,
            repo_uid: "repo:1".to_string(),
            file_path: "src/main.rs".to_string(),
            start_line: 1,
            end_line: 1,
            signature: "fn main()".to_string(),
            summary: None,
            content_hash: "h1".to_string(),
            embedding: None,
            pagerank_score: None,
            is_entry_point: true,
            entry_point_kind: None,
            visibility: Visibility::Inferred,
            type_info: None,
            framework_hint: None,
            canonical_id: None,
        };
        let helper_sym = Symbol {
            uid: "sym:helper".to_string(),
            name: "helper".to_string(),
            kind: SymbolKind::Function,
            repo_uid: "repo:1".to_string(),
            file_path: "src/lib.rs".to_string(),
            start_line: 5,
            end_line: 5,
            signature: "fn helper()".to_string(),
            summary: None,
            content_hash: "h2".to_string(),
            embedding: None,
            pagerank_score: None,
            is_entry_point: false,
            entry_point_kind: None,
            visibility: Visibility::Inferred,
            type_info: None,
            framework_hint: None,
            canonical_id: None,
        };

        store.insert_symbol(&main_sym).expect("insert main");
        store.insert_symbol(&helper_sym).expect("insert helper");

        let edge = ResolvedEdge {
            source_uid: "sym:main".to_string(),
            target_uid: "sym:helper".to_string(),
            edge_type: EdgeType::Calls,
            confidence: 0.9,
            link_type: None,
            evidence: vec![],
        };
        store.insert_edge(&edge).expect("insert edge");

        let processes = trace_processes(&store, 10).expect("trace_processes");

        // "main" should be detected as entry point and the process should include helper.
        let main_proc = processes.iter().find(|p| p.name == "process::main");
        assert!(main_proc.is_some(), "expected a process rooted at 'main'");
        let proc = main_proc.unwrap();
        assert_eq!(proc.symbol_count, 2);
        assert!(proc.members.iter().any(|m| m.name == "helper"));
    }

    #[test]
    fn detect_changes_impact_finds_affected_process() {
        use nestweaver_schema::{EdgeType, ResolvedEdge, Symbol, SymbolKind, Visibility};

        let store = GraphStore::in_memory().expect("in_memory store");

        let main_sym = Symbol {
            uid: "sym:main".to_string(),
            name: "main".to_string(),
            kind: SymbolKind::Function,
            repo_uid: "repo:1".to_string(),
            file_path: "src/main.rs".to_string(),
            start_line: 1,
            end_line: 1,
            signature: "fn main()".to_string(),
            summary: None,
            content_hash: "h1".to_string(),
            embedding: None,
            pagerank_score: None,
            is_entry_point: true,
            entry_point_kind: None,
            visibility: Visibility::Inferred,
            type_info: None,
            framework_hint: None,
            canonical_id: None,
        };
        let helper_sym = Symbol {
            uid: "sym:helper".to_string(),
            name: "helper".to_string(),
            kind: SymbolKind::Function,
            repo_uid: "repo:1".to_string(),
            file_path: "src/lib.rs".to_string(),
            start_line: 5,
            end_line: 5,
            signature: "fn helper()".to_string(),
            summary: None,
            content_hash: "h2".to_string(),
            embedding: None,
            pagerank_score: None,
            is_entry_point: false,
            entry_point_kind: None,
            visibility: Visibility::Inferred,
            type_info: None,
            framework_hint: None,
            canonical_id: None,
        };

        store.insert_symbol(&main_sym).expect("insert main");
        store.insert_symbol(&helper_sym).expect("insert helper");
        store
            .insert_edge(&ResolvedEdge {
                source_uid: "sym:main".to_string(),
                target_uid: "sym:helper".to_string(),
                edge_type: EdgeType::Calls,
                confidence: 0.9,
                link_type: None,
                evidence: vec![],
            })
            .expect("insert edge");

        let impact = detect_changes_impact(&store, &["src/lib.rs".to_string()], 10, None)
            .expect("detect_changes_impact");

        // nw-544: one affected process no longer buckets to Medium; risk is
        // blast radius's verdict (one dependent symbol → Low).
        assert_eq!(impact.risk, RiskLevel::Low);
        assert!(!impact.affected_symbols.is_empty());
        assert!(impact.affected_symbols.iter().any(|s| s.name == "helper"),);
        assert!(!impact.affected_processes.is_empty());
    }

    #[test]
    fn detect_changes_impact_scopes_to_affected_blast_radius() {
        // nw-078: the scoped tracer must report ONLY processes whose entry point
        // reaches an affected symbol, and never fan out over unrelated processes.
        use nestweaver_schema::{EdgeType, ResolvedEdge, Symbol, SymbolKind, Visibility};

        let store = GraphStore::in_memory().expect("in_memory store");
        let mk = |uid: &str, name: &str, file: &str, entry: bool| Symbol {
            uid: uid.to_string(),
            name: name.to_string(),
            kind: SymbolKind::Function,
            repo_uid: "repo:1".to_string(),
            file_path: file.to_string(),
            start_line: 1,
            end_line: 1,
            signature: format!("fn {name}()"),
            summary: None,
            content_hash: uid.to_string(),
            embedding: None,
            pagerank_score: None,
            is_entry_point: entry,
            entry_point_kind: None,
            visibility: Visibility::Inferred,
            type_info: None,
            framework_hint: None,
            canonical_id: None,
        };
        // Chain 1: entryA -> mid -> target (target lives in the changed file).
        // Chain 2: entryB -> other (entirely unrelated to the change).
        for s in [
            mk("sym:entryA", "entryA", "src/a.rs", true),
            mk("sym:mid", "mid", "src/mid.rs", false),
            mk("sym:target", "target", "src/target.rs", false),
            mk("sym:entryB", "entryB", "src/b.rs", true),
            mk("sym:other", "other", "src/other.rs", false),
        ] {
            store.insert_symbol(&s).unwrap();
        }
        for (src, dst) in [
            ("sym:entryA", "sym:mid"),
            ("sym:mid", "sym:target"),
            ("sym:entryB", "sym:other"),
        ] {
            store
                .insert_edge(&ResolvedEdge {
                    source_uid: src.to_string(),
                    target_uid: dst.to_string(),
                    edge_type: EdgeType::Calls,
                    confidence: 0.9,
                    link_type: None,
                    evidence: vec![],
                })
                .unwrap();
        }

        let impact = detect_changes_impact(&store, &["src/target.rs".to_string()], 10, None)
            .expect("detect_changes_impact");

        // Exactly one affected process — the one rooted at entryA that reaches
        // target. entryB's process must NOT appear (it doesn't reach target).
        assert_eq!(impact.affected_processes.len(), 1);
        assert!(
            impact.affected_processes[0].name.contains("entryA"),
            "expected the entryA process, got {}",
            impact.affected_processes[0].name
        );
        assert!(
            impact
                .affected_processes
                .iter()
                .all(|p| !p.name.contains("entryB")),
            "unrelated entryB process must not be reported"
        );
    }

    /// nw-354. `74f82da0` gave the whole-corpus scans a `ScanIntegrity` and
    /// wired every caller that makes a completeness or safety claim.
    /// `detect_changes_impact` was audited and left. It is the one that feeds a
    /// GATE: an undecodable symbol row is invisible to `list_all_symbols`, so
    /// an entry point disappears, the affected-process count falls, the
    /// `RiskLevel` falls with it, and `derive_gate_state` reports `Ok`. A row
    /// nobody could read must never make a change look safer.
    #[test]
    fn a_degraded_symbol_scan_cannot_report_a_clean_gate() {
        use nestweaver_schema::{EdgeType, ResolvedEdge, Symbol, SymbolKind, Visibility};

        let store = GraphStore::in_memory().expect("in_memory store");
        let mk = |uid: &str, name: &str, file: &str, sig: &str, entry: bool| Symbol {
            uid: uid.to_string(),
            name: name.to_string(),
            kind: SymbolKind::Function,
            repo_uid: "repo:1".to_string(),
            file_path: file.to_string(),
            start_line: 1,
            end_line: 1,
            signature: sig.to_string(),
            summary: None,
            content_hash: uid.to_string(),
            embedding: None,
            pagerank_score: None,
            is_entry_point: entry,
            entry_point_kind: None,
            visibility: Visibility::Inferred,
            type_info: None,
            framework_hint: None,
            canonical_id: None,
        };

        // Four entry points, all reaching the changed file. entry3's signature
        // carries the embedded NUL that `extract_string` treats as
        // storage-engine partial-scan corruption, so the scan drops its row.
        for s in [
            mk(
                "sym:target",
                "target",
                "src/target.rs",
                "fn target()",
                false,
            ),
            mk("sym:e0", "e0", "src/e0.rs", "fn e0()", true),
            mk("sym:e1", "e1", "src/e1.rs", "fn e1()", true),
            mk("sym:e2", "e2", "src/e2.rs", "fn e2()", true),
            mk("sym:e3", "e3", "src/e3.rs", "fn e\u{0}3()", true),
        ] {
            store.insert_symbol(&s).unwrap();
        }
        for src in ["sym:e0", "sym:e1", "sym:e2", "sym:e3"] {
            store
                .insert_edge(&ResolvedEdge {
                    source_uid: src.to_string(),
                    target_uid: "sym:target".to_string(),
                    edge_type: EdgeType::Calls,
                    confidence: 0.9,
                    link_type: None,
                    evidence: vec![],
                })
                .unwrap();
        }

        let impact = detect_changes_impact(&store, &["src/target.rs".to_string()], 10, None)
            .expect("detect_changes_impact");

        assert_ne!(
            impact.gate_state,
            GateState::Ok,
            "a scan that dropped a row reported a CLEAN gate — a degraded \
             corpus made the change look safer"
        );
        assert_eq!(impact.status, AnalysisStatus::Degraded);
        assert!(
            impact
                .notifications
                .iter()
                .any(|n| n.descriptor == "store.list-symbols-incomplete"),
            "the caller must be TOLD, not just the log: {:?}",
            impact.notifications
        );
    }

    /// The counterweight `74f82da0` demanded for every wiring: a CLEAN scan
    /// must not degrade, or the signal would fire always and be worthless.
    #[test]
    fn a_clean_symbol_scan_still_reports_a_clean_gate() {
        use nestweaver_schema::{EdgeType, ResolvedEdge, Symbol, SymbolKind, Visibility};

        let store = GraphStore::in_memory().expect("in_memory store");
        let mk = |uid: &str, name: &str, file: &str, entry: bool| Symbol {
            uid: uid.to_string(),
            name: name.to_string(),
            kind: SymbolKind::Function,
            repo_uid: "repo:1".to_string(),
            file_path: file.to_string(),
            start_line: 1,
            end_line: 1,
            signature: format!("fn {name}()"),
            summary: None,
            content_hash: uid.to_string(),
            embedding: None,
            pagerank_score: None,
            is_entry_point: entry,
            entry_point_kind: None,
            visibility: Visibility::Inferred,
            type_info: None,
            framework_hint: None,
            canonical_id: None,
        };
        store
            .insert_symbol(&mk("sym:e0", "e0", "src/e0.rs", true))
            .unwrap();
        store
            .insert_symbol(&mk("sym:target", "target", "src/target.rs", false))
            .unwrap();
        store
            .insert_edge(&ResolvedEdge {
                source_uid: "sym:e0".to_string(),
                target_uid: "sym:target".to_string(),
                edge_type: EdgeType::Calls,
                confidence: 0.9,
                link_type: None,
                evidence: vec![],
            })
            .unwrap();

        let impact = detect_changes_impact(&store, &["src/target.rs".to_string()], 10, None)
            .expect("detect_changes_impact");
        assert_eq!(impact.status, AnalysisStatus::Complete);
        assert_eq!(impact.gate_state, GateState::Ok);
        assert!(
            !impact
                .notifications
                .iter()
                .any(|n| n.descriptor == "store.list-symbols-incomplete")
        );
    }

    /// nw-544: `detect-changes` and `blast-radius` must not disagree about the
    /// SAME changed files. They used to bucket risk by two unrelated measures
    /// (affected-process count vs affected-symbol count + centrality + clusters),
    /// so a CI gate built on one read green where the other read red. The
    /// fixture is the item's: an unindexed `Makefile` plus `src/a.js`, whose
    /// one function is called by five root callers (five processes — `High`
    /// under the old process bucketing, while blast-radius counts five
    /// affected symbols).
    #[test]
    fn detect_changes_and_blast_radius_agree_on_risk_and_gate() {
        use crate::blast_radius::{BlastRadiusOptions, analyze_blast_radius};
        use nestweaver_schema::{EdgeType, Repo, ResolvedEdge, Symbol, SymbolKind, Visibility};

        let store = GraphStore::in_memory().expect("in_memory store");
        store
            .insert_repo(&Repo {
                uid: "repo:1".into(),
                url: "file:///fixture".into(),
                indexed_sha: "local".into(),
                staleness_commits_behind: 0,
                instance_id: "default".into(),
                name: None,
                root_path: None,
            })
            .expect("insert repo");
        let function = |uid: &str, name: &str, file_path: &str| Symbol {
            uid: uid.to_string(),
            name: name.to_string(),
            kind: SymbolKind::Function,
            repo_uid: "repo:1".to_string(),
            file_path: file_path.to_string(),
            start_line: 1,
            end_line: 1,
            signature: format!("function {name}()"),
            summary: None,
            content_hash: format!("h-{uid}"),
            embedding: None,
            pagerank_score: None,
            is_entry_point: false,
            entry_point_kind: None,
            visibility: Visibility::Inferred,
            type_info: None,
            framework_hint: None,
            canonical_id: None,
        };
        store
            .insert_symbol(&function("sym:target", "target", "src/a.js"))
            .expect("insert target");
        for n in 0..5 {
            let uid = format!("sym:caller{n}");
            store
                .insert_symbol(&function(&uid, &format!("caller{n}"), "src/callers.js"))
                .expect("insert caller");
            store
                .insert_edge(&ResolvedEdge {
                    source_uid: uid,
                    target_uid: "sym:target".into(),
                    edge_type: EdgeType::Calls,
                    confidence: 1.0,
                    link_type: None,
                    evidence: vec![],
                })
                .expect("insert edge");
        }
        // Counterweight fixture: a leaf with no callers and no callees.
        store
            .insert_symbol(&function("sym:leaf", "leafHelper", "src/leaf.js"))
            .expect("insert leaf");

        let cases: [&[&str]; 4] = [
            &["Makefile", "src/a.js"],
            &["src/a.js"],
            &["Makefile"],
            &["src/leaf.js"],
        ];
        for files in cases {
            let strings: Vec<String> = files.iter().map(|f| f.to_string()).collect();
            let paths: Vec<std::path::PathBuf> =
                files.iter().map(std::path::PathBuf::from).collect();
            let detect = detect_changes_impact(&store, &strings, 10, None).expect("detect");
            let blast =
                analyze_blast_radius(&store, &paths, &BlastRadiusOptions::default(), None, None)
                    .expect("blast");
            assert_eq!(
                detect.risk, blast.risk_level,
                "{files:?}: detect-changes risk must equal blast-radius risk"
            );
            assert_eq!(
                detect.gate_state, blast.gate_state,
                "{files:?}: detect-changes gate must equal blast-radius gate"
            );
            if files.contains(&"Makefile") {
                // An unindexed Makefile must never read as a confident green.
                assert_ne!(detect.gate_state, GateState::Ok, "{files:?}");
                assert_ne!(detect.risk, RiskLevel::Low, "{files:?}");
                assert!(
                    detect
                        .notifications
                        .iter()
                        .any(|n| n.descriptor == "changed-file-unassessed"),
                    "{files:?}: {:?}",
                    detect.notifications
                );
            }
        }

        // COUNTERWEIGHT: a genuinely low-risk change still reads low and ok in
        // both, so agreement cannot be bought by escalating everything.
        let leaf = detect_changes_impact(&store, &["src/leaf.js".into()], 10, None).expect("leaf");
        assert_eq!(leaf.risk, RiskLevel::Low);
        assert_eq!(leaf.gate_state, GateState::Ok);
    }
    /// nw-698 fixture: `src/a.js` has five root callers (five processes and
    /// five transitive dependents); `src/leaf.js` is isolated.
    fn nw698_store() -> GraphStore {
        let store = GraphStore::in_memory().expect("in_memory store");
        nw698_populate(&store);
        store
    }

    fn nw698_populate(store: &GraphStore) {
        use nestweaver_schema::{EdgeType, Repo, ResolvedEdge, Symbol, SymbolKind, Visibility};
        store
            .insert_repo(&Repo {
                uid: "repo:1".into(),
                url: "file:///fixture".into(),
                indexed_sha: "local".into(),
                staleness_commits_behind: 0,
                instance_id: "default".into(),
                name: None,
                root_path: None,
            })
            .expect("insert repo");
        let function = |uid: &str, name: &str, file_path: &str| Symbol {
            uid: uid.to_string(),
            name: name.to_string(),
            kind: SymbolKind::Function,
            repo_uid: "repo:1".to_string(),
            file_path: file_path.to_string(),
            start_line: 1,
            end_line: 1,
            signature: format!("function {name}()"),
            summary: None,
            content_hash: format!("h-{uid}"),
            embedding: None,
            pagerank_score: None,
            is_entry_point: false,
            entry_point_kind: None,
            visibility: Visibility::Inferred,
            type_info: None,
            framework_hint: None,
            canonical_id: None,
        };
        store
            .insert_symbol(&function("sym:target", "target", "src/a.js"))
            .expect("insert target");
        for n in 0..5 {
            let uid = format!("sym:caller{n}");
            store
                .insert_symbol(&function(&uid, &format!("caller{n}"), "src/callers.js"))
                .expect("insert caller");
            store
                .insert_edge(&ResolvedEdge {
                    source_uid: uid,
                    target_uid: "sym:target".into(),
                    edge_type: EdgeType::Calls,
                    confidence: 1.0,
                    link_type: None,
                    evidence: vec![],
                })
                .expect("insert edge");
        }
        store
            .insert_symbol(&function("sym:leaf", "leafHelper", "src/leaf.js"))
            .expect("insert leaf");
    }

    fn far_deadline() -> std::time::Instant {
        std::time::Instant::now() + std::time::Duration::from_secs(60)
    }

    /// nw-698: a pure work-budget overrun follows the shared blast verdict and
    /// is disclosed; the same overrun on top of real missing evidence does not.
    #[test]
    fn work_budget_overrun_follows_blast_gate_only_when_nothing_else_is_incomplete() {
        use crate::blast_radius::{BlastRadiusOptions, analyze_blast_radius};
        let store = nw698_store();
        let paths = [std::path::PathBuf::from("src/a.js")];
        let blast =
            analyze_blast_radius(&store, &paths, &BlastRadiusOptions::default(), None, None)
                .expect("blast");
        let files = vec!["src/a.js".to_string()];
        let complete =
            detect_changes_impact_bounded(&store, &files, 10, None, far_deadline(), 2_000_000)
                .expect("complete");
        assert!(!complete.work_budget_exceeded);
        assert!(!complete.budget_only_incomplete);
        assert_eq!(complete.gate_state, blast.gate_state);
        assert_eq!(
            complete.dependent_symbol_count,
            Some(blast.affected_symbol_count)
        );
        assert_eq!(
            complete.dependent_symbol_count_lower_bound,
            blast.status != AnalysisStatus::Complete
        );
        assert_eq!(blast.affected_symbol_count, 5);
        assert_eq!(complete.affected_symbols.len(), 1);

        let limited = detect_changes_impact_bounded(&store, &files, 10, None, far_deadline(), 3)
            .expect("limited");
        assert!(limited.work_budget_exceeded);
        assert!(limited.budget_only_incomplete);
        assert_eq!(limited.status, AnalysisStatus::Partial);
        assert_eq!(limited.gate_state, blast.gate_state);
        assert_eq!(limited.gate_state, complete.gate_state);
        assert_eq!(
            limited.dependent_symbol_count,
            Some(blast.affected_symbol_count)
        );
        assert!(limited.notifications.iter().any(|n| {
            n.descriptor == "change-impact-work-budget"
                && n.message
                    .contains("Risk and gate_state come from the blast-radius verdict")
        }));

        // COUNTERWEIGHT: an unassessed Makefile makes the process leg
        // incomplete BEFORE the budget runs out, so the overrun is not "only"
        // the budget and the gate stays degraded.
        let mixed_files = vec!["Makefile".to_string(), "src/a.js".to_string()];
        let mixed =
            detect_changes_impact_bounded(&store, &mixed_files, 10, None, far_deadline(), 3)
                .expect("mixed");
        assert!(mixed.work_budget_exceeded);
        assert!(!mixed.budget_only_incomplete);
        assert_eq!(mixed.gate_state, GateState::DegradedUnknown);
    }

    /// nw-698: a budget overrun on top of a stale resolver is NOT budget-only;
    /// the gate stays degraded. Recording the generation removes the
    /// staleness and the gate then follows the blast verdict, proving
    /// staleness was the only thing holding it down.
    #[test]
    fn work_budget_overrun_on_a_stale_resolver_stays_degraded() {
        use crate::blast_radius::{BlastRadiusOptions, analyze_blast_radius};
        let dir = tempfile::tempdir().expect("tempdir");
        let db = dir.path().join("g.lbug");
        let store = GraphStore::open_or_create(&db).expect("open store");
        nw698_populate(&store);
        let files = vec!["src/a.js".to_string()];

        let stale = detect_changes_impact_bounded(&store, &files, 10, Some(&db), far_deadline(), 3)
            .expect("stale");
        assert!(stale.work_budget_exceeded);
        assert!(!stale.budget_only_incomplete);
        assert_eq!(stale.resolver_stale_repos, vec!["repo:1".to_string()]);
        assert!(stale.status >= AnalysisStatus::Degraded);
        assert_eq!(stale.gate_state, GateState::DegradedUnknown);

        crate::resolver_generation::record(&db, "repo:1").expect("record generation");
        let fresh = detect_changes_impact_bounded(&store, &files, 10, Some(&db), far_deadline(), 3)
            .expect("fresh");
        assert!(fresh.work_budget_exceeded);
        assert!(fresh.budget_only_incomplete);
        let blast = analyze_blast_radius(
            &store,
            &[std::path::PathBuf::from("src/a.js")],
            &BlastRadiusOptions::default(),
            None,
            Some(&db),
        )
        .expect("blast");
        assert_eq!(fresh.gate_state, blast.gate_state);
    }

    /// nw-698: a budget overrun on top of an incomplete symbol scan is not
    /// budget-only either; the gate stays degraded.
    #[test]
    fn work_budget_overrun_on_an_incomplete_symbol_scan_stays_degraded() {
        use nestweaver_schema::{EdgeType, ResolvedEdge, Symbol, SymbolKind, Visibility};

        let store = GraphStore::in_memory().expect("in_memory store");
        let mk = |uid: &str, name: &str, file: &str, sig: &str, entry: bool| Symbol {
            uid: uid.to_string(),
            name: name.to_string(),
            kind: SymbolKind::Function,
            repo_uid: "repo:1".to_string(),
            file_path: file.to_string(),
            start_line: 1,
            end_line: 1,
            signature: sig.to_string(),
            summary: None,
            content_hash: uid.to_string(),
            embedding: None,
            pagerank_score: None,
            is_entry_point: entry,
            entry_point_kind: None,
            visibility: Visibility::Inferred,
            type_info: None,
            framework_hint: None,
            canonical_id: None,
        };
        for s in [
            mk(
                "sym:target",
                "target",
                "src/target.rs",
                "fn target()",
                false,
            ),
            mk("sym:e0", "e0", "src/e0.rs", "fn e0()", true),
            mk("sym:e1", "e1", "src/e1.rs", "fn e1()", true),
            mk("sym:e2", "e2", "src/e2.rs", "fn e2()", true),
            mk("sym:e3", "e3", "src/e3.rs", "fn e\u{0}3()", true),
        ] {
            store.insert_symbol(&s).unwrap();
        }
        for src in ["sym:e0", "sym:e1", "sym:e2", "sym:e3"] {
            store
                .insert_edge(&ResolvedEdge {
                    source_uid: src.to_string(),
                    target_uid: "sym:target".to_string(),
                    edge_type: EdgeType::Calls,
                    confidence: 0.9,
                    link_type: None,
                    evidence: vec![],
                })
                .unwrap();
        }
        let impact = detect_changes_impact_bounded(
            &store,
            &["src/target.rs".to_string()],
            10,
            None,
            far_deadline(),
            3,
        )
        .expect("impact");
        assert!(impact.work_budget_exceeded);
        assert!(!impact.budget_only_incomplete);
        assert_eq!(impact.status, AnalysisStatus::Degraded);
        assert!(
            impact
                .notifications
                .iter()
                .any(|n| n.descriptor == "store.list-symbols-incomplete"),
            "{:?}",
            impact.notifications
        );
        assert_eq!(impact.gate_state, GateState::DegradedUnknown);
    }

    /// nw-698: the 60-second read deadline is not a work-budget overrun; the
    /// gate stays degraded and no budget-only relaxation applies.
    #[test]
    fn deadline_overrun_stays_degraded_even_with_a_complete_process_leg() {
        let store = nw698_store();
        let impact = detect_changes_impact_until(
            &store,
            &["src/a.js".to_string()],
            10,
            None,
            std::time::Instant::now(),
        )
        .expect("expired");
        assert!(impact.deadline_exceeded);
        assert_eq!(impact.gate_state, GateState::DegradedUnknown);
        assert!(!impact.budget_only_incomplete);
        assert!(
            impact.dependent_symbol_count.is_none() || impact.dependent_symbol_count_lower_bound
        );
    }

    /// nw-698: any non-budget incompleteness (unreadable rows, resolver
    /// staleness, unassessed files) forces degraded-unknown even when blast
    /// radius's own gate is ok.
    #[test]
    fn adopt_blast_verdict_degrades_for_every_non_budget_incompleteness() {
        use crate::blast_radius::{BlastRadiusOptions, analyze_blast_radius};
        let store = nw698_store();
        let verdict = analyze_blast_radius(
            &store,
            &[std::path::PathBuf::from("src/leaf.js")],
            &BlastRadiusOptions::default(),
            None,
            None,
        )
        .expect("blast");
        assert_eq!(verdict.gate_state, GateState::Ok);
        let base = detect_changes_impact_bounded(
            &store,
            &["src/leaf.js".to_string()],
            10,
            None,
            far_deadline(),
            2_000_000,
        )
        .expect("base");
        for status in [
            AnalysisStatus::Partial,
            AnalysisStatus::Degraded,
            AnalysisStatus::Failed,
        ] {
            let mut impact = base.clone();
            impact.status = status;
            impact.budget_only_incomplete = false;
            adopt_blast_verdict(&mut impact, &verdict);
            assert_eq!(impact.gate_state, GateState::DegradedUnknown, "{status:?}");
        }
        // The flag must not launder a Degraded or Failed leg.
        for status in [AnalysisStatus::Degraded, AnalysisStatus::Failed] {
            let mut impact = base.clone();
            impact.status = status;
            impact.budget_only_incomplete = true;
            adopt_blast_verdict(&mut impact, &verdict);
            assert_eq!(impact.gate_state, GateState::DegradedUnknown, "{status:?}");
        }
        let mut complete = base.clone();
        adopt_blast_verdict(&mut complete, &verdict);
        assert_eq!(complete.gate_state, GateState::Ok);
        // A changed file with no indexed symbols still follows the blast verdict.
        let unindexed = detect_changes_impact_bounded(
            &store,
            &["src/missing.js".to_string()],
            10,
            None,
            far_deadline(),
            2_000_000,
        )
        .expect("unindexed");
        let blast = analyze_blast_radius(
            &store,
            &[std::path::PathBuf::from("src/missing.js")],
            &BlastRadiusOptions::default(),
            None,
            None,
        )
        .expect("blast");
        assert_eq!(unindexed.gate_state, blast.gate_state);
        assert_eq!(unindexed.gate_state, GateState::DegradedUnknown);
    }

    /// nw-698: changed-file notifications dedupe on (descriptor, path):
    /// distinct paths both survive, wording differences for one path collapse
    /// to the more specific blast-radius message.
    #[test]
    fn changed_file_notifications_dedupe_by_descriptor_and_path() {
        let store = nw698_store();
        let verdict = crate::blast_radius::analyze_blast_radius(
            &store,
            &[std::path::PathBuf::from("src/leaf.js")],
            &crate::blast_radius::BlastRadiusOptions::default(),
            None,
            None,
        )
        .expect("blast");
        let note = |descriptor: &str, message: &str| Notification {
            level: NotificationLevel::Warning,
            descriptor: descriptor.into(),
            message: message.into(),
        };
        let mut impact = detect_changes_impact_bounded(
            &store,
            &["src/leaf.js".to_string()],
            10,
            None,
            far_deadline(),
            2_000_000,
        )
        .expect("impact");
        impact.notifications = vec![
            note(
                "changed-file-unassessed",
                "Makefile is an execution/build/configuration dependency whose effects are not covered",
            ),
            note(
                "changed-file-unassessed",
                "build/Other.mk is an execution/build/configuration dependency whose effects are not covered",
            ),
        ];
        let mut verdict = verdict;
        verdict.notifications = vec![
            note(
                "changed-file-unassessed",
                "Makefile has an unsupported or unknown file type; its impact was not assessed",
            ),
            note(
                "changed-file-unassessed",
                "build/Other.mk is an execution/build/configuration dependency whose effects are not covered",
            ),
            note(
                "changed-file-top-level-only",
                "changed file src/x.js is only top-level code (src/x.js::<module>); it calls y",
            ),
            note(
                "changed-file-top-level-only",
                "changed file src/z.js is only top-level code (src/z.js::<module>); it calls y",
            ),
        ];
        adopt_blast_verdict(&mut impact, &verdict);
        let unassessed: Vec<_> = impact
            .notifications
            .iter()
            .filter(|n| n.descriptor == "changed-file-unassessed")
            .collect();
        assert_eq!(unassessed.len(), 2, "{unassessed:?}");
        assert!(
            unassessed
                .iter()
                .any(|n| n.message.starts_with("Makefile has an unsupported")),
            "the blast-radius wording replaces the generic one: {unassessed:?}"
        );
        assert_eq!(
            impact
                .notifications
                .iter()
                .filter(|n| n.descriptor == "changed-file-top-level-only")
                .count(),
            2
        );
    }
}
