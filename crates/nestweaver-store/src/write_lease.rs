//! Canonical cross-process authority for database mutations.

use std::collections::{HashMap, HashSet};
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, Weak};

// Creation is evidence only while the exact successful authority still lives.
// The registry never owns a descriptor and cannot extend an authority's life.
static CREATED_WRITE_LOCKS: OnceLock<Mutex<HashMap<PathBuf, Weak<CreatedWriteLockProof>>>> =
    OnceLock::new();

#[derive(Debug)]
struct CreatedWriteLockProof {
    db_path: PathBuf,
    lock_path: PathBuf,
    directory: std::fs::File,
    lock: std::fs::File,
    namespace_anchor: crate::stable_anchor::StableAnchor,
}

impl CreatedWriteLockProof {
    fn matches(&self, db_path: &Path, directory_identity: (u64, u64)) -> bool {
        use std::os::unix::fs::MetadataExt;

        let Some(parent) = self.db_path.parent() else {
            return false;
        };
        let (Ok(directory), Ok(lock)) = (self.directory.metadata(), self.lock.metadata()) else {
            return false;
        };
        self.db_path == db_path
            && self.namespace_anchor.is_current()
            && current_process_claims_write_lease(db_path)
            && current_process_claims_namespace_lease(parent)
            && directory.is_dir()
            && (directory.dev(), directory.ino()) == directory_identity
            && crate::stable_anchor::descriptor_matches_path(&self.directory, parent)
            && lock.is_file()
            && lock.len() == 0
            && lock.nlink() == 1
            && crate::stable_anchor::descriptor_matches_path(&self.lock, &self.lock_path)
    }
}

#[derive(Debug)]
struct CreatedWriteLockRegistration {
    proof: Arc<CreatedWriteLockProof>,
}

impl CreatedWriteLockRegistration {
    fn publish(proof: CreatedWriteLockProof) -> Result<Self, WriteLeaseError> {
        use std::os::unix::fs::MetadataExt;

        let directory = proof
            .directory
            .metadata()
            .map_err(WriteLeaseError::Unavailable)?;
        if !proof.matches(&proof.db_path, (directory.dev(), directory.ino())) {
            return Err(WriteLeaseError::Unavailable(std::io::Error::other(
                "created writer-lock proof changed before publication",
            )));
        }
        let proof = Arc::new(proof);
        let mut registry = CREATED_WRITE_LOCKS
            .get_or_init(|| Mutex::new(HashMap::new()))
            .lock()
            .map_err(|_| {
                WriteLeaseError::Unavailable(std::io::Error::other(
                    "created writer-lock registry is poisoned",
                ))
            })?;
        registry.insert(proof.db_path.clone(), Arc::downgrade(&proof));
        Ok(Self { proof })
    }
}

impl Drop for CreatedWriteLockRegistration {
    fn drop(&mut self) {
        let Some(registry) = CREATED_WRITE_LOCKS.get() else {
            return;
        };
        // Poisoned evidence is never accepted by the reader. Still retract
        // this exact entry before any authority descriptor can close.
        let mut registry = registry
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if registry
            .get(&self.proof.db_path)
            .is_some_and(|registered| registered.ptr_eq(&Arc::downgrade(&self.proof)))
        {
            registry.remove(&self.proof.db_path);
        }
    }
}

/// Prove an unjournaled operational lock was atomically created by a currently
/// held restore acquisition in this exact directory. An existing empty name,
/// an acquiring process claim, or a previous process's creation is not proof.
/// This adds no authority: callers must still hold every restore namespace and
/// database lease. No graph descriptor is opened or cloned by this predicate.
pub fn current_process_owns_created_write_lock(
    db_path: &Path,
    directory_identity: (u64, u64),
) -> bool {
    let Some(registry) = CREATED_WRITE_LOCKS.get() else {
        return false;
    };
    let Ok(registry) = registry.lock() else {
        return false;
    };
    let db_path = canonical_db_path(db_path);
    let Some(proof) = registry.get(&db_path).and_then(Weak::upgrade) else {
        return false;
    };
    // Keep both the registry guard and temporary strong proof alive through
    // validation. Registration removal cannot race a partial observation.
    proof.matches(&db_path, directory_identity)
}

/// POSIX record locks are process-scoped and closing *any* descriptor for the
/// same file releases every record lock that process holds on it. Reject a
/// same-process duplicate before it can open (and later close) another
/// database descriptor, or that failed attempt could silently discard the
/// incumbent lease's compatibility lock against pre-upgrade writers.
static PROCESS_DB_LEASES: OnceLock<Mutex<HashSet<PathBuf>>> = OnceLock::new();

#[derive(Debug)]
struct ProcessDbLeaseClaim {
    db_path: PathBuf,
}

impl ProcessDbLeaseClaim {
    fn acquire(db_path: &Path) -> Result<Self, WriteLeaseError> {
        let mut claimed = PROCESS_DB_LEASES
            .get_or_init(|| Mutex::new(HashSet::new()))
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !claimed.insert(db_path.to_path_buf()) {
            return Err(WriteLeaseError::Held);
        }
        Ok(Self {
            db_path: db_path.to_path_buf(),
        })
    }

    fn is_held(db_path: &Path) -> bool {
        PROCESS_DB_LEASES
            .get_or_init(|| Mutex::new(HashSet::new()))
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .contains(db_path)
    }
}

/// Whether this process is acquiring or already holds the canonical writer
/// claim for `db_path`.
///
/// This predicate is intentionally armed before any database descriptor is
/// opened and remains armed until every OS authority and diagnostic latch has
/// dropped. Callers that probe POSIX lock state must consult it first: opening
/// and closing another descriptor while it is true can release this process's
/// compatibility lock.
pub fn current_process_claims_write_lease(db_path: &Path) -> bool {
    ProcessDbLeaseClaim::is_held(&canonical_db_path(db_path))
}

impl Drop for ProcessDbLeaseClaim {
    fn drop(&mut self) {
        PROCESS_DB_LEASES
            .get_or_init(|| Mutex::new(HashSet::new()))
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&self.db_path);
    }
}

/// Advisory (non-gating) record of which destructive-replacement namespaces
/// this process currently holds. Unlike [`PROCESS_DB_LEASES`], duplicate
/// claims are tolerated rather than rejected: `flock` is scoped to the open
/// file description, not the process, so a genuine same-process double
/// acquisition already fails on its own (the second `flock` call blocks
/// against the first and eventually reports `Held`) without help from this
/// registry. Its only purpose is to let a caller such as `backup_restore`
/// answer "do I already hold this" cheaply and correctly, so it can skip
/// re-acquiring a namespace lease its own caller secured, rather than
/// stalling for the retry window and then failing with a misleading
/// "another writer holds this" refusal against itself.
static PROCESS_NAMESPACE_LEASES: OnceLock<Mutex<HashSet<PathBuf>>> = OnceLock::new();

#[derive(Debug)]
struct ProcessNamespaceLeaseClaim {
    data_dir: PathBuf,
}

impl ProcessNamespaceLeaseClaim {
    fn acquire(data_dir: &Path) -> Self {
        PROCESS_NAMESPACE_LEASES
            .get_or_init(|| Mutex::new(HashSet::new()))
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(data_dir.to_path_buf());
        Self {
            data_dir: data_dir.to_path_buf(),
        }
    }

    fn is_held(data_dir: &Path) -> bool {
        PROCESS_NAMESPACE_LEASES
            .get_or_init(|| Mutex::new(HashSet::new()))
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .contains(data_dir)
    }
}

impl Drop for ProcessNamespaceLeaseClaim {
    fn drop(&mut self) {
        PROCESS_NAMESPACE_LEASES
            .get_or_init(|| Mutex::new(HashSet::new()))
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&self.data_dir);
    }
}

/// Whether this process already holds the destructive-replacement namespace
/// authority for `data_dir` (see [`acquire_db_namespace_lease`]).
pub fn current_process_claims_namespace_lease(data_dir: &Path) -> bool {
    ProcessNamespaceLeaseClaim::is_held(&canonical_db_path(data_dir))
}

/// Canonicalize a database path even before the file exists.
pub fn canonical_db_path(db_path: &Path) -> PathBuf {
    let absolute = if db_path.is_relative() {
        std::env::current_dir()
            .map(|cwd| cwd.join(db_path))
            .unwrap_or_else(|_| db_path.to_path_buf())
    } else {
        db_path.to_path_buf()
    };
    // Resolve the deepest ancestor that exists, then retain the unresolved
    // suffix. Canonicalizing only the immediate parent loses aliases whenever
    // more than one component is absent (for example while restore has renamed
    // a data directory), allowing two spellings of one future database to
    // bypass the pre-open process claim.
    for ancestor in absolute.ancestors() {
        if let Ok(mut canonical) = std::fs::canonicalize(ancestor) {
            let suffix = absolute
                .strip_prefix(ancestor)
                .expect("an ancestor must prefix its path");
            canonical.push(suffix);
            return lexical_normalize(&canonical);
        }
    }
    lexical_normalize(&absolute)
}

fn lexical_normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// Dedicated per-database lease path.
///
/// The authority also locks the database inode itself. Holding both locks is
/// intentional: the stable sidecar survives publication/restore replacement
/// of the database, while the database lock prevents unlinking and recreating
/// only the sidecar from manufacturing a second authority.
pub fn write_lease_path(db_path: &Path) -> PathBuf {
    let canonical = canonical_db_path(db_path);
    let mut name = canonical.as_os_str().to_owned();
    name.push(".write.lock");
    PathBuf::from(name)
}

/// Held writer authority for one canonical database.
///
/// Acquire this before opening a read-write [`crate::GraphStore`] and keep it
/// alive until after the store is dropped. POSIX record locks are process-
/// scoped: dropping the database descriptor while a store remains open could
/// otherwise shorten the store's own lock lifetime.
#[must_use = "the lease must be held for the complete mutation"]
#[derive(Debug)]
pub struct DbWriteLease {
    // Retract volatile creation proof BEFORE closing any authority descriptor.
    _created_write_lock: Option<CreatedWriteLockRegistration>,
    // System scratch roots such as /tmp cannot be destructively restored by
    // NestWeaver, so a database directly below one needs only the exact
    // database and sidecar authorities. Every replaceable data directory also
    // holds this shared namespace descriptor.
    _namespace_file: Option<std::fs::File>,
    _namespace_anchor: Option<crate::stable_anchor::StableAnchor>,
    _db_file: std::fs::File,
    // Held after the graph descriptor closes: ordinary descriptor closes and
    // checkpoints can release POSIX locks even though this writer is alive.
    inode_anchor: crate::stable_anchor::StableAnchor,
    _lease_file: std::fs::File,
    /// Records that this process owns the sidecar flock. This is diagnostic,
    /// not an additional authority: it prevents the corruption classifier's
    /// second descriptor from mistaking our own lease for an external writer.
    ///
    /// Field order is load-bearing. Rust drops fields in declaration order, so
    /// all OS lock descriptors above are closed before this latch is cleared.
    /// A probe in that narrow window therefore sees "locks free, latch set"
    /// rather than "locks held, latch clear", which fails toward reporting a
    /// genuine corruption instead of suppressing it.
    _self_latch: crate::SelfHeldWriteLease,
    db_path: PathBuf,
    lease_path: PathBuf,
    /// True only when this acquisition atomically created the database inode.
    /// This is creation provenance for staged-publication constructors; an
    /// arbitrary pre-existing zero-byte file is not equivalent.
    created_db_file: bool,
    // Declared last so every OS lock descriptor closes before another thread
    // in this process can claim the path.
    _process_claim: ProcessDbLeaseClaim,
}

/// Exclusive authority over creation/removal of databases below one stable
/// data-directory namespace. Destructive directory replacement (restore)
/// takes this before enumeration; ordinary database writers take a shared
/// lock on the same stable per-directory file as part of
/// [`acquire_db_write_lease`].
#[must_use = "the namespace lease must be held across enumeration and cutover"]
#[derive(Debug)]
pub struct DbNamespaceLease {
    // Declared first so the registry clears BEFORE the OS `flock` releases.
    // The reverse order leaves a window where the flock is already free but
    // the registry still reports "held" — a caller trusting the registry
    // (see `current_process_claims_namespace_lease`) would then wrongly
    // treat an unprotected moment as protected. Clearing the registry first
    // only risks the safe direction: a caller sees "not held" a moment
    // before the flock actually releases and, if it tries to acquire fresh,
    // correctly conflicts and fails closed rather than proceeding
    // unprotected.
    _process_claim: ProcessNamespaceLeaseClaim,
    _file: std::fs::File,
    anchor: crate::stable_anchor::StableAnchor,
    data_dir: PathBuf,
}

impl DbNamespaceLease {
    pub fn authorizes(&self, db_path: &Path) -> bool {
        self.anchor.is_current()
            && data_dir_for_db(db_path).is_some_and(|data_dir| data_dir == self.data_dir)
    }
}

impl DbWriteLease {
    pub fn path(&self) -> &Path {
        &self.lease_path
    }

    /// Prove this authority belongs to the exact canonical database.
    pub fn authorizes(&self, db_path: &Path) -> bool {
        self._namespace_anchor
            .as_ref()
            .is_none_or(|anchor| anchor.is_current())
            && self.inode_anchor.is_current()
            && self.db_path == canonical_db_path(db_path)
    }

    /// Borrow the already-open locked graph descriptor. Never clone or close a
    /// second descriptor for this inode: POSIX would release this process's
    /// record locks even if the original descriptor remains open.
    pub(crate) fn checked_database_file(&self, db_path: &Path) -> std::io::Result<&std::fs::File> {
        let canonical = canonical_db_path(db_path);
        if !self.authorizes(db_path)
            || !crate::stable_anchor::descriptor_matches_path(&self._db_file, &canonical)
        {
            return Err(std::io::Error::other(
                "write lease no longer identifies the database file",
            ));
        }
        Ok(&self._db_file)
    }

    /// Whether this exact authority atomically created `db_path` while taking
    /// the canonical lease.
    pub fn authorizes_fresh_creation(&self, db_path: &Path) -> bool {
        self.created_db_file
            && self.authorizes(db_path)
            && crate::stable_anchor::descriptor_matches_path(&self._db_file, db_path)
    }

    /// Bind a durably journaled creation seed to this authority. The caller
    /// must prove the seed was created by the same operation before publishing
    /// its target name; this only validates the descriptor/inode half of that
    /// protocol. Existing arbitrary empty files are never a creation seed.
    pub fn bind_creation_seed(&mut self, seed: &std::fs::File) -> Result<(), WriteLeaseError> {
        use std::os::unix::fs::MetadataExt;
        let seed_meta = seed.metadata().map_err(WriteLeaseError::Unavailable)?;
        let db_meta = self
            ._db_file
            .metadata()
            .map_err(WriteLeaseError::Unavailable)?;
        if seed_meta.dev() != db_meta.dev()
            || seed_meta.ino() != db_meta.ino()
            || seed_meta.len() != 0
            || !crate::stable_anchor::descriptor_matches_path(&self._db_file, &self.db_path)
        {
            return Err(WriteLeaseError::Unavailable(std::io::Error::other(
                "creation seed does not match the empty staged database inode",
            )));
        }
        self.created_db_file = true;
        Ok(())
    }

    /// Re-establish the legacy POSIX writer exclusion after another database
    /// descriptor in this process closed. POSIX record locks are process-wide,
    /// so a failed engine open can release `_db_file`'s lock before recovery
    /// inspects or moves crash artifacts.
    ///
    /// Public for a holder that opens the store without lending it this
    /// authority (a snapshot replica opens its working copy read-only, nw-1109):
    /// such a holder must re-arm after its last open so a plain writable open
    /// in another process, which checks only this lock, is still refused.
    pub fn rearm_legacy_writer_exclusion(&self) -> Result<(), WriteLeaseError> {
        lock_posix_write_nonblocking(&self._db_file)
    }
}

#[derive(Debug)]
pub enum WriteLeaseError {
    Held,
    Unavailable(std::io::Error),
}

/// Acquire the canonical exclusive writer authority without queueing behind a
/// live external canonical owner. Acquisition may briefly retry an inherited
/// `flock` left in the fork-before-exec window of another thread.
pub fn acquire_db_write_lease(db_path: &Path) -> Result<DbWriteLease, WriteLeaseError> {
    acquire_db_write_lease_inner(db_path, None, true)
}

/// Acquire authority only for an existing database, without manufacturing a
/// zero-byte database during a diagnostic or runtime cleanup operation.
pub fn acquire_existing_db_write_lease(db_path: &Path) -> Result<DbWriteLease, WriteLeaseError> {
    acquire_db_write_lease_inner(db_path, None, false)
}

/// Acquire one database authority while an exclusive namespace authority is
/// already held. Used by restore so it can close the enumerate/create race
/// without deadlocking against its own ordinary shared namespace lock.
pub fn acquire_db_write_lease_under_namespace(
    db_path: &Path,
    namespace: &DbNamespaceLease,
) -> Result<DbWriteLease, WriteLeaseError> {
    if !namespace.authorizes(db_path) {
        return Err(WriteLeaseError::Unavailable(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "namespace authority does not cover this database",
        )));
    }
    acquire_db_write_lease_inner(db_path, Some(namespace), true)
}

/// Exclusively close the database-creation namespace for a destructive
/// replacement of `data_dir`. The locked file lives in the stable parent and
/// is keyed by the directory being replaced, so renaming `data_dir` cannot
/// swap the lock out from under the operation and unrelated sibling data
/// directories do not block one another.
pub fn acquire_db_namespace_lease(data_dir: &Path) -> Result<DbNamespaceLease, WriteLeaseError> {
    let data_dir = canonical_db_path(data_dir);
    let lease_path = namespace_lease_path(&data_dir)?;
    let anchor = acquire_namespace_anchor(&data_dir, true)?;
    let file = std::fs::OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(&lease_path)
        .map_err(WriteLeaseError::Unavailable)?;
    // Namespace coordination is an upgraded-writer protocol, so one
    // descriptor-scoped flock is sufficient. Do not layer a POSIX record lock
    // onto this same inode: macOS makes flock/fcntl locks cooperate and
    // explicitly permits only one of those interfaces per file in a process.
    lock_flock_with_inheritance_retry(&file, libc::LOCK_EX)?;
    let process_claim = ProcessNamespaceLeaseClaim::acquire(&data_dir);
    Ok(DbNamespaceLease {
        _process_claim: process_claim,
        _file: file,
        anchor,
        data_dir,
    })
}

fn acquire_inode_anchor(
    db_path: &Path,
    metadata: &std::fs::Metadata,
) -> Result<crate::stable_anchor::StableAnchor, WriteLeaseError> {
    crate::stable_anchor::StableAnchor::acquire_database_inode(db_path, metadata).map_err(|error| {
        if error.kind() == std::io::ErrorKind::WouldBlock {
            WriteLeaseError::Held
        } else {
            WriteLeaseError::Unavailable(error)
        }
    })
}

fn acquire_namespace_anchor(
    data_dir: &Path,
    exclusive: bool,
) -> Result<crate::stable_anchor::StableAnchor, WriteLeaseError> {
    crate::stable_anchor::StableAnchor::acquire("database-namespace", data_dir, exclusive).map_err(
        |error| {
            if error.kind() == std::io::ErrorKind::WouldBlock {
                WriteLeaseError::Held
            } else {
                WriteLeaseError::Unavailable(error)
            }
        },
    )
}

fn namespace_lease_path(data_dir: &Path) -> Result<PathBuf, WriteLeaseError> {
    if is_system_scratch_data_dir(data_dir) {
        return Err(WriteLeaseError::Unavailable(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "system scratch directories cannot be destructively replaced as database namespaces",
        )));
    }
    let parent = data_dir.parent().ok_or_else(|| {
        WriteLeaseError::Unavailable(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "database directory has no stable parent namespace",
        ))
    })?;
    let name = data_dir.file_name().ok_or_else(|| {
        WriteLeaseError::Unavailable(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "database directory has no stable namespace name",
        ))
    })?;
    let mut lock_name = std::ffi::OsString::from(".");
    lock_name.push(name);
    lock_name.push(".nestweaver-write-namespace.lock");
    Ok(parent.join(lock_name))
}

/// Direct scratch databases are valid, but replacing the system scratch root
/// itself is not. Keeping that distinction explicit prevents `/tmp/x.lbug`
/// from trying to create its shared namespace lock in `/`, while every exact
/// database writer still holds the database inode and stable sidecar locks.
///
/// The paths are fixed rather than derived from `TMPDIR`: an untrusted ambient
/// environment variable must not be able to opt an ordinary data directory out
/// of restore coordination. Canonicalisation covers macOS aliases such as
/// `/tmp -> /private/tmp`.
fn is_system_scratch_data_dir(data_dir: &Path) -> bool {
    let data_dir = canonical_db_path(data_dir);
    [Path::new("/tmp"), Path::new("/var/tmp")]
        .into_iter()
        .map(canonical_db_path)
        .any(|scratch| scratch == data_dir)
}

/// Whether `stable_parent` genuinely refuses new entries from this process.
///
/// This is a POSITIVE probe of the directory, not an inference from an error.
/// Keying on the lock file's errno was unsound: a lock file created earlier by
/// a DIFFERENT user (a root-run daemon leaving `root:root 0644`) makes a
/// non-root writer's open fail `EACCES` while the parent is perfectly
/// writable -- so the writer silently dropped the namespace lock while a root
/// restore still took `LOCK_EX` on the same file. That is exactly the
/// uncoordinated cutover the lock exists to prevent. Only a parent this
/// process genuinely cannot create in earns the bypass.
fn stable_parent_refuses_new_entries(stable_parent: &Path) -> bool {
    let probe = stable_parent.join(format!(
        ".nestweaver-write-probe.{}.{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    match std::fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(&probe)
    {
        Ok(file) => {
            drop(file);
            let _ = std::fs::remove_file(&probe);
            false
        }
        Err(error) => matches!(
            error.kind(),
            std::io::ErrorKind::PermissionDenied | std::io::ErrorKind::ReadOnlyFilesystem
        ),
    }
}

fn acquire_db_write_lease_inner(
    db_path: &Path,
    namespace: Option<&DbNamespaceLease>,
    allow_creation: bool,
) -> Result<DbWriteLease, WriteLeaseError> {
    acquire_db_write_lease_inner_with_hook(db_path, namespace, allow_creation, || {})
}

fn acquire_db_write_lease_inner_with_hook(
    db_path: &Path,
    namespace: Option<&DbNamespaceLease>,
    allow_creation: bool,
    before_sidecar_lock: impl FnOnce(),
) -> Result<DbWriteLease, WriteLeaseError> {
    let db_path = canonical_db_path(db_path);
    if !allow_creation {
        std::fs::metadata(&db_path).map_err(WriteLeaseError::Unavailable)?;
    }
    // This must precede every database open. See PROCESS_DB_LEASES: even a
    // descriptor that never called F_SETLK would release the incumbent
    // process's record lock when the failed acquisition closed it.
    let process_claim = ProcessDbLeaseClaim::acquire(&db_path)?;
    let lease_path = write_lease_path(&db_path);
    let mut namespace_anchor = None;
    let namespace_file = if let Some(namespace) = namespace {
        namespace_anchor = Some(
            namespace
                .anchor
                .try_clone()
                .map_err(WriteLeaseError::Unavailable)?,
        );
        Some(
            namespace
                ._file
                .try_clone()
                .map_err(WriteLeaseError::Unavailable)?,
        )
    } else {
        let data_dir = data_dir_for_db(&db_path).ok_or_else(|| {
            WriteLeaseError::Unavailable(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "database path has no stable namespace ancestor",
            ))
        })?;
        if is_system_scratch_data_dir(&data_dir) {
            None
        } else {
            // No tolerance here: swallowing EACCES only meant the lock-file
            // open failed with ENOENT a moment later, reporting "No such file
            // or directory" for what was a permissions problem.
            if let Some(stable_parent) = data_dir.parent()
                && !stable_parent.exists()
            {
                std::fs::create_dir_all(stable_parent).map_err(WriteLeaseError::Unavailable)?;
            }
            let lease_path = namespace_lease_path(&data_dir)?;
            match std::fs::OpenOptions::new()
                .create(true)
                .read(true)
                .write(true)
                .truncate(false)
                .open(lease_path)
            {
                Ok(file) => {
                    namespace_anchor = Some(acquire_namespace_anchor(&data_dir, false)?);
                    lock_flock_with_inheritance_retry(&file, libc::LOCK_SH)?;
                    Some(file)
                }
                // The shared namespace lock lives in the stable parent so it
                // survives restore renaming `data_dir`. When that parent
                // refuses new files, NestWeaver cannot destructively restore
                // this directory either -- `acquire_db_namespace_lease` would
                // fail on the identical create -- so there is no cutover for
                // an ordinary writer to coordinate with. Proceed on the exact
                // database and sidecar authorities alone, exactly as a
                // database directly under a system scratch root already does.
                // Only a parent this process genuinely cannot create in is
                // tolerated. Every other error -- including EACCES on a lock
                // file owned by another user in a writable directory -- still
                // fails the acquisition.
                Err(error)
                    if data_dir
                        .parent()
                        .is_some_and(stable_parent_refuses_new_entries) =>
                {
                    let _ = error;
                    None
                }
                Err(error) => return Err(WriteLeaseError::Unavailable(error)),
            }
        }
    };
    // The data directory may have been absent, or restore may have renamed it
    // away immediately before this acquisition. Recreate it only after the
    // shared namespace authority is held so a losing writer cannot leave an
    // empty destination that obstructs restore cutover.
    if let Some(parent) = db_path.parent()
        && !parent.exists()
    {
        std::fs::create_dir_all(parent).map_err(WriteLeaseError::Unavailable)?;
    }
    // Take the inode authority before opening a graph descriptor. Even a
    // failed same-process attempt through a hardlink would otherwise close a
    // second descriptor and drop the incumbent's POSIX compatibility lock.
    let existing_inode = match std::fs::metadata(&db_path) {
        Ok(metadata) => {
            let anchor = acquire_inode_anchor(&db_path, &metadata)?;
            Some((metadata, anchor))
        }
        Err(error) if allow_creation && error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => return Err(WriteLeaseError::Unavailable(error)),
    };
    // The database descriptor is part of the authority, not merely a probe.
    // Open it first so every cooperating contender has the same lock order.
    // Atomic create-new preserves provenance for staged publication creation;
    // falling back only on AlreadyExists prevents an arbitrary empty file from
    // masquerading as one this authority created.
    let (db_file, created_db_file) = if !allow_creation {
        (
            std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(&db_path)
                .map_err(WriteLeaseError::Unavailable)?,
            false,
        )
    } else {
        match std::fs::OpenOptions::new()
            .create_new(true)
            .read(true)
            .write(true)
            .open(&db_path)
        {
            Ok(file) => (file, true),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                let file = std::fs::OpenOptions::new()
                    .read(true)
                    .write(true)
                    .truncate(false)
                    .open(&db_path)
                    .map_err(WriteLeaseError::Unavailable)?;
                (file, false)
            }
            Err(error) => return Err(WriteLeaseError::Unavailable(error)),
        }
    };
    // Every failure from here on must unwind the database inode this call
    // created. Publishing an empty `.lbug` would make the caller's next
    // `open_or_create` see a corrupt-looking database rather than an absent
    // one -- the nw-126 shape, where a zero-length artifact made a live
    // database look unopenable. A database we did NOT create is never removed.
    let mut held_inode = None;
    let mut legacy_lock_held = false;
    let remaining = (|| {
        use std::os::unix::fs::MetadataExt;
        let opened = db_file.metadata().map_err(WriteLeaseError::Unavailable)?;
        held_inode = Some(match existing_inode {
            Some((expected, anchor))
                if (expected.dev(), expected.ino()) == (opened.dev(), opened.ino()) =>
            {
                anchor
            }
            Some(_) => {
                return Err(WriteLeaseError::Unavailable(std::io::Error::other(
                    "database inode changed while acquiring writer authority",
                )));
            }
            None => acquire_inode_anchor(&db_path, &opened)?,
        });
        // Take the same whole-file POSIX record-lock class used by lbug itself.
        // This is the compatibility bridge for a live pre-upgrade writer that
        // knows nothing about the sidecar: successful authority acquisition
        // must exclude it, not merely exclude other upgraded NestWeaver
        // processes.
        lock_posix_write_nonblocking(&db_file)?;
        legacy_lock_held = true;
        // Never flock this same inode as well. Linux keeps the two lock
        // families independent, while macOS makes them cooperate and a second
        // interface can contend with this process's own record lock. The
        // process claim and the distinct sidecar flock below close the
        // same-process duplicate hole.

        let (lease_file, created_proof) = if let Some(namespace) = namespace {
            use std::os::unix::fs::{MetadataExt, OpenOptionsExt};

            let parent = db_path.parent().ok_or_else(|| {
                WriteLeaseError::Unavailable(std::io::Error::other(
                    "restore database has no parent directory",
                ))
            })?;
            let directory = std::fs::OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
                .open(parent)
                .map_err(WriteLeaseError::Unavailable)?;
            match std::fs::OpenOptions::new()
                .create_new(true)
                .read(true)
                .write(true)
                .open(&lease_path)
            {
                Ok(file) => {
                    let proof = CreatedWriteLockProof {
                        db_path: db_path.clone(),
                        lock_path: lease_path.clone(),
                        directory,
                        // Duplicating this sidecar OFD retains its flock. Never
                        // duplicate the graph FD: closing it releases POSIX locks.
                        lock: file.try_clone().map_err(WriteLeaseError::Unavailable)?,
                        namespace_anchor: namespace
                            .anchor
                            .try_clone()
                            .map_err(WriteLeaseError::Unavailable)?,
                    };
                    let metadata = proof
                        .directory
                        .metadata()
                        .map_err(WriteLeaseError::Unavailable)?;
                    if !proof.matches(&db_path, (metadata.dev(), metadata.ino())) {
                        return Err(WriteLeaseError::Unavailable(std::io::Error::other(
                            "created writer lock or restore directory changed during acquisition",
                        )));
                    }
                    (file, Some(proof))
                }
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => (
                    std::fs::OpenOptions::new()
                        .read(true)
                        .write(true)
                        .truncate(false)
                        .open(&lease_path)
                        .map_err(WriteLeaseError::Unavailable)?,
                    None,
                ),
                Err(error) => return Err(WriteLeaseError::Unavailable(error)),
            }
        } else {
            (
                std::fs::OpenOptions::new()
                    .create(true)
                    .read(true)
                    .write(true)
                    .truncate(false)
                    .open(&lease_path)
                    .map_err(WriteLeaseError::Unavailable)?,
                None,
            )
        };
        before_sidecar_lock();
        lock_flock_with_inheritance_retry(&lease_file, libc::LOCK_EX)?;
        let registration = created_proof
            .map(CreatedWriteLockRegistration::publish)
            .transpose()?;
        Ok((lease_file, registration))
    })();
    let (lease_file, created_write_lock) = match remaining {
        Ok(held) => held,
        Err(error) => {
            // If a contender won the new inode's authority, or the path was
            // replaced, it is not safe to unlink its file. Remove only our
            // still-empty inode, while both independent writer locks are held.
            if created_db_file
                && legacy_lock_held
                && held_inode
                    .as_ref()
                    .is_some_and(|anchor| anchor.is_current())
                && db_file.metadata().is_ok_and(|metadata| metadata.len() == 0)
                && crate::stable_anchor::descriptor_matches_path(&db_file, &db_path)
                && let Err(error) = std::fs::remove_file(&db_path)
            {
                tracing::warn!(
                    path = %db_path.display(),
                    %error,
                    "failed acquisition could not remove the database inode it created; \
                     an empty file may remain"
                );
            }
            return Err(error);
        }
    };
    // Arm only after every OS authority is held, and keep it in the lease so
    // ownership knowledge cannot become stale or disappear early.
    let self_latch = crate::note_self_held_write_lease(&db_path);
    Ok(DbWriteLease {
        _created_write_lock: created_write_lock,
        _namespace_file: namespace_file,
        _namespace_anchor: namespace_anchor,
        _db_file: db_file,
        inode_anchor: held_inode.expect("successful writer acquisition holds inode authority"),
        _lease_file: lease_file,
        _self_latch: self_latch,
        db_path,
        lease_path,
        created_db_file,
        _process_claim: process_claim,
    })
}

fn data_dir_for_db(db_path: &Path) -> Option<PathBuf> {
    let canonical = canonical_db_path(db_path);
    canonical.parent().map(Path::to_path_buf)
}

fn lock_flock_with_inheritance_retry(
    file: &std::fs::File,
    operation: libc::c_int,
) -> Result<(), WriteLeaseError> {
    use std::os::unix::io::AsRawFd;

    // `flock` follows the open file description across fork. Rust marks these
    // descriptors CLOEXEC, but a child created by another thread can retain a
    // just-dropped owner's description until exec completes. Bounded retry
    // covers that transient inheritance window. A live upgraded owner keeps
    // the flock past the bound and is reported as Held; an exact database
    // writer is also excluded first by the non-inherited POSIX lock on the
    // separate database inode.
    for attempt in 0..=100 {
        if unsafe { libc::flock(file.as_raw_fd(), operation | libc::LOCK_NB) } == 0 {
            return Ok(());
        }
        let error = std::io::Error::last_os_error();
        if error.kind() != std::io::ErrorKind::WouldBlock {
            return Err(WriteLeaseError::Unavailable(error));
        }
        if attempt == 100 {
            return Err(WriteLeaseError::Held);
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    unreachable!("bounded flock retry always returns")
}

fn lock_posix_nonblocking(
    file: &std::fs::File,
    lock_type: libc::c_short,
) -> Result<(), WriteLeaseError> {
    use std::os::unix::io::AsRawFd;

    let mut lock: libc::flock = unsafe { std::mem::zeroed() };
    lock.l_type = lock_type;
    lock.l_whence = libc::SEEK_SET as libc::c_short;
    lock.l_start = 0;
    lock.l_len = 0;
    if unsafe { libc::fcntl(file.as_raw_fd(), libc::F_SETLK, &lock) } == 0 {
        return Ok(());
    }
    let error = std::io::Error::last_os_error();
    if error
        .raw_os_error()
        .is_some_and(|code| code == libc::EACCES || code == libc::EAGAIN)
    {
        Err(WriteLeaseError::Held)
    } else {
        Err(WriteLeaseError::Unavailable(error))
    }
}

fn lock_posix_write_nonblocking(file: &std::fs::File) -> Result<(), WriteLeaseError> {
    lock_posix_nonblocking(file, libc::F_WRLCK as libc::c_short)
}

/// Non-mutating best-effort view of canonical writer ownership.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WriteLeaseState {
    Free,
    Held,
    Unknown,
}

pub fn write_lease_state(db_path: &Path) -> WriteLeaseState {
    let db_path = canonical_db_path(db_path);
    // Never probe the database inode while this process owns its POSIX lock:
    // closing the probe descriptor would release that lock even though the
    // probe did not acquire it. The process-local claim is exact authority for
    // this case and survives sidecar unlink/replacement.
    if ProcessDbLeaseClaim::is_held(&db_path) {
        return WriteLeaseState::Held;
    }
    // Probe the sidecar first. An upgraded writer always holds it, and an
    // early Held return avoids opening/closing the database descriptor. That
    // matters because closing any descriptor drops this process's POSIX record
    // locks on the file.
    let sidecar_state = probe_flock_state(&write_lease_path(&db_path));
    if sidecar_state == WriteLeaseState::Held {
        return WriteLeaseState::Held;
    }
    // Unlike a path sidecar, this authority is shared by every hardlink.
    let inode_state = database_inode_writer_state(&db_path);
    if inode_state == WriteLeaseState::Held {
        return WriteLeaseState::Held;
    }
    // The database inode belongs exclusively to the POSIX compatibility
    // protocol. Probing it with flock as well is harmless on Linux, where the
    // lock families are independent, but on macOS that flock can conflict with
    // a POSIX lock held by this very process and falsely report an external
    // writer. Upgraded writers are already visible through the stable sidecar.
    let states = [
        sidecar_state,
        inode_state,
        probe_posix_write_lock_state(&db_path),
    ];
    if states.contains(&WriteLeaseState::Held) {
        WriteLeaseState::Held
    } else if states.contains(&WriteLeaseState::Unknown) {
        WriteLeaseState::Unknown
    } else {
        WriteLeaseState::Free
    }
}

/// Probe an existing cooperating inode authority without opening the graph.
pub(crate) fn database_inode_writer_state(db_path: &Path) -> WriteLeaseState {
    let db_path = canonical_db_path(db_path);
    match std::fs::metadata(&db_path) {
        Ok(metadata) => {
            match crate::stable_anchor::database_inode_anchor_path(&db_path, &metadata) {
                Ok(path) => probe_flock_state(&path),
                Err(_) => WriteLeaseState::Unknown,
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => WriteLeaseState::Free,
        Err(_) => WriteLeaseState::Unknown,
    }
}

/// Writable admission must allow a bounded fork-to-exec retirement window,
/// like an actual lease acquisition. Diagnostics still probe immediately.
pub(crate) fn wait_for_database_inode_writer_state(db_path: &Path) -> WriteLeaseState {
    for attempt in 0..=100 {
        let state = database_inode_writer_state(db_path);
        if state != WriteLeaseState::Held || attempt == 100 {
            return state;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    unreachable!("bounded inode authority probe always returns")
}

fn probe_flock_state(path: &Path) -> WriteLeaseState {
    use std::os::unix::io::AsRawFd;

    let file = match std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)
    {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return WriteLeaseState::Free;
        }
        Err(_) => return WriteLeaseState::Unknown,
    };
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
        let _ = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_UN) };
        WriteLeaseState::Free
    } else if std::io::Error::last_os_error().kind() == std::io::ErrorKind::WouldBlock {
        WriteLeaseState::Held
    } else {
        WriteLeaseState::Unknown
    }
}

fn probe_posix_write_lock_state(path: &Path) -> WriteLeaseState {
    use std::os::unix::io::AsRawFd;

    let file = match std::fs::File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return WriteLeaseState::Free;
        }
        Err(_) => return WriteLeaseState::Unknown,
    };
    let mut probe: libc::flock = unsafe { std::mem::zeroed() };
    probe.l_type = libc::F_WRLCK as libc::c_short;
    probe.l_whence = libc::SEEK_SET as libc::c_short;
    probe.l_start = 0;
    probe.l_len = 0;
    if unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GETLK, &mut probe) } != 0 {
        return WriteLeaseState::Unknown;
    }
    if probe.l_type == libc::F_UNLCK as libc::c_short {
        WriteLeaseState::Free
    } else {
        WriteLeaseState::Held
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn directory_identity(path: &Path) -> (u64, u64) {
        use std::os::unix::fs::MetadataExt;
        let metadata = std::fs::metadata(path).unwrap();
        (metadata.dev(), metadata.ino())
    }

    fn created_lock_fixture() -> (
        tempfile::TempDir,
        PathBuf,
        DbNamespaceLease,
        DbWriteLease,
        (u64, u64),
    ) {
        let root = tempfile::tempdir().unwrap();
        let data = root.path().join("data");
        std::fs::create_dir(&data).unwrap();
        let db = data.join("brain.lbug");
        std::fs::write(&db, b"incumbent graph").unwrap();
        let identity = directory_identity(&data);
        let namespace = acquire_db_namespace_lease(&data).unwrap();
        let authority = acquire_db_write_lease_under_namespace(&db, &namespace).unwrap();
        assert!(current_process_owns_created_write_lock(&db, identity));
        (root, db, namespace, authority, identity)
    }

    #[test]
    fn created_restore_lock_proof_is_exact_and_retracted_before_authority_release() {
        let (_root, db, namespace, mut authority, identity) = created_lock_fixture();
        assert!(!current_process_owns_created_write_lock(
            &db.with_file_name("sibling.lbug"),
            identity
        ));
        assert!(!current_process_owns_created_write_lock(
            &db,
            (identity.0, identity.1.wrapping_add(1))
        ));
        // Exercise registration retirement while BOTH real authority FDs and
        // the process claim are still live, rather than infer field ordering
        // from a query made only after the whole authority has gone away.
        drop(authority._created_write_lock.take());
        assert!(!current_process_owns_created_write_lock(&db, identity));
        assert!(current_process_claims_write_lease(&db));
        assert_eq!(probe_flock_state(authority.path()), WriteLeaseState::Held);
        drop(authority);
        assert!(!current_process_owns_created_write_lock(&db, identity));
        let existing = acquire_db_write_lease_under_namespace(&db, &namespace).unwrap();
        assert!(!current_process_owns_created_write_lock(&db, identity));
        assert!(existing._created_write_lock.is_none());
    }

    #[test]
    fn preexisting_or_ordinary_writer_locks_never_gain_restore_creation_proof() {
        for preexisting in [false, true] {
            let root = tempfile::tempdir().unwrap();
            let db = root.path().join("brain.lbug");
            std::fs::write(&db, b"incumbent").unwrap();
            let identity = directory_identity(root.path());
            if preexisting {
                std::fs::write(write_lease_path(&db), b"").unwrap();
                let namespace = acquire_db_namespace_lease(root.path()).unwrap();
                let authority = acquire_db_write_lease_under_namespace(&db, &namespace).unwrap();
                assert!(!current_process_owns_created_write_lock(&db, identity));
                assert!(authority._created_write_lock.is_none());
            } else {
                let authority = acquire_db_write_lease(&db).unwrap();
                assert!(!current_process_owns_created_write_lock(&db, identity));
                assert!(authority._created_write_lock.is_none());
            }
        }
    }

    #[test]
    fn a_crashed_process_created_lock_is_not_adopted_by_a_later_retry() {
        const CHILD: &str = "NW_TEST_CRASH_CREATED_WRITER_LOCK";
        if let Some(db) = std::env::var_os(CHILD) {
            let db = Path::new(&db);
            let parent = db.parent().unwrap();
            let namespace = acquire_db_namespace_lease(parent).unwrap();
            let _authority = acquire_db_write_lease_under_namespace(db, &namespace).unwrap();
            assert!(current_process_owns_created_write_lock(
                db,
                directory_identity(parent)
            ));
            // Actual process death removes volatile proof without inventing
            // persisted ownership for the next invocation.
            // SAFETY: this test-only child exits immediately without unwinding.
            unsafe { libc::_exit(9) };
        }
        let root = tempfile::tempdir().unwrap();
        let db = root.path().join("brain.lbug");
        std::fs::write(&db, b"incumbent").unwrap();
        let child = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "write_lease::tests::a_crashed_process_created_lock_is_not_adopted_by_a_later_retry",
            ])
            .env(CHILD, &db)
            .output()
            .unwrap();
        assert_eq!(child.status.code(), Some(9));
        let lock = write_lease_path(&db);
        let original = std::fs::symlink_metadata(&lock).unwrap();
        assert_eq!(original.len(), 0);
        let namespace = acquire_db_namespace_lease(root.path()).unwrap();
        let _authority = acquire_db_write_lease_under_namespace(&db, &namespace).unwrap();
        assert!(!current_process_owns_created_write_lock(
            &db,
            directory_identity(root.path())
        ));
        use std::os::unix::fs::MetadataExt;
        let retained = std::fs::symlink_metadata(lock).unwrap();
        assert_eq!(
            (original.dev(), original.ino()),
            (retained.dev(), retained.ino())
        );
    }

    #[test]
    fn created_restore_lock_proof_revokes_mutated_linked_or_replaced_paths() {
        use std::os::unix::fs::symlink;

        for mutation in ["nonempty", "hardlink", "replacement", "symlink", "parent"] {
            let (root, db, _namespace, authority, identity) = created_lock_fixture();
            let lock = write_lease_path(&db);
            match mutation {
                "nonempty" => std::fs::write(&lock, b"foreign payload").unwrap(),
                "hardlink" => std::fs::hard_link(&lock, root.path().join("other-link")).unwrap(),
                "replacement" => {
                    std::fs::rename(&lock, root.path().join("old-lock")).unwrap();
                    std::fs::write(&lock, b"").unwrap();
                }
                "symlink" => {
                    let old = root.path().join("old-lock");
                    std::fs::rename(&lock, &old).unwrap();
                    symlink(old, &lock).unwrap();
                }
                "parent" => {
                    let data = db.parent().unwrap();
                    std::fs::rename(data, root.path().join("displaced-data")).unwrap();
                    std::fs::create_dir(data).unwrap();
                    std::fs::write(&db, b"incumbent graph").unwrap();
                    std::fs::write(&lock, b"").unwrap();
                }
                _ => unreachable!(),
            }
            assert!(current_process_claims_write_lease(&db));
            assert!(current_process_claims_namespace_lease(db.parent().unwrap()));
            assert!(
                !current_process_owns_created_write_lock(&db, identity),
                "{mutation} must revoke the exact creation proof"
            );
            drop(authority);
            assert!(std::fs::symlink_metadata(&lock).is_ok());
        }
    }

    #[test]
    fn cross_thread_created_lock_proof_is_unavailable_until_both_os_locks_are_held() {
        let root = tempfile::tempdir().unwrap();
        let db = root.path().join("brain.lbug");
        std::fs::write(&db, b"incumbent").unwrap();
        let identity = directory_identity(root.path());
        let namespace = acquire_db_namespace_lease(root.path()).unwrap();
        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        let (continue_tx, continue_rx) = std::sync::mpsc::channel();
        std::thread::scope(|scope| {
            let db_ref = &db;
            let namespace_ref = &namespace;
            let acquiring = scope.spawn(move || {
                acquire_db_write_lease_inner_with_hook(db_ref, Some(namespace_ref), true, || {
                    // The graph POSIX lock and new sidecar exist, but the
                    // sidecar flock has not been taken and nothing is public.
                    ready_tx.send(()).unwrap();
                    continue_rx.recv().unwrap();
                })
                .unwrap()
            });
            ready_rx.recv().unwrap();
            let before_flock = (
                write_lease_path(&db).is_file(),
                current_process_claims_write_lease(&db),
                current_process_owns_created_write_lock(&db, identity),
            );
            // Complete the worker before asserting its paused-state witness:
            // even a premature-publication regression must fail, not deadlock
            // when scoped-thread unwinding waits for this receiver.
            continue_tx.send(()).unwrap();
            let authority = acquiring.join().unwrap();
            assert!(before_flock.0);
            assert!(before_flock.1);
            assert!(!before_flock.2);
            assert!(current_process_owns_created_write_lock(&db, identity));
            drop(authority);
            assert!(!current_process_owns_created_write_lock(&db, identity));
        });
    }

    #[test]
    fn failed_created_sidecar_flock_never_publishes_creation_proof() {
        use std::io::{BufRead as _, Write as _};
        const CHILD: &str = "NW_TEST_CREATED_SIDECAR_FLOCK";
        if let Some(path) = std::env::var_os(CHILD) {
            let file = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(path)
                .unwrap();
            lock_flock_with_inheritance_retry(&file, libc::LOCK_EX).unwrap();
            println!("sidecar-flock-held");
            std::io::stdout().flush().unwrap();
            let mut release = String::new();
            std::io::stdin().read_line(&mut release).unwrap();
            assert_eq!(release.trim(), "release");
            return;
        }
        let root = tempfile::tempdir().unwrap();
        let db = root.path().join("brain.lbug");
        std::fs::write(&db, b"incumbent").unwrap();
        let identity = directory_identity(root.path());
        let namespace = acquire_db_namespace_lease(root.path()).unwrap();
        let mut holder = None;
        let mut before_flock_proof = None;
        let result = acquire_db_write_lease_inner_with_hook(&db, Some(&namespace), true, || {
            let mut child = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "write_lease::tests::failed_created_sidecar_flock_never_publishes_creation_proof",
                    "--nocapture",
                ])
                .env(CHILD, write_lease_path(&db))
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::piped())
                .spawn()
                .unwrap();
            let mut output = std::io::BufReader::new(child.stdout.take().unwrap());
            loop {
                let mut line = String::new();
                assert_ne!(output.read_line(&mut line).unwrap(), 0);
                if line.contains("sidecar-flock-held") {
                    break;
                }
            }
            before_flock_proof = Some(current_process_owns_created_write_lock(&db, identity));
            holder = Some((child, output));
        });
        let refused_while_held = matches!(&result, Err(WriteLeaseError::Held));
        let proof_while_held = current_process_owns_created_write_lock(&db, identity);
        let claim_while_held = current_process_claims_write_lease(&db);
        let (mut child, mut output) = holder.unwrap();
        let release = child.stdin.take().unwrap().write_all(b"release\n");
        // Preserve observations from the genuinely held flock, but always
        // release/drain/reap before asserting them, including on a regression.
        let drain = std::io::copy(&mut output, &mut std::io::sink());
        let exit = child.wait();
        release.unwrap();
        drain.unwrap();
        assert!(exit.unwrap().success());
        assert_eq!(before_flock_proof, Some(false));
        assert!(refused_while_held);
        assert!(!proof_while_held);
        assert!(!claim_while_held);
    }

    fn await_write_lease_free(db: &Path) {
        for _ in 0..100 {
            let namespace_free = data_dir_for_db(db).is_some_and(|data_dir| {
                namespace_lease_path(&data_dir)
                    .map(|path| probe_flock_state(&path) == WriteLeaseState::Free)
                    .unwrap_or(true)
            });
            if write_lease_state(db) == WriteLeaseState::Free && namespace_free {
                return;
            }
            // Another parallel test may be between fork and exec. The forked
            // child briefly inherits the open-file description; CLOEXEC drops
            // it at exec, but an immediate probe can observe that real,
            // transient ownership after the parent lease is dropped.
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert_eq!(write_lease_state(db), WriteLeaseState::Free);
        let data_dir = data_dir_for_db(db).expect("database path has a data directory");
        if let Ok(namespace_path) = namespace_lease_path(&data_dir) {
            assert_eq!(probe_flock_state(&namespace_path), WriteLeaseState::Free);
        }
    }

    #[test]
    fn a_database_directly_in_system_scratch_does_not_require_a_root_lock() {
        let scratch_root = Path::new("/tmp");
        if !scratch_root.is_dir() {
            return;
        }
        assert!(is_system_scratch_data_dir(scratch_root));
        assert!(matches!(
            namespace_lease_path(scratch_root),
            Err(WriteLeaseError::Unavailable(error))
                if error.kind() == std::io::ErrorKind::InvalidInput
        ));

        let scratch_db = tempfile::Builder::new()
            .prefix("nestweaver-write-lease-")
            .suffix(".lbug")
            .tempfile_in(scratch_root)
            .unwrap();
        let db_path = scratch_db.path().to_path_buf();
        let sidecar = write_lease_path(&db_path);
        let authority = acquire_db_write_lease(&db_path)
            .expect("an exact scratch database lease must not need write access to /");
        assert!(authority.authorizes(&db_path));
        assert_eq!(write_lease_state(&db_path), WriteLeaseState::Held);

        drop(authority);
        await_write_lease_free(&db_path);
        std::fs::remove_file(sidecar).unwrap();
    }

    /// A data directory whose stable parent is not writable cannot host the
    /// shared namespace lock -- and, by the same token, can never be
    /// destructively restored by NestWeaver, because restore would fail to
    /// create the identical file. An ordinary writer must therefore proceed on
    /// the exact database and sidecar authorities alone, exactly as it already
    /// does for a database directly under a system scratch root. Failing the
    /// whole write would make `--db` unusable under any root-owned prefix.
    #[test]
    fn an_unwritable_stable_parent_does_not_block_an_ordinary_writer() {
        if unsafe { libc::geteuid() } == 0 {
            // root ignores the mode bits, so the precondition cannot be built.
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let stable_parent = dir.path().join("root-owned");
        let data_dir = stable_parent.join("data");
        std::fs::create_dir_all(&data_dir).unwrap();
        let db = data_dir.join("brain.lbug");
        std::fs::set_permissions(
            &stable_parent,
            std::os::unix::fs::PermissionsExt::from_mode(0o555),
        )
        .unwrap();

        let authority = acquire_db_write_lease(&db)
            .expect("an unwritable stable parent must not block the exact database authority");
        assert!(authority.authorizes(&db));
        assert_eq!(write_lease_state(&db), WriteLeaseState::Held);

        // The counterweight that keeps this from being a silent downgrade:
        // a DESTRUCTIVE namespace acquisition on the same directory must still
        // fail loudly rather than proceed uncoordinated.
        assert!(
            acquire_db_namespace_lease(&data_dir).is_err(),
            "restore must never proceed without the namespace authority"
        );

        drop(authority);
        std::fs::set_permissions(
            &stable_parent,
            std::os::unix::fs::PermissionsExt::from_mode(0o755),
        )
        .unwrap();
    }

    /// A failed acquisition must not leave the database inode it created.
    /// `acquire_db_write_lease_inner` opens the database with `create_new`
    /// BEFORE it can take the sidecar authority, so every failure after that
    /// point would otherwise publish an empty file where the caller's next
    /// `open_or_create` expects either a real database or nothing at all.
    #[test]
    fn a_failed_acquisition_does_not_leave_the_database_inode_it_created() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("brain.lbug");
        // A directory at the sidecar path makes the lease-file open fail with
        // a non-WouldBlock error, which is the generic "cannot take the
        // sidecar authority" arm (read-only mount, ENOSPC, permissions).
        std::fs::create_dir(write_lease_path(&db)).unwrap();

        let error = acquire_db_write_lease(&db)
            .expect_err("an unopenable sidecar must fail the whole acquisition");
        assert!(
            matches!(error, WriteLeaseError::Unavailable(_)),
            "{error:?}"
        );
        assert!(
            !db.exists(),
            "a failed acquisition must not publish the database inode it created"
        );
    }

    /// The counterweight: a database the acquisition did NOT create must
    /// survive the same failure untouched.
    #[test]
    fn a_failed_acquisition_preserves_a_database_it_did_not_create() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("brain.lbug");
        std::fs::write(&db, b"pre-existing bytes").unwrap();
        std::fs::create_dir(write_lease_path(&db)).unwrap();

        acquire_db_write_lease(&db).expect_err("an unopenable sidecar must still fail");
        assert_eq!(
            std::fs::read(&db).unwrap(),
            b"pre-existing bytes",
            "a pre-existing database must never be removed by a failed acquisition"
        );
    }

    #[test]
    fn exact_authority_rejects_a_sibling_and_state_tracks_its_lifetime() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("brain.lbug");
        let sibling = dir.path().join("sibling.lbug");
        assert_eq!(write_lease_state(&db), WriteLeaseState::Free);
        let authority = acquire_db_write_lease(&db).unwrap();
        assert!(authority.authorizes(&db));
        assert!(!authority.authorizes(&sibling));
        assert_eq!(write_lease_state(&db), WriteLeaseState::Held);
        drop(authority);
        await_write_lease_free(&db);
    }

    #[test]
    fn canonical_authority_arms_and_clears_the_self_ownership_latch() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("brain.lbug");
        let wal_corruption = "Corrupted wal file. Read out invalid WAL record type.";

        assert!(!crate::self_holds_write_lease(&db));
        assert!(!current_process_claims_write_lease(&db));
        let authority = acquire_db_write_lease(&db).unwrap();
        assert!(crate::self_holds_write_lease(&db));
        assert!(current_process_claims_write_lease(&db));
        assert!(
            !crate::live_writer_holds_write_lease(&db),
            "our own canonical authority must not be reported as an external writer"
        );
        assert_eq!(
            crate::error::classify_engine_corruption_for_db(wal_corruption, &db),
            Some(crate::CorruptionKind::WalUnreadable),
            "a self-held lease must not suppress a genuine WAL-corruption verdict"
        );

        drop(authority);
        await_write_lease_free(&db);
        assert!(!crate::self_holds_write_lease(&db));
        assert!(!current_process_claims_write_lease(&db));
        assert!(!crate::live_writer_holds_write_lease(&db));
    }

    #[test]
    fn replacement_of_namespace_lock_does_not_admit_writers() {
        for name in ["live", "live.restoring"] {
            let dir = tempfile::tempdir().unwrap();
            let data = dir.path().join(name);
            std::fs::create_dir(&data).unwrap();
            let lease = acquire_db_namespace_lease(&data).unwrap();
            let path = namespace_lease_path(&data).unwrap();
            std::fs::rename(&path, path.with_extension("displaced")).unwrap();
            std::fs::write(&path, b"").unwrap();
            assert!(matches!(
                acquire_db_namespace_lease(&data),
                Err(WriteLeaseError::Held)
            ));
            assert!(matches!(
                acquire_db_write_lease(&data.join("new.lbug")),
                Err(WriteLeaseError::Held)
            ));
            assert!(!data.join("new.lbug").exists());
            let probe = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "write_lease::tests::namespace_replacement_child_probe",
                    "--exact",
                    "--nocapture",
                ])
                .env("NESTWEAVER_NAMESPACE_REPLACEMENT_PROBE", &data)
                .output()
                .unwrap();
            assert!(
                probe.status.success(),
                "{}",
                String::from_utf8_lossy(&probe.stderr)
            );
            assert!(String::from_utf8_lossy(&probe.stdout).contains("running 1 test"));
            let sibling = dir.path().join("sibling");
            std::fs::create_dir(&sibling).unwrap();
            let _independent = acquire_db_namespace_lease(&sibling).unwrap();
            drop(lease);
            drop(acquire_db_write_lease(&data.join("new.lbug")).unwrap());
        }
    }

    /// nw-375. Deterministic re-verification of the mid-cutover hammer: an
    /// ordinary writer's boot acquisition — `acquire_db_write_lease`, the
    /// exact call `crates/nestweaver-daemon/src/server.rs`'s daemon-start
    /// path uses — must be REFUSED, not raced, while a restore holds the
    /// destructive namespace authority (`acquire_db_namespace_lease`) over
    /// the same `data_dir`. Unlike a spawned-process hammer, this drives both
    /// sides of the contention in one process with no timing window to miss,
    /// so it cannot be flaky and cannot mistake a crash for a clean refusal.
    ///
    /// Uses a subdirectory of `tempdir()`, not `/tmp` itself:
    /// `is_system_scratch_data_dir` matches only the two exact paths `/tmp`
    /// and `/var/tmp`, not a prefix, so a `live` subdirectory under the OS
    /// temp root is deliberately NOT scratch-classified here — the whole
    /// point is to exercise the ordinary, coordinated path, not the
    /// documented scratch-directory exemption.
    ///
    /// This is a REGRESSION test, not a fix landing alongside it: the
    /// exclusion below was already correct at HEAD before this test existed.
    /// That the assertion can actually fail was verified by hand — temporarily
    /// dropping `restore_authority` immediately after acquiring it (bypassing
    /// the namespace-anchor check the assertion depends on) before running
    /// this test, which failed with the expected panic, then reverting.
    #[test]
    fn restore_namespace_refuses_daemon_boot_lease_during_cutover() {
        let root = tempfile::tempdir().unwrap();
        let data_dir = root.path().join("live");
        std::fs::create_dir(&data_dir).unwrap();
        assert!(
            !is_system_scratch_data_dir(&data_dir),
            "the fixture must exercise namespace coordination, not the scratch exemption"
        );
        let db_path = data_dir.join("brain.lbug");

        // Hold restore authority: the same LOCK_EX namespace lock
        // `acquire_restore_authority` (crates/nestweaver-engine/src/backup.rs)
        // takes for a real cutover.
        let restore_authority = acquire_db_namespace_lease(&data_dir).unwrap();

        // The SAME acquisition the daemon boot path calls.
        assert!(
            matches!(acquire_db_write_lease(&db_path), Err(WriteLeaseError::Held)),
            "an ordinary writer must be refused, not admitted, while restore holds \
             the namespace authority"
        );
        assert!(
            !db_path.exists(),
            "a refused boot acquisition must not create the database"
        );

        // Counterweight: once restore's authority drops, the identical call
        // succeeds — the refusal is scoped to the cutover window, not permanent.
        drop(restore_authority);
        let lease = acquire_db_write_lease(&db_path)
            .expect("an ordinary writer must acquire once restore authority is released");
        drop(lease);
    }

    #[test]
    fn namespace_replacement_child_probe() {
        let Some(data) = std::env::var_os("NESTWEAVER_NAMESPACE_REPLACEMENT_PROBE") else {
            return;
        };
        let data = Path::new(&data);
        assert!(matches!(
            acquire_db_namespace_lease(data),
            Err(WriteLeaseError::Held)
        ));
        assert!(matches!(
            acquire_db_write_lease(&data.join("new.lbug")),
            Err(WriteLeaseError::Held)
        ));
    }

    #[test]
    fn existing_only_authority_never_creates_a_missing_database() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("missing.lbug");
        assert!(
            matches!(acquire_existing_db_write_lease(&db), Err(WriteLeaseError::Unavailable(error))
            if error.kind() == std::io::ErrorKind::NotFound)
        );
        assert!(!db.exists());
        std::fs::write(&db, b"existing").unwrap();
        let lease = acquire_existing_db_write_lease(&db).unwrap();
        assert!(lease.authorizes(&db));
        assert!(!lease.authorizes_fresh_creation(&db));
        assert!(matches!(
            acquire_existing_db_write_lease(&db),
            Err(WriteLeaseError::Held)
        ));
        assert_eq!(std::fs::read(&db).unwrap(), b"existing");
    }

    #[test]
    fn fresh_creation_proof_rejects_a_replaced_empty_inode() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("staged.lbug");
        let lease = acquire_db_write_lease(&db).unwrap();
        assert!(lease.authorizes_fresh_creation(&db));
        std::fs::rename(&db, db.with_extension("displaced")).unwrap();
        std::fs::write(&db, b"").unwrap();
        assert!(!lease.authorizes_fresh_creation(&db));
    }

    #[test]
    fn destructive_namespaces_are_isolated_per_data_directory() {
        let root = tempfile::tempdir().unwrap();
        let first_dir = root.path().join("first");
        let second_dir = root.path().join("second");
        std::fs::create_dir_all(&first_dir).unwrap();
        std::fs::create_dir_all(&second_dir).unwrap();

        let first = acquire_db_namespace_lease(&first_dir).unwrap();
        let second = acquire_db_namespace_lease(&second_dir).unwrap();
        assert!(matches!(
            acquire_db_write_lease(&first_dir.join("blocked.lbug")),
            Err(WriteLeaseError::Held)
        ));
        let second_db = second_dir.join("brain.lbug");
        let second_writer = acquire_db_write_lease_under_namespace(&second_db, &second).unwrap();

        assert!(first.authorizes(&first_dir.join("brain.lbug")));
        assert!(!first.authorizes(&second_db));
        assert!(second_writer.authorizes(&second_db));
    }

    /// nw-375: `backup_restore` must be able to tell "I already hold this
    /// namespace" (the CLI choke point acquired it before calling in) from
    /// "nobody holds it" (a bare library caller), so it knows whether to
    /// self-acquire or trust an existing outer authority. Re-acquiring when
    /// already held would self-conflict (flock is per open file description,
    /// not per process) rather than degrade gracefully.
    #[test]
    fn namespace_claim_tracker_reflects_only_this_process_own_live_lease() {
        let root = tempfile::tempdir().unwrap();
        let data_dir = root.path().join("data");
        let other_dir = root.path().join("other");
        std::fs::create_dir_all(&data_dir).unwrap();
        std::fs::create_dir_all(&other_dir).unwrap();

        assert!(!current_process_claims_namespace_lease(&data_dir));
        assert!(!current_process_claims_namespace_lease(&other_dir));

        let namespace = acquire_db_namespace_lease(&data_dir).unwrap();
        assert!(current_process_claims_namespace_lease(&data_dir));
        assert!(
            !current_process_claims_namespace_lease(&other_dir),
            "an unrelated directory must not read as claimed"
        );

        drop(namespace);
        assert!(
            !current_process_claims_namespace_lease(&data_dir),
            "dropping the lease must clear the claim"
        );
    }

    #[test]
    fn blocked_writer_does_not_recreate_a_restore_destination() {
        let root = tempfile::tempdir().unwrap();
        let data_dir = root.path().join("data");
        let renamed = root.path().join("data-before-restore");
        std::fs::create_dir_all(&data_dir).unwrap();

        let namespace = acquire_db_namespace_lease(&data_dir).unwrap();
        std::fs::rename(&data_dir, &renamed).unwrap();
        assert!(matches!(
            acquire_db_write_lease(&data_dir.join("brain.lbug")),
            Err(WriteLeaseError::Held)
        ));

        assert!(namespace.authorizes(&data_dir.join("brain.lbug")));
        assert!(
            !data_dir.exists(),
            "a writer that loses namespace admission must not obstruct restore cutover"
        );
    }

    #[test]
    fn registry_substitution_revokes_writer_and_fresh_creation_authority() {
        for under_namespace in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let db = dir.path().join("registry-substitution.lbug");
            let namespace =
                under_namespace.then(|| acquire_db_namespace_lease(dir.path()).unwrap());
            let lease = match &namespace {
                Some(namespace) => acquire_db_write_lease_under_namespace(&db, namespace).unwrap(),
                None => acquire_db_write_lease(&db).unwrap(),
            };
            assert!(lease.authorizes(&db));
            assert!(lease.authorizes_fresh_creation(&db));
            let path = lease._namespace_anchor.as_ref().unwrap().test_path();
            let displaced = path.with_extension("writer-test-displaced");
            std::fs::rename(path, &displaced).unwrap();
            std::fs::write(path, b"").unwrap();
            let authorized = lease.authorizes(&db);
            let fresh_authorized = lease.authorizes_fresh_creation(&db);
            // Restore the private registry even if the regression assertion fails.
            std::fs::remove_file(path).unwrap();
            std::fs::rename(displaced, path).unwrap();
            assert!(!authorized);
            assert!(!fresh_authorized);
            assert!(lease.authorizes(&db));
        }
    }

    // Fork only after exec has closed unrelated tests' CLOEXEC lock files.
    // The exact filter and guard run this fixture alone in the child process.
    #[cfg(unix)]
    fn run_fork_fixture_in_subprocess(name: &str) -> bool {
        const GUARD: &str = "NESTWEAVER_WRITE_LEASE_FORK_FIXTURE";
        if std::env::var_os(GUARD).as_deref() == Some(std::ffi::OsStr::new(name)) {
            return false;
        }
        let exact = format!("write_lease::tests::{name}");
        let output = tempfile::tempfile().expect("create fork fixture output");
        let mut child = std::process::Command::new(std::env::current_exe().unwrap())
            .stdout(output.try_clone().unwrap())
            .stderr(output.try_clone().unwrap())
            .arg("--exact")
            .arg(&exact)
            .arg("--nocapture")
            .env(GUARD, name)
            .spawn()
            .expect("spawn isolated fork fixture");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        loop {
            if let Some(status) = child.try_wait().expect("wait for isolated fork fixture") {
                use std::io::{Read, Seek};
                let mut output = output;
                output.rewind().unwrap();
                let mut text = String::new();
                output.read_to_string(&mut text).unwrap();
                let ran_one_test = text
                    .lines()
                    .any(|line| line.starts_with("test result: ok. 1 passed;"));
                assert!(
                    status.success() && ran_one_test,
                    "isolated fork fixture {exact} failed or did not run: {status}\n{text}"
                );
                return true;
            }
            if std::time::Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                panic!("isolated fork fixture {exact} timed out");
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }

    // Forked children inherit flock descriptions. Coordinate their exit with a
    // pipe, and reap them before asserting reacquisition: scheduling a child
    // within the production retry's 500ms window is not guaranteed under a
    // parallel test load. This tests release, not the duration of the retry.
    #[cfg(unix)]
    fn inherited_flock_child() -> (libc::pid_t, libc::c_int) {
        let mut pipe = [-1; 2];
        assert_eq!(unsafe { libc::pipe(pipe.as_mut_ptr()) }, 0);
        let child = unsafe { libc::fork() };
        assert!(child >= 0, "fork fixture failed");
        if child == 0 {
            unsafe {
                libc::close(pipe[1]);
                let mut byte = 0_u8;
                // Only async-signal-safe operations occur in the forked child.
                let n = libc::read(pipe[0], (&mut byte as *mut u8).cast(), 1);
                libc::_exit(if n == 1 { 0 } else { 1 });
            }
        }
        unsafe { libc::close(pipe[0]) };
        (child, pipe[1])
    }

    #[cfg(unix)]
    fn release_inherited_flock_child(child: libc::pid_t, signal_fd: libc::c_int) {
        let byte = 1_u8;
        assert_eq!(
            unsafe { libc::write(signal_fd, (&byte as *const u8).cast(), 1) },
            1
        );
        assert_eq!(unsafe { libc::close(signal_fd) }, 0);
        let mut status = 0;
        assert_eq!(unsafe { libc::waitpid(child, &mut status, 0) }, child);
        assert!(libc::WIFEXITED(status));
        assert_eq!(libc::WEXITSTATUS(status), 0);
    }

    #[cfg(unix)]
    #[test]
    fn a_forked_child_releases_inherited_writer_locks_after_owner_drop() {
        if run_fork_fixture_in_subprocess(
            "a_forked_child_releases_inherited_writer_locks_after_owner_drop",
        ) {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("fork-inheritance.lbug");
        let authority = acquire_db_write_lease(&db).unwrap();
        let (child, signal_fd) = inherited_flock_child();
        let live_owner_blocked = matches!(acquire_db_write_lease(&db), Err(WriteLeaseError::Held));
        drop(authority);
        let inherited_owner_blocked =
            matches!(acquire_db_write_lease(&db), Err(WriteLeaseError::Held));
        release_inherited_flock_child(child, signal_fd);
        assert!(live_owner_blocked && inherited_owner_blocked);
        let replacement = acquire_db_write_lease(&db).unwrap();
        assert!(replacement.authorizes(&db));
    }

    #[cfg(unix)]
    #[test]
    fn a_forked_child_releases_inherited_namespace_locks_after_owner_drop() {
        if run_fork_fixture_in_subprocess(
            "a_forked_child_releases_inherited_namespace_locks_after_owner_drop",
        ) {
            return;
        }
        let root = tempfile::tempdir().unwrap();
        let data_dir = root.path().join("data");
        std::fs::create_dir(&data_dir).unwrap();
        let namespace = acquire_db_namespace_lease(&data_dir).unwrap();
        let (child, signal_fd) = inherited_flock_child();
        let live_owner_blocked = matches!(
            acquire_db_namespace_lease(&data_dir),
            Err(WriteLeaseError::Held)
        );
        drop(namespace);
        let inherited_owner_blocked = matches!(
            acquire_db_namespace_lease(&data_dir),
            Err(WriteLeaseError::Held)
        );
        release_inherited_flock_child(child, signal_fd);
        assert!(live_owner_blocked && inherited_owner_blocked);
        let replacement = acquire_db_namespace_lease(&data_dir).unwrap();
        assert!(replacement.authorizes(&data_dir.join("brain.lbug")));
    }

    #[cfg(unix)]
    #[test]
    fn canonical_aliases_share_one_authority() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("real");
        std::fs::create_dir(&real).unwrap();
        let alias = dir.path().join("alias");
        std::os::unix::fs::symlink(&real, &alias).unwrap();
        let canonical_db = real.join("brain.lbug");
        let alias_db = alias.join("brain.lbug");
        let authority = acquire_db_write_lease(&alias_db).unwrap();
        assert!(authority.authorizes(&canonical_db));
        assert_eq!(write_lease_path(&alias_db), write_lease_path(&canonical_db));
    }

    #[cfg(unix)]
    #[test]
    fn canonical_aliases_survive_multiple_missing_path_components() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("real");
        std::fs::create_dir(&real).unwrap();
        let alias = dir.path().join("alias");
        std::os::unix::fs::symlink(&real, &alias).unwrap();
        let canonical_db = std::fs::canonicalize(&real)
            .unwrap()
            .join("missing")
            .join("nested")
            .join("brain.lbug");
        let alias_db = alias.join("missing").join("nested").join("brain.lbug");

        assert_eq!(canonical_db_path(&alias_db), canonical_db);
        assert_eq!(write_lease_path(&alias_db), write_lease_path(&canonical_db));
    }

    #[cfg(unix)]
    #[test]
    fn namespace_authority_follows_a_symlinked_database_target() {
        let root = tempfile::tempdir().unwrap();
        let apparent_dir = root.path().join("apparent");
        let target_dir = root.path().join("target");
        std::fs::create_dir(&apparent_dir).unwrap();
        std::fs::create_dir(&target_dir).unwrap();
        let target_db = target_dir.join("brain.lbug");
        std::fs::write(&target_db, b"database").unwrap();
        let alias_db = apparent_dir.join("brain.lbug");
        std::os::unix::fs::symlink(&target_db, &alias_db).unwrap();

        let apparent = acquire_db_namespace_lease(&apparent_dir).unwrap();
        assert!(!apparent.authorizes(&alias_db));
        let target = acquire_db_namespace_lease(&target_dir).unwrap();
        assert!(target.authorizes(&alias_db));
    }

    #[test]
    fn unlinking_and_recreating_the_sidecar_cannot_mint_a_second_authority() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("brain.lbug");
        let authority = acquire_db_write_lease(&db).unwrap();
        std::fs::remove_file(write_lease_path(&db)).unwrap();

        assert_eq!(write_lease_state(&db), WriteLeaseState::Held);
        assert!(matches!(
            acquire_db_write_lease(&db),
            Err(WriteLeaseError::Held)
        ));

        drop(authority);
        await_write_lease_free(&db);
        let canonical = canonical_db_path(&db);
        assert!(!ProcessDbLeaseClaim::is_held(&canonical));
        assert_eq!(
            probe_flock_state(&namespace_lease_path(dir.path()).unwrap()),
            WriteLeaseState::Free
        );
        assert_eq!(probe_flock_state(&db), WriteLeaseState::Free);
        assert_eq!(probe_posix_write_lock_state(&db), WriteLeaseState::Free);
        assert_eq!(
            probe_flock_state(&write_lease_path(&db)),
            WriteLeaseState::Free
        );
        let replacement = acquire_db_write_lease(&db).unwrap();
        assert!(replacement.authorizes(&db));
    }

    #[cfg(unix)]
    #[test]
    fn write_lease_state_does_not_cross_probe_a_same_process_posix_lock() {
        use std::os::unix::io::AsRawFd as _;

        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("brain.lbug");
        let file = std::fs::OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(&db)
            .unwrap();
        let mut lock: libc::flock = unsafe { std::mem::zeroed() };
        lock.l_type = libc::F_WRLCK as libc::c_short;
        lock.l_whence = libc::SEEK_SET as libc::c_short;
        assert_eq!(
            unsafe { libc::fcntl(file.as_raw_fd(), libc::F_SETLK, &lock) },
            0
        );

        // This synthetic unclaimed lock is not a supported writer lifecycle:
        // closing the probe descriptor also releases same-process POSIX locks.
        // It exists only to prove the state query does not add a cross-family
        // flock probe that self-contends on macOS. Production writers hold the
        // process claim, so write_lease_state returns Held before opening here.
        assert_eq!(write_lease_state(&db), WriteLeaseState::Free);
    }

    #[cfg(unix)]
    #[test]
    fn a_rejected_same_process_duplicate_preserves_the_posix_compatibility_lock() {
        use std::os::unix::io::AsRawFd as _;

        const CHILD_ENV: &str = "NW_TEST_PROBE_POSIX_DB_LOCK";
        if let Some(db) = std::env::var_os(CHILD_ENV) {
            let file = std::fs::OpenOptions::new()
                .create(true)
                .read(true)
                .write(true)
                .truncate(false)
                .open(db)
                .unwrap();
            let mut lock: libc::flock = unsafe { std::mem::zeroed() };
            lock.l_type = libc::F_WRLCK as libc::c_short;
            lock.l_whence = libc::SEEK_SET as libc::c_short;
            lock.l_start = 0;
            lock.l_len = 0;
            let result = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_SETLK, &lock) };
            if result == 0 {
                println!("legacy-posix-lock-free");
            } else {
                let error = std::io::Error::last_os_error();
                assert!(
                    error
                        .raw_os_error()
                        .is_some_and(|code| code == libc::EACCES || code == libc::EAGAIN),
                    "unexpected POSIX lock error: {error}"
                );
                println!("legacy-posix-lock-held");
            }
            return;
        }

        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("brain.lbug");
        let authority = acquire_db_write_lease(&db).unwrap();
        assert!(matches!(
            acquire_db_write_lease(&db),
            Err(WriteLeaseError::Held)
        ));

        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "write_lease::tests::a_rejected_same_process_duplicate_preserves_the_posix_compatibility_lock",
                "--nocapture",
            ])
            .env(CHILD_ENV, &db)
            .output()
            .unwrap();
        assert!(output.status.success());
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            stdout.contains("legacy-posix-lock-held"),
            "a failed duplicate acquisition released the incumbent POSIX lock: {stdout}"
        );
        drop(authority);
    }

    #[test]
    fn direct_reopen_waits_for_retiring_inode_authority() {
        let root = tempfile::tempdir().unwrap();
        let db = root.path().join("brain.lbug");
        let owner = acquire_db_write_lease(&db).unwrap();
        let graph = crate::GraphStore::create_with_authority(&db, &owner).unwrap();
        // A duplicate open description is the exact kernel ownership state
        // left in another thread's forked child before CLOEXEC at exec.
        let retiring = owner.inode_anchor.try_clone().unwrap();
        drop(graph);
        drop(owner);
        assert!(!current_process_claims_write_lease(&db));
        assert_eq!(database_inode_writer_state(&db), WriteLeaseState::Held);

        let outcome = std::thread::scope(|scope| {
            scope.spawn(move || {
                std::thread::sleep(std::time::Duration::from_millis(50));
                drop(retiring);
            });
            crate::GraphStore::open(&db)
        });
        assert!(outcome.is_ok(), "{:?}", outcome.err());
    }

    #[test]
    fn hardlink_cannot_mint_a_writer_after_owner_closes_another_descriptor() {
        const CHILD: &str = "NW_TEST_HARDLINK_WRITER_CHILD";
        if let Some(alias) = std::env::var_os(CHILD) {
            let alias = PathBuf::from(alias);
            assert_eq!(write_lease_state(&alias), WriteLeaseState::Held);
            assert!(matches!(
                acquire_existing_db_write_lease(&alias),
                Err(WriteLeaseError::Held)
            ));
            let refusal = crate::GraphStore::open(&alias)
                .err()
                .expect("direct writable alias must refuse");
            assert!(
                refusal.to_string().contains("writer authority"),
                "{refusal}"
            );
            return;
        }

        let directory = tempfile::tempdir().unwrap();
        let db = directory.path().join("brain.lbug");
        let alias = directory.path().join("other.lbug");
        let owner = acquire_db_write_lease(&db).unwrap();
        let graph = crate::GraphStore::create_with_authority(&db, &owner).unwrap();
        graph
            .insert_repo(&nestweaver_schema::Repo {
                uid: "repo:retained".into(),
                url: "https://fixture.invalid/retained".into(),
                indexed_sha: String::new(),
                staleness_commits_behind: 0,
                instance_id: "fixture".into(),
                name: None,
                root_path: None,
            })
            .unwrap();
        std::fs::hard_link(&db, &alias).unwrap();
        // Simulates the owner's ordinary backup opening and closing a graph
        // descriptor, which releases the process-wide POSIX record lock.
        drop(std::fs::File::open(&db).unwrap());
        assert_eq!(write_lease_state(&alias), WriteLeaseState::Held);
        assert!(matches!(
            acquire_existing_db_write_lease(&alias),
            Err(WriteLeaseError::Held)
        ));
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "write_lease::tests::hardlink_cannot_mint_a_writer_after_owner_closes_another_descriptor", "--nocapture"])
            .env(CHILD, &alias).output().unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed"));
        assert!(graph.lookup_repo("repo:retained").unwrap().is_some());
        drop(graph);
        drop(owner);
        assert!(acquire_existing_db_write_lease(&alias).is_ok());
        assert!(
            crate::GraphStore::open(&db)
                .unwrap()
                .lookup_repo("repo:retained")
                .unwrap()
                .is_some()
        );
    }

    #[cfg(unix)]
    #[test]
    fn rearming_after_a_same_inode_close_restores_the_posix_compatibility_lock() {
        use std::os::unix::io::AsRawFd as _;

        const CHILD_ENV: &str = "NW_TEST_PROBE_REARMED_POSIX_DB_LOCK";
        if let Some(db) = std::env::var_os(CHILD_ENV) {
            let file = std::fs::OpenOptions::new()
                .create(true)
                .read(true)
                .write(true)
                .truncate(false)
                .open(db)
                .unwrap();
            let mut lock: libc::flock = unsafe { std::mem::zeroed() };
            lock.l_type = libc::F_WRLCK as libc::c_short;
            lock.l_whence = libc::SEEK_SET as libc::c_short;
            lock.l_start = 0;
            lock.l_len = 0;
            let result = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_SETLK, &lock) };
            if result == 0 {
                println!("rearmed-posix-lock-free");
            } else {
                let error = std::io::Error::last_os_error();
                assert!(
                    error
                        .raw_os_error()
                        .is_some_and(|code| code == libc::EACCES || code == libc::EAGAIN),
                    "unexpected POSIX lock error: {error}"
                );
                println!("rearmed-posix-lock-held");
            }
            return;
        }

        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("brain.lbug");
        let authority = acquire_db_write_lease(&db).unwrap();

        // POSIX closes discard all record locks this process holds for the
        // inode, even when the closed descriptor never acquired the lock.
        let same_inode = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&db)
            .unwrap();
        drop(same_inode);
        authority.rearm_legacy_writer_exclusion().unwrap();

        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "write_lease::tests::rearming_after_a_same_inode_close_restores_the_posix_compatibility_lock",
                "--nocapture",
            ])
            .env(CHILD_ENV, &db)
            .output()
            .unwrap();
        assert!(output.status.success());
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            stdout.contains("rearmed-posix-lock-held"),
            "rearming did not restore legacy-writer exclusion: {stdout}"
        );
        drop(authority);
    }

    #[cfg(unix)]
    #[test]
    fn a_pre_upgrade_posix_database_writer_blocks_new_authority() {
        use std::io::{BufRead as _, Write as _};
        use std::os::unix::io::AsRawFd as _;

        const CHILD_ENV: &str = "NW_TEST_LEGACY_DB_LOCK";
        if let Some(db) = std::env::var_os(CHILD_ENV) {
            let file = std::fs::OpenOptions::new()
                .create(true)
                .read(true)
                .write(true)
                .truncate(false)
                .open(db)
                .unwrap();
            let mut lock: libc::flock = unsafe { std::mem::zeroed() };
            lock.l_type = libc::F_WRLCK as libc::c_short;
            lock.l_whence = libc::SEEK_SET as libc::c_short;
            lock.l_start = 0;
            lock.l_len = 0;
            assert_eq!(
                unsafe { libc::fcntl(file.as_raw_fd(), libc::F_SETLK, &lock) },
                0
            );
            println!("legacy-lock-held");
            std::io::stdout().flush().unwrap();
            std::thread::sleep(std::time::Duration::from_secs(30));
            return;
        }

        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("brain.lbug");
        std::fs::write(&db, b"legacy database").unwrap();
        let executable = std::env::current_exe().unwrap();
        let mut child = std::process::Command::new(executable)
            .args([
                "--exact",
                "write_lease::tests::a_pre_upgrade_posix_database_writer_blocks_new_authority",
                "--nocapture",
            ])
            .env(CHILD_ENV, &db)
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let mut reader = std::io::BufReader::new(child.stdout.take().unwrap());
        let mut transcript = String::new();
        loop {
            let mut line = String::new();
            if reader.read_line(&mut line).unwrap() == 0 {
                panic!("legacy-lock child exited before readiness: {transcript}");
            }
            transcript.push_str(&line);
            if line.contains("legacy-lock-held") {
                break;
            }
        }

        assert!(matches!(
            acquire_db_write_lease(&db),
            Err(WriteLeaseError::Held)
        ));
        let _ = child.kill();
        let _ = child.wait();
    }
}
