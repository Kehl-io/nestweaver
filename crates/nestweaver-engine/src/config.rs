use nestweaver_store::{PathDeboostRule, SEED_PATH_FACTOR_MAX, SEED_PATH_FACTOR_MIN};
// Re-export seed-resolution primitives so callers can construct/observe them
// without depending on `nestweaver-store` directly.
pub use nestweaver_store::{SeedResolutionConfig, default_kind_priority};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::Path;

/// Bounds applied to a ranking-prior multiplier and to the final product
/// after a prior is applied. A multiplier below the floor would erase a
/// result; above the ceiling would let a prior dominate every other signal.
pub const RANKING_MULTIPLIER_MIN: f64 = 0.05;
pub const RANKING_MULTIPLIER_MAX: f64 = 5.0;

/// A single path-glob ranking rule (Feature F6). `glob` is matched against a
/// result's file-path location; `multiplier` scales that result's relevance.
///
/// A multiplier < 1.0 dampens (e.g. `_logs/2020/** → 0.3`); a multiplier > 1.0
/// boosts (e.g. `Projects/*/sync.md → 1.5`). The multiplier is clamped to
/// `[RANKING_MULTIPLIER_MIN, RANKING_MULTIPLIER_MAX]` on load.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GlobRule {
    pub glob: String,
    pub multiplier: f64,
}

/// `[ranking]` — query-independent path-glob priors on result relevance
/// (Feature F6).
///
/// `dampen` and `boost` are just two ordered lists of [`GlobRule`]s; the
/// distinction is documentation only (a `dampen` rule conventionally has a
/// multiplier < 1.0 and a `boost` rule > 1.0, but neither is enforced — both
/// are clamped to the same bounds). When several rules match a result, the
/// **last** matching rule wins (last-match-wins), with `dampen` rules ordered
/// before `boost` rules in the merged list. Empty config → no-op.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RankingConfig {
    #[serde(default)]
    pub dampen: Vec<GlobRule>,
    #[serde(default)]
    pub boost: Vec<GlobRule>,
    /// Feature F7 (PRF half) — enable pseudo-relevance-feedback query
    /// expansion on brain BM25 searches. Off by default; when `true`, a
    /// two-pass term-mining expansion runs before fusion. The CLI `--prf`
    /// flag and MCP `prf: true` argument override this per call.
    #[serde(default)]
    pub enable_prf: bool,
    /// Record MCP interaction telemetry to the `<db>.interactions.json`
    /// sidecar, which feeds usage-based ranking.
    ///
    /// Off by default, preserving the opt-in contract the generated setup guide
    /// already promises ("Opt-in, local-only, records UIDs and timestamps only
    /// — no content is captured"). The CLI `--track-interactions` /
    /// `--no-track-interactions` flags override this per invocation, exactly as
    /// `--prf` overrides [`Self::enable_prf`].
    ///
    /// This lives in config rather than existing only as a CLI flag because it
    /// is a durable per-brain policy, and `nestweaver setup` regenerates every
    /// `.mcp.json` it manages — so a flag hand-added to a generated config was
    /// silently dropped on the next setup run, making the feature unreachable
    /// through the supported install path.
    ///
    /// Note this is not merely label collection for a future reranker: the
    /// scores feed `PprConfig::interaction_scores`, so enabling it changes live
    /// ranking. The effect is deliberately capped: it re-ranks only nodes the
    /// walk already reached, by at most `1 + w` (see `apply_interaction_rerank`
    /// in `nestweaver-algorithms::ppr`), but it is a retrieval-behaviour
    /// change, not just telemetry.
    #[serde(default)]
    pub track_interactions: bool,
    /// Substring patterns matched case-insensitively against a symbol's file
    /// path to deboost test/fixture code in `search_symbols_by_name` ranking.
    /// Override via `[ranking] test_path_patterns` in instance config.
    #[serde(default = "default_test_path_patterns")]
    pub test_path_patterns: Vec<String>,
    /// Feature F12 — git-activity-dampened CodeRank weight. Controls how
    /// strongly the per-file recency score rescales `pagerank_score` at read
    /// time via `clamp(1 + w*(score - 0.5), 0.4, 1.6)`.
    ///
    /// Default `1.2` (NOT `0.6`): with `score ∈ [0, 1]` the factor spans
    /// `[1 - w/2, 1 + w/2]`, so only `w = 1.2` reaches the full `[0.4, 1.6]`
    /// clamp; `0.6` would top out at `[0.7, 1.3]` and never bind the clamp.
    /// This is only applied when a `<db>.gitactivity.json` sidecar is present
    /// (populated via `index --with-git-activity`).
    #[serde(default = "default_git_activity_weight")]
    pub git_activity_weight: f64,
}

/// Default test-path deboost patterns for [`RankingConfig::test_path_patterns`].
///
/// These patterns are matched (case-insensitive substring) against a symbol's
/// file path during `search_symbols_by_name` ranking. Matching symbols are
/// demoted so production code ranks above test/fixture code of the same name.
pub fn default_test_path_patterns() -> Vec<String> {
    vec![
        "/playwright/".into(),
        "/__tests__/".into(),
        "/test/".into(),
        "/tests/".into(),
        "/e2e/".into(),
        "/fixtures/".into(),
        "/__mocks__/".into(),
        "/cypress/".into(),
        "/spec/".into(),
        "/it/".into(),
        "/itest/".into(),
        ".test.".into(),
        ".spec.".into(),
        ".cy.".into(),
        "_test.go".into(),
        "_spec.rb".into(),
    ]
}

/// Default for [`RankingConfig::git_activity_weight`]. See the field doc and
/// `nestweaver_engine::git_activity` for the clamp/weight rationale.
fn default_git_activity_weight() -> f64 {
    1.2
}

impl Default for RankingConfig {
    fn default() -> Self {
        RankingConfig {
            dampen: Vec::new(),
            boost: Vec::new(),
            enable_prf: false,
            track_interactions: false,
            test_path_patterns: default_test_path_patterns(),
            git_activity_weight: default_git_activity_weight(),
        }
    }
}

impl RankingConfig {
    /// Clamp every rule's multiplier into the allowed bounds. Called on load so
    /// downstream code can trust the values without re-validating.
    pub fn clamp_multipliers(&mut self) {
        for rule in self.dampen.iter_mut().chain(self.boost.iter_mut()) {
            rule.multiplier = rule
                .multiplier
                .clamp(RANKING_MULTIPLIER_MIN, RANKING_MULTIPLIER_MAX);
        }
    }

    /// Return the merged, ordered rule list used for last-match-wins matching:
    /// all `dampen` rules first (in declaration order) then all `boost` rules.
    pub fn ordered_rules(&self) -> Vec<&GlobRule> {
        self.dampen.iter().chain(self.boost.iter()).collect()
    }

    /// True when there are no rules at all (the off / no-op path).
    pub fn is_empty(&self) -> bool {
        self.dampen.is_empty() && self.boost.is_empty()
    }
}

/// Configuration for cross-domain link discovery (notes ↔ code bridging).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CrossDomainConfig {
    /// Additional stoplist words to suppress on top of the built-in list.
    #[serde(default)]
    pub stoplist_extend: Vec<String>,
    /// When set, completely replaces the built-in stoplist instead of
    /// extending it. Use with care — the built-in list is well-tuned.
    #[serde(default)]
    pub stoplist_replace: Option<Vec<String>>,
    /// Override the minimum symbol name length filter. Default: 4.
    #[serde(default)]
    pub min_symbol_name_length: Option<usize>,
}

#[derive(Debug, Deserialize, Serialize, Clone)]
#[serde(deny_unknown_fields)]
pub struct LinkConfig {
    pub from: String,
    pub to: String,
    #[serde(rename = "type")]
    pub link_type: String,
    pub description: Option<String>,
    pub endpoints: Option<Vec<String>>,
    pub identifiers: Option<Vec<String>>,
    pub contract: Option<String>,
    /// When `true`, insert a `CROSS_REPO_LINK` edge in the graph for every
    /// (Symbol in `from`-repo, Symbol in `to`-repo) pair that shares a name.
    /// Defaults to `false` — declared links are metadata-only unless opted in.
    #[serde(default)]
    pub materialize: bool,
}

#[derive(Debug, Deserialize, Serialize, Clone)]
#[serde(deny_unknown_fields)]
pub struct FeatureConfig {
    pub name: String,
    pub description: Option<String>,
    /// nw-599 follow-up: had the identical defect `entry_points` had below —
    /// absent (not merely empty) `repos` in a `[[features]]` block failed
    /// TOML deserialization for the whole `InstanceConfig` before this field
    /// ever reached the load-time "it will match nothing" warning loop in
    /// `InstanceConfig::from_toml_str`, which assumes deserialization already
    /// succeeded. Defaults to empty instead so that warning can actually
    /// fire on an empty/absent `repos` rather than never being reached.
    #[serde(default)]
    pub repos: Vec<String>,
    /// nw-599: absent `entry_points` used to fail TOML deserialization for
    /// the whole `InstanceConfig`, taking every other section (repos, links,
    /// ...) down with it and killing MCP/CLI boot before either could report
    /// anything useful. It defaults to empty instead; the load-time warning
    /// loop in `InstanceConfig::from_toml_str` below already flags an empty
    /// `entry_points` per feature ("context will be empty"), so the gap is
    /// still surfaced — just as a warning, not a hard parse failure.
    #[serde(default)]
    pub entry_points: Vec<String>,
}

#[derive(Debug, Deserialize, Clone)]
#[serde(deny_unknown_fields)]
pub struct InstanceConfig {
    pub instance_id: String,
    /// Optional data-identity assertion for this instance. Unlike
    /// `instance_id`, this value is bound to graph contents and remains stable
    /// across paths, restores, and full publication rebuilds.
    #[serde(default)]
    pub expected_brain_uuid: Option<String>,
    /// Optional path to the graph database (`.lbug`) this instance reads.
    /// Lets `--config` select a DB so read commands don't also need `--db`.
    /// Absent → callers fall back to `--db` / `NESTWEAVER_DB` / the default.
    #[serde(default)]
    pub db: Option<String>,
    pub snapshot_storage: StorageConfig,
    pub workspace: WorkspaceConfig,
    pub inference: InferenceConfig,
    pub git: GitConfig,
    /// Repos this instance indexes. Optional so an empty server needs no `repos`
    /// line at all — avoids the shipped-template `repos = []` footgun where a
    /// later `[[repos]]` append would collide into a duplicate key. Populated
    /// configs use `[[repos]]` table-array blocks.
    #[serde(default)]
    pub repos: Vec<RepoConfig>,
    pub schema_extensions: Option<SchemaExtensions>,
    pub links: Option<Vec<LinkConfig>>,
    pub features: Option<Vec<FeatureConfig>>,
    #[serde(default)]
    pub cross_domain: CrossDomainConfig,
    #[serde(default)]
    pub projects: Vec<ProjectConfig>,
    #[serde(default)]
    pub mcp_servers: Vec<McpServerConfig>,
    /// Feature F8 — tiered inline bodies. Controls when brain_context /
    /// brain_search may embed a result's source body inline.
    #[serde(default)]
    pub response: ResponseConfig,
    /// Feature F6 — per-path dampen/boost ranking priors. Query-independent
    /// multipliers on result relevance, keyed by file-path glob.
    #[serde(default)]
    pub ranking: RankingConfig,
    /// Finding #7 — graduated path-aware deboost + kind-aware tiebreak applied
    /// during `search_symbols_by_name` seed resolution. Replaces the binary
    /// `[ranking].test_path_patterns` mechanism (which remains parseable for
    /// one release as a deprecation shim).
    #[serde(default)]
    pub seed_resolution: SeedResolutionConfig,
    /// Feature F16 — response cache tuning (`[cache]`).
    #[serde(default)]
    pub cache: CacheConfig,
    /// Vault file-watching configuration (`[watch]`).
    #[serde(default)]
    pub watch: WatchConfig,
    /// Default pagination limits for tool responses (`[limits]`).
    #[serde(default)]
    pub limits: LimitsConfig,
    /// Source-code indexing policy (`[indexing]`). Kept separate from
    /// `[server.indexing]`, which controls worker/poll scheduling.
    #[serde(default)]
    pub indexing: SourceIndexingConfig,
    /// Server-mode configuration (`[server]`).
    #[serde(default)]
    pub server: ServerConfig,
    /// Daemon lifecycle policy (`[daemon]`).
    #[serde(default)]
    pub daemon: DaemonConfig,
    /// Local embedding model and hybrid-search blend configuration (`[embedding]`).
    #[serde(default)]
    pub embedding: EmbeddingConfig,
    /// Upstream NestWeaver servers (`[[upstream]]`). Parsed here so the
    /// sections are not silently ignored; the client crate re-reads them
    /// via its own discovery layer.
    #[serde(default)]
    pub upstream: Vec<UpstreamEntry>,
    /// Per-repo authorization policy (`[authz]`, Blast Radius R9/R9b). Absent /
    /// empty ⇒ disabled ⇒ every caller is `VisibleRepos::All` (no behavior
    /// change). See [`AuthzConfig`].
    #[serde(default)]
    pub authz: Option<AuthzConfig>,
    /// Pre-push / CI strict-gate policy (`[pr_impact]`, Blast Radius R17a).
    /// Controls what `pr-impact --strict` blocks a push on. Absent ⇒ the default
    /// policy: block on contract-verified breaking changes, NOT on the High-risk
    /// heuristic. See [`PrImpactConfig`].
    #[serde(default)]
    pub pr_impact: Option<PrImpactConfig>,
}

#[derive(Debug, Deserialize, Clone)]
#[serde(deny_unknown_fields)]
pub struct SourceIndexingConfig {
    #[serde(default = "default_max_source_file_bytes")]
    pub max_source_file_bytes: u64,
    #[serde(default = "default_max_note_bytes")]
    pub max_note_bytes: u64,
    /// Keep the regex trigram pre-filter fresh as part of indexing.
    ///
    /// `regex-search` uses a trigram posting table when one exists and falls
    /// back to a full scan otherwise. The only way to build or refresh it was
    /// `index --with-trigrams`, remembered on every manual run: nothing in the
    /// daemon's background reindex, the code watcher or the vault watcher
    /// touched trigrams at all, so postings went stale as the graph moved and
    /// later `regex-search` calls silently paid for a full scan.
    ///
    /// Lives here rather than under `[server.indexing]` because it describes
    /// how sources are indexed in EVERY mode, not server scheduling.
    ///
    /// Defaults to `false`, preserving the existing opt-in behaviour and its
    /// storage cost for anyone who has not asked for it.
    #[serde(default)]
    pub with_trigrams: bool,
    /// How often the daemon's trigram reconcile loop drains the coalesced
    /// `RegexScopeOutbox` and brings dirty scopes back to `ready`.
    ///
    /// Invalidation has always been universal and transactional — the store's
    /// own write path marks a scope dirty inside the mutating transaction, so
    /// no caller can forget. What was missing was an owner for the drain:
    /// `refresh_trigram_index` was only ever called as a side effect of two
    /// write handlers, so every other mutation path (the vault, both watchers)
    /// enqueued work nobody drained. That is a transactional outbox with no
    /// relay, and a level-triggered design invoked edge-triggered — a missed
    /// edge became a permanently stale scope.
    ///
    /// The loop is the relay. Accepts a humanized duration (`"30s"`, `"5m"`);
    /// `"0"` disables it, which leaves freshness to explicit
    /// `index --with-trigrams` runs only. Gated on `with_trigrams`, which stays
    /// the master switch for whether trigram acceleration is maintained at all.
    ///
    /// Analogous to Elasticsearch's `index.refresh_interval`: refresh is a
    /// time-driven background operation deliberately decoupled from write
    /// requests, because forcing one per write pays a fixed cost that has
    /// nothing to do with how much changed.
    #[serde(default = "default_trigram_reconcile_interval")]
    pub trigram_reconcile_interval: String,
}

fn default_trigram_reconcile_interval() -> String {
    "30s".to_string()
}

/// Parse `[indexing] trigram_reconcile_interval`.
///
/// [`parse_duration`] requires a unit suffix, so a bare `"0"` does not parse
/// there. Disabling a periodic loop by writing `0` is the obvious thing an
/// operator will type, so accept it here as an explicit zero. Both the load-time
/// validator and [`SourceIndexingConfig::trigram_reconcile_period`] go through
/// this one function, so "accepted by validation" and "understood at runtime"
/// cannot drift apart.
pub fn parse_reconcile_interval(s: &str) -> Option<std::time::Duration> {
    let trimmed = s.trim();
    if trimmed == "0" {
        return Some(std::time::Duration::ZERO);
    }
    parse_duration(trimmed)
}

fn default_max_source_file_bytes() -> u64 {
    crate::index_limits::DEFAULT_MAX_SOURCE_FILE_BYTES
}

fn default_max_note_bytes() -> u64 {
    crate::index_limits::DEFAULT_MAX_NOTE_BYTES
}

impl Default for SourceIndexingConfig {
    fn default() -> Self {
        Self {
            max_source_file_bytes: default_max_source_file_bytes(),
            max_note_bytes: default_max_note_bytes(),
            with_trigrams: false,
            trigram_reconcile_interval: default_trigram_reconcile_interval(),
        }
    }
}

impl SourceIndexingConfig {
    /// Parsed reconcile interval. `None` means the loop is disabled — either
    /// `with_trigrams` is off (nothing to maintain) or the interval is `"0"`.
    /// `InstanceConfig` validates the string on load, so an unparseable value
    /// fails config loading rather than silently disabling the reconciler here.
    pub fn trigram_reconcile_period(&self) -> Option<std::time::Duration> {
        if !self.with_trigrams {
            return None;
        }
        let parsed = parse_reconcile_interval(&self.trigram_reconcile_interval)?;
        (!parsed.is_zero()).then_some(parsed)
    }

    pub fn limits(&self) -> crate::index_limits::IndexLimits {
        crate::index_limits::IndexLimits::new(self.max_source_file_bytes)
            .expect("validated source indexing limit")
    }

    pub fn note_limits(&self) -> crate::index_limits::NoteLimits {
        crate::index_limits::NoteLimits::new(self.max_note_bytes)
            .expect("validated note indexing limit")
    }
}

/// Pre-push / CI strict-gate policy (`[pr_impact]`).
///
/// `pr-impact --strict` (and the strict pre-push hook) exits non-zero — blocking
/// the push — according to these switches. The default is precision-first: block
/// only on a *contract-verified* breaking change (a decidable signature break),
/// never on the risk *heuristic*, so a legitimate change to a central symbol
/// isn't blocked by a high score. Opt into `strict_block_on_high_risk` for a
/// stricter gate. A degraded/incomplete run is never blocked on risk regardless.
#[derive(Debug, Deserialize, Clone)]
#[serde(deny_unknown_fields)]
pub struct PrImpactConfig {
    /// Block a `--strict` run on a contract-verified breaking change
    /// (`BreakTier::Breaking`). Default: true.
    #[serde(default = "default_true")]
    pub strict_block_on_breaking: bool,
    /// Also block a `--strict` run on a *complete* High-risk (heuristic) result
    /// (`GateState::RiskFlagged`). Default: false — the risk score is advisory.
    #[serde(default)]
    pub strict_block_on_high_risk: bool,
}

impl Default for PrImpactConfig {
    fn default() -> Self {
        Self {
            strict_block_on_breaking: true,
            strict_block_on_high_risk: false,
        }
    }
}

/// `[embedding]` — local embedding model and hybrid-search blend configuration.
///
/// Controls which sentence-transformer model is used for semantic search,
/// where the model weights are cached, and the BM25/PPR/semantic fusion weights
/// applied when blending result sets.
#[derive(Debug, Deserialize, Clone)]
#[serde(deny_unknown_fields)]
pub struct EmbeddingConfig {
    /// HuggingFace model ID (or local path) for the sentence-transformer.
    /// Default: `"sentence-transformers/all-MiniLM-L6-v2"` (384-dim, fast). A DB's
    /// recorded embedding model overrides this at daemon startup.
    #[serde(default = "default_model_id")]
    pub model_id: String,
    /// Directory where downloaded model weights are stored. Default: the
    /// platform-native cache directory — `~/Library/Caches/nestweaver/models`
    /// on macOS, `$XDG_CACHE_HOME/nestweaver/models` (or
    /// `~/.cache/nestweaver/models`) on Linux. If that path is unavailable or
    /// not UTF-8, a UTF-8 home directory supplies `~/.cache/nestweaver/models`;
    /// only then does it use [`FALLBACK_EMBEDDING_CACHE_DIR`]. An explicit
    /// leading `~/` is expanded at startup via [`crate::resolve_user_path`].
    #[serde(default = "default_embedding_cache_dir")]
    pub cache_dir: String,
    /// Accelerator used by the local embedding backend. Default: automatically
    /// select Metal when compiled with Metal support, otherwise CPU.
    #[serde(default)]
    pub accelerator: EmbeddingAccelerator,
    /// Optional HTTP endpoint for an external embedding service (e.g. Ollama,
    /// OpenAI-compatible). When set, the local model is not loaded.
    pub external_endpoint: Option<String>,
    /// Model name to pass to the external endpoint. Required when
    /// `external_endpoint` is set.
    pub external_model: Option<String>,
    /// Blend weight for PPR (Personalized PageRank) scores. Default 0.40.
    #[serde(default = "default_weight_ppr")]
    pub weight_ppr: f64,
    /// Blend weight for BM25 scores. Default 0.25.
    #[serde(default = "default_weight_bm25")]
    pub weight_bm25: f64,
    /// Blend weight for semantic (embedding cosine-similarity) scores. Default 0.35.
    #[serde(default = "default_weight_semantic")]
    pub weight_semantic: f64,
    /// When `true`, semantic scores are always mixed in even if the query
    /// matched zero BM25 results. Default `true`.
    #[serde(default = "default_true")]
    pub always_blend_semantic: bool,
    /// Maximum number of seeds passed to the semantic re-ranker. Default 5.
    #[serde(default = "default_semantic_seed_limit")]
    pub semantic_seed_limit: usize,
    /// Candidate pool size for the semantic ANN search. Default 200.
    #[serde(default = "default_semantic_search_limit")]
    pub semantic_search_limit: usize,
    /// Whether the daemon may repair a missing local model cache in the
    /// background, for a model this database's persisted embedding identity
    /// already names. Default `true`. Downloads a background repair may start
    /// still never hold the write gate and never delay boot (nw-484); this
    /// flag only controls whether the daemon starts them at all. Set `false`
    /// to require an explicit `nestweaver embed` for every recovery.
    #[serde(default = "default_true")]
    pub auto_repair_cache: bool,
}

/// Device-selection policy for the local embedding backend.
#[derive(Debug, Deserialize, Clone, Copy, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
pub enum EmbeddingAccelerator {
    #[default]
    Auto,
    Metal,
    Cpu,
}

/// The default local embedding model, canonical for the whole workspace.
///
/// all-MiniLM-L6-v2: 384-dim, ~22MB, mean-pooled, no prefix — fast and light, the best
/// general default for most users (many run CPU-only servers). A DB embedded with a
/// different model records it (set_embedding_metadata) and the daemon loads that instead,
/// so this default only applies to fresh/un-embedded instances. Override per-instance via
/// `[embedding] model_id` (e.g. thenlper/gte-base for higher-quality 768-dim retrieval).
///
/// The CLI's `--model-id` default and the daemon-routing guard in `run_embed`
/// reference this constant. `nestweaver-embed` keeps an internal copy in its
/// `Default` impl (it cannot depend on this crate — the dependency runs the
/// other way); keep the two in sync.
pub const DEFAULT_EMBEDDING_MODEL_ID: &str = "sentence-transformers/all-MiniLM-L6-v2";

/// The pre-platform-native embedding cache-dir default, as a literal
/// user-facing path. Kept so the daemon can detect models left behind in the
/// legacy location by older installs and point the user at them; it is no
/// longer a default anywhere.
pub const LEGACY_EMBEDDING_CACHE_DIR: &str = "~/.cache/nestweaver/models";

/// Absolute fallback used when the platform cache directory is unavailable or
/// cannot be represented in `InstanceConfig`'s UTF-8 `String` field.
#[cfg(not(windows))]
pub const FALLBACK_EMBEDDING_CACHE_DIR: &str = "/var/cache/nestweaver/models";
#[cfg(windows)]
pub const FALLBACK_EMBEDDING_CACHE_DIR: &str = r"C:\ProgramData\nestweaver\models";

fn default_model_id() -> String {
    DEFAULT_EMBEDDING_MODEL_ID.to_string()
}
fn default_embedding_cache_dir() -> String {
    // Platform-native default; keep in sync with nestweaver-embed's
    // `default_cache_dir`, which sits below this crate in the dependency
    // graph and cannot call this function.
    let utf8_model_dir = |root: std::path::PathBuf| {
        root.join("nestweaver")
            .join("models")
            .into_os_string()
            .into_string()
            .ok()
    };
    dirs::cache_dir()
        .and_then(utf8_model_dir)
        .or_else(|| dirs::home_dir().and_then(|home| utf8_model_dir(home.join(".cache"))))
        .unwrap_or_else(|| FALLBACK_EMBEDDING_CACHE_DIR.to_string())
}
fn default_weight_ppr() -> f64 {
    0.40
}
fn default_weight_bm25() -> f64 {
    0.25
}
fn default_weight_semantic() -> f64 {
    0.35
}
fn default_semantic_seed_limit() -> usize {
    5
}
fn default_semantic_search_limit() -> usize {
    200
}

impl Default for EmbeddingConfig {
    fn default() -> Self {
        Self {
            model_id: default_model_id(),
            cache_dir: default_embedding_cache_dir(),
            accelerator: EmbeddingAccelerator::Auto,
            external_endpoint: None,
            external_model: None,
            weight_ppr: default_weight_ppr(),
            weight_bm25: default_weight_bm25(),
            weight_semantic: default_weight_semantic(),
            always_blend_semantic: true,
            semantic_seed_limit: default_semantic_seed_limit(),
            semantic_search_limit: default_semantic_search_limit(),
            auto_repair_cache: true,
        }
    }
}

/// `[cache]` — tuning for the F16 response cache (Feature F16).
///
/// The cache stores ZSTD-compressed responses of deterministic read tools in
/// a `<db>.cache` sidecar. Correctness is key-based: an entry only hits when
/// the persisted `graph_generation` and a filemeta scope digest both still
/// match, so a reindex invalidates everything WITHOUT a background daemon.
/// `max_size_mb` caps total stored size; LRU eviction trims the rest.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CacheConfig {
    /// Maximum total cache size in MiB before LRU eviction kicks in.
    /// Default 256.
    #[serde(default = "default_cache_max_size_mb")]
    pub max_size_mb: u64,
}

fn default_cache_max_size_mb() -> u64 {
    256
}

impl Default for CacheConfig {
    fn default() -> Self {
        Self {
            max_size_mb: default_cache_max_size_mb(),
        }
    }
}

/// `[authz]` — per-repo and explicit project-metadata authorization policy.
///
/// Maps a query bearer token to repo glob patterns and exact project UID
/// grants. An empty pair of maps (or an absent `[authz]` section)
/// leaves the policy *disabled*: every caller resolves to
/// [`VisibleRepos::All`](crate::authz::VisibleRepos::All) and unrestricted
/// project metadata — the historical single-trust-domain behavior. Add either
/// kind of rule and the policy is *enabled*: it fails closed for unknown tokens.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AuthzConfig {
    /// token -> repo glob patterns (matched against `Repo.url` and `Repo.uid`).
    #[serde(default)]
    pub rules: HashMap<String, Vec<String>>,
    /// token -> exact, instance-qualified project UIDs. These grants control
    /// project metadata listing only; repository access still requires a
    /// separate entry in `rules`.
    #[serde(default)]
    pub project_rules: HashMap<String, Vec<String>>,
    /// Explicit opt-in to a loopback UI whose requests carry no identity.
    #[serde(default)]
    pub allow_unrestricted_loopback_ui: bool,
}

impl AuthzConfig {
    fn validate_project_rules(&self) -> anyhow::Result<()> {
        for grants in self.project_rules.values() {
            for (index, uid) in grants.iter().enumerate() {
                let valid = uid
                    .strip_prefix("proj:")
                    .and_then(|uid| uid.split_once(':'))
                    .is_some_and(|(instance, hash)| {
                        validate_instance_id(instance).is_ok()
                            && hash.len() == 12
                            && hash
                                .bytes()
                                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
                    });
                if !valid {
                    // Rule keys are bearer tokens and must stay out of diagnostics.
                    anyhow::bail!(
                        "[authz.project_rules] has an invalid project UID at item {} of a grant list. Expected `proj:<instance>:<hash>` with a 12-character lowercase hexadecimal hash. Copy the UID from `nestweaver list-projects --json` as an admin.",
                        index + 1
                    );
                }
            }
        }
        Ok(())
    }

    /// Build a [`StaticConfigPermissionSource`](crate::authz::StaticConfigPermissionSource)
    /// from this config. Empty repo and project rule maps yield a disabled
    /// source (everyone sees [`VisibleRepos::All`](crate::authz::VisibleRepos::All)).
    pub fn build_permission_source(&self) -> crate::authz::StaticConfigPermissionSource {
        crate::authz::StaticConfigPermissionSource::new(self.rules.clone())
            .with_project_rules(self.project_rules.clone())
    }
}

impl InstanceConfig {
    /// Advisories about `[authz]` and the vaults this config declares. They
    /// never change whether the config is valid: `config validate` prints them
    /// beside a passing result.
    ///
    /// `[authz]` rules grant repositories, not vaults, so a rule pattern that
    /// was meant to grant a `type = "vault"` entry does nothing, and every
    /// declared vault is served to the admin token only. Returns nothing when
    /// the policy has no rule. Never contains a token: only patterns, never
    /// rule keys, are read.
    pub fn authz_advisories(&self) -> Vec<String> {
        let Some(authz) = self
            .authz
            .as_ref()
            .filter(|authz| !authz.rules.is_empty() || !authz.project_rules.is_empty())
        else {
            return Vec::new();
        };
        let vaults: Vec<&RepoConfig> = self
            .repos
            .iter()
            .filter(|repo| matches!(repo.repo_type, Some(RepoType::Vault)))
            .collect();
        if vaults.is_empty() {
            return Vec::new();
        }
        let matches = |pattern: &str, candidate: &str| {
            globset::Glob::new(pattern)
                .map(|glob| glob.compile_matcher().is_match(candidate))
                .unwrap_or(false)
        };
        let mut patterns: Vec<&str> = authz.rules.values().flatten().map(String::as_str).collect();
        patterns.sort_unstable();
        patterns.dedup();
        let mut lines = Vec::new();
        for pattern in patterns {
            let matches_repository = self
                .repos
                .iter()
                .filter(|repo| !matches!(repo.repo_type, Some(RepoType::Vault)))
                .any(|repo| matches(pattern, &repo.url));
            if matches_repository {
                continue;
            }
            for vault in &vaults {
                if matches(pattern, &vault.url) {
                    let name = vault.name.as_deref().unwrap_or(vault.url.as_str());
                    lines.push(format!(
                        "[authz] rule pattern \"{pattern}\" matches no repository but matches \
                         vault \"{name}\"; [authz] rules do not grant vault access, so this \
                         vault stays hidden from the query token."
                    ));
                }
            }
        }
        lines.push(
            "note: [authz] is enabled and this config declares vault repositories; their notes \
             are served to the admin token only (vaults added at runtime are covered too)."
                .to_string(),
        );
        lines
    }
}

/// `[watch]` — vault file-watching configuration.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WatchConfig {
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default = "default_debounce_ms")]
    pub debounce_ms: u64,
}

fn default_true() -> bool {
    true
}
fn default_debounce_ms() -> u64 {
    200
}

impl Default for WatchConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            debounce_ms: 200,
        }
    }
}

/// Default result limit for paginated MCP tool responses.
pub const DEFAULT_RESULT_LIMIT: usize = 50;

/// `[limits]` — default pagination limits for tool responses.
///
/// MCP tools read `default_result_limit` at dispatch time via the
/// thread-local `InstanceConfig` (set by the daemon or direct MCP server).
/// When no instance config is loaded, tools fall back to
/// `DEFAULT_RESULT_LIMIT`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LimitsConfig {
    /// `None` means the operator did NOT set it — NOT "use 50".
    ///
    /// This used to be a `usize` with a serde default, which made it
    /// indistinguishable from a value the operator actually wrote. Every
    /// caller that asked "is a limit configured?" got `Some(50)` from any
    /// parsed config, so merely passing `--config` for an unrelated reason
    /// silently changed `nestweaver search`'s default from 10 to 50. Keeping
    /// the option lets each caller apply its OWN documented default when
    /// nothing was configured. Valid configured values are 1 through 1000.
    #[serde(default)]
    pub default_result_limit: Option<usize>,
}

impl LimitsConfig {
    /// The configured limit, or `builtin` when the operator set none.
    ///
    /// Callers pass their own documented default rather than a shared
    /// constant, because they differ on purpose: `search` documents 10 and
    /// `brain_search` documents 20.
    pub fn result_limit_or(&self, builtin: usize) -> usize {
        self.default_result_limit.unwrap_or(builtin)
    }
}

/// `[response]` — tuning for tiered inline bodies (Feature F8).
///
/// Inline bodies are off by default; the caller must opt in (CLI
/// `--inline-bodies`, MCP `include_bodies: true`). When opted in, a result's
/// body is embedded only if its normalized relevance clears
/// `inline_body_threshold`. Each body is truncated to `inline_max_body_tokens`
/// (chars/4 estimate).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ResponseConfig {
    /// Minimum normalized relevance (0.0–1.0) a result must reach before its
    /// body is embedded inline. Default 0.75.
    #[serde(default = "default_inline_body_threshold")]
    pub inline_body_threshold: f64,
    /// Per-body cap in estimated tokens (chars/4). Default 800.
    #[serde(default = "default_inline_max_body_tokens")]
    pub inline_max_body_tokens: usize,
}

fn default_inline_body_threshold() -> f64 {
    0.75
}

fn default_inline_max_body_tokens() -> usize {
    800
}

impl Default for ResponseConfig {
    fn default() -> Self {
        Self {
            inline_body_threshold: default_inline_body_threshold(),
            inline_max_body_tokens: default_inline_max_body_tokens(),
        }
    }
}

#[derive(Debug, Deserialize, Clone)]
#[serde(deny_unknown_fields)]
pub struct StorageConfig {
    pub backend: String,
    pub path: Option<String>,
    pub bucket: Option<String>,
    pub region: Option<String>,
    pub project_id: Option<String>,
}

#[derive(Debug, Deserialize, Clone)]
#[serde(deny_unknown_fields)]
pub struct WorkspaceConfig {
    pub backend: String,
    pub path: String,
}

#[derive(Debug, Deserialize, Clone)]
#[serde(deny_unknown_fields)]
pub struct InferenceConfig {
    pub endpoint: String,
    pub embedding_model: String,
    pub summary_model: String,
}

#[derive(Debug, Deserialize, Clone)]
#[serde(deny_unknown_fields)]
pub struct GitConfig {
    pub credential_method: String,
}

/// How a repo's contents are indexed. `Code` (the default) runs the language
/// indexer producing Symbol/File nodes; `Vault` runs the markdown indexer
/// producing Note/Section/Heading nodes. Declared via `type = "code" | "vault"`
/// in a `[[repos]]` block — mirrors the `type` discriminator on [`LinkConfig`].
#[derive(Debug, Deserialize, Serialize, Clone, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum RepoType {
    Code,
    Vault,
}

#[derive(Debug, Deserialize, Clone)]
#[serde(deny_unknown_fields)]
pub struct RepoConfig {
    pub url: String,
    /// Index strategy for this repo. Absent → treated as [`RepoType::Code`].
    #[serde(rename = "type", default)]
    pub repo_type: Option<RepoType>,
    /// Optional repo display-name alias. When set, project and feature
    /// configs may refer to the repo by this name even if the DB-indexed
    /// repo is stored under a different display name (typically the
    /// URL-derived basename).
    #[serde(default)]
    pub name: Option<String>,
    pub sparse: Option<bool>,
    pub pin_sha: Option<String>,
    /// Feature F12 — per-repo opt-out for git-activity-dampened CodeRank.
    /// `None`/`Some(true)` → recency dampening applies when a sidecar exists;
    /// `Some(false)` → this repo never has its CodeRank dampened by git
    /// activity (e.g. a vendored/generated repo where commit recency is noise).
    pub use_git_activity: Option<bool>,
    #[serde(default)]
    pub branch: Option<String>,
    #[serde(default)]
    pub poll: Option<String>,
    /// `SKIP_DIRS` names to RE-ADMIT for this repo — the inverse of `exclude`.
    ///
    /// nw-418. This key was DOCUMENTED BEFORE IT EXISTED. `SKIP_DIRS` prunes
    /// directory names like `public`, `vendor`, `dist` at any depth, and
    /// nw-387's disclosure message tells the operator to "re-admit it with
    /// `[[repos]] unskip`" — but `RepoConfig` is `deny_unknown_fields` and had
    /// no such field, so anyone who FOLLOWED that advice got a TOML parse error
    /// and their whole instance config failed to load. Advice that breaks the
    /// thing it claims to fix is worse than the silent drop it was written for.
    ///
    /// Names, not globs, because `SKIP_DIRS` matches a single path COMPONENT at
    /// any depth — `unskip = ["public"]` re-admits every `public/` in the repo.
    /// `target` needs no entry here unless it is REAL build output you want
    /// indexed: since nw-652 it is pruned only beside a `Cargo.toml`/`pom.xml`/
    /// `build.sbt` or when it holds Cargo's `CACHEDIR.TAG`, so a source
    /// `src/screens/target/` is indexed by default.
    /// Use `exclude` for the opposite direction; the two are not
    /// interchangeable and each disclosure names only its own.
    #[serde(default)]
    pub unskip: Vec<String>,
    /// Glob patterns, matched against repo-relative paths, for code this repo
    /// tracks but the graph should not hold.
    ///
    /// This is deliberately NOT a general ignore mechanism. The indexer walks
    /// with `ignore::WalkBuilder` and already honours `.gitignore`, the global
    /// gitignore, and `.git/info/exclude`, so anything git ignores is excluded
    /// without configuration. This covers only the remaining case: source that
    /// is legitimately committed but is not ours to reason about — a vendored
    /// WordPress plugin tree, a checked-in SDK, generated bundles.
    ///
    /// A pattern ending in `/**` also prunes the directory it names, so an
    /// excluded tree is never descended.
    ///
    /// nw-325 — the paragraph above is true in ONE DIRECTION only, and the
    /// other direction was the defect. "Anything git ignores is excluded" holds;
    /// "anything git tracks is included" did NOT. `index::SKIP_DIRS` prunes 33
    /// directory NAMES at any depth, unconditionally, before this `exclude` is
    /// consulted and independently of `git_ignore(true)` — so tracked,
    /// non-ignored first-party source in a directory called `public`, `build`,
    /// `dist`, `out`, `env` or `vendor` is still absent from the graph. It is
    /// now DISCLOSED (`FilesystemReader::skipped_dirs`) and can be re-admitted
    /// per repo (`FilesystemReader::unskipping`), but it is not git's answer.
    /// These globs are additive and do not remove that override.
    #[serde(default)]
    pub exclude: Vec<String>,
}

#[derive(Debug, Deserialize, Clone)]
#[serde(deny_unknown_fields)]
pub struct SchemaExtensions {
    pub extra_node_properties: Option<HashMap<String, HashMap<String, String>>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProjectConfig {
    pub name: String,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub aliases: Vec<String>,
    #[serde(default)]
    pub vault_folder: Option<String>,
    #[serde(default)]
    pub repos: Vec<String>,
    #[serde(default)]
    pub features: Vec<String>,
    #[serde(default)]
    pub components: Vec<String>,
    #[serde(default)]
    pub parent: Option<String>,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default)]
    pub wiki_sources: Vec<WikiSourceConfig>,
    #[serde(default)]
    pub external_refs: Vec<ExternalRefConfig>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WikiSourceConfig {
    pub label: String,
    pub mcp_server: String,
    pub tool: String,
    #[serde(default)]
    pub args: std::collections::HashMap<String, serde_json::Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExternalRefConfig {
    pub label: String,
    pub url: String,
    #[serde(default)]
    pub ref_type: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct McpServerConfig {
    pub name: String,
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub env: std::collections::HashMap<String, String>,
    /// Timeout in seconds for tool calls to this server (default 30).
    #[serde(default)]
    pub timeout_secs: Option<u64>,
}

/// A single `[[upstream]]` entry in the instance config.
///
/// Mirrors the `UpstreamConfig` shape from `nestweaver-client` but lives in
/// the engine crate to avoid a circular dependency. The client crate
/// re-reads these entries via its own discovery layer at connect time.
#[derive(Debug, Deserialize, Clone)]
#[serde(deny_unknown_fields)]
pub struct UpstreamEntry {
    /// Explicit local-vault UID to upstream-vault UID federation identity mapping.
    #[serde(default)]
    pub vault_mappings: std::collections::HashMap<String, String>,

    #[serde(default)]
    pub name: Option<String>,
    pub url: String,
    #[serde(default)]
    pub token: Option<String>,
    #[serde(default = "default_upstream_mode")]
    pub mode: String,
    #[serde(default)]
    pub repos: Vec<String>,
    #[serde(default = "default_upstream_timeout")]
    pub timeout: String,
    /// Path to CA certificate PEM file for self-signed TLS.
    #[serde(default)]
    pub ca_cert: Option<String>,
    /// Cap on the upstream deadline in `fallback` mode, bounded by `timeout`
    /// (default 200ms). nw-834.
    #[serde(default)]
    pub fallback_timeout: Option<String>,
}

fn default_upstream_mode() -> String {
    "fallback".to_string()
}
fn default_upstream_timeout() -> String {
    "1s".to_string()
}

#[derive(Debug, Deserialize, Clone, Default)]
#[serde(deny_unknown_fields)]
pub struct ServerConfig {
    #[serde(default)]
    pub indexing: IndexingConfig,
}

/// `[daemon]` — daemon lifecycle policy.
#[derive(Debug, Deserialize, Clone, Default)]
#[serde(deny_unknown_fields)]
pub struct DaemonConfig {
    /// Emit `RunAtLoad` into the generated macOS launch agent, so the daemon
    /// is *started* at login and not merely registered.
    ///
    /// Opt-in rather than defaulted on: `RunAtLoad` boots a daemon that loads
    /// an embedding model at every login, including for sessions that never
    /// touch NestWeaver. The one-hour idle exit bounds that cost but does not
    /// remove it, so the choice belongs to the operator.
    #[serde(default)]
    pub start_at_login: bool,
}

#[derive(Debug, Deserialize, Clone)]
#[serde(deny_unknown_fields)]
pub struct IndexingConfig {
    #[serde(default = "default_workers")]
    pub workers: usize,
    #[serde(default = "default_min_poll", alias = "poll_min")]
    pub min_poll: String,
    #[serde(default = "default_max_poll", alias = "poll_max")]
    pub max_poll: String,
}

fn default_workers() -> usize {
    8
}
fn default_min_poll() -> String {
    "45s".to_string()
}
fn default_max_poll() -> String {
    "8h".to_string()
}

impl Default for IndexingConfig {
    fn default() -> Self {
        Self {
            workers: default_workers(),
            min_poll: default_min_poll(),
            max_poll: default_max_poll(),
        }
    }
}

/// Upper bound for `[server.indexing] workers`. Far above any useful pool and
/// far below `tokio::sync::Semaphore::MAX_PERMITS`, which a larger value would
/// panic the worker task on (nw-910).
pub const MAX_INDEXING_WORKERS: usize = 1024;

impl IndexingConfig {
    /// Reject values that would wedge or panic the index worker and the poll
    /// scheduler (nw-910, nw-880). Called from [`InstanceConfig::from_toml_str`]
    /// so both startup and reload fail with a clear error instead.
    pub fn validate(&self) -> Result<(), anyhow::Error> {
        if !(1..=MAX_INDEXING_WORKERS).contains(&self.workers) {
            anyhow::bail!(
                "[server.indexing] workers must be between 1 and {MAX_INDEXING_WORKERS}, got {}",
                self.workers
            );
        }
        // An unparseable duration keeps the long-standing behaviour: warn and
        // fall back to the default the daemon uses (`unwrap_or` in server.rs
        // takes the same defaults). Only a value that would break the
        // scheduler hard-fails: an explicit zero, or min_poll > max_poll
        // (compared after substituting defaults, so the comparison is real).
        let resolve = |key: &str,
                       value: &str,
                       default: String|
         -> Result<std::time::Duration, anyhow::Error> {
            match parse_duration(value) {
                Some(d) if d.is_zero() => {
                    anyhow::bail!("[server.indexing] {key} must be greater than zero")
                }
                Some(d) => Ok(d),
                None => {
                    tracing::warn!(
                        "server.indexing.{key} = {value:?} is not a valid duration \
                         (accepted units: ms, s, m, h); using default {default}"
                    );
                    Ok(parse_duration(&default).expect("default durations parse"))
                }
            }
        };
        let min = resolve("min_poll", &self.min_poll, default_min_poll())?;
        let max = resolve("max_poll", &self.max_poll, default_max_poll())?;
        if min > max {
            anyhow::bail!(
                "[server.indexing] min_poll ({}) must not exceed max_poll ({})",
                self.min_poll,
                self.max_poll
            );
        }
        Ok(())
    }
}

/// Parse a `[[repos]] poll` value: exactly `never`, `manual` or a
/// [`parse_duration`] value. Anything else (`Manual`, `nevr`, `""`) is an
/// error naming the value; matching is case-sensitive on purpose, since a
/// case-insensitive match would silently change which repos take webhooks
/// (nw-8f6b). The one parser behind the scheduler seed, the admin reload and
/// `config validate`.
pub fn parse_poll_override(value: &str) -> Result<crate::scheduler::PollOverride, String> {
    match value {
        "never" => Ok(crate::scheduler::PollOverride::Never),
        "manual" => Ok(crate::scheduler::PollOverride::Manual),
        other => parse_duration(other)
            .map(crate::scheduler::PollOverride::Fixed)
            .ok_or_else(|| {
                format!(
                    "poll = {other:?} is not \"never\", \"manual\" or a duration such as \"30s\""
                )
            }),
    }
}

pub fn parse_duration(s: &str) -> Option<std::time::Duration> {
    let s = s.trim();
    if s.is_empty() {
        return None;
    }
    let (num_str, unit) = if let Some(stripped) = s.strip_suffix("ms") {
        (stripped, "ms")
    } else {
        let last = s.chars().last()?;
        (
            &s[..s.len() - 1],
            if last == 's' {
                "s"
            } else if last == 'm' {
                "m"
            } else if last == 'h' {
                "h"
            } else {
                return None;
            },
        )
    };
    let num: u64 = num_str.parse().ok()?;
    match unit {
        "ms" => Some(std::time::Duration::from_millis(num)),
        "s" => Some(std::time::Duration::from_secs(num)),
        "m" => num.checked_mul(60).map(std::time::Duration::from_secs),
        "h" => num.checked_mul(3600).map(std::time::Duration::from_secs),
        _ => None,
    }
}

/// Validate an `instance_id` for use in graph uids.
///
/// nw-052: the instance id is embedded verbatim in colon-delimited uids such as
/// `repo:<instance>:<hash>` and `sym:repo:<instance>:<hash>:…`. A colon in the
/// instance id makes those uids ambiguous for any consumer that splits on `:`.
/// We reject rather than sanitize so two configs can't silently collapse into
/// one instance. Whitespace is likewise rejected as a uid/path troublemaker.
/// Empty IDs are rejected because every graph write must have an owning
/// instance. "default" and ordinary names (`a-b_c`, `my.instance`) remain
/// valid.
///
/// The id is also a directory name (`<data dir>/nestweaver/<instance>/snapshot`,
/// `snapshot-<instance>`), so path separators, control characters and the
/// `.`/`..` components are rejected: `instance_id = "../../evil"` must not
/// name a directory outside the data directory.
pub fn validate_instance_id(instance_id: &str) -> Result<(), anyhow::Error> {
    if instance_id.is_empty() {
        anyhow::bail!("invalid instance_id: value must not be empty");
    }
    if let Some(bad) = instance_id.chars().find(|c| *c == ':' || c.is_whitespace()) {
        anyhow::bail!(
            "invalid instance_id {instance_id:?}: character {bad:?} is not allowed \
             (colons and whitespace break graph uids like `repo:<instance>:<hash>`)"
        );
    }
    if let Some(bad) = instance_id
        .chars()
        .find(|c| matches!(c, '/' | '\\') || c.is_control())
    {
        anyhow::bail!(
            "invalid instance_id {instance_id:?}: character {bad:?} is not allowed \
             (the instance id names a directory)"
        );
    }
    if matches!(instance_id, "." | "..") {
        anyhow::bail!(
            "invalid instance_id {instance_id:?}: `.` and `..` are not allowed \
             (the instance id names a directory)"
        );
    }
    Ok(())
}

/// TOML errors can carry the input, offending values, and map keys. Config
/// map keys include bearer tokens, so only return a location and a fixed reason.
fn parse_config_toml<T: serde::de::DeserializeOwned>(input: &str) -> anyhow::Result<T> {
    toml::from_str(input).map_err(|error| {
        let reason = [
            ("unknown field", "unknown field"),
            ("missing field", "missing required field"),
            ("invalid type", "invalid value type"),
            ("unknown variant", "unsupported value"),
            ("duplicate key", "duplicate key"),
        ]
        .into_iter()
        .find_map(|(prefix, reason)| error.message().starts_with(prefix).then_some(reason))
        .unwrap_or("invalid syntax or value");

        if let Some(span) = error.span() {
            let before = &input[..input.floor_char_boundary(span.start.min(input.len()))];
            let line = before.bytes().filter(|&byte| byte == b'\n').count() + 1;
            let column = before.rsplit('\n').next().unwrap_or("").chars().count() + 1;
            anyhow::anyhow!("TOML parse error at line {line}, column {column}: {reason}")
        } else {
            anyhow::anyhow!("TOML parse error: {reason}")
        }
    })
}

fn reject_obsolete_instance_shape(s: &str) -> Result<(), anyhow::Error> {
    let document: toml::Value = parse_config_toml(s)?;
    let Some(table) = document.as_table() else {
        return Ok(());
    };

    let mut issues = Vec::new();
    if table.contains_key("instance") {
        issues.push(
            "obsolete [instance] table; replace `[instance] name = \"...\"` with the \
             top-level `instance_id = \"...\"` field",
        );
    }
    let repo_uses_path = table
        .get("repos")
        .and_then(toml::Value::as_array)
        .is_some_and(|repos| {
            repos.iter().any(|repo| {
                repo.as_table()
                    .is_some_and(|repo| repo.contains_key("path"))
            })
        });
    if repo_uses_path {
        issues.push("obsolete `[[repos]].path`; each `[[repos]]` entry requires `url = \"...\"`");
    }

    if !issues.is_empty() {
        anyhow::bail!(
            "unsupported instance configuration shape: {}",
            issues.join("; ")
        );
    }
    Ok(())
}

/// Normalize a repo reference so a `file://` url, a bare path, and a git
/// remote compare on equal terms. Trailing slashes are insignificant.
fn normalize_repo_ref(value: &str) -> &str {
    value
        .strip_prefix("file://")
        .unwrap_or(value)
        .trim_end_matches('/')
}

/// Whether a declared repo reference — a `[[repos]] url`, or a path/URL
/// written directly into `[[projects]] repos` — names the indexed repo with
/// this identity `repo_url` and local checkout `repo_path`.
///
/// Matches EITHER the identity url or the checkout path, lexically and (for
/// existing absolute paths) canonically, because the same repo is spelled
/// three ways in practice: `brain-setup.sh` indexes by path, the graph records
/// the git origin, and vault entries use a `file://` url. macOS additionally
/// spells temporary roots through both /var and /private/var.
///
/// nw-674: `pub` so project membership resolves a `[[repos]]` alias exactly as
/// `exclude`/`unskip` do. Membership had its own url-only comparison, so an
/// alias whose `url` was a checkout path matched here and silently matched
/// nothing there.
pub fn repo_ref_identifies(declared: &str, repo_url: &str, repo_path: Option<&Path>) -> bool {
    fn canonical_local(value: &str) -> Option<std::path::PathBuf> {
        let path = Path::new(value.strip_prefix("file://").unwrap_or(value));
        if path.is_absolute() {
            path.canonicalize().ok()
        } else {
            None
        }
    }
    let normalized = normalize_repo_ref(declared);
    if normalized.is_empty() {
        return false;
    }
    if normalized == normalize_repo_ref(repo_url)
        || repo_path.is_some_and(|path| normalized == normalize_repo_ref(&path.to_string_lossy()))
    {
        return true;
    }
    canonical_local(declared).is_some_and(|declared| {
        canonical_local(repo_url).as_ref() == Some(&declared)
            || repo_path.and_then(|path| path.canonicalize().ok()).as_ref() == Some(&declared)
    })
}

impl InstanceConfig {
    /// Exclude globs declared for a repo by a `[[repos]]` entry, or an empty
    /// slice when it declares none — the common case, and why this returns a
    /// slice rather than an Option.
    ///
    /// A `[[repos]] url` is matched against EITHER the repo's identity url or
    /// its local checkout path, because the same repo is spelled three ways in
    /// practice: `brain-setup.sh` indexes by path, the graph records the git
    /// origin, and vault entries use a `file://` url. Requiring one spelling
    /// would make a declared exclude silently do nothing.
    pub fn exclude_globs_for(&self, repo_url: &str, repo_path: Option<&Path>) -> &[String] {
        self.repo_eligibility_entry(repo_url, repo_path)
            .map_or(&[][..], |repo| repo.exclude.as_slice())
    }

    /// The `SKIP_DIRS` names this repo re-admits. Resolves by URL or by local
    /// checkout path, exactly as [`Self::exclude_globs_for`] does, so the two
    /// halves of the same `[[repos]]` block can never resolve differently.
    pub fn unskip_names_for(&self, repo_url: &str, repo_path: Option<&Path>) -> &[String] {
        self.repo_eligibility_entry(repo_url, repo_path)
            .map_or(&[][..], |repo| repo.unskip.as_slice())
    }

    fn repo_eligibility_entry(
        &self,
        repo_url: &str,
        repo_path: Option<&Path>,
    ) -> Option<&RepoConfig> {
        if self.repos.is_empty() {
            return None;
        }
        self.repos
            .iter()
            .find(|repo| repo_ref_identifies(&repo.url, repo_url, repo_path))
    }

    /// The DB path declared by this instance, if any.
    pub fn db_path(&self) -> Option<std::path::PathBuf> {
        self.db.as_ref().map(std::path::PathBuf::from)
    }

    /// Enforce this configuration's optional brain identity assertion against
    /// an opened graph store.
    pub fn assert_expected_brain(
        &self,
        store: &nestweaver_store::GraphStore,
    ) -> Result<Option<nestweaver_store::PublicationIdentity>, anyhow::Error> {
        self.expected_brain_uuid
            .as_deref()
            .map(|expected| {
                store.assert_brain_uuid(expected).map_err(|error| {
                    anyhow::anyhow!(
                        "instance '{}' cannot bind its expected_brain_uuid: {error}",
                        self.instance_id
                    )
                })
            })
            .transpose()
    }

    /// Parse an `InstanceConfig` from a TOML string.
    pub fn from_toml_str(s: &str) -> Result<Self, anyhow::Error> {
        reject_obsolete_instance_shape(s)?;
        let mut config: Self = parse_config_toml(s)?;
        // nw-052: reject an instance_id containing a colon (or other uid
        // delimiters) up front — it flows into `repo:<instance>:<hash>` /
        // `sym:repo:<instance>:<hash>:…` uids where a colon is ambiguous for
        // any split-on-colon consumer.
        validate_instance_id(&config.instance_id)?;
        if let Some(authz) = &config.authz {
            authz.validate_project_rules()?;
        }
        if let Some(expected) = config.expected_brain_uuid.as_deref() {
            let parsed = uuid::Uuid::parse_str(expected).map_err(|error| {
                anyhow::anyhow!("invalid expected_brain_uuid '{expected}': {error}")
            })?;
            if parsed.is_nil() {
                anyhow::bail!("invalid expected_brain_uuid: nil UUID is not a data identity");
            }
            config.expected_brain_uuid = Some(parsed.to_string());
        }
        config.server.indexing.validate()?;
        // nw-828: the credential method selects the auth wiring for every
        // server-mode git command. An unknown value used to be accepted here and
        // silently select no helper at all; fail the load instead, with the same
        // rule `pull` and the CLI already apply.
        crate::pull::validate_credential_method(&config.git.credential_method)
            .map_err(|error| anyhow::anyhow!("[git] credential_method: {error}"))?;
        crate::index_limits::IndexLimits::new(config.indexing.max_source_file_bytes)?;
        crate::index_limits::NoteLimits::new(config.indexing.max_note_bytes)?;
        // nw-908: `[[repos]] exclude` globs are compiled by every reader that
        // honours them, including the server worker for each job. An invalid
        // glob must fail the config load, not dead-letter every index job of
        // that repo. Compiled by the reader itself, so the load check and the
        // use can never disagree about what is valid.
        for repo in &config.repos {
            crate::content_reader::FilesystemReader::new(Path::new("."))
                .excluding(&repo.exclude)
                .map_err(|e| e.context(format!("[[repos]] {}: invalid exclude", repo.url)))?;
        }
        if let Some(limit) = config.limits.default_result_limit
            && !(1..=1000).contains(&limit)
        {
            anyhow::bail!("limits.default_result_limit must be between 1 and 1000, got {limit}");
        }

        // Fail config loading on an unparseable reconcile interval. Silently
        // treating a typo as "disabled" would reintroduce exactly the failure
        // this loop exists to remove: trigrams quietly going stale with no
        // signal anywhere, which is only visible in `regex-search --json`.
        if parse_reconcile_interval(&config.indexing.trigram_reconcile_interval).is_none() {
            anyhow::bail!(
                "[indexing] trigram_reconcile_interval: {:?} is not a duration \
                 (expected e.g. \"30s\", \"5m\", or \"0\" to disable)",
                config.indexing.trigram_reconcile_interval
            );
        }
        // Feature F6: clamp ranking-prior multipliers into bounds on load so
        // downstream code can trust the values without re-validating.
        config.ranking.clamp_multipliers();
        // Finding #7: validate seed-resolution rules, clamp factors, and
        // synthesize a deprecation shim from `[ranking].test_path_patterns`
        // when callers haven't moved to `[seed_resolution]` yet.
        validate_and_normalize_seed_resolution(&mut config.seed_resolution, &config.ranking)?;
        if config.inference.endpoint.is_empty() {
            anyhow::bail!("inference.endpoint must be set (no global default allowed)");
        }

        // Validate features and links — warn but don't fail.
        if let Some(features) = &config.features {
            for feature in features {
                if feature.repos.is_empty() {
                    tracing::warn!(
                        "feature '{}' has no repos declared — it will match nothing",
                        feature.name
                    );
                }
                if feature.entry_points.is_empty() {
                    tracing::warn!(
                        "feature '{}' has no entry_points declared — context will be empty",
                        feature.name
                    );
                }
            }
        }
        if let Some(links) = &config.links {
            for link in links {
                if link.from == link.to {
                    tracing::warn!(
                        "link from '{}' to '{}' has the same repo on both ends — this is likely a mistake",
                        link.from,
                        link.to
                    );
                }
            }
        }

        Ok(config)
    }

    pub fn from_file(path: &std::path::Path) -> Result<Self, anyhow::Error> {
        let contents = read_bounded_config(path)?;
        Self::from_file_contents(path, &contents)
    }

    /// Parse `contents` as the config file at `path`: [`Self::from_file`]
    /// without the read. A caller that must hash or compare the exact bytes it
    /// parses reads them once with [`read_instance_config_file`] and passes
    /// them here, so no second read can see a different file.
    pub fn from_file_contents(
        path: &std::path::Path,
        contents: &str,
    ) -> Result<Self, anyhow::Error> {
        let mut config = Self::from_toml_str(contents)?;
        if let Some(db) = config.db.as_deref() {
            config.db = Some(
                file_database_path(db, path, dirs::home_dir().as_deref())?
                    .to_string_lossy()
                    .into_owned(),
            );
        }
        Ok(config)
    }

    /// [`Self::from_file`] followed by [`Self::semantic_problems`]: the one
    /// load the daemon entry points (start, the restart pre-check, the web
    /// config reload) share. A problem whose rule
    /// [`SemanticRule::refuses_at_runtime`] fails the load, with the messages
    /// joined by `"; "`. Every other problem is returned as a warning for the
    /// caller to report. `config validate` does not use this: it refuses all
    /// four rules through [`Self::validate_semantics`].
    pub fn from_file_validated(
        path: &std::path::Path,
    ) -> Result<(Self, Vec<String>), anyhow::Error> {
        let config = Self::from_file(path)?;
        let (refusing, warnings): (Vec<_>, Vec<_>) = config
            .semantic_problems()
            .into_iter()
            .partition(|problem| problem.rule.refuses_at_runtime());
        if refusing.is_empty() {
            Ok((
                config,
                warnings
                    .into_iter()
                    .map(|problem| problem.message)
                    .collect(),
            ))
        } else {
            let messages: Vec<String> = refusing.into_iter().map(|p| p.message).collect();
            Err(anyhow::anyhow!("{}", messages.join("; ")))
        }
    }

    /// Every message from [`Self::semantic_problems`], for `config validate`,
    /// which refuses all of them.
    pub fn validate_semantics(&self) -> Vec<String> {
        self.semantic_problems()
            .into_iter()
            .map(|problem| problem.message)
            .collect()
    }

    /// Semantic rules beyond "it parses" (nw-838). Not part of
    /// [`Self::from_toml_str`] on purpose: many readers load configs they do
    /// not enforce these rules on.
    ///
    /// Retrieval weights are normalized by their finite positive sum. Negative,
    /// non-finite, all-zero and overflowing triples are refused.
    /// Repository identity is keyed by url, so a duplicate name is a warning
    /// while a duplicate url claims one repository twice and refuses.
    ///
    /// Duplicate urls are compared in three key spaces that never meet:
    /// - verbatim: a url with `://`, an scp-like `host:path` url or one that
    ///   starts with `~` is compared as written (`~` is expanded on some
    ///   runtime paths only);
    /// - absolute: any other absolute path is compared by its canonical path
    ///   when it exists (symlinks, `.` and `..` resolved by the filesystem),
    ///   else by its lexical form;
    /// - relative: any other url is compared by its lexical form only, never
    ///   joined to the config or working directory.
    ///
    /// The lexical form drops `.` components and repeated or trailing
    /// separators and keeps `..` as written. Missed duplicates (`a/../b`
    /// against `b`, a relative path against its absolute spelling, case on
    /// macOS, `.git` on local paths) are accepted; a false refusal is not.
    pub fn semantic_problems(&self) -> Vec<SemanticProblem> {
        self.semantic_problems_with(&|path| std::fs::canonicalize(path))
    }

    /// [`Self::semantic_problems`] with the realpath step supplied by the
    /// caller, so a test can count the filesystem lookups a check makes
    /// (nw-1000).
    pub fn semantic_problems_with(
        &self,
        canonicalize: &dyn Fn(&std::path::Path) -> std::io::Result<std::path::PathBuf>,
    ) -> Vec<SemanticProblem> {
        let mut problems = Vec::new();
        let embedding = &self.embedding;
        if let Err(reason) = normalize_retrieval_weights([
            embedding.weight_ppr,
            embedding.weight_bm25,
            embedding.weight_semantic,
        ]) {
            problems.push(SemanticProblem {
                rule: SemanticRule::WeightValue,
                message: format!("[embedding] {reason}"),
            });
        }
        for repo in &self.repos {
            if let Some(poll) = repo.poll.as_deref()
                && let Err(reason) = parse_poll_override(poll)
            {
                problems.push(SemanticProblem {
                    rule: SemanticRule::PollValue,
                    message: format!("[[repos]] {:?}: {reason}", repo.url),
                });
            }
        }
        let mut names = std::collections::HashSet::new();
        let mut urls: std::collections::HashMap<RepoUrlKey, &str> =
            std::collections::HashMap::new();
        for repo in &self.repos {
            if let Some(name) = repo.name.as_deref()
                && !names.insert(name.to_lowercase())
            {
                problems.push(SemanticProblem {
                    rule: SemanticRule::DuplicateRepoName,
                    message: format!("duplicate [[repos]] name {name:?}"),
                });
            }
            match urls.entry(repo_url_duplicate_key(&repo.url, canonicalize)) {
                std::collections::hash_map::Entry::Vacant(slot) => {
                    slot.insert(repo.url.as_str());
                }
                std::collections::hash_map::Entry::Occupied(first) => {
                    let message = if *first.get() == repo.url {
                        format!("duplicate [[repos]] url {:?}", repo.url)
                    } else {
                        format!(
                            "duplicate [[repos]] url {:?} (the same directory as {:?})",
                            repo.url,
                            first.get()
                        )
                    };
                    problems.push(SemanticProblem {
                        rule: SemanticRule::DuplicateRepoUrl,
                        message,
                    });
                }
            }
        }
        problems
    }
}

/// Validate and normalize the effective retrieval blend for all callers.
pub fn normalize_retrieval_weights(weights: [f64; 3]) -> Result<[f64; 3], &'static str> {
    if weights
        .iter()
        .any(|weight| !weight.is_finite() || *weight < 0.0)
    {
        return Err(
            "retrieval weights (weight_ppr, weight_bm25, weight_semantic) must be finite, non-negative numbers",
        );
    }
    let sum: f64 = weights.iter().sum();
    if !sum.is_finite() {
        return Err(
            "retrieval weights (weight_ppr, weight_bm25, weight_semantic) have a sum that is not a finite number",
        );
    }
    if sum == 0.0 {
        return Err(
            "retrieval weights (weight_ppr, weight_bm25, weight_semantic) must have a positive sum",
        );
    }
    Ok(weights.map(|weight| weight / sum))
}

/// Shared live retrieval defaults, updated only after a successful reload.
pub type RuntimeRetrievalWeights = std::sync::Arc<std::sync::RwLock<Option<[f64; 3]>>>;

/// Apply the live retrieval override to the boot config for this dispatch.
pub fn retrieval_config_for_dispatch(
    config: &Option<std::sync::Arc<InstanceConfig>>,
    runtime: &RuntimeRetrievalWeights,
) -> Option<std::sync::Arc<InstanceConfig>> {
    let weights = *runtime
        .read()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    match (config, weights) {
        (Some(config), Some([ppr, bm25, semantic])) => {
            let mut config = config.clone();
            let embedding = &mut std::sync::Arc::make_mut(&mut config).embedding;
            embedding.weight_ppr = ppr;
            embedding.weight_bm25 = bm25;
            embedding.weight_semantic = semantic;
            Some(config)
        }
        _ => config.clone(),
    }
}

/// The semantic rules [`InstanceConfig::semantic_problems`] checks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SemanticRule {
    WeightValue,
    DuplicateRepoName,
    DuplicateRepoUrl,
    /// A `[[repos]] poll` value that is not `never`, `manual` or a duration
    /// (nw-8f6b). Warns at runtime and keeps the adaptive fallback.
    PollValue,
}

impl SemanticRule {
    /// Daemon start, the restart pre-check and the web reload refuse a config
    /// that breaks this rule; otherwise they warn. `config validate` refuses all.
    pub fn refuses_at_runtime(self) -> bool {
        matches!(self, Self::WeightValue | Self::DuplicateRepoUrl)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SemanticProblem {
    pub rule: SemanticRule,
    pub message: String,
}

/// A `[[repos]]` url reduced to a duplicate-detection key. Keys are only ever
/// compared within one variant, so a key of one space never equals a key of
/// another.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum RepoUrlKey {
    Verbatim(String),
    Absolute(std::path::PathBuf),
    Relative(std::path::PathBuf),
}

/// Map a url to its duplicate-detection key. See
/// [`InstanceConfig::semantic_problems`] for the three key spaces. Reads the
/// filesystem only through `canonicalize` (realpath), which never opens the
/// target, and falls back to the lexical form when that fails.
fn repo_url_duplicate_key(
    url: &str,
    canonicalize: &dyn Fn(&std::path::Path) -> std::io::Result<std::path::PathBuf>,
) -> RepoUrlKey {
    use std::path::Component;
    if url.contains("://") || url.starts_with('~') {
        return RepoUrlKey::Verbatim(url.to_string());
    }
    if let Some(colon) = url.find(':')
        && !url[..colon].contains('/')
    {
        return RepoUrlKey::Verbatim(url.to_string());
    }
    let path = std::path::Path::new(url);
    if path.is_absolute()
        && let Ok(canonical) = canonicalize(path)
    {
        return RepoUrlKey::Absolute(canonical);
    }
    let mut lexical = std::path::PathBuf::new();
    for component in path.components() {
        if !matches!(component, Component::CurDir) {
            lexical.push(component.as_os_str());
        }
    }
    if lexical.as_os_str().is_empty() {
        lexical.push(".");
    }
    if path.is_absolute() {
        RepoUrlKey::Absolute(lexical)
    } else {
        RepoUrlKey::Relative(lexical)
    }
}

/// Largest instance config read, in bytes. A real config is a few KiB; the
/// bound exists so `--config /dev/zero` (or a mistyped multi-GB file) fails
/// promptly instead of reading until memory runs out.
pub const MAX_INSTANCE_CONFIG_BYTES: u64 = 4 * 1024 * 1024;

/// The bytes of the instance config file at `path`, read once under the same
/// rules as [`InstanceConfig::from_file`]: a regular file (judged on the opened
/// handle, so a FIFO is never waited on), at most
/// [`MAX_INSTANCE_CONFIG_BYTES`], valid UTF-8.
pub fn read_instance_config_file(path: &std::path::Path) -> Result<String, anyhow::Error> {
    read_bounded_config(path)
}

fn read_bounded_config(path: &std::path::Path) -> Result<String, anyhow::Error> {
    use std::io::Read;
    // nw-838: opening a FIFO for reading blocks until a writer appears, which
    // would defeat the size bound below. Open without blocking and judge the
    // OPENED handle (fstat), so a path swapped for a FIFO between a check and
    // the open cannot slip through. Symlinks to regular files are followed.
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NONBLOCK);
    }
    if let Ok(metadata) = std::fs::metadata(path)
        && !metadata.is_file()
    {
        anyhow::bail!(
            "{} is not a regular file (FIFO, socket, device or directory); refusing to read it",
            path.display()
        );
    }
    let file = options.open(path)?;
    if !file.metadata()?.is_file() {
        anyhow::bail!(
            "{} is not a regular file (FIFO, socket, device or directory); refusing to read it",
            path.display()
        );
    }
    let mut bytes = Vec::new();
    file.take(MAX_INSTANCE_CONFIG_BYTES + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_INSTANCE_CONFIG_BYTES {
        anyhow::bail!(
            "{} is larger than {} MiB, which no instance config is; refusing to read it",
            path.display(),
            MAX_INSTANCE_CONFIG_BYTES / (1024 * 1024)
        );
    }
    String::from_utf8(bytes).map_err(|_| anyhow::anyhow!("{} is not valid UTF-8", path.display()))
}

// File configuration paths follow the canonical config's directory; raw TOML
// and explicit CLI database arguments retain their existing interpretation.
fn file_database_path(
    db: &str,
    config: &std::path::Path,
    home: Option<&std::path::Path>,
) -> anyhow::Result<std::path::PathBuf> {
    let expanded = if let Some(rest) = db.strip_prefix("~/") {
        home.ok_or_else(|| anyhow::anyhow!("cannot expand config db without a home directory"))?
            .join(rest)
    } else {
        std::path::PathBuf::from(db)
    };
    let config = std::fs::canonicalize(config)?;
    let absolute = if expanded.is_absolute() {
        expanded
    } else {
        config
            .parent()
            .expect("config file has a parent")
            .join(expanded)
    };
    let name = absolute
        .file_name()
        .ok_or_else(|| anyhow::anyhow!("config db must name a database"))?;
    let parent = absolute
        .parent()
        .ok_or_else(|| anyhow::anyhow!("config db must have a parent"))?;
    let normalized_parent = std::fs::canonicalize(parent).unwrap_or_else(|_| {
        let mut normalized = std::path::PathBuf::new();
        for component in parent.components() {
            match component {
                std::path::Component::CurDir => {}
                std::path::Component::ParentDir => {
                    normalized.pop();
                }
                other => normalized.push(other.as_os_str()),
            }
        }
        normalized
    });
    let logical = normalized_parent.join(name);
    if crate::publication::default_publication_root(&logical)
        .join("CURRENT")
        .exists()
    {
        Ok(logical)
    } else {
        Ok(std::fs::canonicalize(&logical).unwrap_or(logical))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExpectedBrainAdoption {
    pub previous: Option<String>,
    pub adopted: String,
    pub changed: bool,
}

/// Serialize config read/modify/replace in-process and across cooperating
/// processes. The sidecar inode is stable across atomic config replacements.
static CONFIG_FILE_MUTATION_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn lock_config_file_mutation() -> std::sync::MutexGuard<'static, ()> {
    // A panic while holding the lock cannot leave the file half-written (all
    // writes are atomic replaces), so a poisoned lock is safe to reuse.
    CONFIG_FILE_MUTATION_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

struct ConfigPathLock(std::fs::File);

impl Drop for ConfigPathLock {
    fn drop(&mut self) {
        // A concurrent fork can keep this open file description alive until
        // exec, even with O_CLOEXEC. Release the lock before the in-process
        // mutation guard is dropped instead of relying on the last close.
        if let Err(error) = self.0.unlock() {
            tracing::warn!(%error, "failed to explicitly release config mutation lock");
        }
    }
}

fn lock_config_path(path: &std::path::Path) -> Result<ConfigPathLock, anyhow::Error> {
    let real = std::fs::canonicalize(path)?;
    let lock_path = real.with_file_name(format!(
        "{}.lock",
        real.file_name().unwrap().to_string_lossy()
    ));
    let mut options = std::fs::OpenOptions::new();
    options.create(true).truncate(false).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC);
    }
    let file = options.open(&lock_path)?;
    anyhow::ensure!(
        file.metadata()?.is_file(),
        "config lock is not a regular file"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let metadata = file.metadata()?;
        anyhow::ensure!(
            metadata.uid() == unsafe { libc::geteuid() } && metadata.nlink() == 1,
            "config lock must have one link and belong to the current user"
        );
    }
    file.try_lock().map_err(|e| {
        anyhow::anyhow!(
            "config is being edited by another process ({}): {e}",
            lock_path.display()
        )
    })?;
    Ok(ConfigPathLock(file))
}

/// Atomically replace the config file with `contents` (nw-900): readers see
/// either the old or the new file, never a truncated one.
///
/// A symlinked `path` is resolved first so the link is preserved and its
/// target is the file replaced. Replacement is rename-based, so the containing
/// directory must be writable; a single-file bind mount cannot be renamed over
/// (EBUSY); and only the file mode is carried over (not owner/ACL/xattrs/
/// hardlinks). There is deliberately no in-place fallback: it would give up
/// the no-torn-read guarantee.
fn write_config_file_atomic(path: &std::path::Path, contents: &str) -> std::io::Result<()> {
    use std::io::Write;
    let real = std::fs::canonicalize(path)?;
    nestweaver_store::durable_sidecar::atomic_replace_file(&real, |file| {
        file.write_all(contents.as_bytes())
    })
}

/// Explicitly bind an instance config to `brain_uuid` while preserving TOML
/// comments and formatting. The complete edited config is validated before a
/// crash-safe same-directory replacement; a dry run performs every check but
/// does not write.
pub fn adopt_expected_brain_uuid(
    path: &std::path::Path,
    brain_uuid: &str,
    dry_run: bool,
) -> Result<ExpectedBrainAdoption, anyhow::Error> {
    let parsed = uuid::Uuid::parse_str(brain_uuid)
        .map_err(|error| anyhow::anyhow!("invalid brain UUID '{brain_uuid}': {error}"))?;
    if parsed.is_nil() {
        anyhow::bail!("invalid brain UUID: nil UUID is not a data identity");
    }
    // Preview reads one snapshot and has no writer-side filesystem effects.
    let _config_lock = (!dry_run).then(lock_config_file_mutation);
    let _path_lock = if dry_run {
        None
    } else {
        Some(lock_config_path(path)?)
    };
    let adopted = parsed.to_string();
    let source = read_bounded_config(path)?;
    let mut document = source.parse::<toml_edit::DocumentMut>()?;
    let previous = document
        .get("expected_brain_uuid")
        .and_then(toml_edit::Item::as_str)
        .map(ToOwned::to_owned);
    document["expected_brain_uuid"] = toml_edit::value(adopted.clone());
    let rendered = document.to_string();
    InstanceConfig::from_toml_str(&rendered)
        .map_err(|error| anyhow::anyhow!("adopted config would be invalid: {error}"))?;
    let changed = source != rendered;
    if changed && !dry_run {
        write_config_file_atomic(path, &rendered)?;
    }
    Ok(ExpectedBrainAdoption {
        previous,
        adopted,
        changed,
    })
}

/// Append a `[[repos]]` entry to an instance config file if it is not already
/// present. Returns `true` when the file was changed.
/// Remove a top-level `repos = []` (empty inline array) line so a subsequent
/// `[[repos]]` append doesn't collide with it into a duplicate `repos` key.
/// Only the EMPTY inline form is stripped (whitespace-insensitive: `repos=[]`,
/// `repos = [ ]`); non-empty inline arrays and `[[repos]]` blocks are preserved.
fn strip_empty_inline_repos(contents: &str) -> String {
    let is_empty_repos_line = |line: &str| {
        let t = line.trim();
        let Some(rest) = t.strip_prefix("repos") else {
            return false;
        };
        let Some(rest) = rest.trim_start().strip_prefix('=') else {
            return false;
        };
        rest.chars()
            .filter(|c| !c.is_whitespace())
            .collect::<String>()
            == "[]"
    };
    let kept: Vec<&str> = contents
        .lines()
        .filter(|l| !is_empty_repos_line(l))
        .collect();
    let mut out = kept.join("\n");
    if contents.ends_with('\n') {
        out.push('\n');
    }
    out
}

pub fn append_repo_to_config_file(
    path: &std::path::Path,
    url: &str,
    branch: Option<&str>,
) -> Result<bool, anyhow::Error> {
    let _config_lock = lock_config_file_mutation();
    let _path_lock = lock_config_path(path)?;
    let mut contents = read_bounded_config(path)?;
    let cfg = InstanceConfig::from_toml_str(&contents)?;
    let target = crate::jobs::canonical_repo_id(url);
    if cfg
        .repos
        .iter()
        .any(|repo| crate::jobs::canonical_repo_id(&repo.url) == target)
    {
        return Ok(false);
    }

    // A config may declare an empty repo set as an inline `repos = []` (the
    // shipped template's form). Appending a `[[repos]]` table-array on top of
    // that inline key produces a DUPLICATE `repos` key and corrupts the file, so
    // strip the empty inline line first. `[[repos]]` blocks and non-empty inline
    // arrays are left untouched (multiple `[[repos]]` blocks coexist fine).
    contents = strip_empty_inline_repos(&contents);

    if !contents.ends_with('\n') {
        contents.push('\n');
    }
    contents.push_str("\n[[repos]]\n");
    contents.push_str("url = ");
    contents.push_str(&toml_basic_string(url)?);
    contents.push('\n');
    if let Some(branch) = branch {
        contents.push_str("branch = ");
        contents.push_str(&toml_basic_string(branch)?);
        contents.push('\n');
    }
    write_config_file_atomic(path, &contents)?;
    Ok(true)
}

/// True if `line` begins a TOML table (`[key]`) or array-of-tables (`[[key]]`)
/// header, as opposed to a `[`-leading array-value continuation line like
/// `[1, 2],` inside a multi-line array. A header's key starts with a letter,
/// `_`, or a quote; an array element starts with a digit, `[`, `-`, etc.
fn is_toml_table_header(line: &str) -> bool {
    let t = line.trim_start();
    let Some(after) = t.strip_prefix('[') else {
        return false;
    };
    let key = after.strip_prefix('[').unwrap_or(after);
    matches!(key.chars().next(), Some(c) if c.is_ascii_alphabetic() || c == '_' || c == '"' || c == '\'')
}

/// Remove a `[[repos]]` entry from an instance config file by canonical repo
/// URL. Returns `true` when the file was changed.
pub fn remove_repo_from_config_file(
    path: &std::path::Path,
    url: &str,
) -> Result<bool, anyhow::Error> {
    let _config_lock = lock_config_file_mutation();
    let _path_lock = lock_config_path(path)?;
    let contents = read_bounded_config(path)?;
    let target = crate::jobs::canonical_repo_id(url);
    let lines: Vec<&str> = contents.lines().collect();
    let mut out: Vec<&str> = Vec::with_capacity(lines.len());
    let mut removed = false;
    let mut i = 0usize;

    while i < lines.len() {
        if lines[i].trim() == "[[repos]]" {
            let start = i;
            i += 1;
            while i < lines.len() {
                // Terminate the block at the NEXT table/table-array header of any
                // kind. Breaking only on `[[...]]` would absorb a following
                // `[git]` / `[inference]` / etc. into the repo block and delete
                // those sections too when the repo is removed (config corruption).
                // Use a header check (not a bare `[`) so a `[`-leading array
                // continuation line (e.g. `[1, 2],` inside a multi-line array
                // value) doesn't falsely truncate the block.
                if is_toml_table_header(lines[i]) {
                    break;
                }
                i += 1;
            }
            let block = lines[start..i].join("\n");
            if repo_block_matches_url(&block, &target)? {
                removed = true;
            } else {
                out.extend_from_slice(&lines[start..i]);
            }
        } else {
            out.push(lines[i]);
            i += 1;
        }
    }

    if removed {
        let mut next = out.join("\n");
        if contents.ends_with('\n') {
            next.push('\n');
        }
        write_config_file_atomic(path, &next)?;
    }
    Ok(removed)
}

fn repo_block_matches_url(block: &str, target: &str) -> Result<bool, anyhow::Error> {
    let value: toml::Value = parse_config_toml(block)?;
    let Some(repos) = value.get("repos").and_then(|v| v.as_array()) else {
        return Ok(false);
    };
    let Some(url) = repos
        .first()
        .and_then(|repo| repo.get("url"))
        .and_then(|url| url.as_str())
    else {
        return Ok(false);
    };
    Ok(crate::jobs::canonical_repo_id(url) == target)
}

fn toml_basic_string(value: &str) -> Result<String, anyhow::Error> {
    Ok(serde_json::to_string(value)?)
}

/// Set of `SymbolKind` variant names accepted by [`SeedResolutionConfig::kind_priority`].
/// Kept in sync with the variants at `crates/nestweaver-schema/src/nodes.rs`.
const VALID_SYMBOL_KINDS: &[&str] = &[
    "Function",
    "Class",
    "Method",
    "Interface",
    "Trait",
    "Enum",
    "Module",
    "Extension",
    "Constant",
    "Property",
    "TypeAlias",
    "Variable",
];

/// Validate `[seed_resolution]` rules, clamp out-of-range factors, and
/// synthesize a deprecation shim from `[ranking].test_path_patterns` when
/// the new block is empty but the old field was customized.
fn validate_and_normalize_seed_resolution(
    seed_resolution: &mut SeedResolutionConfig,
    ranking: &RankingConfig,
) -> Result<(), anyhow::Error> {
    // 1) Validate exactly-one-of {prefix, suffix} per rule and clamp factors.
    for (idx, rule) in seed_resolution.path_deboost.iter_mut().enumerate() {
        match (&rule.prefix, &rule.suffix) {
            (Some(_), Some(_)) => anyhow::bail!(
                "[seed_resolution.path_deboost][{idx}]: rule must set exactly one of prefix or suffix (got both)"
            ),
            (None, None) => anyhow::bail!(
                "[seed_resolution.path_deboost][{idx}]: rule must set exactly one of prefix or suffix (got neither)"
            ),
            _ => {}
        }
        let original = rule.factor;
        rule.factor = rule
            .factor
            .clamp(SEED_PATH_FACTOR_MIN, SEED_PATH_FACTOR_MAX);
        if (rule.factor - original).abs() > f64::EPSILON {
            tracing::warn!(
                "[seed_resolution.path_deboost][{idx}]: factor {original} out of range [{SEED_PATH_FACTOR_MIN}, {SEED_PATH_FACTOR_MAX}]; clamped to {}",
                rule.factor
            );
        }
    }

    // 2) Validate every kind_priority entry against the SymbolKind variants.
    for kind_name in &seed_resolution.kind_priority {
        if !VALID_SYMBOL_KINDS.contains(&kind_name.as_str()) {
            anyhow::bail!(
                "[seed_resolution].kind_priority: unknown SymbolKind '{kind_name}' (valid: {})",
                VALID_SYMBOL_KINDS.join(", ")
            );
        }
    }

    // 3) Deprecation shim — translate [ranking].test_path_patterns into
    //    prefix rules when the new block is empty but the legacy field is
    //    customized. Keeps backward compatibility for one release.
    if seed_resolution.path_deboost.is_empty() {
        let defaults = default_test_path_patterns();
        if ranking.test_path_patterns != defaults && !ranking.test_path_patterns.is_empty() {
            tracing::warn!(
                "[ranking].test_path_patterns is deprecated; migrate to [seed_resolution].path_deboost for graduated multiplicative deboost"
            );
            seed_resolution.path_deboost = ranking
                .test_path_patterns
                .iter()
                .map(|pat| PathDeboostRule {
                    prefix: Some(pat.clone()),
                    suffix: None,
                    factor: 0.3,
                })
                .collect();
        }
    }
    Ok(())
}

// ── tests ──────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    /// A typo in a config key used to be SILENTLY ACCEPTED. `with_trigams`
    /// instead of `with_trigrams` left trigram refresh off while
    /// `config validate` reported success — the operator had every reason to
    /// believe the feature was on.
    ///
    /// Asserts the OBSERVABLE outcome: the load fails and the message NAMES the
    /// offending key, so the typo is findable. A test that only checked "an
    /// error occurred" would pass against an error that says nothing useful.
    #[test]
    fn an_unknown_config_key_is_rejected_and_named() {
        let error = toml::from_str::<SourceIndexingConfig>("with_trigams = true\n")
            .expect_err("an unknown key must not be silently accepted");
        let message = error.to_string();
        assert!(
            message.contains("with_trigams"),
            "the error must name the offending key so the typo is findable: {message}"
        );

        // The correct spelling still parses — this rejects typos, not the
        // feature.
        let parsed: SourceIndexingConfig =
            toml::from_str("with_trigrams = true\n").expect("the correct spelling must parse");
        assert!(parsed.with_trigrams);
    }

    #[test]
    fn file_db_paths_follow_config_directory_but_raw_toml_stays_raw() {
        let dir = tempfile::tempdir().unwrap();
        let config_dir = dir.path().join("config");
        std::fs::create_dir(&config_dir).unwrap();
        let path = config_dir.join("instance.toml");
        let text = format!("db = 'relative.lbug'\n{MINIMAL_TOML}");
        std::fs::write(&path, &text).unwrap();
        assert_eq!(
            InstanceConfig::from_toml_str(&text).unwrap().db_path(),
            Some(std::path::PathBuf::from("relative.lbug"))
        );
        assert_eq!(
            InstanceConfig::from_file(&path).unwrap().db_path(),
            Some(
                std::fs::canonicalize(&config_dir)
                    .unwrap()
                    .join("relative.lbug")
            )
        );
        assert_eq!(
            file_database_path("~/home.lbug", &path, Some(dir.path())).unwrap(),
            std::fs::canonicalize(dir.path()).unwrap().join("home.lbug")
        );
        assert_eq!(
            file_database_path("not-created/../nested/brain.lbug", &path, Some(dir.path()))
                .unwrap(),
            std::fs::canonicalize(&config_dir)
                .unwrap()
                .join("nested/brain.lbug")
        );
        assert!(file_database_path("/", &path, Some(dir.path())).is_err());
        #[cfg(unix)]
        {
            let link = dir.path().join("linked.toml");
            std::os::unix::fs::symlink(&path, &link).unwrap();
            assert_eq!(
                InstanceConfig::from_file(&link).unwrap().db_path(),
                InstanceConfig::from_file(&path).unwrap().db_path()
            );
            let logical = config_dir.join("relative.lbug");
            let physical = config_dir.join("old-slot.lbug");
            std::fs::write(&physical, "fixture").unwrap();
            std::os::unix::fs::symlink(&physical, &logical).unwrap();
            let publication = crate::publication::default_publication_root(&logical);
            std::fs::create_dir(&publication).unwrap();
            std::fs::write(
                publication.join("CURRENT"),
                "invalid is resolver's responsibility",
            )
            .unwrap();
            assert_eq!(
                InstanceConfig::from_file(&path).unwrap().db_path(),
                Some(
                    std::fs::canonicalize(&config_dir)
                        .unwrap()
                        .join("relative.lbug")
                )
            );
        }
    }

    const MINIMAL_TOML: &str = r#"
instance_id = "test-instance"

[snapshot_storage]
backend = "local"
path = "/tmp/snapshots"

[workspace]
backend = "local"
path = "/tmp/workspace"

[inference]
endpoint = "http://localhost:8080"
embedding_model = "text-embedding-3-small"
summary_model = "gpt-4o-mini"

[git]
credential_method = "ssh"

[[repos]]
url = "https://github.com/example/repo"
"#;

    #[test]
    fn expected_brain_uuid_is_optional_validated_and_canonicalized() {
        let config = InstanceConfig::from_toml_str(MINIMAL_TOML).unwrap();
        assert!(config.expected_brain_uuid.is_none());

        let expected = uuid::Uuid::new_v4();
        let configured = MINIMAL_TOML.replacen(
            "instance_id = \"test-instance\"",
            &format!(
                "instance_id = \"test-instance\"\nexpected_brain_uuid = \"{}\"",
                expected.as_braced().to_string().to_uppercase()
            ),
            1,
        );
        let config = InstanceConfig::from_toml_str(&configured).unwrap();
        let canonical_expected = expected.to_string();
        assert_eq!(
            config.expected_brain_uuid.as_deref(),
            Some(canonical_expected.as_str())
        );

        let malformed = MINIMAL_TOML.replacen(
            "instance_id = \"test-instance\"",
            "instance_id = \"test-instance\"\nexpected_brain_uuid = \"not-a-uuid\"",
            1,
        );
        let error = InstanceConfig::from_toml_str(&malformed)
            .unwrap_err()
            .to_string();
        assert!(error.contains("invalid expected_brain_uuid"), "{error}");

        let nil = MINIMAL_TOML.replacen(
            "instance_id = \"test-instance\"",
            "instance_id = \"test-instance\"\nexpected_brain_uuid = \"00000000-0000-0000-0000-000000000000\"",
            1,
        );
        let error = InstanceConfig::from_toml_str(&nil).unwrap_err().to_string();
        assert!(error.contains("nil UUID"), "{error}");
    }

    #[test]
    fn expected_brain_uuid_assertion_refuses_a_foreign_store() {
        let store = nestweaver_store::GraphStore::in_memory().unwrap();
        let identity = store.publication_identity().unwrap().unwrap();
        let configured = MINIMAL_TOML.replacen(
            "instance_id = \"test-instance\"",
            &format!(
                "instance_id = \"test-instance\"\nexpected_brain_uuid = \"{}\"",
                identity.brain_uuid
            ),
            1,
        );
        let config = InstanceConfig::from_toml_str(&configured).unwrap();
        assert_eq!(
            config.assert_expected_brain(&store).unwrap(),
            Some(identity)
        );

        let foreign = MINIMAL_TOML.replacen(
            "instance_id = \"test-instance\"",
            &format!(
                "instance_id = \"test-instance\"\nexpected_brain_uuid = \"{}\"",
                uuid::Uuid::new_v4()
            ),
            1,
        );
        let config = InstanceConfig::from_toml_str(&foreign).unwrap();
        let error = config
            .assert_expected_brain(&store)
            .unwrap_err()
            .to_string();
        assert!(error.contains("brain identity mismatch"), "{error}");
    }

    #[test]
    fn explicit_identity_adoption_preserves_comments_validates_and_supports_dry_run() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("instance.toml");
        let source = MINIMAL_TOML.replacen(
            "instance_id = \"test-instance\"",
            "# keep this comment\ninstance_id = \"test-instance\"",
            1,
        );
        std::fs::write(&path, &source).unwrap();
        let identity = nestweaver_store::PublicationIdentity::new_brain();

        let dry_run = adopt_expected_brain_uuid(&path, &identity.brain_uuid, true).unwrap();
        assert!(dry_run.changed);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), source);

        let adopted = adopt_expected_brain_uuid(&path, &identity.brain_uuid, false).unwrap();
        assert!(adopted.changed);
        assert!(adopted.previous.is_none());
        let rendered = std::fs::read_to_string(&path).unwrap();
        assert!(rendered.contains("# keep this comment"));
        let config = InstanceConfig::from_file(&path).unwrap();
        assert_eq!(
            config.expected_brain_uuid.as_deref(),
            Some(identity.brain_uuid.as_str())
        );

        let unchanged = adopt_expected_brain_uuid(&path, &identity.brain_uuid, false).unwrap();
        assert!(!unchanged.changed);
        assert_eq!(
            unchanged.previous.as_deref(),
            Some(identity.brain_uuid.as_str())
        );
    }

    #[test]
    fn daemon_start_at_login_is_opt_in_and_absent_by_default() {
        // No `[daemon]` section at all — the overwhelmingly common case, and
        // the one that must not start booting a daemon at every login.
        let default = InstanceConfig::from_toml_str(MINIMAL_TOML)
            .expect("minimal config must parse without a [daemon] section");
        assert!(!default.daemon.start_at_login);

        // Section present but the key omitted.
        let empty_section =
            InstanceConfig::from_toml_str(&format!("{MINIMAL_TOML}\n[daemon]\n")).unwrap();
        assert!(!empty_section.daemon.start_at_login);

        let opted_in = InstanceConfig::from_toml_str(&format!(
            "{MINIMAL_TOML}\n[daemon]\nstart_at_login = true\n"
        ))
        .expect("[daemon] start_at_login must be an accepted key");
        assert!(opted_in.daemon.start_at_login);
    }

    #[test]
    fn source_indexing_limit_defaults_and_validates_bounds() {
        let default = InstanceConfig::from_toml_str(MINIMAL_TOML).unwrap();
        assert_eq!(
            default.indexing.max_source_file_bytes,
            crate::index_limits::DEFAULT_MAX_SOURCE_FILE_BYTES
        );

        let configured = InstanceConfig::from_toml_str(&format!(
            "{MINIMAL_TOML}\n[indexing]\nmax_source_file_bytes = 8388608\n"
        ))
        .unwrap();
        assert_eq!(configured.indexing.max_source_file_bytes, 8 * 1024 * 1024);

        for invalid in [0, 512, crate::index_limits::HARD_MAX_SOURCE_FILE_BYTES + 1] {
            let error = InstanceConfig::from_toml_str(&format!(
                "{MINIMAL_TOML}\n[indexing]\nmax_source_file_bytes = {invalid}\n"
            ))
            .unwrap_err();
            assert!(error.to_string().contains("max_source_file_bytes"));
        }
    }

    #[test]
    fn max_note_bytes_config_is_validated_like_source_bytes() {
        let default = InstanceConfig::from_toml_str(MINIMAL_TOML).unwrap();
        assert_eq!(
            default.indexing.max_note_bytes,
            crate::index_limits::DEFAULT_MAX_NOTE_BYTES
        );

        let configured = InstanceConfig::from_toml_str(&format!(
            "{MINIMAL_TOML}\n[indexing]\nmax_note_bytes = 4096\n"
        ))
        .unwrap();
        assert_eq!(configured.indexing.max_note_bytes, 4096);

        for invalid in [0, 512, crate::index_limits::HARD_MAX_NOTE_BYTES + 1] {
            let error = InstanceConfig::from_toml_str(&format!(
                "{MINIMAL_TOML}\n[indexing]\nmax_note_bytes = {invalid}\n"
            ))
            .unwrap_err();
            assert!(error.to_string().contains("max_note_bytes"));
        }
    }

    #[test]
    fn shipped_instance_configs_parse() {
        let repository_root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        for relative_path in [
            "examples/minimal-instance.toml",
            "examples/nestweaver-instance.toml",
            "instance.toml",
        ] {
            InstanceConfig::from_file(&repository_root.join(relative_path))
                .unwrap_or_else(|err| panic!("{relative_path} must parse: {err}"));
        }
    }

    #[test]
    fn shipped_docker_instance_toml_is_valid() {
        // The instance.toml committed at the repo root is mounted by
        // docker-compose. It must parse and validate or the container fails to
        // start. Regression guard for "Docker deployment not ready".
        let shipped = include_str!("../../../instance.toml");
        let cfg = InstanceConfig::from_toml_str(shipped)
            .expect("shipped Docker instance.toml must be a valid InstanceConfig");
        assert_eq!(cfg.instance_id, "nestweaver-server");
        assert!(
            !cfg.inference.endpoint.is_empty(),
            "inference.endpoint must be set"
        );
    }

    /// nw-828: an unsupported `[git] credential_method` fails the config load
    /// instead of silently selecting no credential wiring.
    #[test]
    fn unsupported_git_credential_method_fails_config_load() {
        let toml = MINIMAL_TOML.replace(
            "credential_method = \"ssh\"",
            "credential_method = \"typo\"",
        );
        let error = InstanceConfig::from_toml_str(&toml).expect_err("typo must be rejected");
        let message = format!("{error:#}");
        assert!(message.contains("[git] credential_method"), "{message}");
        assert!(message.contains("typo"), "{message}");
        for method in ["gh", "ssh", "credential-helper", "env"] {
            let toml = MINIMAL_TOML.replace(
                "credential_method = \"ssh\"",
                &format!("credential_method = \"{method}\""),
            );
            InstanceConfig::from_toml_str(&toml).unwrap_or_else(|e| panic!("{method}: {e:#}"));
        }
    }

    #[test]
    fn parses_minimal_config() {
        let cfg = InstanceConfig::from_toml_str(MINIMAL_TOML).expect("should parse");
        assert_eq!(cfg.instance_id, "test-instance");
        assert_eq!(cfg.snapshot_storage.backend, "local");
        assert_eq!(cfg.workspace.path, "/tmp/workspace");
        assert_eq!(cfg.inference.endpoint, "http://localhost:8080");
        assert_eq!(cfg.inference.embedding_model, "text-embedding-3-small");
        assert_eq!(cfg.inference.summary_model, "gpt-4o-mini");
        assert_eq!(cfg.git.credential_method, "ssh");
        assert_eq!(cfg.repos.len(), 1);
        assert_eq!(cfg.repos[0].url, "https://github.com/example/repo");
        assert!(cfg.schema_extensions.is_none());
    }

    #[test]
    fn embedding_accelerator_defaults_to_auto() {
        let cfg = InstanceConfig::from_toml_str(MINIMAL_TOML).expect("should parse");

        assert_eq!(cfg.embedding.accelerator, EmbeddingAccelerator::Auto);
    }

    #[test]
    fn embedding_accelerator_accepts_metal_and_cpu() {
        for (value, expected) in [
            ("metal", EmbeddingAccelerator::Metal),
            ("cpu", EmbeddingAccelerator::Cpu),
        ] {
            let toml = format!("{MINIMAL_TOML}\n[embedding]\naccelerator = {value:?}\n");
            let cfg = InstanceConfig::from_toml_str(&toml).expect("accelerator must parse");

            assert_eq!(cfg.embedding.accelerator, expected);
        }
    }

    #[test]
    fn embedding_accelerator_rejects_unknown_values() {
        let toml = format!("{MINIMAL_TOML}\n[embedding]\naccelerator = \"cuda\"\n");
        let err = InstanceConfig::from_toml_str(&toml)
            .expect_err("unsupported accelerator must be rejected");

        let message = err.to_string();
        assert!(message.contains("unsupported value"), "{message}");
        assert!(message.contains("line"), "{message}");
    }

    #[test]
    fn configured_result_limits_match_all_consumers() {
        for limit in [0, 1001] {
            let text = format!("{MINIMAL_TOML}\n[limits]\ndefault_result_limit = {limit}\n");
            let error = InstanceConfig::from_toml_str(&text).unwrap_err();
            assert!(
                error.to_string().contains("default_result_limit"),
                "{error}"
            );
        }
        let overflow = u64::MAX;
        let text = format!("{MINIMAL_TOML}\n[limits]\ndefault_result_limit = {overflow}\n");
        let error = InstanceConfig::from_toml_str(&text).unwrap_err();
        let message = error.to_string();
        assert!(message.contains("TOML parse error at line"), "{message}");
        assert!(!message.contains(&overflow.to_string()), "{message}");

        for limit in [1, 1000] {
            let text = format!("{MINIMAL_TOML}\n[limits]\ndefault_result_limit = {limit}\n");
            assert_eq!(
                InstanceConfig::from_toml_str(&text)
                    .unwrap()
                    .limits
                    .default_result_limit,
                Some(limit)
            );
        }
        assert_eq!(
            InstanceConfig::from_toml_str(MINIMAL_TOML)
                .unwrap()
                .limits
                .default_result_limit,
            None
        );
    }

    // Configured instance IDs are daemon write defaults, so empty values and
    // UID-breaking delimiters/whitespace must all be rejected at load time.
    #[test]
    fn rejects_invalid_instance_id() {
        for invalid in ["", "a:b:c", "has space", "has\t tab"] {
            let toml = MINIMAL_TOML.replace("test-instance", invalid);
            let err = InstanceConfig::from_toml_str(&toml)
                .expect_err("invalid instance_id must be rejected");
            let msg = err.to_string();
            assert!(
                msg.contains("instance_id"),
                "error should identify instance_id for {invalid:?}, got: {msg}"
            );
        }
    }

    // nw-052: ordinary names (and "default") must still load fine.
    #[test]
    fn accepts_normal_instance_id() {
        let toml = MINIMAL_TOML.replace("test-instance", "my.instance-01_ok");
        let cfg = InstanceConfig::from_toml_str(&toml).expect("normal instance_id must parse");
        assert_eq!(cfg.instance_id, "my.instance-01_ok");
    }

    // The shared validator rejects empty/colon/whitespace values and accepts
    // ordinary logical names.
    #[test]
    fn validate_instance_id_rules() {
        for valid in ["default", "kory-brain", "my.instance-01_ok", "a..b"] {
            assert!(validate_instance_id(valid).is_ok(), "valid id: {valid:?}");
        }
        for invalid in [
            "",
            "a:b",
            "has space",
            "has\ttab",
            "../../evil",
            "..",
            ".",
            "a/b",
            "a\\b",
            "esc\u{1b}[2J",
        ] {
            assert!(
                validate_instance_id(invalid).is_err(),
                "invalid id: {invalid:?}"
            );
        }
    }

    // Bug #19: `--config` should let a command select its DB. The config
    // carries an optional `db` path; absent → None (backward compatible).
    #[test]
    fn parses_optional_db_path() {
        let cfg = InstanceConfig::from_toml_str(MINIMAL_TOML).expect("should parse");
        assert_eq!(
            cfg.db_path(),
            None,
            "absent db must stay None (backward compatible)"
        );

        let with_db = format!("db = \"/home/u/.nestweaver/main.lbug\"\n{MINIMAL_TOML}");
        let cfg2 = InstanceConfig::from_toml_str(&with_db).expect("should parse");
        assert_eq!(
            cfg2.db_path(),
            Some(std::path::PathBuf::from("/home/u/.nestweaver/main.lbug"))
        );
    }

    #[test]
    fn rejects_config_without_inference_endpoint() {
        let toml = r#"
instance_id = "test"

[snapshot_storage]
backend = "local"
path = "/tmp"

[workspace]
backend = "local"
path = "/tmp"

[inference]
endpoint = ""
embedding_model = "model"
summary_model = "model"

[git]
credential_method = "ssh"

[[repos]]
url = "https://github.com/example/repo"
"#;
        let result = InstanceConfig::from_toml_str(toml);
        assert!(result.is_err());
        let msg = result.unwrap_err().to_string();
        assert!(
            msg.contains("inference.endpoint"),
            "error should mention inference.endpoint, got: {msg}"
        );
    }

    #[test]
    fn parses_schema_extensions() {
        let toml = r#"
instance_id = "test"

[snapshot_storage]
backend = "local"
path = "/tmp"

[workspace]
backend = "local"
path = "/tmp"

[inference]
endpoint = "http://localhost:8080"
embedding_model = "model"
summary_model = "model"

[git]
credential_method = "ssh"

[[repos]]
url = "https://github.com/example/repo"

[schema_extensions.extra_node_properties.Symbol]
team_owner = "string"
deprecated = "bool"
"#;
        let cfg = InstanceConfig::from_toml_str(toml).expect("should parse");
        let ext = cfg.schema_extensions.expect("should have extensions");
        let props = ext
            .extra_node_properties
            .expect("should have extra_node_properties");
        let symbol_props = props.get("Symbol").expect("should have Symbol props");
        assert_eq!(
            symbol_props.get("team_owner").map(String::as_str),
            Some("string")
        );
        assert_eq!(
            symbol_props.get("deprecated").map(String::as_str),
            Some("bool")
        );
    }

    #[test]
    fn parses_links_and_features() {
        let toml = r#"
instance_id = "cross-repo-test"

[snapshot_storage]
backend = "local"
path = "/tmp"

[workspace]
backend = "local"
path = "/tmp"

[inference]
endpoint = "http://localhost:8080"
embedding_model = "model"
summary_model = "model"

[git]
credential_method = "ssh"

[[repos]]
url = "https://github.com/example/app"

[[repos]]
url = "https://github.com/example/service"

[[links]]
from = "app"
to = "service"
type = "http-api"
description = "App calls service REST API"
endpoints = ["/api/data"]

[[links]]
from = "app"
to = "firmware"
type = "ble"
identifiers = ["6E400001-B5A3-F393-E0A9-E50E24DCCA9E"]

[[features]]
name = "data-sync"
description = "Data synchronization feature"
repos = ["app", "service"]
entry_points = ["syncData", "fetchRecords"]
"#;
        let cfg = InstanceConfig::from_toml_str(toml).expect("should parse");

        let links = cfg.links.expect("should have links");
        assert_eq!(links.len(), 2);
        assert_eq!(links[0].from, "app");
        assert_eq!(links[0].to, "service");
        assert_eq!(links[0].link_type, "http-api");
        assert_eq!(
            links[0].description.as_deref(),
            Some("App calls service REST API")
        );
        assert_eq!(
            links[0].endpoints.as_deref(),
            Some(["/api/data".to_string()].as_slice())
        );
        assert_eq!(links[1].link_type, "ble");
        assert!(links[1].identifiers.is_some());

        let features = cfg.features.expect("should have features");
        assert_eq!(features.len(), 1);
        assert_eq!(features[0].name, "data-sync");
        assert_eq!(features[0].repos, vec!["app", "service"]);
        assert_eq!(features[0].entry_points, vec!["syncData", "fetchRecords"]);
    }

    // nw-599: a `[[features]]` block written without `entry_points` used to
    // fail TOML deserialization for the ENTIRE InstanceConfig (`missing field
    // entry_points`), taking down `[[repos]]`/`[[links]]`/everything else in
    // the same file along with it, and killing MCP boot before it could even
    // reach JSON-RPC. `entry_points` now defaults to empty (`repos` got the
    // same `#[serde(default)]` treatment in the nw-599 follow-up, see
    // `feature_without_repos_still_parses_instance_config` below), and the
    // pre-existing "context will be empty" warning at load time (see the
    // loop over `config.features` above `validate_and_normalize_
    // seed_resolution`) is what surfaces the gap instead of a hard failure.
    #[test]
    fn feature_without_entry_points_still_parses_instance_config() {
        let toml = r#"
instance_id = "missing-entry-points-test"

[snapshot_storage]
backend = "local"
path = "/tmp"

[workspace]
backend = "local"
path = "/tmp"

[inference]
endpoint = "http://localhost:8080"
embedding_model = "model"
summary_model = "model"

[git]
credential_method = "ssh"

[[repos]]
url = "https://github.com/example/app"

[[features]]
name = "data-sync"
repos = ["app"]
"#;
        let cfg =
            InstanceConfig::from_toml_str(toml).expect("should parse despite missing entry_points");

        // Counterweight: other sections still loaded — the missing field in
        // `[[features]]` did not take the whole file down with it.
        assert_eq!(cfg.repos.len(), 1);
        assert_eq!(cfg.repos[0].url, "https://github.com/example/app");

        let features = cfg.features.expect("should have features");
        assert_eq!(features.len(), 1);
        assert_eq!(features[0].name, "data-sync");
        assert!(
            features[0].entry_points.is_empty(),
            "entry_points should default to empty, not fail parsing"
        );
    }

    // nw-599 follow-up: `repos` had the identical defect as `entry_points` —
    // absent from `[[features]]` (as opposed to present-but-empty), it fails
    // TOML deserialization for the whole `InstanceConfig` because it carried
    // no `#[serde(default)]`. The empty-repos warning loop above (config.rs
    // "it will match nothing") can only fire if deserialization SUCCEEDED
    // with an empty vec in the first place — an absent field never reached
    // it, it failed earlier, at parse time.
    #[test]
    fn feature_without_repos_still_parses_instance_config() {
        let toml = r#"
instance_id = "missing-repos-test"

[snapshot_storage]
backend = "local"
path = "/tmp"

[workspace]
backend = "local"
path = "/tmp"

[inference]
endpoint = "http://localhost:8080"
embedding_model = "model"
summary_model = "model"

[git]
credential_method = "ssh"

[[repos]]
url = "https://github.com/example/app"

[[features]]
name = "data-sync"
"#;
        let cfg = InstanceConfig::from_toml_str(toml).expect("should parse despite missing repos");

        // Counterweight: other sections still loaded.
        assert_eq!(cfg.repos.len(), 1);
        assert_eq!(cfg.repos[0].url, "https://github.com/example/app");

        let features = cfg.features.expect("should have features");
        assert_eq!(features.len(), 1);
        assert_eq!(features[0].name, "data-sync");
        assert!(
            features[0].repos.is_empty(),
            "repos should default to empty, not fail parsing"
        );
        assert!(features[0].entry_points.is_empty());
    }

    // Counterweight for nw-599: an unrecognized key inside `[[features]]`
    // must still be rejected — `deny_unknown_fields` on `FeatureConfig`
    // itself is untouched by defaulting `entry_points`.
    #[test]
    fn feature_with_unknown_field_still_rejected() {
        let toml = r#"
instance_id = "unknown-feature-field-test"

[snapshot_storage]
backend = "local"
path = "/tmp"

[workspace]
backend = "local"
path = "/tmp"

[inference]
endpoint = "http://localhost:8080"
embedding_model = "model"
summary_model = "model"

[git]
credential_method = "ssh"

[[repos]]
url = "https://github.com/example/app"

[[features]]
name = "data-sync"
repos = ["app"]
entry_points = ["syncData"]
bogus_field = "nope"
"#;
        let err = InstanceConfig::from_toml_str(toml)
            .expect_err("unknown field inside [[features]] should still fail");
        assert!(
            err.to_string().contains("bogus_field") || err.to_string().contains("unknown field"),
            "expected an unknown-field error, got: {err}"
        );
    }

    // Feature F6: `[ranking]` parses into dampen/boost lists and multipliers
    // are clamped to [0.05, 5.0] on load.
    #[test]
    fn parses_ranking_priors_and_clamps_multipliers() {
        let toml = format!(
            r#"
{MINIMAL_TOML}

[ranking]

[[ranking.dampen]]
glob = "_logs/2020/**"
multiplier = 0.3

[[ranking.dampen]]
glob = "archive/**"
multiplier = 0.0

[[ranking.boost]]
glob = "Projects/*/sync.md"
multiplier = 1.5

[[ranking.boost]]
glob = "critical/**"
multiplier = 100.0
"#
        );
        let cfg = InstanceConfig::from_toml_str(&toml).expect("should parse");
        assert_eq!(cfg.ranking.dampen.len(), 2);
        assert_eq!(cfg.ranking.boost.len(), 2);
        assert_eq!(cfg.ranking.dampen[0].glob, "_logs/2020/**");
        assert!((cfg.ranking.dampen[0].multiplier - 0.3).abs() < 1e-9);
        // 0.0 clamped up to the floor.
        assert!((cfg.ranking.dampen[1].multiplier - RANKING_MULTIPLIER_MIN).abs() < 1e-9);
        assert!((cfg.ranking.boost[0].multiplier - 1.5).abs() < 1e-9);
        // 100.0 clamped down to the ceiling.
        assert!((cfg.ranking.boost[1].multiplier - RANKING_MULTIPLIER_MAX).abs() < 1e-9);
    }

    #[test]
    fn ranking_defaults_to_empty_noop() {
        let cfg = InstanceConfig::from_toml_str(MINIMAL_TOML).expect("should parse");
        assert!(cfg.ranking.is_empty(), "absent [ranking] must be a no-op");
    }

    // Feature F12: git_activity_weight defaults to 1.2 (the clamp-fix value, not
    // the RFC's 0.6) and per-repo use_git_activity parses as an opt-out.
    #[test]
    fn git_activity_weight_defaults_to_1_2() {
        let cfg = InstanceConfig::from_toml_str(MINIMAL_TOML).expect("should parse");
        assert!(
            (cfg.ranking.git_activity_weight - 1.2).abs() < 1e-9,
            "default git_activity_weight must be 1.2, got {}",
            cfg.ranking.git_activity_weight
        );
    }

    #[test]
    fn git_activity_weight_override_and_repo_opt_out_parse() {
        let toml = format!(
            r#"
{MINIMAL_TOML}

[ranking]
git_activity_weight = 0.8

[[repos]]
url = "https://github.com/example/live"

[[repos]]
url = "https://github.com/example/vendored"
use_git_activity = false
"#
        );
        let cfg = InstanceConfig::from_toml_str(&toml).expect("should parse");
        assert!((cfg.ranking.git_activity_weight - 0.8).abs() < 1e-9);
        let live = cfg
            .repos
            .iter()
            .find(|r| r.url == "https://github.com/example/live")
            .expect("live repo");
        let vendored = cfg
            .repos
            .iter()
            .find(|r| r.url == "https://github.com/example/vendored")
            .expect("vendored repo");
        assert_eq!(live.use_git_activity, None);
        assert_eq!(vendored.use_git_activity, Some(false));
    }

    /// nw-908: an invalid `[[repos]] exclude` glob fails the config load.
    #[test]
    fn invalid_repo_exclude_glob_fails_config_load() {
        let toml = format!(
            r#"
{MINIMAL_TOML}

[[repos]]
url = "https://example.com/org/bad.git"
exclude = ["src/[unclosed"]
"#
        );
        let error = InstanceConfig::from_toml_str(&toml).unwrap_err();
        let text = format!("{error:#}");
        assert!(
            text.contains("bad.git") && text.contains("exclude"),
            "{text}"
        );
        let ok = format!(
            r#"
{MINIMAL_TOML}

[[repos]]
url = "https://example.com/org/good.git"
exclude = ["src/**", "*.gen.rs"]
"#
        );
        InstanceConfig::from_toml_str(&ok).expect("valid globs load");
    }

    #[test]
    fn exclude_globs_for_resolves_by_repo_url() {
        let toml = format!(
            r#"
{MINIMAL_TOML}

[[repos]]
url = "git@github.com:example/wordpress.git"
exclude = ["web/wp-content/plugins/**"]
"#
        );
        let cfg = InstanceConfig::from_toml_str(&toml).expect("should parse");

        assert_eq!(
            cfg.exclude_globs_for("git@github.com:example/wordpress.git", None),
            ["web/wp-content/plugins/**".to_string()]
        );
        assert!(
            cfg.exclude_globs_for("git@github.com:example/other.git", None)
                .is_empty(),
            "an undeclared repo must resolve to no excludes, not inherit another repo's"
        );
    }

    #[test]
    fn exclude_globs_for_matches_url_or_local_path() {
        // brain-setup.sh indexes local checkouts by PATH while the graph
        // records the git origin as the repo url, and the vault is declared
        // with a `file://` url. All three spellings must find the same entry,
        // or a declared exclude silently does nothing.
        let toml = format!(
            r#"
{MINIMAL_TOML}

[[repos]]
url = "git@github.com:example/wordpress.git"
exclude = ["web/wp-content/plugins/**"]

[[repos]]
url = "file:///Users/me/dev/site"
exclude = ["uploads/**"]
"#
        );
        let cfg = InstanceConfig::from_toml_str(&toml).expect("should parse");

        // by git url
        assert_eq!(
            cfg.exclude_globs_for("git@github.com:example/wordpress.git", None),
            ["web/wp-content/plugins/**".to_string()]
        );
        // by local path, when the url is the origin remote
        assert_eq!(
            cfg.exclude_globs_for(
                "git@github.com:example/wordpress.git",
                Some(Path::new("/anywhere/wordpress"))
            ),
            ["web/wp-content/plugins/**".to_string()]
        );
        // by local path against a file:// url
        assert_eq!(
            cfg.exclude_globs_for("whatever", Some(Path::new("/Users/me/dev/site"))),
            ["uploads/**".to_string()]
        );
        // plain path url spelling also resolves
        assert_eq!(
            cfg.exclude_globs_for("/Users/me/dev/site", None),
            ["uploads/**".to_string()]
        );
        assert!(
            cfg.exclude_globs_for("git@github.com:example/other.git", None)
                .is_empty(),
            "an undeclared repo must not inherit another repo's excludes"
        );
    }

    #[cfg(unix)]
    #[test]
    fn repo_eligibility_matches_existing_local_aliases_for_both_policy_halves() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("repo");
        let alias = dir.path().join("alias");
        let other = dir.path().join("other");
        std::fs::create_dir(&real).unwrap();
        std::fs::create_dir(&other).unwrap();
        std::os::unix::fs::symlink(&real, &alias).unwrap();
        let canonical = real.canonicalize().unwrap();
        for declared in [&real, &alias] {
            let url = format!("file://{}", declared.display());
            let config = InstanceConfig::from_toml_str(&format!(
                "{MINIMAL_TOML}\n[[repos]]\nurl = {url:?}\nexclude = [\"main.js\"]\nunskip = [\"vendor\"]\n",
            ))
            .unwrap();
            for queried in [&real, &alias, &canonical] {
                for (url, path) in [
                    (format!("file://{}", queried.display()), None),
                    (
                        "git@example.test:repo.git".to_string(),
                        Some(queried.as_path()),
                    ),
                ] {
                    assert_eq!(config.exclude_globs_for(&url, path), ["main.js"]);
                    assert_eq!(config.unskip_names_for(&url, path), ["vendor"]);
                }
            }
            assert!(config.exclude_globs_for("other", Some(&other)).is_empty());
            assert!(config.unskip_names_for("other", Some(&other)).is_empty());
        }
    }

    #[test]
    fn per_repo_exclude_globs_parse_and_default_empty() {
        let toml = format!(
            r#"
{MINIMAL_TOML}

[[repos]]
url = "https://github.com/example/plain"

[[repos]]
url = "https://github.com/example/wordpress"
exclude = ["web/wp-content/plugins/**", "**/*.min.js"]
"#
        );
        let cfg = InstanceConfig::from_toml_str(&toml).expect("should parse");
        let plain = cfg
            .repos
            .iter()
            .find(|r| r.url == "https://github.com/example/plain")
            .expect("plain repo");
        let wp = cfg
            .repos
            .iter()
            .find(|r| r.url == "https://github.com/example/wordpress")
            .expect("wordpress repo");

        assert!(
            plain.exclude.is_empty(),
            "a repo declaring no excludes must default to none, not fail to parse"
        );
        assert_eq!(
            wp.exclude,
            vec![
                "web/wp-content/plugins/**".to_string(),
                "**/*.min.js".to_string()
            ]
        );
    }

    #[test]
    fn parses_per_repo_overrides() {
        let toml = r#"
instance_id = "test"

[snapshot_storage]
backend = "local"
path = "/tmp"

[workspace]
backend = "local"
path = "/tmp"

[inference]
endpoint = "http://localhost:8080"
embedding_model = "model"
summary_model = "model"

[git]
credential_method = "ssh"

[[repos]]
url = "https://github.com/example/full"

[[repos]]
url = "https://github.com/example/sparse"
sparse = true
pin_sha = "deadbeef1234"
"#;
        let cfg = InstanceConfig::from_toml_str(toml).expect("should parse");
        assert_eq!(cfg.repos.len(), 2);

        let full = &cfg.repos[0];
        assert_eq!(full.url, "https://github.com/example/full");
        assert!(full.sparse.is_none());
        assert!(full.pin_sha.is_none());

        let sparse = &cfg.repos[1];
        assert_eq!(sparse.url, "https://github.com/example/sparse");
        assert_eq!(sparse.sparse, Some(true));
        assert_eq!(sparse.pin_sha.as_deref(), Some("deadbeef1234"));
    }

    // ── Finding #7 — [seed_resolution] config block ───────────────────────

    #[test]
    fn parses_default_seed_resolution() {
        let cfg = InstanceConfig::from_toml_str(MINIMAL_TOML).expect("should parse");
        // Defaults populate the full 19-rule path_deboost list (9 test-mirror
        // prefixes + 5 vendored test-runtime prefixes + 5 .test/.spec suffixes).
        assert_eq!(
            cfg.seed_resolution.path_deboost.len(),
            19,
            "default [seed_resolution] must populate 19 rules"
        );
        // First default rule deboosts playwright/ at 0.2.
        let first = &cfg.seed_resolution.path_deboost[0];
        assert_eq!(first.prefix.as_deref(), Some("/playwright/"));
        assert!((first.factor - 0.2).abs() < 1e-9);
        // kind_priority covers every SymbolKind variant.
        assert_eq!(
            cfg.seed_resolution.kind_priority,
            default_kind_priority(),
            "default kind_priority must equal default_kind_priority()"
        );
    }

    #[test]
    fn parses_explicit_seed_resolution() {
        let toml = format!(
            r#"
{MINIMAL_TOML}

[seed_resolution]
kind_priority = ["Function", "Class"]

[[seed_resolution.path_deboost]]
prefix = "/playwright/"
factor = 0.1

[[seed_resolution.path_deboost]]
suffix = ".spec.ts"
factor = 0.25
"#
        );
        let cfg = InstanceConfig::from_toml_str(&toml).expect("should parse");
        assert_eq!(cfg.seed_resolution.path_deboost.len(), 2);
        assert_eq!(
            cfg.seed_resolution.path_deboost[0].prefix.as_deref(),
            Some("/playwright/")
        );
        assert!((cfg.seed_resolution.path_deboost[0].factor - 0.1).abs() < 1e-9);
        assert_eq!(
            cfg.seed_resolution.path_deboost[1].suffix.as_deref(),
            Some(".spec.ts")
        );
        assert!((cfg.seed_resolution.path_deboost[1].factor - 0.25).abs() < 1e-9);
        assert_eq!(
            cfg.seed_resolution.kind_priority,
            vec!["Function".to_string(), "Class".to_string()]
        );
    }

    #[test]
    fn rejects_rule_with_both_prefix_and_suffix() {
        let toml = format!(
            r#"
{MINIMAL_TOML}

[[seed_resolution.path_deboost]]
prefix = "/playwright/"
suffix = ".spec.ts"
factor = 0.5
"#
        );
        let err = InstanceConfig::from_toml_str(&toml).unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("exactly one of prefix or suffix") && msg.contains("got both"),
            "error should reject both-fields rule, got: {msg}"
        );
    }

    #[test]
    fn rejects_rule_with_neither_prefix_nor_suffix() {
        let toml = format!(
            r#"
{MINIMAL_TOML}

[[seed_resolution.path_deboost]]
factor = 0.5
"#
        );
        let err = InstanceConfig::from_toml_str(&toml).unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("exactly one of prefix or suffix") && msg.contains("got neither"),
            "error should reject empty rule, got: {msg}"
        );
    }

    #[test]
    fn clamps_factor_out_of_range() {
        let toml = format!(
            r#"
{MINIMAL_TOML}

[[seed_resolution.path_deboost]]
prefix = "/playwright/"
factor = 15.0

[[seed_resolution.path_deboost]]
prefix = "/cypress/"
factor = -1.0
"#
        );
        let cfg = InstanceConfig::from_toml_str(&toml).expect("should parse");
        assert!((cfg.seed_resolution.path_deboost[0].factor - SEED_PATH_FACTOR_MAX).abs() < 1e-9);
        assert!((cfg.seed_resolution.path_deboost[1].factor - SEED_PATH_FACTOR_MIN).abs() < 1e-9);
    }

    #[test]
    fn rejects_unknown_kind_in_priority() {
        let toml = format!(
            r#"
{MINIMAL_TOML}

[seed_resolution]
kind_priority = ["NotARealKind"]
"#
        );
        let err = InstanceConfig::from_toml_str(&toml).unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("NotARealKind") && msg.contains("unknown SymbolKind"),
            "error should reject unknown kind, got: {msg}"
        );
    }

    #[test]
    fn deprecation_shim_translates_legacy_test_path_patterns() {
        // User has customized [ranking].test_path_patterns but has no
        // [seed_resolution] block — shim must translate into path_deboost rules.
        let toml = format!(
            r#"
{MINIMAL_TOML}

[ranking]
test_path_patterns = ["/legacy-fixtures/", "/_old_e2e_/"]

[seed_resolution]
path_deboost = []
"#
        );
        let cfg = InstanceConfig::from_toml_str(&toml).expect("should parse");
        assert_eq!(cfg.seed_resolution.path_deboost.len(), 2);
        assert_eq!(
            cfg.seed_resolution.path_deboost[0].prefix.as_deref(),
            Some("/legacy-fixtures/")
        );
        // Shim translates with factor 0.3 each.
        assert!((cfg.seed_resolution.path_deboost[0].factor - 0.3).abs() < 1e-9);
        assert!((cfg.seed_resolution.path_deboost[1].factor - 0.3).abs() < 1e-9);
    }

    #[test]
    fn parse_duration_variants() {
        assert_eq!(
            parse_duration("45s"),
            Some(std::time::Duration::from_secs(45))
        );
        assert_eq!(
            parse_duration("5m"),
            Some(std::time::Duration::from_secs(300))
        );
        assert_eq!(
            parse_duration("8h"),
            Some(std::time::Duration::from_secs(28800))
        );
        assert_eq!(
            parse_duration("500ms"),
            Some(std::time::Duration::from_millis(500))
        );
        assert_eq!(parse_duration(""), None);
        assert_eq!(parse_duration("bogus"), None);
    }

    #[test]
    fn repo_config_poll_deserializes() {
        let toml_str = r#"
            url = "https://github.com/org/repo"
            branch = "develop"
            poll = "never"
        "#;
        let cfg: RepoConfig = toml::from_str(toml_str).unwrap();
        assert_eq!(cfg.branch.as_deref(), Some("develop"));
        assert_eq!(cfg.poll.as_deref(), Some("never"));
    }

    #[test]
    fn repo_config_defaults_without_new_fields() {
        let toml_str = r#"url = "https://github.com/org/repo""#;
        let cfg: RepoConfig = toml::from_str(toml_str).unwrap();
        assert!(cfg.branch.is_none());
        assert!(cfg.poll.is_none());
    }

    #[test]
    fn append_repo_to_config_file_adds_once_with_branch() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("instance.toml");
        std::fs::write(&path, MINIMAL_TOML).unwrap();

        let changed =
            append_repo_to_config_file(&path, "https://github.com/example/new", Some("main"))
                .unwrap();
        assert!(changed);
        let cfg = InstanceConfig::from_file(&path).unwrap();
        assert!(cfg.repos.iter().any(|repo| {
            repo.url == "https://github.com/example/new" && repo.branch.as_deref() == Some("main")
        }));

        let changed =
            append_repo_to_config_file(&path, "https://github.com/example/new/", Some("main"))
                .unwrap();
        assert!(!changed, "canonical duplicate should not be appended");
        let cfg = InstanceConfig::from_file(&path).unwrap();
        assert_eq!(
            cfg.repos
                .iter()
                .filter(|repo| crate::jobs::canonical_repo_id(&repo.url)
                    == crate::jobs::canonical_repo_id("https://github.com/example/new"))
                .count(),
            1
        );
    }

    /// nw-900: a symlinked instance.toml stays a symlink; its target is updated.
    /// Run `f` on a thread and fail in seconds instead of hanging if it blocks.
    fn within_watchdog<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> T {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(f());
        });
        rx.recv_timeout(std::time::Duration::from_secs(5))
            .expect("call blocked: a non-regular config file must be refused without opening it")
    }

    #[cfg(unix)]
    fn make_fifo(path: &std::path::Path) {
        use std::os::unix::ffi::OsStrExt;
        let c = std::ffi::CString::new(path.as_os_str().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
    }

    /// nw-838: a FIFO with no writer used to block `open` forever.
    #[cfg(unix)]
    #[test]
    fn a_fifo_config_is_refused_without_blocking() {
        let dir = tempfile::tempdir().unwrap();
        let fifo = dir.path().join("instance.toml");
        make_fifo(&fifo);
        let error = within_watchdog(move || InstanceConfig::from_file(&fifo).unwrap_err());
        assert!(error.to_string().contains("regular file"), "{error:#}");
    }

    #[cfg(unix)]
    #[test]
    fn socket_config_is_refused_as_non_regular() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.sock");
        let _listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
        let error = InstanceConfig::from_file(&path).unwrap_err();
        assert!(format!("{error:#}").contains("not a regular file"));
    }

    #[cfg(unix)]
    #[test]
    fn directory_config_is_refused_and_symlink_to_regular_file_is_accepted() {
        let dir = tempfile::tempdir().unwrap();
        let error = InstanceConfig::from_file(dir.path()).unwrap_err();
        assert!(error.to_string().contains("regular file"), "{error:#}");
        let target = dir.path().join("real.toml");
        let link = dir.path().join("link.toml");
        std::fs::write(&target, MINIMAL_TOML).unwrap();
        std::os::unix::fs::symlink(&target, &link).unwrap();
        assert!(InstanceConfig::from_file(&link).is_ok());
    }

    fn semantic_problems(extra: &str) -> Vec<SemanticProblem> {
        InstanceConfig::from_toml_str(&format!("{MINIMAL_TOML}{extra}"))
            .unwrap()
            .semantic_problems()
    }

    #[test]
    fn proportional_weights_are_normalized() {
        let standard = normalize_retrieval_weights([0.4, 0.25, 0.35]).unwrap();
        assert_eq!(
            standard,
            normalize_retrieval_weights([0.8, 0.5, 0.7]).unwrap()
        );
        assert_eq!(
            [1.0, 0.0, 0.0],
            normalize_retrieval_weights([1e-300, 0.0, 0.0]).unwrap()
        );
        for weights in [
            [0.0; 3],
            [-1.0, 1.0, 1.0],
            [f64::NAN, 1.0, 1.0],
            [f64::INFINITY, 1.0, 1.0],
            [1e308; 3],
        ] {
            assert!(normalize_retrieval_weights(weights).is_err());
        }
    }

    #[test]
    fn semantic_validator_checks_weights() {
        assert!(semantic_problems("").is_empty());
        let sum = semantic_problems(
            "[embedding]\nweight_ppr = 0.5\nweight_bm25 = 0.5\nweight_semantic = 0.5\n",
        );
        assert!(sum.is_empty(), "{sum:?}");
        assert_eq!(
            semantic_problems(
                "[embedding]\nweight_ppr = 0.0\nweight_bm25 = 0.0\nweight_semantic = 0.0\n"
            )[0]
            .rule,
            SemanticRule::WeightValue
        );
        let negative = semantic_problems(
            "[embedding]\nweight_ppr = -0.5\nweight_bm25 = 1.0\nweight_semantic = 0.5\n",
        );
        let problem = negative
            .iter()
            .find(|p| p.rule == SemanticRule::WeightValue)
            .unwrap_or_else(|| panic!("{negative:?}"));
        assert!(problem.rule.refuses_at_runtime());
        assert!(problem.message.contains("non-negative"), "{negative:?}");
        let all = InstanceConfig::from_toml_str(&format!(
            "{MINIMAL_TOML}[embedding]\nweight_ppr = -0.5\nweight_bm25 = 1.0\nweight_semantic = 0.5\n"
        ))
        .unwrap()
        .validate_semantics();
        assert!(all.iter().any(|m| m.contains("non-negative")));
    }

    /// nw-997: three weights that are each finite but whose sum overflows are
    /// refused at runtime; a single extreme weight keeps the short warning.
    #[test]
    fn overflowing_weight_sum_is_refused_at_runtime() {
        let toml =
            "[embedding]\nweight_ppr = 1e308\nweight_bm25 = 1e308\nweight_semantic = 1e308\n";
        let problems = semantic_problems(toml);
        let refusing: Vec<_> = problems
            .iter()
            .filter(|p| p.rule.refuses_at_runtime())
            .collect();
        assert_eq!(refusing.len(), 1, "{problems:?}");
        assert!(
            refusing[0].message.contains("not a finite number"),
            "{problems:?}"
        );
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cfg.toml");
        std::fs::write(&path, format!("{MINIMAL_TOML}{toml}")).unwrap();
        let error = InstanceConfig::from_file_validated(&path).unwrap_err();
        assert!(
            error.to_string().contains("not a finite number"),
            "{error:#}"
        );
        let single = semantic_problems(
            "[embedding]\nweight_ppr = 1e308\nweight_bm25 = 0.0\nweight_semantic = 0.0\n",
        );
        assert!(
            single.iter().all(|p| !p.rule.refuses_at_runtime()),
            "{single:?}"
        );
    }

    /// nw-8f6b: one parser for the poll value.
    #[test]
    fn parse_poll_override_accepts_three_forms_and_refuses_the_rest() {
        use crate::scheduler::PollOverride;
        assert_eq!(parse_poll_override("never"), Ok(PollOverride::Never));
        assert_eq!(parse_poll_override("manual"), Ok(PollOverride::Manual));
        assert_eq!(
            parse_poll_override("30s"),
            Ok(PollOverride::Fixed(std::time::Duration::from_secs(30)))
        );
        for bad in ["Manual", "nevr", ""] {
            let error = parse_poll_override(bad).unwrap_err();
            assert!(error.contains(&format!("{bad:?}")), "{error}");
        }
    }

    /// nw-8f6b: `config validate` (all rules refuse) names the repo and the
    /// value; a valid `manual` is clean; start and reload only warn.
    #[test]
    fn unknown_poll_value_is_a_validate_problem_that_only_warns_at_runtime() {
        let bad = semantic_problems("[[repos]]\nurl = \"https://h/a\"\npoll = \"Manual\"\n");
        assert_eq!(bad.len(), 1, "{bad:?}");
        assert_eq!(bad[0].rule, SemanticRule::PollValue);
        assert!(!bad[0].rule.refuses_at_runtime());
        assert!(bad[0].message.contains("https://h/a"), "{bad:?}");
        assert!(bad[0].message.contains("Manual"), "{bad:?}");
        let good = semantic_problems("[[repos]]\nurl = \"https://h/a\"\npoll = \"manual\"\n");
        assert!(good.is_empty(), "{good:?}");
        // Start and reload load through `from_file_validated`: one warning
        // naming the repo, and the load still succeeds.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cfg.toml");
        std::fs::write(
            &path,
            format!("{MINIMAL_TOML}[[repos]]\nurl = \"https://h/a\"\npoll = \"Manual\"\n"),
        )
        .unwrap();
        let (_, warnings) = InstanceConfig::from_file_validated(&path).unwrap();
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(warnings[0].contains("https://h/a"), "{warnings:?}");
    }

    #[test]
    fn semantic_rules_refuse_only_value_and_url() {
        assert!(SemanticRule::WeightValue.refuses_at_runtime());
        assert!(SemanticRule::DuplicateRepoUrl.refuses_at_runtime());
        assert!(!SemanticRule::DuplicateRepoName.refuses_at_runtime());
        assert!(!SemanticRule::PollValue.refuses_at_runtime());
    }

    #[cfg(unix)]
    #[test]
    fn semantic_validator_compares_local_paths_in_separate_key_spaces() {
        let tmp = tempfile::tempdir().unwrap();
        let t = tmp.path().canonicalize().unwrap();
        let t = t.to_str().unwrap().to_string();
        for dir in ["evil", "x", "x/evil", "other/evil", "other/dir"] {
            std::fs::create_dir_all(format!("{t}/{dir}")).unwrap();
        }
        std::os::unix::fs::symlink(format!("{t}/other/dir"), format!("{t}/x/link")).unwrap();
        let repos =
            |a: &str, b: &str| format!("[[repos]]\nurl = \"{a}\"\n[[repos]]\nurl = \"{b}\"\n");
        let dup = |a: &str, b: &str| -> Vec<SemanticProblem> {
            semantic_problems(&repos(a, b))
                .into_iter()
                .filter(|p| p.rule == SemanticRule::DuplicateRepoUrl)
                .collect()
        };
        let duplicates = [
            (format!("{t}/evil/"), format!("{t}/x/../evil")),
            (format!("{t}/evil"), format!("{t}/evil/./")),
            ("evil".to_string(), "./evil/".to_string()),
            (
                "/nw838-missing/a/".to_string(),
                "/nw838-missing/a".to_string(),
            ),
            ("https://h/a".to_string(), "https://h/a".to_string()),
        ];
        for (a, b) in &duplicates {
            assert_eq!(dup(a, b).len(), 1, "{a} vs {b}");
        }
        let alias = dup(&duplicates[0].0, &duplicates[0].1);
        assert!(
            alias[0].message.contains("the same directory as"),
            "{alias:?}"
        );
        let exact = dup("https://h/a", "https://h/a");
        assert!(
            !exact[0].message.contains("the same directory as"),
            "{exact:?}"
        );

        let distinct = [
            (format!("{t}/x/link/../evil"), format!("{t}/x/evil")),
            ("local:/x".to_string(), "/x".to_string()),
            ("~/x".to_string(), "~/y".to_string()),
            ("~/../a".to_string(), "a".to_string()),
            ("evil".to_string(), format!("{t}/evil")),
            (
                "/nw838-missing/x/../evil".to_string(),
                "/nw838-missing/evil".to_string(),
            ),
            ("https://h/a".to_string(), "https://h/a.git".to_string()),
            ("git@h:org/a".to_string(), "git@h:org/b".to_string()),
        ];
        for (a, b) in &distinct {
            assert!(dup(a, b).is_empty(), "{a} vs {b}: {:?}", dup(a, b));
        }
    }

    #[test]
    fn from_file_validated_accepts_proportions_and_refuses_negative_weight() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("instance.toml");
        std::fs::write(
            &path,
            format!(
                "{MINIMAL_TOML}[embedding]\nweight_ppr = 0.5\nweight_bm25 = 0.5\nweight_semantic = 0.5\n"
            ),
        )
        .unwrap();
        let (_, warnings) = InstanceConfig::from_file_validated(&path).unwrap();
        assert!(warnings.is_empty(), "{warnings:?}");
        std::fs::write(
            &path,
            format!(
                "{MINIMAL_TOML}[embedding]\nweight_ppr = -0.5\nweight_bm25 = 1.0\nweight_semantic = 0.5\n"
            ),
        )
        .unwrap();
        let error = InstanceConfig::from_file_validated(&path).unwrap_err();
        assert!(error.to_string().contains("non-negative"), "{error:#}");
    }

    #[cfg(unix)]
    #[test]
    fn append_repo_refuses_a_fifo_config_without_blocking() {
        let dir = tempfile::tempdir().unwrap();
        let fifo = dir.path().join("instance.toml");
        make_fifo(&fifo);
        let error = within_watchdog(move || {
            append_repo_to_config_file(&fifo, "https://github.com/example/new", None).unwrap_err()
        });
        assert!(error.to_string().contains("regular file"), "{error:#}");
    }

    #[test]
    fn an_oversized_regular_config_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("instance.toml");
        std::fs::write(&path, vec![b'#'; MAX_INSTANCE_CONFIG_BYTES as usize + 1]).unwrap();
        let error = InstanceConfig::from_file(&path).unwrap_err();
        assert!(error.to_string().contains("larger than"), "{error:#}");
    }

    #[cfg(unix)]
    #[test]
    fn append_follows_symlinked_config_and_keeps_the_link() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("real.toml");
        let link = dir.path().join("instance.toml");
        std::fs::write(&target, MINIMAL_TOML).unwrap();
        std::os::unix::fs::symlink(&target, &link).unwrap();

        assert!(
            append_repo_to_config_file(&link, "https://github.com/example/linked", None).unwrap()
        );

        assert!(
            std::fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink(),
            "the symlink must survive the atomic replace"
        );
        let cfg = InstanceConfig::from_file(&target).unwrap();
        assert!(
            cfg.repos
                .iter()
                .any(|r| r.url == "https://github.com/example/linked")
        );
    }

    /// nw-900: concurrent appends must all persist (no lost updates) and a
    /// concurrent reader must never observe a torn/truncated file.
    #[test]
    fn concurrent_appends_all_persist_and_reads_are_never_torn() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("instance.toml");
        std::fs::write(&path, MINIMAL_TOML).unwrap();
        let path = std::sync::Arc::new(path);
        let done = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));

        let reader = {
            let (path, done) = (path.clone(), done.clone());
            std::thread::spawn(move || {
                while !done.load(std::sync::atomic::Ordering::SeqCst) {
                    InstanceConfig::from_file(&path).expect("reader saw a torn config file");
                    std::thread::yield_now();
                }
            })
        };
        let writers: Vec<_> = (0..8)
            .map(|i| {
                let path = path.clone();
                std::thread::spawn(move || {
                    append_repo_to_config_file(
                        &path,
                        &format!("https://github.com/example/concurrent-{i}"),
                        None,
                    )
                    .unwrap()
                })
            })
            .collect();
        for w in writers {
            assert!(w.join().unwrap());
        }
        done.store(true, std::sync::atomic::Ordering::SeqCst);
        reader.join().unwrap();

        let cfg = InstanceConfig::from_file(&path).unwrap();
        for i in 0..8 {
            let want = format!("https://github.com/example/concurrent-{i}");
            assert!(
                cfg.repos.iter().any(|r| r.url == want),
                "lost update: {want} missing"
            );
        }
    }

    #[test]
    fn append_repo_to_config_file_replaces_inline_empty_repos() {
        // The shipped template declares an empty repo set as inline `repos = []`.
        // Appending a `[[repos]]` block on top of it must NOT produce a duplicate
        // `repos` key — the file must stay parseable across repeated adds.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("instance.toml");
        let template = r#"instance_id = "t"
repos = []
[snapshot_storage]
backend = "local"
path = "/tmp/s"
[workspace]
backend = "local"
path = "/tmp/w"
[inference]
endpoint = "http://x"
embedding_model = "m"
summary_model = "s"
[git]
credential_method = "ssh"
"#;
        std::fs::write(&path, template).unwrap();

        // First add: must succeed AND keep the file parseable.
        assert!(append_repo_to_config_file(&path, "https://github.com/example/one", None).unwrap());
        let after = std::fs::read_to_string(&path).unwrap();
        assert!(
            !after.contains("repos = []"),
            "inline empty repos must be stripped, got:\n{after}"
        );
        let cfg = InstanceConfig::from_file(&path).expect("file must still parse after first add");
        assert!(
            cfg.repos
                .iter()
                .any(|r| r.url == "https://github.com/example/one")
        );

        // Second add: previously failed with "duplicate key"; must now work.
        assert!(append_repo_to_config_file(&path, "https://github.com/example/two", None).unwrap());
        let cfg = InstanceConfig::from_file(&path).expect("file must still parse after second add");
        assert_eq!(cfg.repos.len(), 2, "both repos should be present");
    }

    #[test]
    fn remove_repo_preserves_following_sections() {
        // The shipped template puts `[[repos]]` BEFORE [snapshot_storage]/[git]/etc.
        // Removing that repo must not swallow the following single-bracket sections.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("instance.toml");
        let cfg = r#"instance_id = "t"

[[repos]]
url = "https://github.com/acme/remove-me"

[snapshot_storage]
backend = "local"
path = "/tmp/s"
[workspace]
backend = "local"
path = "/tmp/w"
[inference]
endpoint = "http://x"
embedding_model = "m"
summary_model = "s"
[git]
credential_method = "ssh"
"#;
        std::fs::write(&path, cfg).unwrap();

        let removed =
            remove_repo_from_config_file(&path, "https://github.com/acme/remove-me").unwrap();
        assert!(removed);

        let after = std::fs::read_to_string(&path).unwrap();
        // The repo is gone...
        assert!(!after.contains("remove-me"), "repo not removed:\n{after}");
        // ...but every following section survives.
        for section in ["[snapshot_storage]", "[workspace]", "[inference]", "[git]"] {
            assert!(
                after.contains(section),
                "section {section} was swallowed by repo removal:\n{after}"
            );
        }
        // And the file still parses into a valid config.
        let parsed = InstanceConfig::from_file(&path).expect("file must parse after removal");
        assert!(parsed.repos.is_empty());
        assert_eq!(parsed.git.credential_method, "ssh");
    }

    #[test]
    fn is_toml_table_header_distinguishes_headers_from_array_lines() {
        // Real headers terminate a block...
        assert!(is_toml_table_header("[git]"));
        assert!(is_toml_table_header("[[repos]]"));
        assert!(is_toml_table_header("  [inference]"));
        assert!(is_toml_table_header("[\"quoted.key\"]"));
        // ...but a `[`-leading array-value continuation line does NOT.
        assert!(!is_toml_table_header("  [1, 2],"));
        assert!(!is_toml_table_header("[0, 0, 0],"));
        assert!(!is_toml_table_header("value = 3"));
        assert!(!is_toml_table_header("# [commented]"));
    }

    #[test]
    fn config_parses_without_any_repos_field() {
        // `repos` is now optional (serde default) so an empty server needs no
        // `repos` line at all — the clean way to avoid the inline-array footgun.
        let no_repos = r#"instance_id = "t"
[snapshot_storage]
backend = "local"
path = "/tmp/s"
[workspace]
backend = "local"
path = "/tmp/w"
[inference]
endpoint = "http://x"
embedding_model = "m"
summary_model = "s"
[git]
credential_method = "ssh"
"#;
        let cfg = InstanceConfig::from_toml_str(no_repos).expect("config without repos must parse");
        assert!(cfg.repos.is_empty());
    }

    #[test]
    fn remove_repo_from_config_file_removes_only_matching_block() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("instance.toml");
        std::fs::write(
            &path,
            format!(
                r#"{MINIMAL_TOML}

[[repos]]
url = "https://github.com/example/remove-me"
branch = "main"

[[repos]]
url = "https://github.com/example/keep-me"
"#
            ),
        )
        .unwrap();

        let removed =
            remove_repo_from_config_file(&path, "https://github.com/example/remove-me/").unwrap();
        assert!(removed);
        let cfg = InstanceConfig::from_file(&path).unwrap();
        assert!(
            !cfg.repos
                .iter()
                .any(|repo| repo.url == "https://github.com/example/remove-me")
        );
        assert!(
            cfg.repos
                .iter()
                .any(|repo| repo.url == "https://github.com/example/keep-me")
        );
    }

    /// `[indexing] with_trigrams` must be accepted, default off, and live in
    /// the top-level section rather than `[server.indexing]` — it describes how
    /// sources are indexed in every mode, not server scheduling.
    #[test]
    fn reconcile_interval_defaults_to_thirty_seconds_and_is_gated_on_with_trigrams() {
        let off = SourceIndexingConfig::default();
        assert_eq!(off.trigram_reconcile_interval, "30s");
        // with_trigrams is the master switch: no maintenance, no loop.
        assert_eq!(off.trigram_reconcile_period(), None);

        let on = SourceIndexingConfig {
            with_trigrams: true,
            ..SourceIndexingConfig::default()
        };
        assert_eq!(
            on.trigram_reconcile_period(),
            Some(std::time::Duration::from_secs(30))
        );
    }

    /// A bare `0` is what an operator will type to turn a periodic loop off,
    /// and `parse_duration` rejects it for lack of a unit suffix. Validation
    /// and the runtime accessor must agree, or config would load and the loop
    /// would then silently not run.
    #[test]
    fn reconcile_interval_accepts_bare_zero_as_disabled() {
        assert_eq!(
            parse_reconcile_interval("0"),
            Some(std::time::Duration::ZERO)
        );
        assert_eq!(
            parse_duration("0"),
            None,
            "the general parser still rejects it"
        );

        let disabled = SourceIndexingConfig {
            with_trigrams: true,
            trigram_reconcile_interval: "0".to_string(),
            ..SourceIndexingConfig::default()
        };
        assert_eq!(disabled.trigram_reconcile_period(), None);
    }

    #[test]
    fn reconcile_interval_rejects_a_typo_instead_of_silently_disabling() {
        assert_eq!(parse_reconcile_interval("30 seconds"), None);
        assert_eq!(parse_reconcile_interval("soon"), None);
        assert_eq!(
            parse_reconcile_interval("5m"),
            Some(std::time::Duration::from_secs(300))
        );
    }

    /// nw-199: the durable policy lives in `[ranking]`, off by default, exactly
    /// like `enable_prf`.
    #[test]
    fn ranking_config_track_interactions_defaults_off_and_parses() {
        assert!(!RankingConfig::default().track_interactions);
        let cfg: InstanceConfig = toml::from_str(&format!(
            "{MINIMAL_TOML}\n\n[ranking]\ntrack_interactions = true\n"
        ))
        .expect("config with track_interactions must parse");
        assert!(cfg.ranking.track_interactions);
    }

    #[test]
    fn indexing_config_accepts_with_trigrams_and_defaults_off() {
        // Absent → off, so existing configs keep today's opt-in behaviour and
        // nobody starts paying the storage cost unasked.
        let cfg = InstanceConfig::from_toml_str(MINIMAL_TOML).expect("should parse");
        assert!(!cfg.indexing.with_trigrams);

        // Present → honoured, and coexisting with the limit already in this
        // section.
        let toml = format!(
            "{MINIMAL_TOML}\n\n[indexing]\nwith_trigrams = true\nmax_source_file_bytes = 4096\n"
        );
        let cfg = InstanceConfig::from_toml_str(&toml).expect("should parse");
        assert!(cfg.indexing.with_trigrams);
        assert_eq!(cfg.indexing.max_source_file_bytes, 4096);

        // Explicit false is respected, not just treated as absent.
        let off = format!("{MINIMAL_TOML}\n\n[indexing]\nwith_trigrams = false\n");
        let cfg = InstanceConfig::from_toml_str(&off).expect("should parse");
        assert!(!cfg.indexing.with_trigrams);
    }

    /// nw-910 / nw-880: bad `[server.indexing]` values fail config load with a
    /// clear error rather than wedging or panicking the worker / scheduler.
    #[test]
    fn server_indexing_config_rejects_unsafe_values() {
        let load = |body: &str| {
            InstanceConfig::from_toml_str(&format!("{MINIMAL_TOML}\n\n[server.indexing]\n{body}\n"))
        };
        assert!(load("workers = 4").is_ok());
        for bad in [
            "workers = 0",
            "workers = 9223372036854775807",
            "workers = 1025",
            "min_poll = \"0s\"",
            "max_poll = \"0s\"",
            "max_poll = \"30s\"", // below the default min_poll of 45s
            "min_poll = \"10m\"\nmax_poll = \"5m\"",
            "min_poll = \"9h\"\nmax_poll = \"bogus\"", // vs default max 8h
        ] {
            let err = load(bad).expect_err(bad).to_string();
            assert!(err.contains("[server.indexing]"), "{bad}: {err}");
        }
        assert!(load("min_poll = \"1m\"\nmax_poll = \"1m\"").is_ok());
        assert!(load("workers = 1024").is_ok());
        // Unparseable durations warn and use the default; they do not fail load
        // (and an overflowing hour count is unparseable, not a panic).
        for odd in [
            "max_poll = \"1d\"",
            "min_poll = \"45\"",
            "max_poll = \"18446744073709551615h\"",
        ] {
            let cfg = load(odd).unwrap_or_else(|e| panic!("{odd}: {e}"));
            cfg.server.indexing.validate().unwrap();
        }
    }

    #[test]
    fn parse_duration_overflow_is_none() {
        assert_eq!(parse_duration("18446744073709551615h"), None);
        assert_eq!(parse_duration("18446744073709551615m"), None);
        assert_eq!(
            parse_duration("2h"),
            Some(std::time::Duration::from_secs(7200))
        );
    }

    #[test]
    fn server_indexing_config_defaults() {
        let cfg = IndexingConfig::default();
        assert_eq!(cfg.workers, 8);
        assert_eq!(cfg.min_poll, "45s");
        assert_eq!(cfg.max_poll, "8h");
    }

    /// nw-484 (D11): auto-repair of a missing embedding cache is opt-OUT, not
    /// opt-in — an absent `[embedding]` section, or one that never mentions
    /// this key, must still repair. Only an explicit `false` disables it.
    #[test]
    fn embedding_auto_repair_cache_defaults_to_true() {
        assert!(EmbeddingConfig::default().auto_repair_cache);
        let cfg = InstanceConfig::from_toml_str(MINIMAL_TOML).expect("should parse");
        assert!(
            cfg.embedding.auto_repair_cache,
            "an instance config with no [embedding] section must still default to true"
        );
    }

    #[test]
    fn embedding_auto_repair_cache_false_is_honoured() {
        let toml = format!("{MINIMAL_TOML}\n\n[embedding]\nauto_repair_cache = false\n");
        let cfg = InstanceConfig::from_toml_str(&toml).expect("should parse");
        assert!(
            !cfg.embedding.auto_repair_cache,
            "an explicit false must disable background auto-repair"
        );
    }

    /// nw-483 counterweight. The bug was tests reaching a real model
    /// load/download through `EmbeddingConfig::default()` without ever
    /// overriding `cache_dir` — the fix belongs at those call sites, NOT
    /// here. This pins the other half of the contract: the production
    /// default itself must keep resolving to the platform-native cache
    /// (computed independently via `dirs::cache_dir()`, not by calling
    /// `default_embedding_cache_dir()` — that would just test the function
    /// against itself), so a future nw-483 change doesn't accidentally
    /// sandbox every real, non-test daemon.
    #[test]
    fn default_embedding_cache_dir_is_the_platform_cache_in_production() {
        let expected = dirs::cache_dir()
            .expect("test environment must have a resolvable platform cache dir")
            .join("nestweaver")
            .join("models");
        assert_eq!(
            std::path::PathBuf::from(EmbeddingConfig::default().cache_dir),
            expected,
            "the production default must stay the platform cache — tests that \
             load or download a model are responsible for overriding cache_dir \
             themselves, never the other way around"
        );
    }

    /// nw-483, the other half of `default_embedding_cache_dir_is_the_platform_cache_in_production`:
    /// proves the mechanism every isolated test call site (daemon's
    /// `state_with_isolated_embedding_cache`, this crate's own isolated
    /// tests) actually relies on — that `EmbeddingConfig::default().cache_dir`
    /// follows an overridden `HOME`/`XDG_CACHE_HOME` rather than hard-coding
    /// the platform default some other way.
    ///
    /// Mutating `HOME`/`XDG_CACHE_HOME` in this shared test process would be
    /// unsound (tests run concurrently on other threads), so — following the
    /// `NESTWEAVER_EMBED_CACHE_ISOLATION_CHILD` pattern in
    /// `nestweaver-embed`'s `local.rs` — the parent re-execs the current test
    /// binary for just this test in a child process with `HOME`/
    /// `XDG_CACHE_HOME` pointed at a tempdir, and the child does the actual
    /// assertion. Unlike the embed-crate pattern, this one uses a single
    /// marker env var (`NESTWEAVER_ENGINE_CACHE_DIR_ISOLATION_ROOT`) rather
    /// than a separate boolean flag plus path: its mere presence selects the
    /// child branch, and its value doubles as the expected root.
    ///
    /// `XDG_CACHE_HOME` is nested INSIDE the same tempdir as `HOME` (not a
    /// sibling), so `starts_with(tempdir)` is correct on both resolution
    /// strategies `dirs::cache_dir()` uses: macOS ignores `XDG_CACHE_HOME`
    /// and resolves `$HOME/Library/Caches`, while Linux (what CI runs)
    /// honours `$XDG_CACHE_HOME` directly. Either way the resolved path is
    /// still under the outer tempdir.
    #[test]
    fn test_embedding_config_cache_dir_is_under_tempdir() {
        // Single marker: its mere PRESENCE selects the child branch, and its
        // VALUE carries the isolation root — one registry entry instead of a
        // separate flag + path pair.
        const ISOLATION_ROOT: &str = "NESTWEAVER_ENGINE_CACHE_DIR_ISOLATION_ROOT";

        if let Some(root) = std::env::var_os(ISOLATION_ROOT) {
            let root = std::path::PathBuf::from(root);
            let resolved = std::path::PathBuf::from(EmbeddingConfig::default().cache_dir);
            assert!(
                resolved.starts_with(&root),
                "EmbeddingConfig::default().cache_dir must resolve under the \
                 isolated HOME/XDG_CACHE_HOME tempdir, not the developer's \
                 real cache — got {} (expected under {})",
                resolved.display(),
                root.display()
            );
            return;
        }

        let root = tempfile::tempdir().expect("cache-dir isolation tempdir");
        let xdg_cache_home = root.path().join("xdg-cache");
        std::fs::create_dir_all(&xdg_cache_home).expect("create isolated XDG_CACHE_HOME");

        let output =
            std::process::Command::new(std::env::current_exe().expect("current test executable"))
                .args([
                    "--exact",
                    "config::tests::test_embedding_config_cache_dir_is_under_tempdir",
                    "--nocapture",
                ])
                .env(ISOLATION_ROOT, root.path())
                .env("HOME", root.path())
                .env("XDG_CACHE_HOME", &xdg_cache_home)
                .output()
                .expect("run isolated cache-dir test child");

        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success(),
            "isolated cache-dir child failed:\nstdout:\n{}\nstderr:\n{}",
            stdout,
            String::from_utf8_lossy(&output.stderr)
        );
        // A filter-name typo (e.g. after a rename in this file) makes
        // `--exact <nonmatching>` match nothing and libtest exits 0 with "0
        // passed" — a silently vacuous green. Parsing the summary line and
        // requiring exactly 1 closes that gap; `output.status.success()`
        // alone cannot distinguish "the isolated assertion held" from "the
        // child ran no test at all".
        let passed = parse_passed_count(&stdout)
            .unwrap_or_else(|| panic!("child produced no libtest summary line:\n{stdout}"));
        assert_eq!(
            passed, 1,
            "the child must run exactly the one named test — got this summary:\n{stdout}"
        );
    }

    /// Extracts N from a libtest summary line ("test result: ok. N passed; ...").
    /// A free function (not inlined into the one caller above) so the parsing
    /// itself is easy to eyeball independently of the assertion that uses it.
    fn parse_passed_count(stdout: &str) -> Option<u32> {
        stdout.lines().find_map(|line| {
            line.strip_prefix("test result: ok. ")?
                .split(' ')
                .next()?
                .parse::<u32>()
                .ok()
        })
    }
    #[test]
    fn config_writer_refuses_a_competing_file_lock() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("instance.toml");
        std::fs::write(&path, MINIMAL_TOML).unwrap();
        let held = lock_config_path(&path).unwrap();
        let error =
            append_repo_to_config_file(&path, "https://example.com/org/new", None).unwrap_err();
        assert!(error.to_string().contains("another process"));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), MINIMAL_TOML);
        drop(held);
        assert!(append_repo_to_config_file(&path, "https://example.com/org/new", None).unwrap());
    }

    #[cfg(unix)]
    #[test]
    fn config_writer_releases_lock_with_an_inherited_file_description() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("instance.toml");
        std::fs::write(&path, MINIMAL_TOML).unwrap();
        let held = lock_config_path(&path).unwrap();
        // A duplicate models the file description inherited by a concurrent
        // fork before exec closes its copy of the O_CLOEXEC descriptor.
        let inherited = held.0.try_clone().unwrap();
        assert!(lock_config_path(&path).is_err());
        drop(held);
        assert!(append_repo_to_config_file(&path, "https://example.com/org/new", None).unwrap());
        drop(inherited);
        let cfg = InstanceConfig::from_file(&path).unwrap();
        assert!(
            cfg.repos
                .iter()
                .any(|repo| repo.url == "https://example.com/org/new")
        );
    }

    #[cfg(unix)]
    #[test]
    fn config_lock_refuses_symlink_sidecar() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("instance.toml");
        let victim = dir.path().join("victim");
        std::fs::write(&path, MINIMAL_TOML).unwrap();
        std::fs::write(&victim, "untouched").unwrap();
        std::os::unix::fs::symlink(&victim, dir.path().join("instance.toml.lock")).unwrap();
        assert!(lock_config_path(&path).is_err());
        assert_eq!(std::fs::read_to_string(&victim).unwrap(), "untouched");
    }
    #[test]
    fn identity_preview_has_no_filesystem_side_effects_even_for_invalid_uuid() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("instance.toml");
        std::fs::write(&path, MINIMAL_TOML).unwrap();
        let entries = || {
            let mut entries: Vec<_> = std::fs::read_dir(dir.path())
                .unwrap()
                .map(|entry| entry.unwrap().file_name())
                .collect();
            entries.sort();
            entries
        };
        let before = entries();
        assert!(adopt_expected_brain_uuid(&path, "not-a-uuid", true).is_err());
        assert_eq!(entries(), before);
        assert!(adopt_expected_brain_uuid(&path, "not-a-uuid", false).is_err());
        assert_eq!(entries(), before);
        adopt_expected_brain_uuid(&path, "4f8a9ef0-d161-453d-a4e8-f12609ac3f07", true).unwrap();
        assert_eq!(entries(), before);
        assert_eq!(std::fs::read_to_string(path).unwrap(), MINIMAL_TOML);
    }

    #[cfg(unix)]
    #[test]
    fn identity_preview_is_read_only_without_directory_write_permission() {
        use std::os::unix::{fs::PermissionsExt, process::CommandExt};
        const CHILD_PATH: &str = "NW_READ_ONLY_PREVIEW_FIXTURE";
        if let Some(path) = std::env::var_os(CHILD_PATH) {
            let path = std::path::PathBuf::from(path);
            assert!(
                std::fs::OpenOptions::new()
                    .create_new(true)
                    .write(true)
                    .open(path.with_extension("probe"))
                    .is_err(),
                "fixture must actually deny directory writes, including root test runners"
            );
            adopt_expected_brain_uuid(&path, "4f8a9ef0-d161-453d-a4e8-f12609ac3f07", true).unwrap();
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("instance.toml");
        std::fs::write(&path, MINIMAL_TOML).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o444)).unwrap();
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o555)).unwrap();
        let mut command = std::process::Command::new(std::env::current_exe().unwrap());
        command
            .arg("--exact")
            .arg("config::tests::identity_preview_is_read_only_without_directory_write_permission")
            .env(CHILD_PATH, &path);
        if unsafe { libc::geteuid() } == 0 {
            command.gid(65534).uid(65534);
        }
        let output = command.output();
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        let output = output.unwrap();
        assert!(output.status.success(), "{:?}", output);
        assert!(
            String::from_utf8_lossy(&output.stdout).contains("1 passed"),
            "child must execute the permission test: {:?}",
            output
        );
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
        assert_eq!(std::fs::read_to_string(path).unwrap(), MINIMAL_TOML);
    }

    // ── `[authz]` advisories ────────────────────────────────────────

    const ADVISORY_SECTIONS: &str = r#"
[snapshot_storage]
backend = "local"
path = "/tmp/advisory/snapshots"

[workspace]
backend = "local"
path = "/tmp/advisory/workspace"

[inference]
endpoint = "http://localhost:11434"
embedding_model = "nomic-embed-text"
summary_model = "qwen2.5-coder:7b"

[git]
credential_method = "gh"
"#;

    fn advisory_config(authz: &str) -> InstanceConfig {
        InstanceConfig::from_toml_str(&format!(
            "instance_id = \"advisory\"\n{ADVISORY_SECTIONS}\n[[repos]]\nurl = \"/srv/fx/alpha\"\n\n\
             [[repos]]\nurl = \"/srv/fx/pubvault\"\ntype = \"vault\"\n\n{authz}"
        ))
        .unwrap()
    }

    #[test]
    fn authz_advisories_are_empty_without_rules() {
        assert!(advisory_config("").authz_advisories().is_empty());
        assert!(
            advisory_config("[authz.rules]\n")
                .authz_advisories()
                .is_empty()
        );
    }

    #[test]
    fn project_only_authz_config_enables_policy_and_parses_exact_uid_grants() {
        use crate::authz::PermissionSource;

        let uid = nestweaver_schema::project_uid("other-instance", "unmaterialized-project");
        let config = advisory_config(&format!(
            "[authz.project_rules]\n\"project-fixture-token\" = [\"{uid}\"]\n",
        ));
        let authz = config.authz.as_ref().unwrap();
        assert!(authz.rules.is_empty());
        assert_eq!(authz.project_rules["project-fixture-token"], [uid]);
        assert!(authz.build_permission_source().is_enabled());
    }

    #[test]
    fn project_rules_refuse_malformed_uids_without_exposing_rule_keys() {
        for invalid_uid in [
            "visible-project",
            "proj:default:*",
            "proj::0123456789ab",
            "proj:other/instance:0123456789ab",
            "proj:default:0123456789AB",
            "proj:default:0123456789a",
            "proj:default:0123456789ab:extra",
        ] {
            let config = format!(
                "instance_id = \"advisory\"\nrepos = []\n{ADVISORY_SECTIONS}\n\
                 [authz.project_rules]\n\"project-fixture-token\" = [\"proj:default:0123456789ab\", \"{invalid_uid}\"]\n"
            );
            let error = InstanceConfig::from_toml_str(&config)
                .unwrap_err()
                .to_string();
            assert!(
                error.contains("[authz.project_rules]"),
                "{invalid_uid}: {error}"
            );
            assert!(error.contains("item 2"), "{invalid_uid}: {error}");
            assert!(
                error.contains("proj:<instance>:<hash>"),
                "{invalid_uid}: {error}"
            );
            assert!(
                !error.contains("project-fixture-token"),
                "{invalid_uid}: {error}"
            );
        }
    }

    #[test]
    fn config_toml_diagnostics_omit_source_keys_and_values() {
        const KEY: &str = "synthetic-config-key-marker";
        const VALUE: &str = "synthetic-config-value-marker";
        let rules = [
            format!("[authz.project_rules]\n\"{KEY}\" = \"{VALUE}\"\n"),
            format!("[authz.rules]\n\"{KEY}\" = \"{VALUE}\"\n"),
            format!("[authz.project_rules]\n\"{KEY}\" = [\"{VALUE}\"\n"),
            format!("[authz.rules]\n\"{KEY}\" = []\n\"{KEY}\" = [\"{VALUE}\"]\n"),
        ];
        for rule in rules {
            let input =
                format!("instance_id = \"advisory\"\nrepos = []\n{ADVISORY_SECTIONS}\n{rule}");
            let error = InstanceConfig::from_toml_str(&input).unwrap_err();
            let message = format!("{error:#}");
            assert!(message.contains("TOML parse error at line"), "{message}");
            assert!(message.contains("column"), "{message}");
            assert!(!message.contains(KEY) && !message.contains(VALUE));
            assert_eq!(error.chain().count(), 1);
        }
    }

    #[test]
    fn authz_advisories_name_a_pattern_that_only_matches_a_vault_and_carry_no_token() {
        let config = advisory_config(
            "[authz.rules]\n\"advisory-fixture-token\" = [\"*/fx/alpha\", \"*/fx/pubvault\"]\n",
        );
        let lines = config.authz_advisories();
        assert_eq!(lines.len(), 2, "{lines:?}");
        assert!(lines[0].contains("\"*/fx/pubvault\" matches no repository"));
        assert!(lines[1].starts_with("note: [authz] is enabled"));
        assert!(!lines.join("\n").contains("advisory-fixture-token"));
    }
}
