//! Utility functions for daemon runtime paths (socket, pidfile, logs).

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// Name launchd's ambiguous errno without claiming it proves an already-loaded agent.
/// Kept platform independent so the classifier is covered by ordinary Linux tests.
pub fn launchd_bootstrap_failure(stderr: &str, service: &str) -> String {
    let errno_five = stderr.lines().any(|line| {
        let line = line.trim().to_ascii_lowercase();
        line.starts_with("5:") || line.starts_with("bootstrap failed: 5:")
    });
    if errno_five {
        format!(
            "launchctl bootstrap/load failed (errno 5): {stderr}. Inspect `launchctl print {service}`. \
                 An already-loaded or releasing label is one possible cause; check its state before stopping this instance and retrying."
        )
    } else {
        format!("launchctl bootstrap failed: {stderr}")
    }
}

#[cfg(test)]
mod bootstrap_diagnostic_tests {
    use super::launchd_bootstrap_failure;

    #[test]
    fn errno_five_is_named_without_claiming_one_cause() {
        for stderr in [
            "Bootstrap failed: 5: Input/output error",
            "5: localized diagnostic",
        ] {
            let message = launchd_bootstrap_failure(stderr, "gui/501/io.kehl.fixture");
            assert!(message.contains("bootstrap/load failed (errno 5)"));
            assert!(message.contains("one possible cause"));
            assert!(message.contains("launchctl print gui/501/io.kehl.fixture"));
            assert!(message.contains(stderr));
        }
    }

    #[test]
    fn unrelated_errors_are_preserved() {
        for stderr in [
            "Bootstrap failed: 15: other error",
            "permission denied",
            "unknown localized failure",
        ] {
            assert_eq!(
                launchd_bootstrap_failure(stderr, "fixture"),
                format!("launchctl bootstrap failed: {stderr}")
            );
        }
    }
}

pub const EFFECTIVE_CONFIG_BINDING_VERSION: u32 = 1;
const EFFECTIVE_CONFIG_BINDING_FILE: &str = "effective-config.json";
const EFFECTIVE_CONFIG_BINDING_MAX_BYTES: u64 = 64 * 1024;
pub const LAST_SUCCESSFUL_CONFIG_VERSION: u32 = 1;
const LAST_SUCCESSFUL_CONFIG_FILE: &str = "last-successful-config.json";
const LAST_SUCCESSFUL_CONFIG_MAX_BYTES: u64 = 64 * 1024;
static EFFECTIVE_CONFIG_TEMP_SEQUENCE: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);
static LAST_SUCCESSFUL_CONFIG_TEMP_SEQUENCE: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);
/// Process-local proof that this daemon was started through NestWeaver's
/// managed `daemon start` path. Unlike an environment variable, an external
/// supervisor cannot accidentally inherit or forge this marker. The command
/// sets it only after acquiring or validating the locked spawn descriptor.
static VERIFIED_NESTWEAVER_MANAGED_START: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

pub fn mark_verified_nestweaver_managed_start() {
    VERIFIED_NESTWEAVER_MANAGED_START.store(true, std::sync::atomic::Ordering::Release);
}

pub fn clear_verified_nestweaver_managed_start() {
    VERIFIED_NESTWEAVER_MANAGED_START.store(false, std::sync::atomic::Ordering::Release);
}

pub fn is_verified_nestweaver_managed_start() -> bool {
    VERIFIED_NESTWEAVER_MANAGED_START.load(std::sync::atomic::Ordering::Acquire)
}

/// Process-wide lock serializing every test that swaps OR durably reads the
/// XDG/socket-fallback env vars. Defined at module level (not inside the
/// test module) so `server.rs`'s in-process-daemon e2e tests — which resolve
/// runtime/state paths for the daemon's whole lifetime — can serialize
/// against the lifecycle unit tests that flip those vars.
#[cfg(test)]
pub(crate) static TEST_ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn effective_config_temp_path(parent: &Path, sequence: u64) -> PathBuf {
    parent.join(format!(
        ".{EFFECTIVE_CONFIG_BINDING_FILE}.{}.{}.tmp",
        std::process::id(),
        sequence
    ))
}

fn last_successful_config_temp_path(parent: &Path, sequence: u64) -> PathBuf {
    parent.join(format!(
        ".{LAST_SUCCESSFUL_CONFIG_FILE}.{}.{}.tmp",
        std::process::id(),
        sequence
    ))
}

fn last_successful_config_backup_path(parent: &Path, sequence: u64) -> PathBuf {
    parent.join(format!(
        ".{LAST_SUCCESSFUL_CONFIG_FILE}.{}.{}.bak",
        std::process::id(),
        sequence
    ))
}

/// Canonical path to use when *naming* a brain's local state.
///
/// Identity must survive a publication cutover, so it is anchored to the
/// stable base database rather than the currently-selected slot. See
/// [`nestweaver_engine::publication::instance_anchor_database`] (nw-145).
///
/// Deliberately NOT used by the write-lock probe, which must open the real
/// selected graph, nor by [`legacy_instance_id_from_db_path`], which has to
/// reproduce a historical hash exactly in order to clean up after it.
fn identity_db_path(db_path: &Path) -> PathBuf {
    canonical_db_path(&nestweaver_engine::publication::instance_anchor_database(
        db_path,
    ))
}

/// Full, stable identity of a database path for persistent local state.
///
/// Unlike [`instance_id_from_db_path`], this is never truncated for a unix
/// socket limit. Database contents are deliberately excluded: replacing or
/// updating the database at the same canonical path keeps the same local
/// startup intent.
pub fn database_path_fingerprint(db_path: &Path) -> String {
    use sha2::{Digest, Sha256};

    let canonical = identity_db_path(db_path);
    let canonical = if canonical.is_absolute() {
        canonical
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(&canonical))
            .unwrap_or(canonical)
    };
    let mut hasher = Sha256::new();
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        hasher.update(canonical.as_os_str().as_bytes());
    }
    #[cfg(not(unix))]
    hasher.update(canonical.to_string_lossy().as_bytes());
    let digest = hasher.finalize();
    let mut fingerprint = String::with_capacity(digest.len() * 2);
    use std::fmt::Write as _;
    for byte in digest {
        write!(&mut fingerprint, "{byte:02x}").expect("writing to a String cannot fail");
    }
    fingerprint
}

/// Daemon-owned persistent startup intent for one canonical database path.
///
/// This is intentionally separate from [`EffectiveConfigBinding`]: the latter
/// is live PID attestation and is removed on exit, while this record survives
/// idle exit and crashes so a later automatic cold start preserves identity
/// and authorization.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LastSuccessfulConfig {
    pub version: u32,
    pub database_fingerprint: String,
    pub config_path: String,
}

impl LastSuccessfulConfig {
    pub fn new(db_path: &Path, config_path: &Path) -> Result<Self, LastSuccessfulConfigError> {
        let record_path = last_successful_config_path(db_path);
        let canonical = std::fs::canonicalize(config_path).map_err(|source| {
            LastSuccessfulConfigError::Read {
                path: config_path.to_path_buf(),
                source,
            }
        })?;
        let config_path = canonical
            .to_str()
            .ok_or_else(|| LastSuccessfulConfigError::Unsafe {
                path: record_path,
                reason: format!(
                    "canonical config path is not valid UTF-8: {}",
                    canonical.display()
                ),
            })?;
        Ok(Self {
            version: LAST_SUCCESSFUL_CONFIG_VERSION,
            database_fingerprint: database_path_fingerprint(db_path),
            config_path: config_path.to_string(),
        })
    }
}

#[derive(Debug)]
pub enum LastSuccessfulConfigError {
    Absent {
        path: PathBuf,
    },
    Read {
        path: PathBuf,
        source: std::io::Error,
    },
    Corrupt {
        path: PathBuf,
        source: serde_json::Error,
    },
    Unsafe {
        path: PathBuf,
        reason: String,
    },
    TooLarge {
        path: PathBuf,
        size: u64,
        max: u64,
    },
    UnsupportedVersion {
        path: PathBuf,
        found: u32,
        supported: u32,
    },
    FingerprintMismatch {
        path: PathBuf,
        expected: String,
        found: String,
    },
    Serialize {
        path: PathBuf,
        source: serde_json::Error,
    },
    Write {
        path: PathBuf,
        source: std::io::Error,
    },
}

impl std::fmt::Display for LastSuccessfulConfigError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Absent { path } => write!(
                f,
                "last-successful-config record is absent: {}",
                path.display()
            ),
            Self::Read { path, source } => write!(
                f,
                "failed to read last-successful-config record {}: {source}",
                path.display()
            ),
            Self::Corrupt { path, source } => write!(
                f,
                "last-successful-config record {} is corrupt: {source}",
                path.display()
            ),
            Self::Unsafe { path, reason } => write!(
                f,
                "last-successful-config record {} is unsafe: {reason}",
                path.display()
            ),
            Self::TooLarge { path, size, max } => write!(
                f,
                "last-successful-config record {} is too large ({size} bytes; maximum {max})",
                path.display()
            ),
            Self::UnsupportedVersion {
                path,
                found,
                supported,
            } => write!(
                f,
                "last-successful-config record {} has unsupported version {found} (supported: {supported})",
                path.display()
            ),
            Self::FingerprintMismatch {
                path,
                expected,
                found,
            } => write!(
                f,
                "last-successful-config record {} belongs to database fingerprint {found}, expected {expected}",
                path.display()
            ),
            Self::Serialize { path, source } => write!(
                f,
                "failed to serialize last-successful-config record {}: {source}",
                path.display()
            ),
            Self::Write { path, source } => write!(
                f,
                "failed to publish last-successful-config record {}: {source}",
                path.display()
            ),
        }
    }
}

impl std::error::Error for LastSuccessfulConfigError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Read { source, .. } | Self::Write { source, .. } => Some(source),
            Self::Corrupt { source, .. } | Self::Serialize { source, .. } => Some(source),
            Self::Absent { .. }
            | Self::Unsafe { .. }
            | Self::TooLarge { .. }
            | Self::UnsupportedVersion { .. }
            | Self::FingerprintMismatch { .. } => None,
        }
    }
}

/// The configuration source a live daemon actually uses.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "source", rename_all = "snake_case")]
pub enum EffectiveConfigBindingSource {
    Configured { path: String },
    CompiledDefaults,
}

/// The authority responsible for keeping a daemon alive.
///
/// Only `NestweaverManaged` authorizes in-client version replacement. This
/// covers manual and automatic `daemon start`, both of which prove the spawn
/// lock before forking. Foreground and supervisor-owned daemons must be
/// restarted by their owner so a detached process cannot escape it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DaemonLifecycleOwner {
    NestweaverManaged,
    #[default]
    ExternalOrUnknown,
}

/// Versioned daemon-owned live binding between an instance, PID, and its
/// effective configuration. This record is meaningful only while `pid` still
/// identifies the daemon holding the corresponding pidfile lock.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EffectiveConfigBinding {
    pub version: u32,
    pub pid: u32,
    pub effective_config: EffectiveConfigBindingSource,
    #[serde(default)]
    pub lifecycle_owner: DaemonLifecycleOwner,
}

impl EffectiveConfigBinding {
    pub fn new(pid: u32, effective_config: EffectiveConfigBindingSource) -> Self {
        Self::new_with_lifecycle_owner(
            pid,
            effective_config,
            DaemonLifecycleOwner::ExternalOrUnknown,
        )
    }

    pub fn new_with_lifecycle_owner(
        pid: u32,
        effective_config: EffectiveConfigBindingSource,
        lifecycle_owner: DaemonLifecycleOwner,
    ) -> Self {
        Self {
            version: EFFECTIVE_CONFIG_BINDING_VERSION,
            pid,
            effective_config,
            lifecycle_owner,
        }
    }
}

#[derive(Debug)]
pub enum EffectiveConfigBindingError {
    Absent {
        path: PathBuf,
    },
    Read {
        path: PathBuf,
        source: std::io::Error,
    },
    Corrupt {
        path: PathBuf,
        source: serde_json::Error,
    },
    Unsafe {
        path: PathBuf,
        reason: String,
    },
    TooLarge {
        path: PathBuf,
        size: u64,
        max: u64,
    },
    UnsupportedVersion {
        path: PathBuf,
        found: u32,
        supported: u32,
    },
    PidMismatch {
        path: PathBuf,
        expected: u32,
        found: u32,
    },
    Serialize {
        path: PathBuf,
        source: serde_json::Error,
    },
    Write {
        path: PathBuf,
        source: std::io::Error,
    },
}

impl std::fmt::Display for EffectiveConfigBindingError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Absent { path } => {
                write!(f, "effective-config binding is absent: {}", path.display())
            }
            Self::Read { path, source } => write!(
                f,
                "failed to read effective-config binding {}: {source}",
                path.display()
            ),
            Self::Corrupt { path, source } => write!(
                f,
                "effective-config binding {} is corrupt: {source}",
                path.display()
            ),
            Self::Unsafe { path, reason } => write!(
                f,
                "effective-config binding {} is unsafe: {reason}",
                path.display()
            ),
            Self::TooLarge { path, size, max } => write!(
                f,
                "effective-config binding {} is too large ({size} bytes; maximum {max})",
                path.display()
            ),
            Self::UnsupportedVersion {
                path,
                found,
                supported,
            } => write!(
                f,
                "effective-config binding {} has unsupported version {found} (supported: {supported})",
                path.display()
            ),
            Self::PidMismatch {
                path,
                expected,
                found,
            } => write!(
                f,
                "effective-config binding {} belongs to PID {found}, expected PID {expected}",
                path.display()
            ),
            Self::Serialize { path, source } => write!(
                f,
                "failed to serialize effective-config binding {}: {source}",
                path.display()
            ),
            Self::Write { path, source } => write!(
                f,
                "failed to publish effective-config binding {}: {source}",
                path.display()
            ),
        }
    }
}

impl std::error::Error for EffectiveConfigBindingError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Read { source, .. } | Self::Write { source, .. } => Some(source),
            Self::Corrupt { source, .. } | Self::Serialize { source, .. } => Some(source),
            Self::Absent { .. }
            | Self::Unsafe { .. }
            | Self::TooLarge { .. }
            | Self::UnsupportedVersion { .. }
            | Self::PidMismatch { .. } => None,
        }
    }
}

/// Canonicalize a database path even before the database file exists.
///
/// `std::fs::canonicalize(path)` only succeeds once the file exists. Daemon
/// startup often receives a not-yet-created DB path, so canonicalize the parent
/// directory and append the original filename. This keeps socket IDs stable for
/// paths such as macOS `/tmp/...` and `/private/tmp/...`.
pub fn canonical_db_path(db_path: &Path) -> PathBuf {
    nestweaver_store::canonical_db_path(db_path)
}

/// Reproduce the PRE-nw-208 canonicalization exactly.
///
/// [`canonical_db_path`] now joins the cwd for an unresolvable relative path,
/// which is the fix for a forked identity. `legacy_instance_id_from_db_path`
/// must NOT inherit that: it exists to recompute a hash a previous release
/// already wrote, and a legacy daemon that registered under the RELATIVE form
/// stays unreachable if we look for it under the absolute one — leaving it
/// holding the write lock, which is precisely the orphan the retirement path
/// exists to clear. This is the same reasoning the module header gives for
/// keeping `identity_db_path` away from that function.
fn legacy_canonical_db_path(db_path: &Path) -> PathBuf {
    if let Ok(canonical) = std::fs::canonicalize(db_path) {
        return canonical;
    }

    if let (Some(parent), Some(file_name)) = (db_path.parent(), db_path.file_name())
        && let Ok(canonical_parent) = std::fs::canonicalize(parent)
    {
        return canonical_parent.join(file_name);
    }

    db_path.to_path_buf()
}

/// Derive a stable, short instance ID from a database path.
///
/// Returns ONLY the 8-character hex hash of the canonical path.
/// This keeps socket paths well under the macOS 104-byte `sun_path` limit.
///
/// For a human-readable label (parent-dir + hash), use
/// [`instance_label_from_db_path`] instead.
pub fn instance_id_from_db_path(db_path: &Path) -> String {
    instance_id_from_canonical_path(&identity_db_path(db_path))
}

/// Hash an ALREADY-canonical path into an instance id.
///
/// Extracted so an identity migration can reproduce a superseded id exactly —
/// `stop_selected_slot_identity_daemon` needs the pre-anchoring hash of the
/// SELECTED path — without duplicating the digest and drifting from it.
fn instance_id_from_canonical_path(canonical: &Path) -> String {
    // Use SHA-256 for a stable hash that won't change across Rust versions.
    // DefaultHasher (SipHash) is explicitly documented as not portable.
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(canonical.to_string_lossy().as_bytes());
    let hash = hasher.finalize();
    // Take the first 4 bytes (8 hex chars) for a short, stable instance ID.
    format!(
        "{:02x}{:02x}{:02x}{:02x}",
        hash[0], hash[1], hash[2], hash[3]
    )
}

/// Human-readable label for logging: `<parent-dir>-<hash>`.
///
/// Never use this in path construction — use [`instance_id_from_db_path`]
/// (the bare 8-char hash) to keep socket paths short.
pub fn instance_label_from_db_path(db_path: &Path) -> String {
    let canonical = identity_db_path(db_path);
    let prefix = canonical
        .parent()
        .and_then(|p| p.file_name())
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "nw".to_string());
    let hash = instance_id_from_db_path(db_path);
    format!("{prefix}-{hash}")
}

/// Runtime directory for the daemon socket and pidfile.
///
/// Prefers `$XDG_RUNTIME_DIR/nestweaver/<instance>/` (Linux with systemd).
/// When that variable is unset (a systemd SYSTEM unit, cron, a sanitized
/// launcher) on Linux it uses `/run/user/<uid>/nestweaver/<instance>/` if that
/// per-user directory exists and is ours, because that is exactly where an
/// interactive CLI of the same user resolves `$XDG_RUNTIME_DIR` (nw-829) — the
/// daemon and every CLI must agree on the socket location. Otherwise it falls
/// back to `~/.local/state/nestweaver/<instance>/` (macOS and everywhere else).
///
/// **`$TMPDIR` is deliberately NOT consulted.** On macOS, different
/// launchers see different `$TMPDIR` values (per-user
/// `/var/folders/.../T/` from interactive shells vs. `/tmp/` from
/// sanitized subprocess environments like Claude Code's MCP launcher).
/// Using `$TMPDIR` caused a connection loop where two clients for the
/// same DB instance would disagree on the socket location, each trying
/// to spawn its own daemon.
pub fn runtime_dir(instance_id: &str) -> PathBuf {
    nestweaver_schema::runtime_paths::runtime_dir(instance_id)
}

/// Runtime directory a launchd-supervised daemon actually binds.
///
/// launchd does not inherit the installing shell's environment, and the plist
/// does not bake `XDG_RUNTIME_DIR`. The supervised process therefore always
/// resolves [`runtime_dir`] with that variable unset — the state-dir fallback
/// below. A client that has `XDG_RUNTIME_DIR` set must still look here before
/// deciding the instance is down (nw-729). Callers keep using [`runtime_dir`]
/// for processes that do inherit their environment; this function is only the
/// supervised location.
pub fn launchd_runtime_dir(instance_id: &str) -> PathBuf {
    nestweaver_schema::runtime_paths::launchd_runtime_dir(instance_id)
}

/// Maximum unix socket path length (sun_path) on macOS/BSD — 104 bytes
/// including the NUL terminator.
const SUN_PATH_LIMIT: usize = 104;

/// Outcome of [`secure_fallback_sock_dir`].
#[derive(Debug, PartialEq, Eq)]
enum FallbackDirStatus {
    /// We created the directory (mode 0700).
    Created,
    /// Already existed with the right owner and mode.
    Verified,
    /// Existed with the right owner but a wider mode — tightened to 0700.
    ModeTightened,
}

/// Root of the `/tmp` socket-fallback tree: `/tmp/nw-sock-<uid>`.
///
/// `NESTWEAVER_SOCK_FALLBACK_DIR` overrides the whole root. It exists so
/// tests can point the daemon, the client, AND `daemon gc` at one scratch
/// directory: the real root belongs to the operator's daemons, and a test
/// that swept it could delete a live daemon's fallback socket. Every process
/// that must agree on the socket location reads the same variable, exactly
/// like `XDG_RUNTIME_DIR`.
pub fn socket_fallback_root() -> PathBuf {
    if let Some(dir) = std::env::var_os("NESTWEAVER_SOCK_FALLBACK_DIR")
        && !dir.is_empty()
    {
        return PathBuf::from(dir);
    }
    let uid = unsafe { libc::getuid() };
    PathBuf::from("/tmp").join(format!("nw-sock-{uid}"))
}

/// Create or verify the `/tmp/nw-sock-<uid>` fallback socket dir.
///
/// Anyone can create paths in `/tmp`, so a pre-existing dir owned by ANOTHER
/// user is a squat: binding our socket inside it would let that user swap or
/// delete the socket. We refuse (PermissionDenied) rather than use it — a
/// foreign-owned dir in sticky `/tmp` can be neither repaired nor removed by
/// us. Dirs we own are tightened to mode 0700 so no other user can reach in.
fn secure_fallback_sock_dir(dir: &Path, expected_uid: u32) -> std::io::Result<FallbackDirStatus> {
    use std::os::unix::fs::MetadataExt;
    use std::os::unix::fs::PermissionsExt;

    if !dir.exists() {
        std::fs::create_dir_all(dir)?;
        // create_dir_all honors umask — set 0700 explicitly.
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
        return Ok(FallbackDirStatus::Created);
    }

    let meta = std::fs::metadata(dir)?;
    if meta.uid() != expected_uid {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            format!(
                "socket fallback dir {} is owned by uid {} (expected {}) — refusing to use \
                 a squatted directory; remove it as its owner or as root",
                dir.display(),
                meta.uid(),
                expected_uid
            ),
        ));
    }
    if meta.permissions().mode() & 0o777 != 0o700 {
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
        return Ok(FallbackDirStatus::ModeTightened);
    }
    Ok(FallbackDirStatus::Verified)
}

/// Path to the Unix domain socket for the given instance.
///
/// LOW (SUN_LEN): a state dir nested too deeply (long `$XDG_RUNTIME_DIR` or
/// home path) would push the socket path past the 104-byte `sun_path` limit
/// and every bind/connect would fail with ENAMETOOLONG. Fall back to a short
/// /tmp-based path and say so. All callers derive the socket through this
/// function, so client and daemon always agree on the fallback.
///
/// The /tmp fallback dir is created mode 0700 and ownership-checked.
/// A dir squatted by another uid is never used — the error is logged and we
/// fall back to the (over-long) runtime-dir path so the bind fails loudly
/// instead of trusting the squatted dir.
pub fn socket_path(instance_id: &str) -> PathBuf {
    socket_path_in(instance_id, &runtime_dir(instance_id))
}

/// Socket path a launchd-supervised daemon binds. See [`launchd_runtime_dir`].
pub fn launchd_socket_path(instance_id: &str) -> PathBuf {
    socket_path_in(instance_id, &launchd_runtime_dir(instance_id))
}

/// Sockets a client may find this instance listening on.
///
/// The caller's [`socket_path`] is first. The state-dir socket is a second
/// candidate whenever it differs (nw-829): a macOS launchd job, a daemon that
/// started before `/run/user/<uid>` existed, or one from an older release
/// binds there and never saw the caller's `XDG_RUNTIME_DIR`. The candidate
/// directories come from the shared
/// [`nestweaver_schema::runtime_paths::runtime_candidate_dirs`], the same
/// function the MCP stdio server uses.
pub fn daemon_socket_candidates(instance_id: &str) -> Vec<PathBuf> {
    socket_candidates_in(
        instance_id,
        &nestweaver_schema::runtime_paths::runtime_candidate_dirs(instance_id),
    )
}

fn socket_candidates_in(instance_id: &str, dirs: &[PathBuf]) -> Vec<PathBuf> {
    dirs.iter()
        .map(|dir| socket_path_in(instance_id, dir))
        .collect()
}

/// The candidate socket that accepts a connection right now, if any.
pub fn accepting_daemon_socket(instance_id: &str) -> Option<PathBuf> {
    daemon_socket_candidates(instance_id)
        .into_iter()
        .find(|path| std::os::unix::net::UnixStream::connect(path).is_ok())
}

/// Pidfiles a client may find this instance's flock on. Same split as
/// [`daemon_socket_candidates`]: the caller's runtime dir, then the state dir
/// when those differ.
pub fn pidfile_candidates(instance_id: &str) -> Vec<PathBuf> {
    nestweaver_schema::runtime_paths::runtime_candidate_dirs(instance_id)
        .into_iter()
        .map(|dir| dir.join("daemon.pid"))
        .collect()
}

fn socket_path_in(instance_id: &str, runtime: &Path) -> PathBuf {
    let default = runtime.join("daemon.sock");
    if default.as_os_str().len() < SUN_PATH_LIMIT {
        return default;
    }
    let uid = unsafe { libc::getuid() };
    let fallback_dir = socket_fallback_root();
    if let Err(e) = secure_fallback_sock_dir(&fallback_dir, uid) {
        let dir = fallback_dir.display().to_string();
        emit_lifecycle_diagnostic(|| {
            tracing::error!(
                error = %e,
                dir = %dir,
                "refusing squatted /tmp socket fallback dir"
            );
        });
        return default;
    }
    let fallback = fallback_dir.join(instance_id);
    // The bind fails if the parent doesn't exist; create it eagerly since
    // `runtime_dir` (which callers create) is NOT the fallback's parent.
    let _ = std::fs::create_dir_all(&fallback);
    let fallback = fallback.join("daemon.sock");
    let intended = default.display().to_string();
    let fallback_display = fallback.display().to_string();
    emit_lifecycle_diagnostic(|| {
        tracing::warn!(
            intended = %intended,
            fallback = %fallback_display,
            "socket path exceeds the {SUN_PATH_LIMIT}-byte sun_path limit — using /tmp fallback"
        );
    });
    fallback
}

/// Emit a lifecycle diagnostic without letting a closed stderr abort the caller.
///
/// The CLI's stderr subscriber turns a failed write into `eprintln!`, which
/// panics with `failed printing to stderr: Broken pipe`. The process boundary
/// treats that panic as a successful stdout close and exits 0, so a socket
/// fallback warning was discarding the command's real status. A closed pipe
/// means the reader is gone; every other panic still propagates.
fn emit_lifecycle_diagnostic(emit: impl FnOnce()) {
    let emit = std::panic::AssertUnwindSafe(emit);
    if let Err(payload) = std::panic::catch_unwind(emit)
        && !lifecycle_panic_is_closed_stderr(payload.as_ref())
    {
        std::panic::resume_unwind(payload);
    }
}

fn lifecycle_panic_is_closed_stderr(payload: &(dyn std::any::Any + Send)) -> bool {
    let message = payload
        .downcast_ref::<String>()
        .map(String::as_str)
        .or_else(|| payload.downcast_ref::<&'static str>().copied())
        .unwrap_or("");
    message.contains("failed printing to stderr: Broken pipe")
}

/// Path to the PID file for the given instance.
pub fn pidfile_path(instance_id: &str) -> PathBuf {
    runtime_dir(instance_id).join("daemon.pid")
}

/// Path to the daemon-owned effective-config live binding for an instance.
pub fn effective_config_binding_path(instance_id: &str) -> PathBuf {
    runtime_dir(instance_id).join(EFFECTIVE_CONFIG_BINDING_FILE)
}

/// Who, if anyone, holds this database's write lock — the ONE ownership proof
/// an operator's `rm` cannot erase.
///
/// The pidfile flock is held on an *inode*, not a path: unlink the pidfile and
/// every path-based owner check is silently defeated, because the next caller
/// creates a brand-new inode whose flock is trivially free. The database write
/// lock has no such hole — it lives on the database file itself, which is the
/// data, so nobody deletes it during recovery.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DbWriteLock {
    /// No process holds a write lock (or the database does not exist yet).
    Free,
    /// A process holds the write lock — by definition this instance is NOT
    /// stale. `pid` is the kernel-reported holder when the platform names one.
    Held { pid: Option<i32> },
    /// The lock state could not be determined (unreadable file, `fcntl`
    /// failure). Callers must treat this as "possibly owned", never as free.
    Unknown,
}

impl DbWriteLock {
    /// Is a live process holding the database? `Unknown` is deliberately NOT
    /// counted: callers that destroy runtime state must use
    /// [`DbWriteLock::is_provably_free`] instead.
    pub fn is_held(self) -> bool {
        matches!(self, DbWriteLock::Held { .. })
    }

    /// Only `Free` is safe to act destructively on.
    pub fn is_provably_free(self) -> bool {
        matches!(self, DbWriteLock::Free)
    }
}

/// Records that THIS process holds a read-write store open on some database
/// without a canonical [`DbWriteLease`]. Set by the daemon after
/// `GraphStore::open_or_create`; read by [`db_write_lock`] alongside the
/// store's per-database self-ownership latch to refuse a probe that would
/// destroy this process's POSIX lock.
static LOCAL_STORE_WRITE_LOCK_HELD: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Declare whether this process now holds a read-write store open.
///
/// This exists solely to arm the guard in [`db_write_lock`]. Call it with
/// `true` immediately after a read-write `GraphStore` open.
///
/// Nothing calls it with `false` in production and nothing should need to: the
/// daemon holds its store for the whole process lifetime, and a process that
/// released the store would gain nothing from probing a lock it no longer
/// holds. `false` exists so tests can restore global state, and so a future
/// caller with a genuinely scoped store open has a way to disarm.
pub fn note_local_store_write_lock(held: bool) {
    LOCAL_STORE_WRITE_LOCK_HELD.store(held, std::sync::atomic::Ordering::SeqCst);
}

/// Does this process hold a read-write store open, as far as
/// [`note_local_store_write_lock`] has been told?
pub fn local_store_write_lock_held() -> bool {
    LOCAL_STORE_WRITE_LOCK_HELD.load(std::sync::atomic::Ordering::SeqCst)
}

/// Probe the database write lock without acquiring it.
///
/// lbug locks the whole database file with a POSIX record lock
/// (`fcntl(F_SETLK, F_WRLCK)`; see `local_file_system.cpp`), so `F_GETLK` asks
/// the kernel who owns it and reports the holder's PID.
///
/// # This probe is NOT free of side effects for the calling process
///
/// POSIX record locks are per *process*, and the kernel drops **all** of a
/// process's record locks on a file the moment that process closes **any**
/// descriptor to it. This function opens the database and closes it again, so:
///
/// * if the caller already holds the lbug write lock on this database, this
///   call **silently releases it**, admitting a second writer;
/// * and it sees `Free` regardless, because a process's own locks never
///   conflict with its own `F_GETLK`.
///
/// So this is only safe from a process that has neither the store open nor a
/// canonical writer authority for this database — the CLI before it starts
/// anything, or the daemon before its own store open.
///
/// The guard below is a REAL RUNTIME BRANCH, not a `debug_assert`. Release
/// builds disable debug assertions by default (this workspace sets no
/// `[profile.release] debug-assertions` override), so an assertion would have
/// left the shipped binaries — the only ones where this matters — completely
/// unguarded. Returning `Unknown` costs one relaxed atomic load and every
/// caller already fails closed on it.
///
/// (A `/proc/locks` reader would avoid the descriptor entirely on Linux. It can
/// distinguish a failed `stat` from a successful one with no matching row, so
/// the ambiguity is manageable; what kills it is that there is no macOS
/// equivalent, which would leave the hazard live on half the platforms. The
/// runtime guard makes the question moot.)
pub fn db_write_lock(db_path: &Path) -> DbWriteLock {
    db_write_lock_probe(
        local_store_write_lock_held()
            || nestweaver_store::current_process_claims_write_lease(db_path),
        db_path,
    )
}

/// [`db_write_lock`] with the "do I hold the store open?" answer passed in.
///
/// Split out so the guard can be tested by VALUE rather than by mutating
/// `LOCAL_STORE_WRITE_LOCK_HELD`. A test that flips a process-global flag
/// races every sibling test that probes a lock — cargo runs them on parallel
/// threads, and a mutex the siblings do not take guards nothing. That is not a
/// hypothetical: the earlier version of this test failed 2 runs in 60 at
/// `--test-threads=8`, in CI's main job.
fn db_write_lock_probe(local_store_held: bool, db_path: &Path) -> DbWriteLock {
    if local_store_held {
        // Probing from here would close a descriptor to this database and take
        // this process's own POSIX record locks down with it, silently
        // admitting a second writer. Refuse. `Unknown` is the fail-closed
        // answer: no caller treats it as free.
        tracing::error!(
            db = %db_path.display(),
            "refusing to probe the database write lock from a process that holds the store \
             open — the probe would release this process's own lock"
        );
        return DbWriteLock::Unknown;
    }

    match write_lock_probe_target_with(db_path, |anchor| {
        nestweaver_engine::publication::resolve_selected_database(anchor)
    }) {
        Some(target) => fcntl_write_lock_state(&target),
        None => DbWriteLock::Unknown,
    }
}

/// The file whose write lock answers "is this database held?".
///
/// That is the path itself whenever it exists. A published brain has no file
/// at its logical anchor, and the daemon's lock is on the graph `CURRENT`
/// selects, so an absent path is resolved the way the daemon's boot resolves
/// it. Without this, every `stop`/`status`/`restart` probe of a published
/// brain named by its anchor read `Free` from a file that was never there.
///
/// `None` when `CURRENT` exists and cannot be resolved: which file to ask
/// about is then unknowable, and [`DbWriteLock::Unknown`] is the fail-closed
/// answer. A path with no `CURRENT` resolves to itself and probes as `Free`.
fn write_lock_probe_target_with(
    db_path: &Path,
    resolve: impl FnOnce(&Path) -> anyhow::Result<PathBuf>,
) -> Option<PathBuf> {
    let canonical = canonical_db_path(db_path);
    if canonical.exists() {
        return Some(canonical);
    }
    match resolve(&preflight_anchor(db_path)) {
        Ok(selected) => Some(selected),
        Err(error) => {
            tracing::warn!("write-lock probe could not resolve CURRENT: {error:#}");
            None
        }
    }
}

/// `F_GETLK` for a whole-file write lock on one path.
///
/// Factored out of [`db_write_lock_probe`] so [`checkpoint_artifacts`] asks the
/// kernel the same question in the same way rather than restating the `flock`
/// setup — a restated predicate is how the twin class recurs, and this one has
/// three fields that all have to be zeroed correctly to mean anything.
///
/// A path that does not exist is `Free`: there is nothing to hold.
///
/// The same caveat as [`db_write_lock_probe`] applies and is the caller's to
/// respect — this opens and closes a descriptor, which drops every POSIX record
/// lock THIS process holds on that file.
fn fcntl_write_lock_state(path: &Path) -> DbWriteLock {
    use std::os::unix::io::AsRawFd;

    if !path.exists() {
        return DbWriteLock::Free;
    }
    use std::os::unix::fs::OpenOptionsExt;
    let Ok(file) = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)
    else {
        return DbWriteLock::Unknown;
    };
    if !file.metadata().is_ok_and(|metadata| metadata.is_file()) {
        return DbWriteLock::Unknown;
    }
    let mut probe: libc::flock = unsafe { std::mem::zeroed() };
    probe.l_type = libc::F_WRLCK as libc::c_short;
    probe.l_whence = libc::SEEK_SET as libc::c_short;
    probe.l_start = 0;
    probe.l_len = 0;
    if unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GETLK, &mut probe) } != 0 {
        return DbWriteLock::Unknown;
    }
    if probe.l_type == libc::F_UNLCK as libc::c_short {
        return DbWriteLock::Free;
    }
    DbWriteLock::Held {
        pid: (probe.l_pid > 0).then_some(probe.l_pid),
    }
}

/// nw-367. Why a read-only open is refusing this database.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CheckpointArtifacts {
    /// Neither `<db>.wal.checkpoint` nor `<db>.shadow` is present, so nothing
    /// here blocks a read-only open.
    Absent,
    /// Artifacts are present and something is, or may be, holding a checkpoint.
    /// Fail closed — see the type-level note on why `Unknown` lands here.
    LiveOrUnknown,
    /// Artifacts are present and NOTHING holds either checkpoint lock or the
    /// database write lock. Debris from a crash during a checkpoint.
    Debris { artifacts: Vec<PathBuf> },
}

/// nw-359 leg (1). Is this database's write-ahead log unreadable?
///
/// `Some(error)` means, and means ONLY, that a probe open classified the log as
/// [`nestweaver_store::CorruptionKind::WalUnreadable`]. Every other answer —
/// including a probe that itself failed for an unrelated reason — is `None`,
/// because a transient probe error must not become an outage.
///
/// # The narrowness is the point, and the excluded cases are not oversights
///
/// * `WalUnreplayed` must still spawn. It is precisely the state where starting
///   a READ-WRITE daemon is the correct remedy: the daemon replays the log. A
///   guard that refused there would be nw-333's unconditional attribution
///   pointing the other way, and `corruption_diagnostic` says so in its own
///   words — "readable and merely owed a replay. Not a damaged file."
/// * nw-367's checkpoint debris must still spawn, for the same reason and more
///   strongly: a read-write open is the PUBLISHED REMEDY for it, so refusing
///   here would break the instruction this release just shipped.
/// * A database that does not exist yet must still spawn — that is a cold start
///   creating one.
///
/// An unreadable log is different in kind: no open replays it, read-only or
/// read-write, however often it is retried. Starting a daemon against it is
/// what produces the crash-restart loop, and step 1 of the runbook the product
/// prints for this state is "stop everything that opens this database".
pub fn db_wal_unreadable(db_path: &Path) -> Option<nestweaver_store::StoreError> {
    if !database_present(db_path) {
        return None;
    }
    // Probe what the daemon would serve: the publication `CURRENT`, not a
    // base database a rebuild left behind as the rollback copy.
    let selected =
        match nestweaver_engine::publication::resolve_selected_database(&preflight_anchor(db_path))
        {
            Ok(selected) => selected,
            Err(error) => {
                // Not this guard's verdict to make, but never a silent "fine":
                // the daemon's own boot reports the same resolution error.
                tracing::warn!("unreadable-WAL preflight could not resolve CURRENT: {error:#}");
                return None;
            }
        };
    match nestweaver_store::GraphStore::open_read_only_without_migration(&selected) {
        Ok(_) => None,
        Err(error) => (error.corruption_kind()
            == Some(nestweaver_store::CorruptionKind::WalUnreadable))
        .then(|| error.with_db_path(&selected)),
    }
}

/// The database a preflight resolves `CURRENT` from, exactly as the daemon's
/// boot does: a publication slot path (which the CLI hands the daemon after
/// resolving `CURRENT` itself) maps back to its base, so the slot is checked
/// against the publication `CURRENT` names rather than against nothing.
fn preflight_anchor(db_path: &Path) -> PathBuf {
    nestweaver_engine::publication::instance_anchor_database(&canonical_db_path(db_path))
}

/// Was the database this daemon would serve built by an older storage engine?
///
/// `Some(StoreError::RebuildRequired)` means a daemon started against it would
/// refuse the open on boot, exit, and be restarted by its supervisor into the
/// same refusal: a crash loop that hides the one sentence that matters. So the
/// autostart and `daemon start` sites ask this FIRST and refuse to spawn.
///
/// Resolves the publication `CURRENT` pointer exactly as the daemon does, so a
/// base database left behind as the rollback copy after a rebuild does not
/// block a daemon that would serve the new selected slot. Every other answer,
/// including a probe that fails for an unrelated reason, is `None`: this guard
/// refuses only what it can prove, and the daemon's own open still reports the
/// rest.
pub fn db_rebuild_required(db_path: &Path) -> Option<nestweaver_store::StoreError> {
    fn rebuild_required_in(error: &anyhow::Error) -> Option<nestweaver_store::StoreError> {
        error.chain().find_map(|source| {
            match source.downcast_ref::<nestweaver_store::StoreError>()? {
                nestweaver_store::StoreError::RebuildRequired { path, reason } => {
                    Some(nestweaver_store::StoreError::RebuildRequired {
                        path: path.clone(),
                        reason: reason.clone(),
                    })
                }
                _ => None,
            }
        })
    }
    if !database_present(db_path) {
        return None;
    }
    let selected =
        match nestweaver_engine::publication::resolve_selected_database(&preflight_anchor(db_path))
        {
            Ok(selected) => selected,
            Err(error) => return rebuild_required_in(&error),
        };
    match nestweaver_store::GraphStore::check_engine_format(&selected) {
        Err(error) if error.is_rebuild_required() => Some(error),
        _ => None,
    }
}

/// Is the database this daemon would serve stuck on a frozen checkpoint log
/// whose pages were already applied (see
/// `nestweaver_store::StoreError::FrozenCheckpointAlreadyApplied`)?
///
/// Every writable open of that state fails, so a daemon spawned against it
/// exits before it is healthy and the operator sees a spawn failure instead of
/// the one `mv` that fixes it. Only the exact file shape is probed: a frozen
/// `<db>.wal.checkpoint` with `<db>.shadow` absent or zero bytes. Telling the
/// stuck state from an ordinary interrupted checkpoint needs the engine
/// (whether the frozen log ends in a CHECKPOINT record), so this makes the
/// same writable open the daemon would, under the database's writer lease.
/// If that open succeeds, the engine has recovered an ordinary interrupted
/// checkpoint exactly as the daemon would have. If the lease is held, someone
/// else owns the database and this declines. Every other outcome is `None`.
pub fn db_frozen_checkpoint_applied(db_path: &Path) -> Option<nestweaver_store::StoreError> {
    if !database_present(db_path) {
        return None;
    }
    let (selected, expected) =
        match nestweaver_engine::publication::resolve_selected_database_with_identity(
            &preflight_anchor(db_path),
        ) {
            Ok(resolved) => resolved,
            Err(error) => {
                tracing::warn!("frozen-checkpoint preflight could not resolve CURRENT: {error:#}");
                return None;
            }
        };
    let sidecar = |suffix: &str| {
        let mut name = selected.as_os_str().to_owned();
        name.push(suffix);
        PathBuf::from(name)
    };
    if !matches!(sidecar(".wal.checkpoint").try_exists(), Ok(true)) {
        return None;
    }
    match std::fs::symlink_metadata(sidecar(".shadow")) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Ok(metadata) if metadata.is_file() && metadata.len() == 0 => {}
        _ => return None,
    }
    let lease = nestweaver_store::acquire_db_write_lease(&selected).ok()?;
    // The same identity-checked open the daemon makes: a foreign graph in the
    // slot is refused before anything is written, here as there.
    let opened = match expected.as_ref() {
        Some(expected) => nestweaver_store::GraphStore::open_expecting_identity_with_authority(
            &selected, &lease, expected,
        ),
        None => nestweaver_store::GraphStore::open_with_authority(&selected, &lease),
    };
    match opened {
        Err(error @ nestweaver_store::StoreError::FrozenCheckpointAlreadyApplied(_)) => Some(error),
        // A foreign graph in the slot: the daemon would refuse it on boot the
        // same way, so say it here instead of reporting a failed spawn.
        Err(error @ nestweaver_store::StoreError::SelectedPublicationMismatch(_)) => Some(error),
        _ => None,
    }
}

// ── Snapshot replica working copy (nw-1109) ─────────────────────────────────
//
// A snapshot replica is addressed by its anchor (the `--db` it was started
// with) and serves a private working copy materialised next to it at
// `<anchor parent>/replica-work-<instance id>/graph.lbug`. The working copy is
// owned by the replica for the replica's whole life: the replica holds the
// ordinary database write lease on it, so no second daemon or direct writer
// can open it writable. Everything that knows the working-copy layout lives in
// this section, so callers ask "is this a replica's working copy, and whose?"
// here instead of re-deriving the path shape.

/// Directory-name prefix of a replica's private working directory.
const REPLICA_WORKING_DIR_PREFIX: &str = "replica-work-";
/// File name of the materialised graph inside a replica working directory.
const REPLICA_WORKING_GRAPH_FILE: &str = "graph.lbug";

/// The private working directory of the replica anchored at `anchor_db`.
///
/// Keyed on the anchor's instance id so two co-located replicas (distinct
/// `--db` under one parent) never share a mutable path.
pub fn replica_working_dir(anchor_db: &Path, instance_id: &str) -> PathBuf {
    let name = format!("{REPLICA_WORKING_DIR_PREFIX}{instance_id}");
    anchor_db
        .parent()
        .map(|parent| parent.join(&name))
        .unwrap_or_else(|| PathBuf::from(name))
}

/// The materialised graph inside a replica working directory.
pub fn replica_working_graph(working_dir: &Path) -> PathBuf {
    working_dir.join(REPLICA_WORKING_GRAPH_FILE)
}

/// The anchor instance id when `db_path` is shaped like a replica working
/// copy (`.../replica-work-<8 hex>/graph.lbug`). Shape only: it says nothing
/// about whether a replica is running.
pub fn replica_working_copy_instance(db_path: &Path) -> Option<String> {
    let db_path = canonical_db_path(db_path);
    if db_path.file_name()? != REPLICA_WORKING_GRAPH_FILE {
        return None;
    }
    let directory = db_path.parent()?.file_name()?.to_str()?;
    let instance = directory.strip_prefix(REPLICA_WORKING_DIR_PREFIX)?;
    (instance.len() == 8
        && instance
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte)))
    .then(|| instance.to_string())
}

/// Refusal for a client or daemon that names a live replica's working copy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReplicaWorkingCopyInUse {
    /// The working copy that was named.
    pub working_copy: PathBuf,
    /// The replica's anchor, when its daemon recorded one.
    pub anchor: Option<PathBuf>,
}

impl ReplicaWorkingCopyInUse {
    /// Describe `working_copy` as a replica working copy, naming the anchor
    /// from the replica daemon's own metadata record when there is one.
    /// `None` when the path is not shaped like a working copy.
    pub fn for_path(working_copy: &Path) -> Option<Self> {
        let instance = replica_working_copy_instance(working_copy)?;
        let anchor = read_daemon_meta(&log_dir(&instance)).map(|meta| meta.db);
        Some(Self {
            working_copy: working_copy.to_path_buf(),
            anchor,
        })
    }
}

impl std::fmt::Display for ReplicaWorkingCopyInUse {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{} is a snapshot replica's private working copy, held by another process \
             (normally the running replica); it is not a client path and cannot be opened \
             writable while it is held. ",
            self.working_copy.display()
        )?;
        match &self.anchor {
            Some(anchor) => write!(
                f,
                "Use the replica's anchor {} (the --db it was started with) or its HTTP endpoint",
                anchor.display()
            ),
            None => f.write_str(
                "Use the replica's anchor (the --db it was started with) or its HTTP endpoint",
            ),
        }
    }
}

impl std::error::Error for ReplicaWorkingCopyInUse {}

/// Is `db_path` the working copy of a replica that holds it right now?
///
/// The autostart and `daemon start` preflights and a daemon's own boot ask
/// this before anything opens or creates files beside the database, so a
/// mistaken `--db <replica-work-…/graph.lbug>` is refused with the anchor to
/// use instead of a second writable daemon on the replica's store. A working
/// copy whose replica has stopped is an ordinary file again and is not refused.
pub fn replica_working_copy_in_use(db_path: &Path) -> Option<ReplicaWorkingCopyInUse> {
    replica_working_copy_instance(db_path)?;
    if !db_path.is_file() {
        return None;
    }
    (nestweaver_store::write_lease_state(db_path) == nestweaver_store::WriteLeaseState::Held)
        .then(|| ReplicaWorkingCopyInUse::for_path(db_path))
        .flatten()
}

/// Take ownership of a freshly materialised replica working copy for the
/// replica's whole life (nw-1109).
///
/// This is the ordinary database write lease, the same claim a writable
/// daemon holds on its database: while it is held, a second daemon for the
/// working copy refuses to start and a direct writable open fails. The replica
/// itself still opens the store read-only. Dropping the lease (normal shutdown
/// or process exit) releases the working copy.
pub fn claim_replica_working_copy(working_copy: &Path) -> anyhow::Result<DbWriteLease> {
    match nestweaver_store::acquire_existing_db_write_lease(working_copy) {
        Ok(lease) => Ok(lease),
        Err(WriteLeaseError::Held) => anyhow::bail!(
            "another process holds the replica working copy {} open for writing; stop the \
             process that opened it (clients must use the replica's anchor, never its \
             working copy) and start the replica again",
            working_copy.display()
        ),
        Err(WriteLeaseError::Unavailable(error)) => anyhow::bail!(
            "could not take ownership of the replica working copy {}: {error}. Refusing to \
             serve a working copy another process could open writable.",
            working_copy.display()
        ),
    }
}

/// Materialise a replica's working copy without ever leaving it unowned
/// (nw-1109).
///
/// A working copy left at `working_dir` by an earlier run of this replica is
/// claimed with the ordinary write lease before `materialise` runs and held
/// while it copies, verifies and swaps in the new copy, so no other process
/// can open the old copy writable in the meantime and then be left on a tree
/// the swap removes. A previous copy another process already holds is refused
/// with the anchor to use. The returned lease owns the new working copy for
/// the replica's whole life (see [`claim_replica_working_copy`]).
///
/// The lease registry admits one claim per canonical path in a process, and
/// the new copy has the same path as the old one, so the old claim is dropped
/// immediately before the new copy is claimed. A writer that slips into that
/// gap holds the new copy, which no swap removes, and the replica's own claim
/// then fails, so the replica refuses to start rather than share its store.
pub fn materialise_owned_replica_working_copy<T>(
    working_dir: &Path,
    anchor: &Path,
    materialise: impl FnOnce() -> anyhow::Result<T>,
) -> anyhow::Result<(T, DbWriteLease)> {
    let working_copy = replica_working_graph(working_dir);
    let previous_copy_lease = if working_copy.is_file() {
        match nestweaver_store::acquire_existing_db_write_lease(&working_copy) {
            Ok(lease) => Some(lease),
            Err(WriteLeaseError::Held) => anyhow::bail!(
                "another process holds the replica working copy {} open for writing; stop the \
                 process that opened it (clients must use the replica's anchor {}, never its \
                 working copy) and start the replica again",
                working_copy.display(),
                anchor.display()
            ),
            Err(WriteLeaseError::Unavailable(error))
                if error.kind() == std::io::ErrorKind::NotFound =>
            {
                None
            }
            Err(WriteLeaseError::Unavailable(error)) => anyhow::bail!(
                "could not take ownership of the previous replica working copy {}: {error}. \
                 Refusing to replace a working copy another process could hold open writable.",
                working_copy.display()
            ),
        }
    } else {
        None
    };
    let materialised = materialise()?;
    drop(previous_copy_lease);
    let lease = claim_replica_working_copy(&working_copy)?;
    Ok((materialised, lease))
}

/// nw-367. Distinguish a LIVE checkpoint from the debris a crashed one leaves.
///
/// The engine raises one message —
/// *"Cannot open database in read-only mode while checkpoint is in progress.
/// Please retry later."* — from two sites with opposite remedies
/// (`wal_replayer.cpp`):
///
/// * `tryAcquireReadOnlyCheckpointLock` throws only when a `READ_LOCK` on an
///   EXISTING lock file fails, i.e. a writer genuinely holds it. A lock file
///   that merely exists returns early and is harmless — so the two
///   `.checkpoint.*.lock` files are NOT causal, which is where the item's own
///   description was wrong.
/// * `throwIfReadOnlyCheckpointState` throws on pure FILE EXISTENCE of
///   `<db>.wal.checkpoint` or `<db>.shadow`, consulting no process at all.
///   This is the site an operator actually meets.
///
/// Three properties make the two decidable from outside, and all three are
/// needed:
///
/// 1. The checkpointer takes `F_WRLCK` POSIX record locks
///    (`checkpointer.cpp`, `acquireCheckpointLocks`). **The kernel releases
///    those when the holder dies**, so they cannot go stale: a held write lock
///    PROVES a live checkpointer.
/// 2. `releaseCheckpointLocks` runs LAST — after `clearFrozenWAL()` and
///    `shadowFile.reset()`. So while the locks are held the artifacts may
///    exist, and once the locks are released the artifacts are already gone.
///    There is no benign window in which "no lock held AND artifacts present"
///    describes a healthy checkpoint.
/// 3. Belt and braces for the one window that could not be decided from the
///    engine source — whether any path writes `<db>.wal.checkpoint` BEFORE
///    acquiring the locks — the database write lock must ALSO be provably
///    free. A checkpoint only ever happens inside a process holding that lock,
///    so a free one means no checkpointer exists, full stop.
///
/// `Unknown` on any probe means `LiveOrUnknown`, per the standing rule on
/// [`DbWriteLock`]: callers must treat it as "possibly owned", never as free.
/// Calling a live checkpoint "debris" would be an unconditional attribution
/// pointing the other way, which is the error this whole class exists to avoid.
///
/// # Do not call this from a process holding the store open
///
/// [`db_write_lock`]'s hazard applies verbatim: the probe opens and closes
/// descriptors and would drop this process's own record locks. The guard in
/// [`db_write_lock_probe`] covers the database file, and the answer it returns
/// there (`Unknown`) makes this function fail closed for free.
pub fn checkpoint_artifacts(db_path: &Path) -> CheckpointArtifacts {
    let canonical = canonical_db_path(db_path);
    let sidecar = |suffix: &str| {
        let mut name = canonical.as_os_str().to_owned();
        name.push(suffix);
        PathBuf::from(name)
    };

    let artifacts: Vec<PathBuf> = [".wal.checkpoint", ".shadow"]
        .iter()
        .map(|suffix| sidecar(suffix))
        .filter(|path| path.exists())
        .collect();
    if artifacts.is_empty() {
        return CheckpointArtifacts::Absent;
    }

    for suffix in [".checkpoint.intent.lock", ".checkpoint.apply.lock"] {
        if fcntl_write_lock_state(&sidecar(suffix)) != DbWriteLock::Free {
            return CheckpointArtifacts::LiveOrUnknown;
        }
    }
    if !db_write_lock(db_path).is_provably_free() {
        return CheckpointArtifacts::LiveOrUnknown;
    }

    CheckpointArtifacts::Debris { artifacts }
}

/// Canonical writer and destructive-namespace authority primitives.
///
/// The writer lease holds its process-local canonical-path claim, shared data-
/// directory namespace flock (outside system scratch roots), and stable
/// sidecar flock for its full lifetime. At acquisition it also takes lbug's
/// POSIX database-lock class to exclude a pre-upgrade incumbent; that process-
/// scoped compatibility lock can later transfer to, or be shortened by, the
/// store's own descriptor lifecycle without weakening the durable upgraded-
/// writer claims. A diagnostic self-ownership latch is armed after the OS
/// locks are held so the writer's own read-only open is not mistaken for an
/// external writer.
pub use nestweaver_store::{
    DbNamespaceLease, DbWriteLease, WriteLeaseError, acquire_db_namespace_lease,
    acquire_db_write_lease, acquire_db_write_lease_under_namespace, write_lease_path,
};
/// PID of the process on the other end of a connected unix socket, as
/// reported by the kernel. Unlike the pidfile (whose contents can be
/// overwritten while the daemon still holds its flock), this cannot be faked
/// by another process. Integration point: a future daemon self-reported-PID RPC
/// can supersede this once it lands.
#[cfg(target_os = "linux")]
pub fn unix_socket_peer_pid(stream: &std::os::unix::net::UnixStream) -> Option<i32> {
    use std::os::unix::io::AsRawFd;
    #[repr(C)]
    struct UCred {
        pid: libc::pid_t,
        uid: libc::uid_t,
        gid: libc::gid_t,
    }
    let mut cred = UCred {
        pid: -1,
        uid: 0,
        gid: 0,
    };
    let mut len = std::mem::size_of::<UCred>() as libc::socklen_t;
    let rc = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            &mut cred as *mut UCred as *mut libc::c_void,
            &mut len,
        )
    };
    (rc == 0 && cred.pid > 0).then_some(cred.pid)
}

/// Linux companion to [`unix_socket_peer_pid`] that also exposes the peer's
/// uid: one `SO_PEERCRED` call fills one `UCred`, so the uid comes from the
/// same kernel evidence. Adopting a pidfile-less daemon requires BOTH fields
/// — a same-uid, PID-matching socket peer is corroboration an unlinked
/// pidfile cannot erase. Linux-only because no other platform's peer-PID
/// call reports a uid, and no new macOS-only surface may be added from this
/// Linux tree.
#[cfg(target_os = "linux")]
pub fn unix_socket_peer_cred(stream: &std::os::unix::net::UnixStream) -> Option<(i32, u32)> {
    use std::os::unix::io::AsRawFd;
    #[repr(C)]
    struct UCred {
        pid: libc::pid_t,
        uid: libc::uid_t,
        gid: libc::gid_t,
    }
    let mut cred = UCred {
        pid: -1,
        uid: 0,
        gid: 0,
    };
    let mut len = std::mem::size_of::<UCred>() as libc::socklen_t;
    let rc = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            &mut cred as *mut UCred as *mut libc::c_void,
            &mut len,
        )
    };
    (rc == 0 && cred.pid > 0).then_some((cred.pid, cred.uid))
}

/// macOS equivalent of Linux `SO_PEERCRED` — XNU's `LOCAL_PEERPID`.
#[cfg(target_os = "macos")]
pub fn unix_socket_peer_pid(stream: &std::os::unix::net::UnixStream) -> Option<i32> {
    use std::os::unix::io::AsRawFd;
    const SOL_LOCAL: libc::c_int = 0;
    const LOCAL_PEERPID: libc::c_int = 0x002;
    let mut pid: libc::pid_t = -1;
    let mut len = std::mem::size_of::<libc::pid_t>() as libc::socklen_t;
    let rc = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            SOL_LOCAL,
            LOCAL_PEERPID,
            &mut pid as *mut libc::pid_t as *mut libc::c_void,
            &mut len,
        )
    };
    (rc == 0 && pid > 0).then_some(pid)
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub fn unix_socket_peer_pid(_stream: &std::os::unix::net::UnixStream) -> Option<i32> {
    None
}

fn persistent_state_root() -> PathBuf {
    // Honour an explicitly-set $XDG_STATE_HOME on EVERY platform, mirroring
    // what `runtime_dir` already does with $XDG_RUNTIME_DIR a few hundred
    // lines up. `dirs::state_dir()` returns the variable on Linux but `None`
    // on macOS, which has no XDG state concept, so relying on it alone meant
    // the variable was silently ignored there.
    //
    // That inconsistency was not only a portability wart: the daemon GC tests
    // set $XDG_STATE_HOME to a tempdir and seed instance directories under it,
    // so on macOS they wrote into the developer's REAL
    // ~/.local/state/nestweaver/ while asserting against the tempdir. Seven
    // tests failed for that reason, and the fixtures they leaked
    // (`abcdabcd`, `aaaaaaaa`, `ffffffff`, ...) accumulated in the user's
    // state directory — the same directory nw-129 tracks for leaks (nw-194).
    if let Some(xdg) = std::env::var_os("XDG_STATE_HOME").filter(|value| !value.is_empty()) {
        return PathBuf::from(xdg).join("nestweaver");
    }
    dirs::state_dir()
        .unwrap_or_else(|| {
            dirs::home_dir()
                .unwrap_or_else(|| PathBuf::from("/tmp"))
                .join(".local/state")
        })
        .join("nestweaver")
}

/// Private state directory for one database's persistent startup intent.
pub fn last_successful_config_dir(db_path: &Path) -> PathBuf {
    persistent_state_root()
        .join("config-intent")
        .join(database_path_fingerprint(db_path))
}

/// Path to the daemon-owned persistent startup-intent record.
pub fn last_successful_config_path(db_path: &Path) -> PathBuf {
    last_successful_config_dir(db_path).join(LAST_SUCCESSFUL_CONFIG_FILE)
}

/// Keep pending local indexing requests across daemon restarts. This state
/// sits outside both the graph backup namespace and the per-process dirs
/// that temp-daemon shutdown retires.
pub(crate) fn local_index_queue_path(db_path: &Path) -> std::io::Result<PathBuf> {
    let root = persistent_state_root().join("local-reindex");
    secure_persistent_config_dir(&root)?;
    let directory = root.join(database_path_fingerprint(db_path));
    secure_persistent_config_dir(&directory)?;
    Ok(directory.join("queue.sqlite"))
}

#[cfg(unix)]
fn verify_persistent_config_dir_for_owner(dir: &Path, expected_uid: u32) -> std::io::Result<()> {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    let metadata = std::fs::symlink_metadata(dir)?;
    if !metadata.file_type().is_dir() || metadata.file_type().is_symlink() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            format!(
                "persistent config state path {} is not a real directory",
                dir.display()
            ),
        ));
    }
    if metadata.uid() != expected_uid {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            format!(
                "persistent config state directory {} is owned by uid {} (expected {})",
                dir.display(),
                metadata.uid(),
                expected_uid
            ),
        ));
    }
    let mode = metadata.permissions().mode() & 0o777;
    if mode != 0o700 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            format!(
                "persistent config state directory {} has unsafe mode {mode:04o} (expected 0700)",
                dir.display()
            ),
        ));
    }
    Ok(())
}

fn secure_persistent_config_dir(dir: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};

        match std::fs::symlink_metadata(dir) {
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                std::fs::create_dir_all(dir)?;
            }
            Err(error) => return Err(error),
        }
        let metadata = std::fs::symlink_metadata(dir)?;
        let expected_uid = unsafe { libc::geteuid() };
        if metadata.file_type().is_dir()
            && !metadata.file_type().is_symlink()
            && metadata.uid() == expected_uid
            && metadata.permissions().mode() & 0o777 != 0o700
        {
            std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
        }
        verify_persistent_config_dir_for_owner(dir, expected_uid)
    }
    #[cfg(not(unix))]
    {
        std::fs::create_dir_all(dir)
    }
}

#[cfg(unix)]
fn verify_effective_config_runtime_dir_for_owner(
    dir: &Path,
    expected_uid: u32,
) -> std::io::Result<()> {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    let metadata = std::fs::symlink_metadata(dir)?;
    if !metadata.file_type().is_dir() || metadata.file_type().is_symlink() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            format!(
                "effective-config runtime path {} is not a real directory",
                dir.display()
            ),
        ));
    }
    if metadata.uid() != expected_uid {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            format!(
                "effective-config runtime directory {} is owned by uid {} (expected {})",
                dir.display(),
                metadata.uid(),
                expected_uid
            ),
        ));
    }
    let mode = metadata.permissions().mode() & 0o777;
    if mode & 0o077 != 0 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            format!(
                "effective-config runtime directory {} has unsafe mode {mode:04o}",
                dir.display()
            ),
        ));
    }
    Ok(())
}

#[cfg(unix)]
fn secure_effective_config_runtime_dir_for_owner(
    dir: &Path,
    expected_uid: u32,
) -> std::io::Result<()> {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    match std::fs::symlink_metadata(dir) {
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            std::fs::create_dir_all(dir)?;
        }
        Err(error) => return Err(error),
    }
    let metadata = std::fs::symlink_metadata(dir)?;
    if metadata.file_type().is_dir()
        && !metadata.file_type().is_symlink()
        && metadata.uid() == expected_uid
        && metadata.permissions().mode() & 0o777 != 0o700
    {
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    }
    verify_effective_config_runtime_dir_for_owner(dir, expected_uid)
}

fn secure_effective_config_runtime_dir(dir: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        secure_effective_config_runtime_dir_for_owner(dir, unsafe { libc::geteuid() })
    }
    #[cfg(not(unix))]
    {
        std::fs::create_dir_all(dir)
    }
}

/// Atomically publish a live effective-config binding beside the pidfile.
///
/// The temporary file is created in the same directory, synced, and renamed
/// over the destination so readers observe either the complete old record or
/// the complete new record. On Unix the record is explicitly mode 0600.
pub fn write_effective_config_binding(
    instance_id: &str,
    binding: &EffectiveConfigBinding,
) -> Result<(), EffectiveConfigBindingError> {
    let path = effective_config_binding_path(instance_id);
    let bytes = serde_json::to_vec_pretty(binding).map_err(|source| {
        EffectiveConfigBindingError::Serialize {
            path: path.clone(),
            source,
        }
    })?;
    let parent = path
        .parent()
        .expect("effective-config binding path always has a runtime directory");
    secure_effective_config_runtime_dir(parent).map_err(|source| {
        EffectiveConfigBindingError::Write {
            path: path.clone(),
            source,
        }
    })?;

    let (temp_path, mut file) = loop {
        let sequence =
            EFFECTIVE_CONFIG_TEMP_SEQUENCE.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let candidate = effective_config_temp_path(parent, sequence);
        let mut options = std::fs::OpenOptions::new();
        options.create_new(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        match options.open(&candidate) {
            Ok(file) => break (candidate, file),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(source) => {
                return Err(EffectiveConfigBindingError::Write { path, source });
            }
        }
    };
    let mut published = false;
    let write_result = (|| -> std::io::Result<()> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
        }
        use std::io::Write;
        file.write_all(&bytes)?;
        file.sync_all()?;
        std::fs::rename(&temp_path, &path)?;
        published = true;
        // Persist the directory entry. If this fails, publication failed even
        // though rename made the file visible, so the error path unlinks it.
        std::fs::File::open(parent)?.sync_all()?;
        Ok(())
    })();
    if let Err(source) = write_result {
        let _ = std::fs::remove_file(if published { &path } else { &temp_path });
        return Err(EffectiveConfigBindingError::Write { path, source });
    }
    Ok(())
}

/// Read and validate the schema version of an instance's live binding.
pub fn read_effective_config_binding(
    instance_id: &str,
) -> Result<EffectiveConfigBinding, EffectiveConfigBindingError> {
    read_effective_config_binding_at(&effective_config_binding_path(instance_id))
}

fn read_effective_config_binding_at(
    path: &Path,
) -> Result<EffectiveConfigBinding, EffectiveConfigBindingError> {
    let path = path.to_path_buf();
    #[cfg(unix)]
    {
        let parent = path
            .parent()
            .expect("effective-config binding path always has a runtime directory");
        if let Err(error) =
            verify_effective_config_runtime_dir_for_owner(parent, unsafe { libc::geteuid() })
        {
            if error.kind() == std::io::ErrorKind::NotFound {
                return Err(EffectiveConfigBindingError::Absent { path });
            }
            return Err(EffectiveConfigBindingError::Unsafe {
                path,
                reason: error.to_string(),
            });
        }
    }
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW);
    }
    let file = match options.open(&path) {
        Ok(file) => file,
        Err(source) if source.kind() == std::io::ErrorKind::NotFound => {
            return Err(EffectiveConfigBindingError::Absent { path });
        }
        #[cfg(unix)]
        Err(source) if source.raw_os_error() == Some(libc::ELOOP) => {
            return Err(EffectiveConfigBindingError::Unsafe {
                path,
                reason: "symbolic links are not accepted".to_string(),
            });
        }
        Err(source) => {
            return Err(EffectiveConfigBindingError::Read { path, source });
        }
    };
    let metadata = file
        .metadata()
        .map_err(|source| EffectiveConfigBindingError::Read {
            path: path.clone(),
            source,
        })?;
    if !metadata.file_type().is_file() {
        return Err(EffectiveConfigBindingError::Unsafe {
            path,
            reason: "record is not a regular file".to_string(),
        });
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let owner = metadata.uid();
        let expected_owner = unsafe { libc::geteuid() };
        if owner != expected_owner {
            return Err(EffectiveConfigBindingError::Unsafe {
                path,
                reason: format!("owned by uid {owner}, expected uid {expected_owner}"),
            });
        }
        let mode = metadata.permissions().mode() & 0o777;
        if mode & 0o077 != 0 {
            return Err(EffectiveConfigBindingError::Unsafe {
                path,
                reason: format!("mode {mode:04o} grants group or other access"),
            });
        }
    }
    if metadata.len() > EFFECTIVE_CONFIG_BINDING_MAX_BYTES {
        return Err(EffectiveConfigBindingError::TooLarge {
            path,
            size: metadata.len(),
            max: EFFECTIVE_CONFIG_BINDING_MAX_BYTES,
        });
    }
    use std::io::Read;
    let mut bytes = Vec::with_capacity(metadata.len() as usize);
    file.take(EFFECTIVE_CONFIG_BINDING_MAX_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|source| EffectiveConfigBindingError::Read {
            path: path.clone(),
            source,
        })?;
    if bytes.len() as u64 > EFFECTIVE_CONFIG_BINDING_MAX_BYTES {
        return Err(EffectiveConfigBindingError::TooLarge {
            path,
            size: bytes.len() as u64,
            max: EFFECTIVE_CONFIG_BINDING_MAX_BYTES,
        });
    }
    let binding: EffectiveConfigBinding =
        serde_json::from_slice(&bytes).map_err(|source| EffectiveConfigBindingError::Corrupt {
            path: path.clone(),
            source,
        })?;
    if binding.version != EFFECTIVE_CONFIG_BINDING_VERSION {
        return Err(EffectiveConfigBindingError::UnsupportedVersion {
            path,
            found: binding.version,
            supported: EFFECTIVE_CONFIG_BINDING_VERSION,
        });
    }
    Ok(binding)
}

/// Read a binding and require its integer PID to match a daemon identity the
/// caller has already verified — through the held pidfile flock, or through
/// kernel socket peer credentials when the pidfile was unlinked under a live
/// daemon. This helper does not itself prove process liveness or ownership;
/// PID equality alone is vulnerable to stale files and PID reuse.
pub fn read_effective_config_binding_for_verified_pid(
    instance_id: &str,
    expected_pid: u32,
) -> Result<EffectiveConfigBinding, EffectiveConfigBindingError> {
    let caller_path = effective_config_binding_path(instance_id);
    match read_effective_config_binding(instance_id) {
        Ok(binding) if binding.pid == expected_pid => Ok(binding),
        // A record in the caller's runtime dir for a different process does
        // not describe the PID the caller already verified. When that dir is
        // not the one the daemon bound, an alternate binding may still match.
        Ok(binding) => match read_alternate_binding_for_verified_pid(
            instance_id,
            expected_pid,
            caller_path.clone(),
        ) {
            Ok(supervised) => Ok(supervised),
            Err(_) => Err(EffectiveConfigBindingError::PidMismatch {
                path: caller_path,
                expected: expected_pid,
                found: binding.pid,
            }),
        },
        // The caller's runtime dir has no binding. A supervised daemon writes
        // its binding beside the socket it actually bound, which may differ
        // from the caller's XDG_RUNTIME_DIR. Accept it only when its PID is
        // the one the caller already verified — a stale file for a different
        // process stays Absent rather than becoming a PidMismatch.
        Err(EffectiveConfigBindingError::Absent { path }) => {
            read_alternate_binding_for_verified_pid(instance_id, expected_pid, path)
        }
        // `daemon start` creates the caller's runtime dir (mode follows the
        // umask, often 0755) before it knows a supervised daemon is already
        // healthy. That manufactured directory is Unsafe, not Absent, and
        // used to hide the supervised binding. Trust an alternate record when
        // it matches the verified PID; if it does not, keep the Unsafe error.
        // Same-path lookups never substitute, so a loose real runtime
        // directory still fails closed.
        Err(error @ EffectiveConfigBindingError::Unsafe { .. }) => {
            match read_alternate_binding_for_verified_pid(instance_id, expected_pid, caller_path) {
                Ok(supervised) => Ok(supervised),
                Err(_) => Err(error),
            }
        }
        Err(error) => Err(error),
    }
}

fn read_alternate_binding_for_verified_pid(
    instance_id: &str,
    expected_pid: u32,
    absent: PathBuf,
) -> Result<EffectiveConfigBinding, EffectiveConfigBindingError> {
    let caller_path = effective_config_binding_path(instance_id);
    for dir in nestweaver_schema::runtime_paths::runtime_candidate_dirs(instance_id) {
        let alt = dir.join(EFFECTIVE_CONFIG_BINDING_FILE);
        if alt != caller_path
            && let Ok(binding) = read_effective_config_binding_at(&alt)
            && binding.pid == expected_pid
        {
            return Ok(binding);
        }
    }
    Err(EffectiveConfigBindingError::Absent { path: absent })
}

/// Remove an instance's live binding. Absence is already the desired state.
pub fn remove_effective_config_binding(instance_id: &str) -> std::io::Result<()> {
    match std::fs::remove_file(effective_config_binding_path(instance_id)) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

/// Atomically publish the configured path that most recently reached daemon
/// readiness for this database.
pub fn write_last_successful_config(
    db_path: &Path,
    config_path: &Path,
) -> Result<LastSuccessfulConfig, LastSuccessfulConfigError> {
    let path = last_successful_config_path(db_path);
    let record = LastSuccessfulConfig::new(db_path, config_path)?;
    let bytes = serde_json::to_vec_pretty(&record).map_err(|source| {
        LastSuccessfulConfigError::Serialize {
            path: path.clone(),
            source,
        }
    })?;
    let parent = path
        .parent()
        .expect("last-successful-config path always has a state directory");
    secure_persistent_config_dir(parent).map_err(|source| LastSuccessfulConfigError::Write {
        path: path.clone(),
        source,
    })?;

    let (temp_path, mut file, sequence) = loop {
        let sequence =
            LAST_SUCCESSFUL_CONFIG_TEMP_SEQUENCE.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let candidate = last_successful_config_temp_path(parent, sequence);
        let mut options = std::fs::OpenOptions::new();
        options.create_new(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        match options.open(&candidate) {
            Ok(file) => break (candidate, file, sequence),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(source) => return Err(LastSuccessfulConfigError::Write { path, source }),
        }
    };

    // Preserve the previous durable inode across any post-rename publication
    // error. A hard-link backup is local to this private directory and avoids
    // copying or parsing the old contents, so even a corrupt-but-safe record
    // can be replaced explicitly without losing the last known bytes if the
    // new directory entry cannot be synced.
    let backup_path = match std::fs::symlink_metadata(&path) {
        Ok(metadata) => {
            if !metadata.file_type().is_file() || metadata.file_type().is_symlink() {
                let _ = std::fs::remove_file(&temp_path);
                return Err(LastSuccessfulConfigError::Unsafe {
                    path,
                    reason: "existing record is not a regular non-symlink file".to_string(),
                });
            }
            #[cfg(unix)]
            {
                use std::os::unix::fs::{MetadataExt, PermissionsExt};
                let expected_owner = unsafe { libc::geteuid() };
                let mode = metadata.permissions().mode() & 0o777;
                if metadata.uid() != expected_owner || mode != 0o600 {
                    let _ = std::fs::remove_file(&temp_path);
                    return Err(LastSuccessfulConfigError::Unsafe {
                        path,
                        reason: format!(
                            "existing record owner/mode is unsafe (uid {}, mode {mode:04o})",
                            metadata.uid()
                        ),
                    });
                }
            }
            let backup = last_successful_config_backup_path(parent, sequence);
            let link_result = match std::fs::hard_link(&path, &backup) {
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                    // A process can die after restoring/publishing the
                    // authoritative destination but before removing its
                    // private backup. The destination is authoritative here;
                    // discard only this colliding internal artifact and retry.
                    std::fs::remove_file(&backup).and_then(|()| std::fs::hard_link(&path, &backup))
                }
                result => result,
            };
            if let Err(source) = link_result {
                let _ = std::fs::remove_file(&temp_path);
                return Err(LastSuccessfulConfigError::Write {
                    path: path.clone(),
                    source,
                });
            }
            Some(backup)
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(source) => {
            let _ = std::fs::remove_file(&temp_path);
            return Err(LastSuccessfulConfigError::Read { path, source });
        }
    };

    let mut published = false;
    let write_result = (|| -> std::io::Result<()> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
        }
        use std::io::Write;
        file.write_all(&bytes)?;
        file.sync_all()?;
        std::fs::rename(&temp_path, &path)?;
        published = true;
        std::fs::File::open(parent)?.sync_all()?;
        Ok(())
    })();
    if let Err(source) = write_result {
        if published {
            let _ = std::fs::remove_file(&path);
            if let Some(backup) = &backup_path {
                let _ = std::fs::rename(backup, &path);
                let _ = std::fs::File::open(parent).and_then(|directory| directory.sync_all());
            }
        } else {
            let _ = std::fs::remove_file(&temp_path);
        }
        return Err(LastSuccessfulConfigError::Write { path, source });
    }
    if let Some(backup) = backup_path {
        let _ = std::fs::remove_file(backup);
        let _ = std::fs::File::open(parent).and_then(|directory| directory.sync_all());
    }
    Ok(record)
}

/// Read and fully validate the persistent startup intent for `db_path`.
pub fn read_last_successful_config(
    db_path: &Path,
) -> Result<LastSuccessfulConfig, LastSuccessfulConfigError> {
    let path = last_successful_config_path(db_path);
    let parent = path
        .parent()
        .expect("last-successful-config path always has a state directory");
    #[cfg(unix)]
    if let Err(error) = verify_persistent_config_dir_for_owner(parent, unsafe { libc::geteuid() }) {
        if error.kind() == std::io::ErrorKind::NotFound {
            return Err(LastSuccessfulConfigError::Absent { path });
        }
        return Err(LastSuccessfulConfigError::Unsafe {
            path,
            reason: error.to_string(),
        });
    }

    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW);
    }
    let file = match options.open(&path) {
        Ok(file) => file,
        Err(source) if source.kind() == std::io::ErrorKind::NotFound => {
            return Err(LastSuccessfulConfigError::Absent { path });
        }
        #[cfg(unix)]
        Err(source) if source.raw_os_error() == Some(libc::ELOOP) => {
            return Err(LastSuccessfulConfigError::Unsafe {
                path,
                reason: "symbolic links are not accepted".to_string(),
            });
        }
        Err(source) => return Err(LastSuccessfulConfigError::Read { path, source }),
    };
    let metadata = file
        .metadata()
        .map_err(|source| LastSuccessfulConfigError::Read {
            path: path.clone(),
            source,
        })?;
    if !metadata.file_type().is_file() {
        return Err(LastSuccessfulConfigError::Unsafe {
            path,
            reason: "record is not a regular file".to_string(),
        });
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let owner = metadata.uid();
        let expected_owner = unsafe { libc::geteuid() };
        if owner != expected_owner {
            return Err(LastSuccessfulConfigError::Unsafe {
                path,
                reason: format!("owned by uid {owner}, expected uid {expected_owner}"),
            });
        }
        let mode = metadata.permissions().mode() & 0o777;
        if mode != 0o600 {
            return Err(LastSuccessfulConfigError::Unsafe {
                path,
                reason: format!("mode {mode:04o}, expected 0600"),
            });
        }
    }
    if metadata.len() > LAST_SUCCESSFUL_CONFIG_MAX_BYTES {
        return Err(LastSuccessfulConfigError::TooLarge {
            path,
            size: metadata.len(),
            max: LAST_SUCCESSFUL_CONFIG_MAX_BYTES,
        });
    }
    use std::io::Read;
    let mut bytes = Vec::with_capacity(metadata.len() as usize);
    file.take(LAST_SUCCESSFUL_CONFIG_MAX_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|source| LastSuccessfulConfigError::Read {
            path: path.clone(),
            source,
        })?;
    if bytes.len() as u64 > LAST_SUCCESSFUL_CONFIG_MAX_BYTES {
        return Err(LastSuccessfulConfigError::TooLarge {
            path,
            size: bytes.len() as u64,
            max: LAST_SUCCESSFUL_CONFIG_MAX_BYTES,
        });
    }
    let record: LastSuccessfulConfig =
        serde_json::from_slice(&bytes).map_err(|source| LastSuccessfulConfigError::Corrupt {
            path: path.clone(),
            source,
        })?;
    if record.version != LAST_SUCCESSFUL_CONFIG_VERSION {
        return Err(LastSuccessfulConfigError::UnsupportedVersion {
            path,
            found: record.version,
            supported: LAST_SUCCESSFUL_CONFIG_VERSION,
        });
    }
    let expected = database_path_fingerprint(db_path);
    if record.database_fingerprint != expected {
        return Err(LastSuccessfulConfigError::FingerprintMismatch {
            path,
            expected,
            found: record.database_fingerprint,
        });
    }
    if record.config_path.is_empty() || !Path::new(&record.config_path).is_absolute() {
        return Err(LastSuccessfulConfigError::Unsafe {
            path,
            reason: "config path must be a non-empty absolute path".to_string(),
        });
    }
    Ok(record)
}

/// Clear persistent configured intent after a manual default start has become
/// healthy and its live default provenance has been attested.
pub fn remove_last_successful_config(db_path: &Path) -> Result<(), LastSuccessfulConfigError> {
    let path = last_successful_config_path(db_path);
    let parent = path
        .parent()
        .expect("last-successful-config path always has a state directory");
    #[cfg(unix)]
    if let Err(error) = verify_persistent_config_dir_for_owner(parent, unsafe { libc::geteuid() }) {
        if error.kind() == std::io::ErrorKind::NotFound {
            return Ok(());
        }
        return Err(LastSuccessfulConfigError::Unsafe {
            path,
            reason: error.to_string(),
        });
    }
    match std::fs::remove_file(&path) {
        Ok(()) => std::fs::File::open(parent)
            .and_then(|directory| directory.sync_all())
            .map_err(|source| LastSuccessfulConfigError::Write { path, source }),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(source) => Err(LastSuccessfulConfigError::Write { path, source }),
    }
}

/// Directory for daemon log files.
pub fn log_dir(instance_id: &str) -> PathBuf {
    persistent_state_root().join(instance_id)
}

/// Path to the daemon log file.
pub fn log_path(instance_id: &str) -> PathBuf {
    log_dir(instance_id).join("daemon.log")
}

/// Tell the crash-disclosure funnel which daemon this CLIENT process talks to,
/// so a connection that breaks mid-request can be checked against that daemon's
/// crash record instead of being reported as a bare transport error. The record
/// lives beside the daemon log; see `nestweaver_store::daemon_exit`.
pub fn watch_daemon_exit_as_client(db_path: &Path) {
    let instance_id = instance_id_from_db_path(db_path);
    nestweaver_store::daemon_exit::watch_as_client(db_path, &log_dir(&instance_id));
}

/// Record that the daemon for `instance_id` is about to be killed on purpose,
/// so the next daemon does not report it as an unexpected exit.
pub fn note_deliberate_daemon_kill(instance_id: &str) {
    nestweaver_store::daemon_exit::note_deliberate_kill(&log_dir(instance_id));
}

/// Operator-facing pointer to where daemon diagnostics actually live.
///
/// Two writers put daemon output in [`log_dir`], and they do NOT overlap:
/// launchd redirects the process's stderr to the undated `daemon.log`, while
/// the tracing subscriber uses a daily rolling appender that writes structured
/// records to `daemon.log.<YYYY-MM-DD>`. Boot timing, and every
/// `tracing::error!` emitted by a failing startup, land only in the dated file.
///
/// Pointing a stuck operator at `log_path` alone therefore names the one file
/// guaranteed not to hold the tracing error they are looking for, which is the
/// dead end this hint exists to avoid.
pub fn log_hint(instance_id: &str) -> String {
    log_hint_for_dir(&log_dir(instance_id))
}

/// Same wording as [`log_hint`], for a directory the caller already resolved.
///
/// Status uses this when the accepting socket is the launchd socket: that
/// job's stderr was baked into the state dir at install time, while
/// [`log_dir`] follows the caller's `XDG_STATE_HOME`.
pub fn log_hint_for_dir(dir: &Path) -> String {
    format!(
        "{} — `daemon.log` is stderr; `daemon.log.<date>` has the structured \
         boot timing and errors",
        dir.display()
    )
}

/// True if `db_path` lives under a temporary directory (`/tmp`, `/private/tmp`,
/// `/var/folders`, or `$TMPDIR`). Daemons for temp DBs are ephemeral (tests,
/// throwaway repros): they must never receive a persistent launchd agent, and
/// their state directories are always reclaimable.
///
/// The test is made on the database's canonical path (`canonical_db_path`:
/// absolute, symlinks resolved through the deepest existing ancestor) against
/// canonicalized temp roots, so every spelling of one database — relative,
/// `..`, or through a symlink into or out of a temp root — gets one kind of
/// supervisor (nw-729).
///
/// Lives here rather than in `launchd` because the predicate is not
/// launchd-specific and `launchd` is macOS-gated, while state directories
/// accumulate on every platform.
pub fn is_temp_db_path(db_path: &Path) -> bool {
    under_temp_root(&canonical_db_path(db_path))
}

/// `db_path` made absolute against `cwd` (when relative and `cwd` is known),
/// with `.`/`..` folded lexically. No filesystem access.
fn lexically_absolute(db_path: &Path, cwd: Option<&Path>) -> PathBuf {
    use std::path::Component;
    let joined = match cwd {
        Some(cwd) if db_path.is_relative() => cwd.join(db_path),
        _ => db_path.to_path_buf(),
    };
    let mut resolved = PathBuf::new();
    for component in joined.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                resolved.pop();
            }
            other => resolved.push(other),
        }
    }
    resolved
}

/// [`is_temp_db_path`] for a path READ BACK from a launch agent or a boot log
/// rather than typed by the caller. Such a record is judged as written: this
/// process's working directory has nothing to do with where that daemon ran,
/// and gc reaps temp records without a liveness probe, so resolving a relative
/// record against wherever `daemon gc` happens to be invoked could reap a
/// live instance.
pub fn is_recorded_temp_db_path(db_path: &Path) -> bool {
    if db_path.is_absolute() {
        // The same canonical test `daemon start` applied when it chose the
        // supervisor, so gc and start agree about one database.
        is_temp_db_path(db_path)
    } else {
        is_temp_db_path_from(db_path, None)
    }
}

/// [`is_temp_db_path`] with the working directory supplied, so the relative
/// spellings can be tested without changing the process's own.
///
/// The path is made absolute against `cwd` and its `.`/`..` components are
/// folded before the prefix test (nw-729): supervision is chosen from this
/// answer, so two spellings of one database must not get two answers. The
/// folding is lexical — no filesystem access, and symlinks are not followed —
/// so a path that does not exist yet classifies the same as one that does.
fn is_temp_db_path_from(db_path: &Path, cwd: Option<&Path>) -> bool {
    under_temp_root(&lexically_absolute(db_path, cwd))
}

/// Whether `path` is under a temp root. Each root is matched both as spelled
/// and canonicalized, so a canonical database path matches `/tmp` on macOS
/// (`/private/tmp`) and a `$TMPDIR` that is itself a symlink.
fn under_temp_root(path: &Path) -> bool {
    let mut bases: Vec<PathBuf> = vec![
        PathBuf::from("/tmp"),
        PathBuf::from("/private/tmp"),
        PathBuf::from("/var/folders"),
        PathBuf::from("/private/var/folders"),
    ];
    // An empty or relative TMPDIR is not a root: `starts_with("")` is true of
    // every path, which would classify every database as temporary.
    if let Some(t) = std::env::var_os("TMPDIR").map(PathBuf::from)
        && t.is_absolute()
    {
        bases.push(t);
    }
    let canonical: Vec<PathBuf> = bases
        .iter()
        .filter_map(|base| std::fs::canonicalize(base).ok())
        .collect();
    bases.extend(canonical);
    bases.iter().any(|base| path.starts_with(base))
}

/// Is the database `db_path` names still there?
///
/// `Path::exists` is the wrong question for a published brain. Its graph lives
/// in `<anchor>.publications/slots/<uuid>/graph.lbug`, `CURRENT` selects it, and
/// nothing is ever written at the logical anchor itself. Asking only whether
/// the anchor exists made `daemon gc` report a healthy production daemon as
/// "database is gone" and treat its launch agent as an orphan (nw-781).
///
/// A `CURRENT` beside the anchor counts as present whether or not it resolves:
/// this answer decides what gc may REMOVE and whether a preflight looks any
/// further, so everything it cannot interpret has to read as "keep" and
/// "look". It is not a diagnosis — a caller that must tell a healthy selector
/// from a broken one resolves `CURRENT` itself. It follows that a plist still naming a slot a later
/// publication pruned is present too.
pub fn database_present(db_path: &Path) -> bool {
    if db_path.exists() {
        return true;
    }
    let anchor = nestweaver_engine::publication::instance_anchor_database(db_path);
    let root = nestweaver_engine::publication::default_publication_root(&anchor);
    nestweaver_engine::publication::current_pointer_path(&root)
        .try_exists()
        .unwrap_or(true)
}

/// Evidence about a database whose instance GC may reclaim.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum GcDatabasePresence {
    Present,
    Missing,
    LocationUnavailable,
}

pub(crate) const GC_DATABASE_LOCATION_UNAVAILABLE_REASON: &str =
    "database location unavailable (volume may be unmounted)";

pub(crate) fn gc_database_presence(db_path: &Path) -> GcDatabasePresence {
    use nestweaver_engine::publication::{
        current_pointer_path, default_publication_root, instance_anchor_database,
    };
    use std::io::ErrorKind;

    let anchor = instance_anchor_database(db_path);
    let root = default_publication_root(&anchor);
    let current = current_pointer_path(&root);
    let separate_anchor = (db_path != anchor.as_path()).then_some(anchor.as_path());
    let mut unavailable = false;
    for path in [db_path, current.as_path()]
        .into_iter()
        .chain(separate_anchor)
    {
        match std::fs::symlink_metadata(path) {
            Ok(_) => return GcDatabasePresence::Present,
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(_) => unavailable = true,
        }
    }
    if unavailable {
        return GcDatabasePresence::LocationUnavailable;
    }

    // An absent publication root is normal for an unpublished database. A
    // dangling publication-root symlink also gives ENOENT for CURRENT, but
    // the publication can be on a temporarily unavailable volume.
    match std::fs::symlink_metadata(&root) {
        Ok(metadata) if metadata.is_dir() => {}
        Ok(metadata)
            if metadata.is_symlink()
                && std::fs::metadata(&root).is_ok_and(|target| target.is_dir()) => {}
        Err(error) if error.kind() == ErrorKind::NotFound => {}
        _ => return GcDatabasePresence::LocationUnavailable,
    }

    // Publication slots can be pruned while the stable anchor's parent is
    // still reachable. Evaluate the parent of that anchor, not of a slot.
    let reachable = anchor.parent().is_some_and(|parent| {
        let parent = if parent.as_os_str().is_empty() {
            Path::new(".")
        } else {
            parent
        };
        std::fs::metadata(parent).is_ok_and(|metadata| metadata.is_dir())
    });
    if reachable {
        GcDatabasePresence::Missing
    } else {
        GcDatabasePresence::LocationUnavailable
    }
}

#[cfg(test)]
/// A scratch directory outside every temp root (the temp-database rule
/// treats `$TMPDIR`, `/tmp` and the macOS temp folders as temporary), so a
/// database inside it counts as a real one. Removed on drop, panic
/// included. Fails rather than skipping when no such location exists.
pub(crate) fn non_temp_gc_scratch() -> tempfile::TempDir {
    let mut bases = vec![PathBuf::from("/var/tmp"), PathBuf::from("/dev/shm")];
    bases.extend(std::env::var_os("HOME").map(PathBuf::from));
    for base in &bases {
        if let Ok(dir) = tempfile::Builder::new()
            .prefix("nw-meta-gc-")
            .tempdir_in(base)
            && !is_recorded_temp_db_path(&dir.path().join("brain.lbug"))
        {
            return dir;
        }
    }
    panic!("no writable scratch location outside the temp roots among {bases:?}");
}

/// Unlink every per-instance directory a TEMP-database daemon created, on its
/// clean shutdown: the runtime dir (socket, pidfile, spawnlock, live binding),
/// the state dir (daemon logs), and the `/tmp` socket-fallback dir when one
/// was used. Temp databases (tests, throwaway repros — see [`is_temp_db_path`])
/// spawn daemons by the thousand and each one used to leave all three behind
/// for `daemon gc` to find; the sweep stays as the backstop for SIGKILLed
/// daemons, but a clean shutdown of an ephemeral daemon should leave nothing
/// to sweep.
///
/// The gate is the same [`is_temp_db_path`] predicate the sweep and launchd
/// use, so the three can never disagree about what is ephemeral. A daemon
/// serving a REAL database returns immediately: its logs and runtime records
/// are operator diagnostics, not litter.
///
/// Two vetoes, both checked inside. First, a held `daemon.spawnlock`: a
/// client mid-respawn (`daemon restart`, autostart) holds the spawnlock
/// across this daemon's shutdown and hands the locked file to the child,
/// which refuses to start when the path it inherited is gone — so a held
/// spawnlock passes every directory to the successor daemon untouched.
/// Second, the residual race the spawnlock cannot cover — and the veto is a
/// PROBE, not a hold, so it cannot close this: a client that acquires the
/// spawnlock in the probe→removal gap hands its child a locked inode whose
/// PATH this removal then deletes, and the child aborts the restart with
/// "inherited parent spawnlock cannot be matched" — the exact client-visible
/// failure the veto exists to prevent, shrunk to a microseconds window. A
/// successor that simply recreates the runtime dir in that window can
/// likewise lose its files — the same race the caller's socket/pidfile
/// unlinks already have. Accepted for the temp-database scope (test
/// daemons), where an unreachable-daemon recovery path exists and a failed
/// autostart is retried.
///
/// Callers must invoke this only on the clean-shutdown path, after the
/// instance's socket and pidfile are unlinked and before the process exits,
/// while the instance flock is still held.
pub fn remove_instance_dirs_for_temp_db(db_path: &Path, instance_id: &str) {
    if !is_temp_db_path(db_path) {
        return;
    }
    let runtime = runtime_dir(instance_id);
    // A client mid-respawn (`daemon restart`, autostart) holds the instance's
    // spawnlock ACROSS this daemon's shutdown and hands the locked file to the
    // child, which refuses to start when the path it inherited is gone.
    // Unlinking the runtime dir under that handshake kills the respawn, so a
    // held spawnlock vetoes every removal below and the dirs pass to the
    // successor daemon instead. (The pre-change restart test caught exactly
    // this: "inherited parent spawnlock cannot be matched".)
    if pidfile_lock_held_at(&runtime.join("daemon.spawnlock")) {
        tracing::info!(
            instance = instance_id,
            "spawnlock held — a client is mid-spawn; leaving the instance dirs \
             for the successor daemon"
        );
        return;
    }
    for dir in [
        runtime,
        socket_fallback_root().join(instance_id),
        log_dir(instance_id),
    ] {
        match std::fs::remove_dir_all(&dir) {
            Ok(()) => {}
            // The fallback dir exists only when the sun_path fallback was
            // used, and on macOS the runtime dir IS the state dir.
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => tracing::warn!(
                dir = %dir.display(),
                error = %error,
                "temp-database shutdown could not remove a directory — daemon gc \
                 remains the backstop"
            ),
        }
    }
}

/// One of the three roots a daemon writes per-instance directories under.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum GcRoot {
    /// `~/.local/state/nestweaver/<instance>` (or `$XDG_STATE_HOME`) — daemon
    /// logs. Also the identification source for every root: the boot line in
    /// `daemon.log` is the only record tying an instance id back to its
    /// database path.
    PersistentState,
    /// `$XDG_RUNTIME_DIR/nestweaver/<instance>` — socket, pidfile, spawnlock,
    /// live config binding. Distinct from the state root only where
    /// `XDG_RUNTIME_DIR` is set; elsewhere [`runtime_dir`] falls back to the
    /// state root and there is no second root to sweep.
    RuntimeDir,
    /// `/tmp/nw-sock-<uid>/<instance>` — sun_path fallback sockets, created
    /// only when the runtime-dir socket path would exceed 104 bytes.
    SocketFallback,
}

/// The roots [`gc_orphaned_daemon_dirs`] sweeps, resolved once so a test can
/// point every one of them at a scratch directory. Sweeping the operator's
/// real roots is `daemon gc`'s job and no test's.
#[derive(Debug, Clone)]
pub struct DaemonGcRoots {
    /// `persistent_state_root()` — daemon logs, and the identification source
    /// (`daemon.log`) for entries found under the other two roots.
    pub state: PathBuf,
    /// The runtime root when it differs from the state root
    /// (`XDG_RUNTIME_DIR` set); `None` where [`runtime_dir`] falls back to
    /// the state root.
    pub runtime: Option<PathBuf>,
    /// `socket_fallback_root()` — the `/tmp/nw-sock-<uid>` tree.
    pub socket_fallback: PathBuf,
}

impl DaemonGcRoots {
    /// Where an instance's pidfile lives: the runtime root when distinct,
    /// else the state root — mirroring [`pidfile_path`].
    fn pidfile_root(&self) -> &Path {
        self.runtime.as_deref().unwrap_or(&self.state)
    }
}

/// Resolve the sweep roots from this process's environment — what the real
/// `daemon gc` runs against.
pub fn daemon_gc_roots() -> DaemonGcRoots {
    let state = persistent_state_root();
    // Mirror runtime_dir()'s semantics exactly, including its UTF-8 `var`
    // (not `var_os`) read: when XDG_RUNTIME_DIR is unset the runtime dir IS
    // the state root. The same collapse applies when it points AT the state
    // root — filter that too, or the same directory is swept under two root
    // labels (the second pass reports NotFound, so nothing is double-deleted,
    // but the roots must still be reported as one).
    let runtime = std::env::var("XDG_RUNTIME_DIR")
        .ok()
        .map(PathBuf::from)
        .or_else(nestweaver_schema::runtime_paths::default_user_runtime_base)
        .map(|base| base.join("nestweaver"))
        .filter(|root| *root != state);
    DaemonGcRoots {
        state,
        runtime,
        socket_fallback: socket_fallback_root(),
    }
}

/// Outcome of a [`gc_orphaned_daemon_dirs`] pass.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct DaemonGcReport {
    /// Instance directories deleted (database gone or under a temp dir), as
    /// (root, instance) pairs — an instance reclaimed from two roots appears
    /// once per root.
    pub removed: Vec<(GcRoot, String)>,
    /// Bytes reclaimed by those deletions.
    pub reclaimed_bytes: u64,
    /// Instances whose database still exists.
    pub kept: Vec<String>,
    /// Instances spared by an ownership or availability check: the
    /// database write lock, unreadable lock state, pidfile flock, spawn
    /// handshake, or a missing database with an unavailable parent. The union of those lists, deduplicated — a healthy
    /// daemon can appear in two of them, because two independent facts are true of
    /// it at once. Sparing applies to EVERY root the instance occupies: a
    /// live daemon's runtime files are never reclaimed.
    pub spared: Vec<String>,
    /// Instances whose database write lock the kernel reports as HELD, with the
    /// holder PID when the platform named one. Proof an `rm -f daemon.pid`
    /// cannot erase, because it lives on the database file itself.
    pub spared_database_write_lock: Vec<(String, Option<i32>)>,
    /// Instances whose database lock state could not be READ. This is not
    /// evidence of ownership; it is a refusal to guess. Reported apart from
    /// [`DaemonGcReport::spared_database_write_lock`] because "a process holds
    /// this database" and "we could not tell" are different facts and must
    /// never share a sentence.
    pub spared_database_unreadable: Vec<String>,
    /// Instances whose pidfile flock is contended. Real evidence in the normal
    /// case, and forgeable by unlinking the pidfile — which is why it is
    /// reported alongside the database answer rather than instead of it.
    pub spared_pidfile_lock: Vec<String>,
    /// Instances with a busy spawn handshake.
    pub spared_spawnlock: Vec<String>,
    /// Instances whose database location cannot be verified, for instance
    /// when the parent directory is missing or inaccessible.
    pub spared_database_location_unavailable: Vec<(String, PathBuf)>,
    /// Instances left alone because their database could not be identified —
    /// in every root they occupy. Not an error: unidentifiable means
    /// undeletable, by design.
    pub unidentified: Vec<String>,
    /// nw-088 leg (1). A LIVE daemon (proven by its pidfile flock, or its
    /// database write lock) whose `--db` path no longer exists on disk — the
    /// state a directly-spawned daemon reaches when its database files are
    /// removed out from under it while the process stays alive.
    ///
    /// This sweep never signals a live process — that is `daemon stop`'s job,
    /// not a directory-hygiene pass's — so an instance in this list is ALSO
    /// in `spared` (and in `spared_pidfile_lock` and/or
    /// `spared_database_write_lock`, whichever the kernel could still prove).
    /// What this list adds is the fact those three could not state: sparing
    /// it forever, with no path back, is not the same as sparing a daemon
    /// that still serves a real database. The remedy is nameable —
    /// `nestweaver daemon --db <path> stop` reclaims it, because `stop`
    /// locates the process by socket/pidfile rather than by re-checking that
    /// the database exists — and reporting it here is what lets an operator
    /// find that remedy instead of reading "spared (pidfile lock held)"
    /// forever with no indication anything is wrong.
    pub spared_daemon_database_gone: Vec<(String, PathBuf)>,
    /// The socket-fallback root was skipped because it is not a real
    /// directory owned by this user — the squat shape
    /// [`secure_fallback_sock_dir`] refuses at daemon startup. A
    /// foreign-owned dir in sticky `/tmp` can be neither repaired nor removed
    /// by us, so the whole root is left for its owner or root to clear.
    pub socket_fallback_root_untrusted: bool,
}

/// Everything known about who still owns a state directory's instance.
///
/// Both facts, always, because they answer different questions and a healthy
/// daemon makes both true at once. An earlier version returned the first
/// evidence it found and stopped: a perfectly healthy daemon with an intact,
/// flocked pidfile was then reported under a heading that said its pidfile
/// evidence was "absent or unreadable", which was simply false in the normal
/// case.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct StateDirOwnership {
    /// What the kernel says about this database's write lock.
    database: DbWriteLock,
    /// Whether the pidfile flock is contended.
    pidfile_lock_held: bool,
}

impl StateDirOwnership {
    /// Anything but "the database is provably free AND nobody holds the
    /// pidfile" means keep the directory. `Unknown` is not ownership, but it is
    /// not permission to delete either.
    fn is_owned(self) -> bool {
        !self.database.is_provably_free() || self.pidfile_lock_held
    }
}

/// Probe both ownership facts for `instance_id`.
///
/// The pidfile flock alone is not an ownership test. A flock lives on an
/// *inode*: an operator's `rm -f daemon.pid` during recovery leaves the live
/// daemon holding a lock on an unlinked inode, and the next `flock` at that
/// path succeeds against no contention at all. That is the exact forgery
/// behind the runtime-ownership incident, and this sweep — which runs in
/// precisely the situations where the pidfile has been disturbed — used to
/// depend on it alone.
///
/// [`db_write_lock`] is the corroboration: it asks the kernel who holds the
/// database file itself, which is the data, so nobody deletes it during
/// recovery. `Unknown` fails closed exactly as it does for the runtime-removal
/// callers.
///
/// Residual, stated rather than hidden: the database probe is by PATH. If the
/// database was renamed or deleted out from under a running daemon (an
/// unmounted volume, a test that removed its temp dir), the probe finds nothing
/// and only the pidfile flock is left to speak. That corner — database path
/// gone AND pidfile removed — remains undetectable here, and costs the instance
/// its logs, not its socket or its life. There is no socket-peer probe:
/// [`socket_path`] creates and logs on the over-long-path fallback, which is
/// not acceptable to run per candidate across thousands of directories.
///
/// Must not be called from a process holding a read-write store open: the probe
/// would fail closed for every candidate (see [`db_write_lock`]) and the sweep
/// would spare everything. `daemon gc` runs in a CLI process that opens no
/// store.
fn state_dir_ownership(pidfile: &Path, db_path: &Path) -> StateDirOwnership {
    StateDirOwnership {
        database: db_write_lock(db_path),
        pidfile_lock_held: pidfile_lock_held_at(pidfile),
    }
}

/// Is a live daemon holding the lock on the pidfile at `pidfile`?
///
/// The daemon takes the pidfile `flock(LOCK_EX)` BEFORE opening the database
/// (`claim_instance_lock` precedes `GraphStore::open_or_create`), and releases
/// it deterministically at the end of `serve()` while the database write lock
/// — held by `Arc<GraphStore>` clones — can outlive it. A held lock therefore
/// correlates with a live daemon only between those two edges: at startup the
/// flock is held before the DB is open, and during shutdown it is released
/// while the write lock is still held. Fails toward `true` (spare) on any
/// error we cannot interpret.
///
/// Corroborating evidence only — see [`state_dir_ownership`] for why this can never
/// be the sole ownership test.
#[cfg(unix)]
pub(crate) fn pidfile_lock_held_at(pidfile: &Path) -> bool {
    probe_pidfile_lock(pidfile).unwrap_or(true)
}

#[cfg(not(unix))]
fn pidfile_lock_held_at(_pidfile: &Path) -> bool {
    true
}

/// What a probe of a pidfile's `flock` established (nw-101b).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PidfileLock {
    /// A running process holds the lock.
    Held,
    /// No process holds the lock, or there is no pidfile.
    Free,
    /// The probe was inconclusive: the pidfile could not be opened or locked
    /// for a reason other than contention, or the platform has no probe.
    Unknown,
}

/// Probe the pidfile's lock without treating an inconclusive probe as either
/// answer. Callers that permit a destructive action must require
/// [`PidfileLock::Free`].
pub fn pidfile_lock_state(pidfile: &Path) -> PidfileLock {
    #[cfg(unix)]
    {
        match probe_pidfile_lock(pidfile) {
            Ok(true) => PidfileLock::Held,
            Ok(false) => PidfileLock::Free,
            Err(_) => PidfileLock::Unknown,
        }
    }
    #[cfg(not(unix))]
    {
        let _ = pidfile;
        PidfileLock::Unknown
    }
}

/// A diagnostic can name a daemon only when the kernel confirms that the
/// exact pidfile is locked. An inconclusive probe is left to the write lease.
pub fn pidfile_has_lock_holder(pidfile: &Path) -> bool {
    matches!(pidfile_lock_state(pidfile), PidfileLock::Held)
}

#[cfg(unix)]
fn probe_pidfile_lock(pidfile: &Path) -> std::io::Result<bool> {
    use std::os::unix::io::AsRawFd;

    let file = match std::fs::File::open(pidfile) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error),
    };
    // SAFETY: the live file owns this descriptor.
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
        // A child may have inherited the open file description during the
        // probe. Release the acquired lock explicitly before closing it.
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_UN) } != 0 {
            return Err(std::io::Error::last_os_error());
        }
        return Ok(false);
    }
    let error = std::io::Error::last_os_error();
    if error.kind() == std::io::ErrorKind::WouldBlock {
        return Ok(true);
    }
    Err(error)
}

/// A daemon instance directory is named by the 8-hex instance id.
///
/// This is the **allowlist** the state sweep is built on. `config-intent/` is a
/// sibling under the same root holding the persisted startup intent, and its
/// own children are 64-hex database fingerprints — so neither that directory
/// nor its contents can ever match this shape. Deleting `config-intent/` is the
/// catastrophic failure here (it has happened once for real, via a hand-written
/// `find … -exec rm -rf`), and structural exclusion is what prevents it. Never
/// replace this with a denylist of known-bad names.
fn is_instance_dir_name(name: &str) -> bool {
    name.len() == 8
        && name
            .bytes()
            .all(|b| b.is_ascii_digit() || b.is_ascii_lowercase() && b <= b'f')
}

/// Recover the database path a daemon instance was serving, from the first line
/// its startup wrote to `daemon.log`:
///
/// ```text
/// [daemon] starting for /path/to/brain.lbug (instance repo-1a2b3c4d)
/// ```
///
/// The instance id is a one-way hash of the database path, so this log line is
/// the only record tying an existing directory back to its database. Returns
/// `None` when the line is absent or unparseable, which makes the directory
/// unidentifiable and therefore undeletable.
/// The database a daemon booted against, read from its log directory.
///
/// The boot line can land in either of TWO files, and `gc` previously read
/// only the first:
///
///   * `daemon.log` — launchd's stderr redirect, present only when the daemon
///     was started from a plist;
///   * `daemon.log.<YYYY-MM-DD>` — the tracing subscriber's daily rolling
///     appender, which every daemon writes.
///
/// A daemon spawned WITHOUT launchd therefore has no undated `daemon.log` at
/// all. On macOS that is every daemon started without a plist, so `gc` could
/// not identify a single one: it reported live daemons as
/// "database not identifiable from daemon.log" and never reached the
/// write-lock ownership check that would have spared them. `log_hint` already
/// documented this two-file split for operators; the sweep just never used it.
///
/// Dated files are tried newest-first, so a long-lived directory resolves from
/// the most recent boot rather than a stale one.
fn db_path_from_log_dir(log_dir: &Path) -> Option<PathBuf> {
    db_path_and_source_from_log_dir(log_dir).map(|(path, _)| path)
}

/// Where a state directory's database was identified from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DbSource {
    /// A bound `daemon.meta.json` (see [`read_daemon_meta`]).
    Meta,
    /// The daemon's boot line in `daemon.log` / `daemon.log.<date>`.
    Log,
}

impl DbSource {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Meta => "meta",
            Self::Log => "log",
        }
    }
}

/// [`db_path_from_log_dir`] that also says which source answered. The bound
/// metadata file is tried first; a missing or invalid one falls back to the
/// log parsers unchanged. Identification only, never deletion authority.
pub(crate) fn db_path_and_source_from_log_dir(log_dir: &Path) -> Option<(PathBuf, DbSource)> {
    if let Some(meta) = read_daemon_meta(log_dir) {
        return Some((meta.db, DbSource::Meta));
    }
    db_path_from_boot_logs(log_dir).map(|path| (path, DbSource::Log))
}

/// File name of the daemon metadata record, inside the instance's state
/// directory (the same directory as `daemon.log`).
pub const DAEMON_META_FILE: &str = "daemon.meta.json";
const DAEMON_META_VERSION: u32 = 1;
/// A real record is a few hundred bytes; anything larger is not ours.
const DAEMON_META_MAX_BYTES: u64 = 4096;

/// Instance-bound record a daemon writes at startup (nw-616) so its database
/// can be named without parsing logs that a SIGKILL or `/dev/null` stdio may
/// have left empty. Identification hint only: nothing here authorises a
/// deletion; `gc` and `prune` still require their own lock, spawnlock,
/// pidfile and emptiness proofs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct DaemonMeta {
    pub version: u32,
    /// Canonical absolute database path.
    pub db: PathBuf,
    /// The state directory name this record belongs to.
    pub instance_id: String,
    pub config: Option<PathBuf>,
    pub idle_timeout_secs: Option<u64>,
    /// Informational; liveness is decided by the lock proofs, not this field.
    pub pid: u32,
    pub written_at: u64,
}

/// Remove the group and other write bits from a state directory this user
/// owns, so the metadata record is usable. Changes nothing when the mode is
/// already right or the directory belongs to someone else. The directory is
/// opened with `O_NOFOLLOW | O_DIRECTORY` and the mode is changed through that
/// handle, so a path swapped for a symlink after the caller's check is
/// refused instead of followed. Returns the `(old, new)` modes when one was
/// applied, and logs that single change.
#[cfg(unix)]
fn tighten_state_directory_mode(state_dir: &Path) -> std::io::Result<Option<(u32, u32)>> {
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
    let handle = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(state_dir)?;
    let directory = handle.metadata()?;
    if directory.uid() != unsafe { libc::geteuid() } {
        return Ok(None);
    }
    let current = directory.mode() & 0o7777;
    let wanted = current & 0o7755;
    if wanted == current {
        return Ok(None);
    }
    // `set_permissions` on an open file is `fchmod` on the handle.
    handle.set_permissions(std::fs::Permissions::from_mode(wanted))?;
    tracing::info!(
        directory = %state_dir.display(),
        from = format_args!("{current:o}"),
        to = format_args!("{wanted:o}"),
        "removed group/other write from the state directory so its metadata record is usable"
    );
    Ok(Some((current, wanted)))
}

/// Atomically (re)write `<state_dir>/daemon.meta.json`: temp file in the same
/// directory (created exclusively, so a planted name or symlink is never
/// followed), mode 0600, fsync, rename over the target, fsync the directory.
/// A path that is not valid UTF-8 cannot be recorded faithfully, so it is an
/// error and the daemon simply has no record (log parsing still applies).
pub(crate) fn write_daemon_meta(
    state_dir: &Path,
    db: &Path,
    config: Option<&Path>,
    idle_timeout: Option<std::time::Duration>,
) -> std::io::Result<()> {
    use std::io::Write;
    let utf8 = |path: &Path| -> std::io::Result<PathBuf> {
        path.to_str().map(PathBuf::from).ok_or_else(|| {
            std::io::Error::other("path is not valid UTF-8; daemon metadata not written")
        })
    };
    let directory = std::fs::symlink_metadata(state_dir)?;
    if !directory.is_dir() {
        return Err(std::io::Error::other("state directory is not a directory"));
    }
    // A daemon started under a group-writable umask (0002) creates its state
    // directory group-writable, which the reader refuses. Tighten it only when
    // it differs from the wanted mode (see `tighten_state_directory_mode`).
    #[cfg(unix)]
    tighten_state_directory_mode(state_dir)?;
    let instance_id = state_dir
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| std::io::Error::other("state directory has no UTF-8 name"))?
        .to_owned();
    let meta = DaemonMeta {
        version: DAEMON_META_VERSION,
        db: utf8(db)?,
        instance_id,
        config: config
            .map(|path| utf8(&std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())))
            .transpose()?,
        idle_timeout_secs: idle_timeout.map(|timeout| timeout.as_secs()),
        pid: std::process::id(),
        written_at: std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|elapsed| elapsed.as_secs())
            .unwrap_or(0),
    };
    let bytes = serde_json::to_vec(&meta).map_err(std::io::Error::other)?;
    let mut builder = tempfile::Builder::new();
    builder.prefix(".daemon.meta.").suffix(".tmp");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        builder.permissions(std::fs::Permissions::from_mode(0o600));
    }
    let mut temp = builder.tempfile_in(state_dir)?;
    temp.write_all(&bytes)?;
    temp.as_file().sync_all()?;
    // rename(2) replaces a symlink at the destination rather than following it.
    temp.persist(state_dir.join(DAEMON_META_FILE))
        .map_err(|failure| failure.error)?;
    nestweaver_store::durable_sidecar::sync_parent_directory_durable(
        &state_dir.join(DAEMON_META_FILE),
    )
}

/// Whether a file or directory with this owner and mode may be trusted as
/// part of the metadata record: owned by the current user and not writable by
/// group or other. A pure function of its inputs so it is testable by value.
#[cfg(unix)]
fn meta_owner_and_mode_trusted(uid: u32, mode: u32, current_uid: u32) -> bool {
    uid == current_uid && mode & 0o022 == 0
}

/// Read and validate `<state_dir>/daemon.meta.json`. `None` for every
/// failure (absent, symlink, not a regular file, foreign owner, group/other
/// writable file or state directory, symlinked state directory, oversized, malformed, wrong version, relative db, or a database
/// that does not hash to this directory's name): the caller then falls back
/// to the logs. Never an error.
pub(crate) fn read_daemon_meta(state_dir: &Path) -> Option<DaemonMeta> {
    use std::io::Read;
    let path = state_dir.join(DAEMON_META_FILE);
    #[cfg(unix)]
    let trusted = |meta: &std::fs::Metadata| -> bool {
        use std::os::unix::fs::MetadataExt;
        meta_owner_and_mode_trusted(meta.uid(), meta.mode(), unsafe { libc::geteuid() })
    };
    #[cfg(not(unix))]
    let trusted = |_: &std::fs::Metadata| -> bool { true };
    // The instance directory itself must be a real directory (not a symlink
    // to somewhere else) that only this user can write to, or anyone who can
    // swap its entries could plant a record. No existing helper fits: the
    // runtime-directory verifiers demand exactly 0700, which would reject a
    // normal 0755 state directory.
    let directory = std::fs::symlink_metadata(state_dir).ok()?;
    if !directory.is_dir() || !trusted(&directory) {
        return None;
    }
    let acceptable = |meta: &std::fs::Metadata| -> bool {
        meta.is_file() && meta.len() <= DAEMON_META_MAX_BYTES && trusted(meta)
    };
    // symlink_metadata first: a symlink is refused before it is ever opened.
    if !acceptable(&std::fs::symlink_metadata(&path).ok()?) {
        return None;
    }
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = options.open(&path).ok()?;
    // Re-check the OPENED file: the path may have been swapped since.
    if !acceptable(&file.metadata().ok()?) {
        return None;
    }
    let mut raw = Vec::new();
    file.take(DAEMON_META_MAX_BYTES + 1)
        .read_to_end(&mut raw)
        .ok()?;
    if raw.len() as u64 > DAEMON_META_MAX_BYTES {
        return None;
    }
    let meta: DaemonMeta = serde_json::from_slice(&raw).ok()?;
    let name = state_dir.file_name()?.to_str()?;
    let bound = meta.version == DAEMON_META_VERSION
        && meta.db.is_absolute()
        && meta.instance_id == name
        && (instance_id_from_db_path(&meta.db) == name
            || legacy_instance_id_from_db_path(&meta.db) == name);
    bound.then_some(meta)
}

fn db_path_from_boot_logs(log_dir: &Path) -> Option<PathBuf> {
    let undated = std::fs::read_to_string(log_dir.join("daemon.log")).unwrap_or_default();
    if let Some(db_path) = db_path_from_daemon_log(&undated) {
        return Some(db_path);
    }
    let mut dated: Vec<PathBuf> = std::fs::read_dir(log_dir)
        .ok()?
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with("daemon.log."))
        })
        .collect();
    // Lexicographic order on `daemon.log.YYYY-MM-DD` is chronological.
    dated.sort();
    dated.iter().rev().find_map(|path| {
        db_path_from_daemon_log(&std::fs::read_to_string(path).unwrap_or_default())
    })
}

/// Extract the database path from a daemon boot line.
///
/// TWO formats exist, because two writers record the boot and they do not
/// share a format:
///
///   * `[daemon] starting for <db> (instance <id>)` — written to stderr, which
///     launchd captures into the undated `daemon.log`;
///   * `<ts> INFO nestweaver_daemon::server: daemon process starting db=<db>
///     instance=<id>` — written by the tracing subscriber into
///     `daemon.log.<date>`.
///
/// Only the first was parsed, so `gc` could not identify a daemon that had no
/// launchd stderr sink — on macOS, every daemon started without a plist. It
/// reported them as unidentified and never reached the write-lock ownership
/// check that spares a LIVE daemon.
///
/// Both formats put the path before a fixed suffix, and a path may itself
/// contain that suffix, so both anchor on the LAST occurrence.
fn db_path_from_daemon_log(log: &str) -> Option<PathBuf> {
    log.lines().find_map(parse_daemon_boot_line)
}

fn parse_daemon_boot_line(line: &str) -> Option<PathBuf> {
    if let Some(rest) = line.strip_prefix("[daemon] starting for ") {
        let end = rest.rfind(" (instance ")?;
        return non_empty_path(&rest[..end]);
    }
    // Tracing form: the fields trail the message, so slice between them.
    let start = line.find("daemon process starting db=")?;
    let rest = &line[start + "daemon process starting db=".len()..];
    let end = rest.rfind(" instance=")?;
    non_empty_path(&rest[..end])
}

fn non_empty_path(path: &str) -> Option<PathBuf> {
    (!path.is_empty()).then(|| PathBuf::from(path))
}

fn directory_size_bytes(dir: &Path) -> u64 {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    entries
        .flatten()
        .map(|entry| match entry.file_type() {
            Ok(file_type) if file_type.is_dir() => directory_size_bytes(&entry.path()),
            Ok(file_type) if file_type.is_file() => {
                entry.metadata().map(|meta| meta.len()).unwrap_or(0)
            }
            _ => 0,
        })
        .sum()
}

/// Gather sweep candidates from one root into `candidates`.
///
/// Shared shape filter for every root: the instance-id allowlist first,
/// before reading anything inside, then `symlink_metadata` — never follow a
/// symlink out of a swept root. A root that was never created is a clean
/// machine, not a failure.
fn collect_gc_candidates(
    root_kind: GcRoot,
    root: &Path,
    candidates: &mut std::collections::BTreeMap<String, Vec<(GcRoot, PathBuf)>>,
) -> std::io::Result<()> {
    let entries = match std::fs::read_dir(root) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        if !is_instance_dir_name(name) {
            continue;
        }
        match std::fs::symlink_metadata(&path) {
            Ok(meta) if meta.file_type().is_dir() => {}
            _ => continue,
        }
        candidates
            .entry(name.to_string())
            .or_default()
            .push((root_kind, path));
    }
    Ok(())
}

/// Gather candidates from the `/tmp` socket-fallback root. Returns `false`
/// when the root is not a real directory owned by `expected_uid`.
///
/// Anyone can create paths in `/tmp`, so this root gets an ownership check
/// BEFORE anything inside it is read — the same judgment
/// [`secure_fallback_sock_dir`] makes at daemon startup. A root owned by
/// another uid is a squat: a sweep must neither trust its contents nor "help"
/// by deleting it (a foreign-owned dir in sticky `/tmp` can be neither
/// repaired nor removed by us), so the whole root is skipped and reported.
///
/// Per entry, only directories owned by `expected_uid` become deletion
/// candidates. Deleting a foreign-owned entry is exactly the over-eager sweep
/// the squatting threat model warns about — and the ownership proof below
/// runs before any deletion regardless, so a live daemon's fallback socket is
/// never reclaimed.
///
/// `expected_uid` is a parameter (like [`secure_fallback_sock_dir`]'s) so the
/// refusal is unit-testable without chown.
#[cfg(unix)]
fn collect_fallback_candidates(
    root: &Path,
    expected_uid: u32,
    candidates: &mut std::collections::BTreeMap<String, Vec<(GcRoot, PathBuf)>>,
) -> std::io::Result<bool> {
    use std::os::unix::fs::MetadataExt;

    let root_meta = match std::fs::symlink_metadata(root) {
        Ok(meta) => meta,
        // No fallback root yet is a clean machine, not a failure.
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(true),
        Err(error) => return Err(error),
    };
    if !root_meta.file_type().is_dir()
        || root_meta.file_type().is_symlink()
        || root_meta.uid() != expected_uid
    {
        tracing::warn!(
            dir = %root.display(),
            owner = root_meta.uid(),
            expected = expected_uid,
            "skipping untrusted /tmp socket fallback root — not a directory owned by \
             this user (the squat shape daemon startup refuses); left for its owner"
        );
        return Ok(false);
    }

    let entries = std::fs::read_dir(root)?;
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        if !is_instance_dir_name(name) {
            continue;
        }
        match std::fs::symlink_metadata(&path) {
            Ok(meta) if meta.file_type().is_dir() && !meta.file_type().is_symlink() => {
                if meta.uid() != expected_uid {
                    tracing::warn!(
                        dir = %path.display(),
                        owner = meta.uid(),
                        expected = expected_uid,
                        "leaving a foreign-owned entry in the socket fallback root \
                         for its owner"
                    );
                    continue;
                }
            }
            _ => continue,
        }
        candidates
            .entry(name.to_string())
            .or_default()
            .push((GcRoot::SocketFallback, path));
    }
    Ok(true)
}

/// Reclaim orphaned per-instance daemon directories under ALL THREE roots a
/// daemon writes: the persistent state root (`~/.local/state/nestweaver`,
/// daemon logs), the runtime root (`$XDG_RUNTIME_DIR/nestweaver` — socket,
/// pidfile, spawnlock, live binding), and the `/tmp/nw-sock-<uid>` socket
/// fallback.
///
/// Each directory is keyed by a hash of `--db` and created whenever a daemon
/// auto-spawns. Because writes are daemon-routed, nearly any write-path test
/// spawns one against its temp database, and nothing removed the directories
/// when that database went away. The state sweep alone left the other two
/// roots to grow without bound: in three days on one machine, 2,695 runtime
/// dirs (1,682 holding a `daemon.spawnlock`) and 264 socket-fallback dirs
/// accumulated beside 1,885 state dirs, while `daemon gc` reported "clean".
///
/// Identification is resolved ONCE per instance, from the state root's
/// `daemon.log`, BEFORE anything is deleted — deleting an instance's state
/// dir first would destroy the only record tying its runtime and fallback
/// dirs back to their database.
///
/// Fail-closed at every step, under every root. A directory is deleted only
/// when its name matches the instance-id shape, its database was positively
/// identified, that database is temporary or missing, and nothing still owns
/// the instance — neither the database write lock nor the pidfile flock (see
/// [`state_dir_ownership`]). Anything unreadable, unparseable, ambiguous, or
/// foreign-owned is kept. A live daemon's files are never reclaimed, in any
/// root.
///
/// Every instance that reaches the ownership test has a database path: one
/// that cannot be resolved from `daemon.log` is reported as `unidentified`
/// and left alone *before* the test runs, so there is no candidate whose
/// deletion rests on an unprobed database.
///
/// GC takes each candidate's spawnlock nonblockingly, then rechecks writer
/// ownership while retaining admission through deletion. The runtime directory
/// is retired by rename LAST, before its contents are removed. New clients can
/// then create a fresh runtime directory; waiters on the retired lock retry
/// after checking its inode against the current pathname. No global lock or
/// wait on a busy spawn is needed. Direct non-cooperating filesystem mutation
/// by the data owner is outside this admission protocol.
pub fn gc_orphaned_daemon_dirs() -> std::io::Result<DaemonGcReport> {
    gc_orphaned_daemon_dirs_filtered(&daemon_gc_roots(), None)
}

/// Sweep orphaned runtime/state for one database's instance only.
///
/// Live ownership still spares that instance. Other instances are left
/// untouched — unlike [`gc_orphaned_daemon_dirs`], which is the global pass.
pub fn gc_orphaned_daemon_dirs_for(db_path: &Path) -> std::io::Result<DaemonGcReport> {
    gc_orphaned_daemon_dirs_filtered(&daemon_gc_roots(), Some(db_path))
}

/// GC admission lasts only as long as this guard. Other descriptors may share
/// its open file description after a fork, so closing the file alone is not
/// enough to release the lock when GC is finished.
#[cfg(unix)]
struct GcSpawnAdmission(std::fs::File);

#[cfg(unix)]
impl Drop for GcSpawnAdmission {
    fn drop(&mut self) {
        use std::os::fd::AsRawFd;
        // SAFETY: the guard owns the locked file and its descriptor is live.
        if unsafe { libc::flock(self.0.as_raw_fd(), libc::LOCK_UN) } != 0 {
            let error = std::io::Error::last_os_error();
            tracing::warn!(%error, "cannot release GC spawn admission");
        }
    }
}

#[cfg(unix)]
fn gc_spawn_admission(runtime: &Path) -> std::io::Result<Option<GcSpawnAdmission>> {
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
    std::fs::create_dir_all(runtime)?;
    if !std::fs::symlink_metadata(runtime)?.is_dir() {
        return Err(std::io::Error::other("runtime is not a directory"));
    }
    let path = runtime.join("daemon.spawnlock");
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&path)?;
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        let error = std::io::Error::last_os_error();
        return if error.kind() == std::io::ErrorKind::WouldBlock {
            Ok(None)
        } else {
            Err(error)
        };
    }
    let admission = GcSpawnAdmission(file);
    let held = admission.0.metadata()?;
    let current = std::fs::symlink_metadata(path)?;
    if !held.is_file()
        || !current.is_file()
        || held.dev() != current.dev()
        || held.ino() != current.ino()
    {
        return Err(std::io::Error::other(
            "spawnlock pathname changed during admission",
        ));
    }
    Ok(Some(admission))
}

/// Detach the admitted runtime namespace atomically. A newly admitted client
/// must never create files inside a directory that GC is recursively deleting.
#[cfg(unix)]
fn retire_gc_runtime(runtime: &Path) -> std::io::Result<()> {
    let parent = runtime
        .parent()
        .ok_or_else(|| std::io::Error::other("runtime has no parent"))?;
    let retired = tempfile::Builder::new()
        .prefix(".gc-retired-")
        .tempdir_in(parent)?;
    std::fs::rename(runtime, retired.path().join("instance"))?;
    let retired_path = retired.path().to_path_buf();
    retired.close().map_err(|error| {
        std::io::Error::other(format!(
            "retired runtime remains at {}: {error}",
            retired_path.display()
        ))
    })
}

/// Registry entry names that may guard `db_path`: every anchor domain keyed
/// by the database's data directory, its publication root, or any slot or
/// operation journal below that root (`<root>/{slots,operations}/<uuid>/…`).
///
/// Pre-v1 registry entries are empty, so this is the only way gc can tell
/// that an old entry still belongs to a live database.
pub fn authority_keys_for_database(db_path: &Path) -> std::collections::HashSet<String> {
    use nestweaver_store::stable_anchor::{ANCHOR_DOMAINS, anchor_key};
    let canonical = |path: &Path| std::fs::canonicalize(path).unwrap_or_else(|_| path.into());
    let base = nestweaver_engine::publication::instance_anchor_database(&canonical(db_path));
    let mut scopes = vec![canonical(db_path), base.clone()];
    scopes.extend(base.parent().map(canonical));
    let root = canonical(&nestweaver_engine::publication::default_publication_root(
        &base,
    ));
    let mut frontier = vec![root];
    for _depth in 0..=3 {
        let mut next = Vec::new();
        for dir in frontier {
            if let Ok(entries) = std::fs::read_dir(&dir) {
                for entry in entries.flatten() {
                    if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                        next.push(entry.path());
                    } else {
                        scopes.push(entry.path());
                    }
                }
            }
            scopes.push(dir);
        }
        frontier = next;
    }
    scopes
        .iter()
        .flat_map(|scope| {
            ANCHOR_DOMAINS
                .iter()
                .map(move |domain| anchor_key(domain, scope))
        })
        .collect()
}

/// Outcome of an authority-registry sweep.
#[derive(Debug)]
pub struct AuthorityGcReport {
    pub registry: PathBuf,
    /// Databases named by daemon boot logs (or `--db`) that still exist.
    pub live_databases: usize,
    pub prune: nestweaver_store::stable_anchor::AuthorityPruneReport,
}

/// Unidentifiable (pre-v1) registry entries younger than this are kept.
pub const AUTHORITY_LEGACY_MIN_AGE: std::time::Duration = std::time::Duration::from_secs(86_400);

/// Prune the account's authority registry (`~/.local/state/nestweaver/authority`)
/// — or `registry` when given. See
/// [`nestweaver_store::stable_anchor::prune_authority_registry_in`] for the
/// per-entry rules; this adds the live-database protection for old entries
/// that cannot name their own scope.
///
/// With `only_db` (`daemon gc --db`) the sweep is limited to the records
/// whose scope belongs to that database ([`authority_keys_for_database`]);
/// unidentifiable legacy records are left alone. Without it the whole
/// registry is swept.
///
/// A dry run removes nothing but still try-locks each candidate record to see
/// whether a process holds it, so it is not lock-free (unlike the directory and
/// launch-agent previews).
pub fn gc_authority_registry(
    registry: Option<&Path>,
    only_db: Option<&Path>,
    dry_run: bool,
) -> std::io::Result<AuthorityGcReport> {
    let registry = match registry {
        Some(registry) => registry.to_path_buf(),
        None => nestweaver_store::stable_anchor::authority_registry_root()?,
    };
    gc_authority_registry_in(&registry, &persistent_state_root(), only_db, dry_run)
}

fn gc_authority_registry_in(
    registry: &Path,
    state_root: &Path,
    only_db: Option<&Path>,
    dry_run: bool,
) -> std::io::Result<AuthorityGcReport> {
    let mut databases: std::collections::BTreeSet<PathBuf> = Default::default();
    if let Ok(entries) = std::fs::read_dir(state_root) {
        for entry in entries.flatten() {
            let is_instance = entry.file_name().to_str().is_some_and(is_instance_dir_name);
            if is_instance && let Some(db) = db_path_from_log_dir(&entry.path()) {
                databases.insert(db);
            }
        }
    }
    databases.extend(only_db.map(Path::to_path_buf));
    databases.retain(|db| database_present(db));
    let protected = databases
        .iter()
        .flat_map(|db| authority_keys_for_database(db))
        .collect();
    let only = only_db.map(authority_keys_for_database);
    let prune = nestweaver_store::stable_anchor::prune_authority_registry_in(
        registry,
        &nestweaver_store::stable_anchor::AuthorityPruneOptions {
            protected: &protected,
            only: only.as_ref(),
            legacy_min_age: AUTHORITY_LEGACY_MIN_AGE,
            dry_run,
        },
    )?;
    Ok(AuthorityGcReport {
        registry: registry.to_path_buf(),
        live_databases: databases.len(),
        prune,
    })
}

/// [`gc_orphaned_daemon_dirs`] against explicit roots — the seam that keeps
/// every test on scratch directories and off the operator's real roots.
#[cfg(test)]
fn gc_orphaned_daemon_dirs_in(roots: &DaemonGcRoots) -> std::io::Result<DaemonGcReport> {
    gc_orphaned_daemon_dirs_filtered(roots, None)
}

/// What the sweep decided for one instance.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DaemonGcDisposition {
    /// Every directory of the instance would be deleted.
    Remove,
    /// The database is still present; nothing is touched.
    Keep,
    /// Something still owns the instance; nothing is touched.
    Spare,
    /// No metadata file or log names a database; nothing is touched.
    Unidentified,
}

impl DaemonGcDisposition {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Remove => "remove",
            Self::Keep => "keep",
            Self::Spare => "spare",
            Self::Unidentified => "unidentified",
        }
    }
}

/// What the plan knows about an instance's pidfile lock, which it never
/// probes (a BSD `flock` cannot be queried without taking it, and taking it
/// can make a starting daemon fail with "another daemon is running").
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PlanPidfile {
    /// The pidfile is irrelevant to the planned outcome (keep, spare,
    /// unidentified).
    NotNeeded,
    /// No pidfile exists, so no lock can hold the instance.
    Absent,
    /// A pidfile exists; only the real run, under spawn admission, can say
    /// whether a daemon holds it. The recorded PID is a printed hint only.
    CheckedAtApply(RecordedPid),
}

/// The PID a pidfile records and whether that process exists. A hint for
/// display; never an input to any decision.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RecordedPid {
    NoPid,
    Running(u32),
    NotRunning(u32),
}

impl RecordedPid {
    pub(crate) fn describe(self) -> String {
        match self {
            Self::NoPid => "pidfile records no PID".to_string(),
            Self::Running(pid) => format!("pidfile records PID {pid}, which is running"),
            Self::NotRunning(pid) => format!("pidfile records PID {pid}, which is not running"),
        }
    }
}

/// Read the PID recorded in `pidfile` and check, without signalling, whether
/// that process exists. Takes no lock and writes nothing: opens read-only,
/// refuses symlinks, reads at most 64 bytes of a regular file.
#[cfg(unix)]
pub(crate) fn recorded_pid_status(pidfile: &Path) -> RecordedPid {
    use std::io::Read;
    use std::os::unix::fs::OpenOptionsExt;
    let mut options = std::fs::OpenOptions::new();
    options
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    let Ok(file) = options.open(pidfile) else {
        return RecordedPid::NoPid;
    };
    match file.metadata() {
        Ok(meta) if meta.is_file() => {}
        _ => return RecordedPid::NoPid,
    }
    let mut raw = Vec::new();
    if file.take(64).read_to_end(&mut raw).is_err() {
        return RecordedPid::NoPid;
    }
    let Some(pid) = std::str::from_utf8(&raw)
        .ok()
        .and_then(|text| text.trim().parse::<i32>().ok())
        .filter(|pid| *pid > 0)
    else {
        return RecordedPid::NoPid;
    };
    // Signal 0 only checks that the process exists; EPERM means it exists
    // under another user.
    let running = unsafe { libc::kill(pid, 0) } == 0
        || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM);
    if running {
        RecordedPid::Running(pid as u32)
    } else {
        RecordedPid::NotRunning(pid as u32)
    }
}

#[cfg(not(unix))]
pub(crate) fn recorded_pid_status(_pidfile: &Path) -> RecordedPid {
    RecordedPid::NoPid
}

/// One instance in a [`DaemonGcPlan`]. Fields are private: a plan can only be
/// produced by [`plan_orphaned_daemon_dirs`], and apply re-validates it.
#[derive(Debug, Clone)]
pub struct DaemonGcItem {
    instance: String,
    disposition: DaemonGcDisposition,
    reason: String,
    locations: Vec<(GcRoot, PathBuf)>,
    db_path: Option<PathBuf>,
    bytes: u64,
    runtime: PathBuf,
    assessment: Option<(StateDirOwnership, GcDatabasePresence)>,
    pidfile: PlanPidfile,
}

impl DaemonGcItem {
    pub fn instance(&self) -> &str {
        &self.instance
    }
    pub fn disposition(&self) -> DaemonGcDisposition {
        self.disposition
    }
    /// The sentence the dry run prints for this instance.
    pub fn reason(&self) -> &str {
        &self.reason
    }
    /// Every directory the instance occupies, in deletion order (the runtime
    /// directory last).
    pub fn locations(&self) -> &[(GcRoot, PathBuf)] {
        &self.locations
    }
    /// The database the instance was identified with, when it was.
    pub fn db_path(&self) -> Option<&Path> {
        self.db_path.as_deref()
    }
    /// Bytes under `locations` when the plan was made (planned removals only).
    pub fn bytes(&self) -> u64 {
        self.bytes
    }
    /// True when the planned removal still depends on a pidfile lock that only
    /// the real run probes.
    pub fn pidfile_lock_checked_at_apply(&self) -> bool {
        matches!(self.pidfile, PlanPidfile::CheckedAtApply(_))
    }
}

/// What a `daemon gc` directory sweep would do, decided without doing any of
/// it. [`apply_daemon_gc_plan`] executes it; `daemon gc --dry-run` only prints
/// it, so the preview cannot decide differently from the real run.
///
/// Planning takes no lock of any kind and creates nothing (it never takes the
/// spawn handshake lock, which creates the runtime directory and
/// `daemon.spawnlock`, and never probes the pidfile flock, which cannot be
/// queried without taking it). The facts it cannot see are the spawn handshake
/// and the pidfile lock; apply checks both under admission before each
/// deletion, so an instance only the lock can decide is planned as a removal
/// flagged "pidfile lock checked at apply". That is the only way a real run
/// may differ from the plan, besides an ownership change.
#[derive(Debug, Clone)]
pub struct DaemonGcPlan {
    items: Vec<DaemonGcItem>,
    socket_fallback_root_untrusted: bool,
    /// The roots the plan was made against; apply re-validates every location
    /// against them.
    roots: DaemonGcRoots,
}

impl DaemonGcPlan {
    pub fn items(&self) -> &[DaemonGcItem] {
        &self.items
    }
    /// The socket-fallback root was skipped because it is not a real directory
    /// owned by this user.
    pub fn socket_fallback_root_untrusted(&self) -> bool {
        self.socket_fallback_root_untrusted
    }
}

/// The one decision function for an identified instance, used for the plan and
/// again by apply immediately before deleting. Metadata only ever identified
/// the database; it never reaches here as a reason.
fn decide_identified_instance(
    db_path: &Path,
    ownership: StateDirOwnership,
    database: GcDatabasePresence,
) -> (DaemonGcDisposition, String) {
    if ownership.is_owned() {
        let mut facts = Vec::new();
        match ownership.database {
            DbWriteLock::Held { pid: Some(pid) } => {
                facts.push(format!("database write lock held by PID {pid}"))
            }
            DbWriteLock::Held { pid: None } => facts.push("database write lock held".to_string()),
            DbWriteLock::Unknown => {
                facts.push("database lock state unreadable (spared conservatively)".to_string())
            }
            DbWriteLock::Free => {}
        }
        if ownership.pidfile_lock_held {
            facts.push("pidfile lock held".to_string());
        }
        match database {
            GcDatabasePresence::Present => {}
            GcDatabasePresence::Missing => {
                facts.push("daemon alive but its database is gone".to_string());
            }
            GcDatabasePresence::LocationUnavailable => {
                facts.push(GC_DATABASE_LOCATION_UNAVAILABLE_REASON.to_string());
            }
        }
        return (DaemonGcDisposition::Spare, facts.join("; "));
    }
    if is_recorded_temp_db_path(db_path) {
        return (
            DaemonGcDisposition::Remove,
            "database is under a temp directory and its write lock is free".to_string(),
        );
    }
    let (disposition, reason) = match database {
        GcDatabasePresence::Present => (DaemonGcDisposition::Keep, "database still present"),
        GcDatabasePresence::Missing => (
            DaemonGcDisposition::Remove,
            "database is gone and its write lock is free",
        ),
        GcDatabasePresence::LocationUnavailable => (
            DaemonGcDisposition::Spare,
            GC_DATABASE_LOCATION_UNAVAILABLE_REASON,
        ),
    };
    (disposition, reason.to_string())
}

/// Record the facts behind a spared instance, one list per fact.
fn record_daemon_gc_spare(
    report: &mut DaemonGcReport,
    name: &str,
    db_path: &Path,
    ownership: StateDirOwnership,
    database: GcDatabasePresence,
) {
    // Record every fact that is true, not just the first one found.
    match ownership.database {
        DbWriteLock::Held { pid } => {
            tracing::info!(
                instance = name,
                db = %db_path.display(),
                holder = ?pid,
                "sparing an instance whose database is still held"
            );
            report
                .spared_database_write_lock
                .push((name.to_string(), pid));
        }
        DbWriteLock::Unknown => {
            tracing::info!(
                instance = name,
                db = %db_path.display(),
                "sparing an instance whose database lock state could not be read"
            );
            report.spared_database_unreadable.push(name.to_string());
        }
        DbWriteLock::Free => {}
    }
    if ownership.pidfile_lock_held {
        report.spared_pidfile_lock.push(name.to_string());
    }
    // nw-088 leg (1). A live daemon is being spared exactly as designed — this
    // sweep never signals a process — but if its database is gone, sparing it
    // FOREVER with no indication anything is wrong is the defect: gc inspects
    // launchd agents and directory ownership, never whether `--db` still
    // exists. Name the gap and the remedy, in addition to (not instead of) the
    // ownership facts already recorded above.
    if database == GcDatabasePresence::Missing {
        tracing::info!(
            instance = name,
            db = %db_path.display(),
            "sparing a live daemon whose database no longer exists — \
             `daemon stop` can still reclaim it"
        );
        report
            .spared_daemon_database_gone
            .push((name.to_string(), db_path.to_path_buf()));
    }
    if database == GcDatabasePresence::LocationUnavailable {
        report
            .spared_database_location_unavailable
            .push((name.to_string(), db_path.to_path_buf()));
    }
    report.spared.push(name.to_string());
}

fn finish_daemon_gc_report(report: &mut DaemonGcReport) {
    report.removed.sort();
    report.kept.sort();
    report.kept.dedup();
    report.spared.sort();
    report.spared_database_write_lock.sort();
    report.spared_database_unreadable.sort();
    report.spared_pidfile_lock.sort();
    report.spared_spawnlock.sort();
    report.spared_database_location_unavailable.sort();
    report.spared_daemon_database_gone.sort();
    report.unidentified.sort();
}

impl DaemonGcPlan {
    /// The report a run would produce if nothing changed between planning and
    /// applying: the same recording code as [`apply_daemon_gc_plan`], with the
    /// planned removals taken as done.
    pub fn predicted_report(&self) -> DaemonGcReport {
        let mut report = DaemonGcReport {
            socket_fallback_root_untrusted: self.socket_fallback_root_untrusted,
            ..Default::default()
        };
        for item in &self.items {
            match item.disposition {
                DaemonGcDisposition::Remove => {
                    for (root, _) in &item.locations {
                        report.removed.push((*root, item.instance.clone()));
                    }
                    report.reclaimed_bytes += item.bytes;
                }
                _ => record_planned_non_removal(&mut report, item),
            }
        }
        finish_daemon_gc_report(&mut report);
        report
    }
}

fn record_planned_non_removal(report: &mut DaemonGcReport, item: &DaemonGcItem) {
    match (item.disposition, item.assessment, item.db_path.as_deref()) {
        (DaemonGcDisposition::Spare, Some((ownership, database)), Some(db_path)) => {
            record_daemon_gc_spare(report, &item.instance, db_path, ownership, database)
        }
        (DaemonGcDisposition::Unidentified, ..) => report.unidentified.push(item.instance.clone()),
        _ => report.kept.push(item.instance.clone()),
    }
}

/// Decide, without changing anything, what a sweep of `roots` would do —
/// optionally for one database's instance only.
pub fn plan_orphaned_daemon_dirs(
    roots: &DaemonGcRoots,
    only_db: Option<&Path>,
) -> std::io::Result<DaemonGcPlan> {
    let only_instance = only_db.map(instance_id_from_db_path);
    let mut plan = DaemonGcPlan {
        items: Vec::new(),
        socket_fallback_root_untrusted: false,
        roots: roots.clone(),
    };

    // Gather candidates from every root BEFORE deciding anything, keyed by
    // instance id, so one identification + one ownership test governs all of
    // an instance's directories at once.
    let mut candidates: std::collections::BTreeMap<String, Vec<(GcRoot, PathBuf)>> =
        Default::default();
    collect_gc_candidates(GcRoot::PersistentState, &roots.state, &mut candidates)?;
    if let Some(runtime) = &roots.runtime {
        collect_gc_candidates(GcRoot::RuntimeDir, runtime, &mut candidates)?;
    }
    #[cfg(unix)]
    {
        let trusted = collect_fallback_candidates(
            &roots.socket_fallback,
            unsafe { libc::geteuid() },
            &mut candidates,
        )?;
        plan.socket_fallback_root_untrusted = !trusted;
    }
    #[cfg(not(unix))]
    collect_gc_candidates(
        GcRoot::SocketFallback,
        &roots.socket_fallback,
        &mut candidates,
    )?;

    for (name, mut locations) in candidates {
        if let Some(want) = only_instance.as_deref()
            && name != want
        {
            // Scoped `--db` must not touch other instances, even orphans.
            continue;
        }
        let runtime = roots.pidfile_root().join(&name);
        // The boot line lives in the state root's log directory, wherever the
        // candidate itself was found. The metadata file, when valid, answers
        // first; it identifies an instance and is never a reason to remove or
        // to spare one.
        let Some(db_path) = db_path_from_log_dir(&roots.state.join(&name)) else {
            plan.items.push(DaemonGcItem {
                instance: name,
                disposition: DaemonGcDisposition::Unidentified,
                reason: "database could not be identified from the metadata file or log"
                    .to_string(),
                locations,
                db_path: None,
                bytes: 0,
                runtime,
                assessment: None,
                pidfile: PlanPidfile::NotNeeded,
            });
            continue;
        };
        // Planning takes no lock: the pidfile flock cannot be queried without
        // being taken, so it is left to apply. The database write lock is read
        // with F_GETLK, which acquires nothing.
        let ownership = StateDirOwnership {
            database: db_write_lock(&db_path),
            pidfile_lock_held: false,
        };
        let database = gc_database_presence(&db_path);
        let (disposition, mut reason) = decide_identified_instance(&db_path, ownership, database);
        locations.sort_by_key(|(_, path)| path == &runtime);
        let mut pidfile = PlanPidfile::NotNeeded;
        let mut bytes = 0;
        if disposition == DaemonGcDisposition::Remove {
            bytes = locations
                .iter()
                .map(|(_, path)| directory_size_bytes(path))
                .sum();
            let primary_pidfile = runtime.join("daemon.pid");
            let state_pidfile = roots.state.join(&name).join("daemon.pid");
            let pidfile_path = if primary_pidfile.exists() {
                primary_pidfile
            } else {
                state_pidfile
            };
            pidfile = match std::fs::symlink_metadata(&pidfile_path) {
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    reason.push_str("; no pidfile");
                    PlanPidfile::Absent
                }
                _ => {
                    let recorded = recorded_pid_status(&pidfile_path);
                    reason.push_str(
                        "; pidfile lock not probed by a dry run, the real run spares the \
                         instance if a daemon holds it; ",
                    );
                    reason.push_str(&recorded.describe());
                    PlanPidfile::CheckedAtApply(recorded)
                }
            };
        }
        plan.items.push(DaemonGcItem {
            instance: name,
            disposition,
            reason,
            locations,
            db_path: Some(db_path),
            bytes,
            runtime,
            assessment: Some((ownership, database)),
            pidfile,
        });
    }
    Ok(plan)
}

/// [`plan_orphaned_daemon_dirs`] against this process's own roots.
pub fn plan_daemon_gc(only_db: Option<&Path>) -> std::io::Result<DaemonGcPlan> {
    plan_orphaned_daemon_dirs(&daemon_gc_roots(), only_db)
}

/// Check, before anything is deleted, that every location the plan lists is
/// still exactly what a sweep of the plan's roots would have found: an
/// instance-named real directory directly under the stored root, not a
/// symlink, and (for the socket-fallback root) owned by this user.
/// `Ok(())` also covers a location that has vanished; that needs no deletion.
fn validate_gc_locations(roots: &DaemonGcRoots, item: &DaemonGcItem) -> Result<(), PathBuf> {
    let instance = item.instance.as_str();
    let bad = |path: &Path| Err(path.to_path_buf());
    if !is_instance_dir_name(instance) {
        return bad(&item.runtime);
    }
    if item.runtime != roots.pidfile_root().join(instance) {
        return bad(&item.runtime);
    }
    for (root, path) in &item.locations {
        let expected_parent = match root {
            GcRoot::PersistentState => Some(roots.state.as_path()),
            GcRoot::RuntimeDir => roots.runtime.as_deref(),
            GcRoot::SocketFallback => Some(roots.socket_fallback.as_path()),
        };
        let name_ok = path.file_name().and_then(|name| name.to_str()) == Some(instance);
        if !name_ok || expected_parent.is_none() || path.parent() != expected_parent {
            return bad(path);
        }
        match std::fs::symlink_metadata(path) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => return bad(path),
            Ok(meta) => {
                if !meta.is_dir() {
                    return bad(path);
                }
                #[cfg(unix)]
                if *root == GcRoot::SocketFallback {
                    use std::os::unix::fs::MetadataExt;
                    if meta.uid() != unsafe { libc::geteuid() } {
                        return bad(path);
                    }
                }
            }
        }
    }
    Ok(())
}

/// Execute `plan`. Every identified instance is judged again, as the sweep
/// always did: spawn handshake admission, then both ownership probes
/// (database write lock and pidfile lock). Only an instance the plan listed
/// as a removal, and that is still a removal under that fresh judgement, has
/// its directories deleted, and only after every location is re-validated
/// against the plan's roots. Anything else is recorded as the fresh facts say.
pub fn apply_daemon_gc_plan(plan: &DaemonGcPlan) -> std::io::Result<DaemonGcReport> {
    let mut report = DaemonGcReport {
        socket_fallback_root_untrusted: plan.socket_fallback_root_untrusted,
        ..Default::default()
    };
    for item in &plan.items {
        if item.disposition == DaemonGcDisposition::Unidentified {
            record_planned_non_removal(&mut report, item);
            continue;
        }
        let (Some(db_path), name) = (item.db_path.as_deref(), item.instance.as_str()) else {
            report.kept.push(item.instance.clone());
            continue;
        };
        let runtime = &item.runtime;
        #[cfg(unix)]
        let _spawn_admission = match gc_spawn_admission(runtime) {
            Ok(Some(admission)) => admission,
            Ok(None) => {
                report.spared_spawnlock.push(name.to_string());
                report.spared.push(name.to_string());
                continue;
            }
            Err(error) => {
                tracing::warn!(instance = name, %error, "cannot establish GC spawn admission; keeping instance");
                report.kept.push(name.to_string());
                continue;
            }
        };
        let mut ownership = state_dir_ownership(&runtime.join("daemon.pid"), db_path);
        ownership.pidfile_lock_held |=
            pidfile_lock_held_at(&plan.roots.state.join(name).join("daemon.pid"));
        if let Some(base) = nestweaver_schema::runtime_paths::default_user_runtime_base() {
            ownership.pidfile_lock_held |=
                pidfile_lock_held_at(&base.join("nestweaver").join(name).join("daemon.pid"));
        }
        let database = gc_database_presence(db_path);
        match decide_identified_instance(db_path, ownership, database).0 {
            DaemonGcDisposition::Spare => {
                record_daemon_gc_spare(&mut report, name, db_path, ownership, database);
                continue;
            }
            DaemonGcDisposition::Remove if item.disposition == DaemonGcDisposition::Remove => {}
            DaemonGcDisposition::Remove => {
                tracing::info!(
                    instance = name,
                    "instance changed since planning; left for the next run"
                );
                report.kept.push(name.to_string());
                continue;
            }
            _ => {
                report.kept.push(name.to_string());
                continue;
            }
        }
        if let Err(path) = validate_gc_locations(&plan.roots, item) {
            tracing::warn!(
                instance = name,
                path = %path.display(),
                "GC location is no longer a real instance directory under its root; keeping instance"
            );
            report.kept.push(name.to_string());
            continue;
        }

        let runtime_was_candidate = item.locations.iter().any(|(_, path)| path == runtime);
        for (root_kind, path) in &item.locations {
            let size = directory_size_bytes(path);
            #[cfg(unix)]
            let deletion = if path == runtime {
                retire_gc_runtime(path)
            } else {
                std::fs::remove_dir_all(path)
            };
            #[cfg(not(unix))]
            let deletion = std::fs::remove_dir_all(path);
            match deletion {
                Ok(()) => {
                    report.reclaimed_bytes += size;
                    report.removed.push((*root_kind, name.to_string()));
                }
                // A directory that vanished under us needs no reporting; anything
                // else stays visible as still present rather than silently counted.
                // A failure is recorded once per INSTANCE, not once per root —
                // the dedup after the loop keeps a multi-root failure from
                // reporting the same instance twice.
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => {
                    tracing::warn!(instance = name, path = %path.display(), %error, "GC could not finish directory cleanup");
                    report.kept.push(name.to_string());
                }
            }
        }
        // Admission may have created an otherwise absent runtime directory.
        #[cfg(unix)]
        if !runtime_was_candidate && retire_gc_runtime(runtime).is_err() {
            report.kept.push(name.to_string());
        }
        #[cfg(not(unix))]
        let _ = runtime_was_candidate;
    }
    finish_daemon_gc_report(&mut report);
    Ok(report)
}

fn gc_orphaned_daemon_dirs_filtered(
    roots: &DaemonGcRoots,
    only_db: Option<&Path>,
) -> std::io::Result<DaemonGcReport> {
    apply_daemon_gc_plan(&plan_orphaned_daemon_dirs(roots, only_db)?)
}

/// Launchd service label for the given instance.
pub fn launchd_label(instance_id: &str) -> String {
    format!("io.kehl.nestweaver.{instance_id}")
}

/// Path to the launchd plist for the given instance.
pub fn launchd_plist_path(instance_id: &str) -> std::path::PathBuf {
    dirs::home_dir()
        .unwrap_or_else(|| std::path::PathBuf::from("/tmp"))
        .join("Library")
        .join("LaunchAgents")
        .join(format!("{}.plist", launchd_label(instance_id)))
}

/// Compute the legacy instance ID using `DefaultHasher` (SipHash).
///
/// Before the switch to SHA-256, the instance ID was derived from
/// `DefaultHasher`, which is documented as non-portable across Rust
/// versions. This function reproduces the old algorithm so we can
/// detect and clean up old runtime artifacts during upgrades.
pub fn legacy_instance_id_from_db_path(db_path: &Path) -> String {
    use std::collections::hash_map::DefaultHasher;
    use std::hash::{Hash, Hasher};

    // NOT `canonical_db_path`: see `legacy_canonical_db_path`. This must
    // reproduce what a previous release hashed, including its treatment of an
    // unresolvable relative path.
    let canonical = legacy_canonical_db_path(db_path);
    let mut hasher = DefaultHasher::new();
    canonical.hash(&mut hasher);
    format!("{:08x}", hasher.finish() & 0xFFFF_FFFF)
}

/// Stop a daemon running under the legacy (DefaultHasher-based) instance ID.
///
/// When upgrading from a version that used `DefaultHasher` to one that
/// uses SHA-256, the instance ID changes. This leaves the old daemon
/// orphaned — still running, still holding the DB write lock, but
/// unreachable via the new socket path. This function detects the old
/// daemon and shuts it down so the new daemon can start cleanly.
pub fn stop_legacy_hash_daemon(db_path: &Path) {
    let new_id = instance_id_from_db_path(db_path);
    let old_id = legacy_instance_id_from_db_path(db_path);
    if let Err(error) = retire_daemon_under_old_identity(&old_id, &new_id, "hash algorithm upgrade")
    {
        tracing::warn!(%error, "could not retire daemon under the legacy hash identity");
    }
}

/// Stop a daemon bound to the pre-anchoring, SELECTED-SLOT instance id.
///
/// nw-145 moved instance identity from the selected path to the stable base
/// path. That is the same class of change as the DefaultHasher → SHA-256 move
/// above, and it has the same upgrade hazard: a daemon started by 6.3.0 while a
/// CURRENT pointer existed bound itself to the SLOT-derived id. After the
/// upgrade the new code computes the BASE id, so that daemon is unreachable at
/// the new socket path while still holding the database write lock — and
/// `daemon stop` reports nothing to stop. That is precisely the orphaning
/// nw-145 exists to prevent, reintroduced at the upgrade boundary.
///
/// Resolution is best-effort and deliberately tolerant: a brain that never cut
/// over resolves to its own base path and returns immediately, and an
/// unreadable CURRENT is not a reason to fail a daemon start.
pub fn stop_selected_slot_identity_daemon(db_path: &Path) {
    if let Err(error) = retire_selected_slot_identity_daemon(db_path) {
        tracing::warn!(%error, "could not retire daemon under the selected-slot identity");
    }
}

/// Fallible selected-slot migration for direct lifecycle commands. Unlike the
/// best-effort autostart compatibility hook, this refuses to let a command
/// claim success while a verified old owner is still draining or its identity
/// cannot be proved safely.
pub fn retire_selected_slot_identity_daemon(db_path: &Path) -> anyhow::Result<()> {
    let Some(old_id) = selected_slot_identity_instance_id(db_path) else {
        return Ok(());
    };
    let new_id = instance_id_from_db_path(db_path);
    retire_daemon_under_old_identity(&old_id, &new_id, "publication identity anchoring")
}

/// Return the pre-anchoring selected-slot identity when a publication is
/// active. This read-only probe lets direct lifecycle commands report the same
/// legacy owner that autostart migrates instead of claiming no daemon exists.
pub fn selected_slot_identity_instance_id(db_path: &Path) -> Option<String> {
    let anchor = nestweaver_engine::publication::instance_anchor_database(db_path);
    let root = nestweaver_engine::publication::default_publication_root(&anchor);
    let current = nestweaver_engine::publication::read_current(&root).ok()??;
    // Identity recovery must not open or validate the selected graph: a corrupt
    // slot is exactly when an operator most needs `daemon stop` to find its
    // runtime owner.
    let selected = nestweaver_engine::publication::slot_path(&root, &current.publication_uuid)
        .ok()?
        .join(nestweaver_engine::publication::PUBLICATION_GRAPH_FILE);
    let new_id = instance_id_from_db_path(&anchor);
    // The pre-fix identity: the SELECTED path, hashed WITHOUT the anchor step.
    let old_id = instance_id_from_canonical_path(&canonical_db_path(&selected));
    (old_id != new_id).then_some(old_id)
}

/// The pid of a daemon still running under the pre-anchoring, selected-slot
/// identity, if one exists.
///
/// Read-only counterpart to [`stop_selected_slot_identity_daemon`], so a
/// read-only command (`daemon status`) can REPORT the orphan instead of
/// silently reporting "not running" about a process that still holds the
/// database write lock — the nw-145 symptom, reappearing at the upgrade
/// boundary.
pub fn selected_slot_identity_daemon_pid(db_path: &Path) -> Option<i32> {
    let anchor = nestweaver_engine::publication::instance_anchor_database(db_path);
    let selected = nestweaver_engine::publication::resolve_selected_database(&anchor).ok()?;
    if selected == anchor {
        return None;
    }
    let old_id = instance_id_from_canonical_path(&canonical_db_path(&selected));
    if old_id == instance_id_from_db_path(&anchor) {
        return None;
    }
    let pid = std::fs::read_to_string(pidfile_path(&old_id))
        .ok()?
        .trim()
        .parse::<i32>()
        .ok()?;
    process_is_live(pid).then_some(pid)
}

/// Whether a process id names a process that is still running.
///
/// The one liveness predicate for the whole daemon, so a PID question is
/// answered the same way wherever it is asked — daemon retirement
/// ([`selected_slot_identity_daemon_pid`]) and, since nw-302, watcher
/// ownership.
///
/// `EPERM` counts as ALIVE. `kill(pid, 0)` fails that way when the process
/// EXISTS but belongs to another user; absence of permission is not absence of
/// the process, and treating it as death is how a reclaim steals a watcher from
/// a live owner. A recycled pid likewise reports live, which only ever makes a
/// caller more conservative — never less.
pub fn process_is_live(pid: i32) -> bool {
    if pid <= 0 {
        return false;
    }
    if unsafe { libc::kill(pid, 0) } == 0 {
        return true;
    }
    std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

/// Stop and clean up a daemon left behind under a superseded instance id.
///
/// Shared by every identity migration so a new one cannot get the shutdown
/// sequence subtly wrong: verified SIGTERM, bounded drain, unload the launchd
/// plist, then remove runtime artifacts only after ownership is released.
fn retire_daemon_under_old_identity(
    old_id: &str,
    new_id: &str,
    reason: &str,
) -> anyhow::Result<()> {
    // If the ids happen to coincide, nothing to migrate.
    if new_id == old_id {
        return Ok(());
    }
    let old_id = old_id.to_string();
    let new_id = new_id.to_string();
    let old_pid_path = pidfile_path(&old_id);
    let old_sock_path = socket_path(&old_id);
    let old_binding_path = effective_config_binding_path(&old_id);
    let old_rt_dir = runtime_dir(&old_id);

    if !old_pid_path.exists() && !old_sock_path.exists() && !old_binding_path.exists() {
        return Ok(());
    }

    // Prefer kernel socket-peer identity; fall back to a pidfile only when its
    // exact inode is still flock-owned and the daemon-owned live binding names
    // the same PID. A numeric pidfile alone may be stale/recycled and never
    // authorizes a signal.
    let socket_pid = std::os::unix::net::UnixStream::connect(&old_sock_path)
        .ok()
        .and_then(|stream| unix_socket_peer_pid(&stream));
    let pidfile_pid = std::fs::read_to_string(&old_pid_path)
        .ok()
        .and_then(|content| content.trim().parse::<i32>().ok())
        .filter(|pid| *pid > 0);
    let pidfile_owned = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&old_pid_path)
        .ok()
        .is_some_and(|file| {
            let acquired = unsafe {
                libc::flock(
                    std::os::fd::AsRawFd::as_raw_fd(&file),
                    libc::LOCK_EX | libc::LOCK_NB,
                ) == 0
            };
            if acquired {
                unsafe {
                    libc::flock(std::os::fd::AsRawFd::as_raw_fd(&file), libc::LOCK_UN);
                }
            }
            !acquired
        });
    let bound_pid = pidfile_pid.filter(|pid| {
        pidfile_owned
            && read_effective_config_binding_for_verified_pid(&old_id, *pid as u32).is_ok()
    });
    let verified_pid = socket_pid.or(bound_pid);

    if let Some(pid) = verified_pid {
        let alive = unsafe { libc::kill(pid, 0) == 0 };
        if alive {
            tracing::info!(
                pid,
                old_id = %old_id,
                new_id = %new_id,
                reason,
                "stopping daemon under superseded instance identity"
            );
            unsafe {
                libc::kill(pid, libc::SIGTERM);
            }
            // Wait briefly for graceful shutdown.
            let start = std::time::Instant::now();
            while start.elapsed() < std::time::Duration::from_secs(2) {
                if unsafe { libc::kill(pid, 0) != 0 } {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
            if unsafe { libc::kill(pid, 0) == 0 } {
                anyhow::bail!(
                    "daemon PID {pid} under superseded identity {old_id} is still draining after SIGTERM; its runtime ownership was left intact"
                );
            }
        }
    } else if socket_pid.is_some() || pidfile_owned {
        anyhow::bail!(
            "superseded daemon runtime {old_id} is owned but its PID identity could not be verified during {reason}; refusing to signal or clean it"
        );
    }

    // Unload the old launchd plist on macOS if it exists.
    let old_plist = launchd_plist_path(&old_id);
    if old_plist.exists() {
        let label = launchd_label(&old_id);
        tracing::info!(label = %label, "unloading launchd plist for the superseded identity");
        let _ = std::process::Command::new("launchctl")
            .args([
                "bootout",
                &format!("gui/{}", unsafe { libc::getuid() }),
                &old_plist.display().to_string(),
            ])
            .output();
        let _ = std::fs::remove_file(&old_plist);
    }

    // Clean up stale runtime artifacts.
    let _ = std::fs::remove_file(&old_sock_path);
    let _ = std::fs::remove_file(&old_pid_path);
    let _ = std::fs::remove_file(&old_binding_path);
    let _ = std::fs::remove_dir(&old_rt_dir);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    // Tests that mutate environment variables must hold this lock to avoid
    // racing with each other under `cargo test`'s default parallel execution.
    // Alias of the crate-wide lock — server.rs's e2e tests hold the same one.
    use super::TEST_ENV_LOCK as ENV_LOCK;

    fn with_xdg_runtime<T>(root: &Path, test: impl FnOnce() -> T) -> T {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
        let previous = std::env::var_os("XDG_RUNTIME_DIR");
        unsafe {
            std::env::set_var("XDG_RUNTIME_DIR", root);
        }
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(test));
        unsafe {
            match previous {
                Some(value) => std::env::set_var("XDG_RUNTIME_DIR", value),
                None => std::env::remove_var("XDG_RUNTIME_DIR"),
            }
        }
        match result {
            Ok(value) => value,
            Err(panic) => std::panic::resume_unwind(panic),
        }
    }

    fn with_xdg_state<T>(root: &Path, test: impl FnOnce() -> T) -> T {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
        let previous = std::env::var_os("XDG_STATE_HOME");
        unsafe {
            std::env::set_var("XDG_STATE_HOME", root);
        }
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(test));
        unsafe {
            match previous {
                Some(value) => std::env::set_var("XDG_STATE_HOME", value),
                None => std::env::remove_var("XDG_STATE_HOME"),
            }
        }
        match result {
            Ok(value) => value,
            Err(panic) => std::panic::resume_unwind(panic),
        }
    }

    /// Review finding on nw-145: anchoring identity to the base path is the
    /// same class of change as the DefaultHasher → SHA-256 move, and needs the
    /// same upgrade migration. A daemon started by 6.3.0 while a CURRENT
    /// pointer existed is bound to the SELECTED-SLOT id; after the upgrade the
    /// new code computes the BASE id and cannot reach it, so it keeps holding
    /// the write lock while `daemon stop` reports nothing to stop.
    ///
    /// This pins the two ids the migration must bridge. Without a publication
    /// they coincide and the migration is a no-op, which is what keeps it from
    /// touching an ordinary install.
    #[test]
    fn the_superseded_slot_identity_differs_from_the_anchored_one() {
        let base = Path::new("/data/brain.lbug");
        let selected = PathBuf::from(
            "/data/brain.lbug.publications/slots/550e8400-e29b-41d4-a716-446655440000/graph.lbug",
        );

        // What this build computes, for both paths: the anchored id.
        let anchored = instance_id_from_db_path(base);
        assert_eq!(instance_id_from_db_path(&selected), anchored);

        // What 6.3.0 computed for a selected slot: the un-anchored hash of the
        // SELECTED path. It must differ, or there would be nothing to migrate
        // and an orphaned daemon would be unreachable forever.
        let superseded = instance_id_from_canonical_path(&canonical_db_path(&selected));
        assert_ne!(
            superseded, anchored,
            "the pre-anchoring id must differ, otherwise the migration is dead code"
        );

        // And it must be exactly the un-anchored hash — not some third value —
        // or the migration would look for a daemon that never existed.
        assert_eq!(
            superseded,
            instance_id_from_canonical_path(&canonical_db_path(&selected))
        );

        // A brain that never cut over resolves to itself: no migration, no
        // risk of retiring a healthy daemon on an ordinary install.
        assert_eq!(
            instance_id_from_canonical_path(&canonical_db_path(base)),
            anchored
        );
    }

    #[test]
    fn direct_lifecycle_probe_finds_selected_slot_identity_without_opening_graph() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().join("brain.lbug");
        let root = nestweaver_engine::publication::default_publication_root(&base);
        std::fs::create_dir_all(&root).unwrap();
        let identity = nestweaver_store::PublicationIdentity {
            brain_uuid: "11111111-1111-4111-8111-111111111111".to_string(),
            publication_uuid: "22222222-2222-4222-8222-222222222222".to_string(),
        };
        let pointer = nestweaver_engine::publication::CurrentPublicationPointer::new(
            &identity,
            None,
            "a".repeat(64),
        )
        .unwrap();
        std::fs::write(
            nestweaver_engine::publication::current_pointer_path(&root),
            serde_json::to_vec(&pointer).unwrap(),
        )
        .unwrap();

        let selected = nestweaver_engine::publication::slot_path(&root, &identity.publication_uuid)
            .unwrap()
            .join(nestweaver_engine::publication::PUBLICATION_GRAPH_FILE);
        let expected = instance_id_from_canonical_path(&canonical_db_path(&selected));
        assert_eq!(
            selected_slot_identity_instance_id(&base).as_deref(),
            Some(expected.as_str())
        );
        assert!(!selected.exists(), "the probe must not require the graph");
    }

    /// A bare relative db path must resolve to ONE instance id, before and
    /// after the database file exists.
    ///
    /// It did not. `canonicalize` fails on a path that does not exist yet, and
    /// for a BARE filename `parent()` is `Some("")`, which also fails — so the
    /// path was returned relative and hashed to a different id than the same
    /// database gets once created. The first `daemon start` in a fresh
    /// directory therefore bound one identity while every later command looked
    /// for another, leaving a daemon holding the write lock that the CLI could
    /// no longer address.
    ///
    /// Takes ENV_LOCK because it mutates process-global cwd: the test harness
    /// runs this binary's tests on many threads in ONE process, so without it
    /// every concurrent test briefly observes a different working directory.
    /// The cwd is restored by a guard rather than a plain statement, so a panic
    /// between here and the end cannot strand the whole binary in a temp dir
    /// that is about to be deleted.
    #[test]
    fn bare_relative_db_path_identity_is_stable_across_creation() {
        struct CwdGuard(PathBuf);
        impl Drop for CwdGuard {
            fn drop(&mut self) {
                let _ = std::env::set_current_dir(&self.0);
            }
        }

        let _env = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
        // NOT `tempdir_in(".")`: under `cargo test` the cwd is the package
        // root, so that leaves an untracked directory in the source tree when a
        // run is killed. `.gitignore` has no `.tmp*` pattern, so the repo — and
        // the indexer — would pick it up.
        let dir = tempfile::tempdir().unwrap();
        let _cwd = CwdGuard(std::env::current_dir().unwrap());
        std::env::set_current_dir(dir.path()).unwrap();

        let bare = Path::new("nestweaver.lbug");
        let before = instance_id_from_db_path(bare);
        std::fs::write(bare, b"x").unwrap();
        let after = instance_id_from_db_path(bare);

        assert_eq!(
            before, after,
            "a bare relative db path must resolve to ONE instance id before and \
             after the file is created; got {before} then {after}"
        );

        // A relative path with a `..` component, where the parent chain does
        // NOT resolve — `missing/` is never created. This is what reaches
        // `lexically_normalize`.
        //
        // Creating `sub/` first (as this test used to) means
        // `canonicalize("sub/..")` SUCCEEDS, so the pre-existing parent branch
        // handles the path and the new relative branch is never entered. That
        // version passed with `lexically_normalize` replaced by a plain
        // `cwd.join`, i.e. with the bug it was written to catch still present.
        let dotted = Path::new("missing/../nested.lbug");
        let before_dotted = instance_id_from_db_path(dotted);
        std::fs::write("nested.lbug", b"x").unwrap();
        let after_dotted = instance_id_from_db_path(dotted);
        assert_eq!(
            before_dotted, after_dotted,
            "a relative db path containing `..` must also resolve to one id; \
             got {before_dotted} then {after_dotted}"
        );
        // …and to the SAME id as the path it normalizes to, so the `..` form
        // and the plain form are one instance rather than two.
        assert_eq!(
            before_dotted,
            instance_id_from_db_path(Path::new("nested.lbug")),
            "`missing/../nested.lbug` and `nested.lbug` name the same database, \
             so they must not fork the daemon into two instances"
        );
    }

    /// The LEGACY hash must keep reproducing what a previous release wrote,
    /// including for a bare relative path — otherwise `stop_legacy_hash_daemon`
    /// looks for an orphan under an id it never registered under, and the
    /// orphan keeps the write lock. Pins that the nw-208 fix did NOT leak into
    /// the historical algorithm.
    #[test]
    fn legacy_hash_still_reproduces_the_relative_form_it_must_clean_up() {
        struct CwdGuard(PathBuf);
        impl Drop for CwdGuard {
            fn drop(&mut self) {
                let _ = std::env::set_current_dir(&self.0);
            }
        }

        let _env = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
        let dir = tempfile::tempdir().unwrap();
        let _cwd = CwdGuard(std::env::current_dir().unwrap());
        std::env::set_current_dir(dir.path()).unwrap();

        let bare = Path::new("nestweaver.lbug");
        // No file on disk: canonicalize fails, which is the only state where
        // the legacy and current canonicalizations differ.
        //
        // The assertion that MATTERS is that the legacy hash still folds the
        // UN-JOINED relative path. Comparing it against
        // `instance_id_from_db_path` proves nothing — legacy is DefaultHasher
        // (SipHash) masked to 32 bits and current is the first four bytes of
        // SHA-256, so the two can never agree no matter which canonicalization
        // legacy uses. That test passed with `legacy_canonical_db_path`
        // swapped for `canonical_db_path`, i.e. with the regression it was
        // written to prevent fully reintroduced.
        //
        // Joining against the cwd is exactly what `canonical_db_path` does to
        // a relative path, so the legacy id must NOT match the id of the
        // joined form.
        let joined = std::env::current_dir().unwrap().join(bare);
        assert_ne!(
            legacy_instance_id_from_db_path(bare),
            legacy_instance_id_from_db_path(&joined),
            "the legacy hash must fold the UN-JOINED relative path; if these \
             agree it has started resolving against the cwd, and
             `stop_legacy_hash_daemon` will look for an orphan under an id it \
             never registered under"
        );
        assert_eq!(
            legacy_instance_id_from_db_path(bare),
            legacy_instance_id_from_db_path(bare),
            "the legacy hash must be stable"
        );
    }

    #[test]
    fn daemon_identity_survives_a_publication_cutover() {
        // nw-145: identity used to be derived from the selected path, so a
        // cutover renamed the daemon. `daemon status`/`daemon stop --db
        // <base>` then computed an id no running daemon had ever bound, and
        // reported "Daemon is not running" while one was demonstrably
        // serving the brain — the tool's own recovery advice was a no-op.
        let base = Path::new("/data/brain.lbug");
        let slot_graph = |uuid: &str| {
            PathBuf::from(format!(
                "/data/brain.lbug.publications/slots/{uuid}/graph.lbug"
            ))
        };
        let before = slot_graph("550e8400-e29b-41d4-a716-446655440000");
        let after = slot_graph("6ba7b810-9dad-11d1-80b4-00c04fd430c8");

        let base_id = instance_id_from_db_path(base);
        assert_eq!(instance_id_from_db_path(&before), base_id);
        assert_eq!(
            instance_id_from_db_path(&after),
            base_id,
            "a cutover to a new slot must not rename the daemon"
        );

        // nw-205: the two `socket_path` calls below each resolve the XDG roots
        // independently, so a sibling test swapping XDG_STATE_HOME /
        // XDG_RUNTIME_DIR between them makes the SAME instance id render under
        // two different roots and this assertion fail — the observed symptom
        // being `~/.local/state/...` on one side and a test tempdir on the
        // other. `instance_id_from_db_path` is a pure hash of the path and
        // needs no lock; only the path rendering reads the environment. Same
        // defect and same fix as `log_hint_names_the_dated_tracing_file_not_just_stderr`
        // below: the writers already take ENV_LOCK, this reader did not.
        let _guard = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());

        // The same anchoring applies to every derived local-state path.
        assert_eq!(
            socket_path(&instance_id_from_db_path(&after)),
            socket_path(&base_id)
        );
        assert_eq!(
            database_path_fingerprint(&after),
            database_path_fingerprint(base)
        );

        // A different brain is still a different daemon.
        assert_ne!(
            instance_id_from_db_path(Path::new("/data/other.lbug")),
            base_id
        );
    }

    #[test]
    fn last_successful_config_roundtrips_with_full_path_identity() {
        let temp = tempfile::tempdir().unwrap();
        with_xdg_state(temp.path(), || {
            let db = temp.path().join("db").join("brain.lbug");
            std::fs::create_dir_all(db.parent().unwrap()).unwrap();
            let config = temp.path().join("instance.toml");
            std::fs::write(&config, "instance_id = \"test\"\n").unwrap();

            let written = write_last_successful_config(&db, &config).unwrap();
            let read = read_last_successful_config(&db).unwrap();
            assert_eq!(read, written);
            assert_eq!(read.database_fingerprint.len(), 64);
            assert_eq!(
                Path::new(&read.config_path),
                std::fs::canonicalize(&config).unwrap()
            );
            assert!(
                last_successful_config_path(&db)
                    .to_string_lossy()
                    .contains(&read.database_fingerprint),
                "the state path itself must use the full fingerprint"
            );

            let replacement = temp.path().join("replacement.toml");
            std::fs::write(&replacement, "instance_id = \"replacement\"\n").unwrap();
            write_last_successful_config(&db, &replacement).unwrap();
            let entries = std::fs::read_dir(last_successful_config_dir(&db))
                .unwrap()
                .collect::<Result<Vec<_>, _>>()
                .unwrap();
            assert_eq!(entries.len(), 1, "replacement left a temp/backup artifact");
            assert_eq!(entries[0].file_name(), LAST_SUCCESSFUL_CONFIG_FILE);
        });
    }

    #[test]
    fn last_successful_config_is_isolated_and_survives_live_binding_cleanup() {
        let temp = tempfile::tempdir().unwrap();
        with_xdg_state(temp.path(), || {
            let config = temp.path().join("instance.toml");
            std::fs::write(&config, "instance_id = \"test\"\n").unwrap();
            let first = temp.path().join("first.lbug");
            let second = temp.path().join("second.lbug");
            write_last_successful_config(&first, &config).unwrap();
            write_last_successful_config(&second, &config).unwrap();
            assert_ne!(
                last_successful_config_path(&first),
                last_successful_config_path(&second)
            );

            let instance = instance_id_from_db_path(&first);
            let _ = remove_effective_config_binding(&instance);
            assert!(read_last_successful_config(&first).is_ok());
        });
    }

    #[cfg(unix)]
    #[test]
    fn last_successful_config_enforces_private_modes_and_fingerprint() {
        use std::os::unix::fs::PermissionsExt;

        let temp = tempfile::tempdir().unwrap();
        with_xdg_state(temp.path(), || {
            let db = temp.path().join("brain.lbug");
            let config = temp.path().join("instance.toml");
            std::fs::write(&config, "instance_id = \"test\"\n").unwrap();
            write_last_successful_config(&db, &config).unwrap();
            let path = last_successful_config_path(&db);
            let parent = path.parent().unwrap();
            assert_eq!(
                std::fs::metadata(parent).unwrap().permissions().mode() & 0o777,
                0o700
            );
            assert_eq!(
                std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                0o600
            );

            let mut record = read_last_successful_config(&db).unwrap();
            record.database_fingerprint = "0".repeat(64);
            std::fs::write(&path, serde_json::to_vec(&record).unwrap()).unwrap();
            assert!(matches!(
                read_last_successful_config(&db),
                Err(LastSuccessfulConfigError::FingerprintMismatch { .. })
            ));

            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o640)).unwrap();
            assert!(matches!(
                read_last_successful_config(&db),
                Err(LastSuccessfulConfigError::Unsafe { .. })
            ));
        });
    }

    #[test]
    fn last_successful_config_remove_is_idempotent() {
        let temp = tempfile::tempdir().unwrap();
        with_xdg_state(temp.path(), || {
            let db = temp.path().join("brain.lbug");
            let config = temp.path().join("instance.toml");
            std::fs::write(&config, "instance_id = \"test\"\n").unwrap();
            write_last_successful_config(&db, &config).unwrap();
            remove_last_successful_config(&db).unwrap();
            remove_last_successful_config(&db).unwrap();
            assert!(matches!(
                read_last_successful_config(&db),
                Err(LastSuccessfulConfigError::Absent { .. })
            ));
        });
    }

    #[cfg(unix)]
    #[test]
    fn last_successful_config_rejects_corrupt_version_oversize_and_symlink() {
        use std::os::unix::fs::PermissionsExt;

        let temp = tempfile::tempdir().unwrap();
        with_xdg_state(temp.path(), || {
            let db = temp.path().join("brain.lbug");
            let config = temp.path().join("instance.toml");
            std::fs::write(&config, "instance_id = \"test\"\n").unwrap();
            write_last_successful_config(&db, &config).unwrap();
            let path = last_successful_config_path(&db);

            std::fs::write(&path, b"not-json").unwrap();
            assert!(matches!(
                read_last_successful_config(&db),
                Err(LastSuccessfulConfigError::Corrupt { .. })
            ));

            let record = LastSuccessfulConfig::new(&db, &config).unwrap();
            let unsupported = LastSuccessfulConfig {
                version: LAST_SUCCESSFUL_CONFIG_VERSION + 1,
                ..record
            };
            std::fs::write(&path, serde_json::to_vec(&unsupported).unwrap()).unwrap();
            assert!(matches!(
                read_last_successful_config(&db),
                Err(LastSuccessfulConfigError::UnsupportedVersion { .. })
            ));

            std::fs::write(
                &path,
                vec![b' '; LAST_SUCCESSFUL_CONFIG_MAX_BYTES as usize + 1],
            )
            .unwrap();
            assert!(matches!(
                read_last_successful_config(&db),
                Err(LastSuccessfulConfigError::TooLarge { .. })
            ));

            std::fs::remove_file(&path).unwrap();
            let target = temp.path().join("target.json");
            std::fs::write(&target, b"{}").unwrap();
            std::os::unix::fs::symlink(&target, &path).unwrap();
            assert!(matches!(
                read_last_successful_config(&db),
                Err(LastSuccessfulConfigError::Unsafe { .. })
            ));

            std::fs::remove_file(&path).unwrap();
            std::fs::write(&path, serde_json::to_vec(&unsupported).unwrap()).unwrap();
            std::fs::set_permissions(
                path.parent().unwrap(),
                std::fs::Permissions::from_mode(0o755),
            )
            .unwrap();
            assert!(matches!(
                read_last_successful_config(&db),
                Err(LastSuccessfulConfigError::Unsafe { .. })
            ));
        });
    }

    #[test]
    fn effective_config_binding_paths_are_isolated_per_instance() {
        let temp = tempfile::tempdir().unwrap();
        with_xdg_runtime(temp.path(), || {
            let first = effective_config_binding_path("instance-a");
            let second = effective_config_binding_path("instance-b");
            assert_ne!(first, second);
            assert_eq!(first.file_name().unwrap(), EFFECTIVE_CONFIG_BINDING_FILE);
            assert!(first.starts_with(runtime_dir("instance-a")));
            assert!(second.starts_with(runtime_dir("instance-b")));

            let first_binding =
                EffectiveConfigBinding::new(101, EffectiveConfigBindingSource::CompiledDefaults);
            let second_binding = EffectiveConfigBinding::new(
                202,
                EffectiveConfigBindingSource::Configured {
                    path: "/second.toml".to_string(),
                },
            );
            write_effective_config_binding("instance-a", &first_binding).unwrap();
            write_effective_config_binding("instance-b", &second_binding).unwrap();
            assert_eq!(
                read_effective_config_binding("instance-a").unwrap(),
                first_binding
            );
            assert_eq!(
                read_effective_config_binding("instance-b").unwrap(),
                second_binding
            );
        });
    }

    #[test]
    fn effective_config_binding_roundtrips_configured_and_defaults() {
        let temp = tempfile::tempdir().unwrap();
        with_xdg_runtime(temp.path(), || {
            let configured = EffectiveConfigBinding::new(
                41,
                EffectiveConfigBindingSource::Configured {
                    path: "/canonical/instance.toml".to_string(),
                },
            );
            write_effective_config_binding("roundtrip", &configured).unwrap();
            assert_eq!(
                read_effective_config_binding_for_verified_pid("roundtrip", 41).unwrap(),
                configured
            );

            let defaults =
                EffectiveConfigBinding::new(42, EffectiveConfigBindingSource::CompiledDefaults);
            write_effective_config_binding("roundtrip", &defaults).unwrap();
            assert_eq!(
                read_effective_config_binding_for_verified_pid("roundtrip", 42).unwrap(),
                defaults
            );
        });
    }

    #[test]
    fn effective_config_binding_reports_absent_corrupt_version_and_pid_errors() {
        let temp = tempfile::tempdir().unwrap();
        with_xdg_runtime(temp.path(), || {
            assert!(matches!(
                read_effective_config_binding("errors"),
                Err(EffectiveConfigBindingError::Absent { .. })
            ));

            let binding =
                EffectiveConfigBinding::new(7, EffectiveConfigBindingSource::CompiledDefaults);
            write_effective_config_binding("errors", &binding).unwrap();
            let path = effective_config_binding_path("errors");
            std::fs::write(&path, b"not json").unwrap();
            assert!(matches!(
                read_effective_config_binding("errors"),
                Err(EffectiveConfigBindingError::Corrupt { .. })
            ));

            std::fs::write(
                &path,
                br#"{"version":99,"pid":7,"effective_config":{"source":"compiled_defaults"}}"#,
            )
            .unwrap();
            assert!(matches!(
                read_effective_config_binding("errors"),
                Err(EffectiveConfigBindingError::UnsupportedVersion {
                    found: 99,
                    supported: EFFECTIVE_CONFIG_BINDING_VERSION,
                    ..
                })
            ));

            write_effective_config_binding("errors", &binding).unwrap();
            assert!(matches!(
                read_effective_config_binding_for_verified_pid("errors", 8),
                Err(EffectiveConfigBindingError::PidMismatch {
                    expected: 8,
                    found: 7,
                    ..
                })
            ));
        });
    }

    #[test]
    fn effective_config_binding_replacement_leaves_one_complete_record() {
        let temp = tempfile::tempdir().unwrap();
        with_xdg_runtime(temp.path(), || {
            for pid in 1..=20 {
                let binding = EffectiveConfigBinding::new(
                    pid,
                    EffectiveConfigBindingSource::Configured {
                        path: format!("/config/{pid}.toml"),
                    },
                );
                write_effective_config_binding("replace", &binding).unwrap();
                assert_eq!(read_effective_config_binding("replace").unwrap(), binding);
            }
            let parent = effective_config_binding_path("replace")
                .parent()
                .unwrap()
                .to_path_buf();
            let entries = std::fs::read_dir(parent)
                .unwrap()
                .collect::<Result<Vec<_>, _>>()
                .unwrap();
            assert_eq!(entries.len(), 1, "atomic replacement left a temp artifact");
            assert_eq!(entries[0].file_name(), EFFECTIVE_CONFIG_BINDING_FILE);
        });
    }

    #[test]
    fn effective_config_binding_retries_stale_temp_name_collision() {
        let temp = tempfile::tempdir().unwrap();
        with_xdg_runtime(temp.path(), || {
            let path = effective_config_binding_path("collision");
            let parent = path.parent().unwrap();
            std::fs::create_dir_all(parent).unwrap();
            let sequence =
                EFFECTIVE_CONFIG_TEMP_SEQUENCE.load(std::sync::atomic::Ordering::Relaxed);
            let stale_temp = effective_config_temp_path(parent, sequence);
            std::fs::write(&stale_temp, b"orphan from crashed daemon").unwrap();
            let binding =
                EffectiveConfigBinding::new(7, EffectiveConfigBindingSource::CompiledDefaults);

            write_effective_config_binding("collision", &binding).unwrap();

            assert_eq!(read_effective_config_binding("collision").unwrap(), binding);
            assert!(
                stale_temp.exists(),
                "writer must not overwrite stale temp files"
            );
        });
    }

    #[cfg(unix)]
    #[test]
    fn effective_config_binding_is_private_on_unix() {
        use std::os::unix::fs::PermissionsExt;

        let temp = tempfile::tempdir().unwrap();
        with_xdg_runtime(temp.path(), || {
            let binding =
                EffectiveConfigBinding::new(7, EffectiveConfigBindingSource::CompiledDefaults);
            write_effective_config_binding("permissions", &binding).unwrap();
            let mode = std::fs::metadata(effective_config_binding_path("permissions"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600);
        });
    }

    #[cfg(unix)]
    #[test]
    fn effective_config_binding_secures_or_rejects_precreated_runtime_dir() {
        use std::os::unix::fs::PermissionsExt;

        let temp = tempfile::tempdir().unwrap();
        let runtime = temp.path().join("runtime");
        std::fs::create_dir(&runtime).unwrap();
        std::fs::set_permissions(&runtime, std::fs::Permissions::from_mode(0o777)).unwrap();
        secure_effective_config_runtime_dir_for_owner(&runtime, unsafe { libc::geteuid() })
            .unwrap();
        assert_eq!(
            std::fs::metadata(&runtime).unwrap().permissions().mode() & 0o777,
            0o700
        );

        let error = secure_effective_config_runtime_dir_for_owner(
            &runtime,
            unsafe { libc::geteuid() }.saturating_add(1),
        )
        .unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::PermissionDenied);

        let target = temp.path().join("target");
        let linked = temp.path().join("linked");
        std::fs::create_dir(&target).unwrap();
        std::os::unix::fs::symlink(&target, &linked).unwrap();
        let error =
            secure_effective_config_runtime_dir_for_owner(&linked, unsafe { libc::geteuid() })
                .unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::PermissionDenied);
    }

    #[cfg(unix)]
    #[test]
    fn effective_config_binding_reader_rejects_unsafe_mode_and_oversize() {
        use std::os::unix::fs::PermissionsExt;

        let temp = tempfile::tempdir().unwrap();
        with_xdg_runtime(temp.path(), || {
            let binding =
                EffectiveConfigBinding::new(7, EffectiveConfigBindingSource::CompiledDefaults);
            write_effective_config_binding("unsafe", &binding).unwrap();
            let path = effective_config_binding_path("unsafe");
            let parent = path.parent().unwrap();
            std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o755)).unwrap();
            assert!(matches!(
                read_effective_config_binding("unsafe"),
                Err(EffectiveConfigBindingError::Unsafe { .. })
            ));
            std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700)).unwrap();

            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
            assert!(matches!(
                read_effective_config_binding("unsafe"),
                Err(EffectiveConfigBindingError::Unsafe { .. })
            ));

            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
            std::fs::write(
                &path,
                vec![b' '; EFFECTIVE_CONFIG_BINDING_MAX_BYTES as usize + 1],
            )
            .unwrap();
            assert!(matches!(
                read_effective_config_binding("unsafe"),
                Err(EffectiveConfigBindingError::TooLarge { .. })
            ));
        });
    }

    #[test]
    fn legacy_runtime_cleanup_removes_effective_config_binding() {
        let temp = tempfile::tempdir().unwrap();
        with_xdg_runtime(temp.path(), || {
            let db_path = temp.path().join("brain.lbug");
            let old_id = legacy_instance_id_from_db_path(&db_path);
            assert_ne!(old_id, instance_id_from_db_path(&db_path));
            let binding =
                EffectiveConfigBinding::new(7, EffectiveConfigBindingSource::CompiledDefaults);
            write_effective_config_binding(&old_id, &binding).unwrap();
            let binding_path = effective_config_binding_path(&old_id);
            assert!(binding_path.exists());

            stop_legacy_hash_daemon(&db_path);

            assert!(!binding_path.exists());
            assert!(!runtime_dir(&old_id).exists());
        });
    }

    /// Review finding: the previous test only proved the two hashes differ,
    /// which does not show that a migration actually retires anything. This
    /// exercises the shared runtime path — the same one both migrations use —
    /// against seeded artifacts.
    #[test]
    fn retiring_a_superseded_identity_removes_its_runtime_artifacts() {
        let temp = tempfile::tempdir().unwrap();
        with_xdg_runtime(temp.path(), || {
            let old_id = "aaaabbbb";
            let new_id = "ccccdddd";
            let binding =
                EffectiveConfigBinding::new(7, EffectiveConfigBindingSource::CompiledDefaults);
            write_effective_config_binding(old_id, &binding).unwrap();
            let binding_path = effective_config_binding_path(old_id);
            assert!(binding_path.exists(), "fixture must seed the old binding");

            retire_daemon_under_old_identity(old_id, new_id, "test migration").unwrap();

            assert!(
                !binding_path.exists(),
                "the superseded identity's config binding must be removed"
            );
            assert!(
                !runtime_dir(old_id).exists(),
                "the superseded identity's runtime dir must be removed"
            );
        });
    }

    /// Coinciding ids mean there is nothing to migrate, and the helper must
    /// not touch a HEALTHY daemon's artifacts.
    #[test]
    fn retiring_is_a_no_op_when_the_identity_did_not_change() {
        let temp = tempfile::tempdir().unwrap();
        with_xdg_runtime(temp.path(), || {
            let id = "eeeeffff";
            let binding =
                EffectiveConfigBinding::new(7, EffectiveConfigBindingSource::CompiledDefaults);
            write_effective_config_binding(id, &binding).unwrap();
            let binding_path = effective_config_binding_path(id);

            retire_daemon_under_old_identity(id, id, "same identity").unwrap();

            assert!(
                binding_path.exists(),
                "an unchanged identity must not have its live artifacts reaped"
            );
        });
    }

    /// `gc` identifies a daemon's database from its boot line, and TWO writers
    /// record that boot in DIFFERENT formats: stderr (captured by launchd into
    /// the undated `daemon.log`) and the tracing subscriber (into
    /// `daemon.log.<date>`). Only the stderr form was parsed, so a daemon with
    /// no launchd stderr sink — on macOS, every daemon started without a plist
    /// — was reported "not identifiable" and never reached the write-lock check
    /// that spares a LIVE daemon.
    #[test]
    fn a_daemon_boot_line_is_read_in_either_format() {
        // stderr / launchd form.
        assert_eq!(
            db_path_from_daemon_log("[daemon] starting for /data/brain.lbug (instance abc)\n"),
            Some(PathBuf::from("/data/brain.lbug"))
        );
        // tracing / rolling-appender form.
        assert_eq!(
            db_path_from_daemon_log(
                "2026-08-21T05:25:56.892743Z  INFO nestweaver_daemon::server: \
                 daemon process starting db=/data/brain.lbug instance=gcenv-44a308df\n"
            ),
            Some(PathBuf::from("/data/brain.lbug"))
        );
        // A path containing the suffix must still resolve: both formats anchor
        // on the LAST occurrence.
        assert_eq!(
            db_path_from_daemon_log(
                "... daemon process starting db=/data/weird instance=x/brain.lbug instance=abc\n"
            ),
            Some(PathBuf::from("/data/weird instance=x/brain.lbug"))
        );
        // Unrelated log content names no database.
        assert_eq!(db_path_from_daemon_log("nothing to see here\n"), None);
        assert_eq!(db_path_from_daemon_log(""), None);
    }

    #[test]
    fn instance_id_is_8_hex_chars() {
        let path = Path::new("/home/user/.local/share/nestweaver/my-brain/brain.lbug");
        let id = instance_id_from_db_path(path);
        assert_eq!(
            id.len(),
            8,
            "instance_id should be exactly 8 hex chars, got '{id}'"
        );
        assert!(
            id.chars().all(|c| c.is_ascii_hexdigit()),
            "instance_id should be hex only, got '{id}'"
        );
    }

    #[test]
    fn instance_id_different_for_different_paths() {
        let id_a = instance_id_from_db_path(Path::new("/a/foo/brain.lbug"));
        let id_b = instance_id_from_db_path(Path::new("/b/foo/brain.lbug"));
        assert_ne!(
            id_a, id_b,
            "different paths with same dir name must produce different IDs"
        );
    }

    #[test]
    fn instance_id_stable_for_same_path() {
        let path = Path::new("/some/stable/path/brain.lbug");
        let id1 = instance_id_from_db_path(path);
        let id2 = instance_id_from_db_path(path);
        assert_eq!(id1, id2, "same path must produce same ID");
    }

    #[cfg(unix)]
    #[test]
    fn instance_id_canonicalizes_parent_for_missing_db() {
        let tmp = tempfile::tempdir().unwrap();
        let real_parent = tmp.path().join("real");
        let linked_parent = tmp.path().join("linked");
        std::fs::create_dir(&real_parent).unwrap();
        std::os::unix::fs::symlink(&real_parent, &linked_parent).unwrap();

        let via_real = real_parent.join("missing.lbug");
        let via_link = linked_parent.join("missing.lbug");

        assert_eq!(
            canonical_db_path(&via_link),
            canonical_db_path(&via_real),
            "missing DB paths should canonicalize through their parent"
        );
        assert_eq!(
            instance_id_from_db_path(&via_link),
            instance_id_from_db_path(&via_real),
            "socket instance ID should not depend on symlink spelling"
        );
    }

    #[test]
    fn instance_id_fallback_for_bare_filename() {
        let path = Path::new("brain.lbug");
        let id = instance_id_from_db_path(path);
        assert_eq!(id.len(), 8);
        assert!(id.chars().all(|c| c.is_ascii_hexdigit()));
    }

    #[test]
    fn instance_label_includes_parent_dir() {
        let path = Path::new("/home/user/.local/share/nestweaver/my-brain/brain.lbug");
        let label = instance_label_from_db_path(path);
        assert!(
            label.starts_with("my-brain-"),
            "label should include parent dir name, got '{label}'"
        );
        assert!(label.len() <= 30, "label should be short, got '{label}'");
    }

    #[test]
    fn socket_path_under_sun_len() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        unsafe {
            std::env::remove_var("XDG_RUNTIME_DIR");
        }
        let id = "a1b2c3d4"; // 8-char hash
        let sock = socket_path(id);
        let path_len = sock.as_os_str().len();
        assert!(
            path_len < 104,
            "socket path must be < 104 bytes for macOS, got {path_len}: {}",
            sock.display()
        );
    }

    #[test]
    fn runtime_dir_ignores_tmpdir() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        unsafe {
            std::env::remove_var("XDG_RUNTIME_DIR");
        }
        let dir_before = runtime_dir("test1234");
        // A real directory, not a bogus path: TMPDIR is process-global, and a
        // sibling test that allocates a tempdir while this one holds the lock
        // (tempfile reads TMPDIR without taking ENV_LOCK) must keep working.
        let alternate = tempfile::tempdir().unwrap();
        let previous = std::env::var_os("TMPDIR");
        unsafe {
            std::env::set_var("TMPDIR", alternate.path());
        }
        let dir_after = runtime_dir("test1234");
        unsafe {
            match previous {
                Some(value) => std::env::set_var("TMPDIR", value),
                None => std::env::remove_var("TMPDIR"),
            }
        }
        assert_eq!(
            dir_before, dir_after,
            "runtime_dir must not change when TMPDIR changes"
        );
    }

    /// nw-829. The candidate list is the shared one: primary first, then the
    /// legacy state-dir socket, on every platform (not just macOS).
    #[test]
    fn socket_candidates_include_the_legacy_state_dir_socket() {
        use nestweaver_schema::runtime_paths as rp;
        let id = "legacy01";
        let dirs = rp::runtime_candidate_dirs_with(None, Some(PathBuf::from("/run/user/7")), id);
        let sockets = socket_candidates_in(id, &dirs);
        assert_eq!(
            sockets,
            vec![
                PathBuf::from("/run/user/7/nestweaver/legacy01/daemon.sock"),
                rp::state_runtime_dir(id).join("daemon.sock"),
            ]
        );
    }

    #[test]
    fn runtime_dir_uses_xdg_when_set() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        unsafe {
            std::env::set_var("XDG_RUNTIME_DIR", "/run/user/1000");
        }
        let dir = runtime_dir("abcd1234");
        assert_eq!(dir, PathBuf::from("/run/user/1000/nestweaver/abcd1234"));
        unsafe {
            std::env::remove_var("XDG_RUNTIME_DIR");
        }
    }

    /// nw-729. The launchd job does not see the caller's XDG_RUNTIME_DIR, so
    /// its socket must stay on the state-dir path even while a client is
    /// pointed at a different runtime dir.
    #[test]
    fn launchd_runtime_dir_ignores_xdg_runtime_dir() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let previous = std::env::var_os("XDG_RUNTIME_DIR");
        let id = "xdghide1";
        // XDG set: the first two candidates do not depend on /run/user (nw-829).
        unsafe {
            std::env::set_var("XDG_RUNTIME_DIR", "/tmp/nw-xdg-hide-test");
        }
        assert_eq!(
            runtime_dir(id),
            PathBuf::from("/tmp/nw-xdg-hide-test/nestweaver/xdghide1")
        );
        assert_ne!(launchd_runtime_dir(id), runtime_dir(id));
        assert!(
            !launchd_runtime_dir(id).starts_with("/tmp/nw-xdg-hide-test"),
            "supervised runtime dir must not follow the caller's XDG_RUNTIME_DIR"
        );
        // The supervised/legacy state-dir socket and pidfile are a second
        // candidate on every platform, not only macOS (nw-829).
        let candidates = daemon_socket_candidates(id);
        assert_eq!(
            &candidates[..2],
            &[socket_path(id), launchd_socket_path(id)]
        );
        // Linux may additionally discover the owned /run/user socket.
        assert!((2..=3).contains(&candidates.len()));
        let unique: std::collections::HashSet<_> = candidates.iter().collect();
        assert_eq!(unique.len(), candidates.len());
        #[cfg(target_os = "linux")]
        if candidates.len() == 3 {
            assert_eq!(
                candidates[2],
                PathBuf::from(format!(
                    "/run/user/{}/nestweaver/{id}/daemon.sock",
                    unsafe { libc::geteuid() }
                ))
            );
        }
        assert_eq!(pidfile_candidates(id).len(), candidates.len());
        unsafe {
            match previous {
                Some(value) => std::env::set_var("XDG_RUNTIME_DIR", value),
                None => std::env::remove_var("XDG_RUNTIME_DIR"),
            }
        }
    }

    /// nw-729. `daemon start` creates the caller's runtime dir before it
    /// discovers the launchd job, and umask makes that dir 0755. The binding
    /// read must still return the supervised record for the verified PID
    /// instead of failing closed on the directory this process just created.
    #[cfg(target_os = "macos")]
    #[test]
    fn verified_pid_binding_ignores_an_unsafe_foreign_runtime_dir() {
        struct RemoveOnDrop(PathBuf);
        impl Drop for RemoveOnDrop {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        use std::os::unix::fs::PermissionsExt;

        let id = "t729bind";
        let xdg = std::env::temp_dir().join("nw-t729bind-xdg");
        let _cleanup_xdg = RemoveOnDrop(xdg.clone());
        let caller_dir = xdg.join("nestweaver").join(id);
        std::fs::create_dir_all(&caller_dir).unwrap();
        std::fs::set_permissions(&caller_dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        let supervised_dir = launchd_runtime_dir(id);
        let _cleanup_supervised = RemoveOnDrop(supervised_dir.clone());
        std::fs::create_dir_all(&supervised_dir).unwrap();
        std::fs::set_permissions(&supervised_dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        let binding =
            EffectiveConfigBinding::new(4242, EffectiveConfigBindingSource::CompiledDefaults);
        let bytes = serde_json::to_vec(&binding).unwrap();
        let binding_path = supervised_dir.join(EFFECTIVE_CONFIG_BINDING_FILE);
        {
            use std::io::Write;
            use std::os::unix::fs::OpenOptionsExt;
            let mut file = std::fs::OpenOptions::new()
                .create(true)
                .write(true)
                .truncate(true)
                .mode(0o600)
                .open(&binding_path)
                .unwrap();
            file.write_all(&bytes).unwrap();
        }
        with_xdg_runtime(&xdg, || {
            let read = read_effective_config_binding_for_verified_pid(id, 4242)
                .expect("supervised binding must win over an unsafe caller dir");
            assert_eq!(read.pid, 4242);
            assert!(matches!(
                read.effective_config,
                EffectiveConfigBindingSource::CompiledDefaults
            ));
        });
    }

    #[cfg(unix)]
    fn write_test_config_binding(dir: &Path, pid: u32) {
        use std::os::unix::fs::PermissionsExt;
        std::fs::create_dir_all(dir).unwrap();
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        let path = dir.join(EFFECTIVE_CONFIG_BINDING_FILE);
        let binding =
            EffectiveConfigBinding::new(pid, EffectiveConfigBindingSource::CompiledDefaults);
        std::fs::write(&path, serde_json::to_vec(&binding).unwrap()).unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn verified_pid_binding_uses_shared_state_candidate() {
        use std::os::unix::fs::PermissionsExt;
        let scratch = tempfile::tempdir().unwrap();
        with_xdg_state_and_runtime(
            &scratch.path().join("state"),
            &scratch.path().join("client"),
            || {
                let id = "candidate-binding";
                let state = nestweaver_schema::runtime_paths::state_runtime_dir(id);
                write_test_config_binding(&state, 4242);
                assert_ne!(state, runtime_dir(id));
                assert_eq!(
                    read_effective_config_binding_for_verified_pid(id, 4242)
                        .unwrap()
                        .pid,
                    4242
                );

                // A directory created by the caller must not hide the actual daemon binding.
                let primary = runtime_dir(id);
                std::fs::create_dir_all(&primary).unwrap();
                std::fs::set_permissions(&primary, std::fs::Permissions::from_mode(0o755)).unwrap();
                assert_eq!(
                    read_effective_config_binding_for_verified_pid(id, 4242)
                        .unwrap()
                        .pid,
                    4242
                );

                // Nor may a stale record for a different daemon win over verified identity.
                write_test_config_binding(&primary, 7);
                assert_eq!(
                    read_effective_config_binding_for_verified_pid(id, 4242)
                        .unwrap()
                        .pid,
                    4242
                );
            },
        );
    }

    #[cfg(unix)]
    #[test]
    fn verified_pid_binding_candidates_preserve_primary_errors() {
        use std::os::unix::fs::PermissionsExt;
        let scratch = tempfile::tempdir().unwrap();
        with_xdg_state_and_runtime(
            &scratch.path().join("state"),
            &scratch.path().join("client"),
            || {
                let id = "candidate-errors";
                let state = nestweaver_schema::runtime_paths::state_runtime_dir(id);
                write_test_config_binding(&state, 7);
                assert!(matches!(
                    read_effective_config_binding_for_verified_pid(id, 4242),
                    Err(EffectiveConfigBindingError::Absent { .. })
                ));
                let primary = runtime_dir(id);
                write_test_config_binding(&primary, 8);
                assert!(matches!(
                    read_effective_config_binding_for_verified_pid(id, 4242),
                    Err(EffectiveConfigBindingError::PidMismatch { found: 8, .. })
                ));
                std::fs::set_permissions(&primary, std::fs::Permissions::from_mode(0o755)).unwrap();
                assert!(matches!(
                    read_effective_config_binding_for_verified_pid(id, 4242),
                    Err(EffectiveConfigBindingError::Unsafe { .. })
                ));

                // A matching alternate cannot suppress malformed authoritative caller metadata.
                write_test_config_binding(&state, 4242);
                write_test_config_binding(&primary, 4242);
                std::fs::write(primary.join(EFFECTIVE_CONFIG_BINDING_FILE), b"not JSON").unwrap();
                assert!(matches!(
                    read_effective_config_binding_for_verified_pid(id, 4242),
                    Err(EffectiveConfigBindingError::Corrupt { .. })
                ));
            },
        );
    }

    #[test]
    fn socket_path_is_under_runtime_dir() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        unsafe {
            std::env::remove_var("XDG_RUNTIME_DIR");
        }
        let sock = socket_path("test1234");
        assert!(sock.ends_with("daemon.sock"));
        assert!(sock.starts_with(runtime_dir("test1234")));
    }

    /// LOW (SUN_LEN): an over-long runtime dir must not produce an unbindable
    /// socket path — fall back to a short /tmp-based one (and create it).
    #[test]
    fn socket_path_falls_back_to_tmp_when_over_sun_len() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let long = format!("/run/user/{}", "x".repeat(120));
        unsafe {
            std::env::set_var("XDG_RUNTIME_DIR", &long);
        }
        let sock = socket_path("test1234");
        unsafe {
            std::env::remove_var("XDG_RUNTIME_DIR");
        }
        assert!(
            sock.as_os_str().len() < 104,
            "fallback socket path must fit sun_path: {}",
            sock.display()
        );
        assert!(sock.starts_with("/tmp"), "got {}", sock.display());
        assert!(sock.ends_with("daemon.sock"));
        assert!(sock.parent().is_some_and(|p| p.exists()));
    }

    /// A closed stderr during the sun_path fallback warning must not unwind
    /// out of `socket_path`. That panic is what the CLI boundary reports as a
    /// successful stdout close, which turns a later exit 2/3 into exit 0.
    #[test]
    fn closed_stderr_during_socket_fallback_warning_still_returns_the_fallback() {
        let unrelated = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            emit_lifecycle_diagnostic(|| panic!("socket directory vanished"));
        }));
        assert!(
            unrelated.is_err(),
            "a lifecycle diagnostic must still propagate panics that are not a closed stderr"
        );

        struct ClosedStderr;
        impl std::io::Write for ClosedStderr {
            fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
                // tracing-subscriber's own fallback for a failed event write
                // is eprintln!, and that second write panics with this
                // message once stderr is already closed.
                panic!("failed printing to stderr: Broken pipe (os error 32)");
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        let fallback_root = tempfile::tempdir().unwrap();
        let long = format!("/run/user/{}", "x".repeat(120));
        let _guard = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
        let previous_runtime = std::env::var_os("XDG_RUNTIME_DIR");
        let previous_fallback = std::env::var_os("NESTWEAVER_SOCK_FALLBACK_DIR");
        unsafe {
            std::env::set_var("XDG_RUNTIME_DIR", &long);
            std::env::set_var("NESTWEAVER_SOCK_FALLBACK_DIR", fallback_root.path());
        }
        let sock = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let subscriber = tracing_subscriber::fmt()
                .with_max_level(tracing::Level::WARN)
                .with_writer(|| ClosedStderr)
                .finish();
            tracing::subscriber::with_default(subscriber, || socket_path("test1234"))
        }));
        unsafe {
            match previous_runtime {
                Some(value) => std::env::set_var("XDG_RUNTIME_DIR", value),
                None => std::env::remove_var("XDG_RUNTIME_DIR"),
            }
            match previous_fallback {
                Some(value) => std::env::set_var("NESTWEAVER_SOCK_FALLBACK_DIR", value),
                None => std::env::remove_var("NESTWEAVER_SOCK_FALLBACK_DIR"),
            }
        }
        let sock = sock.expect("closed stderr during the fallback warning must not abort");
        assert!(sock.ends_with("daemon.sock"), "{}", sock.display());
        assert!(
            sock.starts_with(fallback_root.path()),
            "fallback path must still be returned: {}",
            sock.display()
        );
        assert!(
            sock.as_os_str().len() < super::SUN_PATH_LIMIT,
            "fallback socket path must fit sun_path: {}",
            sock.display()
        );
    }

    /// The /tmp fallback dir is created mode 0700 so no other user can
    /// reach in and swap or delete our socket.
    #[test]
    fn fallback_sock_dir_created_private() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("nw-sock-test");
        let uid = unsafe { libc::getuid() };

        let status = secure_fallback_sock_dir(&dir, uid).unwrap();
        assert_eq!(status, FallbackDirStatus::Created);
        assert_eq!(
            std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777,
            0o700,
            "fallback dir must be mode 0700"
        );
        // Second call verifies without changes.
        let status = secure_fallback_sock_dir(&dir, uid).unwrap();
        assert_eq!(status, FallbackDirStatus::Verified);
    }

    /// A pre-existing dir we own but with a permissive mode is tightened
    /// to 0700 rather than trusted as-is.
    #[test]
    fn fallback_sock_dir_tightens_permissive_mode() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("nw-sock-test");
        std::fs::create_dir(&dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o777)).unwrap();
        let uid = unsafe { libc::getuid() };

        let status = secure_fallback_sock_dir(&dir, uid).unwrap();
        assert_eq!(status, FallbackDirStatus::ModeTightened);
        assert_eq!(
            std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777,
            0o700,
            "permissive fallback dir must be tightened to 0700"
        );
    }

    /// A dir owned by a DIFFERENT uid (a squat) is refused — never used.
    #[test]
    fn fallback_sock_dir_refuses_foreign_owner() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("nw-sock-test");
        std::fs::create_dir(&dir).unwrap();
        let our_uid = unsafe { libc::getuid() };
        // Simulate the squat check from the victim's perspective: the dir is
        // owned by us, but the expected uid is someone else's → mismatch.
        let err = secure_fallback_sock_dir(&dir, our_uid + 1).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::PermissionDenied);
    }

    #[test]
    fn log_path_ends_with_daemon_log() {
        let lp = log_path("test1234");
        assert!(lp.ends_with("daemon.log"));
    }

    /// The boot-failure messages used to hand operators `log_path` alone. That
    /// is the launchd stderr file; the tracing subscriber's daily rolling
    /// appender writes boot timing and startup errors to `daemon.log.<date>`
    /// instead, so the named file never contained the error being hunted.
    #[test]
    fn log_hint_names_the_dated_tracing_file_not_just_stderr() {
        // `log_hint` and `log_dir` each resolve XDG_STATE_HOME independently,
        // so without ENV_LOCK a sibling test swapping that var between the two
        // calls makes them disagree and this assertion fail — on either root,
        // depending on which way the swap lands. Every other test in this
        // module that touches the XDG roots already takes the lock; this one
        // read process-global state without it.
        let _guard = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
        let hint = log_hint("test1234");
        assert!(
            hint.contains("daemon.log.<date>"),
            "hint must point at the dated tracing file: {hint}"
        );
        assert!(
            hint.contains(&log_dir("test1234").display().to_string()),
            "hint must name the directory holding both files: {hint}"
        );
    }

    /// Set BOTH XDG roots under one ENV_LOCK acquisition. Nesting
    /// `with_xdg_state` inside `with_xdg_runtime` would deadlock: ENV_LOCK is a
    /// plain std Mutex and is not reentrant.
    fn with_xdg_state_and_runtime<T>(state: &Path, runtime: &Path, test: impl FnOnce() -> T) -> T {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
        let previous_state = std::env::var_os("XDG_STATE_HOME");
        let previous_runtime = std::env::var_os("XDG_RUNTIME_DIR");
        unsafe {
            std::env::set_var("XDG_STATE_HOME", state);
            std::env::set_var("XDG_RUNTIME_DIR", runtime);
        }
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(test));
        unsafe {
            match previous_state {
                Some(value) => std::env::set_var("XDG_STATE_HOME", value),
                None => std::env::remove_var("XDG_STATE_HOME"),
            }
            match previous_runtime {
                Some(value) => std::env::set_var("XDG_RUNTIME_DIR", value),
                None => std::env::remove_var("XDG_RUNTIME_DIR"),
            }
        }
        match result {
            Ok(value) => value,
            Err(panic) => std::panic::resume_unwind(panic),
        }
    }

    #[cfg(unix)]
    #[test]
    fn gc_spares_spawn_handshakes_and_collects_unrelated_orphans() {
        let scratch = tempfile::tempdir().unwrap();
        let roots = DaemonGcRoots {
            state: scratch.path().join("state"),
            runtime: Some(scratch.path().join("runtime")),
            socket_fallback: scratch.path().join("fallback"),
        };
        for name in ["aaaaaaaa", "bbbbbbbb"] {
            let state = roots.state.join(name);
            let database = scratch.path().join(format!("missing-gc-{name}.lbug"));
            std::fs::create_dir_all(&state).unwrap();
            std::fs::write(
                state.join("daemon.log"),
                format!(
                    "[daemon] starting for {} (instance label-{name})\n",
                    database.display()
                ),
            )
            .unwrap();
            std::fs::create_dir_all(roots.pidfile_root().join(name)).unwrap();
        }
        let runtime = roots.pidfile_root().join("aaaaaaaa");
        let held = gc_spawn_admission(&runtime).unwrap().unwrap();
        // Model the descriptor a concurrent fork could retain after the
        // admission owner finishes, keeping it open through the second sweep.
        let inherited = held.0.try_clone().unwrap();
        let report = gc_orphaned_daemon_dirs_in(&roots).unwrap();
        assert_eq!(report.spared_spawnlock, vec!["aaaaaaaa"]);
        assert!(runtime.join("daemon.spawnlock").exists());
        assert!(roots.state.join("aaaaaaaa").exists());
        assert!(!roots.state.join("bbbbbbbb").exists());
        assert!(!roots.pidfile_root().join("bbbbbbbb").exists());
        drop(held);
        let report = gc_orphaned_daemon_dirs_in(&roots).unwrap();
        assert!(report.removed.iter().any(|(_, name)| name == "aaaaaaaa"));
        assert!(!roots.state.join("aaaaaaaa").exists());
        assert!(!runtime.exists());
        drop(inherited);
    }

    #[cfg(unix)]
    #[test]
    fn gc_for_one_db_does_not_reap_another_instance() {
        let scratch = tempfile::tempdir().unwrap();
        let db_a = scratch.path().join("a.lbug");
        let db_b = scratch.path().join("b.lbug");
        let id_a = instance_id_from_db_path(&db_a);
        let id_b = instance_id_from_db_path(&db_b);
        assert_ne!(id_a, id_b, "distinct databases must hash to distinct ids");
        let roots = DaemonGcRoots {
            state: scratch.path().join("state"),
            runtime: Some(scratch.path().join("runtime")),
            socket_fallback: scratch.path().join("fallback"),
        };
        for (name, db) in [(&id_a, db_a.as_path()), (&id_b, db_b.as_path())] {
            let state = roots.state.join(name);
            std::fs::create_dir_all(&state).unwrap();
            std::fs::write(
                state.join("daemon.log"),
                format!(
                    "[daemon] starting for {} (instance label-{name})\n",
                    db.display()
                ),
            )
            .unwrap();
            std::fs::create_dir_all(roots.pidfile_root().join(name)).unwrap();
            std::fs::create_dir_all(roots.socket_fallback.join(name)).unwrap();
        }
        let report = gc_orphaned_daemon_dirs_filtered(&roots, Some(&db_a)).unwrap();
        assert!(
            report.removed.iter().any(|(_, name)| name == &id_a),
            "scoped gc must reap the named database's orphan: {report:?}"
        );
        assert!(
            !report.removed.iter().any(|(_, name)| name == &id_b),
            "scoped gc must not delete another instance: {report:?}"
        );
        assert!(
            !roots.state.join(&id_a).exists(),
            "named instance orphan must be gone"
        );
        assert!(
            roots.state.join(&id_b).exists(),
            "other instance dirs must remain"
        );
        assert!(roots.pidfile_root().join(&id_b).exists());
        assert!(roots.socket_fallback.join(&id_b).exists());
    }

    #[cfg(unix)]
    #[test]
    fn gc_retirement_does_not_remove_a_new_runtime_namespace() {
        let scratch = tempfile::tempdir().unwrap();
        let runtime = scratch.path().join("aaaaaaaa");
        let held = gc_spawn_admission(&runtime).unwrap().unwrap();
        retire_gc_runtime(&runtime).unwrap();
        let successor = gc_spawn_admission(&runtime).unwrap().unwrap();
        std::fs::write(runtime.join("successor"), "alive").unwrap();
        drop(held);
        assert!(runtime.join("successor").exists());
        assert!(gc_spawn_admission(&runtime).unwrap().is_none());
        drop(successor);
    }

    /// Write a state directory as a real daemon boot would leave it.
    fn seed_state_dir(instance: &str, db_path: &str) {
        let dir = log_dir(instance);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("daemon.log"),
            format!("[daemon] starting for {db_path} (instance label-{instance})\nDone: 2 notes\n"),
        )
        .unwrap();
    }

    /// A state directory holding ONLY a valid `daemon.meta.json` (empty log),
    /// as a daemon killed before its log flushed leaves it. Returns the id.
    fn seed_meta_only_state_dir(db_path: &Path) -> String {
        let instance = instance_id_from_db_path(db_path);
        let dir = log_dir(&instance);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("daemon.log"), b"").unwrap();
        write_daemon_meta(&dir, db_path, None, None).unwrap();
        instance
    }

    /// nw-101b: the tri-state probe reports `Free` for an unlocked or absent
    /// pidfile, `Held` while another descriptor holds the flock, and
    /// `Unknown` when the pidfile cannot be opened at all.
    #[cfg(unix)]
    #[test]
    fn pidfile_lock_state_reports_free_and_held() {
        use std::os::unix::fs::PermissionsExt;
        use std::os::unix::io::AsRawFd;
        let dir = tempfile::tempdir().unwrap();
        let pidfile = dir.path().join("daemon.pid");
        assert_eq!(pidfile_lock_state(&pidfile), PidfileLock::Free);
        std::fs::write(&pidfile, "not-a-pid\n").unwrap();
        assert_eq!(pidfile_lock_state(&pidfile), PidfileLock::Free);
        assert!(!pidfile_has_lock_holder(&pidfile));

        let held = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&pidfile)
            .unwrap();
        assert_eq!(unsafe { libc::flock(held.as_raw_fd(), libc::LOCK_EX) }, 0);
        assert_eq!(pidfile_lock_state(&pidfile), PidfileLock::Held);
        assert!(pidfile_has_lock_holder(&pidfile));
        unsafe {
            libc::flock(held.as_raw_fd(), libc::LOCK_UN);
        }
        assert_eq!(pidfile_lock_state(&pidfile), PidfileLock::Free);

        // Root opens anything, so the EACCES leg only runs unprivileged.
        if unsafe { libc::geteuid() } != 0 {
            let locked_dir = dir.path().join("sealed");
            std::fs::create_dir(&locked_dir).unwrap();
            let sealed = locked_dir.join("daemon.pid");
            std::fs::write(&sealed, "not-a-pid\n").unwrap();
            std::fs::set_permissions(&locked_dir, std::fs::Permissions::from_mode(0o000)).unwrap();
            let state = pidfile_lock_state(&sealed);
            std::fs::set_permissions(&locked_dir, std::fs::Permissions::from_mode(0o700)).unwrap();
            assert_eq!(state, PidfileLock::Unknown);
            assert!(!pidfile_has_lock_holder(&sealed));
        }
    }

    #[cfg(unix)]
    #[test]
    fn daemon_meta_alone_never_deletes_a_live_instance() {
        use std::os::unix::io::AsRawFd;
        let state = tempfile::tempdir().unwrap();
        let runtime = tempfile::tempdir().unwrap();
        let fallback = tempfile::tempdir().unwrap();
        with_xdg_state_and_runtime(state.path(), runtime.path(), || {
            let db = Path::new("/tmp/nw-meta-gc-live/brain.lbug");
            let instance = seed_meta_only_state_dir(db);
            let pidfile = pidfile_path(&instance);
            std::fs::create_dir_all(pidfile.parent().unwrap()).unwrap();
            std::fs::write(&pidfile, "12345\n").unwrap();
            let held = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(&pidfile)
                .unwrap();
            assert_eq!(unsafe { libc::flock(held.as_raw_fd(), libc::LOCK_EX) }, 0);
            let report = gc_orphaned_daemon_dirs_in(&scratch_gc_roots(
                state.path(),
                runtime.path(),
                fallback.path(),
            ))
            .unwrap();
            assert_eq!(report.spared, vec![instance.clone()]);
            assert!(report.unidentified.is_empty(), "{report:?}");
            assert!(report.removed.is_empty());
            assert!(log_dir(&instance).exists());
            unsafe {
                libc::flock(held.as_raw_fd(), libc::LOCK_UN);
            }
        });
    }

    #[cfg(unix)]
    #[test]
    fn daemon_meta_identifies_an_unowned_temp_instance_so_gc_can_reap_it() {
        let state = tempfile::tempdir().unwrap();
        let runtime = tempfile::tempdir().unwrap();
        let fallback = tempfile::tempdir().unwrap();
        with_xdg_state_and_runtime(state.path(), runtime.path(), || {
            let db = Path::new("/tmp/nw-meta-gc-dead/brain.lbug");
            let instance = seed_meta_only_state_dir(db);
            let report = gc_orphaned_daemon_dirs_in(&scratch_gc_roots(
                state.path(),
                runtime.path(),
                fallback.path(),
            ))
            .unwrap();
            assert!(report.unidentified.is_empty(), "{report:?}");
            assert!(report.removed.iter().any(|(_, name)| name == &instance));
            assert!(!log_dir(&instance).exists());
        });
    }

    #[cfg(unix)]
    #[test]
    fn daemon_meta_naming_an_existing_non_temp_database_is_kept() {
        let state = tempfile::tempdir().unwrap();
        let runtime = tempfile::tempdir().unwrap();
        let fallback = tempfile::tempdir().unwrap();
        let scratch = non_temp_gc_scratch();
        let db = scratch.path().join("brain.lbug");
        std::fs::write(&db, b"x").unwrap();
        assert!(!is_recorded_temp_db_path(&db));
        with_xdg_state_and_runtime(state.path(), runtime.path(), || {
            let instance = seed_meta_only_state_dir(&db);
            let report = gc_orphaned_daemon_dirs_in(&scratch_gc_roots(
                state.path(),
                runtime.path(),
                fallback.path(),
            ))
            .unwrap();
            assert_eq!(report.kept, vec![instance.clone()], "{report:?}");
            assert!(report.removed.is_empty());
            assert!(log_dir(&instance).exists());
        });
    }

    /// A stopped metadata-identified instance with a missing database in a
    /// reachable non-temp directory is still removed.
    #[cfg(unix)]
    #[test]
    fn daemon_meta_naming_a_missing_non_temp_database_is_removed_like_a_logged_one() {
        let state = tempfile::tempdir().unwrap();
        let runtime = tempfile::tempdir().unwrap();
        let fallback = tempfile::tempdir().unwrap();
        let scratch = non_temp_gc_scratch();
        let db = scratch.path().join("brain.lbug");
        assert!(!db.exists());
        with_xdg_state_and_runtime(state.path(), runtime.path(), || {
            let instance = seed_meta_only_state_dir(&db);
            let report = gc_orphaned_daemon_dirs_in(&scratch_gc_roots(
                state.path(),
                runtime.path(),
                fallback.path(),
            ))
            .unwrap();
            assert!(report.removed.iter().any(|(_, name)| name == &instance));
            assert!(!log_dir(&instance).exists());
        });
    }

    #[cfg(unix)]
    #[test]
    fn daemon_meta_spares_unavailable_database_location_and_rechecks_at_apply() {
        let state = tempfile::tempdir().unwrap();
        let runtime = tempfile::tempdir().unwrap();
        let fallback = tempfile::tempdir().unwrap();
        let scratch = non_temp_gc_scratch();
        let parent = scratch.path().join("volume");
        let db = parent.join("brain.lbug");
        std::fs::create_dir(&parent).unwrap();
        with_xdg_state_and_runtime(state.path(), runtime.path(), || {
            let instance = seed_meta_only_state_dir(&db);
            let roots = scratch_gc_roots(state.path(), runtime.path(), fallback.path());
            let deletion = plan_orphaned_daemon_dirs(&roots, None).unwrap();
            assert_eq!(
                deletion.items()[0].disposition(),
                DaemonGcDisposition::Remove
            );

            // Simulate the volume disappearing after preview but before apply.
            std::fs::rename(&parent, scratch.path().join("offline-volume")).unwrap();
            let unavailable = plan_orphaned_daemon_dirs(&roots, None).unwrap();
            assert_eq!(
                unavailable.items()[0].disposition(),
                DaemonGcDisposition::Spare
            );
            assert_eq!(
                unavailable.items()[0].reason(),
                GC_DATABASE_LOCATION_UNAVAILABLE_REASON
            );
            let actual = apply_daemon_gc_plan(&deletion).unwrap();
            assert_eq!(actual, unavailable.predicted_report());
            assert_eq!(
                actual.spared_database_location_unavailable,
                vec![(instance.clone(), db)]
            );
            assert!(actual.removed.is_empty());
            assert!(log_dir(&instance).join(DAEMON_META_FILE).is_file());
        });
    }

    #[cfg(unix)]
    #[test]
    fn gc_database_presence_requires_absence_under_a_reachable_directory() {
        let scratch = tempfile::tempdir().unwrap();
        let target = scratch.path().join("volume");
        let alias = scratch.path().join("alias");
        std::os::unix::fs::symlink(&target, &alias).unwrap();
        assert_eq!(
            gc_database_presence(&alias.join("brain.lbug")),
            GcDatabasePresence::LocationUnavailable,
            "a dangling parent does not establish absence"
        );
        std::fs::create_dir(&target).unwrap();
        assert_eq!(
            gc_database_presence(&alias.join("brain.lbug")),
            GcDatabasePresence::Missing
        );
        let file = scratch.path().join("non-directory");
        std::fs::write(&file, b"test").unwrap();
        assert_eq!(
            gc_database_presence(&file.join("brain.lbug")),
            GcDatabasePresence::LocationUnavailable,
            "a metadata error is not evidence the database was deleted"
        );
        let db_link = scratch.path().join("dangling.lbug");
        std::os::unix::fs::symlink(target.join("unavailable/brain.lbug"), &db_link).unwrap();
        assert_eq!(gc_database_presence(&db_link), GcDatabasePresence::Present);
    }

    #[cfg(unix)]
    #[test]
    fn gc_database_presence_preserves_unavailable_publication_alias() {
        use nestweaver_engine::publication::{current_pointer_path, default_publication_root};

        let scratch = tempfile::tempdir().unwrap();
        let anchor = scratch.path().join("brain.lbug");
        let root = default_publication_root(&anchor);
        let volume = scratch.path().join("volume");
        assert_eq!(gc_database_presence(&anchor), GcDatabasePresence::Missing);
        std::fs::create_dir(&root).unwrap();
        assert_eq!(gc_database_presence(&anchor), GcDatabasePresence::Missing);
        std::fs::remove_dir(&root).unwrap();
        std::os::unix::fs::symlink(&volume, &root).unwrap();
        assert_eq!(
            gc_database_presence(&anchor),
            GcDatabasePresence::LocationUnavailable
        );

        std::fs::create_dir(&volume).unwrap();
        assert_eq!(gc_database_presence(&anchor), GcDatabasePresence::Missing);
        std::fs::write(current_pointer_path(&volume), b"publication data").unwrap();
        assert_eq!(gc_database_presence(&anchor), GcDatabasePresence::Present);

        // A malformed or stale slot path can fail with ENOTDIR while CURRENT
        // still establishes that the logical database is present.
        let slot = root.join("slots/old-slot/graph.lbug");
        std::fs::write(volume.join("slots"), b"not a directory").unwrap();
        assert_eq!(gc_database_presence(&slot), GcDatabasePresence::Present);
        std::fs::remove_file(current_pointer_path(&volume)).unwrap();
        std::fs::write(&anchor, b"standalone database").unwrap();
        assert_eq!(gc_database_presence(&slot), GcDatabasePresence::Present);
    }

    #[cfg(unix)]
    #[test]
    fn daemon_meta_instance_holding_the_database_write_lock_is_spared() {
        let state = tempfile::tempdir().unwrap();
        let runtime = tempfile::tempdir().unwrap();
        let fallback = tempfile::tempdir().unwrap();
        let db_dir = tempfile::tempdir().unwrap();
        // A temp database, so the temp rule alone would make it a reap
        // candidate; only the held write lock spares it.
        let db = db_dir.path().join("brain.lbug");
        std::fs::write(&db, b"not really a database").unwrap();
        assert!(is_temp_db_path(&db));
        let holder = fork_write_lock_holder(&db);
        let (instance, report) = with_xdg_state_and_runtime(state.path(), runtime.path(), || {
            let instance = seed_meta_only_state_dir(&db);
            let report = gc_orphaned_daemon_dirs_in(&scratch_gc_roots(
                state.path(),
                runtime.path(),
                fallback.path(),
            ))
            .unwrap();
            assert!(log_dir(&instance).exists());
            (instance, report)
        });
        reap(holder);
        assert_eq!(report.spared, vec![instance.clone()], "{report:?}");
        assert_eq!(
            report.spared_database_write_lock,
            vec![(instance, Some(holder))]
        );
        assert!(report.removed.is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn daemon_meta_instance_holding_a_spawn_lock_is_spared() {
        let state = tempfile::tempdir().unwrap();
        let runtime = tempfile::tempdir().unwrap();
        let fallback = tempfile::tempdir().unwrap();
        let db = Path::new("/tmp/nw-meta-gc-spawn/brain.lbug");
        with_xdg_state_and_runtime(state.path(), runtime.path(), || {
            let instance = seed_meta_only_state_dir(db);
            let runtime_instance = runtime_dir(&instance);
            let held = gc_spawn_admission(&runtime_instance).unwrap().unwrap();
            let report = gc_orphaned_daemon_dirs_in(&scratch_gc_roots(
                state.path(),
                runtime.path(),
                fallback.path(),
            ))
            .unwrap();
            assert_eq!(
                report.spared_spawnlock,
                vec![instance.clone()],
                "{report:?}"
            );
            assert!(report.removed.is_empty());
            assert!(log_dir(&instance).exists());
            drop(held);
        });
    }

    /// Write a runtime directory as a real daemon boot would leave it
    /// (pidfile + a leftover spawnlock), returning its path.
    fn seed_runtime_dir(instance: &str) -> PathBuf {
        let dir = runtime_dir(instance);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("daemon.pid"), b"12345\n").unwrap();
        std::fs::write(dir.join("daemon.spawnlock"), b"").unwrap();
        dir
    }

    /// Write a socket-fallback directory as the sun_path fallback would leave
    /// it (the socket file itself is unlinked at shutdown; the dir survives).
    fn seed_fallback_dir(fallback_root: &Path, instance: &str) -> PathBuf {
        let dir = fallback_root.join(instance);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// A scratch authority registry with the private mode the sweep requires.
    fn private_authority_registry() -> tempfile::TempDir {
        use std::os::unix::fs::PermissionsExt;
        let registry = tempfile::tempdir().unwrap();
        std::fs::set_permissions(registry.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        registry
    }

    /// An empty record as every pre-v1 binary wrote it, backdated a month.
    fn seed_legacy_authority_record(registry: &Path, key: &str) {
        use std::os::unix::fs::PermissionsExt;
        let path = registry.join(key);
        std::fs::write(&path, b"").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        let month_ago = std::time::SystemTime::now() - std::time::Duration::from_secs(30 * 86_400);
        std::fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(month_ago)
            .unwrap();
    }

    /// A publication database: the base path plus slots and journals below
    /// `<db>.publications`, the shape kory-brain uses.
    fn seed_publication_database(dir: &Path) -> (PathBuf, PathBuf, PathBuf, PathBuf) {
        let base = dir.join("brain.lbug");
        let root = dir.join("brain.lbug.publications");
        let slot = root
            .join("slots")
            .join("8b0c3f7e-2c1a-4f39-9a51-6b8d1c2e3f40");
        let journal = root
            .join("operations")
            .join("1f2e3d4c-5b6a-4978-8a9b-0c1d2e3f4a5b")
            .join("state.json");
        std::fs::create_dir_all(&slot).unwrap();
        std::fs::create_dir_all(journal.parent().unwrap()).unwrap();
        std::fs::write(slot.join("graph.lbug"), b"graph").unwrap();
        std::fs::write(&journal, b"{}").unwrap();
        std::fs::write(root.join("CURRENT"), b"slot").unwrap();
        let canonical = |path: &Path| std::fs::canonicalize(path).unwrap();
        (
            base,
            canonical(&root),
            canonical(&slot),
            canonical(&journal),
        )
    }

    #[test]
    fn authority_keys_cover_every_anchor_a_publication_database_takes() {
        use nestweaver_store::stable_anchor::anchor_key;
        let dir = tempfile::tempdir().unwrap();
        let (base, root, slot, journal) = seed_publication_database(dir.path());
        let data_dir = std::fs::canonicalize(dir.path()).unwrap();
        let keys = authority_keys_for_database(&base);
        for (domain, scope) in [
            ("database-namespace", &data_dir),
            ("publication-root", &root),
            ("database-namespace", &slot),
            ("publication-operation-journal", &journal),
        ] {
            assert!(
                keys.contains(&anchor_key(domain, scope)),
                "{domain} anchor for {} must be protected",
                scope.display()
            );
        }
    }

    #[test]
    fn authority_gc_keeps_legacy_records_of_live_databases_and_prunes_the_rest() {
        use nestweaver_store::stable_anchor::anchor_key;
        let state = tempfile::tempdir().unwrap();
        let registry = private_authority_registry();
        let live = tempfile::tempdir().unwrap();
        let (base, root, _, _) = seed_publication_database(live.path());
        let instance = state.path().join("c37ccf01");
        std::fs::create_dir_all(&instance).unwrap();
        std::fs::write(
            instance.join("daemon.log.2026-10-15"),
            format!(
                "2026-10-15T00:00:00Z  INFO nestweaver_daemon::server: daemon process starting db={} instance=brain-c37ccf01\n",
                base.display()
            ),
        )
        .unwrap();
        let live_namespace = anchor_key(
            "database-namespace",
            &std::fs::canonicalize(live.path()).unwrap(),
        );
        let live_root = anchor_key("publication-root", &root);
        let scratch = anchor_key("database-namespace", Path::new("/gone/scratch-1234"));
        for key in [&live_namespace, &live_root, &scratch] {
            seed_legacy_authority_record(registry.path(), key);
        }

        let dry = gc_authority_registry_in(registry.path(), state.path(), None, true).unwrap();
        assert_eq!(dry.live_databases, 1);
        assert_eq!(dry.prune.removed_legacy, 1);
        assert_eq!(dry.prune.kept_protected, 2);
        assert!(
            registry.path().join(&scratch).exists(),
            "dry run removes nothing"
        );

        let report = gc_authority_registry_in(registry.path(), state.path(), None, false).unwrap();
        assert_eq!(report.prune.removed_legacy, 1);
        assert!(!registry.path().join(&scratch).exists());
        assert!(registry.path().join(&live_namespace).exists());
        assert!(registry.path().join(&live_root).exists());
    }

    /// `daemon gc --db X` limits the registry prune to X's records: another
    /// database's orphaned record and X's own legacy record stay.
    #[test]
    fn authority_gc_with_a_database_prunes_only_that_databases_records() {
        use nestweaver_store::stable_anchor::anchor_key;
        let state = tempfile::tempdir().unwrap();
        let registry = private_authority_registry();
        let gone = tempfile::tempdir().unwrap();
        let data_dir = std::fs::canonicalize(gone.path()).unwrap();
        let db = data_dir.join("graph.lbug");
        drop(gone);
        let mine = anchor_key("database-namespace", &data_dir);
        let mine_legacy = anchor_key("publication-root", &data_dir);
        let theirs = anchor_key("database-namespace", Path::new("/gone/other-scratch"));
        let record = |key: &str, scope: &Path| {
            use std::os::unix::fs::PermissionsExt;
            let path = registry.path().join(key);
            let mut bytes = b"nestweaver-authority v1\ndatabase-namespace\0".to_vec();
            bytes.extend_from_slice(scope.as_os_str().as_encoded_bytes());
            std::fs::write(&path, bytes).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        };
        record(&mine, &data_dir);
        record(&theirs, Path::new("/gone/other-scratch"));
        seed_legacy_authority_record(registry.path(), &mine_legacy);
        assert!(authority_keys_for_database(&db).contains(&mine));

        let report =
            gc_authority_registry_in(registry.path(), state.path(), Some(&db), false).unwrap();
        assert_eq!(report.prune.removed_orphaned, 1);
        assert_eq!(report.prune.removed_legacy, 0);
        assert_eq!(report.prune.skipped_out_of_scope, 2);
        assert!(!registry.path().join(&mine).exists());
        assert!(registry.path().join(&theirs).exists());
        assert!(registry.path().join(&mine_legacy).exists());

        // Without --db the same registry is swept whole.
        let report = gc_authority_registry_in(registry.path(), state.path(), None, false).unwrap();
        assert_eq!(report.prune.removed_orphaned, 1);
        assert_eq!(report.prune.removed_legacy, 1);
        assert!(!registry.path().join(&theirs).exists());
    }

    /// A path that really exists and is provably outside every temp prefix
    /// [`is_temp_db_path`] recognises, for tests that need a stand-in "real
    /// database" the sweep must keep.
    ///
    /// `CARGO_MANIFEST_DIR` is NOT safe for this: a git worktree checked out
    /// under /tmp — routine when reviewing a branch — makes the manifest
    /// directory itself match `is_temp_db_path`, so the guard assertion failed
    /// for a reason that had nothing to do with the behaviour under test
    /// (nw-194). The sweep only calls `.exists()`, so any stable system file
    /// serves.
    fn stable_non_temp_path() -> PathBuf {
        ["/bin/sh", "/usr/bin/env", "/etc/hosts"]
            .into_iter()
            .map(PathBuf::from)
            .find(|candidate| candidate.exists() && !is_temp_db_path(candidate))
            .expect("no stable non-temp system file found")
    }

    /// Sweep roots agreeing with the `with_xdg_state_and_runtime` overrides,
    /// with a SCRATCH socket-fallback root. Tests must never run the sweep
    /// against the operator's real `/tmp/nw-sock-<uid>`.
    fn scratch_gc_roots(state: &Path, runtime: &Path, fallback: &Path) -> DaemonGcRoots {
        DaemonGcRoots {
            state: state.join("nestweaver"),
            runtime: Some(runtime.join("nestweaver")),
            socket_fallback: fallback.to_path_buf(),
        }
    }

    #[test]
    fn instance_dir_allowlist_admits_only_the_instance_id_shape() {
        assert!(is_instance_dir_name("05c1b2b6"));
        assert!(is_instance_dir_name("ffffffff"));
        assert!(is_instance_dir_name("00000000"));
        // The catastrophic one: the persisted-intent directory and its 64-hex
        // database-fingerprint children must be structurally inexpressible.
        assert!(!is_instance_dir_name("config-intent"));
        assert!(!is_instance_dir_name(
            "11f099ee842b018cde34fa942a9b537735ed79ee24a6e31fe59b00315ebee205"
        ));
        // Near misses.
        assert!(
            !is_instance_dir_name("05C1B2B6"),
            "uppercase is not our shape"
        );
        assert!(!is_instance_dir_name("05c1b2b"), "7 chars");
        assert!(!is_instance_dir_name("05c1b2b6a"), "9 chars");
        assert!(!is_instance_dir_name("05c1b2g6"), "g is not hex");
        assert!(!is_instance_dir_name(""));
        assert!(!is_instance_dir_name(".."));
    }

    #[test]
    fn db_path_is_recovered_from_the_daemon_log_boot_line() {
        assert_eq!(
            db_path_from_daemon_log(
                "[daemon] starting for /tmp/x/test.lbug (instance x-05c1b2b6)\nDone: 2 notes\n"
            ),
            Some(PathBuf::from("/tmp/x/test.lbug"))
        );
        // A database path may itself contain the delimiter; the LAST occurrence
        // is the real one.
        assert_eq!(
            db_path_from_daemon_log(
                "[daemon] starting for /tmp/a (instance b)/t.lbug (instance x-05c1b2b6)\n"
            ),
            Some(PathBuf::from("/tmp/a (instance b)/t.lbug"))
        );
        // Unidentifiable inputs yield None, which makes a directory undeletable.
        assert_eq!(db_path_from_daemon_log(""), None);
        assert_eq!(db_path_from_daemon_log("Done: 2 notes\n"), None);
        assert_eq!(
            db_path_from_daemon_log("[daemon] starting for /tmp/x.lbug\n"),
            None
        );
        assert_eq!(
            db_path_from_daemon_log("[daemon] starting for  (instance x)\n"),
            None
        );
    }

    /// The regression guard the hazard section calls non-optional: a populated
    /// `config-intent/` must survive `gc`. A hand-written `find … -exec rm -rf`
    /// once deleted it for real, leaving the daemon with no persisted intent.
    #[test]
    fn gc_state_dirs_never_touches_config_intent() {
        let state = tempfile::tempdir().unwrap();
        let runtime = tempfile::tempdir().unwrap();
        let fallback = tempfile::tempdir().unwrap();
        with_xdg_state_and_runtime(state.path(), runtime.path(), || {
            let db = PathBuf::from("/tmp/gone-forever-12345/test.lbug");
            let intent_dir = last_successful_config_dir(&db);
            std::fs::create_dir_all(&intent_dir).unwrap();
            let intent_file = intent_dir.join("last-successful-config.json");
            std::fs::write(&intent_file, r#"{"version":1}"#).unwrap();

            // An unambiguous orphan sits beside it so the sweep is not a no-op:
            // a test that deletes nothing would "protect" config-intent trivially.
            seed_state_dir("05c1b2b6", "/tmp/gone-forever-12345/test.lbug");

            let report = gc_orphaned_daemon_dirs_in(&scratch_gc_roots(
                state.path(),
                runtime.path(),
                fallback.path(),
            ))
            .unwrap();

            assert_eq!(
                report.removed,
                vec![(GcRoot::PersistentState, "05c1b2b6".to_string())]
            );
            assert!(
                intent_file.exists(),
                "config-intent must survive gc — deleting it reproduces the \
                 missing-intent failure this sweep is supposed to avoid"
            );
            assert_eq!(
                std::fs::read_to_string(&intent_file).unwrap(),
                r#"{"version":1}"#
            );
        });
    }

    /// THE acceptance test for the three-root sweep: orphans are reclaimed
    /// under persistent state, `$XDG_RUNTIME_DIR`, AND the /tmp socket
    /// fallback — including an instance's `daemon.spawnlock` — while live
    /// databases and unidentifiable instances keep every directory they have.
    #[test]
    fn gc_reaps_orphans_under_all_three_roots_keeps_live_and_unidentified() {
        let state = tempfile::tempdir().unwrap();
        let runtime = tempfile::tempdir().unwrap();
        let fallback = tempfile::tempdir().unwrap();
        let scratch = non_temp_gc_scratch();
        let deleted_db = scratch.path().join("brain.lbug");
        with_xdg_state_and_runtime(state.path(), runtime.path(), || {
            // Reaped from ALL THREE roots: database path is gone. This is the
            // exact shape that accumulated 2,695 runtime dirs / 1,682
            // spawnlocks / 264 fallback dirs on the maintainer's machine.
            seed_state_dir("aaaaaaaa", deleted_db.to_str().unwrap());
            let rt_a = seed_runtime_dir("aaaaaaaa");
            let fb_a = seed_fallback_dir(fallback.path(), "aaaaaaaa");
            // Reaped: temp database, whether or not it still exists.
            seed_state_dir("bbbbbbbb", "/tmp/ephemeral-54321/test.lbug");
            let rt_b = seed_runtime_dir("bbbbbbbb");
            let fb_b = seed_fallback_dir(fallback.path(), "bbbbbbbb");
            // Kept: the database still exists at a NON-temp path. It must be
            // outside any tempdir — a `tempfile::tempdir()` lives under /tmp, so
            // the temp rule would reap it and this case would prove nothing.
            // The sweep only calls `.exists()`, so any stable real file serves.
            let live_db = stable_non_temp_path();
            seed_state_dir("cccccccc", live_db.to_str().unwrap());
            let rt_c = seed_runtime_dir("cccccccc");
            let fb_c = seed_fallback_dir(fallback.path(), "cccccccc");
            // Kept and REPORTED: no boot line, so the database cannot be
            // named — in EVERY root it occupies. A runtime/fallback entry
            // whose state dir (and daemon.log) was already swept is exactly
            // this case: unidentifiable means undeletable, forever.
            let unknown = log_dir("dddddddd");
            std::fs::create_dir_all(&unknown).unwrap();
            std::fs::write(unknown.join("daemon.log"), "rotated away\n").unwrap();
            let rt_d = seed_runtime_dir("dddddddd");
            let fb_d = seed_fallback_dir(fallback.path(), "dddddddd");

            let report = gc_orphaned_daemon_dirs_in(&scratch_gc_roots(
                state.path(),
                runtime.path(),
                fallback.path(),
            ))
            .unwrap();

            assert_eq!(
                report.removed,
                // Sorted: root kind first (declaration order), then instance.
                vec![
                    (GcRoot::PersistentState, "aaaaaaaa".to_string()),
                    (GcRoot::PersistentState, "bbbbbbbb".to_string()),
                    (GcRoot::RuntimeDir, "aaaaaaaa".to_string()),
                    (GcRoot::RuntimeDir, "bbbbbbbb".to_string()),
                    (GcRoot::SocketFallback, "aaaaaaaa".to_string()),
                    (GcRoot::SocketFallback, "bbbbbbbb".to_string()),
                ]
            );
            assert_eq!(report.kept, vec!["cccccccc".to_string()]);
            assert_eq!(report.unidentified, vec!["dddddddd".to_string()]);
            assert!(
                report.reclaimed_bytes > 0,
                "reclaimed bytes must be reported"
            );
            assert!(!report.socket_fallback_root_untrusted);
            for gone in [
                log_dir("aaaaaaaa"),
                rt_a,
                fb_a,
                log_dir("bbbbbbbb"),
                rt_b,
                fb_b,
            ] {
                assert!(!gone.exists(), "{} must be reclaimed", gone.display());
            }
            for kept_dir in [log_dir("cccccccc"), rt_c, fb_c] {
                assert!(
                    kept_dir.exists(),
                    "a live database keeps its dirs: {}",
                    kept_dir.display()
                );
            }
            for unknown_dir in [unknown, rt_d, fb_d] {
                assert!(
                    unknown_dir.exists(),
                    "unidentifiable means undeletable: {}",
                    unknown_dir.display()
                );
            }
        });
    }

    /// One entry of a [`snapshot_tree`]: file bytes (`None` for a directory),
    /// modification time and permission bits.
    type TreeEntry = (Option<Vec<u8>>, std::time::SystemTime, u32);

    /// Every file (with its bytes) and directory under `roots`, by relative
    /// path, with each one's mtime and mode, so a test can prove a sweep
    /// preview changed nothing at all — including by creating a directory or a
    /// lock file, or by touching or chmod-ing one.
    fn snapshot_tree(roots: &[&Path]) -> std::collections::BTreeMap<PathBuf, TreeEntry> {
        use std::os::unix::fs::PermissionsExt;
        fn entry_for(path: &Path, bytes: Option<Vec<u8>>) -> TreeEntry {
            let meta = std::fs::symlink_metadata(path).unwrap();
            (bytes, meta.modified().unwrap(), meta.permissions().mode())
        }
        fn walk(root: &Path, dir: &Path, out: &mut std::collections::BTreeMap<PathBuf, TreeEntry>) {
            let Ok(entries) = std::fs::read_dir(dir) else {
                return;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                let key = root.join(path.strip_prefix(root).unwrap());
                if entry.file_type().unwrap().is_dir() {
                    out.insert(key, entry_for(&path, None));
                    walk(root, &path, out);
                } else {
                    let bytes = std::fs::read(&path).unwrap_or_default();
                    out.insert(key, entry_for(&path, Some(bytes)));
                }
            }
        }
        let mut out = std::collections::BTreeMap::<PathBuf, TreeEntry>::new();
        for root in roots {
            out.insert(root.to_path_buf(), entry_for(root, None));
            walk(root, root, &mut out);
        }
        out
    }

    /// nw-785. The dry run and the real run share one decision: on one
    /// fixture holding every disposition, the plan's predicted report equals
    /// the report of the sweep that then really deletes, item for item — and
    /// planning leaves the roots byte-identical (no directory, no lock file).
    #[cfg(unix)]
    #[test]
    fn gc_plan_predicts_the_real_sweep_exactly_and_changes_nothing() {
        let state = tempfile::tempdir().unwrap();
        let runtime = tempfile::tempdir().unwrap();
        let fallback = tempfile::tempdir().unwrap();
        let scratch = non_temp_gc_scratch();
        let deleted_db = scratch.path().join("brain.lbug");
        with_xdg_state_and_runtime(state.path(), runtime.path(), || {
            // Remove: database gone, every root present.
            seed_state_dir("aaaaaaaa", deleted_db.to_str().unwrap());
            seed_runtime_dir("aaaaaaaa");
            seed_fallback_dir(fallback.path(), "aaaaaaaa");
            // Remove: temp database; state directory only, no runtime
            // directory. A real run's admission would create that directory;
            // the plan must not.
            seed_state_dir("bbbbbbbb", "/tmp/ephemeral-54321/test.lbug");
            // Keep: database present at a non-temp path.
            let live_db = stable_non_temp_path();
            seed_state_dir("cccccccc", live_db.to_str().unwrap());
            seed_runtime_dir("cccccccc");
            // Unidentified: no boot line.
            let unknown = log_dir("dddddddd");
            std::fs::create_dir_all(&unknown).unwrap();
            std::fs::write(unknown.join("daemon.log"), "rotated away\n").unwrap();
            seed_runtime_dir("dddddddd");
            // Spare: a live process holds the database write lock; no pidfile.
            let held_dir = tempfile::tempdir().unwrap();
            let held_db = held_dir.path().join("brain.lbug");
            std::fs::write(&held_db, b"not really a database").unwrap();
            let holder = fork_write_lock_holder(&held_db);
            seed_state_dir("ffffffff", held_db.to_str().unwrap());

            let roots = scratch_gc_roots(state.path(), runtime.path(), fallback.path());
            let tree = [state.path(), runtime.path(), fallback.path()];
            let before = snapshot_tree(&tree);

            let plan = plan_orphaned_daemon_dirs(&roots, None).unwrap();
            let predicted = plan.predicted_report();
            assert_eq!(
                snapshot_tree(&tree),
                before,
                "planning must not create, modify or delete anything"
            );
            let by_instance = |id: &str| {
                plan.items
                    .iter()
                    .find(|item| item.instance == id)
                    .unwrap_or_else(|| panic!("{id} missing from plan"))
            };
            assert_eq!(
                by_instance("aaaaaaaa").disposition,
                DaemonGcDisposition::Remove
            );
            assert_eq!(by_instance("aaaaaaaa").locations.len(), 3);
            assert_eq!(
                by_instance("bbbbbbbb").disposition,
                DaemonGcDisposition::Remove
            );
            assert_eq!(
                by_instance("cccccccc").disposition,
                DaemonGcDisposition::Keep
            );
            assert_eq!(
                by_instance("dddddddd").disposition,
                DaemonGcDisposition::Unidentified
            );
            assert_eq!(
                by_instance("ffffffff").disposition,
                DaemonGcDisposition::Spare
            );
            assert!(
                by_instance("ffffffff")
                    .reason
                    .contains("database write lock held"),
                "{}",
                by_instance("ffffffff").reason
            );
            assert!(by_instance("aaaaaaaa").pidfile_lock_checked_at_apply());
            assert!(!by_instance("bbbbbbbb").pidfile_lock_checked_at_apply());
            assert!(by_instance("bbbbbbbb").reason.contains("no pidfile"));

            // The real sweep, from a fresh plan of the same unchanged fixture.
            let real = gc_orphaned_daemon_dirs_filtered(&roots, None).unwrap();
            assert_eq!(
                real, predicted,
                "the real run must do exactly what the dry run predicted"
            );
            assert!(!log_dir("aaaaaaaa").exists());
            assert!(!log_dir("bbbbbbbb").exists());
            assert!(
                !runtime_dir("bbbbbbbb").exists(),
                "admission debris retired"
            );
            assert!(log_dir("cccccccc").exists());
            assert!(log_dir("dddddddd").exists());
            assert!(log_dir("ffffffff").exists());
            reap(holder);
        });
    }

    /// nw-785. A plan grants no authority to delete: if a daemon takes the
    /// instance between planning and applying, apply spares it and says why.
    #[cfg(unix)]
    #[test]
    fn gc_apply_spares_an_instance_whose_ownership_changed_after_planning() {
        use std::os::unix::io::AsRawFd;
        let state = tempfile::tempdir().unwrap();
        let runtime = tempfile::tempdir().unwrap();
        let fallback = tempfile::tempdir().unwrap();
        let scratch = non_temp_gc_scratch();
        let deleted_db = scratch.path().join("brain.lbug");
        with_xdg_state_and_runtime(state.path(), runtime.path(), || {
            seed_state_dir("aaaaaaaa", deleted_db.to_str().unwrap());
            let rt = seed_runtime_dir("aaaaaaaa");
            let roots = scratch_gc_roots(state.path(), runtime.path(), fallback.path());
            let plan = plan_orphaned_daemon_dirs(&roots, None).unwrap();
            assert_eq!(plan.items[0].disposition, DaemonGcDisposition::Remove);

            let held = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(rt.join("daemon.pid"))
                .unwrap();
            assert_eq!(unsafe { libc::flock(held.as_raw_fd(), libc::LOCK_EX) }, 0);

            let report = apply_daemon_gc_plan(&plan).unwrap();
            assert!(report.removed.is_empty(), "{report:?}");
            assert_eq!(report.spared, vec!["aaaaaaaa".to_string()]);
            assert_eq!(report.spared_pidfile_lock, vec!["aaaaaaaa".to_string()]);
            assert!(log_dir("aaaaaaaa").exists());
            assert!(rt.exists());
            unsafe {
                libc::flock(held.as_raw_fd(), libc::LOCK_UN);
            }
        });
    }

    /// nw-785. `--db` scope applies to the plan exactly as to the sweep.
    #[test]
    fn gc_plan_for_one_db_lists_only_that_instance() {
        let state = tempfile::tempdir().unwrap();
        let runtime = tempfile::tempdir().unwrap();
        let fallback = tempfile::tempdir().unwrap();
        let scratch = non_temp_gc_scratch();
        with_xdg_state_and_runtime(state.path(), runtime.path(), || {
            let db_a = &scratch.path().join("a.lbug");
            let db_b = &scratch.path().join("b.lbug");
            let id_a = instance_id_from_db_path(db_a);
            let id_b = instance_id_from_db_path(db_b);
            seed_state_dir(&id_a, db_a.to_str().unwrap());
            seed_state_dir(&id_b, db_b.to_str().unwrap());
            let roots = scratch_gc_roots(state.path(), runtime.path(), fallback.path());
            let plan = plan_orphaned_daemon_dirs(&roots, Some(db_a)).unwrap();
            let listed: Vec<_> = plan
                .items
                .iter()
                .map(|item| item.instance.clone())
                .collect();
            assert_eq!(listed, vec![id_a.clone()]);

            // Applying the scoped plan leaves the other instance untouched.
            let b_state = log_dir(&id_b);
            let before = snapshot_tree(&[&b_state]);
            let report = apply_daemon_gc_plan(&plan).unwrap();
            assert_eq!(
                report.removed,
                vec![(GcRoot::PersistentState, id_a.clone())]
            );
            assert!(!log_dir(&id_a).exists());
            assert!(b_state.exists(), "the other instance must survive");
            assert_eq!(snapshot_tree(&[&b_state]), before);
        });
    }

    /// nw-785. A plan never takes the pidfile lock (taking it can make a
    /// starting daemon fail), so an instance only that lock can decide is
    /// planned as a removal flagged for apply, with the recorded PID as a
    /// hint; apply probes the lock and spares the instance.
    #[cfg(unix)]
    #[test]
    fn gc_plan_takes_no_pidfile_lock_and_apply_does() {
        use std::os::unix::io::AsRawFd;
        let state = tempfile::tempdir().unwrap();
        let runtime = tempfile::tempdir().unwrap();
        let fallback = tempfile::tempdir().unwrap();
        let scratch = non_temp_gc_scratch();
        let deleted_db = scratch.path().join("brain.lbug");
        with_xdg_state_and_runtime(state.path(), runtime.path(), || {
            seed_state_dir("aaaaaaaa", deleted_db.to_str().unwrap());
            let rt = runtime_dir("aaaaaaaa");
            std::fs::create_dir_all(&rt).unwrap();
            std::fs::write(rt.join("daemon.pid"), format!("{}\n", std::process::id())).unwrap();
            let held = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(rt.join("daemon.pid"))
                .unwrap();
            assert_eq!(unsafe { libc::flock(held.as_raw_fd(), libc::LOCK_EX) }, 0);

            let roots = scratch_gc_roots(state.path(), runtime.path(), fallback.path());
            let tree = [state.path(), runtime.path(), fallback.path()];
            let before = snapshot_tree(&tree);
            let plan = plan_orphaned_daemon_dirs(&roots, None).unwrap();
            assert_eq!(snapshot_tree(&tree), before);
            let item = &plan.items()[0];
            assert_eq!(item.disposition(), DaemonGcDisposition::Remove);
            assert!(item.pidfile_lock_checked_at_apply());
            assert!(
                item.reason().contains("which is running"),
                "{}",
                item.reason()
            );

            let preview = plan.predicted_report();
            assert_eq!(preview.removed.len(), 2, "planned as a removal");

            let report = apply_daemon_gc_plan(&plan).unwrap();
            assert!(report.removed.is_empty(), "{report:?}");
            assert_eq!(report.spared, vec!["aaaaaaaa".to_string()]);
            assert_eq!(report.spared_pidfile_lock, vec!["aaaaaaaa".to_string()]);
            assert!(log_dir("aaaaaaaa").exists());
            assert!(rt.exists());
            unsafe {
                libc::flock(held.as_raw_fd(), libc::LOCK_UN);
            }
        });
    }

    /// nw-785. A spawn handshake that starts after planning is honoured at
    /// apply: the instance is spared, not deleted.
    #[cfg(unix)]
    #[test]
    fn gc_apply_spares_an_instance_whose_spawn_handshake_started_after_planning() {
        let state = tempfile::tempdir().unwrap();
        let runtime = tempfile::tempdir().unwrap();
        let fallback = tempfile::tempdir().unwrap();
        let scratch = non_temp_gc_scratch();
        let deleted_db = scratch.path().join("brain.lbug");
        with_xdg_state_and_runtime(state.path(), runtime.path(), || {
            seed_state_dir("aaaaaaaa", deleted_db.to_str().unwrap());
            let rt = seed_runtime_dir("aaaaaaaa");
            let roots = scratch_gc_roots(state.path(), runtime.path(), fallback.path());
            let plan = plan_orphaned_daemon_dirs(&roots, None).unwrap();
            assert_eq!(plan.items()[0].disposition(), DaemonGcDisposition::Remove);

            let _handshake = gc_spawn_admission(&rt)
                .unwrap()
                .expect("the test takes the handshake first");
            let report = apply_daemon_gc_plan(&plan).unwrap();
            assert!(report.removed.is_empty(), "{report:?}");
            assert_eq!(report.spared_spawnlock, vec!["aaaaaaaa".to_string()]);
            assert_eq!(report.spared, vec!["aaaaaaaa".to_string()]);
            assert!(log_dir("aaaaaaaa").exists());
            assert!(rt.exists());
        });
    }

    /// nw-785. Apply trusts nothing about a location but the plan's roots: a
    /// fallback directory swapped for a symlink after planning is not
    /// followed, and nothing else of that instance is deleted either.
    #[cfg(unix)]
    #[test]
    fn gc_apply_refuses_a_location_that_is_no_longer_a_real_instance_directory() {
        let state = tempfile::tempdir().unwrap();
        let runtime = tempfile::tempdir().unwrap();
        let fallback = tempfile::tempdir().unwrap();
        let elsewhere = tempfile::tempdir().unwrap();
        let scratch = non_temp_gc_scratch();
        let deleted_db = scratch.path().join("brain.lbug");
        with_xdg_state_and_runtime(state.path(), runtime.path(), || {
            seed_state_dir("aaaaaaaa", deleted_db.to_str().unwrap());
            seed_runtime_dir("aaaaaaaa");
            let fb = seed_fallback_dir(fallback.path(), "aaaaaaaa");
            let roots = scratch_gc_roots(state.path(), runtime.path(), fallback.path());
            let plan = plan_orphaned_daemon_dirs(&roots, None).unwrap();
            assert_eq!(plan.items()[0].disposition(), DaemonGcDisposition::Remove);
            assert_eq!(plan.items()[0].locations().len(), 3);

            std::fs::remove_dir(&fb).unwrap();
            std::fs::write(elsewhere.path().join("canary"), b"keep me").unwrap();
            std::os::unix::fs::symlink(elsewhere.path(), &fb).unwrap();

            let report = apply_daemon_gc_plan(&plan).unwrap();
            assert!(report.removed.is_empty(), "{report:?}");
            assert_eq!(report.kept, vec!["aaaaaaaa".to_string()]);
            assert!(elsewhere.path().join("canary").exists());
            assert!(
                std::fs::symlink_metadata(&fb)
                    .unwrap()
                    .file_type()
                    .is_symlink()
            );
            assert!(
                log_dir("aaaaaaaa").exists(),
                "validation runs before any of the instance is deleted"
            );
        });
    }

    /// Never reap a live daemon's directory, even when its database path is
    /// gone — an unmounted volume must not cost a healthy daemon its logs.
    #[cfg(unix)]
    #[test]
    fn gc_state_dirs_spares_a_directory_whose_daemon_holds_the_pidfile_lock() {
        use std::os::unix::io::AsRawFd;
        let state = tempfile::tempdir().unwrap();
        let runtime = tempfile::tempdir().unwrap();
        let fallback = tempfile::tempdir().unwrap();
        with_xdg_state_and_runtime(state.path(), runtime.path(), || {
            seed_state_dir("eeeeeeee", "/nonexistent-root-24680/brain.lbug");
            let pidfile = pidfile_path("eeeeeeee");
            std::fs::create_dir_all(pidfile.parent().unwrap()).unwrap();
            std::fs::write(&pidfile, "12345\n").unwrap();
            let held = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(&pidfile)
                .unwrap();
            // A separate file description, so the sweep's LOCK_NB attempt
            // genuinely contends the way another process would.
            assert_eq!(unsafe { libc::flock(held.as_raw_fd(), libc::LOCK_EX) }, 0);

            let report = gc_orphaned_daemon_dirs_in(&scratch_gc_roots(
                state.path(),
                runtime.path(),
                fallback.path(),
            ))
            .unwrap();

            assert_eq!(report.spared, vec!["eeeeeeee".to_string()]);
            assert_eq!(report.spared_pidfile_lock, vec!["eeeeeeee".to_string()]);
            assert!(
                report.spared_database_write_lock.is_empty(),
                "the database path is gone, so the database probe must claim nothing"
            );
            assert!(report.spared_database_unreadable.is_empty());
            assert!(report.removed.is_empty());
            assert!(log_dir("eeeeeeee").exists());

            unsafe {
                libc::flock(held.as_raw_fd(), libc::LOCK_UN);
            }
        });
    }

    /// Never reap a live daemon's directory, even when its database path is
    /// gone — an unmounted volume must not cost a healthy daemon its logs.
    #[cfg(unix)]
    #[test]
    fn gc_state_dirs_spares_state_pidfile_when_runtime_differs() {
        use std::os::unix::io::AsRawFd;
        let state = tempfile::tempdir().unwrap();
        let runtime = tempfile::tempdir().unwrap();
        let fallback = tempfile::tempdir().unwrap();
        with_xdg_state_and_runtime(state.path(), runtime.path(), || {
            seed_state_dir("eeeeeeee", "/nonexistent-root-24680/brain.lbug");
            let pidfile = log_dir("eeeeeeee").join("daemon.pid");
            std::fs::create_dir_all(pidfile.parent().unwrap()).unwrap();
            std::fs::write(&pidfile, "12345\n").unwrap();
            let held = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(&pidfile)
                .unwrap();
            // A separate file description, so the sweep's LOCK_NB attempt
            // genuinely contends the way another process would.
            assert_eq!(unsafe { libc::flock(held.as_raw_fd(), libc::LOCK_EX) }, 0);

            let report = gc_orphaned_daemon_dirs_in(&scratch_gc_roots(
                state.path(),
                runtime.path(),
                fallback.path(),
            ))
            .unwrap();

            assert_eq!(report.spared, vec!["eeeeeeee".to_string()]);
            assert_eq!(report.spared_pidfile_lock, vec!["eeeeeeee".to_string()]);
            assert!(
                report.spared_database_write_lock.is_empty(),
                "the database path is gone, so the database probe must claim nothing"
            );
            assert!(report.spared_database_unreadable.is_empty());
            assert!(report.removed.is_empty());
            assert!(log_dir("eeeeeeee").exists());

            unsafe {
                libc::flock(held.as_raw_fd(), libc::LOCK_UN);
            }
        });
    }

    /// THE gap, at unit scale. An operator removes `daemon.pid` under a live
    /// daemon serving a temp database — the shape `gc` exists to reap. The
    /// pidfile flock is gone with the inode, so the pidfile-only test says
    /// "orphan" and the sweep deletes a LIVE instance's logs. The database
    /// write lock still names the holder, and must veto the deletion — under
    /// EVERY root, including the /tmp socket fallback, where deleting a live
    /// daemon's fallback socket would cut off its clients.
    #[cfg(unix)]
    #[test]
    fn gc_state_dirs_spares_a_live_database_holder_after_the_pidfile_is_removed() {
        let state = tempfile::tempdir().unwrap();
        let runtime = tempfile::tempdir().unwrap();
        let fallback = tempfile::tempdir().unwrap();
        let db_dir = tempfile::tempdir().unwrap();
        // Under /tmp, so the temp-database rule makes this a reap candidate —
        // exactly the class `gc` sweeps by the thousand.
        let db = db_dir.path().join("brain.lbug");
        std::fs::write(&db, b"not really a database").unwrap();
        assert!(is_temp_db_path(&db));

        let holder = fork_write_lock_holder(&db);
        let report = with_xdg_state_and_runtime(state.path(), runtime.path(), || {
            seed_state_dir("ffffffff", db.to_str().unwrap());
            // A live fallback socket under the scratch fallback root.
            let fb = seed_fallback_dir(fallback.path(), "ffffffff");
            std::fs::write(fb.join("daemon.sock"), b"").unwrap();
            // No pidfile at all: the strongest form of the forgery, and what an
            // operator's `rm -f daemon.pid` leaves behind.
            assert!(!pidfile_path("ffffffff").exists());
            let report = gc_orphaned_daemon_dirs_in(&scratch_gc_roots(
                state.path(),
                runtime.path(),
                fallback.path(),
            ))
            .unwrap();
            assert!(
                log_dir("ffffffff").exists(),
                "a live database holder must keep its logs"
            );
            assert!(
                fb.join("daemon.sock").exists(),
                "a live database holder must keep its fallback socket"
            );
            report
        });
        reap(holder);

        assert_eq!(report.spared, vec!["ffffffff".to_string()]);
        assert_eq!(
            report.spared_database_write_lock,
            vec![("ffffffff".to_string(), Some(holder))],
            "the kernel must name the holder, and the report must carry the PID"
        );
        assert!(
            report.spared_pidfile_lock.is_empty(),
            "there is no pidfile, so no pidfile proof may be claimed"
        );
        assert!(report.spared_database_unreadable.is_empty());
        assert!(report.removed.is_empty());
    }

    /// The DEFAULT healthy case: a daemon holding both its database write lock
    /// and its pidfile flock. Both facts are true and both must be reported.
    /// Returning the first proof found and stopping made `gc` print that the
    /// pidfile evidence was "absent or unreadable" about a daemon whose pidfile
    /// was present and locked — a false statement in the normal case, which is
    /// worse than the silence it replaced.
    #[cfg(unix)]
    #[test]
    fn gc_state_dirs_reports_both_proofs_for_a_healthy_instance() {
        use std::os::unix::io::AsRawFd;
        let state = tempfile::tempdir().unwrap();
        let runtime = tempfile::tempdir().unwrap();
        let fallback = tempfile::tempdir().unwrap();
        let db_dir = tempfile::tempdir().unwrap();
        let db = db_dir.path().join("brain.lbug");
        std::fs::write(&db, b"not really a database").unwrap();

        let holder = fork_write_lock_holder(&db);
        let report = with_xdg_state_and_runtime(state.path(), runtime.path(), || {
            seed_state_dir("abcdabcd", db.to_str().unwrap());
            let pidfile = pidfile_path("abcdabcd");
            std::fs::create_dir_all(pidfile.parent().unwrap()).unwrap();
            std::fs::write(&pidfile, format!("{holder}\n")).unwrap();
            let held = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(&pidfile)
                .unwrap();
            assert_eq!(unsafe { libc::flock(held.as_raw_fd(), libc::LOCK_EX) }, 0);
            let report = gc_orphaned_daemon_dirs_in(&scratch_gc_roots(
                state.path(),
                runtime.path(),
                fallback.path(),
            ))
            .unwrap();
            unsafe { libc::flock(held.as_raw_fd(), libc::LOCK_UN) };
            report
        });
        reap(holder);

        assert_eq!(report.spared, vec!["abcdabcd".to_string()]);
        assert_eq!(
            report.spared_database_write_lock,
            vec![("abcdabcd".to_string(), Some(holder))]
        );
        assert_eq!(
            report.spared_pidfile_lock,
            vec!["abcdabcd".to_string()],
            "an intact, flocked pidfile must be reported as the real evidence it is"
        );
        assert!(report.spared_database_unreadable.is_empty());
        assert!(report.removed.is_empty());
    }

    /// nw-088 leg (1)'s exact repro: a daemon holding its pidfile flock (the
    /// process is genuinely alive) whose `--db` path has been deleted out
    /// from under it. `gc` is RIGHT to spare it — a directory-hygiene sweep
    /// must never signal a live process — but before this fix it gave no
    /// indication that anything unusual was true of this instance versus a
    /// perfectly healthy one, so it was spared silently, forever, with no
    /// path back. `spared_daemon_database_gone` is the fact that closes that
    /// gap: the same instance, plus its now-nonexistent database path, named
    /// explicitly so an operator can act (`daemon stop --db <path>`).
    #[cfg(unix)]
    #[test]
    fn gc_state_dirs_names_a_live_daemon_whose_database_is_gone() {
        use std::os::unix::io::AsRawFd;
        let state = tempfile::tempdir().unwrap();
        let runtime = tempfile::tempdir().unwrap();
        let fallback = tempfile::tempdir().unwrap();
        let db_dir = tempfile::tempdir().unwrap();
        let db = db_dir.path().join("brain.lbug");
        std::fs::write(&db, b"not really a database").unwrap();

        let report = with_xdg_state_and_runtime(state.path(), runtime.path(), || {
            seed_state_dir("deaddead", db.to_str().unwrap());
            let pidfile = pidfile_path("deaddead");
            std::fs::create_dir_all(pidfile.parent().unwrap()).unwrap();
            std::fs::write(&pidfile, b"").unwrap();
            let held = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(&pidfile)
                .unwrap();
            assert_eq!(unsafe { libc::flock(held.as_raw_fd(), libc::LOCK_EX) }, 0);

            // The process (proven alive by the held flock above) stays up;
            // only its database is removed out from under it.
            std::fs::remove_file(&db).unwrap();

            let report = gc_orphaned_daemon_dirs_in(&scratch_gc_roots(
                state.path(),
                runtime.path(),
                fallback.path(),
            ))
            .unwrap();
            unsafe { libc::flock(held.as_raw_fd(), libc::LOCK_UN) };
            report
        });

        assert_eq!(
            report.spared,
            vec!["deaddead".to_string()],
            "gc must never signal a live process — sparing it is still correct"
        );
        assert_eq!(report.spared_pidfile_lock, vec!["deaddead".to_string()]);
        assert!(
            report.spared_database_write_lock.is_empty(),
            "the path is gone, so the kernel has nothing to hold a lock on"
        );
        assert_eq!(
            report.spared_daemon_database_gone,
            vec![("deaddead".to_string(), db.clone())],
            "the gap this item names: a live daemon whose --db no longer exists, \
             with the concrete path an operator needs for `daemon stop --db <path>`"
        );
        assert!(report.removed.is_empty());
    }

    /// The counterweight: a live daemon whose database DOES still exist must
    /// not be reported in `spared_daemon_database_gone` at all — otherwise the
    /// test above could pass by reporting every spared instance as
    /// database-gone regardless of the filesystem.
    #[cfg(unix)]
    #[test]
    fn gc_state_dirs_does_not_flag_a_live_daemon_whose_database_still_exists() {
        use std::os::unix::io::AsRawFd;
        let state = tempfile::tempdir().unwrap();
        let runtime = tempfile::tempdir().unwrap();
        let fallback = tempfile::tempdir().unwrap();
        let db_dir = tempfile::tempdir().unwrap();
        let db = db_dir.path().join("brain.lbug");
        std::fs::write(&db, b"not really a database").unwrap();

        let report = with_xdg_state_and_runtime(state.path(), runtime.path(), || {
            seed_state_dir("beefbeef", db.to_str().unwrap());
            let pidfile = pidfile_path("beefbeef");
            std::fs::create_dir_all(pidfile.parent().unwrap()).unwrap();
            std::fs::write(&pidfile, b"").unwrap();
            let held = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(&pidfile)
                .unwrap();
            assert_eq!(unsafe { libc::flock(held.as_raw_fd(), libc::LOCK_EX) }, 0);

            let report = gc_orphaned_daemon_dirs_in(&scratch_gc_roots(
                state.path(),
                runtime.path(),
                fallback.path(),
            ))
            .unwrap();
            unsafe { libc::flock(held.as_raw_fd(), libc::LOCK_UN) };
            report
        });

        assert_eq!(report.spared, vec!["beefbeef".to_string()]);
        assert_eq!(report.spared_pidfile_lock, vec!["beefbeef".to_string()]);
        assert!(
            report.spared_daemon_database_gone.is_empty(),
            "the database still exists, so this must stay empty"
        );
    }

    /// nw-779 follow-up. The daemon's write lock is on the graph `CURRENT`
    /// selects; a published brain named by its anchor has no file to probe.
    #[cfg(unix)]
    #[test]
    fn write_lock_probe_follows_an_absent_anchor_to_its_selected_graph() {
        let dir = tempfile::tempdir().unwrap();
        let anchor = dir.path().join("brain.lbug");
        let graph = dir.path().join("selected-graph.lbug");
        std::fs::write(&graph, b"not really a database").unwrap();

        let target = write_lock_probe_target_with(&anchor, |_| Ok(graph.clone())).unwrap();
        let holder = fork_write_lock_holder(&graph);
        assert_eq!(
            fcntl_write_lock_state(&target),
            DbWriteLock::Held { pid: Some(holder) },
            "the holder of the selected graph is the holder of the brain"
        );
        reap(holder);

        // An existing path is probed as itself and never resolved.
        let plain = dir.path().join("plain.lbug");
        std::fs::write(&plain, b"x").unwrap();
        assert_eq!(
            write_lock_probe_target_with(&plain, |_| panic!("must not resolve")),
            Some(canonical_db_path(&plain))
        );
    }

    /// A `CURRENT` that cannot be resolved leaves the lock holder unknowable.
    /// `Free` here would tell `stop --force` and gc that nothing owns the brain.
    #[test]
    fn write_lock_probe_is_unknown_when_current_cannot_be_resolved() {
        let dir = tempfile::tempdir().unwrap();
        let anchor = dir.path().join("brain.lbug");
        let root = nestweaver_engine::publication::default_publication_root(&anchor);
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(
            nestweaver_engine::publication::current_pointer_path(&root),
            b"{ not json",
        )
        .unwrap();
        assert_eq!(db_write_lock(&anchor), DbWriteLock::Unknown);
        // No CURRENT at all is still simply free.
        assert_eq!(
            db_write_lock(&dir.path().join("typo.lbug")),
            DbWriteLock::Free
        );
    }

    /// nw-1109: a running snapshot replica owns its private working copy.
    /// A child process plays the replica exactly as `run_server` does (claim
    /// the working copy, then open it read-only and read); the parent plays a
    /// client, a second daemon and a direct writer pointed at the working copy.
    #[cfg(unix)]
    #[test]
    fn a_replica_working_copy_refuses_a_second_writer_until_the_replica_exits() {
        const HOLDER: &str = "NW_TEST_REPLICA_WORKING_COPY_HOLDER";
        if let Some(working) = std::env::var_os(HOLDER) {
            let working = PathBuf::from(working);
            let lease = claim_replica_working_copy(&working).unwrap();
            let store =
                nestweaver_store::GraphStore::open_read_only_without_migration(&working).unwrap();
            store.list_repos(None).unwrap();
            let mut ready = working.clone().into_os_string();
            ready.push(".replica-ready");
            std::fs::write(PathBuf::from(ready), b"").unwrap();
            // Serve until the parent closes stdin, then shut down normally.
            let _ = std::io::Read::read_to_end(&mut std::io::stdin(), &mut Vec::new());
            drop(store);
            drop(lease);
            // SAFETY: test-only child exits without running the harness.
            unsafe { libc::_exit(0) };
        }

        let dir = tempfile::tempdir().unwrap();
        let state = tempfile::tempdir().unwrap();
        let runtime = tempfile::tempdir().unwrap();
        let anchor = canonical_db_path(&dir.path().join("rep1").join("brain.lbug"));
        let instance = instance_id_from_db_path(&anchor);
        let working_dir = replica_working_dir(&anchor, &instance);
        std::fs::create_dir_all(&working_dir).unwrap();
        let working = replica_working_graph(&working_dir);
        drop(nestweaver_store::GraphStore::open_or_create(&working).unwrap());
        assert_eq!(
            replica_working_copy_instance(&working).as_deref(),
            Some(instance.as_str())
        );
        assert_eq!(replica_working_copy_instance(&anchor), None);
        // A working copy no replica holds is an ordinary file.
        assert_eq!(replica_working_copy_in_use(&working), None);

        // Control: an independent replica beside it has its own working copy.
        let other_anchor = canonical_db_path(&dir.path().join("rep1").join("other.lbug"));
        let other_dir =
            replica_working_dir(&other_anchor, &instance_id_from_db_path(&other_anchor));
        assert_ne!(other_dir, working_dir);
        std::fs::create_dir_all(&other_dir).unwrap();
        let other = replica_working_graph(&other_dir);
        drop(nestweaver_store::GraphStore::open_or_create(&other).unwrap());

        let mut replica = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "lifecycle::tests::a_replica_working_copy_refuses_a_second_writer_until_the_replica_exits",
            ])
            .env(HOLDER, &working)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let mut ready = working.clone().into_os_string();
        ready.push(".replica-ready");
        let ready = PathBuf::from(ready);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
        while !ready.exists() {
            if let Some(status) = replica.try_wait().unwrap() {
                panic!("replica child exited before claiming its working copy: {status}");
            }
            assert!(
                std::time::Instant::now() < deadline,
                "replica child never claimed its working copy"
            );
            std::thread::sleep(std::time::Duration::from_millis(20));
        }

        with_xdg_state_and_runtime(state.path(), runtime.path(), || {
            // A client (autostart, `daemon start`, a daemon's own boot) is
            // refused before anything is spawned, and told the anchor.
            let refusal =
                replica_working_copy_in_use(&working).expect("a held working copy must be refused");
            let message = refusal.to_string();
            assert!(
                message.contains("snapshot replica's private working copy")
                    && message.contains("not a client path"),
                "{message}"
            );
            // With the replica daemon's metadata record, the anchor is named.
            let state_dir = log_dir(&instance);
            std::fs::create_dir_all(&state_dir).unwrap();
            write_daemon_meta(&state_dir, &anchor, None, None).unwrap();
            let message = replica_working_copy_in_use(&working)
                .expect("still held")
                .to_string();
            assert!(
                message.contains(&format!("anchor {}", anchor.display())),
                "{message}"
            );
        });

        // A second daemon's lease claim and a direct writable open both fail.
        assert!(matches!(
            acquire_db_write_lease(&working),
            Err(WriteLeaseError::Held)
        ));
        assert!(nestweaver_store::GraphStore::open_or_create(&working).is_err());
        // The independent replica's working copy is not affected.
        assert_eq!(replica_working_copy_in_use(&other), None);
        drop(acquire_db_write_lease(&other).unwrap());

        // Normal replica shutdown releases the working copy.
        drop(replica.stdin.take());
        assert!(replica.wait().unwrap().success());
        assert_eq!(replica_working_copy_in_use(&working), None);
        drop(acquire_db_write_lease(&working).unwrap());
    }

    /// nw-1109: a replica that materialises over the working copy an earlier
    /// run left behind owns that copy for the whole copy-and-swap (a probe
    /// followed by an unowned copy left a window for a second writer), refuses
    /// a previous copy another holder has, and ends owning the new copy.
    #[cfg(unix)]
    #[test]
    fn a_replica_owns_its_previous_working_copy_while_it_materialises_the_new_one() {
        let dir = tempfile::tempdir().unwrap();
        let anchor = canonical_db_path(&dir.path().join("rep1").join("brain.lbug"));
        let working_dir = replica_working_dir(&anchor, &instance_id_from_db_path(&anchor));
        let working = replica_working_graph(&working_dir);
        let materialise_new_copy = || {
            // Swap a complete new directory in, as the engine's publish does.
            let staging = dir.path().join("rep1").join("staging");
            std::fs::create_dir_all(&staging).unwrap();
            drop(
                nestweaver_store::GraphStore::open_or_create(&staging.join("graph.lbug")).unwrap(),
            );
            if working_dir.exists() {
                std::fs::remove_dir_all(&working_dir).unwrap();
            }
            std::fs::rename(&staging, &working_dir).unwrap();
        };

        // First start: no previous copy; the new copy is owned once claimed.
        let ((), lease) = materialise_owned_replica_working_copy(&working_dir, &anchor, || {
            materialise_new_copy();
            Ok(())
        })
        .unwrap();
        assert!(matches!(
            acquire_db_write_lease(&working),
            Err(WriteLeaseError::Held)
        ));
        drop(lease);

        // A previous copy another holder has is refused before anything is
        // materialised, and the anchor is named.
        let holder = acquire_db_write_lease(&working).unwrap();
        let mut materialised = false;
        let error = materialise_owned_replica_working_copy(&working_dir, &anchor, || {
            materialised = true;
            Ok(())
        })
        .unwrap_err()
        .to_string();
        assert!(!materialised, "materialised over a held working copy");
        assert!(
            error.contains(&format!("anchor {}", anchor.display()))
                && error.contains("never its working copy"),
            "{error}"
        );
        drop(holder);

        // Restart: the previous copy stays owned while the new one is copied
        // and swapped in, and the new copy is owned afterwards.
        let ((), lease) = materialise_owned_replica_working_copy(&working_dir, &anchor, || {
            assert!(
                matches!(acquire_db_write_lease(&working), Err(WriteLeaseError::Held)),
                "the previous working copy was unowned while the new one was materialised"
            );
            materialise_new_copy();
            Ok(())
        })
        .unwrap();
        assert!(matches!(
            acquire_db_write_lease(&working),
            Err(WriteLeaseError::Held)
        ));
        drop(lease);
        drop(acquire_db_write_lease(&working).unwrap());
    }

    /// nw-729: supervision must not depend on which spelling of a database a
    /// caller used. A symlink from a real directory into a temp root names a
    /// database whose identity (`canonical_db_path`) is under that temp root,
    /// so it is classified as one.
    #[cfg(unix)]
    #[test]
    fn a_symlink_into_a_temp_root_is_classified_by_its_target() {
        let exe = std::env::current_exe().unwrap();
        let real = tempfile::tempdir_in(exe.parent().unwrap()).unwrap();
        let temp = tempfile::tempdir().unwrap();
        let link = real.path().join("into-temp");
        std::os::unix::fs::symlink(temp.path(), &link).unwrap();
        if is_temp_db_path(&real.path().join("x.lbug")) {
            return; // the build directory itself is under a temp root
        }
        assert!(is_temp_db_path(&temp.path().join("graph.lbug")));
        assert!(
            is_temp_db_path(&link.join("graph.lbug")),
            "the same database through a symlink must get the same supervision"
        );
        assert!(!is_temp_db_path(&real.path().join("graph.lbug")));
    }

    /// nw-729. Supervision is chosen from this predicate, and it tested the
    /// path as SPELLED: `--db graph.lbug` from inside a temp directory read as
    /// a real database, went to launchd, and the client then waited 30s on a
    /// socket launchd's environment never created. The same database named
    /// absolutely worked.
    #[test]
    fn a_relative_spelling_is_classified_like_the_absolute_one() {
        let tmp = Path::new("/private/tmp/nw-scratch");
        let home = Path::new("/home/user/project");
        assert!(is_temp_db_path_from(Path::new("graph.lbug"), Some(tmp)));
        assert!(is_temp_db_path_from(
            Path::new("./sub/graph.lbug"),
            Some(tmp)
        ));
        assert!(is_temp_db_path_from(
            Path::new("../../../tmp/x/graph.lbug"),
            Some(home)
        ));
        // Counterweights: a relative path outside every temp root stays real,
        // `..` that climbs OUT of a temp root is not temp, and absolute
        // spellings answer as they always did.
        assert!(!is_temp_db_path_from(Path::new("graph.lbug"), Some(home)));
        assert!(!is_temp_db_path_from(
            Path::new("../../home/user/brain.lbug"),
            Some(tmp)
        ));
        assert!(is_temp_db_path_from(
            Path::new("/tmp/x/graph.lbug"),
            Some(home)
        ));
        assert!(!is_temp_db_path_from(
            Path::new("/home/user/brain.lbug"),
            Some(tmp)
        ));
        // No working directory to resolve against: judge the spelling alone.
        // This is also how a path read back from a plist or boot log is judged.
        assert!(!is_temp_db_path_from(Path::new("graph.lbug"), None));
        assert!(!is_recorded_temp_db_path(Path::new("graph.lbug")));
        assert!(is_recorded_temp_db_path(Path::new("/tmp/x/graph.lbug")));
    }

    /// nw-781. A publication-layout database has no file at its logical
    /// anchor, so the live production daemon was reported as "database is gone"
    /// with `daemon stop` offered as the way to reclaim it.
    #[cfg(unix)]
    #[test]
    fn gc_state_dirs_does_not_flag_a_live_daemon_on_a_logical_publication_database() {
        use std::os::unix::io::AsRawFd;
        let state = tempfile::tempdir().unwrap();
        let runtime = tempfile::tempdir().unwrap();
        let fallback = tempfile::tempdir().unwrap();
        let db_dir = tempfile::tempdir().unwrap();
        let db = db_dir.path().join("brain.lbug");
        let root = nestweaver_engine::publication::default_publication_root(&db);
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(
            nestweaver_engine::publication::current_pointer_path(&root),
            b"{}",
        )
        .unwrap();
        assert!(!db.exists(), "the anchor itself is never a file");

        let report = with_xdg_state_and_runtime(state.path(), runtime.path(), || {
            seed_state_dir("cafecafe", db.to_str().unwrap());
            let pidfile = pidfile_path("cafecafe");
            std::fs::create_dir_all(pidfile.parent().unwrap()).unwrap();
            std::fs::write(&pidfile, b"").unwrap();
            let held = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(&pidfile)
                .unwrap();
            assert_eq!(unsafe { libc::flock(held.as_raw_fd(), libc::LOCK_EX) }, 0);

            let report = gc_orphaned_daemon_dirs_in(&scratch_gc_roots(
                state.path(),
                runtime.path(),
                fallback.path(),
            ))
            .unwrap();
            unsafe { libc::flock(held.as_raw_fd(), libc::LOCK_UN) };
            report
        });

        assert_eq!(report.spared, vec!["cafecafe".to_string()]);
        assert!(
            report.spared_daemon_database_gone.is_empty(),
            "CURRENT selects a graph, so this database is not gone: {:?}",
            report.spared_daemon_database_gone
        );
    }

    /// The evidence layers are independent: the pidfile flock still spares an
    /// instance whose database path is gone (an unmounted volume), where the
    /// path-based database probe can say nothing.
    #[cfg(unix)]
    #[test]
    fn state_dir_ownership_falls_back_to_the_pidfile_lock_when_the_database_is_gone() {
        use std::os::unix::io::AsRawFd;
        let state = tempfile::tempdir().unwrap();
        let runtime = tempfile::tempdir().unwrap();
        with_xdg_state_and_runtime(state.path(), runtime.path(), || {
            let missing = PathBuf::from("/nonexistent-root-13579/brain.lbug");
            assert_eq!(db_write_lock(&missing), DbWriteLock::Free);
            let pidfile = pidfile_path("aaaabbbb");
            let unowned = state_dir_ownership(&pidfile, &missing);
            assert!(!unowned.is_owned());
            assert_eq!(unowned.database, DbWriteLock::Free);
            assert!(!unowned.pidfile_lock_held);

            std::fs::create_dir_all(pidfile.parent().unwrap()).unwrap();
            std::fs::write(&pidfile, "12345\n").unwrap();
            let held = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(&pidfile)
                .unwrap();
            assert_eq!(unsafe { libc::flock(held.as_raw_fd(), libc::LOCK_EX) }, 0);

            let owned = state_dir_ownership(&pidfile, &missing);
            assert!(owned.is_owned());
            assert_eq!(
                owned.database,
                DbWriteLock::Free,
                "a missing database path must not be reported as held"
            );
            assert!(owned.pidfile_lock_held);

            unsafe { libc::flock(held.as_raw_fd(), libc::LOCK_UN) };
        });
    }

    /// Fork a child that takes a POSIX write lock (`fcntl(F_SETLK, F_WRLCK)`)
    /// on `path` and holds it until killed. A *separate process* is required:
    /// POSIX record locks never conflict with the calling process, so an
    /// in-process lock would be invisible to `F_GETLK`.
    ///
    /// The child touches only async-signal-safe libc calls after `fork` (the
    /// path CString and the pipe are prepared beforehand), which is what makes
    /// this safe from a multi-threaded test harness.
    fn fork_write_lock_holder(path: &Path) -> i32 {
        use std::os::unix::ffi::OsStrExt;
        let c_path = std::ffi::CString::new(path.as_os_str().as_bytes()).unwrap();
        let mut fds = [0 as libc::c_int; 2];
        assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
        // Computed before fork: the child may only make async-signal-safe calls.
        let max_fd = unsafe { libc::sysconf(libc::_SC_OPEN_MAX) }.clamp(256, 65_536) as libc::c_int;
        let pid = unsafe { libc::fork() };
        assert!(pid >= 0, "fork failed");
        if pid == 0 {
            unsafe {
                // A forked child inherits EVERY descriptor the multi-threaded
                // test harness has open, and `flock` locks belong to the open
                // file description — so this long-lived child would silently
                // co-hold any other concurrently running test's flock (e.g.
                // `gc_spares_spawn_handshakes_and_collects_unrelated_orphans`'s
                // spawn lock, which then reads as a live spawn and is spared).
                // Keep only stdio and the readiness pipe.
                for fd in 3..max_fd {
                    if fd != fds[1] {
                        libc::close(fd);
                    }
                }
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

    /// A database nobody has ever created cannot be owned.
    #[test]
    fn write_lock_probe_reports_free_for_missing_database() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(
            db_write_lock(&dir.path().join("never-created.lbug")),
            DbWriteLock::Free
        );
    }

    /// The kernel names the process on the other end of a unix socket — the
    /// unlink-proof evidence that backs both the socket-cleanup guard and the
    /// pidfile-less daemon adoption.
    #[cfg(target_os = "linux")]
    #[test]
    fn unix_socket_peer_cred_reports_pid_and_uid() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("peer.sock");
        let _listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        let stream = std::os::unix::net::UnixStream::connect(&socket).unwrap();

        assert_eq!(
            unix_socket_peer_pid(&stream),
            Some(std::process::id() as i32),
            "SO_PEERCRED must name this process, the listener's owner"
        );
        assert_eq!(
            unix_socket_peer_cred(&stream),
            Some((std::process::id() as i32, unsafe { libc::geteuid() })),
            "the cred variant must report the same PID plus the peer's uid"
        );
    }

    /// An existing but unlocked database is provably free.
    #[test]
    fn write_lock_probe_reports_free_for_unlocked_database() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("brain.lbug");
        std::fs::write(&db, b"not really a database").unwrap();
        let state = db_write_lock(&db);
        assert_eq!(state, DbWriteLock::Free);
        assert!(state.is_provably_free());
        assert!(!state.is_held());
    }

    /// The whole point: another process holding the database is visible to the
    /// kernel by PID, and stays visible no matter what happens to the pidfile.
    #[test]
    fn write_lock_probe_names_the_holding_process() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("brain.lbug");
        std::fs::write(&db, b"not really a database").unwrap();

        let holder = fork_write_lock_holder(&db);
        let state = db_write_lock(&db);
        assert_eq!(
            state,
            DbWriteLock::Held { pid: Some(holder) },
            "the kernel must name the process holding the database write lock"
        );
        assert!(state.is_held());
        assert!(!state.is_provably_free());

        reap(holder);
        // Once the holder is gone the kernel drops its lock — no file on disk
        // has to be cleaned up for the truth to change.
        assert_eq!(db_write_lock(&db), DbWriteLock::Free);
    }

    /// The self-probe guard must work in RELEASE builds, so it is a runtime
    /// branch rather than a `debug_assert` (this workspace sets no
    /// `[profile.release] debug-assertions` override, so an assertion would
    /// vanish from every shipped binary). Probing while holding the store open
    /// must fail closed, never report `Free`.
    ///
    /// Tested by VALUE through `db_write_lock_probe`. Setting the real
    /// `LOCAL_STORE_WRITE_LOCK_HELD` flag here would make every sibling test
    /// that probes a lock fail intermittently — they run on parallel threads
    /// and take no shared lock — which is exactly what the first version of
    /// this test did.
    #[test]
    fn write_lock_probe_refuses_to_run_against_its_own_store() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("brain.lbug");
        std::fs::write(&db, b"not really a database").unwrap();

        assert_eq!(db_write_lock_probe(false, &db), DbWriteLock::Free);

        let guarded = db_write_lock_probe(true, &db);
        assert_eq!(
            guarded,
            DbWriteLock::Unknown,
            "a probe from a store-holding process must fail closed, not report Free"
        );
        assert!(!guarded.is_provably_free());
        assert!(!guarded.is_held());
    }

    /// The entry point agrees with the probe in the DISARMED state, and no
    /// test leaves the process-global flag armed for its neighbours.
    ///
    /// Honest scope: this does NOT pin the wiring. Because the global is
    /// already `false` here, it would still pass if someone hardcoded
    /// `db_write_lock_probe(false, db_path)` — which is precisely the rot that
    /// disables the guard. Pinning that direction requires observing the
    /// entry point with the global ARMED, and arming a process-global inside a
    /// parallel test binary is the exact race removed above (2 failures in 60
    /// runs at `--test-threads=8`). Doing it properly needs a single-test
    /// integration binary where nothing else runs concurrently; until then the
    /// armed direction is covered only by
    /// `write_lock_probe_refuses_to_run_against_its_own_store`, which tests the
    /// inner function by value.
    #[test]
    fn write_lock_probe_entry_point_consults_the_local_store_flag() {
        assert!(
            !local_store_write_lock_held(),
            "no test may leave this process-global flag armed"
        );
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("brain.lbug");
        std::fs::write(&db, b"not really a database").unwrap();
        assert_eq!(db_write_lock(&db), db_write_lock_probe(false, &db));
    }

    /// The canonical store-level authority owns a POSIX compatibility lock as
    /// well as its stable sidecar. Its per-database self-ownership latch must
    /// therefore guard every lifecycle probe, including indirect callers such
    /// as checkpoint-artifact classification.
    #[test]
    fn write_lock_probe_entry_point_refuses_a_canonical_self_held_lease() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("brain.lbug");
        let authority = acquire_db_write_lease(&db).unwrap();

        assert_eq!(db_write_lock(&db), DbWriteLock::Unknown);
        assert!(nestweaver_store::self_holds_write_lease(&db));

        drop(authority);
        assert!(!nestweaver_store::self_holds_write_lease(&db));
        assert_eq!(db_write_lock(&db), DbWriteLock::Free);
    }

    /// Ownership survives an operator deleting the pidfile: the flock evidence
    /// disappears with the inode, the database lock does not.
    #[test]
    fn write_lock_probe_survives_pidfile_unlink() {
        use std::os::unix::io::AsRawFd;

        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("brain.lbug");
        let pidfile = dir.path().join("daemon.pid");
        std::fs::write(&db, b"not really a database").unwrap();
        std::fs::write(&pidfile, "1\n").unwrap();

        let holder = fork_write_lock_holder(&db);
        std::fs::remove_file(&pidfile).unwrap();

        // A fresh pidfile at the same path flocks trivially — the old proof is
        // gone — while the database lock still names the live owner.
        let fresh = std::fs::OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(&pidfile)
            .unwrap();
        assert_eq!(
            unsafe { libc::flock(fresh.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) },
            0,
            "an unlinked-then-recreated pidfile must flock freely (this is the defect)"
        );
        assert_eq!(db_write_lock(&db), DbWriteLock::Held { pid: Some(holder) });

        unsafe { libc::flock(fresh.as_raw_fd(), libc::LOCK_UN) };
        reap(holder);
    }

    /// A fallback root that does not exist is a clean machine, not an error.
    #[cfg(unix)]
    #[test]
    fn gc_fallback_root_absent_is_clean() {
        let state = tempfile::tempdir().unwrap();
        let runtime = tempfile::tempdir().unwrap();
        let fallback = tempfile::tempdir().unwrap();
        let absent = fallback.path().join("never-created");
        with_xdg_state_and_runtime(state.path(), runtime.path(), || {
            let roots = DaemonGcRoots {
                state: state.path().join("nestweaver"),
                runtime: Some(runtime.path().join("nestweaver")),
                socket_fallback: absent,
            };
            let report = gc_orphaned_daemon_dirs_in(&roots).unwrap();
            assert!(report.removed.is_empty());
            assert!(
                !report.socket_fallback_root_untrusted,
                "an absent fallback root is clean, not untrusted"
            );
        });
    }

    /// The squatting threat model, at unit scale: a fallback root that is not
    /// a real directory owned by the expected uid is NEVER swept — no entry
    /// inside it is even read for deletion. Tested by VALUE with a foreign
    /// expected uid (the same seam `secure_fallback_sock_dir` uses), because
    /// the test process cannot chown.
    #[cfg(unix)]
    #[test]
    fn gc_fallback_root_foreign_or_symlinked_is_never_swept() {
        let mut candidates = Default::default();
        let our_uid = unsafe { libc::geteuid() };

        // A root owned by someone else (simulated: expected uid is not ours).
        let root = tempfile::tempdir().unwrap();
        let instance = seed_fallback_dir(root.path(), "aaaabbbb");
        let trusted =
            collect_fallback_candidates(root.path(), our_uid + 1, &mut candidates).unwrap();
        assert!(!trusted, "a foreign-owned fallback root must be refused");
        assert!(candidates.is_empty());
        assert!(
            instance.exists(),
            "a refused root's contents are left untouched"
        );

        // A symlinked root is never followed out of /tmp either.
        let target = tempfile::tempdir().unwrap();
        let behind_symlink = seed_fallback_dir(target.path(), "aaaabbbb");
        let link_parent = tempfile::tempdir().unwrap();
        let link = link_parent.path().join("nw-sock-link");
        std::os::unix::fs::symlink(target.path(), &link).unwrap();
        let trusted = collect_fallback_candidates(&link, our_uid, &mut candidates).unwrap();
        assert!(!trusted, "a symlinked fallback root must be refused");
        assert!(candidates.is_empty());
        assert!(behind_symlink.exists());
    }

    /// A squatted fallback root skips ONLY that root: the state and runtime
    /// sweeps still run, and the report says the fallback was not checked.
    #[cfg(unix)]
    #[test]
    fn gc_reports_and_skips_a_squatted_fallback_root() {
        let state = tempfile::tempdir().unwrap();
        let runtime = tempfile::tempdir().unwrap();
        // A symlink stands in for the squat (cannot chown in a test).
        let target = tempfile::tempdir().unwrap();
        let behind_symlink = seed_fallback_dir(target.path(), "aaaabbbb");
        let link_parent = tempfile::tempdir().unwrap();
        let link = link_parent.path().join("fallback");
        std::os::unix::fs::symlink(target.path(), &link).unwrap();
        let scratch = non_temp_gc_scratch();
        let deleted_db = scratch.path().join("brain.lbug");
        with_xdg_state_and_runtime(state.path(), runtime.path(), || {
            seed_state_dir("aaaabbbb", deleted_db.to_str().unwrap());
            let rt = seed_runtime_dir("aaaabbbb");
            let roots = DaemonGcRoots {
                state: state.path().join("nestweaver"),
                runtime: Some(runtime.path().join("nestweaver")),
                socket_fallback: link,
            };

            let report = gc_orphaned_daemon_dirs_in(&roots).unwrap();

            assert!(report.socket_fallback_root_untrusted);
            assert_eq!(
                report.removed,
                vec![
                    (GcRoot::PersistentState, "aaaabbbb".to_string()),
                    (GcRoot::RuntimeDir, "aaaabbbb".to_string()),
                ]
            );
            assert!(!rt.exists());
            assert!(
                behind_symlink.exists(),
                "the untrusted root's contents must survive"
            );
        });
    }

    /// `NESTWEAVER_SOCK_FALLBACK_DIR` relocates the whole fallback root, so
    /// tests (and only tests) keep the sweep off the operator's real
    /// `/tmp/nw-sock-<uid>`.
    #[test]
    fn socket_fallback_root_honors_the_env_override() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
        let previous = std::env::var_os("NESTWEAVER_SOCK_FALLBACK_DIR");
        unsafe {
            std::env::set_var("NESTWEAVER_SOCK_FALLBACK_DIR", "/scratch/nw-sock-test");
        }
        let overridden = socket_fallback_root();
        unsafe {
            match previous {
                Some(value) => std::env::set_var("NESTWEAVER_SOCK_FALLBACK_DIR", value),
                None => std::env::remove_var("NESTWEAVER_SOCK_FALLBACK_DIR"),
            }
        }
        assert_eq!(overridden, PathBuf::from("/scratch/nw-sock-test"));
    }

    /// Set all three env roots under one ENV_LOCK acquisition (the lock is a
    /// plain std Mutex and is not reentrant — no nesting).
    fn with_state_runtime_and_fallback<T>(
        state: &Path,
        runtime: &Path,
        fallback: &Path,
        test: impl FnOnce() -> T,
    ) -> T {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
        let previous_state = std::env::var_os("XDG_STATE_HOME");
        let previous_runtime = std::env::var_os("XDG_RUNTIME_DIR");
        let previous_fallback = std::env::var_os("NESTWEAVER_SOCK_FALLBACK_DIR");
        unsafe {
            std::env::set_var("XDG_STATE_HOME", state);
            std::env::set_var("XDG_RUNTIME_DIR", runtime);
            std::env::set_var("NESTWEAVER_SOCK_FALLBACK_DIR", fallback);
        }
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(test));
        unsafe {
            match previous_state {
                Some(value) => std::env::set_var("XDG_STATE_HOME", value),
                None => std::env::remove_var("XDG_STATE_HOME"),
            }
            match previous_runtime {
                Some(value) => std::env::set_var("XDG_RUNTIME_DIR", value),
                None => std::env::remove_var("XDG_RUNTIME_DIR"),
            }
            match previous_fallback {
                Some(value) => std::env::set_var("NESTWEAVER_SOCK_FALLBACK_DIR", value),
                None => std::env::remove_var("NESTWEAVER_SOCK_FALLBACK_DIR"),
            }
        }
        match result {
            Ok(value) => value,
            Err(panic) => std::panic::resume_unwind(panic),
        }
    }

    /// A clean shutdown of a TEMP-database daemon unlinks all three of its
    /// per-instance directories, so counts stop growing between sweeps.
    #[test]
    fn temp_db_shutdown_unlinks_state_runtime_and_fallback_dirs() {
        let state = tempfile::tempdir().unwrap();
        let runtime = tempfile::tempdir().unwrap();
        let fallback = tempfile::tempdir().unwrap();
        let db_dir = tempfile::tempdir().unwrap();
        with_state_runtime_and_fallback(state.path(), runtime.path(), fallback.path(), || {
            let db = db_dir.path().join("brain.lbug");
            std::fs::write(&db, b"not really a database").unwrap();
            assert!(is_temp_db_path(&db));
            seed_state_dir("aaaabbbb", db.to_str().unwrap());
            let rt = seed_runtime_dir("aaaabbbb");
            let fb = seed_fallback_dir(fallback.path(), "aaaabbbb");

            remove_instance_dirs_for_temp_db(&db, "aaaabbbb");

            assert!(!log_dir("aaaabbbb").exists(), "state dir must go");
            assert!(!rt.exists(), "runtime dir (with spawnlock) must go");
            assert!(!fb.exists(), "socket-fallback dir must go");
            // The fallback ROOT is not the daemon's to remove.
            assert!(fallback.path().exists());
        });
    }

    /// The spawnlock veto: a client mid-respawn holds `daemon.spawnlock`
    /// across the old daemon's shutdown and hands the locked file to the
    /// child, which refuses to start when the path it inherited is gone
    /// ("inherited parent spawnlock cannot be matched" — the failure the
    /// pre-change restart test produced). A held spawnlock must pass every
    /// directory to the successor untouched.
    #[cfg(unix)]
    #[test]
    fn temp_db_shutdown_keeps_every_directory_while_the_spawnlock_is_held() {
        use std::os::unix::io::AsRawFd;
        let state = tempfile::tempdir().unwrap();
        let runtime = tempfile::tempdir().unwrap();
        let fallback = tempfile::tempdir().unwrap();
        let db_dir = tempfile::tempdir().unwrap();
        with_state_runtime_and_fallback(state.path(), runtime.path(), fallback.path(), || {
            let db = db_dir.path().join("brain.lbug");
            std::fs::write(&db, b"not really a database").unwrap();
            assert!(is_temp_db_path(&db));
            seed_state_dir("bbbbcccc", db.to_str().unwrap());
            let rt = seed_runtime_dir("bbbbcccc");
            let fb = seed_fallback_dir(fallback.path(), "bbbbcccc");
            // Hold the spawnlock the way a respawning client does.
            let spawnlock = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(rt.join("daemon.spawnlock"))
                .unwrap();
            assert_eq!(
                unsafe { libc::flock(spawnlock.as_raw_fd(), libc::LOCK_EX) },
                0
            );

            remove_instance_dirs_for_temp_db(&db, "bbbbcccc");

            assert!(
                log_dir("bbbbcccc").exists(),
                "state dir passes to the successor"
            );
            assert!(rt.exists(), "runtime dir passes to the successor");
            assert!(fb.exists(), "fallback dir passes to the successor");

            unsafe { libc::flock(spawnlock.as_raw_fd(), libc::LOCK_UN) };
        });
    }

    /// The gate: a daemon serving a REAL database must never delete its state
    /// dir on shutdown. Same predicate the sweep and launchd use.
    #[test]
    fn real_db_shutdown_keeps_every_directory() {
        let state = tempfile::tempdir().unwrap();
        let runtime = tempfile::tempdir().unwrap();
        let fallback = tempfile::tempdir().unwrap();
        with_state_runtime_and_fallback(state.path(), runtime.path(), fallback.path(), || {
            // Any stable path outside the temp roots serves as a real database.
            let db = stable_non_temp_path();
            seed_state_dir("ccccdddd", db.to_str().unwrap());
            let rt = seed_runtime_dir("ccccdddd");
            let fb = seed_fallback_dir(fallback.path(), "ccccdddd");

            remove_instance_dirs_for_temp_db(&db, "ccccdddd");

            assert!(log_dir("ccccdddd").exists());
            assert!(rt.exists());
            assert!(fb.exists());
        });
    }

    /// nw-245: `EFFECTIVE_CONFIG_BINDING_MAX_BYTES` is `64 * 1024`. Turning
    /// that `*` into a `+` yields 1088 — still large enough for every small
    /// record the other tests write, so nothing noticed. Pin the ceiling from
    /// both sides at literal sizes chosen so multiplication and addition
    /// disagree: an 8 KiB record must be ACCEPTED (1088 would reject it), and
    /// an oversize record must report the real 65536 limit back to the caller.
    #[test]
    fn effective_config_binding_ceiling_accepts_eight_kib_and_reports_sixty_four_kib() {
        let temp = tempfile::tempdir().unwrap();
        with_xdg_runtime(temp.path(), || {
            let binding =
                EffectiveConfigBinding::new(4242, EffectiveConfigBindingSource::CompiledDefaults);
            write_effective_config_binding("padded", &binding).unwrap();
            let path = effective_config_binding_path("padded");

            // Trailing whitespace keeps the payload valid JSON, so the only
            // thing 8 KiB changes is whether the size gate lets it through.
            let mut bytes = serde_json::to_vec(&binding).unwrap();
            assert!(
                bytes.len() < 8192,
                "the unpadded record must be smaller than the padding target"
            );
            bytes.resize(8192, b' ');
            std::fs::write(&path, &bytes).unwrap();
            assert_eq!(std::fs::metadata(&path).unwrap().len(), 8192);

            let read_back = read_effective_config_binding("padded").unwrap_or_else(|error| {
                panic!(
                    "an 8192-byte binding is under the 64 KiB ceiling and must be read back, \
                     got {error}"
                )
            });
            assert_eq!(read_back, binding);

            // The ceiling the reader hands back must be the real one. A `+`
            // mutant would surface 1088 here.
            std::fs::write(&path, vec![b' '; 70_000]).unwrap();
            match read_effective_config_binding("padded") {
                Err(EffectiveConfigBindingError::TooLarge { size, max, .. }) => {
                    assert_eq!(size, 70_000);
                    assert_eq!(max, 65_536, "the binding ceiling must be 64 * 1024");
                }
                other => panic!("expected TooLarge for a 70000-byte binding, got {other:?}"),
            }
        });
    }

    /// nw-245: same arithmetic mutant on `LAST_SUCCESSFUL_CONFIG_MAX_BYTES`.
    /// `64 + 1024` = 1088 still round-trips the tiny records the existing
    /// tests write, and the existing oversize test sizes its payload FROM the
    /// constant, so it moves with the mutation. Use literal sizes instead.
    #[test]
    fn last_successful_config_ceiling_accepts_eight_kib_and_reports_sixty_four_kib() {
        let temp = tempfile::tempdir().unwrap();
        with_xdg_state(temp.path(), || {
            let db = temp.path().join("brain.lbug");
            let config = temp.path().join("instance.toml");
            std::fs::write(&config, "instance_id = \"test\"\n").unwrap();
            let record = write_last_successful_config(&db, &config).unwrap();
            let path = last_successful_config_path(&db);

            let mut bytes = serde_json::to_vec(&record).unwrap();
            assert!(
                bytes.len() < 8192,
                "the unpadded record must be smaller than the padding target"
            );
            bytes.resize(8192, b' ');
            std::fs::write(&path, &bytes).unwrap();
            assert_eq!(std::fs::metadata(&path).unwrap().len(), 8192);

            let read_back = read_last_successful_config(&db).unwrap_or_else(|error| {
                panic!(
                    "an 8192-byte record is under the 64 KiB ceiling and must be read back, \
                     got {error}"
                )
            });
            assert_eq!(read_back, record);

            std::fs::write(&path, vec![b' '; 70_000]).unwrap();
            match read_last_successful_config(&db) {
                Err(LastSuccessfulConfigError::TooLarge { size, max, .. }) => {
                    assert_eq!(size, 70_000);
                    assert_eq!(max, 65_536, "the record ceiling must be 64 * 1024");
                }
                other => panic!("expected TooLarge for a 70000-byte record, got {other:?}"),
            }
        });
    }

    /// nw-245: `mark_verified_nestweaver_managed_start`,
    /// `clear_verified_nestweaver_managed_start`, and
    /// `is_verified_nestweaver_managed_start` are the whole gate behind the
    /// `DaemonLifecycleOwner` a daemon publishes (`server.rs`). Nothing
    /// observed the marker, so gutting `mark`/`clear` into `()` — or pinning
    /// the reader to `false`, which downgrades EVERY daemon to
    /// `ExternalOrUnknown` — changed real behaviour with the suite still
    /// green. Observe the effect: set, read back, clear, read back.
    ///
    /// Holds `ENV_LOCK` because the marker is process-global and `server.rs`'s
    /// in-process daemon e2e tests read it while they run under the same lock.
    #[test]
    fn verified_nestweaver_managed_start_marker_sets_clears_and_reads_back() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
        let previous = is_verified_nestweaver_managed_start();

        clear_verified_nestweaver_managed_start();
        assert!(
            !is_verified_nestweaver_managed_start(),
            "an unmarked process must not claim a NestWeaver-managed start"
        );

        mark_verified_nestweaver_managed_start();
        assert!(
            is_verified_nestweaver_managed_start(),
            "marking the managed start must be observable; otherwise every daemon \
             publishes DaemonLifecycleOwner::ExternalOrUnknown"
        );

        // A second mark must stay idempotent rather than toggling.
        mark_verified_nestweaver_managed_start();
        assert!(is_verified_nestweaver_managed_start());

        clear_verified_nestweaver_managed_start();
        assert!(
            !is_verified_nestweaver_managed_start(),
            "clearing the marker must be observable; otherwise a failed spawn \
             leaves the daemon falsely claiming NestWeaver management"
        );

        if previous {
            mark_verified_nestweaver_managed_start();
        }
    }
}

/// Supervision observed from the live process, never from installed unit files.
/// Linux cgroup membership is read between two process-generation snapshots so
/// a reused PID cannot supply another process's supervision evidence.
///
/// Being inside a user service's cgroup is not enough: a daemon launched
/// directly by the CLI from within an unrelated user service (a terminal
/// multiplexer, a remote-control service) inherits that cgroup. `systemd-user`
/// is reported only when the user manager confirms that the enclosing unit's
/// main process is this very daemon. When that cannot be established the
/// answer is `unknown/unverifiable` (nw-1157).
pub fn process_supervision(pid: i32) -> &'static str {
    #[cfg(target_os = "linux")]
    {
        let stat = format!("/proc/{pid}/stat");
        let generation = |text: &str| {
            text.rsplit_once(") ")
                .and_then(|(_, fields)| fields.split_whitespace().nth(19))
                .map(str::to_owned)
        };
        let before = std::fs::read_to_string(&stat)
            .ok()
            .and_then(|s| generation(&s));
        let groups = std::fs::read_to_string(format!("/proc/{pid}/cgroup"));
        let Ok(groups) = groups else {
            return "unknown/unverifiable";
        };
        // Resolve ownership before the second snapshot so a PID reused while
        // the user manager is being asked cannot lend its evidence to us.
        // SAFETY: geteuid has no preconditions and cannot fail.
        let uid = unsafe { libc::geteuid() };
        let verdict = supervision_from_cgroups(&groups, pid, uid, &user_unit_main_pid);
        let after = std::fs::read_to_string(&stat)
            .ok()
            .and_then(|s| generation(&s));
        if before.is_none() || before != after {
            return "unknown/unverifiable";
        }
        verdict
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = pid;
        "unknown/unverifiable"
    }
}

static SELF_SUPERVISION: std::sync::OnceLock<&'static str> = std::sync::OnceLock::new();

/// Return the cached verdict, computing it with `probe` only on first use.
fn cached_verdict(
    cell: &std::sync::OnceLock<&'static str>,
    probe: impl FnOnce() -> &'static str,
) -> &'static str {
    cell.get_or_init(probe)
}

/// Supervision of this daemon process, computed once per process: a running
/// daemon's supervisor cannot change during its life, and the probe may spawn
/// `systemctl`. The server primes it at startup on a blocking thread
/// ([`self_supervision`] from a request handler would otherwise block a
/// runtime worker on first use).
pub fn self_supervision() -> &'static str {
    cached_verdict(&SELF_SUPERVISION, || {
        process_supervision(std::process::id() as i32)
    })
}

/// Ask the calling user's systemd manager for a unit's main PID. Any failure
/// (no `systemctl`, no user manager reachable, timeout, unparsable output) is
/// `None`: ownership is then unverifiable, never assumed.
#[cfg(target_os = "linux")]
fn user_unit_main_pid(unit: &str) -> Option<i32> {
    use std::process::{Command, Stdio};
    let mut child = Command::new("systemctl")
        .args([
            "--user",
            "show",
            "--property=MainPID",
            "--value",
            "--",
            unit,
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    loop {
        match child.try_wait() {
            Ok(Some(status)) if status.success() => break,
            Ok(Some(_)) | Err(_) => return None,
            Ok(None) if std::time::Instant::now() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
            Ok(None) => std::thread::sleep(std::time::Duration::from_millis(10)),
        }
    }
    let mut out = String::new();
    std::io::Read::read_to_string(&mut child.stdout.take()?, &mut out).ok()?;
    out.trim().parse::<i32>().ok().filter(|main| *main > 0)
}

/// Classify a process from its `/proc/<pid>/cgroup` text.
///
/// `main_pid_of` reports the main PID of a user unit as the user manager sees
/// it. `systemd-user` requires the innermost service of the user manager's
/// subtree to belong to `uid` and to name `pid` as its main process.
#[cfg(target_os = "linux")]
fn supervision_from_cgroups(
    groups: &str,
    pid: i32,
    uid: u32,
    main_pid_of: &dyn Fn(&str) -> Option<i32>,
) -> &'static str {
    let mut observed = false;
    for line in groups.lines() {
        let Some(path) = line.splitn(3, ':').nth(2) else {
            return "unknown/unverifiable";
        };
        if !path.starts_with('/') {
            return "unknown/unverifiable";
        }
        observed = true;
        let units: Vec<_> = path.split('/').collect();
        let service = units
            .iter()
            .rev()
            .find(|unit| unit.ends_with(".service") && !unit.starts_with("user@"));
        if let Some(service) = service {
            let manager = format!("user@{uid}.service");
            let in_own_user_manager =
                units.contains(&"user.slice") && units.contains(&manager.as_str());
            if !in_own_user_manager {
                return "unknown/unverifiable";
            }
            return if main_pid_of(service) == Some(pid) {
                "systemd-user"
            } else {
                // The enclosing unit exists but does not run this process as
                // its main process: it may be a wrapper that supervises it or
                // an unrelated service that merely hosts a direct launch.
                "unknown/unverifiable"
            };
        }
    }
    if observed {
        "ad-hoc"
    } else {
        "unknown/unverifiable"
    }
}

#[cfg(all(test, target_os = "linux"))]
mod supervision_tests {
    use super::*;

    const OWN_UNIT: &str =
        "0::/user.slice/user-1000.slice/user@1000.service/app.slice/nestweaver.service";
    const UNRELATED: &str =
        "0::/user.slice/user-1000.slice/user@1000.service/app.slice/codex-remote-control.service";

    #[test]
    fn supervision_requires_live_process_cgroup_evidence() {
        let own = |unit: &str| (unit == "nestweaver.service").then_some(4242);
        assert_eq!(
            supervision_from_cgroups(OWN_UNIT, 4242, 1000, &own),
            "systemd-user"
        );
        assert_eq!(
            supervision_from_cgroups(
                "0::/user.slice/user-1000.slice/session-2.scope",
                4242,
                1000,
                &own
            ),
            "ad-hoc"
        );
        assert_eq!(
            supervision_from_cgroups("0::/system.slice/nestweaver.service", 4242, 1000, &own),
            "unknown/unverifiable"
        );
        assert_eq!(
            supervision_from_cgroups("unreadable", 4242, 1000, &own),
            "unknown/unverifiable"
        );
        assert_eq!(process_supervision(i32::MAX), "unknown/unverifiable");
    }

    /// nw-1157: a daemon started directly by the CLI inside an unrelated user
    /// service inherits that service's cgroup. The service's main process is
    /// someone else, so the daemon must not be called systemd-supervised.
    #[test]
    fn unrelated_user_service_cgroup_is_not_reported_as_supervision() {
        let unrelated_main = |unit: &str| (unit == "codex-remote-control.service").then_some(77);
        assert_eq!(
            supervision_from_cgroups(UNRELATED, 4242, 1000, &unrelated_main),
            "unknown/unverifiable"
        );
    }

    /// nw-1157: the same unit that runs the daemon as its main process is
    /// verified; the verdict follows the manager's answer, not the unit name.
    #[test]
    fn own_user_unit_with_the_daemon_as_main_process_is_verified() {
        let manager = |unit: &str| (unit == "codex-remote-control.service").then_some(4242);
        assert_eq!(
            supervision_from_cgroups(UNRELATED, 4242, 1000, &manager),
            "systemd-user"
        );
    }

    /// nw-1157: the daemon's own verdict is probed once, however often it is read.
    #[test]
    fn self_verdict_is_computed_once() {
        let cell = std::sync::OnceLock::new();
        let calls = std::sync::atomic::AtomicUsize::new(0);
        let probe = || {
            calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            "systemd-user"
        };
        assert_eq!(cached_verdict(&cell, probe), "systemd-user");
        assert_eq!(cached_verdict(&cell, probe), "systemd-user");
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    /// nw-1157: no answer from the user manager (no systemctl, no bus, stale
    /// unit) and a manager belonging to another account are both unverifiable.
    #[test]
    fn unavailable_or_foreign_ownership_evidence_is_unverifiable() {
        let unavailable = |_: &str| None;
        assert_eq!(
            supervision_from_cgroups(OWN_UNIT, 4242, 1000, &unavailable),
            "unknown/unverifiable"
        );
        let answers = |_: &str| Some(4242);
        assert_eq!(
            supervision_from_cgroups(OWN_UNIT, 4242, 1001, &answers),
            "unknown/unverifiable"
        );
    }
}

/// Read-only exact-entry inspection. Missing database identity remains an
/// explicit refusal; directory age and absent files never prove writer absence.
pub fn inspect_runtime_entry(path: &Path) -> std::io::Result<serde_json::Value> {
    inspect_runtime_entry_in(path, &daemon_gc_roots())
}

fn exact_runtime_entry(path: &Path, roots: &DaemonGcRoots) -> std::io::Result<PathBuf> {
    use std::os::unix::fs::MetadataExt;
    let metadata = std::fs::symlink_metadata(path)?;
    if !metadata.is_dir() || metadata.uid() != unsafe { libc::geteuid() } {
        return Err(std::io::Error::other(
            "runtime entry must be an owned real directory",
        ));
    }
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .filter(|name| is_instance_dir_name(name))
        .ok_or_else(|| {
            std::io::Error::other("select one exact 8-hex runtime entry, never a root or glob")
        })?;
    let parent = path
        .parent()
        .ok_or_else(|| std::io::Error::other("runtime entry has no parent"))?
        .canonicalize()?;
    let root = roots.pidfile_root().canonicalize()?;
    if parent != root {
        return Err(std::io::Error::other(
            "entry is not directly inside the selected runtime root",
        ));
    }
    Ok(parent.join(name))
}

fn inspect_runtime_entry_in(
    path: &Path,
    roots: &DaemonGcRoots,
) -> std::io::Result<serde_json::Value> {
    let path = exact_runtime_entry(path, roots)?;
    let mut contents = Vec::new();
    for entry in std::fs::read_dir(&path)? {
        let entry = entry?;
        let meta = std::fs::symlink_metadata(entry.path())?;
        contents.push(
            serde_json::json!({"name": entry.file_name().to_string_lossy(),
            "bytes": meta.len(), "directory": meta.is_dir(), "symlink": meta.is_symlink()}),
        );
    }
    contents.sort_by_key(|entry| entry["name"].as_str().unwrap_or_default().to_owned());
    let age = std::fs::metadata(&path)?
        .modified()
        .ok()
        .and_then(|time| time.elapsed().ok())
        .map(|age| age.as_secs());
    let name = path.file_name().unwrap_or_default();
    let identified = db_path_and_source_from_log_dir(&roots.state.join(name));
    let database = identified.as_ref().map(|(path, _)| path);
    let database_source = identified.as_ref().map(|(_, source)| source.as_str());
    Ok(
        serde_json::json!({"path": path, "contents": contents, "age_seconds": age,
        "database": database, "database_source": database_source, "ownership_proof": "not established by inspection",
        "prune_requires": "explicit --database matching this instance, exclusive spawn admission and database lease; only an empty entry or empty spawnlock is eligible"}),
    )
}

/// Prune only an explicitly selected, identity-bound empty runtime entry.
/// A lost log can be replaced by the exact database selection, never by age.
pub fn prune_runtime_entry(path: &Path, database: &Path) -> std::io::Result<()> {
    prune_runtime_entry_in(path, database, &daemon_gc_roots())
}

fn prune_runtime_entry_in(
    path: &Path,
    database: &Path,
    roots: &DaemonGcRoots,
) -> std::io::Result<()> {
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
    let path = exact_runtime_entry(path, roots)?;
    let identity = crate::instance_id_from_db_path(database);
    let legacy_identity = legacy_instance_id_from_db_path(database);
    let selected_name = path.file_name().and_then(|name| name.to_str());
    if selected_name != Some(identity.as_str()) && selected_name != Some(legacy_identity.as_str()) {
        return Err(std::io::Error::other(
            "database identity does not match a known current or legacy hash for the exact runtime entry",
        ));
    }
    // A runtime-only operation must not create a missing database. The
    // existing-only lease below repeats this at the authority boundary.
    if !std::fs::symlink_metadata(database)?.is_file() {
        return Err(std::io::Error::other(
            "database must be an existing regular file",
        ));
    }
    let directory = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(&path)?;
    let expected = directory.metadata()?;
    let same_directory = |candidate: &Path| -> std::io::Result<bool> {
        let current = std::fs::symlink_metadata(candidate)?;
        Ok(current.is_dir() && current.dev() == expected.dev() && current.ino() == expected.ino())
    };
    let validate_contents = |candidate: &Path| -> std::io::Result<()> {
        for entry in std::fs::read_dir(candidate)? {
            let entry = entry?;
            let metadata = std::fs::symlink_metadata(entry.path())?;
            if entry.file_name() != "daemon.spawnlock" || !metadata.is_file() || metadata.len() != 0
            {
                return Err(std::io::Error::other(
                    "entry has a PID, socket, nonempty lock or other ambiguous content; inspect it without deleting",
                ));
            }
        }
        Ok(())
    };
    validate_contents(&path)?;
    if !db_write_lock(database).is_provably_free() {
        return Err(std::io::Error::other(
            "database writer is live or unverifiable; runtime entry spared",
        ));
    }
    let _writer = nestweaver_store::acquire_existing_db_write_lease(database).map_err(|error| {
        std::io::Error::other(format!("database/instance lease unavailable: {error:?}"))
    })?;
    let _admission = gc_spawn_admission(&path)?
        .ok_or_else(|| std::io::Error::other("spawn admission is held; runtime entry spared"))?;
    validate_contents(&path)?;
    if !same_directory(&path)? {
        return Err(std::io::Error::other(
            "runtime directory changed during admission; spared",
        ));
    }
    // Rename first while holding admission; pathname waiters revalidate and
    // retry against a fresh runtime. Never recursively delete a retired entry:
    // a concurrent replacement or unexpected new file must remain inspectable.
    let parent = path
        .parent()
        .ok_or_else(|| std::io::Error::other("runtime has no parent"))?;
    let retired = tempfile::Builder::new()
        .prefix(".prune-retired-")
        .tempdir_in(parent)?
        .keep();
    let destination = retired.join("instance");
    if let Err(error) = std::fs::rename(&path, &destination) {
        let _ = std::fs::remove_dir(&retired);
        return Err(error);
    }
    if !same_directory(&destination)? || validate_contents(&destination).is_err() {
        return Err(std::io::Error::other(format!(
            "runtime changed during retirement; nothing deleted, inspect {}",
            retired.display()
        )));
    }
    // Unlink only the admitted lock through the held directory descriptor, so
    // replacing a pathname cannot redirect deletion into another directory.
    if unsafe { libc::unlinkat(directory.as_raw_fd(), c"daemon.spawnlock".as_ptr(), 0) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    std::fs::remove_dir(&destination)?;
    std::fs::remove_dir(&retired)
}

#[cfg(test)]
mod runtime_inspection_tests {
    use super::*;
    fn fixture() -> (tempfile::TempDir, DaemonGcRoots, PathBuf, PathBuf) {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("runtime");
        std::fs::create_dir(&root).unwrap();
        let database = temp.path().join("fixture.lbug");
        std::fs::write(&database, b"fixture lock only").unwrap();
        let entry = root.join(crate::instance_id_from_db_path(&database));
        std::fs::create_dir(&entry).unwrap();
        // Explicit, so the result does not depend on the umask.
        std::fs::set_permissions(&entry, std::os::unix::fs::PermissionsExt::from_mode(0o755))
            .unwrap();
        let roots = DaemonGcRoots {
            state: root,
            runtime: None,
            socket_fallback: temp.path().join("fallback"),
        };
        (temp, roots, database, entry)
    }
    #[test]
    fn inspection_is_read_only_and_empty_prune_requires_database_identity() {
        let (_temp, roots, database, entry) = fixture();
        let report = inspect_runtime_entry_in(&entry, &roots).unwrap();
        assert_eq!(report["contents"], serde_json::json!([]));
        assert!(std::fs::read_dir(&entry).unwrap().next().is_none());
        assert!(prune_runtime_entry_in(&entry, &database.with_extension("wrong"), &roots).is_err());
        prune_runtime_entry_in(&entry, &database, &roots).unwrap();
        assert!(!entry.exists());
        assert!(inspect_runtime_entry_in(&roots.state, &roots).is_err());
    }
    /// Write a `daemon.meta.json` the way a daemon would, then let `edit`
    /// rewrite its JSON so a negative can break exactly one field.
    fn write_meta_for(entry: &Path, database: &Path, edit: impl FnOnce(&mut serde_json::Value)) {
        let mut meta = serde_json::json!({
            "version": 1,
            "db": database,
            "instance_id": entry.file_name().unwrap().to_str().unwrap(),
            "config": null,
            "idle_timeout_secs": 600,
            "pid": 1,
            "written_at": 1,
        });
        edit(&mut meta);
        use std::os::unix::fs::PermissionsExt;
        let path = entry.join(DAEMON_META_FILE);
        std::fs::write(&path, serde_json::to_vec(&meta).unwrap()).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
    }

    #[test]
    fn daemon_meta_names_the_database_when_the_log_is_empty() {
        let (_temp, roots, database, entry) = fixture();
        std::fs::write(entry.join("daemon.log"), b"").unwrap();
        write_meta_for(&entry, &database, |_| {});
        assert_eq!(db_path_from_log_dir(&entry), Some(database.clone()));
        let report = inspect_runtime_entry_in(&entry, &roots).unwrap();
        assert_eq!(report["database"], serde_json::json!(database));
        assert_eq!(report["database_source"], "meta");
        assert_eq!(report["ownership_proof"], "not established by inspection");
    }

    #[test]
    fn daemon_meta_is_accepted_under_the_legacy_directory_name() {
        let (_temp, roots, database, entry) = fixture();
        let legacy = roots.state.join(legacy_instance_id_from_db_path(&database));
        std::fs::rename(&entry, &legacy).unwrap();
        let legacy_name = legacy.file_name().unwrap().to_str().unwrap().to_owned();
        write_meta_for(&legacy, &database, |meta| {
            meta["instance_id"] = serde_json::json!(legacy_name);
        });
        assert_eq!(db_path_from_log_dir(&legacy), Some(database));
    }

    #[test]
    fn daemon_meta_without_a_file_or_with_a_log_reports_the_log_source() {
        let (_temp, roots, database, entry) = fixture();
        let report = inspect_runtime_entry_in(&entry, &roots).unwrap();
        assert_eq!(report["database"], serde_json::Value::Null);
        assert_eq!(report["database_source"], serde_json::Value::Null);
        std::fs::write(
            entry.join("daemon.log"),
            format!(
                "[daemon] starting for {} (instance x)\n",
                database.display()
            ),
        )
        .unwrap();
        let report = inspect_runtime_entry_in(&entry, &roots).unwrap();
        assert_eq!(report["database"], serde_json::json!(database));
        assert_eq!(report["database_source"], "log");
    }

    #[test]
    fn daemon_meta_that_fails_binding_is_ignored_and_the_log_wins() {
        let logged = |entry: &Path| {
            std::fs::write(
                entry.join("daemon.log"),
                "[daemon] starting for /logged/db.lbug (instance x)\n",
            )
            .unwrap();
        };
        type Break = Box<dyn Fn(&Path, &Path)>;
        let cases: Vec<(&str, Break)> = vec![
            (
                "wrong database for the directory name",
                Box::new(|entry, database| {
                    write_meta_for(entry, database, |meta| {
                        meta["db"] = serde_json::json!("/elsewhere/other.lbug");
                    })
                }),
            ),
            (
                "wrong instance_id field",
                Box::new(|entry, database| {
                    write_meta_for(entry, database, |meta| {
                        meta["instance_id"] = serde_json::json!("deadbeef");
                    })
                }),
            ),
            (
                "version 2",
                Box::new(|entry, database| {
                    write_meta_for(entry, database, |meta| {
                        meta["version"] = serde_json::json!(2)
                    })
                }),
            ),
            (
                "relative database",
                Box::new(|entry, database| {
                    write_meta_for(entry, database, |meta| {
                        meta["db"] = serde_json::json!("relative/db.lbug");
                    })
                }),
            ),
            (
                "malformed json",
                Box::new(|entry, _| {
                    std::fs::write(entry.join(DAEMON_META_FILE), b"{\"version\": 1, \"db\"")
                        .unwrap()
                }),
            ),
            (
                "oversized",
                Box::new(|entry, database| {
                    write_meta_for(entry, database, |meta| {
                        meta["config"] = serde_json::json!("x".repeat(8192));
                    })
                }),
            ),
            (
                "symlinked",
                Box::new(|entry, database| {
                    let real = entry.parent().unwrap().join("planted.json");
                    write_meta_for(entry, database, |_| {});
                    std::fs::rename(entry.join(DAEMON_META_FILE), &real).unwrap();
                    std::os::unix::fs::symlink(&real, entry.join(DAEMON_META_FILE)).unwrap();
                }),
            ),
            (
                "group-writable",
                Box::new(|entry, database| {
                    use std::os::unix::fs::PermissionsExt;
                    write_meta_for(entry, database, |_| {});
                    std::fs::set_permissions(
                        entry.join(DAEMON_META_FILE),
                        std::fs::Permissions::from_mode(0o664),
                    )
                    .unwrap();
                }),
            ),
            (
                "not a regular file",
                Box::new(|entry, _| std::fs::create_dir(entry.join(DAEMON_META_FILE)).unwrap()),
            ),
        ];
        for (label, break_it) in cases {
            let (_temp, roots, database, entry) = fixture();
            break_it(&entry, &database);
            // Nothing else in the entry: ignored meta means no database.
            assert_eq!(db_path_from_log_dir(&entry), None, "{label}");
            logged(&entry);
            let report = inspect_runtime_entry_in(&entry, &roots)
                .unwrap_or_else(|error| panic!("{label}: inspect must not fail: {error}"));
            assert_eq!(report["database"], "/logged/db.lbug", "{label}");
            assert_eq!(report["database_source"], "log", "{label}");
        }
    }

    #[test]
    fn the_meta_trust_decision_by_value() {
        // (file uid, mode, current uid) -> trusted
        assert!(meta_owner_and_mode_trusted(1000, 0o100600, 1000));
        assert!(meta_owner_and_mode_trusted(1000, 0o040755, 1000));
        assert!(
            !meta_owner_and_mode_trusted(0, 0o100600, 1000),
            "foreign uid"
        );
        assert!(
            !meta_owner_and_mode_trusted(1000, 0o100660, 1000),
            "group-writable"
        );
        assert!(
            !meta_owner_and_mode_trusted(1000, 0o100602, 1000),
            "other-writable"
        );
        assert!(
            !meta_owner_and_mode_trusted(1000, 0o040775, 1000),
            "group-writable dir"
        );
    }

    #[test]
    fn daemon_meta_in_a_symlinked_instance_directory_is_ignored() {
        let (temp, _roots, database, entry) = fixture();
        write_meta_for(&entry, &database, |_| {});
        assert!(read_daemon_meta(&entry).is_some());
        let alias_root = temp.path().join("alias");
        std::fs::create_dir(&alias_root).unwrap();
        let alias = alias_root.join(entry.file_name().unwrap());
        std::os::unix::fs::symlink(&entry, &alias).unwrap();
        assert_eq!(read_daemon_meta(&alias), None);
        assert_eq!(db_path_from_log_dir(&alias), None);
    }

    #[test]
    fn daemon_meta_in_a_group_writable_instance_directory_is_ignored() {
        use std::os::unix::fs::PermissionsExt;
        let (_temp, _roots, database, entry) = fixture();
        write_meta_for(&entry, &database, |_| {});
        for (mode, accepted) in [(0o755, true), (0o775, false), (0o757, false)] {
            std::fs::set_permissions(&entry, std::fs::Permissions::from_mode(mode)).unwrap();
            assert_eq!(read_daemon_meta(&entry).is_some(), accepted, "{mode:o}");
        }
    }

    /// A daemon started under a group-writable umask (0002) creates its state
    /// directory group-writable; writing the record tightens it so the record
    /// is not then refused by the reader.
    #[test]
    fn daemon_meta_write_removes_group_and_other_write_from_the_state_directory() {
        use std::os::unix::fs::PermissionsExt;
        let (_temp, _roots, database, entry) = fixture();
        std::fs::set_permissions(&entry, std::fs::Permissions::from_mode(0o777)).unwrap();
        write_daemon_meta(&entry, &database, None, None).unwrap();
        let mode = std::fs::metadata(&entry).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode & 0o022, 0, "{mode:o}");
        assert!(read_daemon_meta(&entry).is_some());
    }

    /// The state directory's mode is changed only when it differs from the
    /// wanted one: a correct directory is left untouched, and a wrong one is
    /// corrected with exactly one logged line naming both modes.
    #[test]
    fn daemon_meta_write_changes_the_state_directory_mode_only_when_it_differs_and_logs_it() {
        use std::os::unix::fs::PermissionsExt;
        // Installed before the callsite is first reached, on any thread.
        let captured = capture_this_threads_logs();
        let (_temp, _roots, database, entry) = fixture();
        let mode_of = || std::fs::metadata(&entry).unwrap().permissions().mode() & 0o7777;
        for already_right in [0o755, 0o750, 0o700] {
            std::fs::set_permissions(&entry, std::fs::Permissions::from_mode(already_right))
                .unwrap();
            assert_eq!(tighten_state_directory_mode(&entry).unwrap(), None);
            assert_eq!(mode_of(), already_right);
        }
        std::fs::set_permissions(&entry, std::fs::Permissions::from_mode(0o775)).unwrap();
        let _ = captured.take();
        write_daemon_meta(&entry, &database, None, None).unwrap();
        assert_eq!(mode_of(), 0o755);
        let log = captured.take();
        assert_eq!(log.lines().count(), 1, "{log}");
        assert!(log.contains("775") && log.contains("755"), "{log}");
        // Already correct: a second write logs nothing and changes nothing.
        write_daemon_meta(&entry, &database, None, None).unwrap();
        assert_eq!(mode_of(), 0o755);
        assert!(captured.take().is_empty());
    }

    thread_local! {
        static THREAD_LOG: std::cell::RefCell<Option<std::sync::Arc<std::sync::Mutex<Vec<u8>>>>> =
            const { std::cell::RefCell::new(None) };
    }

    /// Writes a thread's log lines into its own capture buffer, if it has one.
    struct ThreadLogSink;

    impl std::io::Write for ThreadLogSink {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            THREAD_LOG.with(|slot| {
                if let Some(buffer) = slot.borrow().as_ref() {
                    buffer.lock().unwrap().extend_from_slice(buf);
                }
            });
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    struct ThreadLogCapture(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);

    impl ThreadLogCapture {
        /// What this thread logged since the last call.
        fn take(&self) -> String {
            let bytes = std::mem::take(&mut *self.0.lock().unwrap());
            String::from_utf8_lossy(&bytes).into_owned()
        }
    }

    /// Capture this thread's INFO-and-above log lines. A scoped subscriber is
    /// not enough here: tracing caches each callsite's interest process-wide,
    /// and when a parallel test reaches the same callsite first without a
    /// subscriber it is cached as disabled, so this test's own line is lost.
    /// A process-wide subscriber, installed once, keeps every callsite enabled
    /// and routes each thread's lines to that thread's own buffer.
    fn capture_this_threads_logs() -> ThreadLogCapture {
        static INSTALL: std::sync::Once = std::sync::Once::new();
        INSTALL.call_once(|| {
            let subscriber = tracing_subscriber::fmt()
                .with_max_level(tracing::Level::INFO)
                .with_ansi(false)
                .with_writer(|| ThreadLogSink)
                .finish();
            // Another global default (none is expected in tests) would make
            // the capture empty, which the assertions then report.
            let _ = tracing::subscriber::set_global_default(subscriber);
        });
        let buffer = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        THREAD_LOG.with(|slot| *slot.borrow_mut() = Some(std::sync::Arc::clone(&buffer)));
        ThreadLogCapture(buffer)
    }

    /// A state directory that is a symlink is refused and the link's target is
    /// left exactly as it was, whether the swap is seen by the caller's own
    /// check or only by the mode change itself.
    #[test]
    fn daemon_meta_write_never_changes_the_mode_behind_a_symlinked_state_directory() {
        use std::os::unix::fs::PermissionsExt;
        let (temp, _roots, database, entry) = fixture();
        let target = temp.path().join("private-target");
        std::fs::create_dir(&target).unwrap();
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o777)).unwrap();
        let link = temp.path().join("state-link");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        assert!(write_daemon_meta(&link, &database, None, None).is_err());
        assert!(
            tighten_state_directory_mode(&link).is_err(),
            "the mode change must not follow a link by itself"
        );
        let mode = std::fs::metadata(&target).unwrap().permissions().mode() & 0o7777;
        assert_eq!(mode, 0o777, "the link target must be untouched");
        assert!(std::fs::read_dir(&target).unwrap().next().is_none());
        assert!(entry.exists());
    }

    #[test]
    fn daemon_meta_does_not_make_a_nonempty_entry_prunable() {
        let (_temp, roots, database, entry) = fixture();
        write_meta_for(&entry, &database, |_| {});
        assert!(prune_runtime_entry_in(&entry, &database, &roots).is_err());
        assert!(entry.join(DAEMON_META_FILE).exists());
    }

    #[test]
    fn daemon_meta_write_is_atomic_private_and_replaces_a_stale_file() {
        use std::os::unix::fs::PermissionsExt;
        let (_temp, roots, database, entry) = fixture();
        write_meta_for(&entry, &database, |meta| {
            meta["pid"] = serde_json::json!(999_999)
        });
        let config = entry.join("brain.toml");
        write_daemon_meta(
            &entry,
            &database,
            Some(&config),
            Some(std::time::Duration::from_secs(90)),
        )
        .unwrap();
        let path = entry.join(DAEMON_META_FILE);
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        let names: Vec<_> = std::fs::read_dir(&entry)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, vec![DAEMON_META_FILE.to_string()], "no temp left");
        let meta = read_daemon_meta(&entry).expect("fresh meta validates");
        assert_eq!(meta.pid, std::process::id());
        assert_eq!(meta.idle_timeout_secs, Some(90));
        assert_eq!(meta.config.as_deref(), Some(config.as_path()));
        assert_eq!(meta.db, database);
        let report = inspect_runtime_entry_in(&entry, &roots).unwrap();
        assert_eq!(report["database_source"], "meta");
    }

    #[test]
    fn daemon_meta_write_replaces_a_planted_symlink_without_following_it() {
        let (temp, _roots, database, entry) = fixture();
        let victim = temp.path().join("victim");
        std::fs::write(&victim, b"keep").unwrap();
        std::os::unix::fs::symlink(&victim, entry.join(DAEMON_META_FILE)).unwrap();
        write_daemon_meta(&entry, &database, None, None).unwrap();
        assert_eq!(std::fs::read(&victim).unwrap(), b"keep");
        assert!(read_daemon_meta(&entry).is_some());
    }

    #[test]
    fn daemon_meta_write_failure_is_an_error_not_a_panic() {
        let (temp, _roots, database, _entry) = fixture();
        let missing = temp.path().join("no-such-dir");
        assert!(write_daemon_meta(&missing, &database, None, None).is_err());
    }

    #[test]
    fn known_legacy_hash_is_prunable_with_exact_database_proof() {
        let (_temp, roots, database, entry) = fixture();
        let legacy = roots.state.join(legacy_instance_id_from_db_path(&database));
        std::fs::rename(&entry, &legacy).unwrap();
        std::fs::write(legacy.join("daemon.spawnlock"), b"").unwrap();
        prune_runtime_entry_in(&legacy, &database, &roots).unwrap();
        assert!(!legacy.exists());
    }

    #[test]
    fn absent_database_is_not_created_and_runtime_is_unchanged() {
        let (_temp, roots, database, entry) = fixture();
        std::fs::remove_file(&database).unwrap();
        assert!(prune_runtime_entry_in(&entry, &database, &roots).is_err());
        assert!(!database.exists());
        assert!(std::fs::read_dir(&entry).unwrap().next().is_none());
    }

    #[test]
    fn stale_empty_spawnlock_is_removable_but_held_lock_is_spared() {
        use std::os::fd::AsRawFd;
        let (_temp, roots, database, entry) = fixture();
        let lock = std::fs::File::create(entry.join("daemon.spawnlock")).unwrap();
        assert_eq!(
            unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) },
            0
        );
        assert!(prune_runtime_entry_in(&entry, &database, &roots).is_err());
        drop(lock);
        prune_runtime_entry_in(&entry, &database, &roots).unwrap();
    }
    #[test]
    fn pid_socket_and_unknown_contents_are_never_pruned() {
        for name in ["daemon.pid", "daemon.sock", "unknown"] {
            let (_temp, roots, database, entry) = fixture();
            std::fs::write(entry.join(name), std::process::id().to_string()).unwrap();
            assert!(prune_runtime_entry_in(&entry, &database, &roots).is_err());
            assert!(entry.join(name).exists());
        }
    }
    #[test]
    fn database_authority_spares_an_empty_runtime() {
        let (_temp, roots, database, entry) = fixture();
        let _writer = acquire_db_write_lease(&database).unwrap();
        assert!(prune_runtime_entry_in(&entry, &database, &roots).is_err());
        assert!(entry.exists());
    }
}
