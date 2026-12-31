use super::{
    ConnectionGuard, DaemonState, EffectiveConfigProvenance, current_repo_eligibility_config,
};
use anyhow::{Context, ensure};
use nestweaver_engine::git_cmd::{LOCAL_GIT_POLL_TIMEOUT, LOCAL_GIT_VALIDATION_TIMEOUT};
use nestweaver_engine::index::{
    BackgroundIndexInputsChanged, IndexOptions, index_directory_in_background_with_retry,
};
use nestweaver_engine::jobs::{LocalIndexClaim, LocalIndexQueue};
use nestweaver_schema::Repo;
use nestweaver_store::GraphStore;
use std::path::Path;
use std::process::Output;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

type EmbedOnChange = Mutex<Option<Box<dyn Fn() + Send>>>;

// Small saves keep the watcher's existing low-latency delta path. A directory
// event can represent thousands of files, so also check Git when HEAD moves.
const CATCH_UP_PATHS: usize = 512;
const HEAD_POLL_INTERVAL: Duration = Duration::from_secs(5);
const HEAD_PROBE_BUDGET: usize = 8;
const WATCHED_HEAD_GRACE: Duration = Duration::from_secs(12);

pub(super) fn open(store: &GraphStore, db: &Path) -> anyhow::Result<Mutex<LocalIndexQueue>> {
    let path = super::lifecycle::local_index_queue_path(db)?;
    match std::fs::symlink_metadata(&path) {
        Ok(metadata) => ensure!(
            metadata.file_type().is_file(),
            "local reindex queue path is not a regular file: {}",
            path.display()
        ),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    let identity = store
        .publication_identity()?
        .context("local reindex store has no publication identity")?;
    let binding = identity.publication_uuid;
    #[cfg(unix)]
    let binding = {
        use std::os::unix::fs::MetadataExt;

        // Restoring an older copy can retain the graph's publication UUID.
        // Restore replaces the file, whereas an ordinary restart retains it.
        let file = std::fs::metadata(db)?;
        format!("{binding}:{}:{}", file.dev(), file.ino())
    };
    let queue = LocalIndexQueue::open(&path)?;
    queue.bind_publication(&binding)?;
    queue.recover_interrupted()?;
    Ok(Mutex::new(queue))
}

pub(super) fn enqueue(
    queue: &Mutex<LocalIndexQueue>,
    store: &GraphStore,
    repo_uid: &str,
    instance_id: &str,
    root: &Path,
    (source_count, source_events, check_head, startup_drift): (usize, bool, bool, bool),
) -> anyhow::Result<bool> {
    let Some(repo) = store.lookup_repo(repo_uid)? else {
        return Ok(false);
    };
    if !repo
        .local_root()
        .is_some_and(|path| Path::new(path) == root)
    {
        return Ok(false);
    }
    let head = (check_head && root.join(".git").exists())
        .then(|| nestweaver_engine::git_diff::current_head_sha(root).ok())
        .flatten()
        .filter(|head| *head != repo.indexed_sha);
    let already_pending = queue
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .has_pending(repo_uid)?;
    let needs_catch_up = !already_pending
        && (startup_drift
            || source_count >= CATCH_UP_PATHS
            || head.as_deref().is_some_and(|head| {
                nestweaver_engine::git_diff::detect_changes(root, &repo.indexed_sha, head)
                    .is_ok_and(|changes| changes.len() >= CATCH_UP_PATHS)
            }));
    if !already_pending && !needs_catch_up {
        return Ok(false);
    }
    // A Git job needs an authorized checkout with a commit. Leave unborn
    // checkouts and refused identities to the guarded inline watcher.
    if !already_pending && root.join(".git").try_exists()? {
        let shutdown = AtomicBool::new(false);
        if checkout_matches_identity(&repo, root, &shutdown, LOCAL_GIT_POLL_TIMEOUT) != Some(true)
            || checkout_head(root, &shutdown, LOCAL_GIT_POLL_TIMEOUT).is_none()
        {
            return Ok(false);
        }
    }
    if needs_catch_up || startup_drift || source_events || head.is_some() {
        // A Git HEAD is not a complete worktree fingerprint. The worker
        // snapshots the authorized worktree, including any uncommitted edits.
        queue
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .enqueue(repo_uid, instance_id, root)?;
    }
    Ok(true)
}

pub(super) async fn run(state: Arc<DaemonState>) {
    tokio::join!(dispatch_jobs(state.clone()), reconcile_local_heads(state));
}

async fn dispatch_jobs(state: Arc<DaemonState>) {
    let mut shutdown = state.shutdown_tx.subscribe();
    let on_change = Arc::new(Mutex::new(super::DaemonService::make_embed_on_change(
        state.embedding_runtime.clone(),
        state.store.clone(),
    )));
    let mut recover_queue = false;
    loop {
        if state.shutdown_started.load(Ordering::Acquire) {
            break;
        }
        let task_state = state.clone();
        let on_change = on_change.clone();
        match tokio::task::spawn_blocking(move || run_next(&task_state, &on_change, recover_queue))
            .await
        {
            Ok(Ok(progress)) => {
                recover_queue = false;
                if progress {
                    continue;
                }
            }
            Ok(Err(error)) => {
                // The only dispatcher has returned. A failed SQLite acknowledgement
                // must not leave its claim blocking every other job until restart.
                recover_queue = true;
                tracing::warn!(%error, "local reindex queue worker could not advance")
            }
            Err(error) => {
                tracing::error!(%error, "local reindex worker panicked");
                break;
            }
        }
        tokio::select! {
            _ = shutdown.changed() => break,
            _ = tokio::time::sleep(Duration::from_secs(1)) => {}
        }
    }
}

async fn reconcile_local_heads(state: Arc<DaemonState>) {
    let mut shutdown = state.shutdown_tx.subscribe();
    let mut tick = tokio::time::interval(HEAD_POLL_INTERVAL);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut poll = LocalHeadPoll::default();
    loop {
        tokio::select! {
            _ = shutdown.changed() => break,
            _ = tick.tick() => {}
        }
        if state.shutdown_started.load(Ordering::Acquire) {
            break;
        }
        let state = state.clone();
        // Join each bounded pass even when shutdown arrives. The Git probe
        // observes the drain flag so a stalled child cannot hold up teardown.
        match tokio::task::spawn_blocking(move || {
            let result = poll.scan(&state);
            (poll, result)
        })
        .await
        {
            Ok((next, result)) => {
                poll = next;
                if let Err(error) = result {
                    tracing::debug!(%error, "local repository HEAD check deferred");
                }
            }
            Err(error) => {
                tracing::error!(%error, "local repository HEAD check worker panicked");
                break;
            }
        }
    }
}

#[derive(Default)]
struct LocalHeadPoll {
    last_repo: Option<String>,
    watched_head: Option<(u64, String, Instant)>,
}

impl LocalHeadPoll {
    fn scan(&mut self, state: &DaemonState) -> anyhow::Result<()> {
        let Some(queue) = &state.local_reindex else {
            return Ok(());
        };
        let watch = super::watcher_status(state).filter(|watch| watch.kind == "code");
        let watch_root = watch
            .as_ref()
            .and_then(|watch| std::fs::canonicalize(&watch.target).ok());
        let manual_root = state
            .rpc_indexing_repo
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        // One cheap registration census, no crawl of the working trees.
        // Rotating by uid limits the Git work even when many repos are stale.
        let mut repos = state.store.list_repos(None)?;
        repos.retain(|repo| registered_git_root(repo).is_some());
        repos.sort_unstable_by(|a, b| a.uid.cmp(&b.uid));
        let start = self.last_repo.as_ref().map_or(0, |last| {
            repos.partition_point(|repo| repo.uid.as_str() <= last.as_str())
        });
        for repo in repos[start..]
            .iter()
            .chain(&repos[..start])
            .take(HEAD_PROBE_BUDGET)
        {
            if state.shutdown_started.load(Ordering::Acquire) {
                break;
            }
            self.last_repo = Some(repo.uid.clone());
            let Some(root) = registered_git_root(repo) else {
                continue;
            };
            let watched = watch_root.as_deref() == Some(root);
            if manual_root.as_deref().map(Path::new) == Some(root) {
                continue;
            }
            {
                let Ok(queue) = queue.try_lock() else {
                    continue;
                };
                if queue.has_pending(&repo.uid)? {
                    continue;
                }
            }
            let Some(head) = checkout_head(root, &state.shutdown_started, LOCAL_GIT_POLL_TIMEOUT)
            else {
                continue;
            };
            // Shared Git excludes can change source coverage without moving
            // HEAD. Every registered affected checkout participates in this
            // bounded census, including peers without the interactive watcher.
            let exclude_proof =
                match nestweaver_engine::git_cmd::shared_git_exclude_fingerprint_with_timeout(
                    root,
                    LOCAL_GIT_POLL_TIMEOUT,
                ) {
                    Ok(proof) => proof,
                    Err(error) => {
                        tracing::debug!(repo_uid = %repo.uid, %error, "deferred shared Git exclude probe");
                        None
                    }
                };
            let exclude_changed =
                shared_git_exclude_changed(&state.store, &repo.uid, exclude_proof.as_deref())?;
            if head == repo.indexed_sha && !exclude_changed {
                if watched {
                    self.watched_head = None;
                }
                continue;
            }
            if !exclude_changed
                && watched
                && let Some(watch) = &watch
                && !self.watched_head_due(watch.id, &head, Instant::now())
            {
                continue;
            }
            if checkout_matches_identity(
                repo,
                root,
                &state.shutdown_started,
                LOCAL_GIT_POLL_TIMEOUT,
            ) != Some(true)
            {
                continue;
            }
            let Ok(_admission) = ConnectionGuard::background_write(state) else {
                break;
            };
            // A foreground index or removal may have finished during Git.
            let Some(current) = state.store.lookup_repo(&repo.uid)? else {
                continue;
            };
            if registered_git_root(&current) != Some(root) {
                continue;
            }
            if current.indexed_sha == head
                && (!exclude_changed
                    || !shared_git_exclude_changed(
                        &state.store,
                        &current.uid,
                        exclude_proof.as_deref(),
                    )?)
            {
                continue;
            }
            let Ok(queue) = queue.try_lock() else {
                continue;
            };
            if !queue.has_pending(&repo.uid)? {
                queue.enqueue(&repo.uid, &repo.instance_id, root)?;
                tracing::info!(repo_uid = %repo.uid, %head, exclude_changed, "queued automatic index after detecting local Git input change");
            }
        }
        Ok(())
    }

    fn watched_head_due(&mut self, watcher_id: u64, head: &str, now: Instant) -> bool {
        match &self.watched_head {
            Some((id, revision, since)) if *id == watcher_id && revision == head => {
                now.duration_since(*since) >= WATCHED_HEAD_GRACE
            }
            _ => {
                self.watched_head = Some((watcher_id, head.to_owned(), now));
                false
            }
        }
    }
}

fn shared_git_exclude_changed(
    store: &GraphStore,
    repo_uid: &str,
    observed: Option<&str>,
) -> anyhow::Result<bool> {
    match observed {
        Some(proof) => Ok(store.get_repo_shared_git_exclude(repo_uid)?.as_deref() != Some(proof)),
        None => Ok(false),
    }
}

fn registered_git_root(repo: &Repo) -> Option<&Path> {
    // A file:// identity alone is not a code checkout registration. Older
    // vault-backed Repo rows can also use that scheme, without a root_path.
    let root = Path::new(repo.root_path.as_deref()?);
    (root.is_absolute() && is_git_revision(&repo.indexed_sha)).then_some(root)
}

fn is_git_revision(sha: &str) -> bool {
    matches!(sha.len(), 40 | 64) && sha.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn checkout_head(root: &Path, shutdown: &AtomicBool, timeout: Duration) -> Option<String> {
    let dot_git = root.join(".git");
    let metadata = dot_git.metadata().ok()?;
    if !(metadata.is_dir() || small_regular_file(&metadata)) || !is_registered_checkout_path(root) {
        return None;
    }
    let output = checkout_git(
        root,
        &[
            "rev-parse",
            "--is-inside-work-tree",
            "--show-prefix",
            "--verify",
            "HEAD^{commit}",
        ],
        shutdown,
        timeout,
    )?;
    if !output.status.success() {
        return None;
    }
    // A true worktree with an empty prefix is the root. Use those fields
    // instead of a line-delimited absolute path, which can contain newlines.
    let head = std::str::from_utf8(&output.stdout)
        .ok()?
        .strip_prefix("true\n\n")?
        .strip_suffix('\n')?;
    if !is_git_revision(head)
        || (metadata.is_file() && !small_gitfile_metadata(root, shutdown, timeout))
        || nestweaver_engine::ensure_own_git_metadata(root).is_err()
    {
        return None;
    }
    Some(head.to_owned())
}

fn small_gitfile_metadata(root: &Path, shutdown: &AtomicBool, timeout: Duration) -> bool {
    let Some(admin) = checkout_git(
        root,
        &["rev-parse", "--absolute-git-dir"],
        shutdown,
        timeout,
    )
    .filter(|output| output.status.success())
    .and_then(|output| String::from_utf8(output.stdout).ok()) else {
        return false;
    };
    let Some(admin) = admin.strip_suffix('\n').map(Path::new) else {
        return false;
    };
    // The shared ownership check will read these files for linked worktrees.
    // A separate Git directory has no commondir and does not need a backlink.
    match admin.join("commondir").metadata() {
        Ok(metadata) => {
            small_regular_file(&metadata)
                && admin
                    .join("gitdir")
                    .metadata()
                    .is_ok_and(|metadata| small_regular_file(&metadata))
        }
        Err(error) => error.kind() == std::io::ErrorKind::NotFound,
    }
}

fn small_regular_file(metadata: &std::fs::Metadata) -> bool {
    metadata.is_file() && metadata.len() <= 8192
}

fn is_registered_checkout_path(root: &Path) -> bool {
    !super::is_unsafe_index_root(root)
        && root.canonicalize().is_ok_and(|canonical| canonical == root)
}

fn checkout_matches_identity(
    repo: &Repo,
    root: &Path,
    shutdown: &AtomicBool,
    timeout: Duration,
) -> Option<bool> {
    let output = checkout_git(
        root,
        &["config", "--get", "remote.origin.url"],
        shutdown,
        timeout,
    )?;
    let url = match output.status.code() {
        Some(0) => {
            let url = std::str::from_utf8(&output.stdout).ok()?.trim();
            if url.is_empty() {
                return None;
            }
            url.to_owned()
        }
        Some(1) if nestweaver_engine::repo_head::file_identity_matches_checkout(repo, root) => {
            repo.url.clone()
        }
        Some(1) => format!("file://{}", root.display()),
        _ => return None,
    };
    Some(nestweaver_schema::uid::repo_uid(&repo.instance_id, &url) == repo.uid)
}

#[derive(Debug)]
struct ForeignCheckout;
impl std::fmt::Display for ForeignCheckout {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("local reindex checkout no longer matches its registered identity")
    }
}
impl std::error::Error for ForeignCheckout {}

fn validate_checkout_for_publication(
    repo: &Repo,
    root: &Path,
    git_backed: bool,
    expected_head: &str,
    shutdown: &AtomicBool,
) -> anyhow::Result<()> {
    ensure!(
        root.join(".git").try_exists()? == git_backed,
        "local reindex Git metadata presence changed"
    );
    if git_backed {
        if !checkout_matches_identity(repo, root, shutdown, LOCAL_GIT_VALIDATION_TIMEOUT)
            .context("could not verify the registered local checkout's origin")?
        {
            return Err(ForeignCheckout.into());
        }
        ensure!(
            checkout_head(root, shutdown, LOCAL_GIT_VALIDATION_TIMEOUT)
                .context("could not verify the registered local checkout's HEAD for publication")?
                == expected_head,
            "local reindex checkout HEAD or Git metadata changed during preparation"
        );
    }
    Ok(())
}

fn checkout_git(
    root: &Path,
    args: &[&str],
    shutdown: &AtomicBool,
    timeout: Duration,
) -> Option<Output> {
    let mut git = nestweaver_engine::git_cmd::git_for_registered_checkout(root);
    git.args(args);
    match nestweaver_engine::git_cmd::run_git_with_timeout_cancellable(git, timeout, shutdown) {
        Ok(output) => Some(output),
        Err(error) => {
            tracing::debug!(?args, %error, "registered checkout Git probe failed");
            None
        }
    }
}

fn run_next(
    state: &DaemonState,
    on_change: &EmbedOnChange,
    recover_queue: bool,
) -> anyhow::Result<bool> {
    let Some(queue) = &state.local_reindex else {
        return Ok(false);
    };
    let Ok(_admission) = ConnectionGuard::background_write(state) else {
        return Ok(false);
    };
    let claim = {
        let queue = queue.lock().unwrap_or_else(|e| e.into_inner());
        if recover_queue {
            queue.recover_interrupted()?;
        }
        queue.claim_next()?
    };
    let Some(claim) = claim else {
        return Ok(false);
    };
    let repo_uid = &claim.repo_uid;
    let started = Instant::now();
    let outcome = index_claim(state, queue, &claim);
    let attempt_ms = started.elapsed().as_millis() as u64;
    let complete = matches!(
        &outcome,
        Ok(ClaimOutcome::Published | ClaimOutcome::Discarded)
    );
    queue
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .finish(&claim, complete)?;
    match outcome {
        Ok(ClaimOutcome::Published) => {
            tracing::info!(
                repo_uid,
                generation = claim.generation,
                "local reindex job finished"
            );
            // Retain the normal watcher's bounded embedding pass, under its
            // own admission and gate after the repository graph has published.
            if let Some(embed) = on_change.lock().unwrap_or_else(|e| e.into_inner()).as_ref()
                && state.embedding_runtime.current_model().is_some()
                && !state.shutdown_started.load(Ordering::Acquire)
            {
                let _write = state.write_gate.blocking_lock("local_reindex_embeddings");
                if !state.shutdown_started.load(Ordering::Acquire) {
                    embed();
                }
            }
        }
        Ok(ClaimOutcome::Discarded) => tracing::debug!(repo_uid, "local reindex claim discarded"),
        Ok(ClaimOutcome::Pending) => tracing::debug!(repo_uid, "local reindex remains pending"),
        Err(error) if error.is::<BackgroundIndexInputsChanged>() => {
            tracing::debug!(
                repo_uid,
                generation = claim.generation,
                attempt_ms,
                %error,
                "local reindex inputs changed; queued retry"
            );
        }
        Err(error) => {
            tracing::warn!(repo_uid, %error, "local reindex remains pending after failure")
        }
    }
    Ok(true)
}

enum ClaimOutcome {
    Published,
    Discarded,
    Pending,
}

fn index_claim(
    state: &DaemonState,
    queue: &Mutex<LocalIndexQueue>,
    claim: &LocalIndexClaim,
) -> anyhow::Result<ClaimOutcome> {
    let Some(repo) = state.store.lookup_repo(&claim.repo_uid)? else {
        // Removal may have committed before its SQLite cancellation.
        return Ok(ClaimOutcome::Discarded);
    };
    if !repo
        .local_root()
        .is_some_and(|path| Path::new(path) == claim.root)
    {
        return Ok(ClaimOutcome::Discarded);
    }
    ensure!(
        is_registered_checkout_path(&claim.root),
        "local reindex checkout is no longer at the registered path"
    );
    ensure!(
        nestweaver_schema::uid::repo_uid(&claim.instance_id, &repo.url) == claim.repo_uid,
        "local reindex claim does not match the registered repository"
    );
    let git_backed = claim.root.join(".git").try_exists()?;
    let head = if git_backed {
        let head = checkout_head(
            &claim.root,
            &state.shutdown_started,
            LOCAL_GIT_VALIDATION_TIMEOUT,
        )
        .context("could not verify HEAD for the registered local checkout")?;
        if !checkout_matches_identity(
            &repo,
            &claim.root,
            &state.shutdown_started,
            LOCAL_GIT_VALIDATION_TIMEOUT,
        )
        .context("could not verify the registered local checkout's origin")?
        {
            return Ok(ClaimOutcome::Discarded);
        }
        head
    } else if is_git_revision(&repo.indexed_sha) || !repo.url.starts_with("file://") {
        // The durable job may outlive a checkout move or a temporarily
        // unavailable .git file. Do not reclassify its published Git graph as
        // a non-Git directory, which could retract the previous revision.
        return Ok(ClaimOutcome::Pending);
    } else {
        "local".to_string()
    };
    let policy_file = match &state.effective_config {
        EffectiveConfigProvenance::CompiledDefaults => None,
        EffectiveConfigProvenance::Configured(path) => Some(path.as_path()),
    };
    let policy_stamp = policy_file.map(config_stamp).transpose()?;
    let config = current_repo_eligibility_config(state)?;
    let mut opts = IndexOptions::new(&claim.instance_id, &repo.url, &head)
        .name(repo.name.as_deref())
        .write_gate(state.write_gate.clone(), "local_reindex_publish");
    if let Some(config) = config.as_ref() {
        opts = opts
            .limits(config.indexing.limits())
            .excludes(config.exclude_globs_for(&repo.url, Some(&claim.root)))
            .unskip(config.unskip_names_for(&repo.url, Some(&claim.root)));
    }
    let validate = || {
        ensure!(
            !state.shutdown_started.load(Ordering::Acquire),
            "daemon is draining; local reindex will resume at startup"
        );
        ensure!(
            queue
                .try_lock()
                .map_err(|_| anyhow::anyhow!("local index queue is busy"))?
                .is_current(claim)?,
            "local reindex no longer owns its queue claim"
        );
        ensure!(
            policy_file.map(config_stamp).transpose()? == policy_stamp,
            "local reindex eligibility config changed during preparation"
        );
        let current = state
            .store
            .lookup_repo(&claim.repo_uid)?
            .context("local reindex repository was removed")?;
        ensure!(
            is_registered_checkout_path(&claim.root)
                && current
                    .local_root()
                    .is_some_and(|path| Path::new(path) == claim.root),
            "local reindex repository root changed"
        );
        ensure!(
            current.instance_id == repo.instance_id && current.url == repo.url,
            "local reindex repository identity changed"
        );
        validate_checkout_for_publication(
            &current,
            &claim.root,
            git_backed,
            &head,
            &state.shutdown_started,
        )?;
        Ok(())
    };
    tracing::info!(repo_uid = %claim.repo_uid, generation = claim.generation, %head, "local reindex preparation started");
    let old_generation = state.store.graph_generation();
    let retry_slot_available = || {
        queue
            .try_lock()
            .is_ok_and(|queue| queue.can_retry_inline(claim).unwrap_or(false))
    };
    let result = index_directory_in_background_with_retry(
        &state.store,
        &claim.root,
        &state.db_path,
        &opts,
        Some(&state.shutdown_started),
        &validate,
        &retry_slot_available,
    );
    if result
        .as_ref()
        .is_err_and(|error| error.is::<ForeignCheckout>())
    {
        // A proven foreign owner is not transient. Discard this claim rather
        // than repeatedly attempting to publish it under the old identity.
        return Ok(ClaimOutcome::Discarded);
    }
    if result
        .as_ref()
        .is_ok_and(|outcome| !outcome.publication_deferred)
        || state.store.graph_generation() != old_generation
    {
        let reason = format!("automatic code re-index of {}", claim.root.display());
        nestweaver_engine::code_links::mark_code_links_pending(&state.db_path, &reason);
        nestweaver_engine::cross_repo_links::mark_cross_repo_links_owed(&state.store, &reason);
    }
    Ok(if result?.publication_deferred {
        ClaimOutcome::Pending
    } else {
        ClaimOutcome::Published
    })
}

#[derive(PartialEq, Eq)]
struct ConfigStamp {
    len: u64,
    modified: std::time::SystemTime,
    #[cfg(unix)]
    identity: (u64, u64, i64, i64),
}

fn config_stamp(path: &Path) -> std::io::Result<ConfigStamp> {
    #[cfg(unix)]
    use std::os::unix::fs::MetadataExt;

    let metadata = std::fs::metadata(path)?;
    Ok(ConfigStamp {
        len: metadata.len(),
        modified: metadata.modified()?,
        #[cfg(unix)]
        identity: (
            metadata.dev(),
            metadata.ino(),
            metadata.ctime(),
            metadata.ctime_nsec(),
        ),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn file_identity_claim_and_publication_recheck_origin_and_git_presence() {
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("repo");
        std::fs::create_dir(&root).unwrap();
        let root = std::fs::canonicalize(root).unwrap();
        let git = |args: &[&str]| {
            let out = std::process::Command::new("git")
                .args([
                    "-c",
                    "user.name=Test",
                    "-c",
                    "user.email=test@example.com",
                    "-c",
                    "commit.gpgsign=false",
                    "-c",
                    "core.hooksPath=/dev/null",
                ])
                .args(args)
                .current_dir(&root)
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
            String::from_utf8(out.stdout).unwrap().trim().to_owned()
        };
        git(&["init", "-q"]);
        git(&["commit", "--allow-empty", "-qm", "initial"]);
        let head = git(&["rev-parse", "HEAD"]);
        let alias = dir.path().join("alias");
        symlink(&root, &alias).unwrap();
        let url = format!("file://{}", alias.display());
        let repo = Repo {
            uid: nestweaver_schema::uid::repo_uid("test", &url),
            url,
            indexed_sha: head.clone(),
            staleness_commits_behind: 0,
            instance_id: "test".into(),
            name: None,
            root_path: Some(root.to_string_lossy().into_owned()),
        };
        let shutdown = AtomicBool::new(false);
        assert_eq!(
            checkout_matches_identity(&repo, &root, &shutdown, LOCAL_GIT_VALIDATION_TIMEOUT),
            Some(true)
        );
        validate_checkout_for_publication(&repo, &root, true, &head, &shutdown).unwrap();
        let store = GraphStore::in_memory().unwrap();
        store.insert_repo(&repo).unwrap();
        let queue = Mutex::new(LocalIndexQueue::open(&dir.path().join("queue.sqlite")).unwrap());
        assert!(
            enqueue(
                &queue,
                &store,
                &repo.uid,
                "test",
                &root,
                (512, true, false, false)
            )
            .unwrap()
        );
        {
            let queue = queue.lock().unwrap();
            let claim = queue.claim_next().unwrap().unwrap();
            queue.finish(&claim, true).unwrap();
        }
        git(&[
            "remote",
            "add",
            "origin",
            "https://example.test/foreign.git",
        ]);
        assert_eq!(
            checkout_matches_identity(&repo, &root, &shutdown, LOCAL_GIT_VALIDATION_TIMEOUT),
            Some(false)
        );
        assert!(
            !enqueue(
                &queue,
                &store,
                &repo.uid,
                "test",
                &root,
                (512, true, false, false)
            )
            .unwrap()
        );
        assert!(!queue.lock().unwrap().has_pending(&repo.uid).unwrap());
        assert!(
            validate_checkout_for_publication(&repo, &root, true, &head, &shutdown)
                .unwrap_err()
                .is::<ForeignCheckout>()
        );
        git(&["remote", "remove", "origin"]);
        std::fs::rename(root.join(".git"), dir.path().join("saved-git")).unwrap();
        assert!(validate_checkout_for_publication(&repo, &root, true, &head, &shutdown).is_err());
        validate_checkout_for_publication(&repo, &root, false, "local", &shutdown).unwrap();
        git(&["init", "-q"]);
        assert!(
            validate_checkout_for_publication(&repo, &root, false, "local", &shutdown).is_err()
        );
        assert!(
            !enqueue(
                &queue,
                &store,
                &repo.uid,
                "test",
                &root,
                (512, true, false, false)
            )
            .unwrap()
        );
    }

    #[test]
    fn shared_git_exclude_poll_checks_each_published_repo_independently() {
        let store = GraphStore::in_memory().unwrap();
        for repo in ["repo:first", "repo:second"] {
            store
                .finish_repo_source_publication_with_shared_git_exclude(repo, None, Some("old"))
                .unwrap();
        }
        assert!(shared_git_exclude_changed(&store, "repo:first", Some("new")).unwrap());
        assert!(shared_git_exclude_changed(&store, "repo:second", Some("new")).unwrap());
        assert!(!shared_git_exclude_changed(&store, "repo:unrelated", None).unwrap());
        assert!(shared_git_exclude_changed(&store, "repo:legacy", Some("new")).unwrap());
        store
            .finish_repo_source_publication_with_shared_git_exclude("repo:first", None, Some("new"))
            .unwrap();
        assert!(!shared_git_exclude_changed(&store, "repo:first", Some("new")).unwrap());
        assert!(shared_git_exclude_changed(&store, "repo:second", Some("new")).unwrap());
    }

    #[test]
    fn head_poll_requires_an_explicit_git_checkout_registration() {
        let mut repo = Repo {
            uid: "repo:test:example".into(),
            url: "file:///tmp/worktree".into(),
            indexed_sha: "a".repeat(40),
            staleness_commits_behind: 0,
            instance_id: "test".into(),
            name: None,
            root_path: None,
        };
        assert!(registered_git_root(&repo).is_none());
        repo.root_path = Some("/tmp/worktree".into());
        repo.url = "https://example.invalid/project".into();
        assert_eq!(registered_git_root(&repo), Some(Path::new("/tmp/worktree")));
        repo.indexed_sha = "b".repeat(64);
        assert!(registered_git_root(&repo).is_some());
        repo.indexed_sha = "local".into();
        assert!(registered_git_root(&repo).is_none());
    }

    #[test]
    fn live_watch_has_grace_to_apply_each_new_head() {
        let mut poll = LocalHeadPoll::default();
        let now = Instant::now();
        assert!(!poll.watched_head_due(1, "a", now));
        assert!(!poll.watched_head_due(1, "a", now + HEAD_POLL_INTERVAL));
        assert!(poll.watched_head_due(1, "a", now + WATCHED_HEAD_GRACE));
        assert!(!poll.watched_head_due(1, "b", now + WATCHED_HEAD_GRACE));
        assert!(!poll.watched_head_due(2, "b", now + WATCHED_HEAD_GRACE + WATCHED_HEAD_GRACE));
    }
}
