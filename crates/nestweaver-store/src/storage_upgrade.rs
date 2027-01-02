//! Pre-open rollback snapshots for LadybugDB storage format upgrades.
//!
//! The caller must already hold the database's exclusive writer authority and
//! must call this before opening the engine. This module does not open a graph.
use crate::write_lease::DbWriteLease;
use serde::{Deserialize, Serialize};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

pub(crate) const TARGET_FORMAT: u64 = 55;
const PAGE_SIZE: u64 = 4096;
// The pinned checkpoint marker is durable replay evidence when the shadow is gone.
const SUFFIXES: [&str; 6] = [
    "",
    ".wal",
    ".wal.checkpoint",
    ".shadow",
    ".pinned.tmp",
    ".engine-format",
];

#[derive(Debug)]
pub enum SnapshotOutcome {
    NotNeeded,
    Created { path: PathBuf, bytes: u64 },
    Existing { path: PathBuf, bytes: u64 },
    Skipped { reason: String },
}

#[derive(Debug, Serialize, Deserialize)]
struct Manifest {
    source: PathBuf,
    source_device: u64,
    source_inode: u64,
    storage_version: u64,
    nestweaver_version: String,
    created_utc_unix_seconds: u64,
    files: Vec<ManifestFile>,
}
#[derive(Debug, Serialize, Deserialize)]
struct ManifestFile {
    name: String,
    size: u64,
}

/// Returns the format for a complete page-zero header; non-databases and fresh
/// files are `None`, and filesystem errors are never silently classified fresh.
pub fn read_storage_version(db_path: &Path, lease: &DbWriteLease) -> io::Result<Option<u64>> {
    let file = lease.checked_database_file(db_path)?;
    read_version_from_file(file)
}

fn read_version_from_file(file: &File) -> io::Result<Option<u64>> {
    let metadata = file.metadata()?;
    if !metadata.is_file() || metadata.len() < PAGE_SIZE {
        return Ok(None);
    }
    let mut header = [0u8; 12];
    read_exact_at(file, &mut header, 0)?;
    if &header[..4] != b"LBUG" {
        return Ok(None);
    }
    Ok(Some(u64::from_le_bytes(header[4..].try_into().unwrap())))
}

/// Inspect a published snapshot after an upgrade without opening the live
/// database inode. This uses only path metadata for the live file; the
/// manifest and copied files are validated before reporting `Existing`.
pub fn existing_snapshot_info(db_path: &Path) -> SnapshotOutcome {
    let inspect = || -> io::Result<SnapshotOutcome> {
        let db = match fs::canonicalize(db_path) {
            Ok(path) => path,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Ok(SnapshotOutcome::NotNeeded);
            }
            Err(error) => return Err(error),
        };
        let id = identity(&fs::metadata(&db)?);
        if id == (0, 0) {
            return Err(io::Error::other("database identity is unavailable"));
        }
        let path = snapshot_path(&db, TARGET_FORMAT);
        match fs::symlink_metadata(&path) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Ok(SnapshotOutcome::NotNeeded);
            }
            Err(error) => return Err(error),
            Ok(_) => {}
        }
        let bytes = validate_existing(&path, &db, None, id)?;
        Ok(SnapshotOutcome::Existing { path, bytes })
    };
    inspect().unwrap_or_else(|error| SnapshotOutcome::Skipped {
        reason: error.to_string(),
    })
}

/// Create or validate the copy for the current target using only the borrowed
/// descriptor held by `lease`. Failure is disclosed and never blocks open.
pub fn prepare_snapshot(db_path: &Path, lease: &DbWriteLease) -> SnapshotOutcome {
    match prepare(
        db_path,
        lease,
        std::env::var_os("NESTWEAVER_UPGRADE_SNAPSHOT").as_deref()
            != Some(std::ffi::OsStr::new("0")),
        available_bytes,
    ) {
        Ok(outcome) => outcome,
        Err(error) => SnapshotOutcome::Skipped {
            reason: error.to_string(),
        },
    }
}

#[cfg(unix)]
fn read_exact_at(file: &File, mut bytes: &mut [u8], mut offset: u64) -> io::Result<()> {
    use std::os::unix::fs::FileExt;
    while !bytes.is_empty() {
        let count = file.read_at(bytes, offset)?;
        if count == 0 {
            return Err(io::Error::from(io::ErrorKind::UnexpectedEof));
        }
        offset += count as u64;
        bytes = &mut bytes[count..];
    }
    Ok(())
}

#[cfg(not(unix))]
fn read_exact_at(_: &File, _: &mut [u8], _: u64) -> io::Result<()> {
    Err(io::Error::other("positional database reads unsupported"))
}

fn copy_borrowed(file: &File, target: &mut File, size: u64) -> io::Result<u64> {
    let mut offset = 0u64;
    let mut buffer = vec![0u8; 256 * 1024];
    while offset < size {
        let count = (size - offset).min(buffer.len() as u64) as usize;
        read_exact_at(file, &mut buffer[..count], offset)?;
        target.write_all(&buffer[..count])?;
        offset += count as u64;
    }
    Ok(offset)
}

/// Open an auxiliary file without ever closing a descriptor for the graph
/// inode. If a concurrent path swap defeats the precheck, leak the suspect
/// descriptor rather than releasing the process-scoped POSIX graph lock.
#[cfg(unix)]
fn single_link(metadata: &fs::Metadata) -> bool {
    use std::os::unix::fs::MetadataExt;
    metadata.nlink() == 1
}
#[cfg(not(unix))]
fn single_link(_: &fs::Metadata) -> bool {
    false
}

fn open_other_file(path: &Path, db_identity: (u64, u64)) -> io::Result<File> {
    let meta = fs::symlink_metadata(path)?;
    if !meta.is_file()
        || meta.file_type().is_symlink()
        || !single_link(&meta)
        || identity(&meta) == db_identity
    {
        return Err(io::Error::other(
            "auxiliary snapshot file is invalid or aliases the database",
        ));
    }
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = options.open(path)?;
    let opened = match file.metadata() {
        Ok(metadata) => metadata,
        Err(error) => {
            std::mem::forget(file);
            return Err(error);
        }
    };
    if identity(&opened) == db_identity || !single_link(&opened) {
        std::mem::forget(file);
        return Err(io::Error::other(
            "auxiliary file raced to the database inode; descriptor retained to preserve its lock",
        ));
    }
    if !opened.is_file() || !same_source(&opened, &meta) {
        return Err(io::Error::other(
            "auxiliary snapshot file changed during open",
        ));
    }
    Ok(file)
}

fn private_new_file(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(path)
}

fn suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut value = path.as_os_str().to_os_string();
    value.push(suffix);
    value.into()
}

/// A publication slot is collectible; retain its copy beside the stable base.
fn snapshot_path(db: &Path, target_format: u64) -> PathBuf {
    let suffix_name = format!(".pre-format-{target_format}");
    if db.file_name().is_some_and(|n| n == "graph.lbug")
        && let Some(slot) = db.parent()
        && let Some(slots) = slot.parent()
        && slots.file_name().is_some_and(|n| n == "slots")
        && let Some(root) = slots.parent()
        && let Some(base) = root
            .as_os_str()
            .as_encoded_bytes()
            .strip_suffix(b".publications")
        && !base.is_empty()
    {
        // SAFETY: the prefix was split at an ASCII suffix boundary.
        let anchor = unsafe { std::ffi::OsStr::from_encoded_bytes_unchecked(base) };
        return suffix(Path::new(anchor), &suffix_name);
    }
    suffix(db, &suffix_name)
}

#[cfg(unix)]
fn identity(meta: &fs::Metadata) -> (u64, u64) {
    use std::os::unix::fs::MetadataExt;
    (meta.dev(), meta.ino())
}
#[cfg(not(unix))]
fn identity(_: &fs::Metadata) -> (u64, u64) {
    (0, 0)
}

#[cfg(unix)]
fn same_source(a: &fs::Metadata, b: &fs::Metadata) -> bool {
    use std::os::unix::fs::MetadataExt;
    identity(a) == identity(b)
        && a.len() == b.len()
        && a.mtime() == b.mtime()
        && a.mtime_nsec() == b.mtime_nsec()
        && a.ctime() == b.ctime()
        && a.ctime_nsec() == b.ctime_nsec()
}
#[cfg(not(unix))]
fn same_source(a: &fs::Metadata, b: &fs::Metadata) -> bool {
    identity(a) == identity(b) && a.len() == b.len() && a.modified().ok() == b.modified().ok()
}

fn validate_existing(
    path: &Path,
    db: &Path,
    version: Option<u64>,
    id: (u64, u64),
) -> io::Result<u64> {
    let dir_meta = fs::symlink_metadata(path)?;
    if !dir_meta.is_dir() || dir_meta.file_type().is_symlink() {
        return Err(io::Error::other(
            "existing snapshot is not a real directory",
        ));
    }
    let manifest_path = path.join("MANIFEST.json");
    let meta = fs::symlink_metadata(&manifest_path)?;
    if !meta.is_file() || meta.file_type().is_symlink() || meta.len() > 65536 {
        return Err(io::Error::other("existing snapshot manifest is invalid"));
    }
    let manifest: Manifest =
        serde_json::from_reader(open_other_file(&manifest_path, id)?).map_err(io::Error::other)?;
    if manifest.source != db
        || (manifest.source_device, manifest.source_inode) != id
        || manifest.storage_version == 0
        || manifest.storage_version >= TARGET_FORMAT
        || version.is_some_and(|version| manifest.storage_version != version)
        || manifest.files.is_empty()
    {
        return Err(io::Error::other(
            "existing snapshot does not identify the current database",
        ));
    }
    let expected = db
        .file_name()
        .ok_or_else(|| io::Error::other("database has no filename"))?
        .to_string_lossy();
    let allowed: Vec<String> = SUFFIXES.iter().map(|s| format!("{expected}{s}")).collect();
    let mut seen = std::collections::HashSet::new();
    let mut bytes = 0u64;
    for file in manifest.files {
        if !allowed.contains(&file.name) || !seen.insert(file.name.clone()) {
            return Err(io::Error::other("existing snapshot inventory is invalid"));
        }
        let metadata = fs::symlink_metadata(path.join(&file.name))?;
        if !metadata.is_file() || metadata.file_type().is_symlink() || metadata.len() != file.size {
            return Err(io::Error::other(
                "existing snapshot file is missing or changed",
            ));
        }
        bytes = bytes
            .checked_add(file.size)
            .ok_or_else(|| io::Error::other("snapshot size overflow"))?;
    }
    if !seen.contains(expected.as_ref()) {
        return Err(io::Error::other("existing snapshot lacks database"));
    }
    Ok(bytes)
}

fn prepare(
    db_path: &Path,
    lease: &DbWriteLease,
    enabled: bool,
    free_space: impl Fn(&Path) -> io::Result<u64>,
) -> io::Result<SnapshotOutcome> {
    let db = match fs::canonicalize(db_path) {
        Ok(path) => path,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Ok(SnapshotOutcome::NotNeeded);
        }
        Err(error) => return Err(error),
    };
    let db_file = lease.checked_database_file(&db)?;
    let Some(version) = read_version_from_file(db_file)? else {
        return Ok(SnapshotOutcome::NotNeeded);
    };
    if version >= TARGET_FORMAT {
        return Ok(SnapshotOutcome::NotNeeded);
    }
    if !enabled {
        return Ok(SnapshotOutcome::Skipped {
            reason: "NESTWEAVER_UPGRADE_SNAPSHOT=0".into(),
        });
    }
    let id = identity(&fs::metadata(&db)?);
    if id == (0, 0) {
        return Err(io::Error::other("database identity is unavailable"));
    }
    let destination = snapshot_path(&db, TARGET_FORMAT);
    if fs::symlink_metadata(&destination).is_ok() {
        let bytes = validate_existing(&destination, &db, Some(version), id)?;
        return Ok(SnapshotOutcome::Existing {
            path: destination,
            bytes,
        });
    }
    let parent = destination
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let mut sources = Vec::new();
    let mut bytes = 0u64;
    for part in SUFFIXES {
        let source = suffix(&db, part);
        match fs::symlink_metadata(&source) {
            Ok(metadata) if metadata.is_file() && !metadata.file_type().is_symlink() => {
                bytes = bytes
                    .checked_add(metadata.len())
                    .ok_or_else(|| io::Error::other("snapshot size overflow"))?;
                sources.push((source, metadata));
            }
            Ok(_) => {
                return Err(io::Error::other(format!(
                    "snapshot source {} is not a regular file",
                    source.display()
                )));
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound && !part.is_empty() => {}
            Err(e) => return Err(e),
        }
    }
    if sources
        .first()
        .is_none_or(|(path, metadata)| path != &db || identity(metadata) != id)
    {
        return Err(io::Error::other(
            "database identity changed before snapshot capture",
        ));
    }
    let required = bytes
        .checked_add(bytes.div_ceil(10))
        .ok_or_else(|| io::Error::other("snapshot size overflow"))?;
    if free_space(parent)? < required {
        return Err(io::Error::other(
            "insufficient space for rollback snapshot plus 10% reserve",
        ));
    }
    let staging = tempfile::Builder::new()
        .prefix(&format!(".nestweaver-format-{TARGET_FORMAT}-"))
        .tempdir_in(parent)?;
    let mut files = Vec::new();
    for (source, expected) in &sources {
        let name = source
            .file_name()
            .and_then(|n| n.to_str())
            .ok_or_else(|| io::Error::other("non-UTF-8 snapshot filename"))?
            .to_string();
        let other = if source == &db {
            None
        } else {
            Some(open_other_file(source, id)?)
        };
        let input = other.as_ref().unwrap_or(db_file);
        let before = input.metadata()?;
        if !before.is_file() || !same_source(&before, expected) {
            return Err(io::Error::other("snapshot source changed during capture"));
        }
        let mut target = private_new_file(&staging.path().join(&name))?;
        let copied = copy_borrowed(input, &mut target, before.len())?;
        target.sync_all()?;
        let after = input.metadata()?;
        let current = fs::symlink_metadata(source)?;
        if copied != before.len()
            || !same_source(&after, &before)
            || !same_source(&after, &current)
            || current.file_type().is_symlink()
        {
            return Err(io::Error::other("snapshot source changed during copy"));
        }
        files.push(ManifestFile { name, size: copied });
    }
    // Detect any source replaced, modified, added or removed while another
    // file was being copied, not just while that file's descriptor was open.
    for part in SUFFIXES {
        let source = suffix(&db, part);
        let expected = sources.iter().find(|(path, _)| path == &source);
        match (expected, fs::symlink_metadata(&source)) {
            (Some((_, before)), Ok(after))
                if after.is_file()
                    && !after.file_type().is_symlink()
                    && same_source(before, &after) => {}
            (None, Err(error)) if error.kind() == io::ErrorKind::NotFound => {}
            _ => return Err(io::Error::other("snapshot sources changed during capture")),
        }
    }
    if read_storage_version(&db, lease)? != Some(version) {
        return Err(io::Error::other(
            "database header changed during snapshot capture",
        ));
    }
    let manifest = Manifest {
        source: db,
        source_device: id.0,
        source_inode: id.1,
        storage_version: version,
        nestweaver_version: env!("CARGO_PKG_VERSION").into(),
        created_utc_unix_seconds: std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_err(io::Error::other)?
            .as_secs(),
        files,
    };
    let mut file = private_new_file(&staging.path().join("MANIFEST.json"))?;
    serde_json::to_writer_pretty(&mut file, &manifest).map_err(io::Error::other)?;
    file.write_all(b"\n")?;
    file.sync_all()?;
    File::open(staging.path())?.sync_all()?;
    rename_noreplace(staging.path(), &destination)?;
    crate::durable_sidecar::sync_parent_directory_durable(&destination)?;
    Ok(SnapshotOutcome::Created {
        path: destination,
        bytes,
    })
}

#[cfg(unix)]
#[allow(clippy::unnecessary_cast)] // statvfs field widths vary across supported Unix targets.
fn available_bytes(path: &Path) -> io::Result<u64> {
    use std::os::unix::ffi::OsStrExt;
    let path = std::ffi::CString::new(path.as_os_str().as_bytes()).map_err(io::Error::other)?;
    let mut stat = std::mem::MaybeUninit::<libc::statvfs>::uninit();
    if unsafe { libc::statvfs(path.as_ptr(), stat.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let stat = unsafe { stat.assume_init() };
    Ok((stat.f_bavail as u64).saturating_mul(stat.f_frsize as u64))
}
#[cfg(not(unix))]
fn available_bytes(_: &Path) -> io::Result<u64> {
    Err(io::Error::other(
        "free-space check is unsupported on this platform",
    ))
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn rename_noreplace(from: &Path, to: &Path) -> io::Result<()> {
    use std::os::unix::ffi::OsStrExt;
    let from = std::ffi::CString::new(from.as_os_str().as_bytes()).map_err(io::Error::other)?;
    let to = std::ffi::CString::new(to.as_os_str().as_bytes()).map_err(io::Error::other)?;
    #[cfg(target_os = "linux")]
    let result = unsafe {
        libc::renameat2(
            libc::AT_FDCWD,
            from.as_ptr(),
            libc::AT_FDCWD,
            to.as_ptr(),
            libc::RENAME_NOREPLACE,
        )
    };
    #[cfg(target_os = "macos")]
    let result = unsafe {
        libc::renameatx_np(
            libc::AT_FDCWD,
            from.as_ptr(),
            libc::AT_FDCWD,
            to.as_ptr(),
            libc::RENAME_EXCL,
        )
    };
    if result == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn rename_noreplace(_: &Path, _: &Path) -> io::Result<()> {
    Err(io::Error::other(
        "atomic non-replacing directory rename is unsupported",
    ))
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn snapshot_target_matches_the_linked_storage_engine() {
        assert_eq!(TARGET_FORMAT, lbug::get_storage_version());
    }

    fn old_graph(path: &Path) -> Vec<u8> {
        let mut data = vec![42; 8192];
        data[..4].copy_from_slice(b"LBUG");
        data[4..12].copy_from_slice(&49u64.to_le_bytes());
        fs::write(path, &data).unwrap();
        data
    }

    /// The parent holds the lease; this subprocess must not acquire the old
    /// process-scoped POSIX database lock, even after snapshot reads finish.
    #[test]
    fn rollback_copy_restamps_marker_before_replaying_wal() {
        use std::io::Read;
        let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../testdata/lbug-0.22.3");
        let root = tempfile::tempdir().unwrap();
        let source = root.path().join("source.lbug");
        let restored = root.path().join("restored.lbug");
        for (packed, output) in [
            ("upgrade-wal.lbug.zst", source.clone()),
            ("upgrade-wal.lbug.wal.zst", suffix(&source, ".wal")),
        ] {
            let mut decoder =
                crate::zstd::Decoder::new(File::open(fixtures.join(packed)).unwrap()).unwrap();
            let mut bytes = Vec::new();
            decoder.read_to_end(&mut bytes).unwrap();
            fs::write(output, bytes).unwrap();
        }
        // Produce a physically bound marker, as a real pre-upgrade graph has.
        crate::engine_format::write_sidecar(&source).unwrap();
        fs::copy(&source, &restored).unwrap();
        fs::copy(suffix(&source, ".wal"), suffix(&restored, ".wal")).unwrap();
        fs::copy(
            suffix(&source, ".engine-format"),
            suffix(&restored, ".engine-format"),
        )
        .unwrap();
        assert!(
            crate::engine_format::check(&restored).is_err(),
            "a copied inode-bound marker must not authorize WAL replay"
        );
        // Only after verifying the complete copy belongs to this restore,
        // rebind its marker to the new inode before opening the graph.
        crate::engine_format::restamp_after_copy(&restored).unwrap();
        assert_eq!(
            crate::engine_format::check(&restored).unwrap(),
            crate::engine_format::Precheck::Current
        );
        let lease = crate::write_lease::acquire_existing_db_write_lease(&restored).unwrap();
        let store = crate::GraphStore::open_with_authority(&restored, &lease).unwrap();
        assert!(store.lookup_repo("repo:default:wal-雪").unwrap().is_some());
    }

    #[test]
    fn snapshot_preserves_legacy_posix_lock() {
        use std::os::fd::AsRawFd;
        const CHILD_ENV: &str = "NW_TEST_SNAPSHOT_POSIX_LOCK_DB";
        if let Some(path) = std::env::var_os(CHILD_ENV) {
            let file = OpenOptions::new()
                .read(true)
                .write(true)
                .open(path)
                .unwrap();
            let mut lock: libc::flock = unsafe { std::mem::zeroed() };
            lock.l_type = libc::F_WRLCK as libc::c_short;
            lock.l_whence = libc::SEEK_SET as libc::c_short;
            assert_ne!(
                unsafe { libc::fcntl(file.as_raw_fd(), libc::F_SETLK, &lock) },
                0
            );
            let error = io::Error::last_os_error();
            assert!(
                matches!(error.raw_os_error(), Some(code) if code == libc::EACCES || code == libc::EAGAIN)
            );
            println!("snapshot-posix-lock-held");
            return;
        }
        let root = tempfile::tempdir().unwrap();
        let db = root.path().join("brain.lbug");
        old_graph(&db);
        fs::write(suffix(&db, ".wal"), b"wal").unwrap();
        let lease = crate::write_lease::acquire_existing_db_write_lease(&db).unwrap();
        assert_eq!(read_storage_version(&db, &lease).unwrap(), Some(49));
        assert!(matches!(
            prepare(&db, &lease, true, |_| Ok(u64::MAX)).unwrap(),
            SnapshotOutcome::Created { .. }
        ));
        assert!(matches!(
            existing_snapshot_info(&db),
            SnapshotOutcome::Existing { .. }
        ));
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "storage_upgrade::tests::snapshot_preserves_legacy_posix_lock",
                "--nocapture",
            ])
            .env(CHILD_ENV, &db)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(String::from_utf8_lossy(&output.stdout).contains("snapshot-posix-lock-held"));
    }

    #[test]
    fn snapshot_accepts_symlink_to_leased_database_without_opening_it() {
        let root = tempfile::tempdir().unwrap();
        let db = root.path().join("brain.lbug");
        let alias = root.path().join("alias.lbug");
        old_graph(&db);
        std::os::unix::fs::symlink(&db, &alias).unwrap();
        let lease = crate::write_lease::acquire_existing_db_write_lease(&db).unwrap();
        assert_eq!(read_storage_version(&alias, &lease).unwrap(), Some(49));
        assert!(matches!(
            prepare(&alias, &lease, true, |_| Ok(u64::MAX)).unwrap(),
            SnapshotOutcome::Created { .. }
        ));
    }

    #[test]
    fn snapshot_refuses_a_sidecar_hardlinked_to_the_database() {
        let root = tempfile::tempdir().unwrap();
        let db = root.path().join("brain.lbug");
        old_graph(&db);
        fs::hard_link(&db, suffix(&db, ".wal")).unwrap();
        let lease = crate::write_lease::acquire_existing_db_write_lease(&db).unwrap();
        let error = prepare(&db, &lease, true, |_| Ok(u64::MAX)).unwrap_err();
        assert!(error.to_string().contains("aliases the database"));
        assert!(!snapshot_path(&db, TARGET_FORMAT).exists());
    }

    #[test]
    fn snapshot_copies_database_wal_and_only_rollback_files_once() {
        let root = tempfile::tempdir().unwrap();
        let db = root.path().join("brain.lbug");
        let original = old_graph(&db);
        fs::write(suffix(&db, ".wal"), b"committed WAL").unwrap();
        fs::write(suffix(&db, ".engine-format"), b"zero-extend-v1\n").unwrap();
        fs::write(suffix(&db, ".pinned.tmp"), [2]).unwrap();
        fs::write(suffix(&db, ".checkpoint.apply.lock"), b"excluded").unwrap();
        fs::write(suffix(&db, ".extensions.json"), b"excluded").unwrap();
        let lease = crate::write_lease::acquire_existing_db_write_lease(&db).unwrap();
        let result = prepare(&db, &lease, true, |_| Ok(u64::MAX)).unwrap();
        let SnapshotOutcome::Created { path, bytes } = result else {
            panic!("{result:?}")
        };
        assert_eq!(fs::read(path.join("brain.lbug")).unwrap(), original);
        assert_eq!(
            fs::read(path.join("brain.lbug.wal")).unwrap(),
            b"committed WAL"
        );
        assert_eq!(fs::read(path.join("brain.lbug.pinned.tmp")).unwrap(), [2]);
        assert!(!path.join("brain.lbug.checkpoint.apply.lock").exists());
        assert!(!path.join("brain.lbug.extensions.json").exists());
        assert_eq!(bytes, 8192 + 13 + 15 + 1);
        assert!(matches!(
            prepare(&db, &lease, true, |_| Ok(u64::MAX)).unwrap(),
            SnapshotOutcome::Existing { .. }
        ));
        fs::write(path.join("brain.lbug.wal"), b"changed").unwrap();
        assert!(prepare(&db, &lease, true, |_| Ok(u64::MAX)).is_err());
    }

    #[test]
    fn existing_snapshot_remains_visible_after_upgrade_without_opening_database() {
        use std::os::unix::fs::FileExt;
        let root = tempfile::tempdir().unwrap();
        let db = root.path().join("brain.lbug");
        old_graph(&db);
        let lease = crate::write_lease::acquire_existing_db_write_lease(&db).unwrap();
        assert!(matches!(
            prepare(&db, &lease, true, |_| Ok(u64::MAX)).unwrap(),
            SnapshotOutcome::Created { .. }
        ));
        lease
            .checked_database_file(&db)
            .unwrap()
            .write_all_at(&TARGET_FORMAT.to_le_bytes(), 4)
            .unwrap();
        assert_eq!(
            read_storage_version(&db, &lease).unwrap(),
            Some(TARGET_FORMAT)
        );
        assert!(matches!(
            existing_snapshot_info(&db),
            SnapshotOutcome::Existing { .. }
        ));
        fs::remove_file(snapshot_path(&db, TARGET_FORMAT).join("brain.lbug")).unwrap();
        assert!(matches!(
            existing_snapshot_info(&db),
            SnapshotOutcome::Skipped { .. }
        ));
    }

    #[test]
    fn format_55_snapshot_preserves_the_previous_snapshot() {
        use std::os::unix::fs::FileExt;
        let root = tempfile::tempdir().unwrap();
        let db = root.path().join("brain.lbug");
        let format_49 = old_graph(&db);
        let lease = crate::write_lease::acquire_existing_db_write_lease(&db).unwrap();
        let SnapshotOutcome::Created { path: current, .. } =
            prepare(&db, &lease, true, |_| Ok(u64::MAX)).unwrap()
        else {
            panic!("expected a snapshot");
        };
        let previous = snapshot_path(&db, 53);
        fs::rename(&current, &previous).unwrap();
        lease
            .checked_database_file(&db)
            .unwrap()
            .write_all_at(&53u64.to_le_bytes(), 4)
            .unwrap();
        assert!(matches!(
            prepare(&db, &lease, false, |_| Ok(u64::MAX)).unwrap(),
            SnapshotOutcome::Skipped { .. }
        ));
        assert!(matches!(
            existing_snapshot_info(&db),
            SnapshotOutcome::NotNeeded
        ));

        let SnapshotOutcome::Created { path, .. } =
            prepare(&db, &lease, true, |_| Ok(u64::MAX)).unwrap()
        else {
            panic!("expected the format-55 snapshot");
        };
        assert_eq!(path, current);
        let mut format_53 = format_49.clone();
        format_53[4..12].copy_from_slice(&53u64.to_le_bytes());
        assert_eq!(fs::read(current.join("brain.lbug")).unwrap(), format_53);
        assert_eq!(fs::read(previous.join("brain.lbug")).unwrap(), format_49);
        assert!(matches!(
            existing_snapshot_info(&db),
            SnapshotOutcome::Existing { path, .. } if path == current
        ));
    }

    #[test]
    fn snapshot_refuses_foreign_incomplete_and_insufficient_space() {
        let root = tempfile::tempdir().unwrap();
        let db = root.path().join("brain.lbug");
        old_graph(&db);
        let lease = crate::write_lease::acquire_existing_db_write_lease(&db).unwrap();
        assert!(prepare(&db, &lease, true, |_| Ok(0)).is_err());
        assert!(!snapshot_path(&db, TARGET_FORMAT).exists());
        assert!(matches!(
            prepare(&db, &lease, false, |_| Ok(u64::MAX)).unwrap(),
            SnapshotOutcome::Skipped { .. }
        ));
        let path = snapshot_path(&db, TARGET_FORMAT);
        fs::create_dir(&path).unwrap();
        assert!(prepare(&db, &lease, true, |_| Ok(u64::MAX)).is_err());
        fs::remove_dir(&path).unwrap();
        let SnapshotOutcome::Created { .. } = prepare(&db, &lease, true, |_| Ok(u64::MAX)).unwrap()
        else {
            panic!()
        };
        drop(lease);
        fs::rename(&db, root.path().join("old.lbug")).unwrap();
        old_graph(&db);
        let lease = crate::write_lease::acquire_existing_db_write_lease(&db).unwrap();
        assert!(prepare(&db, &lease, true, |_| Ok(u64::MAX)).is_err());
    }

    #[test]
    fn publication_slot_snapshot_is_outside_collectible_root() {
        let root = tempfile::tempdir().unwrap();
        let slot = root.path().join("brain.lbug.publications/slots/abc");
        fs::create_dir_all(&slot).unwrap();
        let db = slot.join("graph.lbug");
        old_graph(&db);
        let lease = crate::write_lease::acquire_existing_db_write_lease(&db).unwrap();
        let SnapshotOutcome::Created { path, .. } =
            prepare(&db, &lease, true, |_| Ok(u64::MAX)).unwrap()
        else {
            panic!()
        };
        assert_eq!(
            path,
            root.path()
                .canonicalize()
                .unwrap()
                .join("brain.lbug.pre-format-55")
        );
        assert!(path.join("graph.lbug").exists());
    }

    #[test]
    fn header_ignores_fresh_and_current_files() {
        let root = tempfile::tempdir().unwrap();
        let db = root.path().join("brain.lbug");
        fs::write(&db, b"LBUG").unwrap();
        let lease = crate::write_lease::acquire_existing_db_write_lease(&db).unwrap();
        assert!(matches!(
            prepare(&db, &lease, true, |_| Ok(0)).unwrap(),
            SnapshotOutcome::NotNeeded
        ));
        drop(lease);
        let mut current = old_graph(&db);
        current[4..12].copy_from_slice(&TARGET_FORMAT.to_le_bytes());
        fs::write(&db, current).unwrap();
        let lease = crate::write_lease::acquire_existing_db_write_lease(&db).unwrap();
        assert!(matches!(
            prepare(&db, &lease, true, |_| Ok(0)).unwrap(),
            SnapshotOutcome::NotNeeded
        ));
    }
}
