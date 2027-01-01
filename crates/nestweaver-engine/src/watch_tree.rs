//! Filesystem subscription for a whole tree that survives unreadable
//! subdirectories (nw-651 / nw-664 on Linux).
//!
//! Both watchers subscribe with `watch(root, RecursiveMode::Recursive)`. On
//! macOS that is ONE FSEvents stream on the root, so an unreadable
//! subdirectory costs nothing. On Linux, notify's inotify backend walks the
//! tree and adds one watch per directory, and what it does with a directory
//! it cannot watch (EACCES) depends on the notify version:
//!
//! - notify 8 failed the WHOLE `watch` call on the first such directory, so a
//!   repo or vault holding a single `chmod 000` directory silently lost every
//!   live update unless the caller worked around it.
//! - notify 9 (this crate's version) completes the call and reports each
//!   directory it could not watch to the event handler as an `Err` carrying
//!   the directory in `Error::paths` (`ErrorKind::Io`; a symlink loop is a
//!   `Generic` error, a directory that vanished mid-walk is skipped silently).
//!   Only the watch limit, or a failure of the root itself, still fails the
//!   call. The same reports follow when a directory is created later and its
//!   walk meets an unreadable subdirectory. inotify adds watches only when a
//!   directory is created or moved in, never when its permissions change, so
//!   a directory that becomes readable again stays unwatched until someone
//!   watches it again.
//!
//! The watchers therefore work in three steps:
//!
//! 1. [`TreeWatch::start`] subscribes recursively. On macOS and on every
//!    healthy tree that is all there is.
//! 2. Directories notify reports to the handler are recorded as unwatchable
//!    ([`TreeWatch::absorb_errors`], and [`TreeWatch::absorb_startup_errors`]
//!    for what was reported while `watch` ran). The watcher discloses them
//!    from [`TreeWatch::unwatchable`]. An error that names no directory below
//!    the root is only logged. A watcher must never drop the paths it has
//!    already collected because an error arrived (see
//!    `receive_debounced_paths`).
//! 3. Recovery: the parent's watch reports a chmod or chown of an unwatchable
//!    directory as a metadata event (`Modify(Metadata(Any))` on inotify) on
//!    that directory, which the watchers queue.
//!    [`TreeWatch::adopt_new_dirs`] sees the path in a batch, watches it
//!    again (the retry notify documents for a repeated `watch`), clears the
//!    record and returns the files already inside it, which may have been
//!    written before the watch existed. An idle watcher also retries a
//!    bounded subset of recorded directories in case no event was delivered.
//!
//! The piecewise strategy below remains for a `watch` that still fails about
//! a directory below the root (notify 8 behaviour, and the macOS test seam
//! that emulates it). Only then does [`TreeWatch::start`] drop the partial
//! registration and watch the tree piecewise: every directory whose subtree
//! can be watched recursively gets one recursive watch; a directory with an
//! unwatchable directory somewhere beneath it gets a NON-recursive watch and
//! its children are handled the same way; the unwatchable directories are
//! skipped and recorded. A failure about the root itself (or of any other
//! kind, e.g. the inotify watch limit) still fails startup.
//!
//! A non-recursive watch does not pick up directories created beneath it, so
//! the watcher hands every batch to [`TreeWatch::adopt_new_dirs`], which
//! watches such a directory and returns the files already inside it.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use notify::{RecursiveMode, Watcher};

use crate::watcher::RawWatchResult;

/// A notify watcher subscribed to one tree, plus what the piecewise fallback
/// could not watch.
pub(crate) struct TreeWatch<W: Watcher> {
    inner: W,
    root: PathBuf,
    /// Directories watched NON-recursively because something beneath them is
    /// unwatchable. Empty unless the fallback ran.
    shallow: HashSet<PathBuf>,
    /// Directories watched recursively by the fallback (or adopted since).
    recursive: HashSet<PathBuf>,
    /// Directories that could not be watched, with the error, sorted.
    unwatchable: Vec<(PathBuf, String)>,
    next_retry: Instant,
    retry_cursor: Option<PathBuf>,
    /// Test seam: make every RECURSIVE watch fail the way inotify does when
    /// the subtree holds an unreadable directory — FSEvents (macOS) never
    /// fails that way, so without this the fallback is untestable there.
    #[cfg(test)]
    emulate_inotify: bool,
}

const RETRY_INTERVAL: Duration = Duration::from_secs(2);
const RETRY_DIRECTORIES_PER_TICK: usize = 8;

pub(crate) const WATCH_LIMIT_DETAIL: &str = "inotify watch limit reached; edits under new directories may not be seen live; raise fs.inotify.max_user_watches and restart the watcher";

/// Whether `error` is about a directory strictly below `dir`: a subdirectory
/// the recursive walk could not watch (or that vanished mid-walk).
fn is_about_subpath(error: &notify::Error, dir: &Path) -> bool {
    matches!(
        error.kind,
        notify::ErrorKind::Io(_) | notify::ErrorKind::PathNotFound
    ) && !error.paths.is_empty()
        && error
            .paths
            .iter()
            .all(|path| path != dir && path.starts_with(dir))
}

/// Whether `error` is about `dir` itself being unwatchable.
fn is_about_itself(error: &notify::Error, dir: &Path) -> bool {
    matches!(
        error.kind,
        notify::ErrorKind::Io(_) | notify::ErrorKind::PathNotFound
    ) && error.paths.iter().any(|path| path == dir)
}

/// The error text for a disclosure row: the OS error alone, since the row
/// already names the directory.
fn error_detail(error: &notify::Error) -> String {
    match &error.kind {
        notify::ErrorKind::Io(io) => io.to_string(),
        _ => error.to_string(),
    }
}

/// Whether `error` is a not-found. notify's inotify backend reports a path
/// that vanished mid-walk as `PathNotFound` WITHOUT naming it.
fn is_not_found(error: &notify::Error) -> bool {
    match &error.kind {
        notify::ErrorKind::PathNotFound => true,
        notify::ErrorKind::Io(io) => io.kind() == std::io::ErrorKind::NotFound,
        _ => false,
    }
}

/// Whether `dir` itself was removed while being watched.
fn vanished(error: &notify::Error, dir: &Path) -> bool {
    is_not_found(error)
        && std::fs::symlink_metadata(dir).is_err_and(|error| directory_absent(&error))
}

/// Whether the failure is below `dir`: named there, or an unnamed
/// not-found while `dir` itself still exists (a child removed mid-walk).
fn failed_below(error: &notify::Error, dir: &Path) -> bool {
    is_about_subpath(error, dir) || (is_not_found(error) && error.paths.is_empty() && dir.exists())
}

/// Child directories of `dir`, not following symlinks (a recursive watch of
/// a readable child still follows them, as notify always has).
fn child_dirs(dir: &Path) -> std::io::Result<Vec<PathBuf>> {
    let mut dirs = Vec::new();
    for entry in std::fs::read_dir(dir)?.flatten() {
        if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            dirs.push(entry.path());
        }
    }
    dirs.sort();
    Ok(dirs)
}

/// Report only definitive absence. Lack of search permission or a transient
/// device error says nothing about whether the directory still exists.
fn directory_absent(error: &std::io::Error) -> bool {
    matches!(
        error.kind(),
        std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
    )
}

/// Every regular file under `dir` that can be listed.
fn files_under(dir: &Path, stop: Option<&AtomicBool>) -> Vec<PathBuf> {
    let mut files = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(dir) = stack.pop() {
        if stop.is_some_and(|flag| flag.load(Ordering::Acquire)) {
            break;
        }
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            if stop.is_some_and(|flag| flag.load(Ordering::Acquire)) {
                return files;
            }
            match entry.file_type() {
                Ok(kind) if kind.is_dir() => stack.push(entry.path()),
                Ok(kind) if kind.is_file() => files.push(entry.path()),
                _ => {}
            }
        }
    }
    files.sort();
    files
}

/// The first directory at or below `dir` that cannot be listed, as inotify
/// would meet it (test seam only).
#[cfg(test)]
fn first_unlistable_dir(dir: &Path) -> Option<PathBuf> {
    let mut stack = vec![dir.to_path_buf()];
    while let Some(dir) = stack.pop() {
        match child_dirs(&dir) {
            Ok(children) => stack.extend(children.into_iter().rev()),
            Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
                return Some(dir);
            }
            Err(_) => {}
        }
    }
    None
}

impl<W: Watcher> TreeWatch<W> {
    /// Subscribe `inner` to `root` recursively, falling back to the piecewise
    /// strategy (module docs) when only directories below the root are
    /// unwatchable.
    pub(crate) fn start(inner: W, root: &Path) -> Result<Self, notify::Error> {
        Self::unsubscribed(inner, root).subscribe()
    }

    /// [`Self::start`] with the inotify-emulating test seam switched on.
    #[cfg(test)]
    pub(crate) fn start_emulating_inotify(inner: W, root: &Path) -> Result<Self, notify::Error> {
        let mut tree = Self::unsubscribed(inner, root);
        tree.emulate_inotify = true;
        tree.subscribe()
    }

    fn unsubscribed(inner: W, root: &Path) -> Self {
        Self {
            inner,
            root: root.to_path_buf(),
            shallow: HashSet::new(),
            recursive: HashSet::new(),
            unwatchable: Vec::new(),
            next_retry: Instant::now() + RETRY_INTERVAL,
            retry_cursor: None,
            #[cfg(test)]
            emulate_inotify: false,
        }
    }

    fn subscribe(self) -> Result<Self, notify::Error> {
        let root = self.root.clone();
        let root = root.as_path();
        let mut tree = self;
        let error = match tree.watch(root, RecursiveMode::Recursive) {
            Ok(()) => return Ok(tree),
            Err(error) if failed_below(&error, root) => error,
            Err(error) => return Err(error),
        };
        tracing::warn!(
            root = %root.display(),
            %error,
            "recursive watch failed below the root; watching every readable \
             directory individually and disclosing the rest"
        );
        tree.watch_piecewise(root.to_path_buf(), Some(error))?;
        Ok(tree)
    }

    /// Directories the subscription could not cover (absolute, with the
    /// error). Empty on every healthy tree and on macOS.
    pub(crate) fn unwatchable(&self) -> &[(PathBuf, String)] {
        &self.unwatchable
    }

    /// Record a directory notify reported to the event handler as one it
    /// could not watch. Only an I/O failure that names directories strictly
    /// below the root counts; anything else (a loop, the root itself, a
    /// vanished path) is left to the caller. Returns whether it was recorded.
    pub(crate) fn record_watch_error(&mut self, error: &notify::Error) -> bool {
        if !matches!(
            error.kind,
            notify::ErrorKind::Io(_) | notify::ErrorKind::MaxFilesWatch
        ) || is_not_found(error)
            || error.paths.is_empty()
            || !error.paths.iter().all(|path| path.starts_with(&self.root))
        {
            return false;
        }
        let detail = if matches!(error.kind, notify::ErrorKind::MaxFilesWatch) {
            WATCH_LIMIT_DETAIL.to_string()
        } else {
            error_detail(error)
        };
        for path in &error.paths {
            if let Some((_, previous)) = self.unwatchable.iter_mut().find(|(dir, _)| dir == path) {
                if detail == WATCH_LIMIT_DETAIL {
                    *previous = detail.clone();
                }
            } else {
                self.unwatchable.push((path.clone(), detail.clone()));
            }
        }
        self.unwatchable.sort();
        true
    }

    /// [`Self::record_watch_error`] for every error a watcher received; the
    /// ones it does not record are logged. The caller re-reads
    /// [`Self::unwatchable`] afterwards.
    pub(crate) fn absorb_errors(&mut self, errors: &[notify::Error]) {
        for error in errors {
            if self.record_watch_error(error) {
                tracing::debug!(%error, "recorded a directory notify could not watch");
            } else {
                tracing::warn!("notify error: {error}");
            }
        }
    }

    /// Absorb the errors notify reported WHILE `watch` ran (they are already
    /// queued when it returns), so the watcher can disclose them at startup.
    /// The paths queued so far are put back on `requeue`, a sender of the
    /// same channel, for the watcher to replay as it always did.
    pub(crate) fn absorb_startup_errors(
        &mut self,
        rx: &std::sync::mpsc::Receiver<RawWatchResult>,
        requeue: &std::sync::mpsc::Sender<RawWatchResult>,
    ) {
        let mut errors = Vec::new();
        let mut queued = Vec::new();
        while let Ok(item) = rx.try_recv() {
            match item {
                Ok(paths) => queued.push(paths),
                Err(error) => errors.push(error),
            }
        }
        for paths in queued {
            let _ = requeue.send(Ok(paths));
        }
        self.absorb_errors(&errors);
    }

    /// Watch again every recorded-unwatchable directory named in `batch`
    /// whose permissions may have changed, and forget one that is gone. A
    /// directory under a non-recursively watched one is left to the
    /// piecewise branch of [`Self::adopt_new_dirs`]. Returns the files
    /// already inside every directory that is watchable again.
    fn retry_unwatchable(&mut self, batch: &[PathBuf], stop: Option<&AtomicBool>) -> Vec<PathBuf> {
        let mut candidates: Vec<PathBuf> = batch
            .iter()
            .filter(|path| self.unwatchable.iter().any(|(dir, _)| dir == *path))
            .filter(|path| {
                self.unwatchable
                    .iter()
                    .any(|(dir, detail)| dir == *path && detail == WATCH_LIMIT_DETAIL)
                    || !path
                        .parent()
                        .is_some_and(|parent| self.shallow.contains(parent))
            })
            .cloned()
            .collect();
        candidates.sort();
        candidates.dedup();
        let mut found = Vec::new();
        let mut root_watch_recovered = None;
        for path in candidates {
            if stop.is_some_and(|flag| flag.load(Ordering::Acquire)) {
                break;
            }
            let limit = self
                .unwatchable
                .iter()
                .any(|(dir, detail)| dir == &path && detail == WATCH_LIMIT_DETAIL);
            let is_directory = match std::fs::symlink_metadata(&path) {
                Ok(meta) => meta.is_dir(),
                Err(error) if directory_absent(&error) => false,
                Err(_) => continue,
            };
            if !is_directory {
                self.forget(&path);
            } else if self.watch(&path, RecursiveMode::Recursive).is_err() {
                continue;
            }
            if limit
                && !*root_watch_recovered.get_or_insert_with(|| {
                    self.watch(&self.root.clone(), RecursiveMode::Recursive)
                        .is_ok()
                })
            {
                continue;
            }
            self.unwatchable.retain(|(dir, _)| dir != &path);
            if is_directory {
                self.recursive.insert(path.clone());
                tracing::info!(dir = %path.display(), "directory is watchable again");
                found.extend(files_under(&path, stop));
            }
        }
        found
    }

    fn watch(&mut self, path: &Path, mode: RecursiveMode) -> Result<(), notify::Error> {
        #[cfg(test)]
        if self.emulate_inotify
            && mode == RecursiveMode::Recursive
            && let Some(unreadable) = first_unlistable_dir(path)
        {
            return Err(notify::Error::io(std::io::Error::from(
                std::io::ErrorKind::PermissionDenied,
            ))
            .add_path(unreadable));
        }
        self.inner.watch(path, mode)
    }

    /// Watch `start`'s subtree: recursively where possible, non-recursively
    /// on the way down to anything that cannot be, skipping what cannot be
    /// watched at all. `first` is the recursive watch of `start` that already
    /// failed, if the caller has one (no second walk of the whole tree).
    ///
    /// Fails for the root itself and for any error that names no directory
    /// below the one being watched (the inotify watch limit, say): those are
    /// not an unreadable subdirectory, so they are never skipped over. A
    /// directory that vanished mid-walk is neither watched nor recorded.
    fn watch_piecewise(
        &mut self,
        start: PathBuf,
        mut first: Option<notify::Error>,
    ) -> Result<(), notify::Error> {
        let mut stack = vec![start];
        while let Some(dir) = stack.pop() {
            let attempt = match first.take() {
                Some(error) => Err(error),
                None => self.watch(&dir, RecursiveMode::Recursive),
            };
            let error = match attempt {
                Ok(()) => {
                    self.recursive.insert(dir);
                    continue;
                }
                Err(error) => error,
            };
            let is_root = dir == self.root;
            if !is_root && vanished(&error, &dir) {
                let _ = self.inner.unwatch(&dir);
                continue;
            }
            if !is_root && is_about_itself(&error, &dir) {
                self.unwatchable.push((dir, error_detail(&error)));
                continue;
            }
            // inotify leaves what it reached before the error registered as
            // recursive; drop it so the watches below own this subtree. Also
            // done before propagating, so a failure leaves nothing half-set.
            let _ = self.inner.unwatch(&dir);
            if !failed_below(&error, &dir) {
                return Err(error);
            }
            if let Err(error) = self.watch(&dir, RecursiveMode::NonRecursive) {
                if is_root || !(is_about_itself(&error, &dir) || vanished(&error, &dir)) {
                    return Err(error);
                }
                if !vanished(&error, &dir) {
                    self.unwatchable.push((dir, error_detail(&error)));
                }
                continue;
            }
            match child_dirs(&dir) {
                Ok(children) => stack.extend(children.into_iter().rev()),
                Err(error) if is_root => return Err(notify::Error::io(error).add_path(dir)),
                Err(error) => {
                    let _ = self.inner.unwatch(&dir);
                    if error.kind() != std::io::ErrorKind::NotFound {
                        self.unwatchable.push((dir, error.to_string()));
                    }
                    continue;
                }
            }
            self.shallow.insert(dir);
        }
        self.unwatchable.sort();
        self.unwatchable.dedup_by(|a, b| a.0 == b.0);
        Ok(())
    }

    /// After the fallback, a directory under a NON-recursively watched one is
    /// watched by nothing but this: its parent's watch does not add it. For
    /// EVERY directory path in `batch` whose parent is such a one — created,
    /// re-created (deleted and made again, or renamed away and back, within
    /// one debounce window: notify drops the old watch, and the bookkeeping
    /// here cannot tell), or an unwatchable one whose permissions changed —
    /// the bookkeeping is dropped and the subtree watched again (adding a
    /// watch that exists is harmless), and the files already inside are
    /// returned for the caller to process with the batch (they may predate
    /// the watch). A directory that is gone is forgotten.
    /// Unwatchable directories reported by notify (not the fallback) are
    /// retried the same way: see [`Self::retry_unwatchable`].
    pub(crate) fn adopt_new_dirs(&mut self, batch: &[PathBuf]) -> Vec<PathBuf> {
        self.adopt_new_dirs_cancellable(batch, None)
    }

    /// Revisit a rotating subset of known failures when no change event has
    /// named them. Healthy trees incur no metadata probes on the idle tick.
    pub(crate) fn retry_unwatchable_on_idle(
        &mut self,
        now: Instant,
        stop: &AtomicBool,
    ) -> Vec<PathBuf> {
        if self.unwatchable.is_empty() || now < self.next_retry || stop.load(Ordering::Acquire) {
            return Vec::new();
        }
        self.next_retry = now + RETRY_INTERVAL;
        let start = self.retry_cursor.as_ref().map_or(0, |cursor| {
            self.unwatchable.partition_point(|(path, _)| path <= cursor)
        });
        let candidates: Vec<_> = self
            .unwatchable
            .iter()
            .cycle()
            .skip(start)
            .take(self.unwatchable.len().min(RETRY_DIRECTORIES_PER_TICK))
            .map(|(path, _)| path.clone())
            .collect();
        self.retry_cursor = candidates.last().cloned();
        self.adopt_new_dirs_cancellable(&candidates, Some(stop))
    }

    fn adopt_new_dirs_cancellable(
        &mut self,
        batch: &[PathBuf],
        stop: Option<&AtomicBool>,
    ) -> Vec<PathBuf> {
        let mut found = self.retry_unwatchable(batch, stop);
        if self.shallow.is_empty() {
            found.sort();
            found.dedup();
            return found;
        }
        let mut paths: Vec<&PathBuf> = batch.iter().collect();
        paths.sort();
        paths.dedup();
        for path in paths {
            if stop.is_some_and(|flag| flag.load(Ordering::Acquire)) {
                break;
            }
            if !path
                .parent()
                .is_some_and(|parent| self.shallow.contains(parent))
            {
                continue;
            }
            match std::fs::symlink_metadata(path) {
                Ok(meta) if meta.is_dir() => {}
                Ok(_) => {
                    self.forget(path);
                    continue;
                }
                Err(error) => {
                    if directory_absent(&error) {
                        self.forget(path);
                    }
                    continue;
                }
            }
            let was_unwatchable = self.unwatchable.iter().any(|(dir, _)| dir == path);
            self.forget(path);
            if let Err(error) = self.watch_piecewise(path.clone(), None) {
                self.unwatchable.push((path.clone(), error_detail(&error)));
                self.unwatchable.sort();
            }
            for (dir, error) in self
                .unwatchable
                .iter()
                .filter(|(dir, _)| dir.starts_with(path))
            {
                tracing::warn!(
                    dir = %dir.display(),
                    %error,
                    "directory cannot be watched; edits beneath it are not seen live"
                );
            }
            if was_unwatchable && !self.unwatchable.iter().any(|(dir, _)| dir == path) {
                tracing::info!(dir = %path.display(), "directory is watchable again");
            }
            found.extend(files_under(path, stop));
        }
        found.sort();
        found.dedup();
        found
    }

    /// Whether the backend is inotify, which watches a directory only after
    /// it has seen the directory created (so a file written into it first
    /// produces no event).
    pub(crate) fn is_inotify(&self) -> bool {
        W::kind() == notify::WatcherKind::Inotify
    }

    /// Drop the bookkeeping for a removed directory and everything under it.
    fn forget(&mut self, path: &Path) {
        self.recursive.retain(|dir| !dir.starts_with(path));
        self.shallow.retain(|dir| !dir.starts_with(path));
        self.unwatchable
            .retain(|(dir, detail)| detail == WATCH_LIMIT_DETAIL || !dir.starts_with(path));
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    type FailFn = Box<dyn FnMut(&Path, RecursiveMode) -> Option<notify::Error>>;

    /// Records every watch/unwatch call; `fail` can refuse a watch.
    #[derive(Default)]
    struct Recorder {
        calls: Vec<(PathBuf, RecursiveMode)>,
        unwatched: Vec<PathBuf>,
        fail: Option<FailFn>,
    }

    impl Watcher for Recorder {
        fn new<F: notify::EventHandler>(_: F, _: notify::Config) -> notify::Result<Self> {
            Ok(Self::default())
        }
        fn watch(&mut self, path: &Path, mode: RecursiveMode) -> notify::Result<()> {
            self.calls.push((path.to_path_buf(), mode));
            match self.fail.as_mut().and_then(|fail| fail(path, mode)) {
                Some(error) => Err(error),
                None => Ok(()),
            }
        }
        fn unwatch(&mut self, path: &Path) -> notify::Result<()> {
            self.unwatched.push(path.to_path_buf());
            Ok(())
        }
        fn kind() -> notify::WatcherKind {
            notify::WatcherKind::NullWatcher
        }
    }

    fn running_as_root() -> bool {
        // SAFETY: `geteuid` takes no arguments, touches no memory and cannot fail.
        unsafe { libc::geteuid() == 0 }
    }

    /// The piecewise plan: the root and the chain down to the unreadable
    /// directory are shallow, every clean sibling subtree is ONE recursive
    /// watch, and the unreadable directory is skipped and reported.
    #[test]
    fn piecewise_watch_skips_only_the_unreadable_directory() {
        if running_as_root() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        for sub in ["src/deep", "a/locked", "a/ok", "b"] {
            std::fs::create_dir_all(root.join(sub)).unwrap();
        }
        let locked = root.join("a/locked");
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
        let tree = TreeWatch::start_emulating_inotify(Recorder::default(), &root);
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();
        let tree = tree.unwrap();
        let unwatchable: Vec<_> = tree.unwatchable().iter().map(|(p, _)| p.clone()).collect();
        assert_eq!(unwatchable, vec![locked]);
        let mut shallow: Vec<_> = tree.shallow.iter().cloned().collect();
        shallow.sort();
        assert_eq!(shallow, vec![root.clone(), root.join("a")]);
        let mut recursive: Vec<_> = tree.recursive.iter().cloned().collect();
        recursive.sort();
        assert_eq!(
            recursive,
            vec![root.join("a/ok"), root.join("b"), root.join("src")]
        );
    }

    /// Counterweight: a healthy tree keeps the single recursive root watch.
    #[test]
    fn a_readable_tree_is_one_recursive_watch() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        std::fs::create_dir_all(root.join("src/deep")).unwrap();
        let tree = TreeWatch::start_emulating_inotify(Recorder::default(), &root).unwrap();
        assert_eq!(
            tree.inner.calls,
            vec![(root.clone(), RecursiveMode::Recursive)]
        );
        assert!(tree.unwatchable().is_empty());
    }

    /// Counterweight: an unreadable ROOT still fails startup.
    #[test]
    fn an_unreadable_root_still_fails() {
        if running_as_root() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("root");
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o000)).unwrap();
        let started = TreeWatch::start_emulating_inotify(Recorder::default(), &root);
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(started.is_err(), "an unreadable root must fail as before");
    }

    /// notify 9 reports a directory it could not watch to the handler. Only
    /// an I/O error naming directories strictly below the root is recorded.
    #[test]
    fn handler_reported_errors_below_the_root_are_recorded() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let mut tree = TreeWatch::start(Recorder::default(), &root).unwrap();
        let denied =
            || notify::Error::io(std::io::Error::from(std::io::ErrorKind::PermissionDenied));
        assert!(tree.record_watch_error(&denied().add_path(root.join("b/locked"))));
        assert!(tree.record_watch_error(&denied().add_path(root.join("a"))));
        // Again: no duplicate row.
        assert!(tree.record_watch_error(&denied().add_path(root.join("a"))));
        let recorded: Vec<&PathBuf> = tree.unwatchable().iter().map(|(dir, _)| dir).collect();
        assert_eq!(recorded, vec![&root.join("a"), &root.join("b/locked")]);
        assert_eq!(tree.unwatchable()[0].1, "permission denied");
        // The root is also disclosed; outside paths, no path at all,
        // a vanished path, and a non-I/O error (a symlink loop).
        assert!(tree.record_watch_error(&denied().add_path(root.clone())));
        assert!(!tree.record_watch_error(&denied().add_path(PathBuf::from("/elsewhere/x"))));
        assert!(!tree.record_watch_error(&denied()));
        assert!(
            !tree.record_watch_error(&notify::Error::path_not_found().add_path(root.join("c")))
        );
        assert!(!tree.record_watch_error(
            &notify::Error::generic("symbolic link loop").add_path(root.join("d/loop"))
        ));
        assert_eq!(tree.unwatchable().len(), 3);
    }

    #[test]
    fn runtime_watch_limit_is_recorded_and_cleared_only_after_root_rewatch() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let failed = root.join("node_modules/new");
        std::fs::create_dir_all(&failed).unwrap();
        let mut tree = TreeWatch::start(Recorder::default(), &root).unwrap();
        tree.absorb_errors(&[
            notify::Error::new(notify::ErrorKind::MaxFilesWatch).add_path(failed.clone())
        ]);
        assert_eq!(
            tree.unwatchable(),
            &[(failed.clone(), WATCH_LIMIT_DETAIL.to_string())]
        );
        tree.adopt_new_dirs(&[failed]);
        assert!(tree.unwatchable().is_empty());
        assert_eq!(
            tree.inner.calls.last(),
            Some(&(root, RecursiveMode::Recursive))
        );
    }

    /// A recorded directory named in a batch (its permissions changed) is
    /// watched again, its record cleared and its files returned; one that
    /// is gone is forgotten.
    #[test]
    fn a_recorded_directory_is_watched_again_when_named_in_a_batch() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        for sub in ["locked", "gone"] {
            std::fs::create_dir_all(root.join(sub)).unwrap();
        }
        std::fs::write(root.join("locked/note.md"), "x").unwrap();
        let mut tree = TreeWatch::start(Recorder::default(), &root).unwrap();
        for sub in ["locked", "gone"] {
            tree.record_watch_error(
                &notify::Error::io(std::io::Error::from(std::io::ErrorKind::PermissionDenied))
                    .add_path(root.join(sub)),
            );
        }
        std::fs::remove_dir(root.join("gone")).unwrap();
        let found = tree.adopt_new_dirs(&[root.join("locked"), root.join("gone")]);
        assert_eq!(found, vec![root.join("locked/note.md")]);
        assert!(tree.unwatchable().is_empty());
        assert_eq!(
            tree.inner.calls.last(),
            Some(&(root.join("locked"), RecursiveMode::Recursive))
        );
        // A batch that does not name a recorded directory does nothing.
        tree.record_watch_error(
            &notify::Error::io(std::io::Error::from(std::io::ErrorKind::PermissionDenied))
                .add_path(root.join("other")),
        );
        let calls = tree.inner.calls.len();
        assert!(tree.adopt_new_dirs(&[root.join("elsewhere.md")]).is_empty());
        assert_eq!(tree.inner.calls.len(), calls);
        assert_eq!(tree.unwatchable().len(), 1);
    }

    #[test]
    fn idle_retry_replays_only_recovered_directories_and_retires_absent_rows() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let recovered = root.join("recovered");
        let regular_file = root.join("regular-file");
        let missing_parent = root.join("missing/child");
        let blocked = root.join("still-blocked");
        std::fs::create_dir(&recovered).unwrap();
        std::fs::create_dir(&blocked).unwrap();
        std::fs::write(&regular_file, "replaced directory").unwrap();
        let note = recovered.join("note.md");
        std::fs::write(&note, "already present").unwrap();

        let retry_error = |path: &Path| {
            notify::Error::io(std::io::Error::from(std::io::ErrorKind::PermissionDenied))
                .add_path(path.to_path_buf())
        };
        let recorder = Recorder {
            fail: Some(Box::new({
                let blocked = blocked.clone();
                move |path, _| (path == blocked).then(|| retry_error(path))
            })),
            ..Recorder::default()
        };
        let mut tree = TreeWatch::start(recorder, &root).unwrap();
        for path in [&recovered, &regular_file, &missing_parent, &blocked] {
            assert!(tree.record_watch_error(&retry_error(path)));
        }
        let stop = AtomicBool::new(true);
        let now = tree.next_retry;
        assert!(tree.retry_unwatchable_on_idle(now, &stop).is_empty());
        assert_eq!(tree.unwatchable().len(), 4);

        stop.store(false, Ordering::Release);
        assert_eq!(tree.retry_unwatchable_on_idle(now, &stop), vec![note]);
        assert_eq!(tree.unwatchable().len(), 1);
        assert_eq!(tree.unwatchable()[0].0, blocked);
        let calls = tree.inner.calls.len();
        assert!(tree.retry_unwatchable_on_idle(now, &stop).is_empty());
        assert_eq!(
            tree.inner.calls.len(),
            calls,
            "cadence bounds failed probes"
        );
        assert!(
            tree.retry_unwatchable_on_idle(now + RETRY_INTERVAL, &stop)
                .is_empty(),
            "a recovered file enters replay once"
        );
    }

    #[test]
    fn idle_retry_rotates_past_persistent_failures() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let recorder = Recorder {
            fail: Some(Box::new(|path, _| {
                path.file_name()
                    .filter(|name| name.to_string_lossy().starts_with("blocked-"))
                    .map(|_| {
                        notify::Error::io(std::io::Error::from(
                            std::io::ErrorKind::PermissionDenied,
                        ))
                        .add_path(path.to_path_buf())
                    })
            })),
            ..Recorder::default()
        };
        let mut tree = TreeWatch::start(recorder, &root).unwrap();
        for suffix in 0..RETRY_DIRECTORIES_PER_TICK {
            let blocked = root.join(format!("blocked-{suffix}"));
            std::fs::create_dir(&blocked).unwrap();
            tree.unwatchable.push((blocked, "permission denied".into()));
        }
        let recovered = root.join("recovered");
        std::fs::create_dir(&recovered).unwrap();
        let note = recovered.join("note.md");
        std::fs::write(&note, "already present").unwrap();
        tree.unwatchable
            .push((recovered, "permission denied".into()));
        let stop = AtomicBool::new(false);
        let now = tree.next_retry;
        assert!(tree.retry_unwatchable_on_idle(now, &stop).is_empty());
        assert_eq!(tree.inner.calls.len(), RETRY_DIRECTORIES_PER_TICK + 1);
        assert_eq!(
            tree.retry_unwatchable_on_idle(now + RETRY_INTERVAL, &stop),
            vec![note]
        );
    }

    /// A directory created under a shallow one is adopted with its files.
    #[test]
    fn a_new_directory_under_a_shallow_one_is_adopted() {
        if running_as_root() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        std::fs::create_dir_all(root.join("locked")).unwrap();
        let locked = root.join("locked");
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
        let tree = TreeWatch::start_emulating_inotify(Recorder::default(), &root);
        let mut tree = match tree {
            Ok(tree) => tree,
            Err(error) => {
                std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();
                panic!("{error}");
            }
        };
        std::fs::create_dir_all(root.join("fresh/inner")).unwrap();
        std::fs::write(root.join("fresh/inner/x.md"), "x").unwrap();
        let found = tree.adopt_new_dirs(&[root.join("fresh"), root.join("fresh/inner/x.md")]);
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(found, vec![root.join("fresh/inner/x.md")]);
        assert!(tree.recursive.contains(&root.join("fresh")));
        // Re-adopting is deliberate (a directory re-created in one batch
        // looks the same): it watches again and re-reports the files.
        assert_eq!(
            tree.adopt_new_dirs(&[root.join("fresh")]),
            vec![root.join("fresh/inner/x.md")]
        );
    }

    /// Start the fallback over `root` (whose `locked` child is unreadable),
    /// restoring permissions whatever happens.
    fn fallback_tree(root: &Path, recorder: Recorder) -> TreeWatch<Recorder> {
        let locked = root.join("locked");
        std::fs::create_dir_all(&locked).unwrap();
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
        let tree = TreeWatch::start_emulating_inotify(recorder, root);
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();
        let tree = tree.unwrap();
        assert!(tree.shallow.contains(root), "precondition: fallback ran");
        tree
    }

    /// Review of 8adb6a5c: a directory deleted and re-created (or renamed
    /// away and back) within one debounce batch lost its watch — notify drops
    /// it on the delete, the non-recursive parent does not add the new one,
    /// and the bookkeeping still said "watched". Every directory event under
    /// a non-recursive parent re-watches.
    #[test]
    fn a_recreated_directory_is_watched_again() {
        if running_as_root() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        std::fs::create_dir_all(root.join("src")).unwrap();
        let mut tree = fallback_tree(&root, Recorder::default());
        let src = root.join("src");
        std::fs::remove_dir_all(&src).unwrap();
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(src.join("x.rs"), "x").unwrap();
        tree.inner.calls.clear();
        let found = tree.adopt_new_dirs(std::slice::from_ref(&src));
        assert_eq!(
            tree.inner.calls,
            vec![(src.clone(), RecursiveMode::Recursive)]
        );
        assert_eq!(found, vec![src.join("x.rs")]);
    }

    /// Review of 8adb6a5c: a directory skipped as unwatchable is retried when
    /// an event names it (its permissions changed) and dropped from the list.
    #[test]
    fn an_unwatchable_directory_is_retried_once_readable() {
        if running_as_root() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let mut tree = fallback_tree(&root, Recorder::default());
        let locked = root.join("locked");
        assert_eq!(tree.unwatchable().len(), 1);
        tree.adopt_new_dirs(std::slice::from_ref(&locked));
        assert!(tree.unwatchable().is_empty(), "{:?}", tree.unwatchable());
        assert!(tree.recursive.contains(&locked));
    }

    /// Review of 8adb6a5c: a non-path error (the inotify watch limit) while
    /// adopting a directory must not leave its partial registration behind,
    /// and is not an "unwatchable subdirectory" to skip past.
    #[test]
    fn a_watch_limit_while_adopting_unwatches_the_partial_registration() {
        if running_as_root() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let mut tree = fallback_tree(&root, Recorder::default());
        let fresh = root.join("fresh");
        std::fs::create_dir_all(&fresh).unwrap();
        let limited = fresh.clone();
        tree.inner.fail = Some(Box::new(move |path, _| {
            (path == limited).then(|| notify::Error::new(notify::ErrorKind::MaxFilesWatch))
        }));
        tree.adopt_new_dirs(std::slice::from_ref(&fresh));
        assert!(
            tree.inner.unwatched.contains(&fresh),
            "{:?}",
            tree.inner.unwatched
        );
        assert!(!tree.recursive.contains(&fresh));
    }

    /// Counterweight: the watch limit on the ROOT fails startup; it is not
    /// an unreadable subdirectory.
    #[test]
    fn a_watch_limit_on_the_root_fails_startup() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let recorder = Recorder {
            fail: Some(Box::new(|_, _| {
                Some(notify::Error::new(notify::ErrorKind::MaxFilesWatch))
            })),
            ..Recorder::default()
        };
        assert!(TreeWatch::start(recorder, &root).is_err());
    }

    /// Review of 8adb6a5c: a directory removed mid-walk (inotify reports an
    /// UNNAMED `PathNotFound`) is neither fatal nor "unwatchable".
    #[test]
    fn a_directory_that_vanishes_mid_walk_is_skipped() {
        if running_as_root() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let gone = root.join("gone");
        std::fs::create_dir_all(&gone).unwrap();
        let locked = root.join("locked");
        std::fs::create_dir_all(&locked).unwrap();
        let vanishing = gone.clone();
        let recorder = Recorder {
            fail: Some(Box::new(move |path, mode| {
                if path == vanishing && mode == RecursiveMode::Recursive {
                    let _ = std::fs::remove_dir_all(path);
                    return Some(notify::Error::path_not_found());
                }
                None
            })),
            ..Recorder::default()
        };
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
        let tree = TreeWatch::start_emulating_inotify(recorder, &root);
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();
        let tree = tree.expect("a vanished directory must not fail startup");
        let unwatchable: Vec<_> = tree.unwatchable().iter().map(|(p, _)| p.clone()).collect();
        assert_eq!(unwatchable, vec![locked]);
    }

    /// Review of 8adb6a5c: the root's recursive walk that already failed is
    /// not run a second time by the fallback.
    #[test]
    fn the_failed_root_walk_is_not_repeated() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let locked = root.join("locked");
        std::fs::create_dir_all(&locked).unwrap();
        let (fail_root, fail_locked) = (root.clone(), locked.clone());
        let recorder = Recorder {
            fail: Some(Box::new(move |path, mode| {
                let denied = || {
                    notify::Error::io(std::io::Error::from(std::io::ErrorKind::PermissionDenied))
                        .add_path(fail_locked.clone())
                };
                ((path == fail_root && mode == RecursiveMode::Recursive) || path == fail_locked)
                    .then(denied)
            })),
            ..Recorder::default()
        };
        let tree = TreeWatch::start(recorder, &root).unwrap();
        let root_walks = tree
            .inner
            .calls
            .iter()
            .filter(|call| **call == (root.clone(), RecursiveMode::Recursive))
            .count();
        assert_eq!(root_walks, 1, "{:?}", tree.inner.calls);
        assert_eq!(tree.unwatchable().len(), 1);
    }
}
