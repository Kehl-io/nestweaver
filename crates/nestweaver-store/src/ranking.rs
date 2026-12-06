//! PageRank and personalized-PageRank ranking over the graph: computation,
//! the in-memory caches, and the `.pagerank.json` sidecar.
//!
//! # Dirty-publication contract
//!
//! While an index publication is in flight (the `<db>.index-dirty` marker
//! exists — see `crate::index_publication`), the ranking caches may describe
//! a graph that no longer exists. Dirty guards discard unowned caches, but
//! preserve an active publication owner's cache between compute and persistence.
//! The owner's establishment and retirement barriers still invalidate caches;
//! readers never expose those ranks while publication blocks ranking.
//! The return contract is uniform by policy:
//!
//! - **Query paths fail closed.** `compute_pagerank`, `personalized_pagerank*`,
//!   `symbols_by_pagerank`, `pagerank_scores`, `ensure_pagerank_loaded`, and
//!   `warm_ppr_cache` return `Err(StoreError::RankingUnavailable)` ("PageRank
//!   unavailable during dirty index publication"). A publication window must
//!   never be mistaken for an empty graph, so no query path answers with a
//!   successful-looking empty result.
//! - **Sidecar load/save no-op.** `save_pagerank_cache` and
//!   `load_pagerank_cache` return `Ok(())` without reading or writing sidecar
//!   data (unowned caches are discarded, as at every dirty guard site):
//!   refusing to persist or load during the window is a no-op by nature, not
//!   a degraded answer.

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::hash::{Hash, Hasher};
use std::io::Write;

use lbug::Value;
use nestweaver_algorithms::graph::AdjacencyData;
use nestweaver_algorithms::ppr::PprConfig;
use nestweaver_schema::{EdgeType, Symbol};
use serde::{Deserialize, Serialize};

use crate::db::{GraphStore, PprGraphCached};
use crate::error::StoreError;
use crate::read::{SYMBOL_COLUMNS, row_to_symbol};

pub const PAGERANK_ARTIFACT_KIND: &str = "ranking";
pub const PAGERANK_ARTIFACT_SCHEMA_VERSION: u32 = 2;
pub const PAGERANK_ALGORITHM_FINGERPRINT_PREFIX: &str = "nestweaver-pagerank-v2:";

/// The damping factor and iteration count every production PageRank pass uses.
///
/// Named because a READER needs an expectation that does not come from the
/// artifact. Recomputing a fingerprint from the parameters an artifact declares
/// proves the artifact is internally consistent — it does NOT prove those are
/// the parameters this build computes with, so an artifact declaring different
/// damping, carrying the matching fingerprint for that damping, passed. These
/// constants are what a reader checks the declaration AGAINST.
///
/// Scope is deliberately not pinned here: it legitimately varies (code-only
/// versus unified), so it stays part of the declaration rather than a
/// constant.
pub const PAGERANK_DAMPING: f64 = 0.85;
pub const PAGERANK_ITERATIONS: u32 = 20;

/// The algorithm/scope fingerprint an artifact computed with these parameters
/// must carry. Public so a caller that KNOWS the parameters can pass the
/// expected value to [`GraphStore::load_pagerank_cache_expecting`] instead of
/// letting the artifact vouch for itself (nw-147).
/// The parameters that produce [`pagerank_algorithm_fingerprint`], declared in
/// the open so a reader can RECOMPUTE the fingerprint rather than trust it.
///
/// nw-147: the fingerprint is an opaque hash, so a reader with no independent
/// expectation could only compare it to itself — which always passes, and made
/// a same-brain, same-generation artifact computed with different
/// damping/iterations/scope indistinguishable from a correct one. Recording
/// the inputs turns that self-comparison into a real check.
pub fn pagerank_declared_parameters(
    damping: f64,
    iterations: u32,
    scope: &GraphScope,
) -> serde_json::Value {
    serde_json::json!({
        "damping": damping,
        "iterations": iterations,
        "node_queries": scope.node_queries,
        "edge_queries": scope
            .edge_queries
            .iter()
            .map(|edge| serde_json::json!({
                "query": edge.query,
                "edge_type": edge
                    .edge_type
                    .map(|kind| kind.rel_table_name().to_string()),
            }))
            .collect::<Vec<_>>(),
    })
}

/// Recompute the fingerprint from parameters an artifact DECLARES.
///
/// Returns `None` when the declaration is absent or malformed — the caller
/// decides whether that is fatal, because an artifact predating the declaration
/// is a different situation from one that declares something incoherent.
pub fn pagerank_fingerprint_from_declared(parameters: &serde_json::Value) -> Option<String> {
    let damping = parameters.get("damping")?.as_f64()?;
    let iterations = u32::try_from(parameters.get("iterations")?.as_u64()?).ok()?;
    let node_queries: Vec<String> = parameters
        .get("node_queries")?
        .as_array()?
        .iter()
        .map(|value| value.as_str().map(str::to_string))
        .collect::<Option<Vec<_>>>()?;
    let mut edge_queries = Vec::new();
    for edge in parameters.get("edge_queries")?.as_array()? {
        let query = edge.get("query")?.as_str()?.to_string();
        let edge_type = match edge.get("edge_type") {
            Some(serde_json::Value::Null) | None => None,
            Some(value) => Some(nestweaver_schema::EdgeType::from_any_rel_table_name(
                value.as_str()?,
            )?),
        };
        edge_queries.push(crate::ranking::ScopedEdgeQuery { query, edge_type });
    }
    Some(pagerank_algorithm_fingerprint(
        damping,
        iterations,
        &GraphScope {
            node_queries,
            edge_queries,
        },
    ))
}

pub fn pagerank_algorithm_fingerprint(damping: f64, iterations: u32, scope: &GraphScope) -> String {
    let mut digest = blake3::Hasher::new();
    digest.update(b"nestweaver-pagerank-scope-v2\0");
    digest.update(&damping.to_bits().to_le_bytes());
    digest.update(&iterations.to_le_bytes());
    for query in &scope.node_queries {
        digest.update(&(query.len() as u64).to_le_bytes());
        digest.update(query.as_bytes());
    }
    for edge in &scope.edge_queries {
        digest.update(&(edge.query.len() as u64).to_le_bytes());
        digest.update(edge.query.as_bytes());
        digest.update(
            edge.edge_type
                .map(|kind| kind.rel_table_name())
                .unwrap_or("<structural>")
                .as_bytes(),
        );
        digest.update(&[0]);
    }
    format!(
        "{PAGERANK_ALGORITHM_FINGERPRINT_PREFIX}{}",
        digest.finalize().to_hex()
    )
}

/// Feature F12 default activity weight. With `score ∈ [0, 1]`, the factor
/// `1 + w*(score - 0.5)` spans `[1 - w/2, 1 + w/2]`; `w = 1.2` is required for
/// it to reach the intended `[0.4, 1.6]` clamp (the RFC's `0.6` only reaches
/// `[0.7, 1.3]`). See `nestweaver_engine::git_activity` for the full rationale.
pub const DEFAULT_GIT_ACTIVITY_WEIGHT: f64 = 1.2;

/// Lower clamp bound for the git-activity rank-read multiplier.
pub const GIT_ACTIVITY_MULT_MIN: f64 = 0.4;
/// Upper clamp bound for the git-activity rank-read multiplier.
pub const GIT_ACTIVITY_MULT_MAX: f64 = 1.6;

/// Feature F12 rank-read multiplier applied to a `pagerank_score`.
///
/// - `score == None` → neutral `1.0` (no recency data for this file).
/// - `score == Some(s)` → `clamp(1 + weight * (s - 0.5), 0.4, 1.6)`.
///
/// The result is always within `[0.4, 1.6]`. This is the source of truth the
/// store applies; `nestweaver_engine::hubs` and the miner mirror the same
/// formula (the engine crate sits above the store and cannot be depended on
/// here, so the constant/formula is duplicated and kept in sync by tests).
pub fn git_activity_multiplier(score: Option<f64>, weight: f64) -> f64 {
    match score {
        None => 1.0,
        Some(s) => (1.0 + weight * (s - 0.5)).clamp(GIT_ACTIVITY_MULT_MIN, GIT_ACTIVITY_MULT_MAX),
    }
}

/// Lower / upper bounds applied to a [`PathDeboostRule::factor`] on load.
pub const SEED_PATH_FACTOR_MIN: f64 = 0.0;
pub const SEED_PATH_FACTOR_MAX: f64 = 10.0;

/// Controls how seed candidates are scored before PPR expansion.
///
/// Use this block to deboost candidates whose `file_path` lives in test
/// mirrors (e.g. `playwright/`, `__tests__/`) so production symbols win
/// when names collide. Multiple matching rules multiply.
///
/// Defaults target JS/TS test mirror paths (`playwright/`, `__tests__/`,
/// `*.test.ts`, etc.). Tune per-project by adding to
/// `[seed_resolution].path_deboost` in `nestweaver-instance.toml`.
#[derive(Debug, Clone, Serialize, Deserialize)]
// Deserialized from `[seed_resolution]` in instance.toml. Denies unknown keys
// for the same reason every struct in `config.rs` does — a typo'd key is
// otherwise dropped and the operator's tuning silently never applies. This one
// lives in `nestweaver-store` rather than `config.rs`, which is exactly why a
// sweep of that file missed it.
#[serde(deny_unknown_fields)]
pub struct SeedResolutionConfig {
    /// Multiplicative factor applied to a seed candidate's match score
    /// when its file_path matches the given prefix or suffix. Factor < 1.0
    /// deboosts; factor > 1.0 boosts. Multiple matches multiply.
    #[serde(default)]
    pub path_deboost: Vec<PathDeboostRule>,
    /// When candidates tie on path-factor-adjusted score, prefer the kind
    /// earlier in this list. Earlier = higher priority.
    #[serde(default = "default_kind_priority")]
    pub kind_priority: Vec<String>,
}

/// A single seed-resolution path deboost / boost rule.
///
/// Exactly one of `prefix` / `suffix` must be set. Validation in the engine
/// layer rejects rules that violate this.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PathDeboostRule {
    /// Match if the (`/`-prepended, lowercased) file_path contains this
    /// substring. Mutually exclusive with `suffix`.
    #[serde(default)]
    pub prefix: Option<String>,
    /// Match if file_path ends with this string (case-sensitive).
    /// Mutually exclusive with `prefix`.
    #[serde(default)]
    pub suffix: Option<String>,
    /// Multiplier on the candidate's score. Clamped to
    /// `[SEED_PATH_FACTOR_MIN, SEED_PATH_FACTOR_MAX]` on load.
    pub factor: f64,
}

/// Default priority list for tie-breaking seed candidates by `SymbolKind`.
///
/// Earlier entries win against later ones. The list covers every variant
/// of [`nestweaver_schema::SymbolKind`] so any well-typed symbol has a
/// defined rank.
pub fn default_kind_priority() -> Vec<String> {
    vec![
        "Class".into(),
        "Interface".into(),
        "TypeAlias".into(),
        "Method".into(),
        "Function".into(),
        "Constant".into(),
        "Property".into(),
        "Variable".into(),
        "Module".into(),
        "Enum".into(),
        "Trait".into(),
        "Extension".into(),
    ]
}

impl Default for SeedResolutionConfig {
    fn default() -> Self {
        Self {
            path_deboost: vec![
                PathDeboostRule {
                    prefix: Some("/playwright/".into()),
                    suffix: None,
                    factor: 0.2,
                },
                PathDeboostRule {
                    prefix: Some("/__tests__/".into()),
                    suffix: None,
                    factor: 0.3,
                },
                PathDeboostRule {
                    prefix: Some("/cypress/".into()),
                    suffix: None,
                    factor: 0.3,
                },
                PathDeboostRule {
                    prefix: Some("/e2e/".into()),
                    suffix: None,
                    factor: 0.3,
                },
                PathDeboostRule {
                    prefix: Some("/tests/".into()),
                    suffix: None,
                    factor: 0.3,
                },
                PathDeboostRule {
                    prefix: Some("/test/".into()),
                    suffix: None,
                    factor: 0.3,
                },
                PathDeboostRule {
                    prefix: Some("/spec/".into()),
                    suffix: None,
                    factor: 0.3,
                },
                PathDeboostRule {
                    prefix: Some("/__mocks__/".into()),
                    suffix: None,
                    factor: 0.3,
                },
                PathDeboostRule {
                    prefix: Some("/fixtures/".into()),
                    suffix: None,
                    factor: 0.4,
                },
                // Vendored test-runtime packages bundled into a repo's
                // dependencies. These leak into seed candidates and PPR walks
                // when third-party test packages ship their own framework code
                // under the repo tree.
                PathDeboostRule {
                    prefix: Some("/jasmine/".into()),
                    suffix: None,
                    factor: 0.2,
                },
                PathDeboostRule {
                    prefix: Some("/mocha/".into()),
                    suffix: None,
                    factor: 0.2,
                },
                PathDeboostRule {
                    prefix: Some("/qunit/".into()),
                    suffix: None,
                    factor: 0.2,
                },
                PathDeboostRule {
                    prefix: Some("/jest/".into()),
                    suffix: None,
                    factor: 0.2,
                },
                PathDeboostRule {
                    prefix: Some("/karma/".into()),
                    suffix: None,
                    factor: 0.2,
                },
                PathDeboostRule {
                    prefix: None,
                    suffix: Some(".test.tsx".into()),
                    factor: 0.5,
                },
                PathDeboostRule {
                    prefix: None,
                    suffix: Some(".test.ts".into()),
                    factor: 0.5,
                },
                PathDeboostRule {
                    prefix: None,
                    suffix: Some(".test.jsx".into()),
                    factor: 0.5,
                },
                PathDeboostRule {
                    prefix: None,
                    suffix: Some(".test.js".into()),
                    factor: 0.5,
                },
                PathDeboostRule {
                    prefix: None,
                    suffix: Some(".spec.ts".into()),
                    factor: 0.5,
                },
            ],
            kind_priority: default_kind_priority(),
        }
    }
}

/// Describes the intent behind a PPR query, allowing the algorithm to
/// adapt its damping factor (alpha) and edge weights to produce more
/// relevant results for different use cases.
///
/// The damping factor (alpha) controls the probability that the random
/// walk teleports back to a seed node at each step. Higher alpha means
/// more local focus around the seeds; lower alpha means broader
/// exploration of the graph.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum QueryIntent {
    /// Navigating to a specific definition. High alpha (0.5) keeps
    /// results tightly focused around the seed symbol.
    FindDefinition,
    /// Understanding the overall architecture. Low alpha (0.15) lets
    /// the walk explore distant graph regions to surface the structural
    /// skeleton.
    UnderstandArchitecture,
    /// Analyzing blast radius / impact of a change. Alpha 0.3, with
    /// CALLS edges weighted 2x to emphasize call-chain propagation.
    AnalyzeImpact,
    /// General-purpose context retrieval. Alpha 0.25 balances local
    /// relevance with some exploration. This is the default behaviour
    /// when no intent is specified.
    GeneralContext,
    /// Project-scoped context retrieval. Alpha 0.3 (moderate exploration)
    /// with 5x weight on PROJECT_INCLUDES_NOTE and PROJECT_INCLUDES_SYMBOL
    /// edges so that a project's declared content dominates the ranking
    /// over high-in-degree generic notes.
    ProjectContext,
}

impl QueryIntent {
    /// Return the damping factor for this intent.
    ///
    /// The damping factor `d` is used in the PPR formula:
    ///   score(v) = (1 - d) * personalization(v) + d * Σ(neighbours)
    ///
    /// Higher `d` means more propagation through the graph (wider
    /// exploration). The "alpha" described in the enum doc comments
    /// refers to `1 - d` (the teleport/restart probability).
    pub fn damping(&self) -> f64 {
        match self {
            // alpha=0.5 → d=0.5 (high restart probability, local focus)
            QueryIntent::FindDefinition => 0.5,
            // alpha=0.15 → d=0.85 (standard, broad exploration)
            QueryIntent::UnderstandArchitecture => 0.85,
            // alpha=0.3 → d=0.7 (moderate exploration, impact chains)
            QueryIntent::AnalyzeImpact => 0.7,
            // alpha=0.25 → d=0.75 (balanced default)
            QueryIntent::GeneralContext => 0.75,
            // alpha=0.3 → d=0.7 (moderate exploration, project scope)
            QueryIntent::ProjectContext => 0.7,
        }
    }

    /// Return a multiplier for CALLS edges under this intent.
    /// Non-CALLS edges use a multiplier of 1.0.
    pub fn calls_weight_multiplier(&self) -> f64 {
        match self {
            QueryIntent::AnalyzeImpact => 2.0,
            _ => 1.0,
        }
    }

    /// Return a multiplier for PROJECT_INCLUDES_NOTE and
    /// PROJECT_INCLUDES_SYMBOL edges under this intent.
    /// Non-project-includes edges use a multiplier of 1.0.
    pub fn project_includes_weight_multiplier(&self) -> f64 {
        match self {
            QueryIntent::ProjectContext => 5.0,
            _ => 1.0,
        }
    }
}

impl fmt::Display for QueryIntent {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            QueryIntent::FindDefinition => write!(f, "find-definition"),
            QueryIntent::UnderstandArchitecture => write!(f, "understand-architecture"),
            QueryIntent::AnalyzeImpact => write!(f, "analyze-impact"),
            QueryIntent::GeneralContext => write!(f, "general-context"),
            QueryIntent::ProjectContext => write!(f, "project-context"),
        }
    }
}

impl QueryIntent {
    /// Every spelling [`QueryIntent::from_str`] accepts, canonical first per
    /// variant.
    ///
    /// nw-317 leg 2. This is the single authority for the accepted vocabulary,
    /// and it exists because the vocabulary was previously RESTATED: two MCP
    /// JSON-Schema `enum`s hand-listed four values while this parser accepted
    /// fourteen, so `--intent blast-radius` — documented by `brain context
    /// --help`, accepted on the direct route — was rejected through the daemon
    /// with a raw schema error naming an internal tool. A third schema
    /// (`code_context`) declared no enum at all, which made the same string
    /// valid on one tool and invalid on its sibling.
    ///
    /// `from_str` matches against this table and the MCP schemas generate
    /// their `enum` from it, so a schema can no longer reject a value the
    /// engine accepts.
    pub const SPELLINGS: &'static [(&'static str, QueryIntent)] = &[
        ("find-definition", QueryIntent::FindDefinition),
        ("definition", QueryIntent::FindDefinition),
        ("find", QueryIntent::FindDefinition),
        (
            "understand-architecture",
            QueryIntent::UnderstandArchitecture,
        ),
        ("architecture", QueryIntent::UnderstandArchitecture),
        ("arch", QueryIntent::UnderstandArchitecture),
        ("analyze-impact", QueryIntent::AnalyzeImpact),
        ("impact", QueryIntent::AnalyzeImpact),
        ("blast-radius", QueryIntent::AnalyzeImpact),
        ("general-context", QueryIntent::GeneralContext),
        ("general", QueryIntent::GeneralContext),
        ("context", QueryIntent::GeneralContext),
        ("project-context", QueryIntent::ProjectContext),
        ("project", QueryIntent::ProjectContext),
    ];

    /// The accepted spellings as a flat list, for callers that must DECLARE
    /// the vocabulary (JSON Schema `enum`s, `--help` text) rather than parse
    /// it.
    #[must_use]
    pub fn accepted_spellings() -> &'static [&'static str] {
        const SPELLINGS: [&str; QueryIntent::SPELLINGS.len()] = {
            let mut out = [""; QueryIntent::SPELLINGS.len()];
            let mut i = 0;
            while i < QueryIntent::SPELLINGS.len() {
                out[i] = QueryIntent::SPELLINGS[i].0;
                i += 1;
            }
            out
        };
        &SPELLINGS
    }
}

impl std::str::FromStr for QueryIntent {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let lowered = s.to_lowercase();
        QueryIntent::SPELLINGS
            .iter()
            .find(|(spelling, _)| *spelling == lowered)
            .map(|(_, intent)| *intent)
            .ok_or_else(|| {
                format!(
                    "unknown intent '{}': expected one of {}",
                    s,
                    QueryIntent::accepted_spellings().join(", ")
                )
            })
    }
}

#[cfg(test)]
mod query_intent_spelling_tests {
    use super::QueryIntent;

    /// The table and the parser must agree in both directions, so the declared
    /// vocabulary can be generated from it without a second list.
    #[test]
    fn every_declared_spelling_parses_to_its_own_variant() {
        for (spelling, intent) in QueryIntent::SPELLINGS {
            assert_eq!(
                spelling.parse::<QueryIntent>().as_ref(),
                Ok(intent),
                "{spelling} does not parse to the variant it is listed under"
            );
        }
        assert_eq!(
            QueryIntent::accepted_spellings().len(),
            QueryIntent::SPELLINGS.len()
        );
    }

    /// The value that caused nw-317: documented by `--help`, accepted direct,
    /// rejected through the daemon by a schema that restated this parser.
    #[test]
    fn blast_radius_is_an_accepted_spelling() {
        assert_eq!(
            "blast-radius".parse::<QueryIntent>(),
            Ok(QueryIntent::AnalyzeImpact)
        );
        assert!(QueryIntent::accepted_spellings().contains(&"blast-radius"));
    }

    /// The error must enumerate what IS accepted, since that list is now the
    /// same one the schemas declare.
    #[test]
    fn an_unknown_intent_names_the_accepted_vocabulary() {
        let error = "nonsense".parse::<QueryIntent>().unwrap_err();
        assert!(error.contains("blast-radius"), "{error}");
        assert!(error.contains("project-context"), "{error}");
    }
}

/// Auto-detect the most likely `QueryIntent` from the resolved seed UIDs
/// and the graph store.
///
/// Heuristics:
/// - Single seed → `FindDefinition` (the user is zooming in on one symbol)
/// - Multiple seeds from different files → `UnderstandArchitecture`
/// - Any seed is an entry point → `AnalyzeImpact`
/// - Otherwise → `GeneralContext`
pub fn detect_intent(store: &GraphStore, seed_uids: &[String]) -> QueryIntent {
    if seed_uids.is_empty() {
        return QueryIntent::GeneralContext;
    }

    // Check for entry points first — this signals impact analysis.
    let mut files_seen: HashSet<String> = HashSet::new();
    let mut any_entry_point = false;

    for uid in seed_uids {
        if let Ok(sym) = store.lookup_symbol(uid) {
            if sym.is_entry_point {
                any_entry_point = true;
            }
            files_seen.insert(sym.file_path.clone());
        }
        // Non-symbol UIDs (notes, headings, etc.) are ignored for intent
        // detection — they don't have file_path or entry_point semantics.
    }

    if any_entry_point {
        return QueryIntent::AnalyzeImpact;
    }

    if seed_uids.len() == 1 {
        return QueryIntent::FindDefinition;
    }

    if files_seen.len() > 1 {
        return QueryIntent::UnderstandArchitecture;
    }

    QueryIntent::GeneralContext
}

/// Internal adjacency data returned by `load_ppr_graph`.
///
/// Fields: (uids, uid_to_idx, incoming adjacency weighted by edge confidence,
///          total outgoing weight per node)
///
/// Each entry in `incoming[v]` is `(u, weight)` — the source node index and
/// the normalised transition weight for the edge u→v. `out_weight[u]` is the
/// sum of all outgoing weights from node `u` (pre-normalisation denominator).
type PprGraph = (
    Vec<String>,
    HashMap<String, usize>,
    Vec<Vec<(usize, f64)>>,
    Vec<f64>,
);

/// A single edge query paired with an optional `EdgeType` tag so downstream
/// consumers (e.g. `load_ppr_graph`) can classify edges without parsing the
/// Cypher query string.
#[derive(Debug, Clone)]
pub struct ScopedEdgeQuery {
    pub query: String,
    pub edge_type: Option<EdgeType>,
}

/// The score a NON-seed node must exceed to appear in a personalized
/// PageRank result (seeds are always returned). Public so a caller that
/// demotes a seed after the walk (nw-609's container seeds) can hold it to the
/// same bar every other non-seed already meets.
pub const PPR_MIN_SCORE: f64 = 1e-4;

/// nw-113: the least number of real (non-owner) nodes scoring at or under
/// [`PPR_MIN_SCORE`] a walk with a lower floor keeps (best first) in what it
/// returns and caches. The context builders draw their refill from this
/// tail; a builder with a larger limit asks for a larger keep (see
/// [`below_floor_keep_bucket`]). An uncapped floor-0 walk is the whole
/// reachable graph, and caching 128 of those grew the daemon by gigabytes on
/// a large brain.
pub const PPR_BELOW_FLOOR_KEEP: usize = 1_000;

/// nw-113 R1: the most below-floor real rows any walk keeps, however large
/// the limit behind it. Past this a context list discloses itself truncated.
pub const PPR_BELOW_FLOOR_KEEP_MAX: usize = 20_000;

/// nw-113 R1: the below-floor keep a walk actually uses for a `requested`
/// one (normally the caller's list limit): at least
/// [`PPR_BELOW_FLOOR_KEEP`], otherwise the next power of two at or above the
/// request, never past [`PPR_BELOW_FLOOR_KEEP_MAX`]. Bucketed so the result
/// cache, which is keyed by it, holds a handful of shapes rather than one per
/// limit.
pub fn below_floor_keep_bucket(requested: usize) -> usize {
    if requested <= PPR_BELOW_FLOOR_KEEP {
        return PPR_BELOW_FLOOR_KEEP;
    }
    requested
        .checked_next_power_of_two()
        .map_or(PPR_BELOW_FLOOR_KEEP_MAX, |bucket| {
            bucket.min(PPR_BELOW_FLOOR_KEEP_MAX)
        })
}

/// nw-113: a personalized PageRank walk, `rows` best first, with what a
/// floor below [`PPR_MIN_SCORE`] left out of it (see [`bound_below_floor`]).
/// A walk at the standard floor leaves nothing out, so both counts are 0.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct FloorWalk {
    /// `(uid, score)` pairs, best first.
    pub rows: Vec<(String, f64)>,
    /// `<module>` owners that scored at or under [`PPR_MIN_SCORE`]. Counted,
    /// never kept: the context builders only list owners above the floor, and
    /// need this number for `module_owners_omitted` and the refill.
    pub owners_below_floor: usize,
    /// Real (non-owner) rows at or under [`PPR_MIN_SCORE`] that fell past the
    /// below-floor keep. A caller whose list would have reached them must
    /// report itself truncated.
    pub rows_cut: usize,
}

/// nw-113: cut a walk run under a floor lower than [`PPR_MIN_SCORE`] to every
/// seed, every node above that floor, and the best `keep` of the real rows
/// under it. `results` is sorted
/// best first, so the kept tail is its head. Owners under the floor are
/// counted, not kept, so on a hub that thousands of files call at top level
/// they cannot crowd the real callers out of the budget (nw-113 R1). A walk
/// at the standard floor is returned as is.
fn bound_below_floor(
    results: Vec<(String, f64)>,
    seed_uids: &[String],
    min_score: f64,
    keep: usize,
) -> FloorWalk {
    if min_score >= PPR_MIN_SCORE {
        return FloorWalk {
            rows: results,
            ..FloorWalk::default()
        };
    }
    let seeds: std::collections::HashSet<&str> = seed_uids.iter().map(String::as_str).collect();
    let mut owners_below_floor = 0usize;
    let mut below = 0usize;
    let rows = results
        .into_iter()
        .filter(|(uid, score)| {
            if *score > PPR_MIN_SCORE || seeds.contains(uid.as_str()) {
                return true;
            }
            if nestweaver_schema::uid::is_module_owner_uid(uid) {
                owners_below_floor += 1;
                return false;
            }
            below += 1;
            below <= keep
        })
        .collect();
    FloorWalk {
        rows,
        owners_below_floor,
        rows_cut: below.saturating_sub(keep),
    }
}

/// Describes which slice of the graph PageRank / PPR runs over.
///
/// The algorithm itself is node-type-agnostic — `GraphScope` is what turns
/// it into "rank the code graph", "rank the notes graph", or "rank the
/// unified graph". Each scope is a set of Cypher queries:
///
/// - `node_queries` — each must `RETURN` a single column of UIDs. Results
///   are unioned to produce the full set of nodes in scope.
/// - `edge_queries` — each must `RETURN` three columns `(source_uid,
///   target_uid, confidence)`. Confidence is used to weight PPR transitions.
///   Edges with a missing/null confidence column default to weight 1.0.
///   Edges whose confidence rounds to 0.0 are skipped (unresolved imports
///   should not influence ranking).
///
/// Preset constructors `code_only`, `notes_only`, and `unified` cover the
/// common cases. Custom scopes can be constructed directly for one-off
/// queries (e.g. "PPR only within one project").
#[derive(Debug, Clone)]
pub struct GraphScope {
    pub node_queries: Vec<String>,
    pub edge_queries: Vec<ScopedEdgeQuery>,
}

impl GraphScope {
    /// The original PPR scope: Symbol nodes + the eight code edge types
    /// (CALLS, IMPORTS, EXTENDS_SYM, IMPLEMENTS_SYM, MEMBER_OF, INCLUDES_SYM,
    /// USES, ACCESSES). Edge confidence is returned as the third column to
    /// weight PPR transitions.
    pub fn code_only() -> Self {
        let code_edge_types = [
            EdgeType::Calls,
            EdgeType::Imports,
            EdgeType::Extends,
            EdgeType::Implements,
            EdgeType::MemberOf,
            EdgeType::Includes,
            EdgeType::Uses,
            EdgeType::Accesses,
        ];
        Self {
            node_queries: vec!["MATCH (s:Symbol) RETURN s.uid".to_string()],
            edge_queries: code_edge_types
                .iter()
                .map(|et| ScopedEdgeQuery {
                    query: format!(
                        "MATCH (a:Symbol)-[r:{}]->(b:Symbol) RETURN a.uid, b.uid, r.confidence",
                        et.rel_table_name()
                    ),
                    edge_type: Some(*et),
                })
                .collect(),
        }
    }

    /// Notes-domain scope: Note + Heading + Section + Tag nodes; containment
    /// edges (NOTE_HAS_HEADING, NOTE_HAS_SECTION, HEADING_HAS_SECTION,
    /// HEADING_PARENT), cross-reference edges (WIKILINK_TO_NOTE,
    /// WIKILINK_TO_HEADING), and tag edges (NOTE_TAGGED_WITH,
    /// SECTION_TAGGED_WITH). Wikilinks carry a confidence score; structural
    /// edges default to 1.0 (the null column is filled in by load_ppr_graph).
    pub fn notes_only() -> Self {
        Self {
            node_queries: vec![
                "MATCH (n:Note) RETURN n.uid".to_string(),
                "MATCH (h:Heading) RETURN h.uid".to_string(),
                "MATCH (s:Section) RETURN s.uid".to_string(),
                "MATCH (t:Tag) RETURN t.uid".to_string(),
            ],
            // nw-288: built from the ONE shared vault-relation inventory
            // (`crate::read::VAULT_RELATIONS`) rather than hand-written here,
            // so a relation added for ranking cannot go missing from export —
            // which is exactly how a 28,254-node / 0-edge vault export shipped.
            edge_queries: crate::read::VAULT_RELATIONS
                .iter()
                .filter(|relation| relation.in_notes_scope)
                .map(|relation| ScopedEdgeQuery {
                    query: if relation.scored {
                        // Wikilinks carry confidence — query it explicitly.
                        format!(
                            "MATCH (a:{})-[r:{}]->(b:{}) RETURN a.uid, b.uid, r.confidence",
                            relation.from, relation.rel, relation.to
                        )
                    } else {
                        // Structural containment: no confidence property, so
                        // `load_ppr_graph` fills the null column with 1.0.
                        format!(
                            "MATCH (a:{})-[:{}]->(b:{}) RETURN a.uid, b.uid",
                            relation.from, relation.rel, relation.to
                        )
                    },
                    edge_type: None,
                })
                .collect(),
        }
    }

    /// Unified scope spanning code + notes + the cross-domain bridges
    /// that PPR traverses to rank a Symbol and a Note on the same axis.
    /// This is the single graph the brain answers queries from.
    pub fn unified() -> Self {
        let mut scope = Self::code_only();
        let notes = Self::notes_only();
        scope.node_queries.extend(notes.node_queries);
        scope.edge_queries.extend(notes.edge_queries);
        // Cross-domain bridges — the architectural keystone.
        scope.edge_queries.push(ScopedEdgeQuery {
            query: "MATCH (a:Note)-[r:REFERENCES_CODE_NOTE_TO_SYMBOL]->(b:Symbol) RETURN a.uid, b.uid, r.confidence".to_string(),
            edge_type: None,
        });
        scope.edge_queries.push(ScopedEdgeQuery {
            query: "MATCH (a:Section)-[r:REFERENCES_CODE_SECTION_TO_SYMBOL]->(b:Symbol) RETURN a.uid, b.uid, r.confidence".to_string(),
            edge_type: None,
        });
        // Project nodes and edges — allows PPR to traverse project membership.
        scope
            .node_queries
            .push("MATCH (p:Project) RETURN p.uid".to_string());
        scope.edge_queries.push(ScopedEdgeQuery {
            query: "MATCH (p:Project)-[r:PROJECT_INCLUDES_NOTE]->(n:Note) RETURN p.uid, n.uid, r.confidence".to_string(),
            edge_type: Some(EdgeType::ProjectIncludesNote),
        });
        // nw-678: symbol membership derived from Project -> Repo at load
        // time, so it cannot decay with re-indexing; the legacy per-symbol
        // edges still count until a re-materialize replaces them.
        scope.edge_queries.push(ScopedEdgeQuery {
            query: "MATCH (p:Project)-[r:PROJECT_INCLUDES_REPO]->(repo:Repo) \
                    MATCH (s:Symbol) WHERE s.repo_uid = repo.uid \
                    RETURN p.uid, s.uid, r.confidence"
                .to_string(),
            edge_type: Some(EdgeType::ProjectIncludesSymbol),
        });
        scope.edge_queries.push(ScopedEdgeQuery {
            query: "MATCH (p:Project)-[r:PROJECT_INCLUDES_SYMBOL]->(s:Symbol) RETURN p.uid, s.uid, r.confidence".to_string(),
            edge_type: Some(EdgeType::ProjectIncludesSymbol),
        });
        scope.edge_queries.push(ScopedEdgeQuery {
            query: "MATCH (p:Project)-[r:PROJECT_HAS_COMPONENT]->(q:Project) RETURN p.uid, q.uid, r.confidence".to_string(),
            edge_type: Some(EdgeType::ProjectHasComponent),
        });
        scope.edge_queries.push(ScopedEdgeQuery {
            query: "MATCH (p:Project)-[r:PROJECT_HAS_PARENT]->(q:Project) RETURN p.uid, q.uid, r.confidence".to_string(),
            edge_type: Some(EdgeType::ProjectHasParent),
        });
        scope
    }
}

/// Compute a stable `u64` hash over the query strings in a `GraphScope`.
///
/// The hash encodes the scope identity cheaply so the PPR graph cache can
/// detect scope changes without storing or comparing the full query strings.
fn scope_hash(scope: &GraphScope) -> u64 {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    scope.node_queries.len().hash(&mut hasher);
    for q in &scope.node_queries {
        q.hash(&mut hasher);
    }
    scope.edge_queries.len().hash(&mut hasher);
    for eq in &scope.edge_queries {
        eq.query.hash(&mut hasher);
    }
    hasher.finish()
}

impl GraphStore {
    /// Compute PageRank over the nodes and edges in `scope`.
    ///
    /// - `damping`: damping factor (typically 0.85)
    /// - `iterations`: number of iterations to run
    /// - `scope`: which slice of the graph to rank
    ///
    /// After completion the in-memory `pagerank_cache` is replaced with
    /// scores keyed by node UID. Use `GraphScope::code_only()` to preserve
    /// the original Symbol-only behaviour; `GraphScope::unified()` ranks
    /// code + notes on the same axis (this is what the brain queries use).
    pub fn compute_pagerank(
        &self,
        damping: f64,
        iterations: u32,
        scope: &GraphScope,
    ) -> Result<(), StoreError> {
        self.compute_pagerank_warm(damping, iterations, scope, None)
    }

    /// Compute PageRank with optional warm-start from previous scores.
    /// When `warm_start` is provided, known nodes initialize from their
    /// previous score instead of uniform — convergence is faster when only
    /// a small fraction of nodes/edges changed.
    pub fn compute_pagerank_warm(
        &self,
        damping: f64,
        iterations: u32,
        scope: &GraphScope,
        warm_start: Option<&HashMap<String, f64>>,
    ) -> Result<(), StoreError> {
        let _flight = self
            .pagerank_compute_lock
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        self.compute_pagerank_warm_locked(damping, iterations, scope, warm_start)
    }

    fn compute_pagerank_warm_locked(
        &self,
        damping: f64,
        iterations: u32,
        scope: &GraphScope,
        warm_start: Option<&HashMap<String, f64>>,
    ) -> Result<(), StoreError> {
        if self.index_publication_blocks_ranking() {
            self.invalidate_unowned_ranking_caches_locked();
            return Err(StoreError::RankingUnavailable);
        }
        self.compute_pagerank_warm_inner(damping, iterations, scope, warm_start, false)
    }

    /// Compute PageRank while the caller's OWN index publication is still
    /// dirty. [`IndexPublicationLease::compute_pagerank`] is the only caller —
    /// it token-validates ownership first, so this exemption cannot be reached
    /// by an outsider. The guards this skips exist to stop readers from
    /// ranking (or cache-publishing) state that predates an in-flight commit;
    /// the owner ranks the graph it just COMMITTED, which is precisely the
    /// state the fresh sidecar must hold before the marker may retire.
    ///
    /// [`IndexPublicationLease::compute_pagerank`]: crate::db::IndexPublicationLease::compute_pagerank
    pub(crate) fn compute_pagerank_for_publication_owner(
        &self,
        damping: f64,
        iterations: u32,
        scope: &GraphScope,
    ) -> Result<(), StoreError> {
        let _flight = self
            .pagerank_compute_lock
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        self.compute_pagerank_warm_inner(damping, iterations, scope, None, true)
    }

    /// `for_publication_owner` skips the mid-compute dirty re-check: the
    /// owner's own marker is present throughout, so the re-check would always
    /// fire, and no other publication can begin while the owner holds the
    /// lease. Outsider computes keep the re-check.
    fn compute_pagerank_warm_inner(
        &self,
        damping: f64,
        iterations: u32,
        scope: &GraphScope,
        warm_start: Option<&HashMap<String, f64>>,
        for_publication_owner: bool,
    ) -> Result<(), StoreError> {
        let (uids, _uid_to_idx, incoming, out_weight) = self.load_ppr_graph(scope, None)?;
        let n = uids.len();
        if n == 0 {
            *self
                .pagerank_cache
                .lock()
                .map_err(|e| StoreError::Query(format!("lock: {e}")))? = Some(HashMap::new());
            *self
                .pagerank_artifact_fingerprint
                .lock()
                .map_err(|e| StoreError::Query(format!("lock: {e}")))? =
                Some(pagerank_algorithm_fingerprint(damping, iterations, scope));
            *self
                .pagerank_declared_parameters
                .lock()
                .map_err(|e| StoreError::Query(format!("lock: {e}")))? =
                Some(pagerank_declared_parameters(damping, iterations, scope));
            self.bump_pagerank_generation();
            return Ok(());
        }

        let init = 1.0f64 / n as f64;
        let mut scores: Vec<f64> = match warm_start {
            Some(prev) => {
                let mut s = Vec::with_capacity(n);
                let mut warm_count = 0usize;
                for uid in &uids {
                    if let Some(&prev_score) = prev.get(uid) {
                        s.push(prev_score);
                        warm_count += 1;
                    } else {
                        s.push(init);
                    }
                }
                if warm_count > 0 {
                    // Normalize so scores sum to 1.0 (graph size may have changed).
                    let sum: f64 = s.iter().sum();
                    if sum > 0.0 {
                        for v in s.iter_mut() {
                            *v /= sum;
                        }
                    }
                    tracing::info!(
                        warm_count,
                        total = n,
                        "PageRank warm-started from {warm_count}/{n} previous scores"
                    );
                }
                s
            }
            None => vec![init; n],
        };
        let teleport = (1.0 - damping) / n as f64;

        for _ in 0..iterations {
            let mut new_scores: Vec<f64> = vec![teleport; n];

            let dangling_sum: f64 = scores
                .iter()
                .enumerate()
                .filter(|&(i, _)| out_weight[i] == 0.0)
                .map(|(_, &s)| s)
                .sum::<f64>();
            let dangling_contrib = damping * dangling_sum / n as f64;

            for v in 0..n {
                new_scores[v] += dangling_contrib;
                for &(u, w) in &incoming[v] {
                    if out_weight[u] > 0.0 {
                        new_scores[v] += damping * scores[u] * w / out_weight[u];
                    }
                }
            }

            let delta: f64 = new_scores
                .iter()
                .zip(scores.iter())
                .map(|(a, b)| (a - b).abs())
                .fold(0.0_f64, f64::max);

            scores = new_scores;

            if delta < 1e-6 {
                break;
            }
        }

        if !for_publication_owner && self.index_publication_blocks_ranking() {
            self.invalidate_unowned_ranking_caches_locked();
            return Err(StoreError::RankingUnavailable);
        }

        // 5. Store scores in the in-memory cache (no DB write-back needed).
        let score_map: HashMap<String, f64> = uids
            .into_iter()
            .enumerate()
            .map(|(i, uid)| (uid, scores[i]))
            .collect();
        *self
            .pagerank_cache
            .lock()
            .map_err(|e| StoreError::Query(format!("lock: {e}")))? = Some(score_map);
        *self
            .pagerank_artifact_fingerprint
            .lock()
            .map_err(|e| StoreError::Query(format!("lock: {e}")))? =
            Some(pagerank_algorithm_fingerprint(damping, iterations, scope));
        *self
            .pagerank_declared_parameters
            .lock()
            .map_err(|e| StoreError::Query(format!("lock: {e}")))? =
            Some(pagerank_declared_parameters(damping, iterations, scope));

        // Bump the generation so cache-holders know to refresh.
        self.bump_pagerank_generation();

        Ok(())
    }

    /// Load all node UIDs and directed edges in `scope` into adjacency
    /// structures.
    ///
    /// Returns `(uids, uid_to_idx, incoming, out_weight)` where:
    /// - `uids`       — ordered list of all node UIDs in scope
    /// - `uid_to_idx` — maps uid → index
    /// - `incoming`   — for each node v, the list of `(u, weight)` pairs where
    ///   u has an edge u→v with the given weight
    /// - `out_weight` — sum of all outgoing edge weights per node
    ///
    /// Edge weight is taken from the optional third column (`r.confidence`).
    /// Missing / null confidence defaults to 1.0. Edges with confidence ≤ 0.0
    /// are filtered out (unresolved imports should not influence ranking).
    ///
    /// When `intent` is provided, edge weights are adjusted: for
    /// `AnalyzeImpact`, CALLS edges receive a 2x multiplier. The intent
    /// is identified from the `ScopedEdgeQuery::edge_type` tag carried by
    /// each query.
    ///
    /// Both forward and reverse directions are included so that PPR propagates
    /// relevance through the full neighbourhood.
    pub(crate) fn load_ppr_graph(
        &self,
        scope: &GraphScope,
        intent: Option<QueryIntent>,
    ) -> Result<PprGraph, StoreError> {
        let conn = self.conn()?;

        // 1. Load all node UIDs in scope (deduplicated across queries).
        let mut uid_set: HashSet<String> = HashSet::new();
        let mut uids: Vec<String> = Vec::new();
        for q in &scope.node_queries {
            let rows = conn
                .query(q)
                .map_err(|e| StoreError::Query(e.to_string()))?;
            for row in rows {
                if let Some(Value::String(s)) = row.first()
                    && uid_set.insert(s.clone())
                {
                    uids.push(s.clone());
                }
            }
        }
        drop(uid_set);

        let n = uids.len();
        let uid_to_idx: HashMap<String, usize> = uids
            .iter()
            .enumerate()
            .map(|(i, uid)| (uid.clone(), i))
            .collect();

        // 2. Load directed edges from each scope query. Edges carry a confidence
        //    weight from the optional third column; missing/null → 1.0.
        //    Edges with confidence ≤ 0.0 are skipped (unresolved).
        let calls_multiplier = intent.map_or(1.0, |i| i.calls_weight_multiplier());
        let project_includes_multiplier =
            intent.map_or(1.0, |i| i.project_includes_weight_multiplier());
        let mut forward_edges: Vec<(usize, usize, f64)> = Vec::new();
        for scoped_eq in &scope.edge_queries {
            let q = &scoped_eq.query;
            // Use the typed EdgeType tag to determine base weight and intent
            // multipliers. This avoids fragile substring matching on the query
            // string and stays in sync with EdgeType::rel_table_name().
            //
            // Base weights model coupling strength:
            //   CALLS          1.0  — direct invocation is strongest coupling
            //   EXTENDS/IMPL   0.9  — inheritance is near-call coupling
            //   IMPORTS         0.7  — dependency without call detail
            //   USES            0.5  — type reference is real but weaker
            //   ACCESSES        0.4  — field access is medium coupling
            //   MEMBER_OF etc.  0.2  — structural containment
            //
            // Intent multipliers are layered on top of the base weight.
            let (base_weight, intent_multiplier) = match scoped_eq.edge_type {
                Some(EdgeType::Calls) => (1.0, calls_multiplier),
                Some(EdgeType::Extends) | Some(EdgeType::Implements) => (0.9, 1.0),
                Some(EdgeType::Imports) => (0.7, 1.0),
                Some(EdgeType::Uses) => (0.5, 1.0),
                Some(EdgeType::Accesses) => (0.4, 1.0),
                Some(EdgeType::MemberOf) | Some(EdgeType::Includes) => (0.2, 1.0),
                Some(EdgeType::ProjectIncludesNote) | Some(EdgeType::ProjectIncludesSymbol) => {
                    (1.0, project_includes_multiplier)
                }
                _ => (1.0, 1.0),
            };
            let edge_multiplier = base_weight * intent_multiplier;

            let rows = match conn.query(q) {
                Ok(r) => r,
                Err(e) => {
                    tracing::trace!(
                        "load_ppr_graph: edge query skipped (table may not exist yet): {e}"
                    );
                    continue;
                }
            };
            for row in rows {
                let src = match row.first() {
                    Some(Value::String(s)) => s.clone(),
                    _ => continue,
                };
                let tgt = match row.get(1) {
                    Some(Value::String(s)) => s.clone(),
                    _ => continue,
                };
                // Third column is optional confidence. Null / missing → 1.0.
                let conf: f64 = match row.get(2) {
                    Some(Value::Double(c)) => *c,
                    Some(Value::Float(c)) => *c as f64,
                    Some(Value::Int64(c)) => *c as f64,
                    _ => 1.0,
                };
                // Skip zero-confidence (unresolved) edges.
                if conf <= 0.0 {
                    continue;
                }
                if let (Some(&si), Some(&ti)) = (uid_to_idx.get(&src), uid_to_idx.get(&tgt)) {
                    forward_edges.push((si, ti, conf * edge_multiplier));
                }
            }
        }

        // Combine forward + reverse for neighbourhood propagation.
        // Reverse edges use 30% of the forward weight so PPR can traverse
        // backwards (discovery) while preserving the directional signal.
        let mut all_edges: Vec<(usize, usize, f64)> = Vec::with_capacity(forward_edges.len() * 2);
        for &(u, v, w) in &forward_edges {
            all_edges.push((u, v, w));
            all_edges.push((v, u, w * 0.3)); // reverse edge at 30% weight
        }

        // Compute total outgoing weight and weighted incoming adjacency.
        let mut out_weight: Vec<f64> = vec![0.0f64; n];
        let mut incoming: Vec<Vec<(usize, f64)>> = vec![Vec::new(); n];
        for &(u, v, w) in &all_edges {
            out_weight[u] += w;
            incoming[v].push((u, w));
        }

        Ok((uids, uid_to_idx, incoming, out_weight))
    }

    /// Run Personalized PageRank seeded from `seed_uids`.
    ///
    /// The personalization vector assigns `1/|seeds|` to each seed node and `0`
    /// to all others.  Convergence is declared when the maximum absolute change
    /// across all nodes falls below `1e-6`.
    ///
    /// When `intent` is `Some`, the damping factor is taken from the intent
    /// (overriding `damping`) and CALLS edges may receive extra weight.
    /// When `intent` is `None`, the caller-provided `damping` is used and
    /// all edges keep their default weight — preserving backward compatibility.
    ///
    /// Returns `(uid, score)` pairs sorted descending, filtered to `score > 1e-4`.
    /// Seed nodes are always included regardless of score.
    pub fn personalized_pagerank(
        &self,
        seed_uids: &[String],
        damping: f64,
        max_iterations: u32,
        scope: &GraphScope,
    ) -> Result<Vec<(String, f64)>, StoreError> {
        self.personalized_pagerank_with_intent(seed_uids, damping, max_iterations, scope, None)
    }

    /// Like [`personalized_pagerank`] but accepts an optional [`QueryIntent`]
    /// that dynamically adjusts the damping factor and edge weights.
    pub fn personalized_pagerank_with_intent(
        &self,
        seed_uids: &[String],
        damping: f64,
        max_iterations: u32,
        scope: &GraphScope,
        intent: Option<QueryIntent>,
    ) -> Result<Vec<(String, f64)>, StoreError> {
        self.personalized_pagerank_with_intent_cancellable(
            seed_uids,
            damping,
            max_iterations,
            scope,
            intent,
            None,
        )
    }

    /// [`Self::personalized_pagerank_with_intent`] that abandons the push loop
    /// when `cancel` trips.
    ///
    /// nw-181: this module had NO cancellation. The daemon has tripped a cancel
    /// flag on client disconnect since 2026-07-02 and traverse/search/db all
    /// poll it, but PPR — the expensive part of brain_context — ran to
    /// completion regardless, leaving the daemon burning 135 seconds of CPU
    /// after every client had been killed.
    pub fn personalized_pagerank_with_intent_cancellable(
        &self,
        seed_uids: &[String],
        damping: f64,
        max_iterations: u32,
        scope: &GraphScope,
        intent: Option<QueryIntent>,
        cancel: Option<&std::sync::atomic::AtomicBool>,
    ) -> Result<Vec<(String, f64)>, StoreError> {
        self.personalized_pagerank_with_floor(
            seed_uids,
            damping,
            max_iterations,
            scope,
            intent,
            cancel,
            PPR_MIN_SCORE,
            PPR_BELOW_FLOOR_KEEP,
        )
        .map(|walk| walk.rows)
    }

    /// [`Self::personalized_pagerank_with_intent_cancellable`] with the
    /// score floor as a parameter: non-seed nodes scoring at or below
    /// `min_score` are left out. nw-113: the context builders ask for a floor
    /// of `0.0` so that, when capped `<module>` owners soaked up the walk's
    /// mass, they can refill their list with real symbols that scored under
    /// [`PPR_MIN_SCORE`]. Under a floor below [`PPR_MIN_SCORE`] only the best
    /// `below_floor_keep` real rows of those (bucketed by
    /// [`below_floor_keep_bucket`]) are returned and cached; the owners and the
    /// real rows past that cut are only counted, on the returned [`FloorWalk`].
    /// The keep is ignored at the standard floor.
    #[allow(clippy::too_many_arguments)]
    pub fn personalized_pagerank_with_floor(
        &self,
        seed_uids: &[String],
        damping: f64,
        max_iterations: u32,
        scope: &GraphScope,
        intent: Option<QueryIntent>,
        cancel: Option<&std::sync::atomic::AtomicBool>,
        min_score: f64,
        below_floor_keep: usize,
    ) -> Result<FloorWalk, StoreError> {
        // Normalised before it keys the cache: walks with different keeps
        // never share an entry, and a standard-floor walk ignores it.
        let below_floor_keep = if min_score < PPR_MIN_SCORE {
            below_floor_keep_bucket(below_floor_keep)
        } else {
            0
        };
        let ensure_active = || -> Result<(), StoreError> {
            Self::check_read_deadline()?;
            if cancel.is_some_and(|flag| flag.load(std::sync::atomic::Ordering::Acquire)) {
                return Err(StoreError::Cancelled(crate::CancelReason::Timeout));
            }
            Ok(())
        };
        let _flight = loop {
            ensure_active()?;
            match self.pagerank_compute_lock.try_lock() {
                Ok(guard) => break guard,
                Err(std::sync::TryLockError::Poisoned(error)) => break error.into_inner(),
                Err(std::sync::TryLockError::WouldBlock) => {
                    std::thread::park_timeout(std::time::Duration::from_millis(2));
                }
            }
        };
        ensure_active()?;
        if self.index_publication_blocks_ranking() {
            self.invalidate_unowned_ranking_caches_locked();
            return Err(StoreError::RankingUnavailable);
        }
        let effective_damping = intent.map_or(damping, |i| i.damping());

        // --- PPR graph cache check -------------------------------------------
        // Read the current generation before locking the cache so we never hold
        // the mutex across the (potentially expensive) DB queries.
        let current_gen = self.graph_generation();
        let s_hash = scope_hash(scope);

        // PPR result cache: compute a key from all inputs that affect the result,
        // including the interaction cache content so that loading new interaction
        // scores correctly bypasses the cache.
        let interaction_scores_for_key = self
            .interaction_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let ppr_cache_key = {
            use std::hash::{Hash, Hasher};
            let mut hasher = std::collections::hash_map::DefaultHasher::new();
            let mut sorted_seeds = seed_uids.to_vec();
            sorted_seeds.sort();
            sorted_seeds.hash(&mut hasher);
            damping.to_bits().hash(&mut hasher);
            min_score.to_bits().hash(&mut hasher);
            below_floor_keep.hash(&mut hasher);
            max_iterations.hash(&mut hasher);
            s_hash.hash(&mut hasher);
            intent.hash(&mut hasher);
            current_gen.hash(&mut hasher);
            // Hash interaction scores so cache is invalidated when they change.
            if let Some(ref scores) = interaction_scores_for_key {
                let mut sorted_scores: Vec<(&String, u64)> =
                    scores.iter().map(|(k, v)| (k, v.to_bits())).collect();
                sorted_scores.sort_by_key(|(k, _)| k.as_str());
                sorted_scores.hash(&mut hasher);
            }
            hasher.finish()
        };

        ensure_active()?;
        {
            let mut cache = self
                .ppr_result_cache
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if let Some(cached) = cache.get(&ppr_cache_key) {
                ensure_active()?;
                let result = cached.clone();
                ensure_active()?;
                return Ok(result);
            }
        }

        // Step 1: check cache (lock, compare key, unlock).
        let cache_hit = {
            let guard = self
                .ppr_graph_cache
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if let Some(cached) = guard.as_ref() {
                cached.generation == current_gen
                    && cached.scope_hash == s_hash
                    && cached.intent == intent
            } else {
                false
            }
        };

        // Step 2: on miss, build the graph (no mutex held during DB I/O).
        if !cache_hit {
            let (uids, uid_to_idx, incoming, out_weight) = self.load_ppr_graph(scope, intent)?;
            ensure_active()?;
            let mut guard = self
                .ppr_graph_cache
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            ensure_active()?;
            *guard = Some(std::sync::Arc::new(PprGraphCached {
                generation: current_gen,
                scope_hash: s_hash,
                intent,
                uids,
                adjacency: AdjacencyData {
                    uid_to_idx,
                    incoming,
                    out_weight,
                },
            }));
        }

        // Step 3: read from cache (guaranteed populated).
        //
        // nw-180: take an Arc handle rather than deep-copying. This path used to
        // clone a corpus-sized HashMap, Vec<String> and edge list on EVERY call
        // -- including cache HITS -- purely to scope the lock, which put a ~2s
        // floor under every brain_context for ~5 KB of output. forward_push_ppr
        // borrows both, so a refcount bump is all that is needed to release the
        // lock before the iterative computation.
        let cached = {
            let guard = self
                .ppr_graph_cache
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            std::sync::Arc::clone(
                guard
                    .as_ref()
                    .expect("ppr_graph_cache must be Some after fill"),
            )
        };

        // Use the interaction scores already read for the cache key above.
        let interaction_scores = interaction_scores_for_key;

        let config = PprConfig {
            damping: effective_damping,
            max_iterations,
            min_score,
            interaction_scores,
            interaction_bias_weight: 0.05,
        };

        let cancelled = || ensure_active().is_err();
        let results = nestweaver_algorithms::ppr::forward_push_ppr_cancellable(
            &cached.uids,
            &cached.adjacency,
            seed_uids,
            &config,
            Some(&cancelled as &dyn Fn() -> bool),
        )
        .ok_or(StoreError::Cancelled(crate::error::CancelReason::Timeout))?;
        let results = bound_below_floor(results, seed_uids, min_score, below_floor_keep);
        let cache_result = results.clone();
        ensure_active()?;

        {
            let mut cache = self
                .ppr_result_cache
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            ensure_active()?;
            cache.put(ppr_cache_key, cache_result);
        }

        ensure_active()?;
        Ok(results)
    }

    /// Return all Symbol nodes that have a pagerank_score set, ordered descending by score.
    ///
    /// Scores are read from the in-memory cache populated by `compute_pagerank`.
    /// If the cache is empty it is computed lazily on first access.
    /// If `limit` is `None`, all symbols are returned.
    /// Fails closed with `Err` during a dirty index publication (see the
    /// module-header contract).
    pub fn symbols_by_pagerank(&self, limit: Option<usize>) -> Result<Vec<Symbol>, StoreError> {
        let _flight = self
            .pagerank_compute_lock
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if self.index_publication_blocks_ranking() {
            self.invalidate_unowned_ranking_caches_locked();
            return Err(StoreError::RankingUnavailable);
        }
        self.ensure_pagerank_loaded_locked()?;
        let scores = self
            .pagerank_cache
            .lock()
            .map_err(|e| StoreError::Query(format!("lock: {e}")))?
            .clone();
        let scores = match scores {
            Some(scores) => scores,
            None => return Ok(Vec::new()),
        };

        // Get all symbols, attach scores from cache, sort descending.
        let conn = self.conn()?;
        let q = format!("MATCH (s:Symbol) RETURN {}", SYMBOL_COLUMNS);
        let result = conn
            .query(&q)
            .map_err(|e| StoreError::Query(e.to_string()))?;

        // Feature F12: when git-activity recency scores are loaded, demote
        // dormant code at read time by multiplying the base pagerank by a
        // clamped per-file recency factor. Files with no score → neutral.
        // The PPR fixpoint is untouched — this is purely a read-time rescale.
        let git_activity = self.git_activity_cache.lock().ok().and_then(|g| g.clone());
        let ga_weight = self.git_activity_weight();

        let mut symbols: Vec<Symbol> = result
            .filter_map(|row| row_to_symbol(&row).ok())
            .filter_map(|mut sym| {
                scores.get(&sym.uid).copied().map(|score| {
                    let effective = match &git_activity {
                        Some(ga) => {
                            // Repo-keyed. `file_path` is REPO-RELATIVE, so the
                            // old flat lookup returned another repo's recency
                            // for any shared name (nw-233).
                            let mult = git_activity_multiplier(
                                ga.get(&sym.repo_uid)
                                    .and_then(|paths| paths.get(&sym.file_path))
                                    .copied(),
                                ga_weight,
                            );
                            score * mult
                        }
                        None => score,
                    };
                    sym.pagerank_score = Some(effective);
                    sym
                })
            })
            .collect();

        symbols.sort_by(|a, b| {
            b.pagerank_score
                .unwrap_or(0.0)
                .partial_cmp(&a.pagerank_score.unwrap_or(0.0))
                .unwrap_or(std::cmp::Ordering::Equal)
        });

        if let Some(lim) = limit {
            symbols.truncate(lim);
        }

        Ok(symbols)
    }

    /// Persist the in-memory PageRank cache to a JSON sidecar file at `path`.
    ///
    /// If the cache is empty (PageRank has not been computed yet), this is a no-op.
    /// A dirty index publication is ALSO a no-op returning `Ok(())`, not an
    /// error: the sidecar may not correspond to the committed graph, so
    /// skipping the write is the correct outcome rather than a failure. This is
    /// the deliberate exception to the rule that every dirty-publication guard
    /// in this module returns `StoreError::RankingUnavailable` — query paths
    /// fail closed, cache I/O silently skips (nw-133).
    /// If the final parent-directory sync fails, the complete new cache may
    /// already be canonical even though crash durability of the rename could
    /// not be confirmed.
    pub fn save_pagerank_cache(&self, path: &std::path::Path) -> Result<(), StoreError> {
        let _flight = self
            .pagerank_compute_lock
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if self.is_index_publication_dirty() {
            self.invalidate_unowned_ranking_caches_locked();
            return Ok(());
        }
        self.save_pagerank_cache_inner(path, self.graph_generation())
    }

    /// Persist the canonical whole-brain ranking after a non-code publication.
    /// Explicit scoped compute/save APIs remain available, but a caller writing
    /// the ordinary brain sidecar must not accidentally re-save a code-only
    /// cache retained by the non-code invalidation optimization.
    pub fn save_canonical_pagerank_cache(&self, path: &std::path::Path) -> Result<(), StoreError> {
        let _flight = self
            .pagerank_compute_lock
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if self.is_index_publication_dirty() {
            self.invalidate_unowned_ranking_caches_locked();
            return Ok(());
        }
        if self
            .pagerank_cache
            .lock()
            .map_err(|e| StoreError::Query(format!("lock: {e}")))?
            .is_none()
        {
            return Ok(());
        }
        let expected = pagerank_algorithm_fingerprint(
            PAGERANK_DAMPING,
            PAGERANK_ITERATIONS,
            &GraphScope::unified(),
        );
        let observed = self
            .pagerank_artifact_fingerprint
            .lock()
            .map_err(|e| StoreError::Query(format!("lock: {e}")))?
            .clone();
        if observed.as_deref() != Some(expected.as_str()) {
            self.compute_pagerank_warm_locked(
                PAGERANK_DAMPING,
                PAGERANK_ITERATIONS,
                &GraphScope::unified(),
                None,
            )?;
        }
        self.save_pagerank_cache_inner(path, self.graph_generation())
    }

    /// Persist the PageRank sidecar while the caller's OWN index publication
    /// is still dirty. [`IndexPublicationLease::save_pagerank`] is the only
    /// caller and token-validates ownership first. The guarded public variant
    /// refuses to persist mid-publication state for outsiders; the owner
    /// persists ranks over the graph it just COMMITTED, which is what lets
    /// the sidecar land before the marker retires.
    ///
    /// Fails closed on an empty cache. Compute and save are separate calls
    /// under `pagerank_compute_lock`. Dirty-read refusals preserve the active
    /// owner's ranks, but an explicit mutation invalidation may still clear
    /// them. A `None` cache here means the owner's fresh ranks were lost
    /// mid-window (the compute itself always
    /// leaves `Some`, even for an empty graph). Persisting nothing and
    /// returning `Ok` would let the marker retire with no sidecar: the exact
    /// clean-but-rankless state the ordering exists to prevent. The error
    /// blocks retirement; the publication stays dirty and recovers next open.
    ///
    /// [`IndexPublicationLease::save_pagerank`]: crate::db::IndexPublicationLease::save_pagerank
    pub(crate) fn save_pagerank_cache_for_publication_owner(
        &self,
        path: &std::path::Path,
        clean_generation: u64,
    ) -> Result<(), StoreError> {
        let _flight = self
            .pagerank_compute_lock
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if self
            .pagerank_cache
            .lock()
            .map_err(|e| StoreError::Query(format!("lock: {e}")))?
            .is_none()
        {
            return Err(StoreError::Query(
                "PageRank cache wiped between the owner's compute and sidecar save; \
                 refusing to publish clean without a persisted sidecar"
                    .into(),
            ));
        }
        self.save_pagerank_cache_inner(path, clean_generation)
    }

    fn save_pagerank_cache_inner(
        &self,
        path: &std::path::Path,
        source_graph_generation: u64,
    ) -> Result<(), StoreError> {
        let cache = self
            .pagerank_cache
            .lock()
            .map_err(|e| StoreError::Query(format!("lock: {e}")))?;
        if let Some(scores) = cache.as_ref() {
            let fingerprint = self
                .pagerank_artifact_fingerprint
                .lock()
                .map_err(|e| StoreError::Query(format!("lock: {e}")))?
                .clone()
                .ok_or_else(|| {
                    StoreError::Query(
                        "PageRank scores have no algorithm fingerprint; recompute before saving"
                            .to_string(),
                    )
                })?;
            let identity = self.publication_identity()?.ok_or_else(|| {
                StoreError::Query(
                    "database has no publication identity; refusing to persist an unbound PageRank artifact"
                        .to_string(),
                )
            })?;
            let envelope = crate::artifact_envelope::ArtifactEnvelope::new(
                crate::artifact_envelope::ArtifactExpectation {
                    artifact_kind: PAGERANK_ARTIFACT_KIND,
                    artifact_schema_version: PAGERANK_ARTIFACT_SCHEMA_VERSION,
                    identity: &identity,
                    producer_version: env!("CARGO_PKG_VERSION"),
                    source_graph_generation,
                    algorithm_fingerprint: &fingerprint,
                },
                scores,
            )?;
            // nw-147: declare the parameters INTO the artifact so a reader can
            // recompute the fingerprint instead of taking the artifact's word.
            let declared = self
                .pagerank_declared_parameters
                .lock()
                .map_err(|e| StoreError::Query(format!("lock: {e}")))?
                .clone();
            // Fail at WRITE time rather than emitting an artifact that every
            // reader refuses. A null-parameter file used to be written happily
            // and only rejected later, at load, far from the cause.
            let declared = declared.ok_or_else(|| {
                StoreError::Query(
                    "refusing to write a PageRank artifact that declares no algorithm parameters"
                        .to_string(),
                )
            })?;
            let envelope = envelope.with_algorithm_parameters(declared);
            let json = serde_json::to_vec_pretty(&envelope)
                .map_err(|e| StoreError::Query(format!("serialize PageRank artifact: {e}")))?;
            crate::durable_sidecar::atomic_replace_file(path, |file| file.write_all(&json))
                .map_err(|e| StoreError::Query(format!("write: {e}")))?;
        }
        Ok(())
    }

    /// Load the PageRank cache from a JSON sidecar file at `path`.
    ///
    /// If the file does not exist, this is a no-op.
    /// A dirty index publication is ALSO a no-op returning `Ok(())`, not an
    /// error: a sidecar written before the in-flight publication may predate
    /// the committed graph, so declining to load it is the correct outcome.
    /// See [`Self::save_pagerank_cache`] for why cache I/O is the deliberate
    /// exception to this module's fail-closed guard contract (nw-133).
    pub fn load_pagerank_cache(&self, path: &std::path::Path) -> Result<(), StoreError> {
        self.load_pagerank_cache_expecting(path, None)
    }

    /// [`Self::load_pagerank_cache`] with an explicit expected algorithm/scope
    /// fingerprint.
    ///
    /// nw-147: the validation used to clone the fingerprint OUT of the envelope
    /// and pass it back in as the expected value, so the equality check in
    /// `ArtifactEnvelope::validate_and_decode` compared the field to itself.
    /// Only the `nestweaver-pagerank-v2:` prefix was ever enforced; the BLAKE3
    /// suffix over (damping, iterations, scope) was taken on trust, and every
    /// other artifact type passes a real constant. A caller that knows which
    /// parameters it wants should pass `Some(expected)` — see
    /// [`pagerank_algorithm_fingerprint`].
    ///
    /// `None` keeps prefix-only checking, for the callers that genuinely cannot
    /// know the parameters. That path still validates publication identity,
    /// producer version and source generation, so a foreign or stale sidecar is
    /// rejected; what it cannot detect is a same-brain, same-generation sidecar
    /// computed with DIFFERENT damping/iterations/scope. Fully closing that
    /// needs the envelope to record the parameters themselves.
    pub fn load_pagerank_cache_expecting(
        &self,
        path: &std::path::Path,
        expected_fingerprint: Option<&str>,
    ) -> Result<(), StoreError> {
        let _flight = self
            .pagerank_compute_lock
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if self.is_index_publication_dirty() {
            self.invalidate_unowned_ranking_caches_locked();
            return Ok(());
        }
        if path.exists() {
            // A replacement load is fail-closed: no previously admitted ranks
            // may survive if the new file proves stale, foreign, incompatible,
            // or corrupt at any later validation stage.
            self.invalidate_ranking_caches_locked();
            let json = std::fs::read(path).map_err(|e| StoreError::Query(format!("read: {e}")))?;
            let envelope: crate::artifact_envelope::ArtifactEnvelope =
                serde_json::from_slice(&json).map_err(|error| {
                    StoreError::Query(format!(
                        "incompatible PageRank sidecar {}: expected a self-describing v2 artifact envelope; run a full reindex ({error})",
                        path.display()
                    ))
                })?;
            if !envelope
                .algorithm_fingerprint
                .starts_with(PAGERANK_ALGORITHM_FINGERPRINT_PREFIX)
            {
                return Err(StoreError::Query(format!(
                    "incompatible PageRank algorithm fingerprint '{}'; run a full reindex",
                    envelope.algorithm_fingerprint
                )));
            }
            let identity = self.publication_identity()?.ok_or_else(|| {
                StoreError::Query(
                    "database has no publication identity; refusing to load an unbound PageRank artifact"
                        .to_string(),
                )
            })?;
            // nw-147: prefer the caller's expected value; fall back to the
            // artifact's own only when the caller could not supply one.
            let fingerprint = match expected_fingerprint {
                Some(expected) => expected.to_string(),
                None => envelope.algorithm_fingerprint.clone(),
            };
            let scores: HashMap<String, f64> = envelope
                .validate_and_decode(crate::artifact_envelope::ArtifactExpectation {
                    artifact_kind: PAGERANK_ARTIFACT_KIND,
                    artifact_schema_version: PAGERANK_ARTIFACT_SCHEMA_VERSION,
                    identity: &identity,
                    producer_version: env!("CARGO_PKG_VERSION"),
                    source_graph_generation: self.graph_generation(),
                    algorithm_fingerprint: &fingerprint,
                })
                .map_err(|error| {
                    StoreError::Query(format!(
                        "{error}; run `nestweaver index --repo <path> --force` to rebuild ranking"
                    ))
                })?;
            *self
                .pagerank_cache
                .lock()
                .map_err(|e| StoreError::Query(format!("lock: {e}")))? = Some(scores);
            *self
                .pagerank_artifact_fingerprint
                .lock()
                .map_err(|e| StoreError::Query(format!("lock: {e}")))? = Some(fingerprint);
            // nw-147: restore the DECLARED parameters too, not just the
            // fingerprint. Without this a load->save round trip re-emitted the
            // artifact with null parameters, which `pagerank_artifact_contract`
            // then refuses — the store would produce a file it cannot read.
            *self
                .pagerank_declared_parameters
                .lock()
                .map_err(|e| StoreError::Query(format!("lock: {e}")))? =
                (!envelope.algorithm_parameters.is_null())
                    .then(|| envelope.algorithm_parameters.clone());
        }
        Ok(())
    }

    /// Return a clone of the in-memory PageRank scores map.
    ///
    /// Returns an empty map if PageRank has not been computed yet or the
    /// cache is not loaded. Used by downstream crates (engine) that need
    /// per-UID score lookups without loading full Symbol objects.
    /// Fails closed with `Err` during a dirty index publication (see the
    /// module-header contract).
    pub fn pagerank_scores(&self) -> Result<HashMap<String, f64>, StoreError> {
        let _flight = self
            .pagerank_compute_lock
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if self.index_publication_blocks_ranking() {
            self.invalidate_unowned_ranking_caches_locked();
            return Err(StoreError::RankingUnavailable);
        }
        self.ensure_pagerank_loaded_locked()?;
        Ok(self
            .pagerank_cache
            .lock()
            .ok()
            .and_then(|guard| guard.clone())
            .unwrap_or_default())
    }

    /// Ensure the in-memory PageRank cache is populated.
    ///
    /// If the cache is already loaded (from a sidecar file or a previous
    /// computation), this is a no-op.  Otherwise it computes PageRank on
    /// demand so callers never see an empty cache after a fresh index.
    /// Fails closed with `Err` during a dirty index publication (see the
    /// module-header contract).
    pub fn ensure_pagerank_loaded(&self) -> Result<(), StoreError> {
        let _flight = self
            .pagerank_compute_lock
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        self.ensure_pagerank_loaded_locked()
    }

    pub(crate) fn ensure_pagerank_loaded_locked(&self) -> Result<(), StoreError> {
        if self.index_publication_blocks_ranking() {
            self.invalidate_unowned_ranking_caches_locked();
            return Err(StoreError::RankingUnavailable);
        }
        let loaded = |cache: &std::sync::Mutex<Option<HashMap<String, f64>>>| {
            cache.lock().map(|c| c.is_some()).unwrap_or(false)
        };
        if loaded(&self.pagerank_cache) {
            return Ok(());
        }
        tracing::info!("PageRank cache empty — computing lazily (single-flight)");
        self.lazy_pagerank_computes
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        // D1: a failure is the caller's to see. Swallowing it returned `Ok`
        // over an empty cache, so every ranked read silently ranked nothing.
        self.compute_pagerank_warm_locked(
            PAGERANK_DAMPING,
            PAGERANK_ITERATIONS,
            &GraphScope::unified(),
            None,
        )
        .inspect_err(|error| tracing::warn!("lazy PageRank computation failed: {error}"))?;
        // D1: persist what was computed, so a restart (or the next publisher
        // that deletes a generation-stale sidecar) does not pay it again. A
        // dirty publication skips the save: the sidecar must not claim a
        // generation the publication has not finished. Persistence failure
        // costs only a future recompute, so it is logged, not returned. A
        // snapshot replica writes no file at all (nw-888); a plain
        // read-only handle on a normal database still persists.
        if !self.is_snapshot_replica()
            && let Some(db_path) = self.db_path()
            && !self.is_index_publication_dirty()
        {
            let mut sidecar = db_path.as_os_str().to_owned();
            sidecar.push(".pagerank.json");
            if let Err(error) = self
                .save_pagerank_cache_inner(std::path::Path::new(&sidecar), self.graph_generation())
            {
                tracing::warn!("could not persist the lazily computed PageRank: {error}");
            }
        }
        Ok(())
    }

    /// How many times a ranked read found the PageRank cache empty and had to
    /// recompute it (D1). Diagnostic and test use only.
    #[doc(hidden)]
    pub fn lazy_pagerank_computations(&self) -> u64 {
        self.lazy_pagerank_computes
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Pre-build the PPR adjacency cache for the unified graph scope.
    ///
    /// Calling this at daemon startup eliminates the ~350ms first-query
    /// latency caused by building the adjacency list from the database on
    /// the first PPR request. The result is stored in `ppr_graph_cache`
    /// and will be reused by subsequent `personalized_pagerank*` calls
    /// until the graph generation changes.
    pub fn warm_ppr_cache(&self) -> Result<(), StoreError> {
        let _flight = self
            .pagerank_compute_lock
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if self.index_publication_blocks_ranking() {
            self.invalidate_unowned_ranking_caches_locked();
            return Err(StoreError::RankingUnavailable);
        }
        let scope = GraphScope::unified();
        self.load_ppr_graph(&scope, None)?;
        Ok(())
    }
}

// ── tests ──────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use nestweaver_schema::{EdgeType, ResolvedEdge, Symbol, SymbolKind, Visibility};

    use super::GraphScope;
    use crate::db::GraphStore;
    use crate::error::StoreError;

    fn make_symbol(uid: &str, name: &str) -> Symbol {
        Symbol {
            uid: uid.to_string(),
            name: name.to_string(),
            kind: SymbolKind::Function,
            repo_uid: "repo-1".to_string(),
            file_path: "src/lib.rs".to_string(),
            start_line: 1,
            end_line: 1,
            signature: format!("fn {name}()"),
            summary: None,
            content_hash: "hash".to_string(),
            embedding: None,
            pagerank_score: None,
            is_entry_point: false,
            entry_point_kind: None,
            visibility: Visibility::Inferred,
            type_info: None,
            framework_hint: None,
            canonical_id: None,
        }
    }

    #[test]
    fn canonical_lazy_and_saved_ranks_match_unified_bridged_graph_after_restart() {
        use nestweaver_schema::{Note, NoteKind};
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("graph.lbug");
        let canonical = dir.path().join("graph.lbug.pagerank.json");
        let explicit = dir.path().join("explicit-code-scope.json");
        let store = GraphStore::create(&db).unwrap();
        for name in ["A", "B", "C"] {
            store.insert_symbol(&make_symbol(name, name)).unwrap();
        }
        for (from, to) in [("A", "B"), ("B", "C")] {
            store.insert_edge(&make_calls_edge(from, to)).unwrap();
        }
        for uid in ["note:1", "note:2", "note:disconnected"] {
            store
                .insert_note(&Note {
                    uid: uid.into(),
                    vault_uid: "vlt:test".into(),
                    file_path: format!("{uid}.md"),
                    title: uid.into(),
                    note_kind: NoteKind::General,
                    word_count: 1,
                    content_hash: "hash".into(),
                    frontmatter: None,
                    frontmatter_raw: None,
                    created_at: None,
                    modified_at: None,
                    pagerank_score: None,
                    embedding: None,
                })
                .unwrap();
        }
        {
            let conn = store.conn().unwrap();
            for note in ["note:1", "note:2"] {
                let mut query = conn.prepare("MATCH (n:Note {uid: $note}), (s:Symbol {uid: $symbol}) CREATE (n)-[:REFERENCES_CODE_NOTE_TO_SYMBOL {confidence: 1.0}]->(s)").unwrap();
                conn.execute(
                    &mut query,
                    vec![
                        ("note", lbug::Value::String(note.into())),
                        ("symbol", lbug::Value::String("A".into())),
                    ],
                )
                .unwrap();
            }
        }
        store
            .compute_pagerank(0.85, 20, &GraphScope::unified())
            .unwrap();
        let expected = store.pagerank_scores().unwrap();
        assert_eq!(expected.len(), 6);
        store
            .compute_pagerank(0.85, 20, &GraphScope::code_only())
            .unwrap();
        let code = store.pagerank_scores().unwrap();
        assert_eq!(code.len(), 3, "explicit scope remains supported");
        assert!(
            ((expected["A"] / expected["B"]) - (code["A"] / code["B"])).abs() > 1e-6,
            "bridges must exercise more than uniform rescaling"
        );
        store.save_pagerank_cache(&explicit).unwrap();
        store.save_canonical_pagerank_cache(&canonical).unwrap();
        let fingerprint = super::pagerank_algorithm_fingerprint(0.85, 20, &GraphScope::unified());
        drop(store);
        let store = GraphStore::open(&db).unwrap();
        store
            .load_pagerank_cache_expecting(&canonical, Some(&fingerprint))
            .unwrap();
        let assert_scores = |actual: std::collections::HashMap<String, f64>| {
            assert_eq!(actual.len(), expected.len());
            for (uid, score) in &expected {
                assert!(
                    (actual[uid] - score).abs() < 1e-9,
                    "{uid}: {actual:?} vs {expected:?}"
                );
            }
        };
        assert_scores(store.pagerank_scores().unwrap());
        store.invalidate_pagerank();
        assert_scores(store.pagerank_scores().unwrap());
        let code_fingerprint =
            super::pagerank_algorithm_fingerprint(0.85, 20, &GraphScope::code_only());
        store
            .load_pagerank_cache_expecting(&explicit, Some(&code_fingerprint))
            .unwrap();
        assert_eq!(
            store.pagerank_scores().unwrap(),
            code,
            "arbitrary explicit artifacts retain their declared scope"
        );
    }

    #[test]
    fn every_supported_pagerank_scope_round_trips_its_declared_fingerprint() {
        for (name, scope) in [
            ("code-only", GraphScope::code_only()),
            ("notes-only", GraphScope::notes_only()),
            ("unified", GraphScope::unified()),
        ] {
            let declared = super::pagerank_declared_parameters(
                super::PAGERANK_DAMPING,
                super::PAGERANK_ITERATIONS,
                &scope,
            );
            assert_eq!(
                super::pagerank_fingerprint_from_declared(&declared),
                Some(super::pagerank_algorithm_fingerprint(
                    super::PAGERANK_DAMPING,
                    super::PAGERANK_ITERATIONS,
                    &scope,
                )),
                "the {name} scope must accept the declaration it produced"
            );
        }
    }

    #[test]
    fn pagerank_presets_cover_every_typed_note_and_project_relationship() {
        let notes = GraphScope::notes_only();
        for relation in crate::read::VAULT_RELATIONS
            .iter()
            .filter(|relation| relation.in_notes_scope)
        {
            assert!(
                notes
                    .edge_queries
                    .iter()
                    .any(|edge| edge.query.contains(&format!(":{}]", relation.rel))),
                "notes PageRank omitted inventory relationship {}",
                relation.rel
            );
        }
        for relationship in ["SUPERSEDES", "DEPENDS_ON", "CAUSED_BY", "RELATES_TO"] {
            assert!(
                crate::read::VAULT_RELATIONS
                    .iter()
                    .any(|relation| relation.rel == relationship && relation.in_notes_scope),
                "typed Note relationship {relationship} is absent from the shared vault inventory"
            );
        }

        let unified = GraphScope::unified();
        for edge_type in nestweaver_schema::ALL_EDGE_TYPES
            .iter()
            .copied()
            .filter(|edge_type| edge_type.rel_table_name().starts_with("PROJECT_"))
        {
            assert!(
                unified
                    .edge_queries
                    .iter()
                    .any(|edge| edge.edge_type == Some(edge_type)),
                "unified PageRank omitted {}",
                edge_type.rel_table_name()
            );
        }
    }

    #[test]
    fn pagerank_declaration_rejects_an_unknown_typed_relationship() {
        let mut declared = super::pagerank_declared_parameters(
            super::PAGERANK_DAMPING,
            super::PAGERANK_ITERATIONS,
            &GraphScope::unified(),
        );
        let typed_edge = declared["edge_queries"]
            .as_array_mut()
            .unwrap()
            .iter_mut()
            .find(|edge| !edge["edge_type"].is_null())
            .expect("unified scope declares typed project edges");
        typed_edge["edge_type"] = serde_json::json!("UNKNOWN_RELATIONSHIP");

        assert_eq!(super::pagerank_fingerprint_from_declared(&declared), None);
    }

    fn make_calls_edge(src: &str, tgt: &str) -> ResolvedEdge {
        ResolvedEdge {
            source_uid: src.to_string(),
            target_uid: tgt.to_string(),
            edge_type: EdgeType::Calls,
            confidence: 1.0,
            link_type: None,
            evidence: Vec::new(),
        }
    }

    fn test_store() -> GraphStore {
        GraphStore::in_memory().unwrap()
    }

    /// Seed a store with enough symbols/edges that a full `compute_pagerank`
    /// takes long enough for concurrent callers to genuinely race (nw-029).
    fn seed_small_store() -> GraphStore {
        let store = test_store();
        let n = 400usize;
        for i in 0..n {
            store
                .insert_symbol(&make_symbol(&format!("S{i}"), &format!("fn_{i}")))
                .unwrap();
        }
        // Each node calls the next three (wrapping) — a dense-enough graph
        // that the 20-iteration power method plus the DB load per compute
        // gives a wide race window.
        for i in 0..n {
            for d in 1..=3usize {
                let tgt = (i + d) % n;
                store
                    .insert_edge(&make_calls_edge(&format!("S{i}"), &format!("S{tgt}")))
                    .unwrap();
            }
        }
        store
    }

    /// D1: the lazy compute kept its result only in memory, so a daemon that
    /// restarted (or a graph-mutation finalize that deleted the sidecar)
    /// paid the full recompute again. It now persists what it computed.
    #[test]
    fn a_lazy_pagerank_compute_persists_its_sidecar() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("graph.lbug");
        let sidecar = dir.path().join("graph.lbug.pagerank.json");
        let store = GraphStore::create(&db).unwrap();
        store.insert_symbol(&make_symbol("A", "alpha")).unwrap();
        store.insert_symbol(&make_symbol("B", "beta")).unwrap();
        store.insert_edge(&make_calls_edge("A", "B")).unwrap();
        assert!(!sidecar.exists());

        let scores = store.pagerank_scores().unwrap();
        assert_eq!(store.lazy_pagerank_computations(), 1);
        assert!(!scores.is_empty());
        assert!(
            sidecar.exists(),
            "the lazy compute must persist its sidecar"
        );

        drop(store);
        let reopened = GraphStore::open(&db).unwrap();
        reopened.load_pagerank_cache(&sidecar).unwrap();
        assert_eq!(reopened.pagerank_scores().unwrap(), scores);
        assert_eq!(
            reopened.lazy_pagerank_computations(),
            0,
            "a reopened store must not recompute"
        );
    }

    #[test]
    fn pagerank_sidecar_binds_identity_generation_algorithm_and_payload() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("graph.lbug");
        let sidecar = dir.path().join("graph.lbug.pagerank.json");
        let store = GraphStore::create(&db).unwrap();
        store.insert_symbol(&make_symbol("A", "alpha")).unwrap();
        store
            .compute_pagerank(0.85, 20, &GraphScope::code_only())
            .unwrap();
        store.save_pagerank_cache(&sidecar).unwrap();

        let envelope: crate::artifact_envelope::ArtifactEnvelope =
            serde_json::from_slice(&std::fs::read(&sidecar).unwrap()).unwrap();
        let identity = store.publication_identity().unwrap().unwrap();
        assert_eq!(envelope.brain_uuid, identity.brain_uuid);
        assert_eq!(envelope.publication_uuid, identity.publication_uuid);
        assert_eq!(envelope.source_graph_generation, store.graph_generation());
        assert_eq!(
            envelope.artifact_schema_version,
            super::PAGERANK_ARTIFACT_SCHEMA_VERSION
        );
        assert!(
            envelope
                .algorithm_fingerprint
                .starts_with(super::PAGERANK_ALGORITHM_FINGERPRINT_PREFIX)
        );
        drop(store);

        let reopened = GraphStore::open(&db).unwrap();
        reopened.load_pagerank_cache(&sidecar).unwrap();
        assert_eq!(reopened.pagerank_scores().unwrap().get("A"), Some(&1.0));
    }

    /// nw-147: the algorithm fingerprint used to be cloned out of the envelope
    /// and passed back in as the EXPECTED value, so the equality check compared
    /// the field to itself and only the version prefix was ever enforced. A
    /// caller that knows its parameters can now supply the real expectation.
    #[test]
    fn pagerank_sidecar_rejects_a_mismatched_algorithm_fingerprint() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("graph.lbug");
        let sidecar = dir.path().join("graph.lbug.pagerank.json");
        let store = GraphStore::create(&db).unwrap();
        store.insert_symbol(&make_symbol("A", "alpha")).unwrap();
        store
            .compute_pagerank(0.85, 20, &GraphScope::code_only())
            .unwrap();
        store.save_pagerank_cache(&sidecar).unwrap();
        drop(store);

        let reopened = GraphStore::open(&db).unwrap();

        // The parameters it was actually computed with: accepted.
        let matching = super::pagerank_algorithm_fingerprint(0.85, 20, &GraphScope::code_only());
        reopened
            .load_pagerank_cache_expecting(&sidecar, Some(&matching))
            .expect("the fingerprint for the computed parameters must be accepted");

        // A DIFFERENT iteration count is a different artifact contract. Same
        // brain, same generation, same payload — only the parameters differ,
        // which is precisely the case the self-comparison could never see.
        let mismatched = super::pagerank_algorithm_fingerprint(0.85, 30, &GraphScope::code_only());
        assert_ne!(
            matching, mismatched,
            "parameters must change the fingerprint"
        );
        let error = reopened
            .load_pagerank_cache_expecting(&sidecar, Some(&mismatched))
            .expect_err("a sidecar computed with other parameters must be rejected");
        assert!(
            error.to_string().contains("fingerprint"),
            "unexpected error: {error}"
        );
    }

    #[test]
    fn pagerank_sidecar_rejects_legacy_foreign_stale_and_corrupt_files() {
        let dir = tempfile::tempdir().unwrap();
        let source_db = dir.path().join("source.lbug");
        let source_sidecar = dir.path().join("source.lbug.pagerank.json");
        let source = GraphStore::create(&source_db).unwrap();
        source.insert_symbol(&make_symbol("A", "alpha")).unwrap();
        source
            .compute_pagerank(0.85, 20, &GraphScope::code_only())
            .unwrap();
        source.save_pagerank_cache(&source_sidecar).unwrap();
        let valid_bytes = std::fs::read(&source_sidecar).unwrap();

        std::fs::write(&source_sidecar, br#"{"legacy":1.0}"#).unwrap();
        let legacy = source.load_pagerank_cache(&source_sidecar).unwrap_err();
        assert!(
            legacy.to_string().contains("run a full reindex"),
            "{legacy}"
        );
        assert!(source.pagerank_cache.lock().unwrap().is_none());

        std::fs::write(&source_sidecar, &valid_bytes).unwrap();
        source.bump_graph_generation();
        let stale = source.load_pagerank_cache(&source_sidecar).unwrap_err();
        assert!(
            stale.to_string().contains("stale artifact generation"),
            "{stale}"
        );
        assert!(source.pagerank_cache.lock().unwrap().is_none());

        let foreign_db = dir.path().join("foreign.lbug");
        let foreign = GraphStore::create(&foreign_db).unwrap();
        let foreign_sidecar = dir.path().join("foreign.lbug.pagerank.json");
        std::fs::write(&foreign_sidecar, &valid_bytes).unwrap();
        let foreign_error = foreign.load_pagerank_cache(&foreign_sidecar).unwrap_err();
        assert!(
            foreign_error
                .to_string()
                .contains("foreign artifact identity"),
            "{foreign_error}"
        );
        assert!(foreign.pagerank_cache.lock().unwrap().is_none());

        let mut corrupt: crate::artifact_envelope::ArtifactEnvelope =
            serde_json::from_slice(&valid_bytes).unwrap();
        corrupt.payload = serde_json::json!({"A": 0.5});
        std::fs::write(
            &foreign_sidecar,
            serde_json::to_vec_pretty(&corrupt).unwrap(),
        )
        .unwrap();
        // Rebind only the identity so checksum validation, rather than the
        // earlier foreign-identity gate, diagnoses the payload mutation.
        let foreign_identity = foreign.publication_identity().unwrap().unwrap();
        corrupt.brain_uuid = foreign_identity.brain_uuid;
        corrupt.publication_uuid = foreign_identity.publication_uuid;
        std::fs::write(
            &foreign_sidecar,
            serde_json::to_vec_pretty(&corrupt).unwrap(),
        )
        .unwrap();
        let corrupt_error = foreign.load_pagerank_cache(&foreign_sidecar).unwrap_err();
        assert!(
            corrupt_error
                .to_string()
                .contains("corrupt artifact payload checksum"),
            "{corrupt_error}"
        );
        assert!(foreign.pagerank_cache.lock().unwrap().is_none());
    }

    #[test]
    fn ensure_pagerank_loaded_is_single_flight() {
        // nw-029: N concurrent callers observing an empty cache must produce
        // exactly ONE compute. compute_pagerank_warm bumps pagerank_generation
        // once per completed compute, so generation is the duplicate counter.
        let store = std::sync::Arc::new(seed_small_store());
        let initial = store.pagerank_generation();
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(8));
        let mut handles = Vec::new();
        for _ in 0..8 {
            let s = store.clone();
            let b = barrier.clone();
            handles.push(std::thread::spawn(move || {
                b.wait();
                s.ensure_pagerank_loaded().unwrap();
            }));
        }
        for h in handles {
            h.join().unwrap();
        }
        assert_eq!(
            store.pagerank_generation(),
            initial + 1,
            "8 concurrent callers must trigger exactly one compute"
        );
    }

    /// Schedule the refused read exactly in the owner's compute-to-save gap.
    /// This tests publication persistence rather than relying on read-load timing.
    fn owner_ranks_survive_refused_access(access: impl FnOnce(&GraphStore)) {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("graph.lbug");
        let store = GraphStore::open_or_create(&db_path).unwrap();
        store.insert_symbol(&make_symbol("A", "before")).unwrap();
        store
            .compute_pagerank(0.85, 20, &GraphScope::code_only())
            .unwrap();
        let marker = store.index_publication_marker_path().unwrap();
        let sidecar = dir.path().join("owner.pagerank.json");
        let publication = store.acquire_index_publication_lease().unwrap();
        store.with_index_publication_rank_barrier(|| {
            std::fs::write(&marker, b"dirty").unwrap();
            publication.reserve_generation().unwrap();
        });
        assert!(store.pagerank_cache.lock().unwrap().is_none());
        store.insert_symbol(&make_symbol("B", "after")).unwrap();
        publication
            .compute_pagerank(0.85, 20, &GraphScope::code_only())
            .unwrap();
        let owned_scores = store.pagerank_cache.lock().unwrap().clone().unwrap();
        assert_eq!(owned_scores.len(), 2);
        assert!(owned_scores.contains_key("A") && owned_scores.contains_key("B"));
        access(&store);
        publication.save_pagerank(&sidecar).unwrap();
        assert!(sidecar.exists());
        assert_eq!(
            store.pagerank_cache.lock().unwrap().as_ref(),
            Some(&owned_scores)
        );
        assert!(store.is_index_publication_dirty());
        store.with_index_publication_rank_barrier(|| {
            publication.publish_clean_generation().unwrap();
            std::fs::remove_file(&marker).unwrap();
            publication.complete_generation().unwrap();
        });
        publication.release().unwrap();
        assert!(
            store.pagerank_cache.lock().unwrap().is_none(),
            "retirement still discards all dirty-window memory caches"
        );
        store
            .load_pagerank_cache_expecting(
                &sidecar,
                Some(&super::pagerank_algorithm_fingerprint(
                    0.85,
                    20,
                    &GraphScope::code_only(),
                )),
            )
            .unwrap();
        assert_eq!(
            store.pagerank_scores().unwrap(),
            owned_scores,
            "the published sidecar must contain the owner-computed current population"
        );
    }

    macro_rules! refused_rank_access_preserves_owner {
        ($name:ident, $access:expr) => {
            #[test]
            fn $name() {
                owner_ranks_survive_refused_access(|store| {
                    assert!(matches!(
                        ($access)(store),
                        Err(StoreError::RankingUnavailable)
                    ));
                });
            }
        };
    }

    refused_rank_access_preserves_owner!(
        owner_save_survives_refused_workspace_ranked_read,
        |s: &GraphStore| s.workspace_symbol_page(Some("repo-1"), None, None, 10)
    );
    refused_rank_access_preserves_owner!(
        owner_save_survives_refused_repo_seed_read,
        |s: &GraphStore| s.repo_symbol_seed_candidates("repo-1", 10)
    );
    refused_rank_access_preserves_owner!(
        owner_save_survives_refused_project_seed_read,
        |s: &GraphStore| s.list_project_symbol_uids_by_pagerank("project", 10, None, None)
    );
    refused_rank_access_preserves_owner!(
        owner_save_survives_refused_rank_scores,
        |s: &GraphStore| s.pagerank_scores()
    );
    refused_rank_access_preserves_owner!(
        owner_save_survives_refused_rank_symbols,
        |s: &GraphStore| s.symbols_by_pagerank(Some(10))
    );
    refused_rank_access_preserves_owner!(
        owner_save_survives_refused_lazy_rank_load,
        |s: &GraphStore| s.ensure_pagerank_loaded()
    );
    refused_rank_access_preserves_owner!(
        owner_save_survives_refused_outsider_compute,
        |s: &GraphStore| s.compute_pagerank(0.85, 20, &GraphScope::code_only())
    );
    refused_rank_access_preserves_owner!(owner_save_survives_refused_ppr, |s: &GraphStore| s
        .personalized_pagerank(&["A".into()], 0.85, 20, &GraphScope::code_only()));
    refused_rank_access_preserves_owner!(owner_save_survives_refused_warm_ppr, |s: &GraphStore| s
        .warm_ppr_cache());

    #[test]
    fn owner_save_survives_dirty_sidecar_io_noops() {
        owner_ranks_survive_refused_access(|store| {
            let sidecar = store
                .db_path
                .as_ref()
                .unwrap()
                .with_extension("outsider.pagerank.json");
            store.save_pagerank_cache(&sidecar).unwrap();
            assert!(
                !sidecar.exists(),
                "outsiders cannot persist dirty-window ranks"
            );
            store.load_pagerank_cache(&sidecar).unwrap();
        });
    }

    #[test]
    fn abandoned_owner_ranks_are_invalidated_by_refused_access() {
        let dir = tempfile::tempdir().unwrap();
        let store = GraphStore::open_or_create(&dir.path().join("graph.lbug")).unwrap();
        store.insert_symbol(&make_symbol("A", "before")).unwrap();
        let owner = store.acquire_index_publication_lease().unwrap();
        store.with_index_publication_rank_barrier(|| {
            std::fs::write(store.index_publication_marker_path().unwrap(), b"dirty").unwrap();
            owner.reserve_generation().unwrap();
        });
        owner
            .compute_pagerank(0.85, 20, &GraphScope::code_only())
            .unwrap();
        assert!(store.pagerank_cache.lock().unwrap().is_some());
        drop(owner);
        assert!(matches!(
            store.pagerank_scores(),
            Err(StoreError::RankingUnavailable)
        ));
        assert!(store.pagerank_cache.lock().unwrap().is_none());
    }

    #[test]
    fn unreserved_lease_does_not_protect_dirty_ranking_cache() {
        let dir = tempfile::tempdir().unwrap();
        let store = GraphStore::open_or_create(&dir.path().join("graph.lbug")).unwrap();
        store.insert_symbol(&make_symbol("A", "before")).unwrap();
        store
            .compute_pagerank(0.85, 20, &GraphScope::code_only())
            .unwrap();
        let snapshot_lease = store.acquire_index_publication_lease().unwrap();
        // A lease without a publication reservation cannot authorize preserving
        // old ranks when a marker appears; it has not established publication.
        std::fs::write(store.index_publication_marker_path().unwrap(), b"dirty").unwrap();
        assert!(store.pagerank_cache.lock().unwrap().is_some());
        assert!(matches!(
            store.pagerank_scores(),
            Err(StoreError::RankingUnavailable)
        ));
        assert!(store.pagerank_cache.lock().unwrap().is_none());
        drop(snapshot_lease);
    }

    #[test]
    fn explicit_invalidation_still_blocks_owner_save() {
        let dir = tempfile::tempdir().unwrap();
        let store = GraphStore::open_or_create(&dir.path().join("graph.lbug")).unwrap();
        store.insert_symbol(&make_symbol("A", "before")).unwrap();
        let owner = store.acquire_index_publication_lease().unwrap();
        store.with_index_publication_rank_barrier(|| {
            std::fs::write(store.index_publication_marker_path().unwrap(), b"dirty").unwrap();
            owner.reserve_generation().unwrap();
        });
        owner
            .compute_pagerank(0.85, 20, &GraphScope::code_only())
            .unwrap();
        assert!(store.pagerank_cache.lock().unwrap().is_some());
        store.invalidate_pagerank();
        let sidecar = dir.path().join("rejected.pagerank.json");
        assert!(
            owner.save_pagerank(&sidecar).is_err(),
            "mutation invalidation must still prevent publication without ranks"
        );
        assert!(!sidecar.exists());
        assert!(store.is_index_publication_dirty());
    }

    #[test]
    fn inherited_base_does_not_authorize_a_new_unreserved_lease() {
        let dir = tempfile::tempdir().unwrap();
        let store = GraphStore::open_or_create(&dir.path().join("graph.lbug")).unwrap();
        store.insert_symbol(&make_symbol("A", "before")).unwrap();
        let old_owner = store.acquire_index_publication_lease().unwrap();
        store.with_index_publication_rank_barrier(|| {
            std::fs::write(store.index_publication_marker_path().unwrap(), b"dirty").unwrap();
            old_owner.reserve_generation().unwrap();
        });
        old_owner
            .compute_pagerank(0.85, 20, &GraphScope::code_only())
            .unwrap();
        assert!(store.pagerank_cache.lock().unwrap().is_some());
        drop(old_owner);
        let unreserved_lease = store.acquire_index_publication_lease().unwrap();
        assert!(
            store
                .index_publication_generation_base
                .lock()
                .unwrap()
                .is_some(),
            "the abandoned generation must still be available for explicit recovery"
        );
        assert!(matches!(
            store.pagerank_scores(),
            Err(StoreError::RankingUnavailable)
        ));
        assert!(
            store.pagerank_cache.lock().unwrap().is_none(),
            "an inherited base cannot protect a different token's stale cache"
        );
        drop(unreserved_lease);
    }

    #[test]
    fn dirty_publication_blocks_pagerank_load_compute_save_and_serving() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("test.lbug");
        let marker_path = std::path::PathBuf::from(format!("{}.index-dirty", db_path.display()));
        let pagerank_path =
            std::path::PathBuf::from(format!("{}.pagerank.json", db_path.display()));
        let store = GraphStore::open_or_create(&db_path).unwrap();
        store.insert_symbol(&make_symbol("A", "fn_a")).unwrap();
        store
            .compute_pagerank(0.85, 20, &GraphScope::code_only())
            .unwrap();
        assert!(store.pagerank_scores().unwrap().contains_key("A"));
        let clean_pagerank_generation = store.pagerank_generation();

        let publication = store.acquire_index_publication_lease().unwrap();
        let dirty_generation = store
            .with_index_publication_rank_barrier(|| -> Result<u64, StoreError> {
                std::fs::write(&marker_path, b"dirty")
                    .map_err(|error| StoreError::Query(error.to_string()))?;
                publication.reserve_generation()
            })
            .unwrap();

        // The module-header contract: every ranking QUERY path fails closed
        // during the window — none may answer with a successful-looking
        // empty result that a caller could mistake for an empty graph.
        assert!(
            matches!(store.pagerank_scores(), Err(StoreError::RankingUnavailable)),
            "dirty publication must not serve ranks computed while clean"
        );
        assert!(
            store.symbols_by_pagerank(None).is_err(),
            "dirty publication must not answer a ranked list query as an empty list"
        );
        assert!(
            store.ensure_pagerank_loaded().is_err(),
            "dirty publication must refuse the lazy load/compute"
        );
        assert!(
            store
                .compute_pagerank(0.85, 20, &GraphScope::code_only())
                .is_err(),
            "explicit PageRank computation must fail closed while dirty"
        );
        assert!(
            store
                .personalized_pagerank(&["A".to_string()], 0.85, 20, &GraphScope::code_only())
                .is_err(),
            "PPR queries must fail closed while dirty"
        );
        assert!(
            store.warm_ppr_cache().is_err(),
            "PPR cache warming must fail closed while dirty"
        );
        assert_eq!(
            store.pagerank_generation(),
            clean_pagerank_generation,
            "dirty lazy access must not compute PageRank"
        );

        // The sidecar pair stays a no-op: refusing to persist or load during
        // the window is not a degraded answer.
        store.save_pagerank_cache(&pagerank_path).unwrap();
        assert!(
            !pagerank_path.exists(),
            "dirty PageRank state must never be persisted"
        );
        store.load_pagerank_cache(&pagerank_path).unwrap();
        assert!(
            store
                .pagerank_cache
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .is_none(),
            "dirty sidecar load must not populate the cache"
        );
        assert_eq!(store.pagerank_generation(), clean_pagerank_generation);

        let clean_generation = publication.clean_generation().unwrap();
        assert!(clean_generation > dirty_generation);
        store
            .with_index_publication_rank_barrier(|| -> Result<(), StoreError> {
                publication.publish_clean_generation()?;
                std::fs::remove_file(&marker_path)
                    .map_err(|error| StoreError::Query(error.to_string()))?;
                publication.complete_generation()?;
                Ok(())
            })
            .unwrap();
        publication.release().unwrap();
        assert!(
            store
                .pagerank_cache
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .is_none(),
            "dirty-window ranks must not survive clean publication"
        );
        assert_eq!(store.pagerank_generation(), clean_pagerank_generation);
        assert!(store.pagerank_scores().unwrap().contains_key("A"));
        assert_eq!(
            store.pagerank_generation(),
            clean_pagerank_generation + 1,
            "the first clean access must perform the only retained recompute"
        );
    }

    /// nw-670 live eval #2: a code-link reconcile publication rewrites only
    /// derived note->code links, chunk by chunk, for minutes during a rules
    /// migration. Ranked reads failed closed for most of it. Like a watcher
    /// batch, a young, held one now lets ranked reads answer (with the
    /// publication disclosure). Counterweight: an unattributed (full index)
    /// publication still fails closed.
    #[test]
    fn a_code_link_reconcile_publication_does_not_block_ranking() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("test.lbug");
        let marker_path = std::path::PathBuf::from(format!("{}.index-dirty", db_path.display()));
        let store = GraphStore::open_or_create(&db_path).unwrap();
        store.insert_symbol(&make_symbol("A", "fn_a")).unwrap();
        let _writer_authority = crate::acquire_db_write_lease(&db_path).unwrap();
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::fs::write(
            &marker_path,
            crate::index_publication::format_marker_payload(
                std::process::id(),
                nanos,
                Some("code link reconciliation"),
            ),
        )
        .unwrap();
        assert!(
            !store.index_publication_blocks_ranking(),
            "a young held code-link publication must not block ranking"
        );
        store
            .pagerank_scores()
            .expect("ranked reads answer through a code-link publication");

        std::fs::write(
            &marker_path,
            crate::index_publication::format_marker_payload(std::process::id(), nanos, None),
        )
        .unwrap();
        assert!(
            store.index_publication_blocks_ranking(),
            "counterweight: a full index publication still fails closed"
        );
    }

    /// nw-475 (Task 5.2, review fix): `compute_pagerank_warm_inner`'s
    /// MID-COMPUTE re-check (after PPR iterates, before scores are cached)
    /// must also honour the watcher-batch exception — not just the ENTRY
    /// gates in `symbols_by_pagerank`/`pagerank_scores`. A pre-warmed cache
    /// (this module's other watcher-batch coverage, and every
    /// `index_on_disk`-style fixture elsewhere) never reaches the
    /// mid-compute check at all, because `ensure_pagerank_loaded_locked`
    /// short-circuits on an already-loaded cache. This test starts with a
    /// COLD cache on purpose, forcing the lazy-compute path all the way
    /// through, so the fresh scores are not thrown away at the finish line.
    #[test]
    fn watcher_batch_publication_serves_a_cold_pagerank_compute_not_only_a_warm_cache() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("test.lbug");
        let marker_path = std::path::PathBuf::from(format!("{}.index-dirty", db_path.display()));
        let store = GraphStore::open_or_create(&db_path).unwrap();
        store.insert_symbol(&make_symbol("A", "fn_a")).unwrap();
        assert!(
            store
                .pagerank_cache
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .is_none(),
            "the cache must start cold for this test to exercise the lazy-compute path"
        );

        let _writer_authority = crate::acquire_db_write_lease(&db_path).unwrap();
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::fs::write(
            &marker_path,
            crate::index_publication::format_marker_payload(
                std::process::id(),
                nanos,
                Some(crate::index_publication::MARKER_REASON_WATCHER_BATCH),
            ),
        )
        .unwrap();

        let scores = store.pagerank_scores().expect(
            "a watcher-batch publication must serve a COLD pagerank compute too, \
             not only an already-warm cache",
        );
        assert!(
            !store.index_publication_blocks_ranking(),
            "a young held watcher batch must not block ranking"
        );

        std::fs::write(
            &marker_path,
            crate::index_publication::format_marker_payload(
                std::process::id(),
                1,
                Some(crate::index_publication::MARKER_REASON_WATCHER_BATCH),
            ),
        )
        .unwrap();
        assert!(
            store.index_publication_blocks_ranking(),
            "an aged-out leftover watcher-batch marker must fail closed even with a held lease"
        );
        assert!(
            scores.contains_key("A"),
            "the lazily computed scores must actually be returned, not discarded \
             by the mid-compute re-check: {scores:?}"
        );
    }

    /// nw-888: the lazy PageRank compute persists `<db>.pagerank.json` unless
    /// the handle is marked as a snapshot replica. A replica answers the ranked
    /// read and creates no file; a plain read-only handle on a normal database
    /// (the direct read route) still persists, as does a read-write one.
    #[test]
    fn lazy_pagerank_skips_the_save_only_on_a_snapshot_replica() {
        let sidecar = |db_path: &std::path::Path| {
            let mut name = db_path.as_os_str().to_owned();
            name.push(".pagerank.json");
            std::path::PathBuf::from(name)
        };
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("test.lbug");
        {
            let store = GraphStore::open_or_create(&db_path).unwrap();
            store.insert_symbol(&make_symbol("A", "fn_a")).unwrap();
        }
        assert!(!sidecar(&db_path).exists(), "precondition: no sidecar yet");

        let replica = GraphStore::open_read_only_without_migration(&db_path)
            .unwrap()
            .into_snapshot_replica();
        assert!(!replica.is_read_write());
        assert!(replica.is_snapshot_replica());
        let scores = replica.pagerank_scores().unwrap();
        assert!(scores.contains_key("A"), "the ranked read must answer");
        assert!(
            !sidecar(&db_path).exists(),
            "a snapshot replica must not persist the lazily computed PageRank"
        );
        drop(replica);

        // Regression control: a plain read-only handle is not a replica.
        let read_only = GraphStore::open_read_only_without_migration(&db_path).unwrap();
        assert!(!read_only.is_read_write());
        assert!(!read_only.is_snapshot_replica());
        let scores = read_only.pagerank_scores().unwrap();
        assert!(scores.contains_key("A"));
        assert!(
            sidecar(&db_path).exists(),
            "a plain read-only handle on a normal database persists the lazy PageRank"
        );
        drop(read_only);
        std::fs::remove_file(sidecar(&db_path)).unwrap();

        let writable = GraphStore::open_or_create(&db_path).unwrap();
        assert!(writable.is_read_write());
        let scores = writable.pagerank_scores().unwrap();
        assert!(scores.contains_key("A"));
        assert!(
            sidecar(&db_path).exists(),
            "control: a read-write store still persists the lazy PageRank"
        );
    }

    /// nw-609 review: the `repo:` context seed's candidate query returns the
    /// repository's top symbols by stored PageRank (ties by UID) and its full
    /// symbol count; another repository's symbols are not counted.
    #[test]
    fn repo_symbol_seed_candidates_ranks_by_pagerank_and_counts_every_member() {
        let store = test_store();
        for i in 0..10u32 {
            let mut symbol = make_symbol(&format!("sym:r:{i}"), &format!("f{i}"));
            symbol.repo_uid = "repo:r".to_string();
            symbol.pagerank_score = Some(f64::from(i));
            store.insert_symbol(&symbol).unwrap();
        }
        let mut other = make_symbol("sym:other", "g");
        other.pagerank_score = Some(1000.0);
        store.insert_symbol(&other).unwrap();
        let (uids, total) = store.repo_symbol_seed_candidates("repo:r", 3).unwrap();
        assert_eq!(uids, ["sym:r:9", "sym:r:8", "sym:r:7"]);
        assert_eq!(total, 10);
    }

    /// nw-609 review: a symbol never ranked (NULL `pagerank_score`) must not
    /// win the top of the cut by sorting first under DESC.
    #[test]
    fn repo_symbol_seed_candidates_ranks_unscored_symbols_last() {
        let store = test_store();
        for (uid, score) in [
            ("sym:r:a", Some(0.5)),
            ("sym:r:b", Some(0.9)),
            ("sym:r:c", None),
            ("sym:r:d", None),
        ] {
            let mut symbol = make_symbol(uid, uid);
            symbol.repo_uid = "repo:r".to_string();
            symbol.pagerank_score = score;
            store.insert_symbol(&symbol).unwrap();
        }
        // `insert_symbol` stores an absent score as 0.0; make these truly NULL.
        let conn = store.conn().unwrap();
        conn.query(
            "MATCH (s:Symbol) WHERE s.uid IN ['sym:r:c', 'sym:r:d'] SET s.pagerank_score = NULL",
        )
        .unwrap();
        drop(conn);
        let (uids, total) = store.repo_symbol_seed_candidates("repo:r", 2).unwrap();
        assert_eq!(uids, ["sym:r:b", "sym:r:a"], "scored symbols first");
        assert_eq!(total, 4);
    }

    /// nw-609 review: the candidate query takes PPR's gate, not the raw
    /// dirty-marker one. A young brain-watcher batch (constant on a live
    /// brain) must not fail a `repo:` seed while every other seed ranks
    /// through it (nw-475 Q7); an aged-out leftover still fails closed.
    #[test]
    fn repo_symbol_seed_candidates_answers_through_a_young_watcher_batch() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("test.lbug");
        let marker_path = std::path::PathBuf::from(format!("{}.index-dirty", db_path.display()));
        let store = GraphStore::open_or_create(&db_path).unwrap();
        let mut symbol = make_symbol("sym:r:a", "a");
        symbol.repo_uid = "repo:r".to_string();
        store.insert_symbol(&symbol).unwrap();
        let _writer_authority = crate::acquire_db_write_lease(&db_path).unwrap();
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::fs::write(
            &marker_path,
            crate::index_publication::format_marker_payload(
                std::process::id(),
                nanos,
                Some(crate::index_publication::MARKER_REASON_WATCHER_BATCH),
            ),
        )
        .unwrap();
        let (uids, _) = store
            .repo_symbol_seed_candidates("repo:r", 5)
            .expect("a young watcher batch must not block a repo: seed");
        assert_eq!(uids, ["sym:r:a"]);

        std::fs::write(
            &marker_path,
            crate::index_publication::format_marker_payload(
                std::process::id(),
                1,
                Some(crate::index_publication::MARKER_REASON_WATCHER_BATCH),
            ),
        )
        .unwrap();
        assert!(matches!(
            store.repo_symbol_seed_candidates("repo:r", 5),
            Err(StoreError::RankingUnavailable)
        ));
    }

    #[test]
    fn invalidate_pagerank_recomputes_after_code_deletion() {
        // nw-055 (P1b): a code-repo deletion changes the SURVIVING nodes' ranks,
        // but the `pagerank_cache` score map is NOT generation-keyed — a rank
        // query after the delete would keep serving scores computed over the
        // PRE-deletion graph. `invalidate_pagerank` drops the cache so the next
        // rank query recomputes over the reduced graph via the nw-029
        // single-flight. RED pre-fix (no invalidate): stale scores still list
        // the removed repo's symbols and no recompute happens.
        let store = test_store();

        // repo-1 survivors: A -> B -> C. repo-2: D, E (deleted below).
        for uid in ["A", "B", "C"] {
            store
                .insert_symbol(&make_symbol(uid, &format!("fn_{uid}")))
                .unwrap();
        }
        for uid in ["D", "E"] {
            let mut s = make_symbol(uid, &format!("fn_{uid}"));
            s.repo_uid = "repo-2".to_string();
            s.file_path = "src/other.rs".to_string();
            store.insert_symbol(&s).unwrap();
        }
        store.insert_edge(&make_calls_edge("A", "B")).unwrap();
        store.insert_edge(&make_calls_edge("B", "C")).unwrap();
        store.insert_edge(&make_calls_edge("D", "C")).unwrap();
        store.insert_edge(&make_calls_edge("E", "C")).unwrap();

        // Warm the cache and capture the pre-deletion state.
        store
            .compute_pagerank(0.85, 20, &GraphScope::code_only())
            .unwrap();
        let gen_before = store.pagerank_generation();
        let scores_before = store.pagerank_scores().unwrap();
        assert!(
            scores_before.contains_key("D") && scores_before.contains_key("E"),
            "repo-2 symbols should be ranked before the deletion"
        );

        // Remove repo-2 from the store, then invalidate the score cache (this
        // mirrors what remove_repo / prune_stale now do in the daemon).
        store.bulk_delete_repo_files_and_symbols("repo-2").unwrap();
        store.invalidate_pagerank();

        // The cache is now empty — the next rank query must recompute.
        assert!(
            store.pagerank_cache.lock().unwrap().is_none(),
            "invalidate_pagerank must clear the in-memory score cache"
        );

        // A rank query triggers the single-flight recompute over the reduced graph.
        let scores_after = store.pagerank_scores().unwrap();
        let gen_after = store.pagerank_generation();

        // Primary assertion: a recompute happened (invalidation fired).
        assert!(
            gen_after > gen_before,
            "rank query after invalidate must recompute PageRank (gen {gen_before} -> {gen_after})"
        );
        // Behavioral assertion: recomputed scores reflect repo-2's absence.
        assert!(
            !scores_after.contains_key("D") && !scores_after.contains_key("E"),
            "recomputed ranks must not include the deleted repo-2 symbols"
        );
        assert!(
            scores_after.contains_key("A")
                && scores_after.contains_key("B")
                && scores_after.contains_key("C"),
            "surviving repo-1 symbols must still be ranked"
        );
    }

    #[test]
    fn scoped_ppr_deadline_expires_while_waiting_for_compute_lock() {
        let store = std::sync::Arc::new(test_store());
        store.insert_symbol(&make_symbol("A", "fn_a")).unwrap();
        let (held_tx, held_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let holder_store = store.clone();
        let holder = std::thread::spawn(move || {
            let _guard = holder_store.pagerank_compute_lock.lock().unwrap();
            held_tx.send(()).unwrap();
            release_rx
                .recv_timeout(std::time::Duration::from_secs(5))
                .unwrap();
        });
        held_rx
            .recv_timeout(std::time::Duration::from_secs(2))
            .unwrap();
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let request_store = store.clone();
        let request = std::thread::spawn(move || {
            let result = request_store.with_read_deadline(
                std::time::Instant::now() + std::time::Duration::from_millis(50),
                || {
                    request_store.personalized_pagerank(
                        &["A".into()],
                        0.85,
                        20,
                        &GraphScope::code_only(),
                    )
                },
            );
            done_tx.send(result).unwrap();
        });
        let result = done_rx.recv_timeout(std::time::Duration::from_secs(1));
        // Always release and join owned threads before asserting the deadline.
        release_tx.send(()).unwrap();
        holder.join().unwrap();
        request.join().unwrap();
        assert!(
            matches!(
                result,
                Ok(Err(StoreError::Cancelled(crate::CancelReason::Timeout)))
            ),
            "deadline must finish before compute lock release: {result:?}"
        );
        assert!(store.ppr_graph_cache.lock().unwrap().is_none());
        assert!(store.ppr_result_cache.lock().unwrap().is_empty());
        let healthy = store
            .personalized_pagerank(&["A".into()], 0.85, 20, &GraphScope::code_only())
            .unwrap();
        assert!(healthy.iter().any(|(uid, _)| uid == "A"));
    }

    #[test]
    fn scoped_ppr_expired_warm_result_cache_refuses_and_restores() {
        let store = test_store();
        store.insert_symbol(&make_symbol("A", "fn_a")).unwrap();
        let seeds = vec!["A".to_owned()];
        let healthy = store
            .personalized_pagerank(&seeds, 0.85, 20, &GraphScope::code_only())
            .unwrap();
        assert!(
            !store.ppr_result_cache.lock().unwrap().is_empty(),
            "fixture must reach warm result cache"
        );
        let expired = store.with_read_deadline(std::time::Instant::now(), || {
            store.personalized_pagerank(&seeds, 0.85, 20, &GraphScope::code_only())
        });
        assert!(
            matches!(
                expired,
                Err(StoreError::Cancelled(crate::CancelReason::Timeout))
            ),
            "expired scope cannot return a warm response"
        );
        assert_eq!(
            store
                .personalized_pagerank(&seeds, 0.85, 20, &GraphScope::code_only())
                .unwrap(),
            healthy
        );
    }

    #[test]
    fn invalidate_pagerank_waits_for_in_flight_lazy_compute() {
        let store = std::sync::Arc::new(test_store());
        let (compute_started_tx, compute_started_rx) = std::sync::mpsc::channel();
        let (release_compute_tx, release_compute_rx) = std::sync::mpsc::channel();

        let computing_store = store.clone();
        let compute = std::thread::spawn(move || {
            let _flight = computing_store.pagerank_compute_lock.lock().unwrap();
            compute_started_tx.send(()).unwrap();
            release_compute_rx.recv().unwrap();
        });
        compute_started_rx.recv().unwrap();

        let (invalidate_started_tx, invalidate_started_rx) = std::sync::mpsc::channel();
        let (invalidate_done_tx, invalidate_done_rx) = std::sync::mpsc::channel();
        let invalidating_store = store.clone();
        let invalidation = std::thread::spawn(move || {
            invalidate_started_tx.send(()).unwrap();
            invalidating_store.invalidate_pagerank();
            invalidate_done_tx.send(()).unwrap();
        });
        invalidate_started_rx.recv().unwrap();

        assert!(
            invalidate_done_rx
                .recv_timeout(std::time::Duration::from_millis(100))
                .is_err(),
            "invalidation must not complete while a lazy PageRank compute can still publish scores"
        );

        release_compute_tx.send(()).unwrap();
        compute.join().unwrap();
        invalidate_done_rx
            .recv_timeout(std::time::Duration::from_secs(1))
            .expect("invalidation should complete after the compute flight is released");
        invalidation.join().unwrap();
    }

    #[test]
    fn compute_pagerank_clears_scores_when_graph_becomes_empty() {
        let store = test_store();
        store.insert_symbol(&make_symbol("A", "fn_a")).unwrap();
        store
            .compute_pagerank(0.85, 20, &GraphScope::code_only())
            .unwrap();
        assert!(store.pagerank_scores().unwrap().contains_key("A"));

        assert_eq!(
            store
                .delete_symbols_in_file("repo-1", "src/lib.rs")
                .unwrap()
                .len(),
            1
        );
        store
            .compute_pagerank(0.85, 20, &GraphScope::code_only())
            .unwrap();

        assert!(
            store.pagerank_scores().unwrap().is_empty(),
            "an empty graph must replace previously cached scores with an empty cache"
        );
    }

    #[test]
    fn pagerank_assigns_nonzero_scores() {
        // Graph: A->B, A->C, B->C  (C has most incoming, should rank highest)
        let store = test_store();
        store.insert_symbol(&make_symbol("A", "fn_a")).unwrap();
        store.insert_symbol(&make_symbol("B", "fn_b")).unwrap();
        store.insert_symbol(&make_symbol("C", "fn_c")).unwrap();

        store.insert_edge(&make_calls_edge("A", "B")).unwrap();
        store.insert_edge(&make_calls_edge("A", "C")).unwrap();
        store.insert_edge(&make_calls_edge("B", "C")).unwrap();

        store
            .compute_pagerank(0.85, 20, &GraphScope::code_only())
            .unwrap();

        // Scores are stored in the cache; read them via symbols_by_pagerank.
        let ranked = store.symbols_by_pagerank(None).unwrap();
        let c = ranked.iter().find(|s| s.uid == "C").unwrap();
        let score = c.pagerank_score.unwrap_or(0.0);
        assert!(
            score > 0.0,
            "C should have a nonzero pagerank score, got {score}"
        );
    }

    /// nw-061, corrected: a 2-node graph scoring 0.5/0.5 is NOT edge-blindness.
    ///
    /// The item reported `{a: 0.5, b: 0.5}` for a single `b -> a` edge and
    /// concluded "the ranking loader's edge queries see no rows". Measured, the
    /// loader returns `incoming=[[(1, 1.0)], [(0, 0.3)]]` with
    /// `out_weight=[0.3, 1.0]` — the forward CALLS edge at 1.0 AND a reverse
    /// edge at 0.3. Both are present.
    ///
    /// PageRank normalises each contribution by the source's total out-weight,
    /// so `a`'s single 0.3 out-edge divided by `out_weight[a]` of 0.3 is 1.0 —
    /// exactly what `b`'s 1.0/1.0 gives. On a TWO-node graph that makes the
    /// system perfectly symmetric, and 0.5/0.5 is the correct fixed point. The
    /// asymmetry only survives when a node's out-weight differs from the weight
    /// of the edge being followed, which needs a third node.
    #[test]
    fn two_node_graph_is_symmetric_after_out_degree_normalisation() {
        let store = test_store();
        store.insert_symbol(&make_symbol("a", "fn_a")).unwrap();
        store.insert_symbol(&make_symbol("b", "fn_b")).unwrap();
        store.insert_edge(&make_calls_edge("b", "a")).unwrap();

        let (uids, _idx, incoming, out_weight) = store
            .load_ppr_graph(&GraphScope::code_only(), None)
            .unwrap();
        assert_eq!(uids.len(), 2);
        assert!(
            incoming.iter().all(|v| !v.is_empty()),
            "both directions must be loaded — an empty side WOULD be the \
             edge-blindness nw-061 suspected: {incoming:?}"
        );
        assert!(
            out_weight.iter().all(|&w| w > 0.0),
            "neither node is dangling once the reverse edge exists: {out_weight:?}"
        );
    }

    /// The real guard against edge-blindness, and the one nw-061 asked for.
    ///
    /// If the ranking loader ever stopped seeing edges, every node would be
    /// dangling, scores would go uniform, and this assertion fails. It needs
    /// three or more nodes precisely because of the two-node symmetry above.
    #[test]
    fn pagerank_is_edge_sensitive_hub_outranks_leaf() {
        let store = test_store();
        for uid in ["hub", "leaf", "x", "y"] {
            store
                .insert_symbol(&make_symbol(uid, &format!("fn_{uid}")))
                .unwrap();
        }
        store.insert_edge(&make_calls_edge("x", "hub")).unwrap();
        store.insert_edge(&make_calls_edge("y", "hub")).unwrap();
        store.insert_edge(&make_calls_edge("leaf", "hub")).unwrap();

        store
            .compute_pagerank(0.85, 20, &GraphScope::code_only())
            .unwrap();
        let ranked = store.symbols_by_pagerank(None).unwrap();
        let score_of = |uid: &str| -> f64 {
            ranked
                .iter()
                .find(|s| s.uid == uid)
                .and_then(|s| s.pagerank_score)
                .unwrap_or(0.0)
        };
        let (hub, leaf) = (score_of("hub"), score_of("leaf"));
        assert!(
            hub > leaf,
            "a node with three inbound calls must outrank one with none; \
             equal scores mean ranking has gone edge-blind (hub={hub:.4} leaf={leaf:.4})"
        );
    }

    #[test]
    fn highly_called_symbol_ranks_higher() {
        // A->C, B->C, D->C — C has three incoming, should rank highest.
        let store = test_store();
        for uid in ["A", "B", "C", "D"] {
            store
                .insert_symbol(&make_symbol(uid, &format!("fn_{uid}")))
                .unwrap();
        }
        store.insert_edge(&make_calls_edge("A", "C")).unwrap();
        store.insert_edge(&make_calls_edge("B", "C")).unwrap();
        store.insert_edge(&make_calls_edge("D", "C")).unwrap();

        store
            .compute_pagerank(0.85, 20, &GraphScope::code_only())
            .unwrap();

        // Scores are stored in the cache; read them via symbols_by_pagerank.
        let ranked = store.symbols_by_pagerank(None).unwrap();
        let score_of = |uid: &str| -> f64 {
            ranked
                .iter()
                .find(|s| s.uid == uid)
                .and_then(|s| s.pagerank_score)
                .unwrap_or(0.0)
        };
        let c_score = score_of("C");
        let a_score = score_of("A");
        let b_score = score_of("B");
        let d_score = score_of("D");

        assert!(
            c_score > a_score && c_score > b_score && c_score > d_score,
            "C ({c_score:.4}) should rank higher than A ({a_score:.4}), B ({b_score:.4}), D ({d_score:.4})"
        );
    }

    #[test]
    fn personalized_pagerank_seeds_rank_highest() {
        // Graph: A->B->C, D->C
        // Seed from A — A should have highest score, B next, C next.
        // D should have a low score because it is not in A's neighbourhood.
        let store = test_store();
        for uid in ["A", "B", "C", "D"] {
            store
                .insert_symbol(&make_symbol(uid, &format!("fn_{uid}")))
                .unwrap();
        }
        store.insert_edge(&make_calls_edge("A", "B")).unwrap();
        store.insert_edge(&make_calls_edge("B", "C")).unwrap();
        store.insert_edge(&make_calls_edge("D", "C")).unwrap();

        let results = store
            .personalized_pagerank(&["A".to_string()], 0.85, 20, &GraphScope::code_only())
            .unwrap();

        let score_of = |uid: &str| -> f64 {
            results
                .iter()
                .find(|(u, _)| u == uid)
                .map(|(_, s)| *s)
                .unwrap_or(0.0)
        };

        let a_score = score_of("A");
        let d_score = score_of("D");

        assert!(
            a_score > d_score,
            "seed A ({a_score:.6}) should rank higher than non-seed D ({d_score:.6})"
        );
        assert!(a_score > 0.0, "A should have a nonzero PPR score");
    }

    #[test]
    fn personalized_pagerank_multiple_seeds() {
        // Graph: A->B->C, D->C
        // Seed from both A and D — both should rank high, C should rank high
        // because it is reachable from both seeds' neighbourhoods.
        let store = test_store();
        for uid in ["A", "B", "C", "D"] {
            store
                .insert_symbol(&make_symbol(uid, &format!("fn_{uid}")))
                .unwrap();
        }
        store.insert_edge(&make_calls_edge("A", "B")).unwrap();
        store.insert_edge(&make_calls_edge("B", "C")).unwrap();
        store.insert_edge(&make_calls_edge("D", "C")).unwrap();

        let results = store
            .personalized_pagerank(
                &["A".to_string(), "D".to_string()],
                0.85,
                20,
                &GraphScope::code_only(),
            )
            .unwrap();

        let score_of = |uid: &str| -> f64 {
            results
                .iter()
                .find(|(u, _)| u == uid)
                .map(|(_, s)| *s)
                .unwrap_or(0.0)
        };

        let a_score = score_of("A");
        let d_score = score_of("D");
        let c_score = score_of("C");
        let b_score = score_of("B");

        // Both seeds must appear with nonzero scores.
        assert!(a_score > 0.0, "seed A should have nonzero PPR score");
        assert!(d_score > 0.0, "seed D should have nonzero PPR score");
        // C is connected to both seeds' neighbourhoods and should outrank isolated nodes.
        assert!(
            c_score > 0.0 || b_score > 0.0,
            "connected nodes B/C should appear in results"
        );
    }

    #[test]
    fn unified_scope_includes_notes_and_symbols() {
        use nestweaver_schema::{Note, NoteKind};

        let store = test_store();
        // Symbols: A, B
        store.insert_symbol(&make_symbol("A", "fn_a")).unwrap();
        store.insert_symbol(&make_symbol("B", "fn_b")).unwrap();
        store.insert_edge(&make_calls_edge("A", "B")).unwrap();

        // Notes: N1, N2 (just two flat nodes — enough to verify PPR can
        // load them via the unified scope without errors).
        for (uid, title) in [("note:n1", "One"), ("note:n2", "Two")] {
            store
                .insert_note(&Note {
                    uid: uid.to_string(),
                    vault_uid: "vlt:test".to_string(),
                    file_path: format!("{title}.md"),
                    title: title.to_string(),
                    note_kind: NoteKind::General,
                    word_count: 1,
                    content_hash: "h".to_string(),
                    frontmatter: None,
                    frontmatter_raw: None,
                    created_at: None,
                    modified_at: None,
                    pagerank_score: None,
                    embedding: None,
                })
                .unwrap();
        }

        // Code-only scope: 2 nodes (Symbol A + B).
        let code = store
            .personalized_pagerank(&["A".to_string()], 0.85, 20, &GraphScope::code_only())
            .unwrap();
        let code_uids: std::collections::HashSet<&str> =
            code.iter().map(|(u, _)| u.as_str()).collect();
        assert!(code_uids.contains("A"));
        assert!(!code_uids.contains("note:n1"));

        // Notes-only scope seeded by a note: should not surface symbols.
        let notes = store
            .personalized_pagerank(
                &["note:n1".to_string()],
                0.85,
                20,
                &GraphScope::notes_only(),
            )
            .unwrap();
        let notes_uids: std::collections::HashSet<&str> =
            notes.iter().map(|(u, _)| u.as_str()).collect();
        assert!(notes_uids.contains("note:n1"));
        assert!(!notes_uids.contains("A"));

        // Unified scope: both kinds visible. Seeding from a symbol still
        // includes the symbol; seeding from a note still includes the note.
        let unified_sym = store
            .personalized_pagerank(&["A".to_string()], 0.85, 20, &GraphScope::unified())
            .unwrap();
        let unified_sym_uids: std::collections::HashSet<&str> =
            unified_sym.iter().map(|(u, _)| u.as_str()).collect();
        assert!(unified_sym_uids.contains("A"));

        // Unified compute_pagerank produces scores across both domains.
        store
            .compute_pagerank(0.85, 20, &GraphScope::unified())
            .unwrap();
        // Both kinds present in the cache.
        let cache = store.pagerank_cache.lock().unwrap();
        let scores = cache.as_ref().unwrap();
        assert!(scores.contains_key("A"));
        assert!(scores.contains_key("note:n1"));
    }

    #[test]
    fn notes_only_scope_ranks_wikilink_hub_higher() {
        // Build a 3-note vault where note B is wikilinked by both A and C
        // (one section in each note linking to B). PPR seeded from A should
        // rank B above C.
        use nestweaver_schema::{Heading, Note, NoteKind, Section};

        let store = test_store();

        // Notes: A, B, C.
        for (uid, title) in [("note:a", "A"), ("note:b", "B"), ("note:c", "C")] {
            store
                .insert_note(&Note {
                    uid: uid.to_string(),
                    vault_uid: "vlt:v".to_string(),
                    file_path: format!("{title}.md"),
                    title: title.to_string(),
                    note_kind: NoteKind::General,
                    word_count: 10,
                    content_hash: "h".to_string(),
                    frontmatter: None,
                    frontmatter_raw: None,
                    created_at: None,
                    modified_at: None,
                    pagerank_score: None,
                    embedding: None,
                })
                .unwrap();
        }

        // One heading per note (level 1).
        for (n, name) in [("note:a", "A"), ("note:b", "B"), ("note:c", "C")] {
            store
                .insert_heading(&Heading {
                    uid: format!("head:{n}"),
                    note_uid: n.to_string(),
                    level: 1,
                    text: name.to_string(),
                    slug: name.to_lowercase(),
                    start_line: 1,
                    end_line: 1,
                    content_hash: "h".to_string(),
                    embedding: None,
                })
                .unwrap();
        }

        // One section per note, attached to its heading.
        for n in ["note:a", "note:b", "note:c"] {
            store
                .insert_section(&Section {
                    uid: format!("sec:{n}"),
                    note_uid: n.to_string(),
                    heading_uid: Some(format!("head:{n}")),
                    start_line: 2,
                    end_line: 5,
                    text_hash: "t".to_string(),
                    text_content: "body".to_string(),
                    word_count: 5,
                    pagerank_score: None,
                })
                .unwrap();
        }

        // Containment edges so notes_only scope picks them up as connected.
        store
            .batch_insert_note_section_edges(&[
                ("note:a", "sec:note:a"),
                ("note:b", "sec:note:b"),
                ("note:c", "sec:note:c"),
            ])
            .unwrap();

        // Wikilinks: A→B and C→B. B is the hub.
        store
            .batch_insert_wikilink_to_note_edges(&[
                ("sec:note:a", "note:b", 1.0, "B", "B"),
                ("sec:note:c", "note:b", 1.0, "B", "B"),
            ])
            .unwrap();

        // Notes-only PPR seeded from A.
        let results = store
            .personalized_pagerank(&["note:a".to_string()], 0.85, 30, &GraphScope::notes_only())
            .unwrap();

        let score = |uid: &str| {
            results
                .iter()
                .find(|(u, _)| u == uid)
                .map(|(_, s)| *s)
                .unwrap_or(0.0)
        };

        // B is reachable from A (one hop: A's section → B via WIKILINK_TO_NOTE,
        // then containment back to B) and is more central than C (which is
        // only reachable via B→C reverse-wikilink path). B should outrank C.
        let b = score("note:b");
        let c = score("note:c");
        assert!(b > 0.0, "B should have a nonzero PPR score");
        assert!(
            b > c,
            "wikilink-hub note B ({b:.6}) should rank higher than peripheral note C ({c:.6})"
        );
    }

    #[test]
    fn unified_scope_returns_both_symbols_and_notes() {
        use nestweaver_schema::{Note, NoteKind};

        let store = test_store();

        // Code side: A calls B.
        store.insert_symbol(&make_symbol("sym:a", "fn_a")).unwrap();
        store.insert_symbol(&make_symbol("sym:b", "fn_b")).unwrap();
        store
            .insert_edge(&make_calls_edge("sym:a", "sym:b"))
            .unwrap();

        // Notes side: two flat notes.
        for (uid, title) in [("note:p", "P"), ("note:q", "Q")] {
            store
                .insert_note(&Note {
                    uid: uid.to_string(),
                    vault_uid: "vlt:v".to_string(),
                    file_path: format!("{title}.md"),
                    title: title.to_string(),
                    note_kind: NoteKind::General,
                    word_count: 1,
                    content_hash: "h".to_string(),
                    frontmatter: None,
                    frontmatter_raw: None,
                    created_at: None,
                    modified_at: None,
                    pagerank_score: None,
                    embedding: None,
                })
                .unwrap();
        }

        // Unified PPR seeded with one symbol AND one note.
        let results = store
            .personalized_pagerank(
                &["sym:a".to_string(), "note:p".to_string()],
                0.85,
                20,
                &GraphScope::unified(),
            )
            .unwrap();

        let uids: std::collections::HashSet<&str> =
            results.iter().map(|(u, _)| u.as_str()).collect();
        assert!(uids.contains("sym:a"), "symbol seed should appear");
        assert!(uids.contains("note:p"), "note seed should appear");

        // Verify the kind mix: results contain at least one sym:* and one note:*.
        let any_sym = uids.iter().any(|u| u.starts_with("sym:"));
        let any_note = uids.iter().any(|u| u.starts_with("note:"));
        assert!(any_sym, "unified PPR should surface at least one Symbol");
        assert!(any_note, "unified PPR should surface at least one Note");
    }

    #[test]
    fn ppr_conserves_score_mass() {
        // A->B, C is isolated. After dangling-node fix, total PPR score
        // should sum to ~1.0 even with dangling nodes present.
        let store = test_store();
        for uid in ["A", "B", "C"] {
            store
                .insert_symbol(&make_symbol(uid, &format!("fn_{uid}")))
                .unwrap();
        }
        store.insert_edge(&make_calls_edge("A", "B")).unwrap();

        let results = store
            .personalized_pagerank(&["A".to_string()], 0.85, 100, &GraphScope::code_only())
            .unwrap();
        let total: f64 = results.iter().map(|(_, s)| s).sum();
        assert!(
            (total - 1.0).abs() < 0.01,
            "PPR scores should sum to ~1.0, got {total:.4}"
        );
    }

    #[test]
    fn compute_pagerank_converges_early() {
        let store = test_store();
        for uid in ["A", "B", "C"] {
            store
                .insert_symbol(&make_symbol(uid, &format!("fn_{uid}")))
                .unwrap();
        }
        store.insert_edge(&make_calls_edge("A", "B")).unwrap();
        store.insert_edge(&make_calls_edge("B", "C")).unwrap();

        // 1000 iterations — should converge well before that.
        store
            .compute_pagerank(0.85, 1000, &GraphScope::code_only())
            .unwrap();
        let ranked = store.symbols_by_pagerank(None).unwrap();
        assert!(!ranked.is_empty());
    }

    #[test]
    fn symbols_by_pagerank_returns_sorted() {
        // Build a small graph, compute pagerank, verify results are descending by score.
        let store = test_store();
        store.insert_symbol(&make_symbol("X", "fn_x")).unwrap();
        store.insert_symbol(&make_symbol("Y", "fn_y")).unwrap();
        store.insert_symbol(&make_symbol("Z", "fn_z")).unwrap();

        // Z has most incoming.
        store.insert_edge(&make_calls_edge("X", "Z")).unwrap();
        store.insert_edge(&make_calls_edge("Y", "Z")).unwrap();

        store
            .compute_pagerank(0.85, 20, &GraphScope::code_only())
            .unwrap();

        let ranked = store.symbols_by_pagerank(None).unwrap();
        assert!(!ranked.is_empty(), "expected at least one ranked symbol");

        let scores: Vec<f64> = ranked
            .iter()
            .map(|s| s.pagerank_score.unwrap_or(0.0))
            .collect();

        for window in scores.windows(2) {
            assert!(
                window[0] >= window[1],
                "scores should be non-increasing: {scores:?}"
            );
        }
    }

    // ── QueryIntent tests ────────────────────────────────────────────────

    #[test]
    fn query_intent_roundtrip_parse() {
        use super::QueryIntent;
        assert_eq!(
            "find-definition".parse::<QueryIntent>().unwrap(),
            QueryIntent::FindDefinition,
        );
        assert_eq!(
            "architecture".parse::<QueryIntent>().unwrap(),
            QueryIntent::UnderstandArchitecture,
        );
        assert_eq!(
            "impact".parse::<QueryIntent>().unwrap(),
            QueryIntent::AnalyzeImpact,
        );
        assert_eq!(
            "general".parse::<QueryIntent>().unwrap(),
            QueryIntent::GeneralContext,
        );
        assert!("nonsense".parse::<QueryIntent>().is_err());
    }

    #[test]
    fn query_intent_damping_values() {
        use super::QueryIntent;
        assert!((QueryIntent::FindDefinition.damping() - 0.5).abs() < f64::EPSILON);
        assert!((QueryIntent::UnderstandArchitecture.damping() - 0.85).abs() < f64::EPSILON);
        assert!((QueryIntent::AnalyzeImpact.damping() - 0.7).abs() < f64::EPSILON);
        assert!((QueryIntent::GeneralContext.damping() - 0.75).abs() < f64::EPSILON);
    }

    #[test]
    fn query_intent_calls_weight_multiplier() {
        use super::QueryIntent;
        assert!((QueryIntent::AnalyzeImpact.calls_weight_multiplier() - 2.0).abs() < f64::EPSILON);
        assert!((QueryIntent::FindDefinition.calls_weight_multiplier() - 1.0).abs() < f64::EPSILON);
    }

    #[test]
    fn ppr_with_intent_none_matches_default() {
        // Running PPR with intent=None and the same damping should produce
        // identical results to the original personalized_pagerank.
        let store = test_store();
        for uid in ["A", "B", "C", "D"] {
            store
                .insert_symbol(&make_symbol(uid, &format!("fn_{uid}")))
                .unwrap();
        }
        store.insert_edge(&make_calls_edge("A", "B")).unwrap();
        store.insert_edge(&make_calls_edge("B", "C")).unwrap();
        store.insert_edge(&make_calls_edge("D", "C")).unwrap();

        let original = store
            .personalized_pagerank(&["A".to_string()], 0.85, 20, &GraphScope::code_only())
            .unwrap();
        let with_none = store
            .personalized_pagerank_with_intent(
                &["A".to_string()],
                0.85,
                20,
                &GraphScope::code_only(),
                None,
            )
            .unwrap();

        assert_eq!(
            original.len(),
            with_none.len(),
            "intent=None should produce same result count"
        );
        for ((uid1, s1), (uid2, s2)) in original.iter().zip(with_none.iter()) {
            assert_eq!(uid1, uid2);
            assert!(
                (s1 - s2).abs() < 1e-10,
                "scores should be identical: {s1} vs {s2}"
            );
        }
    }

    #[test]
    fn ppr_find_definition_focuses_on_seed() {
        // FindDefinition (alpha=0.5, d=0.5) concentrates mass on the seed
        // more than the default (d=0.85). The seed A should have a higher
        // proportion of the total score under FindDefinition.
        use super::QueryIntent;

        let store = test_store();
        for uid in ["A", "B", "C", "D"] {
            store
                .insert_symbol(&make_symbol(uid, &format!("fn_{uid}")))
                .unwrap();
        }
        store.insert_edge(&make_calls_edge("A", "B")).unwrap();
        store.insert_edge(&make_calls_edge("B", "C")).unwrap();
        store.insert_edge(&make_calls_edge("C", "D")).unwrap();

        let default_results = store
            .personalized_pagerank(&["A".to_string()], 0.85, 40, &GraphScope::code_only())
            .unwrap();
        let focused_results = store
            .personalized_pagerank_with_intent(
                &["A".to_string()],
                0.85,
                40,
                &GraphScope::code_only(),
                Some(QueryIntent::FindDefinition),
            )
            .unwrap();

        let score_of = |results: &[(String, f64)], uid: &str| -> f64 {
            results
                .iter()
                .find(|(u, _)| u == uid)
                .map(|(_, s)| *s)
                .unwrap_or(0.0)
        };

        let default_a = score_of(&default_results, "A");
        let focused_a = score_of(&focused_results, "A");

        // Under FindDefinition (d=0.5), seed A retains a larger fraction
        // of score mass than under the default (d=0.85).
        assert!(
            focused_a > default_a,
            "FindDefinition should concentrate more mass on seed A: \
             focused={focused_a:.6} vs default={default_a:.6}"
        );
    }

    #[test]
    fn ppr_analyze_impact_boosts_calls_edges() {
        // AnalyzeImpact doubles CALLS edge weight. In a graph where A calls B
        // and A imports C (both with confidence 1.0), B should receive more
        // relative score under AnalyzeImpact than under the default.
        use super::QueryIntent;

        let store = test_store();
        for uid in ["A", "B", "C"] {
            let mut sym = make_symbol(uid, &format!("fn_{uid}"));
            sym.file_path = format!("src/{uid}.rs");
            store.insert_symbol(&sym).unwrap();
        }
        store.insert_edge(&make_calls_edge("A", "B")).unwrap();
        store
            .insert_edge(&ResolvedEdge {
                source_uid: "A".to_string(),
                target_uid: "C".to_string(),
                edge_type: EdgeType::Imports,
                confidence: 1.0,
                link_type: None,
                evidence: Vec::new(),
            })
            .unwrap();

        let default_results = store
            .personalized_pagerank(&["A".to_string()], 0.85, 40, &GraphScope::code_only())
            .unwrap();
        let impact_results = store
            .personalized_pagerank_with_intent(
                &["A".to_string()],
                0.85,
                40,
                &GraphScope::code_only(),
                Some(QueryIntent::AnalyzeImpact),
            )
            .unwrap();

        let score_of = |results: &[(String, f64)], uid: &str| -> f64 {
            results
                .iter()
                .find(|(u, _)| u == uid)
                .map(|(_, s)| *s)
                .unwrap_or(0.0)
        };

        let default_b = score_of(&default_results, "B");
        let default_c = score_of(&default_results, "C");
        let impact_b = score_of(&impact_results, "B");
        let impact_c = score_of(&impact_results, "C");

        // Under default, CALLS and IMPORTS have equal weight, so B and C
        // should be roughly equal. Under AnalyzeImpact, CALLS weight is
        // 2x, so B should be boosted relative to C.
        let default_ratio = if default_c > 0.0 {
            default_b / default_c
        } else {
            f64::INFINITY
        };
        let impact_ratio = if impact_c > 0.0 {
            impact_b / impact_c
        } else {
            f64::INFINITY
        };

        assert!(
            impact_ratio > default_ratio,
            "AnalyzeImpact should boost CALLS-reachable B relative to IMPORTS-reachable C: \
             impact ratio={impact_ratio:.4} vs default ratio={default_ratio:.4}"
        );
    }

    #[test]
    fn detect_intent_single_seed() {
        use super::detect_intent;

        let store = test_store();
        store.insert_symbol(&make_symbol("A", "fn_a")).unwrap();

        let intent = detect_intent(&store, &["A".to_string()]);
        assert_eq!(
            intent,
            super::QueryIntent::FindDefinition,
            "single seed should detect FindDefinition"
        );
    }

    #[test]
    fn detect_intent_multiple_files() {
        use super::detect_intent;

        let store = test_store();
        let mut sym_a = make_symbol("A", "fn_a");
        sym_a.file_path = "src/a.rs".to_string();
        let mut sym_b = make_symbol("B", "fn_b");
        sym_b.file_path = "src/b.rs".to_string();
        store.insert_symbol(&sym_a).unwrap();
        store.insert_symbol(&sym_b).unwrap();

        let intent = detect_intent(&store, &["A".to_string(), "B".to_string()]);
        assert_eq!(
            intent,
            super::QueryIntent::UnderstandArchitecture,
            "multiple seeds from different files should detect UnderstandArchitecture"
        );
    }

    #[test]
    fn detect_intent_entry_point() {
        use super::detect_intent;

        let store = test_store();
        let mut sym_a = make_symbol("A", "fn_a");
        sym_a.is_entry_point = true;
        store.insert_symbol(&sym_a).unwrap();

        let intent = detect_intent(&store, &["A".to_string()]);
        assert_eq!(
            intent,
            super::QueryIntent::AnalyzeImpact,
            "entry point seed should detect AnalyzeImpact"
        );
    }

    #[test]
    fn detect_intent_same_file_multiple_seeds() {
        use super::detect_intent;

        let store = test_store();
        // Both seeds from the same file, not entry points.
        let sym_a = make_symbol("A", "fn_a");
        let sym_b = make_symbol("B", "fn_b");
        store.insert_symbol(&sym_a).unwrap();
        store.insert_symbol(&sym_b).unwrap();

        let intent = detect_intent(&store, &["A".to_string(), "B".to_string()]);
        assert_eq!(
            intent,
            super::QueryIntent::GeneralContext,
            "multiple seeds from same file should detect GeneralContext"
        );
    }

    #[test]
    fn detect_intent_empty_seeds() {
        use super::detect_intent;

        let store = test_store();
        let intent = detect_intent(&store, &[]);
        assert_eq!(
            intent,
            super::QueryIntent::GeneralContext,
            "empty seeds should default to GeneralContext"
        );
    }

    #[test]
    fn ppr_interaction_bias_boosts_accessed_nodes() {
        // Graph: A->B->C->D
        // Seed from A. Without interaction bias, B ranks highest after A
        // (directly called). With interaction bias on D, D should get a
        // ranking boost compared to the baseline.
        use std::collections::HashMap;

        let store = test_store();
        for uid in ["A", "B", "C", "D"] {
            store
                .insert_symbol(&make_symbol(uid, &format!("fn_{uid}")))
                .unwrap();
        }
        store.insert_edge(&make_calls_edge("A", "B")).unwrap();
        store.insert_edge(&make_calls_edge("B", "C")).unwrap();
        store.insert_edge(&make_calls_edge("C", "D")).unwrap();

        // Baseline: no interaction cache.
        let baseline = store
            .personalized_pagerank(&["A".to_string()], 0.85, 40, &GraphScope::code_only())
            .unwrap();
        let baseline_d = baseline
            .iter()
            .find(|(u, _)| u == "D")
            .map(|(_, s)| *s)
            .unwrap_or(0.0);

        // Load interaction scores that heavily favor D.
        let mut scores = HashMap::new();
        scores.insert("D".to_string(), 10.0);
        store.load_interaction_cache(scores);

        let biased = store
            .personalized_pagerank(&["A".to_string()], 0.85, 40, &GraphScope::code_only())
            .unwrap();
        let biased_d = biased
            .iter()
            .find(|(u, _)| u == "D")
            .map(|(_, s)| *s)
            .unwrap_or(0.0);

        assert!(
            biased_d > baseline_d,
            "interaction bias should boost D: biased={biased_d:.6} vs baseline={baseline_d:.6}"
        );
    }

    #[test]
    fn ppr_empty_interaction_cache_matches_baseline() {
        // When the interaction cache is loaded but empty, PPR should produce
        // identical results to having no cache at all.
        use std::collections::HashMap;

        let store = test_store();
        for uid in ["A", "B", "C"] {
            store
                .insert_symbol(&make_symbol(uid, &format!("fn_{uid}")))
                .unwrap();
        }
        store.insert_edge(&make_calls_edge("A", "B")).unwrap();
        store.insert_edge(&make_calls_edge("B", "C")).unwrap();

        // Baseline with no interaction cache.
        let baseline = store
            .personalized_pagerank(&["A".to_string()], 0.85, 40, &GraphScope::code_only())
            .unwrap();

        // Load an empty interaction cache.
        store.load_interaction_cache(HashMap::new());

        let with_empty = store
            .personalized_pagerank(&["A".to_string()], 0.85, 40, &GraphScope::code_only())
            .unwrap();

        assert_eq!(
            baseline.len(),
            with_empty.len(),
            "empty interaction cache should not change result count"
        );
        for ((uid1, s1), (uid2, s2)) in baseline.iter().zip(with_empty.iter()) {
            assert_eq!(uid1, uid2);
            assert!(
                (s1 - s2).abs() < 1e-10,
                "scores should be identical with empty cache: {uid1}: {s1} vs {s2}"
            );
        }
    }

    /// rc-context-noise (B3): interaction memory must never pull rows from a
    /// component the seed cannot reach.
    #[test]
    fn code_only_ppr_with_interactions_on_other_component_is_unchanged() {
        use std::collections::HashMap;

        let store = test_store();
        for uid in ["A", "B", "C", "X", "Y", "Z"] {
            store
                .insert_symbol(&make_symbol(uid, &format!("fn_{uid}")))
                .unwrap();
        }
        store.insert_edge(&make_calls_edge("A", "B")).unwrap();
        store.insert_edge(&make_calls_edge("B", "C")).unwrap();
        store.insert_edge(&make_calls_edge("X", "Y")).unwrap();
        store.insert_edge(&make_calls_edge("Y", "Z")).unwrap();

        let baseline = store
            .personalized_pagerank(&["A".to_string()], 0.85, 40, &GraphScope::code_only())
            .unwrap();

        let mut scores = HashMap::new();
        for uid in ["X", "Y", "Z"] {
            scores.insert(uid.to_string(), 50.0);
        }
        store.load_interaction_cache(scores);
        let with_interactions = store
            .personalized_pagerank(&["A".to_string()], 0.85, 40, &GraphScope::code_only())
            .unwrap();

        assert_eq!(
            baseline, with_interactions,
            "interactions on an unreachable component changed the rows"
        );
    }

    #[test]
    fn interaction_cache_load_and_clear() {
        use std::collections::HashMap;

        let store = test_store();
        let mut scores = HashMap::new();
        scores.insert("A".to_string(), 1.0);
        store.load_interaction_cache(scores);

        // Verify it's loaded.
        let cache = store.interaction_cache.lock().unwrap();
        assert!(cache.is_some());
        drop(cache);

        // Clear it.
        store.clear_interaction_cache();
        let cache = store.interaction_cache.lock().unwrap();
        assert!(cache.is_none());
    }

    #[test]
    fn ppr_with_intent_conserves_score_mass() {
        // Verify that total PPR score sums to ~1.0 even with intent overrides.
        use super::QueryIntent;

        let store = test_store();
        for uid in ["A", "B", "C"] {
            store
                .insert_symbol(&make_symbol(uid, &format!("fn_{uid}")))
                .unwrap();
        }
        store.insert_edge(&make_calls_edge("A", "B")).unwrap();

        for intent in [
            QueryIntent::FindDefinition,
            QueryIntent::UnderstandArchitecture,
            QueryIntent::AnalyzeImpact,
            QueryIntent::GeneralContext,
            QueryIntent::ProjectContext,
        ] {
            let results = store
                .personalized_pagerank_with_intent(
                    &["A".to_string()],
                    0.85,
                    100,
                    &GraphScope::code_only(),
                    Some(intent),
                )
                .unwrap();
            let total: f64 = results.iter().map(|(_, s)| s).sum();
            assert!(
                (total - 1.0).abs() < 0.01,
                "PPR with intent {:?} should conserve score mass, got {total:.4}",
                intent
            );
        }
    }

    /// Verify that PPR with `ProjectContext` intent ranks project-member notes
    /// above high-in-degree unrelated notes.
    ///
    /// Setup:
    /// - Project "P" with two member notes (low wikilink in-degree).
    /// - Two unrelated notes with many inbound wikilinks (high in-degree).
    /// - PPR seeded from the Project node.
    ///
    /// Without the 5x PROJECT_INCLUDES_* boost the unrelated notes would
    /// dominate the ranking via their superior in-degree. With the boost,
    /// the project's own notes must rank higher.
    #[test]
    fn project_context_intent_ranks_project_members_higher() {
        use nestweaver_schema::{Note, NoteKind, Project, Section, Vault};

        use super::QueryIntent;

        let store = test_store();

        // -- Vault
        let vault = Vault {
            uid: "vlt:test".to_string(),
            name: "TestVault".to_string(),
            root_path: "/tmp/vault".to_string(),
            instance_id: "inst-1".to_string(),
        };
        store.insert_vault(&vault).unwrap();

        // -- Project
        let project = Project {
            uid: "proj:test:P".to_string(),
            name: "ProjectP".to_string(),
            summary: None,
            instance_id: "inst-1".to_string(),
        };
        store.upsert_project(&project).unwrap();

        // -- Project member notes (low in-degree: no wikilinks pointing at them)
        let member_note_a = Note {
            uid: "note:member_a".to_string(),
            vault_uid: "vlt:test".to_string(),
            file_path: "projects/member_a.md".to_string(),
            title: "Member A".to_string(),
            note_kind: NoteKind::General,
            word_count: 50,
            content_hash: "ha".to_string(),
            frontmatter: None,
            frontmatter_raw: None,
            created_at: None,
            modified_at: None,
            pagerank_score: None,
            embedding: None,
        };
        let member_note_b = Note {
            uid: "note:member_b".to_string(),
            vault_uid: "vlt:test".to_string(),
            file_path: "projects/member_b.md".to_string(),
            title: "Member B".to_string(),
            note_kind: NoteKind::General,
            word_count: 50,
            content_hash: "hb".to_string(),
            frontmatter: None,
            frontmatter_raw: None,
            created_at: None,
            modified_at: None,
            pagerank_score: None,
            embedding: None,
        };
        store.upsert_note(&member_note_a).unwrap();
        store.upsert_note(&member_note_b).unwrap();

        // -- Unrelated notes (will have high in-degree from many wikilinks)
        let popular_note_x = Note {
            uid: "note:popular_x".to_string(),
            vault_uid: "vlt:test".to_string(),
            file_path: "general/popular_x.md".to_string(),
            title: "Popular X".to_string(),
            note_kind: NoteKind::General,
            word_count: 200,
            content_hash: "hx".to_string(),
            frontmatter: None,
            frontmatter_raw: None,
            created_at: None,
            modified_at: None,
            pagerank_score: None,
            embedding: None,
        };
        let popular_note_y = Note {
            uid: "note:popular_y".to_string(),
            vault_uid: "vlt:test".to_string(),
            file_path: "general/popular_y.md".to_string(),
            title: "Popular Y".to_string(),
            note_kind: NoteKind::General,
            word_count: 200,
            content_hash: "hy".to_string(),
            frontmatter: None,
            frontmatter_raw: None,
            created_at: None,
            modified_at: None,
            pagerank_score: None,
            embedding: None,
        };
        store.upsert_note(&popular_note_x).unwrap();
        store.upsert_note(&popular_note_y).unwrap();

        // -- Create several "filler" notes that all wikilink to popular_x and
        //    popular_y, giving them high in-degree.
        for i in 0..8 {
            let filler_uid = format!("note:filler_{i}");
            let sec_uid = format!("sec:filler_{i}:body");
            let filler = Note {
                uid: filler_uid.clone(),
                vault_uid: "vlt:test".to_string(),
                file_path: format!("fillers/filler_{i}.md"),
                title: format!("Filler {i}"),
                note_kind: NoteKind::General,
                word_count: 30,
                content_hash: format!("hf{i}"),
                frontmatter: None,
                frontmatter_raw: None,
                created_at: None,
                modified_at: None,
                pagerank_score: None,
                embedding: None,
            };
            store.upsert_note(&filler).unwrap();

            let section = Section {
                uid: sec_uid.clone(),
                note_uid: filler_uid.clone(),
                heading_uid: None,
                start_line: 1,
                end_line: 5,
                text_hash: format!("th{i}"),
                text_content: "see [[Popular X]] and [[Popular Y]]".to_string(),
                word_count: 6,
                pagerank_score: None,
            };
            store.insert_section(&section).unwrap();
            store
                .batch_insert_note_section_edges(&[(&filler_uid, &sec_uid)])
                .unwrap();

            // Wikilink from filler section -> popular_x and popular_y
            store
                .batch_insert_wikilink_to_note_edges(&[
                    (&sec_uid, "note:popular_x", 1.0, "Popular X", "Popular X"),
                    (&sec_uid, "note:popular_y", 1.0, "Popular Y", "Popular Y"),
                ])
                .unwrap();
        }

        // -- Link project to its member notes
        store
            .batch_insert_project_note_edges(&[
                ("proj:test:P", "note:member_a"),
                ("proj:test:P", "note:member_b"),
            ])
            .unwrap();

        // -- PPR from project node with ProjectContext intent
        let project_results = store
            .personalized_pagerank_with_intent(
                &["proj:test:P".to_string()],
                0.85,
                100,
                &GraphScope::unified(),
                Some(QueryIntent::ProjectContext),
            )
            .unwrap();

        // Find scores for member notes vs popular notes.
        let score_of = |uid: &str| -> f64 {
            project_results
                .iter()
                .find(|(u, _)| u == uid)
                .map(|(_, s)| *s)
                .unwrap_or(0.0)
        };

        let member_a_score = score_of("note:member_a");
        let member_b_score = score_of("note:member_b");
        let popular_x_score = score_of("note:popular_x");
        let popular_y_score = score_of("note:popular_y");

        // With the 5x PROJECT_INCLUDES_* boost, project member notes should
        // rank above the popular unrelated notes.
        assert!(
            member_a_score > popular_x_score,
            "Project member A ({member_a_score:.6}) should rank above popular X ({popular_x_score:.6})"
        );
        assert!(
            member_b_score > popular_y_score,
            "Project member B ({member_b_score:.6}) should rank above popular Y ({popular_y_score:.6})"
        );

        // -- Verify the boost has a material effect: with GeneralContext the
        //    member-to-popular score ratio should be worse (popular notes
        //    benefit more from their in-degree without the project edge boost).
        let general_results = store
            .personalized_pagerank_with_intent(
                &["proj:test:P".to_string()],
                0.85,
                100,
                &GraphScope::unified(),
                Some(QueryIntent::GeneralContext),
            )
            .unwrap();

        let general_score_of = |uid: &str| -> f64 {
            general_results
                .iter()
                .find(|(u, _)| u == uid)
                .map(|(_, s)| *s)
                .unwrap_or(0.0)
        };

        let gen_popular_x = general_score_of("note:popular_x");
        let gen_member_a = general_score_of("note:member_a");

        // The ratio member/popular should be better with ProjectContext than
        // with GeneralContext. Use safe division for the general case (popular
        // might be zero if unreachable).
        let project_ratio = if popular_x_score > 0.0 {
            member_a_score / popular_x_score
        } else {
            f64::INFINITY
        };
        let general_ratio = if gen_popular_x > 0.0 {
            gen_member_a / gen_popular_x
        } else {
            // If popular notes are unreachable in both intents, the boost still
            // did its job (member notes are on top regardless).
            f64::INFINITY
        };
        assert!(
            project_ratio >= general_ratio,
            "ProjectContext member/popular ratio ({project_ratio:.4}) should be >= \
             GeneralContext ratio ({general_ratio:.4})"
        );
    }

    // ── PPR graph cache ──────────────────────────────────────────────────

    #[test]
    fn ppr_graph_cache_hit_produces_identical_results() {
        // Running PPR twice with the same scope + intent must produce byte-for-byte
        // identical results; the second call should hit the cache.
        let store = test_store();
        for uid in ["A", "B", "C", "D"] {
            store
                .insert_symbol(&make_symbol(uid, &format!("fn_{uid}")))
                .unwrap();
        }
        store.insert_edge(&make_calls_edge("A", "B")).unwrap();
        store.insert_edge(&make_calls_edge("B", "C")).unwrap();
        store.insert_edge(&make_calls_edge("D", "C")).unwrap();

        let first = store
            .personalized_pagerank(&["A".to_string()], 0.85, 20, &GraphScope::code_only())
            .unwrap();
        let second = store
            .personalized_pagerank(&["A".to_string()], 0.85, 20, &GraphScope::code_only())
            .unwrap();

        assert_eq!(
            first.len(),
            second.len(),
            "cached PPR must produce the same number of results"
        );
        for ((uid1, s1), (uid2, s2)) in first.iter().zip(second.iter()) {
            assert_eq!(uid1, uid2, "cached PPR must return same UIDs in same order");
            assert!(
                (s1 - s2).abs() < 1e-15,
                "cached PPR scores must be identical: {uid1}: {s1} vs {s2}"
            );
        }
    }

    #[test]
    fn ppr_graph_cache_invalidates_on_scope_change() {
        // Different scopes must not share the same cache entry.
        let store = test_store();
        for uid in ["A", "B"] {
            store
                .insert_symbol(&make_symbol(uid, &format!("fn_{uid}")))
                .unwrap();
        }
        store.insert_edge(&make_calls_edge("A", "B")).unwrap();

        // First call with code_only populates the cache.
        let code_results = store
            .personalized_pagerank(&["A".to_string()], 0.85, 20, &GraphScope::code_only())
            .unwrap();

        // Second call with unified uses a different scope — must not return the
        // code_only cached graph (unified has more node types).
        let unified_results = store
            .personalized_pagerank(&["A".to_string()], 0.85, 20, &GraphScope::unified())
            .unwrap();

        // Both should contain A (the seed), but they used different graphs.
        assert!(
            code_results.iter().any(|(u, _)| u == "A"),
            "code_only results must include seed A"
        );
        assert!(
            unified_results.iter().any(|(u, _)| u == "A"),
            "unified results must include seed A"
        );
    }

    // ── Feature F12: git-activity rank-read multiplier ───────────────────

    #[test]
    fn git_activity_multiplier_neutral_when_no_score() {
        use super::git_activity_multiplier;
        let m = git_activity_multiplier(None, super::DEFAULT_GIT_ACTIVITY_WEIGHT);
        assert!((m - 1.0).abs() < f64::EPSILON, "absent score → neutral 1.0");
    }

    #[test]
    fn git_activity_multiplier_within_clamp() {
        use super::{GIT_ACTIVITY_MULT_MAX, GIT_ACTIVITY_MULT_MIN, git_activity_multiplier};
        let w = super::DEFAULT_GIT_ACTIVITY_WEIGHT;
        assert!((git_activity_multiplier(Some(0.5), w) - 1.0).abs() < 1e-9);
        assert!((git_activity_multiplier(Some(1.0), w) - 1.6).abs() < 1e-9);
        assert!((git_activity_multiplier(Some(0.0), w) - 0.4).abs() < 1e-9);
        for i in 0..=100 {
            let s = i as f64 / 100.0;
            let m = git_activity_multiplier(Some(s), 5.0);
            assert!((GIT_ACTIVITY_MULT_MIN..=GIT_ACTIVITY_MULT_MAX).contains(&m));
        }
    }

    /// nw-233's read half: `file_path` is REPO-RELATIVE, so a flat lookup
    /// returned another repo's recency for any shared name. A score filed under
    /// a DIFFERENT repo must not reach these symbols at all.
    #[test]
    fn a_score_filed_under_another_repo_does_not_reach_this_ones_symbols() {
        let store = test_store();
        let mut sym = make_symbol("F", "shared_name");
        sym.file_path = "src/main.rs".to_string();
        store.insert_symbol(&sym).unwrap();
        store
            .compute_pagerank(0.85, 30, &crate::GraphScope::code_only())
            .unwrap();

        let baseline = store
            .symbols_by_pagerank(None)
            .unwrap()
            .into_iter()
            .find(|s| s.uid == "F")
            .unwrap()
            .pagerank_score
            .unwrap();

        // Same relative path, WRONG repo — the classic collision.
        let mut paths = std::collections::HashMap::new();
        paths.insert("src/main.rs".to_string(), 0.95);
        let mut ga = std::collections::HashMap::new();
        ga.insert("repo-SOMEONE-ELSE".to_string(), paths);
        store.load_git_activity_cache(ga);

        let after = store
            .symbols_by_pagerank(None)
            .unwrap()
            .into_iter()
            .find(|s| s.uid == "F")
            .unwrap()
            .pagerank_score
            .unwrap();

        assert!(
            (after - baseline).abs() < 1e-9,
            "another repo's src/main.rs must not change this repo's ranking \
             ({baseline} -> {after})"
        );
    }

    #[test]
    fn git_activity_demotes_stale_file_at_read_time() {
        // Two symbols with identical structural position but different files.
        // Both get the same base pagerank; loading git-activity scores that
        // mark `fresh.rs` live (0.95) and `stale.rs` dormant (0.05) should
        // make the fresh symbol outrank the stale one at read time, without
        // touching the PPR fixpoint.
        let store = test_store();
        let mut fresh = make_symbol("F", "shared_name");
        fresh.file_path = "src/fresh.rs".to_string();
        let mut stale = make_symbol("S", "shared_name");
        stale.file_path = "src/stale.rs".to_string();
        store.insert_symbol(&fresh).unwrap();
        store.insert_symbol(&stale).unwrap();
        // Symmetric edges so PPR gives both the same base score.
        store.insert_edge(&make_calls_edge("F", "S")).unwrap();
        store.insert_edge(&make_calls_edge("S", "F")).unwrap();

        store
            .compute_pagerank(0.85, 30, &GraphScope::code_only())
            .unwrap();

        // Baseline (no git-activity loaded): scores should be ~equal.
        let baseline = store.symbols_by_pagerank(None).unwrap();
        let base_f = baseline.iter().find(|s| s.uid == "F").unwrap();
        let base_s = baseline.iter().find(|s| s.uid == "S").unwrap();
        assert!(
            (base_f.pagerank_score.unwrap() - base_s.pagerank_score.unwrap()).abs() < 1e-9,
            "symmetric graph → equal base pagerank"
        );

        // Load recency scores and re-read.
        // Repo-keyed (nw-233). `make_symbol` files everything under "repo-1".
        let mut paths = std::collections::HashMap::new();
        paths.insert("src/fresh.rs".to_string(), 0.95);
        paths.insert("src/stale.rs".to_string(), 0.05);
        let mut ga = std::collections::HashMap::new();
        ga.insert("repo-1".to_string(), paths);
        store.load_git_activity_cache(ga);

        let ranked = store.symbols_by_pagerank(None).unwrap();
        let f = ranked.iter().find(|s| s.uid == "F").unwrap();
        let s = ranked.iter().find(|s| s.uid == "S").unwrap();
        assert!(
            f.pagerank_score.unwrap() > s.pagerank_score.unwrap(),
            "actively-developed fresh.rs ({:.6}) should outrank dormant stale.rs ({:.6})",
            f.pagerank_score.unwrap(),
            s.pagerank_score.unwrap()
        );
        // Results stay sorted descending.
        assert_eq!(ranked[0].uid, "F");
    }

    #[test]
    fn git_activity_neutral_for_files_without_score() {
        // A symbol whose file has no recency score must keep its base pagerank
        // (multiplier 1.0) even when the cache is loaded for other files.
        let store = test_store();
        let mut a = make_symbol("A", "fn_a");
        a.file_path = "src/scored.rs".to_string();
        let mut b = make_symbol("B", "fn_b");
        b.file_path = "src/unscored.rs".to_string();
        store.insert_symbol(&a).unwrap();
        store.insert_symbol(&b).unwrap();
        store.insert_edge(&make_calls_edge("A", "B")).unwrap();
        store.insert_edge(&make_calls_edge("B", "A")).unwrap();
        store
            .compute_pagerank(0.85, 30, &GraphScope::code_only())
            .unwrap();

        let base_b = store
            .symbols_by_pagerank(None)
            .unwrap()
            .into_iter()
            .find(|s| s.uid == "B")
            .unwrap()
            .pagerank_score
            .unwrap();

        let mut paths = std::collections::HashMap::new();
        paths.insert("src/scored.rs".to_string(), 0.9); // only A's file
        let mut ga = std::collections::HashMap::new();
        ga.insert("repo-1".to_string(), paths);
        store.load_git_activity_cache(ga);

        let after_b = store
            .symbols_by_pagerank(None)
            .unwrap()
            .into_iter()
            .find(|s| s.uid == "B")
            .unwrap()
            .pagerank_score
            .unwrap();
        assert!(
            (base_b - after_b).abs() < 1e-9,
            "unscored file should keep base pagerank (neutral): {base_b} vs {after_b}"
        );
    }

    /// nw-113 final review I2: a floor-0 walk keeps every node that clears
    /// `PPR_MIN_SCORE` but only the best `PPR_BELOW_FLOOR_KEEP` of the rest,
    /// both in what it returns and in what the result cache holds, so a
    /// daemon answering many context calls does not cache whole-graph walks.
    #[test]
    fn floor_zero_walk_bounds_below_floor_rows_returned_and_cached() {
        let store = test_store();
        let leaves = super::PPR_BELOW_FLOOR_KEEP + 4_000;
        let mut symbols = vec![make_symbol("HUB", "hub")];
        symbols.extend((0..leaves).map(|i| make_symbol(&format!("L{i}"), &format!("leaf_{i}"))));
        store.batch_insert_symbols(&symbols).unwrap();
        let edges: Vec<_> = (0..leaves)
            .map(|i| make_calls_edge("HUB", &format!("L{i}")))
            .collect();
        store.batch_insert_edges(&edges).unwrap();
        let seeds = vec!["HUB".to_owned()];
        let walk = store
            .personalized_pagerank_with_floor(
                &seeds,
                0.85,
                20,
                &GraphScope::code_only(),
                None,
                None,
                0.0,
                super::PPR_BELOW_FLOOR_KEEP,
            )
            .unwrap();
        let below = |rows: &[(String, f64)]| {
            rows.iter()
                .filter(|(uid, score)| uid != "HUB" && *score <= super::PPR_MIN_SCORE)
                .count()
        };
        assert_eq!(
            below(&walk.rows),
            super::PPR_BELOW_FLOOR_KEEP,
            "{}",
            walk.rows.len()
        );
        assert_eq!(walk.rows_cut, 4_000);
        assert!(walk.rows.windows(2).all(|w| w[0].1 >= w[1].1), "best first");
        let cache = store.ppr_result_cache.lock().unwrap();
        let cached_max = cache.iter().map(|(_, walk)| walk.rows.len()).max().unwrap();
        assert!(
            cached_max <= 1 + super::PPR_BELOW_FLOOR_KEEP,
            "cached {cached_max} rows"
        );
    }

    /// nw-113 R1: on a hub that thousands of files call at top level, the
    /// `<module>` owners tie with the real callers under the floor. They must
    /// not use up the below-floor keep: the walk keeps the best
    /// `PPR_BELOW_FLOOR_KEEP` real rows and only counts the owners.
    #[test]
    fn floor_zero_walk_keeps_real_rows_when_owners_crowd_the_floor() {
        let store = test_store();
        let per_kind = 2_500;
        let hub = "HUB";
        let owner = |i: usize| {
            nestweaver_schema::uid::symbol_uid(
                "repo:t:1",
                &format!("src/f{i}.js"),
                nestweaver_schema::MODULE_OWNER_NAME,
                1,
            )
        };
        let real = |i: usize| format!("R{i}");
        let mut symbols = vec![make_symbol(hub, "hub")];
        for i in 0..per_kind {
            symbols.push(make_symbol(&owner(i), "<module>"));
            symbols.push(make_symbol(&real(i), &format!("real_{i}")));
        }
        store.batch_insert_symbols(&symbols).unwrap();
        // Owners are reached a little more strongly, so a cut that does not
        // tell them apart fills the whole budget with owners.
        let mut edges = Vec::new();
        for i in 0..per_kind {
            edges.push(make_calls_edge(hub, &owner(i)));
            let mut edge = make_calls_edge(hub, &real(i));
            edge.confidence = 0.9;
            edges.push(edge);
        }
        store.batch_insert_edges(&edges).unwrap();
        let walk = store
            .personalized_pagerank_with_floor(
                &[hub.to_owned()],
                0.85,
                20,
                &GraphScope::code_only(),
                None,
                None,
                0.0,
                super::PPR_BELOW_FLOOR_KEEP,
            )
            .unwrap();
        let rows = &walk.rows;
        let real_below = rows
            .iter()
            .filter(|(uid, score)| uid.starts_with('R') && *score <= super::PPR_MIN_SCORE)
            .count();
        assert_eq!(real_below, super::PPR_BELOW_FLOOR_KEEP, "{}", rows.len());
        assert!(
            !rows
                .iter()
                .any(|(uid, _)| nestweaver_schema::uid::is_module_owner_uid(uid)),
            "below-floor owners are counted, not kept"
        );
        assert_eq!(walk.owners_below_floor, per_kind);
        assert_eq!(walk.rows_cut, per_kind - super::PPR_BELOW_FLOOR_KEEP);
        let cache = store.ppr_result_cache.lock().unwrap();
        let cached_max = cache.iter().map(|(_, walk)| walk.rows.len()).max().unwrap();
        assert!(
            cached_max <= 1 + super::PPR_BELOW_FLOOR_KEEP,
            "cached {cached_max} rows"
        );
    }

    /// nw-113 R1: the keep follows the caller's limit in power-of-two
    /// buckets, never under the default and never past the safety bound.
    #[test]
    fn below_floor_keep_buckets_the_requested_limit() {
        use super::{PPR_BELOW_FLOOR_KEEP, PPR_BELOW_FLOOR_KEEP_MAX, below_floor_keep_bucket};
        assert_eq!(below_floor_keep_bucket(0), PPR_BELOW_FLOOR_KEEP);
        assert_eq!(below_floor_keep_bucket(500), PPR_BELOW_FLOOR_KEEP);
        assert_eq!(below_floor_keep_bucket(1_000), PPR_BELOW_FLOOR_KEEP);
        assert_eq!(below_floor_keep_bucket(1_001), 1_024);
        assert_eq!(below_floor_keep_bucket(3_000), 4_096);
        assert_eq!(below_floor_keep_bucket(16_384), 16_384);
        assert_eq!(below_floor_keep_bucket(16_385), PPR_BELOW_FLOOR_KEEP_MAX);
        assert_eq!(
            below_floor_keep_bucket(usize::MAX),
            PPR_BELOW_FLOOR_KEEP_MAX
        );
    }

    /// nw-113 R1: walks with different keeps are cached apart, so a small
    /// keep's cut never answers a larger request.
    #[test]
    fn floor_zero_walks_with_different_keeps_never_share_a_cache_entry() {
        let store = test_store();
        let leaves = super::PPR_BELOW_FLOOR_KEEP + 4_000;
        let mut symbols = vec![make_symbol("HUB", "hub")];
        symbols.extend((0..leaves).map(|i| make_symbol(&format!("L{i}"), &format!("leaf_{i}"))));
        store.batch_insert_symbols(&symbols).unwrap();
        let edges: Vec<_> = (0..leaves)
            .map(|i| make_calls_edge("HUB", &format!("L{i}")))
            .collect();
        store.batch_insert_edges(&edges).unwrap();
        let seeds = vec!["HUB".to_owned()];
        let walk = |keep| {
            store
                .personalized_pagerank_with_floor(
                    &seeds,
                    0.85,
                    20,
                    &GraphScope::code_only(),
                    None,
                    None,
                    0.0,
                    keep,
                )
                .unwrap()
        };
        let small = walk(super::PPR_BELOW_FLOOR_KEEP);
        let large = walk(leaves);
        assert_eq!(small.rows_cut, leaves - super::PPR_BELOW_FLOOR_KEEP);
        assert_eq!(small.rows.len(), 1 + super::PPR_BELOW_FLOOR_KEEP);
        assert_eq!(large.rows_cut, 0);
        assert_eq!(large.rows.len(), 1 + leaves);
        assert_eq!(walk(super::PPR_BELOW_FLOOR_KEEP), small, "cache hit");
        assert_eq!(store.ppr_result_cache.lock().unwrap().len(), 2);
    }
}
