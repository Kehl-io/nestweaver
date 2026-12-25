use anyhow::{Context, Result};
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::lifecycle::{self, GC_DATABASE_LOCATION_UNAVAILABLE_REASON, GcDatabasePresence};

/// Directory holding per-instance launch agents (`~/Library/LaunchAgents`).
fn launchd_agents_dir() -> PathBuf {
    dirs::home_dir()
        .unwrap_or_else(|| PathBuf::from("/tmp"))
        .join("Library")
        .join("LaunchAgents")
}

/// Re-exported so this module's callers (and `main.rs`) keep a stable path.
/// The predicate itself lives in `lifecycle` because it is not
/// launchd-specific and this module is macOS-gated.
pub use crate::lifecycle::is_temp_db_path;

/// Escape a dynamic value for use as XML character data in a plist `<string>`.
fn xml_escape(value: &str) -> String {
    let mut escaped = String::with_capacity(value.len());
    for character in value.chars() {
        match character {
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            '"' => escaped.push_str("&quot;"),
            '\'' => escaped.push_str("&apos;"),
            _ => escaped.push(character),
        }
    }
    escaped
}

/// Decode the XML entities emitted by [`xml_escape`].
///
/// `&amp;` is decoded last so an original literal such as `&lt;` survives one
/// round trip as `&lt;` instead of being decoded twice into `<`.
fn xml_unescape(value: &str) -> String {
    value
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&amp;", "&")
}

/// Extract the `--db <path>` value from a nestweaver launchd plist's
/// ProgramArguments. Returns `None` if not present.
pub fn parse_db_path_from_plist(content: &str) -> Option<PathBuf> {
    let mut strings: Vec<&str> = Vec::new();
    let mut rest = content;
    while let Some(start) = rest.find("<string>") {
        let after = &rest[start + "<string>".len()..];
        match after.find("</string>") {
            Some(end) => {
                strings.push(&after[..end]);
                rest = &after[end..];
            }
            None => break,
        }
    }
    let pos = strings.iter().position(|s| *s == "--db")?;
    strings.get(pos + 1).map(|s| PathBuf::from(xml_unescape(s)))
}

/// The program a nestweaver launch agent runs: the first `<string>` of its
/// `ProgramArguments`.
pub fn parse_program_from_plist(content: &str) -> Option<PathBuf> {
    let after_key = content.split_once("<key>ProgramArguments</key>")?.1;
    let after_open = after_key.split_once("<string>")?.1;
    let (program, _) = after_open.split_once("</string>")?;
    Some(PathBuf::from(xml_unescape(program)))
}

/// The value after `flag` in a nestweaver launch agent's `ProgramArguments`.
pub fn parse_flag_from_plist(content: &str, flag: &str) -> Option<String> {
    let mut strings = Vec::new();
    let mut rest = content.split_once("<key>ProgramArguments</key>")?.1;
    while let Some((_, after)) = rest.split_once("<string>") {
        let (value, tail) = after.split_once("</string>")?;
        strings.push(xml_unescape(value));
        rest = tail;
    }
    let position = strings.iter().position(|value| value == flag)?;
    strings.get(position + 1).cloned()
}

/// The value of one `EnvironmentVariables` entry in a launch agent plist.
fn parse_env_value_from_plist(content: &str, key: &str) -> Option<String> {
    let env = content.split_once("<key>EnvironmentVariables</key>")?.1;
    let env = env.split_once("</dict>")?.0;
    let after = env.split_once(&format!("<key>{key}</key>"))?.1;
    let after = after.split_once("<string>")?.1;
    let value = after.split_once("</string>")?.0;
    Some(xml_unescape(value))
}

/// What an explicit `daemon start` is about to change in an existing launch
/// agent, one line per changed field (nw-729). Rewriting is that command's
/// job, but it should never be silent.
pub fn describe_agent_change(old: &str, new: &str) -> Vec<String> {
    let program = |plist: &str| parse_program_from_plist(plist).map(|p| p.display().to_string());
    let fields = [
        ("program", program(old), program(new)),
        (
            "--db",
            parse_flag_from_plist(old, "--db"),
            parse_flag_from_plist(new, "--db"),
        ),
        (
            "--config",
            parse_flag_from_plist(old, "--config"),
            parse_flag_from_plist(new, "--config"),
        ),
    ];
    // The baked index environment (nw-1024): a reinstall that adds, changes or
    // drops a value must be visible, not silent.
    let env = |plist: &str, key: &str| parse_env_value_from_plist(plist, key);
    let env_fields = [
        "NESTWEAVER_INDEX_CPU_PERCENT",
        "NESTWEAVER_INDEX_TIMEOUT_SECS",
    ]
    .map(|key| (key, env(old, key), env(new, key)));
    fields
        .into_iter()
        .chain(env_fields)
        .filter(|(_, before, after)| before != after)
        .map(|(name, before, after)| {
            let show = |value: Option<String>| value.unwrap_or_else(|| "(none)".to_string());
            format!("{name}: {} -> {}", show(before), show(after))
        })
        .collect()
}

/// Start `instance_id`'s existing launch agent exactly as written: register
/// it if launchd has not, then kickstart it. Never writes or boots out the
/// plist — the client-autostart path (nw-729), where rewriting is not the
/// caller's to do.
pub fn start_existing(instance_id: &str) -> Result<()> {
    let plist_path = lifecycle::launchd_plist_path(instance_id);
    let label = lifecycle::launchd_label(instance_id);
    let uid = unsafe { libc::getuid() };
    anyhow::ensure!(
        plist_path.exists(),
        "no launch agent to start at {}",
        plist_path.display()
    );
    let _ = Command::new("launchctl")
        .args(["enable", &format!("gui/{uid}/{label}")])
        .output();
    if !is_running(instance_id) {
        let output = Command::new("launchctl")
            .args([
                "bootstrap",
                &format!("gui/{uid}"),
                &plist_path.to_string_lossy(),
            ])
            .output()
            .context("failed to run launchctl bootstrap")?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            if !stderr.contains("already loaded") && !stderr.contains("already bootstrapped") {
                anyhow::bail!(
                    "{}",
                    lifecycle::launchd_bootstrap_failure(&stderr, &format!("gui/{uid}/{label}"))
                );
            }
        }
    }
    let kick = Command::new("launchctl")
        .args(["kickstart", &format!("gui/{uid}/{label}")])
        .output()
        .context("failed to run launchctl kickstart")?;
    anyhow::ensure!(
        kick.status.success(),
        "launchctl kickstart failed: {}",
        String::from_utf8_lossy(&kick.stderr)
    );
    Ok(())
}

/// What `instance_id`'s launch agent runs, as far as its plist says.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AgentProgram {
    /// No plist: there is no agent.
    Absent,
    /// A plist exists but its program cannot be read from it.
    Unreadable,
    /// The agent runs this program.
    Program(PathBuf),
}

/// The program `instance_id`'s launch agent runs. "No agent" and "an agent
/// whose plist cannot be read" are different answers (nw-729): only the first
/// leaves a client free to create one.
pub fn agent_program(instance_id: &str) -> AgentProgram {
    let path = lifecycle::launchd_plist_path(instance_id);
    match std::fs::read_to_string(&path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => AgentProgram::Absent,
        Err(_) => AgentProgram::Unreadable,
        Ok(content) => parse_program_from_plist(&content)
            .map_or(AgentProgram::Unreadable, AgentProgram::Program),
    }
}

/// Result of a [`gc_orphaned_agents`] pass.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct GcReport {
    /// Labels whose plist was booted out and deleted.
    pub removed: Vec<String>,
    /// Labels kept (their `--db` path still exists on a real, non-temp path).
    pub kept: Vec<String>,
    /// Labels SPARED despite a missing `--db`: a live daemon still holds the
    /// pidfile flock (e.g. the DB volume is transiently unmounted), so reaping
    /// would kill a healthy daemon and delete its plist.
    pub spared: Vec<String>,
    /// Labels whose database location could not be verified, for instance
    /// when the parent directory is missing. Also counted in `spared`.
    pub spared_database_location_unavailable: Vec<String>,
    /// Labels whose plist could not be read (at planning, or when re-read just
    /// before the bootout). The re-check fails toward not acting: these agents
    /// are left alone.
    pub unreadable: Vec<String>,
}

/// What to do with a launch agent, from the facts about its `--db`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GcVerdict {
    Reap,
    Keep,
    Spare,
    SpareDatabaseUnavailable,
    /// The plist could not be read, so nothing is known; leave the agent alone.
    Unreadable,
}

/// Keep agents for unavailable database locations so they can restart when the
/// volume returns. When a database is missing from a reachable directory, reap
/// only if no daemon holds the pidfile flock. A crash-looper dies at DB-open
/// before taking that lock. Temp/unparseable DBs remain eligible for reaping.
/// Errors checking liveness resolve to `daemon_live = true` upstream.
/// The verdict plus the sentence the sweep reports for it: one decision
/// function feeds the dry-run preview and the real run, so they cannot word
/// (or reach) different answers.
///
/// `daemon_live` is `None` when liveness was not probed (a dry run takes no
/// lock): only the database-gone, non-temp branch depends on it.
fn gc_verdict_with_reason(
    db_parsed: bool,
    is_temp: bool,
    database: GcDatabasePresence,
    daemon_live: Option<bool>,
) -> (GcVerdict, &'static str) {
    if !db_parsed {
        return (GcVerdict::Reap, "plist names no --db path");
    }
    if is_temp {
        return (GcVerdict::Reap, "database is under a temp directory");
    }
    match database {
        GcDatabasePresence::Present => return (GcVerdict::Keep, "database still present"),
        GcDatabasePresence::LocationUnavailable => {
            return (
                GcVerdict::SpareDatabaseUnavailable,
                GC_DATABASE_LOCATION_UNAVAILABLE_REASON,
            );
        }
        GcDatabasePresence::Missing => {}
    }
    match daemon_live {
        Some(true) => (
            GcVerdict::Spare,
            "database path missing, but a live daemon holds the pidfile lock",
        ),
        Some(false) => (
            GcVerdict::Reap,
            "database gone and no live daemon holds the pidfile lock",
        ),
        None => (GcVerdict::Reap, LIVENESS_NOT_PROBED_REASON),
    }
}

/// The reason for a reap that depends on a liveness probe a dry run did not
/// make.
const LIVENESS_NOT_PROBED_REASON: &str = "database gone; pidfile lock not probed by a dry run, \
the real run spares the agent if a live daemon holds it";

/// Is a live daemon holding the pidfile flock for `label`'s instance? The daemon
/// opens the DB *before* it takes the pidfile `flock(LOCK_EX)` and holds it for
/// its whole lifetime, so a held lock means a healthy daemon while a crash-looper
/// (which dies at DB-open) never acquires it. The pidfile lives off the DB
/// volume, so this is probeable even while that volume is unmounted. Fails toward
/// `true` (spare) on any error we can't interpret.
fn agent_daemon_is_live(label: &str) -> bool {
    let Some(instance_id) = label.strip_prefix("io.kehl.nestweaver.") else {
        return false;
    };
    lifecycle::pidfile_candidates(instance_id)
        .iter()
        .any(|pidfile| lifecycle::pidfile_lock_held_at(pidfile))
}

/// The instance id in a per-instance daemon agent label, or `None` when
/// `label` is not one.
///
/// `lifecycle::launchd_label` is the only writer of these labels and an
/// instance id is exactly eight lowercase hex digits (both the SHA-256 form and
/// the legacy one). The prefix alone is not ownership: installs hang other
/// agents off the same reverse-DNS name, and nw-781 deleted two of them — a
/// login item and a running `brain watch`.
fn daemon_agent_instance_id(label: &str) -> Option<&str> {
    let id = label.strip_prefix("io.kehl.nestweaver.")?;
    (id.len() == 8 && id.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))).then_some(id)
}

/// Decide one launch agent's fate from its label and plist text, or `None`
/// when the agent is not a per-instance daemon agent and gc must not look at it.
fn agent_gc_verdict(
    label: &str,
    plist: &str,
    daemon_is_live: impl Fn(&str) -> Option<bool>,
) -> Option<GcVerdict> {
    agent_gc_decision(label, plist, daemon_is_live).map(|(verdict, _)| verdict)
}

/// [`agent_gc_verdict`] with the reason. The single decision function behind
/// both the plan and the revalidation done at apply time.
fn agent_gc_decision(
    label: &str,
    plist: &str,
    daemon_is_live: impl Fn(&str) -> Option<bool>,
) -> Option<(GcVerdict, &'static str)> {
    daemon_agent_instance_id(label)?;
    let db = parse_db_path_from_plist(plist);
    let is_temp = db
        .as_deref()
        .is_some_and(lifecycle::is_recorded_temp_db_path);
    let database = db
        .as_deref()
        .filter(|_| !is_temp)
        .map_or(GcDatabasePresence::Missing, lifecycle::gc_database_presence);
    // Only probe liveness when it actually decides the outcome (an absent
    // non-temp DB with reachable parent).
    let daemon_live = if db.is_some() && !is_temp && database == GcDatabasePresence::Missing {
        daemon_is_live(label)
    } else {
        Some(false)
    };
    Some(gc_verdict_with_reason(
        db.is_some(),
        is_temp,
        database,
        daemon_live,
    ))
}

/// Remove orphaned nestweaver launch agents. Only per-instance daemon agents
/// (`io.kehl.nestweaver.<instance id>`) are considered at all. One is reaped
/// when its `--db` path is under a temp dir, is unparseable, or is gone AND no
/// live daemon holds its pidfile flock. Agents whose DB is present — a file, or
/// a publication `CURRENT` beside a logical anchor — are kept; agents whose DB
/// is missing while the daemon is live or its location is unavailable are spared.
pub fn gc_orphaned_agents() -> Result<GcReport> {
    gc_orphaned_agents_for(None)
}

/// One launch agent the sweep looked at, with what it would do and why.
/// Fields are private; a plan can only come from [`plan_orphaned_agents_in`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentGcEntry {
    label: String,
    verdict: GcVerdict,
    reason: String,
    liveness_checked_at_apply: bool,
}

impl AgentGcEntry {
    /// The verb `daemon gc --dry-run` prints for this agent. Lives here, not
    /// in the macOS-gated printer, so it is tested on every platform.
    pub fn dry_run_verb(&self) -> &'static str {
        match self.verdict {
            GcVerdict::Reap if self.liveness_checked_at_apply => "would remove unless live",
            GcVerdict::Reap => "would remove",
            GcVerdict::Keep => "keep",
            GcVerdict::Spare | GcVerdict::SpareDatabaseUnavailable => "spare",
            GcVerdict::Unreadable => "leave alone",
        }
    }

    pub fn label(&self) -> &str {
        &self.label
    }
    pub fn verdict(&self) -> GcVerdict {
        self.verdict
    }
    pub fn reason(&self) -> &str {
        &self.reason
    }
    /// True when the planned reap still depends on a pidfile lock that only
    /// the real run probes.
    pub fn liveness_checked_at_apply(&self) -> bool {
        self.liveness_checked_at_apply
    }
}

/// What a sweep would do to the launch agents, decided without doing any of
/// it and without taking any lock. [`apply_agent_gc_plan`] executes it;
/// `daemon gc --dry-run` only prints it, so the preview and the real run share
/// one decision. Apply derives each plist path from the stored directory and
/// the label, and re-judges every planned reap from a fresh read.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct AgentGcPlan {
    dir: PathBuf,
    entries: Vec<AgentGcEntry>,
}

impl AgentGcPlan {
    pub fn entries(&self) -> &[AgentGcEntry] {
        &self.entries
    }

    /// The report a run would produce if nothing changed between planning and
    /// applying.
    pub fn predicted_report(&self) -> GcReport {
        let mut report = GcReport::default();
        for entry in &self.entries {
            record_agent_gc_verdict(&mut report, entry.label.clone(), entry.verdict);
        }
        report
    }
}

fn record_agent_gc_verdict(report: &mut GcReport, label: String, verdict: GcVerdict) {
    match verdict {
        GcVerdict::Reap => report.removed.push(label),
        GcVerdict::Keep => report.kept.push(label),
        GcVerdict::Spare => report.spared.push(label),
        GcVerdict::SpareDatabaseUnavailable => {
            report
                .spared_database_location_unavailable
                .push(label.clone());
            report.spared.push(label);
        }
        GcVerdict::Unreadable => report.unreadable.push(label),
    }
}

/// Largest plist gc will read.
const AGENT_PLIST_MAX_BYTES: u64 = 1024 * 1024;

/// Read a launch-agent plist without following a symlink or blocking on a
/// special file: a regular file of at most 1 MiB, valid UTF-8.
fn read_agent_plist(path: &Path) -> std::io::Result<String> {
    use std::io::Read;
    use std::os::unix::fs::OpenOptionsExt;
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    if !file.metadata()?.is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "plist is not a regular file",
        ));
    }
    let mut raw = Vec::new();
    file.take(AGENT_PLIST_MAX_BYTES + 1).read_to_end(&mut raw)?;
    if raw.len() as u64 > AGENT_PLIST_MAX_BYTES {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "plist is too large",
        ));
    }
    String::from_utf8(raw)
        .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))
}

/// Decide the fate of every launch agent in `dir` (optionally only
/// `only_instance`'s) without changing anything and without taking any lock:
/// plists are read, and liveness is never probed. A reap that depends on
/// liveness is flagged, with the PID the instance's pidfile records (from
/// `pidfile_for`) printed as a hint only.
pub fn plan_orphaned_agents_in(
    dir: &Path,
    only_instance: Option<&str>,
    pidfile_for: impl Fn(&str) -> PathBuf,
) -> AgentGcPlan {
    let mut plan = AgentGcPlan {
        dir: dir.to_path_buf(),
        entries: Vec::new(),
    };
    let Ok(entries) = std::fs::read_dir(dir) else {
        return plan;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(fname) = path.file_name().and_then(|f| f.to_str()) else {
            continue;
        };
        let Some(label) = fname.strip_suffix(".plist") else {
            continue;
        };
        if let Some(want) = only_instance {
            let label_id = label.strip_prefix("io.kehl.nestweaver.");
            if label_id != Some(want) {
                continue;
            }
        }

        // Decide ownership from the label before reading anything: other
        // agents in this directory are not ours to open.
        let Some(instance_id) = daemon_agent_instance_id(label) else {
            continue;
        };
        let content = match read_agent_plist(&path) {
            Ok(content) => content,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(_) => {
                plan.entries.push(AgentGcEntry {
                    label: label.to_string(),
                    verdict: GcVerdict::Unreadable,
                    reason: "plist could not be read; left alone".to_string(),
                    liveness_checked_at_apply: false,
                });
                continue;
            }
        };
        let Some((verdict, reason)) = agent_gc_decision(label, &content, |_| None) else {
            continue;
        };
        let liveness_checked_at_apply = reason == LIVENESS_NOT_PROBED_REASON;
        let mut reason = reason.to_string();
        if liveness_checked_at_apply {
            let recorded = lifecycle::recorded_pid_status(&pidfile_for(instance_id));
            reason.push_str("; ");
            reason.push_str(&recorded.describe());
        }
        plan.entries.push(AgentGcEntry {
            label: label.to_string(),
            verdict,
            reason,
            liveness_checked_at_apply,
        });
    }
    plan.entries.sort_by(|a, b| a.label.cmp(&b.label));
    plan
}

/// Plan the sweep over `~/Library/LaunchAgents`, optionally limited to one
/// database instance.
pub fn plan_orphaned_agents_for(only_db: Option<&Path>) -> AgentGcPlan {
    let only_instance = only_db.map(lifecycle::instance_id_from_db_path);
    plan_orphaned_agents_in(&launchd_agents_dir(), only_instance.as_deref(), |id| {
        lifecycle::pidfile_candidates(id)
            .into_iter()
            .find(|path| path.exists())
            .unwrap_or_else(|| lifecycle::pidfile_path(id))
    })
}

/// Execute `plan`. Every agent the plan would reap is judged again from a
/// fresh read of its plist and a fresh liveness probe immediately before it is
/// booted out, so a daemon that came alive since planning is spared rather
/// than killed. A plist that can no longer be read is left alone. `bootout` is
/// the only side effect besides deleting the plist.
pub fn apply_agent_gc_plan_with(
    plan: &AgentGcPlan,
    daemon_is_live: impl Fn(&str) -> bool,
    mut bootout: impl FnMut(&str),
) -> GcReport {
    let mut report = GcReport::default();
    for entry in &plan.entries {
        let label = entry.label.clone();
        // The path is derived, never stored: only a per-instance daemon label
        // names a file this sweep may touch.
        if daemon_agent_instance_id(&entry.label).is_none() {
            continue;
        }
        let plist = plan.dir.join(format!("{}.plist", entry.label));
        let verdict = match entry.verdict {
            GcVerdict::Reap => {
                let Ok(content) = read_agent_plist(&plist) else {
                    report.unreadable.push(label);
                    continue;
                };
                match agent_gc_verdict(&entry.label, &content, |l| Some(daemon_is_live(l))) {
                    Some(verdict) => verdict,
                    None => continue,
                }
            }
            planned => planned,
        };
        if verdict == GcVerdict::Reap {
            bootout(&entry.label);
            let _ = std::fs::remove_file(&plist);
        }
        record_agent_gc_verdict(&mut report, label, verdict);
    }
    report
}

/// [`apply_agent_gc_plan_with`] against the real `launchctl`.
pub fn apply_agent_gc_plan(plan: &AgentGcPlan) -> GcReport {
    let uid = unsafe { libc::getuid() };
    apply_agent_gc_plan_with(plan, agent_daemon_is_live, |label| {
        let _ = Command::new("launchctl")
            .args(["bootout", &format!("gui/{uid}/{label}")])
            .output();
    })
}

/// Sweep orphaned launch agents, optionally limited to one database instance.
pub fn gc_orphaned_agents_for(only_db: Option<&std::path::Path>) -> Result<GcReport> {
    Ok(apply_agent_gc_plan(&plan_orphaned_agents_for(only_db)))
}

pub fn generate_plist(
    instance_id: &str,
    binary_path: &Path,
    db_path: &Path,
    log_path: &Path,
    index_cpu_percent: Option<&str>,
) -> String {
    generate_plist_with_config(
        instance_id,
        binary_path,
        db_path,
        log_path,
        index_cpu_percent,
        None,
        false,
    )
}

/// Buffer added to the drain ceiling to derive the plist's `ExitTimeOut`.
///
/// DELIBERATELY LARGER than the CLI's `STOP_GRACE_BUFFER_SECS` (30), and the
/// gap is load-bearing rather than cosmetic. Both are derived from the same
/// drain ceiling, so making them equal made the two deadlines land at the same
/// instant: `daemon stop` would give up watching at ceiling+30 and print "it is
/// still running and still serving reads" about a process launchd had SIGKILLed
/// at ceiling+30. Keeping launchd's deadline strictly later means the CLI's
/// report is about a process that is still alive whenever launchd is the
/// supervisor.
///
/// It does not make the drain safe under launchd — a write still running at
/// `ExitTimeOut` is still SIGKILLed. It makes the CLI stop lying about it.
const LAUNCHD_EXIT_TIMEOUT_BUFFER_SECS: u64 = 60;

/// Render a per-instance launch agent, optionally forwarding an absolute
/// instance configuration path to the foreground `daemon run` process.
///
/// `start_at_login` emits `RunAtLoad`. Without it launchd *registers* the agent
/// at login but never starts it — `install_and_start` compensates with an
/// explicit `kickstart`, which covers install time but not reboot.
pub fn generate_plist_with_config(
    instance_id: &str,
    binary_path: &Path,
    db_path: &Path,
    log_path: &Path,
    index_cpu_percent: Option<&str>,
    config_path: Option<&Path>,
    start_at_login: bool,
) -> String {
    generate_plist_with_env(
        instance_id,
        binary_path,
        db_path,
        log_path,
        BakedEnv {
            index_cpu_percent,
            index_timeout_secs: None,
        },
        config_path,
        start_at_login,
    )
}

/// Values read from the installing shell's environment and baked into the
/// plist, because launchd gives the daemon no shell environment. Each is baked
/// only when set and valid, so a machine that never sets one keeps a
/// byte-identical plist.
#[derive(Debug, Clone, Copy, Default)]
pub struct BakedEnv<'a> {
    /// `NESTWEAVER_INDEX_CPU_PERCENT`; the caller has validated it as numeric.
    pub index_cpu_percent: Option<&'a str>,
    /// `NESTWEAVER_INDEX_TIMEOUT_SECS` as the installer saw it. Validated here:
    /// only a positive integer is baked, matching what the daemon accepts.
    pub index_timeout_secs: Option<&'a str>,
}

/// [`generate_plist_with_config`] with the baked environment as one value
/// (nw-1024) instead of one positional parameter per variable.
pub fn generate_plist_with_env(
    instance_id: &str,
    binary_path: &Path,
    db_path: &Path,
    log_path: &Path,
    baked: BakedEnv<'_>,
    config_path: Option<&Path>,
    start_at_login: bool,
) -> String {
    // The ceiling is read from the environment exactly once, here, and passed
    // down explicitly. Keeping the read out of the renderer is what lets the
    // ceiling/ExitTimeOut/baked-env relationship be tested without a test
    // mutating process-wide env — which would race the other plist tests under
    // cargo's parallel execution.
    render_plist(
        instance_id,
        binary_path,
        db_path,
        log_path,
        baked,
        config_path,
        start_at_login,
        nestweaver_schema::drain_ceiling_from_env(),
        std::env::var("NESTWEAVER_DRAIN_TIMEOUT_SECS").is_ok(),
    )
}

/// Pure renderer. `drain_ceiling` and `ceiling_was_overridden` are supplied by
/// the caller rather than read here — see `generate_plist_with_config`.
#[allow(clippy::too_many_arguments)]
fn render_plist(
    instance_id: &str,
    binary_path: &Path,
    db_path: &Path,
    log_path: &Path,
    baked: BakedEnv<'_>,
    config_path: Option<&Path>,
    start_at_login: bool,
    drain_ceiling: u64,
    ceiling_was_overridden: bool,
) -> String {
    let label = xml_escape(&lifecycle::launchd_label(instance_id));
    let binary = xml_escape(&binary_path.display().to_string());
    let db = xml_escape(&db_path.display().to_string());
    let log = xml_escape(&log_path.display().to_string());
    let config_args = config_path
        .map(|path| {
            let path = xml_escape(&path.display().to_string());
            format!("        <string>--config</string>\n        <string>{path}</string>\n")
        })
        .unwrap_or_default();

    // How long launchd waits after SIGTERM before SIGKILLing us. See
    // `LAUNCHD_EXIT_TIMEOUT_BUFFER_SECS` for why the buffer is larger than the
    // CLI's.
    //
    // This key was previously ABSENT, so launchd applied its 20-second default
    // — a hard SIGKILL 20s into a drain that routinely runs for minutes. That
    // is the nw-126 crash (a SIGKILLed daemon left a stale WAL that made a live
    // database look absent) on a 20-second fuse, and it fired regardless of
    // what the daemon or `daemon stop` did, because it is launchd's timer and
    // not ours.
    //
    // This does NOT make the drain guarantee absolute under launchd: a write
    // still running at `exit_timeout` is still SIGKILLed, by launchd, outside
    // our control. It moves the deadline from "20s, always fires" to a bound
    // derived from the ceiling the operator already reasons about. launchd does
    // treat `0` as infinity, but a job that can refuse to die forever is a
    // wedged logout and a worse failure than a bounded one, so it is not used.
    let exit_timeout = drain_ceiling.saturating_add(LAUNCHD_EXIT_TIMEOUT_BUFFER_SECS);

    // launchd jobs don't inherit the invoking shell's environment, so anything
    // the daemon needs at runtime has to be baked in here.
    //
    // NESTWEAVER_DRAIN_TIMEOUT_SECS is baked in for a specific reason:
    // `exit_timeout` above is computed from the ceiling as seen by THIS
    // process — the CLI running `daemon start`. Without baking it, the daemon
    // launchd starts would not inherit it and would run the 660s default while
    // the plist carried a deadline derived from whatever the installing shell
    // happened to export. `NESTWEAVER_DRAIN_TIMEOUT_SECS=60 nestweaver daemon
    // start` produced ExitTimeOut=120 against a daemon draining to 660s — a
    // supervisor deadline SHORTER than the drain it is supposed to outlast,
    // which is the original 20s bug in a new disguise. Baking it makes the
    // plist internally consistent: the daemon and its `ExitTimeOut` read the
    // same number.
    //
    // Baked ONLY when the var is actually set. When it is unset both this
    // process and the daemon fall back to the same compiled default, so the
    // plist stays byte-identical to the pre-`ExitTimeOut` output for the
    // machines that never set it — the property `plist_omits_environment_...`
    // guards. There is no divergence to fix in that case; the divergence only
    // exists when someone exported a value that the daemon would not inherit.
    let mut env_entries: Vec<(&str, String)> = Vec::new();
    if ceiling_was_overridden {
        env_entries.push(("NESTWEAVER_DRAIN_TIMEOUT_SECS", drain_ceiling.to_string()));
    }
    // Index CPU-throttle knob, baked when it was set (and validated) at install
    // time. Value is validated numeric by the caller.
    if let Some(v) = baked.index_cpu_percent {
        env_entries.push(("NESTWEAVER_INDEX_CPU_PERCENT", xml_escape(v.trim())));
    }
    // nw-1024: the explicit index timeout. The daemon ignores zero and
    // non-numeric values, so only a positive integer is worth baking; the
    // parsed number is what gets written, which also keeps the value free of
    // anything that needs XML escaping.
    if let Some(secs) = baked
        .index_timeout_secs
        .and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|secs| *secs > 0)
    {
        env_entries.push(("NESTWEAVER_INDEX_TIMEOUT_SECS", secs.to_string()));
    }
    let env_block = if env_entries.is_empty() {
        String::new()
    } else {
        let entries = env_entries
            .iter()
            .map(|(k, v)| format!("        <key>{k}</key>\n        <string>{v}</string>\n"))
            .collect::<String>();
        format!("    <key>EnvironmentVariables</key>\n    <dict>\n{entries}    </dict>\n")
    };

    // Opt-in. Omitted entirely rather than emitted as `<false/>` so a plist
    // from a machine that never opted in is byte-identical to the old output.
    let run_at_load = if start_at_login {
        "    <key>RunAtLoad</key>\n    <true/>\n"
    } else {
        ""
    };

    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>{label}</string>
    <key>ProgramArguments</key>
    <array>
        <string>{binary}</string>
        <string>daemon</string>
        <string>--db</string>
        <string>{db}</string>
        <string>run</string>
{config_args}
    </array>
    <key>StandardOutPath</key>
    <string>{log}</string>
    <key>StandardErrorPath</key>
    <string>{log}</string>
    <key>KeepAlive</key>
    <dict>
        <key>Crashed</key>
        <true/>
    </dict>
    <key>ThrottleInterval</key>
    <integer>10</integer>
    <key>ExitTimeOut</key>
    <integer>{exit_timeout}</integer>
    <key>LowPriorityIO</key>
    <true/>
    <key>ProcessType</key>
    <string>Interactive</string>
{run_at_load}{env_block}</dict>
</plist>
"#
    )
}

pub fn install_and_start(instance_id: &str, plist_content: &str) -> Result<()> {
    let plist_path = lifecycle::launchd_plist_path(instance_id);
    let label = lifecycle::launchd_label(instance_id);
    let uid = unsafe { libc::getuid() };

    if let Some(parent) = plist_path.parent() {
        std::fs::create_dir_all(parent)?;
    }

    std::fs::write(&plist_path, plist_content)
        .with_context(|| format!("write plist: {}", plist_path.display()))?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&plist_path, std::fs::Permissions::from_mode(0o644))?;
    }

    let _ = Command::new("launchctl")
        .args(["enable", &format!("gui/{uid}/{label}")])
        .output();

    // If the label is already bootstrapped, bootout first: bootstrap of an
    // already-loaded label is a no-op, so without this an updated plist (new
    // keys, changed paths) would never take effect on existing installs.
    if is_running(instance_id) {
        let bootout = Command::new("launchctl")
            .args(["bootout", &format!("gui/{uid}/{label}")])
            .output()
            .context("failed to run launchctl bootout")?;
        if !bootout.status.success() {
            let stderr = String::from_utf8_lossy(&bootout.stderr);
            // Tolerate the job vanishing between the print probe and bootout.
            if !stderr.contains("No such process") && !stderr.contains("Could not find service") {
                anyhow::bail!("launchctl bootout failed: {stderr}");
            }
        }
    }

    let output = Command::new("launchctl")
        .args([
            "bootstrap",
            &format!("gui/{uid}"),
            &plist_path.to_string_lossy(),
        ])
        .output()
        .context("failed to run launchctl bootstrap")?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        if !stderr.contains("already loaded") && !stderr.contains("already bootstrapped") {
            anyhow::bail!(
                "{}",
                lifecycle::launchd_bootstrap_failure(&stderr, &format!("gui/{uid}/{label}"))
            );
        }
    }

    // Kickstart the agent — bootstrap only registers, doesn't start without RunAtLoad
    let kick = Command::new("launchctl")
        .args(["kickstart", &format!("gui/{uid}/{label}")])
        .output()
        .context("failed to run launchctl kickstart")?;

    if !kick.status.success() {
        let stderr = String::from_utf8_lossy(&kick.stderr);
        anyhow::bail!("launchctl kickstart failed: {stderr}");
    }

    Ok(())
}

/// Review follow-up on nw-417 (FIX 1). The bounded wait below is correctly
/// placed and correctly bounded, but its FIRST version discarded the
/// timeout outcome — `stop_and_uninstall` returned `Ok(())` whether the job
/// was confirmed gone or merely never checked again. Both call sites relied
/// on that: `daemon start`'s reinstall-over-an-incumbent path discarded the
/// `Result` outright, and `DaemonAction::Stop` set its own success flag
/// unconditionally after calling this, rather than from the confirmation.
/// That is exactly the class this whole batch exists to close: a recovery
/// command reporting success while the thing it claims to have stopped is
/// still alive, precisely when launchd is wedged — the case this function's
/// own history is about. `stop_and_uninstall` now returns `Err` when it
/// cannot confirm absence within the bound, so every caller's `?` (or an
/// explicit check) surfaces it instead of silently discarding it.
pub fn stop_and_uninstall(instance_id: &str) -> Result<()> {
    // No status client is reachable from this crate, so the default probe can
    // only tell whether the supervised socket still accepts. Callers that can
    // read the in-flight writer use `stop_and_uninstall_observed`.
    let socket = lifecycle::launchd_socket_path(instance_id);
    let mut drain_state = move || {
        if std::os::unix::net::UnixStream::connect(&socket).is_ok() {
            DrainState::Reachable {
                write_holder: String::new(),
                holder_seconds: 0,
            }
        } else {
            DrainState::Unreachable
        }
    };
    stop_and_uninstall_observed(
        instance_id,
        "nestweaver daemon --db <db> stop",
        &mut drain_state,
    )
}

/// nw-659. Longest `daemon stop` and the reinstall path wait for launchd to
/// confirm absence. A healthy daemon drains an in-flight write before it
/// exits (such writes have run for minutes), so the old fixed five seconds
/// reported an ordinary drain as a wedge.
pub const LAUNCHD_DRAIN_WAIT: std::time::Duration = std::time::Duration::from_secs(60);

/// How often the wait re-reads the daemon's status and prints a progress line.
const DRAIN_PROGRESS_INTERVAL: std::time::Duration = std::time::Duration::from_secs(5);

/// Delay between launchd absence probes.
const DRAIN_POLL_INTERVAL: std::time::Duration = std::time::Duration::from_millis(250);

/// What the daemon's status RPC said when asked. `Unreachable` covers every
/// failure to get an answer (no socket, timeout, malformed reply): it proves
/// uncertainty, not a wedge.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DrainState {
    /// The daemon answered. `write_holder` is the RPC holding the write gate
    /// (empty when none, which includes index work that bumps the indexing
    /// counter instead of taking the gate).
    Reachable {
        write_holder: String,
        holder_seconds: i64,
    },
    Unreachable,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StopOutcome {
    /// launchd confirmed the job is gone.
    Stopped,
    /// Still inside the bound; keep polling.
    KeepWaiting,
    /// Bound reached, daemon still answering status: busy or draining.
    /// `writer` is empty when it reported no write holder.
    Draining { writer: String, seconds: i64 },
    /// Bound reached and the daemon did not answer status.
    UnreachableNotAbsent,
    /// `bootout` itself failed and the job is still loaded: the daemon was
    /// never asked to stop, so neither the drain nor the wedged wording
    /// applies.
    StopRequestFailed { error: String },
}

/// Interprets a finished `launchctl bootout`. A job that was already gone
/// ("No such process", "Could not find service") counts as success, the same
/// tolerance `install_and_start` applies; anything else is the error text.
fn bootout_result(success: bool, stderr: &str) -> Result<(), String> {
    if success || stderr.contains("No such process") || stderr.contains("Could not find service") {
        return Ok(());
    }
    let text = stderr.trim();
    Err(if text.is_empty() {
        "launchctl bootout failed".to_string()
    } else {
        text.to_string()
    })
}

/// Pure decision for the stop wait. `waited` is time since `bootout`.
/// `bootout_error` is the failure `bootout` reported, if any; it only matters
/// while the job is still present.
pub fn classify_stop_outcome(
    absent: bool,
    drain: &DrainState,
    waited: std::time::Duration,
    deadline: std::time::Duration,
    bootout_error: Option<&str>,
) -> StopOutcome {
    if absent {
        return StopOutcome::Stopped;
    }
    if let Some(error) = bootout_error {
        return StopOutcome::StopRequestFailed {
            error: error.to_string(),
        };
    }
    if waited < deadline {
        return StopOutcome::KeepWaiting;
    }
    match drain {
        DrainState::Reachable {
            write_holder,
            holder_seconds,
        } => StopOutcome::Draining {
            writer: write_holder.clone(),
            seconds: *holder_seconds,
        },
        DrainState::Unreachable => StopOutcome::UnreachableNotAbsent,
    }
}

/// Names the job for messages. `rerun_hint` is the command to re-run to keep
/// waiting (it names the database, which this crate does not know).
pub struct StopTarget {
    pub label: String,
    pub launchctl_target: String,
    pub rerun_hint: String,
}

/// Side effects and clocks of the stop wait, injected so tests never sleep
/// and never touch launchd.
pub struct StopProbes<'a> {
    /// `Err` carries launchd's refusal; "already gone" is `Ok`.
    pub bootout: &'a mut dyn FnMut() -> Result<(), String>,
    pub is_present: &'a mut dyn FnMut() -> bool,
    pub drain_state: &'a mut dyn FnMut() -> DrainState,
    /// Monotonic time since an arbitrary origin.
    pub now: &'a mut dyn FnMut() -> std::time::Duration,
    pub sleep: &'a mut dyn FnMut(std::time::Duration),
    pub progress: &'a mut dyn FnMut(&str),
    /// Best-effort plist removal; runs whether or not absence was confirmed,
    /// except when launchd refused the stop request (the job is still loaded).
    pub cleanup: &'a mut dyn FnMut(),
}

fn held_phrase(writer: &str, seconds: i64) -> String {
    format!("`{writer}` has held the write gate for {}s", seconds.max(0))
}

/// Progress line for one poll.
fn progress_line(
    drain: &DrainState,
    waited: std::time::Duration,
    deadline: std::time::Duration,
) -> String {
    let clock = format!("{}s of {}s", waited.as_secs(), deadline.as_secs());
    match drain {
        DrainState::Reachable {
            write_holder,
            holder_seconds,
        } if !write_holder.is_empty() => format!(
            "Waiting for the daemon to drain: {} ({clock})",
            held_phrase(write_holder, *holder_seconds)
        ),
        DrainState::Reachable { .. } => format!(
            "Waiting for the daemon to stop: still answering status, no write holder reported ({clock})"
        ),
        DrainState::Unreachable => format!(
            "Waiting for launchd to confirm stop: the daemon is not answering status ({clock})"
        ),
    }
}

fn render_stop_failure(
    outcome: &StopOutcome,
    target: &StopTarget,
    deadline: std::time::Duration,
    last_writer: Option<(&str, i64)>,
) -> String {
    let secs = deadline.as_secs();
    let StopTarget {
        label,
        launchctl_target,
        rerun_hint,
    } = target;
    match outcome {
        StopOutcome::StopRequestFailed { error } => format!(
            "launchd refused the stop request: {error}; the daemon was not asked to stop. Check \
             `launchctl print {launchctl_target}` and retry."
        ),
        StopOutcome::Draining { writer, seconds } if !writer.is_empty() => format!(
            "still draining: {} and launchd has not confirmed {label} stopped within {secs}s of \
             `bootout`. The daemon is still answering status. Re-run `{rerun_hint}` to keep \
             waiting, or check `launchctl print {launchctl_target}`.",
            held_phrase(writer, *seconds)
        ),
        StopOutcome::Draining { .. } => format!(
            "still draining or busy: launchd has not confirmed {label} stopped within {secs}s of \
             `bootout`. The daemon is still answering status but reports no write holder (it may \
             be finishing index work). Re-run `{rerun_hint}` to keep waiting, or check \
             `launchctl print {launchctl_target}`."
        ),
        _ => {
            let seen = last_writer
                .map(|(w, s)| format!(" Last write holder seen: {}.", held_phrase(w, s)))
                .unwrap_or_default();
            format!(
                "launchd did not confirm {label} stopped within {secs}s of `bootout`, and the \
                 daemon did not answer status — it may be genuinely wedged.{seen} Do not treat it \
                 as stopped: check with `launchctl print {launchctl_target}` before retrying."
            )
        }
    }
}

/// The wait itself, over injected probes. Returns `Ok` only when `is_present`
/// reports the job gone.
pub fn stop_and_uninstall_with(
    target: &StopTarget,
    deadline: std::time::Duration,
    probes: &mut StopProbes<'_>,
) -> Result<()> {
    // Read the daemon BEFORE bootout: this is the last moment it is certain to
    // be serving, and tells the operator up front what the stop is waiting on.
    // Only when launchd still has the job: otherwise no wait follows.
    let loaded = (probes.is_present)();
    let mut drain = if loaded {
        (probes.drain_state)()
    } else {
        DrainState::Unreachable
    };
    let mut last_writer: Option<(String, i64)> = None;
    if loaded
        && let DrainState::Reachable {
            write_holder,
            holder_seconds,
        } = &drain
        && !write_holder.is_empty()
    {
        last_writer = Some((write_holder.clone(), *holder_seconds));
        (probes.progress)(&format!(
            "Daemon is busy: {}; stop will wait up to {}s for it to drain.",
            held_phrase(write_holder, *holder_seconds),
            deadline.as_secs()
        ));
    }

    let bootout_error = (probes.bootout)().err();
    let start = (probes.now)();
    let mut last_progress = std::time::Duration::ZERO;

    let outcome = loop {
        let waited = (probes.now)().saturating_sub(start);
        let absent = !(probes.is_present)();
        if absent {
            break StopOutcome::Stopped;
        }
        if waited >= deadline {
            drain = (probes.drain_state)();
        } else if waited.saturating_sub(last_progress) >= DRAIN_PROGRESS_INTERVAL {
            drain = (probes.drain_state)();
            last_progress = waited;
            (probes.progress)(&progress_line(&drain, waited, deadline));
        }
        if let DrainState::Reachable {
            write_holder,
            holder_seconds,
        } = &drain
            && !write_holder.is_empty()
        {
            last_writer = Some((write_holder.clone(), *holder_seconds));
        }
        let outcome =
            classify_stop_outcome(false, &drain, waited, deadline, bootout_error.as_deref());
        if outcome != StopOutcome::KeepWaiting {
            break outcome;
        }
        (probes.sleep)(DRAIN_POLL_INTERVAL);
    };

    // Best-effort regardless of confirmation: a stale plist left behind is
    // its own hazard (it would make a later `install_and_start` think an
    // update needs bootstrapping over a job that never existed), and removing
    // it does not itself claim the JOB is gone. The one exception is a refused
    // stop request: the job is still loaded and the daemon still running, so
    // its plist stays and the daemon returns at the next login.
    if !matches!(outcome, StopOutcome::StopRequestFailed { .. }) {
        (probes.cleanup)();
    }

    match outcome {
        StopOutcome::Stopped => Ok(()),
        other => anyhow::bail!(
            "{}",
            render_stop_failure(
                &other,
                target,
                deadline,
                last_writer.as_ref().map(|(w, s)| (w.as_str(), *s))
            )
        ),
    }
}

/// [`stop_and_uninstall`] with a caller-supplied status probe, so the root
/// binary can read the in-flight writer through the client crate (which this
/// crate cannot depend on). `rerun_hint` is the command named in the
/// "still draining" error.
pub fn stop_and_uninstall_observed(
    instance_id: &str,
    rerun_hint: &str,
    drain_state: &mut dyn FnMut() -> DrainState,
) -> Result<()> {
    let plist_path = lifecycle::launchd_plist_path(instance_id);
    let label = lifecycle::launchd_label(instance_id);
    let uid = unsafe { libc::getuid() };
    let launchctl_target = format!("gui/{uid}/{label}");
    let target = StopTarget {
        label,
        launchctl_target: launchctl_target.clone(),
        rerun_hint: rerun_hint.to_string(),
    };

    // nw-417. `bootout`'s subprocess exiting only means launchd ACCEPTED the
    // teardown request, not that the job is gone (an immediate `launchctl
    // print` returns exit 0, `state = SIGTERMed`). The wait below, in the
    // product, means every caller observes a genuinely absent job.
    let mut bootout = || match Command::new("launchctl")
        .args(["bootout", &launchctl_target])
        .output()
    {
        Ok(output) => bootout_result(
            output.status.success(),
            &String::from_utf8_lossy(&output.stderr),
        ),
        Err(error) => Err(format!("failed to run launchctl bootout: {error}")),
    };
    let mut is_present = || is_running(instance_id);
    let origin = std::time::Instant::now();
    let mut now = move || origin.elapsed();
    let mut sleep = |d: std::time::Duration| std::thread::sleep(d);
    let mut progress = |line: &str| eprintln!("{line}");
    let mut cleanup = || {
        let _ = std::fs::remove_file(&plist_path);
    };
    stop_and_uninstall_with(
        &target,
        LAUNCHD_DRAIN_WAIT,
        &mut StopProbes {
            bootout: &mut bootout,
            is_present: &mut is_present,
            drain_state,
            now: &mut now,
            sleep: &mut sleep,
            progress: &mut progress,
            cleanup: &mut cleanup,
        },
    )
}

/// Wall-clock bounded poll over an injected presence probe (nw-417). Superseded
/// in the product by [`stop_and_uninstall_with`]; kept for its tests.
///
/// A real launchd job wedged for the whole bound is not something a test can
/// safely manufacture — this repo's own shared launchd domain holds ~15-20
/// live daemons at any time, and hand-registering a stuck job to race against
/// is the wrong kind of risk for a unit test. A fake probe closure exercises
/// the identical bounded-loop logic (poll, check deadline, sleep) with zero
/// real launchd interaction and zero timing flakiness.
#[cfg(test)]
fn wait_for_absence_with_probe(
    timeout: std::time::Duration,
    mut probe: impl FnMut() -> bool,
) -> bool {
    let deadline = std::time::Instant::now() + timeout;
    loop {
        if probe() {
            return true;
        }
        if std::time::Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
}

pub fn is_running(instance_id: &str) -> bool {
    let label = lifecycle::launchd_label(instance_id);
    let uid = unsafe { libc::getuid() };

    Command::new("launchctl")
        .args(["print", &format!("gui/{uid}/{label}")])
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

/// What a loaded launchd job means for a client that may be looking at a
/// different runtime directory than the one the job bound (nw-729).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LoadedJob {
    /// `launchctl print` does not see the label. A listening socket, if any,
    /// belongs to some other supervisor.
    NotLoaded,
    /// The label is loaded and its socket accepts connections. Attach or
    /// refuse; do not bootout or rewrite the plist.
    Healthy { socket: PathBuf },
    /// The label is loaded but nothing accepts on the supervised socket.
    /// Crash recovery may bootout and reinstall.
    LoadedButUnreachable { socket: PathBuf },
}

/// Pure classifier. `loaded` is the `launchctl print` result and
/// `socket_accepts` is a successful connect to `socket`. No launchctl.
pub fn classify_loaded_job(loaded: bool, socket_accepts: bool, socket: PathBuf) -> LoadedJob {
    if !loaded {
        LoadedJob::NotLoaded
    } else if socket_accepts {
        LoadedJob::Healthy { socket }
    } else {
        LoadedJob::LoadedButUnreachable { socket }
    }
}

/// Classify the launchd job for `instance_id` by probing launchctl and the
/// socket the job actually binds ([`lifecycle::launchd_socket_path`]).
pub fn loaded_job(instance_id: &str) -> LoadedJob {
    let socket = lifecycle::launchd_socket_path(instance_id);
    let accepts = std::os::unix::net::UnixStream::connect(&socket).is_ok();
    classify_loaded_job(is_running(instance_id), accepts, socket)
}

/// Socket of a loaded job that is accepting connections, if that socket is
/// not the path the caller would compute from its own `XDG_RUNTIME_DIR`.
///
/// When the two paths match, the caller's own pidfile and socket checks are
/// the authority and this returns `None` so a same-environment `daemon start`
/// can still replace a compiled-defaults incumbent. When they differ, a
/// healthy supervised job must be attached to, never rewritten.
pub fn hidden_healthy_socket(instance_id: &str) -> Option<PathBuf> {
    let LoadedJob::Healthy { socket } = loaded_job(instance_id) else {
        return None;
    };
    if socket == lifecycle::socket_path(instance_id) {
        None
    } else {
        Some(socket)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// nw-417 FIX 1. The bound is real: a probe that never reports absence
    /// must not block past `timeout`, and the caller must be TOLD it timed
    /// out (`false`) rather than getting the same `()`-shaped nothing a
    /// success would have produced.
    #[test]
    fn wait_for_absence_with_probe_reports_false_on_timeout() {
        let calls = std::cell::Cell::new(0u32);
        let start = std::time::Instant::now();
        let result = wait_for_absence_with_probe(std::time::Duration::from_millis(150), || {
            calls.set(calls.get() + 1);
            false
        });
        assert!(!result, "a probe that never reports absence must time out");
        assert!(
            start.elapsed() < std::time::Duration::from_secs(2),
            "must never block substantially past the bound: {:?}",
            start.elapsed()
        );
        assert!(
            calls.get() >= 2,
            "must poll more than once inside the bound, not give up after the first check: {}",
            calls.get()
        );
    }

    /// The counterweight: a probe that reports absence immediately must
    /// return `true` without waiting out the bound at all — otherwise the
    /// timeout test above could pass because EVERY call takes the full
    /// timeout regardless of what the probe says.
    #[test]
    fn wait_for_absence_with_probe_returns_true_immediately_when_already_absent() {
        let start = std::time::Instant::now();
        let result = wait_for_absence_with_probe(std::time::Duration::from_secs(5), || true);
        assert!(result);
        assert!(
            start.elapsed() < std::time::Duration::from_millis(500),
            "an immediately-true probe must not wait out any part of the bound: {:?}",
            start.elapsed()
        );
    }

    /// The middle case: absence confirmed after a few false polls, well
    /// inside the bound — proves the loop actually re-polls rather than
    /// deciding on the first call alone.
    #[test]
    fn wait_for_absence_with_probe_returns_true_once_the_probe_flips() {
        let calls = std::cell::Cell::new(0u32);
        let result = wait_for_absence_with_probe(std::time::Duration::from_secs(5), || {
            calls.set(calls.get() + 1);
            calls.get() >= 3
        });
        assert!(result);
        assert_eq!(calls.get(), 3);
    }

    // ── nw-659: bounded drain wait and honest classification ──────────────

    use std::cell::{Cell, RefCell};
    use std::time::Duration;

    fn draining(writer: &str, seconds: i64) -> DrainState {
        DrainState::Reachable {
            write_holder: writer.to_string(),
            holder_seconds: seconds,
        }
    }

    #[test]
    fn classify_stop_outcome_covers_every_arm() {
        let deadline = Duration::from_secs(60);
        let past = Duration::from_secs(60);
        let within = Duration::from_secs(7);
        // Confirmed absence wins over everything else.
        assert_eq!(
            classify_stop_outcome(true, &DrainState::Unreachable, past, deadline, None),
            StopOutcome::Stopped
        );
        // Already absent stays success even when bootout complained.
        assert_eq!(
            classify_stop_outcome(
                true,
                &DrainState::Unreachable,
                within,
                deadline,
                Some("boom")
            ),
            StopOutcome::Stopped
        );
        // A refused stop request, job still loaded: its own outcome at once,
        // never the drain or wedged wording.
        assert_eq!(
            classify_stop_outcome(
                false,
                &draining("index_repo", 40),
                Duration::ZERO,
                deadline,
                Some("Operation not permitted")
            ),
            StopOutcome::StopRequestFailed {
                error: "Operation not permitted".to_string()
            }
        );
        // Present inside the bound: keep waiting, whatever the daemon says.
        assert_eq!(
            classify_stop_outcome(false, &DrainState::Unreachable, within, deadline, None),
            StopOutcome::KeepWaiting
        );
        assert_eq!(
            classify_stop_outcome(false, &draining("index_repo", 40), within, deadline, None),
            StopOutcome::KeepWaiting
        );
        // Past the bound and still answering: draining, naming the writer.
        assert_eq!(
            classify_stop_outcome(false, &draining("index_repo", 40), past, deadline, None),
            StopOutcome::Draining {
                writer: "index_repo".to_string(),
                seconds: 40
            }
        );
        // Reachable with no write holder is busy-but-unconfirmed, not wedged.
        assert_eq!(
            classify_stop_outcome(false, &draining("", 0), past, deadline, None),
            StopOutcome::Draining {
                writer: String::new(),
                seconds: 0
            }
        );
        // Past the bound and silent: the only wedged arm.
        assert_eq!(
            classify_stop_outcome(false, &DrainState::Unreachable, past, deadline, None),
            StopOutcome::UnreachableNotAbsent
        );
    }

    /// Scripted probes over a fake clock: `present_until` is when launchd
    /// stops reporting the job, `drain` is what the status probe answers.
    struct Fake {
        clock: Cell<Duration>,
        present_until: Option<Duration>,
        drain: DrainState,
        lines: RefCell<Vec<String>>,
        booted_out: Cell<bool>,
        cleaned: Cell<bool>,
        bootout_error: Option<String>,
    }

    impl Fake {
        fn new(present_until: Option<Duration>, drain: DrainState) -> Self {
            Self {
                clock: Cell::new(Duration::ZERO),
                present_until,
                drain,
                lines: RefCell::new(Vec::new()),
                booted_out: Cell::new(false),
                cleaned: Cell::new(false),
                bootout_error: None,
            }
        }

        fn with_bootout_error(mut self, error: &str) -> Self {
            self.bootout_error = Some(error.to_string());
            self
        }

        fn run(&self) -> Result<()> {
            let target = StopTarget {
                label: "io.example.nw.test".to_string(),
                launchctl_target: "gui/501/io.example.nw.test".to_string(),
                rerun_hint: "nestweaver daemon --db <db> stop".to_string(),
            };
            let mut bootout = || {
                self.booted_out.set(true);
                match &self.bootout_error {
                    Some(error) => Err(error.clone()),
                    None => Ok(()),
                }
            };
            let mut is_present = || match self.present_until {
                Some(until) => self.clock.get() < until,
                None => true,
            };
            let mut drain_state = || self.drain.clone();
            let mut now = || self.clock.get();
            let mut sleep = |d: Duration| self.clock.set(self.clock.get() + d);
            let mut progress = |line: &str| self.lines.borrow_mut().push(line.to_string());
            let mut cleanup = || self.cleaned.set(true);
            stop_and_uninstall_with(
                &target,
                LAUNCHD_DRAIN_WAIT,
                &mut StopProbes {
                    bootout: &mut bootout,
                    is_present: &mut is_present,
                    drain_state: &mut drain_state,
                    now: &mut now,
                    sleep: &mut sleep,
                    progress: &mut progress,
                    cleanup: &mut cleanup,
                },
            )
        }
    }

    #[test]
    fn drain_bound_is_sixty_seconds() {
        assert_eq!(LAUNCHD_DRAIN_WAIT, Duration::from_secs(60));
    }

    #[test]
    fn a_seven_second_drain_is_waited_out_not_reported_as_wedged() {
        let fake = Fake::new(Some(Duration::from_secs(7)), draining("index_repo", 30));
        fake.run().expect("absence at 7s is success");
        assert!(fake.booted_out.get());
        assert!(fake.cleaned.get());
        let lines = fake.lines.borrow();
        // The pre-bootout line alone must not satisfy this: a progress line
        // emitted by the wait loop has to name the writer too.
        let loop_lines: Vec<_> = lines
            .iter()
            .filter(|l| l.starts_with("Waiting for the daemon to drain"))
            .collect();
        assert!(
            !loop_lines.is_empty() && loop_lines.iter().all(|l| l.contains("index_repo")),
            "{lines:?}"
        );
    }

    #[test]
    fn busy_line_is_printed_only_when_the_job_is_loaded() {
        // Loaded and a writer: the up-front line promises a wait.
        let loaded = Fake::new(Some(Duration::from_secs(1)), draining("index_repo", 30));
        loaded.run().expect("absent at 1s");
        assert!(
            loaded
                .lines
                .borrow()
                .iter()
                .any(|l| l.starts_with("Daemon is busy") && l.contains("index_repo")),
            "{:?}",
            loaded.lines.borrow()
        );
        // No job loaded: nothing to wait for, so no promise of a wait.
        let absent = Fake::new(Some(Duration::ZERO), draining("index_repo", 30));
        absent.run().expect("already absent is success");
        assert!(
            absent.lines.borrow().is_empty(),
            "{:?}",
            absent.lines.borrow()
        );
    }

    #[test]
    fn a_refused_stop_request_is_its_own_failure_and_does_not_wait() {
        let fake =
            Fake::new(None, draining("index_repo", 75)).with_bootout_error("Input/output error");
        let err = fake
            .run()
            .expect_err("refused stop is an error")
            .to_string();
        assert!(
            err.contains("launchd refused the stop request: Input/output error"),
            "{err}"
        );
        assert!(err.contains("the daemon was not asked to stop"), "{err}");
        let lower = err.to_lowercase();
        assert!(
            !lower.contains("wedged") && !lower.contains("draining"),
            "{err}"
        );
        assert!(
            !fake.cleaned.get(),
            "the daemon is still loaded, so its plist must stay for the next login"
        );
        assert!(
            fake.clock.get() < LAUNCHD_DRAIN_WAIT,
            "a refused request must not wait out the bound"
        );
    }

    #[test]
    fn a_failed_bootout_on_an_already_absent_job_is_success() {
        let fake = Fake::new(Some(Duration::ZERO), DrainState::Unreachable)
            .with_bootout_error("No such process");
        fake.run().expect("absent job is a successful stop");
    }

    #[test]
    fn bootout_result_tolerates_only_the_already_gone_messages() {
        assert_eq!(bootout_result(true, ""), Ok(()));
        assert_eq!(bootout_result(false, "No such process"), Ok(()));
        assert_eq!(
            bootout_result(false, "Could not find service \"x\" in domain"),
            Ok(())
        );
        assert_eq!(
            bootout_result(false, "Operation not permitted\n"),
            Err("Operation not permitted".to_string())
        );
        assert_eq!(
            bootout_result(false, "  "),
            Err("launchctl bootout failed".to_string())
        );
    }

    #[test]
    fn idle_stop_prints_no_progress() {
        let fake = Fake::new(Some(Duration::from_secs(1)), draining("", 0));
        fake.run().expect("idle stop succeeds");
        assert!(fake.lines.borrow().is_empty(), "{:?}", fake.lines.borrow());
    }

    #[test]
    fn never_absent_with_a_writer_says_draining_never_wedged() {
        let fake = Fake::new(None, draining("index_repo", 75));
        let err = fake
            .run()
            .expect_err("never absent is an error")
            .to_string();
        assert!(err.contains("still draining"), "{err}");
        assert!(err.contains("`index_repo`") && err.contains("75s"), "{err}");
        assert!(err.contains("nestweaver daemon --db <db> stop"), "{err}");
        assert!(!err.to_lowercase().contains("wedged"), "{err}");
        assert!(
            !err.contains("--force") && !err.to_lowercase().contains("kill"),
            "{err}"
        );
        assert!(
            fake.cleaned.get(),
            "plist cleanup is best-effort and still runs"
        );
        assert!(fake.clock.get() >= LAUNCHD_DRAIN_WAIT);
    }

    #[test]
    fn never_absent_and_reachable_without_a_writer_is_unconfirmed_not_wedged() {
        let fake = Fake::new(None, draining("", 0));
        let err = fake
            .run()
            .expect_err("never absent is an error")
            .to_string();
        assert!(err.contains("still draining"), "{err}");
        assert!(err.contains("no write holder"), "{err}");
        assert!(!err.to_lowercase().contains("wedged"), "{err}");
    }

    #[test]
    fn never_absent_and_silent_is_the_only_wedged_report() {
        let fake = Fake::new(None, DrainState::Unreachable);
        let err = fake
            .run()
            .expect_err("never absent is an error")
            .to_string();
        assert!(err.contains("wedged"), "{err}");
        assert!(err.contains("did not answer status"), "{err}");
        assert!(
            err.contains("launchctl print gui/501/io.example.nw.test"),
            "{err}"
        );
        assert!(!err.contains("still draining"), "{err}");
    }

    #[test]
    fn progress_lines_arrive_about_every_five_seconds() {
        let fake = Fake::new(Some(Duration::from_secs(23)), draining("embed", 9));
        fake.run().expect("absent at 23s");
        let count = fake
            .lines
            .borrow()
            .iter()
            .filter(|l| l.contains("embed"))
            .count();
        assert!((3..=5).contains(&count), "{:?}", fake.lines.borrow());
    }

    /// nw-729. The decision to attach, refuse, or reinstall is a pure function
    /// of "is the label loaded" and "does the supervised socket accept". It
    /// must not call launchctl — that probe is what a unit test cannot aim at
    /// the live user domain.
    #[test]
    fn classify_loaded_job_attaches_only_when_the_socket_accepts() {
        let socket = PathBuf::from("/tmp/nw-supervised.sock");
        assert_eq!(
            classify_loaded_job(false, false, socket.clone()),
            LoadedJob::NotLoaded
        );
        assert_eq!(
            classify_loaded_job(false, true, socket.clone()),
            LoadedJob::NotLoaded,
            "a listening socket with no loaded label is not this job"
        );
        assert_eq!(
            classify_loaded_job(true, true, socket.clone()),
            LoadedJob::Healthy {
                socket: socket.clone()
            }
        );
        assert_eq!(
            classify_loaded_job(true, false, socket.clone()),
            LoadedJob::LoadedButUnreachable { socket }
        );
    }

    #[test]
    fn parse_db_path_from_plist_extracts_db_arg() {
        let plist = generate_plist(
            "abc123",
            Path::new("/usr/local/bin/nestweaver"),
            Path::new("/Users/k/dev/repo/brain.lbug"),
            Path::new("/tmp/log"),
            None,
        );
        assert_eq!(
            parse_db_path_from_plist(&plist),
            Some(PathBuf::from("/Users/k/dev/repo/brain.lbug"))
        );
        assert_eq!(parse_db_path_from_plist("<plist></plist>"), None);
    }

    #[test]
    fn plist_renders_low_priority_io_and_throttle_interval() {
        let plist = generate_plist(
            "abc123",
            Path::new("/usr/local/bin/nestweaver"),
            Path::new("/Users/k/dev/repo/brain.lbug"),
            Path::new("/tmp/log"),
            None,
        );
        // Top-level LowPriorityIO demotes the daemon's disk I/O.
        assert!(
            plist.contains("<key>LowPriorityIO</key>\n    <true/>"),
            "{plist}"
        );
        // Top-level ThrottleInterval pins launchd's default 10s respawn
        // delay explicitly (it equals the default; writing it makes the
        // value deliberate rather than inherited).
        assert!(
            plist.contains("<key>ThrottleInterval</key>\n    <integer>10</integer>"),
            "{plist}"
        );
        // ProcessType must stay Interactive (Background would throttle harder).
        assert!(
            plist.contains("<key>ProcessType</key>\n    <string>Interactive</string>"),
            "{plist}"
        );
        // No EnvironmentVariables block without the CPU knob.
        assert!(!plist.contains("EnvironmentVariables"), "{plist}");
    }

    /// Without this key launchd applied its own 20s default: a hard SIGKILL 20
    /// seconds into a drain that routinely runs for minutes, on launchd's timer
    /// rather than ours. That is the nw-126 crash on a short fuse, and it fired
    /// no matter what `daemon stop` or the SIGTERM drain did.
    ///
    /// The value must track the drain ceiling so the supervised macOS path and
    /// the interactive `daemon stop` path cannot drift apart. This does not
    /// make the drain unbounded under launchd — a write still running at the
    /// timeout is still SIGKILLed, by launchd, outside this process's control.
    #[test]
    fn plist_sets_exit_timeout_from_the_drain_ceiling() {
        let plist = generate_plist(
            "abc123",
            Path::new("/usr/local/bin/nestweaver"),
            Path::new("/Users/k/dev/repo/brain.lbug"),
            Path::new("/tmp/log"),
            None,
        );
        let expected = nestweaver_schema::drain_ceiling_from_env()
            .saturating_add(LAUNCHD_EXIT_TIMEOUT_BUFFER_SECS);
        assert!(
            plist.contains(&format!(
                "<key>ExitTimeOut</key>\n    <integer>{expected}</integer>"
            )),
            "ExitTimeOut must be present and derived from the drain ceiling, \
             not left to launchd's 20s default: {plist}"
        );
        assert!(
            expected > 20,
            "the whole point is to beat launchd's 20s default"
        );
        // The CLI's own `STOP_GRACE_BUFFER_SECS` is 30 and lives in `src/main.rs`,
        // which this crate cannot reference — so it is pinned by value here.
        // These two were equal, which put both deadlines at the same instant and
        // let `daemon stop` print "still running and still serving reads" about
        // a process launchd had just SIGKILLed. The CLI must give up watching
        // STRICTLY BEFORE launchd kills.
        // A `const` assertion, so violating the invariant fails the BUILD
        // rather than one test run — the value is known at compile time.
        const _: () = assert!(
            LAUNCHD_EXIT_TIMEOUT_BUFFER_SECS > 30,
            "launchd's deadline must be strictly later than the CLI's stop grace \
             (STOP_GRACE_BUFFER_SECS = 30 in src/main.rs), or the CLI reports on \
             a process that is already dead"
        );
    }

    /// `ExitTimeOut` is computed from the ceiling as seen by the CLI process
    /// running `daemon start`, but launchd jobs inherit no shell environment —
    /// so without baking the variable in, the daemon launchd starts runs a
    /// DIFFERENT ceiling from the one its own SIGKILL deadline was derived
    /// from. `NESTWEAVER_DRAIN_TIMEOUT_SECS=60` gave `ExitTimeOut=120` against a
    /// daemon draining to 660s: a supervisor deadline shorter than the drain it
    /// exists to outlast, which is the original 20s bug wearing a new hat.
    #[test]
    fn plist_bakes_the_drain_ceiling_it_derived_exit_timeout_from() {
        let plist = render_plist(
            "abc123",
            Path::new("/usr/local/bin/nestweaver"),
            Path::new("/Users/k/dev/repo/brain.lbug"),
            Path::new("/tmp/log"),
            BakedEnv::default(),
            None,
            false,
            60,
            true,
        );

        assert!(
            plist.contains("<key>NESTWEAVER_DRAIN_TIMEOUT_SECS</key>\n        <string>60</string>"),
            "the ceiling ExitTimeOut was derived from must be baked in, or the \
             daemon will not run it: {plist}"
        );
        assert!(
            plist.contains(&format!(
                "<key>ExitTimeOut</key>\n    <integer>{}</integer>",
                60 + LAUNCHD_EXIT_TIMEOUT_BUFFER_SECS
            )),
            "and the deadline must match that same ceiling: {plist}"
        );
    }

    /// nw-1024: launchd gives the daemon no shell environment, so the explicit
    /// index timeout has to be baked in like the CPU knob.
    #[test]
    fn plist_bakes_index_timeout_when_set() {
        let plist = generate_plist_with_env(
            "abc123",
            Path::new("/usr/local/bin/nestweaver"),
            Path::new("/Users/k/dev/repo/brain.lbug"),
            Path::new("/tmp/log"),
            BakedEnv {
                index_cpu_percent: None,
                index_timeout_secs: Some(" 3600 "),
            },
            None,
            false,
        );
        assert!(
            plist.contains(
                "<key>NESTWEAVER_INDEX_TIMEOUT_SECS</key>\n        <string>3600</string>"
            ),
            "{plist}"
        );
        assert_eq!(
            parse_db_path_from_plist(&plist),
            Some(PathBuf::from("/Users/k/dev/repo/brain.lbug"))
        );
    }

    /// nw-1024: the daemon ignores zero and non-numeric values, so the plist
    /// must not carry them; an unset or invalid value leaves the plist
    /// byte-identical to one from a machine that never set it.
    #[test]
    fn plist_omits_index_timeout_when_unset_or_invalid() {
        let render = |timeout: Option<&str>| {
            generate_plist_with_env(
                "abc123",
                Path::new("/usr/local/bin/nestweaver"),
                Path::new("/Users/k/dev/repo/brain.lbug"),
                Path::new("/tmp/log"),
                BakedEnv {
                    index_cpu_percent: None,
                    index_timeout_secs: timeout,
                },
                None,
                false,
            )
        };
        let baseline = render(None);
        for invalid in ["", "0", "abc", "1&2", "-5", "1.5"] {
            assert_eq!(render(Some(invalid)), baseline, "{invalid:?}");
        }
    }

    #[test]
    fn plist_bakes_cpu_percent_into_environment_variables() {
        let plist = generate_plist(
            "abc123",
            Path::new("/usr/local/bin/nestweaver"),
            Path::new("/Users/k/dev/repo/brain.lbug"),
            Path::new("/tmp/log"),
            Some("45"),
        );
        assert!(
            plist.contains(
                "<key>EnvironmentVariables</key>\n    <dict>\n        <key>NESTWEAVER_INDEX_CPU_PERCENT</key>\n        <string>45</string>\n    </dict>"
            ),
            "{plist}"
        );
        // Still parses back to the same db path with the env block present.
        assert_eq!(
            parse_db_path_from_plist(&plist),
            Some(PathBuf::from("/Users/k/dev/repo/brain.lbug"))
        );
    }

    #[test]
    fn plist_forwards_absolute_config_to_daemon_run() {
        let plist = generate_plist_with_config(
            "abc123",
            Path::new("/usr/local/bin/nestweaver"),
            Path::new("/Users/k/dev/repo/brain.lbug"),
            Path::new("/tmp/log"),
            None,
            Some(Path::new("/Users/k/dev/repo/nestweaver-instance.toml")),
            false,
        );
        assert!(
            plist.contains(
                "<string>run</string>\n        <string>--config</string>\n        \
                 <string>/Users/k/dev/repo/nestweaver-instance.toml</string>"
            ),
            "{plist}"
        );
        assert!(
            !plist.lines().any(|line| line.trim() == "\\"),
            "plist must not contain a literal format-continuation escape:\n{plist}"
        );
    }

    /// `RunAtLoad` is what makes the agent *start* at login rather than merely
    /// register. It is opt-in, and when off the key must be absent entirely —
    /// not `<false/>` — so plists on machines that never opted in are unchanged.
    #[test]
    fn plist_omits_run_at_load_unless_start_at_login_is_set() {
        let plist = generate_plist_with_config(
            "abc123",
            Path::new("/usr/local/bin/nestweaver"),
            Path::new("/Users/k/dev/repo/brain.lbug"),
            Path::new("/tmp/log"),
            None,
            None,
            false,
        );
        assert!(!plist.contains("RunAtLoad"), "{plist}");
        // The 5-arg convenience wrapper must not silently opt a caller in.
        let default_plist = generate_plist(
            "abc123",
            Path::new("/usr/local/bin/nestweaver"),
            Path::new("/Users/k/dev/repo/brain.lbug"),
            Path::new("/tmp/log"),
            None,
        );
        assert!(!default_plist.contains("RunAtLoad"), "{default_plist}");
    }

    #[test]
    fn plist_emits_run_at_load_when_start_at_login_is_set() {
        let plist = generate_plist_with_config(
            "abc123",
            Path::new("/usr/local/bin/nestweaver"),
            Path::new("/Users/k/dev/repo/brain.lbug"),
            Path::new("/tmp/log"),
            Some("45"),
            Some(Path::new("/Users/k/dev/repo/nestweaver-instance.toml")),
            true,
        );
        assert!(
            plist.contains("<key>RunAtLoad</key>\n    <true/>"),
            "{plist}"
        );
        // RunAtLoad must sit as a sibling of the other top-level keys, not
        // inside the EnvironmentVariables dict it is rendered next to.
        assert!(
            plist.contains(
                "<key>ProcessType</key>\n    <string>Interactive</string>\n    \
                 <key>RunAtLoad</key>\n    <true/>\n    <key>EnvironmentVariables</key>"
            ),
            "{plist}"
        );
        // Coexists with the other dynamic blocks without disturbing them.
        assert_eq!(
            parse_db_path_from_plist(&plist),
            Some(PathBuf::from("/Users/k/dev/repo/brain.lbug"))
        );
        assert!(plist.contains("<string>--config</string>"), "{plist}");
    }

    #[test]
    fn plist_escapes_all_dynamic_strings_and_round_trips_db_path() {
        let metacharacters = r#"& < > " '"#;
        let instance_id = format!("instance-{metacharacters}");
        let binary = PathBuf::from(format!("/Applications/Nest {metacharacters}/nestweaver"));
        let db = PathBuf::from(format!("/Users/k/Brain {metacharacters}/brain.lbug"));
        let config = PathBuf::from(format!("/Users/k/Config {metacharacters}/instance.toml"));
        let log = PathBuf::from(format!("/Users/k/Logs {metacharacters}/daemon.log"));
        let cpu = format!("cpu-{metacharacters}");

        let plist = generate_plist_with_config(
            &instance_id,
            &binary,
            &db,
            &log,
            Some(&cpu),
            Some(&config),
            false,
        );
        let escaped = "&amp; &lt; &gt; &quot; &apos;";

        for expected in [
            format!("<string>io.kehl.nestweaver.instance-{escaped}</string>"),
            format!("<string>/Applications/Nest {escaped}/nestweaver</string>"),
            format!("<string>/Users/k/Brain {escaped}/brain.lbug</string>"),
            format!("<string>/Users/k/Config {escaped}/instance.toml</string>"),
            format!("<string>/Users/k/Logs {escaped}/daemon.log</string>"),
            format!("<string>cpu-{escaped}</string>"),
        ] {
            assert!(
                plist.contains(&expected),
                "missing escaped dynamic value {expected:?}:\n{plist}"
            );
        }
        assert_eq!(parse_db_path_from_plist(&plist), Some(db));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn plist_with_xml_metacharacters_is_valid_and_preserves_values() {
        let metacharacters = r#"& < > " '"#;
        let instance_id = format!("instance-{metacharacters}");
        let binary = PathBuf::from(format!("/Applications/Nest {metacharacters}/nestweaver"));
        let db = PathBuf::from(format!("/Users/k/Brain {metacharacters}/brain.lbug"));
        let config = PathBuf::from(format!("/Users/k/Config {metacharacters}/instance.toml"));
        let log = PathBuf::from(format!("/Users/k/Logs {metacharacters}/daemon.log"));
        let cpu = format!("cpu-{metacharacters}");
        let plist = generate_plist_with_config(
            &instance_id,
            &binary,
            &db,
            &log,
            Some(&cpu),
            Some(&config),
            false,
        );
        let dir = tempfile::tempdir().unwrap();
        let plist_path = dir.path().join("special-values.plist");
        std::fs::write(&plist_path, &plist).unwrap();

        let lint = Command::new("plutil")
            .arg("-lint")
            .arg(&plist_path)
            .output()
            .expect("plutil must be available on macOS");
        assert!(
            lint.status.success(),
            "plutil rejected generated plist:\n{}",
            String::from_utf8_lossy(&lint.stderr)
        );

        let json = Command::new("plutil")
            .args(["-convert", "json", "-o", "-"])
            .arg(&plist_path)
            .output()
            .expect("plutil must decode generated plist");
        assert!(
            json.status.success(),
            "plutil JSON conversion failed:\n{}",
            String::from_utf8_lossy(&json.stderr)
        );
        let decoded: serde_json::Value =
            serde_json::from_slice(&json.stdout).expect("plutil must emit JSON");
        assert_eq!(
            decoded["Label"],
            serde_json::json!(format!("io.kehl.nestweaver.{instance_id}"))
        );
        assert_eq!(
            decoded["ProgramArguments"],
            serde_json::json!([
                binary.display().to_string(),
                "daemon",
                "--db",
                db.display().to_string(),
                "run",
                "--config",
                config.display().to_string(),
            ])
        );
        assert_eq!(
            decoded["StandardOutPath"],
            serde_json::json!(log.display().to_string())
        );
        assert_eq!(
            decoded["StandardErrorPath"],
            serde_json::json!(log.display().to_string())
        );
        assert_eq!(
            decoded["EnvironmentVariables"]["NESTWEAVER_INDEX_CPU_PERCENT"],
            serde_json::json!(cpu)
        );
        assert_eq!(decoded.get("RunAtLoad"), None);
    }

    /// launchd, not just the XML parser, has to accept `RunAtLoad` where we put
    /// it. A structural string assertion cannot prove the key decodes as a
    /// top-level boolean rather than landing inside a neighboring dict.
    #[cfg(target_os = "macos")]
    #[test]
    fn plist_with_run_at_load_decodes_as_a_top_level_boolean() {
        let plist = generate_plist_with_config(
            "abc123",
            Path::new("/usr/local/bin/nestweaver"),
            Path::new("/Users/k/dev/repo/brain.lbug"),
            Path::new("/tmp/log"),
            Some("45"),
            Some(Path::new("/Users/k/dev/repo/nestweaver-instance.toml")),
            true,
        );
        let dir = tempfile::tempdir().unwrap();
        let plist_path = dir.path().join("run-at-load.plist");
        std::fs::write(&plist_path, &plist).unwrap();

        let lint = Command::new("plutil")
            .arg("-lint")
            .arg(&plist_path)
            .output()
            .expect("plutil must be available on macOS");
        assert!(
            lint.status.success(),
            "plutil rejected generated plist:\n{}",
            String::from_utf8_lossy(&lint.stderr)
        );

        let json = Command::new("plutil")
            .args(["-convert", "json", "-o", "-"])
            .arg(&plist_path)
            .output()
            .expect("plutil must decode generated plist");
        let decoded: serde_json::Value =
            serde_json::from_slice(&json.stdout).expect("plutil must emit JSON");
        assert_eq!(decoded["RunAtLoad"], serde_json::json!(true));
        // Still a sibling of, not swallowed by, the env dict.
        assert_eq!(
            decoded["EnvironmentVariables"]["NESTWEAVER_INDEX_CPU_PERCENT"],
            serde_json::json!("45")
        );
    }

    #[test]
    fn is_temp_db_path_flags_temp_but_not_real_paths() {
        assert!(is_temp_db_path(Path::new("/tmp/ppi2/test.lbug")));
        assert!(is_temp_db_path(Path::new("/private/tmp/x/test.lbug")));
        assert!(is_temp_db_path(Path::new("/var/folders/xx/y/T/test.lbug")));
        assert!(!is_temp_db_path(Path::new(
            "/home/user/.local/share/nestweaver/my-brain/brain.lbug"
        )));
    }

    #[test]
    fn an_explicit_rewrite_says_what_it_changes() {
        let render = |program: &str, db: &str| {
            generate_plist(
                "c37ccf01",
                Path::new(program),
                Path::new(db),
                Path::new("/tmp/x.log"),
                None,
            )
        };
        let old = render(
            "/Applications/NestWeaver.app/Contents/MacOS/nestweaver-cli",
            "/b/brain.lbug",
        );
        let new = render("/usr/local/bin/nestweaver", "/b/brain.lbug");
        assert_eq!(
            describe_agent_change(&old, &new),
            vec![
                "program: /Applications/NestWeaver.app/Contents/MacOS/nestweaver-cli -> /usr/local/bin/nestweaver"
                    .to_string()
            ]
        );
        assert!(describe_agent_change(&old, &old).is_empty());
        assert_eq!(
            parse_flag_from_plist(&old, "--db").as_deref(),
            Some("/b/brain.lbug")
        );
    }

    /// nw-1024: a reinstall that adds, changes or drops the baked index
    /// environment must say so, or the user gets no confirmation it took effect.
    #[test]
    fn an_explicit_rewrite_reports_a_change_in_the_baked_index_env() {
        let render = |cpu: Option<&str>, timeout: Option<&str>| {
            generate_plist_with_env(
                "c37ccf01",
                Path::new("/usr/local/bin/nestweaver"),
                Path::new("/b/brain.lbug"),
                Path::new("/tmp/x.log"),
                BakedEnv {
                    index_cpu_percent: cpu,
                    index_timeout_secs: timeout,
                },
                None,
                false,
            )
        };
        let none = render(None, None);
        let t1800 = render(None, Some("1800"));
        let t3600 = render(None, Some("3600"));
        let cpu = render(Some("45"), None);
        assert_eq!(
            describe_agent_change(&none, &t1800),
            vec!["NESTWEAVER_INDEX_TIMEOUT_SECS: (none) -> 1800".to_string()]
        );
        assert_eq!(
            describe_agent_change(&t1800, &t3600),
            vec!["NESTWEAVER_INDEX_TIMEOUT_SECS: 1800 -> 3600".to_string()]
        );
        assert_eq!(
            describe_agent_change(&t1800, &none),
            vec!["NESTWEAVER_INDEX_TIMEOUT_SECS: 1800 -> (none)".to_string()]
        );
        assert_eq!(
            describe_agent_change(&none, &cpu),
            vec!["NESTWEAVER_INDEX_CPU_PERCENT: (none) -> 45".to_string()]
        );
        assert!(describe_agent_change(&t1800, &t1800).is_empty());
    }

    /// nw-729: a client starts an existing agent as written, so it must be
    /// able to read which binary that agent runs.
    #[test]
    fn an_agents_program_is_read_back_from_its_plist() {
        let plist = generate_plist_with_config(
            "c37ccf01",
            Path::new("/Applications/NestWeaver.app/Contents/MacOS/nestweaver-cli"),
            Path::new("/home/user/brain.lbug"),
            Path::new("/tmp/x.log"),
            None,
            Some(Path::new("/home/user/instance & co.toml")),
            true,
        );
        assert_eq!(
            parse_program_from_plist(&plist),
            Some(PathBuf::from(
                "/Applications/NestWeaver.app/Contents/MacOS/nestweaver-cli"
            ))
        );
        let escaped = generate_plist(
            "c37ccf01",
            Path::new("/opt/a&b/nestweaver"),
            Path::new("/home/user/brain.lbug"),
            Path::new("/tmp/x.log"),
            None,
        );
        assert_eq!(
            parse_program_from_plist(&escaped),
            Some(PathBuf::from("/opt/a&b/nestweaver"))
        );
        assert_eq!(parse_program_from_plist("not a plist"), None);
    }

    /// A plist as an operator (or an installer script) writes one: nothing in
    /// it is a `daemon ... run` invocation, and the label is not an instance id.
    fn foreign_plist(label: &str, program_arguments: &[&str]) -> String {
        let args: String = program_arguments
            .iter()
            .map(|a| format!("        <string>{a}</string>\n"))
            .collect();
        format!(
            "<plist version=\"1.0\"><dict>\n    <key>Label</key>\n    \
             <string>{label}</string>\n    <key>ProgramArguments</key>\n    \
             <array>\n{args}    </array>\n</dict></plist>\n"
        )
    }

    /// nw-781. `daemon gc` deleted `io.kehl.nestweaver.app` (a login item that
    /// runs `open -g NestWeaver.app`, so it has no `--db`) and
    /// `io.kehl.nestweaver.watch.brain` (a KeepAlive `brain watch`, running at
    /// that moment) because the sweep matched on the label PREFIX and both read
    /// as cruft. Neither is a per-instance daemon agent, so gc has no opinion.
    #[test]
    fn gc_never_judges_an_agent_that_is_not_a_per_instance_daemon_agent() {
        let never_live = |_: &str| Some(false);
        let app = foreign_plist(
            "io.kehl.nestweaver.app",
            &["/usr/bin/open", "-g", "/Applications/NestWeaver.app"],
        );
        assert!(agent_gc_verdict("io.kehl.nestweaver.app", &app, never_live).is_none());

        let watcher = foreign_plist(
            "io.kehl.nestweaver.watch.brain",
            &[
                "/usr/local/bin/nestweaver",
                "brain",
                "watch",
                "/home/user/brain",
                "--db",
                "/home/user/.local/share/nestweaver/gone/brain.lbug",
            ],
        );
        assert!(
            agent_gc_verdict("io.kehl.nestweaver.watch.brain", &watcher, never_live).is_none(),
            "a watcher's missing --db is not gc's to judge"
        );
        for label in [
            "io.kehl.nestweaver.",
            "io.kehl.nestweaver.c37ccf0",
            "io.kehl.nestweaver.c37ccf011",
            "io.kehl.nestweaver.C37CCF01",
            "io.kehl.nestweaver.zzzzzzzz",
            "com.example.c37ccf01",
        ] {
            assert!(
                agent_gc_verdict(label, "", never_live).is_none(),
                "{label} is not an instance label"
            );
        }
    }

    /// nw-781. A publication-layout database has no file at its logical anchor.
    /// The agent that serves it must be kept, live daemon or not.
    #[test]
    fn gc_keeps_the_agent_of_a_logical_publication_database() {
        // Beside the test binary rather than in the system temp dir: every
        // temp root is reaped by rule, which would decide this case first.
        let exe = std::env::current_exe().unwrap();
        let dir = tempfile::tempdir_in(exe.parent().unwrap()).unwrap();
        let anchor = dir.path().join("brain.lbug");
        let render = |db: &Path| {
            generate_plist(
                "c37ccf01",
                Path::new("/usr/local/bin/nestweaver"),
                db,
                Path::new("/tmp/x.log"),
                None,
            )
        };
        let label = "io.kehl.nestweaver.c37ccf01";
        // The verdict can only be observed outside a temp root. A checkout or
        // target directory that lives under one still pins the presence facts.
        let verdict_observable = !is_temp_db_path(&anchor);
        if verdict_observable {
            assert!(
                matches!(
                    agent_gc_verdict(label, &render(&anchor), |_| Some(false)),
                    Some(GcVerdict::Reap)
                ),
                "an anchor with nothing behind it and no live daemon is an orphan"
            );
        }
        assert!(!lifecycle::database_present(&anchor));

        let root = nestweaver_engine::publication::default_publication_root(&anchor);
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(
            nestweaver_engine::publication::current_pointer_path(&root),
            b"{}",
        )
        .unwrap();
        assert!(!anchor.exists(), "the anchor itself is never a file");
        assert!(lifecycle::database_present(&anchor));
        assert!(!lifecycle::database_present(&dir.path().join("typo.lbug")));
        if !verdict_observable {
            return;
        }
        assert!(
            matches!(
                agent_gc_verdict(label, &render(&anchor), |_| Some(false)),
                Some(GcVerdict::Keep)
            ),
            "CURRENT selects a graph, so the agent's database is present"
        );
        // A plist pinned to a slot that a later publication pruned (nw-729)
        // still names a present database.
        let pruned_slot = root.join("slots/00000000-0000-4000-8000-000000000001/graph.lbug");
        assert!(matches!(
            agent_gc_verdict(label, &render(&pruned_slot), |_| Some(false)),
            Some(GcVerdict::Keep)
        ));
    }

    /// The counterweights nw-781 must not weaken: a genuine instance agent is
    /// still reaped when it is temp-dir cruft, unparseable, or its database is
    /// gone with no live daemon — and still spared when a daemon is alive.
    #[test]
    fn gc_still_reaps_genuine_instance_orphans() {
        let label = "io.kehl.nestweaver.0a1b2c3d";
        let render = |db: &str| {
            generate_plist(
                "0a1b2c3d",
                Path::new("/usr/local/bin/nestweaver"),
                Path::new(db),
                Path::new("/tmp/x.log"),
                None,
            )
        };
        assert!(matches!(
            agent_gc_verdict(label, &render("/tmp/scratch/test.lbug"), |_| Some(true)),
            Some(GcVerdict::Reap)
        ));
        assert!(matches!(
            agent_gc_verdict(label, "not a plist", |_| Some(true)),
            Some(GcVerdict::Reap)
        ));
        let scratch = lifecycle::non_temp_gc_scratch();
        let db = scratch.path().join("brain.lbug");
        let gone = db.to_str().unwrap();
        assert!(matches!(
            agent_gc_verdict(label, &render(gone), |_| Some(false)),
            Some(GcVerdict::Reap)
        ));
        assert!(matches!(
            agent_gc_verdict(label, &render(gone), |_| Some(true)),
            Some(GcVerdict::Spare)
        ));
    }

    /// A scratch LaunchAgents directory: one agent per verdict, a login item
    /// and an unrelated agent that gc must never judge.
    fn gc_agents_fixture() -> tempfile::TempDir {
        let dir = lifecycle::non_temp_gc_scratch();
        let render = |id: &str, db: &str| {
            generate_plist(
                id,
                Path::new("/usr/local/bin/nestweaver"),
                Path::new(db),
                Path::new("/var/log/x.log"),
                None,
            )
        };
        let write = |label: &str, content: String| {
            std::fs::write(dir.path().join(format!("{label}.plist")), content).unwrap();
        };
        // Reap: temp database.
        write(
            "io.kehl.nestweaver.aaaaaaaa",
            render("aaaaaaaa", "/tmp/scratch/test.lbug"),
        );
        // Keep: database present at a non-temp path.
        write(
            "io.kehl.nestweaver.bbbbbbbb",
            render("bbbbbbbb", "/etc/hosts"),
        );
        // Spare: database gone, a live daemon holds the pidfile lock.
        write(
            "io.kehl.nestweaver.cccccccc",
            render("cccccccc", dir.path().join("c.lbug").to_str().unwrap()),
        );
        // Reap: database gone, nothing live.
        write(
            "io.kehl.nestweaver.dddddddd",
            render("dddddddd", dir.path().join("d.lbug").to_str().unwrap()),
        );
        // Never judged: not per-instance daemon agents.
        write(
            "io.kehl.nestweaver.login",
            foreign_plist(
                "io.kehl.nestweaver.login",
                &["/usr/bin/open", "-g", "/x.app"],
            ),
        );
        write(
            "com.example.other",
            foreign_plist("com.example.other", &["/bin/true"]),
        );
        dir
    }

    fn gc_agents_snapshot(dir: &Path) -> Vec<(String, Vec<u8>)> {
        let mut files: Vec<_> = std::fs::read_dir(dir)
            .unwrap()
            .flatten()
            .map(|entry| {
                (
                    entry.file_name().to_string_lossy().into_owned(),
                    std::fs::read(entry.path()).unwrap(),
                )
            })
            .collect();
        files.sort();
        files
    }

    /// A pidfile locator for tests: instance ids map into `dir`, where a test
    /// may write a pidfile named `<id>.pid`.
    fn pidfiles_in(dir: &Path) -> impl Fn(&str) -> PathBuf + '_ {
        move |id| dir.join(format!("{id}.pid"))
    }

    /// nw-785. The plan reads and decides; it changes nothing, takes no lock
    /// and never reaches `launchctl`. A reap that only liveness can decide is
    /// flagged for apply.
    #[test]
    fn agent_gc_plan_decides_each_verdict_and_changes_nothing() {
        let dir = gc_agents_fixture();
        let pids = tempfile::tempdir().unwrap();
        std::fs::write(
            pids.path().join("cccccccc.pid"),
            format!("{}\n", std::process::id()),
        )
        .unwrap();
        let before = gc_agents_snapshot(dir.path());
        let plan = plan_orphaned_agents_in(dir.path(), None, pidfiles_in(pids.path()));
        assert_eq!(gc_agents_snapshot(dir.path()), before);

        let verdicts: Vec<_> = plan
            .entries()
            .iter()
            .map(|entry| (entry.label(), entry.verdict()))
            .collect();
        assert_eq!(
            verdicts,
            vec![
                ("io.kehl.nestweaver.aaaaaaaa", GcVerdict::Reap),
                ("io.kehl.nestweaver.bbbbbbbb", GcVerdict::Keep),
                ("io.kehl.nestweaver.cccccccc", GcVerdict::Reap),
                ("io.kehl.nestweaver.dddddddd", GcVerdict::Reap),
            ],
            "login items and other agents are never listed"
        );
        let by_label = |label: &str| {
            plan.entries()
                .iter()
                .find(|entry| entry.label() == label)
                .unwrap()
        };
        let c = by_label("io.kehl.nestweaver.cccccccc");
        assert!(c.liveness_checked_at_apply());
        assert!(
            c.reason().contains("which is running"),
            "recorded PID is shown as a hint: {}",
            c.reason()
        );
        assert!(by_label("io.kehl.nestweaver.dddddddd").liveness_checked_at_apply());
        assert!(
            by_label("io.kehl.nestweaver.dddddddd")
                .reason()
                .contains("pidfile records no PID")
        );
        assert!(!by_label("io.kehl.nestweaver.aaaaaaaa").liveness_checked_at_apply());
        assert!(
            plan.entries()
                .iter()
                .all(|entry| !entry.reason().is_empty())
        );
    }

    /// nw-930. The dry-run verb for every verdict, including a reap that only
    /// the apply-time liveness probe can decide. Swapping any pair, or
    /// ignoring the probe flag, fails it.
    #[test]
    fn dry_run_verb_covers_every_verdict() {
        let verb = |verdict, liveness_checked_at_apply| {
            AgentGcEntry {
                label: "io.kehl.nestweaver.aaaaaaaa".to_string(),
                verdict,
                reason: "r".to_string(),
                liveness_checked_at_apply,
            }
            .dry_run_verb()
        };
        assert_eq!(verb(GcVerdict::Reap, true), "would remove unless live");
        assert_eq!(verb(GcVerdict::Reap, false), "would remove");
        assert_eq!(verb(GcVerdict::Keep, false), "keep");
        assert_eq!(verb(GcVerdict::Spare, false), "spare");
        assert_eq!(verb(GcVerdict::Unreadable, false), "leave alone");
    }

    /// nw-785. One fixture, dry run then real run: the real run's actions are
    /// the plan's predictions except where only a liveness probe could decide,
    /// and the `launchctl bootout` seam is called for exactly the reaped
    /// labels (and never by planning).
    #[test]
    fn agent_gc_apply_does_exactly_what_the_plan_predicted() {
        let dir = gc_agents_fixture();
        let pids = tempfile::tempdir().unwrap();
        let live = |label: &str| label.ends_with("cccccccc");
        let plan = plan_orphaned_agents_in(dir.path(), None, pidfiles_in(pids.path()));
        let predicted = plan.predicted_report();
        assert!(predicted.spared.is_empty(), "a dry run probes no liveness");

        let mut booted_out = Vec::new();
        let report = apply_agent_gc_plan_with(&plan, live, |label| {
            booted_out.push(label.to_string());
        });
        assert_eq!(
            report.spared,
            vec!["io.kehl.nestweaver.cccccccc".to_string()]
        );
        assert_eq!(report.removed.len(), 2);
        assert_eq!(report.kept, predicted.kept);
        assert_eq!(
            booted_out,
            vec![
                "io.kehl.nestweaver.aaaaaaaa".to_string(),
                "io.kehl.nestweaver.dddddddd".to_string()
            ]
        );
        for gone in ["aaaaaaaa", "dddddddd"] {
            assert!(
                !dir.path()
                    .join(format!("io.kehl.nestweaver.{gone}.plist"))
                    .exists()
            );
        }
        for kept in ["bbbbbbbb", "cccccccc", "login"] {
            assert!(
                dir.path()
                    .join(format!("io.kehl.nestweaver.{kept}.plist"))
                    .exists()
            );
        }
        assert!(dir.path().join("com.example.other.plist").exists());
    }

    /// nw-785. A plan grants no authority to boot anything out: a daemon that
    /// came alive after planning is spared at apply time.
    #[test]
    fn agent_gc_apply_spares_a_daemon_that_came_alive_after_planning() {
        let dir = gc_agents_fixture();
        let pids = tempfile::tempdir().unwrap();
        let plan = plan_orphaned_agents_in(dir.path(), None, pidfiles_in(pids.path()));
        let mut booted_out = Vec::new();
        let report = apply_agent_gc_plan_with(
            &plan,
            |_| true,
            |label| {
                booted_out.push(label.to_string());
            },
        );
        assert_eq!(booted_out, vec!["io.kehl.nestweaver.aaaaaaaa".to_string()]);
        assert_eq!(
            report.spared,
            vec![
                "io.kehl.nestweaver.cccccccc".to_string(),
                "io.kehl.nestweaver.dddddddd".to_string()
            ]
        );
        assert!(
            dir.path()
                .join("io.kehl.nestweaver.dddddddd.plist")
                .exists()
        );
    }

    /// nw-785. The re-check at apply is a real re-check: a plist that now
    /// names a present database is kept, not booted out.
    #[test]
    fn agent_gc_apply_keeps_an_agent_whose_plist_now_names_a_present_database() {
        let dir = gc_agents_fixture();
        let pids = tempfile::tempdir().unwrap();
        let plan = plan_orphaned_agents_in(dir.path(), None, pidfiles_in(pids.path()));
        std::fs::write(
            dir.path().join("io.kehl.nestweaver.dddddddd.plist"),
            generate_plist(
                "dddddddd",
                Path::new("/usr/local/bin/nestweaver"),
                Path::new("/etc/hosts"),
                Path::new("/var/log/x.log"),
                None,
            ),
        )
        .unwrap();
        let mut booted_out = Vec::new();
        let report = apply_agent_gc_plan_with(
            &plan,
            |_| false,
            |label| {
                booted_out.push(label.to_string());
            },
        );
        assert!(
            report
                .kept
                .contains(&"io.kehl.nestweaver.dddddddd".to_string())
        );
        assert!(!booted_out.contains(&"io.kehl.nestweaver.dddddddd".to_string()));
        assert!(
            dir.path()
                .join("io.kehl.nestweaver.dddddddd.plist")
                .exists()
        );
    }

    /// nw-785. A plist that cannot be read fails toward not acting, at plan
    /// time and at apply time. Directories stand in for unreadable files so
    /// the test also holds when run as root.
    #[test]
    fn agent_gc_leaves_an_unreadable_plist_alone() {
        let dir = gc_agents_fixture();
        let pids = tempfile::tempdir().unwrap();
        // (i) unreadable at planning.
        std::fs::create_dir(dir.path().join("io.kehl.nestweaver.eeeeeeee.plist")).unwrap();
        let plan = plan_orphaned_agents_in(dir.path(), None, pidfiles_in(pids.path()));
        let e = plan
            .entries()
            .iter()
            .find(|entry| entry.label() == "io.kehl.nestweaver.eeeeeeee")
            .unwrap();
        assert_eq!(e.verdict(), GcVerdict::Unreadable);
        assert_eq!(e.reason(), "plist could not be read; left alone");
        assert_eq!(
            plan.predicted_report().unreadable,
            vec!["io.kehl.nestweaver.eeeeeeee".to_string()]
        );

        // (ii) a planned reap replaced by a directory, (iii) one deleted.
        let aaa = dir.path().join("io.kehl.nestweaver.aaaaaaaa.plist");
        std::fs::remove_file(&aaa).unwrap();
        std::fs::create_dir(&aaa).unwrap();
        std::fs::remove_file(dir.path().join("io.kehl.nestweaver.dddddddd.plist")).unwrap();
        let mut booted_out = Vec::new();
        let report = apply_agent_gc_plan_with(
            &plan,
            |_| true,
            |label| {
                booted_out.push(label.to_string());
            },
        );
        assert!(booted_out.is_empty(), "{booted_out:?}");
        assert_eq!(
            report.unreadable,
            vec![
                "io.kehl.nestweaver.aaaaaaaa".to_string(),
                "io.kehl.nestweaver.dddddddd".to_string(),
                "io.kehl.nestweaver.eeeeeeee".to_string(),
            ]
        );
        assert!(aaa.is_dir());
    }

    /// nw-785. `--db` scope applies to the plan.
    #[test]
    fn agent_gc_plan_honours_the_instance_scope() {
        let dir = gc_agents_fixture();
        let pids = tempfile::tempdir().unwrap();
        let plan = plan_orphaned_agents_in(dir.path(), Some("dddddddd"), pidfiles_in(pids.path()));
        let labels: Vec<_> = plan.entries().iter().map(|e| e.label()).collect();
        assert_eq!(labels, vec!["io.kehl.nestweaver.dddddddd"]);
    }

    #[test]
    fn agent_gc_spares_unavailable_database_location_and_rechecks_before_bootout() {
        let agents = tempfile::tempdir().unwrap();
        let scratch = lifecycle::non_temp_gc_scratch();
        let parent = scratch.path().join("volume");
        std::fs::create_dir(&parent).unwrap();
        let label = "io.kehl.nestweaver.aaaaaaaa";
        let path = agents.path().join(format!("{label}.plist"));
        let plist = generate_plist(
            "aaaaaaaa",
            Path::new("/usr/local/bin/nestweaver"),
            &parent.join("brain.lbug"),
            &scratch.path().join("daemon.log"),
            None,
        );
        std::fs::write(&path, &plist).unwrap();
        let deletion = plan_orphaned_agents_in(agents.path(), None, pidfiles_in(scratch.path()));
        assert_eq!(deletion.entries()[0].verdict(), GcVerdict::Reap);

        std::fs::rename(&parent, scratch.path().join("offline-volume")).unwrap();
        let unavailable = plan_orphaned_agents_in(agents.path(), None, pidfiles_in(scratch.path()));
        assert_eq!(
            unavailable.entries()[0].verdict(),
            GcVerdict::SpareDatabaseUnavailable
        );
        assert_eq!(
            unavailable.entries()[0].reason(),
            GC_DATABASE_LOCATION_UNAVAILABLE_REASON
        );
        let actual = apply_agent_gc_plan_with(
            &deletion,
            |_| panic!("an unavailable database does not require a liveness probe"),
            |_| panic!("an unavailable database's agent must never be booted out"),
        );
        assert_eq!(actual, unavailable.predicted_report());
        assert_eq!(actual.spared_database_location_unavailable, vec![label]);
        assert!(actual.removed.is_empty());
        assert_eq!(std::fs::read_to_string(path).unwrap(), plist);
    }

    #[test]
    fn gc_verdict_spares_live_daemon_but_reaps_crash_looper() {
        use GcDatabasePresence::{Missing, Present};
        let verdict =
            |parsed, temp, database, live| gc_verdict_with_reason(parsed, temp, database, live).0;
        // Unparseable plist → reap as cruft.
        assert!(matches!(
            verdict(false, false, Missing, Some(false)),
            GcVerdict::Reap
        ));
        // Temp DB → always reap (ephemeral; the original leak), liveness irrelevant.
        assert!(matches!(
            verdict(true, true, Missing, Some(true)),
            GcVerdict::Reap
        ));
        // Real DB present → keep.
        assert!(matches!(
            verdict(true, false, Present, Some(false)),
            GcVerdict::Keep
        ));
        // DB gone but a live daemon holds the pidfile flock (transient unmount) → SPARE.
        assert!(matches!(
            verdict(true, false, Missing, Some(true)),
            GcVerdict::Spare
        ));
        // DB gone and no live daemon (crash-looper / orphan) → reap.
        assert!(matches!(
            verdict(true, false, Missing, Some(false)),
            GcVerdict::Reap
        ));
        // DB gone, liveness not probed (dry run) → reap, flagged for apply.
        assert_eq!(
            gc_verdict_with_reason(true, false, Missing, None),
            (GcVerdict::Reap, LIVENESS_NOT_PROBED_REASON)
        );
    }
}
