//! Bare clone management for server-mode indexing.
//!
//! `BareClone` wraps a single blobless bare clone with fetch, HEAD resolution,
//! and diff operations. `BareCloneWorkspace` manages multiple bare clones in
//! a workspace directory with clone, fetch, remove, and list operations.

use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result};

/// Git config that makes an HTTP(S) transfer self-abort when it stalls: if the
/// transfer rate stays below 1000 bytes/s for 60 continuous seconds, git errors
/// out on its own. This lets a slow-but-progressing clone/fetch survive the
/// generous wall-clock timeout while a truly-stalled transfer dies early. No
/// effect on `file://` or `ssh://` remotes (they ignore `http.*`).
const HTTP_LOW_SPEED_ARGS: [&str; 4] = [
    "-c",
    "http.lowSpeedLimit=1000",
    "-c",
    "http.lowSpeedTime=60",
];

/// Failure provenance captured at the Git network boundary. Only a Host
/// failure is evidence against another repository on the same host.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RemoteFailureKind {
    Host,
    Repository,
    Local,
}

#[derive(Debug)]
pub(crate) struct RemoteGitFailure {
    pub(crate) kind: RemoteFailureKind,
    source: anyhow::Error,
}

impl RemoteGitFailure {
    fn from_guard(error: crate::ssrf::SsrfError) -> Self {
        let kind = if matches!(&error, crate::ssrf::SsrfError::ResolutionFailed(_)) {
            RemoteFailureKind::Host
        } else {
            RemoteFailureKind::Repository
        };
        Self {
            kind,
            source: error.into(),
        }
    }

    fn from_command(error: anyhow::Error) -> Self {
        // Spawn/wait filesystem failures are local. The timeout wrapper's
        // timeout error has no io::Error source and remains a host failure.
        let kind = if error.chain().any(|cause| cause.is::<std::io::Error>())
            || matches!(
                error.to_string().as_str(),
                "git command cancelled"
                    | "git output exceeded its bounded capture limit"
                    | "failed to read bounded git output"
            ) {
            RemoteFailureKind::Local
        } else {
            RemoteFailureKind::Host
        };
        Self {
            kind,
            source: error,
        }
    }

    fn from_stderr(stderr: &str, message: String) -> Self {
        Self {
            kind: classify_remote_stderr(stderr),
            source: anyhow::anyhow!(message),
        }
    }
}

impl std::fmt::Display for RemoteGitFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(&self.source, f)
    }
}

impl std::error::Error for RemoteGitFailure {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        self.source.source()
    }
}

fn classify_remote_stderr(stderr: &str) -> RemoteFailureKind {
    let lower = stderr.to_ascii_lowercase();
    // A URL/path or remote prose can contain repository-error words. An
    // explicit transport failure remains a host signal in mixed diagnostics.
    if [
        "could not resolve host",
        "could not resolve hostname",
        "failed to connect",
        "connection refused",
        "connection reset",
        "connection timed out",
        "operation timed out",
        "requested url returned error: 5",
        "ssl certificate problem",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
    {
        return RemoteFailureKind::Host;
    }
    let local_output = lower
        .lines()
        .filter(|line| !line.trim_start().starts_with("remote:"))
        .collect::<Vec<_>>()
        .join("\n");
    if [
        "no space left on device",
        "disk quota exceeded",
        "read-only file system",
        "insufficient permission for adding an object",
        "unable to create directory",
        "not a directory",
        "unable to write file",
        "could not write",
        "cannot create directory",
    ]
    .iter()
    .any(|needle| local_output.contains(needle))
    {
        return RemoteFailureKind::Local;
    }
    if [
        "repository not found",
        "authentication failed",
        "permission denied (publickey",
        "could not read username",
        "could not read password",
        "terminal prompts disabled",
        "invalid username or password",
        "requested url returned error: 401",
        "requested url returned error: 403",
        "requested url returned error: 404",
        "couldn't find remote ref",
        "does not appear to be a git repository",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
    {
        return RemoteFailureKind::Repository;
    }
    // Unknown network-operation failures remain conservative, rather than
    // guessing that an unrecognized/translated transport failure is harmless.
    RemoteFailureKind::Host
}

/// SSRF guard for a clone/fetch URL.
///
/// Delegates to [`crate::ssrf::guard_git_url`], which rejects `file://` and
/// every other non-remote scheme as the last line of defense. In `cfg(test)`
/// builds ONLY, an on-disk `file://` source is allowed through with no guard
/// args so the hermetic clone/fetch unit tests (which serve fixtures over
/// `file://`, no network) keep working. Production builds never compile this
/// branch: a `file://` clone source is rejected here exactly as it is at the
/// add-repo / webhook / config entry points.
fn guard_clone_url(url: &str) -> Result<crate::ssrf::GitNetGuard, RemoteGitFailure> {
    #[cfg(test)]
    if url.starts_with("file://") {
        return Ok(crate::ssrf::GitNetGuard::default());
    }
    crate::ssrf::guard_git_url(url).map_err(RemoteGitFailure::from_guard)
}

/// A `git` command for a network operation: the `[git] credential_method`
/// helper (nw-828) applied through the isolation env, then the SSRF pin args
/// and the low-speed guards. Bare clone, fetch, and daemon poll commands share
/// the selected credentials and the guarded transport.
pub fn net_git_command(
    guard: &crate::ssrf::GitNetGuard,
    credential_method: Option<&str>,
) -> Command {
    let mut cmd = Command::new("git");
    crate::git_cmd::apply_git_isolation_with_credentials(&mut cmd, credential_method);
    cmd.args(&guard.config_args);
    if let Some(ssh) = &guard.ssh_command {
        cmd.env_remove("GIT_CONFIG_PARAMETERS");
        cmd.env("GIT_SSH_COMMAND", ssh);
        cmd.env("GIT_SSH_VARIANT", "ssh");
        cmd.env("GIT_ALLOW_PROTOCOL", "ssh");
    }
    cmd.args(HTTP_LOW_SPEED_ARGS);
    cmd
}

/// Append the remedy to a git stderr that looks like missing credentials, so a
/// private repo without auth points the operator at `[git] credential_method`
/// (nw-828) instead of a bare "terminal prompts disabled".
pub fn with_credential_hint(stderr: &str, credential_method: Option<&str>) -> String {
    let lower = stderr.to_ascii_lowercase();
    let auth_failure = [
        "could not read username",
        "could not read password",
        "terminal prompts disabled",
        "authentication failed",
        "permission denied (publickey",
        "invalid username or password",
    ]
    .iter()
    .any(|needle| lower.contains(needle));
    if !auth_failure {
        return stderr.to_string();
    }
    let current = credential_method.unwrap_or("unset");
    format!(
        "{stderr} (hint: the remote needs credentials; set [git] credential_method in \
         instance.toml — currently {current}; \"gh\" for private https repos, \"ssh\" with \
         ssh:// URLs, \"env\" with GH_TOKEN)"
    )
}

/// Root directory for a server's bare clones (nw-827): the instance's
/// `[workspace] path` when it is set, else `<db dir>/workspace`.
///
/// `~` and `~/…` expand against the home directory (no home directory: warn and
/// use the default). An absolute path is used as is; any other relative path is
/// relative to the database directory (never the daemon's working directory),
/// matching the default. Every consumer of the clone root must come through here
/// (or [`effective_clone_root`]) so the worker, backup and recovery agree.
pub fn bare_clone_root(db_path: &Path, workspace_path: Option<&str>) -> PathBuf {
    try_bare_clone_root(db_path, workspace_path).unwrap_or_else(|error| {
        tracing::warn!(
            %error,
            "[workspace] path cannot be expanded; using the default clone root"
        );
        db_path.parent().unwrap_or(Path::new(".")).join("workspace")
    })
}

/// Backups must fail if expansion fails rather than copy a different workspace.
pub fn try_bare_clone_root(
    db_path: &Path,
    workspace_path: Option<&str>,
) -> Result<PathBuf, crate::ResolveUserPathError> {
    let path = workspace_path
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .unwrap_or("workspace");
    if path == "~" || path.starts_with("~/") {
        return crate::resolve_user_path(path);
    }
    // Path::join also handles an absolute path by replacing the base.
    Ok(db_path.parent().unwrap_or(Path::new(".")).join(path))
}

static CLONE_ROOTS: std::sync::Mutex<Option<std::collections::HashMap<PathBuf, PathBuf>>> =
    std::sync::Mutex::new(None);

/// Record the clone root a server running over `db_path` uses, so code that only
/// has the database path (cross-repo link inference reads bare clones through
/// it) finds the same clones as the worker without threading the root through
/// every public signature (nw-827).
pub fn register_clone_root(db_path: &Path, root: PathBuf) {
    if let Ok(mut roots) = CLONE_ROOTS.lock() {
        roots
            .get_or_insert_with(Default::default)
            .insert(db_path.to_path_buf(), root);
    }
}

/// The clone root for `db_path`: the registered root, else `<db dir>/workspace`.
pub fn effective_clone_root(db_path: &Path) -> PathBuf {
    CLONE_ROOTS
        .lock()
        .ok()
        .and_then(|roots| roots.as_ref().and_then(|m| m.get(db_path).cloned()))
        .unwrap_or_else(|| bare_clone_root(db_path, None))
}

/// `ls-remote` operands for the HEAD probe; `--` ends option parsing before the
/// remote name so no operand can be read as an option.
const LS_REMOTE_HEAD_OPERANDS: [&str; 4] = ["ls-remote", "--", "origin", "HEAD"];

/// Build the `git fetch` operands (subcommand + `origin` + optional refspec).
///
/// For a branch-specific fetch the `<branch>:refs/heads/<branch>` refspec is
/// placed AFTER a `--` end-of-options separator so a branch value that begins
/// with `-` (e.g. `--upload-pack=…`) can never be parsed by git as an option —
/// argument-injection defense-in-depth. `branch` is operator/config-controlled
/// today (not attacker-reachable), but the separator keeps it safe if an
/// untrusted branch source is ever introduced.
fn fetch_operands(branch: Option<&str>) -> Vec<String> {
    let mut args = vec!["fetch".to_string(), "origin".to_string()];
    if let Some(b) = branch {
        args.push("--".to_string());
        args.push(format!("{b}:refs/heads/{b}"));
    }
    args
}

/// Operands for fetching specific objects (by full oid) from `origin`.
///
/// This is what git's own lazy fetch of promisor blobs runs, minus the
/// one-process-per-object cost: `-c fetch.negotiationAlgorithm=noop` skips
/// negotiation (the clone has nothing these objects build on), `--filter` keeps
/// the promisor semantics, and the oids come after `--` so none can be read as
/// an option.
fn fetch_objects_operands(oids: &[String]) -> Vec<String> {
    let mut args: Vec<String> = [
        "-c",
        "fetch.negotiationAlgorithm=noop",
        "fetch",
        "origin",
        "--no-tags",
        "--no-write-fetch-head",
        "--filter=blob:none",
        "--",
    ]
    .into_iter()
    .map(str::to_string)
    .collect();
    args.extend(oids.iter().cloned());
    args
}

/// A single blobless bare clone of a remote git repository.
#[derive(Debug, Clone)]
pub struct BareClone {
    /// Path to the bare clone directory (e.g. `/data/workspace/repo.git`).
    pub path: PathBuf,
    /// The remote URL this clone tracks.
    pub url: String,
    /// `[git] credential_method` applied to network operations (nw-828).
    pub credential_method: Option<String>,
}

impl BareClone {
    /// Check whether `path` is a *usable* bare git repository — not merely that a
    /// `HEAD` file exists, but that HEAD resolves to a real commit object. A clone
    /// SIGKILLed mid-transfer (the timeout path kills the whole process group,
    /// preventing git's own partial-clone cleanup) can leave a `HEAD` file plus a
    /// configured `origin` but no objects. The old "HEAD exists" check would then
    /// pin that corrupt directory forever — `ensure_clone` sees it as valid with a
    /// matching origin and never re-clones, while every `head_sha`/`ls-tree` fails.
    /// `rev-parse --verify HEAD` is a fast local check that rejects such a partial
    /// clone so it gets re-cloned.
    pub fn is_valid_at(path: &Path) -> bool {
        if !path.join("HEAD").exists() {
            return false;
        }
        let mut cmd = Command::new("git");
        cmd.arg("-C")
            .arg(path)
            .args(["rev-parse", "--verify", "--quiet", "HEAD"]);
        crate::git_cmd::run_git_with_timeout(cmd, crate::git_cmd::git_net_timeout())
            .map(|o| o.status.success())
            .unwrap_or(false)
    }

    /// Fetch the latest commits and trees from origin (no blobs unless demanded).
    pub fn fetch(&self) -> Result<()> {
        self.fetch_branch(None)
    }

    /// Fetch a specific branch from origin, or all refs if `branch` is `None`.
    ///
    /// For branch-specific fetches, uses an explicit refspec
    /// (`<branch>:refs/heads/<branch>`) so the local ref is updated in the
    /// bare repo. Without this, `git fetch origin <branch>` in a bare clone
    /// only updates FETCH_HEAD, and `rev-parse origin/<branch>` fails.
    pub fn fetch_branch(&self, branch: Option<&str>) -> Result<()> {
        self.run_fetch(self.fetch_command(fetch_operands(branch))?)
    }

    /// Fetch specific objects (full oids) from origin in ONE `git fetch`
    /// (nw-832). Goes through the same guarded, credentialed command as
    /// [`Self::fetch_branch`] (SSRF guard + pinned IP, isolation,
    /// `[git] credential_method` helper, low-speed guards, hard timeout), so a
    /// batched blob prefetch authenticates exactly like the clone and fetch do.
    pub fn fetch_objects(&self, oids: &[String]) -> Result<()> {
        if oids.is_empty() {
            return Ok(());
        }
        self.run_fetch(self.fetch_command(fetch_objects_operands(oids))?)
    }

    /// The `git -C <clone> <operands>` command every fetch runs: SSRF-guarded
    /// immediately before use, pinning the connect IP for http(s) (DNS-rebinding
    /// defense); non-remote schemes (file://, git://) are rejected here (see
    /// `guard_clone_url`).
    fn fetch_command(&self, operands: Vec<String>) -> Result<Command> {
        let mut cmd = self.guarded_origin_command()?;
        cmd.arg("-C").arg(&self.path).args(operands);
        Ok(cmd)
    }

    fn guarded_origin_command(&self) -> Result<Command> {
        let guard = guard_clone_url(&self.url)?;
        if guard.ssh_command.is_some() {
            self.verify_ssh_origin()?;
        }
        Ok(net_git_command(&guard, self.credential_method.as_deref()))
    }

    fn verify_ssh_origin(&self) -> Result<()> {
        // Ask Git for the effective origin, including insteadOf expansion.
        // Keeping the origin operand preserves the bare clone's fetch refspecs.
        let mut cmd = Command::new("git");
        cmd.env_remove("GIT_CONFIG_PARAMETERS")
            .arg("-C")
            .arg(&self.path)
            .args(["remote", "get-url", "--all", "origin"]);
        let output = crate::git_cmd::run_git_with_timeout_and_output_limit(
            cmd,
            crate::git_cmd::git_net_timeout(),
            16 * 1024,
        )
        .context("verify the managed clone's SSH origin before connecting")?;
        anyhow::ensure!(
            output.status.success()
                && std::str::from_utf8(&output.stdout)
                    .is_ok_and(|origins| origins.lines().eq([self.url.as_str()])),
            "managed clone SSH origin differs from its configured repository URL; correct the origin before retrying"
        );
        Ok(())
    }

    fn run_fetch(&self, cmd: Command) -> Result<()> {
        // Hard timeout so a blackholed remote can't wedge the worker (and its
        // semaphore permit) forever — it kills+reaps the process group on timeout.
        let output = crate::git_cmd::run_git_with_timeout(cmd, crate::git_cmd::git_net_timeout())
            .map_err(RemoteGitFailure::from_command)
            .context("failed to run git fetch")?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(RemoteGitFailure::from_stderr(
                &stderr,
                format!(
                    "git fetch failed for {}: {}",
                    self.url,
                    with_credential_hint(stderr.trim(), self.credential_method.as_deref())
                ),
            )
            .into());
        }
        Ok(())
    }

    /// Resolve the SHA for an arbitrary ref (e.g. `origin/develop`).
    pub fn sha_for_ref(&self, reference: &str) -> Result<String> {
        let mut cmd = Command::new("git");
        cmd.arg("-C").arg(&self.path).args(["rev-parse", reference]);
        let output = crate::git_cmd::run_git_with_timeout(cmd, crate::git_cmd::git_net_timeout())
            .with_context(|| format!("failed to run git rev-parse {reference}"))?;
        if !output.status.success() {
            anyhow::bail!(
                "git rev-parse {} failed: {}",
                reference,
                String::from_utf8_lossy(&output.stderr).trim()
            );
        }
        Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
    }

    /// Get the SHA of HEAD (the default branch tip).
    pub fn head_sha(&self) -> Result<String> {
        let mut cmd = Command::new("git");
        cmd.arg("-C").arg(&self.path).args(["rev-parse", "HEAD"]);
        let output = crate::git_cmd::run_git_with_timeout(cmd, crate::git_cmd::git_net_timeout())
            .context("failed to run git rev-parse HEAD")?;
        if !output.status.success() {
            anyhow::bail!(
                "git rev-parse HEAD failed: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            );
        }
        Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
    }

    /// Diff two SHAs for file-level changes.
    pub fn diff_name_status(
        &self,
        old_sha: &str,
        new_sha: &str,
    ) -> Result<Vec<crate::git_diff::FileChange>> {
        crate::git_diff::detect_changes(&self.path, old_sha, new_sha)
    }

    /// Check if `old_sha` is an ancestor of `new_sha`.
    pub fn is_ancestor(&self, old: &str, new: &str) -> Result<bool> {
        Ok(crate::git_diff::is_ancestor(&self.path, old, new))
    }

    /// Check remote HEAD via `git ls-remote` (lightweight, no object transfer).
    pub fn ls_remote_head(&self) -> Result<String> {
        // SSRF guard before contacting the remote (see `fetch_branch`).
        let mut cmd = self.guarded_origin_command()?;
        cmd.arg("-C").arg(&self.path).args(LS_REMOTE_HEAD_OPERANDS);
        let output = crate::git_cmd::run_git_with_timeout(cmd, crate::git_cmd::git_net_timeout())
            .map_err(RemoteGitFailure::from_command)
            .context("failed to run git ls-remote")?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(RemoteGitFailure::from_stderr(
                &stderr,
                format!(
                    "git ls-remote failed: {}",
                    with_credential_hint(stderr.trim(), self.credential_method.as_deref())
                ),
            )
            .into());
        }
        let line = String::from_utf8_lossy(&output.stdout);
        let sha = line
            .split_whitespace()
            .next()
            .unwrap_or("")
            .trim()
            .to_string();
        if sha.is_empty() {
            anyhow::bail!("ls-remote returned empty SHA for {}", self.url);
        }
        Ok(sha)
    }

    /// Verify the bare clone exists and has a valid HEAD.
    pub fn is_valid(&self) -> bool {
        Self::is_valid_at(&self.path)
    }
}

/// Manages all bare clones in a workspace directory.
///
/// Each clone lives at `<root>/<repo-name>.git`. The directory name is derived
/// from the URL via [`crate::pull::clone_dir_name_from_url`], which appends a
/// short URL hash so same-basename repos from different hosts/orgs don't collide.
pub struct BareCloneWorkspace {
    /// Root directory for all bare clones.
    pub root: PathBuf,
    /// `[git] credential_method` handed to every clone this workspace makes
    /// (nw-828). `None` keeps the isolated, credential-less behavior.
    pub credential_method: Option<String>,
}

impl BareCloneWorkspace {
    /// Create a new workspace, ensuring the root directory exists.
    pub fn new(root: &Path) -> Result<Self> {
        std::fs::create_dir_all(root)
            .with_context(|| format!("failed to create workspace dir: {}", root.display()))?;
        Ok(Self {
            root: root.to_path_buf(),
            credential_method: None,
        })
    }

    /// Apply the instance's `[git] credential_method` to every clone, fetch and
    /// ls-remote made through this workspace (nw-828).
    pub fn with_credential_method(mut self, method: Option<String>) -> Self {
        self.credential_method = method;
        self
    }

    /// Migrate a known legacy location at startup without fetching or creating
    /// missing clones. Conflict diagnostics contain no original URL or path.
    pub fn migrate_existing_clone(&self, url: &str) -> Result<()> {
        let _ = crate::pull::migrate_clone_path(&self.root, url, true)?;
        Ok(())
    }

    /// Get or create a bare clone for a repo URL.
    ///
    /// If the clone already exists and is valid, returns it immediately.
    /// Otherwise creates a new blobless bare clone.
    pub fn ensure_clone(&self, url: &str) -> Result<BareClone> {
        let (dest, migration_lock) = crate::pull::migrate_clone_path(&self.root, url, true)?;

        if dest.exists() && BareClone::is_valid_at(&dest) {
            // Defense-in-depth: even with the URL-hashed dir name, confirm the
            // stored origin matches the requested URL before reusing. A mismatch
            // means the directory holds a different repo's clone (stale or a hash
            // collision) — fall through to remove and re-clone.
            if read_origin_url(&dest).ok().as_deref() == Some(url) {
                return Ok(BareClone {
                    path: dest,
                    url: url.to_string(),
                    credential_method: self.credential_method.clone(),
                });
            }
            if migration_lock.is_some() {
                anyhow::bail!(
                    "cannot verify migrated clone identity; inspect the workspace before retrying"
                );
            }
        }

        // SSRF guard: validate the URL and resolve+pin the remote IP BEFORE any
        // filesystem mutation or git spawn. Rejects internal targets and
        // un-pinnable schemes (file://, git://) up front so no clone dir is
        // created. In production `file://` is rejected here (see
        // `guard_clone_url`); it passes through only under `#[cfg(test)]`.
        let guard = guard_clone_url(url)?;

        // Remove any invalid remnant (or origin-mismatched clone) before cloning.
        if dest.exists() {
            std::fs::remove_dir_all(&dest).ok();
        }

        let mut cmd = net_git_command(&guard, self.credential_method.as_deref());
        cmd.args([
            "clone",
            "--filter=blob:none",
            "--bare",
            "--",
            url,
            &dest.display().to_string(),
        ]);
        // A blobless bare clone still transfers full commit+tree history, so it
        // gets the generous clone timeout (not the short net timeout) — a
        // slow-but-progressing clone must survive. The `http.lowSpeed*` guards let
        // git self-abort a truly stalled transfer well before the wall-clock cap;
        // on timeout the process group is killed so no hung clone leaks a permit.
        let output = crate::git_cmd::run_git_with_timeout(cmd, crate::git_cmd::git_clone_timeout())
            .map_err(RemoteGitFailure::from_command)
            .with_context(|| {
                format!("failed to run git clone --filter=blob:none --bare for {url}")
            })?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(RemoteGitFailure::from_stderr(
                &stderr,
                format!(
                    "git clone --bare failed for {}: {}",
                    url,
                    with_credential_hint(stderr.trim(), self.credential_method.as_deref())
                ),
            )
            .into());
        }

        Ok(BareClone {
            path: dest,
            url: url.to_string(),
            credential_method: self.credential_method.clone(),
        })
    }

    /// Remove a bare clone for a repo URL.
    pub fn remove(&self, url: &str) -> Result<()> {
        let (dest, _migration_lock) = crate::pull::migrate_clone_path(&self.root, url, true)?;
        if dest.exists() {
            std::fs::remove_dir_all(&dest)
                .with_context(|| format!("failed to remove bare clone at {}", dest.display()))?;
        }
        Ok(())
    }

    /// List all existing bare clones in the workspace.
    ///
    /// Scans for `*.git` directories that have a valid `HEAD` file.
    pub fn list_clones(&self) -> Result<Vec<BareClone>> {
        let mut clones = Vec::new();
        let entries = std::fs::read_dir(&self.root)
            .with_context(|| format!("failed to read workspace dir: {}", self.root.display()))?;

        for entry in entries {
            let entry = entry?;
            let path = entry.path();
            if path.is_dir()
                && let Some(name) = path.file_name().and_then(|n| n.to_str())
                && name.ends_with(".git")
                && BareClone::is_valid_at(&path)
            {
                // Try to read the origin URL from git config.
                let url = read_origin_url(&path).unwrap_or_default();
                clones.push(BareClone {
                    path,
                    url,
                    credential_method: self.credential_method.clone(),
                });
            }
        }

        Ok(clones)
    }

    /// Total disk usage of all bare clones in bytes.
    pub fn disk_usage(&self) -> Result<u64> {
        let mut total = 0u64;
        let entries = std::fs::read_dir(&self.root)?;
        for entry in entries {
            let entry = entry?;
            let path = entry.path();
            if path.is_dir() {
                total += dir_size(&path)?;
            }
        }
        Ok(total)
    }
}

/// Read the `remote.origin.url` from a repo's git config.
///
/// Works on both bare clones and normal working trees (`git -C <path>
/// config --get remote.origin.url`). Runs through the SSRF-safe
/// [`run_git_with_timeout`](crate::git_cmd::run_git_with_timeout) wrapper;
/// the returned URL is used only as an *identity string* for the repo —
/// it is never fetched — so an attacker-controlled origin cannot trigger
/// a network request from this path.
///
/// Errors when the repo has no configured origin remote (or git fails),
/// in which case callers fall back to a `file://<path>` identity.
pub fn read_origin_url(repo_path: &Path) -> Result<String> {
    let mut cmd = crate::git_cmd::git_for_registered_checkout(repo_path);
    cmd.args(["config", "--get", "remote.origin.url"]);
    let output = crate::git_cmd::run_git_with_timeout(cmd, crate::git_cmd::git_net_timeout())
        .context("failed to run git config")?;
    if !output.status.success() {
        anyhow::bail!("no origin URL configured");
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

/// Mint a repo's IDENTITY url for indexing: prefer the git origin remote when
/// the path is a git repo ROOT, else a `file://` URL of the path. The result is
/// used only as an identity string (repo_uid is derived from it) — never fetched.
///
/// Guard on `.git` AT THE GIVEN ROOT: `git config` walks up to an enclosing
/// repo, so a non-git SUBDIRECTORY must NOT capture (and collide with) its
/// parent repo's origin identity — it gets a `file://` identity instead. The
/// trailing slash is trimmed so equivalent paths mint one canonical form
/// (repo_uid normalizes this anyway; trimming keeps the stored display url tidy).
///
/// A checkout whose metadata belongs to another repository (see
/// [`ensure_own_git_metadata`]) gets the `file://` identity too: reading the
/// borrowed config would hand it the other repository's origin, and with it
/// that repository's uid.
pub fn mint_repo_identity(path: &Path) -> String {
    let file_url = format!("file://{}", path.display());
    let url = if path.join(".git").exists() && ensure_own_git_metadata(path).is_ok() {
        read_origin_url(path).unwrap_or(file_url)
    } else {
        file_url
    };
    url.trim_end_matches('/').to_string()
}

/// An origin identifies one indexed repository, not every independent clone
/// that happens to carry that origin. Only the same checkout or Git-verified
/// linked worktrees may share its physical binding implicitly.
pub fn ensure_repo_root_matches_identity(
    store: &nestweaver_store::GraphStore,
    repo_uid: &str,
    candidate_root: &Path,
) -> Result<()> {
    let Some(existing) = store.lookup_repo(repo_uid)? else {
        return Ok(());
    };
    let Some(root) = existing.root_path.filter(|root| !root.is_empty()) else {
        return Ok(());
    };
    let canonical = |path: &Path| {
        std::fs::canonicalize(path)
            .unwrap_or_else(|_| std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf()))
    };
    let incumbent = Path::new(&root);
    if canonical(incumbent) == canonical(candidate_root) {
        return Ok(());
    }
    let common = |path: &Path| -> Option<PathBuf> {
        ensure_own_git_metadata(path).ok()?;
        let output = crate::git_cmd::isolated_git()
            .args(["rev-parse", "--path-format=absolute", "--git-common-dir"])
            .current_dir(path)
            .output()
            .ok()?;
        if !output.status.success() {
            return None;
        }
        std::fs::canonicalize(String::from_utf8(output.stdout).ok()?.trim()).ok()
    };
    let reason = match (common(incumbent), common(candidate_root)) {
        (Some(left), Some(right)) if left == right => {
            if has_verified_checkout_topology(candidate_root, &right) {
                return Ok(());
            }
            "the candidate checkout could not be verified as a registered worktree. \
             Verify its Git worktree registration before retrying"
                .to_owned()
        }
        (Some(_), Some(_)) => "the candidate is an independent checkout with the same origin. \
             Index the registered checkout, use a registered linked worktree, \
             or explicitly remove the existing repository before replacing its root"
            .to_owned(),
        (None, _) if matches!(incumbent.try_exists(), Ok(false)) => {
            let target = crate::shell_quote(repo_uid);
            let remove = match store.db_path() {
                Some(db) => {
                    let db = crate::publication::instance_anchor_database(db);
                    format!(
                        "nestweaver remove-repo --db {} {target}",
                        crate::shell_quote(&db.to_string_lossy())
                    )
                }
                None => format!("nestweaver remove-repo {target}"),
            };
            format!(
                "the previously indexed checkout path is missing. If it was moved or removed, \
                 remove its indexed registration with `{remove}` before reindexing the candidate"
            )
        }
        (None, _) => "the previously indexed checkout's Git topology could not be verified. \
             Check that path and its Git metadata before replacing the indexed binding"
            .to_owned(),
        (_, None) => "the candidate checkout's Git topology could not be verified. \
             Check its path and Git metadata before retrying"
            .to_owned(),
    };
    anyhow::bail!(
        "refusing repository identity collision: {} is already indexed at {}; candidate checkout: {}; {reason}",
        existing.url,
        incumbent.display(),
        candidate_root.display()
    )
}

/// Proof needed when a DIFFERENT root wants to share an indexed identity.
/// A standalone separate-git-dir/submodule gitfile can be legitimate at its
/// registered root without proving that every other borrower owns its metadata.
/// Same-root admission is handled by the caller before this cross-root check.
pub fn has_verified_checkout_topology(path: &Path, common: &Path) -> bool {
    if ensure_own_git_metadata(path).is_err() {
        return false;
    }
    let (Ok(checkout), Ok(common)) = (std::fs::canonicalize(path), std::fs::canonicalize(common))
    else {
        return false;
    };
    let dot_git = checkout.join(".git");
    // A main checkout's own .git directory proves its root. This also keeps
    // registered linked-worktree -> ordinary main-checkout switching valid.
    if dot_git.is_dir() && common == checkout.join(".git") {
        return true;
    }
    let Ok(contents) = std::fs::read_to_string(&dot_git) else {
        return false;
    };
    let Some(target) = contents
        .strip_prefix("gitdir: ")
        .map(|value| value.trim_end_matches(['\n', '\r']))
    else {
        return false;
    };
    let target = Path::new(target);
    let target = if target.is_absolute() {
        target.to_path_buf()
    } else {
        checkout.join(target)
    };
    let Ok(git_dir) = std::fs::canonicalize(target) else {
        return false;
    };
    // ensure_own_git_metadata above verifies commondir and the gitdir
    // backpointer. Require the actual linked-worktree layout as well: an
    // arbitrary gitfile without commondir must not pass through its Ok arm.
    git_dir.parent() == Some(common.join("worktrees").as_path())
        && git_dir.join("commondir").is_file()
}

/// Refuse a checkout whose `.git` makes Git use another repository's
/// metadata.
///
/// Git takes a repository's config, refs and index from its common directory.
/// A `.git` that names someone else's makes every Git command in this checkout
/// read (and can make it write) that repository, and its origin becomes this
/// checkout's identity: indexing it would replace the other repository's
/// graph. Refused layouts:
/// - a `.git` directory containing `commondir` (Git writes that file only in
///   `<common>/worktrees/<id>`, never in a checkout's own `.git`);
/// - a gitfile whose target has a `commondir` but is not registered under
///   that common directory's `worktrees/` (a linked worktree always is);
/// - a `.git` (symlink or gitfile) resolving to a directory named `.git`
///   that belongs to another checkout.
///
/// Linked worktrees, submodules (`.git/modules/<name>`) and separate Git
/// directories are accepted.
pub fn ensure_own_git_metadata(path: &Path) -> Result<()> {
    let dot_git = path.join(".git");
    let meta = match std::fs::metadata(&dot_git) {
        Ok(meta) => meta,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => {
            return Err(error).with_context(|| format!("cannot inspect {}", dot_git.display()));
        }
    };
    let refuse = |why: &str| {
        anyhow::anyhow!(
            "refusing to index '{}': its .git {why}, so Git would read another \
             repository's metadata and the index would take over that repository's identity",
            path.display()
        )
    };
    let checkout = std::fs::canonicalize(path)
        .with_context(|| format!("cannot resolve {}", path.display()))?;
    let foreign_dot_git = |git_dir: &Path| {
        git_dir.file_name().is_some_and(|name| name == ".git")
            && git_dir.parent() != Some(checkout.as_path())
    };
    if meta.is_dir() {
        let git_dir = std::fs::canonicalize(&dot_git)
            .with_context(|| format!("cannot resolve {}", dot_git.display()))?;
        if foreign_dot_git(&git_dir) {
            return Err(refuse("links to another checkout's .git"));
        }
        if std::fs::symlink_metadata(git_dir.join("commondir")).is_ok() {
            return Err(refuse("names a common directory (`commondir`)"));
        }
        return Ok(());
    }
    let contents = std::fs::read_to_string(&dot_git)
        .with_context(|| format!("cannot read {}", dot_git.display()))?;
    let Some(target) = contents
        .strip_prefix("gitdir: ")
        .map(|value| value.trim_end_matches(['\n', '\r']))
        .filter(|value| !value.is_empty())
    else {
        // Not a gitfile Git accepts either; Git itself refuses the checkout.
        return Ok(());
    };
    let target = Path::new(target);
    let target = if target.is_absolute() {
        target.to_path_buf()
    } else {
        checkout.join(target)
    };
    let Ok(git_dir) = std::fs::canonicalize(&target) else {
        // Git refuses a gitfile whose target does not exist.
        return Ok(());
    };
    if foreign_dot_git(&git_dir) {
        return Err(refuse("file names another checkout's .git"));
    }
    let common = match std::fs::read_to_string(git_dir.join("commondir")) {
        Ok(common) => common,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(_) => {
            return Err(refuse(
                "file names metadata whose `commondir` is unreadable",
            ));
        }
    };
    let common = Path::new(common.trim_end_matches(['\n', '\r']));
    let common = if common.is_absolute() {
        common.to_path_buf()
    } else {
        git_dir.join(common)
    };
    let registered = std::fs::canonicalize(&common)
        .ok()
        .is_some_and(|common| git_dir.parent() == Some(common.join("worktrees").as_path()));
    let points_back = std::fs::read_to_string(git_dir.join("gitdir"))
        .ok()
        .and_then(|value| std::fs::canonicalize(value.trim_end_matches(['\n', '\r'])).ok())
        == Some(checkout.join(".git"));
    if registered && points_back {
        Ok(())
    } else {
        Err(refuse(
            "file names a worktree that its common directory does not register for this checkout",
        ))
    }
}

/// Recursively compute directory size in bytes.
fn dir_size(path: &Path) -> Result<u64> {
    let mut total = 0u64;
    if path.is_file() {
        return Ok(std::fs::metadata(path).map(|m| m.len()).unwrap_or(0));
    }
    for entry in std::fs::read_dir(path)? {
        let entry = entry?;
        let p = entry.path();
        if p.is_dir() {
            total += dir_size(&p)?;
        } else {
            total += std::fs::metadata(&p).map(|m| m.len()).unwrap_or(0);
        }
    }
    Ok(total)
}

#[cfg(test)]
mod tests {
    #[test]
    fn remote_failure_provenance_distinguishes_job_errors_and_host_outages() {
        use super::{RemoteFailureKind, RemoteGitFailure, classify_remote_stderr};
        for stderr in [
            "fatal: repository not found",
            "fatal: Authentication failed",
            "Permission denied (publickey)",
            "fatal: could not read Username",
            "fatal: couldn't find remote ref deleted",
            "The requested URL returned error: 404",
        ] {
            assert_eq!(
                classify_remote_stderr(stderr),
                RemoteFailureKind::Repository,
                "{stderr}"
            );
        }
        for stderr in [
            "No space left on device",
            "Disk quota exceeded",
            "read-only file system",
            "Could not write object",
            "Not a directory",
        ] {
            assert_eq!(
                classify_remote_stderr(stderr),
                RemoteFailureKind::Local,
                "{stderr}"
            );
        }
        for stderr in [
            "Connection refused",
            "Could not resolve host",
            "The requested URL returned error: 503",
            "unrecognized failure",
            "fatal: unable to access repository not found/: Could not resolve host",
            "remote: No space left on device",
        ] {
            assert_eq!(
                classify_remote_stderr(stderr),
                RemoteFailureKind::Host,
                "{stderr}"
            );
        }
        let dns =
            RemoteGitFailure::from_guard(crate::ssrf::SsrfError::ResolutionFailed("host".into()));
        assert_eq!(dns.kind, RemoteFailureKind::Host);
        let policy =
            RemoteGitFailure::from_guard(crate::ssrf::SsrfError::ResolvesInternal("host".into()));
        assert_eq!(policy.kind, RemoteFailureKind::Repository);
        assert!(dns.to_string().contains("DNS resolution failed"));
        assert!(!dns.to_string().contains("internal/private"));
        assert!(policy.to_string().contains("internal/private"));
        let spawn = RemoteGitFailure::from_command(
            std::io::Error::from(std::io::ErrorKind::NotFound).into(),
        );
        assert_eq!(spawn.kind, RemoteFailureKind::Local);
        let timeout = RemoteGitFailure::from_command(anyhow::anyhow!("git command timed out"));
        assert_eq!(timeout.kind, RemoteFailureKind::Host);
        let cancelled = RemoteGitFailure::from_command(anyhow::anyhow!("git command cancelled"));
        assert_eq!(cancelled.kind, RemoteFailureKind::Local);
    }

    use super::*;
    use std::process::Command;
    use tempfile::TempDir;

    /// Helper: create a source git repo with a single commit containing the given files.
    fn create_source_repo(dir: &Path, files: &[(&str, &str)]) {
        std::fs::create_dir_all(dir).unwrap();
        Command::new("git")
            .args(["init"])
            .current_dir(dir)
            .output()
            .unwrap();
        Command::new("git")
            .args(["config", "user.email", "test@test.com"])
            .current_dir(dir)
            .output()
            .unwrap();
        Command::new("git")
            .args(["config", "user.name", "Test"])
            .current_dir(dir)
            .output()
            .unwrap();

        for (path, content) in files {
            let full = dir.join(path);
            if let Some(parent) = full.parent() {
                std::fs::create_dir_all(parent).unwrap();
            }
            std::fs::write(&full, content).unwrap();
        }

        Command::new("git")
            .args(["add", "."])
            .current_dir(dir)
            .output()
            .unwrap();
        Command::new("git")
            .args(["commit", "-m", "init"])
            .current_dir(dir)
            .output()
            .unwrap();
    }

    /// `read_origin_url` works on a normal (non-bare) working tree with a
    /// configured origin remote — it only reads git config, no network.
    #[test]
    fn read_origin_url_reads_configured_origin_from_working_tree() {
        let tmp = TempDir::new().unwrap();
        let src = tmp.path().join("worktree");
        create_source_repo(&src, &[("a.txt", "hi")]);
        Command::new("git")
            .args([
                "remote",
                "add",
                "origin",
                "https://example.com/acme/demo.git",
            ])
            .current_dir(&src)
            .output()
            .unwrap();

        assert_eq!(
            read_origin_url(&src).unwrap(),
            "https://example.com/acme/demo.git"
        );
    }

    /// Without an origin remote, `read_origin_url` errors so callers fall
    /// back to a file:// identity.
    #[test]
    fn read_origin_url_errors_without_origin() {
        let tmp = TempDir::new().unwrap();
        let src = tmp.path().join("worktree");
        create_source_repo(&src, &[("a.txt", "hi")]);

        assert!(read_origin_url(&src).is_err());
    }

    #[test]
    fn ssh_origin_refuses_effective_git_rewrite_nw_892() {
        let tmp = TempDir::new().unwrap();
        let url = "ssh://git@repo.example.invalid/demo.git";
        fixture_git(tmp.path(), &["init", "--bare", "-q"]);
        fixture_git(tmp.path(), &["remote", "add", "origin", url]);
        let clone = BareClone {
            path: tmp.path().to_path_buf(),
            url: url.to_owned(),
            credential_method: None,
        };
        clone.verify_ssh_origin().unwrap();
        fixture_git(
            tmp.path(),
            &[
                "config",
                "url.ssh://git@repo.example.invalid:2222/.insteadOf",
                "ssh://git@repo.example.invalid/",
            ],
        );
        assert!(clone.verify_ssh_origin().is_err());
    }

    fn fixture_git(dir: &Path, args: &[&str]) {
        let output = Command::new("git")
            .args(["-c", "maintenance.auto=false", "-c", "gc.auto=0"])
            .args(args)
            .current_dir(dir)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .output()
            .unwrap();
        assert!(output.status.success(), "{args:?}: {output:?}");
    }

    /// A repository with one commit and the given origin.
    fn repo_with_origin(dir: &Path, origin: &str) {
        std::fs::create_dir_all(dir).unwrap();
        fixture_git(dir, &["init", "-q"]);
        fixture_git(dir, &["config", "user.email", "t@example.com"]);
        fixture_git(dir, &["config", "user.name", "t"]);
        fixture_git(dir, &["config", "commit.gpgsign", "false"]);
        std::fs::write(dir.join("a.txt"), "a\n").unwrap();
        fixture_git(dir, &["add", "a.txt"]);
        fixture_git(dir, &["commit", "-q", "-m", "init"]);
        fixture_git(dir, &["remote", "add", "origin", origin]);
    }

    /// A `.git` that borrows another repository's metadata must not mint that
    /// repository's identity: indexing it would replace the victim's graph.
    #[test]
    fn borrowed_git_metadata_is_refused_and_never_mints_the_victim_identity() {
        let tmp = TempDir::new().unwrap();
        let victim = tmp.path().join("victim");
        repo_with_origin(&victim, "https://example.com/acme/victim.git");
        let victim_git = std::fs::canonicalize(victim.join(".git")).unwrap();

        // A `.git` directory with `commondir` naming the victim, absolute and
        // relative.
        for (name, commondir) in [
            ("absolute", victim_git.display().to_string()),
            ("relative", "../../victim/.git".to_string()),
        ] {
            let evil = tmp.path().join(name);
            std::fs::create_dir_all(evil.join(".git")).unwrap();
            std::fs::write(evil.join(".git/commondir"), format!("{commondir}\n")).unwrap();
            std::fs::write(evil.join(".git/HEAD"), "ref: refs/heads/master\n").unwrap();
            assert_eq!(
                read_origin_url(&evil).ok().as_deref(),
                Some("https://example.com/acme/victim.git"),
                "{name}: plain Git reads the victim's config through commondir"
            );
            let error = ensure_own_git_metadata(&evil).unwrap_err().to_string();
            assert!(error.contains("commondir"), "{name}: {error}");
            assert_eq!(
                mint_repo_identity(&evil),
                format!("file://{}", evil.display())
            );
        }

        // A gitfile naming the victim's own `.git`, and one naming an
        // unregistered worktree directory whose commondir is the victim.
        let gitfile = tmp.path().join("gitfile");
        std::fs::create_dir_all(&gitfile).unwrap();
        std::fs::write(
            gitfile.join(".git"),
            format!("gitdir: {}\n", victim_git.display()),
        )
        .unwrap();
        assert!(ensure_own_git_metadata(&gitfile).is_err());
        assert_eq!(
            mint_repo_identity(&gitfile),
            format!("file://{}", gitfile.display())
        );
        let forged = tmp.path().join("forged-worktree");
        std::fs::create_dir_all(&forged).unwrap();
        std::fs::write(
            forged.join("commondir"),
            format!("{}\n", victim_git.display()),
        )
        .unwrap();
        std::fs::write(forged.join("HEAD"), "ref: refs/heads/master\n").unwrap();
        let worktree = tmp.path().join("worktree-evil");
        std::fs::create_dir_all(&worktree).unwrap();
        std::fs::write(
            worktree.join(".git"),
            format!("gitdir: {}\n", forged.display()),
        )
        .unwrap();
        std::fs::write(
            forged.join("gitdir"),
            format!("{}\n", worktree.join(".git").display()),
        )
        .unwrap();
        assert!(ensure_own_git_metadata(&worktree).is_err());

        // A symlinked `.git` to the victim's.
        let linked = tmp.path().join("linked");
        std::fs::create_dir_all(&linked).unwrap();
        std::os::unix::fs::symlink(&victim_git, linked.join(".git")).unwrap();
        assert!(ensure_own_git_metadata(&linked).is_err());
    }

    #[test]
    fn borrowed_separate_and_submodule_metadata_cannot_replace_an_indexed_root() {
        for submodule in [false, true] {
            let tmp = TempDir::new().unwrap();
            let owner = tmp.path().join("owner");
            let url = "https://example.test/shared-metadata.git";
            repo_with_origin(&owner, url);
            let metadata = if submodule {
                tmp.path().join("parent/.git/modules/sub")
            } else {
                tmp.path().join("metadata")
            };
            std::fs::create_dir_all(metadata.parent().unwrap()).unwrap();
            std::fs::rename(owner.join(".git"), &metadata).unwrap();
            std::fs::write(
                owner.join(".git"),
                format!("gitdir: {}\n", metadata.display()),
            )
            .unwrap();
            let borrower = tmp.path().join("borrower");
            std::fs::create_dir_all(&borrower).unwrap();
            std::fs::copy(owner.join(".git"), borrower.join(".git")).unwrap();
            // Ownership admission for each standalone layout remains valid;
            // that does not authorize replacing the already registered root.
            ensure_own_git_metadata(&owner).unwrap();
            ensure_own_git_metadata(&borrower).unwrap();
            let store = nestweaver_store::GraphStore::in_memory().unwrap();
            let uid = nestweaver_schema::repo_uid("test", url);
            store
                .insert_repo(&nestweaver_schema::Repo {
                    uid: uid.clone(),
                    url: url.into(),
                    indexed_sha: "initial".into(),
                    staleness_commits_behind: 0,
                    instance_id: "test".into(),
                    name: None,
                    root_path: Some(owner.display().to_string()),
                })
                .unwrap();
            ensure_repo_root_matches_identity(&store, &uid, &owner).unwrap();
            assert!(ensure_repo_root_matches_identity(&store, &uid, &borrower).is_err());
            let linked = tmp.path().join("linked");
            fixture_git(
                &owner,
                &[
                    "worktree",
                    "add",
                    "-q",
                    "-b",
                    "registered",
                    linked.to_str().unwrap(),
                ],
            );
            ensure_repo_root_matches_identity(&store, &uid, &linked).unwrap();
        }
    }

    /// Ordinary repositories, registered linked worktrees and submodules keep
    /// their identity.
    #[test]
    fn own_git_metadata_layouts_are_accepted() {
        let tmp = TempDir::new().unwrap();
        let main = tmp.path().join("main");
        repo_with_origin(&main, "https://example.com/acme/main.git");
        ensure_own_git_metadata(&main).unwrap();
        let linked = tmp.path().join("linked");
        fixture_git(
            &main,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "side",
                linked.to_str().unwrap(),
            ],
        );
        ensure_own_git_metadata(&linked).unwrap();
        let borrowed = tmp.path().join("borrowed");
        std::fs::create_dir(&borrowed).unwrap();
        std::fs::copy(linked.join(".git"), borrowed.join(".git")).unwrap();
        assert!(
            ensure_own_git_metadata(&borrowed).is_err(),
            "a registered worktree must point back to this checkout"
        );
        #[cfg(unix)]
        {
            std::fs::remove_file(borrowed.join(".git")).unwrap();
            std::os::unix::fs::symlink(linked.join(".git"), borrowed.join(".git")).unwrap();
            assert!(
                ensure_own_git_metadata(&borrowed).is_err(),
                "a symlink to another worktree gitfile is still borrowed metadata"
            );
        }
        assert_eq!(
            mint_repo_identity(&linked),
            "https://example.com/acme/main.git"
        );
        // A submodule-style gitfile into the parent's `.git/modules/<name>`.
        let sub_git = main.join(".git/modules/sub");
        std::fs::create_dir_all(sub_git.parent().unwrap()).unwrap();
        let sub_source = tmp.path().join("sub-source");
        repo_with_origin(&sub_source, "https://example.com/acme/sub.git");
        std::fs::rename(sub_source.join(".git"), &sub_git).unwrap();
        let sub = main.join("sub");
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::write(sub.join(".git"), "gitdir: ../.git/modules/sub\n").unwrap();
        ensure_own_git_metadata(&sub).unwrap();
        // Not a repository at all.
        ensure_own_git_metadata(tmp.path()).unwrap();
    }

    #[test]
    fn indexed_root_admission_accepts_same_root_alias_and_registered_worktree() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path().join("main");
        let url = "https://example.test/shared.git";
        repo_with_origin(&root, url);
        let store = nestweaver_store::GraphStore::in_memory().unwrap();
        let uid = nestweaver_schema::repo_uid("test", url);
        store
            .insert_repo(&nestweaver_schema::Repo {
                uid: uid.clone(),
                url: url.into(),
                indexed_sha: "initial".into(),
                staleness_commits_behind: 0,
                instance_id: "test".into(),
                name: None,
                root_path: Some(root.display().to_string()),
            })
            .unwrap();
        ensure_repo_root_matches_identity(&store, &uid, &root).unwrap();
        ensure_repo_root_matches_identity(&store, &uid, &root.join(".")).unwrap();
        #[cfg(unix)]
        {
            let alias = tmp.path().join("alias");
            std::os::unix::fs::symlink(&root, &alias).unwrap();
            ensure_repo_root_matches_identity(&store, &uid, &alias).unwrap();
        }
        let linked = tmp.path().join("linked");
        fixture_git(
            &root,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "registered",
                linked.to_str().unwrap(),
            ],
        );
        ensure_repo_root_matches_identity(&store, &uid, &linked).unwrap();
        // The reverse direction must use the candidate main checkout's own
        // .git-directory proof, not the canonical same-root fastpath.
        let reverse_store = nestweaver_store::GraphStore::in_memory().unwrap();
        let mut linked_registration = store.lookup_repo(&uid).unwrap().unwrap();
        linked_registration.root_path = Some(linked.display().to_string());
        reverse_store.insert_repo(&linked_registration).unwrap();
        assert_ne!(
            std::fs::canonicalize(&root).unwrap(),
            std::fs::canonicalize(&linked).unwrap()
        );
        ensure_repo_root_matches_identity(&reverse_store, &uid, &root).unwrap();

        let unrelated = tmp.path().join("unrelated");
        repo_with_origin(&unrelated, url);
        let unrelated_error = ensure_repo_root_matches_identity(&store, &uid, &unrelated)
            .unwrap_err()
            .to_string();
        assert!(unrelated_error.contains("independent checkout"));

        let moved = tmp.path().join("moved-worktree");
        fixture_git(
            &root,
            &[
                "worktree",
                "move",
                linked.to_str().unwrap(),
                moved.to_str().unwrap(),
            ],
        );
        ensure_repo_root_matches_identity(&store, &uid, &moved).unwrap();
        for candidate in [&moved, &root] {
            let error = ensure_repo_root_matches_identity(&reverse_store, &uid, candidate)
                .unwrap_err()
                .to_string();
            assert!(
                error.contains("previously indexed checkout path is missing"),
                "{error}"
            );
            assert!(error.contains("remove its indexed registration"), "{error}");
            assert!(
                error.contains(&format!(
                    "nestweaver remove-repo {}",
                    crate::shell_quote(&uid)
                )),
                "{error}"
            );
            assert!(error.contains(&*linked.to_string_lossy()), "{error}");
            assert!(error.contains(&*candidate.to_string_lossy()), "{error}");
            assert!(!error.contains("independent checkout"), "{error}");
        }

        std::fs::create_dir(&linked).unwrap();
        let error = ensure_repo_root_matches_identity(&reverse_store, &uid, &moved)
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("Git topology could not be verified"),
            "{error}"
        );
        assert!(!error.contains("path is missing"), "{error}");
    }

    /// A git repo ROOT with an origin remote mints that origin url.
    #[test]
    fn mint_repo_identity_prefers_origin_at_repo_root() {
        let tmp = TempDir::new().unwrap();
        let src = tmp.path().join("worktree");
        create_source_repo(&src, &[("a.txt", "hi")]);
        let added = Command::new("git")
            .args([
                "remote",
                "add",
                "origin",
                "https://example.com/acme/demo.git",
            ])
            .current_dir(&src)
            .status();

        // Only assert the origin path when git actually configured the remote
        // (keeps the test hermetic if git is unavailable in the environment).
        if matches!(added, Ok(s) if s.success()) {
            assert_eq!(
                mint_repo_identity(&src),
                "https://example.com/acme/demo.git"
            );
        }
    }

    /// A git repo ROOT with no origin remote falls back to a `file://` identity.
    #[test]
    fn mint_repo_identity_falls_back_to_file_url_without_origin() {
        let tmp = TempDir::new().unwrap();
        let src = tmp.path().join("worktree");
        create_source_repo(&src, &[("a.txt", "hi")]);

        assert_eq!(
            mint_repo_identity(&src),
            format!("file://{}", src.display())
        );
    }

    /// A NON-git subdirectory of a git repo must NOT capture the parent repo's
    /// origin identity — the `.git`-at-root guard gives it a `file://` identity
    /// instead (this is the guard `atomic_changes` now gains via the helper).
    #[test]
    fn mint_repo_identity_subdir_does_not_capture_parent_origin() {
        let tmp = TempDir::new().unwrap();
        let src = tmp.path().join("worktree");
        create_source_repo(&src, &[("pkg/a.txt", "hi")]);
        let added = Command::new("git")
            .args([
                "remote",
                "add",
                "origin",
                "https://example.com/acme/demo.git",
            ])
            .current_dir(&src)
            .status();

        let subdir = src.join("pkg");
        assert!(!subdir.join(".git").exists());
        // Regardless of git availability, a non-git subdir gets a file:// identity.
        assert_eq!(
            mint_repo_identity(&subdir),
            format!("file://{}", subdir.display())
        );
        // And it must never equal the parent's configured origin.
        if matches!(added, Ok(s) if s.success()) {
            assert_ne!(
                mint_repo_identity(&subdir),
                "https://example.com/acme/demo.git"
            );
        }
    }

    /// Equivalent paths differing only by a trailing slash mint one canonical
    /// (trimmed) identity string.
    #[test]
    fn mint_repo_identity_trims_trailing_slash() {
        let tmp = TempDir::new().unwrap();
        let src = tmp.path().join("worktree");
        std::fs::create_dir_all(&src).unwrap();

        let plain = mint_repo_identity(&src);
        let slashed = mint_repo_identity(&PathBuf::from(format!("{}/", src.display())));
        assert_eq!(plain, slashed);
        // Sanity: the non-git dir mints a file:// identity, trailing slash trimmed.
        assert_eq!(plain, format!("file://{}", src.display()));
    }

    #[test]
    fn fetch_operands_separate_refspec_with_double_dash() {
        // No branch → just the subcommand + remote, no refspec, no separator.
        assert_eq!(fetch_operands(None), vec!["fetch", "origin"]);

        // A branch value that begins with `-` must land AFTER a `--`
        // end-of-options separator so git parses it as a refspec operand, never
        // as a flag (argument-injection defense-in-depth).
        let hostile = "--upload-pack=touch /tmp/pwned";
        let args = fetch_operands(Some(hostile));
        assert_eq!(
            args,
            vec![
                "fetch".to_string(),
                "origin".to_string(),
                "--".to_string(),
                format!("{hostile}:refs/heads/{hostile}"),
            ]
        );
        let sep = args.iter().position(|a| a == "--").expect("`--` present");
        let refspec = args
            .iter()
            .position(|a| a.starts_with(hostile))
            .expect("refspec present");
        assert!(
            sep < refspec,
            "the `--` separator must precede the refspec operand"
        );
    }

    #[test]
    fn bare_clone_workspace_ensure_clone() {
        let tmp = TempDir::new().unwrap();
        let src = tmp.path().join("source");
        create_source_repo(&src, &[("hello.txt", "world")]);

        let ws = BareCloneWorkspace::new(&tmp.path().join("workspace")).unwrap();
        let clone = ws
            .ensure_clone(&format!("file://{}", src.display()))
            .unwrap();

        assert!(clone.is_valid());
        assert!(clone.path.exists());
        assert!(
            clone
                .path
                .file_name()
                .unwrap()
                .to_str()
                .unwrap()
                .ends_with(".git")
        );
    }

    #[test]
    fn legacy_clone_is_migrated_once_and_collision_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("source");
        create_source_repo(&src, &[("hello.txt", "world")]);
        let ws = BareCloneWorkspace::new(&dir.path().join("workspace")).unwrap();
        let clone = ws
            .ensure_clone(&format!("file://{}", src.display()))
            .unwrap();
        let url = "https://fixture.invalid/o/r.git?fixture=synthetic";
        let hash = crate::hash::blake3_hex(url);
        let old = ws
            .root
            .join(format!("r.git?fixture=synthetic_{}.git", &hash[..8]));
        let new = ws.root.join(format!("r_{}.git", &hash[..8]));
        std::fs::rename(&clone.path, &old).unwrap();
        assert!(
            Command::new("git")
                .arg("-C")
                .arg(&old)
                .args(["config", "remote.origin.url", url])
                .status()
                .unwrap()
                .success()
        );
        let head = std::fs::read(old.join("HEAD")).unwrap();
        std::fs::write(old.join("retained"), "local metadata").unwrap();
        // A config include can override an apparently matching local origin.
        // Refuse before migrating; otherwise ensure_clone could delete the
        // newly moved clone as an origin mismatch.
        std::fs::write(
            old.join("override-config"),
            "[remote \"origin\"]\nurl = https://other.invalid/repo.git\n",
        )
        .unwrap();
        assert!(
            Command::new("git")
                .arg("-C")
                .arg(&old)
                .args([
                    "config",
                    "--local",
                    "--add",
                    "include.path",
                    "override-config"
                ])
                .status()
                .unwrap()
                .success()
        );
        assert!(ws.migrate_existing_clone(url).is_err());
        assert!(old.join("retained").exists() && !new.exists());
        assert!(
            Command::new("git")
                .arg("-C")
                .arg(&old)
                .args(["config", "--local", "--unset-all", "include.path"])
                .status()
                .unwrap()
                .success()
        );
        // A directory-conditioned include can change origin only after the
        // move. The verified legacy clone must be restored on refusal.
        // Git can report the canonical administrative directory on macOS
        // (e.g. /private/var instead of /var). Match the destination name
        // independently of that prefix, while excluding the legacy name.
        let conditional = format!(
            "includeIf.gitdir:**/{}.path",
            new.file_name().unwrap().to_string_lossy()
        );
        assert!(
            Command::new("git")
                .arg("-C")
                .arg(&old)
                .args([
                    "config",
                    "--local",
                    "--add",
                    &conditional,
                    "override-config"
                ])
                .status()
                .unwrap()
                .success()
        );
        assert!(ws.migrate_existing_clone(url).is_err());
        assert!(old.join("retained").exists() && !new.exists());
        assert!(
            Command::new("git")
                .arg("-C")
                .arg(&old)
                .args(["config", "--local", "--unset-all", &conditional])
                .status()
                .unwrap()
                .success()
        );
        ws.migrate_existing_clone(url).unwrap();
        assert!(!old.exists());
        assert_eq!(ws.ensure_clone(url).unwrap().path, new);
        assert_eq!(std::fs::read(new.join("HEAD")).unwrap(), head);
        assert_eq!(
            std::fs::read_to_string(new.join("retained")).unwrap(),
            "local metadata"
        );
        assert_eq!(ws.ensure_clone(url).unwrap().path, new);
        std::fs::create_dir(&old).unwrap();
        let error = ws.ensure_clone(url).unwrap_err().to_string();
        assert!(!error.contains("synthetic"), "{error}");
        assert!(old.exists() && new.exists());
        std::fs::remove_dir(&old).unwrap();
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&new, &old).unwrap();
            assert!(ws.ensure_clone(url).is_err());
            assert!(new.exists());
        }
    }

    #[test]
    fn bare_clone_workspace_ensure_clone_idempotent() {
        let tmp = TempDir::new().unwrap();
        let src = tmp.path().join("source");
        create_source_repo(&src, &[("hello.txt", "world")]);
        let url = format!("file://{}", src.display());

        let ws = BareCloneWorkspace::new(&tmp.path().join("workspace")).unwrap();
        let clone1 = ws.ensure_clone(&url).unwrap();
        let clone2 = ws.ensure_clone(&url).unwrap();

        // Same path returned both times.
        assert_eq!(clone1.path, clone2.path);
    }

    #[test]
    fn bare_clone_workspace_distinct_dirs_for_same_basename() {
        let tmp = TempDir::new().unwrap();
        // Two different source repos that share the same basename ("api"),
        // mirroring github.com/acme/api vs gitlab.com/vendor/api.
        let src1 = tmp.path().join("acme").join("api");
        let src2 = tmp.path().join("vendor").join("api");
        create_source_repo(&src1, &[("a.txt", "from acme")]);
        create_source_repo(&src2, &[("b.txt", "from vendor")]);
        let url1 = format!("file://{}", src1.display());
        let url2 = format!("file://{}", src2.display());

        let ws = BareCloneWorkspace::new(&tmp.path().join("workspace")).unwrap();
        let clone1 = ws.ensure_clone(&url1).unwrap();
        let clone2 = ws.ensure_clone(&url2).unwrap();

        // Distinct clone directories despite the shared basename.
        assert_ne!(
            clone1.path, clone2.path,
            "same-basename URLs must not share a clone dir"
        );
        assert!(clone1.is_valid());
        assert!(clone2.is_valid());

        // Each clone tracks its own origin.
        assert_eq!(read_origin_url(&clone1.path).unwrap(), url1);
        assert_eq!(read_origin_url(&clone2.path).unwrap(), url2);

        // Both clones coexist on disk.
        let clones = ws.list_clones().unwrap();
        assert_eq!(clones.len(), 2);
    }

    #[test]
    fn ensure_clone_reclones_on_origin_mismatch() {
        let tmp = TempDir::new().unwrap();
        let src = tmp.path().join("source");
        create_source_repo(&src, &[("hello.txt", "world")]);
        let url = format!("file://{}", src.display());

        let ws = BareCloneWorkspace::new(&tmp.path().join("workspace")).unwrap();
        let clone = ws.ensure_clone(&url).unwrap();

        // Simulate a foreign/stale clone occupying the dir by rewriting origin.
        Command::new("git")
            .arg("-C")
            .arg(&clone.path)
            .args([
                "config",
                "remote.origin.url",
                "https://example.com/other.git",
            ])
            .output()
            .unwrap();
        assert_eq!(
            read_origin_url(&clone.path).unwrap(),
            "https://example.com/other.git"
        );

        // ensure_clone must detect the mismatch, drop the dir, and re-clone.
        let reclone = ws.ensure_clone(&url).unwrap();
        assert_eq!(reclone.path, clone.path);
        assert_eq!(read_origin_url(&reclone.path).unwrap(), url);
    }

    #[test]
    fn bare_clone_workspace_remove() {
        let tmp = TempDir::new().unwrap();
        let src = tmp.path().join("source");
        create_source_repo(&src, &[("hello.txt", "world")]);
        let url = format!("file://{}", src.display());

        let ws = BareCloneWorkspace::new(&tmp.path().join("workspace")).unwrap();
        let clone = ws.ensure_clone(&url).unwrap();
        assert!(clone.path.exists());

        ws.remove(&url).unwrap();
        assert!(!clone.path.exists());
    }

    #[test]
    fn bare_clone_workspace_list_clones() {
        let tmp = TempDir::new().unwrap();
        let src1 = tmp.path().join("repo-a");
        let src2 = tmp.path().join("repo-b");
        create_source_repo(&src1, &[("a.txt", "a")]);
        create_source_repo(&src2, &[("b.txt", "b")]);

        let ws = BareCloneWorkspace::new(&tmp.path().join("workspace")).unwrap();
        ws.ensure_clone(&format!("file://{}", src1.display()))
            .unwrap();
        ws.ensure_clone(&format!("file://{}", src2.display()))
            .unwrap();

        let clones = ws.list_clones().unwrap();
        assert_eq!(clones.len(), 2);
    }

    #[test]
    fn bare_clone_head_sha() {
        let tmp = TempDir::new().unwrap();
        let src = tmp.path().join("source");
        create_source_repo(&src, &[("hello.txt", "world")]);

        let ws = BareCloneWorkspace::new(&tmp.path().join("workspace")).unwrap();
        let clone = ws
            .ensure_clone(&format!("file://{}", src.display()))
            .unwrap();

        let sha = clone.head_sha().unwrap();
        assert!(!sha.is_empty());
        assert_eq!(sha.len(), 40, "SHA should be 40 hex chars");
        assert!(sha.chars().all(|c| c.is_ascii_hexdigit()));
    }

    #[test]
    fn bare_clone_fetch() {
        let tmp = TempDir::new().unwrap();
        let src = tmp.path().join("source");
        create_source_repo(&src, &[("hello.txt", "world")]);
        let url = format!("file://{}", src.display());

        let ws = BareCloneWorkspace::new(&tmp.path().join("workspace")).unwrap();
        let clone = ws.ensure_clone(&url).unwrap();
        let sha_before = clone.head_sha().unwrap();

        // Add a new commit to the source repo.
        std::fs::write(src.join("new.txt"), "new content").unwrap();
        Command::new("git")
            .args(["add", "."])
            .current_dir(&src)
            .output()
            .unwrap();
        Command::new("git")
            .args(["commit", "-m", "second"])
            .current_dir(&src)
            .output()
            .unwrap();

        // Fetch and verify HEAD changed.
        clone.fetch().unwrap();

        // After fetch, HEAD of the bare clone tracks the remote's default branch.
        // We need to check the remote tracking ref, not HEAD directly (HEAD in a
        // bare clone doesn't auto-advance on fetch -- it tracks the local default).
        // Use ls-remote to check the source has a new SHA.
        let src_sha = Command::new("git")
            .args(["rev-parse", "HEAD"])
            .current_dir(&src)
            .output()
            .unwrap();
        let src_sha = String::from_utf8_lossy(&src_sha.stdout).trim().to_string();
        assert_ne!(
            sha_before, src_sha,
            "source should have a new SHA after the second commit"
        );
    }

    #[test]
    fn bare_clone_is_valid_at() {
        let tmp = TempDir::new().unwrap();
        // Empty dir → invalid.
        assert!(!BareClone::is_valid_at(tmp.path()));

        // A lone HEAD file with no resolvable commit (the signature of a clone
        // SIGKILLed mid-transfer) is NOT valid — it must be re-cloned, not pinned.
        std::fs::write(tmp.path().join("HEAD"), "ref: refs/heads/main\n").unwrap();
        assert!(!BareClone::is_valid_at(tmp.path()));

        // A real bare repo with a resolvable HEAD → valid.
        let real = TempDir::new().unwrap();
        let work = TempDir::new().unwrap();
        let run = |args: &[&str], dir: &std::path::Path| {
            std::process::Command::new("git")
                .arg("-C")
                .arg(dir)
                .args(args)
                .output()
                .unwrap();
        };
        run(&["init", "-q"], work.path());
        run(&["config", "user.email", "t@t.t"], work.path());
        run(&["config", "user.name", "t"], work.path());
        std::fs::write(work.path().join("f.txt"), "x").unwrap();
        run(&["add", "."], work.path());
        run(&["commit", "-qm", "c"], work.path());
        std::process::Command::new("git")
            .args(["clone", "--bare", "-q"])
            .arg(work.path())
            .arg(real.path())
            .output()
            .unwrap();
        assert!(BareClone::is_valid_at(real.path()));
    }

    #[test]
    fn bare_clone_workspace_disk_usage() {
        let tmp = TempDir::new().unwrap();
        let src = tmp.path().join("source");
        create_source_repo(&src, &[("hello.txt", "some content here")]);

        let ws = BareCloneWorkspace::new(&tmp.path().join("workspace")).unwrap();
        ws.ensure_clone(&format!("file://{}", src.display()))
            .unwrap();

        let usage = ws.disk_usage().unwrap();
        assert!(usage > 0, "disk usage should be > 0");
    }

    #[test]
    fn ensure_clone_rejects_internal_and_unpinnable_schemes() {
        let tmp = TempDir::new().unwrap();
        let ws = BareCloneWorkspace::new(&tmp.path().join("workspace")).unwrap();

        // Internal IP literal and an un-pinnable git:// scheme must both be
        // rejected by the SSRF guard BEFORE git is spawned — no clone dir.
        for url in ["https://127.0.0.1/x", "git://github.com/x"] {
            let res = ws.ensure_clone(url);
            assert!(res.is_err(), "expected {url} to be rejected");

            let name = crate::pull::clone_dir_name_from_url(url);
            let dest = ws.root.join(format!("{}.git", name));
            assert!(
                !dest.exists(),
                "no clone dir should be created for rejected {url}"
            );
        }
    }

    #[test]
    fn fetch_branch_creates_resolvable_ref() {
        let tmp = TempDir::new().unwrap();
        let src = tmp.path().join("source");
        create_source_repo(&src, &[("hello.txt", "world")]);

        // Create a "develop" branch in the source repo with a new commit.
        Command::new("git")
            .args(["checkout", "-b", "develop"])
            .current_dir(&src)
            .output()
            .unwrap();
        std::fs::write(src.join("dev.txt"), "develop content").unwrap();
        Command::new("git")
            .args(["add", "."])
            .current_dir(&src)
            .output()
            .unwrap();
        Command::new("git")
            .args(["commit", "-m", "develop commit"])
            .current_dir(&src)
            .output()
            .unwrap();

        // Get the develop SHA from the source.
        let dev_sha_output = Command::new("git")
            .args(["rev-parse", "develop"])
            .current_dir(&src)
            .output()
            .unwrap();
        let expected_sha = String::from_utf8_lossy(&dev_sha_output.stdout)
            .trim()
            .to_string();

        // Clone as bare (like the server does).
        let ws = BareCloneWorkspace::new(&tmp.path().join("workspace")).unwrap();
        let bare = ws
            .ensure_clone(&format!("file://{}", src.display()))
            .unwrap();

        // Fetch the develop branch with explicit refspec.
        bare.fetch_branch(Some("develop")).unwrap();

        // Resolve via refs/heads/develop (what the worker does).
        let resolved = bare.sha_for_ref("refs/heads/develop").unwrap();
        assert_eq!(
            resolved, expected_sha,
            "refs/heads/develop should resolve to the develop SHA"
        );

        // Verify origin/develop does NOT exist in a bare clone
        // (this is the bug we fixed — origin/ refs aren't created).
        let origin_result = bare.sha_for_ref("origin/develop");
        assert!(
            origin_result.is_err(),
            "origin/develop should NOT resolve in a bare clone"
        );
    }

    /// nw-828: the command every bare clone/fetch/ls-remote runs carries the
    /// configured helper, and a fake `gh` really answers through it under
    /// full isolation.
    #[cfg(unix)]
    #[test]
    fn bare_clone_net_command_invokes_gh_helper_nw_828() {
        use std::io::Write;
        use std::process::Stdio;
        let dir = tempfile::tempdir().unwrap();
        let path = crate::git_cmd::tests::fake_gh_path(dir.path());
        let guard = crate::ssrf::GitNetGuard::default();
        let fill = |method: Option<&str>| {
            let mut cmd = net_git_command(&guard, method);
            cmd.args(["credential", "fill"])
                .current_dir(dir.path())
                .env("PATH", &path)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());
            let mut child = cmd.spawn().unwrap();
            child
                .stdin
                .take()
                .unwrap()
                .write_all(b"protocol=https\nhost=example.invalid\n\n")
                .unwrap();
            String::from_utf8_lossy(&child.wait_with_output().unwrap().stdout).into_owned()
        };
        assert!(fill(Some("gh")).contains("password=synthetic-test-token"));
        assert!(!fill(None).contains("synthetic-test-token"));
    }

    /// nw-832: the batched object fetch is built by the same command path as
    /// `fetch_branch`, so it carries the `[git] credential_method` helper,
    /// the isolation env, and the object operands - and never a second
    /// hand-built git invocation.
    #[test]
    fn fetch_objects_uses_the_credentialed_fetch_command_nw_832() {
        let env_of = |cmd: &Command| -> Vec<String> {
            cmd.get_envs()
                .filter(|(k, _)| k.to_string_lossy().starts_with("GIT_CONFIG_VALUE_"))
                .filter_map(|(_, v)| v.map(|v| v.to_string_lossy().into_owned()))
                .collect()
        };
        let clone = |method: Option<&str>| BareClone {
            path: PathBuf::from("/nonexistent/repo.git"),
            url: "file:///nonexistent/src".to_string(),
            credential_method: method.map(str::to_string),
        };
        let oids = vec!["a".repeat(40), "b".repeat(40)];

        let gh = clone(Some("gh"));
        let cmd = gh.fetch_command(fetch_objects_operands(&oids)).unwrap();
        assert!(
            env_of(&cmd).contains(&"!gh auth git-credential".to_string()),
            "the gh helper must reach the object fetch: {:?}",
            env_of(&cmd)
        );
        let args: Vec<String> = cmd
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        let dash = args.iter().position(|a| a == "--").unwrap();
        assert_eq!(&args[dash + 1..], oids.as_slice());
        assert!(args.contains(&"--filter=blob:none".to_string()));
        assert!(args.contains(&"fetch".to_string()) && args.contains(&"origin".to_string()));

        // Same helper table as fetch_branch for the same method, and none
        // without one.
        let branch_cmd = gh.fetch_command(fetch_operands(None)).unwrap();
        assert_eq!(env_of(&branch_cmd), env_of(&cmd));
        let plain = clone(None)
            .fetch_command(fetch_objects_operands(&oids))
            .unwrap();
        assert!(!env_of(&plain).contains(&"!gh auth git-credential".to_string()));
    }

    /// nw-828: the workspace's method reaches every `BareClone` it hands out.
    #[test]
    fn workspace_credential_method_propagates_to_clones_nw_828() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("src");
        std::fs::create_dir_all(&src).unwrap();
        create_source_repo(&src, &[("a.txt", "a")]);
        let ws = BareCloneWorkspace::new(&tmp.path().join("workspace"))
            .unwrap()
            .with_credential_method(Some("gh".to_string()));
        let url = format!("file://{}", src.display());
        let clone = ws.ensure_clone(&url).unwrap();
        assert_eq!(clone.credential_method.as_deref(), Some("gh"));
        let again = ws.ensure_clone(&url).unwrap();
        assert_eq!(again.credential_method.as_deref(), Some("gh"));
        assert!(
            ws.list_clones()
                .unwrap()
                .iter()
                .all(|c| c.credential_method.as_deref() == Some("gh"))
        );
    }

    /// nw-828: an auth failure names `credential_method` as the remedy; other
    /// errors are left alone.
    #[test]
    fn auth_failures_name_credential_method_nw_828() {
        let hinted = with_credential_hint(
            "fatal: could not read Username for 'https://github.com': terminal prompts disabled",
            None,
        );
        assert!(hinted.contains("credential_method"), "{hinted}");
        assert!(hinted.contains("unset"));
        assert_eq!(
            with_credential_hint("fatal: repository not found", Some("gh")),
            "fatal: repository not found"
        );
    }

    /// nw-827: `[workspace] path` wins; the db-dir fallback applies otherwise.
    #[test]
    fn bare_clone_root_honors_workspace_path_nw_827() {
        let db = Path::new("/data/nw/brain.lbug");
        assert_eq!(
            bare_clone_root(db, Some("/mnt/big/workspaces")),
            PathBuf::from("/mnt/big/workspaces")
        );
        assert_eq!(
            bare_clone_root(db, None),
            PathBuf::from("/data/nw/workspace")
        );
        assert_eq!(
            bare_clone_root(db, Some("  ")),
            PathBuf::from("/data/nw/workspace")
        );
        assert_eq!(
            bare_clone_root(db, Some("clones")),
            PathBuf::from("/data/nw/clones")
        );
    }

    /// nw-827: `~` in `[workspace] path` expands (documented config form) and
    /// never becomes a literal `~` directory under the db dir.
    #[test]
    fn bare_clone_root_expands_tilde_nw_827() {
        let Some(home) = dirs::home_dir() else { return };
        let db = Path::new("/data/nw/brain.lbug");
        assert_eq!(bare_clone_root(db, Some("~/x/y")), home.join("x/y"));
        assert_eq!(bare_clone_root(db, Some("~")), home);
        for p in ["~/x", "~"] {
            let root = bare_clone_root(db, Some(p));
            assert!(root.components().all(|c| c.as_os_str() != "~"), "{root:?}");
            assert!(!root.starts_with("/data/nw"));
        }
    }

    /// Operands that follow `--` can never be parsed as options.
    #[test]
    fn ls_remote_operands_end_options_before_operands() {
        assert_eq!(LS_REMOTE_HEAD_OPERANDS[1], "--");
        assert_eq!(LS_REMOTE_HEAD_OPERANDS[0], "ls-remote");
    }

    /// nw-827: a registered root is what db-path-only consumers see.
    #[test]
    fn registered_clone_root_is_effective_nw_827() {
        let db = Path::new("/data/reg-test/brain.lbug");
        assert_eq!(
            effective_clone_root(db),
            PathBuf::from("/data/reg-test/workspace")
        );
        register_clone_root(db, PathBuf::from("/mnt/custom"));
        assert_eq!(effective_clone_root(db), PathBuf::from("/mnt/custom"));
    }
}
