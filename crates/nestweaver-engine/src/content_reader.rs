// content_reader.rs — abstracts how the indexer reads file contents and discovers files.
// `FilesystemReader` for local repos, `GitBareReader` for server-side bare clones (Task 6).

use std::collections::HashSet;
use std::io::{BufRead, BufReader, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::Mutex;
use std::sync::mpsc;
use std::thread::JoinHandle;
use std::time::Duration;

use anyhow::{Context, Result};
use globset::{Glob, GlobSet, GlobSetBuilder};

use crate::git_cmd::{
    apply_git_isolation, git_for_registered_checkout, git_net_timeout, run_git_with_timeout,
};
use crate::index_limits::{DEFAULT_MAX_SOURCE_FILE_BYTES, IndexLimits};

/// A source was rejected from metadata/object headers before allocation.
#[derive(Debug, thiserror::Error)]
#[error("source {path} is too large ({observed_bytes} bytes exceeds the {limit_bytes}-byte limit)")]
pub struct SourceTooLarge {
    pub path: String,
    pub observed_bytes: u64,
    pub limit_bytes: u64,
}

/// A source was skipped because it is binary, not text (nw-190).
///
/// Detected with the NUL-byte heuristic shared by ripgrep, git and grep: a file
/// is binary iff it contains a NUL byte in its leading window. Lossily decoding
/// such a file would mint garbage symbols, so it is skipped instead — but as a
/// typed, per-file error the caller can tolerate, never as a repo-fatal one.
#[derive(Debug, thiserror::Error)]
#[error("source {path} is binary (contains a NUL byte); skipped")]
pub struct BinarySource {
    pub path: String,
}

/// An OPTIONAL file ([`ContentReader::read_optional_file`]) exists but is not
/// a regular file — a directory, or in a git tree a symlink or submodule
/// entry (nw-684 Task 5c). Typed so a caller can explain the real fix instead
/// of reporting a generic read failure.
#[derive(Debug, thiserror::Error)]
#[error("{path} is {kind}, not a regular file")]
pub struct NotARegularFile {
    pub path: String,
    /// Human-readable entry kind, e.g. `"a symlink"` or `"a directory"`.
    pub kind: String,
}

/// Maximum time to wait for a single `git cat-file --batch` response.
///
/// A hung-but-alive git process (e.g. a wedged pack read on a corrupt or
/// network-backed object store) would otherwise block the [`GitBareReader`]
/// `batch` Mutex — and every rayon parse thread queued behind it —
/// indefinitely, since the underlying `read_line`/`read_exact` calls have no
/// deadline. On timeout we kill the child so the reader thread unblocks, then
/// return `Err` so `read_file` falls back to a one-shot `git show` and the next
/// read re-spawns a fresh batch process.
const CAT_FILE_READ_TIMEOUT: Duration = Duration::from_secs(30);

/// Configured exclusions are an inventory boundary, not parse failures.
/// `tracked_files` counts git-index paths matched by the same compiled matcher;
/// null means git inventory was unavailable. Untracked descendants of pruned
/// directories are deliberately not enumerated merely to produce a count.
#[derive(Debug, Default, Clone, serde::Serialize, serde::Deserialize)]
pub struct ExclusionInventory {
    pub patterns: Vec<String>,
    pub tracked_files: Option<usize>,
    pub observed_paths: Vec<String>,
}

/// Abstracts how the indexer reads file contents and discovers files.
/// `FilesystemReader` preserves local behavior; `GitBareReader` (added in Task 6)
/// reads from blobless bare clones via a pooled, persistent `git cat-file --batch`
/// subprocess (one process per reader, reused for every file read).
pub trait ContentReader: Send + Sync {
    fn strategy_replacement(&self) -> Option<&nestweaver_store::write::RepoStrategyReplacement> {
        None
    }

    /// Persisted with the indexed graph so policy-only changes cannot reuse a
    /// same-SHA answer. Readers with configurable eligibility override this.
    fn eligibility_fingerprint(&self) -> String {
        "reader-default-v1".to_string()
    }

    /// This reader's eligibility fingerprint under each SUPERSEDED algorithm
    /// version, with the same configured parameters (nw-680).
    ///
    /// The index path must not consult this: a version bump is exactly what
    /// makes the next incremental run fall back to a full index. It exists for
    /// the daemon's manifest reconciliation, which demanded the CURRENT
    /// fingerprint of every repo, so after nw-652's v2 bump one repo not yet
    /// re-indexed kept the whole manifest sidecar from ever being rebuilt.
    fn superseded_eligibility_fingerprints(&self) -> Vec<String> {
        Vec::new()
    }

    /// Apply configured eligibility to a single changed or deleted relative path.
    /// Readers without additional exclusions retain their existing policy.
    fn accepts_path(&self, _rel: &Path) -> bool {
        true
    }

    /// Read the full content of a file at `rel_path` (repo-relative).
    fn read_file(&self, rel_path: &Path) -> Result<String>;

    /// The decoded text and whether its original bytes were invalid UTF-8.
    /// `None` means this reader cannot report the decode quality.
    fn read_file_with_utf8_quality(&self, rel_path: &Path) -> Result<(String, Option<bool>)> {
        self.read_file(rel_path).map(|text| (text, None))
    }

    /// List the repo's files (repo-relative paths), skipping the shared skip-dirs.
    ///
    /// The two backends differ by design and callers should be aware:
    /// - `FilesystemReader` walks the **working tree** and applies `.gitignore` /
    ///   `.git/info/exclude` patterns, so untracked-ignored files are excluded.
    /// - `GitBareReader` lists the **committed tree** (`git ls-tree`), which
    ///   naturally omits untracked-ignored files but *retains* any file that is
    ///   tracked-but-ignored (committed then later gitignored). It does not run a
    ///   gitignore matcher — the tree membership is the filter.
    fn list_files(&self) -> Result<Vec<PathBuf>>;

    /// Return filesystem metadata for change detection.
    ///
    /// NAMED `_nanos` on purpose. The tuple shape `(u64, u64)` is unchanged
    /// from the seconds-based version, so an external implementation that kept
    /// returning seconds would still COMPILE — it would write seconds into a
    /// valid v3 cache and silently retain the same-second miss this release
    /// exists to fix. Since the sidecar format is already breaking, the rename
    /// is what forces such an implementation to be looked at rather than
    /// quietly carried forward.
    /// For FilesystemReader: `Some((mtime_nanos, size_bytes))`.
    /// For GitBareReader: returns `None` (uses commit SHA instead of mtime).
    ///
    /// The timestamp is NANOSECONDS since the Unix epoch, not seconds.
    ///
    /// It used to be seconds, and the truncation was the bug (nw-200): every
    /// edit landing in the same wall-clock second as the one already cached
    /// compared equal, so the file was classified Unchanged and — because the
    /// cached value kept matching — stayed misclassified on every later index.
    /// It never self-healed; only a further mtime change recovered it.
    ///
    /// The precision was always there to use. Measured on APFS, 200 rapid
    /// writes produced ONE distinct whole second but 200 DISTINCT nanosecond
    /// stamps (min delta ~33us, zero consecutive collisions). `SystemTime`
    /// carries it; `as_secs()` threw it away.
    ///
    /// HOW MUCH THIS BUYS IS PLATFORM-DEPENDENT — do not read "nanoseconds" as
    /// "one-nanosecond resolution":
    ///
    /// - macOS/APFS: effectively per-write, as measured above.
    /// - Linux ext4/btrfs/xfs: the VFS stamps mtime from a COARSE clock
    ///   "updated every jiffy, so any change that happens within that jiffy
    ///   will end up with the same timestamp" (Documentation/filesystems/
    ///   multigrain-ts.rst). That is 1-10ms depending on CONFIG_HZ, not 1ns.
    ///   Multigrain timestamps address it but were reverted before 6.6-rc3 and
    ///   only landed in 6.13.
    /// - Coarse or synthetic timestamps (HFS+, ext3, FAT, some network mounts):
    ///   the sub-second field may be permanently zero, leaving second
    ///   granularity.
    ///
    /// So the ambiguity window narrows from ~1s to ~1 jiffy on Linux and to
    /// ~per-write on macOS. That is why the size comparison in
    /// `tiered_change_check` STAYS: on any platform where the sub-second field
    /// is coarse or absent, size is what still catches size-changing edits.
    /// Removing it because "we have nanoseconds now" would regress every such
    /// platform back to the original bug.
    ///
    /// Git reaches the opposite conclusion for its own use (`USE_NSEC` is off
    /// by default, and its Makefile says not to enable it on CEPH/CIFS/NTFS/
    /// UDF). The difference is the failure mode, not the facts: an erroneous
    /// sub-second value makes Git report a file dirty, whereas here it only
    /// sends the file to the Tier 3 content hash, which compares equal and
    /// returns Unchanged. Over-sensitivity costs a read here; it cannot produce
    /// a wrong answer.
    ///
    /// `u64` nanoseconds since 1970 saturate in the year 2554, which is not a
    /// horizon this cache needs to survive.
    fn file_meta_nanos(&self, rel_path: &Path) -> Result<Option<(u64, u64)>>;

    /// The root path (for constructing absolute paths in parsers that need them).
    fn root(&self) -> &Path;

    /// An identifier for the content version (HEAD SHA for git, "local" for filesystem).
    fn version_id(&self) -> &str;

    /// Validated source-code input ceiling for this reader.
    fn max_source_file_bytes(&self) -> u64 {
        DEFAULT_MAX_SOURCE_FILE_BYTES
    }

    /// Directories the last [`Self::list_files`] pruned, for disclosure.
    ///
    /// nw-387 PUT THIS ON THE TRAIT. It existed only as an inherent method on
    /// [`FilesystemReader`], and `index_into_store_with_write_gate` holds a
    /// `&dyn ContentReader` — so the indexer *could not* reach it even in
    /// principle, and the accessor's one and only caller in the whole workspace
    /// was the `#[cfg(test)]` test that asserted it. nw-325 shipped the
    /// recorder and the `unskip` re-admission but never the disclosure, so a
    /// pruned `vendor/` produced `skipped_files: []`,
    /// `coverage_status: "complete"` and `--fail-on-skip` exit 0 — a wrong
    /// answer that was byte-identical to a complete one. Widening this to the
    /// trait is what makes the drain at the indexer possible at all.
    ///
    /// Default is empty, i.e. "this reader prunes nothing it has not already
    /// reported". That is honest for the mock readers in the test suites, and
    /// KNOWINGLY INCOMPLETE for [`GitBareReader`], which drops `SKIP_DIRS`
    /// paths per-entry via `crate::index::path_in_skip_dirs` and records
    /// nothing. Its prune is therefore still silent; the filesystem path —
    /// which is what every local `index`/`--fail-on-skip` run uses, and what
    /// nw-387 measured — is covered. Closing the bare-clone half needs a
    /// recorder in `list_files` there and is deliberately not smuggled in here.
    fn exclusion_inventory(&self) -> ExclusionInventory {
        ExclusionInventory {
            tracked_files: Some(0),
            ..Default::default()
        }
    }

    fn skipped_dirs(&self) -> Vec<SkippedDir> {
        Vec::new()
    }

    /// nw-1145: rows a live watcher already knows (directories it cannot
    /// subscribe to) that the vault merge must write back in its own update,
    /// because the merge drops every walk row and an incremental batch does
    /// not walk. Only the incremental watcher reader returns any.
    fn watcher_disclosures(&self) -> Vec<nestweaver_parser::SkippedFile> {
        Vec::new()
    }

    /// The `SKIP_DIRS` names this reader's repo has re-admitted via
    /// `[[repos]] unskip`.
    ///
    /// nw-418 PUT THIS ON THE TRAIT, and the reason is structural rather than
    /// convenient. `FilesystemReader::list_files` honoured `unskip` — the FULL
    /// scan enumerated a re-admitted `public/` — while the INCREMENTAL change
    /// loop tested `crate::index::path_in_skip_dir`, which took no `unskip`
    /// argument and could not have honoured it. So a user who configured
    /// `unskip` correctly got the files on `nestweaver index --force` and lost
    /// them again on every plain `nestweaver index`, both runs reporting
    /// `coverage_status: "complete"`.
    ///
    /// AND NW-387'S DISCLOSURE CHANNEL COULD NOT CATCH IT: on the incremental
    /// route the directory is NOT pruned — `unskip` re-admitted it — so there
    /// is no [`SkippedDir`] row to drain. The files were dropped one at a time
    /// inside the change loop, below the level any disclosure watches.
    ///
    /// Exposed on the reader rather than passed alongside it because the reader
    /// is the thing that already owns the set, and every incremental helper
    /// (`prepare_incremental_files`, the Added/Modified/Renamed arms, the
    /// server twin) already holds a `&dyn ContentReader`. One set, reached one
    /// way, feeding one predicate — nw-217's finding is that two copies of a
    /// rule drift, and a second parameter threaded past the reader is a second
    /// copy waiting to happen.
    ///
    /// Empty by default: a reader with no per-repo config re-admits nothing,
    /// which is exactly the pre-nw-418 behaviour for [`GitBareReader`] and the
    /// mock readers.
    fn unskipped_skip_dirs(&self) -> &std::collections::HashSet<String> {
        crate::index::nothing_unskipped()
    }

    /// Whether `rel` is a file in this reader's content — the probe nw-652's
    /// manifest-gated `SKIP_DIRS` entries ask ("is there a `Cargo.toml` beside
    /// this `target/`?").
    ///
    /// Defaults to a successful read, which is correct for any reader and only
    /// ever runs for a path under a gated name, so its cost is not on a hot
    /// path. [`FilesystemReader`] overrides it with a stat.
    fn has_file(&self, rel_path: &Path) -> bool {
        self.read_file(rel_path).is_ok()
    }

    /// Read an OPTIONAL file, such as a vault's `.brainignore` policy:
    /// `Ok(None)` only when the path is positively absent, `Err` for any other
    /// failure. A caller that falls back to defaults on `None` must never do
    /// so because a read merely failed (nw-684 review: that widened what a
    /// vault indexed).
    ///
    /// The default recognises a typed [`std::io::ErrorKind::NotFound`]
    /// anywhere in the `read_file` error chain and treats every other error as
    /// a failure. Readers whose `read_file` reports absence as text override
    /// this.
    fn read_optional_file(&self, rel_path: &Path) -> Result<Option<String>> {
        match self.read_file(rel_path) {
            Ok(content) => Ok(Some(content)),
            Err(error)
                if error.chain().any(|cause| {
                    cause
                        .downcast_ref::<std::io::Error>()
                        .is_some_and(|io| io.kind() == std::io::ErrorKind::NotFound)
                }) =>
            {
                Ok(None)
            }
            Err(error) => Err(error),
        }
    }

    /// Whether `rel_path` lies under a directory this reader's skip policy
    /// prunes: `SKIP_DIRS`, minus [`Self::unskipped_skip_dirs`], with nw-652's
    /// manifest gate answered by [`Self::has_file`].
    ///
    /// The incremental change loop asks THIS rather than a free function, for
    /// the reason nw-418 moved `unskipped_skip_dirs` onto the trait: the reader
    /// is the only thing that holds both the set and the content the gate
    /// probes, so no call site can pair one with the wrong other.
    fn skips_path(&self, rel_path: &Path) -> bool {
        crate::index::path_in_skip_dirs(
            rel_path,
            crate::index::SKIP_DIRS,
            self.unskipped_skip_dirs(),
            &|probe| self.has_file(probe),
        )
    }
}

/// Turn the bytes of one SOURCE file into the string the parser sees.
///
/// The single decode path for [`FilesystemReader::read_file`] AND
/// [`GitBareReader::read_file`] (nw-899): the bare reader decoded strictly
/// while this reader decoded lossily, so one Latin-1 tracked file failed an
/// entire server-side repo index that the local index completed. Two readers
/// that must agree on what a file contains share this function so they
/// cannot drift apart again.
///
/// Order matters: binary sniff, lossy UTF-8, NUL strip, lone-CR rewrite.
/// Callers apply their own size ceiling to the raw bytes BEFORE calling and
/// to the decoded text after, as the two readers obtain bytes differently.
pub(crate) fn decode_source_bytes(rel_path: &Path, raw: Vec<u8>) -> Result<String> {
    // Genuinely binary content would decode into garbage symbols, so skip it
    // using the NUL-byte heuristic that ripgrep, git and grep all use: a file is
    // binary iff it contains a NUL, tested over the leading window.
    const BINARY_SNIFF_BYTES: usize = 8192;
    if raw[..raw.len().min(BINARY_SNIFF_BYTES)].contains(&0) {
        return Err(BinarySource {
            path: rel_path.display().to_string(),
        }
        .into());
    }
    let source = match String::from_utf8(raw) {
        Ok(valid) => valid,
        Err(invalid) => String::from_utf8_lossy(invalid.as_bytes()).into_owned(),
    };
    // nw-335: the binary sniff above is WINDOWED -- the leading 8 KiB, which
    // is what ripgrep, git and grep all look at. A NUL PAST that window is
    // never seen, so a mostly-text file carrying one is (correctly) accepted
    // as text and (incorrectly) carries the byte into the graph, where the
    // store's WHOLE-string corruption canary then refuses the row and one
    // bad row empties a whole-corpus scan. The reported file had its NUL at
    // offset 47,354. Widening the sniff would reclassify such files as
    // binary and lose them entirely; dropping the byte keeps the file.
    //
    // This covers the CODE pipeline (symbol signatures and summaries are
    // content columns too). The markdown pipeline is covered independently
    // at `parse_markdown`, because the watcher reads notes with
    // `fs::read_to_string` and never passes through here.
    let source = nestweaver_parser::strip_nul_bytes(&source).into_owned();
    // nw-386: normalise LONE CR (a `\r` not followed by `\n`) to `\n`.
    //
    // Classic-Mac / lone-CR files contributed ZERO symbols and said nothing
    // about it. With no `\n` anywhere in the file, a leading `//` or `#`
    // line comment never terminates and tree-sitter swallows the entire
    // source: a measured 4-file fixture (`hdr.rs`, `hdr.py`, `hdr.go` plus
    // one LF control) reported `files_processed: 4, symbols_found: 1,
    // skipped_count: 0, coverage_status: "complete"`. Three files
    // contributed nothing and the index called that complete.
    //
    // The second symptom needs no comment: every symbol's span collapses to
    // line 1, so `read_symbols`' `read_span` — which splits on `text.lines()`
    // — hands back the WHOLE FILE for each symbol with `truncated: false`.
    //
    // It is language-dependent, which is why no fixture caught it:
    // JavaScript survives because tree-sitter honours CR as a line
    // terminator per ECMAScript; Rust, Python, Ruby and Go do not.
    //
    // CRLF IS ALREADY CORRECT and must stay untouched — exact line numbers,
    // byte-identical `read-symbols` bodies. So this rewrites only the LONE
    // CR and steps over `\r\n` verbatim. Mixed CRLF-then-CR was already fine
    // for the same reason (the first `\n` terminates the header).
    //
    // BYTE LENGTH IS PRESERVED: one ASCII `\r` becomes one ASCII `\n`, so
    // every byte offset the store already holds stays valid and the
    // oversize check below is unaffected. Borrows when there is no lone CR,
    // so the overwhelmingly common path costs one scan and no allocation —
    // the same shape as `strip_nul_bytes` next door.
    Ok(normalize_lone_cr(&source).into_owned())
}

/// Rewrite lone `\r` line endings to `\n`, leaving `\r\n` byte-for-byte alone.
///
/// nw-386. See the call site in [`FilesystemReader::read_file`] for the failure
/// this exists to stop. Free and pure so it is testable without a filesystem.
///
/// Written as a scan-and-splice rather than a byte-level `replace` so no
/// re-validation of UTF-8 is needed: `\r` is ASCII and cannot appear inside a
/// multi-byte sequence, but building the result out of `&str` slices makes that
/// a property of the code rather than a comment. Returns `Cow::Borrowed` — no
/// allocation — for the overwhelmingly common LF and CRLF inputs.
fn normalize_lone_cr(source: &str) -> std::borrow::Cow<'_, str> {
    // Fast path: LF-only files have no `\r` at all, CRLF files have every `\r`
    // followed by `\n`. Either way there is nothing to rewrite.
    let has_lone_cr = source
        .as_bytes()
        .iter()
        .enumerate()
        .any(|(i, &b)| b == b'\r' && source.as_bytes().get(i + 1) != Some(&b'\n'));
    if !has_lone_cr {
        return std::borrow::Cow::Borrowed(source);
    }
    let mut out = String::with_capacity(source.len());
    let mut rest = source;
    while let Some(idx) = rest.find('\r') {
        out.push_str(&rest[..idx]);
        if rest[idx + 1..].starts_with('\n') {
            // CRLF: preserved verbatim. It is already correct, and rewriting it
            // would change byte offsets the store holds.
            out.push_str("\r\n");
            rest = &rest[idx + 2..];
        } else {
            out.push('\n');
            rest = &rest[idx + 1..];
        }
    }
    out.push_str(rest);
    std::borrow::Cow::Owned(out)
}

/// Whether a repo-relative directory is excluded outright, so the walker can
/// skip descending into it rather than filtering its contents afterwards.
///
/// Free rather than a method because the walker's `filter_entry` closure must
/// be `'static` and therefore cannot borrow the reader.
fn dir_is_excluded(dir_excludes: Option<&GlobSet>, rel: &Path) -> bool {
    dir_excludes.is_some_and(|gs| gs.is_match(rel))
}

/// A filesystem read failure that keeps the `io::Error` in the chain, so a
/// caller can tell a vanished file (`NotFound`) or an unreadable one
/// (`PermissionDenied`) from any other fault. The message is unchanged.
fn io_read_error(verb: &str, path: &Path, error: std::io::Error) -> anyhow::Error {
    let message = format!("{verb} {}: {error}", path.display());
    anyhow::Error::new(error).context(message)
}

/// Device nodes such as Git's common `/dev/null` config override have
/// identity but no stored source contents. On Darwin, unrelated device writes
/// can advance mtime and ctime, so these times cannot fence a worktree plan.
#[derive(Debug, PartialEq, Eq)]
struct WorktreeStamp {
    contents: Option<WorktreeContents>,
    #[cfg(unix)]
    identity: (u64, u64, u32, u64),
}

/// Retain change time and identity as well as mtime and size for stored
/// contents. An editor can preserve mtime or save by replacing the path.
#[derive(Debug, PartialEq, Eq)]
struct WorktreeContents {
    modified: Option<std::time::SystemTime>,
    len: u64,
    #[cfg(unix)]
    change_time: (i64, i64),
}

impl From<std::fs::Metadata> for WorktreeStamp {
    fn from(metadata: std::fs::Metadata) -> Self {
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt;
        let contents =
            (metadata.is_file() || metadata.is_dir() || metadata.is_symlink()).then(|| {
                WorktreeContents {
                    modified: metadata.modified().ok(),
                    len: metadata.len(),
                    #[cfg(unix)]
                    change_time: (metadata.ctime(), metadata.ctime_nsec()),
                }
            });
        Self {
            contents,
            #[cfg(unix)]
            identity: (
                metadata.dev(),
                metadata.ino(),
                metadata.mode(),
                metadata.rdev(),
            ),
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
enum WorktreeProbe {
    Present(WorktreeStamp),
    Unavailable(std::io::ErrorKind),
}

impl WorktreeProbe {
    fn read(path: &Path, follow: bool) -> Self {
        let result = if follow {
            std::fs::metadata(path)
        } else {
            std::fs::symlink_metadata(path)
        };
        match result {
            Ok(metadata) => Self::Present(metadata.into()),
            Err(error) => Self::Unavailable(error.kind()),
        }
    }
}

#[derive(Debug, Default)]
struct WorktreeInputs {
    records: std::collections::HashMap<(PathBuf, bool), WorktreeProbe>,
    changed: Option<PathBuf>,
}

#[derive(Debug, Default)]
pub(crate) struct WorktreeObservation {
    inputs: std::sync::Mutex<WorktreeInputs>,
}

impl WorktreeObservation {
    pub(crate) fn observe(&self, path: &Path, follow: bool) {
        use std::collections::hash_map::Entry;
        let now = WorktreeProbe::read(path, follow);
        let mut inputs = self.inputs.lock().expect("worktree observation lock");
        match inputs.records.entry((path.to_path_buf(), follow)) {
            Entry::Occupied(entry) if *entry.get() != now => {
                inputs.changed.get_or_insert_with(|| path.to_path_buf());
            }
            Entry::Occupied(_) => {}
            Entry::Vacant(entry) => {
                entry.insert(now);
            }
        }
    }

    pub(crate) fn is_current(&self, root: &Path) -> bool {
        let inputs = self.inputs.lock().expect("worktree observation lock");
        let changed = inputs.changed.as_ref().or_else(|| {
            inputs
                .records
                .iter()
                .find_map(|((path, follow), expected)| {
                    (*expected != WorktreeProbe::read(path, *follow)).then_some(path)
                })
        });
        if let Some(path) = changed {
            tracing::debug!(
                path = %path.strip_prefix(root).unwrap_or(path).display(),
                "automatic reindex observed a changed input"
            );
        }
        changed.is_none()
    }
}

/// Local filesystem reader — wraps the existing `ignore::WalkBuilder` + `fs::read_to_string`.
pub struct FilesystemReader {
    repo_path: PathBuf,
    observation: Option<std::sync::Arc<WorktreeObservation>>,
    strict_enumeration: bool,
    limits: IndexLimits,
    /// Configured `[[repos]] exclude` globs, matched against repo-relative
    /// paths. `None` when the repo declares none — the common case.
    excludes: Option<GlobSet>,
    /// The raw glob strings `excludes` was built from, same order as passed to
    /// [`Self::excluding`]. `GlobSet::matches` reports WHICH pattern(s) matched
    /// by index into that original order — kept here so a file-level prune
    /// (nw-437) can name the exact pattern in its disclosure instead of the
    /// generic "a configured exclude glob" the directory case is stuck with
    /// (a `GlobSet::is_match` alone reports only that something matched).
    exclude_patterns: Vec<String>,
    /// Directory-level companion to [`Self::excludes`], used to prune the walk
    /// instead of filtering after descent. A pattern like `big/**` names only
    /// the CONTENTS of `big`, so it never matches `big` itself; without this
    /// the walker would still descend the whole excluded tree — 8.3 GB in the
    /// case this feature was built for.
    dir_excludes: Option<GlobSet>,
    /// Directory names from [`crate::index::SKIP_DIRS`] this repo opts back in
    /// to. nw-325: the blocklist is a DEFAULT, not a law — a repo whose
    /// `public/` or `build/` holds first-party source has to be able to say so.
    unskip: std::collections::HashSet<String>,
    /// The directory blocklist this reader's walk prunes by.
    ///
    /// nw-436: DEFAULTS to [`crate::index::SKIP_DIRS`], preserving the exact
    /// behaviour every existing (code-indexing) caller already had. A
    /// NON-DEFAULT caller (the vault indexer, `index_md.rs`) can override it
    /// with [`Self::with_skip_dirs`] instead of silently inheriting a list
    /// tuned for source repos. See that constant's doc comment for why
    /// `.claude`/`.superpowers` belong there for CODE but not for a vault: a
    /// vault's `.claude/skills/*.md` are notes the user wrote, not tooling
    /// config, and `index_md.rs` already maintains its OWN, smaller
    /// `SKIP_DIRS` for exactly this reason — the defect was that this reader
    /// ignored that list and pruned by the code one regardless of caller.
    skip_dirs: &'static [&'static str],
    /// Directories the last [`Self::list_files`] pruned, for disclosure.
    ///
    /// nw-325: the prune happens inside `WalkBuilder::filter_entry`, which cuts
    /// the SUBTREE — the files below it are never enumerated, so they could
    /// never reach the existing `SkippedFile` channel and the gap was
    /// invisible. Recording the pruned directory itself is what turns a
    /// silently wrong answer into a visible one.
    skipped_dirs: std::sync::Arc<std::sync::Mutex<Vec<SkippedDir>>>,
    /// Repo-relative paths git's INDEX lists as tracked, or `None` when this
    /// root is not a git working tree / git could not be asked.
    ///
    /// nw-394. Computed at most once per reader: `list_files` runs several
    /// times in one index (the scan, `manifest::parse_manifest` ->
    /// `find_csproj`, the incremental contract prep), and one `git ls-files`
    /// per index run is a cost worth paying where four is not. The window
    /// between the walk and the `ls-files` is not load-bearing — a file added
    /// to the index mid-index is already outside this run's snapshot.
    tracked_files: std::sync::Arc<std::sync::OnceLock<Option<HashSet<PathBuf>>>>,
    /// `repo_path` with symlinks resolved, computed on the first read. Reads
    /// must stay below it: see [`Self::contained_path`].
    canonical_root: std::sync::Arc<std::sync::OnceLock<PathBuf>>,
}

/// The `reason` a [`SkippedDir`] carries when a configured `[[repos]] exclude`
/// glob pruned the directory, rather than a `SKIP_DIRS` default.
///
/// nw-387 follow-up. The two reasons need DIFFERENT remedies and the first cut
/// of the disclosure offered only one: `[[repos]] unskip` re-admits a
/// `SKIP_DIRS` entry and governs NOTHING ELSE, so a repo that excluded a tree on
/// purpose was told to "re-admit it with `[[repos]] unskip`" — an instruction
/// that does nothing — while its coverage read `degraded` and `--fail-on-skip`
/// exited 1. Named rather than left as a bare literal so the recorder here and
/// the message builder in `index::disclose_pruned_dir` cannot drift apart
/// silently; a rename breaks the build instead of the remedy.
pub const CONFIGURED_EXCLUDE_REASON: &str = "configured exclude";

/// The `reason` a [`SkippedDir`] carries when the path is a FILE that git
/// TRACKS and the walk dropped anyway because it matches an ignore rule.
///
/// nw-394. `WalkBuilder` is configured `.git_ignore(true).git_global(true)
/// .git_exclude(true)` and has no notion of the git INDEX, but **git does not
/// ignore a tracked file** — `.gitignore` applies to untracked paths only. So
/// the walker's view and git's view diverge on exactly one population:
/// committed-but-ignored files. Measured shape: `.gitignore` holding
/// `generated/`, `generated/api_client.py` force-added and COMMITTED, index
/// reporting `files_processed: 1, symbols_found: 1, skipped_count: 0,
/// coverage_status: "complete"` with `--fail-on-skip` exit 0. The callee half
/// of the graph was absent and the caller's import edge to it could not exist.
///
/// **DECISION RECORDED (nw-394 offered two fixes and asked which): DISCLOSE,
/// do not re-admit.** Honouring the index would mean indexing every tracked
/// path the walk dropped, and the realistic population here is committed
/// GENERATED code — `generated/`, `proto/gen/`, vendored SDKs — which is
/// exactly the content the graph is better off without and which a repo may
/// have gitignored deliberately. Silently pulling megabytes of generated
/// output into the graph is a different wrong answer at a much higher cost.
/// Disclosure keeps the walk's behaviour identical, degrades `coverage_status`
/// so the loss is visible, fires `--fail-on-skip`, and hands the user a remedy
/// that works. The remedy is `.gitignore` itself — NOT `[[repos]] unskip`,
/// which governs `SKIP_DIRS` names only, and NOT `[[repos]] exclude`, which
/// points the other way. nw-387 already learned that lesson the hard way; see
/// `index::disclose_pruned_dir`.
pub const TRACKED_BUT_IGNORED_REASON: &str = "tracked by git but gitignored";

/// The `reason` a [`SkippedDir`] carries when a configured `[[repos]] exclude`
/// glob matched a single FILE during enumeration, rather than pruning a
/// directory before it.
///
/// nw-437. `filter_entry` (directory prune, [`CONFIGURED_EXCLUDE_REASON`]) and
/// this site are the SAME feature hitting two different granularities:
/// `exclude = ["vendor2/**"]` prunes a directory before descent and was
/// already disclosed; `exclude = ["other.rs"]` matches one file INSIDE the
/// per-entry filter below `filter_entry`, which never reaches the recorder —
/// so the file vanished from the graph while `skipped_files` and
/// `coverage_status` stayed silent about it. Kept as a distinct constant
/// (rather than reusing `CONFIGURED_EXCLUDE_REASON`) because unlike the
/// directory case, [`SkippedDir::matched_pattern`] IS available here — the
/// per-file match runs against `self.excludes` directly, so `GlobSet::matches`
/// can be asked which pattern fired, whereas the directory prune only ever
/// tests `dir_excludes.is_match` (a boolean) — see that field's doc comment.
pub const CONFIGURED_FILE_EXCLUDE_REASON: &str = "configured exclude (file)";

/// A path the walk did not hand to the indexer, and why.
///
/// Named for its original and still dominant case — nw-325/nw-387 record
/// pruned DIRECTORIES here, because `WalkBuilder::filter_entry` cuts the
/// subtree before enumeration and the directory is the only artefact that
/// survives. nw-394 adds rows whose `path` is a single FILE
/// ([`TRACKED_BUT_IGNORED_REASON`]): there the directory may well have been
/// walked normally and only the one committed-but-ignored file inside it was
/// dropped, so the file IS the finest artefact available. nw-437 adds a
/// second single-FILE case ([`CONFIGURED_FILE_EXCLUDE_REASON`]) for the same
/// structural reason. The type is kept rather than renamed because it is
/// crate-internal, and `reason` already discriminates the cases for
/// `index::disclose_pruned_dir`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkippedDir {
    /// Repo-relative path of the pruned directory, or of the single dropped
    /// file for [`TRACKED_BUT_IGNORED_REASON`] / [`CONFIGURED_FILE_EXCLUDE_REASON`].
    pub path: String,
    /// The `SKIP_DIRS` entry that matched, or [`CONFIGURED_EXCLUDE_REASON`]
    /// when a `[[repos]] exclude` glob did. That second value is a MARKER, not
    /// the glob itself: `filter_entry` matches against a compiled `GlobSet`,
    /// which reports THAT something matched and not WHICH pattern.
    pub reason: String,
    /// The specific `[[repos]] exclude` pattern that matched, when known.
    ///
    /// nw-437: only populated for [`CONFIGURED_FILE_EXCLUDE_REASON`] rows,
    /// where the match is tested against `self.excludes` directly and
    /// `GlobSet::matches` (not just `is_match`) can name which of the
    /// configured patterns fired. `None` for every other reason, including the
    /// directory-prune `CONFIGURED_EXCLUDE_REASON` case — see that constant's
    /// sibling doc comment on why the directory path cannot recover this.
    pub matched_pattern: Option<String>,
    /// The underlying error text, for [`UNREADABLE_DIR_REASON`] and the
    /// watched-refresh rows only (e.g. `Permission denied (os error 13)`).
    /// `None` for every policy row.
    pub detail: Option<String>,
}

/// The `reason` a [`SkippedDir`] carries when the walk could not READ a path
/// below the root — almost always a subdirectory whose permissions deny
/// listing it.
///
/// nw-651. The non-strict walk used to `tracing::warn!("walk error")` and
/// `continue`, recording nothing, so a vault's derivation was stamped Current
/// and a repo's coverage read `"complete"` while that subdirectory's notes and
/// sources were silently absent. DECISION (2026-09-24): DISCLOSE, for repos and
/// vaults alike. Unlike every other reason here this is a FAILURE, not a
/// policy: `index::disclose_pruned_dir` codes it `ReadError`, which degrades
/// coverage, trips `--fail-on-skip`, and — through
/// `markdown_derivation::is_coverage_gap` — keeps a vault's derivation from
/// being stamped Current. Indexing still completes; strict enumeration (the
/// background derivation migration) still fails closed instead.
///
/// Ignore rules win: the walker applies `.gitignore`, `[[repos]] exclude` and
/// `SKIP_DIRS` BEFORE descending, so an ignored unreadable directory is never
/// read and never produces a row. (`.brainignore` is applied per note AFTER
/// the walk, so the vault drain filters these rows against it instead.)
///
/// Not every walk error is this row: see `classify_walk_error` — an ignore
/// file that fails to parse is an [`IGNORE_FILE_ERROR_REASON`] row, and a
/// path that vanished mid-walk is no row at all.
pub const UNREADABLE_DIR_REASON: &str = "unreadable during enumeration";

/// The `reason` a [`SkippedDir`] carries when a watched-path refresh could not
/// stat a changed note because a directory on the way to it refuses search.
/// `path` is that directory, vault-relative, or `.` when the vault root (or a
/// directory above it) refuses search. `detail` is the error text.
///
/// nw-666. Unlike an [`UNREADABLE_DIR_REASON`] row, the rest of the batch DID
/// land, so `index::disclose_pruned_dir` gives it its own wording. It is the
/// same failure for the deletion guard and the coverage code (`ReadError`).
pub const UNSEARCHABLE_WATCHED_DIR_REASON: &str = "unsearchable during a watched refresh";

/// The `reason` a [`SkippedDir`] carries when a watched-path refresh could not
/// stat a changed note for any reason other than permissions (an I/O error or
/// a timeout on a network mount, say). `path` is the note itself,
/// vault-relative, and `detail` is the error kind and text. See
/// [`UNSEARCHABLE_WATCHED_DIR_REASON`].
pub const UNREADABLE_WATCHED_NOTE_REASON: &str = "unreadable during a watched refresh";

/// Whether `reason` marks a path that could not be read, so notes under it
/// were not observed (kept, never inferred deleted): [`UNREADABLE_DIR_REASON`]
/// and the two watched-refresh reasons.
pub fn is_unreadable_reason(reason: &str) -> bool {
    matches!(
        reason,
        UNREADABLE_DIR_REASON | UNSEARCHABLE_WATCHED_DIR_REASON | UNREADABLE_WATCHED_NOTE_REASON
    )
}

/// The `reason` a [`SkippedDir`] carries for a symlink the walk met and did
/// not follow (`follow_links(false)`). `detail` is what the link points at:
/// [`SYMLINK_TARGET_FILE`], [`SYMLINK_TARGET_DIR`] or
/// [`SYMLINK_TARGET_UNRESOLVED`].
///
/// Following links is refused on purpose: a link can point outside the root
/// (indexing content nobody registered) or back into it (duplicating notes
/// under a second path, or looping). The row exists so the skip is disclosed
/// rather than silent; only the vault indexer reports it (see
/// `index::disclose_pruned_dir`).
pub const SYMLINK_REASON: &str = "symlink (not followed)";
/// [`SYMLINK_REASON`] detail: the link resolves to a regular file.
pub const SYMLINK_TARGET_FILE: &str = "file";
/// [`SYMLINK_REASON`] detail: the link resolves to a directory.
pub const SYMLINK_TARGET_DIR: &str = "directory";
/// [`SYMLINK_REASON`] detail: the link is dangling or cannot be resolved.
pub const SYMLINK_TARGET_UNRESOLVED: &str = "unresolved";

/// The one definition of "a link the vault indexer does not follow": the file
/// type of a directory entry or of a `symlink_metadata` result (never of a
/// followed `metadata`). The full walk, the watcher path and implicit project
/// detection all ask it, so they cannot drift apart (nw-937).
pub(crate) fn is_unfollowed_symlink(file_type: std::fs::FileType) -> bool {
    file_type.is_symlink()
}

/// [`is_unfollowed_symlink`] for the path itself, without resolving it. A
/// dangling link and a missing path differ: only the former is a symlink.
pub(crate) fn path_is_unfollowed_symlink(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|meta| is_unfollowed_symlink(meta.file_type()))
}

/// One [`SYMLINK_REASON`] row for the symlink at `abs` (`rel` below the root).
pub(crate) fn symlink_row(abs: &Path, rel: &Path) -> SkippedDir {
    let target = match std::fs::metadata(abs) {
        Ok(meta) if meta.is_dir() => SYMLINK_TARGET_DIR,
        Ok(_) => SYMLINK_TARGET_FILE,
        Err(_) => SYMLINK_TARGET_UNRESOLVED,
    };
    SkippedDir {
        path: rel.to_string_lossy().into_owned(),
        reason: SYMLINK_REASON.to_string(),
        matched_pattern: None,
        detail: Some(target.to_string()),
    }
}

/// The path an `ignore` walk error is about, if it names one.
///
/// `WalkBuilder` wraps a failed `read_dir` as `WithDepth { WithPath { path,
/// Io } }`; the path is the directory that could not be listed.
fn walk_error_path(err: &ignore::Error) -> Option<&Path> {
    match err {
        ignore::Error::WithPath { path, .. } => Some(path),
        ignore::Error::WithDepth { err, .. } | ignore::Error::WithLineNumber { err, .. } => {
            walk_error_path(err)
        }
        ignore::Error::Loop { child, .. } => Some(child),
        ignore::Error::Partial(errs) => errs.iter().find_map(walk_error_path),
        _ => None,
    }
}

/// The `reason` a [`SkippedDir`] carries when an ignore file (`.gitignore`,
/// `.ignore`, `.git/info/exclude`) could not be read or parsed — the row's
/// `path` is that FILE, not a directory.
///
/// nw-651 review: these reach the walk as errors too, and were first coded
/// as [`UNREADABLE_DIR_REASON`] with a `chmod` remedy. A malformed glob in an
/// ANCESTOR's `.gitignore` (a vault inside a git checkout) even pinned that
/// row to `.`, which read as "nothing under the root was indexed", retained
/// every note as unobserved and blocked the vault's derivation — for a tree
/// the walk read in full. Nothing is missing here: the bad pattern alone is
/// dropped, so the risk is content indexed that was meant to be ignored. It
/// is still disclosed (the user's ignore rule silently does nothing), as a
/// POLICY row naming the file, never counted as unread content.
pub const IGNORE_FILE_ERROR_REASON: &str = "ignore file could not be applied";

/// File names the walker reads ignore rules from; see `list_files`'s
/// `WalkBuilder` (`.ignore` is on by default).
fn is_ignore_file(path: &Path) -> bool {
    path.file_name()
        .is_some_and(|name| name == ".gitignore" || name == ".ignore")
        || path.ends_with("info/exclude")
}

/// Whether an error (below its path wrappers) came from parsing an ignore
/// file's lines rather than from reading a directory.
fn is_ignore_rule_error(err: &ignore::Error) -> bool {
    match err {
        ignore::Error::Glob { .. } | ignore::Error::WithLineNumber { .. } => true,
        ignore::Error::WithPath { err, .. } | ignore::Error::WithDepth { err, .. } => {
            is_ignore_rule_error(err)
        }
        ignore::Error::Partial(errs) => errs.iter().any(is_ignore_rule_error),
        _ => false,
    }
}

/// The error below its `WithPath`/`WithDepth` wrappers, whose text does not
/// repeat the absolute path the row already names.
fn strip_error_path(err: &ignore::Error) -> &ignore::Error {
    match err {
        ignore::Error::WithPath { err, .. } | ignore::Error::WithDepth { err, .. } => {
            strip_error_path(err)
        }
        _ => err,
    }
}

/// `path` relative to `root` when inside it (`.` for the root itself), else
/// as given — an ancestor's ignore file lives outside the walked tree.
fn walk_row_path(path: Option<&Path>, root: &Path) -> String {
    match path {
        Some(path) => match path.strip_prefix(root) {
            Ok(rel) if rel.as_os_str().is_empty() => ".".to_string(),
            Ok(rel) => rel.to_string_lossy().into_owned(),
            Err(_) => path.to_string_lossy().into_owned(),
        },
        None => ".".to_string(),
    }
}

/// Turn one walk error into the rows it should disclose (nw-651).
///
/// BY CAUSE, because the causes need different things from the user:
/// - an ignore file that could not be read or parsed → an
///   [`IGNORE_FILE_ERROR_REASON`] row naming that file;
/// - a path that no longer exists (`NotFound`: a directory deleted between
///   being listed and being read) → NO row. It is gone, not unreadable; a
///   deletion is picked up by the next walk like any other;
/// - anything else (permission denied, a symlink loop, another I/O fault) →
///   an [`UNREADABLE_DIR_REASON`] row naming the directory. A path-less
///   error is pinned to `.` rather than dropped, so the loss stays visible.
///
/// A `Partial` error is classified member by member.
fn classify_walk_error(err: &ignore::Error, root: &Path) -> Vec<SkippedDir> {
    if let ignore::Error::Partial(errs) = strip_error_path(err) {
        return errs
            .iter()
            .flat_map(|err| classify_walk_error(err, root))
            .collect();
    }
    let path = walk_error_path(err);
    if is_ignore_rule_error(err) || path.is_some_and(is_ignore_file) {
        return vec![SkippedDir {
            path: walk_row_path(path, root),
            reason: IGNORE_FILE_ERROR_REASON.to_string(),
            matched_pattern: None,
            detail: Some(strip_error_path(err).to_string()),
        }];
    }
    if err
        .io_error()
        .is_some_and(|io| io.kind() == std::io::ErrorKind::NotFound)
    {
        tracing::debug!("walk: path vanished mid-walk: {err}");
        return Vec::new();
    }
    // The OS error alone: walkdir's own message repeats the ABSOLUTE path,
    // which the row already names relatively.
    let detail = match err.io_error() {
        Some(io) => io.raw_os_error().map_or_else(
            || io.kind().to_string(),
            |code| std::io::Error::from_raw_os_error(code).to_string(),
        ),
        None => strip_error_path(err).to_string(),
    };
    vec![SkippedDir {
        path: walk_row_path(path, root),
        reason: UNREADABLE_DIR_REASON.to_string(),
        matched_pattern: None,
        detail: Some(detail),
    }]
}

impl FilesystemReader {
    pub(crate) fn observing(mut self, observation: std::sync::Arc<WorktreeObservation>) -> Self {
        self.observation = Some(observation);
        self
    }

    fn observe_file(&self, path: &Path) {
        if let Some(observation) = &self.observation {
            observation.observe(path, false);
            observation.observe(path, true);
        }
    }

    /// Record walk-error rows (nw-651), once per path and reason.
    fn record_walk_rows(&self, rows: Vec<SkippedDir>) {
        let Ok(mut recorded) = self.skipped_dirs.lock() else {
            return;
        };
        for row in rows {
            if !recorded
                .iter()
                .any(|seen| seen.path == row.path && seen.reason == row.reason)
            {
                recorded.push(row);
            }
        }
    }

    pub fn new(repo_path: &Path) -> Self {
        Self {
            repo_path: repo_path.to_path_buf(),
            observation: None,
            strict_enumeration: false,
            limits: IndexLimits::default(),
            excludes: None,
            exclude_patterns: Vec::new(),
            dir_excludes: None,
            unskip: std::collections::HashSet::new(),
            skip_dirs: crate::index::SKIP_DIRS,
            skipped_dirs: std::sync::Arc::new(std::sync::Mutex::new(Vec::new())),
            tracked_files: std::sync::Arc::new(std::sync::OnceLock::new()),
            canonical_root: std::sync::Arc::new(std::sync::OnceLock::new()),
        }
    }

    pub fn with_limits(repo_path: &Path, limits: IndexLimits) -> Self {
        Self {
            repo_path: repo_path.to_path_buf(),
            observation: None,
            strict_enumeration: false,
            limits,
            excludes: None,
            exclude_patterns: Vec::new(),
            dir_excludes: None,
            unskip: std::collections::HashSet::new(),
            skip_dirs: crate::index::SKIP_DIRS,
            skipped_dirs: std::sync::Arc::new(std::sync::Mutex::new(Vec::new())),
            tracked_files: std::sync::Arc::new(std::sync::OnceLock::new()),
            canonical_root: std::sync::Arc::new(std::sync::OnceLock::new()),
        }
    }

    /// The path a read of `rel_path` opens, refused when it resolves outside
    /// the repository root.
    ///
    /// A path read after indexing (`read_symbols`, investigate bodies, the
    /// watcher) is whatever is on disk now: a file replaced by a symlink to
    /// `~/.ssh/id_ed25519`, or a `..` in a stored path, must not be read.
    /// Symlinks that stay inside the root still work. A path that does not
    /// exist is returned as joined, so callers keep reporting it as missing.
    pub(crate) fn contained_path(&self, rel_path: &Path) -> Result<PathBuf> {
        let abs = self.repo_path.join(rel_path);
        let resolved = match std::fs::canonicalize(&abs) {
            Ok(resolved) => resolved,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(abs),
            Err(error) => return Err(io_read_error("resolve", &abs, error)),
        };
        // Only a successful resolution is cached: a long-lived reader (the
        // watcher's) whose root was briefly unavailable must not refuse every
        // later read.
        let root = match self.canonical_root.get() {
            Some(root) => root.clone(),
            None => {
                let root = std::fs::canonicalize(&self.repo_path).map_err(|error| {
                    io_read_error("resolve repository root", &self.repo_path, error)
                })?;
                let _ = self.canonical_root.set(root.clone());
                root
            }
        };
        if resolved.starts_with(&root) {
            Ok(resolved)
        } else {
            anyhow::bail!(
                "refusing to read {}: it resolves outside the repository root {}",
                rel_path.display(),
                self.repo_path.display()
            )
        }
    }

    /// Derived snapshots require complete enumeration, including child errors.
    pub fn strict_enumeration(mut self) -> Self {
        self.strict_enumeration = true;
        self
    }

    /// Override the directory blocklist this reader's walk prunes by.
    ///
    /// nw-436: `list_files` used to prune EVERY caller's walk by
    /// [`crate::index::SKIP_DIRS`] unconditionally — a list curated for source
    /// repos (`.claude`, `.superpowers`, `node_modules`, `vendor`, ...). The
    /// vault indexer shares this reader but is not a source repo: a vault's
    /// `.claude/skills/*.md` are notes the user wrote. `index_md.rs` already
    /// maintained its own, smaller `SKIP_DIRS` for exactly this reason, but the
    /// reader ignored it, so a vault's `.claude/` was pruned before
    /// `index_md.rs`'s post-filter ever ran, silently and with no disclosure.
    /// Call this with that vault-specific list so the walk — and therefore the
    /// disclosure it now feeds — reflects vault semantics instead of code ones.
    pub fn with_skip_dirs(mut self, skip_dirs: &'static [&'static str]) -> Self {
        self.skip_dirs = skip_dirs;
        self
    }

    /// Opt this repo back in to directory names the default blocklist prunes.
    ///
    /// nw-325 (C.3): reuses the per-repo config surface that `excluding`
    /// already occupies, in the opposite direction. `unskip = ["public"]` says
    /// "in THIS repo that directory is source".
    pub fn unskipping(mut self, names: &[String]) -> Self {
        self.unskip = names.iter().map(|n| n.trim().to_string()).collect();
        self
    }

    /// Attach `[[repos]] exclude` globs. These are matched against
    /// repo-relative paths and are the ONLY way to skip code that git itself
    /// tracks — `.gitignore`/`.git/info/exclude` already cover everything git
    /// ignores, and the walker honours those.
    ///
    /// An invalid glob is an error rather than a silently-dropped pattern: a
    /// typo that quietly indexed a vendored tree is the failure this exists to
    /// prevent.
    pub fn excluding(mut self, globs: &[String]) -> Result<Self> {
        if globs.is_empty() {
            return Ok(self);
        }
        self.exclude_patterns = globs.to_vec();
        let mut builder = GlobSetBuilder::new();
        let mut dir_builder = GlobSetBuilder::new();
        for g in globs {
            builder.add(Glob::new(g).with_context(|| format!("invalid exclude glob {g:?}"))?);

            // Derive the directory this pattern encloses so the walk can be
            // pruned. `big/**` -> `big`; a pattern naming a directory outright
            // (`docs/vendor`) already prunes via itself.
            let dir_pattern = g.strip_suffix("/**").unwrap_or(g);
            dir_builder.add(
                Glob::new(dir_pattern).with_context(|| format!("invalid exclude glob {g:?}"))?,
            );
        }
        self.excludes = Some(builder.build().context("build exclude globset")?);
        self.dir_excludes = Some(dir_builder.build().context("build exclude globset")?);
        Ok(self)
    }

    /// The compiled repository policy for watcher events, including deleted
    /// paths that cannot be rediscovered by a filesystem walk.
    pub fn accepts_path(&self, rel: &Path) -> bool {
        !ContentReader::skips_path(self, rel) && !self.matches_exclude(rel)
    }

    /// Whether a configured `[[repos]] exclude` glob names `rel` or a
    /// directory enclosing it.
    ///
    /// nw-908: the ONE implementation of the exclude predicate. The bare-clone
    /// reader holds a `FilesystemReader` as its policy and asks this, so a
    /// server-indexed repo and a locally indexed one cannot disagree about
    /// which tracked files an operator excluded.
    pub(crate) fn matches_exclude(&self, rel: &Path) -> bool {
        self.excludes.as_ref().is_some_and(|gs| gs.is_match(rel))
            || rel.ancestors().skip(1).any(|dir| {
                !dir.as_os_str().is_empty() && dir_is_excluded(self.dir_excludes.as_ref(), dir)
            })
    }

    /// Repo-relative paths in git's index, or `None` when this root is not a
    /// git working tree or git could not answer. Computed once per reader.
    ///
    /// nw-394. `None` and `Some(empty)` mean different things and must not be
    /// collapsed: "git has no opinion here" versus "git tracks nothing here".
    /// Only the second is evidence of anything, and neither produces an error —
    /// a missing or broken git is a reason to say less, never a reason to fail
    /// an index that otherwise succeeded.
    fn git_tracked_files(&self) -> Option<&HashSet<PathBuf>> {
        self.tracked_files
            .get_or_init(|| load_git_tracked_files(&self.repo_path))
            .as_ref()
    }

    /// Record every git-TRACKED source file the walk did not enumerate.
    ///
    /// nw-394 — see [`TRACKED_BUT_IGNORED_REASON`] for the divergence and for
    /// why this discloses rather than re-admits.
    ///
    /// FOUR SUPPRESSIONS, each closing a false positive that would have made
    /// the gate fire on a correct index:
    ///
    ///  1. `SKIP_DIRS` paths. A committed `vendor/v.py` is tracked and absent,
    ///     but it is absent because of skip-dir policy, is already disclosed at
    ///     DIRECTORY granularity by the `filter_entry` recorder, and has a
    ///     different remedy (`[[repos]] unskip`). Reporting it twice under two
    ///     reasons would make the two rows contradict each other. `unskip` is
    ///     consulted here for the same reason the walk consults it.
    ///  2. `[[repos]] exclude`, per-file and per-directory. That is the user
    ///     asking for this file to be absent; nw-387 established that telling
    ///     someone their deliberate configuration degraded their coverage is a
    ///     defect, not a disclosure.
    ///  3. Non-parseable paths. `git ls-files` lists PNGs, licences and lock
    ///     files; none of them would have produced a symbol had the walk seen
    ///     them, so their absence is not a coverage loss and reporting it would
    ///     bury the real rows.
    ///  4. Paths with no regular file on disk. `ls-files --cached` reports the
    ///     INDEX, so it lists files deleted from the working tree, and a
    ///     tracked symlink is not enumerated by a `follow_links(false)` walk
    ///     either. `symlink_metadata` (not `metadata`) is what keeps the
    ///     symlink case out — the latter follows the link and would report the
    ///     target's type.
    ///
    /// What survives all four is the exact nw-394 population: a file git
    /// tracks, that would have contributed symbols, that no policy of ours
    /// removed, that exists on disk, and that the walk still did not yield.
    fn record_tracked_but_ignored(&self, enumerated: &[PathBuf]) {
        let Some(tracked) = self.git_tracked_files() else {
            return;
        };
        let seen: HashSet<&Path> = enumerated.iter().map(PathBuf::as_path).collect();
        // nw-651: a FIFTH suppression. A tracked file below a directory the
        // walk could not read is already disclosed at directory granularity
        // (`UNREADABLE_DIR_REASON`) with the remedy that works; reporting it
        // again as "gitignored" would hand out a `.gitignore` fix for a
        // permissions problem. Usually `symlink_metadata` below already fails
        // for it, but not for an execute-only (`0o100`) directory.
        let unreadable: Vec<PathBuf> = self
            .skipped_dirs()
            .into_iter()
            .filter(|row| row.reason == UNREADABLE_DIR_REASON)
            .map(|row| PathBuf::from(row.path))
            .collect();
        let mut rows: Vec<SkippedDir> = tracked
            .iter()
            .filter(|rel| !seen.contains(rel.as_path()))
            .filter(|rel| crate::index::is_parseable(rel))
            // nw-436: consult THIS reader's own `skip_dirs` (which may be the
            // vault list, not `crate::index::SKIP_DIRS`) rather than the
            // hardcoded code blocklist — otherwise a name this reader was
            // configured to NOT prune (e.g. `.claude` for a vault) would still
            // suppress its nw-394 disclosure here, on the theory that it was
            // "already disclosed at directory granularity", when for this
            // reader it was never pruned at all.
            .filter(|rel| !ContentReader::skips_path(self, rel))
            .filter(|rel| !self.excludes.as_ref().is_some_and(|gs| gs.is_match(rel)))
            .filter(|rel| {
                !rel.ancestors().skip(1).any(|dir| {
                    !dir.as_os_str().is_empty() && dir_is_excluded(self.dir_excludes.as_ref(), dir)
                })
            })
            .filter(|rel| !unreadable.iter().any(|dir| rel.starts_with(dir)))
            .filter(|rel| {
                std::fs::symlink_metadata(self.repo_path.join(rel))
                    .is_ok_and(|meta| meta.file_type().is_file())
            })
            .map(|rel| SkippedDir {
                path: rel.to_string_lossy().into_owned(),
                reason: TRACKED_BUT_IGNORED_REASON.to_string(),
                matched_pattern: None,
                detail: None,
            })
            .collect();
        if rows.is_empty() {
            return;
        }
        // Deterministic order: `skipped_files` is printed and asserted on, and
        // a HashSet iteration order would make the report reshuffle run to run
        // over an unchanged repo.
        rows.sort_by(|a, b| a.path.cmp(&b.path));
        if let Ok(mut recorded) = self.skipped_dirs.lock() {
            recorded.extend(rows);
        }
    }
}

/// Ask git which repo-relative paths it tracks under `root`.
///
/// nw-394. Free rather than a method so it is testable against any directory,
/// and deliberately total: every failure mode returns `None`.
///
/// The `.git` probe is a GUARD, not an optimisation. Without it, a `root` that
/// merely sits inside some other repository would make git answer about THAT
/// repository, and every path it named would be reported as a coverage loss of
/// this one. `.exists()` rather than `.is_dir()` because a linked worktree and
/// a submodule both carry `.git` as a FILE.
///
/// Paths are emitted NUL-separated (`-z`), so no unquoting is needed and a
/// filename containing a newline or a quote cannot desynchronise the parse.
/// `--cached` is the index, which is the whole point: it is the one view that
/// knows a gitignored file was committed anyway.
fn load_git_tracked_files(root: &Path) -> Option<HashSet<PathBuf>> {
    if !root.join(".git").exists() {
        return None;
    }
    let mut cmd = git_for_registered_checkout(root);
    cmd.args(["ls-files", "-z", "--cached"]);
    // Bounded: `ls-files` is a local index read with no network, but an index
    // this run cannot read is a reason to disclose nothing, never a reason to
    // park the whole index forever.
    let output = run_git_with_timeout(cmd, Duration::from_secs(60)).ok()?;
    if !output.status.success() {
        return None;
    }
    Some(
        output
            .stdout
            .split(|&b| b == 0)
            .filter(|record| !record.is_empty())
            .map(|record| PathBuf::from(String::from_utf8_lossy(record).into_owned()))
            .collect(),
    )
}

impl ContentReader for FilesystemReader {
    fn eligibility_fingerprint(&self) -> String {
        let mut excludes = self.exclude_patterns.clone();
        excludes.sort();
        excludes.dedup();
        let mut unskip: Vec<_> = self.unskip.iter().collect();
        unskip.sort();
        // Version 2 (nw-652): `target` stopped being pruned by name alone, so
        // a graph built under version 1 is missing every non-build `target/`.
        // A changed fingerprint makes the next incremental run fall back to a
        // full index, which is what restores them without a manual `--force`.
        crate::hash::blake3_hex(&serde_json::json!({
            "version": 2, "excludes": excludes, "unskip": unskip,
            "skip_dirs": self.skip_dirs, "max_source_file_bytes": self.limits.max_source_file_bytes(),
        }).to_string())
    }

    /// Version 1: the same payload before nw-652 (only the version differs).
    fn superseded_eligibility_fingerprints(&self) -> Vec<String> {
        let mut excludes = self.exclude_patterns.clone();
        excludes.sort();
        excludes.dedup();
        let mut unskip: Vec<_> = self.unskip.iter().collect();
        unskip.sort();
        vec![crate::hash::blake3_hex(&serde_json::json!({
            "version": 1, "excludes": excludes, "unskip": unskip,
            "skip_dirs": self.skip_dirs, "max_source_file_bytes": self.limits.max_source_file_bytes(),
        }).to_string())]
    }

    fn accepts_path(&self, rel: &Path) -> bool {
        FilesystemReader::accepts_path(self, rel)
    }

    fn has_file(&self, rel_path: &Path) -> bool {
        let path = self.repo_path.join(rel_path);
        self.observe_file(&path);
        path.is_file()
    }

    /// `read_file` reports a stat failure as text, so absence is decided here
    /// from a typed `NotFound`; any other stat failure is an error.
    ///
    /// Decoded STRICTLY (nw-684 Task 5c): this reads policy files such as
    /// `.brainignore`, where `read_file`'s lossy decode (right for source,
    /// nw-190) would silently turn an invalid byte into U+FFFD and change a
    /// pattern. Invalid UTF-8 is an error carrying a typed
    /// [`std::string::FromUtf8Error`].
    fn read_optional_file(&self, rel_path: &Path) -> Result<Option<String>> {
        self.observe_file(&self.repo_path.join(rel_path));
        let abs = self.contained_path(rel_path)?;
        let metadata = match std::fs::metadata(&abs) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => {
                return Err(error).with_context(|| format!("stat {}", abs.display()));
            }
        };
        if !metadata.is_file() {
            return Err(NotARegularFile {
                path: rel_path.display().to_string(),
                kind: if metadata.is_dir() {
                    "a directory".to_string()
                } else {
                    "a special file".to_string()
                },
            }
            .into());
        }
        let limit = self.limits.max_source_file_bytes();
        if metadata.len() > limit {
            return Err(SourceTooLarge {
                path: rel_path.display().to_string(),
                observed_bytes: metadata.len(),
                limit_bytes: limit,
            }
            .into());
        }
        let file = std::fs::File::open(&abs).with_context(|| format!("open {}", abs.display()))?;
        let mut bytes = Vec::new();
        file.take(limit + 1)
            .read_to_end(&mut bytes)
            .with_context(|| format!("read {}", abs.display()))?;
        if bytes.len() as u64 > limit {
            return Err(SourceTooLarge {
                path: rel_path.display().to_string(),
                observed_bytes: bytes.len() as u64,
                limit_bytes: limit,
            }
            .into());
        }
        String::from_utf8(bytes)
            .map(Some)
            .with_context(|| format!("non-utf8 content in {}", rel_path.display()))
    }

    /// This reader's OWN blocklist (nw-436: it may be the vault list), not
    /// `crate::index::SKIP_DIRS` — the same list its walk prunes with.
    fn skips_path(&self, rel_path: &Path) -> bool {
        crate::index::path_in_skip_dirs(rel_path, self.skip_dirs, &self.unskip, &|probe| {
            self.has_file(probe)
        })
    }

    fn read_file(&self, rel_path: &Path) -> Result<String> {
        self.read_file_with_utf8_quality(rel_path)
            .map(|(source, _)| source)
    }

    fn read_file_with_utf8_quality(&self, rel_path: &Path) -> Result<(String, Option<bool>)> {
        self.observe_file(&self.repo_path.join(rel_path));
        let abs = self.contained_path(rel_path)?;
        let observed_bytes = std::fs::metadata(&abs)
            .map_err(|e| io_read_error("stat", &abs, e))?
            .len();
        if observed_bytes > self.limits.max_source_file_bytes() {
            return Err(SourceTooLarge {
                path: rel_path.display().to_string(),
                observed_bytes,
                limit_bytes: self.limits.max_source_file_bytes(),
            }
            .into());
        }
        // Bound the actual read as well as the metadata preflight so a file
        // that grows between stat and read cannot force an unbounded allocation.
        let file = std::fs::File::open(&abs).map_err(|e| io_read_error("open", &abs, e))?;
        let mut bounded = file.take(self.limits.max_source_file_bytes() + 1);
        // nw-190: read bytes and decode lossily rather than read_to_string, which
        // hard-errors on invalid UTF-8. Every call site propagates that error with
        // `?`, so ONE bad file aborted the whole repository index -- a reporter lost
        // ~350k symbols because exactly one of 2,429 non-UTF-8 tracked files had a
        // parseable source extension.
        //
        // from_utf8_lossy returns Cow::Borrowed with NO allocation when the input is
        // already valid UTF-8, so the overwhelmingly common path costs nothing; only
        // a file that genuinely contains invalid bytes allocates, and those bytes
        // become U+FFFD. A stray Latin-1 byte in a legacy JS comment therefore still
        // yields that file's symbols.
        let mut raw = Vec::new();
        bounded
            .read_to_end(&mut raw)
            .map_err(|e| io_read_error("read", &abs, e))?;
        let lossy = std::str::from_utf8(&raw).is_err();
        let source = decode_source_bytes(rel_path, raw)?;
        if source.len() as u64 > self.limits.max_source_file_bytes() {
            return Err(SourceTooLarge {
                path: rel_path.display().to_string(),
                observed_bytes: observed_bytes.max(source.len() as u64),
                limit_bytes: self.limits.max_source_file_bytes(),
            }
            .into());
        }
        Ok((source, Some(lossy)))
    }

    fn list_files(&self) -> Result<Vec<PathBuf>> {
        use ignore::WalkBuilder;

        // Enumeration failure is not emptiness (nw-287).
        //
        // `WalkBuilder` surfaces an unreadable ROOT as a single `Err` item and
        // no entries, and the per-entry arm below downgrades every walk error
        // to a `tracing::warn!` — invisible at the CLI's default log level. So
        // `list_files` returned `Ok(vec![])` for a vault it could not read at
        // all. The markdown refresh treats its scan as the AUTHORITATIVE new
        // state of the vault and `bulk_vault_reindex_write` deletes the old
        // one first, which makes "not observed" and "deleted" the same input:
        // a `chmod 000` vault directory silently emptied the graph and reported
        // rc=0.
        //
        // Probing `read_dir` up front is deterministic and does not depend on
        // how `ignore` chooses to surface the failure. A per-entry error BELOW
        // the root keeps its `continue` — one unreadable child is a
        // partial-coverage problem, not a failure to enumerate the tree.
        std::fs::read_dir(&self.repo_path).with_context(|| {
            format!(
                "cannot enumerate {} — refusing to report an unreadable directory as empty",
                self.repo_path.display()
            )
        })?;

        let mut files = Vec::new();
        let root = self.repo_path.clone();
        let dir_excludes = self.dir_excludes.clone();
        let unskip = self.unskip.clone();
        // nw-436: this reader's OWN blocklist, not `crate::index::SKIP_DIRS`
        // unconditionally. `&'static [&'static str]` is `Copy`, so this moves a
        // reference into the `'static` closure below with no lifetime issue —
        // see `Self::skip_dirs`'s doc comment for why this must vary by caller.
        let skip_dirs = self.skip_dirs;
        let recorded = std::sync::Arc::clone(&self.skipped_dirs);
        if let Ok(mut pruned) = recorded.lock() {
            pruned.clear();
        }
        let record = std::sync::Arc::clone(&recorded);
        let record_root = self.repo_path.clone();
        let observation = self.observation.clone();
        if let Some(observation) = &observation {
            observation.observe(&self.repo_path, false);
            observation.observe(&self.repo_path.join(".gitignore"), true);
            observation.observe(&self.repo_path.join(".ignore"), true);
        }
        let mut builder = WalkBuilder::new(&self.repo_path);
        builder.current_dir(&self.repo_path);
        // The walker's own Git admin-file parser cannot handle separate Git
        // directories, relative links, or newlines. Let Git resolve the
        // checkout-local path. Explicit ignores are lower priority than any
        // nested .gitignore; register global rules first so the shared
        // exclude retains its higher precedence within explicit rules.
        let shared_git_dir = crate::git_cmd::uses_shared_git_excludes(&self.repo_path);
        if shared_git_dir {
            let exclude =
                crate::git_cmd::registered_checkout_git_path(&self.repo_path, "info/exclude")?;
            if let Some(path) = ignore::gitignore::gitconfig_excludes_path()
                && path.exists()
                && let Some(error) = builder.add_ignore(&path)
            {
                self.record_walk_rows(classify_walk_error(&error, &self.repo_path));
            }
            if let Some(bytes) = crate::git_cmd::read_shared_git_exclude(&exclude)? {
                // WalkBuilder::add_ignore opens its argument again. Feed it a
                // private immutable copy of the verified bytes, so a rename
                // to a FIFO at the original path cannot block enumeration.
                // The builder anchors these explicit rules at current_dir,
                // not the ignore file's temporary location.
                let snapshot_dir = tempfile::tempdir().context("snapshot shared Git exclude")?;
                let snapshot = snapshot_dir.path().join(".gitignore");
                std::fs::write(&snapshot, bytes).context("write shared Git exclude snapshot")?;
                if let Some(error) = builder.add_ignore(&snapshot) {
                    let mut rows = classify_walk_error(&error, &self.repo_path);
                    for row in &mut rows {
                        row.path = walk_row_path(Some(&exclude), &self.repo_path);
                    }
                    self.record_walk_rows(rows);
                }
            }
        }
        let walker = builder
            // Git anchors global-excludes patterns at the worktree top; the
            // `ignore` crate anchors them at the process CWD unless told, so
            // `sub/deep/a.ts` in `~/.config/git/ignore` never matched.
            .current_dir(&self.repo_path)
            .follow_links(false)
            .hidden(false)
            .git_ignore(true)
            .git_global(!shared_git_dir)
            .git_exclude(!shared_git_dir)
            .filter_entry(move |e| {
                if e.file_type().is_some_and(|ft| ft.is_dir()) {
                    // nw-325: every prune is RECORDED. Where the default is
                    // right (`dist`) the absence is now disclosed instead of
                    // silent; where it is wrong the user can see it and reach
                    // for `unskip`. The harm this closes is not the skip, it is
                    // that `impact` stopped at a bridge and read as "nothing
                    // further calls this".
                    let note = |reason: &str| {
                        if let Ok(rel) = e.path().strip_prefix(&record_root)
                            && let Ok(mut pruned) = record.lock()
                        {
                            pruned.push(SkippedDir {
                                path: rel.to_string_lossy().into_owned(),
                                reason: reason.to_string(),
                                matched_pattern: None,
                                detail: None,
                            });
                        }
                    };
                    // nw-652: the same gate `skips_path` applies, probed on
                    // the absolute entry path, so a `src/screens/target/` with
                    // no build manifest beside it is walked, not pruned.
                    if let Some(name) = e.file_name().to_str()
                        && skip_dirs.contains(&name)
                        && !unskip.contains(name)
                        && crate::index::skip_dir_applies(e.path(), name, &|probe| {
                            if let Some(observation) = &observation {
                                observation.observe(probe, true);
                            }
                            probe.is_file()
                        })
                    {
                        note(name);
                        return false;
                    }
                    if let Ok(rel) = e.path().strip_prefix(&root)
                        && !rel.as_os_str().is_empty()
                        && dir_is_excluded(dir_excludes.as_ref(), rel)
                    {
                        note(CONFIGURED_EXCLUDE_REASON);
                        return false;
                    }
                    // A pruned subtree contributes neither files nor local
                    // ignore rules. Its internal metadata can change freely.
                    if let Some(observation) = &observation {
                        observation.observe(e.path(), false);
                        observation.observe(&e.path().join(".gitignore"), true);
                        observation.observe(&e.path().join(".ignore"), true);
                    }
                }
                true
            })
            .build();

        let scan_started = std::time::Instant::now();
        let mut scanned = 0usize;
        for entry in walker {
            scanned += 1;
            if self.strict_enumeration
                && (scanned > 200_000 || scan_started.elapsed() > Duration::from_secs(60))
            {
                anyhow::bail!(
                    "manifest source inventory exceeded 200000 entries or its 60-second cooperative deadline"
                );
            }
            let entry = match entry {
                Ok(e) => e,
                Err(err) => {
                    if self.strict_enumeration {
                        return Err(anyhow::anyhow!("incomplete source inventory: {err}"));
                    }
                    tracing::warn!("walk error: {err}");
                    // nw-651: disclose, don't just log — classified by cause
                    // (see `classify_walk_error`).
                    self.record_walk_rows(classify_walk_error(&err, &self.repo_path));
                    continue;
                }
            };
            // nw-651 review: an ignore file in a directory the walk DID read
            // rides on the `Ok` entry instead of an `Err` item, and was
            // dropped without a trace. Same classification, same channel.
            if let Some(err) = entry.error() {
                tracing::warn!("walk ignore-file error: {err}");
                self.record_walk_rows(classify_walk_error(err, &self.repo_path));
            }
            if entry.file_type().is_some_and(is_unfollowed_symlink)
                && let Ok(rel) = entry.path().strip_prefix(&self.repo_path)
            {
                if let Ok(mut pruned) = self.skipped_dirs.lock() {
                    pruned.push(symlink_row(entry.path(), rel));
                }
                continue;
            }
            if entry.file_type().is_some_and(|ft| ft.is_file())
                && let Ok(rel) = entry.path().strip_prefix(&self.repo_path)
            {
                // nw-437: a FILE-shaped `[[repos]] exclude` glob is tested here,
                // below `filter_entry` — the directory-level prune above cuts a
                // subtree before enumeration ever reaches this loop, but a
                // pattern like `other.rs` names no directory to prune, so the
                // file is filtered per-entry instead. That used to just
                // `continue`, silently: the file was gone from the graph while
                // `skipped_files` stayed empty and `coverage_status` read
                // "complete". Record it through the SAME channel the directory
                // case uses, so both shapes reach `index::disclose_pruned_dir`.
                if let Some(gs) = self.excludes.as_ref() {
                    let matches = gs.matches(rel);
                    if !matches.is_empty() {
                        let matched_pattern = matches
                            .first()
                            .and_then(|&i| self.exclude_patterns.get(i))
                            .cloned();
                        if let Ok(mut pruned) = self.skipped_dirs.lock() {
                            pruned.push(SkippedDir {
                                path: rel.to_string_lossy().into_owned(),
                                reason: CONFIGURED_FILE_EXCLUDE_REASON.to_string(),
                                matched_pattern,
                                detail: None,
                            });
                        }
                        continue;
                    }
                }
                files.push(rel.to_path_buf());
            }
        }
        // nw-394: ADD THE GIT-TRACKED-BUT-GITIGNORED DROPS TO THE SAME CHANNEL.
        //
        // This is the second population of paths that never reach the per-file
        // `SkippedFile` route, and for the same structural reason as nw-325's
        // pruned directories: they are removed BEFORE enumeration, so no
        // `ParseOutcome::Skipped` can ever describe them. nw-387's drain site
        // in `index::index_into_store_with_write_gate` says in as many words
        // that this channel is "deliberately not scoped to `SKIP_DIRS` alone"
        // and that nw-394 "needs to add its own rows to exactly this list" —
        // this is that.
        //
        // MUST STAY AFTER THE WALK AND INSIDE `list_files`. It compares against
        // `files`, and the recorder it appends to is cleared at the top of
        // every `list_files` call, so both halves of the answer describe one
        // walk. Every existing drain site reads the recorder immediately after
        // `list_files` and therefore picks these rows up with no change.
        if !self.strict_enumeration {
            self.record_tracked_but_ignored(&files);
        }
        Ok(files)
    }

    fn file_meta_nanos(&self, rel_path: &Path) -> Result<Option<(u64, u64)>> {
        let abs = self.repo_path.join(rel_path);
        self.observe_file(&abs);
        let meta = std::fs::metadata(&abs)?;
        // Nanoseconds, deliberately. See the trait doc: truncating to seconds
        // here is what made same-second edits permanently invisible (nw-200).
        let mtime = meta
            .modified()
            .unwrap_or(std::time::SystemTime::UNIX_EPOCH)
            .duration_since(std::time::SystemTime::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
            .min(u128::from(u64::MAX)) as u64;
        Ok(Some((mtime, meta.len())))
    }

    fn root(&self) -> &Path {
        &self.repo_path
    }

    fn version_id(&self) -> &str {
        "local"
    }

    fn max_source_file_bytes(&self) -> u64 {
        self.limits.max_source_file_bytes()
    }

    /// The prunes recorded by the most recent [`Self::list_files`].
    ///
    /// nw-387: lives on the trait impl, not as an inherent method, so the
    /// indexer's `&dyn ContentReader` can actually call it. An inherent method
    /// here would compile, satisfy the existing test, and remain unreachable
    /// from the only place that needed it — which is precisely how nw-325
    /// shipped half-done.
    fn exclusion_inventory(&self) -> ExclusionInventory {
        let tracked_files = if self.excludes.is_none() {
            Some(0)
        } else {
            self.git_tracked_files().map(|files| {
                files
                    .iter()
                    .filter(|rel| {
                        self.excludes.as_ref().is_some_and(|gs| gs.is_match(rel))
                            || rel.ancestors().skip(1).any(|dir| {
                                !dir.as_os_str().is_empty()
                                    && dir_is_excluded(self.dir_excludes.as_ref(), dir)
                            })
                    })
                    .count()
            })
        };
        let mut observed_paths: Vec<_> = self
            .skipped_dirs()
            .into_iter()
            .filter(|row| {
                matches!(
                    row.reason.as_str(),
                    CONFIGURED_EXCLUDE_REASON | CONFIGURED_FILE_EXCLUDE_REASON
                )
            })
            .map(|row| row.path)
            .collect();
        observed_paths.sort();
        observed_paths.dedup();
        ExclusionInventory {
            patterns: self.exclude_patterns.clone(),
            tracked_files,
            observed_paths,
        }
    }

    fn skipped_dirs(&self) -> Vec<SkippedDir> {
        self.skipped_dirs
            .lock()
            .map(|v| v.clone())
            .unwrap_or_default()
    }

    /// nw-418: the set this reader's own walk consults, handed to the
    /// incremental route so both routes decide with the same data. See the
    /// trait doc for why it travels on the reader.
    fn unskipped_skip_dirs(&self) -> &std::collections::HashSet<String> {
        &self.unskip
    }
}

/// One object resolved from the `git cat-file --batch` stream.
enum BatchObject {
    /// Object found — its full content as raw bytes.
    Found(Vec<u8>),
    /// Git reported `<spec> missing` — no such object/path at this revision.
    Missing,
    /// The object's git-reported size exceeded the reader's source limit. Its bytes
    /// were read-and-discarded (never materialized) to keep the stream framed;
    /// the caller skips the file, mirroring the filesystem oversized-file guard.
    TooLarge(u64),
}

/// Read and discard exactly `n` bytes from `r` using a small fixed buffer, so an
/// oversized object is never materialized in memory. Keeps the `cat-file --batch`
/// stream framed after a skipped blob. Pure (testable against any `Read`).
fn discard_exact<R: Read>(r: &mut R, mut n: usize) -> std::io::Result<()> {
    let mut buf = [0u8; 8192];
    while n > 0 {
        let want = n.min(buf.len());
        r.read_exact(&mut buf[..want])?;
        n -= want;
    }
    Ok(())
}

/// Blob oids per prefetch `git fetch` run: 1000 x 41 bytes keeps the command
/// line far below `ARG_MAX`.
const PREFETCH_CHUNK: usize = 1000;

/// A persistent, pooled `git cat-file --batch` subprocess.
///
/// Spawned once per [`GitBareReader`] (lazily, on the first read) and reused for
/// every file read, so a full index pass over an N-file repo forks a single git
/// process instead of N. Each request writes one `<sha>:<path>` line and reads
/// back the framed response (`<oid> <type> <size>\n`, then `<size>` bytes, then a
/// trailing newline).
struct CatFileBatch {
    child: Child,
    stdin: BufWriter<ChildStdin>,
    /// Parsed responses produced by the dedicated reader thread, in request
    /// order. `request` writes one spec to `stdin`, then `recv_timeout`s here so
    /// a wedged git read can never block the caller past [`CAT_FILE_READ_TIMEOUT`].
    responses: mpsc::Receiver<Result<BatchObject>>,
    /// Handle to the reader thread. Joined on drop (after the child is killed,
    /// which closes its stdout and unblocks the thread) so no thread leaks.
    reader: Option<JoinHandle<()>>,
}

impl CatFileBatch {
    /// Spawn `git -C <bare_path> cat-file --batch` with piped stdin/stdout, plus
    /// a dedicated reader thread that owns stdout and parses framed responses.
    fn spawn(mut cmd: Command, max_source_file_bytes: u64) -> Result<Self> {
        // The pooled batch process is long-lived with an interactive stdin/stdout
        // protocol, so it can't go through `run_git_with_timeout` (which nulls
        // stdin and drains stdout to EOF). Its read deadline is enforced per
        // request via `CAT_FILE_READ_TIMEOUT`. Still isolate it from the host's
        // system/global git config. The caller supplies the command so server
        // reads retain the same credentials and SSRF pins as ordinary fetches.
        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        let mut child = cmd
            .spawn()
            .context("failed to spawn git cat-file --batch")?;
        let stdin = child
            .stdin
            .take()
            .context("cat-file --batch child has no stdin")?;
        let stdout = child
            .stdout
            .take()
            .context("cat-file --batch child has no stdout")?;

        // The reader thread owns stdout so the blocking `read_line`/`read_exact`
        // calls happen off the request path; `request` only writes stdin and
        // waits on the channel with a deadline.
        let (tx, rx) = mpsc::channel();
        let reader = std::thread::Builder::new()
            .name("cat-file-batch-reader".to_string())
            .spawn(move || read_loop(BufReader::new(stdout), tx, max_source_file_bytes))
            .context("failed to spawn cat-file --batch reader thread")?;

        Ok(Self {
            child,
            stdin: BufWriter::new(stdin),
            responses: rx,
            reader: Some(reader),
        })
    }

    /// Resolve one object by its `<sha>:<path>` spec.
    ///
    /// Returns `Ok(BatchObject::Missing)` when git reports the path missing,
    /// `Ok(BatchObject::TooLarge)` when the blob exceeds the size cap, and
    /// `Err` for I/O failures or a read timeout (the batch process has died or
    /// hung), so the caller can fall back to a one-shot `git show`.
    fn request(&mut self, sha: &str, rel_path: &Path) -> Result<BatchObject> {
        // `cat-file --batch` is line-delimited: a path containing a newline (git
        // permits it) would split into two request lines, so git emits two framed
        // responses and every subsequent read on this pooled process returns the
        // prior read's content (permanent desync). Refuse such a path — the file
        // is skipped (Err → caller's skip branch) but the stream stays framed.
        let spec = format!("{}:{}", sha, rel_path.display());
        if spec.contains('\n') || spec.contains('\r') {
            anyhow::bail!(
                "skipping path with embedded newline (unsupported by cat-file --batch): {}",
                rel_path.display()
            );
        }
        // Send the request line: "<sha>:<path>\n".
        writeln!(self.stdin, "{spec}").context("write request to cat-file --batch")?;
        self.stdin.flush().context("flush cat-file --batch stdin")?;

        // Wait for the reader thread's parsed response, but never longer than
        // CAT_FILE_READ_TIMEOUT — a hung-but-alive git must not wedge the Mutex.
        match self.responses.recv_timeout(CAT_FILE_READ_TIMEOUT) {
            Ok(result) => result,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                // Kill the child so its stdout closes and the reader thread
                // unblocks and exits (joined on drop). Surface an error so the
                // caller discards this batch and falls back to `git show`.
                let _ = self.child.kill();
                anyhow::bail!(
                    "cat-file --batch read timed out after {}s",
                    CAT_FILE_READ_TIMEOUT.as_secs()
                )
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                anyhow::bail!("cat-file --batch reader thread exited unexpectedly")
            }
        }
    }
}

/// Reader-thread loop: parse framed `cat-file --batch` responses from `stdout`
/// and forward each to `tx` in request order. Stops on the first parse/I/O error
/// (the stream is then desynced or closed) or once the receiver is dropped.
fn read_loop(
    mut stdout: BufReader<ChildStdout>,
    tx: mpsc::Sender<Result<BatchObject>>,
    max_source_file_bytes: u64,
) {
    loop {
        let result = read_one(&mut stdout, max_source_file_bytes);
        let is_err = result.is_err();
        if tx.send(result).is_err() {
            // Receiver gone (the batch was discarded) — nothing left to do.
            break;
        }
        if is_err {
            // The stream is broken or closed; further reads are meaningless.
            break;
        }
    }
}

/// Parse exactly one framed response: `<oid> <type> <size>\n` then `<size>`
/// content bytes and a trailing newline, or `<spec> missing\n`. Blobs over
/// `max_source_file_bytes` are read-and-discarded (not allocated) and reported
/// as [`BatchObject::TooLarge`].
fn read_one(
    stdout: &mut BufReader<ChildStdout>,
    max_source_file_bytes: u64,
) -> Result<BatchObject> {
    // Read the header: "<oid> <type> <size>\n" or "<spec> missing\n".
    let mut header = String::new();
    let n = stdout
        .read_line(&mut header)
        .context("read cat-file --batch header")?;
    if n == 0 {
        anyhow::bail!("cat-file --batch closed its output unexpectedly");
    }
    let header = header.trim_end_matches('\n');
    if header.ends_with(" missing") {
        return Ok(BatchObject::Missing);
    }

    // Object size is the final whitespace-separated field of the header.
    let size: usize = header
        .rsplit(' ')
        .next()
        .and_then(|s| s.parse().ok())
        .with_context(|| format!("malformed cat-file --batch header: {header:?}"))?;

    // Enforce the file-size ceiling. A bare clone has no filesystem size for the
    // scan-phase guard to check (file_meta returns None), so without this an
    // accident- or attacker-sized blob would be allocated whole via vec![0u8;
    // size]. Discard exactly `size` bytes plus the trailing newline to keep the
    // stream framed, but never materialize the blob.
    if size as u64 > max_source_file_bytes {
        discard_exact(stdout, size + 1).context("discard oversized cat-file --batch object")?;
        return Ok(BatchObject::TooLarge(size as u64));
    }

    // Read exactly `size` bytes of content, then consume the trailing newline.
    let mut content = vec![0u8; size];
    stdout
        .read_exact(&mut content)
        .context("read cat-file --batch object content")?;
    let mut newline = [0u8; 1];
    stdout
        .read_exact(&mut newline)
        .context("read cat-file --batch trailing newline")?;

    Ok(BatchObject::Found(content))
}

impl Drop for CatFileBatch {
    fn drop(&mut self) {
        // Kill and reap the child so no zombie git process leaks. Killing it
        // closes the child's stdout, which unblocks the reader thread's pending
        // read so it can exit.
        let _ = self.child.kill();
        let _ = self.child.wait();
        if let Some(reader) = self.reader.take() {
            let _ = reader.join();
        }
    }
}

/// Reads file contents from a bare git clone without a working tree.
///
/// Individual file reads go through a persistent, pooled `git cat-file --batch`
/// subprocess (spawned lazily on first read), falling back to a one-shot
/// `git show <sha>:<path>` if that process cannot be spawned or has died. File
/// listing uses `git ls-tree -r --name-only <sha>`. This avoids needing a
/// checkout — the server only needs transient access to blobs.
pub struct GitBareReader {
    strategy_replacement: Option<nestweaver_store::write::RepoStrategyReplacement>,
    bare_path: PathBuf,
    local_objects_only: bool,
    sha: String,
    limits: IndexLimits,
    /// `[[repos]] exclude` / `unskip` policy (nw-908). A `FilesystemReader`
    /// used purely as the holder of the compiled globs and the unskip set, so
    /// the bare reader asks the SAME matcher the local reader does instead of
    /// carrying a second copy of the rules. It never reads a file.
    policy: FilesystemReader,
    /// `[git] credential_method` for the network fetches this reader makes
    /// (the blob prefetch, nw-832). `None` keeps the credential-less isolation.
    credential_method: Option<String>,
    /// Explicit server read policy; ordinary cached/local readers do not need
    /// an origin or DNS lookup just to read an already-present object.
    guarded_remote_reads: bool,
    /// Lazily-spawned pooled `cat-file --batch` process. `None` until the first
    /// read; reset to `None` if the process dies so the next read re-spawns.
    batch: Mutex<Option<CatFileBatch>>,
}

impl GitBareReader {
    pub fn new(bare_path: &Path, sha: &str) -> Self {
        Self {
            strategy_replacement: None,
            bare_path: bare_path.to_path_buf(),
            local_objects_only: false,
            sha: sha.to_string(),
            limits: IndexLimits::default(),
            policy: FilesystemReader::new(bare_path),
            credential_method: None,
            guarded_remote_reads: false,
            batch: Mutex::new(None),
        }
    }

    pub fn with_limits(bare_path: &Path, sha: &str, limits: IndexLimits) -> Self {
        Self {
            strategy_replacement: None,
            bare_path: bare_path.to_path_buf(),
            local_objects_only: false,
            sha: sha.to_string(),
            limits,
            policy: FilesystemReader::new(bare_path),
            credential_method: None,
            guarded_remote_reads: false,
            batch: Mutex::new(None),
        }
    }

    pub fn with_strategy_replacement(
        mut self,
        replacement: nestweaver_store::write::RepoStrategyReplacement,
    ) -> Self {
        self.strategy_replacement = Some(replacement);
        self
    }

    /// Apply the server's guarded Git policy to prefetches and lazy reads.
    /// Calling this, including with `None`, makes reads/probes strictly
    /// offline. Missing blobs use explicit fetches with the same origin guard,
    /// IP pins and credential isolation as clone/fetch. Plain local readers
    /// retain their existing behavior.
    pub fn with_credential_method(mut self, method: Option<String>) -> Self {
        self.credential_method = method;
        self.guarded_remote_reads = true;
        self
    }

    fn read_command(&self, operands: &[&str]) -> Result<Command> {
        let mut cmd = Command::new("git");
        apply_git_isolation(&mut cmd);
        if self.guarded_remote_reads || self.local_objects_only {
            // Server reads are strictly local too. Never ask DNS or attach
            // credentials just to inspect a tree or an already-present blob.
            // On old Git, the transport allowlist is the backstop when the
            // no-lazy-fetch env variable is ignored. Missing blobs are fetched
            // explicitly through BareClone below, with a freshly guarded origin.
            cmd.env("GIT_NO_LAZY_FETCH", "1")
                .env("GIT_ALLOW_PROTOCOL", "");
        }
        cmd.arg("-C").arg(&self.bare_path).args(operands);
        Ok(cmd)
    }

    /// Attach `[[repos]] exclude` globs (nw-908), matched exactly as
    /// [`FilesystemReader::excluding`] matches them.
    pub fn excluding(mut self, globs: &[String]) -> Result<Self> {
        self.policy = self.policy.excluding(globs)?;
        Ok(self)
    }

    /// Re-admit `SKIP_DIRS` names for this repo (`[[repos]] unskip`, nw-908).
    pub fn unskipping(mut self, names: &[String]) -> Self {
        self.policy = self.policy.unskipping(names);
        self
    }

    /// Repair never fetches missing promisor blobs or unknown remotes.
    pub fn local_objects_only(mut self) -> Self {
        self.local_objects_only = true;
        self
    }

    /// Resolve HEAD of the bare repo to a full SHA.
    pub fn from_head(bare_path: &Path) -> Result<Self> {
        Self::from_head_with_limits(bare_path, IndexLimits::default())
    }

    /// Resolve HEAD while applying the configured source-file limit.
    pub fn from_head_with_limits(bare_path: &Path, limits: IndexLimits) -> Result<Self> {
        let mut cmd = Command::new("git");
        cmd.args(["-C", &bare_path.display().to_string(), "rev-parse", "HEAD"]);
        let output = run_git_with_timeout(cmd, git_net_timeout())
            .context("failed to run git rev-parse HEAD")?;
        if !output.status.success() {
            anyhow::bail!(
                "git rev-parse HEAD failed: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
        let sha = String::from_utf8(output.stdout)
            .context("non-utf8 SHA")?
            .trim()
            .to_string();
        Ok(Self::with_limits(bare_path, &sha, limits))
    }

    /// `git ls-tree -z <sha> -- <rel>`: the tree entry for one path (empty
    /// stdout when the path is absent from the commit).
    fn ls_tree_entry(&self, rel_path: &Path) -> Result<std::process::Output> {
        let mut cmd = self.read_command(&["ls-tree", "-z", &self.sha, "--"])?;
        cmd.arg(rel_path);
        run_git_with_timeout(cmd, git_net_timeout())
            .with_context(|| format!("git ls-tree {} -- {}", self.sha, rel_path.display()))
    }

    /// Fetch the blobs behind `wanted` in as few `git fetch` runs as possible
    /// (nw-832).
    ///
    /// A blobless bare clone (`--filter=blob:none`) holds trees but no file
    /// bodies, and `cat-file --batch` lazy-fetches each missing blob in its own
    /// `git fetch` child, which over ssh is a fresh handshake per file (~1
    /// file/s measured on a real server; 26s for 300 files even over a local
    /// `file://` remote). Asking for the whole set once turns N fetches into
    /// ceil(N / [`PREFETCH_CHUNK`]).
    ///
    /// Requires git >= 2.29 (`--no-write-fetch-head`). Metadata probes disable
    /// every transport as well as requesting no lazy fetch, so older Git
    /// versions that ignore `GIT_NO_LAZY_FETCH` cannot fetch during a probe.
    /// Only the blobs the caller names are
    /// fetched: files the indexer reads for other reasons (build manifests,
    /// OpenAPI specs, anything `wants` rejects) still lazy-fetch individually,
    /// and a file a later `.brainignore` drops may have been fetched needlessly.
    ///
    /// Best-effort by contract: a failed prefetch only means the later reads
    /// lazy-fetch as before, so callers log and carry on. Returns how many
    /// blobs were requested from the remote. Never runs for a
    /// `local_objects_only` reader (repair must not touch the network).
    ///
    /// The fetch is guarded exactly like `BareClone::fetch_branch`: the origin
    /// URL goes through the SSRF guard and the connect IP is pinned. Server
    /// missing-blob reads use this same guarded explicit fetch, never an
    /// implicitly network-capable pooled command.
    pub fn prefetch_blobs(&self, wanted: &[PathBuf]) -> Result<usize> {
        if self.local_objects_only || wanted.is_empty() {
            return Ok(0);
        }
        let git = |args: &[&str]| -> Result<std::process::Output> {
            let mut cmd = self.read_command(args)?;
            cmd.env("GIT_NO_LAZY_FETCH", "1")
                .env("GIT_ALLOW_PROTOCOL", "");
            run_git_with_timeout(cmd, git_net_timeout())
        };

        // path -> blob oid for the requested files, from the committed tree.
        let tree = git(&["ls-tree", "-r", "-z", &self.sha])?;
        anyhow::ensure!(
            tree.status.success(),
            "git ls-tree failed: {}",
            String::from_utf8_lossy(&tree.stderr).trim()
        );
        let wanted: HashSet<&Path> = wanted.iter().map(PathBuf::as_path).collect();
        let mut wanted_oids: HashSet<String> = HashSet::new();
        for record in tree.stdout.split(|&b| b == 0) {
            let Some(tab) = record.iter().position(|&b| b == b'\t') else {
                continue;
            };
            let path = PathBuf::from(String::from_utf8_lossy(&record[tab + 1..]).into_owned());
            if !wanted.contains(path.as_path()) {
                continue;
            }
            let mut meta = record[..tab].split(|&b| b == b' ');
            let (mode, kind, oid) = (meta.next(), meta.next(), meta.next());
            if kind == Some(b"blob")
                && mode != Some(b"120000")
                && let Some(oid) = oid
            {
                wanted_oids.insert(String::from_utf8_lossy(oid).into_owned());
            }
        }
        if wanted_oids.is_empty() {
            return Ok(0);
        }

        // Which of the commit's objects are absent locally. `--missing=print`
        // reports them as `?<oid>` instead of failing or lazy-fetching.
        let missing = git(&[
            "rev-list",
            "--objects",
            "--no-walk",
            "--missing=print",
            "--no-object-names",
            &self.sha,
        ])?;
        anyhow::ensure!(
            missing.status.success(),
            "git rev-list --missing failed: {}",
            String::from_utf8_lossy(&missing.stderr).trim()
        );
        let mut to_fetch: Vec<String> = String::from_utf8_lossy(&missing.stdout)
            .lines()
            .filter_map(|line| line.strip_prefix('?'))
            .filter(|oid| wanted_oids.contains(*oid))
            .map(str::to_string)
            .collect();
        to_fetch.sort();
        if to_fetch.is_empty() {
            return Ok(0);
        }

        // One guarded, credentialed fetch per chunk, built by the same
        // `BareClone` path as the clone's own fetches (SSRF guard, isolation,
        // `[git] credential_method`, timeouts): no second hand-built command.
        let clone = crate::bare_clone::BareClone {
            path: self.bare_path.clone(),
            url: crate::bare_clone::read_origin_url(&self.bare_path)?,
            credential_method: self.credential_method.clone(),
        };
        for chunk in to_fetch.chunks(PREFETCH_CHUNK) {
            clone.fetch_objects(chunk)?;
        }
        // Never reuse a child's negative object/pack view across a fetch,
        // including prefetches made outside read_blob_decoded.
        *self.batch.lock().unwrap_or_else(|error| error.into_inner()) = None;
        Ok(to_fetch.len())
    }

    /// Prefetch what an index of this reader at `self.sha` will read (nw-832):
    /// every file `list_files` yields when `previous_sha` is `None` (a full
    /// index), or just the files changed since `previous_sha` (incremental).
    /// `wants` narrows to the kind of file the indexer parses.
    pub fn prefetch_for_index(
        &self,
        previous_sha: Option<&str>,
        wants: fn(&Path) -> bool,
    ) -> Result<usize> {
        let paths: Vec<PathBuf> = match previous_sha {
            None => self.list_files()?,
            Some(old) => crate::git_diff::detect_changes(&self.bare_path, old, &self.sha)?
                .into_iter()
                .filter_map(|change| match change {
                    crate::git_diff::FileChange::Added(path)
                    | crate::git_diff::FileChange::Modified(path) => Some(path),
                    crate::git_diff::FileChange::Renamed { to, .. } => Some(to),
                    crate::git_diff::FileChange::Deleted(_) => None,
                })
                .collect(),
        };
        let paths: Vec<PathBuf> = paths
            .into_iter()
            .filter(|path| wants(path) && ContentReader::accepts_path(self, path))
            .collect();
        self.prefetch_blobs(&paths)
    }

    /// `read_file` with the decode step chosen by the caller: lossy source
    /// decoding by default, strict for policy files (see [`BlobDecoder`]).
    fn read_file_decoded(&self, rel_path: &Path, decode: BlobDecoder) -> Result<String> {
        let text = self.read_blob_decoded(rel_path, decode)?;
        // Parity with `FilesystemReader::read_file`: the byte cap is checked on
        // the blob, but lossy decoding can GROW the text (each invalid byte
        // becomes a 3-byte U+FFFD), so the decoded string is held to the same
        // ceiling and refused with the same typed error.
        let limit = self.limits.max_source_file_bytes();
        if text.len() as u64 > limit {
            return Err(SourceTooLarge {
                path: rel_path.display().to_string(),
                observed_bytes: text.len() as u64,
                limit_bytes: limit,
            }
            .into());
        }
        Ok(text)
    }

    fn read_blob_decoded(&self, rel_path: &Path, decode: BlobDecoder) -> Result<String> {
        if self.local_objects_only {
            return self.read_file_via_show(rel_path, decode);
        }
        let mut guard = self.batch.lock().unwrap_or_else(|e| e.into_inner());

        // Lazily spawn the pooled batch process on the first read.
        if guard.is_none() {
            match self
                .read_command(&["cat-file", "--batch"])
                .and_then(|cmd| CatFileBatch::spawn(cmd, self.limits.max_source_file_bytes()))
            {
                Ok(batch) => *guard = Some(batch),
                Err(err) => {
                    tracing::warn!(
                        "cat-file --batch spawn failed ({err}); falling back to git show"
                    );
                    drop(guard);
                    return self.read_file_via_show(rel_path, decode);
                }
            }
        }

        let batch = guard.as_mut().expect("batch initialized above");
        match batch.request(&self.sha, rel_path) {
            // nw-386: normalise lone CR here, not at the caller — see
            // `decode_git_blob`.
            Ok(BatchObject::Found(content)) => decode(rel_path, content),
            Ok(BatchObject::Missing) => {
                if self.guarded_remote_reads {
                    // A pooled child can retain negative object/pack state.
                    // Retire it before an explicit fetch and use the bounded
                    // one-shot read; the next cached read starts a fresh pool.
                    *guard = None;
                    drop(guard);
                    self.read_file_via_show(rel_path, decode)
                } else {
                    anyhow::bail!(
                        "path {} not found at {} in {}",
                        rel_path.display(),
                        self.sha,
                        self.bare_path.display()
                    )
                }
            }
            Ok(BatchObject::TooLarge(observed_bytes)) => {
                // Mirror the filesystem oversized-file skip: the blob was already
                // read-and-discarded (never materialized) so the stream stays
                // framed. Do NOT fall back to `git show` — that would re-read the
                // oversized blob whole. Return Err so callers skip this one file
                // (their existing read_file Err branch) without failing the index.
                tracing::warn!(
                    "skipping oversized blob {} (exceeds {} bytes)",
                    rel_path.display(),
                    self.limits.max_source_file_bytes()
                );
                Err(SourceTooLarge {
                    path: rel_path.display().to_string(),
                    observed_bytes,
                    limit_bytes: self.limits.max_source_file_bytes(),
                }
                .into())
            }
            Err(err) => {
                // The batch process likely died — discard it (so the next read
                // re-spawns) and fall back to a one-shot `git show`.
                tracing::warn!("cat-file --batch read failed ({err}); falling back to git show");
                *guard = None;
                drop(guard);
                self.read_file_via_show(rel_path, decode)
            }
        }
    }

    /// One-shot fallback read used when the pooled `cat-file --batch` process is
    /// unavailable (failed to spawn, or died mid-stream).
    fn read_file_via_show(&self, rel_path: &Path, decode: BlobDecoder) -> Result<String> {
        let spec = format!("{}:{}", self.sha, rel_path.display());
        // Enforce the size cap BEFORE transferring content, mirroring the batch
        // path's `TooLarge` skip. `git cat-file -s` reports the blob size without
        // emitting its bytes, so an oversized blob is never materialized here (the
        // batch reader's cap would otherwise be bypassed whenever this fallback
        // fires — spawn failure, mid-stream death, or timeout).
        let probe_size = || {
            let size_cmd = self.read_command(&["cat-file", "-s", &spec])?;
            run_git_with_timeout(size_cmd, git_net_timeout())
                .with_context(|| format!("failed to preflight object size for {spec}"))
        };
        let mut size_output = probe_size()?;
        if !size_output.status.success()
            && self.guarded_remote_reads
            && !self.local_objects_only
            && self.prefetch_blobs(&[rel_path.to_path_buf()])? > 0
        {
            // The only network path is the explicit guarded fetch above.
            // Verify presence/size again offline; a remote which did not send
            // the object must fail, not enter a repeated lazy-fetch loop.
            size_output = probe_size()?;
        }
        if !size_output.status.success() {
            anyhow::bail!(
                "git cat-file -s {} failed: {}",
                spec,
                String::from_utf8_lossy(&size_output.stderr).trim()
            );
        }
        let size = String::from_utf8_lossy(&size_output.stdout)
            .trim()
            .parse::<u64>()
            .with_context(|| format!("invalid git object size for {spec}"))?;
        if size > self.limits.max_source_file_bytes() {
            tracing::warn!(
                "skipping oversized blob {} (exceeds {} bytes) via git show",
                rel_path.display(),
                self.limits.max_source_file_bytes()
            );
            return Err(SourceTooLarge {
                path: rel_path.display().to_string(),
                observed_bytes: size,
                limit_bytes: self.limits.max_source_file_bytes(),
            }
            .into());
        }
        let cmd = self.read_command(&["show", &spec])?;
        let output = run_git_with_timeout(cmd, git_net_timeout())
            .with_context(|| format!("failed to run git show {spec}"))?;
        if !output.status.success() {
            anyhow::bail!(
                "git show {} failed: {}",
                spec,
                String::from_utf8_lossy(&output.stderr).trim()
            );
        }
        // nw-386: the fallback decodes through the same seam as the batch path.
        // It fires on spawn failure and on mid-stream process death, so leaving
        // it un-normalised would make correctness depend on whether a `git`
        // subprocess happened to survive.
        decode(rel_path, output.stdout)
    }
}

/// How the bytes of a blob become text. [`decode_git_blob`] for source,
/// [`decode_git_blob_strict`] for policy files.
type BlobDecoder = fn(&Path, Vec<u8>) -> Result<String>;

/// Decode blob bytes handed back by git into the source string the parser sees.
///
/// nw-899: this is [`decode_source_bytes`], the SAME function
/// [`FilesystemReader::read_file`] uses (binary sniff, lossy UTF-8, NUL strip,
/// lone-CR rewrite). It used to be a strict `String::from_utf8`, so one Latin-1
/// tracked file failed the whole server-side repo index with an error the
/// local index never raised.
///
/// nw-386, SECOND CALL SITE. `normalize_lone_cr` shipped wired only into
/// [`FilesystemReader::read_file`], and the comment on its test called that
/// "the seam every code-indexing read crosses". THAT WAS FALSE while
/// [`GitBareReader`] existed: it is the body reader for `read_symbols` in
/// SERVER mode and the enumeration/read pair for bare-clone indexing, and both
/// of its decode points returned raw UTF-8. So both nw-386 symptoms survived
/// verbatim on that reader — a lone-CR file contributed ZERO symbols (with no
/// `\n` anywhere the leading `//`/`#` comment never terminates and tree-sitter
/// swallows the whole source), and every surviving span collapsed to line 1 so
/// `read_symbols` returned the WHOLE FILE for each symbol with
/// `truncated: false`.
///
/// Funnelling BOTH git decode points (`cat-file --batch` and the `git show`
/// fallback) through one function is the point: the fallback fires on spawn
/// failure and on mid-stream process death, so a normalisation applied to only
/// the batch arm would be correct until the day a `git` subprocess died and
/// then silently wrong.
///
/// CRLF is stepped over verbatim and byte length is preserved — see
/// [`normalize_lone_cr`]. Returns the original `String` untouched, with no
/// second allocation, whenever there is no lone CR to rewrite.
fn decode_git_blob(rel_path: &Path, bytes: Vec<u8>) -> Result<String> {
    decode_source_bytes(rel_path, bytes)
}

/// Strict decode for POLICY files (`.brainignore`), the bare-clone twin of
/// [`FilesystemReader::read_optional_file`]: an invalid byte must be an error,
/// not a U+FFFD that silently changes a pattern (nw-684 Task 5c).
fn decode_git_blob_strict(rel_path: &Path, bytes: Vec<u8>) -> Result<String> {
    let text = String::from_utf8(bytes)
        .with_context(|| format!("non-utf8 content in {}", rel_path.display()))?;
    // Destructured rather than `.into_owned()`: on the overwhelmingly common
    // `Cow::Borrowed` path `into_owned` would clone the entire file body for
    // nothing, and this runs on every blob of every server-side read.
    let rewritten = match normalize_lone_cr(&text) {
        std::borrow::Cow::Borrowed(_) => None,
        std::borrow::Cow::Owned(normalized) => Some(normalized),
    };
    Ok(rewritten.unwrap_or(text))
}

impl ContentReader for GitBareReader {
    fn strategy_replacement(&self) -> Option<&nestweaver_store::write::RepoStrategyReplacement> {
        self.strategy_replacement.as_ref()
    }

    /// nw-652: "is there a regular file here?" answered from the TREE, the
    /// question `list_files` answers for the same gate. The trait default reads
    /// the blob, which disagreed with the tree for a manifest over
    /// `max_source_file_bytes`, a non-UTF-8 one, or a symlinked one — so a full
    /// index pruned a `target/` the incremental loop admitted. A failed lookup
    /// answers `false`: the directory is indexed, never silently dropped.
    fn has_file(&self, rel_path: &Path) -> bool {
        self.ls_tree_entry(rel_path).is_ok_and(|output| {
            output.status.success()
                && output.stdout.split(|&b| b == 0).any(|record| {
                    let mode = record.split(|&b| b == b' ').next().unwrap_or(&[]);
                    mode == b"100644" || mode == b"100755"
                })
        })
    }

    /// nw-684 review: absence is decided from the committed TREE, and unlike
    /// [`Self::has_file`] a failed lookup is an ERROR, never "absent" — a
    /// caller falling back to defaults on `None` must not fail open. A
    /// present entry that is not a regular file is an error too.
    fn read_optional_file(&self, rel_path: &Path) -> Result<Option<String>> {
        let output = self.ls_tree_entry(rel_path)?;
        if !output.status.success() {
            anyhow::bail!(
                "git ls-tree {} -- {} failed: {}",
                self.sha,
                rel_path.display(),
                String::from_utf8_lossy(&output.stderr).trim()
            );
        }
        let Some(record) = output.stdout.split(|&b| b == 0).find(|r| !r.is_empty()) else {
            return Ok(None);
        };
        let mode = record.split(|&b| b == b' ').next().unwrap_or(&[]);
        if mode != b"100644" && mode != b"100755" {
            let kind = match mode {
                b"120000" => "a symlink".to_string(),
                b"160000" => "a submodule".to_string(),
                b"040000" => "a directory".to_string(),
                other => format!("a mode-{} entry", String::from_utf8_lossy(other)),
            };
            return Err(NotARegularFile {
                path: format!("{} at {}", rel_path.display(), self.sha),
                kind,
            }
            .into());
        }
        self.read_file_decoded(rel_path, decode_git_blob_strict)
            .map(Some)
    }

    fn eligibility_fingerprint(&self) -> String {
        let mut payload = serde_json::json!({
            // v2 (nw-652): `target` is gated on a build manifest.
            "reader": "git-bare-v2",
            "max_source_file_bytes": self.limits.max_source_file_bytes(),
        });
        // nw-908: a configured exclude/unskip changes what the repo holds, so
        // it must change the fingerprint. Only when present: an unconfigured
        // repo keeps its stored fingerprint, so this fix does not force a
        // full re-index of every repo that never set either.
        if !self.policy.exclude_patterns.is_empty() || !self.policy.unskip.is_empty() {
            let mut excludes = self.policy.exclude_patterns.clone();
            excludes.sort();
            excludes.dedup();
            let mut unskip: Vec<_> = self.policy.unskip.iter().collect();
            unskip.sort();
            payload["excludes"] = serde_json::json!(excludes);
            payload["unskip"] = serde_json::json!(unskip);
        }
        crate::hash::blake3_hex(&payload.to_string())
    }

    /// nw-908: the same matcher the local reader uses; the manifest gate is
    /// answered from this reader's tree via [`Self::has_file`].
    fn accepts_path(&self, rel: &Path) -> bool {
        !ContentReader::skips_path(self, rel) && !self.policy.matches_exclude(rel)
    }

    fn unskipped_skip_dirs(&self) -> &HashSet<String> {
        &self.policy.unskip
    }

    fn superseded_eligibility_fingerprints(&self) -> Vec<String> {
        vec![crate::hash::blake3_hex(
            &serde_json::json!({
                "reader": "git-bare-v1",
                "max_source_file_bytes": self.limits.max_source_file_bytes(),
            })
            .to_string(),
        )]
    }

    fn read_file(&self, rel_path: &Path) -> Result<String> {
        self.read_file_decoded(rel_path, decode_git_blob)
    }

    fn list_files(&self) -> Result<Vec<PathBuf>> {
        // `-z` yields NUL-terminated records with paths emitted verbatim (git's
        // `core.quotePath` C-quoting is disabled for `-z`), so non-ASCII paths
        // (`café.md`, CJK names) survive intact instead of arriving as
        // `"caf\303\251.md"` — which would never match a later cat-file spec and
        // silently drop the file. Dropping `--name-only` keeps the mode field so
        // we can skip symlink (120000) and gitlink/submodule (160000) entries,
        // mirroring `FilesystemReader`'s `follow_links(false)`; otherwise a
        // symlink's target-path text would be indexed as file content.
        let cmd = self.read_command(&["ls-tree", "-r", "-z", &self.sha])?;
        let output = if self.local_objects_only {
            crate::git_cmd::run_git_with_timeout_and_output_limit(
                cmd,
                git_net_timeout(),
                32 * 1024 * 1024,
            )
        } else {
            run_git_with_timeout(cmd, git_net_timeout())
        }
        .context("failed to run git ls-tree")?;
        if !output.status.success() {
            anyhow::bail!(
                "git ls-tree failed: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
        // Each NUL-terminated record is `<mode> <type> <object>\t<path>`.
        let mut files = Vec::new();
        for (index, record) in output.stdout.split(|&b| b == 0).enumerate() {
            if record.is_empty() {
                continue;
            }
            anyhow::ensure!(
                !self.local_objects_only || index < 200_000,
                "bare manifest inventory exceeds 200000 entries"
            );
            let Some(tab) = record.iter().position(|&b| b == b'\t') else {
                anyhow::ensure!(!self.local_objects_only, "malformed bare inventory record");
                continue;
            };
            let meta = &record[..tab];
            let path_bytes = &record[tab + 1..];
            // Mode is the first space-delimited field of the metadata.
            let mode = meta.split(|&b| b == b' ').next().unwrap_or(&[]);
            if mode == b"120000" || mode == b"160000" {
                // Skip symlinks and gitlinks/submodules — neither is file content.
                continue;
            }
            let path = if self.local_objects_only {
                PathBuf::from(
                    std::str::from_utf8(path_bytes)
                        .context("non-UTF8 bare manifest inventory path")?,
                )
            } else {
                PathBuf::from(String::from_utf8_lossy(path_bytes).into_owned())
            };
            files.push(path);
        }
        // nw-652: the manifest gate is answered from the tree itself — a
        // committed `target/` is pruned only when the tree also holds a
        // `Cargo.toml` (or `CACHEDIR.TAG`) where the gate looks for one.
        let tree: HashSet<PathBuf> = files.iter().cloned().collect();
        //
        // nw-908: `unskip` re-admits SKIP_DIRS names and `exclude` drops tracked
        // paths, both answered by the policy reader the local walk uses.
        files.retain(|path| {
            !crate::index::path_in_skip_dirs(
                path,
                crate::index::SKIP_DIRS,
                &self.policy.unskip,
                &|probe| tree.contains(probe),
            ) && !self.policy.matches_exclude(path)
        });
        Ok(files)
    }

    fn file_meta_nanos(&self, _rel_path: &Path) -> Result<Option<(u64, u64)>> {
        // Bare repos have no filesystem mtime. Return None so callers
        // (tiered_change_check, index_md) use content-hash or always-process paths.
        Ok(None)
    }

    fn root(&self) -> &Path {
        &self.bare_path
    }

    fn version_id(&self) -> &str {
        &self.sha
    }

    fn max_source_file_bytes(&self) -> u64 {
        self.limits.max_source_file_bytes()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[cfg(unix)]
    #[test]
    fn worktree_device_witness_uses_identity_without_io_timestamps() {
        let null = WorktreeStamp::from(std::fs::metadata("/dev/null").unwrap());
        assert!(null.contents.is_none());

        // A special node must still invalidate a plan when the path starts
        // referring to regular file contents.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config");
        let socket = std::os::unix::net::UnixListener::bind(&path).unwrap();
        let source = WorktreeObservation::default();
        source.observe(&path, true);
        assert!(source.is_current(dir.path()));
        drop(socket);
        std::fs::remove_file(&path).unwrap();
        std::fs::write(&path, "new config").unwrap();
        assert!(!source.is_current(dir.path()));
    }

    #[test]
    fn observed_walk_accepts_pruned_directory_churn_and_fences_visible_additions() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir(root.join("node_modules")).unwrap();
        std::fs::create_dir(root.join("visible")).unwrap();
        let source = std::sync::Arc::new(WorktreeObservation::default());
        FilesystemReader::new(root)
            .observing(source.clone())
            .list_files()
            .unwrap();
        std::fs::write(root.join("node_modules/dependency.js"), "ignored()").unwrap();
        assert!(source.is_current(root));
        // Linux directory timestamps can share one filesystem clock tick.
        std::thread::sleep(std::time::Duration::from_millis(25));
        std::fs::write(root.join("visible/new.js"), "newFile()").unwrap();
        assert!(!source.is_current(root));
    }

    #[test]
    fn shared_git_excludes_follow_linked_and_separate_admin_directories() {
        let dir = TempDir::new().unwrap();
        let main = dir.path().join("main");
        std::fs::create_dir(&main).unwrap();
        let git = |cwd: &Path, args: &[&str]| {
            let output = crate::git_cmd::git_for_registered_checkout(cwd)
                .args(args)
                .output()
                .unwrap();
            assert!(output.status.success(), "git {args:?}: {:?}", output.stderr);
        };
        let admin = dir.path().join("admin\nmetadata");
        git(
            &main,
            &["init", "--separate-git-dir", admin.to_str().unwrap()],
        );
        git(&main, &["config", "user.name", "Test"]);
        git(&main, &["config", "user.email", "test@example.test"]);
        std::fs::write(main.join("tracked.js"), "export function tracked() {}\n").unwrap();
        git(&main, &["add", "."]);
        git(&main, &["commit", "-qm", "base"]);
        let first = dir.path().join("first");
        let second = dir.path().join("second");
        git(
            &main,
            &["worktree", "add", "-b", "first", first.to_str().unwrap()],
        );
        git(
            &main,
            &["worktree", "add", "-b", "second", second.to_str().unwrap()],
        );
        let exclude = admin.join("info/exclude");
        for root in [&main, &first, &second] {
            std::fs::create_dir(root.join("nested")).unwrap();
            std::fs::write(root.join("blocked.js"), "export function blocked() {}\n").unwrap();
            std::fs::write(root.join("nested/kept.js"), "export function kept() {}\n").unwrap();
            std::fs::write(root.join("nested/.gitignore"), "!kept.js\n").unwrap();
        }
        let assert_inventory = |excluded: bool| {
            for root in [&main, &first, &second] {
                let reader = FilesystemReader::new(root);
                let files = reader.list_files().unwrap();
                assert_eq!(
                    files.contains(&PathBuf::from("blocked.js")),
                    !excluded,
                    "{root:?} {files:?}"
                );
                assert!(
                    files.contains(&PathBuf::from("nested/kept.js")),
                    "{root:?} {files:?}"
                );
                assert!(files.contains(&PathBuf::from("tracked.js")));
            }
        };
        let policy = || {
            let proof = crate::git_cmd::shared_git_exclude_fingerprint(&main)
                .unwrap()
                .unwrap();
            for root in [&first, &second] {
                assert_eq!(
                    crate::git_cmd::shared_git_exclude_fingerprint(root)
                        .unwrap()
                        .as_deref(),
                    Some(proof.as_str())
                );
            }
            proof
        };
        let unrelated = dir.path().join("unrelated");
        std::fs::create_dir(&unrelated).unwrap();
        git(&unrelated, &["init", "-q"]);
        assert!(
            crate::git_cmd::shared_git_exclude_fingerprint(&unrelated)
                .unwrap()
                .is_none()
        );
        // A primary worktree with peers uses the same path resolver as its
        // linked checkout, even though its .git entry is a directory.
        git(
            &unrelated,
            &[
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.test",
                "commit",
                "--allow-empty",
                "-qm",
                "base",
            ],
        );
        let ordinary_peer = dir.path().join("ordinary_peer");
        git(
            &unrelated,
            &[
                "worktree",
                "add",
                "-b",
                "peer",
                ordinary_peer.to_str().unwrap(),
            ],
        );
        let ordinary_proof = crate::git_cmd::shared_git_exclude_fingerprint(&unrelated).unwrap();
        assert!(ordinary_proof.is_some());
        assert_eq!(
            ordinary_proof,
            crate::git_cmd::shared_git_exclude_fingerprint(&ordinary_peer).unwrap()
        );
        assert_inventory(false);
        let initial = policy();
        assert_ne!(ordinary_proof.as_deref(), Some(initial.as_str()));
        let db = dir.path().join("graph.lbug");
        let url = format!("file://{}", first.display());
        let uid = nestweaver_schema::repo_uid("test", &url);
        let sha = String::from_utf8(
            crate::git_cmd::git_for_registered_checkout(&first)
                .args(["rev-parse", "HEAD"])
                .output()
                .unwrap()
                .stdout,
        )
        .unwrap();
        let sha = sha.trim();
        crate::index::index_directory(&first, &db, "test", &url, sha).unwrap();
        let store = nestweaver_store::GraphStore::open_or_create(&db).unwrap();
        assert_eq!(
            store.get_repo_shared_git_exclude(&uid).unwrap().as_deref(),
            Some(initial.as_str())
        );
        let replay = || {
            let opts = crate::index::IndexOptions::new("test", &url, sha)
                .write_gate(crate::WriteGate::new(), "shared_exclude_replay");
            let result = crate::index::index_directory_in_background(
                &store,
                &first,
                &db,
                &opts,
                None,
                &|| Ok(()),
            )
            .unwrap();
            assert_eq!(
                store.get_repo_shared_git_exclude(&uid).unwrap().as_deref(),
                Some(policy().as_str())
            );
            result
        };
        std::fs::write(&exclude, "# comment-only policy change\n").unwrap();
        assert_ne!(initial, policy());
        let unchanged = replay();
        assert_eq!(unchanged.files_count, 0);
        assert!(unchanged.files_unchanged > 0);
        std::fs::write(&exclude, "blocked.js\nkept.js\n").unwrap();
        assert_inventory(true);
        let changed = policy();
        assert_ne!(initial, changed);
        replay();
        assert!(store.lookup_symbols_by_name("blocked").unwrap().is_empty());
        std::fs::remove_file(&exclude).unwrap();
        assert_inventory(false);
        assert_ne!(changed, policy());
        replay();
        assert_eq!(store.lookup_symbols_by_name("blocked").unwrap().len(), 1);
        std::fs::write(&exclude, "blocked.js\n").unwrap();
        assert_inventory(true);
        assert_ne!(initial, policy());
        std::fs::File::create(&exclude)
            .unwrap()
            .set_len(crate::index_limits::DEFAULT_MAX_SOURCE_FILE_BYTES + 1)
            .unwrap();
        assert!(crate::git_cmd::shared_git_exclude_fingerprint(&first).is_err());
        assert!(FilesystemReader::new(&first).list_files().is_err());

        // A special-file replacement is neither an absent policy nor a
        // reason to hang the scanner. Both foreground and delegated index
        // refusals leave the last complete graph and policy evidence intact.
        use std::os::unix::ffi::OsStrExt;
        std::fs::remove_file(&exclude).unwrap();
        let fifo = std::ffi::CString::new(exclude.as_os_str().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
        let (tx, rx) = std::sync::mpsc::channel();
        let checkout = first.clone();
        std::thread::spawn(move || {
            let _ = tx.send(FilesystemReader::new(&checkout).list_files().is_err());
        });
        assert!(
            rx.recv_timeout(Duration::from_secs(5))
                .expect("shared Git exclude blocked on FIFO")
        );
        let previous_proof = store.get_repo_shared_git_exclude(&uid).unwrap();
        let generation = store.graph_generation();
        let opts = crate::index::IndexOptions::new("test", &url, sha)
            .write_gate(crate::WriteGate::new(), "shared_exclude_fifo");
        let failure =
            crate::index::index_directory_in_background(&store, &first, &db, &opts, None, &|| {
                Ok(())
            })
            .unwrap_err();
        assert!(failure.is::<crate::index::BackgroundIndexInputsChanged>());
        assert!(
            crate::index::index_directory_with_store(
                &store, &first, &db, "test", &url, sha, false, None
            )
            .is_err()
        );
        assert_eq!(
            store.get_repo_shared_git_exclude(&uid).unwrap(),
            previous_proof
        );
        assert_eq!(store.graph_generation(), generation);
        assert_eq!(store.lookup_symbols_by_name("blocked").unwrap().len(), 1);
        std::fs::remove_file(&exclude).unwrap();
        assert_inventory(false);
    }

    #[test]
    fn eligibility_fingerprint_tracks_policy_but_not_pattern_order() {
        let dir = tempfile::tempdir().unwrap();
        let base = FilesystemReader::new(dir.path());
        let original = base.eligibility_fingerprint();
        let unskipped = FilesystemReader::new(dir.path()).unskipping(&["public".to_string()]);
        assert_ne!(original, unskipped.eligibility_fingerprint());
        let a = FilesystemReader::new(dir.path())
            .excluding(&["plugins/**".into(), "*.gen.rs".into()])
            .unwrap();
        let b = FilesystemReader::new(dir.path())
            .excluding(&["*.gen.rs".into(), "plugins/**".into()])
            .unwrap();
        assert_ne!(original, a.eligibility_fingerprint());
        assert_eq!(a.eligibility_fingerprint(), b.eligibility_fingerprint());
    }

    /// nw-684 Task 5c: an optional POLICY file (`.brainignore`) is decoded
    /// strictly. `read_file` decodes lossily (nw-190, right for source), which
    /// turned an invalid byte into U+FFFD and silently changed a pattern.
    #[test]
    fn filesystem_reader_read_optional_file_is_strict_utf8() {
        let dir = TempDir::new().unwrap();
        let reader = FilesystemReader::new(dir.path());
        assert_eq!(
            reader.read_optional_file(Path::new("absent")).unwrap(),
            None
        );
        std::fs::write(dir.path().join("ok"), "secret.md\n").unwrap();
        assert_eq!(
            reader.read_optional_file(Path::new("ok")).unwrap(),
            Some("secret.md\n".to_string())
        );
        std::fs::write(dir.path().join("bad"), b"secret\xff.md\n").unwrap();
        let error = reader
            .read_optional_file(Path::new("bad"))
            .expect_err("invalid UTF-8 must be an error, not U+FFFD");
        assert!(
            error
                .chain()
                .any(|cause| cause.is::<std::string::FromUtf8Error>()),
            "{error:#}"
        );
    }

    #[test]
    fn filesystem_reader_read_optional_file_rejects_oversized_policy() {
        let dir = TempDir::new().unwrap();
        let reader = FilesystemReader::new(dir.path());
        let limit = reader.limits.max_source_file_bytes();
        std::fs::write(
            dir.path().join(".brainignore"),
            vec![b'a'; limit as usize + 1],
        )
        .unwrap();
        let error = reader
            .read_optional_file(Path::new(".brainignore"))
            .expect_err("optional policy must be bounded before allocation");
        assert!(
            error.chain().any(|cause| cause.is::<SourceTooLarge>()),
            "{error:#}"
        );
    }

    /// A file swapped for a symlink to a path outside the repository after
    /// indexing (or a stored path with `..`) must not be read; a symlink that
    /// stays inside the repository still is.
    #[test]
    fn filesystem_reader_refuses_reads_that_resolve_outside_the_root() {
        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        std::fs::create_dir_all(repo.join("src")).unwrap();
        std::fs::write(outside.path().join("secret"), "TOP SECRET\n").unwrap();
        std::fs::write(repo.join("src/real.rs"), "fn real() {}\n").unwrap();
        std::os::unix::fs::symlink(outside.path().join("secret"), repo.join("src/lib.rs")).unwrap();
        std::os::unix::fs::symlink("real.rs", repo.join("src/inner.rs")).unwrap();
        let reader = FilesystemReader::new(&repo);

        let error = reader.read_file(Path::new("src/lib.rs")).unwrap_err();
        assert!(
            format!("{error:#}").contains("outside the repository"),
            "{error:#}"
        );
        assert!(reader.read_optional_file(Path::new("src/lib.rs")).is_err());
        let escape = format!(
            "../../{}/secret",
            outside.path().file_name().unwrap().to_string_lossy()
        );
        assert!(reader.read_file(Path::new(&escape)).is_err());
        assert_eq!(
            reader.read_file(Path::new("src/inner.rs")).unwrap(),
            "fn real() {}\n"
        );
        assert_eq!(
            reader.read_optional_file(Path::new("missing.rs")).unwrap(),
            None
        );
    }

    #[test]
    fn filesystem_reader_read_file() {
        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join("hello.rs"), "fn main() {}").unwrap();
        let reader = FilesystemReader::new(dir.path());
        let content = reader.read_file(Path::new("hello.rs")).unwrap();
        assert_eq!(content, "fn main() {}");
    }

    #[test]
    fn a_lone_cr_source_reads_as_lf_while_crlf_and_lf_stay_byte_identical() {
        // nw-386. A lone-CR file (`\r` never followed by `\n`) contributed ZERO
        // symbols: with no `\n` anywhere the leading `//` comment never
        // terminates and tree-sitter swallows the entire source, while the
        // index reported `coverage_status: "complete", skipped_count: 0`.
        // `read_file` is where the normalisation lives, because it is the one
        // place a reader turns bytes into the string the parser sees.
        //
        // THIS COMMENT USED TO CLAIM `read_file` WAS "THE SEAM EVERY
        // CODE-INDEXING READ CROSSES", SINGULAR. It is not, and the claim let a
        // whole reader ship unpatched: `GitBareReader` has its own decode points
        // and both symptoms survived there verbatim. There are TWO seams, one
        // per reader — this test covers `FilesystemReader`, and
        // `a_lone_cr_blob_read_from_a_bare_clone_matches_its_lf_twin` covers the
        // other.
        //
        // COUNTERWEIGHT, and the reason this is NOT a blanket
        // `replace('\r', "\n")`: CRLF is already correct today — exact line
        // numbers, byte-identical `read-symbols` bodies — so it must come back
        // unchanged, byte for byte, as must LF.
        let dir = TempDir::new().unwrap();
        let lf = "// header\nfn one() {}\nfn two() {}\n";
        let cr = lf.replace('\n', "\r");
        let crlf = lf.replace('\n', "\r\n");
        std::fs::write(dir.path().join("cr.rs"), &cr).unwrap();
        std::fs::write(dir.path().join("lf.rs"), lf).unwrap();
        std::fs::write(dir.path().join("crlf.rs"), &crlf).unwrap();
        let reader = FilesystemReader::new(dir.path());

        assert_eq!(
            reader.read_file(Path::new("cr.rs")).unwrap(),
            lf,
            "a lone-CR source must read as its LF twin"
        );
        assert_eq!(
            reader.read_file(Path::new("lf.rs")).unwrap(),
            lf,
            "LF must be untouched"
        );
        assert_eq!(
            reader.read_file(Path::new("crlf.rs")).unwrap(),
            crlf,
            "CRLF is already correct and must survive byte for byte"
        );
        // Byte length is preserved in every case, which is what keeps the byte
        // offsets already recorded in the store valid.
        assert_eq!(
            reader.read_file(Path::new("cr.rs")).unwrap().len(),
            cr.len()
        );
    }

    #[test]
    fn normalising_a_lone_cr_does_not_disturb_an_adjacent_crlf_and_borrows_when_idle() {
        // nw-386, the boundary cases the file-level test above cannot reach.
        // Mixed CRLF-then-CR was ALREADY fine before the fix (the first `\n`
        // terminates the header), so the rewrite must step over the `\r\n`
        // rather than consuming its `\n` and turning the pair into `\n\n`.
        assert_eq!(normalize_lone_cr("a\r\n\rb").into_owned(), "a\r\n\nb");
        // A lone CR at EOF has no following byte to inspect.
        assert_eq!(normalize_lone_cr("a\r").into_owned(), "a\n");
        // `\r` is ASCII and cannot occur inside a multi-byte sequence, but pin
        // that the splice is done on char boundaries and not byte-mangled.
        assert_eq!(normalize_lone_cr("é\rß").into_owned(), "é\nß");
        // The common paths allocate nothing, matching `strip_nul_bytes` next
        // door — this runs on every file of every index.
        assert!(matches!(
            normalize_lone_cr("a\nb"),
            std::borrow::Cow::Borrowed(_)
        ));
        assert!(matches!(
            normalize_lone_cr("a\r\nb"),
            std::borrow::Cow::Borrowed(_)
        ));
        assert!(matches!(
            normalize_lone_cr("a\rb"),
            std::borrow::Cow::Owned(_)
        ));
    }

    #[test]
    fn filesystem_reader_read_missing_file_errors() {
        let dir = TempDir::new().unwrap();
        let reader = FilesystemReader::new(dir.path());
        assert!(reader.read_file(Path::new("nope.rs")).is_err());
    }

    #[test]
    fn filesystem_reader_enforces_configured_source_limit_boundaries() {
        let dir = TempDir::new().unwrap();
        let limit = crate::index_limits::MIN_MAX_SOURCE_FILE_BYTES;
        std::fs::write(dir.path().join("below.rs"), vec![b'x'; limit as usize - 1]).unwrap();
        std::fs::write(dir.path().join("at.rs"), vec![b'x'; limit as usize]).unwrap();
        std::fs::write(dir.path().join("above.rs"), vec![b'x'; limit as usize + 1]).unwrap();
        let reader = FilesystemReader::with_limits(dir.path(), IndexLimits::new(limit).unwrap());
        assert!(reader.read_file(Path::new("below.rs")).is_ok());
        assert!(reader.read_file(Path::new("at.rs")).is_ok());
        let error = reader.read_file(Path::new("above.rs")).unwrap_err();
        let oversized = error.downcast_ref::<SourceTooLarge>().unwrap();
        assert_eq!(oversized.observed_bytes, limit + 1);
        assert_eq!(oversized.limit_bytes, limit);
    }

    #[test]
    fn filesystem_reader_list_files() {
        let dir = TempDir::new().unwrap();
        std::fs::create_dir_all(dir.path().join("src")).unwrap();
        std::fs::write(dir.path().join("src/lib.rs"), "").unwrap();
        std::fs::write(dir.path().join("src/main.rs"), "").unwrap();
        let reader = FilesystemReader::new(dir.path());
        let files = reader.list_files().unwrap();
        assert!(files.len() >= 2);
        // Verify both files are present (order-independent).
        let names: Vec<String> = files
            .iter()
            .map(|p| p.to_string_lossy().to_string())
            .collect();
        assert!(names.contains(&"src/lib.rs".to_string()));
        assert!(names.contains(&"src/main.rs".to_string()));
    }

    #[test]
    fn filesystem_reader_file_meta_nanos() {
        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join("test.rs"), "hello").unwrap();
        let reader = FilesystemReader::new(dir.path());
        let meta = reader.file_meta_nanos(Path::new("test.rs")).unwrap();
        assert!(meta.is_some());
        let (mtime, size) = meta.unwrap();
        assert!(mtime > 0);
        assert_eq!(size, 5);
    }

    #[test]
    fn filesystem_reader_file_exists_false_for_missing() {
        let dir = TempDir::new().unwrap();
        let reader = FilesystemReader::new(dir.path());
        let meta = reader.file_meta_nanos(Path::new("missing.rs"));
        assert!(meta.is_err());
    }

    #[test]
    fn filesystem_reader_root_and_version() {
        let dir = TempDir::new().unwrap();
        let reader = FilesystemReader::new(dir.path());
        assert_eq!(reader.root(), dir.path());
        assert_eq!(reader.version_id(), "local");
    }

    #[test]
    fn filesystem_reader_skips_node_modules() {
        let dir = TempDir::new().unwrap();
        std::fs::create_dir_all(dir.path().join("node_modules/foo")).unwrap();
        std::fs::write(dir.path().join("node_modules/foo/bar.js"), "").unwrap();
        std::fs::write(dir.path().join("real.rs"), "").unwrap();
        let reader = FilesystemReader::new(dir.path());
        let files = reader.list_files().unwrap();
        let names: Vec<String> = files
            .iter()
            .map(|p| p.to_string_lossy().to_string())
            .collect();
        assert!(names.contains(&"real.rs".to_string()));
        assert!(!names.iter().any(|n| n.contains("node_modules")));
    }

    #[test]
    fn skip_dirs_does_not_hide_a_nested_native_module() {
        // nw-325 / F-CODE-5: `modules/<name>/ios/Foo.swift` is tracked and NOT
        // gitignored (the real repo's .gitignore has a ROOT-ANCHORED `/ios`),
        // yet SKIP_DIRS pruned any component named `ios` at any depth, so the
        // native half of a React Native bridge was absent while its TS shim was
        // present. There is no git repo in this TempDir, so nothing here is
        // ignored by any mechanism other than SKIP_DIRS.
        let dir = TempDir::new().unwrap();
        std::fs::create_dir_all(dir.path().join("modules/media-writer/ios")).unwrap();
        std::fs::write(
            dir.path()
                .join("modules/media-writer/ios/MediaWriterModule.swift"),
            "public class MediaWriterModule {}\n",
        )
        .unwrap();
        std::fs::create_dir_all(dir.path().join("modules/media-writer/android")).unwrap();
        std::fs::write(
            dir.path().join("modules/media-writer/android/Module.kt"),
            "class Module\n",
        )
        .unwrap();
        std::fs::create_dir_all(dir.path().join("modules/media-writer/src")).unwrap();
        std::fs::write(
            dir.path()
                .join("modules/media-writer/src/MediaWriterModule.ts"),
            "export const x = 1;\n",
        )
        .unwrap();

        let reader = FilesystemReader::new(dir.path());
        let files = reader.list_files().unwrap();
        let names: Vec<String> = files
            .iter()
            .map(|p| p.to_string_lossy().to_string())
            .collect();

        // Control: the TS shim was always indexed. Documents the asymmetry.
        assert!(
            names.contains(&"modules/media-writer/src/MediaWriterModule.ts".to_string()),
            "{names:?}"
        );
        assert!(
            names.contains(&"modules/media-writer/ios/MediaWriterModule.swift".to_string()),
            "a nested, non-gitignored native module must be indexed: {names:?}"
        );
        // Where else does this property hold? `android` is the same case.
        assert!(
            names.contains(&"modules/media-writer/android/Module.kt".to_string()),
            "the android half of the same bridge must be indexed too: {names:?}"
        );
    }

    #[test]
    fn a_skipped_directory_is_disclosed_rather_than_silently_dropped() {
        // nw-325, the part that makes it dangerous. Even where the skip is the
        // right default (`dist`), the absence must be REPORTED — the existing
        // SkippedFile channel already carries the minified-bundle policy and
        // carried nothing here, because the prune happens inside
        // WalkBuilder::filter_entry before the file is ever enumerated.
        //
        // THIS TEST IS NOT THE GUARD FOR THAT PROPERTY — read nw-387 before
        // trusting it. It asserts the RECORDER, and the recorder always worked;
        // what was missing for a whole release was the wiring from here into
        // `IndexResult::skipped_files`, so a pruned `vendor/` still reported
        // `coverage_status: \"complete\"` and `--fail-on-skip` exit 0. A test at
        // this level cannot fail for that reason and so cannot detect it. It is
        // kept as a unit-level check on the recorder itself; the property that
        // actually matters is pinned end-to-end by
        // `a_pruned_directory_is_disclosed_on_the_index_result_not_only_on_the_recorder`
        // in `index.rs`. Do not delete that one in favour of this one.
        let dir = TempDir::new().unwrap();
        std::fs::create_dir_all(dir.path().join("packages/app/dist")).unwrap();
        std::fs::write(dir.path().join("packages/app/dist/bundle.js"), "").unwrap();
        std::fs::write(dir.path().join("packages/app/index.ts"), "").unwrap();

        let reader = FilesystemReader::new(dir.path());
        let _ = reader.list_files().unwrap();
        let skipped = reader.skipped_dirs();
        assert!(
            skipped
                .iter()
                .any(|d| d.path == "packages/app/dist" && d.reason == "dist"),
            "pruned directories must be disclosed: {skipped:?}"
        );
    }

    #[test]
    fn a_configured_exclude_can_unskip_a_default_skip_dir() {
        // nw-325 (C.3): the blocklist is a DEFAULT, not a law. A repo whose
        // `public/` holds first-party source must be able to say so through the
        // existing per-repo config plumbing.
        let dir = TempDir::new().unwrap();
        std::fs::create_dir_all(dir.path().join("public")).unwrap();
        std::fs::write(dir.path().join("public/site.js"), "export const a = 1;\n").unwrap();

        let plain = FilesystemReader::new(dir.path());
        let names: Vec<String> = plain
            .list_files()
            .unwrap()
            .iter()
            .map(|p| p.to_string_lossy().to_string())
            .collect();
        assert!(
            !names.contains(&"public/site.js".to_string()),
            "`public` is still a default skip: {names:?}"
        );

        let opted_in = FilesystemReader::new(dir.path()).unskipping(&["public".to_string()]);
        let names: Vec<String> = opted_in
            .list_files()
            .unwrap()
            .iter()
            .map(|p| p.to_string_lossy().to_string())
            .collect();
        assert!(
            names.contains(&"public/site.js".to_string()),
            "an explicit unskip must re-admit the directory: {names:?}"
        );
    }

    #[test]
    fn filesystem_reader_applies_configured_excludes() {
        // Files are NOT gitignored (no git repo here), so only a configured
        // exclude can keep them out — which is the whole point of the feature:
        // skipping code that is legitimately tracked.
        let dir = TempDir::new().unwrap();
        std::fs::create_dir_all(dir.path().join("web/wp-content/plugins/acme")).unwrap();
        std::fs::write(dir.path().join("web/wp-content/plugins/acme/a.php"), "").unwrap();
        std::fs::create_dir_all(dir.path().join("web/wp-content/themes/mine")).unwrap();
        std::fs::write(dir.path().join("web/wp-content/themes/mine/b.php"), "").unwrap();

        let reader = FilesystemReader::new(dir.path())
            .excluding(&["web/wp-content/plugins/**".to_string()])
            .unwrap();
        let files = reader.list_files().unwrap();
        let names: Vec<String> = files
            .iter()
            .map(|p| p.to_string_lossy().to_string())
            .collect();

        assert!(
            names.contains(&"web/wp-content/themes/mine/b.php".to_string()),
            "non-excluded file must survive: {names:?}"
        );
        assert!(
            !names.iter().any(|n| n.contains("plugins")),
            "excluded glob must be skipped: {names:?}"
        );
    }

    #[test]
    fn filesystem_reader_rejects_invalid_exclude_glob() {
        let dir = TempDir::new().unwrap();
        let result = FilesystemReader::new(dir.path()).excluding(&["web/[unclosed".to_string()]);
        assert!(
            result.is_err(),
            "an invalid glob must be rejected, not silently dropped"
        );
        let msg = format!("{:#}", result.err().unwrap());
        assert!(
            msg.contains("web/[unclosed"),
            "error must name the offending glob: {msg}"
        );
    }

    #[test]
    fn filesystem_reader_exclude_skips_nested_files() {
        // Asserts only that nested files under an excluded glob are absent.
        // It deliberately does NOT claim the walk was pruned — filtering after
        // descent produces an identical list. Pruning is covered by
        // `exclude_prunes_directory_before_descending`, which tests the
        // predicate the walker actually branches on.
        let dir = TempDir::new().unwrap();
        std::fs::create_dir_all(dir.path().join("big/nested/deep")).unwrap();
        std::fs::write(dir.path().join("big/nested/deep/x.rs"), "").unwrap();
        std::fs::write(dir.path().join("keep.rs"), "").unwrap();

        let reader = FilesystemReader::new(dir.path())
            .excluding(&["big/**".to_string()])
            .unwrap();
        let files = reader.list_files().unwrap();
        let names: Vec<String> = files
            .iter()
            .map(|p| p.to_string_lossy().to_string())
            .collect();

        assert!(names.contains(&"keep.rs".to_string()), "{names:?}");
        assert!(!names.iter().any(|n| n.starts_with("big/")), "{names:?}");
    }

    #[test]
    fn exclude_prunes_directory_before_descending() {
        // The motivating repo holds 8.3 GB under one excluded directory, so
        // filtering files after descent is not enough — the walker has to
        // refuse to enter. `big/**` names only the CONTENTS of `big`, so a
        // naive is_match("big") is false and the walk descends anyway. This
        // pins the prefix behaviour that makes pruning work.
        let dir = TempDir::new().unwrap();
        let reader = FilesystemReader::new(dir.path())
            .excluding(&["big/**".to_string(), "docs/vendor".to_string()])
            .unwrap();

        let dirs = reader.dir_excludes.as_ref();
        assert!(
            dir_is_excluded(dirs, Path::new("big")),
            "`big/**` must prune the `big` directory itself"
        );
        assert!(
            dir_is_excluded(dirs, Path::new("docs/vendor")),
            "an exact directory pattern must prune that directory"
        );
        assert!(
            !dir_is_excluded(dirs, Path::new("src")),
            "unrelated directories must not be pruned"
        );
        assert!(
            !dir_is_excluded(dirs, Path::new("bigger")),
            "prefix match must respect path boundaries"
        );
    }

    #[test]
    fn filesystem_reader_excludes_file_shaped_globs() {
        // A glob that matches FILES without enclosing a directory cannot be
        // handled by pruning — the parent must still be walked to reach its
        // siblings. This pins the file-level filter, which directory-shaped
        // patterns like `big/**` would otherwise make look redundant.
        let dir = TempDir::new().unwrap();
        std::fs::create_dir_all(dir.path().join("assets")).unwrap();
        std::fs::write(dir.path().join("assets/app.min.js"), "").unwrap();
        std::fs::write(dir.path().join("assets/app.js"), "").unwrap();

        let reader = FilesystemReader::new(dir.path())
            .excluding(&["**/*.min.js".to_string()])
            .unwrap();
        let names: Vec<String> = reader
            .list_files()
            .unwrap()
            .iter()
            .map(|p| p.to_string_lossy().to_string())
            .collect();

        assert!(
            names.contains(&"assets/app.js".to_string()),
            "sibling in the same directory must survive: {names:?}"
        );
        assert!(
            !names.contains(&"assets/app.min.js".to_string()),
            "file-shaped glob must be excluded: {names:?}"
        );
    }

    #[test]
    fn a_file_level_exclude_glob_is_disclosed_not_only_a_directory_one() {
        // nw-437. `filesystem_reader_excludes_file_shaped_globs` above already
        // pins that a file-shaped `exclude` glob (`**/*.min.js`) keeps the file
        // out of `list_files()` — that half worked. What did NOT work is
        // disclosure: unlike a directory prune (recorded inside
        // `filter_entry`, before enumeration), a per-file match was tested
        // only in the main loop below the walker and just `continue`d, so
        // `skipped_dirs()` never grew a row for it. A user who excluded ONE
        // file by name got a graph that reported complete coverage over it —
        // the exact shape nw-325/nw-387 exist to kill.
        let dir = TempDir::new().unwrap();
        std::fs::create_dir_all(dir.path().join("src")).unwrap();
        std::fs::write(dir.path().join("src/keep.rs"), "").unwrap();
        std::fs::write(dir.path().join("src/other.rs"), "").unwrap();

        let reader = FilesystemReader::new(dir.path())
            .excluding(&["src/other.rs".to_string()])
            .unwrap();
        let names: Vec<String> = reader
            .list_files()
            .unwrap()
            .iter()
            .map(|p| p.to_string_lossy().to_string())
            .collect();
        assert!(
            !names.contains(&"src/other.rs".to_string()),
            "the excluded file must still be absent from the graph: {names:?}"
        );

        let skipped = reader.skipped_dirs();
        let row = skipped
            .iter()
            .find(|d| d.path == "src/other.rs")
            .unwrap_or_else(|| {
                panic!("excluded FILE must be disclosed, not just absent: {skipped:?}")
            });
        assert_eq!(row.reason, CONFIGURED_FILE_EXCLUDE_REASON);
        assert_eq!(
            row.matched_pattern.as_deref(),
            Some("src/other.rs"),
            "the disclosure should name the exact glob that matched: {row:?}"
        );
    }

    #[test]
    fn a_vault_skip_dirs_override_does_not_prune_a_code_only_name() {
        // nw-436. `FilesystemReader::list_files` used to prune EVERY caller's
        // walk by `crate::index::SKIP_DIRS` unconditionally — a list curated
        // for source repos, which includes `.claude` and `.superpowers`. The
        // vault indexer (`index_md.rs`) shares this reader but maintains its
        // OWN, smaller `SKIP_DIRS` that does not name either directory,
        // because a vault's `.claude/skills/*.md` are notes the user wrote,
        // not tooling config. `with_skip_dirs` is what lets a caller say "use
        // MY list, not the code one".
        let dir = TempDir::new().unwrap();
        std::fs::create_dir_all(dir.path().join(".claude/skills/foo")).unwrap();
        std::fs::write(
            dir.path().join(".claude/skills/foo/SKILL.md"),
            "# A note the user wrote\n",
        )
        .unwrap();

        // Control: the CODE default still prunes `.claude` (unchanged
        // behaviour for every existing code-indexing caller).
        let code_reader = FilesystemReader::new(dir.path());
        let code_names: Vec<String> = code_reader
            .list_files()
            .unwrap()
            .iter()
            .map(|p| p.to_string_lossy().to_string())
            .collect();
        assert!(
            !code_names.iter().any(|n| n.contains(".claude")),
            "the code default must still prune .claude: {code_names:?}"
        );
        // And that prune must still be disclosed under the DEFAULT list too.
        let code_skipped = code_reader.skipped_dirs();
        assert!(
            code_skipped.iter().any(|d| d.path == ".claude"),
            "a code-path .claude prune must still be disclosed: {code_skipped:?}"
        );

        // A vault-style override must NOT prune it.
        const VAULT_SKIP_DIRS: &[&str] = &[".obsidian", ".trash", ".git"];
        let vault_reader = FilesystemReader::new(dir.path()).with_skip_dirs(VAULT_SKIP_DIRS);
        let vault_names: Vec<String> = vault_reader
            .list_files()
            .unwrap()
            .iter()
            .map(|p| p.to_string_lossy().to_string())
            .collect();
        assert!(
            vault_names.contains(&".claude/skills/foo/SKILL.md".to_string()),
            "a vault-scoped skip-dirs override must not drop notes under .claude: {vault_names:?}"
        );
        assert!(
            vault_reader.skipped_dirs().is_empty(),
            "nothing was pruned under the vault list, so nothing should be disclosed: {:?}",
            vault_reader.skipped_dirs()
        );
    }

    // ---------- GitBareReader tests ----------

    use super::test_util::{blobless_bare_repo, missing_blobs, pack_count};
    use std::process::Command;

    /// Helper: create a source repo with files, commit, and clone as bare.
    /// Returns (TempDir, bare_path, sha).
    fn setup_bare_repo(files: &[(&str, &str)]) -> (TempDir, PathBuf, String) {
        let files: Vec<(&str, &[u8])> = files.iter().map(|(p, c)| (*p, c.as_bytes())).collect();
        setup_bare_repo_bytes(&files)
    }

    /// `setup_bare_repo` for fixtures whose bytes are not valid UTF-8.
    fn setup_bare_repo_bytes(files: &[(&str, &[u8])]) -> (TempDir, PathBuf, String) {
        let tmp = TempDir::new().unwrap();
        let src = tmp.path().join("src_repo");
        std::fs::create_dir_all(&src).unwrap();

        // Init repo.
        Command::new("git")
            .args(["init"])
            .current_dir(&src)
            .output()
            .unwrap();
        // Configure committer identity for CI environments.
        Command::new("git")
            .args(["config", "user.email", "test@test.com"])
            .current_dir(&src)
            .output()
            .unwrap();
        Command::new("git")
            .args(["config", "user.name", "Test"])
            .current_dir(&src)
            .output()
            .unwrap();
        // nw-386: pin end-of-line conversion OFF so the CRLF counterweight in
        // `a_lone_cr_blob_read_from_a_bare_clone_matches_its_lf_twin` measures
        // this crate's normalisation and not a globally-configured
        // `core.autocrlf` on the machine running the suite.
        Command::new("git")
            .args(["config", "core.autocrlf", "false"])
            .current_dir(&src)
            .output()
            .unwrap();

        // Write files.
        for (path, content) in files {
            let full = src.join(path);
            if let Some(parent) = full.parent() {
                std::fs::create_dir_all(parent).unwrap();
            }
            std::fs::write(&full, content).unwrap();
        }

        // Stage and commit.
        Command::new("git")
            .args(["add", "."])
            .current_dir(&src)
            .output()
            .unwrap();
        Command::new("git")
            .args(["commit", "-m", "init"])
            .current_dir(&src)
            .output()
            .unwrap();

        // Clone as bare.
        let bare = tmp.path().join("repo.git");
        Command::new("git")
            .args([
                "clone",
                "--bare",
                &src.display().to_string(),
                &bare.display().to_string(),
            ])
            .output()
            .unwrap();

        // Get HEAD sha.
        let sha_out = Command::new("git")
            .args(["rev-parse", "HEAD"])
            .current_dir(&bare)
            .output()
            .unwrap();
        let sha = String::from_utf8(sha_out.stdout)
            .unwrap()
            .trim()
            .to_string();

        (tmp, bare, sha)
    }

    /// The byte fixtures the two readers must agree on (nw-899).
    const DECODE_FIXTURES: &[(&str, &[u8])] = &[
        ("latin1.rs", b"fn f(){}\n// caf\xe9\n"),
        ("utf8.rs", "fn g(){}\n// caf\u{e9}\n".as_bytes()),
        ("nul_early.rs", b"fn h(){}\0\n"),
        ("lone_cr.rs", b"// header\rfn one() {}\r"),
        ("crlf.rs", b"// header\r\nfn one() {}\r\n"),
    ];

    fn fixture_source_for_nul_late() -> Vec<u8> {
        // A NUL past the 8 KiB sniff window: text, with the byte dropped.
        let mut bytes = b"fn late(){}\n".to_vec();
        bytes.extend(std::iter::repeat_n(b'a', 9000));
        bytes.extend_from_slice(b"\0\n// caf\xe9\n");
        bytes
    }

    /// nw-899: the bare reader must decode a blob exactly as the filesystem
    /// reader decodes the same bytes. It used to hard-fail on any non-UTF-8
    /// blob (strict `from_utf8`), which dead-lettered a whole server-side repo
    /// index that the local index completed.
    #[test]
    fn bare_and_filesystem_readers_decode_every_fixture_identically() {
        let late = fixture_source_for_nul_late();
        let mut files: Vec<(&str, &[u8])> = DECODE_FIXTURES.to_vec();
        files.push(("nul_late.rs", late.as_slice()));
        let (_tmp, bare, sha) = setup_bare_repo_bytes(&files);
        let fs_dir = TempDir::new().unwrap();
        for (name, bytes) in &files {
            std::fs::write(fs_dir.path().join(name), bytes).unwrap();
        }
        let fs_reader = FilesystemReader::new(fs_dir.path());
        let bare_reader = GitBareReader::new(&bare, &sha);
        // `local_objects_only` forces the `git show` fallback decode point.
        let show_reader = GitBareReader::new(&bare, &sha).local_objects_only();
        for (name, _) in &files {
            let path = Path::new(name);
            let expected = fs_reader.read_file(path);
            for (label, reader) in [("batch", &bare_reader), ("show", &show_reader)] {
                let got = reader.read_file(path);
                match (&expected, &got) {
                    (Ok(e), Ok(g)) => assert_eq!(e, g, "{name} via {label}"),
                    (Err(e), Err(g)) => assert_eq!(
                        e.downcast_ref::<BinarySource>().is_some(),
                        g.downcast_ref::<BinarySource>().is_some(),
                        "{name} via {label}: {e:#} vs {g:#}"
                    ),
                    _ => panic!("{name} via {label}: filesystem {expected:?} vs bare {got:?}"),
                }
            }
        }
        // The headline case, spelled out: Latin-1 keeps its file, lossily.
        assert_eq!(
            bare_reader.read_file(Path::new("latin1.rs")).unwrap(),
            "fn f(){}\n// caf\u{fffd}\n"
        );
        assert!(
            bare_reader
                .read_file(Path::new("nul_early.rs"))
                .unwrap_err()
                .downcast_ref::<BinarySource>()
                .is_some(),
            "a leading NUL is binary on the bare reader too"
        );
    }

    /// Lossy decoding can grow text (each invalid byte becomes a 3-byte
    /// U+FFFD). The bare reader holds the DECODED text to the source ceiling
    /// exactly as `FilesystemReader::read_file` does, with the same typed error.
    #[test]
    fn bare_reader_refuses_text_that_lossy_decoding_grew_past_the_limit() {
        let limit = crate::index_limits::MIN_MAX_SOURCE_FILE_BYTES;
        let blob = vec![0xe9u8; 600]; // 600 bytes <= limit, 1800 once decoded
        let (_tmp, bare, sha) = setup_bare_repo_bytes(&[("grown.rs", &blob)]);
        let limits = crate::index_limits::IndexLimits::new(limit).unwrap();
        let bare_reader = GitBareReader::with_limits(&bare, &sha, limits);
        let show_reader = GitBareReader::with_limits(&bare, &sha, limits).local_objects_only();
        let fs_dir = TempDir::new().unwrap();
        std::fs::write(fs_dir.path().join("grown.rs"), &blob).unwrap();
        let fs_reader = FilesystemReader::with_limits(fs_dir.path(), limits);

        let expected = fs_reader.read_file(Path::new("grown.rs")).unwrap_err();
        assert!(expected.downcast_ref::<SourceTooLarge>().is_some());
        for (label, reader) in [("batch", &bare_reader), ("show", &show_reader)] {
            let got = reader.read_file(Path::new("grown.rs")).unwrap_err();
            assert!(
                got.downcast_ref::<SourceTooLarge>().is_some(),
                "{label}: {got:#}"
            );
        }
    }

    /// nw-899 counterweight: POLICY files stay strict on the bare reader, as
    /// on the filesystem reader (nw-684 Task 5c) - an invalid byte in a
    /// `.brainignore` must not become U+FFFD and change a pattern.
    #[test]
    fn bare_reader_optional_policy_file_stays_strict_on_invalid_utf8() {
        let (_tmp, bare, sha) =
            setup_bare_repo_bytes(&[(".brainignore", b"secret\xe9/\n"), ("a.rs", b"fn a(){}\n")]);
        let reader = GitBareReader::new(&bare, &sha);
        let err = reader
            .read_optional_file(Path::new(".brainignore"))
            .unwrap_err();
        assert!(
            err.chain()
                .any(|c| c.downcast_ref::<std::string::FromUtf8Error>().is_some()),
            "{err:#}"
        );
        assert_eq!(reader.read_optional_file(Path::new("nope")).unwrap(), None);
    }

    fn sorted(mut v: Vec<PathBuf>) -> Vec<PathBuf> {
        v.sort();
        v
    }

    /// nw-908: `[[repos]] exclude` / `unskip` apply to the bare reader exactly
    /// as to the filesystem reader - same listing, same per-path verdicts.
    #[test]
    fn bare_reader_honours_exclude_and_unskip_like_the_filesystem_reader() {
        let files: &[(&str, &str)] = &[
            ("src/keep.rs", "fn keep(){}\n"),
            ("escape/ex.rs", "fn excluded_fn(){}\n"),
            ("vendor/v.rs", "fn vendor_fn(){}\n"),
            ("gen/out.gen.rs", "fn generated(){}\n"),
        ];
        let (tmp, bare, sha) = setup_bare_repo(files);
        let excludes = vec!["escape/**".to_string(), "*.gen.rs".to_string()];
        let unskip = vec!["vendor".to_string()];

        let bare_reader = GitBareReader::new(&bare, &sha)
            .excluding(&excludes)
            .unwrap()
            .unskipping(&unskip);
        let fs_reader = FilesystemReader::new(&tmp.path().join("src_repo"))
            .excluding(&excludes)
            .unwrap()
            .unskipping(&unskip);

        let listed = sorted(bare_reader.list_files().unwrap());
        assert_eq!(
            listed,
            vec![PathBuf::from("src/keep.rs"), PathBuf::from("vendor/v.rs")],
            "excluded files are gone and the unskipped vendor/ is back"
        );
        let fs_listed: Vec<PathBuf> = sorted(fs_reader.list_files().unwrap())
            .into_iter()
            .filter(|p| p.extension().is_some_and(|e| e == "rs"))
            .collect();
        assert_eq!(listed, fs_listed, "bare and filesystem listings agree");

        for (path, _) in files {
            assert_eq!(
                ContentReader::accepts_path(&bare_reader, Path::new(path)),
                ContentReader::accepts_path(&fs_reader, Path::new(path)),
                "accepts_path({path}) must agree (incremental route)"
            );
            assert_eq!(
                ContentReader::skips_path(&bare_reader, Path::new(path)),
                ContentReader::skips_path(&fs_reader, Path::new(path)),
                "skips_path({path}) must agree (incremental route)"
            );
        }
    }

    /// nw-928: these objects are present, so even an unresolvable origin is
    /// irrelevant to tree/size/body reads and the no-op prefetch. Previously
    /// every command tried to resolve that origin before spawning Git.
    #[test]
    fn server_reader_cached_objects_do_not_require_resolvable_origin() {
        let (_tmp, bare, sha) = setup_bare_repo(&[("present.rs", "pub fn present() {}\n")]);
        super::test_util::git(
            &bare,
            &[
                "remote",
                "set-url",
                "origin",
                "https://example.invalid/repo.git",
            ],
        );
        let reader = GitBareReader::new(&bare, &sha).with_credential_method(None);
        assert_eq!(
            reader.list_files().unwrap(),
            vec![PathBuf::from("present.rs")]
        );
        assert_eq!(
            reader.read_file(Path::new("present.rs")).unwrap(),
            "pub fn present() {}\n"
        );
        assert_eq!(
            reader
                .read_file_via_show(Path::new("present.rs"), decode_git_blob)
                .unwrap(),
            "pub fn present() {}\n"
        );
        assert_eq!(
            reader
                .prefetch_blobs(&[PathBuf::from("present.rs")])
                .unwrap(),
            0
        );
        assert!(reader.read_file(Path::new("absent.rs")).is_err());
        let command = reader.read_command(&["cat-file", "--batch"]).unwrap();
        let env: std::collections::HashMap<_, _> = command.get_envs().collect();
        assert_eq!(
            env.get(std::ffi::OsStr::new("GIT_NO_LAZY_FETCH")),
            Some(&Some(std::ffi::OsStr::new("1")))
        );
        assert_eq!(
            env.get(std::ffi::OsStr::new("GIT_ALLOW_PROTOCOL")),
            Some(&Some(std::ffi::OsStr::new("")))
        );
    }

    /// nw-908: policy changes the eligibility fingerprint, but an unconfigured
    /// repo keeps its stored one (no forced re-index for everyone).
    #[test]
    fn bare_reader_fingerprint_tracks_policy_and_keeps_the_default() {
        let (_tmp, bare, sha) = setup_bare_repo(&[("a.rs", "fn a(){}\n")]);
        let default = GitBareReader::new(&bare, &sha).eligibility_fingerprint();
        let legacy = crate::hash::blake3_hex(
            &serde_json::json!({
                "reader": "git-bare-v2",
                "max_source_file_bytes": IndexLimits::default().max_source_file_bytes(),
            })
            .to_string(),
        );
        assert_eq!(default, legacy, "unconfigured fingerprint is unchanged");
        let excluded = GitBareReader::new(&bare, &sha)
            .excluding(&["a/**".to_string()])
            .unwrap();
        let unskipped = GitBareReader::new(&bare, &sha).unskipping(&["public".to_string()]);
        assert_ne!(default, excluded.eligibility_fingerprint());
        assert_ne!(default, unskipped.eligibility_fingerprint());
        assert_ne!(
            excluded.eligibility_fingerprint(),
            unskipped.eligibility_fingerprint()
        );
    }

    /// Configured server credentials must reach the actual pooled child and
    /// both one-shot reads, including when blobs really are absent locally.
    #[cfg(unix)]
    #[test]
    fn server_reader_gh_credentials_reach_missing_blob_reads() {
        server_reader_credential_case("gh");
    }

    #[cfg(unix)]
    #[test]
    fn server_reader_env_credentials_reach_missing_blob_reads() {
        server_reader_credential_case("env");
    }

    #[cfg(unix)]
    #[test]
    fn server_reader_unsafe_origin_is_refused_before_credentials() {
        server_reader_credential_case("unsafe-origin");
    }

    #[cfg(unix)]
    #[test]
    fn server_reader_local_objects_only_never_authenticates_or_fetches() {
        server_reader_credential_case("local-only");
    }

    #[cfg(unix)]
    #[test]
    fn server_reader_without_https_credentials_does_not_inherit_a_helper() {
        server_reader_credential_case("none");
        server_reader_credential_case("ssh");
    }

    /// Process-local PATH/env avoid races with the rest of the Rust suite.
    /// The shim gates only body reads using real Git's credential protocol,
    /// then execs real Git so the batch process retains its PID and pipes.
    #[cfg(unix)]
    fn server_reader_credential_case(case: &str) {
        use std::os::unix::fs::PermissionsExt;
        let child_case = std::env::var("NW_READER_CREDENTIAL_CHILD").ok();
        if child_case
            .as_deref()
            .is_some_and(|selected| selected != case)
        {
            return;
        }
        if child_case.as_deref() != Some(case) {
            let dir = tempfile::tempdir().unwrap();
            let real_git = std::env::split_paths(&std::env::var_os("PATH").unwrap())
                .map(|p| p.join("git"))
                .find(|p| p.is_file())
                .unwrap()
                .canonicalize()
                .unwrap();
            let shim = dir.path().join("git");
            std::fs::write(&shim, r#"#!/bin/sh
set -eu
mode=other
previous=
for arg in "$@"; do
    if test "$previous" = cat-file; then
        case "$arg" in --batch) mode=batch;; -s) mode=size;; esac
    fi
    test "$arg" != show || mode=show
    test "$arg" != fetch || mode=fetch
    previous=$arg
done
if test "$mode" = fetch && test "${GIT_NO_LAZY_FETCH:-}" != 1; then
    answer=$(printf 'protocol=https\nhost=github.com\n\n' | "$NW_REAL_GIT" credential fill 2>/dev/null) || exit 93
    case "$answer" in *password=synthetic-reader-token*) ;; *) exit 94;; esac
    printf '%s\n' "$mode" >> "$NW_READ_GATE_LOG"
fi
exec "$NW_REAL_GIT" "$@"
"#).unwrap();
            let gh = dir.path().join("gh");
            std::fs::write(
                &gh,
                r#"#!/bin/sh
host=
while IFS== read -r key value; do
    test "$key" != host || host=$value
done
if test "$host" = github.com; then
    printf '%s\n' username=fixture password=synthetic-reader-token
fi
"#,
            )
            .unwrap();
            for path in [&shim, &gh] {
                std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700)).unwrap();
            }
            let path = std::env::join_paths(
                std::iter::once(dir.path().to_path_buf())
                    .chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
            )
            .unwrap();
            let git_version = Command::new(&real_git).arg("--version").output().unwrap();
            let git_diagnostic = format!(
                "{} ({})",
                real_git.display(),
                String::from_utf8_lossy(&git_version.stdout).trim()
            );
            let test_name = std::thread::current().name().unwrap().to_string();
            let output = Command::new(std::env::current_exe().unwrap())
                .args(["--exact", &test_name, "--nocapture"])
                .env("NW_READER_CREDENTIAL_CHILD", case)
                .env("NW_REAL_GIT", real_git)
                .env("NW_READ_GATE_LOG", dir.path().join("gates.log"))
                .env("PATH", path)
                .env("GH_TOKEN", "synthetic-reader-token")
                .env("GH_CONFIG_DIR", dir.path().join("gh-config"))
                .env_remove("GITHUB_TOKEN")
                .env_remove("GH_HOST")
                .env_remove("GIT_ASKPASS")
                .env_remove("GIT_NO_LAZY_FETCH")
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "credential case {case}, git {git_diagnostic}: {}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }
        let (_tmp, bare, sha) = blobless_bare_repo(2);
        assert_eq!(
            missing_blobs(&bare, &sha),
            2,
            "fixture must begin genuinely blobless"
        );
        let gate_log = PathBuf::from(std::env::var_os("NW_READ_GATE_LOG").unwrap());
        let method = match case {
            "none" => None,
            "unsafe-origin" | "local-only" => Some("gh".to_string()),
            _ => Some(case.to_string()),
        };
        let reader = GitBareReader::new(&bare, &sha).with_credential_method(method);
        if case == "unsafe-origin" {
            super::test_util::git(
                &bare,
                &[
                    "remote",
                    "set-url",
                    "origin",
                    "https://127.0.0.1:9/private.git",
                ],
            );
            let error = reader.read_file(Path::new("f0.rs")).unwrap_err();
            assert!(
                format!("{error:#}").contains("private/loopback"),
                "guard must explain refusal: {error:#}"
            );
            assert!(
                !gate_log.exists(),
                "unsafe origin must not reach a credential helper"
            );
            assert_eq!(missing_blobs(&bare, &sha), 2);
            return;
        }
        if case == "local-only" {
            let reader = reader.local_objects_only();
            assert!(reader.read_file(Path::new("f0.rs")).is_err());
            assert!(
                !gate_log.exists(),
                "local-only reads must never authenticate"
            );
            assert_eq!(
                missing_blobs(&bare, &sha),
                2,
                "local-only reads cannot fetch"
            );
            return;
        }
        if case == "none" || case == "ssh" {
            assert!(reader.read_file(Path::new("f0.rs")).is_err());
            assert!(!gate_log.exists(), "no HTTPS helper may be inherited");
            assert_eq!(missing_blobs(&bare, &sha), 2);
            return;
        }
        assert_eq!(
            reader.read_file(Path::new("f0.rs")).unwrap(),
            "pub fn f0() {}\n"
        );
        // The offline child may exit on a missing promisor object on old
        // Git. A cached follow-up must restart/use the pool without fetching.
        assert_eq!(
            reader.read_file(Path::new("f0.rs")).unwrap(),
            "pub fn f0() {}\n"
        );
        assert!(
            reader.batch.lock().unwrap().is_some(),
            "cached read uses a live pooled child"
        );
        assert_eq!(missing_blobs(&bare, &sha), 1);
        assert_eq!(
            reader
                .read_file_via_show(Path::new("f1.rs"), decode_git_blob)
                .unwrap(),
            "pub fn f1() {}\n"
        );
        assert_eq!(missing_blobs(&bare, &sha), 0);
        assert!(
            reader.batch.lock().unwrap().is_none(),
            "explicit fetch retires the pooled object's old pack view"
        );
        assert_eq!(
            reader.read_file(Path::new("f1.rs")).unwrap(),
            "pub fn f1() {}\n"
        );
        assert!(reader.batch.lock().unwrap().is_some());
        assert_eq!(std::fs::read_to_string(gate_log).unwrap(), "fetch\nfetch\n");
    }

    /// nw-832: prefetching N blobs of a blobless clone is O(1) fetches (one
    /// pack here), not one per blob; and it fetches only what was asked for.
    #[test]
    fn prefetch_blobs_fetches_a_blobless_clone_in_one_run() {
        let (_tmp, bare, sha) = blobless_bare_repo(40);
        let reader = GitBareReader::new(&bare, &sha);
        let before = pack_count(&bare);
        assert_eq!(missing_blobs(&bare, &sha), 40);

        // Everything but f0.rs..f4.rs (stand-in for excluded/unparseable files).
        let wanted: Vec<PathBuf> = (5..40).map(|i| PathBuf::from(format!("f{i}.rs"))).collect();
        let fetched = reader.prefetch_blobs(&wanted).unwrap();

        assert_eq!(fetched, 35);
        assert_eq!(
            pack_count(&bare) - before,
            1,
            "35 blobs must arrive in a single fetch"
        );
        assert_eq!(
            missing_blobs(&bare, &sha),
            5,
            "unrequested blobs stay remote"
        );
        // Idempotent: nothing left to fetch for the same set.
        assert_eq!(reader.prefetch_blobs(&wanted).unwrap(), 0);
        assert_eq!(pack_count(&bare) - before, 1);
        // And reads of prefetched files do not fetch again.
        for i in 5..40 {
            reader.read_file(Path::new(&format!("f{i}.rs"))).unwrap();
        }
        assert_eq!(pack_count(&bare) - before, 1);
    }

    /// nw-832 baseline: without a prefetch, lazy reads cost one fetch per blob.
    #[test]
    fn lazy_reads_without_prefetch_fetch_once_per_blob() {
        let (_tmp, bare, sha) = blobless_bare_repo(6);
        let reader = GitBareReader::new(&bare, &sha);
        let before = pack_count(&bare);
        for i in 0..6 {
            reader.read_file(Path::new(&format!("f{i}.rs"))).unwrap();
        }
        assert!(
            pack_count(&bare) - before >= 6,
            "premise of nw-832: one fetch per lazily-read blob"
        );
    }

    /// nw-832: `prefetch_for_index` covers the full-index set (every listed
    /// parseable file) and the incremental set (only files changed since the
    /// previous SHA), and `local_objects_only` never touches the network.
    #[test]
    fn prefetch_for_index_covers_full_and_incremental_sets() {
        let (tmp, bare, sha) = blobless_bare_repo(12);
        let src = tmp.path().join("src");
        let reader = GitBareReader::new(&bare, &sha);
        let before = pack_count(&bare);
        assert_eq!(
            GitBareReader::new(&bare, &sha)
                .local_objects_only()
                .prefetch_for_index(None, crate::index::is_parseable)
                .unwrap(),
            0
        );
        assert_eq!(
            missing_blobs(&bare, &sha),
            12,
            "repair mode fetches nothing"
        );

        assert_eq!(
            reader
                .prefetch_for_index(None, crate::index::is_parseable)
                .unwrap(),
            12
        );
        assert_eq!(pack_count(&bare) - before, 1);

        // Incremental: a new commit touching two files, one added.
        std::fs::write(src.join("f1.rs"), "pub fn f1_changed() {}\n").unwrap();
        std::fs::write(src.join("new.rs"), "pub fn new_one() {}\n").unwrap();
        for args in [&["add", "."][..], &["commit", "-q", "-m", "two"][..]] {
            assert!(
                Command::new("git")
                    .args(args)
                    .current_dir(&src)
                    .status()
                    .unwrap()
                    .success()
            );
        }
        let fetch = Command::new("git")
            .arg("-C")
            .arg(&bare)
            .args([
                "fetch",
                "-q",
                "origin",
                "+HEAD:refs/heads/next",
                "--filter=blob:none",
            ])
            .output()
            .unwrap();
        assert!(fetch.status.success(), "{fetch:?}");
        let new_sha = String::from_utf8(
            Command::new("git")
                .arg("-C")
                .arg(&bare)
                .args(["rev-parse", "refs/heads/next"])
                .output()
                .unwrap()
                .stdout,
        )
        .unwrap()
        .trim()
        .to_string();
        let next = GitBareReader::new(&bare, &new_sha);
        let before = pack_count(&bare);
        assert_eq!(
            next.prefetch_for_index(Some(&sha), crate::index::is_parseable)
                .unwrap(),
            2,
            "only the changed f1.rs and the added new.rs"
        );
        assert_eq!(pack_count(&bare) - before, 1);
    }

    #[test]
    fn git_bare_reader_read_file() {
        let (_tmp, bare, sha) = setup_bare_repo(&[
            ("main.js", "function greet() {}"),
            ("lib/util.js", "export const x = 1;"),
        ]);
        let reader = GitBareReader::new(&bare, &sha);
        assert_eq!(
            reader.read_file(Path::new("main.js")).unwrap(),
            "function greet() {}"
        );
        assert_eq!(
            reader.read_file(Path::new("lib/util.js")).unwrap(),
            "export const x = 1;"
        );
    }

    #[test]
    fn a_lone_cr_blob_read_from_a_bare_clone_matches_its_lf_twin() {
        // nw-386 RESIDUAL. `normalize_lone_cr` shipped wired only into
        // `FilesystemReader::read_file`, so both symptoms survived verbatim on
        // `GitBareReader` — which is the body reader for `read_symbols` in
        // SERVER mode and for bare-clone indexing. A lone-CR source contributed
        // ZERO symbols (the leading `//` comment never terminates without a
        // `\n`, so tree-sitter swallows the file) and every span collapsed to
        // line 1, making `read_symbols` return the whole file per symbol.
        //
        // COUNTERWEIGHT, and the reason this is not `replace('\r', "\n")`: CRLF
        // was ALREADY CORRECT on this reader too, so it must come back byte for
        // byte. LF is asserted alongside it as the untouched control.
        let lf = "// header\nfn one() {}\nfn two() {}\n";
        let cr = lf.replace('\n', "\r");
        let crlf = lf.replace('\n', "\r\n");
        let (_tmp, bare, sha) = setup_bare_repo(&[
            ("cr.rs", cr.as_str()),
            ("lf.rs", lf),
            ("crlf.rs", crlf.as_str()),
        ]);
        let reader = GitBareReader::new(&bare, &sha);

        assert_eq!(
            reader.read_file(Path::new("cr.rs")).unwrap(),
            lf,
            "a lone-CR blob must read as its LF twin through GitBareReader too"
        );
        assert_eq!(
            reader.read_file(Path::new("lf.rs")).unwrap(),
            lf,
            "LF must be untouched"
        );
        assert_eq!(
            reader.read_file(Path::new("crlf.rs")).unwrap(),
            crlf,
            "CRLF is already correct and must survive byte for byte"
        );
        // Byte length is preserved, which is what keeps the byte offsets the
        // store already holds valid.
        assert_eq!(
            reader.read_file(Path::new("cr.rs")).unwrap().len(),
            cr.len()
        );

        // The `git show` fallback is a SEPARATE decode point, reached whenever
        // the pooled `cat-file --batch` process fails to spawn or dies
        // mid-stream. Exercised directly because that failure cannot be induced
        // from the public surface, and a fix applied to only one of the two
        // arms would be correct until the day a subprocess died.
        assert_eq!(
            reader
                .read_file_via_show(Path::new("cr.rs"), decode_git_blob)
                .unwrap(),
            lf,
            "the git-show fallback must normalise identically to the batch path"
        );
        assert_eq!(
            reader
                .read_file_via_show(Path::new("crlf.rs"), decode_git_blob)
                .unwrap(),
            crlf,
            "the git-show fallback must leave CRLF alone"
        );
    }

    #[test]
    fn git_bare_reader_missing_file() {
        let (_tmp, bare, sha) = setup_bare_repo(&[("a.txt", "hi")]);
        let reader = GitBareReader::new(&bare, &sha);
        assert!(reader.read_file(Path::new("nope.txt")).is_err());
    }

    #[test]
    fn git_bare_reader_list_files() {
        let (_tmp, bare, sha) = setup_bare_repo(&[
            ("src/lib.rs", ""),
            ("src/main.rs", "fn main() {}"),
            ("README.md", "# Hello"),
        ]);
        let reader = GitBareReader::new(&bare, &sha);
        let files = reader.list_files().unwrap();
        let names: Vec<String> = files
            .iter()
            .map(|p| p.to_string_lossy().to_string())
            .collect();
        assert!(names.contains(&"src/lib.rs".to_string()));
        assert!(names.contains(&"src/main.rs".to_string()));
        assert!(names.contains(&"README.md".to_string()));
    }

    #[test]
    fn git_bare_reader_list_files_skips_skip_dirs() {
        // nw-652: `target/` counts as build output only beside a manifest, so
        // the fixture is the Rust crate it always implied.
        let (_tmp, bare, sha) = setup_bare_repo(&[
            ("Cargo.toml", "[package]\nname = \"x\"\n"),
            ("src/lib.rs", ""),
            ("node_modules/foo/bar.js", "junk"),
            ("target/debug/x.rs", "junk"),
        ]);
        let reader = GitBareReader::new(&bare, &sha);
        let files = reader.list_files().unwrap();
        let names: Vec<String> = files
            .iter()
            .map(|p| p.to_string_lossy().to_string())
            .collect();
        assert!(names.contains(&"src/lib.rs".to_string()));
        assert!(!names.iter().any(|n| n.contains("node_modules")));
        assert!(!names.iter().any(|n| n.contains("target")));
    }

    #[test]
    fn git_bare_reader_keeps_a_source_target_dir_and_gates_on_the_tree() {
        // nw-652: the bare route has no working tree to stat, so the manifest
        // gate is answered from the committed tree itself. A root `Cargo.toml`
        // gates the ROOT `target/` only — never a nested source one.
        let (_tmp, bare, sha) = setup_bare_repo(&[
            ("Cargo.toml", "[package]\nname = \"x\"\n"),
            ("target/debug/gen.rs", "junk"),
            ("src/screens/target/TargetEditMode.tsx", "export {}"),
        ]);
        let reader = GitBareReader::new(&bare, &sha);
        let files = reader.list_files().unwrap();
        assert!(
            files.contains(&PathBuf::from("src/screens/target/TargetEditMode.tsx")),
            "{files:?}"
        );
        assert!(
            !files.contains(&PathBuf::from("target/debug/gen.rs")),
            "{files:?}"
        );
        // The incremental route asks the same question through the trait.
        assert!(!reader.skips_path(Path::new("src/screens/target/TargetEditMode.tsx")));
        assert!(reader.skips_path(Path::new("target/debug/gen.rs")));
        assert!(!reader.has_file(Path::new("src")), "a tree is not a file");

        // A manifest larger than the configured source ceiling is still a
        // manifest: the tree answers, not a read that the limit refuses.
        let big = format!("[package]\nname = \"x\"\n#{}\n", "x".repeat(20_000));
        let (_tmp, bare, sha) = setup_bare_repo(&[
            ("Cargo.toml", big.as_str()),
            ("target/debug/gen.rs", "junk"),
        ]);
        let small =
            crate::index_limits::IndexLimits::new(crate::index_limits::MIN_MAX_SOURCE_FILE_BYTES)
                .unwrap();
        assert!(big.len() as u64 > small.max_source_file_bytes());
        let reader = GitBareReader::with_limits(&bare, &sha, small);
        assert!(reader.skips_path(Path::new("target/debug/gen.rs")));
        assert!(
            !reader
                .list_files()
                .unwrap()
                .iter()
                .any(|f| f.starts_with("target"))
        );
    }

    #[test]
    fn the_default_has_file_gates_target_for_readers_without_a_filesystem() {
        // nw-652: readers that override neither `has_file` nor `skips_path`
        // (in-memory and captured readers) answer the manifest gate by READING
        // the probe. A default that said "yes" to every probe would prune a
        // source `target/`; one that said "no" would admit Cargo output.
        struct InMemory(std::collections::BTreeMap<PathBuf, String>);
        impl ContentReader for InMemory {
            fn read_file(&self, rel_path: &Path) -> Result<String> {
                self.0
                    .get(rel_path)
                    .cloned()
                    .ok_or_else(|| anyhow::anyhow!("absent"))
            }
            fn list_files(&self) -> Result<Vec<PathBuf>> {
                Ok(self.0.keys().cloned().collect())
            }
            fn file_meta_nanos(&self, _rel_path: &Path) -> Result<Option<(u64, u64)>> {
                Ok(None)
            }
            fn root(&self) -> &Path {
                Path::new("/in-memory")
            }
            fn version_id(&self) -> &str {
                "memory"
            }
        }
        let reader = InMemory(
            [
                ("Cargo.toml", "[package]\n"),
                ("target/debug/gen.rs", "fn g() {}"),
                ("src/screens/target/Edit.ts", "export {}"),
            ]
            .into_iter()
            .map(|(path, body)| (PathBuf::from(path), body.to_string()))
            .collect(),
        );
        assert!(reader.has_file(Path::new("Cargo.toml")));
        assert!(!reader.has_file(Path::new("src/screens/Cargo.toml")));
        assert!(reader.skips_path(Path::new("target/debug/gen.rs")));
        assert!(!reader.skips_path(Path::new("src/screens/target/Edit.ts")));
    }

    #[test]
    fn filesystem_reader_walks_a_source_target_dir_and_prunes_a_cargo_one() {
        // nw-652: the walk, `accepts_path` (the watcher's filter) and
        // `skips_path` (the incremental loop's) must give one answer.
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("src/screens/target")).unwrap();
        std::fs::create_dir_all(root.join("crates/a/target/debug")).unwrap();
        std::fs::create_dir_all(root.join("relocated/target/debug")).unwrap();
        std::fs::write(root.join("src/screens/target/Edit.ts"), "export {}").unwrap();
        std::fs::write(
            root.join("crates/a/Cargo.toml"),
            "[package]\nname = \"a\"\n",
        )
        .unwrap();
        std::fs::write(root.join("crates/a/target/debug/gen.rs"), "fn g() {}").unwrap();
        std::fs::write(
            root.join("relocated/target/CACHEDIR.TAG"),
            "Signature: 8a477f597d28d172789f06886806bc55",
        )
        .unwrap();
        std::fs::write(root.join("relocated/target/debug/out.rs"), "fn o() {}").unwrap();
        let reader = FilesystemReader::new(root);
        let files = reader.list_files().unwrap();
        assert!(
            files.contains(&PathBuf::from("src/screens/target/Edit.ts")),
            "{files:?}"
        );
        assert!(
            !files.iter().any(|f| f.starts_with("crates/a/target")),
            "{files:?}"
        );
        assert!(
            !files.iter().any(|f| f.starts_with("relocated/target")),
            "{files:?}"
        );
        let pruned: Vec<String> = reader.skipped_dirs().into_iter().map(|d| d.path).collect();
        assert!(
            pruned.contains(&"crates/a/target".to_string()),
            "{pruned:?}"
        );
        assert!(
            pruned.contains(&"relocated/target".to_string()),
            "{pruned:?}"
        );
        assert!(!pruned.iter().any(|p| p.contains("screens")), "{pruned:?}");
        for (rel, skipped) in [
            ("src/screens/target/Edit.ts", false),
            ("crates/a/target/debug/gen.rs", true),
            ("relocated/target/debug/out.rs", true),
        ] {
            assert_eq!(reader.skips_path(Path::new(rel)), skipped, "{rel}");
            assert_eq!(reader.accepts_path(Path::new(rel)), !skipped, "{rel}");
        }
    }

    #[test]
    fn git_bare_superseded_fingerprint_is_the_verbatim_v1_payload() {
        // Review N3: the bare reader's pre-nw-652 payload, verbatim. If the
        // superseded list drifts from it, a bare-clone repo not re-indexed
        // since 10.1.1 blocks the manifest rebuild again (nw-680).
        let reader = GitBareReader::with_limits(
            Path::new("/nonexistent/bare.git"),
            "HEAD",
            IndexLimits::default(),
        );
        let version_one = crate::hash::blake3_hex(
            &serde_json::json!({
                "reader": "git-bare-v1",
                "max_source_file_bytes": IndexLimits::default()
                    .max_source_file_bytes(),
            })
            .to_string(),
        );
        assert_eq!(
            reader.superseded_eligibility_fingerprints(),
            std::slice::from_ref(&version_one)
        );
        // Counterweight: the current fingerprint is not the v1 one.
        assert_ne!(reader.eligibility_fingerprint(), version_one);
    }

    #[test]
    fn eligibility_fingerprint_moved_off_the_name_only_target_rule() {
        // nw-652: a graph indexed under the name-only rule is missing every
        // source `target/`, and only a changed fingerprint makes the next
        // incremental run fall back to the full index that restores them.
        // This is the version-1 payload, verbatim; if it ever matches again,
        // existing graphs silently keep the loss.
        let dir = tempfile::tempdir().unwrap();
        let reader = FilesystemReader::new(dir.path());
        let excludes: Vec<String> = Vec::new();
        let unskip: Vec<&String> = Vec::new();
        let version_one = crate::hash::blake3_hex(
            &serde_json::json!({
                "version": 1, "excludes": excludes, "unskip": unskip,
                "skip_dirs": crate::index::SKIP_DIRS,
                "max_source_file_bytes": reader.limits.max_source_file_bytes(),
            })
            .to_string(),
        );
        assert_ne!(reader.eligibility_fingerprint(), version_one);
        // nw-680: the superseded list reproduces version 1 exactly, or the
        // manifest reconciliation would still refuse every un-reindexed repo.
        assert_eq!(
            reader.superseded_eligibility_fingerprints(),
            std::slice::from_ref(&version_one)
        );
        // COUNTERWEIGHT: the rebuilt payload must be faithful, or the
        // inequality above holds for a reason unrelated to the version.
        let version_two = crate::hash::blake3_hex(
            &serde_json::json!({
                "version": 2, "excludes": excludes, "unskip": unskip,
                "skip_dirs": crate::index::SKIP_DIRS,
                "max_source_file_bytes": reader.limits.max_source_file_bytes(),
            })
            .to_string(),
        );
        assert_eq!(reader.eligibility_fingerprint(), version_two);
        let bare_v1 = crate::hash::blake3_hex(
            &serde_json::json!({
                "reader": "git-bare-v1",
                "max_source_file_bytes": reader.limits.max_source_file_bytes(),
            })
            .to_string(),
        );
        let (_tmp, bare, sha) = setup_bare_repo(&[("a.rs", "")]);
        let bare_reader = GitBareReader::new(&bare, &sha);
        assert_ne!(bare_reader.eligibility_fingerprint(), bare_v1);
        let bare_v2 = crate::hash::blake3_hex(
            &serde_json::json!({
                "reader": "git-bare-v2",
                "max_source_file_bytes": bare_reader.limits.max_source_file_bytes(),
            })
            .to_string(),
        );
        assert_eq!(bare_reader.eligibility_fingerprint(), bare_v2);
    }

    #[test]
    fn git_bare_reader_file_meta_nanos() {
        let (_tmp, bare, sha) = setup_bare_repo(&[("hello.txt", "world")]);
        let reader = GitBareReader::new(&bare, &sha);
        let meta = reader.file_meta_nanos(Path::new("hello.txt")).unwrap();
        assert!(
            meta.is_none(),
            "GitBareReader should return None (no filesystem mtime)"
        );
    }

    #[test]
    fn git_bare_reader_file_meta_missing() {
        let (_tmp, bare, sha) = setup_bare_repo(&[("a.txt", "x")]);
        let reader = GitBareReader::new(&bare, &sha);
        let meta = reader.file_meta_nanos(Path::new("missing.txt")).unwrap();
        assert!(
            meta.is_none(),
            "GitBareReader returns None for all paths (no filesystem mtime)"
        );
    }

    #[test]
    fn git_bare_reader_root_and_version() {
        let (_tmp, bare, sha) = setup_bare_repo(&[("a.txt", "x")]);
        let reader = GitBareReader::new(&bare, &sha);
        assert_eq!(reader.root(), bare.as_path());
        assert_eq!(reader.version_id(), sha);
    }

    #[test]
    fn git_bare_reader_from_head() {
        let (_tmp, bare, sha) = setup_bare_repo(&[("a.txt", "x")]);
        let reader = GitBareReader::from_head(&bare).unwrap();
        assert_eq!(reader.version_id(), sha);
        assert_eq!(reader.read_file(Path::new("a.txt")).unwrap(), "x");
    }

    #[test]
    fn git_bare_reader_reads_multiple_files_one_reader() {
        // The pooled cat-file --batch process must stay in sync across many
        // reads (including repeats and nested paths) through a single reader.
        let (_tmp, bare, sha) = setup_bare_repo(&[
            ("a.txt", "alpha"),
            ("dir/b.txt", "bravo"),
            ("dir/sub/c.txt", "charlie\nmultiline"),
        ]);
        let reader = GitBareReader::new(&bare, &sha);

        assert_eq!(reader.read_file(Path::new("a.txt")).unwrap(), "alpha");
        assert_eq!(reader.read_file(Path::new("dir/b.txt")).unwrap(), "bravo");
        assert_eq!(
            reader.read_file(Path::new("dir/sub/c.txt")).unwrap(),
            "charlie\nmultiline"
        );
        // Repeat reads return identical content — the persistent stream framing
        // is consumed exactly per request.
        assert_eq!(reader.read_file(Path::new("a.txt")).unwrap(), "alpha");
        assert_eq!(reader.read_file(Path::new("dir/b.txt")).unwrap(), "bravo");
    }

    #[test]
    fn git_bare_reader_missing_path_does_not_wedge_stream() {
        // A missing path must error cleanly without desyncing the batch stream,
        // so subsequent valid reads still succeed through the same reader.
        let (_tmp, bare, sha) = setup_bare_repo(&[("present.txt", "here")]);
        let reader = GitBareReader::new(&bare, &sha);

        assert_eq!(reader.read_file(Path::new("present.txt")).unwrap(), "here");
        assert!(reader.read_file(Path::new("absent.txt")).is_err());
        assert_eq!(reader.read_file(Path::new("present.txt")).unwrap(), "here");
    }

    #[test]
    fn git_bare_reader_rejects_embedded_newline_path_without_wedging() {
        // A path with an embedded newline would split the `cat-file --batch`
        // request line and permanently desync the pooled reader. It must be
        // refused (Err) while the stream stays framed for subsequent reads.
        let (_tmp, bare, sha) = setup_bare_repo(&[("present.txt", "here")]);
        let reader = GitBareReader::new(&bare, &sha);

        assert_eq!(reader.read_file(Path::new("present.txt")).unwrap(), "here");
        assert!(
            reader.read_file(Path::new("weird\nname.txt")).is_err(),
            "embedded-newline path must be refused"
        );
        // The next valid read still succeeds — the stream was not desynced.
        assert_eq!(reader.read_file(Path::new("present.txt")).unwrap(), "here");
    }

    #[test]
    fn git_bare_reader_is_send_sync() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<GitBareReader>();
    }

    // ---------- discard_exact (pure helper) ----------

    #[test]
    fn discard_exact_consumes_exact_bytes() {
        use std::io::Cursor;
        let data = b"0123456789ABCDEF";
        let mut cur = Cursor::new(&data[..]);
        discard_exact(&mut cur, 10).unwrap();
        // The cursor is positioned exactly past the discarded bytes.
        let mut rest = Vec::new();
        cur.read_to_end(&mut rest).unwrap();
        assert_eq!(rest, b"ABCDEF");
    }

    #[test]
    fn discard_exact_spans_internal_buffer() {
        use std::io::Cursor;
        // Larger than discard_exact's 8 KiB scratch buffer to exercise looping.
        let data = vec![7u8; 20_000];
        let mut cur = Cursor::new(data);
        discard_exact(&mut cur, 19_999).unwrap();
        let mut rest = Vec::new();
        cur.read_to_end(&mut rest).unwrap();
        assert_eq!(rest, vec![7u8]);
    }

    #[test]
    fn discard_exact_errors_on_short_stream() {
        use std::io::Cursor;
        let mut cur = Cursor::new(vec![0u8; 5]);
        assert!(discard_exact(&mut cur, 10).is_err());
    }

    // ---------- FIX 1: pooled child death / git show fallback ----------

    /// Kill (and reap) the pooled `cat-file --batch` child out from under the
    /// reader, simulating a dead process, then confirm reads recover.
    #[test]
    fn git_bare_reader_recovers_when_pooled_child_dies() {
        let (_tmp, bare, sha) =
            setup_bare_repo(&[("a.txt", "alpha"), ("b.txt", "bravo"), ("c.txt", "charlie")]);
        let reader = GitBareReader::new(&bare, &sha);

        // First read spawns and uses the pooled batch process.
        assert_eq!(reader.read_file(Path::new("a.txt")).unwrap(), "alpha");
        assert!(
            reader.batch.lock().unwrap().is_some(),
            "batch process should be spawned after first read"
        );

        // Kill the pooled child to simulate a dead/hung-then-killed git.
        {
            let mut guard = reader.batch.lock().unwrap();
            let batch = guard.as_mut().expect("batch spawned above");
            batch.child.kill().unwrap();
            batch.child.wait().unwrap();
        }

        // The next read must still return correct content via the git show
        // fallback, and clear the dead batch so the following read re-spawns.
        assert_eq!(reader.read_file(Path::new("b.txt")).unwrap(), "bravo");
        assert!(
            reader.batch.lock().unwrap().is_none(),
            "dead batch should be discarded so the next read re-spawns"
        );

        // A subsequent read re-spawns through the batch path and works.
        assert_eq!(reader.read_file(Path::new("c.txt")).unwrap(), "charlie");
        assert!(
            reader.batch.lock().unwrap().is_some(),
            "batch process should be re-spawned after a fallback read"
        );
        // ...and the re-spawned stream stays in sync across further reads.
        assert_eq!(reader.read_file(Path::new("a.txt")).unwrap(), "alpha");
    }

    /// Directly exercise the one-shot `git show` fallback path.
    #[test]
    fn git_bare_reader_read_file_via_show() {
        let (_tmp, bare, sha) =
            setup_bare_repo(&[("hello.txt", "world"), ("dir/nested.txt", "deep")]);
        let reader = GitBareReader::new(&bare, &sha);

        assert_eq!(
            reader
                .read_file_via_show(Path::new("hello.txt"), decode_git_blob)
                .unwrap(),
            "world"
        );
        assert_eq!(
            reader
                .read_file_via_show(Path::new("dir/nested.txt"), decode_git_blob)
                .unwrap(),
            "deep"
        );
        // A missing path must error rather than return empty content.
        assert!(
            reader
                .read_file_via_show(Path::new("absent.txt"), decode_git_blob)
                .is_err()
        );
    }

    // ---------- T6.1: non-ASCII paths, symlinks, gitlinks ----------

    /// Files with accented / CJK names must be listed with their real paths and
    /// be readable — not returned as git's C-quoted `"caf\303\251.md"` form,
    /// which never matches a cat-file spec and silently drops the file.
    #[test]
    fn git_bare_reader_lists_non_ascii_paths() {
        let (_tmp, bare, sha) = setup_bare_repo(&[
            ("café.md", "accented content"),
            ("日本語.md", "cjk content"),
            ("plain.md", "ascii"),
        ]);
        let reader = GitBareReader::new(&bare, &sha);
        let files = reader.list_files().unwrap();
        let names: Vec<String> = files
            .iter()
            .map(|p| p.to_string_lossy().to_string())
            .collect();
        assert!(
            names.contains(&"café.md".to_string()),
            "accented path missing/quoted: {names:?}"
        );
        assert!(
            names.contains(&"日本語.md".to_string()),
            "CJK path missing/quoted: {names:?}"
        );
        // The real (unquoted) path must be readable via cat-file.
        assert_eq!(
            reader.read_file(Path::new("café.md")).unwrap(),
            "accented content"
        );
        assert_eq!(
            reader.read_file(Path::new("日本語.md")).unwrap(),
            "cjk content"
        );
    }

    /// Symlink (mode 120000) and gitlink/submodule (mode 160000) tree entries
    /// must be skipped by `list_files` — a symlink's target-path text is not file
    /// content, and a gitlink has no blob to read. Mirrors `FilesystemReader`'s
    /// `follow_links(false)`.
    #[cfg(unix)]
    #[test]
    fn git_bare_reader_skips_symlinks_and_gitlinks() {
        use std::os::unix::fs::symlink;

        let tmp = TempDir::new().unwrap();
        let src = tmp.path().join("src_repo");
        std::fs::create_dir_all(&src).unwrap();
        let git = |args: &[&str]| {
            Command::new("git")
                .args(args)
                .current_dir(&src)
                .output()
                .unwrap();
        };
        git(&["init"]);
        git(&["config", "user.email", "test@test.com"]);
        git(&["config", "user.name", "Test"]);

        std::fs::write(src.join("real.txt"), "real content").unwrap();
        symlink("real.txt", src.join("link.txt")).unwrap();
        git(&["add", "real.txt", "link.txt"]);
        git(&["commit", "-m", "init"]);

        // Register a gitlink (mode 160000) pointing at the commit we just made.
        let head = Command::new("git")
            .args(["rev-parse", "HEAD"])
            .current_dir(&src)
            .output()
            .unwrap();
        let head = String::from_utf8(head.stdout).unwrap().trim().to_string();
        git(&[
            "update-index",
            "--add",
            "--cacheinfo",
            &format!("160000,{head},submod"),
        ]);
        git(&["commit", "-m", "add gitlink"]);

        let bare = tmp.path().join("repo.git");
        Command::new("git")
            .args([
                "clone",
                "--bare",
                &src.display().to_string(),
                &bare.display().to_string(),
            ])
            .output()
            .unwrap();
        let sha = String::from_utf8(
            Command::new("git")
                .args(["rev-parse", "HEAD"])
                .current_dir(&bare)
                .output()
                .unwrap()
                .stdout,
        )
        .unwrap()
        .trim()
        .to_string();

        let reader = GitBareReader::new(&bare, &sha);
        let names: Vec<String> = reader
            .list_files()
            .unwrap()
            .iter()
            .map(|p| p.to_string_lossy().to_string())
            .collect();
        assert!(
            names.contains(&"real.txt".to_string()),
            "regular file must still be listed: {names:?}"
        );
        assert!(
            !names.contains(&"link.txt".to_string()),
            "symlink must be skipped: {names:?}"
        );
        assert!(
            !names.contains(&"submod".to_string()),
            "gitlink/submodule must be skipped: {names:?}"
        );
    }

    // ---------- FIX 2: oversized blob cap on bare clones ----------

    /// A blob whose git-reported size exceeds the configured source limit must be skipped
    /// without being materialized, and the batch stream must stay framed so later
    /// valid reads through the same reader still succeed.
    #[test]
    fn git_bare_reader_skips_oversized_blob_and_keeps_stream_usable() {
        // Just over the cap; setup_bare_repo borrows &str so build it first.
        let limit = DEFAULT_MAX_SOURCE_FILE_BYTES;
        let big = "x".repeat(limit as usize + 1_000);
        let (_tmp, bare, sha) = setup_bare_repo(&[
            ("small.txt", "tiny"),
            ("big.txt", big.as_str()),
            ("after.txt", "still here"),
        ]);
        let reader = GitBareReader::new(&bare, &sha);

        // A normal read first, to prime the pooled batch process.
        assert_eq!(reader.read_file(Path::new("small.txt")).unwrap(), "tiny");

        // The oversized blob is skipped via a clear error (read_file's Err branch
        // makes callers skip just this file, not fail the whole index).
        let err = reader.read_file(Path::new("big.txt")).unwrap_err();
        assert!(
            err.to_string().contains("too large"),
            "expected an oversized-skip error, got: {err}"
        );
        // The batch must NOT have been discarded — the stream was kept framed by
        // read-and-discard, so it is still the live pooled process.
        assert!(
            reader.batch.lock().unwrap().is_some(),
            "oversized skip must not kill the pooled batch process"
        );

        // Later valid reads through the SAME reader still succeed, proving the
        // stream stayed in sync after discarding the oversized object.
        assert_eq!(
            reader.read_file(Path::new("after.txt")).unwrap(),
            "still here"
        );
        assert_eq!(reader.read_file(Path::new("small.txt")).unwrap(), "tiny");
    }

    #[test]
    fn git_show_fallback_enforces_the_same_object_size_limit() {
        let limit = crate::index_limits::MIN_MAX_SOURCE_FILE_BYTES;
        let big = "x".repeat(limit as usize + 1);
        let (_tmp, bare, sha) = setup_bare_repo(&[("big.rs", big.as_str())]);
        let reader = GitBareReader::with_limits(
            &bare,
            &sha,
            IndexLimits::new(limit).expect("test limit is valid"),
        );
        let error = reader
            .read_file_via_show(Path::new("big.rs"), decode_git_blob)
            .unwrap_err();
        let oversized = error.downcast_ref::<SourceTooLarge>().unwrap();
        assert_eq!(oversized.observed_bytes, limit + 1);
        assert_eq!(oversized.limit_bytes, limit);
    }

    /// True when the current process bypasses filesystem permission bits.
    /// A `0o000` directory is still readable by root, so the nw-287 tests have
    /// nothing to observe there and skip rather than fail spuriously.
    #[cfg(unix)]
    fn running_as_root() -> bool {
        // SAFETY: `geteuid` takes no arguments, touches no memory and cannot fail.
        unsafe { libc::geteuid() == 0 }
    }

    /// nw-287: an unreadable vault ROOT must be an error, not an empty listing.
    /// Returning `Ok(vec![])` is what lets the caller's stale-drop read
    /// "I saw no files" as "every file was deleted".
    #[cfg(unix)]
    #[test]
    fn list_files_errors_when_the_root_directory_is_unreadable() {
        use std::os::unix::fs::PermissionsExt;

        if running_as_root() {
            return;
        }

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("vault");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("a.md"), "# A\n").unwrap();

        let reader = FilesystemReader::new(&root);
        assert_eq!(reader.list_files().unwrap().len(), 1, "precondition");

        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o000)).unwrap();
        let observed = reader.list_files();
        // Restore BEFORE asserting so a failure still lets TempDir clean up.
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o755)).unwrap();

        let err = observed.expect_err(
            "an unreadable vault root must surface as Err; Ok(vec![]) is \
             indistinguishable from an empty vault and drives the nw-287 stale-drop",
        );
        let msg = format!("{err:#}").to_lowercase();
        assert!(
            msg.contains("permission")
                || msg.contains("denied")
                || msg.contains(&root.display().to_string().to_lowercase()),
            "the error must name the cause or the path, got: {err:#}"
        );
    }

    /// The contrast case that keeps the nw-287 fix from over-firing: a single
    /// unreadable SUBDIRECTORY is a partial-coverage problem, not an
    /// enumeration failure, so the files that were seen must still be returned.
    fn ignore_file_rows(reader: &FilesystemReader) -> Vec<SkippedDir> {
        reader
            .skipped_dirs()
            .into_iter()
            .filter(|row| row.reason == IGNORE_FILE_ERROR_REASON)
            .collect()
    }

    fn unreadable_rows(reader: &FilesystemReader) -> Vec<SkippedDir> {
        reader
            .skipped_dirs()
            .into_iter()
            .filter(|row| row.reason == UNREADABLE_DIR_REASON)
            .collect()
    }

    /// nw-651 review: a malformed `.gitignore` in an ANCESTOR of the walk root
    /// (a vault inside a git checkout) surfaces as an `Err` item carrying the
    /// ignore file's path. It was coded as an unreadable directory pinned to
    /// `.` — "nothing beneath the root was indexed, chmod it" — which retained
    /// every note as unobserved and blocked the vault's derivation, for a
    /// file the walk read fine. It is an ignore-file row naming the file.
    #[test]
    fn a_malformed_ancestor_gitignore_is_an_ignore_file_row_not_an_unreadable_root() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".git")).unwrap();
        std::fs::write(dir.path().join(".gitignore"), "ok.txt\nfoo{a,b\n").unwrap();
        let root = dir.path().join("vault");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("a.md"), "# A\n").unwrap();

        let reader = FilesystemReader::new(&root);
        let files = reader.list_files().unwrap();

        assert!(files.iter().any(|p| p.ends_with("a.md")), "{files:?}");
        assert!(
            unreadable_rows(&reader).is_empty(),
            "a parse error in an ignore file is not an unreadable directory: {:?}",
            reader.skipped_dirs()
        );
        let rows = ignore_file_rows(&reader);
        assert_eq!(rows.len(), 1, "{:?}", reader.skipped_dirs());
        assert!(rows[0].path.ends_with(".gitignore"), "{rows:?}");
        let detail = rows[0].detail.as_deref().unwrap_or_default();
        assert!(detail.contains("foo{a,b"), "names the bad glob: {detail}");
    }

    /// The same parse error in a SUBDIRECTORY's ignore file rides on an `Ok`
    /// entry (`DirEntry::error`), not an `Err` item, and used to be dropped
    /// without a trace. It is disclosed the same way, and the directory's
    /// notes are still listed — the walk read it.
    #[test]
    fn a_malformed_subdirectory_gitignore_is_an_ignore_file_row() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("vault");
        std::fs::create_dir_all(root.join(".git")).unwrap();
        std::fs::create_dir_all(root.join("sub")).unwrap();
        std::fs::write(root.join("sub/.gitignore"), "foo{a,b\n").unwrap();
        std::fs::write(root.join("sub/b.md"), "# B\n").unwrap();

        let reader = FilesystemReader::new(&root);
        let files = reader.list_files().unwrap();

        assert!(files.iter().any(|p| p.ends_with("sub/b.md")), "{files:?}");
        assert!(
            unreadable_rows(&reader).is_empty(),
            "{:?}",
            reader.skipped_dirs()
        );
        let rows = ignore_file_rows(&reader);
        assert_eq!(rows.len(), 1, "{:?}", reader.skipped_dirs());
        assert_eq!(rows[0].path, "sub/.gitignore");
    }

    /// Counterweight + the "vanished" population: a path that disappeared
    /// between being listed and being read (a directory deleted mid-walk) is
    /// gone, not unreadable — no row, and no chmod remedy. Permission denied
    /// stays an unreadable-directory row.
    #[test]
    fn walk_errors_are_classified_by_cause() {
        let root = Path::new("/vault");
        let io_at = |kind: std::io::ErrorKind| ignore::Error::WithDepth {
            depth: 1,
            err: Box::new(ignore::Error::WithPath {
                path: root.join("sub"),
                err: Box::new(ignore::Error::Io(std::io::Error::from(kind))),
            }),
        };

        assert_eq!(
            classify_walk_error(&io_at(std::io::ErrorKind::NotFound), root),
            vec![]
        );
        let denied = classify_walk_error(&io_at(std::io::ErrorKind::PermissionDenied), root);
        assert_eq!(denied.len(), 1, "{denied:?}");
        assert_eq!(denied[0].path, "sub");
        assert_eq!(denied[0].reason, UNREADABLE_DIR_REASON);
    }

    /// The ignore-file row is disclosed as a policy row (`Ignored`, not a
    /// coverage gap: the walk read everything, a pattern just did not apply)
    /// and its remedy names the file, not `chmod`.
    #[test]
    fn an_ignore_file_row_names_the_file_not_a_permissions_fix() {
        for caller in [
            crate::index::SkipDirCaller::Repo,
            crate::index::SkipDirCaller::Vault,
        ] {
            let row = crate::index::disclose_pruned_dir(
                SkippedDir {
                    path: "sub/.gitignore".into(),
                    reason: IGNORE_FILE_ERROR_REASON.into(),
                    matched_pattern: None,
                    detail: Some("line 1: error parsing glob 'foo{a,b'".into()),
                },
                caller,
            )
            .expect("disclosed");
            assert_eq!(row.reason_code, nestweaver_parser::SkipReasonCode::Ignored);
            assert!(row.reason.contains("sub/.gitignore"), "{}", row.reason);
            assert!(row.reason.contains("foo{a,b"), "{}", row.reason);
            assert!(!row.reason.contains("chmod"), "{}", row.reason);
        }
    }

    #[cfg(unix)]
    #[test]
    fn list_files_tolerates_one_unreadable_subdirectory() {
        use std::os::unix::fs::PermissionsExt;

        if running_as_root() {
            return;
        }

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("vault");
        std::fs::create_dir_all(root.join("open")).unwrap();
        std::fs::create_dir_all(root.join("closed")).unwrap();
        std::fs::write(root.join("open/a.md"), "# A\n").unwrap();
        std::fs::write(root.join("closed/b.md"), "# B\n").unwrap();

        std::fs::set_permissions(root.join("closed"), std::fs::Permissions::from_mode(0o000))
            .unwrap();
        let reader = FilesystemReader::new(&root);
        let observed = reader.list_files();
        std::fs::set_permissions(root.join("closed"), std::fs::Permissions::from_mode(0o755))
            .unwrap();

        let files = observed.expect("one unreadable child must not fail the whole enumeration");
        assert!(
            files.iter().any(|p| p.ends_with("a.md")),
            "the readable half must still be listed, got {files:?}"
        );
    }
}
#[cfg(test)]
mod non_utf8_tests {
    use super::*;
    use std::io::Write;

    /// nw-190: invalid UTF-8 must not abort the read. A reporter lost ~350k
    /// symbols because exactly one of 2,429 non-UTF-8 tracked files had a
    /// parseable source extension and read_to_string hard-errored.
    #[test]
    fn invalid_utf8_decodes_lossily_instead_of_failing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("legacy.js");
        // Valid JS with a stray Latin-1 byte in a comment, as in older sources.
        let mut bytes = b"// copyright \xA9 2004\nfunction cleanPaste() { return 1; }\n".to_vec();
        bytes.push(0xFF);
        std::fs::File::create(&path)
            .unwrap()
            .write_all(&bytes)
            .unwrap();

        let reader = FilesystemReader::new(dir.path());
        let source = reader
            .read_file(Path::new("legacy.js"))
            .expect("invalid UTF-8 must not fail the read");
        assert!(
            source.contains("function cleanPaste()"),
            "the file's real content must survive: {source:?}"
        );
        assert!(
            source.contains('\u{FFFD}'),
            "invalid bytes should become the replacement character"
        );
    }

    /// nw-335, the "where else": the binary sniff above is WINDOWED -- the
    /// leading 8 KiB, as ripgrep, git and grep all do. A NUL PAST that window is
    /// therefore not seen, and the file is decoded as text with the byte intact.
    /// The reported file carried its NUL at offset 47,354, six times past the
    /// window, which is exactly why it reached the graph. The store's canary
    /// (`read::string_is_corrupt`) then scans the WHOLE string, so the reader
    /// and the store disagree about what "contains a NUL" means and the gap is
    /// bytes 8,193..EOF. Every content column both the markdown and the code
    /// pipelines write flows through this one function.
    #[test]
    fn a_nul_past_the_binary_sniff_window_is_stripped_not_smuggled_through() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("late.js");
        let mut bytes = b"// leading text\nfunction ok() { return 1; }\n".to_vec();
        bytes.resize(20_000, b' ');
        bytes.extend_from_slice(b"\nfunction late");
        bytes.push(0);
        bytes.extend_from_slice(b"r() { return 2; }\n");
        assert!(bytes.len() > 8192, "the NUL must sit past the sniff window");
        std::fs::File::create(&path)
            .unwrap()
            .write_all(&bytes)
            .unwrap();

        let reader = FilesystemReader::new(dir.path());
        let source = reader
            .read_file(Path::new("late.js"))
            .expect("a mostly-text file with one late NUL is text, not binary");
        assert!(
            !source.contains('\0'),
            "nw-335: a NUL must never leave the reader -- it poisons every \
             whole-corpus scan that later reads the row back"
        );
        assert!(
            source.contains("function ok()") && source.contains("function later()"),
            "the surrounding source must survive: dropping the byte is not \
             dropping the file"
        );
    }

    /// Binary content would mint garbage symbols, so it is refused -- with a
    /// TYPED error, so a caller can tell it apart from a genuine read failure.
    ///
    /// nw-355: this test used to assert that the type "is downcastable so the
    /// caller can skip it", and no caller on either index path skipped it --
    /// a claim about someone else's behaviour, checked nowhere. It now claims
    /// only what it proves. That the index actually skips is proved where the
    /// index runs: `index::tests::one_binary_file_does_not_void_the_whole_index`
    /// and `index::tests::incremental_binary_file_is_skipped_not_fatal`.
    #[test]
    fn binary_content_is_refused_with_a_typed_error() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("blob.js");
        std::fs::File::create(&path)
            .unwrap()
            .write_all(&[0x4d, 0x5a, 0x00, 0x01, 0x02, 0x03])
            .unwrap();

        let reader = FilesystemReader::new(dir.path());
        let error = reader
            .read_file(Path::new("blob.js"))
            .expect_err("binary must be refused");
        assert!(
            error.downcast_ref::<BinarySource>().is_some(),
            "must be a typed BinarySource, distinguishable from an I/O failure: {error}"
        );
    }

    /// Valid UTF-8 is unchanged and takes the zero-allocation Cow path.
    #[test]
    fn valid_utf8_is_unchanged() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("ok.js"), "const a = '\u{1F600}';\n").unwrap();
        let reader = FilesystemReader::new(dir.path());
        let source = reader.read_file(Path::new("ok.js")).unwrap();
        assert_eq!(source, "const a = '\u{1F600}';\n");
    }
}

/// Fixtures for tests that need a blobless bare clone whose fetches can be
/// counted (shared by the reader and worker prefetch tests, nw-832).
#[cfg(test)]
pub(crate) mod test_util {
    use std::path::{Path, PathBuf};
    use std::process::Command;
    use tempfile::TempDir;

    /// Run git in `dir`, asserting success; returns trimmed stdout.
    pub(crate) fn git(dir: &Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .args(args)
            .current_dir(dir)
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}: {out:?}");
        String::from_utf8(out.stdout).unwrap().trim().to_string()
    }

    /// Mark a source repo as serving partial clones and any-oid wants.
    pub(crate) fn allow_partial_clone(src: &Path) {
        git(src, &["config", "uploadpack.allowFilter", "true"]);
        git(src, &["config", "uploadpack.allowAnySHA1InWant", "true"]);
    }

    /// Keep every fetch into `bare` as its own pack (the default unpacks small
    /// fetches loose), so the number of fetch runs is the pack count.
    pub(crate) fn keep_each_fetch_as_a_pack(bare: &Path) {
        git(bare, &["config", "fetch.unpackLimit", "1"]);
        git(bare, &["config", "transfer.unpackLimit", "1"]);
    }

    /// A source repo of `file_count` one-function files, cloned blobless as a
    /// bare repo with every fetch kept as its own pack.
    pub(crate) fn blobless_bare_repo(file_count: usize) -> (TempDir, PathBuf, String) {
        let tmp = TempDir::new().unwrap();
        let src = tmp.path().join("src");
        std::fs::create_dir_all(&src).unwrap();
        git(&src, &["init", "-q"]);
        git(&src, &["config", "user.email", "t@t.t"]);
        git(&src, &["config", "user.name", "t"]);
        allow_partial_clone(&src);
        for i in 0..file_count {
            std::fs::write(
                src.join(format!("f{i}.rs")),
                format!("pub fn f{i}() {{}}\n"),
            )
            .unwrap();
        }
        git(&src, &["add", "."]);
        git(&src, &["commit", "-q", "-m", "init"]);
        let bare = tmp.path().join("repo.git");
        git(
            tmp.path(),
            &[
                "clone",
                "-q",
                "--bare",
                "--filter=blob:none",
                &format!("file://{}", src.display()),
                &bare.display().to_string(),
            ],
        );
        keep_each_fetch_as_a_pack(&bare);
        let sha = git(&bare, &["rev-parse", "HEAD"]);
        (tmp, bare, sha)
    }

    /// Number of packs in `bare` (one per kept fetch).
    pub(crate) fn pack_count(bare: &Path) -> usize {
        std::fs::read_dir(bare.join("objects/pack"))
            .unwrap()
            .filter(|e| {
                e.as_ref()
                    .unwrap()
                    .path()
                    .extension()
                    .is_some_and(|x| x == "pack")
            })
            .count()
    }

    /// Blobs of `sha`'s tree not present locally (nothing is fetched).
    pub(crate) fn missing_blobs(bare: &Path, sha: &str) -> usize {
        let out = Command::new("git")
            .arg("-C")
            .arg(bare)
            .env("GIT_NO_LAZY_FETCH", "1")
            .args(["rev-list", "--objects", "--no-walk", "--missing=print", sha])
            .output()
            .unwrap();
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .filter(|l| l.starts_with('?'))
            .count()
    }
}
