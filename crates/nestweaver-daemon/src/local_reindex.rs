use super::{
    ConnectionGuard, DaemonState, EffectiveConfigProvenance, current_repo_eligibility_config,
};
use anyhow::{Context, ensure};
use nestweaver_engine::index::{
    BackgroundIndexInputsChanged, IndexOptions, index_directory_in_background,
};
use nestweaver_engine::jobs::{LocalIndexClaim, LocalIndexQueue};
use nestweaver_store::GraphStore;
use std::path::Path;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::Duration;

type EmbedOnChange = Mutex<Option<Box<dyn Fn() + Send>>>;

// Small saves keep the watcher's existing low-latency delta path. A directory
// event can represent thousands of files, so also check Git when HEAD moves.
const CATCH_UP_PATHS: usize = 512;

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
    let outcome = index_claim(state, queue, &claim);
    let published = matches!(&outcome, Ok(true));
    queue
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .finish(&claim, published)?;
    match outcome {
        Ok(true) => {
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
        Ok(false) => tracing::debug!(repo_uid, "local reindex remains pending"),
        Err(error) if error.is::<BackgroundIndexInputsChanged>() => {
            tracing::debug!(repo_uid, %error, "local reindex inputs changed; queued retry");
        }
        Err(error) => {
            tracing::warn!(repo_uid, %error, "local reindex remains pending after failure")
        }
    }
    Ok(true)
}

fn index_claim(
    state: &DaemonState,
    queue: &Mutex<LocalIndexQueue>,
    claim: &LocalIndexClaim,
) -> anyhow::Result<bool> {
    let Some(repo) = state.store.lookup_repo(&claim.repo_uid)? else {
        // Removal may have committed before its SQLite cancellation.
        return Ok(true);
    };
    if !repo
        .local_root()
        .is_some_and(|path| Path::new(path) == claim.root)
    {
        return Ok(true);
    }
    ensure!(
        nestweaver_schema::uid::repo_uid(&claim.instance_id, &repo.url) == claim.repo_uid,
        "local reindex claim does not match the registered repository"
    );
    let head = if claim.root.join(".git").exists() {
        nestweaver_engine::git_diff::current_head_sha(&claim.root)?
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
            current
                .local_root()
                .is_some_and(|path| Path::new(path) == claim.root),
            "local reindex repository root changed"
        );
        Ok(())
    };
    tracing::info!(repo_uid = %claim.repo_uid, generation = claim.generation, %head, "local reindex preparation started");
    let old_generation = state.store.graph_generation();
    let result = index_directory_in_background(
        &state.store,
        &claim.root,
        &state.db_path,
        &opts,
        Some(&state.shutdown_started),
        &validate,
    );
    if result
        .as_ref()
        .is_ok_and(|outcome| !outcome.publication_deferred)
        || state.store.graph_generation() != old_generation
    {
        let reason = format!("automatic code re-index of {}", claim.root.display());
        nestweaver_engine::code_links::mark_code_links_pending(&state.db_path, &reason);
        nestweaver_engine::cross_repo_links::mark_cross_repo_links_owed(&state.store, &reason);
    }
    Ok(!result?.publication_deferred)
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
