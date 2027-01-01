//! Host-agnostic repository and project-metadata authorization core.
//!
//! This is the mechanism + enforcement primitive only — no MCP/daemon wiring.
//! It answers which repos and project metadata a caller may see, and how to
//! redact repo-attributed graph results down to that set.
//!
//! ## Why key on `repo_uid`
//!
//! Visibility is resolved against NestWeaver's own `repo_uid`, never a host or
//! host-API concept. An operator writes glob patterns against a repo's `url` or
//! `uid` (e.g. `github.com/acme/*`, `*/billing-*`, or a raw repo_uid); those
//! patterns are resolved to concrete `repo_uid`s against the known repo set.
//! Enforcement then works purely in `repo_uid` space, so it is agnostic to
//! whichever forge or API the repos actually came from.
//!
//! ## Fail-closed
//!
//! When a policy is *enabled* (at least one rule exists), an unknown identity
//! resolves to [`VisibleRepos::Only`] over the empty set — the caller sees
//! nothing cross-repo. When no policy is configured the source is *disabled*
//! and everyone resolves to [`VisibleRepos::All`], preserving the historical
//! single-trust-domain behavior (redaction becomes a no-op → zero behavior
//! change).

use std::collections::{HashMap, HashSet};

use nestweaver_schema::Repo;

use crate::blast_radius::BlastRadiusResult;

/// The caller's identity, as resolved by the host before authorization runs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Identity {
    /// The admin token — sees everything.
    Admin,
    /// A query bearer token (its value is the identity key).
    Token(String),
    /// No/unknown credential.
    Anonymous,
}

/// The repos an identity may see, resolved against the known repo set.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VisibleRepos {
    /// No scoping — the caller sees every repo (single-trust-domain default).
    All,
    /// The caller may see only these repo_uids.
    Only(HashSet<String>),
}

impl VisibleRepos {
    /// Whether a symbol/edge in `repo_uid` is visible.
    ///
    /// An empty `repo_uid` (the local repo under review) is allowed. Callers
    /// whose data source can also use empty for unresolved ownership must first
    /// require separate positive provenance; blast-radius affected rows do so.
    pub fn allows(&self, repo_uid: &str) -> bool {
        match self {
            VisibleRepos::All => true,
            VisibleRepos::Only(s) => repo_uid.is_empty() || s.contains(repo_uid),
        }
    }
}

/// Whether a *repo itself* (not one of its unresolved-ownership rows) is
/// visible to `visible`.
///
/// Deliberately NOT `visible.is_none_or(|scope| scope.allows(repo_uid))`,
/// even though that reads as equivalent: [`VisibleRepos::allows`]'s
/// empty-`repo_uid` early return is a design for unresolved SYMBOL/EDGE
/// ownership rows (a blast-radius affected row with no known owner still
/// passes), not for a candidate REPO in a resolver's own list — a real
/// `Repo.uid` is never empty, so the two spellings agree in practice, but
/// this one fails closed on that case instead of silently reproducing
/// `allows`'s row-level exemption for a repo-level question. One predicate,
/// reused by every repo-candidate filter (`node_scope::resolve_repo_filter`
/// and the 20+ dispatch-time call sites in `nestweaver-mcp`) rather than two
/// spellings of the same intent drifting apart.
pub fn repo_is_visible(repo_uid: &str, visible: Option<&VisibleRepos>) -> bool {
    match visible {
        Some(VisibleRepos::Only(_)) => {
            !repo_uid.is_empty() && visible.is_some_and(|scope| scope.allows(repo_uid))
        }
        _ => true,
    }
}

/// The permission source (policy decision point).
///
/// Implementations MUST fail closed: an unknown identity under an *enabled*
/// policy resolves to [`VisibleRepos::Only`] over the empty set.
pub trait PermissionSource: Send + Sync {
    /// The repos this identity may see, resolved against the known repo set.
    fn visible_repos(&self, identity: &Identity, repos: &[Repo]) -> VisibleRepos;

    /// Whether resolving this identity can produce any repository visibility.
    /// Implementations may use this to return an empty listing without
    /// consulting the repository inventory. The conservative default keeps
    /// custom sources functional.
    fn has_repo_grant(&self, _identity: &Identity) -> bool {
        true
    }

    /// Project metadata requires an explicit project UID grant whenever a
    /// policy is enabled. Repo grants do not imply access to project names or
    /// summaries. The default preserves legacy unrestricted behavior when no
    /// policy exists and otherwise fails closed for implementations that have
    /// not added project grants.
    fn visible_projects(&self, identity: &Identity) -> VisibleProjects {
        if !self.is_enabled() || matches!(identity, Identity::Admin) {
            VisibleProjects::All
        } else {
            VisibleProjects::Only(HashSet::new())
        }
    }

    /// Whether any policy is actually configured. A disabled source resolves
    /// every identity to [`VisibleRepos::All`], letting callers skip per-request
    /// work (e.g. listing repos and running redaction) entirely. Defaults to
    /// enabled; disabled sources override.
    fn is_enabled(&self) -> bool {
        true
    }
}

/// Machine-readable ServeUi refusal for active repository or project authorization.
pub const LOOPBACK_UI_AUTHORIZATION_REFUSED: &str = "authorization_policy_enabled";

/// Consistent guidance for CLI and daemon startup refusals.
pub fn loopback_ui_refusal(
    source: &dyn PermissionSource,
    config: Option<&crate::config::AuthzConfig>,
) -> Option<&'static str> {
    (source.is_enabled() && !config.is_some_and(|authz| authz.allow_unrestricted_loopback_ui))
        .then_some(
            "The loopback web UI cannot start because this instance has repository or project authorization rules. The UI serves data without checking those rules. Use an authorized CLI or MCP client. To deliberately allow unrestricted loopback access, set allow_unrestricted_loopback_ui = true under [authz] in the instance config and restart the daemon if running.",
        )
}

/// The projects whose metadata an identity may see.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VisibleProjects {
    /// No project scoping; used by the admin and legacy unrestricted mode.
    All,
    /// Explicitly granted project UIDs only.
    Only(HashSet<String>),
}

impl VisibleProjects {
    pub fn allows(&self, project_uid: &str) -> bool {
        match self {
            Self::All => true,
            Self::Only(uids) => uids.contains(project_uid),
        }
    }
}

/// Match a single glob pattern against a candidate string.
///
/// Uses the same `globset` matcher the rest of the engine relies on. A pattern
/// that fails to compile matches nothing (an operator typo cannot silently
/// widen visibility).
fn pattern_matches(pattern: &str, candidate: &str) -> bool {
    match globset::Glob::new(pattern) {
        Ok(g) => g.compile_matcher().is_match(candidate),
        Err(_) => false,
    }
}

/// Whether any of `patterns` matches this repo's `url` or `uid`.
fn repo_matches_any(repo: &Repo, patterns: &[String]) -> bool {
    patterns
        .iter()
        .any(|p| pattern_matches(p, &repo.url) || pattern_matches(p, &repo.uid))
}

/// v1 permission source — static, admin-declared, host-agnostic.
///
/// Repo rules map a query token to repo glob patterns matched against each
/// repo's `url` OR `uid`, resolved to concrete `repo_uid`s. Project rules map
/// tokens to exact project UIDs. Both maps empty ⇒ disabled ⇒ historical
/// unrestricted behavior.
pub struct StaticConfigPermissionSource {
    /// token -> list of repo glob patterns (matched against `Repo.url` and `Repo.uid`).
    rules: HashMap<String, Vec<String>>,
    /// token -> exact project UIDs. Project identity is instance-qualified;
    /// patterns are intentionally unsupported so grants cannot spill to
    /// another instance or to projects created later.
    project_rules: HashMap<String, Vec<String>>,
}

impl StaticConfigPermissionSource {
    /// Build a source from a token → glob-patterns map.
    pub fn new(rules: HashMap<String, Vec<String>>) -> Self {
        Self {
            rules,
            project_rules: HashMap::new(),
        }
    }

    /// Add explicit exact-UID project grants without changing repo grants.
    pub fn with_project_rules(mut self, project_rules: HashMap<String, Vec<String>>) -> Self {
        self.project_rules = project_rules;
        self
    }

    /// Resolve a list of glob patterns to the concrete visible repo_uids.
    fn resolve(&self, patterns: &[String], repos: &[Repo]) -> VisibleRepos {
        let visible: HashSet<String> = repos
            .iter()
            .filter(|r| repo_matches_any(r, patterns))
            .map(|r| r.uid.clone())
            .collect();
        VisibleRepos::Only(visible)
    }
}

impl PermissionSource for StaticConfigPermissionSource {
    /// No repo or project rules ⇒ disabled ⇒ everyone is [`VisibleRepos::All`].
    fn is_enabled(&self) -> bool {
        !self.rules.is_empty() || !self.project_rules.is_empty()
    }

    fn visible_repos(&self, identity: &Identity, repos: &[Repo]) -> VisibleRepos {
        // Disabled (no rules) ⇒ All for everyone (backward-compatible).
        if !self.is_enabled() {
            return VisibleRepos::All;
        }
        match identity {
            Identity::Admin => VisibleRepos::All,
            Identity::Token(t) => match self.rules.get(t) {
                Some(patterns) => self.resolve(patterns, repos),
                // Fail closed: enabled policy + unknown token ⇒ nothing.
                None => VisibleRepos::Only(HashSet::new()),
            },
            Identity::Anonymous => VisibleRepos::Only(HashSet::new()),
        }
    }

    fn has_repo_grant(&self, identity: &Identity) -> bool {
        if !self.is_enabled() || matches!(identity, Identity::Admin) {
            return true;
        }
        match identity {
            Identity::Token(token) => self
                .rules
                .get(token)
                .is_some_and(|patterns| !patterns.is_empty()),
            Identity::Admin | Identity::Anonymous => false,
        }
    }

    fn visible_projects(&self, identity: &Identity) -> VisibleProjects {
        if !self.is_enabled() || matches!(identity, Identity::Admin) {
            return VisibleProjects::All;
        }
        let patterns = match identity {
            Identity::Token(token) => self.project_rules.get(token),
            Identity::Admin | Identity::Anonymous => None,
        };
        VisibleProjects::Only(patterns.cloned().unwrap_or_default().into_iter().collect())
    }
}

/// Redact a blast-radius result to the caller's visible repos (R9b leakage
/// suppression, the policy enforcement point).
///
/// Silent by design: naming a hidden repo — even to say it was redacted — would
/// itself leak its existence, so no notification is added. A no-op when
/// `visible` is [`VisibleRepos::All`] (the disabled-policy / single-trust-domain
/// path), which is what preserves zero behavior change for existing callers.
///
/// `repos` is retained in the signature for caller compatibility. Authorization
/// deliberately does not consult display labels: org items carry stable source
/// and destination repo UIDs and legacy/unattributed rows fail closed.
pub fn redact_blast_radius_for_visibility(
    result: &mut BlastRadiusResult,
    visible: &VisibleRepos,
    _repos: &[Repo],
) {
    // All ⇒ nothing is hidden; leave the result byte-for-byte unchanged.
    let visible_only = match visible {
        VisibleRepos::All => return,
        VisibleRepos::Only(_) => visible,
    };

    // Affected traversal rows need positive ownership provenance in addition
    // to a repo UID. An empty UID can mean a genuinely local symbol or a failed
    // enrichment; only a successful authoritative lookup distinguishes them.
    result
        .affected_symbols
        .retain(|s| s.ownership_resolved && visible_only.allows(&s.repo_uid));

    // Changed symbols come directly from a successful `symbols_in_file[_in_repo]`
    // lookup and have no scan-data fallback/enrichment path. Their empty UID is
    // therefore positively resolved local ownership rather than unknown.
    result
        .changed_symbols
        .retain(|s| visible_only.allows(&s.repo_uid));
    result.affected_symbol_count = result.affected_symbols.len();
    // nw-113: a top-level-only file's callees, under the same rule as the
    // affected rows.
    result
        .top_level_callees
        .retain(|s| s.ownership_resolved && visible_only.allows(&s.repo_uid));

    // Org items reference both a source/change repo and a destination/affected
    // repo. Authorize exclusively by their stable UIDs: display URLs/names may
    // collide and are presentation-only. Legacy items lack one or both UIDs and
    // therefore fail closed under an enabled policy.
    let item_visible = |item: &crate::blast_radius::OrgImpactItem| -> bool {
        !item.change_repo_uid.is_empty()
            && !item.affected_repo_uid.is_empty()
            && visible_only.allows(&item.change_repo_uid)
            && visible_only.allows(&item.affected_repo_uid)
    };

    if let Some(org) = result.org_wide.as_mut() {
        org.breaking.retain(&item_visible);
        org.warnings.retain(&item_visible);
        org.info.retain(&item_visible);

        // Recompute impacted_repos to the surviving visible display labels,
        // de-duplicated and order-preserving.
        let mut seen: HashSet<String> = HashSet::new();
        let mut impacted: Vec<String> = Vec::new();
        for item in org
            .breaking
            .iter()
            .chain(org.warnings.iter())
            .chain(org.info.iter())
        {
            if seen.insert(item.affected_repo.clone()) {
                impacted.push(item.affected_repo.clone());
            }
        }
        org.impacted_repos = impacted;

        // Everything empty ⇒ the org-wide view reveals nothing; drop it.
        if org.breaking.is_empty()
            && org.warnings.is_empty()
            && org.info.is_empty()
            && org.impacted_repos.is_empty()
        {
            result.org_wide = None;
        }
    }

    // Coverage names repos by repo_uid directly.
    result
        .coverage
        .repos_in_scope
        .retain(|uid| visible_only.allows(uid));
    result
        .coverage
        .repos_not_indexed
        .retain(|uid| visible_only.allows(uid));
    result
        .coverage
        .stale_repos
        .retain(|sr| visible_only.allows(&sr.repo_uid));
    result
        .resolver_stale_repos
        .retain(|uid| visible_only.allows(uid));

    // affected_clusters is a graph-wide (potentially cross-repo) aggregate: each
    // cluster's `total_count` is its full size and `name` can be derived from a
    // hidden repo's paths — both leak. We lack the clustering here to re-attribute
    // counts to the visible subset, so we suppress it entirely (fail closed)
    // rather than emit numbers/names that encode hidden-repo membership.
    result.affected_clusters.clear();

    // Co-change rows currently carry paths and cardinalities but no repo UID.
    // Until the sidecar format can prove ownership, fail closed under scoping.
    result.cochanged_files.clear();

    // Notification detail may contain symbol names, paths, or raw store errors.
    // Preserve the stable descriptor and severity for machine handling, retain
    // the detail in server-side logs, and expose only a fixed generic message.
    for notification in &mut result.notifications {
        tracing::debug!(
            descriptor = %notification.descriptor,
            level = ?notification.level,
            detail = %notification.message,
            "redacting blast-radius notification detail for a restricted response"
        );
        // The cluster coverage severity also depends on the unredacted
        // membership set. Preserve the pre-coverage advisory for this route.
        if notification.descriptor == "clusters-stale" {
            notification.level = crate::blast_radius::NotificationLevel::Note;
        }
        notification.message =
            "blast-radius analysis details withheld by repository visibility policy".to_string();
    }

    // Regenerate the human summary from the REDACTED vecs. The baked-in string
    // embedded pre-redaction counts (transitively-affected + clusters), which
    // both disagreed with the redacted `affected_symbols` and leaked the
    // magnitude of hidden-repo impact. Distinct changed files are recomputed from
    // the surviving changed symbols (the caller's own diff — not a leak).
    let changed_files = result
        .changed_symbols
        .iter()
        .map(|s| s.file_path.as_str())
        .collect::<HashSet<&str>>()
        .len();
    result.summary = crate::blast_radius::render_blast_summary(
        result.changed_symbols.len(),
        changed_files,
        result.affected_symbol_count,
        result.affected_clusters.len(),
        result.risk_level,
        result.status,
    );

    // risk_level, gate_state, status, blind_spots, analysis_direction, and
    // coverage.traversal_truncated are intentionally NOT redacted.
    //
    // The gate verdict must reflect the TRUE risk of the change. Recomputing it
    // from only the visible subset could report "safe" while real impact lives in
    // a hidden repo — reintroducing exactly the false-safe (D3) this system
    // exists to prevent. This is a deliberate, documented trade-off: risk_level /
    // gate_state carry a low-bandwidth signal of aggregate hidden risk in
    // exchange for never under-reporting danger. status/blind_spots/direction
    // name no repos; we add no notification that would reveal a hidden repo.
}

/// nw-043: how an enabled authz policy responds to the repo listing.
/// - `Resolve(repos)` → resolve visibility (an empty store legitimately
///   resolves to "nothing visible" — fail closed, unchanged).
/// - `FailLoud(_)`    → the caller must FAIL LOUD (Unavailable), never serve a
///   silently-redacted 200: a transient store error is indistinguishable from
///   the nw-043 isolation anomaly, and silent full redaction reads as a valid
///   empty result.
#[derive(Debug)]
pub enum AuthzRepoListing {
    /// Both/either listing attempt succeeded — resolve visibility against it.
    Resolve(Vec<Repo>),
    /// Both listing attempts errored — the boundary must fail the request.
    FailLoud(String),
}

/// Classify the outcome of the per-request authz repo listing (nw-043).
///
/// Pure policy decision, unit-testable without fault-injecting the store. The
/// `retry` closure is invoked ONLY when the first attempt errored (a single
/// retry to ride out a transient store anomaly); for an `Ok` first attempt it
/// is never called — lazy evaluation is enforced by the `FnOnce` type. On a
/// double failure both errors are logged server-side and the client-facing
/// message stays generic (no store internals leak).
pub fn classify_repo_listing(
    result: Result<Vec<Repo>, nestweaver_store::StoreError>,
    retry: impl FnOnce() -> Result<Vec<Repo>, nestweaver_store::StoreError>,
) -> AuthzRepoListing {
    match result {
        Ok(repos) => AuthzRepoListing::Resolve(repos),
        Err(first) => match retry() {
            Ok(repos) => {
                tracing::error!(
                    "authz: list_repos failed then succeeded on retry (nw-043 anomaly \
                     candidate): first error: {first:#}"
                );
                AuthzRepoListing::Resolve(repos)
            }
            Err(second) => {
                tracing::error!(
                    "authz: repo listing failed twice; first: {first:#}; second: {second:#}"
                );
                AuthzRepoListing::FailLoud("authz repo listing unavailable".to_string())
            }
        },
    }
}

/// Which vaults a caller may read.
///
/// `[authz]` rules grant repositories only, so a repository-restricted caller
/// ([`VisibleRepos::Only`]) reads no vault at all; every other caller reads
/// every vault. It is an enum, not a bool, so that a future per-vault grant
/// adds a variant and the compiler then forces every `match` to be revisited.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VaultVisibility {
    /// No vault scoping: the caller reads every vault.
    All,
    /// The caller reads no vault.
    None,
}

impl VaultVisibility {
    /// Derive vault visibility from the caller's repository visibility.
    pub fn for_caller(visible: Option<&VisibleRepos>) -> Self {
        match visible {
            Some(VisibleRepos::Only(_)) => VaultVisibility::None,
            None | Some(VisibleRepos::All) => VaultVisibility::All,
        }
    }
}

/// Startup advisories for an enabled `[authz]` policy on a server that serves
/// vaults. Pure: it never takes a token, so no line can carry one. `enabled`
/// is whether the policy has any rule; `rule_patterns` are the glob patterns
/// of every rule. Returns nothing when the policy is disabled or no vault is
/// served.
pub fn vault_policy_notice<'a>(
    enabled: bool,
    vaults: &[nestweaver_schema::Vault],
    rule_patterns: impl Iterator<Item = &'a str>,
    repos: &[Repo],
) -> Vec<String> {
    if !enabled || vaults.is_empty() {
        return Vec::new();
    }
    let mut lines = vec![format!(
        "[authz] is enabled and this server serves {} vault(s): vault notes, tags, links and \
         document statistics are now available to the admin token only. The query token and \
         unauthenticated callers are refused by note_get, backlinks, brain_broken_links, \
         brain_orphan_documents, brain_topic_clusters, brain_tag_graph, brain_doc_stats and the \
         brain_memory_* tools (and the matching gRPC RPCs and ListVaultsJson), \
         and brain_search returns code symbols only. [authz] rules grant repositories, not \
         vaults; per-vault grants are not available in this release. See \
         docs/guide/instance-config.md, \"[authz]\".",
        vaults.len()
    )];
    let mut seen = HashSet::new();
    for pattern in rule_patterns {
        if !seen.insert(pattern.to_string()) {
            continue;
        }
        let matches_repo = repos
            .iter()
            .any(|repo| pattern_matches(pattern, &repo.url) || pattern_matches(pattern, &repo.uid));
        if matches_repo {
            continue;
        }
        for vault in vaults {
            if pattern_matches(pattern, &vault.uid)
                || pattern_matches(pattern, &vault.name)
                || pattern_matches(pattern, &vault.root_path)
            {
                lines.push(format!(
                    "[authz] rule pattern \"{pattern}\" matches no repository but matches vault \
                     \"{}\"; [authz] rules do not grant vault access, so this vault stays hidden \
                     from the query token.",
                    vault.name
                ));
            }
        }
    }
    lines
}

/// Strip local locations and URL credentials from a repository URL returned to
/// a repository-restricted caller. Only `http`, `https`, `ssh` and `git` URLs
/// with a host survive, without userinfo, query or fragment; every other form
/// (file URLs, bare paths, scp-style remotes) is withheld as `""` (nw-dpj7).
pub fn restricted_repo_url(raw: &str) -> String {
    let Ok(mut url) = url::Url::parse(raw) else {
        return String::new();
    };
    if !matches!(url.scheme(), "http" | "https" | "ssh" | "git") || url.host_str().is_none() {
        return String::new();
    }
    let _ = url.set_username("");
    let _ = url.set_password(None);
    url.set_query(None);
    url.set_fragment(None);
    url.to_string()
}

/// The URL `RepoStates` gives a repository-restricted caller. It is
/// [`restricted_repo_url`], except that an scp-style remote
/// (`[user@]host:path`) is rewritten to its credential-free `ssh://host/path`
/// form rather than withheld, so the hybrid client's `normalized_repo_key`
/// still pairs it with a local checkout of the same remote. File URLs, bare
/// paths and scp remotes with an absolute or home path stay withheld as `""`,
/// because they name host layout (nw-dpj7).
pub fn restricted_repo_match_url(raw: &str) -> String {
    let scrubbed = restricted_repo_url(raw);
    if !scrubbed.is_empty() {
        return scrubbed;
    }
    scp_remote_as_ssh_url(raw).unwrap_or_default()
}

/// `[user@]host:path` as `ssh://host/path`, without the user and without any
/// query or fragment. `None` for anything that is not a relative scp remote.
fn scp_remote_as_ssh_url(raw: &str) -> Option<String> {
    if raw.contains("://") {
        return None;
    }
    let (authority, path) = raw.split_once(':')?;
    let host = authority
        .rsplit_once('@')
        .map_or(authority, |(_, host)| host);
    if host.is_empty() || host.contains('/') || host.contains('\\') {
        return None;
    }
    let path = path.split(['?', '#']).next().unwrap_or(path);
    if path.is_empty() || path.starts_with('/') || path.starts_with('~') || path.starts_with('\\') {
        return None;
    }
    Some(format!("ssh://{host}/{path}"))
}

/// Derive a display name for a repository-restricted caller without carrying
/// URL credentials or query and fragment text. Explicit configured names
/// remain user-facing labels (nw-dpj7).
pub fn restricted_repo_display_name(repo: &Repo) -> String {
    if let Some(name) = repo.name.as_ref() {
        return name.clone();
    }
    let raw = repo.url.split(['?', '#']).next().unwrap_or(&repo.url);
    let safe_source = if let Ok(url) = url::Url::parse(raw) {
        let path = url.path().trim_end_matches('/');
        if path.is_empty() {
            url.host_str().unwrap_or("repo").to_string()
        } else {
            path.to_string()
        }
    } else if let Some((_, host_or_path)) = raw.rsplit_once('@') {
        host_or_path.to_string()
    } else {
        raw.to_string()
    };
    let mut safe_repo = repo.clone();
    safe_repo.url = safe_source;
    crate::repo_display_name(&safe_repo)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::blast_radius::{
        AffectedCluster, AffectedSymbol, AnalysisStatus, BlastRadiusOptions, ChangedSymbol,
        CoChangedFile, Coverage, Notification, NotificationLevel, OrgImpactItem, OrgWideImpact,
        StaleRepo, analyze_blast_radius,
    };
    use crate::process::RiskLevel;
    use nestweaver_schema::{EdgeType, ResolvedEdge, Symbol, SymbolKind, Visibility};
    use nestweaver_store::GraphStore;

    fn repo(uid: &str, url: &str) -> Repo {
        Repo {
            uid: uid.to_string(),
            url: url.to_string(),
            indexed_sha: String::new(),
            staleness_commits_behind: 0,
            instance_id: String::new(),
            name: None,
            root_path: None,
        }
    }

    fn only(uids: &[&str]) -> VisibleRepos {
        VisibleRepos::Only(uids.iter().map(|s| s.to_string()).collect())
    }

    #[test]
    fn restricted_repo_url_drops_userinfo_query_and_fragment() {
        assert_eq!(
            restricted_repo_url("https://u:p@h/o/r.git?x=1#f"),
            "https://h/o/r.git"
        );
        assert_eq!(
            restricted_repo_url("ssh://git@h/o/r.git"),
            "ssh://h/o/r.git"
        );
    }

    #[test]
    fn restricted_repo_url_withholds_local_and_scp_forms() {
        assert_eq!(restricted_repo_url("file:///srv/checkouts/r"), "");
        assert_eq!(restricted_repo_url("/srv/checkouts/r"), "");
        assert_eq!(restricted_repo_url("git@h:o/r.git"), "");
    }

    #[test]
    fn restricted_repo_match_url_keeps_scp_remotes_matchable() {
        assert_eq!(
            restricted_repo_match_url("git@h:o/r.git"),
            "ssh://h/o/r.git"
        );
        assert_eq!(
            restricted_repo_match_url("deploy@h:o/r.git?x=1#f"),
            "ssh://h/o/r.git"
        );
        for raw in ["git@h:o/r.git", "deploy@h:o/r.git?x=1#f"] {
            assert_eq!(
                nestweaver_schema::normalized_repo_key(&restricted_repo_match_url(raw)),
                nestweaver_schema::normalized_repo_key(raw),
                "{raw}"
            );
        }
        assert_eq!(restricted_repo_match_url("git@h:/srv/r.git"), "");
        assert_eq!(restricted_repo_match_url("git@h:~/r.git"), "");
        assert_eq!(restricted_repo_match_url("file:///srv/r"), "");
        assert_eq!(restricted_repo_match_url("/srv/r"), "");
        assert_eq!(
            restricted_repo_match_url("https://u:p@h/o/r.git?x"),
            "https://h/o/r.git"
        );
        // The ListReposJson form is unchanged: it still withholds scp remotes.
        assert_eq!(restricted_repo_url("git@h:o/r.git"), "");
    }

    #[test]
    fn restricted_repo_display_name_carries_no_credentials_or_query() {
        let unnamed = repo("r1", "https://deploy:secret@h/o/r.git?token=q#f");
        let name = restricted_repo_display_name(&unnamed);
        assert!(!name.is_empty());
        assert!(!name.contains('@'), "{name}");
        assert!(!name.contains("secret"), "{name}");
        assert!(!name.contains("token"), "{name}");
        assert!(!name.contains('?'), "{name}");

        let mut named = repo("r2", "https://deploy:secret@h/o/r.git");
        named.name = Some("configured".to_string());
        assert_eq!(restricted_repo_display_name(&named), "configured");
    }

    // --- VisibleRepos::allows ------------------------------------------------

    #[test]
    fn allows_all_permits_everything_including_empty() {
        let v = VisibleRepos::All;
        assert!(v.allows("repo:a"));
        assert!(v.allows("repo:b"));
        assert!(v.allows(""));
    }

    #[test]
    fn allows_only_scopes_but_keeps_empty() {
        let v = only(&["repo:a"]);
        assert!(v.allows("repo:a"));
        assert!(!v.allows("repo:b"));
        // Empty repo_uid represents the local repo at this primitive layer.
        // Ambiguous affected rows require provenance in the redactor itself.
        assert!(v.allows(""));
    }

    // --- StaticConfigPermissionSource ---------------------------------------

    #[test]
    fn disabled_source_is_all_for_every_identity() {
        let src = StaticConfigPermissionSource::new(HashMap::new());
        assert!(!src.is_enabled());
        let repos = [repo("repo:a", "github.com/acme/billing")];
        assert_eq!(
            src.visible_repos(&Identity::Admin, &repos),
            VisibleRepos::All
        );
        assert_eq!(
            src.visible_repos(&Identity::Token("t".into()), &repos),
            VisibleRepos::All
        );
        assert_eq!(
            src.visible_repos(&Identity::Anonymous, &repos),
            VisibleRepos::All
        );
    }

    #[test]
    fn enabled_admin_sees_all() {
        let mut rules = HashMap::new();
        rules.insert("t".to_string(), vec!["github.com/acme/*".to_string()]);
        let src = StaticConfigPermissionSource::new(rules);
        assert!(src.is_enabled());
        let repos = [repo("repo:a", "github.com/acme/billing")];
        assert_eq!(
            src.visible_repos(&Identity::Admin, &repos),
            VisibleRepos::All
        );
    }

    #[test]
    fn project_metadata_requires_an_exact_grant_and_does_not_imply_repo_access() {
        let src = StaticConfigPermissionSource::new(HashMap::new()).with_project_rules(
            [("token".into(), vec!["proj:default:alpha".into()])]
                .into_iter()
                .collect(),
        );
        assert!(
            src.is_enabled(),
            "project-only rules enable fail-closed policy"
        );
        assert_eq!(
            src.visible_projects(&Identity::Token("token".into())),
            VisibleProjects::Only(["proj:default:alpha".into()].into_iter().collect())
        );
        assert_eq!(
            src.visible_projects(&Identity::Anonymous),
            VisibleProjects::Only(HashSet::new())
        );
        assert_eq!(
            src.visible_repos(&Identity::Token("token".into()), &[]),
            VisibleRepos::Only(HashSet::new()),
            "project grants do not imply repo grants"
        );
        assert_eq!(src.visible_projects(&Identity::Admin), VisibleProjects::All);
        let legacy = StaticConfigPermissionSource::new(HashMap::new());
        assert_eq!(
            legacy.visible_projects(&Identity::Anonymous),
            VisibleProjects::All
        );
    }

    #[test]
    fn known_token_resolves_glob_against_url() {
        let mut rules = HashMap::new();
        rules.insert("t".to_string(), vec!["github.com/acme/*".to_string()]);
        let src = StaticConfigPermissionSource::new(rules);
        let repos = [
            repo("repo:a", "github.com/acme/billing"),
            repo("repo:b", "github.com/other/svc"),
        ];
        let v = src.visible_repos(&Identity::Token("t".into()), &repos);
        assert_eq!(v, only(&["repo:a"]));
    }

    #[test]
    fn known_token_resolves_pattern_against_raw_uid() {
        let mut rules = HashMap::new();
        // A raw repo_uid as the pattern matches that repo's uid directly.
        rules.insert("t".to_string(), vec!["repo:b".to_string()]);
        let src = StaticConfigPermissionSource::new(rules);
        let repos = [
            repo("repo:a", "github.com/acme/billing"),
            repo("repo:b", "github.com/other/svc"),
        ];
        let v = src.visible_repos(&Identity::Token("t".into()), &repos);
        assert_eq!(v, only(&["repo:b"]));
    }

    #[test]
    fn unknown_token_fails_closed() {
        let mut rules = HashMap::new();
        rules.insert("known".to_string(), vec!["github.com/acme/*".to_string()]);
        let src = StaticConfigPermissionSource::new(rules);
        let repos = [repo("repo:a", "github.com/acme/billing")];
        let v = src.visible_repos(&Identity::Token("stranger".into()), &repos);
        assert_eq!(v, VisibleRepos::Only(HashSet::new()));
    }

    #[test]
    fn anonymous_fails_closed_when_enabled() {
        let mut rules = HashMap::new();
        rules.insert("t".to_string(), vec!["github.com/acme/*".to_string()]);
        let src = StaticConfigPermissionSource::new(rules);
        let repos = [repo("repo:a", "github.com/acme/billing")];
        let v = src.visible_repos(&Identity::Anonymous, &repos);
        assert_eq!(v, VisibleRepos::Only(HashSet::new()));
    }

    // --- classify_repo_listing (nw-043) --------------------------------------

    fn qerr() -> nestweaver_store::StoreError {
        nestweaver_store::StoreError::Query("boom".to_string())
    }

    #[test]
    fn authz_listing_error_twice_fails_loud() {
        let r = classify_repo_listing(Err(qerr()), || Err(qerr()));
        assert!(matches!(r, AuthzRepoListing::FailLoud(_)));
    }

    #[test]
    fn authz_listing_error_then_success_resolves_with_retry_result() {
        let r = classify_repo_listing(Err(qerr()), || {
            Ok(vec![repo("repo:t:aaaa", "github.com/t/aaaa")])
        });
        match r {
            AuthzRepoListing::Resolve(repos) => assert_eq!(repos.len(), 1),
            _ => panic!("retry success must resolve"),
        }
    }

    #[test]
    fn authz_listing_empty_store_still_fails_closed_quietly() {
        // A genuinely empty store under an enabled policy resolves to Only(∅) —
        // that behavior is intentional and unchanged.
        let r = classify_repo_listing(Ok(vec![]), || Ok(vec![]));
        assert!(matches!(r, AuthzRepoListing::Resolve(v) if v.is_empty()));
    }

    #[test]
    fn authz_listing_ok_first_never_invokes_retry() {
        // If a future edit consults the retry on an Ok first attempt, both
        // boundaries would resolve to a poisoned/empty listing → full silent
        // redaction — the exact bug class this fn exists to kill.
        let r = classify_repo_listing(Ok(vec![repo("repo:t:aaaa", "github.com/t/aaaa")]), || {
            panic!("retry must not be invoked when the first listing succeeded")
        });
        match r {
            AuthzRepoListing::Resolve(repos) => assert_eq!(repos.len(), 1),
            _ => panic!("Ok first attempt must resolve"),
        }
    }

    // --- redact_blast_radius_for_visibility ---------------------------------

    fn changed(uid: &str, repo_uid: &str) -> ChangedSymbol {
        ChangedSymbol {
            uid: uid.to_string(),
            name: uid.to_string(),
            file_path: "f.rs".to_string(),
            kind: "function".to_string(),
            pagerank_score: None,
            repo_uid: repo_uid.to_string(),
        }
    }

    fn affected(uid: &str, repo_uid: &str) -> AffectedSymbol {
        AffectedSymbol {
            uid: uid.to_string(),
            name: uid.to_string(),
            file_path: "f.rs".to_string(),
            kind: "function".to_string(),
            depth: 1,
            edge_type: "calls".to_string(),
            confidence: 1.0,
            start_line: 1,
            impact_score: 1.0,
            repo_uid: repo_uid.to_string(),
            ownership_resolved: true,
        }
    }

    fn org_item(affected_repo: &str) -> OrgImpactItem {
        let affected_repo_uid = match affected_repo {
            "github.com/acme/a" => "repo:a",
            "github.com/acme/b" => "repo:b",
            _ => "",
        };
        OrgImpactItem {
            change_name: "c".to_string(),
            change_kind: "function".to_string(),
            change_repo_uid: "repo:a".to_string(),
            affected_name: "a".to_string(),
            affected_repo_uid: affected_repo_uid.to_string(),
            affected_repo: affected_repo.to_string(),
            affected_file: "f.rs".to_string(),
            affected_line: 1,
            severity: "warning".to_string(),
            reason: "r".to_string(),
        }
    }

    fn org_item_with_uids(
        affected_repo: &str,
        change_repo_uid: &str,
        affected_repo_uid: &str,
    ) -> OrgImpactItem {
        let mut item = org_item(affected_repo);
        item.change_repo_uid = change_repo_uid.to_string();
        item.affected_repo_uid = affected_repo_uid.to_string();
        item
    }

    fn sample_result() -> BlastRadiusResult {
        BlastRadiusResult {
            changed_symbols: vec![
                changed("c:a", "repo:a"),
                changed("c:b", "repo:b"),
                changed("c:local", ""),
            ],
            affected_symbols: vec![
                affected("s:a", "repo:a"),
                affected("s:b", "repo:b"),
                affected("s:local", ""),
            ],
            affected_symbol_count: 3,
            affected_clusters: vec![],
            top_level_callees: vec![],
            risk_level: RiskLevel::Medium,
            summary: "s".to_string(),
            org_wide: Some(OrgWideImpact {
                breaking: vec![org_item("github.com/acme/b")],
                warnings: vec![org_item("github.com/acme/a")],
                info: vec![],
                impacted_repos: vec![
                    "github.com/acme/a".to_string(),
                    "github.com/acme/b".to_string(),
                ],
                source_server: "up".to_string(),
            }),
            status: Default::default(),
            notifications: vec![],
            resolver_stale_repos: vec!["repo:b".to_string()],
            gate_state: Default::default(),
            coverage: Coverage {
                repos_in_scope: vec!["repo:a".to_string(), "repo:b".to_string()],
                repos_not_indexed: vec!["repo:b".to_string()],
                stale_repos: vec![StaleRepo {
                    repo_uid: "repo:b".to_string(),
                    commits_behind: 3,
                }],
                traversal_truncated: false,
            },
            cochanged_files: Vec::new(),
            blind_spots: vec![],
            analysis_direction: String::new(),
        }
    }

    fn ownership_store(
        caller_name: &str,
        caller_repo_uid: &str,
        corrupt_lookup: bool,
    ) -> GraphStore {
        let store = GraphStore::in_memory().expect("in-memory store");
        let symbol =
            |uid: &str, name: &str, repo_uid: &str, file_path: &str, signature: &str| Symbol {
                uid: uid.to_string(),
                name: name.to_string(),
                kind: SymbolKind::Function,
                repo_uid: repo_uid.to_string(),
                file_path: file_path.to_string(),
                start_line: 1,
                end_line: 2,
                signature: signature.to_string(),
                summary: None,
                content_hash: format!("hash:{uid}"),
                embedding: None,
                pagerank_score: None,
                is_entry_point: false,
                entry_point_kind: None,
                visibility: Visibility::Inferred,
                type_info: None,
                framework_hint: None,
                canonical_id: None,
            };

        store
            .insert_repo(&repo("repo:visible", "https://example.test/visible"))
            .unwrap();
        if !caller_repo_uid.is_empty() {
            store
                .insert_repo(&repo(caller_repo_uid, "https://example.test/hidden"))
                .unwrap();
        }
        store
            .insert_symbol(&symbol(
                "target",
                "VisibleTarget",
                "repo:visible",
                "src/target.rs",
                "fn VisibleTarget()",
            ))
            .unwrap();
        let caller_file = if corrupt_lookup {
            "hidden/lookup-miss.rs"
        } else {
            "src/local.rs"
        };
        let caller_signature = if corrupt_lookup {
            "fn HiddenLookupMiss()\0"
        } else {
            "fn LocalResolved()"
        };
        store
            .insert_symbol(&symbol(
                "caller",
                caller_name,
                caller_repo_uid,
                caller_file,
                caller_signature,
            ))
            .unwrap();
        store
            .insert_edge(&ResolvedEdge {
                source_uid: "caller".to_string(),
                target_uid: "target".to_string(),
                edge_type: EdgeType::Calls,
                confidence: 0.9,
                link_type: None,
                evidence: vec![],
            })
            .unwrap();
        store
    }

    fn sample_repos() -> Vec<Repo> {
        vec![
            repo("repo:a", "github.com/acme/a"),
            repo("repo:b", "github.com/acme/b"),
        ]
    }

    #[test]
    fn redact_all_is_a_no_op() {
        let original = sample_result();
        let mut result = original.clone();
        redact_blast_radius_for_visibility(&mut result, &VisibleRepos::All, &sample_repos());
        // Deep-equal: All must leave the result completely unchanged. Compare
        // by serialized form since BlastRadiusResult is not PartialEq.
        let a = serde_json::to_value(&original).unwrap();
        let b = serde_json::to_value(&result).unwrap();
        assert_eq!(a, b);
    }

    #[test]
    fn redact_only_drops_hidden_repo_everywhere() {
        let mut result = sample_result();
        redact_blast_radius_for_visibility(&mut result, &only(&["repo:a"]), &sample_repos());

        // repo:b symbols dropped; repo:a and empty-repo_uid symbols kept.
        let changed_repos: Vec<&str> = result
            .changed_symbols
            .iter()
            .map(|s| s.repo_uid.as_str())
            .collect();
        assert_eq!(changed_repos, vec!["repo:a", ""]);
        let affected_repos: Vec<&str> = result
            .affected_symbols
            .iter()
            .map(|s| s.repo_uid.as_str())
            .collect();
        assert_eq!(affected_repos, vec!["repo:a", ""]);

        // org_wide: the repo:b breaking item is gone; the repo:a warning stays.
        let org = result.org_wide.as_ref().expect("org_wide should survive");
        assert!(org.breaking.is_empty());
        assert_eq!(org.warnings.len(), 1);
        assert_eq!(org.warnings[0].affected_repo, "github.com/acme/a");
        assert_eq!(org.impacted_repos, vec!["github.com/acme/a".to_string()]);

        // coverage lists only repo:a.
        assert_eq!(result.coverage.repos_in_scope, vec!["repo:a".to_string()]);
        assert!(result.coverage.repos_not_indexed.is_empty());
        assert!(result.coverage.stale_repos.is_empty());
        assert!(result.resolver_stale_repos.is_empty());
    }

    #[test]
    fn redact_only_regenerates_summary_and_clears_clusters() {
        let mut result = sample_result();
        // A cluster set and a summary baked from PRE-redaction counts (3 affected,
        // 2 clusters) — both would otherwise leak hidden-repo magnitude/names.
        result.affected_clusters = vec![
            AffectedCluster {
                id: 1,
                name: "acme/b::payments".to_string(),
                affected_count: 3,
                total_count: 42,
                cohesion: 0.9,
            },
            AffectedCluster {
                id: 2,
                name: "acme/a::api".to_string(),
                affected_count: 1,
                total_count: 5,
                cohesion: 0.5,
            },
        ];
        result.summary = "3 changed symbol(s) in 3 file(s), 3 transitively \
             affected symbol(s), 2 cluster(s) touched. Risk: Medium."
            .to_string();

        redact_blast_radius_for_visibility(&mut result, &only(&["repo:a"]), &sample_repos());

        // Clusters are a cross-repo aggregate (total_count and name leak) →
        // suppressed under an Only-policy.
        assert!(
            result.affected_clusters.is_empty(),
            "affected_clusters must be cleared under scoping"
        );
        // Summary regenerated from the REDACTED vecs: repo:a + empty-uid survive
        // ⇒ 2 changed / 2 affected / 0 clusters. It must NOT echo the pre-redaction
        // counts (3 affected, 2 clusters) that leaked hidden-repo impact.
        assert!(
            result.summary.contains("2 changed symbol(s)")
                && result.summary.contains("2 transitively affected symbol(s)")
                && result.summary.contains("0 cluster(s) touched"),
            "summary must reflect redacted counts, got: {}",
            result.summary
        );
        assert!(
            !result.summary.contains("3 transitively affected")
                && !result.summary.contains("2 cluster(s)"),
            "summary must not leak pre-redaction counts, got: {}",
            result.summary
        );
        assert_eq!(result.affected_symbol_count, 2);
    }

    /// nw-113: a top-level-only file's callees are redacted like affected
    /// rows.
    #[test]
    fn redact_only_drops_hidden_top_level_callees() {
        let mut result = sample_result();
        result.top_level_callees = vec![affected("t:a", "repo:a"), affected("t:b", "repo:b")];
        redact_blast_radius_for_visibility(&mut result, &only(&["repo:a"]), &sample_repos());
        let kept: Vec<&str> = result
            .top_level_callees
            .iter()
            .map(|s| s.uid.as_str())
            .collect();
        assert_eq!(kept, ["t:a"]);
    }

    #[test]
    fn redact_only_clears_org_wide_when_it_empties() {
        let mut result = sample_result();
        // Nothing in repo:a's org buckets → visibility that only allows repo:a
        // still leaves a warning, so instead scope to a repo with no org items.
        result.org_wide.as_mut().unwrap().warnings.clear();
        result.org_wide.as_mut().unwrap().breaking = vec![org_item("github.com/acme/b")];
        result.org_wide.as_mut().unwrap().info.clear();
        result.org_wide.as_mut().unwrap().impacted_repos = vec!["github.com/acme/b".to_string()];

        redact_blast_radius_for_visibility(&mut result, &only(&["repo:a"]), &sample_repos());
        // The only org item was for repo:b (hidden) → org_wide collapses to None.
        assert!(result.org_wide.is_none());
    }

    #[test]
    fn redact_unresolvable_org_label_is_dropped() {
        let mut result = sample_result();
        // A label that maps to no known repo cannot be proven visible → dropped.
        result.org_wide.as_mut().unwrap().warnings = vec![org_item("mystery-label")];
        result.org_wide.as_mut().unwrap().breaking.clear();
        redact_blast_radius_for_visibility(&mut result, &only(&["repo:a"]), &sample_repos());
        assert!(result.org_wide.is_none());
    }

    #[test]
    fn redact_only_requires_visible_source_and_destination_uids() {
        let mut result = sample_result();
        let org = result.org_wide.as_mut().unwrap();
        org.breaking.clear();
        org.warnings = vec![org_item_with_uids("github.com/acme/a", "repo:b", "repo:a")];
        org.info.clear();
        org.impacted_repos = vec!["github.com/acme/a".to_string()];

        redact_blast_radius_for_visibility(&mut result, &only(&["repo:a"]), &sample_repos());

        assert!(
            result.org_wide.is_none(),
            "a visible destination must not expose a hidden source"
        );
    }

    #[test]
    fn redact_only_uses_destination_uid_when_repo_urls_collide() {
        let repos = vec![
            repo("repo:hidden", "github.com/acme/shared"),
            repo("repo:visible", "github.com/acme/shared"),
        ];
        let mut result = sample_result();
        let org = result.org_wide.as_mut().unwrap();
        org.breaking.clear();
        org.warnings = vec![org_item_with_uids(
            "github.com/acme/shared",
            "repo:visible",
            "repo:hidden",
        )];
        org.info.clear();
        org.impacted_repos = vec!["github.com/acme/shared".to_string()];

        redact_blast_radius_for_visibility(&mut result, &only(&["repo:visible"]), &repos);

        assert!(
            result.org_wide.is_none(),
            "a duplicate display URL must not authorize the hidden destination"
        );
    }

    #[test]
    fn redact_only_drops_legacy_unattributed_org_items() {
        let mut result = sample_result();
        let mut legacy_value = serde_json::to_value(org_item("github.com/acme/a")).unwrap();
        let legacy_object = legacy_value.as_object_mut().unwrap();
        legacy_object.remove("change_repo_uid");
        legacy_object.remove("affected_repo_uid");
        let legacy_item = serde_json::from_value(legacy_value).unwrap();
        let org = result.org_wide.as_mut().unwrap();
        org.breaking.clear();
        org.warnings = vec![legacy_item];
        org.info.clear();
        org.impacted_repos = vec!["github.com/acme/a".to_string()];

        redact_blast_radius_for_visibility(&mut result, &only(&["repo:a"]), &sample_repos());

        assert!(result.org_wide.is_none());
    }

    #[test]
    fn redact_only_clears_unqualified_cochange_rows() {
        let mut result = sample_result();
        result.cochanged_files = vec![CoChangedFile {
            file: "hidden/private.sql".to_string(),
            coupled_to: "hidden/source.rs".to_string(),
            cochange_count: 8675309,
            confidence: 0.99,
            note: "hidden/private.sql changed with hidden/source.rs 8675309 times".to_string(),
        }];

        redact_blast_radius_for_visibility(&mut result, &only(&["repo:a"]), &sample_repos());

        assert!(result.cochanged_files.is_empty());
    }

    #[test]
    fn redact_only_sanitizes_notification_messages_for_json_and_sarif() {
        let mut result = sample_result();
        result.status = AnalysisStatus::Degraded;
        result.notifications = vec![Notification {
            level: NotificationLevel::Error,
            message: "impact failed for HiddenTarget at hidden/private.rs: raw-store-secret"
                .to_string(),
            descriptor: "store.impact-failed".to_string(),
        }];

        result.notifications.push(Notification {
            level: NotificationLevel::Warning,
            message: "cluster data is stale; 2 affected symbols missing".to_string(),
            descriptor: "clusters-stale".to_string(),
        });

        redact_blast_radius_for_visibility(&mut result, &only(&["repo:a"]), &sample_repos());

        let notification = &result.notifications[0];
        assert_eq!(notification.level, NotificationLevel::Error);
        assert_eq!(notification.descriptor, "store.impact-failed");
        assert_eq!(
            notification.message,
            "blast-radius analysis details withheld by repository visibility policy"
        );
        assert_eq!(result.notifications[1].level, NotificationLevel::Note);
        let json = serde_json::to_string(&result).unwrap();
        assert!(!json.contains("HiddenTarget"));
        assert!(!json.contains("hidden/private.rs"));
        assert!(!json.contains("raw-store-secret"));
        assert!(!json.contains("2 affected symbols missing"));

        let sarif = crate::blast_radius_sarif::blast_radius_to_sarif(&result, "test");
        let sarif_json = serde_json::to_string(&sarif).unwrap();
        assert!(!sarif_json.contains("HiddenTarget"));
        assert!(!sarif_json.contains("hidden/private.rs"));
        assert!(!sarif_json.contains("raw-store-secret"));
        assert_eq!(
            sarif["runs"][0]["invocations"][0]["toolExecutionNotifications"][0]["descriptor"]["id"],
            "store.impact-failed"
        );
        assert_eq!(
            sarif["runs"][0]["invocations"][0]["toolExecutionNotifications"][0]["level"],
            "error"
        );
    }

    #[test]
    fn redact_only_drops_affected_symbol_when_ownership_lookup_fails() {
        let store = ownership_store("HiddenLookupMiss", "repo:hidden", true);
        let mut result = analyze_blast_radius(
            &store,
            &[std::path::PathBuf::from("src/target.rs")],
            &BlastRadiusOptions::default(),
            None,
            None,
        )
        .unwrap();
        assert_eq!(result.affected_symbol_count, 1);
        assert_eq!(result.affected_symbols[0].name, "HiddenLookupMiss");
        assert_eq!(result.affected_symbols[0].repo_uid, "");

        let repos = store.list_repos(None).unwrap();
        redact_blast_radius_for_visibility(&mut result, &only(&["repo:visible"]), &repos);

        assert!(result.affected_symbols.is_empty());
        assert_eq!(result.affected_symbol_count, 0);
        assert!(result.summary.contains("0 transitively affected"));
        let serialized = serde_json::to_string(&result).unwrap();
        assert!(!serialized.contains("HiddenLookupMiss"));
        assert!(!serialized.contains("hidden/lookup-miss.rs"));
    }

    #[test]
    fn redact_only_keeps_affected_symbol_with_resolved_local_ownership() {
        let store = ownership_store("LocalResolved", "", false);
        let mut result = analyze_blast_radius(
            &store,
            &[std::path::PathBuf::from("src/target.rs")],
            &BlastRadiusOptions::default(),
            None,
            None,
        )
        .unwrap();

        let repos = store.list_repos(None).unwrap();
        redact_blast_radius_for_visibility(&mut result, &only(&["repo:visible"]), &repos);

        assert_eq!(result.affected_symbol_count, 1);
        assert_eq!(result.affected_symbols[0].name, "LocalResolved");
        assert_eq!(result.affected_symbols[0].repo_uid, "");
    }

    #[test]
    fn redact_only_drops_deserialized_affected_symbol_without_provenance() {
        let mut original = sample_result();
        original.affected_symbols = vec![affected("legacy-visible", "repo:a")];
        original.affected_symbol_count = 1;
        let serialized = serde_json::to_value(original).unwrap();
        assert!(
            serialized["affected_symbols"][0]
                .get("ownership_resolved")
                .is_none()
        );
        let mut deserialized: BlastRadiusResult = serde_json::from_value(serialized).unwrap();
        assert!(!deserialized.affected_symbols[0].ownership_resolved);

        redact_blast_radius_for_visibility(&mut deserialized, &only(&["repo:a"]), &sample_repos());

        assert!(deserialized.affected_symbols.is_empty());
        assert_eq!(deserialized.affected_symbol_count, 0);
    }

    #[test]
    fn redact_only_keeps_local_changed_symbol_from_successful_file_lookup() {
        let store = ownership_store("LocalChanged", "", false);
        let mut result = analyze_blast_radius(
            &store,
            &[std::path::PathBuf::from("src/local.rs")],
            &BlastRadiusOptions::default(),
            None,
            None,
        )
        .unwrap();
        assert_eq!(result.changed_symbols.len(), 1);

        let repos = store.list_repos(None).unwrap();
        redact_blast_radius_for_visibility(&mut result, &only(&[]), &repos);

        assert_eq!(result.changed_symbols.len(), 1);
        assert_eq!(result.changed_symbols[0].name, "LocalChanged");
        assert_eq!(result.changed_symbols[0].repo_uid, "");
    }

    // ── vault visibility ──────────────────────────────────────────

    fn vault(uid: &str, name: &str, root: &str) -> nestweaver_schema::Vault {
        nestweaver_schema::Vault {
            uid: uid.to_string(),
            name: name.to_string(),
            root_path: root.to_string(),
            instance_id: String::new(),
        }
    }

    #[test]
    fn vault_visibility_follows_repository_restriction() {
        assert_eq!(VaultVisibility::for_caller(None), VaultVisibility::All);
        assert_eq!(
            VaultVisibility::for_caller(Some(&VisibleRepos::All)),
            VaultVisibility::All
        );
        assert_eq!(
            VaultVisibility::for_caller(Some(&only(&[]))),
            VaultVisibility::None
        );
        assert_eq!(
            VaultVisibility::for_caller(Some(&only(&["repo:a"]))),
            VaultVisibility::None
        );
    }

    #[test]
    fn vault_policy_notice_is_silent_unless_enabled_with_a_vault() {
        let vaults = vec![vault("vlt:t:1", "secvault", "/v/secvault")];
        assert!(vault_policy_notice(false, &vaults, std::iter::empty(), &[]).is_empty());
        assert!(vault_policy_notice(true, &[], std::iter::empty(), &[]).is_empty());
        let lines = vault_policy_notice(true, &vaults, std::iter::empty(), &[]);
        assert_eq!(lines.len(), 1);
        assert!(lines[0].contains("serves 1 vault(s)"), "{}", lines[0]);
    }

    #[test]
    fn vault_policy_notice_names_a_pattern_that_only_matches_a_vault() {
        let vaults = vec![vault("vlt:t:1", "pubvault", "/srv/fx/pubvault")];
        let repos = vec![repo("repo:a", "/srv/fx/alpha")];
        let patterns = ["*/fx/alpha", "*/fx/pubvault", "*/fx/pubvault"];
        let lines = vault_policy_notice(true, &vaults, patterns.into_iter(), &repos);
        assert_eq!(lines.len(), 2, "{lines:?}");
        assert!(lines[1].contains("\"*/fx/pubvault\""), "{}", lines[1]);
        assert!(lines[1].contains("\"pubvault\""), "{}", lines[1]);
        assert!(!lines.iter().any(|line| line.contains("*/fx/alpha")));
    }
}
