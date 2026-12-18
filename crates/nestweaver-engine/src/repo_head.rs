//! Resolving a repository's current HEAD, and the distance from an indexed SHA.
//!
//! nw-266: this exists because `stale-check`'s two routes — the CLI's direct
//! path and the MCP/daemon tool — hand-rolled the same computation and drifted
//! apart three times:
//!
//! * nw-163, `is_stale` — the daemon path was changed and the direct path was
//!   not, so one repo answered `true` without a daemon and `false` with one.
//! * nw-256, `staleness_commits_behind` — the MCP route became `Option<u64>`
//!   and the CLI kept `unwrap_or(0)`, reporting "STALE, 0 commits behind".
//! * nw-266, `current_head` — the MCP route asks the remote for a repo with no
//!   local working tree; the CLI hardcoded `None`, so a genuinely stale repo
//!   reported `ok` and exited 0. A CI gate built on it passed.
//!
//! Each of the first two fixes left a comment asserting the routes must not
//! drift, and the next divergence appeared underneath it. A comment cannot hold
//! two implementations together; only one implementation can. So the decision
//! that keeps diverging lives HERE, and both routes call it.

/// Whether a stored local binding still identifies a checkout we can read.
///
/// Compatibility boundaries: legacy Git roots use their registered origin (or
/// file path for a root without origin), which cannot distinguish independent
/// replacements carrying that same identity. Non-Git directory registrations
/// are path-bound and likewise cannot authenticate replacement bytes. Git
/// subdirectories require the separately persisted directory provenance.
#[derive(Debug, PartialEq, Eq)]
pub enum RegisteredRoot {
    Remote,
    Missing,
    Unverifiable,
    Local { head: Option<String> },
}

/// Physical identity for an explicitly indexed ordinary directory. This is
/// independent of Git so the same directory may later become a checkout.
#[cfg(unix)]
pub fn plain_directory_provenance(path: &std::path::Path) -> Option<String> {
    use std::os::unix::fs::MetadataExt;
    let root = std::fs::canonicalize(path).ok()?;
    let meta = std::fs::metadata(&root).ok()?;
    if !meta.is_dir() {
        return None;
    }
    Some(serde_json::json!({"version": 1, "kind": "plain", "root": root.to_str()?, "dev": meta.dev(), "ino": meta.ino()}).to_string())
}

#[cfg(not(unix))]
pub fn plain_directory_provenance(_: &std::path::Path) -> Option<String> {
    None
}

pub fn is_plain_directory_provenance(proof: &str) -> bool {
    serde_json::from_str::<serde_json::Value>(proof)
        .ok()
        .is_some_and(|v| {
            v.get("version").and_then(serde_json::Value::as_u64) == Some(1)
                && v.get("kind").and_then(serde_json::Value::as_str) == Some("plain")
        })
}

/// Capture a deliberate subdirectory binding. The Git admin inode binds the
/// registration to this checkout, while the prefix binds it to this directory.
/// The stored revision is a publication binding, not proof of source bytes.
#[cfg(unix)]
pub fn directory_provenance(path: &std::path::Path, indexed_sha: &str) -> Option<String> {
    use std::os::unix::fs::MetadataExt;
    let git = |args: &[&str]| -> Option<String> {
        let mut cmd = crate::git_cmd::git_for_registered_checkout(path);
        cmd.args(args);
        let out =
            crate::git_cmd::run_git_with_timeout(cmd, std::time::Duration::from_secs(15)).ok()?;
        if !out.status.success() {
            return None;
        }
        let output = String::from_utf8(out.stdout).ok()?;
        let output = output.strip_suffix('\n')?;
        Some(output.to_owned())
    };
    let prefix = match git(&["rev-parse", "--show-prefix"]) {
        Some(prefix) => prefix,
        None => {
            // Failure alone is not evidence of a non-Git directory.
            if !matches!(path.join(".git").symlink_metadata(), Err(error) if error.kind() == std::io::ErrorKind::NotFound)
            {
                return None;
            }
            let mut probe = crate::git_cmd::git_for_registered_checkout(path);
            probe
                .args(["rev-parse", "--is-inside-work-tree"])
                .env("LC_ALL", "C");
            let output =
                crate::git_cmd::run_git_with_timeout(probe, std::time::Duration::from_secs(15))
                    .ok()?;
            if output.status.success() || !output.stderr.starts_with(b"fatal: not a git repository")
            {
                return None;
            }
            return plain_directory_provenance(path);
        }
    };
    if prefix.is_empty() {
        return None;
    }
    let top = std::fs::canonicalize(git(&["rev-parse", "--show-toplevel"])?).ok()?;
    let root = std::fs::canonicalize(path).ok()?;
    let root_metadata = std::fs::metadata(&root).ok()?;
    if std::fs::canonicalize(top.join(&prefix)).ok()? != root
        || !top.join(".git").exists()
        || crate::ensure_own_git_metadata(&top).is_err()
    {
        return None;
    }
    let admin = std::fs::canonicalize(git(&["rev-parse", "--absolute-git-dir"])?).ok()?;
    let metadata = std::fs::metadata(&admin).ok()?;
    let mut config = crate::git_cmd::git_for_registered_checkout(&top);
    config.args(["config", "--get", "remote.origin.url"]);
    let output =
        crate::git_cmd::run_git_with_timeout(config, std::time::Duration::from_secs(15)).ok()?;
    let origin = match output.status.code()? {
        0 => {
            let url = String::from_utf8(output.stdout).ok()?;
            if url.trim().is_empty() {
                return None;
            }
            Some(nestweaver_schema::uid::repo_uid(
                "directory-origin",
                url.trim(),
            ))
        }
        1 => None,
        _ => return None,
    };
    Some(serde_json::json!({"version": 1, "top": top.to_str()?, "prefix": prefix, "admin": admin.to_str()?, "dev": metadata.dev(), "ino": metadata.ino(), "root_dev": root_metadata.dev(), "root_ino": root_metadata.ino(), "origin": origin, "indexed_sha": indexed_sha}).to_string())
}

#[cfg(not(unix))]
pub fn directory_provenance(_: &std::path::Path, _: &str) -> Option<String> {
    None
}

/// Resolve using provenance persisted with the indexed graph.
pub fn registered_root_in_store(
    store: &nestweaver_store::GraphStore,
    repo: &nestweaver_schema::Repo,
) -> RegisteredRoot {
    let Ok(proof) = store.get_repo_directory_provenance(&repo.uid) else {
        return if repo.local_root().is_none() {
            RegisteredRoot::Remote
        } else {
            RegisteredRoot::Unverifiable
        };
    };
    registered_root_with_provenance(repo, proof.as_deref())
}

fn registered_root_with_provenance(
    repo: &nestweaver_schema::Repo,
    proof: Option<&str>,
) -> RegisteredRoot {
    let verdict = registered_root(repo);
    let Some(path) = repo.local_root().map(std::path::Path::new) else {
        return verdict;
    };
    if let Some(stored) = proof {
        if matches!(verdict, RegisteredRoot::Missing) {
            return verdict;
        }
        let is_plain = is_plain_directory_provenance(stored);
        if is_plain {
            if plain_directory_provenance(path).as_deref() != Some(stored) {
                return RegisteredRoot::Unverifiable;
            }
            if matches!(verdict, RegisteredRoot::Local { .. }) {
                return verdict;
            }
            if !is_git_object_id(&repo.indexed_sha) && verified_unborn_git_root(path, repo) {
                return RegisteredRoot::Local { head: None };
            }
            return RegisteredRoot::Unverifiable;
        }
        if directory_provenance(path, &repo.indexed_sha).as_deref() != Some(stored) {
            return RegisteredRoot::Unverifiable;
        }
        return match local_head(path) {
            Some(head) => RegisteredRoot::Local { head: Some(head) },
            None => RegisteredRoot::Unverifiable,
        };
    }
    if verdict != RegisteredRoot::Unverifiable {
        return verdict;
    }
    if proof.is_none()
        && !is_git_object_id(&repo.indexed_sha)
        && verified_unborn_git_root(path, repo)
    {
        return RegisteredRoot::Local { head: None };
    }
    verdict
}

/// An unborn root has a symbolic branch that does not yet exist. Broken
/// refs, detached HEAD, unreadable metadata and mismatched identity refuse.
fn verified_unborn_git_root(root: &std::path::Path, repo: &nestweaver_schema::Repo) -> bool {
    if !root.join(".git").exists() || crate::ensure_own_git_metadata(root).is_err() {
        return false;
    }
    let probe = |args: &[&str]| {
        let mut cmd = crate::git_cmd::git_for_registered_checkout(root);
        cmd.args(args);
        crate::git_cmd::run_git_with_timeout(cmd, std::time::Duration::from_secs(15)).ok()
    };
    if !probe(&["rev-parse", "--is-inside-work-tree", "--show-prefix"])
        .is_some_and(|out| out.status.success() && out.stdout == b"true\n\n")
        || probe(&["rev-parse", "--verify", "HEAD^{commit}"]).is_none_or(|out| out.status.success())
    {
        return false;
    }
    let Some(reference) = probe(&["symbolic-ref", "--quiet", "HEAD"])
        .filter(|out| out.status.success())
        .and_then(|out| String::from_utf8(out.stdout).ok())
    else {
        return false;
    };
    let Some(reference) = reference.strip_suffix('\n') else {
        return false;
    };
    if !probe(&["show-ref", "--verify", "--quiet", reference])
        .is_some_and(|out| out.status.code() == Some(1))
    {
        return false;
    }
    registered_checkout_identity(root, repo).is_some_and(|identity| {
        nestweaver_schema::uid::repo_uid(&repo.instance_id, &identity) == repo.uid
    })
}

/// Resolve a checkout's origin identity, distinguishing an absent origin
/// from an unreadable Git configuration. `local_root` preserves the original
/// registration spelling for no-origin checkouts.
pub(crate) fn checkout_origin_identity(path: &std::path::Path, local_root: &str) -> Option<String> {
    checkout_origin_identity_with_presence(path, local_root).map(|(identity, _)| identity)
}

fn checkout_origin_identity_with_presence(
    path: &std::path::Path,
    local_root: &str,
) -> Option<(String, bool)> {
    let mut config = crate::git_cmd::git_for_registered_checkout(path);
    config.args(["config", "--get", "remote.origin.url"]);
    let output =
        crate::git_cmd::run_git_with_timeout(config, std::time::Duration::from_secs(15)).ok()?;
    match output.status.code()? {
        0 => {
            let url = String::from_utf8(output.stdout).ok()?;
            (!url.trim().is_empty()).then(|| (url.trim().to_owned(), true))
        }
        1 => Some((format!("file://{local_root}"), false)),
        _ => None,
    }
}

/// Retain a legacy path identity when the recorded URL and local root are
/// aliases of the same checkout and Git positively reports no origin.
pub(crate) fn registered_checkout_identity(
    path: &std::path::Path,
    repo: &nestweaver_schema::Repo,
) -> Option<String> {
    let root = repo.local_root()?;
    let (identity, has_origin) = checkout_origin_identity_with_presence(path, root)?;
    if !has_origin && identity != repo.url && file_identity_matches_checkout(repo, path) {
        return Some(repo.url.clone());
    }
    Some(identity)
}

/// After Git has positively reported no origin, verify that a legacy file URL
/// names this physical checkout and hashes to the stored repository UID.
pub fn file_identity_matches_checkout(
    repo: &nestweaver_schema::Repo,
    path: &std::path::Path,
) -> bool {
    let Some(url_path) = repo.url.strip_prefix("file://") else {
        return false;
    };
    nestweaver_schema::uid::repo_uid(&repo.instance_id, &repo.url) == repo.uid
        && std::fs::canonicalize(path)
            .ok()
            .zip(std::fs::canonicalize(url_path).ok())
            .is_some_and(|(checkout, url_root)| checkout == url_root)
}

/// Check a registered binding before using its live contents or Git history.
/// Legacy Git-backed subdirectories lack enough provenance to distinguish them
/// from a relocated checkout; fail closed until they are explicitly reindexed.
pub fn registered_root(repo: &nestweaver_schema::Repo) -> RegisteredRoot {
    use std::path::Path;
    let Some(path) = repo.local_root().map(Path::new) else {
        return RegisteredRoot::Remote;
    };
    if !path.exists() {
        return RegisteredRoot::Missing;
    }
    if !path.is_dir() {
        return RegisteredRoot::Unverifiable;
    }
    let mut cmd = crate::git_cmd::git_for_registered_checkout(path);
    cmd.args([
        "rev-parse",
        "--is-inside-work-tree",
        "--show-prefix",
        "--verify",
        "HEAD^{commit}",
    ]);
    let output = crate::git_cmd::run_git_with_timeout(cmd, std::time::Duration::from_secs(15));
    let Ok(output) = output else {
        return RegisteredRoot::Unverifiable;
    };
    if !output.status.success() {
        // Directory indexes can carry caller-supplied revision labels. A full
        // Git object ID is ambiguous without Git, since the registered
        // checkout may have been replaced by an ordinary directory.
        if is_git_object_id(&repo.indexed_sha)
            || !matches!(
                path.join(".git").symlink_metadata(),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound
            )
        {
            return RegisteredRoot::Unverifiable;
        }
        let mut probe = crate::git_cmd::git_for_registered_checkout(path);
        probe
            .args(["rev-parse", "--is-inside-work-tree"])
            .env("LC_ALL", "C");
        let non_git =
            crate::git_cmd::run_git_with_timeout(probe, std::time::Duration::from_secs(15))
                .is_ok_and(|out| {
                    !out.status.success() && out.stderr.starts_with(b"fatal: not a git repository")
                });
        return if non_git {
            RegisteredRoot::Local { head: None }
        } else {
            RegisteredRoot::Unverifiable
        };
    }
    let Ok(stdout) = std::str::from_utf8(&output.stdout) else {
        return RegisteredRoot::Unverifiable;
    };
    let Some(head) = stdout
        .strip_prefix("true\n\n")
        .and_then(|s| s.strip_suffix('\n'))
    else {
        return RegisteredRoot::Unverifiable;
    };
    if !is_git_object_id(head)
        || !path.join(".git").exists()
        || crate::ensure_own_git_metadata(path).is_err()
    {
        return RegisteredRoot::Unverifiable;
    }
    let Some(identity) = registered_checkout_identity(path, repo) else {
        return RegisteredRoot::Unverifiable;
    };
    if nestweaver_schema::uid::repo_uid(&repo.instance_id, &identity) != repo.uid {
        return RegisteredRoot::Unverifiable;
    }
    RegisteredRoot::Local {
        head: Some(head.to_owned()),
    }
}

fn is_git_object_id(value: &str) -> bool {
    matches!(value.len(), 40 | 64) && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

/// The HEAD sha of a local working tree, or `None` if it cannot be read.
pub fn local_head(repo_path: impl AsRef<std::path::Path>) -> Option<String> {
    let mut command = crate::git_cmd::git_for_registered_checkout(repo_path.as_ref());
    command.args(["rev-parse", "HEAD"]);
    let output =
        crate::git_cmd::run_git_with_timeout(command, std::time::Duration::from_secs(15)).ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).trim().to_string())
}

/// The HEAD sha of a remote, via `git ls-remote`.
///
/// Works for SSH (`git@github.com:…`) and HTTPS URLs. Stderr is suppressed so
/// SSH key errors and other diagnostics do not leak into tool responses.
pub fn remote_head(url: &str) -> Option<String> {
    // nw-276: guardrails, because nw-266 made a code path that previously
    // performed NO network call start performing one — on a command the
    // codebase itself calls a CI freshness gate.
    //
    // * `GIT_TERMINAL_PROMPT=0` and `GIT_ASKPASS`/`SSH_ASKPASS` — a private
    //   repo with no usable credentials otherwise PROMPTS. In CI there is
    //   nobody to answer.
    // * `stdin(null)` — inherited stdin is what lets a prompt block forever.
    //   Suppressing the prompt and leaving stdin attached still hangs on
    //   `ssh`'s own host-key confirmation.
    // * `--exit-code` keeps "reachable but empty" distinct from "unreachable".
    //
    // A timeout is deliberately NOT implemented with a thread+kill dance here:
    // `git` honours these env vars by failing fast, and the mechanisms above
    // remove the cases that hang. `stale-check`'s callers apply their own
    // budget.
    let output = std::process::Command::new("git")
        .args(["ls-remote", "--exit-code", url, "HEAD"])
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_ASKPASS", "")
        .env("SSH_ASKPASS", "")
        .env(
            "GIT_SSH_COMMAND",
            "ssh -oBatchMode=yes -oStrictHostKeyChecking=accept-new",
        )
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    // "<sha>\tHEAD\n"
    String::from_utf8_lossy(&output.stdout)
        .split_whitespace()
        .next()
        .map(str::to_string)
}

/// Resolve the current HEAD for an indexed repo — THE decision that diverged.
///
/// * A local working tree that no longer exists on disk is unverifiable, and
///   HEAD is unknowable. `None`.
/// * A local working tree: read HEAD from disk.
/// * No local working tree: **ask the remote**. `local_root()` is `None`
///   whenever `root_path` is empty and the url is not `file://`, which is
///   precisely the case [`remote_head`] exists to serve. Returning `None` here
///   is what made the CLI report `ok` for a repo the daemon called stale.
pub fn current_head(local_missing: bool, local_root: Option<&str>, url: &str) -> Option<String> {
    if local_missing {
        return None;
    }
    match local_root {
        Some(path) => local_head(path),
        None => remote_head(url),
    }
}

/// Count commits between two shas in a local working tree.
///
/// `None` means "could not count" — a failed `git rev-list`, an unreadable
/// repo, unparseable output. Distinguishable from a real zero, which matters
/// because the caller only asks when HEAD already differs from the indexed
/// SHA: a zero there is a contradiction, not an answer (nw-256).
pub fn commits_between(repo_path: &str, from_sha: &str, to_sha: &str) -> Option<u64> {
    let mut command = crate::git_cmd::git_for_registered_checkout(std::path::Path::new(repo_path));
    command
        .args(["rev-list", "--count"])
        .arg(format!("{from_sha}..{to_sha}"));
    let output =
        crate::git_cmd::run_git_with_timeout(command, std::time::Duration::from_secs(15)).ok()?;
    if !output.status.success() {
        return None;
    }
    String::from_utf8_lossy(&output.stdout).trim().parse().ok()
}

/// Is this a well-formed 40-hex git sha?
///
/// Shared so the two routes cannot disagree about which stored values are
/// countable.
pub fn is_full_sha(value: &str) -> bool {
    value.len() == 40 && value.chars().all(|c| c.is_ascii_hexdigit())
}

/// The commit distance `stale-check` publishes for one repo.
///
/// `current_head` is already resolved. Counting runs only when that HEAD
/// differs from a full indexed SHA inside a local working tree. `None` is a
/// failed `git rev-list` (uncountable). Every other case keeps the stored
/// counter, including a real zero when HEAD and the indexed SHA match.
pub fn commits_behind(
    current_head: Option<&str>,
    local_root: Option<&str>,
    indexed_sha: &str,
    stored: u32,
) -> Option<u64> {
    match (current_head, local_root) {
        (Some(head), Some(path)) if is_full_sha(indexed_sha) && head != indexed_sha => {
            commits_between(path, indexed_sha, head)
        }
        _ => Some(u64::from(stored)),
    }
}

/// The commit distance `list-repos` publishes for one repo.
///
/// Same decision as [`commits_behind`], using the local HEAD `stale-check`
/// reads for a working tree. A remote-only row is not probed: without a
/// working tree `rev-list` cannot run, and `stale-check` keeps the stored
/// counter there too.
pub fn listing_commits_behind(repo: &nestweaver_schema::Repo) -> Option<u64> {
    listing_commits_behind_with_provenance(repo, None)
}

pub fn listing_commits_behind_with_provenance(
    repo: &nestweaver_schema::Repo,
    proof: Option<&str>,
) -> Option<u64> {
    let Some(path) = repo.local_root() else {
        return Some(u64::from(repo.staleness_commits_behind));
    };
    // A missing tree is the stored leftover, same as `commits_behind`. An
    // existing tree whose HEAD cannot be read is uncountable: returning the
    // stored 0 would say "current" while `stale-check` says unknown.
    if !std::path::Path::new(path).exists() {
        return Some(u64::from(repo.staleness_commits_behind));
    }
    let RegisteredRoot::Local { head: Some(head) } = registered_root_with_provenance(repo, proof)
    else {
        return None;
    };
    commits_behind(
        Some(&head),
        Some(path),
        &repo.indexed_sha,
        repo.staleness_commits_behind,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unborn_checkout_preserves_source_without_inventing_head_and_refuses_broken_identity() {
        for with_origin in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path().join("repo");
            std::fs::create_dir(&root).unwrap();
            let root = std::fs::canonicalize(root).unwrap();
            git(&root, &["init", "-q"]);
            if with_origin {
                git(
                    &root,
                    &["remote", "add", "origin", "https://example.test/unborn.git"],
                );
            }
            std::fs::write(
                root.join("main.js"),
                "export function unborn_source() { return 7; }\n",
            )
            .unwrap();
            let url = if with_origin {
                "https://example.test/unborn.git".to_string()
            } else {
                format!("file://{}", root.display())
            };
            let uid = nestweaver_schema::uid::repo_uid("test", &url);
            let (_, store) =
                crate::index::index_directory_in_memory(&root, "test", &url, "local").unwrap();
            let mut repo = store.lookup_repo(&uid).unwrap().unwrap();
            assert_eq!(
                registered_root_in_store(&store, &repo),
                RegisteredRoot::Local { head: None }
            );
            let result = crate::read_symbols::read_symbols_from_repo_roots(
                &store,
                &["unborn_source".to_owned()],
                0,
                None,
                &root,
                crate::index_limits::IndexLimits::default(),
            );
            assert!(
                result
                    .symbols
                    .iter()
                    .any(|symbol| symbol.body_available && symbol.body.contains("return 7"))
            );
            for sha in ["a".repeat(40), "b".repeat(64)] {
                repo.indexed_sha = sha;
                assert_eq!(
                    registered_root_in_store(&store, &repo),
                    RegisteredRoot::Unverifiable
                );
            }
            repo.indexed_sha = "local".into();
            let moved = dir.path().join("moved");
            std::fs::rename(&root, &moved).unwrap();
            assert_eq!(
                registered_root_in_store(&store, &repo),
                RegisteredRoot::Missing
            );
            std::fs::rename(&moved, &root).unwrap();
            if with_origin {
                git(
                    &root,
                    &[
                        "remote",
                        "set-url",
                        "origin",
                        "https://example.test/foreign.git",
                    ],
                );
            } else {
                git(
                    &root,
                    &[
                        "remote",
                        "add",
                        "origin",
                        "https://example.test/foreign.git",
                    ],
                );
            }
            assert_eq!(
                registered_root_in_store(&store, &repo),
                RegisteredRoot::Unverifiable
            );
            git(&root, &["remote", "remove", "origin"]);
            let head = std::fs::read_to_string(root.join(".git/HEAD")).unwrap();
            let reference = head.strip_prefix("ref: ").unwrap().trim();
            let broken = root.join(".git").join(reference);
            std::fs::create_dir_all(broken.parent().unwrap()).unwrap();
            std::fs::write(broken, format!("{}\n", "f".repeat(40))).unwrap();
            assert_eq!(
                registered_root_in_store(&store, &repo),
                RegisteredRoot::Unverifiable
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn plain_directory_proof_refuses_replacement_and_allows_unborn_transition() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("repo");
        std::fs::create_dir(&root).unwrap();
        let root = std::fs::canonicalize(root).unwrap();
        std::fs::write(
            root.join("main.js"),
            "export function directory_source() {}\n",
        )
        .unwrap();
        let url = format!("file://{}", root.display());
        let uid = nestweaver_schema::uid::repo_uid("test", &url);
        let (_, store) =
            crate::index::index_directory_in_memory(&root, "test", &url, "local").unwrap();
        let repo = store.lookup_repo(&uid).unwrap().unwrap();
        let proof = store.get_repo_directory_provenance(&uid).unwrap().unwrap();
        assert!(is_plain_directory_provenance(&proof));
        assert_eq!(
            registered_root_in_store(&store, &repo),
            RegisteredRoot::Local { head: None }
        );
        git(&root, &["init", "-q"]);
        assert_eq!(
            registered_root_in_store(&store, &repo),
            RegisteredRoot::Local { head: None }
        );
        std::fs::rename(&root, dir.path().join("old")).unwrap();
        std::fs::create_dir(&root).unwrap();
        assert_eq!(
            registered_root_in_store(&store, &repo),
            RegisteredRoot::Unverifiable
        );
    }

    fn git(dir: &std::path::Path, args: &[&str]) {
        let status = std::process::Command::new("git")
            .args(args)
            .current_dir(dir)
            .status()
            .expect("git must be available");
        assert!(status.success(), "git {args:?} failed in {}", dir.display());
    }

    /// A repo with a working tree: HEAD comes from disk.
    #[test]
    fn a_local_working_tree_resolves_head_from_disk() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        std::fs::create_dir(&repo).unwrap();
        git(&repo, &["init"]);
        git(&repo, &["config", "user.email", "t@t.com"]);
        git(&repo, &["config", "user.name", "T"]);
        std::fs::write(repo.join("a.txt"), "hello").unwrap();
        git(&repo, &["add", "a.txt"]);
        git(&repo, &["commit", "-m", "one"]);

        let head = current_head(false, Some(repo.to_str().unwrap()), "unused://url")
            .expect("a local working tree must resolve HEAD");
        assert!(is_full_sha(&head), "expected a 40-hex sha, got {head:?}");
    }

    /// nw-266: a repo with NO local working tree must ask the remote.
    ///
    /// This is the branch the CLI route hardcoded to `None`, which made a
    /// genuinely stale repo report `ok` and exit 0 — and a CI gate built on
    /// `stale-check` pass.
    ///
    /// A local bare repository is a perfectly good git remote, so this
    /// exercises the real `ls-remote` path with no network.
    #[test]
    fn no_local_working_tree_asks_the_remote() {
        let dir = tempfile::tempdir().unwrap();
        let work = dir.path().join("work");
        let bare = dir.path().join("origin.git");
        std::fs::create_dir(&work).unwrap();
        git(&work, &["init"]);
        git(&work, &["config", "user.email", "t@t.com"]);
        git(&work, &["config", "user.name", "T"]);
        std::fs::write(work.join("a.txt"), "hello").unwrap();
        git(&work, &["add", "a.txt"]);
        git(&work, &["commit", "-m", "one"]);
        git(
            dir.path(),
            &[
                "clone",
                "--bare",
                work.to_str().unwrap(),
                bare.to_str().unwrap(),
            ],
        );

        let expected = local_head(work.to_str().unwrap()).expect("work tree HEAD");
        let resolved = current_head(false, None, bare.to_str().unwrap())
            .expect("a repo with no local root must fall back to the REMOTE, not give up");
        assert_eq!(
            resolved, expected,
            "the remote's HEAD must be reported; returning None here is what let \
             a stale repo pass a freshness gate"
        );
    }

    /// The counterweight to the two above: a working tree that is GONE is
    /// genuinely unknowable, and must not be answered by guessing at a remote.
    #[test]
    fn a_missing_working_tree_resolves_to_nothing() {
        assert_eq!(
            current_head(true, Some("/nonexistent"), "unused://url"),
            None,
            "a deleted working tree makes HEAD unknowable; `status: missing` and \
             `needs_reindex` carry that truth, not a guessed sha"
        );
    }

    #[test]
    fn an_uncountable_distance_is_none_not_zero() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        std::fs::create_dir(&repo).unwrap();
        git(&repo, &["init"]);
        git(&repo, &["config", "user.email", "t@t.com"]);
        git(&repo, &["config", "user.name", "T"]);
        std::fs::write(repo.join("a.txt"), "hello").unwrap();
        git(&repo, &["add", "a.txt"]);
        git(&repo, &["commit", "-m", "one"]);
        let head = local_head(repo.to_str().unwrap()).unwrap();

        assert_eq!(
            commits_between(repo.to_str().unwrap(), &head, &head),
            Some(0),
            "a real zero must still be reported as zero"
        );
        assert_eq!(
            commits_between(repo.to_str().unwrap(), &"0".repeat(40), &head),
            None,
            "an unreachable range cannot be counted, and must not be reported as 0"
        );
    }

    /// `list-repos` used to emit the stored `staleness_commits_behind` column.
    /// That column stays 0 after HEAD moves, while `stale-check` counts
    /// `indexed..HEAD`. Both surfaces must report that live distance, and a
    /// repo whose indexed SHA is still HEAD must stay 0.
    #[test]
    fn list_repos_commits_behind_matches_stale_check_when_head_is_ahead() {
        let dir = tempfile::tempdir().unwrap();
        let repo_dir = dir.path().join("repo");
        std::fs::create_dir(&repo_dir).unwrap();
        git(&repo_dir, &["init"]);
        git(&repo_dir, &["config", "user.email", "t@t.com"]);
        git(&repo_dir, &["config", "user.name", "T"]);
        git(&repo_dir, &["commit", "--allow-empty", "-m", "indexed"]);
        let path = repo_dir.to_str().unwrap();
        let indexed = local_head(path).expect("indexed HEAD");

        for message in ["two", "three", "four", "five"] {
            git(&repo_dir, &["commit", "--allow-empty", "-m", message]);
        }
        let head = local_head(path).expect("moved HEAD");
        assert_ne!(
            indexed, head,
            "the fixture must move HEAD past the indexed SHA"
        );

        let ahead = nestweaver_schema::Repo {
            uid: nestweaver_schema::uid::repo_uid("test", &format!("file://{path}")),
            url: format!("file://{path}"),
            indexed_sha: indexed.clone(),
            staleness_commits_behind: 0,
            instance_id: "test".to_string(),
            name: None,
            root_path: Some(path.to_string()),
        };
        let current = nestweaver_schema::Repo {
            uid: nestweaver_schema::uid::repo_uid("test", &format!("file://{path}")),
            url: format!("file://{path}"),
            indexed_sha: head.clone(),
            staleness_commits_behind: 0,
            instance_id: "test".to_string(),
            name: None,
            root_path: Some(path.to_string()),
        };

        let stale_check_ahead = commits_behind(Some(&head), Some(path), &indexed, 0);
        let stale_check_current = commits_behind(Some(&head), Some(path), &head, 0);
        assert_eq!(stale_check_ahead, Some(4));
        assert_eq!(stale_check_current, Some(0));

        let listed = crate::repos_json_with_display_name(&[ahead, current]);
        let rows = listed.as_array().expect("list-repos rows");
        assert_eq!(
            rows[0]["staleness_commits_behind"].as_u64(),
            stale_check_ahead,
            "list-repos must publish the live distance, not the stored 0"
        );
        assert_eq!(
            rows[1]["staleness_commits_behind"].as_u64(),
            stale_check_current,
            "a repo indexed at HEAD stays 0 in both commands"
        );
        assert_eq!(
            rows[0]["staleness_commits_behind_uncountable"],
            serde_json::json!(false)
        );
    }

    /// A failed `rev-list` used to leave the stored 0 in place, so list-repos
    /// read as current while stale-check read as unknown.
    #[test]
    fn list_repos_names_an_uncountable_distance_instead_of_a_stored_zero() {
        let dir = tempfile::tempdir().unwrap();
        let repo_dir = dir.path().join("repo");
        std::fs::create_dir(&repo_dir).unwrap();
        git(&repo_dir, &["init"]);
        git(&repo_dir, &["config", "user.email", "t@t.com"]);
        git(&repo_dir, &["config", "user.name", "T"]);
        git(&repo_dir, &["commit", "--allow-empty", "-m", "indexed"]);
        let path = repo_dir.to_str().unwrap();
        let head = local_head(path).expect("HEAD");
        let repo = nestweaver_schema::Repo {
            uid: "repo:uncountable".to_string(),
            url: format!("file://{path}"),
            indexed_sha: "0".repeat(40),
            staleness_commits_behind: 0,
            instance_id: "test".to_string(),
            name: None,
            root_path: Some(path.to_string()),
        };
        assert_ne!(repo.indexed_sha, head);
        assert_eq!(
            listing_commits_behind(&repo),
            None,
            "an unreachable indexed sha cannot be counted"
        );
        let listed = crate::repos_json_with_display_name(&[repo]);
        let row = &listed.as_array().expect("rows")[0];
        assert_eq!(row["staleness_commits_behind"], 0);
        assert_eq!(
            row["staleness_commits_behind_uncountable"],
            serde_json::json!(true),
            "a stored 0 must be marked uncountable: {row}"
        );
    }

    #[test]
    fn registered_root_refuses_enclosing_history_for_a_moved_checkout() {
        let dir = tempfile::tempdir().unwrap();
        git(dir.path(), &["init"]);
        git(dir.path(), &["config", "user.email", "t@t.com"]);
        git(dir.path(), &["config", "user.name", "T"]);
        git(dir.path(), &["commit", "--allow-empty", "-m", "one"]);
        let root = dir.path().join("old-checkout");
        let url = format!("file://{}", root.display());
        let repo = nestweaver_schema::Repo {
            uid: nestweaver_schema::uid::repo_uid("test", &url),
            url,
            indexed_sha: local_head(dir.path()).unwrap(),
            staleness_commits_behind: 0,
            instance_id: "test".into(),
            name: None,
            root_path: Some(root.to_string_lossy().into_owned()),
        };
        assert_eq!(registered_root(&repo), RegisteredRoot::Missing);
        std::fs::create_dir(&root).unwrap();
        // Even the exact indexed commit in the enclosing history does not
        // authenticate the legacy directory or its current contents.
        assert_eq!(registered_root(&repo), RegisteredRoot::Unverifiable);
    }

    #[test]
    fn non_git_directory_labels_remain_readable_without_a_head() {
        let dir = tempfile::tempdir().unwrap();
        let url = format!("file://{}", dir.path().display());
        let mut repo = nestweaver_schema::Repo {
            uid: nestweaver_schema::uid::repo_uid("test", &url),
            url,
            indexed_sha: "watch".into(),
            staleness_commits_behind: 0,
            instance_id: "test".into(),
            name: None,
            root_path: Some(dir.path().to_string_lossy().into_owned()),
        };
        for label in ["watch", "local", "abc123", ""] {
            repo.indexed_sha = label.to_owned();
            assert_eq!(registered_root(&repo), RegisteredRoot::Local { head: None });
        }
        repo.indexed_sha = "a".repeat(40);
        assert_eq!(registered_root(&repo), RegisteredRoot::Unverifiable);
    }

    #[test]
    fn registered_root_accepts_matching_no_origin_checkout_and_rejects_changed_origin() {
        let dir = tempfile::tempdir().unwrap();
        git(dir.path(), &["init"]);
        git(dir.path(), &["config", "user.email", "t@t.com"]);
        git(dir.path(), &["config", "user.name", "T"]);
        git(dir.path(), &["commit", "--allow-empty", "-m", "one"]);
        let url = format!("file://{}", dir.path().display());
        let head = local_head(dir.path()).unwrap();
        let repo = nestweaver_schema::Repo {
            uid: nestweaver_schema::uid::repo_uid("test", &url),
            url,
            indexed_sha: head.clone(),
            staleness_commits_behind: 0,
            instance_id: "test".into(),
            name: None,
            root_path: Some(dir.path().to_string_lossy().into_owned()),
        };
        assert_eq!(
            registered_root(&repo),
            RegisteredRoot::Local { head: Some(head) }
        );
        git(
            dir.path(),
            &[
                "remote",
                "add",
                "origin",
                "https://example.test/foreign.git",
            ],
        );
        assert_eq!(registered_root(&repo), RegisteredRoot::Unverifiable);
    }

    #[cfg(unix)]
    #[test]
    fn deliberate_directory_index_records_provenance_and_rejects_replacement() {
        let dir = tempfile::tempdir().unwrap();
        git(dir.path(), &["init"]);
        git(dir.path(), &["config", "user.email", "t@t.com"]);
        git(dir.path(), &["config", "user.name", "T"]);
        let root = dir.path().join("component");
        std::fs::create_dir(&root).unwrap();
        std::fs::write(root.join("lib.rs"), "pub fn original() {}\n").unwrap();
        git(dir.path(), &["add", "."]);
        git(dir.path(), &["commit", "-m", "initial"]);
        let sha = local_head(dir.path()).unwrap();
        let url = format!("file://{}", root.display());
        let (_, store) =
            crate::index::index_directory_in_memory(&root, "test", &url, &sha).unwrap();
        let repo = store
            .lookup_repo(&nestweaver_schema::uid::repo_uid("test", &url))
            .unwrap()
            .unwrap();
        assert_eq!(
            registered_root(&repo),
            RegisteredRoot::Unverifiable,
            "legacy rows cannot prove directory ownership"
        );
        assert_eq!(
            registered_root_in_store(&store, &repo),
            RegisteredRoot::Local { head: Some(sha) }
        );
        std::fs::rename(&root, dir.path().join("old-component")).unwrap();
        std::fs::create_dir(&root).unwrap();
        assert_eq!(
            registered_root_in_store(&store, &repo),
            RegisteredRoot::Unverifiable
        );
    }

    #[test]
    fn registered_root_accepts_linked_worktree_and_separate_git_directory() {
        let dir = tempfile::tempdir().unwrap();
        let main = dir.path().join("main");
        std::fs::create_dir(&main).unwrap();
        git(&main, &["init"]);
        git(&main, &["config", "user.email", "t@t.com"]);
        git(&main, &["config", "user.name", "T"]);
        git(&main, &["commit", "--allow-empty", "-m", "initial"]);
        let linked = dir.path().join("linked");
        git(
            &main,
            &[
                "worktree",
                "add",
                "-b",
                "linked-branch",
                linked.to_str().unwrap(),
            ],
        );
        let separate = dir.path().join("separate");
        let admin = dir.path().join("separate-admin");
        std::fs::create_dir(&separate).unwrap();
        git(
            &separate,
            &["init", "--separate-git-dir", admin.to_str().unwrap()],
        );
        git(&separate, &["config", "user.email", "t@t.com"]);
        git(&separate, &["config", "user.name", "T"]);
        git(&separate, &["commit", "--allow-empty", "-m", "initial"]);
        for root in [linked, separate] {
            let url = format!("file://{}", root.display());
            let sha = local_head(&root).unwrap();
            let repo = nestweaver_schema::Repo {
                uid: nestweaver_schema::uid::repo_uid("test", &url),
                url,
                indexed_sha: sha.clone(),
                staleness_commits_behind: 0,
                instance_id: "test".into(),
                name: None,
                root_path: Some(root.to_string_lossy().into_owned()),
            };
            assert_eq!(
                registered_root(&repo),
                RegisteredRoot::Local { head: Some(sha) }
            );
        }
    }
}

#[cfg(test)]
mod remote_guardrail_tests {
    use super::*;

    /// nw-276: an unreachable remote must FAIL, not hang waiting for input.
    ///
    /// nw-266 made this branch perform a network call where it previously made
    /// none, on a command the codebase calls a CI freshness gate. Without
    /// `GIT_TERMINAL_PROMPT=0`, a null stdin, and SSH batch mode, a private
    /// repo with no usable credentials prompts — and in CI nobody answers.
    ///
    /// A nonexistent local path is the cheapest unreachable remote there is:
    /// no network, no waiting, and `git` still takes the same credential and
    /// prompt paths.
    #[test]
    fn an_unreachable_remote_returns_none_promptly() {
        let started = std::time::Instant::now();
        let resolved = remote_head("/nonexistent/definitely-not-a-repo.git");
        let elapsed = started.elapsed();

        assert_eq!(
            resolved, None,
            "an unreachable remote must resolve to None, not a fabricated sha"
        );
        // Generous, because this asserts "did not hang", not a latency budget.
        // A prompt-blocked `git` never returns at all.
        assert!(
            elapsed < std::time::Duration::from_secs(30),
            "resolving an unreachable remote took {elapsed:?} — it should fail \
             fast, not block on a credential or host-key prompt"
        );
    }

    /// The counterweight: the guardrails must not have broken the working case.
    /// Without this, a `remote_head` that always returned `None` would satisfy
    /// the assertion above perfectly.
    #[test]
    fn the_guardrails_do_not_break_a_reachable_remote() {
        let dir = tempfile::tempdir().unwrap();
        let work = dir.path().join("work");
        let bare = dir.path().join("origin.git");
        std::fs::create_dir(&work).unwrap();
        let git = |d: &std::path::Path, args: &[&str]| {
            let status = std::process::Command::new("git")
                .args(args)
                .current_dir(d)
                .status()
                .expect("git must be available");
            assert!(status.success(), "git {args:?} failed");
        };
        git(&work, &["init"]);
        git(&work, &["config", "user.email", "t@t.com"]);
        git(&work, &["config", "user.name", "T"]);
        std::fs::write(work.join("a.txt"), "hello").unwrap();
        git(&work, &["add", "a.txt"]);
        git(&work, &["commit", "-m", "one"]);
        git(
            dir.path(),
            &[
                "clone",
                "--bare",
                work.to_str().unwrap(),
                bare.to_str().unwrap(),
            ],
        );

        let head = remote_head(bare.to_str().unwrap())
            .expect("a reachable remote must still resolve with the guardrails on");
        assert!(is_full_sha(&head), "expected a 40-hex sha, got {head:?}");
    }
}
