//! NestWeaver daemon client — connect over Unix domain socket with auto-start.

pub mod autostart;
pub mod connect;
pub mod hybrid;
pub mod progress;
pub mod repo_identity;
pub mod runtime_status;
pub mod vault_inventory;

// These modules moved to the `nestweaver-federation` crate (nw-017 Phase B,
// 5a). Re-export them at their old paths so `nestweaver_client::discovery`,
// `::upstream`, `::routing`, `::merge`, and `::dedup` keep working for
// existing callers (main binary, e2e tests).
pub use nestweaver_federation::{dedup, discovery, merge, routing, upstream};

use std::fs;
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use hyper_util::rt::TokioIo;
use tonic::transport::{Channel, Endpoint, Uri};
use tower::service_fn;
use tracing::{debug, info, warn};

use nestweaver_engine::shell_quote;
use nestweaver_proto::nest_weaver_daemon_client::NestWeaverDaemonClient;

/// A cheap predicate polled by [`DaemonClient::wait_ready`] that can end the
/// wait early.
///
/// Returns `Some(reason)` once the daemon being waited on is KNOWN never to
/// become ready. A readiness wait can only ever observe absence — the socket is
/// not there yet — which is the same observation for "booting" and for "died
/// before it could bind". This is the channel that tells them apart, so the
/// caller who spawned the process can report its failure in milliseconds
/// instead of at the boot ceiling (nw-309).
pub type ReadinessAbort<'a> = &'a mut dyn FnMut() -> Option<String>;

/// Compare declared resolver semantics, preserving unknown older peers.
/// This is diagnostic evidence, never authority to restart or replace a writer.
pub fn daemon_resolver_skew(health: &nestweaver_proto::HealthCheckResponse) -> Option<bool> {
    health
        .resolver_generation
        .map(|generation| generation != nestweaver_engine::resolver_generation::RESOLVER_GENERATION)
}

fn disclose_same_version_resolver_skew(health: &nestweaver_proto::HealthCheckResponse) {
    if health.version == env!("CARGO_PKG_VERSION") && daemon_resolver_skew(health) == Some(true) {
        warn!(
            daemon_resolver_generation = health.resolver_generation,
            client_resolver_generation =
                nestweaver_engine::resolver_generation::RESOLVER_GENERATION,
            "same product version, different resolver builds; reads use the running daemon's semantics. Inspect daemon status and explicitly restart the selected owner when appropriate; no automatic replacement was requested"
        );
    }
}

#[cfg(test)]
mod resolver_provenance_tests {
    use super::daemon_resolver_skew;

    #[test]
    fn old_health_without_resolver_provenance_is_unknown() {
        let old = nestweaver_proto::HealthCheckResponse {
            version: env!("CARGO_PKG_VERSION").into(),
            ..Default::default()
        };
        assert_eq!(daemon_resolver_skew(&old), None);
    }

    #[test]
    fn equal_product_versions_can_disclose_distinct_resolver_semantics() {
        let generation = nestweaver_engine::resolver_generation::RESOLVER_GENERATION;
        let mut peer = nestweaver_proto::HealthCheckResponse {
            version: env!("CARGO_PKG_VERSION").into(),
            resolver_generation: Some(generation),
            ..Default::default()
        };
        assert_eq!(daemon_resolver_skew(&peer), Some(false));
        peer.resolver_generation = Some(generation - 1);
        assert_eq!(daemon_resolver_skew(&peer), Some(true));
        assert_eq!(peer.version, env!("CARGO_PKG_VERSION"));
    }
}

/// Client for the NestWeaver daemon.
///
/// Wraps a tonic gRPC channel connected over a Unix domain socket.
/// Use [`DaemonClient::connect`] to auto-start the daemon if needed
/// and establish a connection with version verification.
pub struct DaemonClient {
    inner: NestWeaverDaemonClient<Channel>,
}

/// Check only the HealthCheck's selected endpoint binding. OS socket-peer
/// proof and pidfile authority are separate checks owned by the caller.
/// Version and physical backing health are deliberately excluded so status
/// can diagnose a correctly identified old or unhealthy daemon.
pub fn verify_endpoint_binding(
    db_path: &Path,
    health: &nestweaver_proto::HealthCheckResponse,
) -> Result<()> {
    // A current daemon sends the fingerprint to admin and local callers and
    // withholds the path from a restricted caller (nw-1098); a restricted
    // caller gets neither, nor the instance id, and never runs this check
    // (nw-h6k5). An older daemon sends only the path. With neither, nothing
    // proves which database answered: refuse.
    let fingerprint_matches = if !health.db_path_fingerprint.is_empty() {
        health.db_path_fingerprint
            == nestweaver_daemon::lifecycle::database_path_fingerprint(db_path)
    } else {
        !health.db_path.is_empty()
            && nestweaver_daemon::lifecycle::database_path_fingerprint(Path::new(&health.db_path))
                == nestweaver_daemon::lifecycle::database_path_fingerprint(db_path)
    };
    anyhow::ensure!(
        health.pid != 0
            && health.instance_id
                == nestweaver_daemon::lifecycle::instance_id_from_db_path(db_path)
            && fingerprint_matches,
        "existing daemon does not verify the selected database/instance/PID identity"
    );
    Ok(())
}

/// Shared health admission for existing-only reads. Physical backing health
/// remains the daemon's independent proof; the path names endpoint identity.
fn verify_existing_read_health(
    db_path: &Path,
    health: &nestweaver_proto::HealthCheckResponse,
) -> Result<()> {
    if let Some(skew) =
        nestweaver_schema::describe_version_skew(&health.version, env!("CARGO_PKG_VERSION"))
    {
        anyhow::bail!(
            "{skew} Restart the replica through its owner; no daemon was started or restarted"
        );
    }
    verify_endpoint_binding(db_path, health)?;
    anyhow::ensure!(
        health.backing_file_valid == Some(true),
        "existing daemon database backing file is unhealthy or unverified: {}",
        health.backing_file_error
    );
    Ok(())
}

fn require_embedding_identity_repair_capability(
    health: &nestweaver_proto::HealthCheckResponse,
) -> Result<()> {
    anyhow::ensure!(
        health.embedding_identity_repair,
        "the running daemon does not advertise embedding identity repair; restart it with \
         `nestweaver daemon --db <path> restart` before retrying --repair-identity"
    );
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RestartConfig {
    Configured(PathBuf),
    CompiledDefaults,
}

impl RestartConfig {
    pub fn as_path(&self) -> Option<&Path> {
        match self {
            Self::Configured(path) => Some(path),
            Self::CompiledDefaults => None,
        }
    }

    /// Choose a cold-start decision without consulting any stale live-binding
    /// sidecar. An explicit config remains canonical, UTF-8, and parse-valid.
    pub fn for_cold_start(explicit_config: Option<&Path>) -> Result<Self> {
        match explicit_config {
            Some(path) => validate_restart_config(path).map(Self::Configured),
            None => Ok(Self::CompiledDefaults),
        }
    }

    /// Select configuration for an automatic cold start.
    ///
    /// Explicit caller intent wins. Otherwise the last configured daemon that
    /// reached readiness is reused. Only genuine record absence selects
    /// compiled defaults; corrupt, unsafe, or now-invalid persisted intent
    /// fails closed because it controls identity and authorization.
    pub fn for_automatic_cold_start(
        db_path: &Path,
        explicit_config: Option<&Path>,
    ) -> Result<Self> {
        if let Some(path) = explicit_config {
            return validate_restart_config(path).map(Self::Configured);
        }

        let record = match nestweaver_daemon::lifecycle::read_last_successful_config(db_path) {
            Ok(record) => record,
            Err(nestweaver_daemon::lifecycle::LastSuccessfulConfigError::Absent { .. }) => {
                return Ok(Self::CompiledDefaults);
            }
            Err(error) => {
                anyhow::bail!(
                    "cannot honor persisted daemon configuration for {}: {error}. \
                     To deliberately reset this database to compiled defaults, run:\n\n{}",
                    db_path.display(),
                    reset_startup_config_command(db_path)
                );
            }
        };
        let recorded = PathBuf::from(&record.config_path);
        let canonical = validate_restart_config(&recorded).map_err(|error| {
            anyhow::anyhow!(persisted_config_unusable_message(
                &recorded,
                db_path,
                &format!("{error:#}")
            ))
        })?;
        anyhow::ensure!(
            canonical == recorded,
            "persisted daemon config path is not canonical: {}. To deliberately reset, run:\n\n{}",
            recorded.display(),
            reset_startup_config_command(db_path)
        );
        Ok(Self::Configured(canonical))
    }
}

/// The refusal for a persisted config that no longer validates. The cause comes
/// first and the reset command is the last line on its own, so it can be copied
/// as written (nw-7b1h).
fn persisted_config_unusable_message(recorded: &Path, db_path: &Path, cause: &str) -> String {
    format!(
        "persisted daemon config {} for {} is no longer usable: {cause}\n\
         Fixing that file is the normal remedy; automatic startup refuses to fall back \
         to compiled defaults. To deliberately reset to compiled defaults, run:\n\n{}",
        recorded.display(),
        db_path.display(),
        reset_startup_config_command(db_path)
    )
}

fn reset_startup_config_command(db_path: &Path) -> String {
    format!(
        "nestweaver daemon --db {} start --reset",
        shell_quote(&db_path.to_string_lossy())
    )
}

/// How long a wait for a daemon to exit lasts before it is worth explaining.
pub const DRAINED_DAEMON_NOTICE_AFTER: std::time::Duration = std::time::Duration::from_secs(10);

/// How often the daemon's socket is probed for the notice. A probe is a real
/// connection to the daemon, so it is not made on every poll of a wait.
const DRAINED_DAEMON_PROBE_EVERY: std::time::Duration = std::time::Duration::from_secs(1);

/// The text of the notice for the daemon serving `db_path`.
///
/// It states only what was observed: the socket accepted earlier in this wait
/// and no longer does, and the daemon has not exited. It does NOT say the work
/// is finished: exit work after the socket closes can take a while, and a
/// daemon that is still writing must not be force-stopped. `--force` is named
/// last, with this database's path, and with its cost: it ends the daemon after
/// a short wait, abandoning any write still in flight.
pub fn drained_daemon_notice_text(db_path: &Path) -> String {
    format!(
        "The daemon has stopped accepting connections and has not exited. \
An editor or agent running `nestweaver mcp` is the usual cause: closing it ends the wait. \
Otherwise it may still be finishing work, and waiting is safe. \
As a last resort, `nestweaver daemon --db {} stop --force` ends it now, \
but forcing a daemon that is still writing can lose that write.",
        db_path.display()
    )
}

/// Decides when to print the notice during a wait for a daemon to exit.
///
/// The notice is printed at most once, and only when ALL of these hold:
///
/// 1. this wait has itself seen the daemon's socket accepting connections (by a
///    probe, or because the caller recorded that with [`Self::note_accepting`]),
///    so "stopped accepting" is an observed change and not a socket that was
///    never reachable from here (a daemon found through the database write
///    lock, a swept socket, another runtime directory);
/// 2. the socket has since stopped accepting;
/// 3. the wait has lasted at least [`DRAINED_DAEMON_NOTICE_AFTER`];
/// 4. nothing was printed before.
#[derive(Debug)]
pub struct DrainedDaemonNotice {
    db_path: PathBuf,
    saw_accepting: bool,
    printed: bool,
    last_probe: Option<std::time::Duration>,
}

impl DrainedDaemonNotice {
    pub fn new(db_path: &Path) -> Self {
        Self {
            db_path: db_path.to_path_buf(),
            saw_accepting: false,
            printed: false,
            last_probe: None,
        }
    }

    /// Record that the daemon's socket was seen accepting during this wait.
    pub fn note_accepting(&mut self) {
        self.saw_accepting = true;
    }

    /// Whether the notice has been returned.
    pub fn printed(&self) -> bool {
        self.printed
    }

    /// The notice to print now, if any. `waited` is the time since the wait
    /// began. `socket_accepting` probes the daemon's socket; it is called at
    /// most once per [`DRAINED_DAEMON_PROBE_EVERY`] of `waited`.
    pub fn check(
        &mut self,
        waited: std::time::Duration,
        socket_accepting: impl FnOnce() -> bool,
    ) -> Option<String> {
        if self.printed {
            return None;
        }
        if let Some(last) = self.last_probe
            && waited < last + DRAINED_DAEMON_PROBE_EVERY
        {
            return None;
        }
        self.last_probe = Some(waited);
        if socket_accepting() {
            self.saw_accepting = true;
            return None;
        }
        if !self.saw_accepting || waited < DRAINED_DAEMON_NOTICE_AFTER {
            return None;
        }
        self.printed = true;
        Some(drained_daemon_notice_text(&self.db_path))
    }

    /// [`DrainedDaemonNotice::check`] against the real socket for this
    /// database, printing the notice to stderr.
    pub fn announce(&mut self, waited: std::time::Duration) {
        let instance_id = nestweaver_daemon::instance_id_from_db_path(&self.db_path);
        if let Some(text) = self.check(waited, || {
            nestweaver_daemon::lifecycle::accepting_daemon_socket(&instance_id).is_some()
        }) {
            eprintln!("{text}");
        }
    }
}

#[derive(Debug)]
pub struct PreparedRestart {
    config: RestartConfig,
    daemon_pid: u32,
    /// The database whose write lock the replacement must be able to acquire.
    /// Owner release waits only while this lock is `Held` — see
    /// [`PreparedRestart::wait_for_owner_release`].
    db_path: PathBuf,
    /// The exact inode whose held flock and contents were cross-checked with
    /// HealthCheck during PREPARE. COMMIT never reopens or rereads the path.
    pidfile: fs::File,
    owns_pidfile_lock: bool,
}

impl PreparedRestart {
    pub fn config(&self) -> &RestartConfig {
        &self.config
    }

    /// Wait until the previous owner is provably gone.
    ///
    /// "Gone" has exactly one definition on every restart path in this binary —
    /// the same evidence daemon startup requires: the instance pidfile flock is
    /// free (so the replacement can claim the instance) AND the database write
    /// lock is not `Held` (so the replacement can open the store; the start
    /// guard in `nestweaver-daemon/src/server.rs` hard-bails only on `Held`).
    /// Like that guard, this wait PROCEEDS on `DbWriteLock::Unknown`: the
    /// probe's inability to read the lock state is not evidence of a holder,
    /// and the replacement's own `GraphStore::open_or_create` fails safely a
    /// moment later if the lock really is held. That mirrors the one deliberate
    /// exception to "treat `Unknown` as possibly-owned", documented at the
    /// start guard — matching only `Held` — and keeps restart, auto-restart and
    /// startup on one policy. The two locks are not released together: the
    /// daemon's `_pid_guard` drops deterministically at the end of `serve()`,
    /// while the write lock lives in `Arc<GraphStore>` clones that drop later
    /// and nondeterministically — measured ~0.05–0.1s behind the pidfile
    /// release on a clean teardown, and seconds when clones linger (observed
    /// live during a drain). The pidfile lock alone is therefore a strictly
    /// weaker signal, and gating on it let a restart spawn a replacement that
    /// could not open the database, leaving the database with no daemon.
    ///
    /// Caller precondition: invoke this only after the incumbent has accepted a
    /// shutdown. Both restart paths — manual `daemon restart` and the
    /// version-mismatch auto-restart — call it from the post-shutdown COMMIT
    /// step, and the phase-2 timeout message's "the incumbent was stopped"
    /// relies on that ordering; it is not a property this wait establishes.
    ///
    /// The downstream health wait deliberately still treats a dead child as
    /// terminal rather than re-spawning once on a write-lock conflict: after
    /// this gate the only remaining conflict source is a third party outside
    /// the spawn lock (e.g. a `--no-daemon` run) that holds the lock for its
    /// whole lifetime, so an immediate re-spawn would hit the same lock — and
    /// a dead child's exit status cannot distinguish a lock conflict from a
    /// genuine boot failure.
    pub async fn wait_for_owner_release(&mut self) -> Result<()> {
        let ceiling = nestweaver_schema::drain_ceiling_from_env();
        self.wait_for_owner_release_for(std::time::Duration::from_secs(ceiling.saturating_add(5)))
            .await
    }

    async fn wait_for_owner_release_for(&mut self, timeout: std::time::Duration) -> Result<()> {
        // Phase 1: the pidfile flock, released deterministically at the end of
        // the old owner's serve().
        let phase_start = std::time::Instant::now();
        let deadline = phase_start + timeout;
        let mut notice = DrainedDaemonNotice::new(&self.db_path);
        while std::time::Instant::now() < deadline {
            if try_acquire_pidfile_lock(&self.pidfile)? {
                self.owns_pidfile_lock = true;
                break;
            }
            notice.announce(phase_start.elapsed());
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        }
        if !self.owns_pidfile_lock {
            anyhow::bail!(
                "daemon PID {} did not release its captured pidfile lock within {:.1}s; refusing to signal an uncertain PID or spawn a replacement. Stop the daemon manually, verify its identity, and retry",
                self.daemon_pid,
                timeout.as_secs_f64()
            );
        }

        // Phase 2: the database write lock — the evidence daemon startup
        // actually requires. It outlives the pidfile flock by the lifetime of
        // the last `Arc<GraphStore>` clone, a delay bounded by process
        // teardown rather than by the drain, so it gets its own full budget.
        // Only `Held` blocks: `Unknown` proceeds immediately, exactly as the
        // start guard does (the replacement's own DB open is the backstop), so
        // a platform where the probe cannot read the lock state does not wait
        // out the whole budget for nothing.
        use nestweaver_daemon::lifecycle::DbWriteLock;
        let deadline = std::time::Instant::now() + timeout;
        loop {
            let state = nestweaver_daemon::lifecycle::db_write_lock(&self.db_path);
            match state {
                DbWriteLock::Held { .. } => {}
                DbWriteLock::Free | DbWriteLock::Unknown => return Ok(()),
            }
            if std::time::Instant::now() >= deadline {
                let detail = match state {
                    DbWriteLock::Held { pid: Some(pid) } => format!("still held by PID {pid}"),
                    _ => "still held by another process".to_string(),
                };
                anyhow::bail!(
                    "daemon PID {} released its pidfile lock, but {:.1}s later the write lock on {} is {detail}. \
                     The incumbent was stopped and no replacement was started — the database currently has no daemon. \
                     Once the holder exits, bring one up with `nestweaver daemon --db {} start`",
                    self.daemon_pid,
                    timeout.as_secs_f64(),
                    self.db_path.display(),
                    self.db_path.display()
                );
            }
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        }
    }

    /// Release the old owner's now-acquired pidfile lock immediately before a
    /// guarded replacement spawn. The caller must still hold [`autostart::SpawnLock`].
    pub fn release_pidfile_lock(&mut self) {
        if self.owns_pidfile_lock {
            unsafe {
                libc::flock(self.pidfile.as_raw_fd(), libc::LOCK_UN);
            }
            self.owns_pidfile_lock = false;
        }
    }
}

impl Drop for PreparedRestart {
    fn drop(&mut self) {
        self.release_pidfile_lock();
    }
}

fn try_acquire_pidfile_lock(file: &fs::File) -> Result<bool> {
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
        return Ok(true);
    }
    let error = std::io::Error::last_os_error();
    if error.kind() == std::io::ErrorKind::WouldBlock {
        Ok(false)
    } else {
        Err(error).context("check captured daemon pidfile lock")
    }
}

#[derive(Debug)]
struct RestartConfigInvalid {
    path: PathBuf,
}

impl std::fmt::Display for RestartConfigInvalid {
    fn fmt(&self, output: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            output,
            "restart configuration is invalid; the daemon has not been shut down. \
             Fix {} and check it with `nestweaver config validate <path>` before retrying",
            self.path.display()
        )
    }
}

fn validate_restart_config(path: &Path) -> Result<PathBuf> {
    let canonical = fs::canonicalize(path)
        .with_context(|| format!("failed to canonicalize --config {}", path.display()))?;
    anyhow::ensure!(
        canonical.to_str().is_some(),
        "canonical --config path is not valid UTF-8: {}",
        canonical.display()
    );
    nestweaver_engine::InstanceConfig::from_file(&canonical)
        .with_context(|| format!("invalid --config {}", canonical.display()))
        .with_context(|| RestartConfigInvalid {
            path: canonical.clone(),
        })?;
    Ok(canonical)
}

/// nw-838: the replacement daemon refuses configs that break a runtime-refused
/// semantic rule; check that here, while the incumbent is still alive.
fn ensure_config_can_start(config: &RestartConfig) -> Result<()> {
    if let RestartConfig::Configured(path) = config {
        nestweaver_engine::InstanceConfig::from_file_validated(path)
            .with_context(|| format!("invalid --config {}", path.display()))
            .with_context(|| RestartConfigInvalid { path: path.clone() })?;
    }
    Ok(())
}

/// The warn-only problems (weights that do not sum to 1.0, a duplicate
/// repository name) of the config a daemon start or restart will boot with,
/// each as a ready-to-print line. The spawned daemon only writes them to its
/// own log, so the command that starts it shows them here (nw-1112). Empty for
/// compiled defaults, and when the config cannot be read: refusing a bad
/// config is the start path's own job.
pub fn soft_config_warnings(config: &RestartConfig) -> Vec<String> {
    let RestartConfig::Configured(path) = config else {
        return Vec::new();
    };
    match nestweaver_engine::InstanceConfig::from_file_validated(path) {
        Ok((_, warnings)) => warnings
            .into_iter()
            .map(|warning| format!("warning: config {}: {warning}", path.display()))
            .collect(),
        Err(_) => Vec::new(),
    }
}

/// The select-then-ensure sequence `prepare_restart_for` runs before any
/// shutdown, as one function so production and its test cannot drift apart.
fn select_restartable_config(
    explicit_config: Option<&Path>,
    binding: impl FnOnce() -> Result<
        nestweaver_daemon::lifecycle::EffectiveConfigBinding,
        nestweaver_daemon::lifecycle::EffectiveConfigBindingError,
    >,
) -> Result<RestartConfig> {
    let config = select_restart_config(explicit_config, binding)?;
    ensure_config_can_start(&config)?;
    Ok(config)
}

fn select_restart_config(
    explicit_config: Option<&Path>,
    binding: impl FnOnce() -> Result<
        nestweaver_daemon::lifecycle::EffectiveConfigBinding,
        nestweaver_daemon::lifecycle::EffectiveConfigBindingError,
    >,
) -> Result<RestartConfig> {
    if let Some(path) = explicit_config {
        return validate_restart_config(path).map(RestartConfig::Configured);
    }

    let binding = binding().context("read live daemon effective-config binding")?;
    match binding.effective_config {
        nestweaver_daemon::lifecycle::EffectiveConfigBindingSource::Configured { path } => {
            anyhow::ensure!(
                !path.is_empty(),
                "live daemon binding contains an empty config path"
            );
            let recorded = PathBuf::from(&path);
            anyhow::ensure!(
                recorded.is_absolute(),
                "live daemon binding contains a non-absolute config path: {path}"
            );
            let canonical = validate_restart_config(&recorded)?;
            anyhow::ensure!(
                canonical == recorded,
                "live daemon binding config path is not canonical: {}",
                recorded.display()
            );
            Ok(RestartConfig::Configured(canonical))
        }
        nestweaver_daemon::lifecycle::EffectiveConfigBindingSource::CompiledDefaults => {
            Ok(RestartConfig::CompiledDefaults)
        }
    }
}

fn open_verified_live_pidfile(instance_id: &str, health_pid: u32) -> Result<fs::File> {
    // nw-829: the legacy state-dir candidate is usually absent. Report the
    // first error from a candidate whose pidfile EXISTS (that is the real
    // diagnostic, e.g. "lock is not held"), falling back to the first error.
    let is_missing = |error: &anyhow::Error| {
        error.chain().any(|cause| {
            cause
                .downcast_ref::<std::io::Error>()
                .is_some_and(|io| io.kind() == std::io::ErrorKind::NotFound)
        })
    };
    let mut reported: Option<anyhow::Error> = None;
    for path in nestweaver_daemon::lifecycle::pidfile_candidates(instance_id) {
        match open_verified_live_pidfile_at(&path, health_pid) {
            Ok(file) => return Ok(file),
            Err(error) => {
                if reported
                    .as_ref()
                    .is_none_or(|prev| is_missing(prev) && !is_missing(&error))
                {
                    reported = Some(error);
                }
            }
        }
    }
    Err(reported.expect("pidfile candidates is never empty"))
}

fn open_verified_live_pidfile_at(path: &Path, health_pid: u32) -> Result<fs::File> {
    anyhow::ensure!(health_pid != 0, "daemon HealthCheck returned PID 0");
    let mut options = fs::OpenOptions::new();
    options.read(true).write(true);
    use std::os::unix::fs::OpenOptionsExt;
    options.custom_flags(libc::O_NOFOLLOW);
    let mut file = options
        .open(path)
        .with_context(|| format!("open existing daemon pidfile {}", path.display()))?;
    let metadata = file
        .metadata()
        .with_context(|| format!("inspect daemon pidfile {}", path.display()))?;
    anyhow::ensure!(
        metadata.file_type().is_file(),
        "daemon pidfile is not a regular file: {}",
        path.display()
    );

    if try_acquire_pidfile_lock(&file)? {
        unsafe {
            libc::flock(file.as_raw_fd(), libc::LOCK_UN);
        }
        anyhow::bail!(
            "daemon pidfile lock is not held at {}; the HealthCheck identity is no longer live",
            path.display()
        );
    }

    use std::io::{Read, Seek};
    file.seek(std::io::SeekFrom::Start(0))?;
    let mut contents = String::new();
    file.by_ref().take(64).read_to_string(&mut contents)?;
    let pidfile_pid = contents.trim().parse::<u32>().with_context(|| {
        format!(
            "daemon pidfile {} does not contain a valid PID",
            path.display()
        )
    })?;
    anyhow::ensure!(
        pidfile_pid == health_pid,
        "daemon pidfile PID {pidfile_pid} does not match HealthCheck PID {health_pid}"
    );
    Ok(file)
}

/// The identity gate for an incumbent daemon that answered a HealthCheck:
/// the pidfile-flock proof first, and — when that proof can no longer run
/// because the pidfile was unlinked under a live daemon (its flock survives
/// on an inode no path reaches) — corroboration by kernel-supplied socket
/// peer credentials. Returns the opened pidfile when the flock gate ran,
/// `None` when identity was established by peer credentials instead.
///
/// On refusal the error is the ORIGINAL pidfile-gate error with the
/// peer-credential detail appended, so today's diagnostic string survives.
fn verified_incumbent_identity(
    db_path: &Path,
    instance_id: &str,
    health: &nestweaver_proto::HealthCheckResponse,
) -> Result<Option<fs::File>> {
    match open_verified_live_pidfile(instance_id, health.pid) {
        Ok(file) => Ok(Some(file)),
        Err(pidfile_error) => {
            adopt_pidfileless_incumbent(db_path, instance_id, health).map_err(|refusal| {
                pidfile_error.context(format!(
                    "socket peer-credential corroboration also failed: {refusal}"
                ))
            })?;
            Ok(None)
        }
    }
}

/// Corroborate the HealthCheck identity of a daemon whose pidfile flock can
/// no longer be verified — the signature state of `rm daemon.pid` under a
/// live daemon. This gates ADOPTION of the incumbent for reads; it is an
/// anti-impersonation control, so every check must hold, and all of the
/// evidence is kernel-supplied — a process that merely created files in the
/// runtime dir cannot forge any of it:
///
///  1. `health.instance_id` must match the requested instance — enforced by
///     `verify_replacement_evidence` immediately after this returns, against
///     the same health snapshot.
///  2. The kernel-reported PID of the socket peer must equal `health.pid`
///     (`SO_PEERCRED` on Linux, `LOCAL_PEERPID` on macOS).
///  3. On platforms reporting a peer uid (Linux), it must equal our euid —
///     a different user's process cannot pose as our daemon.
///  4. The database write lock must not contradict the identity — see
///     [`adoption_lock_verdict`].
///
/// The `Err` payload is a human-readable refusal reason the caller appends
/// to the original pidfile-gate error.
fn adopt_pidfileless_incumbent(
    db_path: &Path,
    instance_id: &str,
    health: &nestweaver_proto::HealthCheckResponse,
) -> std::result::Result<(), String> {
    // nw-829: with the legacy state-dir candidate present, a plain "cannot
    // connect" for it must not mask the peer-credential refusal for the
    // candidate that DID accept a connection.
    let mut connect_error = String::from("no daemon socket accepted a connection");
    let mut peer_error: Option<String> = None;
    let mut corroborated = false;
    for socket in nestweaver_daemon::lifecycle::daemon_socket_candidates(instance_id) {
        let stream = match std::os::unix::net::UnixStream::connect(&socket) {
            Ok(stream) => stream,
            Err(error) => {
                connect_error = format!(
                    "cannot connect to daemon socket {}: {error}",
                    socket.display()
                );
                continue;
            }
        };
        if let Err(error) = socket_peer_matches_health(&stream, health.pid) {
            peer_error = Some(error);
            continue;
        }
        corroborated = true;
        break;
    }
    if !corroborated {
        return Err(peer_error.unwrap_or(connect_error));
    }
    adoption_lock_verdict(
        nestweaver_daemon::lifecycle::db_write_lock(db_path),
        health.pid,
    )?;
    info!(
        pid = health.pid,
        "adopting the incumbent daemon whose pidfile was unlinked: \
         socket peer credentials corroborate the HealthCheck identity"
    );
    Ok(())
}

/// Checks 2 (and 3 on Linux) of [`adopt_pidfileless_incumbent`]: the
/// kernel-reported socket peer identity must match the HealthCheck PID, and
/// where the platform reports a peer uid it must match our euid. A platform
/// that cannot name the peer cannot corroborate and refuses.
#[cfg(target_os = "linux")]
fn socket_peer_matches_health(
    stream: &std::os::unix::net::UnixStream,
    health_pid: u32,
) -> std::result::Result<(), String> {
    let Some((pid, uid)) = nestweaver_daemon::lifecycle::unix_socket_peer_cred(stream) else {
        return Err("kernel reported no peer credentials for the daemon socket".to_string());
    };
    if pid != health_pid as i32 {
        return Err(format!(
            "socket peer PID {pid} does not match HealthCheck PID {health_pid}"
        ));
    }
    let euid = unsafe { libc::geteuid() };
    if uid != euid {
        return Err(format!(
            "socket peer uid {uid} does not match the client euid {euid}"
        ));
    }
    Ok(())
}

/// Non-Linux platforms report a peer PID but no uid, so only check 2 runs.
#[cfg(not(target_os = "linux"))]
fn socket_peer_matches_health(
    stream: &std::os::unix::net::UnixStream,
    health_pid: u32,
) -> std::result::Result<(), String> {
    match nestweaver_daemon::lifecycle::unix_socket_peer_pid(stream) {
        Some(pid) if pid == health_pid as i32 => Ok(()),
        Some(pid) => Err(format!(
            "socket peer PID {pid} does not match HealthCheck PID {health_pid}"
        )),
        None => Err("kernel reported no peer PID for the daemon socket".to_string()),
    }
}

/// Check 4 of [`adoption_lock_verdict`](adopt_pidfileless_incumbent): the
/// database write lock — the one ownership proof an operator's `rm` cannot
/// erase — must not contradict the HealthCheck identity.
///
/// `Held` by a DIFFERENT pid refuses: someone else owns the database, so the
/// socket peer is not its writer. An anonymous holder and an unreadable lock
/// state (`Unknown`) also refuse — adoption has no net: unlike daemon
/// startup's proceed-on-`Unknown` exception (whose own DB open is the
/// backstop and fails safely), nothing downstream of adoption fails safely,
/// so it must fail closed. `Free` accepts (a read-only snapshot replica
/// never takes the write lock), and `Held` by the HealthCheck PID itself is
/// the strongest case.
fn adoption_lock_verdict(
    lock: nestweaver_daemon::lifecycle::DbWriteLock,
    health_pid: u32,
) -> std::result::Result<(), String> {
    use nestweaver_daemon::lifecycle::DbWriteLock;
    match lock {
        DbWriteLock::Held { pid: Some(holder) } if holder == health_pid as i32 => Ok(()),
        DbWriteLock::Held { pid: Some(holder) } => Err(format!(
            "database write lock is held by PID {holder}, not the HealthCheck PID {health_pid}"
        )),
        DbWriteLock::Held { pid: None } => {
            Err("database write lock is held by a process the kernel does not name".to_string())
        }
        DbWriteLock::Unknown => Err(
            "database write lock state is unreadable; adoption cannot rule out a different owner"
                .to_string(),
        ),
        DbWriteLock::Free => Ok(()),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RestartRequest {
    AutomaticReplacement,
    ExplicitCommand,
}

fn restart_ownership_allowed(
    owner: nestweaver_daemon::lifecycle::DaemonLifecycleOwner,
    request: RestartRequest,
    verified_platform_supervisor: bool,
) -> bool {
    owner == nestweaver_daemon::lifecycle::DaemonLifecycleOwner::NestweaverManaged
        || (request == RestartRequest::ExplicitCommand && verified_platform_supervisor)
}

#[cfg(target_os = "macos")]
fn launchd_supervisor_matches(db_path: &Path, instance_id: &str) -> bool {
    if !nestweaver_daemon::launchd::is_running(instance_id) {
        return false;
    }
    let plist = nestweaver_daemon::lifecycle::launchd_plist_path(instance_id);
    let Ok(contents) = std::fs::read_to_string(plist) else {
        return false;
    };
    let Some(plist_db) = nestweaver_daemon::launchd::parse_db_path_from_plist(&contents) else {
        return false;
    };
    nestweaver_daemon::lifecycle::canonical_db_path(&plist_db)
        == nestweaver_daemon::lifecycle::canonical_db_path(db_path)
}

#[cfg(not(target_os = "macos"))]
fn launchd_supervisor_matches(_db_path: &Path, _instance_id: &str) -> bool {
    false
}

/// Capture trustworthy live daemon ownership and configuration before any
/// automatic version-replacement shutdown request. Callers must not shut down
/// when this returns an error.
pub fn prepare_restart(
    db_path: &Path,
    health: &nestweaver_proto::HealthCheckResponse,
    explicit_config: Option<&Path>,
) -> Result<PreparedRestart> {
    prepare_restart_for(
        db_path,
        health,
        explicit_config,
        RestartRequest::AutomaticReplacement,
    )
}

/// Prepare a user-requested `daemon restart`.
///
/// Automatic replacement remains limited to NestWeaver-managed detached
/// daemons. An explicit command may also restart a daemon whose launchd job and
/// plist are both verified to target this exact database; the restart command
/// preserves that supervisor route instead of replacing it with a detached
/// process.
pub fn prepare_explicit_restart(
    db_path: &Path,
    health: &nestweaver_proto::HealthCheckResponse,
    explicit_config: Option<&Path>,
) -> Result<PreparedRestart> {
    prepare_restart_for(
        db_path,
        health,
        explicit_config,
        RestartRequest::ExplicitCommand,
    )
}

fn prepare_restart_for(
    db_path: &Path,
    health: &nestweaver_proto::HealthCheckResponse,
    explicit_config: Option<&Path>,
    request: RestartRequest,
) -> Result<PreparedRestart> {
    let instance_id = nestweaver_daemon::lifecycle::instance_id_from_db_path(db_path);
    let prepared = (|| {
        anyhow::ensure!(
            health.instance_id == instance_id,
            "daemon HealthCheck instance {} does not match requested instance {instance_id}",
            health.instance_id
        );
        let pidfile = open_verified_live_pidfile(&instance_id, health.pid)?;
        let binding = nestweaver_daemon::lifecycle::read_effective_config_binding_for_verified_pid(
            &instance_id,
            health.pid,
        )?;
        let verified_platform_supervisor = launchd_supervisor_matches(db_path, &instance_id);
        anyhow::ensure!(
            restart_ownership_allowed(
                binding.lifecycle_owner,
                request,
                verified_platform_supervisor
            ),
            "daemon PID {} is supervisor-managed, foreground, or has unknown lifecycle ownership; refusing to shut it down and replace it with a detached process. Restart it where it was started: stop and rerun a foreground `nestweaver daemon --db <db> run`, restart your own systemd unit (`systemctl --user restart <unit>`; NestWeaver ships none), or use launchd (`launchctl kickstart -k gui/$(id -u)/{}`). Alternatively stop it and run `nestweaver daemon --db {} start`",
            health.pid,
            nestweaver_daemon::lifecycle::launchd_label(&instance_id),
            db_path.display()
        );
        let config = select_restartable_config(explicit_config, || Ok(binding))?;
        Ok(PreparedRestart {
            config,
            daemon_pid: health.pid,
            db_path: db_path.to_path_buf(),
            pidfile,
            owns_pidfile_lock: false,
        })
    })();

    restart_prepare_result(db_path, prepared)
}

fn restart_prepare_result<T>(db_path: &Path, prepared: Result<T>) -> Result<T> {
    if prepared
        .as_ref()
        .is_err_and(|error| error.is::<RestartConfigInvalid>())
    {
        return prepared;
    }
    prepared.with_context(|| {
        format!(
            "refusing automatic daemon restart because its live configuration and ownership could not be verified. \
             The daemon has not been shut down. Restart it through its supervisor. If it is intentionally \
             NestWeaver-managed, run `nestweaver daemon --db {} stop`, verify that it exits, then run \
             `nestweaver daemon --db {} start --config <path>`",
            db_path.display(),
            db_path.display()
        )
    })
}

/// Transaction gate shared by production and ordering tests. Neither callback
/// runs when PREPARE fails, and COMMIT cannot run unless Shutdown was accepted.
pub async fn run_prepared_restart<T, Shutdown, ShutdownFuture, Commit, CommitFuture>(
    prepared: Result<PreparedRestart>,
    shutdown: Shutdown,
    commit: Commit,
) -> Result<T>
where
    Shutdown: FnOnce() -> ShutdownFuture,
    ShutdownFuture: std::future::Future<Output = Result<bool>>,
    Commit: FnOnce(PreparedRestart) -> CommitFuture,
    CommitFuture: std::future::Future<Output = Result<T>>,
{
    let prepared = prepared?;
    anyhow::ensure!(
        shutdown().await?,
        "daemon rejected shutdown; refusing to spawn a replacement"
    );
    commit(prepared).await
}

fn verify_replacement_evidence(
    expected_instance_id: &str,
    health: &nestweaver_proto::HealthCheckResponse,
    expected_config: &RestartConfig,
    binding: nestweaver_daemon::lifecycle::EffectiveConfigBinding,
) -> Result<()> {
    anyhow::ensure!(
        version_action(&health.version, env!("CARGO_PKG_VERSION")) == VersionAction::Reuse,
        "replacement daemon version {} does not match client version {}",
        health.version,
        env!("CARGO_PKG_VERSION")
    );
    anyhow::ensure!(
        health.instance_id == expected_instance_id,
        "replacement daemon instance {} does not match expected instance {expected_instance_id}",
        health.instance_id
    );
    anyhow::ensure!(
        health.pid != 0,
        "replacement daemon HealthCheck returned PID 0"
    );
    anyhow::ensure!(
        binding.pid == health.pid,
        "replacement effective-config binding PID {} does not match HealthCheck PID {}",
        binding.pid,
        health.pid
    );
    let actual_config = select_restart_config(None, || Ok(binding))?;
    anyhow::ensure!(
        &actual_config == expected_config,
        "replacement daemon effective config {actual_config:?} does not match captured restart config {expected_config:?}"
    );
    Ok(())
}

fn restart_with_requested_config_remedy(db_path: &Path, requested: &RestartConfig) -> String {
    let requested = requested
        .as_path()
        .expect("explicit requested config is always configured");
    format!(
        "Run `nestweaver daemon --db {} restart --config {}` to apply the requested configuration",
        db_path.display(),
        requested.display()
    )
}

fn verify_requested_config_evidence(
    db_path: &Path,
    health: &nestweaver_proto::HealthCheckResponse,
    requested: &RestartConfig,
    binding: nestweaver_daemon::lifecycle::EffectiveConfigBinding,
) -> Result<()> {
    let expected_instance = nestweaver_daemon::lifecycle::instance_id_from_db_path(db_path);
    anyhow::ensure!(
        health.instance_id == expected_instance,
        "running daemon instance {} does not match requested DB instance {expected_instance}; {}",
        health.instance_id,
        restart_with_requested_config_remedy(db_path, requested)
    );
    // nw-201: VERSION, not just config identity.
    //
    // `daemon start --config` used to verify only that the incumbent's
    // effective config matched, then print "Daemon already running with
    // requested config." and exit 0 — while the running process was the
    // PREVIOUS binary. `brain status` looked healthy, so the upgrade appeared
    // applied and was not. For 7.0.0 specifically that meant an operator ran
    // neither the trigram reconcile loop nor nanosecond change detection while
    // being told everything was fine.
    //
    // The same assertion already guarded a REPLACEMENT daemon in
    // `verify_replacement_evidence`; the incumbent simply had no equivalent.
    // This is an inconsistency between two paths, not a new policy.
    //
    // FAILS rather than restarting, deliberately. `start` means "ensure a
    // daemon is running", and stopping one that is actively serving is a
    // larger action than that asks for — the same reasoning behind
    // `RefuseForeignIncumbent` never stopping a foreign daemon implicitly.
    // The remedy names `restart`, which is the command that owns that action.
    if let Some(skew) =
        nestweaver_schema::describe_version_skew(&health.version, env!("CARGO_PKG_VERSION"))
    {
        anyhow::bail!(
            "{skew} {}",
            restart_with_requested_config_remedy(db_path, requested)
        );
    }
    anyhow::ensure!(health.pid != 0, "running daemon HealthCheck returned PID 0");
    anyhow::ensure!(
        binding.pid == health.pid,
        "running daemon binding PID {} does not match HealthCheck PID {}; {}",
        binding.pid,
        health.pid,
        restart_with_requested_config_remedy(db_path, requested)
    );
    let effective = select_restart_config(None, || Ok(binding)).with_context(|| {
        format!(
            "cannot verify the running daemon's effective config for explicit --config {}; effective config is unknown. {}",
            requested.as_path().unwrap().display(),
            restart_with_requested_config_remedy(db_path, requested)
        )
    })?;
    if &effective != requested {
        let effective_description = match &effective {
            RestartConfig::Configured(path) => path.display().to_string(),
            RestartConfig::CompiledDefaults => "compiled defaults".to_string(),
        };
        // nw-303: the REFUSAL is correct and stays. `--config` is a
        // daemon-lifetime binding, not a per-command flag: one file carries
        // `[authz]` policy, ranking priors, indexing limits, the repo list and
        // server settings, and the daemon builds its permission source ONCE at
        // startup. A running daemon cannot adopt another config's
        // authorization policy per request, so honouring only the identity
        // half while silently dropping the rest would be worse than saying no.
        //
        // What was missing is the other half of the sentence. A user who
        // arrives here from `docs/guide/instance-id-migration.md` wants to put
        // data under a named instance; they were told only the thing that does
        // not work for a single command. `--instance` IS carried per-request
        // (it is a field on the RPC, unlike a config), works against a running
        // daemon, and needs no restart — so name it.
        anyhow::bail!(
            "explicit --config {} does not match the running daemon's effective config ({effective_description}).\n--config binds a daemon for its LIFETIME — it also carries [authz], ranking priors, indexing limits and server settings, which a running daemon built once at startup and cannot re-adopt per request. {}\nTo place this ONE command's data under a different instance without restarting anything, pass `--instance <id>` instead: it is carried per-request and overrides the daemon's default.",
            requested.as_path().unwrap().display(),
            restart_with_requested_config_remedy(db_path, requested)
        );
    }
    Ok(())
}

/// The startup error a daemon wrote to `daemon.log` (its stderr) in this
/// attempt: the last `Daemon error:`/`Error:` line after the last
/// `[daemon] starting for` marker, from a log written since `since` (minus a
/// little slack for the spawn that precedes the wait). `None` when there is no
/// such line, or the log predates this attempt and would describe another.
///
/// The engine's "The database may be checkpointing; please retry later." is
/// dropped: it is a guess appended to a truncation error, and for a truncated
/// or corrupt file retrying never helps.
fn daemon_startup_error(log: &Path, since: std::time::SystemTime) -> Option<String> {
    use std::io::{Read, Seek, SeekFrom};
    const TAIL_BYTES: u64 = 16 * 1024;
    let mut file = std::fs::File::open(log).ok()?;
    let metadata = file.metadata().ok()?;
    let slack = std::time::Duration::from_secs(10);
    if metadata.modified().ok()? + slack < since {
        return None;
    }
    let start = metadata.len().saturating_sub(TAIL_BYTES);
    file.seek(SeekFrom::Start(start)).ok()?;
    let mut tail = Vec::new();
    file.take(TAIL_BYTES).read_to_end(&mut tail).ok()?;
    let tail = String::from_utf8_lossy(&tail);
    let attempt = tail
        .rfind("[daemon] starting for ")
        .map_or(&tail[..], |at| &tail[at..]);
    let line = attempt
        .lines()
        .rev()
        .map(str::trim)
        .find(|line| line.starts_with("Daemon error:") || line.starts_with("Error:"))?;
    let line = line
        .replace(
            " The database may be checkpointing; please retry later.",
            "",
        )
        .replace("The database may be checkpointing; please retry later.", "");
    let line = line.trim();
    (!line.is_empty()).then(|| line.chars().take(2000).collect())
}

/// Retries [`DaemonClient::connect`] makes after a connection-level failure:
/// 0.2 + 0.4 + 0.6 + 0.8 + 1.0 = 3s of waiting at most.
const CONNECT_RETRY_ATTEMPTS: u32 = 5;

/// Whether `error` is a connection that was reset, refused or cut — what a
/// daemon still tearing down produces — rather than an answer.
fn is_transient_connection_failure(error: &anyhow::Error) -> bool {
    use std::io::ErrorKind;
    let io_kind = error.chain().any(|cause| {
        cause.downcast_ref::<std::io::Error>().is_some_and(|io| {
            matches!(
                io.kind(),
                ErrorKind::ConnectionReset
                    | ErrorKind::ConnectionRefused
                    | ErrorKind::ConnectionAborted
                    | ErrorKind::BrokenPipe
                    | ErrorKind::UnexpectedEof
            )
        })
    });
    if io_kind {
        return true;
    }
    let text = format!("{error:#}").to_ascii_lowercase();
    [
        "connection reset",
        "connection refused",
        "broken pipe",
        "connection closed before message completed",
    ]
    .iter()
    .any(|needle| text.contains(needle))
}

fn verify_requested_config_with_health(
    db_path: &Path,
    health: &nestweaver_proto::HealthCheckResponse,
    requested_path: &Path,
) -> Result<()> {
    let requested = RestartConfig::for_cold_start(Some(requested_path))?;
    let remedy = restart_with_requested_config_remedy(db_path, &requested);
    let instance_id = nestweaver_daemon::lifecycle::instance_id_from_db_path(db_path);
    let _pidfile = open_verified_live_pidfile(&instance_id, health.pid).with_context(|| {
        format!(
            "cannot prove ownership for the running daemon while enforcing explicit --config {}. {}",
            requested.as_path().unwrap().display(),
            restart_with_requested_config_remedy(db_path, &requested)
        )
    })?;
    let binding = nestweaver_daemon::lifecycle::read_effective_config_binding_for_verified_pid(
        &instance_id,
        health.pid,
    )
    .with_context(|| {
        format!(
            "cannot verify the running daemon's effective config for explicit --config {}; effective config is unknown. {}",
            requested.as_path().unwrap().display(),
            restart_with_requested_config_remedy(db_path, &requested)
        )
    })?;
    verify_requested_config_evidence(db_path, health, &requested, binding).with_context(|| {
        format!(
            "the running daemon did not accept explicit --config {}; {remedy}",
            requested.as_path().unwrap().display()
        )
    })
}

/// Require an already-running daemon to prove that it is honoring an explicit
/// caller config. Canonical path identity is the contract; valid edits at the
/// same path do not require a restart.
pub async fn verify_running_daemon_config(db_path: &Path, requested_path: &Path) -> Result<()> {
    let requested = RestartConfig::for_cold_start(Some(requested_path))?;
    let remedy = restart_with_requested_config_remedy(db_path, &requested);
    // The incumbent may have claimed its pidfile before binding the socket.
    // Use the same bounded readiness budget as a newly launched daemon.
    let health = DaemonClient::wait_healthy(db_path, autostart::daemon_boot_timeout_for(db_path))
        .await
        .with_context(|| {
            format!(
                "cannot reach a healthy running daemon to verify explicit --config {}; effective config is unknown. {remedy}",
                requested.as_path().unwrap().display()
            )
        })?;
    verify_requested_config_with_health(db_path, &health, requested_path)
}

/// Connect to a replacement and require current-version runtime identity,
/// pidfile ownership, and exact effective-config agreement before accepting it.
pub async fn connect_verified_replacement(
    sock_path: &PathBuf,
    db_path: &Path,
    expected_config: &RestartConfig,
) -> Result<DaemonClient> {
    let mut client = DaemonClient::connect_to_socket(sock_path).await?;
    let health = client.health_check().await?;
    let instance_id = nestweaver_daemon::lifecycle::instance_id_from_db_path(db_path);
    // Hold the exact verified pidfile inode open until the sidecar and all
    // post-spawn evidence have been checked.
    let _pidfile = open_verified_live_pidfile(&instance_id, health.pid)?;
    let binding = nestweaver_daemon::lifecycle::read_effective_config_binding_for_verified_pid(
        &instance_id,
        health.pid,
    )?;
    verify_replacement_evidence(&instance_id, &health, expected_config, binding).with_context(
        || {
            format!(
                "replacement daemon at {} failed identity/config verification; stop it manually before retrying",
                sock_path.display()
            )
        },
    )?;
    Ok(client)
}

/// Does the launch agent serving this instance run a binary other than `exe`?
/// Both are compared by canonical path, so a symlink to this binary is this
/// binary. No agent at all is `false`: the restart then starts one normally.
#[cfg_attr(not(any(target_os = "macos", test)), allow(dead_code))]
fn agent_runs_another_binary(agent_program: Option<&Path>, exe: &Path) -> bool {
    let Some(program) = agent_program else {
        return false;
    };
    let canonical = |path: &Path| fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    canonical(program) != canonical(exe)
}

/// Whether a version-mismatch restart can bring the daemon to this client's
/// version, given that it relaunches the instance's launch agent as written
/// (nw-729: a client never rewrites the agent).
#[cfg_attr(not(any(target_os = "macos", test)), allow(dead_code))]
#[derive(Debug, Clone, PartialEq, Eq)]
enum AgentRestartCheck {
    /// No agent, the agent runs this binary, or it runs another binary at
    /// this version: relaunching it reaches this version.
    Proceed,
    /// The agent's program is gone; a relaunch could not start anything.
    ProgramMissing(PathBuf),
    /// An agent exists but its program cannot be read from its plist; a
    /// relaunch would be refused, leaving no daemon.
    AgentUnreadable,
    /// The agent runs another binary at a different version; a relaunch
    /// would bring that version back.
    WouldRestoreVersion { program: PathBuf, version: String },
}

/// Decide [`AgentRestartCheck`]. `probe` reports the version a program
/// prints; `None` (it could not be run) proceeds, as the restart did before
/// this check, because the restart verifies the replacement anyway.
#[cfg_attr(not(any(target_os = "macos", test)), allow(dead_code))]
fn check_agent_restart(
    agent_program: Option<&Path>,
    agent_unreadable: bool,
    exe: &Path,
    our_version: &str,
    probe: impl FnOnce(&Path) -> Option<String>,
) -> AgentRestartCheck {
    if agent_unreadable {
        return AgentRestartCheck::AgentUnreadable;
    }
    let Some(program) = agent_program else {
        return AgentRestartCheck::Proceed;
    };
    if !program.exists() {
        return AgentRestartCheck::ProgramMissing(program.to_path_buf());
    }
    if !agent_runs_another_binary(Some(program), exe) {
        return AgentRestartCheck::Proceed;
    }
    // A build suffix (`12.0.4+release-fixture-hooks`) is not a different
    // release; compare the release number only.
    let release = |version: &str| version.split('+').next().unwrap_or(version).to_string();
    match probe(program) {
        Some(version) if release(&version) != release(our_version) => {
            AgentRestartCheck::WouldRestoreVersion {
                program: program.to_path_buf(),
                version,
            }
        }
        _ => AgentRestartCheck::Proceed,
    }
}

/// Compare SemVer precedence, ignoring build metadata.
#[cfg_attr(not(any(target_os = "macos", test)), allow(dead_code))]
fn release_is_newer(a: &str, b: &str) -> Option<bool> {
    let a = semver::Version::parse(a).ok()?;
    let b = semver::Version::parse(b).ok()?;
    Some(a.cmp_precedence(&b).is_gt())
}

#[derive(Debug, PartialEq, Eq)]
enum VersionAction {
    Reuse,
    Upgrade,
    UpdateRequired,
}

fn version_action(daemon: &str, client: &str) -> VersionAction {
    if daemon == client {
        return VersionAction::Reuse;
    }
    let (Ok(daemon), Ok(client)) = (
        semver::Version::parse(daemon),
        semver::Version::parse(client),
    ) else {
        return VersionAction::UpdateRequired;
    };
    match client.cmp_precedence(&daemon) {
        std::cmp::Ordering::Greater => VersionAction::Upgrade,
        std::cmp::Ordering::Equal => VersionAction::Reuse,
        std::cmp::Ordering::Less => VersionAction::UpdateRequired,
    }
}

fn client_update_required(daemon: &str, client: &str) -> anyhow::Error {
    anyhow::anyhow!(
        "daemon version {daemon} is newer than or cannot be ordered against client {client}; update the client to match the daemon. An intentional downgrade requires an explicit daemon restart or rollback with the appropriate storage checks"
    )
}

/// Guard the shutdown RPC with the version observed under the spawn lock.
async fn shutdown_for_upgrade<F, Fut>(daemon: &str, client: &str, shutdown: F) -> Result<bool>
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = Result<bool>>,
{
    match version_action(daemon, client) {
        VersionAction::Upgrade => shutdown().await,
        VersionAction::Reuse => {
            anyhow::bail!("daemon already matches client; no shutdown requested")
        }
        VersionAction::UpdateRequired => Err(client_update_required(daemon, client)),
    }
}

/// The version `program --version` prints (`nestweaver X.Y.Z`), bounded so a
/// wedged binary cannot hang a client connect.
#[cfg(target_os = "macos")]
fn probe_program_version(program: &Path) -> Option<String> {
    let mut child = std::process::Command::new(program)
        .arg("--version")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .ok()?;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while child.try_wait().ok()?.is_none() {
        if std::time::Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return None;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    let mut out = String::new();
    std::io::Read::read_to_string(&mut child.stdout.take()?, &mut out).ok()?;
    out.split_whitespace().nth(1).map(str::to_string)
}

/// nw-729. A version-mismatch restart relaunches the instance's launch agent
/// as written. Refuse BEFORE shutting anything down when that cannot reach
/// this client's version, and name the explicit command that can.
fn refuse_restart_that_cannot_change_the_version(
    db_path: &Path,
    daemon_version: &str,
    our_version: &str,
) -> Result<()> {
    #[cfg(target_os = "macos")]
    {
        let instance_id = nestweaver_daemon::lifecycle::instance_id_from_db_path(db_path);
        let agent = nestweaver_daemon::launchd::agent_program(&instance_id);
        let (program, unreadable) = match agent {
            nestweaver_daemon::launchd::AgentProgram::Absent => (None, false),
            nestweaver_daemon::launchd::AgentProgram::Unreadable => (None, true),
            nestweaver_daemon::launchd::AgentProgram::Program(path) => (Some(path), false),
        };
        let exe = std::env::current_exe().context("cannot determine this client's binary")?;
        let db = db_path.display();
        let restart = format!("`{} daemon --db {db} restart`", exe.display());
        match check_agent_restart(
            program.as_deref(),
            unreadable,
            &exe,
            our_version,
            probe_program_version,
        ) {
            AgentRestartCheck::Proceed => {}
            AgentRestartCheck::AgentUnreadable => anyhow::bail!(
                "the daemon for {db} is version {daemon_version} and this client is \
                 {our_version}, but its launch agent {} cannot be read, so an automatic restart \
                 could not start a replacement. Run {restart} to reinstall the agent with this \
                 binary.",
                nestweaver_daemon::lifecycle::launchd_plist_path(&instance_id).display()
            ),
            AgentRestartCheck::ProgramMissing(program) => anyhow::bail!(
                "the daemon for {db} is version {daemon_version} and this client is \
                 {our_version}, but its launch agent runs {}, which no longer exists, so an \
                 automatic restart could not start a replacement. Run {restart} to reinstall \
                 the agent with this binary.",
                program.display()
            ),
            AgentRestartCheck::WouldRestoreVersion { program, version } => {
                let app_owned = program.to_string_lossy().contains(".app/Contents/MacOS/");
                let update = if release_is_newer(&version, our_version) == Some(true) {
                    format!(
                        "This client is the older one: update it ({}). Running {restart} would \
                         downgrade the daemon to {our_version}.",
                        exe.display()
                    )
                } else if app_owned {
                    "Update the NestWeaver app and reopen it so its daemon matches this client, \
                     or run {restart} to move the daemon to this binary (the app moves it back \
                     the next time it starts)."
                        .replace("{restart}", &restart)
                } else {
                    format!(
                        "Update {}, or run {restart} to move the daemon to this binary.",
                        program.display()
                    )
                };
                anyhow::bail!(
                    "the daemon for {db} is version {daemon_version} and this client is \
                     {our_version}. Its launch agent runs {} (version {version}), and a client \
                     restart relaunches that agent as written, so it cannot reach {our_version}. \
                     {update}",
                    program.display()
                );
            }
        }
    }
    #[cfg(not(target_os = "macos"))]
    let _ = (db_path, daemon_version, our_version);
    Ok(())
}

impl DaemonClient {
    /// Connect to the daemon for the given database, auto-starting if needed.
    ///
    /// After connecting, performs a version check. If the running daemon's
    /// version is older than this binary's version, it asks the daemon to
    /// gracefully drain active writes and shut down, then restarts. A newer
    /// or unorderable daemon requires updating the client.
    ///
    /// Autostarts with [`autostart::DaemonUsage::OneShot`] — the daemon this
    /// spawns gets the shortened ephemeral idle-timeout when `db_path` looks
    /// temporary. Use [`Self::connect_long_running`] for a foreground session
    /// (`ui`, `watch`, `mcp`) that is expected to hold the connection open for
    /// an unbounded, human-paced duration; see nw-088 leg (2) FOLLOW-UP.
    pub async fn connect(db_path: &Path, config_path: Option<&Path>) -> Result<Self> {
        Self::connect_with_usage(db_path, config_path, autostart::DaemonUsage::OneShot).await
    }

    /// Connect the way [`Self::connect`] does, but DECLARE this session as
    /// long-running: the daemon autostarted (or restarted for an upgrade)
    /// here always gets the normal idle-timeout budget,
    /// regardless of where `db_path` lives.
    ///
    /// nw-088 leg (2) FOLLOW-UP. Reproduced three times: `ui --db <path
    /// under /tmp>` autostarted with the same 60s ephemeral idle-timeout a
    /// one-shot `index` correctly gets, and the daemon self-terminated out
    /// from under the live UI session ~55-100s later — every daemon-routed
    /// endpoint (`/api/v1/search`, `/api/v1/symbol/{uid}`,
    /// `/api/v1/brain/context`, `/api/v1/events`) then 503s until the
    /// operator restarts it. `ui`, `watch` (blocks on Ctrl-C while the
    /// daemon indexes in the background) and `mcp` (an agent's stdio
    /// session) are the three commands in this binary that hold a
    /// connection open indefinitely rather than issuing an RPC and exiting;
    /// each calls this instead of `connect`.
    pub async fn connect_long_running(db_path: &Path, config_path: Option<&Path>) -> Result<Self> {
        Self::connect_with_usage(db_path, config_path, autostart::DaemonUsage::LongRunning).await
    }

    /// One retryable attempt of [`Self::connect_with_usage`]'s first step:
    /// connect to the socket autostart reported, and run the bounded health
    /// check.
    #[allow(clippy::ptr_arg)]
    async fn connect_and_check_health(
        sock_path: &PathBuf,
    ) -> Result<(Self, nestweaver_proto::HealthCheckResponse)> {
        let mut client = Self::connect_to_socket(sock_path).await?;
        // Version check. Bounded so a connected-but-unresponsive daemon can't hang connect().
        let resp = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            client
                .inner
                .health_check(nestweaver_proto::HealthCheckRequest {}),
        )
        .await
        .context("health check timed out — daemon connected but unresponsive")?
        .context("health check failed")?
        .into_inner();
        // A responsive daemon with an orphaned backing file remains the
        // incumbent. Preserve access to diagnosis/shutdown; returning a
        // connection error here would invite autostart of another writer.
        disclose_same_version_resolver_skew(&resp);
        Ok((client, resp))
    }

    async fn connect_with_usage(
        db_path: &Path,
        config_path: Option<&Path>,
        usage: autostart::DaemonUsage,
    ) -> Result<Self> {
        nestweaver_engine::publication::refuse_special_database_anchor(db_path)?;
        nestweaver_daemon::lifecycle::watch_daemon_exit_as_client(db_path);
        // A daemon that was just killed can still be tearing down: its socket
        // accepts and then resets, or refuses, for a moment. Clients that
        // arrived in that window failed outright (26 of 30 in QA) although the
        // next attempt autostarts cleanly, so a connection-level failure gets
        // a short bounded retry. Anything else fails at once.
        let mut attempt: u32 = 0;
        let (sock_path, mut client, resp) = loop {
            // Ensuring (autostarting) the daemon is NOT retried: its failure
            // is an answer, and the daemon's own startup error, now quoted in
            // it, may well mention a refused connection. Only connecting to
            // and health-checking a daemon it reported as up is retried; the
            // next attempt re-ensures, so a daemon that finished exiting in
            // between is started afresh.
            let sock_path =
                autostart::ensure_daemon_for_client_async(db_path, config_path, usage).await?;
            match Self::connect_and_check_health(&sock_path).await {
                Ok((client, resp)) => break (sock_path, client, resp),
                Err(error)
                    if attempt < CONNECT_RETRY_ATTEMPTS
                        && is_transient_connection_failure(&error) =>
                {
                    attempt += 1;
                    debug!(
                        attempt,
                        "daemon connection failed transiently, retrying: {error:#}"
                    );
                    tokio::time::sleep(std::time::Duration::from_millis(200 * u64::from(attempt)))
                        .await;
                }
                Err(error) => return Err(error),
            }
        };

        let our_version = env!("CARGO_PKG_VERSION");
        let action = version_action(&resp.version, our_version);
        if action == VersionAction::UpdateRequired {
            return Err(client_update_required(&resp.version, our_version));
        }
        if action == VersionAction::Upgrade {
            refuse_restart_that_cannot_change_the_version(db_path, &resp.version, our_version)?;
            // Capture the ORIGINAL daemon's trustworthy plan before waiting
            // for the transaction lock. A concurrent/manual winner must later
            // prove continuity with this plan; its own provenance can never be
            // treated as the expectation.
            let original_prepared = prepare_restart(db_path, &resp, config_path)?;
            let expected_config = original_prepared.config.clone();

            // PREPARE -> COMMIT. Retain the instance spawn lock through
            // replacement verification. If another client completed the
            // upgrade while we waited, verify it against the original plan.
            let spawn_lock = autostart::SpawnLock::acquire_async(db_path).await?;
            client = Self::connect_to_socket(&sock_path)
                .await
                .context("reconnect to daemon after acquiring restart spawn lock")?;
            let locked_health = client.health_check().await.context(
                "refusing automatic daemon restart: could not revalidate the live daemon after acquiring the spawn lock; no shutdown was requested",
            )?;
            let locked_action = version_action(&locked_health.version, our_version);
            if locked_action == VersionAction::UpdateRequired {
                return Err(client_update_required(&locked_health.version, our_version));
            }
            if locked_action == VersionAction::Reuse {
                let verified = connect_verified_replacement(
                    &sock_path,
                    db_path,
                    &expected_config,
                )
                .await
                .context(
                    "current-version daemon that won the restart race did not preserve the original effective config",
                )?;
                info!("another client completed and verified the daemon upgrade");
                return Ok(verified);
            }
            let prepared = prepare_restart(db_path, &locked_health, config_path).and_then(|value| {
                anyhow::ensure!(
                    value.config == expected_config,
                    "daemon effective config changed while waiting for the restart transaction lock; refusing shutdown"
                );
                Ok(value)
            });
            drop(original_prepared);
            warn!(
                daemon_version = %locked_health.version,
                client_version = %our_version,
                "newer client — requesting graceful daemon upgrade"
            );
            client = run_prepared_restart(
                prepared,
                || async {
                    shutdown_for_upgrade(&locked_health.version, our_version, || async {
                        let shutdown = client
                            .inner
                            .shutdown(nestweaver_proto::ShutdownRequest {})
                            .await
                            .context(
                                "daemon shutdown request failed; refusing to spawn a replacement",
                            )?
                            .into_inner();
                        Ok(shutdown.ok)
                    })
                    .await
                },
                |mut prepared| async move {
                    // Wait on the already-open inode whose lock and PID were
                    // verified during PREPARE. Never reread the path or signal
                    // a successor.
                    prepared.wait_for_owner_release().await?;

                    // wait_for_owner_release returned, so the old owner's
                    // pidfile flock is released AND the database write lock is
                    // not Held — the same evidence daemon startup requires
                    // (Unknown proceeds, exactly as the start guard's
                    // deliberate exception does). We hold the inode lock, and
                    // a stale socket cannot belong to a successor because the
                    // spawn lock has covered the whole transaction.
                    let stale_socket = nestweaver_daemon::lifecycle::socket_path(
                        &nestweaver_daemon::lifecycle::instance_id_from_db_path(db_path),
                    );
                    let _ = fs::remove_file(stale_socket);
                    prepared.release_pidfile_lock();

                    // Re-start from the captured owned decision; the sidecar
                    // is never read again after the old daemon dies.
                    let restart_config = prepared.config.clone();
                    let (sock_path, spawn_lock) = autostart::ensure_daemon_with_spawn_lock_async(
                        db_path,
                        restart_config.as_path(),
                        spawn_lock,
                        usage,
                    )
                    .await?;
                    let verified =
                        connect_verified_replacement(&sock_path, db_path, &restart_config).await;
                    drop(spawn_lock);
                    verified
                },
            )
            .await?;

            info!("reconnected after daemon restart");
        } else if let Some(requested_config) = config_path {
            // A compatible daemon is not restarted, so success is allowed
            // only after proving that the explicit caller config is the same
            // canonical path as the daemon's typed live provenance.
            verify_requested_config_with_health(db_path, &resp, requested_config)?;
        }

        Ok(client)
    }

    /// Attach for a read without creating a database, starting or restarting a
    /// process. An absent logical anchor can name a live snapshot replica.
    /// Return the SAME verified client for the query; never probe then autostart.
    pub async fn connect_existing_verified_read(
        db_path: &Path,
        config_path: Option<&Path>,
    ) -> Result<Option<Self>> {
        Self::connect_existing_verified_read_impl(db_path, config_path, false).await
    }

    /// A file-less anchor must be served by a verified read-only replica.
    /// Pin its channel to the original connection for the entire attachment.
    pub async fn connect_existing_verified_replica(
        db_path: &Path,
        config_path: Option<&Path>,
    ) -> Result<Option<Self>> {
        Self::connect_existing_verified_read_impl(db_path, config_path, true).await
    }

    async fn connect_existing_verified_read_impl(
        db_path: &Path,
        config_path: Option<&Path>,
        replica_only: bool,
    ) -> Result<Option<Self>> {
        // Parse caller intent even when no socket exists. A bad explicit or
        // persisted config must not be mistaken for an absent local endpoint.
        let effective = RestartConfig::for_automatic_cold_start(db_path, config_path)?;
        let instance_id = nestweaver_daemon::lifecycle::instance_id_from_db_path(db_path);
        if !nestweaver_daemon::lifecycle::daemon_socket_candidates(&instance_id)
            .iter()
            .any(|path| path.exists())
        {
            return Ok(None);
        }
        let mut client = match Self::connect_existing_with_reconnect(db_path, !replica_only).await {
            Ok(client) => client,
            // Stale socket files are still no live local endpoint. Preserve
            // missing-DB upstream-only routing without spawning anything.
            Err(error)
                if error.chain().any(|cause| {
                    cause.downcast_ref::<std::io::Error>().is_some_and(|io| {
                        matches!(
                            io.kind(),
                            std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused
                        )
                    })
                }) =>
            {
                return Ok(None);
            }
            Err(error) => return Err(error),
        };
        let health = if replica_only {
            match tokio::time::timeout(std::time::Duration::from_secs(5), client.health_check())
                .await
            {
                Ok(Ok(health)) if health.serves_read_only_replica() => health,
                _ => return Ok(None),
            }
        } else {
            client.health_check().await?
        };
        verify_existing_read_health(db_path, &health)?;
        let _identity = verified_incumbent_identity(db_path, &instance_id, &health)?;
        if let Some(config) = effective.as_path() {
            verify_requested_config_with_health(db_path, &health, config)?;
        }
        Ok(Some(client))
    }

    /// Connect to an already-running daemon for this database without
    /// auto-starting a new process.
    pub async fn connect_existing(db_path: &Path) -> Result<Self> {
        Self::connect_existing_with_reconnect(db_path, true).await
    }

    async fn connect_existing_with_reconnect(db_path: &Path, reconnect: bool) -> Result<Self> {
        let canonical_db = std::fs::canonicalize(db_path).unwrap_or_else(|_| db_path.to_path_buf());
        let instance_id = nestweaver_daemon::lifecycle::instance_id_from_db_path(&canonical_db);
        // Attempt each candidate asynchronously. A synchronous acceptance
        // preflight both consumed an extra peer connection and could pin the
        // executor behind a full Unix backlog, defeating callers' deadlines.
        let candidates = nestweaver_daemon::lifecycle::daemon_socket_candidates(&instance_id);
        let mut last_error = None;
        for sock_path in &candidates {
            if !sock_path.exists() {
                continue;
            }
            nestweaver_daemon::lifecycle::watch_daemon_exit_as_client(db_path);
            match Self::connect_to_socket_with_reconnect(sock_path, reconnect).await {
                Ok(client) => return Ok(client),
                Err(error) => last_error = Some(error),
            }
        }
        if let Some(error) = last_error {
            return Err(error);
        }
        anyhow::bail!(
            "daemon socket not found at {}",
            nestweaver_daemon::lifecycle::socket_path(&instance_id).display()
        )
    }

    /// Connect to an existing socket without auto-start or version check.
    #[allow(clippy::ptr_arg)]
    async fn connect_to_socket(sock_path: &PathBuf) -> Result<Self> {
        Self::connect_to_socket_with_reconnect(sock_path, true).await
    }

    async fn connect_to_socket_with_reconnect(
        sock_path: &PathBuf,
        reconnect: bool,
    ) -> Result<Self> {
        let connected = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let path = sock_path.clone();
        let channel = Endpoint::try_from("http://[::]:50051")
            .context("failed to create endpoint")?
            // Bound connection establishment so a wedged/half-open socket can't hang the
            // client forever. Per-RPC timeouts are applied by callers (query paths) rather
            // than here, so long-running RPCs (index/embed/backup) aren't capped.
            .connect_timeout(std::time::Duration::from_secs(5))
            .connect_with_connector(service_fn(move |_: Uri| {
                let path = path.clone();
                let connected = connected.clone();
                async move {
                    if !reconnect && connected.swap(true, std::sync::atomic::Ordering::AcqRel) {
                        return Err(std::io::Error::new(
                            std::io::ErrorKind::ConnectionAborted,
                            "verified replica connection was lost",
                        ));
                    }
                    let stream = tokio::net::UnixStream::connect(path).await?;
                    Ok::<_, std::io::Error>(TokioIo::new(stream))
                }
            }))
            .await
            .with_context(|| format!("failed to connect to daemon at {}", sock_path.display()))?;

        Ok(Self {
            inner: NestWeaverDaemonClient::new(channel)
                .max_decoding_message_size(256 * 1024 * 1024)
                .max_encoding_message_size(256 * 1024 * 1024),
        })
    }

    /// Wrap an already-built channel. Test seam for in-process fake daemons.
    #[cfg(test)]
    pub(crate) fn from_channel(channel: Channel) -> Self {
        Self {
            inner: NestWeaverDaemonClient::new(channel),
        }
    }

    /// Returns a mutable reference to the underlying gRPC client.
    pub fn inner_mut(&mut self) -> &mut NestWeaverDaemonClient<Channel> {
        &mut self.inner
    }

    /// Health-check the daemon, returning its version, instance, uptime —
    /// and its own OS PID. Bounded so an unresponsive daemon can't
    /// hang the caller.
    pub async fn health_check(&mut self) -> Result<nestweaver_proto::HealthCheckResponse> {
        let resp = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            self.inner
                .health_check(nestweaver_proto::HealthCheckRequest {}),
        )
        .await
        .context("health check timed out — daemon connected but unresponsive")?
        .context("health check failed")?;
        let health = resp.into_inner();
        disclose_same_version_resolver_skew(&health);
        Ok(health)
    }

    /// Return graph and structured embedding readiness for the running daemon.
    pub async fn brain_status(&mut self) -> Result<nestweaver_proto::BrainStatusResponse> {
        let resp = self
            .inner
            .brain_status(nestweaver_proto::BrainStatusRequest {})
            .await
            .context("brain_status RPC failed")?;
        Ok(resp.into_inner())
    }

    /// Read the daemon's immutable configuration provenance without graph counts.
    pub async fn effective_config(&mut self) -> Result<nestweaver_proto::EffectiveConfig> {
        self.inner
            .get_effective_config(nestweaver_proto::BrainStatusRequest {})
            .await
            .context("get_effective_config RPC failed")
            .map(tonic::Response::into_inner)
    }

    /// Read live runtime diagnostics even when typed graph counts are stale.
    /// Uses the already-connected daemon and never invents current graph counts.
    pub async fn brain_runtime_status(&mut self) -> Result<runtime_status::RuntimeStatus> {
        let response = self
            .inner
            .brain_status_json(nestweaver_proto::JsonRequest {
                args_json: "{}".to_string(),
            })
            .await
            .context("brain_status_json runtime RPC failed")?;
        let value = serde_json::from_str(&response.into_inner().result_json)
            .context("decode brain_status_json runtime response")?;
        runtime_status::RuntimeStatus::from_status_json(&value)
    }

    /// List Contract nodes through the daemon, optionally resolving an exact
    /// repository UID or case-insensitive repository display name there.
    pub async fn list_contracts(
        &mut self,
        repo: Option<&str>,
    ) -> Result<Vec<nestweaver_schema::Contract>> {
        let response = self
            .inner
            .list_contracts(nestweaver_proto::ListContractsRequest {
                repo: repo.map(str::to_string),
            })
            .await
            .context("list_contracts RPC failed")?
            .into_inner();
        Ok(response
            .contracts
            .into_iter()
            .map(|contract| nestweaver_schema::Contract {
                uid: contract.uid,
                kind: contract.kind,
                verb: contract.verb,
                path: contract.path,
                operation_id: contract.operation_id,
                repo_uid: contract.repo_uid,
                source_path: contract.source_path,
                confidence: contract.confidence,
            })
            .collect())
    }

    /// The running daemon's own PID, as reported over its socket.
    ///
    /// Cross-check this against a pidfile PID before signaling that PID: a
    /// foreign PID written into the pidfile of a LIVE daemon fails this
    /// check (the socket still reports the real daemon's PID), while a plain
    /// flock check would have trusted the file.
    pub async fn socket_reported_pid(&mut self) -> Result<u32> {
        Ok(self.health_check().await?.pid)
    }

    /// Poll until the daemon for `db_path` answers a health check or
    /// `timeout` elapses. Does NOT auto-start anything — use after
    /// triggering a start (launchd kickstart / fork) to detect an
    /// eventually-healthy daemon whose boot outlives a short fixed wait.
    pub async fn wait_healthy(
        db_path: &Path,
        timeout: std::time::Duration,
    ) -> Result<nestweaver_proto::HealthCheckResponse> {
        let start = std::time::Instant::now();
        let mut delay = std::time::Duration::from_millis(100);
        let max_delay = std::time::Duration::from_secs(1);
        loop {
            // health_check has its own 10s timeout, and the deadline below is
            // only checked BETWEEN attempts — cap each attempt at the
            // remaining budget so the loop never overshoots `timeout` by up
            // to 10s.
            let remaining = timeout.saturating_sub(start.elapsed());
            match tokio::time::timeout(remaining, async {
                let mut client = Self::connect_existing(db_path).await?;
                client.health_check().await
            })
            .await
            {
                Ok(Ok(resp)) => {
                    anyhow::ensure!(
                        resp.backing_file_valid != Some(false),
                        "daemon is responsive but its database backing file is unhealthy: {}",
                        resp.backing_file_error
                    );
                    return Ok(resp);
                }
                Ok(Err(error)) => {
                    tracing::debug!("wait_healthy: daemon not yet healthy: {error:#}")
                }
                Err(_) => tracing::debug!("wait_healthy: attempt exceeded the remaining budget"),
            }
            if start.elapsed() >= timeout {
                anyhow::bail!(
                    "daemon for {} did not become healthy within {:.1}s",
                    db_path.display(),
                    timeout.as_secs_f64()
                );
            }
            tokio::time::sleep(delay.min(timeout.saturating_sub(start.elapsed()))).await;
            delay = (delay * 2).min(max_delay);
        }
    }

    /// Wait for a just-spawned daemon using one end-to-end deadline budget.
    ///
    /// Connection establishment, gRPC health, pidfile ownership, and live
    /// effective-config attestation all fit inside `timeout`. `ignore_pid` is
    /// the unowned pidfile value observed before spawn and must not be mistaken
    /// for the replacement dying before it has rewritten the pidfile.
    ///
    /// When the pidfile flock proof cannot run — the pidfile was unlinked
    /// under a live daemon, so its lock survives only on the orphaned inode —
    /// the incumbent is ADOPTED for reads on kernel-supplied socket peer
    /// credentials instead (see [`verified_incumbent_identity`]). This scope
    /// cut is deliberate: the restart/signaling paths ([`prepare_restart`],
    /// [`connect_verified_replacement`], [`PreparedRestart::wait_for_owner_release`])
    /// KEEP the strict pidfile-inode gate, so a pidfile-less daemon can be
    /// adopted for reads but never auto-restarted or signaled.
    pub async fn wait_ready(
        db_path: &Path,
        timeout: std::time::Duration,
        ignore_pid: Option<i32>,
        expected_config: &RestartConfig,
        mut abort: Option<ReadinessAbort<'_>>,
    ) -> Result<nestweaver_proto::HealthCheckResponse> {
        let started = std::time::Instant::now();
        let started_wall = std::time::SystemTime::now();
        let instance_id = nestweaver_daemon::lifecycle::instance_id_from_db_path(db_path);
        let pidfile = nestweaver_daemon::lifecycle::pidfile_path(&instance_id);
        let mut delay = std::time::Duration::from_millis(50);
        let max_delay = std::time::Duration::from_millis(500);
        let reported = || {
            daemon_startup_error(
                &nestweaver_daemon::lifecycle::log_path(&instance_id),
                started_wall,
            )
            .map(|error| format!("\nThe daemon reported: {error}"))
            .unwrap_or_default()
        };

        loop {
            let remaining = timeout.saturating_sub(started.elapsed());
            if remaining.is_zero() {
                break;
            }

            match tokio::time::timeout(remaining, Self::connect_existing(db_path)).await {
                Ok(Ok(mut client)) => {
                    let remaining = timeout.saturating_sub(started.elapsed());
                    match tokio::time::timeout(remaining, client.health_check()).await {
                        Ok(Ok(health)) => {
                            // Health is the externally visible readiness
                            // boundary. By contract, durable configured intent
                            // and the live binding are already published.
                            if started.elapsed() >= timeout {
                                break;
                            }
                            let _owned =
                                verified_incumbent_identity(db_path, &instance_id, &health)?;
                            let binding = nestweaver_daemon::lifecycle::read_effective_config_binding_for_verified_pid(
                                &instance_id,
                                health.pid,
                            )?;
                            verify_replacement_evidence(
                                &instance_id,
                                &health,
                                expected_config,
                                binding,
                            )?;
                            if started.elapsed() >= timeout {
                                break;
                            }
                            return Ok(health);
                        }
                        Ok(Err(error)) => tracing::debug!(
                            "wait_ready: daemon connected but health is not ready: {error:#}"
                        ),
                        Err(_) => break,
                    }
                }
                Ok(Err(error)) => {
                    tracing::debug!("wait_ready: daemon not connectable yet: {error:#}")
                }
                Err(_) => break,
            }

            // nw-309: the pidfile check below can only fire once a pidfile
            // EXISTS. A daemon that dies before writing one — it cannot create
            // its runtime directory, the config is rejected, the binary is
            // wrong — leaves this loop nothing to observe, so "will never boot"
            // is indistinguishable from "still booting" and the caller waits
            // out the whole ceiling. `abort` is the other channel: the caller
            // holding the spawned process can answer that question directly.
            if let Some(abort) = abort.as_mut()
                && let Some(reason) = abort()
            {
                anyhow::bail!(
                    "daemon for {} will not become healthy: {reason}. Check the daemon logs: {}{}",
                    db_path.display(),
                    nestweaver_daemon::lifecycle::log_hint(&instance_id),
                    reported(),
                );
            }

            if let Some(pid) = autostart::read_pid(&pidfile)
                && Some(pid) != ignore_pid
                && !autostart::is_process_alive(pid)
            {
                // The daemon's own startup error, when it logged one, is the
                // answer; without it the operator was told to run `daemon
                // start`, which fails the same way.
                let reported = reported();
                if !reported.is_empty() {
                    anyhow::bail!(
                        "daemon process {pid} exited before becoming healthy for {}.{reported}\n\
                         Full log: {}",
                        db_path.display(),
                        nestweaver_daemon::lifecycle::log_hint(&instance_id),
                    );
                }
                anyhow::bail!(
                    "daemon process {pid} exited before becoming healthy for {}. Check the daemon logs: {}. \
                     If this was a restart replacement (e.g. it lost the database write lock to a third party \
                     after the previous owner released it), the previous daemon is already stopped and the \
                     database currently has no daemon — `nestweaver daemon --db {} start` brings one up",
                    db_path.display(),
                    nestweaver_daemon::lifecycle::log_hint(&instance_id),
                    db_path.display()
                );
            }

            let remaining = timeout.saturating_sub(started.elapsed());
            if remaining.is_zero() {
                break;
            }
            tokio::time::sleep(delay.min(remaining)).await;
            delay = (delay * 2).min(max_delay);
        }

        anyhow::bail!(
            "daemon for {} did not become healthy and attest its effective configuration within {:.1}s. Check the daemon logs: {}. If startup is simply slow, raise {}",
            db_path.display(),
            timeout.as_secs_f64(),
            nestweaver_daemon::lifecycle::log_hint(&instance_id),
            autostart::DAEMON_BOOT_TIMEOUT_ENV
        )
    }

    /// Returns a reference to the underlying gRPC client.
    pub fn inner(&self) -> &NestWeaverDaemonClient<Channel> {
        &self.inner
    }

    /// Consumes self and returns the underlying gRPC client.
    pub fn into_inner(self) -> NestWeaverDaemonClient<Channel> {
        self.inner
    }

    /// Materialize projects from config, streaming progress.
    pub async fn materialize_projects(
        &mut self,
        config_path: &str,
        instance_id: &str,
    ) -> Result<tonic::Streaming<nestweaver_proto::IndexProgress>> {
        let resp = self
            .inner
            .materialize_projects(nestweaver_proto::MaterializeProjectsRequest {
                config_path: config_path.to_string(),
                instance_id: instance_id.to_string(),
            })
            .await
            .context("materialize_projects RPC failed")?;
        Ok(resp.into_inner())
    }

    /// Remove a vault and all its notes, headings, sections, tags.
    pub async fn remove_vault(
        &mut self,
        vault_uid: &str,
    ) -> Result<nestweaver_proto::RemoveVaultResponse> {
        let resp = self
            .inner
            .remove_vault(nestweaver_proto::RemoveVaultRequest {
                vault_uid: vault_uid.to_string(),
            })
            .await
            .context("remove_vault RPC failed")?;
        Ok(resp.into_inner())
    }

    pub async fn remove_repo(
        &mut self,
        repo_uid: &str,
    ) -> Result<nestweaver_proto::RemoveRepoResponse> {
        let resp = self
            .inner
            .remove_repo(nestweaver_proto::RemoveRepoRequest {
                repo_uid: repo_uid.to_string(),
            })
            .await
            .context("remove_repo RPC failed")?;
        Ok(resp.into_inner())
    }

    pub async fn remove_project(
        &mut self,
        project_uid: &str,
    ) -> Result<nestweaver_proto::RemoveProjectResponse> {
        let resp = self
            .inner
            .remove_project(nestweaver_proto::RemoveProjectRequest {
                project_uid: project_uid.to_string(),
            })
            .await
            .context("remove_project RPC failed")?;
        Ok(resp.into_inner())
    }

    /// Set one typed JSON annotation under the owning daemon's write gate.
    pub async fn set_extension(
        &mut self,
        uid: &str,
        key: &str,
        value: serde_json::Value,
    ) -> Result<serde_json::Value> {
        let args = serde_json::json!({ "uid": uid, "key": key, "value": value }).to_string();
        let resp = self
            .inner
            .set_extension(nestweaver_proto::JsonRequest { args_json: args })
            .await
            .context("set_extension RPC failed")?;
        serde_json::from_str(&resp.into_inner().result_json)
            .context("decode set_extension response")
    }

    /// Remove one extension property under the daemon write gate. False means
    /// the key was already absent; other properties are preserved.
    pub async fn unset_extension(&mut self, uid: &str, key: &str) -> Result<bool> {
        let args = serde_json::json!({ "uid": uid, "key": key }).to_string();
        let resp = self
            .inner
            .unset_extension(nestweaver_proto::JsonRequest { args_json: args })
            .await
            .context("unset_extension RPC failed")?;
        let parsed: serde_json::Value = serde_json::from_str(&resp.into_inner().result_json)
            .context("decode unset_extension response")?;
        Ok(parsed
            .get("removed")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false))
    }

    /// [`Self::unset_extension`] for a legacy oversized uid, addressed by its
    /// `uid_digest` (the handle `query_extensions` lists). False means no
    /// oversized entry matching the digest carried the key. More than one match
    /// is the daemon's `FailedPrecondition`, surfaced with its message.
    pub async fn unset_extension_by_uid_digest(&mut self, digest: &str, key: &str) -> Result<bool> {
        let args = serde_json::json!({ "uid_digest": digest, "key": key }).to_string();
        let resp = self
            .inner
            .unset_extension(nestweaver_proto::JsonRequest { args_json: args })
            .await
            .map_err(|status| anyhow::anyhow!("{}", status.message()))?;
        let parsed: serde_json::Value = serde_json::from_str(&resp.into_inner().result_json)
            .context("decode unset_extension response")?;
        Ok(parsed
            .get("removed")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false))
    }

    /// Forget one node's interaction memory, UNDER THE DAEMON WRITE GATE.
    ///
    /// nw-462, the second half: `interactions forget` had the identical
    /// ungated shape, having shipped in the same commit as `extensions unset`.
    pub async fn forget_interaction(&mut self, uid: &str) -> Result<bool> {
        let args = serde_json::json!({ "uid": uid }).to_string();
        let resp = self
            .inner
            .forget_interaction(nestweaver_proto::JsonRequest { args_json: args })
            .await
            .context("forget_interaction RPC failed")?;
        let parsed: serde_json::Value = serde_json::from_str(&resp.into_inner().result_json)
            .context("decode forget_interaction response")?;
        Ok(parsed
            .get("removed")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false))
    }

    pub async fn prune_stale(&mut self) -> Result<nestweaver_proto::PruneStaleResponse> {
        let resp = self
            .inner
            .prune_stale(nestweaver_proto::PruneStaleRequest {})
            .await
            .context("prune_stale RPC failed")?;
        Ok(resp.into_inner())
    }

    /// Reclaim embedding vectors left behind by deleted graph nodes (nw-204).
    ///
    /// `dry_run` reports occupancy without writing. Note that a dry run can
    /// only see what is ALREADY tombstoned; orphans that were never tombstoned
    /// are discovered by the reconcile a real run performs, so a dry run's
    /// count is a floor rather than a total.
    pub async fn compact_embeddings(
        &mut self,
        dry_run: bool,
    ) -> Result<nestweaver_proto::CompactEmbeddingsResponse> {
        let resp = self
            .inner
            .compact_embeddings(nestweaver_proto::CompactEmbeddingsRequest { dry_run })
            .await
            .context("compact_embeddings RPC failed")?;
        Ok(resp.into_inner())
    }

    /// Merge one instance's data into another.
    pub async fn merge_instance(
        &mut self,
        from_id: &str,
        to_id: &str,
    ) -> Result<nestweaver_proto::MergeInstanceResponse> {
        let resp = self
            .inner
            .merge_instance(nestweaver_proto::MergeInstanceRequest {
                from_id: from_id.to_string(),
                to_id: to_id.to_string(),
            })
            .await
            .context("merge_instance RPC failed")?;
        Ok(resp.into_inner())
    }

    /// Tell the daemon to serve the web UI on the given port.
    pub async fn serve_ui(
        &mut self,
        port: u16,
        open_browser: bool,
        watch: bool,
        watch_repo_path: &str,
        watch_instance_id: &str,
    ) -> Result<nestweaver_proto::ServeUiResponse> {
        let resp = self
            .inner
            .serve_ui(nestweaver_proto::ServeUiRequest {
                port: port as u32,
                open_browser,
                watch,
                watch_repo_path: watch_repo_path.to_string(),
                watch_instance_id: watch_instance_id.to_string(),
            })
            .await
            .context("serve_ui RPC failed")?;
        Ok(resp.into_inner())
    }

    /// Ask the daemon to stop serving the web UI (releases the listen port).
    pub async fn stop_ui(&mut self) -> Result<nestweaver_proto::StopUiResponse> {
        let resp = self
            .inner
            .stop_ui(nestweaver_proto::StopUiRequest {})
            .await
            .context("stop_ui RPC failed")?;
        Ok(resp.into_inner())
    }

    /// Tell the daemon to start a code watcher for a repository.
    pub async fn watch_code(
        &mut self,
        repo_path: &str,
        instance_id: &str,
    ) -> Result<nestweaver_proto::WatchCodeResponse> {
        self.watch_code_with_force(repo_path, instance_id, false)
            .await
    }

    /// Like [`DaemonClient::watch_code`], with explicit control over
    /// replacing an already-running watcher.
    ///
    /// A `watch` CLI that is kill -9'd leaves its daemon-side watcher
    /// running, and every new watch session then fails with "already
    /// running". `force: true` stops the orphaned incumbent and adopts the
    /// new session instead.
    pub async fn watch_code_with_force(
        &mut self,
        repo_path: &str,
        instance_id: &str,
        force: bool,
    ) -> Result<nestweaver_proto::WatchCodeResponse> {
        let resp = self
            .inner
            .watch_code(nestweaver_proto::WatchCodeRequest {
                repo_path: repo_path.to_string(),
                instance_id: instance_id.to_string(),
                force,
            })
            .await
            // The message carries an operator remedy — a pastable TOML
            // stanza — and `tonic::Status`'s Display escapes it through
            // `{:?}`, turning newlines into literal `\n`. Take the message
            // verbatim so the remedy survives the transport.
            .map_err(|status| anyhow::anyhow!("{}", status.message()))
            .context("watch_code RPC failed")?;
        Ok(resp.into_inner())
    }

    /// Ask the daemon to stop its active file watcher (if any).
    pub async fn stop_watch(&mut self) -> Result<nestweaver_proto::StopWatchResponse> {
        let resp = self
            .inner
            .stop_watch(nestweaver_proto::StopWatchRequest::default())
            .await
            .context("stop_watch RPC failed")?;
        Ok(resp.into_inner())
    }

    /// Return the authoritative embedding eligibility snapshot for a scope.
    pub async fn plan_embed(
        &mut self,
        scope: &str,
        force: bool,
    ) -> Result<nestweaver_proto::EmbedResponse> {
        let resp = self
            .inner
            .plan_embed(nestweaver_proto::EmbedRequest {
                scope: scope.to_string(),
                force,
                batch_size: 0,
                repair_identity: false,
            })
            .await
            .context("plan_embed RPC failed")?;
        Ok(resp.into_inner())
    }

    /// Run bulk embedding on the daemon using its configured embedding backend.
    ///
    /// This preserves the established source-compatible API. Identity repair
    /// uses a separate method because it requires explicit capability
    /// negotiation before the mutating RPC is sent.
    pub async fn embed(
        &mut self,
        scope: &str,
        force: bool,
        batch_size: u32,
    ) -> Result<nestweaver_proto::EmbedResponse> {
        self.embed_with_identity_repair(scope, force, batch_size, false)
            .await
    }

    /// Run bulk embedding with optional unreadable-identity repair.
    pub async fn embed_with_identity_repair(
        &mut self,
        scope: &str,
        force: bool,
        batch_size: u32,
        repair_identity: bool,
    ) -> Result<nestweaver_proto::EmbedResponse> {
        if repair_identity {
            let health = self
                .health_check()
                .await
                .context("negotiate daemon embedding repair capability")?;
            require_embedding_identity_repair_capability(&health)?;
        }
        let resp = self
            .inner
            .embed(nestweaver_proto::EmbedRequest {
                scope: scope.to_string(),
                force,
                batch_size,
                repair_identity,
            })
            .await
            .context("embed RPC failed")?;
        Ok(resp.into_inner())
    }

    /// Purge all data for an instance, streaming progress.
    pub async fn purge_instance(
        &mut self,
        instance_id: &str,
    ) -> Result<tonic::Streaming<nestweaver_proto::IndexProgress>> {
        let resp = self
            .inner
            .purge_instance(nestweaver_proto::PurgeInstanceRequest {
                instance_id: instance_id.to_string(),
            })
            .await
            .context("purge_instance RPC failed")?;
        Ok(resp.into_inner())
    }
}

#[cfg(test)]
mod status_rendering_tests {
    /// nw-203 formatted a pastable TOML stanza at column 0 so an operator
    /// could copy it straight into `instance.toml`. The CLI is that message's
    /// only consumer, and `tonic::Status`'s Display writes
    /// `", message: {:?}"` — `{:?}` on a `&str` ESCAPES newlines and quotes.
    /// So the whole formatting effort was undone in transit and the operator
    /// saw one long line of literal `\n` and `\"`.
    ///
    /// The existing test asserted on `status.message()`, the unescaped
    /// server-side string, so it could not see the transport rendering at all.
    #[test]
    fn a_multi_line_remedy_survives_the_transport_but_not_status_display() {
        let remedy = "vault path /home/me/brain is not in the allow-list.\n\nAdd this to                       your instance.toml:\n\n[[repos]]\ntype = \"vault\"\nurl =                       \"file:///home/me/brain\"";
        let status = tonic::Status::invalid_argument(remedy);

        // What the operator USED to get: escaped, single line, unpastable.
        let via_display = format!("{status}");
        assert!(
            via_display.contains("\\n"),
            "precondition: Status::Display escapes newlines: {via_display}"
        );
        assert!(
            !via_display.contains("\n[[repos]]"),
            "precondition: the stanza does not survive Display"
        );

        // What the fix takes instead: the message verbatim.
        let error = anyhow::anyhow!("{}", status.message());
        let rendered = format!("{error}");
        assert!(
            rendered.contains("\n[[repos]]\ntype = \"vault\""),
            "the TOML stanza must arrive pastable, on its own lines: {rendered}"
        );
        assert!(
            !rendered.contains("\\n"),
            "no literal escape sequences may reach the operator: {rendered}"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[tokio::test]
    async fn ordinary_clients_do_not_shutdown_newer_socket_daemon() {
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };
        use tonic::body::Body;
        use tonic::codegen::http::{Request, Response};

        #[derive(Clone)]
        struct Incumbent {
            shutdowns: Arc<AtomicUsize>,
            health_calls: Arc<AtomicUsize>,
        }
        impl tonic::server::NamedService for Incumbent {
            const NAME: &'static str = "nestweaver.daemon.v1.NestWeaverDaemon";
        }
        impl tower::Service<Request<Body>> for Incumbent {
            type Response = Response<Body>;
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
            fn call(&mut self, request: Request<Body>) -> Self::Future {
                let state = self.clone();
                Box::pin(async move {
                    #[derive(Clone)]
                    struct Health(Incumbent);
                    impl tonic::server::UnaryService<nestweaver_proto::HealthCheckRequest> for Health {
                        type Response = nestweaver_proto::HealthCheckResponse;
                        type Future = std::future::Ready<
                            Result<tonic::Response<Self::Response>, tonic::Status>,
                        >;
                        fn call(
                            &mut self,
                            _: tonic::Request<nestweaver_proto::HealthCheckRequest>,
                        ) -> Self::Future {
                            self.0.health_calls.fetch_add(1, Ordering::SeqCst);
                            std::future::ready(Ok(tonic::Response::new(
                                nestweaver_proto::HealthCheckResponse {
                                    version: "999999.0.0".into(),
                                    ..Default::default()
                                },
                            )))
                        }
                    }
                    if request.uri().path().ends_with("/HealthCheck") {
                        Ok(tonic::server::Grpc::new(tonic_prost::ProstCodec::default())
                            .unary(Health(state), request)
                            .await)
                    } else {
                        if request.uri().path().ends_with("/Shutdown") {
                            state.shutdowns.fetch_add(1, Ordering::SeqCst);
                        }
                        Ok(tonic::Status::unimplemented("unexpected RPC").into_http())
                    }
                })
            }
        }

        use std::io::Write;
        use std::os::fd::AsRawFd;
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("test.lbug");
        let id = nestweaver_daemon::lifecycle::instance_id_from_db_path(&db);
        let runtime = nestweaver_daemon::lifecycle::runtime_dir(&id);
        fs::create_dir_all(&runtime).unwrap();
        let pidpath = nestweaver_daemon::lifecycle::pidfile_path(&id);
        let mut pidfile = fs::OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(pidpath)
            .unwrap();
        assert_eq!(
            unsafe { libc::flock(pidfile.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) },
            0
        );
        write!(pidfile, "{}", std::process::id()).unwrap();
        let socket = nestweaver_daemon::lifecycle::socket_path(&id);
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        let state = Incumbent {
            shutdowns: Arc::default(),
            health_calls: Arc::default(),
        };
        let service = state.clone();
        let server = tokio::spawn(async move {
            tonic::transport::Server::builder()
                .add_service(service)
                .serve_with_incoming(tokio_stream::wrappers::UnixListenerStream::new(listener))
                .await
        });
        for usage in [
            autostart::DaemonUsage::OneShot,
            autostart::DaemonUsage::LongRunning,
        ] {
            let error = DaemonClient::connect_with_usage(&db, None, usage)
                .await
                .err()
                .expect("newer daemon requires client update");
            assert!(
                format!("{error:#}").contains("update the client"),
                "{error:#}"
            );
        }
        assert_eq!(state.health_calls.load(Ordering::SeqCst), 2);
        assert_eq!(state.shutdowns.load(Ordering::SeqCst), 0);
        server.abort();
        let _ = server.await;
        drop(pidfile);
        let _ = fs::remove_dir_all(runtime);
    }

    #[tokio::test]
    async fn shutdown_guard_calls_rpc_only_for_forward_upgrade() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let calls = AtomicUsize::new(0);
        for daemon in ["12.4.2", "12.4.1+winner", "unknown"] {
            let result = super::shutdown_for_upgrade(daemon, "12.4.1", || async {
                calls.fetch_add(1, Ordering::SeqCst);
                Ok(true)
            })
            .await;
            assert!(result.is_err());
            assert_eq!(calls.load(Ordering::SeqCst), 0);
        }
        assert!(
            super::shutdown_for_upgrade("12.4.0", "12.4.1", || async {
                calls.fetch_add(1, Ordering::SeqCst);
                Ok(true)
            })
            .await
            .unwrap()
        );
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn version_policy_never_replaces_a_newer_or_unknown_daemon() {
        use super::{VersionAction::*, version_action};
        assert_eq!(version_action("12.4.2", "12.4.1"), UpdateRequired);
        assert_eq!(version_action("12.4.1", "12.4.2"), Upgrade);
        assert_eq!(version_action("12.4.2", "12.4.2"), Reuse);
        assert_eq!(version_action("12.4.2+abc", "12.4.2+def"), Reuse);
        assert_eq!(
            version_action("12.4.2-rc.10", "12.4.2-rc.2"),
            UpdateRequired
        );
        assert_eq!(version_action("12.4.2-rc.2", "12.4.2"), Upgrade);
        assert_eq!(version_action("12.4.2", "12.4.2-rc.2"), UpdateRequired);
        assert_eq!(version_action("dev", "12.4.2"), UpdateRequired);
        assert_eq!(version_action("12.4.2.1", "12.4.2"), UpdateRequired);
    }

    #[test]
    fn repair_capability_is_required_before_the_mutating_rpc() {
        let mut legacy = nestweaver_proto::HealthCheckResponse::default();
        let error = require_embedding_identity_repair_capability(&legacy)
            .expect_err("an older daemon's default-false field must fail closed");
        assert!(
            error
                .to_string()
                .contains("does not advertise embedding identity repair")
        );

        legacy.embedding_identity_repair = true;
        require_embedding_identity_repair_capability(&legacy)
            .expect("a current daemon advertises repair explicitly");
    }

    #[test]
    fn persisted_config_refusal_ends_with_the_reset_command_alone() {
        let db = Path::new("/data/my brain/graph.lbug");
        let message = persisted_config_unusable_message(
            Path::new("/etc/nw/inst.toml"),
            db,
            "expected `]` at line 1\nsecond line of cause",
        );
        let last = message.lines().last().unwrap();
        assert_eq!(last, reset_startup_config_command(db));
        assert!(last.ends_with("start --reset"), "{last}");
        let cause_at = message.find("expected `]`").unwrap();
        let command_at = message.find("nestweaver daemon --db").unwrap();
        assert!(cause_at < command_at, "cause must precede the command");
        assert!(
            message.contains("is no longer usable: expected"),
            "the cause must not be glued to the command: {message}"
        );
    }

    fn valid_config(dir: &tempfile::TempDir, name: &str) -> PathBuf {
        let path = dir.path().join(name);
        fs::write(
            &path,
            format!(
                r#"
instance_id = "restart-test"
repos = []

[snapshot_storage]
backend = "local"
path = "{}"

[workspace]
backend = "local"
path = "{}"

[inference]
endpoint = "http://localhost:11434"
embedding_model = "nomic-embed-text"
summary_model = "qwen2.5-coder:7b"

[git]
credential_method = "gh"
"#,
                dir.path().join("snapshots").display(),
                dir.path().join("workspace").display()
            ),
        )
        .unwrap();
        path
    }

    fn binding(
        pid: u32,
        effective_config: nestweaver_daemon::lifecycle::EffectiveConfigBindingSource,
    ) -> nestweaver_daemon::lifecycle::EffectiveConfigBinding {
        nestweaver_daemon::lifecycle::EffectiveConfigBinding::new(pid, effective_config)
    }

    #[test]
    fn explicit_config_precedes_even_absent_or_corrupt_live_binding() {
        let dir = tempfile::tempdir().unwrap();
        let config = valid_config(&dir, "explicit.toml");
        let mut binding_reads = 0;
        let selected = select_restart_config(Some(&config), || {
            binding_reads += 1;
            unreachable!("an explicit config must bypass the live binding")
        })
        .unwrap();

        assert_eq!(binding_reads, 0);
        assert_eq!(
            selected,
            RestartConfig::Configured(fs::canonicalize(config).unwrap())
        );
    }

    #[test]
    fn explicit_config_must_be_parse_valid_before_shutdown() {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("invalid.toml");
        fs::write(&config, "not = [valid").unwrap();
        let error = select_restart_config(Some(&config), || unreachable!()).unwrap_err();
        assert!(
            format!("{error:#}").contains("invalid --config"),
            "unexpected error: {error:#}"
        );
    }

    #[test]
    fn ensure_config_can_start_refuses_runtime_rules_and_allows_warnings() {
        let dir = tempfile::tempdir().unwrap();
        let valid = valid_config(&dir, "valid.toml");
        let with_weights = |name: &str, weights: &str| {
            let path = dir.path().join(name);
            let mut text = fs::read_to_string(&valid).unwrap();
            text.push_str(weights);
            fs::write(&path, text).unwrap();
            path
        };
        // The same helper `prepare_restart_for` calls, with the shutdown
        // counted: a refusal must surface in PREPARE, with the old daemon
        // untouched. Dropping the `ensure_config_can_start` call inside the
        // helper makes the negative-weight case below succeed and fail this test.
        let prepare = |config: &Path| select_restartable_config(Some(config), || unreachable!());
        let mut shutdown_calls = 0;

        let ok = restart_prepare_result(Path::new("/tmp/brain.lbug"), prepare(&valid))
            .map(|_| shutdown_calls += 1);
        assert!(ok.is_ok());
        assert_eq!(shutdown_calls, 1, "a valid config proceeds to shutdown");

        let negative = with_weights(
            "negative.toml",
            "[embedding]\nweight_ppr = -0.5\nweight_bm25 = 1.0\nweight_semantic = 0.5\n",
        );
        let mut shutdown_calls = 0;
        let refused = restart_prepare_result(Path::new("/tmp/brain.lbug"), prepare(&negative))
            .map(|_| shutdown_calls += 1)
            .unwrap_err();
        let message = format!("{refused:#}");
        assert_eq!(shutdown_calls, 0, "PREPARE failure must precede shutdown");
        assert!(message.contains("invalid --config"), "{message}");
        assert!(message.contains("non-negative"), "{message}");
        assert!(
            message.starts_with("restart configuration is invalid"),
            "{message}"
        );
        assert!(
            !message.contains("ownership") && !message.contains("supervisor"),
            "{message}"
        );
        assert!(
            message.contains("daemon has not been shut down"),
            "{message}"
        );

        let warn_only = with_weights(
            "sum.toml",
            "[embedding]\nweight_ppr = 0.5\nweight_bm25 = 0.5\nweight_semantic = 0.5\n",
        );
        assert!(prepare(&warn_only).is_ok());
        assert!(ensure_config_can_start(&RestartConfig::CompiledDefaults).is_ok());
    }

    #[test]
    fn configured_and_compiled_default_bindings_become_owned_restart_args() {
        let dir = tempfile::tempdir().unwrap();
        let config = valid_config(&dir, "bound.toml");
        let canonical = fs::canonicalize(&config).unwrap();
        let configured = select_restart_config(None, || {
            Ok(binding(
                7,
                nestweaver_daemon::lifecycle::EffectiveConfigBindingSource::Configured {
                    path: canonical.to_str().unwrap().to_string(),
                },
            ))
        })
        .unwrap();
        let defaults = select_restart_config(None, || {
            Ok(binding(
                7,
                nestweaver_daemon::lifecycle::EffectiveConfigBindingSource::CompiledDefaults,
            ))
        })
        .unwrap();

        assert_eq!(configured.as_path(), Some(canonical.as_path()));
        assert_eq!(defaults.as_path(), None);
    }

    #[test]
    fn cold_restart_ignores_stale_provenance_and_uses_explicit_or_defaults() {
        let dir = tempfile::tempdir().unwrap();
        let explicit = valid_config(&dir, "cold-explicit.toml");
        let canonical = fs::canonicalize(&explicit).unwrap();

        assert_eq!(
            RestartConfig::for_cold_start(None).unwrap(),
            RestartConfig::CompiledDefaults
        );
        assert_eq!(
            RestartConfig::for_cold_start(Some(&explicit)).unwrap(),
            RestartConfig::Configured(canonical)
        );
        let missing = dir.path().join("stale-sidecar-config.toml");
        assert!(
            RestartConfig::for_cold_start(Some(&missing)).is_err(),
            "an explicit cold config is validated even though stale sidecar provenance is ignored"
        );
    }

    #[test]
    fn startup_configuration_reset_command_quotes_the_database_path() {
        let db = Path::new("/tmp/operator's data/graph.lbug");
        assert_eq!(
            reset_startup_config_command(db),
            r"nestweaver daemon --db '/tmp/operator'\''s data/graph.lbug' start --reset"
        );
    }

    #[cfg(unix)]
    #[test]
    fn explicit_config_identity_is_canonical_for_relative_and_symlink_paths() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir_in(".").unwrap();
        let real = valid_config(&dir, "real.toml");
        let link = dir.path().join("alias.toml");
        symlink(fs::canonicalize(&real).unwrap(), &link).unwrap();
        let relative = RestartConfig::for_cold_start(Some(&real)).unwrap();
        let aliased = RestartConfig::for_cold_start(Some(&link)).unwrap();
        assert_eq!(relative, aliased);
        assert!(relative.as_path().unwrap().is_absolute());
    }

    /// nw-201. `daemon start --config` verified the incumbent's CONFIG but not
    /// its VERSION, so after `cargo install` of a new build it printed "Daemon
    /// already running with requested config." and exited 0 while the previous
    /// binary was still serving. `brain status` looked healthy, so the upgrade
    /// appeared applied and was not — on 7.0.0 that meant running neither the
    /// trigram reconcile loop nor nanosecond change detection.
    ///
    /// Asserts the failure NAMES both versions and the remedy: an operator who
    /// is told "restart" without being told why is being asked to guess.
    #[test]
    fn explicit_config_evidence_refuses_a_stale_version_incumbent() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("brain.lbug");
        let requested_path = fs::canonicalize(valid_config(&dir, "requested.toml")).unwrap();
        let requested = RestartConfig::Configured(requested_path.clone());

        // The config MATCHES — this is the exact state that used to report
        // success. Only the version differs.
        let stale = nestweaver_proto::HealthCheckResponse {
            version: "0.0.1-stale".to_string(),
            instance_id: nestweaver_daemon::lifecycle::instance_id_from_db_path(&db),
            pid: 91,
            ..Default::default()
        };

        let error = verify_requested_config_evidence(
            &db,
            &stale,
            &requested,
            binding(
                91,
                nestweaver_daemon::lifecycle::EffectiveConfigBindingSource::Configured {
                    path: requested_path.to_str().unwrap().to_string(),
                },
            ),
        )
        .expect_err("a stale-version incumbent must not verify as acceptable");

        let message = format!("{error:#}");
        assert!(message.contains("0.0.1-stale"), "{message}");
        assert!(message.contains(env!("CARGO_PKG_VERSION")), "{message}");
        assert!(
            message.contains("has NOT been applied"),
            "the message must say the upgrade did not take effect: {message}"
        );
        assert!(message.contains("restart --config"), "{message}");

        // Control: the SAME evidence with a current version verifies cleanly,
        // so the test cannot pass merely because the fixture is malformed.
        let current = nestweaver_proto::HealthCheckResponse {
            version: env!("CARGO_PKG_VERSION").to_string(),
            ..stale.clone()
        };
        verify_requested_config_evidence(
            &db,
            &current,
            &requested,
            binding(
                91,
                nestweaver_daemon::lifecycle::EffectiveConfigBindingSource::Configured {
                    path: requested_path.to_str().unwrap().to_string(),
                },
            ),
        )
        .expect("a current-version incumbent with a matching config must verify");
    }

    #[test]
    fn explicit_config_evidence_names_requested_and_effective_mismatch_states() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("brain.lbug");
        let requested_path = fs::canonicalize(valid_config(&dir, "requested.toml")).unwrap();
        let effective_path = fs::canonicalize(valid_config(&dir, "effective.toml")).unwrap();
        let requested = RestartConfig::Configured(requested_path.clone());
        let health = nestweaver_proto::HealthCheckResponse {
            // nw-201: a CURRENT version, so this test still exercises the
            // config-mismatch states it is named for. Without it the version
            // assertion fires first and this test would silently stop covering
            // config identity at all.
            version: env!("CARGO_PKG_VERSION").to_string(),
            instance_id: nestweaver_daemon::lifecycle::instance_id_from_db_path(&db),
            pid: 91,
            ..Default::default()
        };

        let different = verify_requested_config_evidence(
            &db,
            &health,
            &requested,
            binding(
                91,
                nestweaver_daemon::lifecycle::EffectiveConfigBindingSource::Configured {
                    path: effective_path.to_str().unwrap().to_string(),
                },
            ),
        )
        .unwrap_err();
        let message = format!("{different:#}");
        assert!(
            message.contains(requested_path.to_str().unwrap()),
            "{message}"
        );
        assert!(
            message.contains(effective_path.to_str().unwrap()),
            "{message}"
        );
        assert!(message.contains("daemon --db"), "{message}");
        assert!(message.contains("restart --config"), "{message}");

        // nw-303: the refusal must also name the thing that DOES work for a
        // single command. Backlog filed this `high` and the black-box evidence
        // graded it `low`, recommending documentation; the refusal itself is a
        // deliberate safety property (a `--config` also carries [authz], which
        // a running daemon built once at startup and cannot re-adopt per
        // request — half-applying it silently would be worse than refusing).
        // So the behaviour stays and the MESSAGE is the fix: a user who
        // arrives from the instance-id migration runbook was told only the
        // thing that cannot work.
        assert!(
            message.contains("--instance"),
            "the refusal must name the per-command identity override, which \
             unlike --config is carried on the RPC and reaches a running \
             daemon: {message}"
        );
        assert!(
            message.contains("LIFETIME"),
            "and must say WHY --config cannot be adopted per-request: {message}"
        );

        let defaults = verify_requested_config_evidence(
            &db,
            &health,
            &requested,
            binding(
                91,
                nestweaver_daemon::lifecycle::EffectiveConfigBindingSource::CompiledDefaults,
            ),
        )
        .unwrap_err();
        assert!(format!("{defaults:#}").contains("compiled defaults"));

        // Editing valid contents at the SAME canonical path does not change
        // identity; path equality remains sufficient.
        fs::write(
            &requested_path,
            fs::read_to_string(&requested_path)
                .unwrap()
                .replace("restart-test", "restart-test-edited"),
        )
        .unwrap();
        verify_requested_config_evidence(
            &db,
            &health,
            &requested,
            binding(
                91,
                nestweaver_daemon::lifecycle::EffectiveConfigBindingSource::Configured {
                    path: requested_path.to_str().unwrap().to_string(),
                },
            ),
        )
        .unwrap();
    }

    #[test]
    fn captured_restart_config_does_not_reread_binding_after_shutdown() {
        let dir = tempfile::tempdir().unwrap();
        let config = valid_config(&dir, "captured.toml");
        let canonical = fs::canonicalize(config).unwrap();
        let sidecar_marker = dir.path().join("effective-config.json");
        fs::write(&sidecar_marker, "present").unwrap();
        let selected = select_restart_config(None, || {
            assert!(sidecar_marker.exists());
            Ok(binding(
                9,
                nestweaver_daemon::lifecycle::EffectiveConfigBindingSource::Configured {
                    path: canonical.to_str().unwrap().to_string(),
                },
            ))
        })
        .unwrap();

        fs::remove_file(sidecar_marker).unwrap();
        assert_eq!(selected.as_path(), Some(canonical.as_path()));
    }

    #[test]
    fn every_untrusted_binding_error_refuses_with_manual_restart_remedy() {
        use nestweaver_daemon::lifecycle::EffectiveConfigBindingError as E;
        let path = PathBuf::from("/tmp/effective-config.json");
        let errors = vec![
            E::Absent { path: path.clone() },
            E::Read {
                path: path.clone(),
                source: std::io::Error::new(std::io::ErrorKind::PermissionDenied, "denied"),
            },
            E::Corrupt {
                path: path.clone(),
                source:
                    serde_json::from_str::<nestweaver_daemon::lifecycle::EffectiveConfigBinding>(
                        "{",
                    )
                    .unwrap_err(),
            },
            E::Unsafe {
                path: path.clone(),
                reason: "unsafe owner".to_string(),
            },
            E::TooLarge {
                path: path.clone(),
                size: 65_537,
                max: 65_536,
            },
            E::UnsupportedVersion {
                path: path.clone(),
                found: 99,
                supported: 1,
            },
            E::PidMismatch {
                path: path.clone(),
                expected: 8,
                found: 7,
            },
        ];

        for binding_error in errors {
            let prepare = select_restart_config(None, || Err(binding_error));
            let mut shutdown_calls = 0;
            let refused = restart_prepare_result(Path::new("/tmp/brain.lbug"), prepare)
                .map(|_| shutdown_calls += 1)
                .unwrap_err();
            let message = format!("{refused:#}");
            assert_eq!(shutdown_calls, 0, "PREPARE failure must precede shutdown");
            assert!(
                message.contains("daemon has not been shut down"),
                "{message}"
            );
            assert!(message.contains("--config <path>"), "{message}");
        }
    }

    #[test]
    fn unknown_binding_provenance_fails_closed() {
        let dir = tempfile::tempdir().unwrap();
        let error = select_restart_config(None, || {
            Ok(binding(
                3,
                nestweaver_daemon::lifecycle::EffectiveConfigBindingSource::Configured {
                    path: String::new(),
                },
            ))
        })
        .unwrap_err();
        assert!(format!("{error:#}").contains("empty config path"));

        let missing = dir.path().join("old-daemon-had-no-sidecar");
        let old_daemon = restart_prepare_result::<RestartConfig>(
            Path::new("/tmp/brain.lbug"),
            Err(
                nestweaver_daemon::lifecycle::EffectiveConfigBindingError::Absent { path: missing }
                    .into(),
            ),
        )
        .unwrap_err();
        assert!(
            format!("{old_daemon:#}").contains("Restart it through its supervisor"),
            "{old_daemon:#}"
        );
    }

    #[test]
    fn prepare_requires_held_same_inode_flock_and_matching_health_pid() {
        use std::io::{Seek, Write};

        let dir = tempfile::tempdir().unwrap();
        let pidfile = dir.path().join("daemon.pid");
        let mut owner = fs::OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(true)
            .open(&pidfile)
            .unwrap();
        write!(owner, "41").unwrap();

        let free = open_verified_live_pidfile_at(&pidfile, 41).unwrap_err();
        assert!(format!("{free:#}").contains("lock is not held"));

        assert_eq!(unsafe { libc::flock(owner.as_raw_fd(), libc::LOCK_EX) }, 0);
        open_verified_live_pidfile_at(&pidfile, 41)
            .expect("held same-inode flock plus matching PID is trusted");

        // Rewriting the path contents cannot redirect COMMIT to a foreign PID:
        // PREPARE reads the same locked inode it just checked.
        owner.set_len(0).unwrap();
        owner.seek(std::io::SeekFrom::Start(0)).unwrap();
        write!(owner, "42").unwrap();
        let mismatch = open_verified_live_pidfile_at(&pidfile, 41).unwrap_err();
        assert!(
            format!("{mismatch:#}").contains("does not match HealthCheck PID 41"),
            "unexpected error: {mismatch:#}"
        );
        unsafe {
            libc::flock(owner.as_raw_fd(), libc::LOCK_UN);
        }
    }

    #[test]
    fn prepare_rejects_zero_pid_and_wrong_instance_before_sidecar_read() {
        let dir = tempfile::tempdir().unwrap();
        let pidfile = dir.path().join("daemon.pid");
        fs::write(&pidfile, "1").unwrap();
        let zero = open_verified_live_pidfile_at(&pidfile, 0).unwrap_err();
        assert!(format!("{zero:#}").contains("PID 0"));

        let db = dir.path().join("brain.lbug");
        let health = nestweaver_proto::HealthCheckResponse {
            instance_id: "wrong-instance".to_string(),
            pid: 1,
            ..Default::default()
        };
        let wrong = prepare_restart(&db, &health, None).unwrap_err();
        assert!(format!("{wrong:#}").contains("does not match requested instance"));
    }

    #[tokio::test]
    async fn transaction_gate_never_shuts_down_on_prepare_error_or_spawns_on_shutdown_failure() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let shutdowns = Arc::new(AtomicUsize::new(0));
        let spawns = Arc::new(AtomicUsize::new(0));
        let shutdown_counter = Arc::clone(&shutdowns);
        let spawn_counter = Arc::clone(&spawns);
        let prepare_error = run_prepared_restart::<(), _, _, _, _>(
            Err(anyhow::anyhow!("prepare failed")),
            move || async move {
                shutdown_counter.fetch_add(1, Ordering::SeqCst);
                Ok(true)
            },
            move |_| async move {
                spawn_counter.fetch_add(1, Ordering::SeqCst);
                Ok(())
            },
        )
        .await
        .unwrap_err();
        assert!(format!("{prepare_error:#}").contains("prepare failed"));
        assert_eq!(shutdowns.load(Ordering::SeqCst), 0);
        assert_eq!(spawns.load(Ordering::SeqCst), 0);

        let file = tempfile::tempfile().unwrap();
        let prepared = PreparedRestart {
            config: RestartConfig::CompiledDefaults,
            daemon_pid: std::process::id(),
            db_path: PathBuf::from("/unused.lbug"),
            pidfile: file,
            owns_pidfile_lock: false,
        };
        let spawns = Arc::new(AtomicUsize::new(0));
        let spawn_counter = Arc::clone(&spawns);
        let shutdown_error = run_prepared_restart::<(), _, _, _, _>(
            Ok(prepared),
            || async { Ok(false) },
            move |_| async move {
                spawn_counter.fetch_add(1, Ordering::SeqCst);
                Ok(())
            },
        )
        .await
        .unwrap_err();
        assert!(format!("{shutdown_error:#}").contains("refusing to spawn"));
        assert_eq!(spawns.load(Ordering::SeqCst), 0);
    }

    const SECOND: std::time::Duration = std::time::Duration::from_secs(1);

    fn notice_for(db: &str) -> DrainedDaemonNotice {
        DrainedDaemonNotice::new(Path::new(db))
    }

    /// A long wait on a daemon whose socket was seen accepting and then
    /// stopped is explained once, without claiming the work is finished.
    #[test]
    fn drained_daemon_notice_is_printed_once_after_accepting_then_not() {
        let mut notice = notice_for("/data/graph.db");
        assert_eq!(notice.check(SECOND, || true), None);
        assert!(!notice.printed());
        let text = notice
            .check(DRAINED_DAEMON_NOTICE_AFTER, || false)
            .expect("accepting, then closed, after a long wait is explained");
        assert!(notice.printed());
        assert_eq!(
            text,
            format!(
                "The daemon has stopped accepting connections and has not exited. \
An editor or agent running `nestweaver mcp` is the usual cause: closing it ends the wait. \
Otherwise it may still be finishing work, and waiting is safe. \
As a last resort, `nestweaver daemon --db {} stop --force` ends it now, \
but forcing a daemon that is still writing can lose that write.",
                "/data/graph.db"
            )
        );
        assert!(!text.contains("finished its work"));
        assert_eq!(
            notice.check(DRAINED_DAEMON_NOTICE_AFTER + 5 * SECOND, || false),
            None,
            "the notice is printed once, not on every poll"
        );
    }

    /// A socket this wait never saw accepting (a daemon found through the
    /// database write lock, a swept socket) proves nothing about the drain.
    #[test]
    fn drained_daemon_notice_is_silent_when_the_socket_was_never_seen_accepting() {
        let mut notice = notice_for("/data/graph.db");
        for step in 0..60 {
            assert_eq!(
                notice.check(step * SECOND, || false),
                None,
                "poll {step}: never saw it accepting, so no notice"
            );
        }
    }

    /// A caller that observed the socket accepting itself can say so.
    #[test]
    fn drained_daemon_notice_honours_an_accepting_socket_the_caller_saw() {
        let mut notice = notice_for("/data/graph.db");
        notice.note_accepting();
        assert!(
            notice
                .check(DRAINED_DAEMON_NOTICE_AFTER, || false)
                .is_some()
        );
    }

    /// No notice while the wait is short, and none while the socket still
    /// accepts (the daemon is still draining work).
    #[test]
    fn drained_daemon_notice_is_silent_for_a_short_wait_or_an_accepting_socket() {
        let mut notice = notice_for("/data/graph.db");
        notice.note_accepting();
        assert_eq!(
            notice.check(DRAINED_DAEMON_NOTICE_AFTER - SECOND, || false),
            None
        );
        assert_eq!(
            notice.check(DRAINED_DAEMON_NOTICE_AFTER + SECOND, || true),
            None
        );
        // Silence while accepting does not use up the one notice.
        assert!(
            notice
                .check(DRAINED_DAEMON_NOTICE_AFTER + 2 * SECOND, || false)
                .is_some()
        );
    }

    /// The probe connects to the daemon, so it runs about once a second.
    #[test]
    fn drained_daemon_notice_probes_at_most_once_a_second() {
        let mut notice = notice_for("/data/graph.db");
        let mut probes = 0;
        for tick in 0..100u32 {
            let waited = std::time::Duration::from_millis(u64::from(tick) * 100);
            notice.check(waited, || {
                probes += 1;
                true
            });
        }
        assert_eq!(probes, 10, "ten seconds of 100 ms polls probe ten times");
    }

    #[tokio::test]
    async fn owner_release_timeout_never_signals_or_spawns() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let dir = tempfile::tempdir().unwrap();
        let pidfile = dir.path().join("daemon.pid");
        let owner = fs::OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(&pidfile)
            .unwrap();
        assert_eq!(unsafe { libc::flock(owner.as_raw_fd(), libc::LOCK_EX) }, 0);
        let observed = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&pidfile)
            .unwrap();
        let mut child = std::process::Command::new("sleep")
            .arg("10")
            .spawn()
            .unwrap();
        let prepared = PreparedRestart {
            config: RestartConfig::CompiledDefaults,
            daemon_pid: child.id(),
            db_path: dir.path().join("brain.lbug"),
            pidfile: observed,
            owns_pidfile_lock: false,
        };
        let spawns = Arc::new(AtomicUsize::new(0));
        let spawn_counter = Arc::clone(&spawns);
        let error = run_prepared_restart::<(), _, _, _, _>(
            Ok(prepared),
            || async { Ok(true) },
            move |mut prepared| async move {
                prepared
                    .wait_for_owner_release_for(std::time::Duration::from_millis(40))
                    .await?;
                spawn_counter.fetch_add(1, Ordering::SeqCst);
                Ok(())
            },
        )
        .await
        .unwrap_err();

        assert!(format!("{error:#}").contains("refusing to signal"));
        assert_eq!(spawns.load(Ordering::SeqCst), 0);
        assert!(
            child.try_wait().unwrap().is_none(),
            "timeout must not signal the uncertain captured numeric PID"
        );
        child.kill().unwrap();
        child.wait().unwrap();
        unsafe {
            libc::flock(owner.as_raw_fd(), libc::LOCK_UN);
        }
    }

    /// Fork a child that takes a POSIX write lock (`fcntl(F_SETLK, F_WRLCK)`)
    /// on `path` and holds it until killed. A *separate process* is required:
    /// POSIX record locks never conflict with the calling process, so an
    /// in-process lock would be invisible to `F_GETLK`. The child touches only
    /// async-signal-safe libc calls after `fork` (the path CString and the pipe
    /// are prepared beforehand), which is what makes this safe from a
    /// multi-threaded test harness.
    fn fork_db_write_lock_holder(path: &Path) -> i32 {
        use std::os::unix::ffi::OsStrExt;
        let c_path = std::ffi::CString::new(path.as_os_str().as_bytes()).unwrap();
        let mut fds = [0 as libc::c_int; 2];
        assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
        let pid = unsafe { libc::fork() };
        assert!(pid >= 0, "fork failed");
        if pid == 0 {
            unsafe {
                libc::close(fds[0]);
                let fd = libc::open(c_path.as_ptr(), libc::O_RDWR);
                if fd < 0 {
                    libc::_exit(11);
                }
                let mut lock: libc::flock = std::mem::zeroed();
                lock.l_type = libc::F_WRLCK as libc::c_short;
                lock.l_whence = libc::SEEK_SET as libc::c_short;
                if libc::fcntl(fd, libc::F_SETLK, &lock) != 0 {
                    libc::_exit(12);
                }
                let ready = [1u8];
                libc::write(fds[1], ready.as_ptr() as *const libc::c_void, 1);
                loop {
                    libc::pause();
                }
            }
        }
        unsafe { libc::close(fds[1]) };
        let mut ready = [0u8; 1];
        let read = unsafe { libc::read(fds[0], ready.as_mut_ptr() as *mut libc::c_void, 1) };
        unsafe { libc::close(fds[0]) };
        assert_eq!(read, 1, "lock-holding child never signalled readiness");
        pid
    }

    fn reap(pid: i32) {
        unsafe {
            libc::kill(pid, libc::SIGKILL);
            let mut status = 0;
            libc::waitpid(pid, &mut status, 0);
        }
    }

    /// SIGKILL + reap the forked lock holder even when the test fails before
    /// its explicit reap, so a failure mode never orphans a paused child
    /// holding a POSIX lock.
    struct ChildGuard(i32);

    impl ChildGuard {
        fn reap_now(mut self) {
            reap(self.0);
            self.0 = -1;
        }
    }

    impl Drop for ChildGuard {
        fn drop(&mut self) {
            if self.0 > 0 {
                reap(self.0);
            }
        }
    }

    /// The defect behind the daemonless restart: the incumbent's pidfile guard
    /// drops at the end of `serve()` while the database write lock — held by
    /// `Arc<GraphStore>` clones — is released later and nondeterministically.
    /// Owner-release evidence must therefore cover BOTH locks: the pidfile
    /// flock being free says nothing about the write lock daemon startup
    /// actually requires.
    #[tokio::test]
    async fn owner_release_with_free_pidfile_but_held_write_lock_is_not_release() {
        let dir = tempfile::tempdir().unwrap();
        let pidfile = dir.path().join("daemon.pid");
        fs::write(&pidfile, "1").unwrap();
        let observed = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&pidfile)
            .unwrap();

        let db = dir.path().join("brain.lbug");
        fs::write(&db, b"placeholder").unwrap();
        let holder = ChildGuard(fork_db_write_lock_holder(&db));

        let mut prepared = PreparedRestart {
            config: RestartConfig::CompiledDefaults,
            daemon_pid: holder.0 as u32,
            db_path: db.clone(),
            pidfile: observed,
            owns_pidfile_lock: false,
        };

        let released = prepared
            .wait_for_owner_release_for(std::time::Duration::from_millis(300))
            .await;
        let error = released.expect_err(
            "pidfile lock free but database write lock still held — treating this as \
             owner release spawns a replacement that cannot open the database and \
             leaves it with no daemon",
        );
        assert!(
            format!("{error:#}").contains("write lock"),
            "unexpected error: {error:#}"
        );

        // Once the holder exits, the same wait must succeed promptly.
        holder.reap_now();
        prepared
            .wait_for_owner_release_for(std::time::Duration::from_secs(5))
            .await
            .expect("write lock released — owner release is now provable");
    }

    /// The gate mirrors daemon startup's one deliberate exception to "treat
    /// `Unknown` as possibly-owned": a lock state the probe cannot read is not
    /// evidence of a holder, so the wait proceeds immediately rather than
    /// burning its whole budget (the replacement's own DB open is the
    /// backstop, exactly as it is for the start guard).
    #[tokio::test]
    async fn owner_release_proceeds_when_write_lock_state_is_unknown() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let pidfile = dir.path().join("daemon.pid");
        fs::write(&pidfile, "1").unwrap();
        let observed = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&pidfile)
            .unwrap();

        let db = dir.path().join("brain.lbug");
        fs::write(&db, b"placeholder").unwrap();
        // Unreadable database file: the probe's File::open fails, which is
        // DbWriteLock::Unknown (as root the open succeeds instead and the
        // probe reports Free — the wait proceeds promptly on either).
        fs::set_permissions(&db, fs::Permissions::from_mode(0o000)).unwrap();

        let mut prepared = PreparedRestart {
            config: RestartConfig::CompiledDefaults,
            daemon_pid: std::process::id(),
            db_path: db,
            pidfile: observed,
            owns_pidfile_lock: false,
        };

        let started = std::time::Instant::now();
        prepared
            .wait_for_owner_release_for(std::time::Duration::from_secs(5))
            .await
            .expect("Unknown is not evidence of a holder — the gate must proceed");
        assert!(
            started.elapsed() < std::time::Duration::from_secs(5),
            "the gate must proceed immediately on Unknown, not wait out its budget"
        );
    }

    #[test]
    fn replacement_evidence_accepts_configured_and_compiled_defaults() {
        let dir = tempfile::tempdir().unwrap();
        let config = fs::canonicalize(valid_config(&dir, "replacement.toml")).unwrap();
        let configured = RestartConfig::Configured(config.clone());
        let health = nestweaver_proto::HealthCheckResponse {
            version: env!("CARGO_PKG_VERSION").to_string(),
            instance_id: "expected".to_string(),
            pid: 71,
            ..Default::default()
        };
        verify_replacement_evidence(
            "expected",
            &health,
            &configured,
            binding(
                71,
                nestweaver_daemon::lifecycle::EffectiveConfigBindingSource::Configured {
                    path: config.to_str().unwrap().to_string(),
                },
            ),
        )
        .unwrap();
        verify_replacement_evidence(
            "expected",
            &health,
            &RestartConfig::CompiledDefaults,
            binding(
                71,
                nestweaver_daemon::lifecycle::EffectiveConfigBindingSource::CompiledDefaults,
            ),
        )
        .unwrap();
    }

    #[test]
    fn same_precedence_winner_still_requires_original_config_and_identity() {
        let health = nestweaver_proto::HealthCheckResponse {
            version: format!(
                "{}+winner",
                env!("CARGO_PKG_VERSION").split('+').next().unwrap()
            ),
            instance_id: "expected".into(),
            pid: 81,
            ..Default::default()
        };
        let defaults = || {
            binding(
                81,
                nestweaver_daemon::lifecycle::EffectiveConfigBindingSource::CompiledDefaults,
            )
        };
        verify_replacement_evidence(
            "expected",
            &health,
            &RestartConfig::CompiledDefaults,
            defaults(),
        )
        .unwrap();
        assert!(
            verify_replacement_evidence(
                "expected",
                &health,
                &RestartConfig::Configured(PathBuf::from("/expected/config.toml")),
                defaults(),
            )
            .is_err()
        );
        assert!(
            verify_replacement_evidence(
                "other",
                &health,
                &RestartConfig::CompiledDefaults,
                defaults(),
            )
            .is_err()
        );
    }

    #[test]
    fn replacement_evidence_rejects_config_version_instance_and_pid_mismatches() {
        let valid_health = nestweaver_proto::HealthCheckResponse {
            version: env!("CARGO_PKG_VERSION").to_string(),
            instance_id: "expected".to_string(),
            pid: 81,
            ..Default::default()
        };
        let actual_defaults = || {
            binding(
                81,
                nestweaver_daemon::lifecycle::EffectiveConfigBindingSource::CompiledDefaults,
            )
        };

        let config_mismatch = verify_replacement_evidence(
            "expected",
            &valid_health,
            &RestartConfig::Configured(PathBuf::from("/expected/config.toml")),
            actual_defaults(),
        )
        .unwrap_err();
        assert!(format!("{config_mismatch:#}").contains("does not match captured"));

        let wrong_version = nestweaver_proto::HealthCheckResponse {
            version: "0.0.0-old".to_string(),
            ..valid_health.clone()
        };
        assert!(
            format!(
                "{:#}",
                verify_replacement_evidence(
                    "expected",
                    &wrong_version,
                    &RestartConfig::CompiledDefaults,
                    actual_defaults(),
                )
                .unwrap_err()
            )
            .contains("does not match client version")
        );

        let wrong_instance = nestweaver_proto::HealthCheckResponse {
            instance_id: "unexpected".to_string(),
            ..valid_health.clone()
        };
        assert!(
            format!(
                "{:#}",
                verify_replacement_evidence(
                    "expected",
                    &wrong_instance,
                    &RestartConfig::CompiledDefaults,
                    actual_defaults(),
                )
                .unwrap_err()
            )
            .contains("does not match expected instance")
        );

        let wrong_pid = binding(
            82,
            nestweaver_daemon::lifecycle::EffectiveConfigBindingSource::CompiledDefaults,
        );
        assert!(
            format!(
                "{:#}",
                verify_replacement_evidence(
                    "expected",
                    &valid_health,
                    &RestartConfig::CompiledDefaults,
                    wrong_pid,
                )
                .unwrap_err()
            )
            .contains("does not match HealthCheck PID")
        );
    }

    /// `wait_healthy` must keep polling until the timeout and then
    /// report not-healthy (rather than declaring failure after a short fixed
    /// wait while the daemon is still booting, e.g. under launchd).
    #[tokio::test]
    async fn wait_healthy_times_out_when_no_daemon() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("no-such-daemon.lbug");
        let start = std::time::Instant::now();
        let err = DaemonClient::wait_healthy(&db_path, std::time::Duration::from_millis(400))
            .await
            .expect_err("no daemon running — must time out");
        assert!(
            err.to_string().contains("did not become healthy"),
            "unexpected error: {err:#}"
        );
        assert!(
            start.elapsed() >= std::time::Duration::from_millis(400),
            "must poll for the full timeout, not fail on the first attempt"
        );
    }

    // ── pidfile-less daemon adoption (verified_incumbent_identity) ────────

    fn health_for(pid: u32, instance_id: &str) -> nestweaver_proto::HealthCheckResponse {
        nestweaver_proto::HealthCheckResponse {
            version: env!("CARGO_PKG_VERSION").to_string(),
            instance_id: instance_id.to_string(),
            pid,
            ..Default::default()
        }
    }

    /// A temp database with its REAL per-instance runtime dir created, so
    /// tests can bind listeners and forge pidfiles at the paths the client
    /// actually probes. Cleans up the global runtime artifacts even on panic.
    struct RuntimeDirFixture {
        instance_id: String,
        db: PathBuf,
        socket: PathBuf,
        pidfile: PathBuf,
    }

    impl RuntimeDirFixture {
        fn new(dir: &tempfile::TempDir) -> Self {
            let db = dir.path().join("brain.lbug");
            fs::write(&db, b"placeholder").unwrap();
            let instance_id = nestweaver_daemon::lifecycle::instance_id_from_db_path(&db);
            fs::create_dir_all(nestweaver_daemon::lifecycle::runtime_dir(&instance_id)).unwrap();
            Self {
                socket: nestweaver_daemon::lifecycle::socket_path(&instance_id),
                pidfile: nestweaver_daemon::lifecycle::pidfile_path(&instance_id),
                instance_id,
                db,
            }
        }
    }

    impl Drop for RuntimeDirFixture {
        fn drop(&mut self) {
            let _ = fs::remove_file(&self.socket);
            let _ = fs::remove_file(&self.pidfile);
            let _ =
                fs::remove_dir_all(nestweaver_daemon::lifecycle::runtime_dir(&self.instance_id));
        }
    }

    #[test]
    fn version_replacement_requires_verified_nestweaver_ownership() {
        use std::os::fd::AsRawFd;

        let dir = tempfile::tempdir().unwrap();
        let fixture = RuntimeDirFixture::new(&dir);
        let pid = std::process::id();
        fs::write(&fixture.pidfile, format!("{pid}\n")).unwrap();
        let owner = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&fixture.pidfile)
            .unwrap();
        assert_eq!(unsafe { libc::flock(owner.as_raw_fd(), libc::LOCK_EX) }, 0);
        let health = health_for(pid, &fixture.instance_id);

        let external = nestweaver_daemon::lifecycle::EffectiveConfigBinding::new(
            pid,
            nestweaver_daemon::lifecycle::EffectiveConfigBindingSource::CompiledDefaults,
        );
        nestweaver_daemon::lifecycle::write_effective_config_binding(
            &fixture.instance_id,
            &external,
        )
        .unwrap();
        let refusal = prepare_restart(&fixture.db, &health, None).unwrap_err();
        assert!(
            format!("{refusal:#}").contains("refusing to shut it down"),
            "{refusal:#}"
        );

        let autostart =
            nestweaver_daemon::lifecycle::EffectiveConfigBinding::new_with_lifecycle_owner(
                pid,
                nestweaver_daemon::lifecycle::EffectiveConfigBindingSource::CompiledDefaults,
                nestweaver_daemon::lifecycle::DaemonLifecycleOwner::NestweaverManaged,
            );
        nestweaver_daemon::lifecycle::write_effective_config_binding(
            &fixture.instance_id,
            &autostart,
        )
        .unwrap();
        let prepared = prepare_restart(&fixture.db, &health, None)
            .expect("a live, attested NestWeaver-managed owner may be replaced");
        assert_eq!(prepared.daemon_pid, pid);
    }

    #[test]
    fn only_an_explicit_command_may_use_verified_platform_supervisor_ownership() {
        use nestweaver_daemon::lifecycle::DaemonLifecycleOwner;

        assert!(restart_ownership_allowed(
            DaemonLifecycleOwner::NestweaverManaged,
            RestartRequest::AutomaticReplacement,
            false,
        ));
        assert!(!restart_ownership_allowed(
            DaemonLifecycleOwner::ExternalOrUnknown,
            RestartRequest::AutomaticReplacement,
            true,
        ));
        assert!(restart_ownership_allowed(
            DaemonLifecycleOwner::ExternalOrUnknown,
            RestartRequest::ExplicitCommand,
            true,
        ));
        assert!(!restart_ownership_allowed(
            DaemonLifecycleOwner::ExternalOrUnknown,
            RestartRequest::ExplicitCommand,
            false,
        ));
    }

    #[test]
    fn adoption_lock_verdict_refuses_contradicting_unknown_and_anonymous_locks() {
        use nestweaver_daemon::lifecycle::DbWriteLock;

        // Held by the HealthCheck PID itself: the strongest case.
        assert!(adoption_lock_verdict(DbWriteLock::Held { pid: Some(71) }, 71).is_ok());
        // Free: the read-only snapshot-replica precedent.
        assert!(adoption_lock_verdict(DbWriteLock::Free, 71).is_ok());

        let held_elsewhere =
            adoption_lock_verdict(DbWriteLock::Held { pid: Some(999) }, 71).unwrap_err();
        assert!(
            held_elsewhere.contains("held by PID 999"),
            "{held_elsewhere}"
        );
        let anonymous = adoption_lock_verdict(DbWriteLock::Held { pid: None }, 71).unwrap_err();
        assert!(anonymous.contains("does not name"), "{anonymous}");
        // Unlike daemon startup's proceed-on-Unknown exception, adoption has
        // no subsequent action that fails safely — Unknown refuses.
        let unknown = adoption_lock_verdict(DbWriteLock::Unknown, 71).unwrap_err();
        assert!(unknown.contains("unreadable"), "{unknown}");
    }

    /// A rogue listener squatting on the instance socket whose HealthCheck
    /// claims a PID the kernel does not corroborate is REFUSED — the
    /// anti-impersonation property the pidfile flock used to provide.
    #[test]
    fn adoption_refuses_a_rogue_listener_with_a_foreign_health_pid() {
        let dir = tempfile::tempdir().unwrap();
        let fixture = RuntimeDirFixture::new(&dir);
        let _rogue = std::os::unix::net::UnixListener::bind(&fixture.socket).unwrap();

        // The socket peer is THIS process; the HealthCheck claims another PID.
        let health = health_for(std::process::id() + 1000, &fixture.instance_id);
        let refusal = adopt_pidfileless_incumbent(&fixture.db, &fixture.instance_id, &health)
            .expect_err("a peer-PID mismatch must refuse adoption");
        assert!(
            refusal.contains("does not match HealthCheck PID"),
            "{refusal}"
        );
    }

    /// An honest HealthCheck (the peer IS the claimed PID, same uid) is still
    /// refused when the database write lock names a different owner.
    #[test]
    fn adoption_refuses_when_the_write_lock_is_held_by_another_process() {
        let dir = tempfile::tempdir().unwrap();
        let fixture = RuntimeDirFixture::new(&dir);
        let _listener = std::os::unix::net::UnixListener::bind(&fixture.socket).unwrap();
        let _holder = ChildGuard(fork_db_write_lock_holder(&fixture.db));

        let health = health_for(std::process::id(), &fixture.instance_id);
        let refusal = adopt_pidfileless_incumbent(&fixture.db, &fixture.instance_id, &health)
            .expect_err("a write lock held by another process must refuse adoption");
        assert!(
            refusal.contains("database write lock is held by PID"),
            "{refusal}"
        );
    }

    /// The accept case: peer PID and uid match the HealthCheck identity and
    /// the write lock does not contradict it (`Free` — the read-only replica
    /// precedent).
    #[test]
    fn adoption_accepts_the_honest_incumbent_on_peer_credentials() {
        let dir = tempfile::tempdir().unwrap();
        let fixture = RuntimeDirFixture::new(&dir);
        let _listener = std::os::unix::net::UnixListener::bind(&fixture.socket).unwrap();

        let health = health_for(std::process::id(), &fixture.instance_id);
        adopt_pidfileless_incumbent(&fixture.db, &fixture.instance_id, &health)
            .expect("kernel-corroborated identity with a free write lock must adopt");
    }

    /// A forged pidfile whose flock is trivially free, with nothing serving
    /// the socket, is refused — and the refusal keeps today's pidfile
    /// diagnostic string with the peer-credential detail appended.
    #[test]
    fn forged_pidfile_without_a_served_socket_is_refused_with_the_pidfile_diagnostic() {
        let dir = tempfile::tempdir().unwrap();
        let fixture = RuntimeDirFixture::new(&dir);
        // Forge: our own PID in the pidfile, no flock held, no socket peer.
        fs::write(&fixture.pidfile, format!("{}\n", std::process::id())).unwrap();

        let health = health_for(std::process::id(), &fixture.instance_id);
        let error = verified_incumbent_identity(&fixture.db, &fixture.instance_id, &health)
            .expect_err("a forged pidfile without a served socket must be refused");
        let message = format!("{error:#}");
        assert!(
            message.contains("daemon pidfile lock is not held"),
            "the original pidfile diagnostic must survive: {message}"
        );
        assert!(
            message.contains("socket peer-credential corroboration also failed"),
            "the peer-credential detail must be appended: {message}"
        );
    }
}

#[cfg(test)]
mod bounded_existing_connection_tests {
    use super::*;
    #[cfg(target_os = "linux")]
    use std::os::fd::AsRawFd;

    #[derive(Clone)]
    struct Endpoint;
    impl tonic::server::NamedService for Endpoint {
        const NAME: &'static str = "fixture.endpoint";
    }
    impl tonic::codegen::Service<tonic::codegen::http::Request<tonic::body::Body>> for Endpoint {
        type Response = tonic::codegen::http::Response<tonic::body::Body>;
        type Error = std::convert::Infallible;
        type Future = std::future::Ready<Result<Self::Response, Self::Error>>;
        fn poll_ready(
            &mut self,
            _: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Result<(), Self::Error>> {
            std::task::Poll::Ready(Ok(()))
        }
        fn call(&mut self, _: tonic::codegen::http::Request<tonic::body::Body>) -> Self::Future {
            std::future::ready(Ok(tonic::Status::unimplemented("fixture").into_http()))
        }
    }

    #[test]
    fn existing_connection_does_not_consume_a_throwaway_peer_connection() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("one-accept.lbug");
        fs::write(&db, "fixture").unwrap();
        let instance = nestweaver_daemon::instance_id_from_db_path(&db);
        let socket = nestweaver_daemon::socket_path(&instance);
        fs::create_dir_all(socket.parent().unwrap()).unwrap();
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let listener = {
            let _entered = rt.enter();
            tokio::net::UnixListener::bind(&socket).unwrap()
        };
        let server = rt.spawn(async move {
            // A single real HTTP/2 connection. An unnecessary synchronous
            // preflight consumes it, leaving the actual RPC without a peer.
            let (stream, _) = listener.accept().await.unwrap();
            tonic::transport::Server::builder()
                .add_service(Endpoint)
                .serve_with_incoming(tokio_stream::once(Ok::<_, std::io::Error>(stream)))
                .await
                .unwrap();
        });
        let result = rt.block_on(async {
            tokio::time::timeout(std::time::Duration::from_secs(5), async {
                let mut client = DaemonClient::connect_existing(&db).await?;
                client.health_check().await
            })
            .await
        });
        server.abort();
        let _ = fs::remove_file(&socket);
        let _ = fs::remove_dir(socket.parent().unwrap());
        match result {
            Ok(Err(error)) => assert!(
                error.chain().any(|cause| cause
                    .downcast_ref::<tonic::Status>()
                    .is_some_and(|status| status.code() == tonic::Code::Unimplemented)),
                "real peer response required: {error:#}"
            ),
            Err(error) => panic!("single-peer attach timed out after five seconds: {error}"),
            Ok(Ok(response)) => {
                panic!("single-peer fixture unexpectedly returned health success: {response:?}")
            }
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn existing_connection_timeout_survives_a_saturated_unix_backlog() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("fixture.lbug");
        fs::write(&db, "fixture identity only").unwrap();
        let instance = nestweaver_daemon::instance_id_from_db_path(&db);
        let socket = nestweaver_daemon::socket_path(&instance);
        fs::create_dir_all(socket.parent().unwrap()).unwrap();
        let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        assert_eq!(unsafe { libc::listen(listener.as_raw_fd(), 1) }, 0);
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let mut connections = Vec::new();
        let mut saturated = false;
        for _ in 0..32 {
            match rt.block_on(async {
                tokio::time::timeout(std::time::Duration::from_millis(20), async {
                    tokio::net::UnixStream::connect(&socket).await
                })
                .await
            }) {
                Ok(Ok(connection)) => connections.push(connection),
                Err(_) => {
                    saturated = true;
                    break;
                }
                Ok(Err(error)) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    // Linux nonblocking Unix connect reports a full backlog
                    // as EAGAIN instead of awaiting readiness.
                    saturated = true;
                    break;
                }
                Ok(Err(error)) => panic!("unexpected backlog connect: {error}"),
            }
        }
        assert!(
            saturated,
            "fixture must actually saturate the kernel backlog"
        );
        // A watchdog releases the listener even if the old synchronous select
        // blocks the only executor; elapsed time exposes that hidden stall.
        let release = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(600));
            drop(listener);
        });
        let began = std::time::Instant::now();
        let result = rt.block_on(async {
            tokio::time::timeout(
                std::time::Duration::from_millis(50),
                DaemonClient::connect_existing(&db),
            )
            .await
        });
        let elapsed = began.elapsed();
        release.join().unwrap();
        let _ = fs::remove_file(&socket);
        let _ = fs::remove_dir(socket.parent().unwrap());
        assert!(
            matches!(result, Err(_) | Ok(Err(_))),
            "a full backlog must fail or remain cancellable by the caller deadline"
        );
        assert!(
            elapsed < std::time::Duration::from_millis(300),
            "async connection blocked its caller for {elapsed:?}"
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn existing_connection_falls_back_from_stale_caller_socket_to_launchd() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("fallback.lbug");
        fs::write(&db, "fixture").unwrap();
        let instance = nestweaver_daemon::instance_id_from_db_path(&db);
        let candidates = nestweaver_daemon::lifecycle::daemon_socket_candidates(&instance);
        for socket in &candidates {
            fs::create_dir_all(socket.parent().unwrap()).unwrap();
        }
        // A leftover first socket refuses; the second endpoint really accepts HTTP/2.
        if candidates.len() > 1 {
            let stale = std::os::unix::net::UnixListener::bind(&candidates[0]).unwrap();
            drop(stale);
        }
        let rt = tokio::runtime::Runtime::new().unwrap();
        let listener = {
            let _entered = rt.enter();
            tokio::net::UnixListener::bind(candidates.last().unwrap()).unwrap()
        };
        let server = rt.spawn(async move {
            tonic::transport::Server::builder()
                .add_service(Endpoint)
                .serve_with_incoming(tokio_stream::wrappers::UnixListenerStream::new(listener))
                .await
                .unwrap();
        });
        let result = rt.block_on(async {
            tokio::time::timeout(
                std::time::Duration::from_secs(2),
                DaemonClient::connect_existing(&db),
            )
            .await
        });
        server.abort();
        for socket in &candidates {
            let _ = fs::remove_file(socket);
            let _ = fs::remove_dir(socket.parent().unwrap());
        }
        assert!(
            matches!(result, Ok(Ok(_))),
            "the launchd candidate must remain attachable when caller socket refuses"
        );
    }

    #[test]
    fn existing_connection_absence_preserves_the_missing_socket_diagnostic() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("absent.lbug");
        fs::write(&db, "fixture").unwrap();
        let rt = tokio::runtime::Runtime::new().unwrap();
        let message = match rt.block_on(DaemonClient::connect_existing(&db)) {
            Err(error) => format!("{error:#}"),
            Ok(_) => panic!("must not autostart a missing daemon"),
        };
        assert!(message.contains("daemon socket not found"), "{message}");
    }
}

#[cfg(test)]
mod agent_binary_tests {
    use super::*;

    /// nw-729: a version-mismatch restart may proceed only when relaunching the
    /// agent would run THIS binary — the in-place upgrade every install does.
    #[cfg(unix)]
    #[test]
    fn a_restart_is_refused_only_when_it_cannot_reach_this_version() {
        let dir = tempfile::tempdir().unwrap();
        let exe = dir.path().join("nestweaver");
        std::fs::write(&exe, b"").unwrap();
        let other = dir.path().join("app-nestweaver-cli");
        std::fs::write(&other, b"").unwrap();
        let alias = dir.path().join("alias");
        std::os::unix::fs::symlink(&exe, &alias).unwrap();
        let gone = dir.path().join("deleted/nestweaver-cli");
        let never = |_: &Path| -> Option<String> { panic!("must not probe") };

        assert_eq!(
            check_agent_restart(None, false, &exe, "12.0.4", never),
            AgentRestartCheck::Proceed
        );
        assert_eq!(
            check_agent_restart(Some(&exe), false, &exe, "12.0.4", never),
            AgentRestartCheck::Proceed,
            "the in-place upgrade: relaunching the agent runs this binary"
        );
        assert_eq!(
            check_agent_restart(Some(&alias), false, &exe, "12.0.4", never),
            AgentRestartCheck::Proceed,
            "a symlink to this binary is this binary"
        );
        assert_eq!(
            check_agent_restart(Some(&other), false, &exe, "12.0.4", |_| Some(
                "12.0.4".into()
            )),
            AgentRestartCheck::Proceed,
            "another path already at this version reaches it"
        );
        assert_eq!(
            check_agent_restart(Some(&other), false, &exe, "12.0.4", |_| None),
            AgentRestartCheck::Proceed,
            "an unprobeable program falls back to the verified restart"
        );
        assert_eq!(
            check_agent_restart(Some(&other), false, &exe, "12.0.4", |_| Some(
                "12.0.3".into()
            )),
            AgentRestartCheck::WouldRestoreVersion {
                program: other.clone(),
                version: "12.0.3".into()
            }
        );
        assert_eq!(
            check_agent_restart(Some(&gone), false, &exe, "12.0.4", never),
            AgentRestartCheck::ProgramMissing(gone.clone())
        );
        assert_eq!(
            check_agent_restart(None, true, &exe, "12.0.4", never),
            AgentRestartCheck::AgentUnreadable,
            "an agent nobody can read would refuse the relaunch after shutdown"
        );
        assert_eq!(
            check_agent_restart(Some(&other), false, &exe, "12.0.4", |_| {
                Some("12.0.4+release-fixture-hooks".into())
            }),
            AgentRestartCheck::Proceed,
            "a build suffix is not a different release"
        );
        assert_eq!(release_is_newer("12.0.4", "12.0.3"), Some(true));
        assert_eq!(release_is_newer("12.0.3", "12.0.10"), Some(false));
        assert_eq!(release_is_newer("12.0.4+x", "12.0.4"), Some(false));
        assert_eq!(release_is_newer("dev", "12.0.4"), None);
        assert!(agent_runs_another_binary(Some(&other), &exe));
        assert!(!agent_runs_another_binary(None, &exe));
    }
}

#[cfg(test)]
mod daemon_startup_error_tests {
    use super::daemon_startup_error;

    /// QA: a daemon that could not start (truncated database, lease held,
    /// a directory at the socket path) surfaced only "exited before becoming
    /// healthy … check logs". Its own error line is what the client reports.
    #[test]
    fn the_last_attempts_error_is_read_from_the_log() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("daemon.log");
        std::fs::write(
            &log,
            "[daemon] starting for /old.lbug (instance a)\nDaemon error: old failure\n\
             [daemon] starting for /db.lbug (instance a)\nsome progress\n\
             Daemon error: failed to open database: database corruption (truncated database \
             file): catalog page range outside the file. The database may be checkpointing; \
             please retry later.\n",
        )
        .unwrap();
        let since = std::time::SystemTime::now();
        let error = daemon_startup_error(&log, since).expect("the error line");
        assert!(
            error.starts_with("Daemon error: failed to open database"),
            "{error}"
        );
        assert!(!error.contains("checkpointing"), "{error}");
        assert!(!error.contains("old failure"), "{error}");

        // A log older than this attempt describes another one.
        let later = since + std::time::Duration::from_secs(120);
        assert!(daemon_startup_error(&log, later).is_none());
        // No error line, no claim.
        std::fs::write(&log, "[daemon] starting for /db.lbug (instance a)\nok\n").unwrap();
        assert!(daemon_startup_error(&log, since).is_none());
        assert!(daemon_startup_error(&dir.path().join("missing.log"), since).is_none());
    }
}

#[cfg(test)]
mod transient_connection_tests {
    use super::is_transient_connection_failure;

    /// QA: clients hitting a daemon that was still tearing down failed
    /// instead of retrying. Reset/refused is retried; an answer is not.
    #[test]
    fn reset_and_refused_are_transient_and_answers_are_not() {
        let reset = anyhow::Error::from(std::io::Error::from(std::io::ErrorKind::ConnectionReset))
            .context("health check failed");
        assert!(is_transient_connection_failure(&reset));
        let refused = anyhow::anyhow!("transport error: Connection refused (os error 111)");
        assert!(is_transient_connection_failure(&refused));
        let answer = anyhow::anyhow!("daemon process 42 exited before becoming healthy");
        assert!(!is_transient_connection_failure(&answer));
        let mismatch = anyhow::anyhow!("explicit --config x does not match");
        assert!(!is_transient_connection_failure(&mismatch));
    }
}

#[cfg(test)]
mod endpoint_binding_tests {
    use super::*;

    #[test]
    fn binding_requires_identity_but_preserves_status_diagnostics() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("replica-anchor.lbug");
        let valid = nestweaver_proto::HealthCheckResponse {
            pid: std::process::id(),
            instance_id: nestweaver_daemon::lifecycle::instance_id_from_db_path(&db),
            db_path: db.display().to_string(),
            // Status must still identify a version-skewed unhealthy daemon.
            version: "0.0.1".to_string(),
            backing_file_valid: Some(false),
            ..Default::default()
        };
        verify_endpoint_binding(&db, &valid).unwrap();
        assert!(verify_existing_read_health(&db, &valid).is_err());
        for property in ["pid", "instance", "path"] {
            let mut bad = valid.clone();
            match property {
                "pid" => bad.pid = 0,
                "instance" => bad.instance_id = "other".to_string(),
                "path" => bad.db_path = dir.path().join("other.lbug").display().to_string(),
                _ => unreachable!(),
            }
            assert!(
                verify_endpoint_binding(&db, &bad).is_err(),
                "must refuse {property}"
            );
        }
        assert!(!db.exists());
    }

    /// nw-1098: a restricted caller receives no path, only the fingerprint.
    #[test]
    fn binding_accepts_a_fingerprint_without_a_path_and_refuses_ambiguity() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("brain.lbug");
        let other = dir.path().join("other.lbug");
        let base = nestweaver_proto::HealthCheckResponse {
            pid: std::process::id(),
            instance_id: nestweaver_daemon::lifecycle::instance_id_from_db_path(&db),
            ..Default::default()
        };
        let fingerprint =
            |path: &Path| nestweaver_daemon::lifecycle::database_path_fingerprint(path);

        let fingerprint_only = nestweaver_proto::HealthCheckResponse {
            db_path_fingerprint: fingerprint(&db),
            ..base.clone()
        };
        verify_endpoint_binding(&db, &fingerprint_only)
            .expect("a matching fingerprint with an empty path is accepted");

        let mismatched = nestweaver_proto::HealthCheckResponse {
            db_path_fingerprint: fingerprint(&other),
            ..base.clone()
        };
        assert!(verify_endpoint_binding(&db, &mismatched).is_err());

        // The fingerprint wins when present: a matching path cannot rescue it.
        let contradictory = nestweaver_proto::HealthCheckResponse {
            db_path: db.display().to_string(),
            db_path_fingerprint: fingerprint(&other),
            ..base.clone()
        };
        assert!(verify_endpoint_binding(&db, &contradictory).is_err());

        // An older daemon sends the path and no fingerprint.
        let old_daemon = nestweaver_proto::HealthCheckResponse {
            db_path: db.display().to_string(),
            ..base.clone()
        };
        verify_endpoint_binding(&db, &old_daemon).expect("an old-daemon response still passes");

        // Neither field: nothing proves which database this is.
        assert!(verify_endpoint_binding(&db, &base).is_err());

        // nw-h6k5: what a restricted caller now receives, with the path,
        // fingerprint and instance id all empty, is refused.
        let restricted = nestweaver_proto::HealthCheckResponse {
            pid: std::process::id(),
            ..Default::default()
        };
        assert!(verify_endpoint_binding(&db, &restricted).is_err());
    }
}
