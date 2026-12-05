//! One daemon-owned reconciliation loop. Queries can wake it, never write.
use super::{
    ConnectionGuard, DaemonState, MutationWorkerOwnership, current_repo_eligibility_config,
};
use nestweaver_engine::content_reader::{ContentReader, FilesystemReader, GitBareReader};
use nestweaver_engine::manifest::{
    self, ManifestInputs, ManifestUnavailable, ManifestUnavailableReason,
};
use nestweaver_engine::worker::RepoReadPolicy;
use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, atomic::Ordering};
use std::time::{Duration, Instant};

/// D3: how long ONE repository's manifest capture may take. Each repo gets
/// its own budget, started when its capture starts — after the write gate is
/// held, for the re-captures under it — so neither a long gate wait nor the
/// other repos' captures spend it.
pub(super) const REPO_CAPTURE_BUDGET: Duration = Duration::from_secs(60);

/// D3: how long ALL the captures made under the write gate may take together
/// (the re-capture and the verification capture of one reconciliation). It
/// starts once the gate is held, so the gate hold is bounded by this, not by
/// repos × [`REPO_CAPTURE_BUDGET`] × 2.
pub(super) const PASS_CAPTURE_BUDGET: Duration = Duration::from_secs(60);

/// D3: after this many consecutive passes in which the same repository ran
/// out of its OWN budget, that repository is refused with a contention reason
/// and the others are published, so one persistently slow repository cannot
/// block every manifest rebuild (nw-705's per-repo isolation).
pub(super) const CONSECUTIVE_OVERRUNS_BEFORE_REFUSAL: u32 = 3;

/// The time budgets of one capture pass.
#[derive(Debug, Clone)]
pub(super) struct CaptureBudget {
    pub(super) repo: Duration,
    pub(super) pass: Duration,
    /// Test seam: simulated slow I/O for a named repository.
    #[cfg(test)]
    pub(super) delays: HashMap<String, Duration>,
}

impl CaptureBudget {
    pub(super) fn new(repo: Duration, pass: Duration) -> Self {
        Self {
            repo,
            pass,
            #[cfg(test)]
            delays: HashMap::new(),
        }
    }
}

impl From<Duration> for CaptureBudget {
    fn from(repo: Duration) -> Self {
        Self::new(repo, PASS_CAPTURE_BUDGET)
    }
}

/// D3: a capture ran out of its budget. The whole snapshot is deferred and
/// retried; no repository is refused and no `index --repo` remedy is named,
/// because a re-index cannot cure contention. A repository that runs out of
/// its own budget on [`CONSECUTIVE_OVERRUNS_BEFORE_REFUSAL`] passes in a row
/// is refused instead (see [`contention_refusal_reason`]).
#[derive(Debug)]
pub(super) struct CaptureDeferred {
    repo: String,
    budget: Duration,
    pass: bool,
}

impl std::fmt::Display for CaptureDeferred {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.pass {
            write!(
                f,
                "deferred: contention: the manifest captures under the write gate exceeded \
                 their {:?} pass budget at {}; the snapshot is retried and no repository is \
                 refused",
                self.budget, self.repo
            )
        } else {
            write!(
                f,
                "deferred: contention: the manifest capture of {} exceeded its {:?} budget; \
                 the snapshot is retried and no repository is refused",
                self.repo, self.budget
            )
        }
    }
}

impl std::error::Error for CaptureDeferred {}

pub(super) fn is_contention_deferral(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| cause.is::<CaptureDeferred>())
}

/// D3: the reason recorded for a repository refused for persistent
/// contention. Deterministic, so captures before and under the gate agree.
pub(super) fn contention_refusal_reason(repo_budget: Duration) -> String {
    format!(
        "contention: the manifest capture exceeded its {repo_budget:?} budget on \
         {CONSECUTIVE_OVERRUNS_BEFORE_REFUSAL} consecutive passes"
    )
}

fn contention_failure(
    repo: &nestweaver_schema::Repo,
    repo_budget: Duration,
) -> manifest::ManifestRepoFailure {
    let mut failure =
        manifest::ManifestRepoFailure::new(repo, contention_refusal_reason(repo_budget));
    // A re-index cannot cure contention; the repository is probed again.
    failure.remedy = "none needed: the repository is probed again automatically and \
                      published once its capture fits the budget"
        .to_string();
    failure
}

fn overrun_streak(state: &DaemonState, repo: &str) -> u32 {
    let overruns = state
        .manifest_recovery
        .capture_overruns
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    overruns.get(repo).copied().unwrap_or(0)
}

fn record_overrun(state: &DaemonState, repo: &str) -> u32 {
    let mut overruns = state
        .manifest_recovery
        .capture_overruns
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let streak = overruns.entry(repo.to_string()).or_insert(0);
    *streak = streak.saturating_add(1);
    *streak
}

fn clear_overruns(state: &DaemonState, repo: &str) {
    state
        .manifest_recovery
        .capture_overruns
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(repo);
}

pub(super) struct Snapshot {
    generation: u64,
    identity: nestweaver_store::PublicationIdentity,
    budget: CaptureBudget,
    inventory: String,
    debt: Option<Vec<u8>>,
    inputs: Vec<(String, ManifestInputs)>,
    /// nw-705: repositories this capture refused, each with its reason. The
    /// rebuild keeps the others current instead of failing as a whole.
    pub(super) failures: Vec<manifest::ManifestRepoFailure>,
}

pub(super) fn capture(
    state: &DaemonState,
    budget: impl Into<CaptureBudget>,
) -> anyhow::Result<Snapshot> {
    capture_within(state, budget.into(), None)
}

/// One capture pass. `pass_deadline` bounds the whole pass (the captures
/// under the write gate); each repository also has its own budget.
fn capture_within(
    state: &DaemonState,
    budget: CaptureBudget,
    pass_deadline: Option<Instant>,
) -> anyhow::Result<Snapshot> {
    let generation = state.store.graph_generation();
    let identity = state
        .store
        .publication_identity()?
        .ok_or_else(|| anyhow::anyhow!("graph publication identity is absent"))?;
    identity.validate()?;
    manifest::ensure_manifest_generation(&state.store, generation)?;
    let config = current_repo_eligibility_config(state)?;
    let limits = state
        .instance_cfg
        .as_ref()
        .map(|c| c.indexing.limits())
        .unwrap_or_default();
    let mut repos = state.store.list_repos(None)?;
    repos.sort_by(|a, b| a.uid.cmp(&b.uid));
    let mut inventory = Vec::new();
    let mut inputs = Vec::new();
    let mut failures = Vec::new();
    let mut remaining = 32 * 1024 * 1024;
    for repo in &repos {
        // D3: a repository that ran out of its own budget on enough passes in
        // a row is refused without spending the gate on it again. The
        // refused-repo probe re-tries it off the gate and clears the streak.
        if overrun_streak(state, &repo.uid) >= CONSECUTIVE_OVERRUNS_BEFORE_REFUSAL {
            failures.push(contention_failure(repo, budget.repo));
            continue;
        }
        // nw-705: each repository is captured on its own. One that is refused
        // (a policy recorded under other settings, a missing root, a
        // malformed manifest) is recorded by name and the rest are still
        // rebuilt; it used to fail the capture for EVERY repo. A refused
        // repo's partial reads do not spend the shared budget.
        let mut bytes = remaining;
        let own_deadline = Instant::now() + budget.repo;
        let deadline = pass_deadline.map_or(own_deadline, |pass| pass.min(own_deadline));
        #[cfg(test)]
        if let Some(delay) = budget.delays.get(&repo.uid) {
            std::thread::sleep(*delay);
        }
        match capture_repo(state, config.as_ref(), limits, repo, &mut bytes, deadline) {
            Ok((policy, captured)) => {
                clear_overruns(state, &repo.uid);
                remaining = bytes;
                inventory.push(serde_json::json!({ "repo": repo, "policy": policy }));
                inputs.push((repo.uid.clone(), captured));
            }
            Err(error) if manifest::is_manifest_capture_deadline(&error) => {
                // The pass budget ran out: no single repository is to blame.
                if pass_deadline.is_some_and(|pass| Instant::now() >= pass && pass < own_deadline) {
                    return Err(CaptureDeferred {
                        repo: repo.uid.clone(),
                        budget: budget.pass,
                        pass: true,
                    }
                    .into());
                }
                let streak = record_overrun(state, &repo.uid);
                if streak >= CONSECUTIVE_OVERRUNS_BEFORE_REFUSAL {
                    let failure = contention_failure(repo, budget.repo);
                    tracing::warn!(
                        repo = %repo.uid,
                        reason = %failure.reason,
                        "manifest rebuild refused a persistently slow repository; the others \
                         are published"
                    );
                    failures.push(failure);
                    continue;
                }
                return Err(CaptureDeferred {
                    repo: repo.uid.clone(),
                    budget: budget.repo,
                    pass: false,
                }
                .into());
            }
            Err(error) => {
                let failure = manifest::ManifestRepoFailure::new(repo, format!("{error:#}"));
                tracing::warn!(
                    repo = %repo.uid,
                    reason = %failure.reason,
                    remedy = %failure.remedy,
                    "manifest rebuild refused a repository; the others stay current"
                );
                failures.push(failure);
            }
        }
    }
    manifest::ensure_manifest_generation(&state.store, generation)?;
    Ok(Snapshot {
        generation,
        identity,
        budget,
        inventory: serde_json::to_string(&inventory)?,
        debt: manifest::manifest_debt_revision(&state.db_path)?,
        inputs,
        failures,
    })
}

/// Capture one repository's manifest inputs, or say why it cannot be.
fn capture_repo(
    state: &DaemonState,
    config: Option<&Arc<nestweaver_engine::InstanceConfig>>,
    limits: nestweaver_engine::index_limits::IndexLimits,
    repo: &nestweaver_schema::Repo,
    remaining: &mut usize,
    deadline: Instant,
) -> anyhow::Result<(Option<String>, ManifestInputs)> {
    let root = repo.local_root().map(Path::new);
    let reader: Box<dyn ContentReader> = if let Some(root) = root {
        let unskip = config
            .map(|c| c.unskip_names_for(&repo.url, Some(root)))
            .unwrap_or(&[]);
        let excludes = config
            .map(|c| c.exclude_globs_for(&repo.url, Some(root)))
            .unwrap_or(&[]);
        Box::new(
            FilesystemReader::with_limits(root, limits)
                .unskipping(unskip)
                .excluding(excludes)?
                .strict_enumeration(),
        )
    } else {
        anyhow::ensure!(
            state.server_mode,
            "{}: no recorded local source root",
            repo.uid
        );
        anyhow::ensure!(
            !repo.indexed_sha.is_empty(),
            "{}: no completed bare revision",
            repo.uid
        );
        let workspace = nestweaver_engine::bare_clone::BareCloneWorkspace {
            root: super::bare_clone_root(
                &state.db_path,
                state
                    .instance_cfg
                    .as_ref()
                    .map(|c| c.workspace.path.as_str()),
            ),
            credential_method: None,
        };
        let clones = workspace.list_clones()?;
        let mut matching = clones
            .into_iter()
            .filter(|clone| clone.url.trim_end_matches('/') == repo.url.trim_end_matches('/'));
        let clone = matching
            .next()
            .ok_or_else(|| anyhow::anyhow!("{}: recorded bare clone is unavailable", repo.uid))?;
        anyhow::ensure!(
            matching.next().is_none(),
            "{}: multiple recorded bare clones",
            repo.uid
        );
        // nw-908: the SAME policy the worker indexed this clone under
        // (`RepoReadPolicy::for_url` + `apply`), or the recomputed fingerprint
        // would never match the recorded one for a repo with an exclude or
        // unskip. Applied before `local_objects_only`, which consumes the reader.
        let policy = config
            .map(|c| RepoReadPolicy::for_url(c, &repo.url))
            .unwrap_or_default();
        Box::new(
            policy
                .apply(GitBareReader::with_limits(
                    &clone.path,
                    &repo.indexed_sha,
                    limits,
                ))?
                .local_objects_only(),
        )
    };
    let policy = state.store.get_repo_index_policy(&repo.uid)?;
    // nw-680: a policy recorded under a SUPERSEDED fingerprint version, with
    // the same configured parameters, is accepted. Demanding the current
    // version meant that after nw-652's v2 bump any one repo not yet
    // re-indexed failed this capture for EVERY repo, so the sidecar stayed at
    // its old generation and the debt was never paid. The trade-off: such a
    // repo's graph may still lack a non-build `target/` (what v2 restores on
    // its next index), and a manifest inside one is captured here anyway,
    // which can add an entry root, never remove one. A policy that differs in
    // its configured parameters still refuses (nw-705: this repo only).
    let accepted = policy.as_deref().is_some_and(|recorded| {
        recorded == reader.eligibility_fingerprint()
            || reader
                .superseded_eligibility_fingerprints()
                .iter()
                .any(|old| old == recorded)
    });
    anyhow::ensure!(
        accepted,
        "{}: recorded source eligibility is absent or differs from current configuration; \
         re-index it with `nestweaver index --repo <path>`",
        repo.uid
    );
    let captured = manifest::capture_manifest_inputs(reader.as_ref(), remaining, deadline)
        .map_err(|e| e.context(repo.uid.clone()))?;
    Ok((policy, captured))
}

pub(super) fn reconcile(state: &DaemonState, before: Snapshot) -> anyhow::Result<()> {
    // The daemon gate excludes graph writers. The store publication lease also
    // excludes snapshot/publication owners that hold a different outer gate.
    let lease = state
        .store
        .try_acquire_index_publication_lease()?
        .ok_or_else(|| anyhow::anyhow!("publication owner is active"))?;
    lease.ensure_clean_for_snapshot()?;
    if let Err(problem) = manifest::current_manifest_snapshot(&state.store, &state.db_path) {
        anyhow::ensure!(
            problem.retryable,
            "refusing to replace a non-recoverable artifact: {problem}"
        );
    }
    // D3: one budget for every capture made while the gate is held.
    let pass_deadline = Instant::now() + before.budget.pass;
    let after = capture_within(state, before.budget.clone(), Some(pass_deadline))?;
    anyhow::ensure!(
        before.generation == after.generation
            && before.identity == after.identity
            && before.inventory == after.inventory
            && before.debt == after.debt
            && before.inputs == after.inputs
            && before.failures == after.failures,
        "manifest sources changed during derivation; retrying a fresh snapshot"
    );
    drop(before);
    let manifests: HashMap<_, _> = after
        .inputs
        .iter()
        .map(|(uid, inputs)| (uid.clone(), manifest::parse_manifest(inputs)))
        .collect();
    if after.debt.is_none() {
        manifest::mark_manifest_reconciliation_pending(
            &state.db_path,
            "complete manifest derivation",
        )?;
    }
    let publication_debt = manifest::manifest_debt_revision(&state.db_path)?;
    // nw-705: the refused repositories travel in the same envelope as the
    // manifests (review M4), so no reader can take a partial snapshot as
    // complete coverage.
    manifest::save_manifest_snapshot_for_db(
        &manifest::ManifestSnapshot {
            repos: manifests,
            failures: after.failures.clone(),
        },
        &state.store,
        &state.db_path,
    )?;
    // Fail closed if an external editor changed bytes during the atomic save.
    // Leave durable debt; never let the new envelope hide this pending work.
    let verified = capture_within(state, after.budget.clone(), Some(pass_deadline))?;
    if after.identity != verified.identity
        || after.generation != verified.generation
        || after.inventory != verified.inventory
        || after.inputs != verified.inputs
        || after.failures != verified.failures
        || publication_debt != verified.debt
    {
        manifest::mark_manifest_reconciliation_pending(
            &state.db_path,
            "source changed during publication",
        )?;
        anyhow::bail!("manifest sources changed during publication");
    }
    nestweaver_store::durable_sidecar::remove_file_durable_if_exists(
        &manifest::manifest_debt_path(&state.db_path),
    )?;
    Ok(())
}

/// Review M5: first and longest wait between probes of refused repos.
const PARTIAL_PROBE_BACKOFF_MIN: Duration = Duration::from_secs(30);
const PARTIAL_PROBE_BACKOFF_MAX: Duration = Duration::from_secs(30 * 60);

fn next_partial_backoff(current: Duration) -> Duration {
    current.saturating_mul(2).min(PARTIAL_PROBE_BACKOFF_MAX)
}

/// Review M5: probe only the refused repositories. True when one is gone,
/// now captures, or is refused for a different reason — a full rebuild then
/// publishes the change. Each probe gets its own budget and deadline, so
/// the healthy repos are not re-listed.
pub(super) fn refused_repos_changed(
    state: &DaemonState,
    failures: &[manifest::ManifestRepoFailure],
) -> bool {
    let Ok(repos) = state.store.list_repos(None) else {
        return true;
    };
    let Ok(config) = current_repo_eligibility_config(state) else {
        return true;
    };
    let limits = state
        .instance_cfg
        .as_ref()
        .map(|c| c.indexing.limits())
        .unwrap_or_default();
    failures.iter().any(|failure| {
        let Some(repo) = repos.iter().find(|r| r.uid == failure.repo_uid) else {
            return true;
        };
        let mut budget = 32 * 1024 * 1024;
        let deadline = Instant::now() + REPO_CAPTURE_BUDGET;
        match capture_repo(state, config.as_ref(), limits, repo, &mut budget, deadline) {
            Ok(_) => {
                // D3: a repository refused for contention is captured again
                // by the full rebuild this triggers.
                clear_overruns(state, &repo.uid);
                true
            }
            // D3: still too slow; a contention refusal stands.
            Err(error)
                if manifest::is_manifest_capture_deadline(&error)
                    && failure.reason.starts_with("contention: ") =>
            {
                false
            }
            Err(error) => format!("{error:#}") != failure.reason,
        }
    })
}

/// D3: report a capture deferred by contention as `deferred`, with the
/// contention message, rather than as refused repositories.
fn publish_contention(
    runtime: &manifest::ManifestRecoveryRuntime,
    state: &DaemonState,
    attempts: u32,
    error: &anyhow::Error,
) {
    tracing::info!(error = %format_args!("{error:#}"), "manifest reconciliation deferred");
    runtime.publish(
        "deferred",
        attempts,
        Some(30),
        Some(ManifestUnavailable::new(
            ManifestUnavailableReason::PendingSourceChange,
            state.store.graph_generation(),
            format!("{error:#}"),
        )),
    );
}

/// nw-823: reconcile attempts admitted before the budget is spent.
const RETRY_ATTEMPTS: u32 = 3;

const TRANSIENT_PREFIX: &str = "generation moved; recovery is retrying";

/// nw-823: consecutive reconcile attempts that each saw a different graph
/// generation before the reassurance is replaced by a statement that the
/// graph is being rewritten continuously.
pub(super) const MOVING_ATTEMPTS_BEFORE_ESCALATION: u32 = 10;

fn still_changing_message() -> String {
    format!(
        "generation still changing after {MOVING_ATTEMPTS_BEFORE_ESCALATION} recovery attempts; \
         the graph is being rewritten continuously (an active index or watcher). Recovery keeps \
         retrying; if this persists with no indexing in progress, re-index with \
         `nestweaver index --repo <path> --force`"
    )
}

/// nw-823: the message a user sees while recovery is retrying a generation
/// that moved. The generation numbers stay; the `--force` re-index advice is
/// replaced by the statement that recovery is retrying, but only for the
/// stale-generation reason: any other reason has the advice stripped and
/// makes no claim. Idempotent.
pub(super) fn transient_recovery_message(
    reason: &ManifestUnavailableReason,
    message: &str,
) -> String {
    if message.starts_with(TRANSIENT_PREFIX) || message.starts_with(STILL_CHANGING_PREFIX) {
        return message.to_string();
    }
    let stripped = manifest::without_force_index_advice(message);
    if *reason == ManifestUnavailableReason::StaleGeneration {
        format!("{TRANSIENT_PREFIX}: {stripped}")
    } else {
        stripped
    }
}

const STILL_CHANGING_PREFIX: &str = "generation still changing after";

/// nw-823: whether the generation of this attempt differs from the previous
/// attempt's. The first sighting (`None`) counts as moved.
pub(super) fn generation_moved(previous: Option<u64>, current: u64) -> bool {
    previous != Some(current)
}

/// nw-823: what an attempt's generation says about the failure it follows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum GenerationTrend {
    /// Same generation as the previous attempt: a stable condition, so the
    /// remedy is shown.
    Stable,
    /// The generation moved: recovery is retrying and will likely succeed.
    Moving,
    /// The generation has moved on every one of the last
    /// [`MOVING_ATTEMPTS_BEFORE_ESCALATION`] attempts.
    StillChanging,
}

/// nw-823: the generation the previous attempt saw and how many attempts in
/// a row saw a new one. Reset on success; kept across a cooldown re-arm.
#[derive(Default)]
pub(super) struct GenerationWatch {
    last: Option<u64>,
    consecutive_moved: u32,
}
impl GenerationWatch {
    pub(super) fn observe(&mut self, current: u64) -> GenerationTrend {
        let moved = generation_moved(self.last, current);
        self.last = Some(current);
        if !moved {
            self.consecutive_moved = 0;
            return GenerationTrend::Stable;
        }
        self.consecutive_moved = self.consecutive_moved.saturating_add(1);
        if self.consecutive_moved >= MOVING_ATTEMPTS_BEFORE_ESCALATION {
            GenerationTrend::StillChanging
        } else {
            GenerationTrend::Moving
        }
    }
    pub(super) fn reset(&mut self) {
        *self = Self::default();
    }
}

/// nw-823: the transient form of a problem. Reason, generations and
/// `retryable` are kept; only the message changes.
pub(super) fn transient_recovery_problem(mut problem: ManifestUnavailable) -> ManifestUnavailable {
    problem.message = transient_recovery_message(&problem.reason, &problem.message);
    problem
}

/// nw-823: whether a published recovery status is still retrying something
/// that can succeed. True only for a retryable error in `running` (an attempt
/// is in flight, including the last one), or in `retry_scheduled` or
/// `deferred` with attempts left, and only when the generation was not
/// stable across attempts. `blocked`, an exhausted budget and a stable
/// generation keep the real remedy.
pub(super) fn recovery_is_actively_retrying(status: &manifest::ManifestRecoveryStatus) -> bool {
    status.error.as_ref().is_some_and(|error| error.retryable)
        && !status.generation_stable
        && match status.state {
            "running" => status.attempts <= RETRY_ATTEMPTS,
            "retry_scheduled" | "deferred" => status.attempts < RETRY_ATTEMPTS,
            _ => false,
        }
}

/// nw-823: publish the state of a reconcile attempt. The remedy-free
/// transient text is used only while the generation moved and the state is
/// still retrying (`running`, `retry_scheduled`); `blocked` and a stable
/// generation keep the problem as it is, with its remedy.
pub(super) fn publish_attempt(
    runtime: &manifest::ManifestRecoveryRuntime,
    state: &'static str,
    attempts: u32,
    delay: Option<u64>,
    problem: ManifestUnavailable,
    trend: GenerationTrend,
) {
    let problem = if trend == GenerationTrend::Stable || state == "blocked" {
        problem
    } else if trend == GenerationTrend::StillChanging
        && problem.reason == ManifestUnavailableReason::StaleGeneration
    {
        ManifestUnavailable {
            message: still_changing_message(),
            ..problem
        }
    } else {
        transient_recovery_problem(problem)
    };
    runtime.publish_with(
        state,
        attempts,
        delay,
        Some(problem),
        trend == GenerationTrend::Stable,
    );
}

/// Three immediate attempts, then a cooldown that can recover from repaired
/// storage even when the source and graph have not changed.
#[derive(Default)]
struct RetryBudget {
    attempts: u32,
    resume_at: Option<Instant>,
}
impl RetryBudget {
    fn admit(&mut self, now: Instant) -> bool {
        if let Some(resume_at) = self.resume_at {
            if now < resume_at {
                return false;
            }
            self.attempts = 0;
            self.resume_at = None;
        }
        if self.attempts >= RETRY_ATTEMPTS {
            self.resume_at = Some(now + Duration::from_secs(30));
            return false;
        }
        self.attempts += 1;
        true
    }
}

pub(super) async fn run(state: Arc<DaemonState>) {
    let runtime = Arc::clone(&state.manifest_recovery);
    if state.read_only {
        runtime.publish("upstream_owned", 0, None, None);
        return;
    }
    let mut shutdown = state.shutdown_tx.subscribe();
    let mut last_key = String::new();
    // nw-705: the capture key a partial rebuild last settled, and when the
    // refused repositories were last probed again.
    let mut settled_key = String::new();
    let mut last_partial_probe: Option<Instant> = None;
    // Review M5: how long until the refused repos are probed again. Doubles
    // on each probe that finds nothing changed; reset whenever any other
    // path runs (a re-index marks debt, which takes that path).
    let mut partial_backoff = PARTIAL_PROBE_BACKOFF_MIN;
    let mut retry = RetryBudget::default();
    // nw-823: the graph generation the previous reconcile attempt saw. An
    // attempt that sees the same generation again is a stable condition.
    let mut generation_watch = GenerationWatch::default();
    let mut delay = 0;
    loop {
        if state.shutdown_started.load(Ordering::SeqCst) || *shutdown.borrow() {
            break;
        }
        tokio::select! {
            _ = shutdown.changed() => break,
            _ = tokio::time::sleep(Duration::from_secs(delay)) => {},
            _ = runtime.wake.notified(), if retry.attempts == 0 && delay <= 2 => {},
        }
        if state.shutdown_started.load(Ordering::SeqCst) {
            break;
        }
        if let Err(error) = state.store.verify_backing_file() {
            runtime.publish(
                "blocked",
                retry.attempts,
                None,
                Some(ManifestUnavailable::new(
                    ManifestUnavailableReason::SourceUnavailable,
                    state.store.graph_generation(),
                    error.to_string(),
                )),
            );
            break;
        }
        let inspect_state = Arc::clone(&state);
        let health = tokio::task::spawn_blocking(move || {
            manifest::current_manifest_snapshot(&inspect_state.store, &inspect_state.db_path)
        })
        .await;
        let problem = match health {
            Ok(Ok(_)) => {
                let failures = manifest::load_manifest_failures(&state.db_path);
                if failures.is_empty() {
                    runtime.publish("ready", 0, None, None);
                    generation_watch.reset();
                    retry = RetryBudget::default();
                    last_key.clear();
                    settled_key.clear();
                    last_partial_probe = None;
                    partial_backoff = PARTIAL_PROBE_BACKOFF_MIN;
                    delay = 2;
                    continue;
                }
                // nw-705: the other repositories are current; keep naming the
                // refused ones. Review M5: re-probe ONLY those repos, with
                // exponential backoff, and rebuild only when one changed, so
                // a repo that stays broken costs neither a full listing every
                // 30 s nor a flapping deadline.
                let partial = ManifestUnavailable::new(
                    ManifestUnavailableReason::IncompleteCoverage,
                    state.store.graph_generation(),
                    manifest::describe_manifest_failures(&failures),
                );
                runtime.publish(
                    "partial",
                    0,
                    Some(partial_backoff.as_secs()),
                    Some(partial.clone()),
                );
                delay = 2;
                if last_partial_probe.is_some_and(|at| at.elapsed() < partial_backoff) {
                    continue;
                }
                last_partial_probe = Some(Instant::now());
                let probe_state = Arc::clone(&state);
                let changed = tokio::task::spawn_blocking(move || {
                    refused_repos_changed(&probe_state, &failures)
                })
                .await
                .unwrap_or(true);
                if !changed {
                    partial_backoff = next_partial_backoff(partial_backoff);
                    continue;
                }
                partial_backoff = PARTIAL_PROBE_BACKOFF_MIN;
                partial
            }
            Ok(Err(error)) => {
                partial_backoff = PARTIAL_PROBE_BACKOFF_MIN;
                last_partial_probe = None;
                error
            }
            Err(error) => {
                tracing::error!(%error, "manifest inspection worker failed");
                delay = 4;
                continue;
            }
        };
        if !problem.retryable || problem.reason == ManifestUnavailableReason::PublicationInProgress
        {
            runtime.publish(
                if problem.retryable {
                    "deferred"
                } else {
                    "blocked"
                },
                retry.attempts,
                problem.retryable.then_some(2),
                Some(problem),
            );
            delay = 2;
            continue;
        }
        let capture_state = Arc::clone(&state);
        let snapshot =
            tokio::task::spawn_blocking(move || capture(&capture_state, REPO_CAPTURE_BUDGET)).await;
        let snapshot = match snapshot {
            Ok(Ok(snapshot)) => snapshot,
            Ok(Err(error)) if is_contention_deferral(&error) => {
                publish_contention(&runtime, &state, retry.attempts, &error);
                delay = 30;
                continue;
            }
            other => {
                let message = match other {
                    Ok(Err(e)) => format!("{e:#}"),
                    Err(e) => e.to_string(),
                    _ => unreachable!(),
                };
                runtime.publish(
                    "blocked",
                    retry.attempts,
                    None,
                    Some(ManifestUnavailable::new(
                        ManifestUnavailableReason::SourceUnavailable,
                        state.store.graph_generation(),
                        message,
                    )),
                );
                // Source probes rearm after files/configuration are repaired,
                // without requiring another request or manual reindex.
                delay = 30;
                continue;
            }
        };
        let source_digests: Vec<_> = snapshot
            .inputs
            .iter()
            .map(|(uid, inputs)| (uid, inputs.digest()))
            .collect();
        let key = format!(
            "{}:{}:{:?}:{:?}:{:?}",
            snapshot.generation,
            snapshot.inventory,
            snapshot.debt,
            source_digests,
            snapshot.failures
        );
        if key == settled_key {
            // Nothing changed since the partial rebuild that recorded these
            // refusals: no rewrite, no write lease.
            continue;
        }
        if key != last_key {
            retry = RetryBudget::default();
            last_key = key.clone();
        }
        let partial = !snapshot.failures.is_empty();
        if !retry.admit(Instant::now()) {
            runtime.publish("deferred", retry.attempts, Some(30), Some(problem));
            delay = 30;
            continue;
        }
        // nw-823: this attempt follows a moved generation (or is the first
        // sighting) when the generation differs from the previous attempt's.
        let trend = generation_watch.observe(problem.expected_generation);
        publish_attempt(&runtime, "running", retry.attempts, None, problem, trend);
        let guard = match ConnectionGuard::background_write(&state) {
            Ok(guard) => guard,
            Err(_) => break,
        };
        let lease = state.write_gate.lock("manifest_reconciliation").await;
        let repair_state = Arc::clone(&state);
        let result = tokio::task::spawn_blocking(move || {
            let _ownership = MutationWorkerOwnership {
                _write_lease: lease,
                _connection_guard: guard,
            };
            reconcile(&repair_state, snapshot)
        })
        .await;
        match result {
            Ok(Ok(())) => {
                if partial {
                    settled_key = key;
                    last_partial_probe = Some(Instant::now());
                } else {
                    runtime.publish("ready", retry.attempts, None, None);
                }
                generation_watch.reset();
                retry = RetryBudget::default();
                last_key.clear();
                delay = 2;
            }
            Ok(Err(error)) if is_contention_deferral(&error) => {
                // D3: contention is not a failed attempt. It does not spend
                // the retry budget or end in "blocked".
                retry = RetryBudget::default();
                publish_contention(&runtime, &state, 0, &error);
                delay = 30;
            }
            other => {
                let message = match other {
                    Ok(Err(e)) => format!("{e:#}"),
                    Err(e) => e.to_string(),
                    _ => unreachable!(),
                };
                delay = 1 << (retry.attempts - 1);
                let retrying = retry.attempts < RETRY_ATTEMPTS;
                let problem = ManifestUnavailable::new(
                    ManifestUnavailableReason::PendingSourceChange,
                    state.store.graph_generation(),
                    message,
                );
                publish_attempt(
                    &runtime,
                    if retrying {
                        "retry_scheduled"
                    } else {
                        "blocked"
                    },
                    retry.attempts,
                    retrying.then_some(delay),
                    problem,
                    trend,
                );
            }
        }
    }
    runtime.publish("stopped", retry.attempts, None, None);
}

#[cfg(test)]
mod retry_tests {
    use super::*;

    #[test]
    fn partial_probe_backoff_doubles_to_thirty_minutes() {
        let mut backoff = PARTIAL_PROBE_BACKOFF_MIN;
        let mut seen = vec![backoff.as_secs()];
        for _ in 0..8 {
            backoff = next_partial_backoff(backoff);
            seen.push(backoff.as_secs());
        }
        assert_eq!(seen, [30, 60, 120, 240, 480, 960, 1800, 1800, 1800]);
    }

    #[test]
    fn exhausted_budget_rearms_after_cooldown_without_source_change() {
        let now = Instant::now();
        let mut retry = RetryBudget::default();
        for expected in 1..=3 {
            assert!(retry.admit(now));
            assert_eq!(retry.attempts, expected);
        }
        assert!(!retry.admit(now));
        assert!(!retry.admit(now + Duration::from_secs(29)));
        assert!(retry.admit(now + Duration::from_secs(30)));
        assert_eq!(retry.attempts, 1);
        assert!(retry.admit(now + Duration::from_secs(31)));
        assert!(retry.admit(now + Duration::from_secs(33)));
        assert!(!retry.admit(now + Duration::from_secs(37)));
    }

    fn stale(generation: u64) -> ManifestUnavailable {
        ManifestUnavailable::new(
            ManifestUnavailableReason::StaleGeneration,
            generation,
            "repo_manifest stale artifact generation 7, expected 9; re-index with \
             `nestweaver index --repo <path> --force`",
        )
    }

    #[test]
    fn transient_problem_keeps_numbers_reason_and_retryability() {
        let original = stale(9);
        let transient = transient_recovery_problem(original.clone());
        assert_eq!(transient.reason, original.reason);
        assert_eq!(transient.expected_generation, 9);
        assert_eq!(transient.actual_generation, original.actual_generation);
        assert!(transient.retryable);
        assert!(
            transient
                .message
                .contains("generation moved; recovery is retrying")
        );
        assert!(transient.message.contains("generation 7, expected 9"));
        assert!(!transient.message.contains("--force"));
        assert!(!transient.message.contains("re-index"));
        // Idempotent.
        assert_eq!(transient_recovery_problem(transient.clone()), transient);
    }

    #[test]
    fn other_problems_are_unchanged_by_the_transient_form() {
        let corrupt = ManifestUnavailable::new(
            ManifestUnavailableReason::Corrupt,
            3,
            "invalid artifact envelope",
        );
        assert_eq!(transient_recovery_problem(corrupt.clone()), corrupt);
    }

    #[test]
    fn a_retryable_problem_of_another_reason_is_stripped_without_the_claim() {
        let pending = ManifestUnavailable::new(
            ManifestUnavailableReason::PendingSourceChange,
            4,
            "refusing to replace an artifact; re-index with \
             `nestweaver index --repo <path> --force`",
        );
        let transient = transient_recovery_problem(pending.clone());
        assert_eq!(transient.message, "refusing to replace an artifact");
        assert!(!transient.message.contains("generation moved"));
        assert_eq!(transient.reason, pending.reason);
    }

    #[test]
    fn a_generation_moved_on_first_sighting_and_on_change_only() {
        assert!(generation_moved(None, 5));
        assert!(!generation_moved(Some(5), 5));
        assert!(generation_moved(Some(5), 6));
        assert!(generation_moved(Some(6), 5));
    }

    #[test]
    fn the_generation_watch_tracks_movement_and_resets_on_success() {
        let mut watch = GenerationWatch::default();
        assert_eq!(watch.observe(5), GenerationTrend::Moving);
        assert_eq!(watch.observe(5), GenerationTrend::Stable);
        assert_eq!(watch.observe(6), GenerationTrend::Moving);
        // A cooldown re-arm touches nothing: the same generation afterwards
        // is still a stable condition.
        assert_eq!(watch.observe(6), GenerationTrend::Stable);
        assert_eq!(watch.observe(6), GenerationTrend::Stable);
        // After ready or a successful reconcile the next sighting is a first.
        watch.reset();
        assert_eq!(watch.observe(6), GenerationTrend::Moving);
    }

    #[test]
    fn a_continuously_moving_generation_escalates_at_the_threshold() {
        let mut watch = GenerationWatch::default();
        for generation in 1..MOVING_ATTEMPTS_BEFORE_ESCALATION {
            assert_eq!(
                watch.observe(u64::from(generation)),
                GenerationTrend::Moving,
                "attempt {generation}"
            );
        }
        let last = u64::from(MOVING_ATTEMPTS_BEFORE_ESCALATION);
        assert_eq!(watch.observe(last), GenerationTrend::StillChanging);
        assert_eq!(watch.observe(last + 1), GenerationTrend::StillChanging);
        // An unchanged generation ends the streak; the count starts over.
        assert_eq!(watch.observe(last + 1), GenerationTrend::Stable);
        assert_eq!(watch.observe(last + 2), GenerationTrend::Moving);
    }

    #[test]
    fn publish_attempt_escalates_only_a_stale_generation_that_keeps_moving() {
        let runtime = manifest::ManifestRecoveryRuntime::default();
        publish_attempt(
            &runtime,
            "running",
            1,
            None,
            stale(9),
            GenerationTrend::StillChanging,
        );
        let message = runtime.status().error.unwrap().message;
        assert!(
            message.starts_with(
                "generation still changing after 10 recovery attempts; the graph is being \
                 rewritten continuously (an active index or watcher). Recovery keeps retrying; \
                 if this persists with no indexing in progress, re-index with \
                 `nestweaver index --repo <path> --force`"
            ),
            "{message}"
        );
        assert!(!runtime.status().generation_stable);
        // The threshold sits between 9 and 10 moved attempts.
        publish_attempt(
            &runtime,
            "running",
            1,
            None,
            stale(9),
            GenerationTrend::Moving,
        );
        let message = runtime.status().error.unwrap().message;
        assert!(message.starts_with(TRANSIENT_PREFIX), "{message}");
        assert!(!message.contains("--force"), "{message}");
        // Disclosure does not rewrite the escalated text.
        assert_eq!(
            transient_recovery_message(
                &ManifestUnavailableReason::StaleGeneration,
                &still_changing_message()
            ),
            still_changing_message()
        );
    }

    #[test]
    fn only_a_still_retrying_moving_status_counts_as_actively_retrying() {
        let status = |state: &'static str, attempts, stable| {
            let runtime = manifest::ManifestRecoveryRuntime::default();
            runtime.publish_with(state, attempts, None, Some(stale(9)), stable);
            runtime.status()
        };
        assert!(recovery_is_actively_retrying(&status("running", 1, false)));
        assert!(recovery_is_actively_retrying(&status("running", 3, false)));
        assert!(recovery_is_actively_retrying(&status(
            "retry_scheduled",
            2,
            false
        )));
        assert!(!recovery_is_actively_retrying(&status(
            "retry_scheduled",
            3,
            false
        )));
        assert!(!recovery_is_actively_retrying(&status(
            "deferred", 3, false
        )));
        assert!(!recovery_is_actively_retrying(&status("blocked", 3, false)));
        assert!(!recovery_is_actively_retrying(&status("running", 2, true)));
        let runtime = manifest::ManifestRecoveryRuntime::default();
        runtime.publish("running", 1, None, None);
        assert!(!recovery_is_actively_retrying(&runtime.status()));
    }
}
