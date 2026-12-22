//! Adaptive polling scheduler for server-mode repo monitoring.
//!
//! Poll interval adapts based on commit recency:
//! `clamp(time_since_last_commit / 2, 45s, 8h)`.
//!
//! When webhooks are healthy, the floor extends to 5 minutes.
//! Jitter prevents thundering herd on multi-repo instances.

use std::collections::HashMap;
use std::time::{Duration, Instant};

/// Minimum default poll interval (45 seconds).
const DEFAULT_MIN_POLL: Duration = Duration::from_secs(45);
/// Maximum default poll interval (8 hours).
const DEFAULT_MAX_POLL: Duration = Duration::from_secs(8 * 3600);
/// Floor when webhooks are healthy (5 minutes).
const WEBHOOK_HEALTHY_FLOOR: Duration = Duration::from_secs(300);

/// Schedules adaptive polling for a set of repos based on commit recency.
pub struct PollScheduler {
    repos: Vec<RepoSchedule>,
    min_poll: Duration,
    max_poll: Duration,
    webhook_healthy: bool,
}

struct RepoSchedule {
    repo_id: String,
    repo_url: String,
    branch: Option<String>,
    poll_override: Option<PollOverride>,
    last_commit_time: Option<Instant>,
    next_poll_at: Instant,
}

/// Command sent to the live scheduler via an mpsc channel.
#[derive(Debug)]
pub enum SchedulerCommand {
    AddRepo {
        repo_id: String,
        repo_url: String,
        poll_override: Option<PollOverride>,
        branch: Option<String>,
    },
    RemoveRepo {
        repo_url: String,
    },
    ReloadConfig {
        repos: Vec<(String, String, Option<PollOverride>, Option<String>)>,
        min_poll: Option<std::time::Duration>,
        max_poll: Option<std::time::Duration>,
    },
}

/// Per-repo override for poll behavior.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PollOverride {
    /// Always poll at this fixed interval.
    Fixed(Duration),
    /// Never poll this repo.
    Never,
    /// Only poll on manual trigger.
    Manual,
}

impl PollScheduler {
    /// Create a new scheduler with the given min/max poll bounds.
    pub fn new(min_poll: Duration, max_poll: Duration) -> Self {
        Self {
            repos: Vec::new(),
            min_poll,
            max_poll,
            webhook_healthy: false,
        }
    }

    /// Create a scheduler with default bounds (45s min, 8h max).
    pub fn with_defaults() -> Self {
        Self::new(DEFAULT_MIN_POLL, DEFAULT_MAX_POLL)
    }

    /// Set whether webhooks are healthy (extends floor to 5 min).
    pub fn set_webhook_healthy(&mut self, healthy: bool) {
        self.webhook_healthy = healthy;
    }

    /// Register a repo for polling.
    ///
    /// Registering a repo that is already tracked (same canonical URL) updates
    /// that entry in place and keeps its adaptive state,
    /// instead of stacking a second schedule row for it (nw-921: each duplicate
    /// admin add made every poll interval probe the remote once more). The
    /// `repo_id` alone is not an identity: it is the configured name or the URL
    /// basename, so `github.com/acme/api` and `gitlab.com/vendor/api` share one
    /// and must stay two rows. A re-add without a poll override or branch keeps
    /// the existing ones; a change polls again immediately, as a fresh row would.
    /// Returns true when an existing branch or poll policy changed and an old
    /// probe must be discarded.
    pub fn add_repo(
        &mut self,
        repo_id: String,
        repo_url: String,
        poll_override: Option<PollOverride>,
        branch: Option<String>,
    ) -> bool {
        let canonical = crate::jobs::canonical_repo_id(&repo_url);
        if let Some(existing) = self
            .repos
            .iter_mut()
            .find(|r| crate::jobs::canonical_repo_id(&r.repo_url) == canonical)
        {
            let mut changed = false;
            if branch.is_some() && branch != existing.branch {
                existing.branch = branch;
                changed = true;
            }
            if poll_override.is_some() && poll_override != existing.poll_override {
                existing.poll_override = poll_override;
                changed = true;
            }
            existing.repo_id = repo_id;
            existing.repo_url = repo_url;
            if changed {
                existing.next_poll_at = Instant::now();
            }
            return changed;
        }
        self.repos.push(RepoSchedule {
            repo_id,
            repo_url,
            branch,
            poll_override,
            last_commit_time: None,
            next_poll_at: Instant::now(),
        });
        false
    }

    /// Reconcile the full set of declared repositories. A surviving canonical
    /// URL retains its polling history and deadline when its policy and branch
    /// are unchanged. Return identities whose old probe must be discarded.
    pub fn reload_config(
        &mut self,
        repos: Vec<(String, String, Option<PollOverride>, Option<String>)>,
        min_poll: Option<Duration>,
        max_poll: Option<Duration>,
    ) -> Vec<String> {
        let min_poll = min_poll.unwrap_or(self.min_poll);
        let max_poll = max_poll.unwrap_or(self.max_poll);
        let bounds_changed = min_poll != self.min_poll || max_poll != self.max_poll;
        self.min_poll = min_poll;
        self.max_poll = max_poll;

        let mut existing: HashMap<_, _> = std::mem::take(&mut self.repos)
            .into_iter()
            .map(|repo| (crate::jobs::canonical_repo_id(&repo.repo_url), repo))
            .collect();
        let mut seen = std::collections::HashSet::new();
        let mut invalidated = Vec::new();
        for (repo_id, repo_url, poll_override, branch) in repos {
            let key = crate::jobs::canonical_repo_id(&repo_url);
            if !seen.insert(key.clone()) {
                continue;
            }
            if let Some(mut repo) = existing.remove(&key) {
                let branch_changed = branch != repo.branch;
                let policy_changed = poll_override != repo.poll_override
                    || (bounds_changed && poll_override.is_none());
                if branch_changed {
                    repo.last_commit_time = None;
                }
                if branch_changed || policy_changed {
                    repo.next_poll_at = Instant::now();
                    invalidated.push(key);
                }
                repo.repo_id = repo_id;
                repo.repo_url = repo_url;
                repo.poll_override = poll_override;
                repo.branch = branch;
                self.repos.push(repo);
            } else {
                self.add_repo(repo_id, repo_url, poll_override, branch);
            }
        }
        invalidated.extend(existing.into_keys());
        invalidated
    }

    /// Compute the next poll interval for a repo using the adaptive formula.
    ///
    /// - Fixed override: always returns the fixed duration.
    /// - Never/Manual: returns `Duration::MAX` (effectively never).
    /// - Adaptive: `clamp(time_since_last_commit / 2, floor, max_poll)`.
    ///   The floor is `min_poll` (45s) normally, or 5 minutes when webhooks
    ///   are healthy.
    #[allow(dead_code, private_interfaces)]
    pub(crate) fn next_interval(&self, repo: &RepoSchedule) -> Duration {
        compute_interval(repo, self.min_poll, self.max_poll, self.webhook_healthy)
    }

    /// Return repos that are due for polling now, advancing their
    /// `next_poll_at` to the next interval.
    pub fn due_repos(&mut self) -> Vec<(String, String, Option<String>)> {
        let now = Instant::now();
        let min_poll = self.min_poll;
        let max_poll = self.max_poll;
        let webhook_healthy = self.webhook_healthy;

        self.repos
            .iter_mut()
            .filter(|r| r.next_poll_at <= now)
            .filter_map(|r| {
                let interval = compute_interval(r, min_poll, max_poll, webhook_healthy);
                // Skip repos configured to never poll.
                if interval == Duration::MAX {
                    return None;
                }
                r.next_poll_at = now + jittered(interval);
                Some((r.repo_id.clone(), r.repo_url.clone(), r.branch.clone()))
            })
            .collect()
    }

    /// Update last commit time for a repo (called after checking ls-remote).
    pub fn update_commit_time(&mut self, repo_url: &str, time: Instant) {
        let canonical = crate::jobs::canonical_repo_id(repo_url);
        if let Some(repo) = self
            .repos
            .iter_mut()
            .find(|r| crate::jobs::canonical_repo_id(&r.repo_url) == canonical)
        {
            repo.last_commit_time = Some(time);
        }
    }

    /// Remove a repo from the scheduler.
    pub fn remove_repo(&mut self, repo_url: &str) {
        let canonical = crate::jobs::canonical_repo_id(repo_url);
        self.repos
            .retain(|r| crate::jobs::canonical_repo_id(&r.repo_url) != canonical);
    }

    /// Number of tracked repos.
    pub fn repo_count(&self) -> usize {
        self.repos.len()
    }
}

/// Compute the adaptive interval for a repo given scheduler config.
/// Extracted as a free function to avoid borrow conflicts in `due_repos`.
fn compute_interval(
    repo: &RepoSchedule,
    min_poll: Duration,
    max_poll: Duration,
    webhook_healthy: bool,
) -> Duration {
    match &repo.poll_override {
        Some(PollOverride::Fixed(d)) => *d,
        Some(PollOverride::Never | PollOverride::Manual) => Duration::MAX,
        None => {
            let since_last = repo
                .last_commit_time
                .map(|t| t.elapsed())
                .unwrap_or(max_poll);
            let base = since_last.max(Duration::ZERO) / 2;
            let floor = if webhook_healthy {
                WEBHOOK_HEALTHY_FLOOR
            } else {
                min_poll
            };
            // nw-880: NOT `base.clamp(floor, max_poll)` — `Ord::clamp` panics
            // when floor > max_poll, and that can arise from a mistaken
            // config or from the 5-minute webhook-healthy floor against a
            // shorter `max_poll`. Raise to the floor, then let the
            // `max_poll` cap win, so the function is total.
            base.max(floor).min(max_poll)
        }
    }
}

/// Add jitter to an interval to prevent thundering herd.
/// Returns a value in `[interval/2, interval * 1.5)`.
fn jittered(interval: Duration) -> Duration {
    if interval >= Duration::MAX / 2 {
        return interval;
    }
    let millis = interval.as_millis() as u64;
    if millis == 0 {
        return interval;
    }
    let half = millis / 2;
    let jitter = rand::random_range(0..millis.max(1));
    Duration::from_millis(half + jitter)
}

/// Tracks incremental update counts per repo to decide when a full re-index
/// is needed.
///
/// Three triggers for full re-index:
/// 1. Proportional delta threshold: `max(150, file_count * 0.5%)`
/// 2. 0.25% random spot-check per poll cycle
/// 3. Time backstop (7 days) - handled externally by the scheduler loop
pub struct ReindexTracker {
    /// Map repo_id -> incremental update count since last full index.
    counts: HashMap<String, u32>,
    /// Map repo_id -> wall-clock time of last full re-index, as a Unix epoch
    /// timestamp (seconds). Stored as wall clock (not [`Instant`]) so the
    /// 7-day backstop survives a daemon restart — a monotonic `Instant` is
    /// meaningless across process lifetimes.
    last_full_reindex: HashMap<String, i64>,
}

/// Maximum interval between full re-indexes, in seconds (7 days). Even when
/// the count-based threshold hasn't been hit, a full re-index ensures the
/// graph doesn't silently drift from source over long periods.
const FULL_REINDEX_INTERVAL_SECS: i64 = 7 * 24 * 3600;

/// Current wall-clock time as a Unix epoch timestamp (seconds).
fn now_unix() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

impl ReindexTracker {
    pub fn new() -> Self {
        Self {
            counts: HashMap::new(),
            last_full_reindex: HashMap::new(),
        }
    }

    /// Rehydrate a tracker from persisted state (e.g. rows loaded from the
    /// job-queue's `reindex_state` table at daemon startup). Each tuple is
    /// `(repo_id, update_count, last_full_unix)`; a `None` timestamp means the
    /// repo has never had a recorded full re-index.
    pub fn from_persisted(rows: impl IntoIterator<Item = (String, u32, Option<i64>)>) -> Self {
        let mut tracker = Self::new();
        tracker.load_persisted(rows);
        tracker
    }

    /// Replace the in-memory cache with persisted state. Used to rehydrate an
    /// already-constructed tracker (e.g. inside the worker pool) at startup.
    pub fn load_persisted(&mut self, rows: impl IntoIterator<Item = (String, u32, Option<i64>)>) {
        self.counts.clear();
        self.last_full_reindex.clear();
        for (repo_id, count, last_full) in rows {
            if count > 0 {
                self.counts.insert(repo_id.clone(), count);
            }
            if let Some(ts) = last_full {
                self.last_full_reindex.insert(repo_id, ts);
            }
        }
    }

    /// Record an incremental update for a repo.
    pub fn record_incremental(&mut self, repo_id: &str) {
        *self.counts.entry(repo_id.to_string()).or_insert(0) += 1;
    }

    /// Check if a repo needs a full re-index based on the proportional
    /// threshold: `max(150, file_count * 0.5%)`, OR if more than 7 days
    /// have elapsed since the last full re-index.
    pub fn needs_full_reindex(&self, repo_id: &str, file_count: u64) -> bool {
        // Count-based threshold.
        let threshold = std::cmp::max(150, (file_count as f64 * 0.005) as u32);
        if self.counts.get(repo_id).copied().unwrap_or(0) >= threshold {
            return true;
        }
        // Time-based backstop: trigger a full re-index if the last one was
        // more than 7 days ago, compared against the wall clock so the timer
        // survives restarts. Repos that have never been reset (no entry) are
        // not triggered by time — the count threshold handles their first full
        // index, and `reset()` records the timestamp for future checks.
        match self.last_full_reindex.get(repo_id) {
            Some(last) => now_unix() - last >= FULL_REINDEX_INTERVAL_SECS,
            None => false,
        }
    }

    /// Reset the incremental count for a repo (after a full re-index).
    pub fn reset(&mut self, repo_id: &str) {
        self.counts.remove(repo_id);
        self.last_full_reindex
            .insert(repo_id.to_string(), now_unix());
    }

    /// Current incremental count for a repo.
    pub fn count(&self, repo_id: &str) -> u32 {
        self.counts.get(repo_id).copied().unwrap_or(0)
    }

    /// Wall-clock time (Unix epoch seconds) of the last full re-index for a
    /// repo, or `None` if it has never been recorded. Used to write the
    /// tracker's state through to the persisted store.
    pub fn last_full_unix(&self, repo_id: &str) -> Option<i64> {
        self.last_full_reindex.get(repo_id).copied()
    }

    /// 0.25% random spot-check: returns true with probability 1/400.
    pub fn random_spot_check() -> bool {
        rand::random_ratio(1, 400)
    }
}

impl Default for ReindexTracker {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scheduler_with_repo(last_commit_ago: Option<Duration>) -> PollScheduler {
        let mut sched = PollScheduler::new(Duration::from_secs(45), Duration::from_secs(8 * 3600));
        sched.add_repo(
            "test-repo".into(),
            "https://github.com/org/test".into(),
            None,
            None,
        );

        if let Some(ago) = last_commit_ago {
            let commit_time = Instant::now() - ago;
            sched.update_commit_time("https://github.com/org/test", commit_time);
        }

        sched
    }

    /// nw-880: `min_poll > max_poll` (and the 5-minute webhook-healthy floor
    /// above a shorter `max_poll`) used to panic `Ord::clamp`. The interval
    /// must be total, with `max_poll` as the cap.
    #[test]
    fn interval_never_panics_when_floor_exceeds_max_poll() {
        let mut sched = PollScheduler::new(Duration::from_secs(45), Duration::from_secs(30));
        sched.add_repo("r".into(), "https://example.invalid/r".into(), None, None);
        assert_eq!(
            sched.next_interval(&sched.repos[0]),
            Duration::from_secs(30)
        );
        // Healthy webhooks raise the floor to 5 minutes, above a 2-minute cap.
        let mut sched = PollScheduler::new(Duration::from_secs(45), Duration::from_secs(120));
        sched.set_webhook_healthy(true);
        sched.add_repo("r".into(), "https://example.invalid/r".into(), None, None);
        assert_eq!(
            sched.next_interval(&sched.repos[0]),
            Duration::from_secs(120)
        );
    }

    /// nw-921: registering the same repo again must not add a second schedule
    /// row; it updates the existing one and keeps its adaptive state.
    #[test]
    fn re_adding_a_repo_updates_in_place_instead_of_stacking_rows() {
        let mut sched = PollScheduler::with_defaults();
        sched.add_repo("r".into(), "https://example.invalid/r".into(), None, None);
        let committed = Instant::now();
        sched.update_commit_time("https://example.invalid/r", committed);
        for _ in 0..8 {
            sched.add_repo(
                "r".into(),
                "https://example.invalid/r".into(),
                None,
                Some("main".into()),
            );
        }
        assert_eq!(sched.repo_count(), 1, "duplicate adds must not stack rows");
        assert_eq!(sched.repos[0].branch.as_deref(), Some("main"));
        assert_eq!(sched.repos[0].last_commit_time, Some(committed));
        // A different repo is still tracked separately, and polls once per due cycle.
        sched.add_repo("s".into(), "https://example.invalid/s".into(), None, None);
        assert_eq!(sched.repo_count(), 2);
        assert_eq!(
            sched.due_repos().len(),
            2,
            "one probe per repo, not per add"
        );
    }

    /// The scheduler id is a name or URL basename, not a unique repo identity:
    /// two different repos sharing it must both stay tracked and polled.
    #[test]
    fn distinct_repos_sharing_a_basename_stay_separate_rows() {
        let mut sched = PollScheduler::with_defaults();
        sched.add_repo(
            "api".into(),
            "https://github.com/acme/api.git".into(),
            None,
            None,
        );
        sched.add_repo(
            "api".into(),
            "https://gitlab.com/vendor/api".into(),
            None,
            None,
        );
        assert_eq!(sched.repo_count(), 2);
        // `.git` / trailing-slash spellings of one repo are still the same repo.
        sched.add_repo(
            "api".into(),
            "https://github.com/acme/api/".into(),
            None,
            None,
        );
        assert_eq!(sched.repo_count(), 2);
        let urls: Vec<_> = sched
            .due_repos()
            .into_iter()
            .map(|(_, url, _)| url)
            .collect();
        assert_eq!(urls.len(), 2);
    }

    /// A re-add that carries no override must not silently reset a configured
    /// one, and a real change makes the repo due again immediately.
    #[test]
    fn re_add_keeps_the_configured_override_and_a_change_polls_at_once() {
        let mut sched = PollScheduler::with_defaults();
        let fixed = Some(PollOverride::Fixed(Duration::from_secs(3600)));
        sched.add_repo(
            "r".into(),
            "https://example.invalid/r".into(),
            fixed.clone(),
            None,
        );
        // Drain the initial due state so next_poll_at moves into the future.
        assert_eq!(sched.due_repos().len(), 1);
        assert!(sched.due_repos().is_empty());
        sched.add_repo("r".into(), "https://example.invalid/r".into(), None, None);
        assert_eq!(sched.repos[0].poll_override, fixed, "override must be kept");
        assert!(
            sched.due_repos().is_empty(),
            "an unchanged re-add must not re-poll"
        );
        sched.add_repo(
            "r".into(),
            "https://example.invalid/r".into(),
            None,
            Some("dev".into()),
        );
        assert_eq!(sched.due_repos().len(), 1, "a changed branch polls at once");
    }

    #[test]
    fn adaptive_interval_active_repo() {
        // Last commit 1 minute ago -> half = 30s -> clamped to floor 45s
        let sched = scheduler_with_repo(Some(Duration::from_secs(60)));
        let interval = sched.next_interval(&sched.repos[0]);
        assert_eq!(interval, Duration::from_secs(45));
    }

    #[test]
    fn adaptive_interval_dormant_repo() {
        // Last commit 3 days ago -> half = 1.5 days -> clamped to ceiling 8h
        let three_days = Duration::from_secs(3 * 24 * 3600);
        let sched = scheduler_with_repo(Some(three_days));
        let interval = sched.next_interval(&sched.repos[0]);
        assert_eq!(interval, Duration::from_secs(8 * 3600));
    }

    #[test]
    fn adaptive_interval_moderate() {
        // Last commit 1 hour ago -> half ~= 30 min -> within bounds
        let sched = scheduler_with_repo(Some(Duration::from_secs(3600)));
        let interval = sched.next_interval(&sched.repos[0]);
        // Allow small timing slop from elapsed() measurement
        let secs = interval.as_secs();
        assert!(
            (1799..=1801).contains(&secs),
            "expected ~1800s, got {secs}s"
        );
    }

    #[test]
    fn poll_override_fixed() {
        let mut sched = PollScheduler::new(Duration::from_secs(45), Duration::from_secs(8 * 3600));
        sched.add_repo(
            "fixed-repo".into(),
            "https://github.com/org/fixed".into(),
            Some(PollOverride::Fixed(Duration::from_secs(60))),
            None,
        );
        let interval = sched.next_interval(&sched.repos[0]);
        assert_eq!(interval, Duration::from_secs(60));
    }

    #[test]
    fn poll_override_never() {
        let mut sched = PollScheduler::new(Duration::from_secs(45), Duration::from_secs(8 * 3600));
        sched.add_repo(
            "never-repo".into(),
            "https://github.com/org/never".into(),
            Some(PollOverride::Never),
            None,
        );
        let interval = sched.next_interval(&sched.repos[0]);
        assert_eq!(interval, Duration::MAX);
    }

    #[test]
    fn committer_date_clock_drift() {
        // If last_commit_time is very recent (essentially "now"), the elapsed
        // time is near zero, so half is near zero, clamped to min_poll.
        let sched = scheduler_with_repo(Some(Duration::ZERO));
        let interval = sched.next_interval(&sched.repos[0]);
        assert_eq!(
            interval,
            Duration::from_secs(45),
            "zero elapsed clamps to floor"
        );
    }

    #[test]
    fn webhook_healthy_extends_floor() {
        // Last commit 5 min ago -> half = 2.5 min = 150s
        // With webhook healthy: floor is 300s, so clamped up to 300s
        let mut sched = scheduler_with_repo(Some(Duration::from_secs(300)));
        sched.set_webhook_healthy(true);
        let interval = sched.next_interval(&sched.repos[0]);
        assert_eq!(interval, Duration::from_secs(300));
    }

    #[test]
    fn no_commit_time_defaults_to_max() {
        // No last_commit_time -> defaults to max_poll for since_last
        // half of max_poll = 4h = 14400s
        let sched = scheduler_with_repo(None);
        let interval = sched.next_interval(&sched.repos[0]);
        assert_eq!(interval, Duration::from_secs(4 * 3600));
    }

    #[test]
    fn due_repos_skips_never() {
        let mut sched = PollScheduler::new(Duration::from_secs(45), Duration::from_secs(8 * 3600));
        sched.add_repo("repo-a".into(), "https://a.com".into(), None, None);
        sched.add_repo(
            "repo-b".into(),
            "https://b.com".into(),
            Some(PollOverride::Never),
            None,
        );

        let due = sched.due_repos();
        let ids: Vec<&str> = due.iter().map(|(id, _, _)| id.as_str()).collect();
        assert!(ids.contains(&"repo-a"), "active repo should be due");
        assert!(
            !ids.contains(&"repo-b"),
            "never-poll repo should be skipped"
        );
    }

    #[test]
    fn remove_repo_works() {
        let mut sched = PollScheduler::with_defaults();
        sched.add_repo("repo-a".into(), "https://a.com".into(), None, None);
        sched.add_repo("repo-b".into(), "https://b.com".into(), None, None);
        assert_eq!(sched.repo_count(), 2);
        sched.remove_repo("https://a.com");
        assert_eq!(sched.repo_count(), 1);
    }

    #[test]
    fn duplicate_names_do_not_alias_scheduler_mutations() {
        let mut sched = PollScheduler::with_defaults();
        let a = "https://example.invalid/org/api";
        let b = "https://example.invalid/other/api";
        sched.add_repo("api".into(), a.into(), None, None);
        sched.add_repo("api".into(), b.into(), None, None);
        let now = Instant::now();
        sched.update_commit_time(b, now);
        let unaffected_interval = sched.next_interval(&sched.repos[1]);
        assert_eq!(sched.repos[0].last_commit_time, None);
        assert_eq!(sched.repos[1].last_commit_time, Some(now));
        sched.add_repo("renamed".into(), format!("{b}.git"), None, None);
        assert_eq!(sched.repo_count(), 2);
        assert_eq!(sched.repos[1].last_commit_time, Some(now));
        sched.remove_repo(&format!("{a}.git"));
        assert_eq!(sched.repo_count(), 1);
        assert_eq!(sched.repos[0].repo_id, "renamed");
        assert_eq!(sched.repos[0].last_commit_time, Some(now));
        assert_eq!(sched.next_interval(&sched.repos[0]), unaffected_interval);
    }

    #[test]
    fn reload_preserves_unaffected_same_named_repository_and_invalidates_changed_policy() {
        let mut sched = PollScheduler::with_defaults();
        let a = "https://example.invalid/org/api";
        let b = "https://example.invalid/other/api";
        for url in [a, b] {
            sched.add_repo("api".into(), url.into(), None, Some("main".into()));
        }
        let now = Instant::now();
        sched.update_commit_time(b, now);
        assert_eq!(sched.due_repos().len(), 2);
        let before = sched.repos[1].next_poll_at;
        let interval = sched.next_interval(&sched.repos[1]);
        let invalidated = sched.reload_config(
            vec![("api".into(), format!("{b}.git"), None, Some("main".into()))],
            None,
            None,
        );
        assert_eq!(invalidated, vec![a.to_string()]);
        assert_eq!(sched.repo_count(), 1);
        assert_eq!(sched.repos[0].next_poll_at, before);
        assert_eq!(sched.repos[0].last_commit_time, Some(now));
        assert_eq!(sched.next_interval(&sched.repos[0]), interval);
        assert!(sched.due_repos().is_empty());

        let invalidated = sched.reload_config(
            vec![(
                "api".into(),
                b.into(),
                Some(PollOverride::Never),
                Some("dev".into()),
            )],
            None,
            None,
        );
        assert_eq!(invalidated, vec![b.to_string()]);
        assert!(sched.repos[0].last_commit_time.is_none());
        assert!(sched.due_repos().is_empty());
        assert_eq!(
            sched.reload_config(
                vec![("api".into(), b.into(), None, Some("dev".into()))],
                None,
                None,
            ),
            vec![b.to_string()]
        );
        assert_eq!(
            sched.due_repos().len(),
            1,
            "reload can remove a fixed policy"
        );
    }

    // --- ReindexTracker tests ---

    #[test]
    fn threshold_small_repo() {
        // 100 files -> 100 * 0.005 = 0.5 -> max(150, 0) = 150
        let tracker = ReindexTracker::new();
        assert!(!tracker.needs_full_reindex("repo", 100));
    }

    #[test]
    fn threshold_large_repo() {
        // 50000 files -> 50000 * 0.005 = 250 -> max(150, 250) = 250
        let mut tracker = ReindexTracker::new();
        for _ in 0..249 {
            tracker.record_incremental("repo");
        }
        assert!(!tracker.needs_full_reindex("repo", 50_000));
        tracker.record_incremental("repo");
        assert!(tracker.needs_full_reindex("repo", 50_000));
    }

    #[test]
    fn threshold_floor_at_150() {
        // Even with 1000 files (1000 * 0.005 = 5), floor is 150
        let mut tracker = ReindexTracker::new();
        for _ in 0..149 {
            tracker.record_incremental("repo");
        }
        assert!(!tracker.needs_full_reindex("repo", 1000));
        tracker.record_incremental("repo");
        assert!(tracker.needs_full_reindex("repo", 1000));
    }

    #[test]
    fn record_and_check() {
        let mut tracker = ReindexTracker::new();
        assert_eq!(tracker.count("repo"), 0);

        tracker.record_incremental("repo");
        tracker.record_incremental("repo");
        assert_eq!(tracker.count("repo"), 2);

        tracker.reset("repo");
        assert_eq!(tracker.count("repo"), 0);
    }

    #[test]
    fn spot_check_probability() {
        // Run 100_000 trials, expect ~250 hits (0.25%).
        let mut hits = 0;
        for _ in 0..100_000 {
            if ReindexTracker::random_spot_check() {
                hits += 1;
            }
        }
        // Expected: 250. Allow wide tolerance for statistical safety.
        assert!(
            hits > 50 && hits < 600,
            "spot check hits {hits} outside expected range"
        );
    }

    #[test]
    fn multiple_repos_independent() {
        let mut tracker = ReindexTracker::new();
        for _ in 0..150 {
            tracker.record_incremental("repo-a");
        }
        assert!(tracker.needs_full_reindex("repo-a", 100));
        assert!(!tracker.needs_full_reindex("repo-b", 100));
    }

    #[test]
    fn reset_records_wall_clock_and_does_not_immediately_retrigger() {
        let mut tracker = ReindexTracker::new();
        tracker.reset("repo");
        // A fresh reset stamps "now", so the 7-day backstop must not fire.
        assert!(!tracker.needs_full_reindex("repo", 100));
        assert!(
            tracker.last_full_unix("repo").is_some(),
            "reset should stamp a wall-clock timestamp"
        );
    }

    #[test]
    fn rehydrate_restores_count_and_last_full() {
        let last_full = now_unix() - 3600; // 1 hour ago
        let tracker =
            ReindexTracker::from_persisted([("repo".to_string(), 42u32, Some(last_full))]);
        assert_eq!(tracker.count("repo"), 42);
        assert_eq!(tracker.last_full_unix("repo"), Some(last_full));
        // 1 hour ago is well within the 7-day window — no forced full.
        assert!(!tracker.needs_full_reindex("repo", 100));
    }

    #[test]
    fn rehydrated_at_threshold_count_triggers_full() {
        // A restored count at/over the floor threshold must still force a full.
        let tracker = ReindexTracker::from_persisted([("repo".to_string(), 150u32, None)]);
        assert!(tracker.needs_full_reindex("repo", 100));
    }

    #[test]
    fn rehydrated_old_last_full_triggers_time_backstop() {
        // Persisted last_full 8 days ago should fire the wall-clock backstop
        // even with a zero update count.
        let eight_days_ago = now_unix() - 8 * 24 * 3600;
        let tracker =
            ReindexTracker::from_persisted([("repo".to_string(), 0u32, Some(eight_days_ago))]);
        assert!(
            tracker.needs_full_reindex("repo", 100),
            "7-day wall-clock backstop should fire from a persisted old last_full"
        );
    }
}
