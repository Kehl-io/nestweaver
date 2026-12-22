use nestweaver_schema::{Repo, Service, Symbol};
use nestweaver_store::{GraphScope, GraphStore, QueryIntent, TantivyIndex, detect_intent};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

use anyhow::Context;

use crate::config::{
    FeatureConfig, LinkConfig, RANKING_MULTIPLIER_MAX, RANKING_MULTIPLIER_MIN, RankingConfig,
    RepoConfig,
};
use crate::repo_display_name;

// ── Embed abstraction ─────────────────────────────────────────────────────
/// Trait abstracting over an embedding model's query-embedding capability.
///
/// This is feature-gated behind `embed` so that callers without the
/// `nestweaver-embed` crate can still compile: they simply pass
/// `None::<&dyn EmbedQueryFn>` at each call site.
pub trait EmbedQueryFn: Send + Sync {
    fn embed_query(&self, text: &str) -> anyhow::Result<Vec<f32>>;

    fn pipeline_for_dimension(
        &self,
        dimension: usize,
    ) -> anyhow::Result<nestweaver_schema::EmbeddingPipelineV2> {
        Ok(nestweaver_schema::EmbeddingPipelineV2::external(
            "opaque-runtime",
            "unknown-test-or-custom-model",
            u32::try_from(dimension)?,
        ))
    }
}

/// Supplies the current embedding model from a runtime-owned readiness
/// snapshot. Daemon transports use this indirection so every handler observes
/// the model published atomically with its readiness state.
pub trait EmbedModelProvider: Send + Sync {
    fn current_model(&self) -> Option<std::sync::Arc<dyn EmbedQueryFn>>;
}

/// Supplies the full-text search index a long-lived process currently has —
/// which is not necessarily the one it had at boot.
///
/// The same indirection as [`EmbedModelProvider`], and for the same reason. A
/// daemon that could not open its Tantivy sidecar at startup (it was locked by
/// another process, or had not been created yet) held `None` for the rest of
/// its life and answered every query from the substring fallback, saying so
/// only in one boot-time log line. A transport that captures
/// `Option<Arc<TantivyIndex>>` by value at construction inherits that freeze;
/// one that holds a provider does not.
pub trait SearchIndexProvider: Send + Sync {
    fn search_index(&self) -> Option<std::sync::Arc<nestweaver_store::TantivyIndex>>;
}

#[cfg(feature = "embed")]
impl EmbedQueryFn for nestweaver_embed::EmbedModel {
    fn embed_query(&self, text: &str) -> anyhow::Result<Vec<f32>> {
        nestweaver_embed::EmbedModel::embed_query(self, text)
    }

    fn pipeline_for_dimension(
        &self,
        dimension: usize,
    ) -> anyhow::Result<nestweaver_schema::EmbeddingPipelineV2> {
        nestweaver_embed::EmbedModel::pipeline_for_dimension(self, dimension)
    }
}

/// Tuning knobs for hybrid PPR + BM25 + semantic retrieval.
///
/// Defaults reflect empirical tuning for weighted score fusion
/// (convex combination with tanh normalization):
/// - `weight_ppr = 0.40` — structural signal from Personalized PageRank.
/// - `weight_bm25 = 0.25` — lexical relevance covers what graph
///   structure misses (freshly-mentioned terms, exact matches).
/// - `weight_semantic = 0.35` — embedding-based similarity. Effectively
///   0.0 on databases without generated embeddings (`nestweaver embed`):
///   the semantic leg is skipped entirely when the store holds no
///   embedding vectors, so no BERT forward pass is paid.
/// - `bm25_limit = 500` — large enough that BM25's tail is comparable
///   to PPR's. 500 keeps the candidate pool symmetric.
/// - `semantic_limit = 200` — cap on vector KNN results fed into
///   fusion. Bounded to keep the in-process cosine scan tractable.
#[derive(Debug, Clone)]
pub struct HybridSearchConfig {
    pub weight_ppr: f64,
    pub weight_bm25: f64,
    pub weight_semantic: f64,
    pub bm25_limit: usize,
    pub semantic_limit: usize,
    /// Feature F7 (PRF half) — when `true`, the BM25 leg of hybrid retrieval
    /// runs a two-pass pseudo-relevance-feedback expansion before fusion.
    /// Off by default → identical behaviour to before.
    ///
    /// PRF NOTE: with weighted score fusion the PRF expansion weight
    /// ([`nestweaver_store::PRF_EXPANSION_WEIGHT`] = 0.3) affects the raw BM25
    /// scores that flow into tanh normalization. The expansion terms boost
    /// matching documents' BM25 scores, which then carry through fusion.
    pub prf: bool,
    /// Finding #7 — graduated path-deboost + kind-priority for
    /// `search_symbols_by_name` seed resolution. Sourced from
    /// `[seed_resolution]` in instance config (with backward-compat shim
    /// for the legacy `[ranking].test_path_patterns` block).
    pub seed_resolution: nestweaver_store::SeedResolutionConfig,
    /// When `true`, semantic scores are always mixed in even when the query
    /// matched zero BM25 results. Sourced from `[embedding].always_blend_semantic`.
    pub always_blend_semantic: bool,
    /// Maximum number of top semantic hits injected as PPR seeds.
    /// Sourced from `[embedding].semantic_seed_limit`.
    pub semantic_seed_limit: usize,
    /// When set, bare-name and qualified symbol seeds resolve only among
    /// symbols whose `repo_uid` is in this set, BEFORE the per-seed cap.
    /// Callers with a `repos` filter pass its resolved UIDs here.
    pub seed_scope_repo_uids: Option<std::collections::HashSet<String>>,
}

impl Default for HybridSearchConfig {
    fn default() -> Self {
        Self {
            weight_ppr: 0.40,
            weight_bm25: 0.25,
            weight_semantic: 0.35,
            bm25_limit: 500,
            semantic_limit: 200,
            prf: false,
            seed_resolution: nestweaver_store::SeedResolutionConfig::default(),
            always_blend_semantic: true,
            semantic_seed_limit: 5,
            seed_scope_repo_uids: None,
        }
    }
}

/// Full details for a single symbol, including its call graph neighbours.
///
/// nw-113: each symbol serializes with an added `display_name` (an owner's
/// `path::<module>` label; otherwise its name) beside its raw `name`, which
/// is kept for compatibility. `display_name` is ignored when read back.
#[derive(Debug, Serialize, Deserialize)]
pub struct SymbolDetail {
    #[serde(serialize_with = "serialize_labelled")]
    pub symbol: Symbol,
    #[serde(serialize_with = "serialize_labelled_list")]
    pub callers: Vec<Symbol>,
    #[serde(serialize_with = "serialize_labelled_list")]
    pub callees: Vec<Symbol>,
}

/// A symbol's JSON object plus its `display_name`.
fn labelled_symbol_value(symbol: &Symbol) -> Result<serde_json::Value, serde_json::Error> {
    let mut value = serde_json::to_value(symbol)?;
    if let Some(object) = value.as_object_mut() {
        object.insert(
            "display_name".to_string(),
            serde_json::Value::String(symbol.display_name().into_owned()),
        );
    }
    Ok(value)
}

fn serialize_labelled<S: serde::Serializer>(
    symbol: &Symbol,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    labelled_symbol_value(symbol)
        .map_err(serde::ser::Error::custom)?
        .serialize(serializer)
}

fn serialize_labelled_list<S: serde::Serializer>(
    symbols: &[Symbol],
    serializer: S,
) -> Result<S::Ok, S::Error> {
    symbols
        .iter()
        .map(labelled_symbol_value)
        .collect::<Result<Vec<_>, _>>()
        .map_err(serde::ser::Error::custom)?
        .serialize(serializer)
}

/// A lightweight summary used for disambiguation and search results.
#[derive(Debug, Serialize, Deserialize)]
pub struct SymbolCandidate {
    pub uid: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub canonical_id: Option<String>,
    pub name: String,
    pub kind: String,
    pub file_path: String,
    pub start_line: u32,
    /// Display name of the repository the symbol lives in. Filled by
    /// [`search_symbols`] only when the result spans more than one repository
    /// (nw-1057), so a single-repository answer keeps its shape.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo: Option<String>,
    /// UID of that repository, filled together with `repo`; it tells apart two
    /// repositories that share a display name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo_uid: Option<String>,
}

/// Engine-facing counted symbol candidates. The total relation is preserved
/// verbatim from the bounded store search.
#[derive(Debug, Serialize, Deserialize)]
pub struct SymbolCandidatePage {
    pub results: Vec<SymbolCandidate>,
    pub total: nestweaver_store::tantivy_index::SearchTotal,
}

impl From<&Symbol> for SymbolCandidate {
    fn from(s: &Symbol) -> Self {
        SymbolCandidate {
            uid: s.uid.clone(),
            canonical_id: s.canonical_id.clone(),
            // nw-113: an owner candidate reads `path::<module>`.
            name: s.display_name().into_owned(),
            kind: s.kind.to_string(),
            file_path: s.file_path.clone(),
            start_line: s.start_line,
            repo: None,
            repo_uid: None,
        }
    }
}

/// Result of a symbol lookup operation.
pub enum LookupResult {
    /// Exactly one match was found and full detail is available.
    Found(Box<SymbolDetail>),
    /// No symbol matched the query.
    NotFound,
    /// Multiple symbols share the same name; the caller must disambiguate.
    Ambiguous(Vec<SymbolCandidate>),
}

/// nw-113: `did_you_mean` for a [`lookup_symbol`] miss: the shared nw-481
/// builder `impact` uses, scoped to `instance`'s repos when one is given. A
/// UID-shaped miss gets nothing. Best-effort: a lookup failure is logged and
/// yields no suggestions.
pub fn symbol_lookup_suggestions(
    store: &GraphStore,
    name_or_uid: &str,
    instance: Option<&str>,
) -> Vec<String> {
    let qualified = !name_or_uid.starts_with("sym:")
        && nestweaver_schema::QualifiedSpec::parse(name_or_uid).is_some();
    if name_or_uid.contains(':') && !qualified {
        return Vec::new();
    }
    let instance_repos: Option<std::collections::HashSet<String>> = instance.map(|inst| {
        store
            .list_repos(None)
            .unwrap_or_default()
            .into_iter()
            .filter(|r| r.instance_id == inst)
            .map(|r| r.uid)
            .collect()
    });
    crate::did_you_mean::did_you_mean_candidates(store, name_or_uid, |s| {
        instance_repos
            .as_ref()
            .is_none_or(|repos| repos.contains(&s.repo_uid))
    })
    .unwrap_or_else(|error| {
        tracing::warn!(
            "symbol: did_you_mean_candidates lookup failed for '{name_or_uid}': {error:#}"
        );
        Vec::new()
    })
}

/// Look up a symbol by name or UID.
///
/// - If `name_or_uid` contains `':'` it is treated as a UID and looked up exactly.
/// - Otherwise a name lookup is performed; 0 matches → `NotFound`, 1 match → `Found`,
///   2+ matches → `Ambiguous`.
pub fn lookup_symbol(
    store: &GraphStore,
    name_or_uid: &str,
    instance: Option<&str>,
) -> Result<LookupResult, anyhow::Error> {
    // When an instance filter is requested, validate it up front — an unknown instance is a
    // user error (not an empty result) — and build a repo_uid -> instance_id map to scope
    // matches. Symbols carry their instance via their repo.
    let repo_instance = match instance {
        Some(inst) => {
            let repos = store
                .list_repos(None)
                .context("list repos for --instance filter")?;
            let known: std::collections::HashSet<&str> =
                repos.iter().map(|r| r.instance_id.as_str()).collect();
            if !known.contains(inst) {
                let mut valid: Vec<&str> = known.iter().copied().collect();
                valid.sort_unstable();
                // Does `inst` name a project/vault instance? Then it's the nw-019
                // three-conventions mismatch — repos hash the db path, projects use
                // the logical config name, the vault uses `default`. Point the user
                // at the consolidation fix instead of dead-ending.
                let project_vault_instances: std::collections::HashSet<String> = store
                    .list_projects()
                    .unwrap_or_default()
                    .iter()
                    .map(|p| p.instance_id.clone())
                    .chain(
                        store
                            .list_vaults(None)
                            .unwrap_or_default()
                            .iter()
                            .map(|v| v.instance_id.clone()),
                    )
                    .collect();
                if project_vault_instances.contains(inst) {
                    let repo_inst = valid.first().copied().unwrap_or("<repo-instance>");
                    anyhow::bail!(
                        "instance '{inst}' names projects or vaults but no repos; repos in \
                         this DB are indexed under: {}. To consolidate, run `nestweaver \
                         instance merge --from {repo_inst} --to {inst}` and then force \
                         re-index each repo.",
                        valid.join(", ")
                    );
                }
                anyhow::bail!(
                    "unknown instance '{inst}'; valid instances: {}",
                    valid.join(", ")
                );
            }
            Some(
                repos
                    .into_iter()
                    .map(|r| (r.uid, r.instance_id))
                    .collect::<std::collections::HashMap<String, String>>(),
            )
        }
        None => None,
    };
    let in_instance = |repo_uid: &str| -> bool {
        match (&repo_instance, instance) {
            (Some(map), Some(inst)) => map.get(repo_uid).map(|i| i == inst).unwrap_or(false),
            _ => true,
        }
    };

    // nw-113: a `file::name` spec contains ':' but is a qualified name.
    let qualified = !name_or_uid.starts_with("sym:")
        && nestweaver_schema::split_file_qualifier(name_or_uid).is_some();
    if name_or_uid.contains(':') && !qualified {
        // UID path
        match store.lookup_symbol(name_or_uid) {
            Ok(sym) => {
                // A UID in another instance is "not found" under this filter.
                if !in_instance(&sym.repo_uid) {
                    return Ok(LookupResult::NotFound);
                }
                found_symbol_detail(store, sym)
            }
            Err(nestweaver_store::StoreError::NotFound) => Ok(LookupResult::NotFound),
            Err(e) => Err(anyhow::anyhow!(e)),
        }
    } else {
        // Name path
        let matches: Vec<_> = store
            .lookup_symbols_by_spec(name_or_uid)
            .context("name lookup")?
            .into_iter()
            .filter(|s| in_instance(&s.repo_uid))
            .collect();

        match matches.len() {
            0 => Ok(LookupResult::NotFound),
            1 => {
                let sym = matches.into_iter().next().expect("checked len == 1");
                found_symbol_detail(store, sym)
            }
            _ => {
                let candidates = matches.iter().map(SymbolCandidate::from).collect();
                Ok(LookupResult::Ambiguous(candidates))
            }
        }
    }
}

/// Build the `Found` result for a resolved symbol: fetch its call-graph
/// neighbours and hydrate `pagerank_score` for the symbol AND its
/// callers/callees from the store's PageRank cache. Shared by both
/// `lookup_symbol` paths (UID and name) so they cannot drift from each
/// other.
///
/// nw-547: the `pagerank_score` DB COLUMN `row_to_symbol` reads is never
/// populated, so every `Symbol` this crate builds carries a confident
/// `Some(0.0)` regardless of its real rank. The genuine per-UID scores live
/// only in the store's PageRank cache — the same source `hubs` / `ranking
/// rank` read, and the same accessor `export.rs` already uses for the graph
/// export path. `pagerank_scores()` is called ONCE here rather than once per
/// symbol so the symbol plus its callers/callees share a single cache read.
///
/// `None` on a symbol means genuinely unavailable: no computed score exists
/// for that uid, or the cache itself is unavailable right now (e.g. mid a
/// dirty index publication) — never a fabricated zero. A lookup failure here
/// must not fail the whole symbol lookup, since pagerank is supplementary
/// metadata on top of the symbol identity the caller actually asked for.
fn found_symbol_detail(
    store: &GraphStore,
    mut symbol: Symbol,
) -> Result<LookupResult, anyhow::Error> {
    let mut callers = store.callers_of(&symbol.uid).context("fetch callers")?;
    let mut callees = store.callees_of(&symbol.uid).context("fetch callees")?;
    let scores = store.pagerank_scores().ok();
    let hydrate = |sym: &mut Symbol| {
        sym.pagerank_score = scores.as_ref().and_then(|m| m.get(&sym.uid).copied());
    };
    hydrate(&mut symbol);
    callers.iter_mut().for_each(hydrate);
    callees.iter_mut().for_each(hydrate);
    Ok(LookupResult::Found(Box::new(SymbolDetail {
        symbol,
        callers,
        callees,
    })))
}

/// Search for symbols whose name contains `query` (substring match).
///
/// Returns up to `limit` candidates.  Full BM25 + vector search comes in Phase 3.
/// Built on [`search_symbols_page`], so every surface names repositories the
/// same way.
pub fn search_symbols(
    store: &GraphStore,
    query: &str,
    limit: usize,
) -> Result<Vec<SymbolCandidate>, anyhow::Error> {
    Ok(search_symbols_page(store, query, limit)?.results)
}

/// Fill `repo` and `repo_uid` on `candidates` (parallel to `symbols`) when the
/// rows span more than one repository (nw-1057), so two same-named
/// repositories cannot print identical rows while a single-repository answer
/// keeps its shape. Only the result rows' own repositories are looked up.
fn name_repositories(
    store: &GraphStore,
    candidates: &mut [SymbolCandidate],
    symbols: &[Symbol],
) -> Result<(), anyhow::Error> {
    let distinct: std::collections::BTreeSet<&str> = symbols
        .iter()
        .map(|symbol| symbol.repo_uid.as_str())
        .collect();
    if distinct.len() < 2 {
        return Ok(());
    }
    // Only the result rows' repositories keep a name, so no other
    // repository's name is read out of this lookup.
    let names: std::collections::HashMap<String, String> = store
        .list_repos(None)
        .context("list repositories for search rows")?
        .iter()
        .filter(|repo| distinct.contains(repo.uid.as_str()))
        .map(|repo| (repo.uid.clone(), crate::repo_display_name(repo)))
        .collect();
    for (candidate, symbol) in candidates.iter_mut().zip(symbols) {
        candidate.repo = names.get(&symbol.repo_uid).cloned();
        candidate.repo_uid = Some(symbol.repo_uid.clone());
    }
    Ok(())
}

/// Search for a bounded page of ranked symbols and independent total metadata.
pub fn search_symbols_page(
    store: &GraphStore,
    query: &str,
    limit: usize,
) -> Result<SymbolCandidatePage, anyhow::Error> {
    let page = store
        .search_symbols_by_name_page(
            query,
            limit,
            &nestweaver_store::SeedResolutionConfig::default(),
        )
        .context("search_symbols_by_name")?;
    let mut results: Vec<SymbolCandidate> =
        page.symbols.iter().map(SymbolCandidate::from).collect();
    name_repositories(store, &mut results, &page.symbols)?;
    Ok(SymbolCandidatePage {
        results,
        total: page.total,
    })
}

#[cfg(test)]
mod counted_symbol_search_tests {
    use nestweaver_schema::{Symbol, SymbolKind, Visibility};
    use nestweaver_store::{GraphStore, TantivyIndex, tantivy_index::SearchTotalRelation};

    use super::{search_symbols, search_symbols_page};

    fn symbol(uid: &str, name: &str) -> Symbol {
        Symbol {
            uid: uid.to_string(),
            name: name.to_string(),
            kind: SymbolKind::Function,
            repo_uid: "repo:test".to_string(),
            file_path: format!("src/{uid}.rs"),
            start_line: 1,
            end_line: 2,
            signature: format!("fn {name}()"),
            summary: None,
            content_hash: uid.to_string(),
            embedding: None,
            pagerank_score: None,
            is_entry_point: false,
            entry_point_kind: None,
            visibility: Visibility::Inferred,
            type_info: None,
            framework_hint: None,
            canonical_id: Some(format!("canonical:{uid}")),
        }
    }

    #[test]
    fn search_symbols_page_preserves_ranked_results_and_count_metadata() {
        let store = GraphStore::in_memory().unwrap();
        store.insert_symbol(&symbol("s1", "Payment")).unwrap();
        store
            .insert_symbol(&symbol("s2", "PaymentGateway"))
            .unwrap();

        let page = search_symbols_page(&store, "payment", 1).unwrap();
        assert_eq!(page.results.len(), 1);
        assert_eq!(page.total.value, 2);
        assert_eq!(page.total.relation, SearchTotalRelation::Exact);
        assert_eq!(
            page.results[0].canonical_id.as_deref(),
            Some("canonical:s1")
        );

        let legacy = search_symbols(&store, "payment", 1).unwrap();
        assert_eq!(page.results[0].uid, legacy[0].uid);
    }

    fn repo_row(uid: &str, name: &str) -> nestweaver_schema::Repo {
        nestweaver_schema::Repo {
            uid: uid.to_string(),
            url: format!("file:///work/{uid}/{name}"),
            indexed_sha: "abc".to_string(),
            staleness_commits_behind: 0,
            instance_id: "default".to_string(),
            name: Some(name.to_string()),
            root_path: None,
        }
    }

    /// nw-1057: two repositories that share a display name and a relative path
    /// must not return two identical rows. The repository is named only when
    /// the result spans more than one, so a single-repository answer keeps
    /// its shape.
    #[test]
    fn search_symbols_names_the_repository_only_when_the_result_spans_several() {
        let store = GraphStore::in_memory().unwrap();
        for uid in ["repo:one", "repo:two"] {
            store.insert_repo(&repo_row(uid, "client")).unwrap();
        }
        let mut first = symbol("s1", "shared");
        first.repo_uid = "repo:one".to_string();
        first.file_path = "x.js".to_string();
        let mut second = symbol("s2", "shared");
        second.repo_uid = "repo:two".to_string();
        second.file_path = "x.js".to_string();
        store.insert_symbol(&first).unwrap();
        store.insert_symbol(&second).unwrap();
        // A repository with no matching row is never looked up or named.
        store.insert_repo(&repo_row("repo:other", "other")).unwrap();

        let rows = search_symbols(&store, "shared", 10).unwrap();
        assert_eq!(rows.len(), 2);
        let mut uids: Vec<_> = rows.iter().map(|r| r.repo_uid.clone()).collect();
        uids.sort();
        assert_eq!(
            uids,
            vec![Some("repo:one".to_string()), Some("repo:two".to_string())]
        );
        assert!(rows.iter().all(|r| r.repo.as_deref() == Some("client")));

        // The page route (the one the MCP search uses) names them the same
        // way, so every surface agrees.
        let page = search_symbols_page(&store, "shared", 10).unwrap();
        assert_eq!(page.results.len(), 2);
        assert!(
            page.results
                .iter()
                .all(|r| r.repo.as_deref() == Some("client") && r.repo_uid.is_some()),
            "{:?}",
            page.results
        );

        let single = GraphStore::in_memory().unwrap();
        single
            .insert_repo(&repo_row("repo:test", "client"))
            .unwrap();
        single.insert_symbol(&symbol("s1", "shared")).unwrap();
        let rows = search_symbols(&single, "shared", 10).unwrap();
        assert!(
            rows[0].repo.is_none() && rows[0].repo_uid.is_none(),
            "{rows:?}"
        );
        let json = serde_json::to_value(&rows[0]).unwrap();
        assert!(json.get("repo").is_none(), "{json}");
    }

    #[test]
    fn engine_symbol_search_rejects_extreme_presentation_limits() {
        use nestweaver_store::SEARCH_PRESENTATION_LIMIT_MAX;

        let store = GraphStore::in_memory().unwrap();
        store.insert_symbol(&symbol("s1", "Payment")).unwrap();

        assert!(search_symbols(&store, "payment", 0).unwrap().is_empty());
        assert!(
            search_symbols_page(&store, "payment", 0)
                .unwrap()
                .results
                .is_empty()
        );
        assert!(search_symbols(&store, "payment", SEARCH_PRESENTATION_LIMIT_MAX).is_ok());
        assert!(search_symbols_page(&store, "payment", SEARCH_PRESENTATION_LIMIT_MAX).is_ok());
        for over_limit in [SEARCH_PRESENTATION_LIMIT_MAX + 1, usize::MAX] {
            assert!(search_symbols(&store, "payment", over_limit).is_err());
            assert!(search_symbols_page(&store, "payment", over_limit).is_err());
        }
    }

    #[test]
    fn search_symbols_keeps_same_title_note_and_code_symbol_in_distinct_domains() {
        let dir = tempfile::tempdir().unwrap();
        let index = TantivyIndex::open_or_create(dir.path()).unwrap();
        index
            .update_note(
                "note:payment",
                "Payment",
                "vlt:t",
                &["payment".to_string()],
                &[],
                &[],
                &[],
            )
            .unwrap();
        let note_page = index.search_page("payment", 1).unwrap();

        let store = GraphStore::in_memory().unwrap();
        store
            .insert_symbol(&symbol("sym:payment", "Payment"))
            .unwrap();
        let symbol_page = search_symbols_page(&store, "payment", 1).unwrap();

        assert_eq!(note_page.total.value, 1);
        assert_eq!(symbol_page.total.value, 1);
        assert_eq!(note_page.total.value + symbol_page.total.value, 2);
    }
}

// ── Context command types ─────────────────────────────────────────────────────

/// A single node returned by `build_context`.
// Deserialize so the daemon's `code_context` reply round-trips back into the
// same type the direct path builds, and BOTH render through one function.
// Without it the two routes would need separate renderers, which is how
// `context` came to mean different things on different transports.
#[derive(Debug, Serialize, Deserialize)]
pub struct ContextNode {
    pub uid: String,
    pub name: String,
    pub kind: String,
    pub file_path: String,
    pub start_line: u32,
    pub signature: String,
    pub relevance: f64,
}

/// A cross-repo relationship surfaced during context building.
// Deserialize so the daemon's `code_context` reply round-trips back into the
// same type the direct path builds, and BOTH render through one function.
// Without it the two routes would need separate renderers, which is how
// `context` came to mean different things on different transports.
#[derive(Debug, Serialize, Deserialize)]
pub struct CrossRepoLink {
    pub package: String,
    pub link_type: String,
    pub confidence: f32,
}

/// WHICH cap truncated a result.
///
/// nw-259(a), machine route. A `context` arm carries more than one cap —
/// `--limit`, `--token-budget`, and the `CODE_CONTEXT_DEFAULT_LIMIT` that
/// stands in for an omitted `--limit` — and had a single `truncated` boolean
/// and a single `limit` field to explain all of them. A caller who read
/// `{"limit": 5000, "truncated": true}` after a BUDGET cut raised `--limit`,
/// got the same rows, and had no next move. The human `--stats` line learned
/// to name the cause; the JSON payload, which is what every agent and script
/// reads, did not.
///
/// This is deliberately NOT a sixth spelling of the `(bound, total,
/// truncated)` triple that `Bounded` standardised. It answers a question none
/// of those three fields can: `total` says how many matched, `truncated` says
/// the caller is not holding all of them, and this says which knob to turn.
/// It rides ALONGSIDE the triple and is meaningful only when `truncated`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TruncationCause {
    /// A row-count cap: `--limit`, the `limit` tool argument, or the default
    /// that stands in for an omitted one.
    Limit,
    /// An output-size cap: `--token-budget` / the `token_budget` argument.
    TokenBudget,
}

impl TruncationCause {
    /// The wire spelling, so a renderer never restates the serde attribute.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Limit => "limit",
            Self::TokenBudget => "token_budget",
        }
    }

    /// Decide which cap to blame when more than one could have cut.
    ///
    /// **The budget wins.** It is applied AFTER the row cap, to whatever the
    /// row cap left, so raising `--limit` alone cannot get past a budget that
    /// is already full — prescribing it would be the wrong remedy even though
    /// the row cap really did also fire. Every route that can apply both caps
    /// calls this rather than restating the precedence; a second copy is how
    /// the human route and the JSON route came to disagree in the first place.
    pub const fn resolve(cut_by_token_budget: bool, cut_by_limit: bool) -> Option<Self> {
        match (cut_by_token_budget, cut_by_limit) {
            (true, _) => Some(Self::TokenBudget),
            (false, true) => Some(Self::Limit),
            (false, false) => None,
        }
    }
}

/// Compose independent row and token caps without discarding either constraint.
/// `budget_cut` is the prefix length allowed by the caller's renderer.
pub fn compose_result_caps(
    total: usize,
    count_limit: Option<usize>,
    budget_cut: Option<usize>,
) -> (usize, Option<TruncationCause>) {
    let count_cut = count_limit.unwrap_or(total).min(total);
    let token_cut = budget_cut.unwrap_or(total).min(total);
    let cut = count_cut.min(token_cut);
    let cause = TruncationCause::resolve(
        token_cut < total && token_cut <= count_cut,
        count_cut < total,
    );
    (cut, cause)
}

#[cfg(test)]
mod composed_cap_tests {
    use super::*;
    #[test]
    fn independent_caps_preserve_both_bounds_and_name_the_binding_one() {
        for (count, tokens, cut, cause) in [
            (None, None, 10, None),
            (Some(2), None, 2, Some(TruncationCause::Limit)),
            (None, Some(3), 3, Some(TruncationCause::TokenBudget)),
            (Some(2), Some(8), 2, Some(TruncationCause::Limit)),
            (Some(8), Some(2), 2, Some(TruncationCause::TokenBudget)),
            (Some(2), Some(2), 2, Some(TruncationCause::TokenBudget)),
            (Some(20), Some(20), 10, None),
        ] {
            assert_eq!(compose_result_caps(10, count, tokens), (cut, cause));
        }
    }
}

/// How many symbols ONE bare-name seed input may contribute to the PPR
/// personalization vector.
///
/// nw-393. This cap has existed since the first `context` implementation, as
/// a bare `5` inlined at two call sites, and it is the only cap in the
/// pipeline the caller cannot raise: `--limit` bounds the CONNECTED list,
/// `--token-budget` bounds the rendered output, and neither can recover a
/// seed that was never resolved. `context validate` on the live graph seeded
/// PPR from 5 of 200+ symbols named `validate`, and then derived `total`,
/// `truncated` and `truncated_by: "limit"` from that subgraph — so the one
/// number that was silently wrong was also the input to every number that
/// looked right.
///
/// ONE constant, for the same reason [`CODE_CONTEXT_DEFAULT_LIMIT`] is one:
/// `nestweaver context` / `code_context` and `brain context` / `brain_context`
/// are separate routes to the same seed resolution, and a cap that lives on
/// only one of them is how the two come to disagree.
pub const SEED_NAME_MATCH_LIMIT: usize = 5;

/// What the bare-name seed searches matched, versus what they contributed.
///
/// nw-393. `seeds_resolved: 5` is INDISTINGUISHABLE from a name that
/// genuinely has five definitions, which is why a count of survivors is not a
/// disclosure. This carries the `(returned, total, truncated)` triple
/// `Bounded` standardised — the same shape nw-353 landed for the CONNECTED
/// list — one layer earlier, over the SEED set.
///
/// [`SearchTotal`] verbatim rather than a bare `usize`: the store's counted
/// search is precise only up to `SYMBOL_SEARCH_COUNT_CAP`, and collapsing its
/// `exact` / `lower_bound` relation into a plain number would reintroduce, in
/// the disclosure itself, exactly the over-confidence this reports on.
#[derive(Debug, Clone, Copy, Default)]
struct SeedNameMatchTally {
    /// Symbols the name searches actually contributed as PPR seeds.
    resolved: usize,
    /// Symbols the name searches MATCHED, summed across every bare-name
    /// input, before [`SEED_NAME_MATCH_LIMIT`] cut.
    matched: usize,
    /// `true` once any constituent count saturated `SYMBOL_SEARCH_COUNT_CAP`,
    /// so `matched` is a floor rather than a census.
    lower_bound: bool,
    /// Whether ANY bare-name input matched more than it was allowed to
    /// contribute. Deliberately not derived from `matched > resolved`: a
    /// two-input query where one name is capped and the other resolves
    /// nothing must still report the cap.
    truncated: bool,
    /// Whether any bare-name input was resolved at all. `false` means the
    /// whole tally is inapplicable (UID / file-path / note-title seeds only),
    /// which is distinct from "resolved, and nothing was cut".
    applicable: bool,
}

impl SeedNameMatchTally {
    /// Fold one bare-name search's page into the tally.
    ///
    /// `returned` is the page's own symbol count and not `SEED_NAME_MATCH_LIMIT`,
    /// because a name with three definitions returns three under a cap of five
    /// and must not be reported as truncated — that counterweight is the whole
    /// reason this compares two observed numbers instead of comparing against
    /// the constant.
    fn record(&mut self, page: &nestweaver_store::traverse::SymbolSearchPage) {
        use nestweaver_store::tantivy_index::SearchTotalRelation;
        self.applicable = true;
        self.resolved += page.symbols.len();
        self.matched += page.total.value;
        if page.total.relation == SearchTotalRelation::LowerBound {
            self.lower_bound = true;
        }
        if page.total.value > page.symbols.len() {
            self.truncated = true;
        }
    }

    fn record_exact(&mut self, count: usize) {
        self.applicable = true;
        self.resolved += count;
        self.matched += count;
    }

    /// Fold one container-seed expansion (nw-609: a `vlt:` / `repo:` UID
    /// that expanded to its members) into the tally. Same cap, same disclosure: a
    /// vault is one more input that names many candidates, and a second cap
    /// with its own fields is how two spellings of "the seed set was cut"
    /// would come to disagree.
    fn record_expansion(&mut self, matched: usize, kept: usize) {
        self.applicable = true;
        self.resolved += kept;
        self.matched += matched;
        if matched > kept {
            self.truncated = true;
        }
    }

    /// The honest match total, or `None` when no bare-name input was resolved
    /// and there is therefore nothing to disclose.
    fn total(&self) -> Option<usize> {
        if !self.applicable {
            return None;
        }
        Some(self.matched)
    }

    /// The relation spelling that rides beside [`Self::total`], using
    /// `brain_search`'s `"eq"` / `"gte"` vocabulary so one convention covers
    /// every "count that may be a lower bound" on the wire.
    fn total_relation(&self) -> Option<String> {
        if !self.applicable {
            return None;
        }
        Some(if self.lower_bound { "gte" } else { "eq" }.to_string())
    }

    /// Whether the seed set the caller is holding is a proper subset of what
    /// its own query named. `None` when no bare-name input was resolved.
    fn truncated(&self) -> Option<bool> {
        self.applicable.then_some(self.truncated)
    }

    /// Symbols the bare-name inputs contributed. `None` when inapplicable, so
    /// a renderer never prints `0 of 0` for a UID-seeded query.
    fn resolved(&self) -> Option<usize> {
        self.applicable.then_some(self.resolved)
    }
}

/// The full result returned by `build_context`.
// Deserialize so the daemon's `code_context` reply round-trips back into the
// same type the direct path builds, and BOTH render through one function.
// Without it the two routes would need separate renderers, which is how
// `context` came to mean different things on different transports.
#[derive(Debug, Serialize, Deserialize)]
pub struct ContextResult {
    pub seeds: Vec<ContextNode>,
    pub connected: Vec<ContextNode>,
    pub cross_repo_links: Vec<CrossRepoLink>,
    /// The cap that was applied, and whether it dropped anything.
    ///
    /// Without these the daemon's completeness metadata was DISCARDED at the
    /// deserialization boundary: `code_context` computes `limit`/`truncated`,
    /// and this struct — what the CLI parses the reply into — had nowhere to
    /// put them, so a capped answer arrived looking complete.
    ///
    /// `Option`, and `#[serde(default)]`, so a reply from an older daemon (or
    /// any producer that does not set them) still deserializes. `None` means
    /// "not reported", which is distinct from `Some(false)` meaning "reported,
    /// and nothing was dropped".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub truncated: Option<bool>,
    /// How many connected symbols MATCHED, before the cap.
    ///
    /// nw-320: the traversal knows this number and used to throw it away — it
    /// stopped pushing once `connected` reached the cap, discarding the row
    /// and the knowledge that it existed in the same expression. The only
    /// count a caller ever saw was the count of what SURVIVED, which agrees
    /// with the returned list by construction, so a capped answer was
    /// indistinguishable from a complete one.
    ///
    /// Serialized as `total`, the spelling `brain_impact` and `brain_search`
    /// were standardised on, so the CLI parses the daemon's reply into it.
    #[serde(default, rename = "total", skip_serializing_if = "Option::is_none")]
    pub connected_total: Option<usize>,
    /// nw-113: connected `<module>` owners left out by
    /// [`CONTEXT_MODULE_OWNER_CAP`]. Owners rank after every real symbol and
    /// at most that many are listed; the rest are counted here (the CLI says
    /// "+N more files' top-level code") and not in `connected_total`.
    #[serde(default, skip_serializing_if = "is_zero_usize")]
    pub module_owners_omitted: usize,
    /// WHICH cap cut, when one did.
    ///
    /// `truncated` says the caller is not holding everything; this says what
    /// to do about it. Set by whichever layer applied the cap — the engine
    /// imposes none of its own — and resolved through
    /// `TruncationCause::resolve` when more than one could have fired, so the
    /// `--stats` line and this field cannot disagree.
    ///
    /// `None` when nothing was cut, and also when the producer predates this
    /// field; `truncated == Some(true)` with no cause is the older-producer
    /// case, and is exactly the ambiguity this exists to remove going forward.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub truncated_by: Option<TruncationCause>,
    /// The token budget that was applied, echoed so a caller reading
    /// `truncated_by: "token_budget"` can see the number it has to raise —
    /// the same service `limit` performs for `truncated_by: "limit"`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token_budget: Option<usize>,
    /// How many symbols the bare-name seed inputs MATCHED, before
    /// [`SEED_NAME_MATCH_LIMIT`] cut them down to the PPR seed set.
    ///
    /// nw-393. The seed cap is one layer UPSTREAM of everything nw-320 /
    /// nw-353 disclose: `connected`, `connected_total` and `truncated_by` are
    /// all computed from the subgraph this cap chose, so a caller reading a
    /// complete-looking `total: 737` was reading an honest count of an
    /// arbitrary 5-of-200+ seeding. The store already computes this number and
    /// the engine used to throw it away by calling the `total`-discarding
    /// `search_symbols_by_name` wrapper.
    ///
    /// `None` when no bare-name input was resolved (UID, file-path or
    /// note-title seeds only) and there is nothing to disclose — distinct from
    /// a `Some` total that equals the resolved count, which means "counted,
    /// and nothing was cut".
    ///
    /// The relation is carried alongside in `seed_matches_total_relation`
    /// (`"eq"` / `"gte"`) rather than nested, so the count never claims a
    /// census the counted search does not perform past
    /// `SYMBOL_SEARCH_COUNT_CAP`.
    ///
    /// FLAT, NOT A NESTED `SearchTotal`, and this is load-bearing rather than
    /// cosmetic. This struct is not only a return value: the CLI's DAEMON route
    /// deserializes the `code_context` MCP payload straight back into it. A
    /// nested struct made the two routes disagree in SHAPE — the direct route
    /// serialized `{"value":2,"relation":"exact"}` while the MCP payload built
    /// the flat `brain_search` spelling — so the daemon route died with
    /// `invalid type: integer 2, expected struct SearchTotal` and five
    /// `parity_test` cases failed. Flat is also the spelling `brain_search`
    /// already ships (`total_matches` + `total_matches_relation`), so there is
    /// one convention for "a count that may be a lower bound", not two.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seed_matches_total: Option<usize>,
    /// `"eq"` when the count is exact, `"gte"` when the counted search stopped
    /// at `SYMBOL_SEARCH_COUNT_CAP`. Same spelling as `brain_search`'s
    /// `total_matches_relation`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seed_matches_total_relation: Option<String>,
    /// Whether the PPR seed set is a proper subset of what the query named.
    ///
    /// nw-393. Deliberately a SEPARATE boolean rather than a third
    /// [`TruncationCause`] variant, and for the reason the impact arm already
    /// records for `truncated_by_depth` / `truncated_by_limit`: these caps do
    /// not compose into a precedence. `truncated_by: "limit"` is a correct and
    /// actionable statement about `connected` even while the seed set was also
    /// cut, and folding the two would make the caller raise `--limit` — which
    /// is precisely the misdirection reported, since NO caller-settable knob
    /// can recover a seed that was never resolved.
    ///
    /// `None` when no bare-name input was resolved. `Some(false)` is the
    /// counterweight case that must stay reachable: a name with exactly
    /// [`SEED_NAME_MATCH_LIMIT`] definitions resolved all of them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seeds_truncated: Option<bool>,
    /// The per-input name-match cap that `seeds_truncated` reports on, echoed
    /// for the same reason `token_budget` is echoed: a disclosure that names a
    /// cut without naming the bound leaves the caller unable to judge how much
    /// was lost.
    ///
    /// Present whenever the cap was IN FORCE, not only when it bit — same rule
    /// `token_budget` follows. `{limit: 5, truncated: false}` is a stronger
    /// statement than an absent field: it says a bound existed and did not
    /// reach. Not settable today, and that it is a constant is itself what the
    /// caller needs to know, because it is why no retry can widen it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seed_resolution_limit: Option<usize>,
}

/// nw-113: how many connected `<module>` owners `context` lists. Owners are
/// real callers, but a helper called at load time from many files would
/// otherwise fill the list with near-identical owner rows.
pub const CONTEXT_MODULE_OWNER_CAP: usize = nestweaver_schema::MODULE_OWNER_CONTEXT_CAP;

/// nw-113: move `<module>` owners after every other node and keep at most
/// [`CONTEXT_MODULE_OWNER_CAP`] of them, preserving rank order within each
/// group. Returns how many owners the cap left out, for the result's
/// `module_owners_omitted`. Shared by code, feature and brain context so the
/// three answer an owner-heavy neighbourhood the same way.
pub(crate) fn rank_module_owners_last<T>(
    nodes: &mut Vec<T>,
    is_owner: impl Fn(&T) -> bool,
) -> usize {
    let (real, owners): (Vec<T>, Vec<T>) = std::mem::take(nodes)
        .into_iter()
        .partition(|node| !is_owner(node));
    let omitted = owners.len().saturating_sub(CONTEXT_MODULE_OWNER_CAP);
    *nodes = real;
    nodes.extend(owners.into_iter().take(CONTEXT_MODULE_OWNER_CAP));
    omitted
}

/// nw-113: the PPR score floor the context builders ask the store for. They
/// split the answer themselves with [`split_refill_pool`]: what clears
/// [`nestweaver_store::PPR_MIN_SCORE`] is ranked as before, and the rest is
/// kept back to refill the list when capped owners soaked up the walk.
pub(crate) const CONTEXT_PPR_FLOOR: f64 = 0.0;

/// `(uid, score)` pairs, best first.
type ScoredUids = Vec<(String, f64)>;

/// nw-113: a [`CONTEXT_PPR_FLOOR`] walk split by [`split_refill_pool`].
pub(crate) struct SplitWalk {
    /// The ranking every context builder used before: seeds, and nodes
    /// above `PPR_MIN_SCORE`, best first.
    pub(crate) ranked: ScoredUids,
    /// The non-seed, non-owner nodes under that floor, best first.
    pub(crate) pool: ScoredUids,
    /// How many `<module>` owners scored under that floor. They are never
    /// listed, but they took the walk's mass all the same: on a very hot hub
    /// they push every node, themselves included, under the floor, and the
    /// owner cap then has nothing to hide (final review I1).
    pub(crate) deep_owners: usize,
    /// Real rows under the floor that the store's
    /// `PPR_BELOW_FLOOR_KEEP` cut left out of `pool` (nw-113 R1). A refill
    /// that would have reached them is incomplete and must say so.
    pub(crate) pool_cut: usize,
}

/// nw-113: split a [`CONTEXT_PPR_FLOOR`] walk into the ranking every context
/// builder used before and the refill pool, counting the owners under the
/// floor. The store keeps only the best `PPR_BELOW_FLOOR_KEEP` real rows under
/// the floor and only counts the owners there, so `deep_owners` is that count
/// (plus any owner a standard-floor walk returned) and `pool_cut` is how many
/// real rows the cut left out.
pub(crate) fn split_refill_pool(walk: nestweaver_store::FloorWalk, seeds: &[String]) -> SplitWalk {
    let seeds: std::collections::HashSet<&str> = seeds.iter().map(String::as_str).collect();
    let (ranked, deep): (Vec<_>, Vec<_>) = walk.rows.into_iter().partition(|(uid, score)| {
        seeds.contains(uid.as_str()) || *score > nestweaver_store::PPR_MIN_SCORE
    });
    let (owners, pool): (Vec<_>, Vec<_>) = deep
        .into_iter()
        .partition(|(uid, _)| nestweaver_schema::uid::is_module_owner_uid(uid));
    SplitWalk {
        ranked,
        pool,
        deep_owners: owners.len() + walk.owners_below_floor,
        pool_cut: walk.rows_cut,
    }
}

/// nw-113: how a context list is refilled. `owners_hidden` is every owner
/// the walk reached that the list does not show: those the cap left out and
/// those under the floor. The list takes at most that many real symbols from
/// the pool, so it grows back to the length it would have had if the owners'
/// mass had gone to real symbols, never past `limit`. `listed` is the list's
/// length so far, owners included. `pool_cut` is how many real rows the
/// store's below-floor cut left out of the pool (see [`SplitWalk::pool_cut`]).
/// Returns `(take, available, cut)`: how many to insert now, how many the
/// walk could have supplied had nothing been cut (for `connected_total`), and
/// how many of those the cut withheld, which the caller must disclose as a
/// truncation (nw-113 R1).
pub(crate) fn refill_count(
    owners_hidden: usize,
    listed: usize,
    limit: Option<usize>,
    pool: usize,
    pool_cut: usize,
) -> (usize, usize, usize) {
    let supplied = owners_hidden.min(pool);
    let available = owners_hidden.min(pool.saturating_add(pool_cut));
    let room = limit.map_or(usize::MAX, |limit| limit.saturating_sub(listed));
    (supplied.min(room), available, available - supplied)
}

/// nw-113 final review Minor 2: cut `ranked` (owners last) to `limit`.
/// Owners the cut drops are counted like the ones the owner cap left out:
/// the return value goes to `module_owners_omitted` and out of
/// `connected_total`, so every route reports the same owners.
pub(crate) fn truncate_counting_owners<T>(
    ranked: &mut Vec<T>,
    limit: Option<usize>,
    is_owner: impl Fn(&T) -> bool,
) -> usize {
    let Some(limit) = limit else {
        return 0;
    };
    let trimmed = ranked
        .iter()
        .skip(limit)
        .filter(|node| is_owner(node))
        .count();
    ranked.truncate(limit);
    trimmed
}

/// nw-113: put `refill` after the real nodes of `ranked` and before its
/// listed owners (always its tail, see [`rank_module_owners_last`]).
pub(crate) fn insert_refill<T>(ranked: &mut Vec<T>, owners_listed: usize, refill: Vec<T>) {
    let at = ranked.len() - owners_listed;
    ranked.splice(at..at, refill);
}

/// The [`ContextNode`]s of `scored` symbols, in order; a UID that is not a
/// symbol (a note, a file in the unified scope) is skipped.
fn context_nodes(
    store: &GraphStore,
    scored: &[(String, f64)],
) -> Result<Vec<ContextNode>, anyhow::Error> {
    if scored.is_empty() {
        return Ok(Vec::new());
    }
    let uids: Vec<&str> = scored.iter().map(|(uid, _)| uid.as_str()).collect();
    let symbols = store
        .batch_lookup_symbols(&uids)
        .map_err(|e| anyhow::anyhow!(e))?;
    Ok(scored
        .iter()
        .filter_map(|(uid, score)| {
            let sym = symbols.get(uid.as_str())?;
            Some(ContextNode {
                uid: sym.uid.clone(),
                name: sym.display_name().into_owned(),
                kind: sym.kind.to_string(),
                file_path: sym.file_path.clone(),
                start_line: sym.start_line,
                signature: sym.signature.clone(),
                relevance: *score,
            })
        })
        .collect())
}

/// Detect whether an input string looks like a file path.
fn is_file_path(input: &str) -> bool {
    input.contains('/')
        || input.contains('\\')
        || input.rsplit_once('.').is_some_and(|(_, ext)| {
            !ext.is_empty() && ext.len() <= 5 && ext.chars().all(|c| c.is_alphanumeric())
        })
}

/// Above this many characters, embedding the query verbatim in a
/// `nestweaver investigate` remedy would turn a pasteable one-liner into a
/// wall of text; [`shell_single_quote_seeds`] falls back to a generic
/// placeholder instead.
const INVESTIGATE_HINT_MAX_CHARS: usize = 200;

/// Total UTF-8 bytes of unresolved-seed text copied into the
/// "No seeds resolved." message.
///
/// The not-found envelope repeats that same text in `seeds` and embeds the
/// message, and the daemon percent-encodes the status (a 4-byte character
/// becomes 12 bytes) and base64-encodes the details. One budget, shared by
/// every seed and by both copies, keeps that header list under hyper's 16KiB
/// default: one 10_000-character seed of 4-byte characters, and several
/// over-long ASCII seeds together. Seeds whose combined text fits are echoed
/// unchanged. Seeds that do not fit collapse into one `… (N more)` summary
/// that stays inside the same budget.
pub const UNRESOLVED_SEED_ECHO_BUDGET_BYTES: usize = 1024;

/// Bound unresolved seeds before they are echoed into an error or a
/// not-found envelope.
///
/// The whole list shares [`UNRESOLVED_SEED_ECHO_BUDGET_BYTES`]. Seeds that
/// fit are copied whole. The first that does not fit, and every seed after
/// it, become one `… (N more)` summary. That summary is omitted when it
/// would itself exceed the budget.
pub fn bound_unresolved_seed_echoes(seeds: &[String]) -> Vec<String> {
    let mut remaining = UNRESOLVED_SEED_ECHO_BUDGET_BYTES;
    let mut echoed = Vec::new();
    for (index, seed) in seeds.iter().enumerate() {
        if seed.len() <= remaining {
            echoed.push(seed.clone());
            remaining -= seed.len();
            continue;
        }
        let summary = format!("… ({} more)", seeds.len() - index);
        if summary.len() <= remaining {
            echoed.push(summary);
        }
        break;
    }
    echoed
}

#[cfg(test)]
mod unresolved_seed_echo_tests {
    use super::*;

    #[test]
    fn many_short_unresolved_seeds_stay_inside_the_byte_budget() {
        let seeds = vec!["unknown-seed-name".repeat(8); 500];
        let echoed = bound_unresolved_seed_echoes(&seeds);
        let bytes: usize = echoed.iter().map(String::len).sum();
        assert!(
            bytes <= UNRESOLVED_SEED_ECHO_BUDGET_BYTES,
            "{bytes} bytes, {} entries",
            echoed.len()
        );
        assert!(
            echoed.len() < seeds.len(),
            "the tail must collapse instead of one marker per seed"
        );
        assert!(
            echoed.last().is_some_and(|last| last.contains("more")),
            "{echoed:?}"
        );
    }
}

/// Build a copy-pasteable `nestweaver investigate` argument from the raw
/// seeds a caller passed to `context` / `brain context`, so a not-found
/// error can name the EXACT command that would have worked instead of just
/// gesturing at "use investigate" (nw-446, owner decision Q2: no
/// auto-routing — the not-found error names the command, it does not run
/// it).
///
/// Single-quoted, POSIX style: an embedded `'` is escaped by closing the
/// quote, emitting a literal escaped quote, and reopening it (`'` →
/// `'\''`), so the remedy survives a shell verbatim even when the seeds
/// contain spaces or double quotes — exactly the shape a natural-language
/// question takes. Multiple seeds (both `context` and `brain context` can
/// take more than one) join on a single space into ONE quoted argument,
/// mirroring how the semantic leg already builds its query text from the
/// same slice (`inputs.join(" ")` in
/// `build_brain_context_hybrid_with_aliases_capped`).
///
/// Two more shapes a pasted remedy must survive, beyond quoting:
/// - A query that itself starts with `-` (e.g. `-x`) would be parsed by
///   clap as an OPTION, not the positional `query` — even single-quoted,
///   since quoting is a shell-level concept and clap never sees the quotes.
///   `--` (clap's end-of-options marker, already skipped by the nw-334
///   remedy-flag sweep) is inserted before the quoted argument whenever the
///   joined query starts with `-`.
/// - A query longer than [`INVESTIGATE_HINT_MAX_CHARS`] is replaced with a
///   generic `'<your question>'` placeholder rather than embedded verbatim,
///   so the remedy stays a pasteable TEMPLATE instead of a wall of text.
fn shell_single_quote_seeds(inputs: &[String]) -> String {
    let joined = inputs.join(" ");
    if joined.chars().count() > INVESTIGATE_HINT_MAX_CHARS {
        return "'<your question>'".to_string();
    }
    let quoted = format!("'{}'", joined.replace('\'', r"'\''"));
    if joined.starts_with('-') {
        format!("-- {quoted}")
    } else {
        quoted
    }
}

/// Build a task-focused context subgraph around the given seed inputs.
///
/// Each entry in `inputs` is resolved to one or more symbol UIDs:
/// - Starts with `"sym:"` or `"repo:"` → UID lookup
/// - Looks like a file path → `symbols_in_file`
/// - Otherwise → a name search bounded by [`SEED_NAME_MATCH_LIMIT`], whose
///   pre-cap match count is reported as `seed_matches_total` /
///   `seeds_truncated` (nw-393) because no caller-settable knob can recover a
///   seed this cap dropped
///
/// Personalized PageRank (d = 0.85, 20 iterations) is then run from all
/// resolved seeds and the results are split into `seeds` and `connected`.
///
/// When `intent` is `None`, defaults to the standard damping (0.85) with
/// no edge weight adjustments, preserving backward compatibility.
pub fn build_context(
    store: &GraphStore,
    inputs: &[String],
) -> Result<ContextResult, anyhow::Error> {
    build_context_with_intent(store, inputs, None, None)
}

/// Like [`build_context`] but accepts an optional [`QueryIntent`] to
/// dynamically tune PPR's damping factor and edge weights.
///
/// When `intent` is `Some`, the intent's parameters override the defaults.
/// When `intent` is `None` but auto-detection is desired, use
/// [`QueryIntent`] with [`detect_intent`] on the resolved seeds.
/// Connected symbols `code_context` returns when the caller omits a limit.
///
/// ONE constant, deliberately. `nestweaver context` and the `code_context` MCP
/// tool are two routes to the same answer, and the moment a cap lives on only
/// one of them the two stop agreeing — which is the whole defect class the
/// `code_context` RPC was added to close. An omitted limit used to mean
/// `usize::MAX` here, which made the advertised 500-result safeguard
/// unreachable by simply not sending the field.
pub const CODE_CONTEXT_DEFAULT_LIMIT: usize = 500;

pub fn build_context_with_intent(
    store: &GraphStore,
    inputs: &[String],
    intent: Option<QueryIntent>,
    limit: Option<usize>,
) -> Result<ContextResult, anyhow::Error> {
    let mut seed_uids: Vec<String> = Vec::new();
    let mut file_paths_tried: Vec<String> = Vec::new();
    // nw-393. Accumulated across every bare-name input so the cap that chose
    // the PPR personalization vector is reportable at all. Without it the only
    // seed number any surface could quote was `seeds.len()` — a count of
    // survivors, which agrees with the returned list by construction and so
    // reads identically whether the name had five definitions or five hundred.
    let mut seed_name_tally = SeedNameMatchTally::default();

    for input in inputs {
        if input.starts_with("sym:") || input.starts_with("repo:") {
            // Direct UID lookup.
            match store.lookup_symbol(input) {
                Ok(sym) => seed_uids.push(sym.uid),
                Err(nestweaver_store::StoreError::NotFound) => {
                    // Skip UIDs that don't exist; the caller can handle empty seeds later.
                }
                Err(e) => return Err(anyhow::anyhow!(e)),
            }
        } else if is_file_path(input) && nestweaver_schema::split_file_qualifier(input).is_none() {
            // Resolve all symbols in the file.
            let file_syms = store
                .symbols_in_file(input)
                .map_err(|e| anyhow::anyhow!(e))?;
            if file_syms.is_empty() {
                // Track that we attempted a file-path lookup that returned no symbols.
                file_paths_tried.push(input.clone());
            }
            for sym in file_syms {
                seed_uids.push(sym.uid);
            }
        } else {
            // Exact name first. An ambiguous exact name is a lookup refusal
            // (exit 3), not a substring union that also seeds `ping2`.
            // nw-113: `file::name` narrows the exact name to that file.
            let exact = store
                .lookup_symbols_by_spec(input)
                .map_err(|e| anyhow::anyhow!(e))?;
            match exact.len() {
                0 => {
                    // Name search — take up to `SEED_NAME_MATCH_LIMIT` matches.
                    //
                    // nw-393: the `_page` variant, not the `total`-discarding
                    // `search_symbols_by_name` wrapper. Both run the identical scan;
                    // the wrapper's only difference is that it drops the count on the
                    // floor, and that dropped count is the entire disclosure gap —
                    // the honest number was already computed on every single call.
                    let page = store
                        .search_symbols_by_name_page(
                            input,
                            SEED_NAME_MATCH_LIMIT,
                            &nestweaver_store::SeedResolutionConfig::default(),
                        )
                        .map_err(|e| anyhow::anyhow!(e))?;
                    seed_name_tally.record(&page);
                    for sym in page.symbols {
                        seed_uids.push(sym.uid);
                    }
                }
                1 => {
                    seed_name_tally.record_exact(1);
                    seed_uids.push(exact.into_iter().next().expect("len == 1").uid);
                }
                n => {
                    let listing = exact
                        .iter()
                        .map(|s| {
                            format!("  {} [{}] {}:{}", s.uid, s.kind, s.file_path, s.start_line)
                        })
                        .collect::<Vec<_>>()
                        .join("\n");
                    anyhow::bail!(
                        "Ambiguous: '{input}' matches {n} symbols (pass a UID):\n{listing}"
                    );
                }
            }
        }
    }

    // Deduplicate while preserving order.
    let mut seen = std::collections::HashSet::new();
    seed_uids.retain(|uid| seen.insert(uid.clone()));

    if seed_uids.is_empty() {
        if !file_paths_tried.is_empty() {
            anyhow::bail!(
                "No symbols found in file(s): {}. The file may contain only re-exports or unsupported syntax.",
                file_paths_tried.join(", ")
            );
        }
        anyhow::bail!(
            "No matching symbols found. Try `nestweaver search <term>` to find symbols. This \
             command resolves a NAME (symbol name or file path) — for a natural-language \
             question, run `nestweaver investigate {}` instead, which falls back to full-text \
             search.",
            shell_single_quote_seeds(inputs),
        );
    }

    // Resolve the effective intent: use the caller's override if provided,
    // otherwise auto-detect from the resolved seeds.
    let effective_intent = intent.or_else(|| Some(detect_intent(store, &seed_uids)));

    // Run Personalized PageRank over the code-only scope (preserves the
    // pre-brain behaviour of `nestweaver context`). The unified scope that
    // mixes code + notes is exposed via `nestweaver brain context`.
    let walk = store
        .personalized_pagerank_with_floor(
            &seed_uids,
            0.85,
            20,
            &GraphScope::code_only(),
            effective_intent,
            None,
            CONTEXT_PPR_FLOOR,
            // nw-113 R1: keep enough below-floor rows to refill the whole
            // list the caller asked for (bucketed and bounded by the store).
            limit.unwrap_or(nestweaver_store::PPR_BELOW_FLOOR_KEEP),
        )
        .map_err(|e| anyhow::anyhow!(e))?;
    let SplitWalk {
        ranked: ppr_results,
        pool: refill_pool,
        deep_owners,
        pool_cut,
    } = split_refill_pool(walk, &seed_uids);

    let seed_set: std::collections::HashSet<&str> = seed_uids.iter().map(|s| s.as_str()).collect();

    let mut seeds: Vec<ContextNode> = Vec::new();
    // Every resolved non-seed node, in rank order, before any cap. Its length
    // (once owners are capped) is `connected_total`, counted whether or not
    // the row cap lets a node through. This is the whole of nw-320.
    let mut ranked: Vec<ContextNode> = Vec::new();
    let mut owner_uids: std::collections::HashSet<String> = std::collections::HashSet::new();

    // Batch-fetch all PPR-ranked symbols in a single query to avoid N+1 overhead.
    let ppr_uids: Vec<&str> = ppr_results.iter().map(|(u, _)| u.as_str()).collect();
    let sym_map = store
        .batch_lookup_symbols(&ppr_uids)
        .map_err(|e| anyhow::anyhow!(e))?;

    for (uid, score) in &ppr_results {
        let sym = match sym_map.get(uid.as_str()) {
            Some(s) => s,
            None => continue,
        };

        let node = ContextNode {
            uid: sym.uid.clone(),
            name: sym.display_name().into_owned(),
            kind: sym.kind.to_string(),
            file_path: sym.file_path.clone(),
            start_line: sym.start_line,
            signature: sym.signature.clone(),
            relevance: *score,
        };

        if seed_set.contains(uid.as_str()) {
            seeds.push(node);
        } else {
            if sym.is_module_owner() {
                owner_uids.insert(sym.uid.clone());
            }
            ranked.push(node);
        }
    }
    // nw-113: owners rank after every real symbol and only
    // `CONTEXT_MODULE_OWNER_CAP` are listed; the rest are counted.
    let mut module_owners_omitted =
        rank_module_owners_last(&mut ranked, |node| owner_uids.contains(&node.uid));
    // nw-113: refill the places the hidden owners would have taken with
    // real symbols that scored under the floor, so a helper called at load
    // time from many files keeps its real neighbours.
    let owners_listed = ranked
        .iter()
        .filter(|node| owner_uids.contains(&node.uid))
        .count();
    let (take, refill_available, refill_cut) = refill_count(
        module_owners_omitted + deep_owners,
        ranked.len(),
        limit,
        refill_pool.len(),
        pool_cut,
    );
    let refill = context_nodes(store, &refill_pool[..take])?;
    let mut connected_total = ranked.len() + refill_available;
    insert_refill(&mut ranked, owners_listed, refill);
    let owners_trimmed =
        truncate_counting_owners(&mut ranked, limit, |node| owner_uids.contains(&node.uid));
    module_owners_omitted += owners_trimmed;
    connected_total -= owners_trimmed;
    let connected = ranked;

    // Collect cross-repo links for seed symbols.
    let mut cross_repo_links: Vec<CrossRepoLink> = Vec::new();
    for uid in &seed_uids {
        let refs = store
            .cross_repo_links(uid)
            .map_err(|e| anyhow::anyhow!(e))?;
        for r in refs {
            cross_repo_links.push(CrossRepoLink {
                package: r.target_name,
                link_type: r.link_type,
                confidence: r.confidence,
            });
        }
    }

    Ok(ContextResult {
        seeds,
        connected,
        cross_repo_links,
        // The engine applies whatever cap it was given but does not know what
        // the CALLER meant by it, so it reports nothing here. Callers that
        // impose a cap (the `code_context` tool, the CLI's direct path) set
        // these after deciding whether the extra row they asked for arrived.
        //
        // nw-113 R1: the one cap the engine CAN answer for is the store's
        // below-floor keep. When it withheld real rows this list would have
        // listed, the list is incomplete whatever the caller asked for, so it
        // says so here; `connected_total` already counts those rows.
        limit: None,
        truncated: (refill_cut > 0).then_some(true),
        truncated_by: TruncationCause::resolve(false, refill_cut > 0),
        token_budget: None,
        // `connected_total` is different from the two above: it is not a
        // policy the caller chose, it is a fact only this traversal can
        // observe, so the engine is the only layer that CAN report it.
        connected_total: Some(connected_total),
        module_owners_omitted,
        // nw-393. Same argument as `connected_total`, one layer earlier: the
        // seed cap is the engine's own, no caller states it and no caller can
        // raise it, so the engine is the only layer that can report it — and
        // it is reported unconditionally rather than left for a caller to
        // "decide whether the extra row arrived", because there is no extra
        // row to ask for.
        seed_matches_total: seed_name_tally.total(),
        seed_matches_total_relation: seed_name_tally.total_relation(),
        seeds_truncated: seed_name_tally.truncated(),
        seed_resolution_limit: seed_name_tally.resolved().map(|_| SEED_NAME_MATCH_LIMIT),
    })
}

// ── build_context tests ───────────────────────────────────────────────────────

#[cfg(test)]
mod promote_tests {
    use super::{
        BrainContextResult, BrainNode, promote_member_notes_into_connected,
        promote_member_symbols_into_connected,
    };
    use std::collections::HashSet;

    fn note(uid: &str) -> BrainNode {
        BrainNode {
            uid: uid.to_string(),
            kind: "Note".to_string(),
            title: uid.to_string(),
            location: format!("Projects/x/{uid}.md"),
            relevance: 0.9,
            inline_body: None,
            body_complete: true,
        }
    }

    fn symbol(uid: &str) -> BrainNode {
        BrainNode {
            uid: uid.to_string(),
            kind: "Symbol".to_string(),
            title: uid.to_string(),
            location: format!("src/{uid}.rs"),
            relevance: 0.5,
            inline_body: None,
            body_complete: true,
        }
    }

    // Bug #12: when a project declares repos, its member notes are seeded into
    // PPR (to survive the min_score filter) and therefore land in `seeds`,
    // which is disjoint from `connected` and never rendered. The notes must be
    // surfaced into `connected` so project orientation actually shows them.
    #[test]
    fn promotes_member_notes_from_seeds_into_connected() {
        let mut result = BrainContextResult {
            seeds: vec![note("note:prd"), note("note:status")],
            connected: vec![symbol("sym:handler")],
            unresolved_seeds: vec![],
            expansion_terms: vec![],
            semantic_applied: false,
            semantic_unavailable: None,
            semantic_seed_count: 0,
            degraded_components: vec![],
            ..Default::default()
        };
        let members: HashSet<String> = ["note:prd".to_string(), "note:status".to_string()]
            .into_iter()
            .collect();

        promote_member_notes_into_connected(&mut result, &members);

        let connected_uids: Vec<&str> = result.connected.iter().map(|n| n.uid.as_str()).collect();
        assert!(
            connected_uids.contains(&"note:prd"),
            "member note 'note:prd' must surface in connected; got {connected_uids:?}"
        );
        assert!(
            connected_uids.contains(&"note:status"),
            "member note 'note:status' must surface in connected; got {connected_uids:?}"
        );
    }

    // Non-member seeds (e.g. the project node itself) stay out of connected,
    // and a member note already present is not duplicated.
    #[test]
    fn does_not_duplicate_or_promote_non_members() {
        let mut result = BrainContextResult {
            seeds: vec![note("note:prd"), symbol("proj:x")],
            connected: vec![note("note:prd"), symbol("sym:handler")],
            unresolved_seeds: vec![],
            expansion_terms: vec![],
            semantic_applied: false,
            semantic_unavailable: None,
            semantic_seed_count: 0,
            degraded_components: vec![],
            ..Default::default()
        };
        let members: HashSet<String> = ["note:prd".to_string()].into_iter().collect();

        promote_member_notes_into_connected(&mut result, &members);

        let prd_count = result
            .connected
            .iter()
            .filter(|n| n.uid == "note:prd")
            .count();
        assert_eq!(
            prd_count, 1,
            "already-present member note must not be duplicated"
        );
        assert!(
            !result.connected.iter().any(|n| n.uid == "proj:x"),
            "non-member seed must not be promoted"
        );
    }

    // Wave-5 regression fix: when a project declares repos, the project node's
    // mass fans out across thousands of PROJECT_INCLUDES_SYMBOL edges, leaving
    // each member symbol below the PPR min_score filter. The CLI seeds the
    // top-K member symbols by PageRank to keep them alive, and this helper
    // surfaces them into `connected` (mirror of the notes promotion).
    #[test]
    fn promotes_member_symbols_from_seeds_into_connected() {
        let mut result = BrainContextResult {
            seeds: vec![
                symbol("sym:foo"),
                symbol("sym:bar"),
                note("note:non-member"),
            ],
            connected: vec![note("note:overview")],
            unresolved_seeds: vec![],
            expansion_terms: vec![],
            semantic_applied: false,
            semantic_unavailable: None,
            semantic_seed_count: 0,
            degraded_components: vec![],
            ..Default::default()
        };
        let members: HashSet<String> = ["sym:foo".to_string(), "sym:bar".to_string()]
            .into_iter()
            .collect();

        promote_member_symbols_into_connected(&mut result, &members);

        let connected_uids: Vec<&str> = result.connected.iter().map(|n| n.uid.as_str()).collect();
        assert!(
            connected_uids.contains(&"sym:foo"),
            "member symbol 'sym:foo' must surface in connected; got {connected_uids:?}"
        );
        assert!(
            connected_uids.contains(&"sym:bar"),
            "member symbol 'sym:bar' must surface in connected; got {connected_uids:?}"
        );
        assert!(
            !connected_uids.contains(&"note:non-member"),
            "non-member seed must not be promoted; got {connected_uids:?}"
        );
    }

    #[test]
    fn symbol_promotion_does_not_duplicate_already_connected() {
        let mut result = BrainContextResult {
            seeds: vec![symbol("sym:foo")],
            connected: vec![symbol("sym:foo")],
            unresolved_seeds: vec![],
            expansion_terms: vec![],
            semantic_applied: false,
            semantic_unavailable: None,
            semantic_seed_count: 0,
            degraded_components: vec![],
            ..Default::default()
        };
        let members: HashSet<String> = ["sym:foo".to_string()].into_iter().collect();

        promote_member_symbols_into_connected(&mut result, &members);

        let count = result
            .connected
            .iter()
            .filter(|n| n.uid == "sym:foo")
            .count();
        assert_eq!(count, 1, "already-present member symbol must not duplicate");
    }
}

#[cfg(test)]
mod context_tests {
    use std::fs;

    use super::HybridSearchConfig;
    use super::build_context;
    use crate::index::index_directory_in_memory;

    fn make_test_repo_with_calls() -> (tempfile::TempDir, std::path::PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("repo");
        fs::create_dir_all(&src).unwrap();
        fs::write(
            src.join("main.js"),
            "function greet(name) { return hello(name); }\nfunction hello(name) { return name; }",
        )
        .unwrap();
        fs::write(
            src.join("utils.js"),
            "function formatDate(date) { return date; }",
        )
        .unwrap();
        (dir, src)
    }

    /// `theme.js` exports `fromTemplate`; six style files call it at top
    /// level, and `theme.js` also has two same-file collaborators.
    fn owner_heavy_repo() -> (tempfile::TempDir, std::path::PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("repo");
        fs::create_dir_all(src.join("styles")).unwrap();
        fs::write(
            src.join("theme.js"),
            "function getThemeValue(k) { return k; }\n\
             function getThemeColor(k) { return getThemeValue(k); }\n\
             function fromTemplate(t) { return getThemeColor(t); }\n\
             module.exports = { fromTemplate };\n",
        )
        .unwrap();
        for i in 0..6 {
            fs::write(
                src.join(format!("styles/s{i}.style.js")),
                "const { fromTemplate } = require('../theme');\nexport const dark = fromTemplate({});\n",
            )
            .unwrap();
        }
        (dir, src)
    }

    /// nw-113: owners rank after every real symbol, at most three are listed,
    /// the rest are counted, and each is labelled `path::<module>`.
    #[test]
    fn context_ranks_owners_last_and_caps_them() {
        let (_dir, src) = owner_heavy_repo();
        let (_result, store) =
            index_directory_in_memory(&src, "test", "https://example.com/repo", "abc123").unwrap();
        let result = build_context(&store, &["fromTemplate".to_string()]).unwrap();
        let names: Vec<&str> = result.connected.iter().map(|n| n.name.as_str()).collect();
        let owners: Vec<&str> = names
            .iter()
            .copied()
            .filter(|n| n.ends_with("::<module>"))
            .collect();
        assert_eq!(owners.len(), 3, "{names:?}");
        assert!(
            owners.iter().all(|n| n.starts_with("styles/s")),
            "owners are labelled by path: {names:?}"
        );
        let first_owner = names
            .iter()
            .position(|n| n.ends_with("::<module>"))
            .unwrap();
        assert!(
            names[first_owner..]
                .iter()
                .all(|n| n.ends_with("::<module>")),
            "owners rank after every real symbol: {names:?}"
        );
        assert!(names.contains(&"getThemeColor"), "{names:?}");
        assert_eq!(result.module_owners_omitted, 3, "{result:?}");
        assert!(
            !names.contains(&nestweaver_schema::MODULE_OWNER_NAME),
            "{names:?}"
        );
    }

    /// The labels of `names` that are owners, and whether every owner ranks
    /// after every non-owner.
    fn owners_listed_last(names: &[&str]) -> (usize, bool) {
        let is_owner = |n: &&str| n.ends_with("::<module>");
        let owners = names.iter().filter(|n| is_owner(n)).count();
        let first_owner = names.iter().position(is_owner).unwrap_or(names.len());
        (owners, names[first_owner..].iter().all(is_owner))
    }

    /// nw-113: feature context labels owners by path, ranks them after every
    /// real symbol and lists at most three, counting the rest.
    #[test]
    fn feature_context_ranks_owners_last_and_caps_them() {
        let (_dir, src) = owner_heavy_repo();
        let (_result, store) =
            index_directory_in_memory(&src, "test", "https://example.com/repo", "abc123").unwrap();
        let repo = store.list_repos(None).unwrap().remove(0);
        let feature = crate::config::FeatureConfig {
            name: "theme".to_string(),
            description: None,
            repos: vec![repo.name.clone().unwrap_or(repo.url.clone())],
            entry_points: vec!["fromTemplate".to_string()],
        };
        let result = super::build_feature_context(&store, &feature, &[], &[], None, None).unwrap();
        assert!(result.unmatched_entry_points.is_empty(), "{result:?}");
        let names: Vec<&str> = result.connected.iter().map(|n| n.name.as_str()).collect();
        let (owners, last) = owners_listed_last(&names);
        assert_eq!(owners, 3, "{names:?}");
        assert!(last, "owners rank after every real symbol: {names:?}");
        assert!(
            !names.contains(&nestweaver_schema::MODULE_OWNER_NAME),
            "{names:?}"
        );
        assert_eq!(result.module_owners_omitted, 3, "{result:?}");
    }

    /// nw-113: brain context labels owners by path, ranks them after every
    /// other connected node and lists at most three, counting the rest.
    #[test]
    fn brain_context_ranks_owners_last_and_caps_them() {
        let (_dir, src) = owner_heavy_repo();
        let (_result, store) =
            index_directory_in_memory(&src, "test", "https://example.com/repo", "abc123").unwrap();
        let result = super::build_brain_context(&store, &["fromTemplate".to_string()]).unwrap();
        let titles: Vec<&str> = result.connected.iter().map(|n| n.title.as_str()).collect();
        let (owners, last) = owners_listed_last(&titles);
        assert_eq!(owners, 3, "{titles:?}");
        assert!(last, "owners rank after every other node: {titles:?}");
        assert!(
            !titles.contains(&nestweaver_schema::MODULE_OWNER_NAME),
            "{titles:?}"
        );
        assert_eq!(result.module_owners_omitted, 3, "{result:?}");
    }

    /// nw-113: `symbol` resolves `path::<module>` to that file's owner, and
    /// an ambiguous `<module>` lists every candidate labelled by its path.
    #[test]
    fn symbol_lookup_resolves_and_labels_owners_by_file() {
        let (_dir, src) = owner_heavy_repo();
        let (_result, store) =
            index_directory_in_memory(&src, "test", "https://example.com/repo", "abc123").unwrap();
        match super::lookup_symbol(&store, "s1.style.js::<module>", None).unwrap() {
            super::LookupResult::Found(detail) => {
                assert_eq!(detail.symbol.file_path, "styles/s1.style.js");
                assert!(detail.symbol.is_module_owner());
            }
            _ => panic!("s1.style.js::<module> must resolve"),
        }
        match super::lookup_symbol(&store, "<module>", None).unwrap() {
            super::LookupResult::Ambiguous(candidates) => {
                assert_eq!(candidates.len(), 6);
                for c in &candidates {
                    assert_eq!(c.name, format!("{}::<module>", c.file_path));
                }
            }
            _ => panic!("<module> is ambiguous"),
        }
    }

    /// The hub-of-owners shape: `fromTemplate` is called at load time by
    /// `owners` style files and starts a chain of real collaborators, so
    /// the owners soak up the walk's mass and the deep end of the chain
    /// falls under the PPR score floor.
    fn hub_of_owners_repo(owners: usize) -> (tempfile::TempDir, std::path::PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("repo");
        fs::create_dir_all(src.join("styles")).unwrap();
        fs::write(
            src.join("theme.js"),
            format!(
                "{}function fromTemplate(t) {{ return {}(t); }}\nmodule.exports = {{ fromTemplate }};\n",
                CHAIN
                    .windows(2)
                    .map(|pair| format!("function {}(k) {{ return {}(k); }}\n", pair[0], pair[1]))
                    .chain(std::iter::once(format!(
                        "function {}(k) {{ return k; }}\n",
                        CHAIN[CHAIN.len() - 1]
                    )))
                    .collect::<String>(),
                CHAIN[0]
            ),
        )
        .unwrap();
        for i in 0..owners {
            fs::write(
                src.join(format!("styles/s{i}.style.js")),
                "const { fromTemplate } = require('../theme');\nexport const dark = fromTemplate({});\n",
            )
            .unwrap();
        }
        (dir, src)
    }

    /// A chain long enough that its far end falls under the PPR score floor
    /// once the owners dilute the walk, and stays above it without them.
    const CHAIN: [&str; 20] = [
        "stepA", "stepB", "stepC", "stepD", "stepE", "stepF", "stepG", "stepH", "stepI", "stepJ",
        "stepK", "stepL", "stepM", "stepN", "stepO", "stepP", "stepQ", "stepR", "stepS", "stepT",
    ];

    /// How far down the chain the walk itself reaches with 400 owners. Past
    /// the floor the walk still scores these; further down the push stops.
    /// Without the refill, code context lists only through `stepG` and the
    /// unified scope only through `stepM`.
    const REACHED: usize = 15;

    /// nw-113 final round: when the owner cap hides owners, the connected
    /// list is refilled with real symbols from below the score floor, up to
    /// the limit; owners keep at most three slots, listed last.
    #[test]
    fn context_refills_real_symbols_behind_capped_owners() {
        let (_dir, src) = hub_of_owners_repo(400);
        let (_result, store) =
            index_directory_in_memory(&src, "test", "https://example.com/repo", "abc123").unwrap();
        let result =
            super::build_context_with_intent(&store, &["fromTemplate".to_string()], None, Some(30))
                .unwrap();
        let names: Vec<&str> = result.connected.iter().map(|n| n.name.as_str()).collect();
        for step in &CHAIN[..REACHED] {
            assert!(names.contains(step), "{step} missing: {names:?}");
        }
        let (owners, last) = owners_listed_last(&names);
        assert_eq!(owners, 3, "{names:?}");
        assert!(last, "{names:?}");
        assert_eq!(result.module_owners_omitted, 397, "{result:?}");
        assert!(names.len() <= 30, "{names:?}");
    }

    /// rc-context-noise (B3): interaction memory on an unrelated component
    /// used to teleport PPR mass onto it, and the nw-113 refill then listed
    /// those rows from the head of the below-floor tail.
    #[test]
    fn context_refill_ignores_interaction_only_nodes() {
        let (_dir, src) = hub_of_owners_repo(400);
        fs::write(
            src.join("alien.js"),
            (0..12)
                .map(|i| format!("function alien{i}(k) {{ return alien{}(k); }}\n", i + 1))
                .chain(std::iter::once(
                    "function alien12(k) { return k; }\n".to_string(),
                ))
                .collect::<String>(),
        )
        .unwrap();
        let (_result, store) =
            index_directory_in_memory(&src, "test", "https://example.com/repo", "abc123").unwrap();
        let seeds = ["fromTemplate".to_string()];
        let baseline = super::build_context_with_intent(&store, &seeds, None, Some(30)).unwrap();

        let scores: std::collections::HashMap<String, f64> = store
            .list_embeddable_symbols()
            .unwrap()
            .into_iter()
            .filter(|symbol| symbol.name.starts_with("alien"))
            .map(|symbol| (symbol.uid, 5.0))
            .collect();
        assert_eq!(scores.len(), 13, "fixture must index every alien symbol");
        store.load_interaction_cache(scores);

        let result = super::build_context_with_intent(&store, &seeds, None, Some(30)).unwrap();
        let names: Vec<&str> = result.connected.iter().map(|n| n.name.as_str()).collect();
        assert!(
            !names.iter().any(|name| name.starts_with("alien")),
            "interaction-only rows leaked into context: {names:?}"
        );
        assert_eq!(
            result.connected_total, baseline.connected_total,
            "interaction-only rows must not count toward connected_total"
        );
    }

    /// nw-113 final review Minor 2: a limit that leaves no room for the
    /// listed owners trims them, and counts them in `module_owners_omitted`
    /// rather than in `connected_total`.
    #[test]
    fn context_counts_owners_the_limit_trims() {
        let (_dir, src) = hub_of_owners_repo(400);
        let (_result, store) =
            index_directory_in_memory(&src, "test", "https://example.com/repo", "abc123").unwrap();
        let result =
            super::build_context_with_intent(&store, &["fromTemplate".to_string()], None, Some(5))
                .unwrap();
        let names: Vec<&str> = result.connected.iter().map(|n| n.name.as_str()).collect();
        assert_eq!(names.len(), 5, "{names:?}");
        assert!(
            !names.iter().any(|n| n.ends_with("::<module>")),
            "{names:?}"
        );
        assert_eq!(result.module_owners_omitted, 400, "{result:?}");
        let total = result.connected_total.unwrap();
        assert!(total > 5, "{total}");
        let unlimited =
            super::build_context_with_intent(&store, &["fromTemplate".to_string()], None, None)
                .unwrap();
        assert_eq!(
            unlimited.connected_total.unwrap(),
            total + 3,
            "trimmed owners leave the total: {unlimited:?}"
        );
    }

    /// nw-113 R1: a star where the hub reaches `per_kind` `<module>` owners
    /// and `per_kind` real symbols, all under the score floor. Owner edges
    /// are a little stronger, so a cut that does not tell them apart fills
    /// its budget with owners. Returns the store and the hub's UID.
    fn owner_star(per_kind: usize) -> (nestweaver_store::GraphStore, String) {
        use nestweaver_schema::uid::symbol_uid;
        let repo = "repo:t:1";
        let sym = |uid: String, name: &str, path: String, owner: bool| nestweaver_schema::Symbol {
            uid,
            name: name.to_string(),
            kind: if owner {
                nestweaver_schema::SymbolKind::Module
            } else {
                nestweaver_schema::SymbolKind::Function
            },
            repo_uid: repo.to_string(),
            file_path: path,
            start_line: 1,
            end_line: 1,
            signature: String::new(),
            summary: None,
            content_hash: "hash".to_string(),
            embedding: None,
            pagerank_score: None,
            is_entry_point: owner,
            entry_point_kind: owner.then_some(nestweaver_schema::EntryPointKind::ModuleInit),
            visibility: nestweaver_schema::Visibility::Inferred,
            type_info: None,
            framework_hint: None,
            canonical_id: None,
        };
        let edge = |source: &str, target: &str, confidence: f32| nestweaver_schema::ResolvedEdge {
            source_uid: source.to_string(),
            target_uid: target.to_string(),
            edge_type: nestweaver_schema::EdgeType::Calls,
            confidence,
            link_type: None,
            evidence: Vec::new(),
        };
        let hub = symbol_uid(repo, "src/hub.js", "hub", 1);
        let mut symbols = vec![sym(hub.clone(), "hub", "src/hub.js".into(), false)];
        let mut edges = Vec::new();
        for i in 0..per_kind {
            let path = format!("src/f{i}.js");
            let owner = symbol_uid(repo, &path, nestweaver_schema::MODULE_OWNER_NAME, 1);
            let real = symbol_uid(repo, &path, &format!("real_{i}"), 2);
            symbols.push(sym(
                owner.clone(),
                nestweaver_schema::MODULE_OWNER_NAME,
                path.clone(),
                true,
            ));
            symbols.push(sym(real.clone(), &format!("real_{i}"), path, false));
            edges.push(edge(&hub, &owner, 1.0));
            edges.push(edge(&hub, &real, 0.9));
        }
        let store = nestweaver_store::GraphStore::in_memory().unwrap();
        store.batch_insert_symbols(&symbols).unwrap();
        store.batch_insert_edges(&edges).unwrap();
        (store, hub)
    }

    fn real_listed(result: &super::ContextResult) -> usize {
        result
            .connected
            .iter()
            .filter(|node| node.name.starts_with("real_"))
            .count()
    }

    /// nw-113 R1: the below-floor keep follows the requested limit, so a
    /// limit past `PPR_BELOW_FLOOR_KEEP` lists every real caller, as 12.0.4
    /// did, and the list is complete.
    #[test]
    fn context_keep_follows_the_requested_limit() {
        let per_kind = 2_500;
        let (store, hub) = owner_star(per_kind);
        let result =
            super::build_context_with_intent(&store, std::slice::from_ref(&hub), None, Some(3_000))
                .unwrap();
        assert_eq!(
            real_listed(&result),
            per_kind,
            "{} listed",
            result.connected.len()
        );
        assert_ne!(result.truncated, Some(true), "{:?}", result.connected_total);
        assert_eq!(result.truncated_by, None);
        assert_eq!(result.connected_total, Some(per_kind));
    }

    /// nw-113 R1: with no limit the keep stays at `PPR_BELOW_FLOOR_KEEP`;
    /// when it had to cut real rows the refill wanted, the result says so
    /// rather than claiming a complete list.
    #[test]
    fn context_discloses_real_rows_the_below_floor_keep_cut() {
        let per_kind = 2_500;
        let (store, hub) = owner_star(per_kind);
        let result =
            super::build_context_with_intent(&store, std::slice::from_ref(&hub), None, None)
                .unwrap();
        assert_eq!(
            real_listed(&result),
            nestweaver_store::PPR_BELOW_FLOOR_KEEP,
            "{} listed",
            result.connected.len()
        );
        assert_eq!(result.truncated, Some(true), "{:?}", result.connected_total);
        assert_eq!(result.truncated_by, Some(super::TruncationCause::Limit));
        assert_eq!(result.connected_total, Some(per_kind));
    }

    /// The same refill on feature context.
    #[test]
    fn feature_context_refills_real_symbols_behind_capped_owners() {
        let (_dir, src) = hub_of_owners_repo(400);
        let (_result, store) =
            index_directory_in_memory(&src, "test", "https://example.com/repo", "abc123").unwrap();
        let repo = store.list_repos(None).unwrap().remove(0);
        let feature = crate::config::FeatureConfig {
            name: "theme".to_string(),
            description: None,
            repos: vec![repo.name.clone().unwrap_or(repo.url.clone())],
            entry_points: vec!["fromTemplate".to_string()],
        };
        let result =
            super::build_feature_context(&store, &feature, &[], &[], None, Some(30)).unwrap();
        let names: Vec<&str> = result.connected.iter().map(|n| n.name.as_str()).collect();
        for step in &CHAIN[..REACHED] {
            assert!(names.contains(step), "{step} missing: {names:?}");
        }
        let (owners, last) = owners_listed_last(&names);
        assert_eq!(owners, 3, "{names:?}");
        assert!(last, "{names:?}");
    }

    /// The same refill on brain context, which has no engine-side limit: it
    /// returns enough real candidates for any caller limit the owners would
    /// have filled.
    #[test]
    fn brain_context_refills_real_symbols_behind_capped_owners() {
        let (_dir, src) = hub_of_owners_repo(400);
        let (_result, store) =
            index_directory_in_memory(&src, "test", "https://example.com/repo", "abc123").unwrap();
        let result = super::build_brain_context(&store, &["fromTemplate".to_string()]).unwrap();
        let titles: Vec<&str> = result.connected.iter().map(|n| n.title.as_str()).collect();
        for step in &CHAIN[..REACHED] {
            assert!(titles.contains(step), "{step} missing: {titles:?}");
        }
        let (owners, last) = owners_listed_last(&titles);
        assert_eq!(owners, 3, "{titles:?}");
        assert!(last, "{titles:?}");
    }

    /// The very hot hub of the final review's I1 probe: `hub` is imported
    /// and called at load time by `files` files, each of which also has a
    /// real caller `h<i>`. At 3,000 files the owners push every caller,
    /// themselves included, under the PPR score floor.
    fn very_hot_hub_repo(files: usize) -> (tempfile::TempDir, std::path::PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("repo");
        fs::create_dir_all(src.join("f")).unwrap();
        fs::write(
            src.join("hub.js"),
            "function hub() { return 1; }\nmodule.exports = { hub };\n",
        )
        .unwrap();
        for i in 0..files {
            fs::write(
                src.join(format!("f/f{i}.js")),
                format!(
                    "const {{ hub }} = require('../hub');\nhub();\n\
                     function h{i}() {{ return hub(); }}\nmodule.exports = {{ h{i} }};\n"
                ),
            )
            .unwrap();
        }
        (dir, src)
    }

    /// nw-113 final review I1: when owners push every node under the floor,
    /// the owner cap hides nothing, yet code, feature and brain context
    /// must still fill their lists with the hub's real callers.
    #[test]
    fn contexts_refill_a_very_hot_hub_whose_owners_sink_under_the_floor() {
        let (_dir, src) = very_hot_hub_repo(3_000);
        let (_result, store) =
            index_directory_in_memory(&src, "test", "https://example.com/repo", "abc123").unwrap();
        let real_callers = |names: Vec<&str>| {
            names
                .iter()
                .filter(|n| n.starts_with('h') && n[1..].parse::<usize>().is_ok())
                .count()
        };

        let code =
            super::build_context_with_intent(&store, &["hub".to_string()], None, Some(20)).unwrap();
        let names: Vec<&str> = code.connected.iter().map(|n| n.name.as_str()).collect();
        assert_eq!(names.len(), 20, "{names:?}");
        assert!(real_callers(names.clone()) >= 17, "{names:?}");
        assert!(
            code.connected_total.unwrap() > 20,
            "more callers than listed: {:?}",
            code.connected_total
        );

        let repo = store.list_repos(None).unwrap().remove(0);
        let feature = crate::config::FeatureConfig {
            name: "hub".to_string(),
            description: None,
            repos: vec![repo.name.clone().unwrap_or(repo.url.clone())],
            entry_points: vec!["hub".to_string()],
        };
        let feat =
            super::build_feature_context(&store, &feature, &[], &[], None, Some(20)).unwrap();
        let names: Vec<&str> = feat.connected.iter().map(|n| n.name.as_str()).collect();
        assert_eq!(names.len(), 20, "{names:?}");
        assert!(real_callers(names.clone()) >= 17, "{names:?}");

        let brain = super::build_brain_context(&store, &["hub".to_string()]).unwrap();
        let titles: Vec<&str> = brain.connected.iter().map(|n| n.title.as_str()).collect();
        assert!(
            real_callers(titles.clone()) >= 30,
            "{} {titles:?}",
            titles.len()
        );
    }

    #[test]
    fn proportional_retrieval_weights_preserve_fused_scores_and_priors() {
        let (dir, src) = hub_of_owners_repo(20);
        let (_, store) =
            index_directory_in_memory(&src, "test", "https://example.com/repo", "abc123").unwrap();
        let tantivy =
            nestweaver_store::TantivyIndex::open_or_create(&dir.path().join("t")).unwrap();
        let priors = crate::config::RankingConfig {
            dampen: vec![crate::config::GlobRule {
                glob: "**".into(),
                multiplier: 0.6,
            }],
            ..Default::default()
        };
        let run = |weights: [f64; 3]| {
            let config = HybridSearchConfig {
                weight_ppr: weights[0],
                weight_bm25: weights[1],
                weight_semantic: weights[2],
                ..Default::default()
            };
            let mut result = super::build_brain_context_hybrid(
                &store,
                &["fromTemplate".to_string()],
                Some(&tantivy),
                &config,
                None,
                None,
            )
            .unwrap();
            super::apply_ranking_priors(&mut result.seeds, &priors);
            super::apply_ranking_priors(&mut result.connected, &priors);
            result
                .seeds
                .into_iter()
                .chain(result.connected)
                .map(|node| (node.uid, node.relevance))
                .collect::<Vec<_>>()
        };
        let baseline = run([0.4, 0.25, 0.35]);
        let scaled = run([0.8, 0.5, 0.7]);
        assert!(!baseline.is_empty());
        assert_eq!(baseline.len(), scaled.len());
        for ((uid, score), (other, other_score)) in baseline.iter().zip(scaled.iter()) {
            assert_eq!(uid, other);
            assert!((score - other_score).abs() < 1e-12);
        }
    }

    /// nw-113 final review Minor 1: a refill candidate that the semantic
    /// leg already put in `connected` is not listed a second time.
    #[test]
    fn brain_context_refill_skips_nodes_another_leg_already_listed() {
        struct FixedEmbed;
        impl super::EmbedQueryFn for FixedEmbed {
            fn embed_query(&self, _text: &str) -> anyhow::Result<Vec<f32>> {
                Ok(vec![1.0, 0.0, 0.0, 0.0])
            }
        }
        let (dir, src) = hub_of_owners_repo(400);
        let (_result, store) =
            index_directory_in_memory(&src, "test", "https://example.com/repo", "abc123").unwrap();
        // `stepN` is past the unified scope's floor, so it is in the refill
        // pool; an embedding equal to the query's makes the semantic leg
        // list it too.
        let step_n = store.lookup_symbols_by_name("stepN").unwrap().remove(0).uid;
        assert!(store.add_embedding(&step_n, vec![1.0, 0.0, 0.0, 0.0]));
        // Fused, not seeded: the semantic hit reaches `connected` as a
        // non-seed through the fusion, which needs a BM25 index (empty here).
        let tantivy =
            nestweaver_store::TantivyIndex::open_or_create(&dir.path().join("t")).unwrap();
        let config = HybridSearchConfig {
            always_blend_semantic: false,
            ..HybridSearchConfig::default()
        };
        let result = super::build_brain_context_hybrid(
            &store,
            &["fromTemplate".to_string()],
            Some(&tantivy),
            &config,
            None,
            Some(&FixedEmbed),
        )
        .unwrap();
        let titles: Vec<&str> = result.connected.iter().map(|n| n.title.as_str()).collect();
        assert!(result.semantic_applied, "{:?}", result.semantic_unavailable);
        assert!(titles.contains(&"stepN"), "{titles:?}");
        let mut seen = std::collections::HashSet::new();
        for node in &result.connected {
            assert!(
                seen.insert(node.uid.as_str()),
                "{} twice: {titles:?}",
                node.title
            );
        }
    }

    /// `owner_heavy_repo` plus a class whose method name is shared with a
    /// free function, so `Class::method` has something to narrow.
    fn qualified_seed_repo() -> (tempfile::TempDir, std::path::PathBuf) {
        let (dir, src) = owner_heavy_repo();
        fs::write(
            src.join("hub.js"),
            "class Hub { makeListener() { return 1; } }\n\
             function makeListener() { return 2; }\n\
             module.exports = { Hub, makeListener };\n",
        )
        .unwrap();
        (dir, src)
    }

    /// nw-113 final round: brain context accepts `path::name`,
    /// `path::<module>` and `Class::method` seeds through the strict
    /// resolver, including the owner labels it prints itself.
    #[test]
    fn brain_context_resolves_qualified_seeds() {
        let (_dir, src) = qualified_seed_repo();
        let (_result, store) =
            index_directory_in_memory(&src, "test", "https://example.com/repo", "abc123").unwrap();
        for (spec, want) in [
            (
                "styles/s2.style.js::<module>",
                "styles/s2.style.js::<module>",
            ),
            ("theme.js::fromTemplate", "fromTemplate"),
            ("Hub::makeListener", "makeListener"),
        ] {
            let result = super::build_brain_context(&store, &[spec.to_string()])
                .unwrap_or_else(|e| panic!("{spec}: {e:#}"));
            let seeds: Vec<(&str, &str)> = result
                .seeds
                .iter()
                .map(|n| (n.title.as_str(), n.kind.as_str()))
                .collect();
            assert_eq!(seeds.len(), 1, "{spec}: {seeds:?}");
            assert_eq!(seeds[0].0, want, "{spec}: {seeds:?}");
        }
        let hub = super::build_brain_context(&store, &["Hub::makeListener".to_string()]).unwrap();
        assert_eq!(hub.seeds[0].kind, "Symbol/Method", "{:?}", hub.seeds);
        let miss = super::build_brain_context(&store, &["Nope::makeListener".to_string()])
            .expect_err("a qualifier naming nothing is not found");
        assert!(
            format!("{miss:#}").starts_with("No seeds resolved."),
            "{miss:#}"
        );
    }

    /// nw-113 final round: feature entry points accept qualified names.
    #[test]
    fn feature_context_resolves_qualified_entry_points() {
        let (_dir, src) = qualified_seed_repo();
        let (_result, store) =
            index_directory_in_memory(&src, "test", "https://example.com/repo", "abc123").unwrap();
        let repo = store.list_repos(None).unwrap().remove(0);
        let feature = crate::config::FeatureConfig {
            name: "theme".to_string(),
            description: None,
            repos: vec![repo.name.clone().unwrap_or(repo.url.clone())],
            entry_points: vec![
                "styles/s2.style.js::<module>".to_string(),
                "Hub::makeListener".to_string(),
            ],
        };
        let result = super::build_feature_context(&store, &feature, &[], &[], None, None).unwrap();
        assert!(result.unmatched_entry_points.is_empty(), "{result:?}");
        let mut seeds: Vec<(&str, &str)> = result
            .seeds
            .iter()
            .map(|n| (n.name.as_str(), n.kind.as_str()))
            .collect();
        seeds.sort();
        assert_eq!(
            seeds,
            [
                ("makeListener", "Method"),
                ("styles/s2.style.js::<module>", "Module")
            ]
        );
    }

    /// nw-113 final round: `symbol --json` keeps each neighbour's raw
    /// `name` and adds a labelled `display_name`, so an owner caller reads
    /// `path::<module>` there as on every other surface; the payload still
    /// deserializes (the daemon route reads it back).
    #[test]
    fn symbol_detail_json_labels_owner_neighbours() {
        let (_dir, src) = owner_heavy_repo();
        let (_result, store) =
            index_directory_in_memory(&src, "test", "https://example.com/repo", "abc123").unwrap();
        let super::LookupResult::Found(detail) =
            super::lookup_symbol(&store, "fromTemplate", None).unwrap()
        else {
            panic!("fromTemplate resolves")
        };
        let json = serde_json::to_value(&*detail).unwrap();
        let owner = json["callers"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["name"] == nestweaver_schema::MODULE_OWNER_NAME)
            .unwrap_or_else(|| panic!("{json}"));
        assert_eq!(
            owner["display_name"],
            format!("{}::<module>", owner["file_path"].as_str().unwrap())
        );
        assert_eq!(json["symbol"]["display_name"], "fromTemplate");
        // 12.1.1 (B5): the owner looked up itself reads the same way: raw
        // `name`, labelled `display_name`.
        let owner_path = owner["file_path"].as_str().unwrap().to_string();
        let super::LookupResult::Found(owner_detail) =
            super::lookup_symbol(&store, &format!("{owner_path}::<module>"), None).unwrap()
        else {
            panic!("{owner_path}::<module> resolves")
        };
        let owner_json = serde_json::to_value(&*owner_detail).unwrap();
        assert_eq!(owner_json["symbol"]["name"], "<module>", "{owner_json}");
        assert_eq!(
            owner_json["symbol"]["display_name"],
            format!("{owner_path}::<module>"),
            "{owner_json}"
        );
        let back: super::SymbolDetail = serde_json::from_value(json).unwrap();
        assert_eq!(back.callers.len(), detail.callers.len());
    }

    /// nw-113 final round: a `symbol` miss gets the same suggestions as
    /// `impact`; a UID miss gets none.
    #[test]
    fn symbol_lookup_suggestions_match_impact() {
        let (_dir, src) = qualified_seed_repo();
        let (_result, store) =
            index_directory_in_memory(&src, "test", "https://example.com/repo", "abc123").unwrap();
        assert_eq!(
            super::symbol_lookup_suggestions(&store, "nope.js::fromTemplate", None),
            ["theme.js::fromTemplate"]
        );
        assert_eq!(
            super::symbol_lookup_suggestions(&store, "Wrong::makeListener", None),
            ["hub.js::Hub::makeListener", "hub.js::makeListener"]
        );
        assert!(super::symbol_lookup_suggestions(&store, "sym:repo:x:1", None).is_empty());
    }

    /// nw-113: `path::<module>` seeds context with that file's owner.
    #[test]
    fn context_seeds_a_file_qualified_owner() {
        let (_dir, src) = owner_heavy_repo();
        let (_result, store) =
            index_directory_in_memory(&src, "test", "https://example.com/repo", "abc123").unwrap();
        for spec in ["styles/s2.style.js::<module>", "s2.style.js::<module>"] {
            let result = build_context(&store, &[spec.to_string()]).unwrap();
            let seeds: Vec<&str> = result.seeds.iter().map(|n| n.name.as_str()).collect();
            assert_eq!(seeds, ["styles/s2.style.js::<module>"], "{spec}");
        }
    }

    #[test]
    fn build_context_resolves_symbol_names() {
        let (_dir, src) = make_test_repo_with_calls();
        let (_result, store) =
            index_directory_in_memory(&src, "test", "https://example.com/repo", "abc123").unwrap();

        let result = build_context(&store, &["greet".to_string()]).unwrap();

        assert!(!result.seeds.is_empty(), "seeds should be populated");
        let seed_names: Vec<&str> = result.seeds.iter().map(|s| s.name.as_str()).collect();
        assert!(
            seed_names.contains(&"greet"),
            "greet should be a seed; seeds: {seed_names:?}"
        );
    }

    #[test]
    fn build_context_resolves_file_paths() {
        let (_dir, src) = make_test_repo_with_calls();
        let (_result, store) =
            index_directory_in_memory(&src, "test", "https://example.com/repo", "abc123").unwrap();

        // Find the actual file_path stored for a symbol in utils.js.
        let search = store
            .search_symbols_by_name(
                "formatDate",
                1,
                &nestweaver_store::SeedResolutionConfig::default(),
            )
            .unwrap();
        if search.is_empty() {
            // Parser may not have indexed this file — skip rather than fail.
            return;
        }
        let file_path = search[0].file_path.clone();

        let result = build_context(&store, std::slice::from_ref(&file_path)).unwrap();

        assert!(
            !result.seeds.is_empty(),
            "symbols in {file_path} should appear as seeds"
        );
        assert!(
            result.seeds.iter().all(|n| n.file_path == file_path),
            "all seeds should come from the seeded file"
        );
    }

    #[test]
    fn build_context_not_found_returns_error() {
        let (_dir, src) = make_test_repo_with_calls();
        let (_result, store) =
            index_directory_in_memory(&src, "test", "https://example.com/repo", "abc123").unwrap();

        let err = build_context(&store, &["zzz_no_such_symbol_xyz".to_string()])
            .unwrap_err()
            .to_string();

        assert!(
            err.contains("No matching symbols"),
            "expected 'No matching symbols' error; got: {err}"
        );
    }

    #[test]
    fn build_context_refuses_ambiguous_exact_ping() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("repo");
        fs::create_dir_all(&src).unwrap();
        fs::write(
            src.join("lib.js"),
            "export function ping() { return 1; }\nexport function ping2() { return 2; }\n",
        )
        .unwrap();
        fs::write(src.join("lib.py"), "def ping():\n    return 1\n").unwrap();
        let (_result, store) =
            index_directory_in_memory(&src, "test", "https://example.com/repo", "abc123").unwrap();

        let exact = store.lookup_symbols_by_name("ping").unwrap();
        assert!(
            exact.len() >= 2,
            "fixture must index two exact ping symbols; got {exact:?}"
        );

        let message = build_context(&store, &["ping".to_string()])
            .expect_err("ambiguous exact ping must refuse, not union every ping as seeds")
            .to_string();
        assert!(
            message.contains("Ambiguous"),
            "ambiguous exact name must say so: {message}"
        );
    }

    /// nw-446 (criteria 1-3): `context`'s not-found message must name
    /// `investigate` as the command for a natural-language question,
    /// carrying the user's ACTUAL argument so the remedy is copy-pasteable
    /// rather than a generic pointer (owner decision Q2, no auto-routing).
    #[test]
    fn build_context_not_found_names_investigate_for_questions() {
        let (_dir, src) = make_test_repo_with_calls();
        let (_result, store) =
            index_directory_in_memory(&src, "test", "https://example.com/repo", "abc123").unwrap();

        let question = "how does greet decide to say hello";
        let err = build_context(&store, &[question.to_string()])
            .unwrap_err()
            .to_string();

        // Counterweight: the existing disclosure (what was tried, and the
        // `search` remedy) must survive — this must not become a message
        // that merely mentions `investigate` while dropping the honest
        // "here's what I tried" text.
        assert!(
            err.contains("No matching symbols"),
            "expected the existing disclosure to survive; got: {err}"
        );
        assert!(
            err.contains("`nestweaver search <term>`"),
            "expected the existing search remedy to survive; got: {err}"
        );
        assert!(
            err.contains("`nestweaver investigate '"),
            "expected a backtick-quoted, copy-pasteable investigate remedy; got: {err}"
        );
        assert!(
            err.contains(question),
            "expected the remedy to embed the user's actual argument verbatim; got: {err}"
        );
    }

    /// Counterweight to the seed-quoting shape: a seed containing a single
    /// quote must not break the copy-pasteable remedy (nw-446, owner
    /// decision Q2's shell-quoting requirement).
    #[test]
    fn build_context_not_found_remedy_escapes_embedded_single_quotes() {
        let (_dir, src) = make_test_repo_with_calls();
        let (_result, store) =
            index_directory_in_memory(&src, "test", "https://example.com/repo", "abc123").unwrap();

        let question = "what's the daemon's reindex trigger";
        let err = build_context(&store, &[question.to_string()])
            .unwrap_err()
            .to_string();

        assert!(
            err.contains(r"what'\''s the daemon'\''s reindex trigger"),
            "expected embedded single quotes to be POSIX-escaped ('\\''); got: {err}"
        );
    }

    /// nw-446, review fix #1: a query that itself starts with `-` (e.g.
    /// "-x") would be parsed by clap as an OPTION rather than the
    /// positional `query`, even single-quoted — quoting is a shell concept,
    /// invisible to clap once the shell hands over argv. `--` (clap's
    /// end-of-options marker, already skipped by the nw-334 remedy sweep)
    /// must be inserted so the printed remedy is actually pasteable.
    #[test]
    fn investigate_hint_for_a_leading_hyphen_query_uses_double_dash() {
        let (_dir, src) = make_test_repo_with_calls();
        let (_result, store) =
            index_directory_in_memory(&src, "test", "https://example.com/repo", "abc123").unwrap();

        let err = build_context(&store, &["-x".to_string()])
            .unwrap_err()
            .to_string();

        assert!(
            err.contains("`nestweaver investigate -- '-x'`"),
            "a leading-hyphen query must get clap's `--` end-of-options marker; got: {err}"
        );

        // Counterweight: an ordinary query must not gain a `--` it doesn't need.
        let ordinary_err = build_context(&store, &["zzz_no_such_symbol_xyz".to_string()])
            .unwrap_err()
            .to_string();
        assert!(
            !ordinary_err.contains(" -- '"),
            "an ordinary query must not be given `--`; got: {ordinary_err}"
        );
    }

    /// nw-446, review fix #2: an overlong query would turn the remedy into a
    /// wall of text instead of a pasteable one-liner; past
    /// `INVESTIGATE_HINT_MAX_CHARS` it falls back to a generic placeholder
    /// so the remedy stays a TEMPLATE.
    #[test]
    fn investigate_hint_truncates_an_overlong_query_to_a_placeholder() {
        let (_dir, src) = make_test_repo_with_calls();
        let (_result, store) =
            index_directory_in_memory(&src, "test", "https://example.com/repo", "abc123").unwrap();

        let long_query = "why does this keep happening ".repeat(10);
        assert!(
            long_query.chars().count() > 200,
            "fixture must actually exceed the cap to exercise the fallback"
        );
        let err = build_context(&store, std::slice::from_ref(&long_query))
            .unwrap_err()
            .to_string();

        assert!(
            err.contains("`nestweaver investigate '<your question>'`"),
            "an overlong query must fall back to the generic placeholder; got: {err}"
        );
        assert!(
            !err.contains(long_query.trim()),
            "the overlong query must not be embedded verbatim; got: {err}"
        );

        // Counterweight: a short query is still embedded verbatim.
        let short_err = build_context(&store, &["a short question".to_string()])
            .unwrap_err()
            .to_string();
        assert!(
            short_err.contains("`nestweaver investigate 'a short question'`"),
            "a short query must still be embedded verbatim; got: {short_err}"
        );
    }
}

// ── Feature context ───────────────────────────────────────────────────────────

/// Information about a feature bundle.
#[derive(Debug, Serialize)]
pub struct FeatureInfo {
    pub name: String,
    pub description: Option<String>,
    pub repos: Vec<String>,
}

/// A declared cross-repo link surfaced in a feature context result.
#[derive(Debug, Serialize)]
pub struct LinkInfo {
    pub from: String,
    pub to: String,
    pub link_type: String,
    pub description: Option<String>,
}

/// Full result returned by `build_feature_context`.
#[derive(Debug, Serialize)]
pub struct FeatureContextResult {
    pub feature: FeatureInfo,
    pub links: Vec<LinkInfo>,
    pub seeds: Vec<ContextNode>,
    pub connected: Vec<ContextNode>,
    pub unmatched_entry_points: Vec<String>,
    /// How many connected symbols MATCHED, before the cap.
    ///
    /// Where else does nw-320's property need to hold? Here: this builder caps
    /// `connected` with the same `else if connected.len() < effective_limit`
    /// and reported no total at all, so `feature-context --limit N` had the
    /// identical defect one screen away from the one that was reported.
    #[serde(default, rename = "total", skip_serializing_if = "Option::is_none")]
    pub connected_total: Option<usize>,
    /// The same disclosure `ContextResult` carries, for the same reason.
    ///
    /// Where else does nw-259(a)'s property need to hold? Here. `context
    /// --feature` runs through the SAME CLI arm and applies the SAME two caps
    /// — `--limit` here, `--token-budget` in the caller — and reported neither
    /// a `truncated` flag nor a cause, so a budget-cut feature context
    /// rendered byte-identically to a complete one on both routes. `total` was
    /// the only clue, and it says nothing about which knob to turn.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub truncated: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub truncated_by: Option<TruncationCause>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token_budget: Option<usize>,
    /// nw-113: connected `<module>` owners left out by
    /// [`CONTEXT_MODULE_OWNER_CAP`], as on [`ContextResult`].
    #[serde(default, skip_serializing_if = "is_zero_usize")]
    pub module_owners_omitted: usize,
    /// nw-674: declared `repos` that did not resolve cleanly, so a feature
    /// scoped to fewer repos than declared says so.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub repo_issues: Vec<crate::project::ProjectRepoIssue>,
}

/// Build a task-focused context for a declared feature bundle.
///
/// 1. Loads all repos and resolves feature.repos names to repo_uids through
///    [`crate::project::resolve_declared_repo`] — the resolver project
///    membership uses (alias, path/url, stored name, checkout directory,
///    URL basename).
/// 2. Resolves all `feature.entry_points` using exact name match, filtered to feature repos.
/// 3. Runs Personalized PageRank from those seeds.
/// 4. Returns seeds, connected symbols, declared links, and any unmatched entry points.
pub fn build_feature_context(
    store: &GraphStore,
    feature: &FeatureConfig,
    links: &[LinkConfig],
    repo_configs: &[RepoConfig],
    intent: Option<QueryIntent>,
    limit: Option<usize>,
) -> Result<FeatureContextResult, anyhow::Error> {
    // Resolve feature repo names to repo_uids.
    let all_repos = store.list_repos(None).map_err(|e| anyhow::anyhow!(e))?;
    // nw-674: the SAME resolver project membership uses. This had its own
    // display-name/alias-url match, so `feature.repos = ["shot-insights-web-app"]`
    // (the checkout directory, indexed as `web-app`) scoped entry points to
    // nothing — and an ambiguous generic name is rejected here as there.
    let mut feature_repo_uids: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut repo_issues: Vec<crate::project::ProjectRepoIssue> = Vec::new();
    for declared in &feature.repos {
        let found = crate::project::resolve_declared_repo(declared, repo_configs, &all_repos);
        repo_issues.extend(crate::project::ProjectRepoIssue::from_match(
            &feature.name,
            declared,
            &found,
        ));
        feature_repo_uids.extend(found.attached().iter().map(|r| r.uid.clone()));
    }
    for issue in &repo_issues {
        tracing::warn!("feature repo did not resolve cleanly: {issue}");
    }

    let mut seed_uids: Vec<String> = Vec::new();
    let mut unmatched_entry_points: Vec<String> = Vec::new();

    for entry_point in &feature.entry_points {
        // Use exact name match, then filter to feature repos only.
        // nw-113: `path::name` and `Class::method` narrow through the same
        // strict resolver as `context` and `impact`.
        let matches = store
            .lookup_symbols_by_spec(entry_point)
            .map_err(|e| anyhow::anyhow!(e))?;
        // nw-674: unscoped ONLY when nothing is indexed at all. Keying this on
        // an empty RESOLVED set meant a feature whose every declared repo
        // failed to resolve silently widened to every repo in the instance.
        let scoped: Vec<_> = if all_repos.is_empty() {
            matches
        } else {
            matches
                .into_iter()
                .filter(|s| feature_repo_uids.contains(&s.repo_uid))
                .collect()
        };
        if scoped.is_empty() {
            unmatched_entry_points.push(entry_point.clone());
        }
        for sym in scoped {
            seed_uids.push(sym.uid);
        }
    }

    // Warn about unmatched entry points but don't fail yet.
    for ep in &unmatched_entry_points {
        tracing::warn!(
            "entry point '{}' not found in feature '{}' repos",
            ep,
            feature.name
        );
    }

    // Deduplicate while preserving order.
    let mut seen = std::collections::HashSet::new();
    seed_uids.retain(|uid| seen.insert(uid.clone()));

    if seed_uids.is_empty() {
        let issues = if repo_issues.is_empty() {
            String::new()
        } else {
            format!(
                "; declared repo issues: {}",
                repo_issues
                    .iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
                    .join("; ")
            )
        };
        anyhow::bail!(
            "No symbols found for feature '{}' entry points: {:?}{issues}",
            feature.name,
            feature.entry_points
        );
    }

    let walk = store
        .personalized_pagerank_with_floor(
            &seed_uids,
            0.85,
            20,
            &GraphScope::unified(),
            intent,
            None,
            CONTEXT_PPR_FLOOR,
            // nw-113 R1: keep enough below-floor rows to refill the whole
            // list the caller asked for (bucketed and bounded by the store).
            limit.unwrap_or(nestweaver_store::PPR_BELOW_FLOOR_KEEP),
        )
        .map_err(|e| anyhow::anyhow!(e))?;
    let SplitWalk {
        ranked: ppr_scores,
        pool: refill_pool,
        deep_owners,
        pool_cut,
    } = split_refill_pool(walk, &seed_uids);

    let seed_set: std::collections::HashSet<&str> = seed_uids.iter().map(|s| s.as_str()).collect();
    let mut seeds: Vec<ContextNode> = Vec::new();
    let mut ranked: Vec<ContextNode> = Vec::new();
    let mut owner_uids: std::collections::HashSet<String> = std::collections::HashSet::new();

    let ppr_uids: Vec<&str> = ppr_scores.iter().map(|(u, _)| u.as_str()).collect();
    let sym_map = store
        .batch_lookup_symbols(&ppr_uids)
        .map_err(|e| anyhow::anyhow!(e))?;

    for (uid, score) in &ppr_scores {
        let sym = match sym_map.get(uid.as_str()) {
            Some(s) => s,
            None => continue,
        };
        let node = ContextNode {
            uid: sym.uid.clone(),
            name: sym.display_name().into_owned(),
            kind: sym.kind.to_string(),
            file_path: sym.file_path.clone(),
            start_line: sym.start_line,
            signature: sym.signature.clone(),
            relevance: *score,
        };
        if seed_set.contains(uid.as_str()) {
            seeds.push(node);
        } else {
            if sym.is_module_owner() {
                owner_uids.insert(sym.uid.clone());
            }
            ranked.push(node);
        }
    }
    // nw-113: the same owner ordering, cap and refill as
    // `build_context_with_intent`.
    let mut module_owners_omitted =
        rank_module_owners_last(&mut ranked, |node| owner_uids.contains(&node.uid));
    let owners_listed = ranked
        .iter()
        .filter(|node| owner_uids.contains(&node.uid))
        .count();
    let (take, refill_available, _) = refill_count(
        module_owners_omitted + deep_owners,
        ranked.len(),
        limit,
        refill_pool.len(),
        pool_cut,
    );
    let refill = context_nodes(store, &refill_pool[..take])?;
    // Apply limit to PPR results (seeds are always included).
    let mut connected_total = ranked.len() + refill_available;
    insert_refill(&mut ranked, owners_listed, refill);
    let owners_trimmed =
        truncate_counting_owners(&mut ranked, limit, |node| owner_uids.contains(&node.uid));
    module_owners_omitted += owners_trimmed;
    connected_total -= owners_trimmed;
    let connected = ranked;

    // Only include links whose both ends are repos declared in this feature.
    let feature_links: Vec<LinkInfo> = links
        .iter()
        .filter(|l| feature.repos.contains(&l.from) && feature.repos.contains(&l.to))
        .map(|l| LinkInfo {
            from: l.from.clone(),
            to: l.to.clone(),
            link_type: l.link_type.clone(),
            description: l.description.clone(),
        })
        .collect();

    // Computed BEFORE the literal moves `connected`.
    let limit_truncated = connected_total > connected.len();

    Ok(FeatureContextResult {
        feature: FeatureInfo {
            name: feature.name.clone(),
            description: feature.description.clone(),
            repos: feature.repos.clone(),
        },
        links: feature_links,
        seeds,
        connected,
        unmatched_entry_points,
        connected_total: Some(connected_total),
        // Reported by the layer that imposed it. The row cap is this
        // builder's, so it answers for it; `--token-budget` is applied by the
        // caller after this returns, and the caller upgrades `truncated_by`
        // through `TruncationCause::resolve` when it also cuts.
        limit,
        truncated: Some(limit_truncated),
        truncated_by: TruncationCause::resolve(false, limit_truncated),
        token_budget: None,
        module_owners_omitted,
        repo_issues,
    })
}

// ── Brain context: unified PPR over code + notes ──────────────────────────────

/// One ranked node in a brain-context result. Carries the kind discriminator
/// so the caller can format / filter results by domain (Symbol vs Note vs
/// Section vs Tag vs Heading).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BrainNode {
    pub uid: String,
    pub kind: String,
    pub title: String,
    pub location: String,
    pub relevance: f64,
    /// Feature F8 (tiered inline bodies): the node's source body, populated
    /// only when the caller opted in *and* the node's normalized relevance
    /// cleared the configured threshold. `None` (and omitted from JSON) by
    /// default so existing callers see unchanged output.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub inline_body: Option<String>,
    /// Bug H — fidelity signal for `inline_body`. `true` when the inlined
    /// body contains the full source, `false` when the per-body cap forced
    /// truncation. Skipped from JSON when `true` so existing consumers see
    /// unchanged output and only learn about the field when it flags a
    /// truncated body.
    ///
    /// `#[serde(default = "default_body_complete")]` is required because the
    /// daemon's JSON-RPC `GetContext` response routes through
    /// `serde_json::from_str` on the client. When a node serializes with
    /// `body_complete=true` the field is omitted (per the `skip_serializing_if`
    /// above); without the default, the client deserialization fails with
    /// `missing field body_complete`, causing daemon-routed `brain context` to
    /// hard-error. The default mirrors constructor behavior (no truncation =>
    /// complete).
    #[serde(skip_serializing_if = "is_true", default = "default_body_complete")]
    pub body_complete: bool,
}

#[allow(clippy::trivially_copy_pass_by_ref)]
fn is_true(b: &bool) -> bool {
    *b
}

/// Serde default for [`BrainNode::body_complete`]. See the field doc on
/// `BrainNode::body_complete` for the daemon-deserialization rationale.
fn default_body_complete() -> bool {
    true
}

/// Char-truncate `body` to `max_chars`, preferring the last newline within the
/// truncated range so we never split a statement mid-line. Returns the (possibly
/// shortened) body plus a `body_complete` flag — `true` when no truncation was
/// needed. Safe on UTF-8: the char-iter cap respects codepoint boundaries.
pub(crate) fn truncate_body_to_chars(body: String, max_chars: usize) -> (String, bool) {
    if body.chars().count() <= max_chars {
        return (body, true);
    }
    let mut truncated: String = body.chars().take(max_chars).collect();
    if let Some(last_nl) = truncated.rfind('\n') {
        truncated.truncate(last_nl);
    }
    (truncated, false)
}

fn is_zero_usize(n: &usize) -> bool {
    *n == 0
}

// `Default` so the three disclosure fields nw-393 added (and any future one)
// can be appended without rewriting every struct literal that only cares about
// two of them — that churn is what keeps honesty fields out of shared types.
#[derive(Debug, Default, Serialize, Deserialize)]
pub struct BrainContextResult {
    /// Resolved seed nodes. The MCP `brain_context` tool omits this field
    /// when `include_seeds=false` is requested, so deserializing daemon
    /// `GetContext` responses requires a default.
    #[serde(default)]
    pub seeds: Vec<BrainNode>,
    pub connected: Vec<BrainNode>,
    /// Seed strings that did not resolve to any UID. The MCP
    /// `brain_context` tool omits this field when empty, so deserializing
    /// daemon `GetContext` responses requires a default.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unresolved_seeds: Vec<String>,
    /// Feature F7 (PRF half) — terms mined by pseudo-relevance feedback and
    /// fed into the pass-2 BM25 query. Empty unless PRF was enabled. Surfaced
    /// for `--debug` / response auditing. Omitted from JSON when empty so the
    /// default (PRF-off) output is unchanged.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub expansion_terms: Vec<String>,
    /// Whether the requested semantic leg embedded the query and completed
    /// vector search successfully.
    #[serde(default)]
    pub semantic_applied: bool,
    /// Stable safe diagnostics for an optional semantic leg that could not run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub semantic_unavailable: Option<serde_json::Value>,
    /// How many entries in `seeds` were injected by the semantic leg rather
    /// than resolved from the query text.
    ///
    /// nw-102: vector KNN always returns its k nearest neighbours regardless of
    /// how far away they are, and those hits were pushed into `seeds`
    /// unconditionally — the similarity score was discarded at the call site.
    /// So a nonsense query reported "Seeds (5 resolved)" listing unrelated
    /// symbols WHILE also listing the same query under `unresolved_seeds`,
    /// contradicting itself. Recording the provenance lets a renderer say which
    /// seeds were actually matched and which are nearest-neighbour guesses.
    #[serde(default, skip_serializing_if = "is_zero_usize")]
    pub semantic_seed_count: usize,
    /// Retrieval components that were requested but unavailable. The graph,
    /// PPR, and BM25 legs remain usable when semantic retrieval degrades.
    #[serde(default)]
    pub degraded_components: Vec<String>,
    /// nw-393, brain half. How many candidates the capped seed inputs MATCHED
    /// before [`SEED_NAME_MATCH_LIMIT`] cut them down to the PPR seed set:
    /// symbols for a bare name, and (nw-609) a container seed's member notes
    /// or symbols -- all of them, not only those that entered the walk.
    ///
    /// The twin of [`ContextResult::seed_matches_total`], and it exists
    /// separately because `brain context` / `brain_context` resolve seeds
    /// through their OWN loop (UID prefixes, note titles, tags, projects,
    /// aliases, then symbol names) rather than through `build_context`. The
    /// same cap sat inlined in both loops; a disclosure on only one of them is
    /// how the two routes would start disagreeing about the same query.
    ///
    /// `None` when no bare-name input reached symbol search — UID, tag, note
    /// title, project and semantic-only seeds are not capped by this bound and
    /// must not be described as if they were. The one UID exception is a
    /// container seed (`vlt:` / `repo:`, nw-609), which expands to its
    /// members and IS cut by this same cap, so it counts its members here.
    ///
    /// [`SearchTotal`]: nestweaver_store::tantivy_index::SearchTotal
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seed_matches_total: Option<usize>,
    /// `"eq"` / `"gte"`; see [`ContextResult::seed_matches_total_relation`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seed_matches_total_relation: Option<String>,
    /// Whether the seed set is a proper subset of what the query named.
    /// `Some(false)` — a name with exactly [`SEED_NAME_MATCH_LIMIT`]
    /// definitions — is the counterweight case and must stay reachable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seeds_truncated: Option<bool>,
    /// The cap `seeds_truncated` reports on, echoed so the caller can see the
    /// bound and not merely that a bound existed. Present whenever the cap was
    /// in force, matching `ContextResult::seed_resolution_limit`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seed_resolution_limit: Option<usize>,
    /// Reviewed disclosure fix, nw-322/nw-362(b): when a [`RenderCap`] bounded
    /// hydration, how many `fused` candidates passed `RenderCap::admit` (or
    /// existed at all, when no `admit` was supplied) BEFORE either
    /// partition's cap truncated them. This is the number `investigate`'s
    /// `total` needs — `seeds.len() + connected.len()` alone silently
    /// undercounts once a cap is in play, which is exactly the "undercount
    /// presented as a count" defect nw-362(b) fixed one layer up, reintroduced
    /// here by the SAME shape of bug: a caller computing its pre-cap
    /// population from the post-cap result.
    ///
    /// `None` when no [`RenderCap`] was supplied (every caller but
    /// `investigate`): `seeds.len() + connected.len()` already IS the
    /// complete population there, so a separate count would be redundant.
    ///
    /// An upper bound on the true in-scope population, not an exact count:
    /// counted at the `admit` check, before `render_brain_node` runs, and
    /// that call can still return `None` for a UID that no longer resolves
    /// (a stale/orphaned entry — see its own doc comment). That is rare, and
    /// erring toward over-disclosing a drop rather than under-disclosing one
    /// is the safe direction, but it means this number can be very slightly
    /// higher than the count of candidates that could actually be rendered.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub admitted_before_cap: Option<usize>,
    /// nw-113: connected `<module>` owners left out by
    /// [`CONTEXT_MODULE_OWNER_CAP`], as on [`ContextResult`].
    #[serde(default, skip_serializing_if = "is_zero_usize")]
    pub module_owners_omitted: usize,
    /// nw-113 R1: real symbols the refill would have added to `connected`
    /// but the store's below-floor keep (`PPR_BELOW_FLOOR_KEEP`) withheld.
    /// `connected` is then incomplete: a renderer adds this to its `total`
    /// and reports the list truncated.
    #[serde(default, skip_serializing_if = "is_zero_usize")]
    pub below_floor_rows_cut: usize,
}

/// Surface a project's curated member notes into the rendered `connected`
/// list.
///
/// `project_context` seeds PPR from the project's member notes so they (a)
/// survive the `min_score` filter in `personalized_pagerank` — which would
/// otherwise drop them once the project node fans out across tens of
/// thousands of `PROJECT_INCLUDES_SYMBOL` edges — and (b) let the walk
/// explore their neighbourhoods. But seeded UIDs land in `seeds`, which is
/// disjoint from `connected` and is *not* rendered by the CLI / MCP project
/// responses. For project orientation the curated notes are the
/// authoritative answer, so promote any member note that resolved as a seed
/// (and isn't already present) into `connected`. De-duplicated by UID.
pub fn promote_member_notes_into_connected(
    result: &mut BrainContextResult,
    member_note_uids: &std::collections::HashSet<String>,
) {
    let present: std::collections::HashSet<String> =
        result.connected.iter().map(|n| n.uid.clone()).collect();
    let promoted: Vec<BrainNode> = result
        .seeds
        .iter()
        .filter(|n| member_note_uids.contains(&n.uid) && !present.contains(&n.uid))
        .cloned()
        .collect();
    result.connected.extend(promoted);
}

/// Surface a project's curated member symbols into the rendered `connected`
/// list.
///
/// Companion to [`promote_member_notes_into_connected`]. When `project-context`
/// seeds PPR with the top-K project symbols by PageRank, those seeds survive
/// the `min_score` filter but land in `result.seeds` — which is *not* rendered
/// by the CLI / MCP project responses. Promote any seeded symbol UID present
/// in `member_symbol_uids` into `connected`, de-duplicated by UID, so the
/// architecturally important code surfaces alongside the curated notes.
pub fn promote_member_symbols_into_connected(
    result: &mut BrainContextResult,
    member_symbol_uids: &std::collections::HashSet<String>,
) {
    let present: std::collections::HashSet<String> =
        result.connected.iter().map(|n| n.uid.clone()).collect();
    let promoted: Vec<BrainNode> = result
        .seeds
        .iter()
        .filter(|n| member_symbol_uids.contains(&n.uid) && !present.contains(&n.uid))
        .cloned()
        .collect();
    result.connected.extend(promoted);
}

/// Drop `Heading` nodes from `connected` when a `Section` node sharing the
/// same `(file, title)` is already present.
///
/// The vault graph emits both a `Heading` node (the heading line itself) and
/// a `Section` node (the heading plus its body) for every markdown heading.
/// They land in retrieval results with near-identical PPR scores and identical
/// titles — the Section strictly dominates because it carries the body text.
/// In notes-heavy projects this overlap consumes ~25% of a 2000-token budget
/// on duplicate entries that add no information.
///
/// Location normalisation: a Heading's `location` is typically `<file>` or
/// `<file>:<line>` and a Section's is `<file>` or `<file>#<anchor>`; both
/// collapse to the same file stem so the pair is detected regardless of
/// whether anchors / line suffixes are present.
pub fn dedup_heading_section_pairs(result: &mut BrainContextResult) {
    fn loc_stem(loc: &str) -> &str {
        let no_anchor = loc.split_once('#').map(|(p, _)| p).unwrap_or(loc);
        if let Some((p, tail)) = no_anchor.rsplit_once(':')
            && !tail.is_empty()
            && tail.chars().all(|c| c.is_ascii_digit())
        {
            return p;
        }
        no_anchor
    }

    let section_keys: std::collections::HashSet<(String, String)> = result
        .connected
        .iter()
        .filter(|n| n.kind.eq_ignore_ascii_case("Section"))
        .map(|n| (loc_stem(&n.location).to_string(), n.title.clone()))
        .collect();

    if section_keys.is_empty() {
        return;
    }

    result.connected.retain(|n| {
        if !n.kind.eq_ignore_ascii_case("Heading") {
            return true;
        }
        let key = (loc_stem(&n.location).to_string(), n.title.clone());
        !section_keys.contains(&key)
    });
}

/// Build a task-focused context subgraph using the unified scope (code +
/// notes + cross-references). Seeds may be:
///
/// - UIDs (`sym:...`, `note:...`, `head:...`, `sec:...`, `tag:...`,
///   `repo:...`, `vlt:...`) → direct lookup
/// - Note titles → unique-title match (case-insensitive)
/// - Tag names with optional `#` prefix → tag lookup (case-insensitive)
/// - Symbol names → existing code-side lookup
///
/// Each seed is resolved to as many node UIDs as match; ambiguous seeds
/// contribute all candidates. Unresolved seeds are returned in
/// `unresolved_seeds` so the caller can report them.
pub fn build_brain_context(
    store: &GraphStore,
    inputs: &[String],
) -> Result<BrainContextResult, anyhow::Error> {
    build_brain_context_hybrid(
        store,
        inputs,
        None,
        &HybridSearchConfig::default(),
        None,
        None,
    )
}

/// Whether the store's embedding sidecar index holds any vectors.
///
/// The semantic leg embeds the query text with a full BERT forward pass
/// whenever `weight_semantic > 0` — pure waste on databases where
/// `nestweaver embed` never ran, since there are no vectors to match
/// against. The determination is a per-store property, so it is cached
/// keyed by db path. A positive probe is invalidated whenever
/// `graph_generation` changes; a negative probe is additionally
/// time-bounded (30s) because the embed path adds vectors without
/// advancing the generation, so embeddings added while the process is
/// live (e.g. `nestweaver embed` against a running daemon) are picked up
/// within seconds rather than after an unrelated mutation or a restart.
/// In-memory stores (no db path) probe directly — `embedding_count` is a
/// mutex-guarded `len()`.
fn store_has_embeddings(store: &GraphStore) -> bool {
    let Some(db_path) = store.db_path().map(std::path::Path::to_path_buf) else {
        return store.embedding_count() > 0;
    };
    let generation = store.graph_generation();
    struct Entry {
        generation: u64,
        has: bool,
        probed_at: std::time::Instant,
    }
    static CACHE: std::sync::OnceLock<
        std::sync::Mutex<std::collections::HashMap<std::path::PathBuf, Entry>>,
    > = std::sync::OnceLock::new();
    let cache = CACHE.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()));
    let mut cache = cache.lock().unwrap_or_else(|e| e.into_inner());
    match cache.get(&db_path) {
        // A POSITIVE probe is generation-keyed: embeddings are only added,
        // and a graph mutation re-probes.
        Some(entry) if entry.has && entry.generation == generation => true,
        // A NEGATIVE probe is only trusted briefly: the daemon's embed path
        // adds and flushes vectors WITHOUT advancing the graph generation,
        // so a cached "no embeddings" would otherwise hide live embeddings
        // until an unrelated mutation or a restart.
        Some(entry)
            if !entry.has
                && entry.generation == generation
                && entry.probed_at.elapsed() < std::time::Duration::from_secs(30) =>
        {
            false
        }
        _ => {
            let has = store.embedding_count() > 0;
            cache.insert(
                db_path,
                Entry {
                    generation,
                    has,
                    probed_at: std::time::Instant::now(),
                },
            );
            has
        }
    }
}

/// Hybrid PPR + BM25 retrieval.
///
/// When `tantivy` is supplied, runs BM25 over the seed strings and fuses
/// the result with PPR via Reciprocal Rank Fusion (RRF, k=60). PPR gets
/// weight 0.7 (structural signal is primary), BM25 gets 0.3 (covers
/// nodes the graph misses). When `tantivy` is None, falls through to
/// pure PPR — same behaviour as before.
///
/// This is what the MCP server's `brain_context` tool calls when its
/// optional TantivyIndex is open. The CLI `brain context` command
/// currently uses the pure-PPR variant; wiring it through is a one-line
/// change once we want the CLI to open the index too.
pub fn build_brain_context_hybrid(
    store: &GraphStore,
    inputs: &[String],
    tantivy: Option<&TantivyIndex>,
    config: &HybridSearchConfig,
    intent: Option<QueryIntent>,
    embed_model: Option<&dyn EmbedQueryFn>,
) -> Result<BrainContextResult, anyhow::Error> {
    build_brain_context_hybrid_with_aliases(
        store,
        inputs,
        tantivy,
        config,
        &std::collections::HashMap::new(),
        None,
        intent,
        embed_model,
        None,
    )
}

fn ensure_brain_context_not_cancelled(
    cancel: Option<&std::sync::Arc<std::sync::atomic::AtomicBool>>,
) -> Result<(), anyhow::Error> {
    GraphStore::check_read_deadline()?;
    if cancel.is_some_and(|flag| flag.load(std::sync::atomic::Ordering::Acquire)) {
        return Err(anyhow::Error::new(nestweaver_store::StoreError::Cancelled(
            nestweaver_store::CancelReason::Timeout,
        )));
    }
    Ok(())
}

/// Like `build_brain_context_hybrid` but also accepts a taxonomy alias map
/// (from `load_alias_sidecar`) for vault-defined name canonicalization.
///
/// When a seed does not resolve via title, symbol, or tag lookup, the alias
/// map is consulted: if the seed matches any alias in the map the corresponding
/// canonical name is tried in its place. This allows users to write natural-
/// language seeds (e.g. `"Auth"`) even when the note is titled
/// `"Authentication Service"`.
///
/// The optional `intent` parameter tunes PPR's damping factor and edge
/// weights. When `None`, the standard damping (0.85) is used.
#[allow(clippy::too_many_arguments)]
pub fn build_brain_context_hybrid_with_aliases(
    store: &GraphStore,
    inputs: &[String],
    tantivy: Option<&TantivyIndex>,
    config: &HybridSearchConfig,
    aliases: &std::collections::HashMap<String, Vec<String>>,
    db_path: Option<&std::path::Path>,
    intent: Option<QueryIntent>,
    embed_model: Option<&dyn EmbedQueryFn>,
    cancel: Option<&std::sync::Arc<std::sync::atomic::AtomicBool>>,
) -> Result<BrainContextResult, anyhow::Error> {
    build_brain_context_hybrid_with_aliases_capped(
        store,
        inputs,
        tantivy,
        config,
        aliases,
        db_path,
        intent,
        embed_model,
        cancel,
        None,
    )
}

/// Bounds how many fused candidates [`build_brain_context_hybrid_with_aliases_capped`]
/// hydrates via `render_brain_node` (one DB round-trip each).
///
/// nw-322 (leg 3): `investigate --scope project:<slug>` seeds PPR with the
/// project's ENTIRE membership (`resolve_scope`), and PPR includes every
/// seed regardless of score, so `fused` — and therefore the render loop —
/// is corpus-sized for exactly this scope. `investigate` then keeps only its
/// own `DEFAULT_RETRIEVAL_BREADTH` after truncating `seeds ++ connected`, so
/// on a large project almost every hydrated node is thrown away unread.
///
/// Capped **per partition**, not as one combined fused-order cutoff: a
/// combined cutoff would silently drop a low-scoring SEED whose rank AMONG
/// SEEDS ALONE still clears a caller's final cut (PPR's "seed nodes always
/// included regardless of score" contract, which `project_context` and
/// `brain_context` callers rely on, says nothing about a seed's score
/// relative to non-seed nodes).
///
/// `admit`, added after review caught a correctness regression the first cut
/// of this type introduced: `fused` is scored by `GraphScope::unified()` —
/// scope-agnostic — so without a pre-hydration filter, a caller with its OWN
/// post-hydration scope filter (`investigate`'s `node_in_scope`) could have
/// its cap's slots consumed by out-of-scope candidates that outrank the
/// genuinely in-scope ones by GLOBAL score, and would be discarded by that
/// filter anyway. That silently starved the filter of candidates it would
/// otherwise have kept, and — because the filter runs after this cap —
/// nothing downstream could tell the two apart from "nothing else was
/// relevant". `admit`, when supplied, is applied to every fused UID BEFORE
/// either partition's counter increments, so an out-of-scope candidate never
/// occupies a slot a lower-ranked in-scope one needed. It takes a bare UID
/// (no hydration): `investigate`'s `uid_in_scope` needs nothing else.
///
/// With `admit` filtering first, capping each partition independently and
/// preserving each partition's existing fused-score order reproduces exactly
/// what an uncapped call would have returned for any caller whose own final
/// cut (like `investigate`'s) does not need more than the cap from either
/// partition — see
/// `investigate::tests::investigate_project_scope_stays_fast_on_a_large_project`
/// (speed; every member is in scope, so it cannot exercise `admit`) and
/// `investigate::tests::project_scope_render_cap_does_not_starve_members_outscored_globally`
/// (the regression `admit` fixes: out-of-scope candidates that outrank every
/// in-scope one by global score).
///
/// `None` (via [`build_brain_context_hybrid_with_aliases`]) hydrates every
/// fused entry, unchanged from before this existed — every caller but
/// `investigate` still gets that.
#[derive(Clone, Copy)]
pub struct RenderCap<'a> {
    pub seeds: usize,
    pub connected: usize,
    /// Pre-hydration admission test over a bare UID. `None` admits
    /// everything (today's only other caller, none, needs a filter at all).
    pub admit: Option<&'a dyn Fn(&str) -> bool>,
}

impl std::fmt::Debug for RenderCap<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RenderCap")
            .field("seeds", &self.seeds)
            .field("connected", &self.connected)
            .field("admit", &self.admit.map(|_| "<fn>"))
            .finish()
    }
}

/// Like [`build_brain_context_hybrid_with_aliases`], but bounds hydration
/// via an optional [`RenderCap`]. `pub(crate)`: this is a perf escape hatch
/// for one caller (`investigate`), not a new public retrieval knob.
#[allow(clippy::too_many_arguments)]
pub(crate) fn build_brain_context_hybrid_with_aliases_capped(
    store: &GraphStore,
    inputs: &[String],
    tantivy: Option<&TantivyIndex>,
    config: &HybridSearchConfig,
    aliases: &std::collections::HashMap<String, Vec<String>>,
    db_path: Option<&std::path::Path>,
    intent: Option<QueryIntent>,
    embed_model: Option<&dyn EmbedQueryFn>,
    cancel: Option<&std::sync::Arc<std::sync::atomic::AtomicBool>>,
    render_cap: Option<RenderCap<'_>>,
) -> Result<BrainContextResult, anyhow::Error> {
    let mut normalized = config.clone();
    [
        normalized.weight_ppr,
        normalized.weight_bm25,
        normalized.weight_semantic,
    ] = crate::config::normalize_retrieval_weights([
        config.weight_ppr,
        config.weight_bm25,
        config.weight_semantic,
    ])
    .map_err(anyhow::Error::msg)?;
    let config = &normalized;
    let profile_start = std::time::Instant::now();
    // Build a reverse lookup: alias (lowercase) → canonical name.
    // A single alias may appear under multiple canonicals — we collect all.
    let alias_to_canonical: std::collections::HashMap<String, Vec<String>> = {
        let mut map: std::collections::HashMap<String, Vec<String>> =
            std::collections::HashMap::new();
        for (canonical, alias_list) in aliases {
            for alias in alias_list {
                map.entry(alias.to_lowercase())
                    .or_default()
                    .push(canonical.clone());
            }
        }
        map
    };

    let mut seed_uids: Vec<String> = Vec::new();
    let mut unresolved: Vec<String> = Vec::new();
    let mut resolved_inputs: Vec<String> = Vec::new();
    // nw-393. Only bare-name symbol resolution is capped here; UID, tag, note
    // title and project seeds are exhaustive, so an inapplicable tally reports
    // nothing rather than a misleading `0 of 0`.
    let mut seed_name_tally = SeedNameMatchTally::default();
    // nw-609: the member lists `vlt:` / `repo:` seeds expanded to, kept apart
    // so the seed set can be cut to each container's most central members
    // once PPR has scored them.
    let mut container_expansions: Vec<ContainerMembers> = Vec::new();
    // Container seeds that exist but hold nothing (a vault with no notes).
    let mut empty_containers: Vec<String> = Vec::new();

    // Project investigations supply exhaustive member seeds; reuse bounded
    // primary-key identity/label probes instead of hydrating each row twice.
    let mut direct_labels = std::collections::HashMap::new();
    for chunk in inputs.chunks(256) {
        ensure_brain_context_not_cancelled(cancel)?;
        let uids: Vec<&str> = chunk
            .iter()
            .map(|raw| raw.trim())
            .filter(|uid| uid.starts_with("sym:") || uid.starts_with("note:"))
            .collect();
        if !uids.is_empty() {
            direct_labels.extend(store.brain_seed_labels(&uids)?);
        }
    }

    let mut lookups = SeedLookups::new(store, db_path);
    // QA (#2): a `repos` scope must narrow seed resolution BEFORE the
    // `SEED_NAME_MATCH_LIMIT` cut. Filtering only the finished result let
    // five out-of-scope `Parse` matches fill the page and then be removed,
    // reporting `total: 0` for a repo that defines `Parse`.
    let seed_scope = config.seed_scope_repo_uids.as_ref();
    let in_seed_scope = |symbol: &nestweaver_schema::Symbol| {
        seed_scope.is_none_or(|uids| uids.contains(&symbol.repo_uid))
    };
    for raw in inputs {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }

        // Direct UID forms.
        if trimmed.starts_with("sym:")
            || trimmed.starts_with("note:")
            || trimmed.starts_with("head:")
            || trimmed.starts_with("sec:")
            || trimmed.starts_with("tag:")
            || trimmed.starts_with("repo:")
            || trimmed.starts_with("vlt:")
            || trimmed.starts_with("proj:")
        {
            let batched = trimmed.starts_with("sym:") || trimmed.starts_with("note:");
            let exists = if batched {
                direct_labels.contains_key(trimmed)
            } else {
                brain_seed_uid_exists(store, trimmed)?
            };
            if !exists {
                unresolved.push(raw.clone());
                continue;
            }
            // nw-609. A `vlt:` (or `repo:`) seed used to pass the existence
            // check above and then evaporate -- exit 0, `seeds_expanded: 0`,
            // `connected: []` -- because the container node is in no PPR
            // scope and renders as nothing. It now expands to its members
            // (every one personalizes PPR; only the most central stay SEEDS
            // -- see `container_expansions` below). A container with no
            // members contributes nothing and is reported unresolved, so a
            // lone empty-vault seed is the "No seeds resolved" error rather
            // than an empty success.
            if let Some(members) = container_seed_members(store, trimmed)? {
                if members.uids.is_empty() {
                    unresolved.push(raw.clone());
                    empty_containers.push(trimmed.to_string());
                } else {
                    // Joined into `seed_uids` after the loop, so the loop's
                    // own seeds can be told apart from container sweep-ins.
                    container_expansions.push(members);
                    if let Some(text) = brain_seed_query_text(store, trimmed)? {
                        resolved_inputs.push(text);
                    }
                }
                continue;
            }
            seed_uids.push(trimmed.to_string());
            let text = if batched {
                direct_labels
                    .get(trimmed)
                    .filter(|label| !label.trim().is_empty())
                    .cloned()
            } else {
                brain_seed_query_text(store, trimmed)?
            };
            if let Some(text) = text {
                resolved_inputs.push(text);
            }
            continue;
        }

        // Tag form: leading '#' or bare lookup against Tag.name.
        if let Some(tag_name) = trimmed.strip_prefix('#') {
            if let Some(uid) = lookups.tag_uid(tag_name)? {
                seed_uids.push(uid);
                resolved_inputs.push(trimmed.to_string());
                continue;
            }
            unresolved.push(raw.clone());
            continue;
        }

        if let Some(note_uids) = lookups.note_seeds(trimmed)? {
            seed_uids.extend(note_uids);
            resolved_inputs.push(trimmed.to_string());
            continue;
        }

        // nw-113: a qualified name (`path::name`, `path::<module>`,
        // `Class::method`) resolves through the same strict resolver as
        // `context` and `impact`. A qualifier that names nothing is a miss:
        // a substring search would ignore it and seed the wrong symbols.
        if nestweaver_schema::QualifiedSpec::parse(trimmed).is_some() {
            let mut qualified = store
                .lookup_symbols_by_spec(trimmed)
                .map_err(|e| anyhow::anyhow!(e))?;
            qualified.retain(|symbol| in_seed_scope(symbol));
            if !qualified.is_empty() {
                seed_name_tally.record_exact(qualified.len());
                seed_uids.extend(qualified.into_iter().map(|s| s.uid));
                resolved_inputs.push(trimmed.to_string());
            } else {
                unresolved.push(raw.clone());
            }
            continue;
        }

        // Fall back to symbol name search. Respect the caller's configured
        // [`HybridSearchConfig::seed_resolution`] (sourced from
        // `[seed_resolution]` in instance config) so user overrides actually
        // take effect at seed resolution.
        //
        // nw-393: `_page`, not the `total`-discarding wrapper. `brain context`
        // reported `semantic_seed_count: 5` for a name with 200+ definitions
        // and nothing distinguished that from a name with five — the count was
        // computed by this very call and dropped one frame later.
        let symbol_page = lookups
            .symbols()?
            .search_page_filtered(
                trimmed,
                SEED_NAME_MATCH_LIMIT,
                &config.seed_resolution,
                &in_seed_scope,
            )
            .map_err(|e| anyhow::anyhow!(e))?;
        if !symbol_page.symbols.is_empty() {
            seed_name_tally.record(&symbol_page);
            for s in symbol_page.symbols {
                seed_uids.push(s.uid);
            }
            resolved_inputs.push(trimmed.to_string());
            continue;
        }

        // Last resort: tag without #.
        if let Some(uid) = lookups.tag_uid(trimmed)? {
            seed_uids.push(uid);
            resolved_inputs.push(trimmed.to_string());
            continue;
        }

        // Try project name lookup.
        let project_needle = trimmed.to_lowercase();
        let named_project = lookups
            .projects()
            .iter()
            .find(|p| p.name.to_lowercase() == project_needle)
            .cloned();
        if let Some(project) = named_project {
            let mut project_resolved = false;
            if let Ok(note_uids) = store.list_project_note_uids(&project.uid)
                && !note_uids.is_empty()
            {
                seed_uids.extend(note_uids);
                project_resolved = true;
            }
            if let Ok(sym_uids) = store.list_project_symbol_uids(&project.uid)
                && !sym_uids.is_empty()
            {
                seed_uids.extend(sym_uids);
                project_resolved = true;
            }
            if project_resolved {
                resolved_inputs.push(trimmed.to_string());
                continue;
            }
        }

        // Try project alias lookup via the extension sidecar.
        if db_path.is_some() {
            let needle = trimmed.to_lowercase();
            lookups.projects();
            lookups.extensions();
            let ext_store = lookups.extensions.as_ref();
            let all_projects = lookups.projects.as_deref().unwrap_or_default();
            let alias_matches: Vec<_> = all_projects
                .iter()
                .filter(|p| {
                    if let Some(serde_json::Value::Array(aliases)) = ext_store
                        .and_then(|ext| ext.get(&p.uid))
                        .and_then(|m| m.get("aliases"))
                    {
                        aliases
                            .iter()
                            .any(|a| a.as_str().is_some_and(|s| s.to_lowercase() == needle))
                    } else {
                        false
                    }
                })
                .collect();
            if alias_matches.len() > 1 {
                let names: Vec<&str> = alias_matches.iter().map(|p| p.name.as_str()).collect();
                tracing::warn!(
                    alias = trimmed,
                    projects = %names.join(", "),
                    "Multiple projects match alias '{}': {}",
                    trimmed,
                    names.join(", "),
                );
            }
            let alias_project = alias_matches.into_iter().next().cloned();
            if let Some(project) = alias_project {
                let before = seed_uids.len();
                if let Ok(note_uids) = store.list_project_note_uids(&project.uid) {
                    seed_uids.extend(note_uids);
                }
                if let Ok(sym_uids) = store.list_project_symbol_uids(&project.uid) {
                    seed_uids.extend(sym_uids);
                }
                if seed_uids.len() > before {
                    resolved_inputs.push(trimmed.to_string());
                    continue;
                }
            }
        }

        // Taxonomy alias lookup: if the seed is a known alias, try the
        // canonical name(s) in its place.
        if !alias_to_canonical.is_empty() {
            let key = trimmed.to_lowercase();
            if let Some(canonicals) = alias_to_canonical.get(&key) {
                let mut resolved_via_alias = false;
                for canonical in canonicals {
                    if let Some(canon_matches) = lookups.note_seeds(canonical)? {
                        tracing::debug!(
                            alias = trimmed,
                            canonical = %canonical,
                            "resolved seed via taxonomy alias"
                        );
                        seed_uids.extend(canon_matches);
                        resolved_via_alias = true;
                    }
                }
                if resolved_via_alias {
                    resolved_inputs.push(trimmed.to_string());
                    continue;
                }
            }
        }

        unresolved.push(raw.clone());
    }

    // nw-609: everything pushed so far was named by an input directly; a
    // node named that way stays a seed however its container's cut falls.
    let directly_named: std::collections::HashSet<String> = seed_uids.iter().cloned().collect();
    for members in &container_expansions {
        seed_uids.extend(members.uids.iter().cloned());
    }

    // Dedupe seeds.
    let mut seen = std::collections::HashSet::new();
    seed_uids.retain(|u| seen.insert(u.clone()));
    // Snapshot BEFORE semantic blending. KNN extras must not occupy the
    // connected-list prefix the caller actually reads under a tight
    // `--token-budget` (nw-584).
    let mut direct_seed_uids = seed_uids.clone();

    // ── Semantic seed blending ────────────────────────────────────────────
    // When an embedding model is available and the semantic weight is nonzero
    // AND the store actually holds embedding vectors (otherwise the whole leg
    // is a wasted BERT forward pass — see `store_has_embeddings`), run a
    // vector KNN search over the entire graph. The top-k hits are
    // injected as PPR seeds (always-blend) so the walk explores semantically
    // relevant neighborhoods even when the textual seeds miss them. The full
    // hit list is passed to weighted_score_fuse as the semantic signal.
    let semantic_requested = config.weight_semantic > 0.0;
    // Identity corruption is not an ordinary unavailable-model condition.
    // Guard at the transport-independent core boundary, before the empty-index
    // fast path or model inference can silently turn a requested semantic leg
    // into a successful lexical/PPR-only response.
    if semantic_requested {
        store.require_verified_embedding_identity()?;
    }
    ensure_brain_context_not_cancelled(cancel)?;
    // Every input that failed named a container that exists but is empty:
    // that is not a miss, and saying "No seeds resolved" made an empty vault
    // indistinguishable from a bogus uid.
    if seed_uids.is_empty() && !unresolved.is_empty() && unresolved.len() == empty_containers.len()
    {
        anyhow::bail!("{}", empty_seed_container_message(&empty_containers));
    }
    if seed_uids.is_empty() {
        // nw-822: the unresolved list is echoed into the gRPC status. One
        // shared budget covers every seed, so a multi-kilobyte miss stays a
        // not-found error after the envelope copies the same text again.
        let echoed_unresolved = bound_unresolved_seed_echoes(&unresolved);
        anyhow::bail!(
            "No seeds resolved. Tried as UIDs, note titles, tags (with or without '#'), symbol \
             names. Semantic enrichment requires a resolved input seed. This command resolves a NAME (UID, note title, tag, or \
             symbol name) — for a natural-language question, run `nestweaver investigate {}` \
             instead, which falls back to full-text search. Unresolved: {:?}",
            shell_single_quote_seeds(inputs),
            echoed_unresolved,
        );
    }

    let mut semantic_applied = false;
    let mut semantic_detail = None;
    let mut semantic_reason = if embed_model.is_none() {
        "model_unavailable"
    } else {
        "vectors_unavailable"
    };
    let mut semantic_seed_count: usize = 0;
    let mut semantic_hits: Vec<(String, f64)> = Vec::new();
    // nw-686: set when the semantic leg was requested (weight > 0), had a
    // model and a healthy vector store to search, but every resolved seed
    // lacked a usable label -- there was no query text to embed at all. This
    // is "the leg did not apply to this query", not a degraded/unavailable
    // store, so it must not surface as `degraded_components: ["semantic"]`
    // or a `semantic_unavailable` disclosure for an otherwise-healthy store.
    let mut semantic_no_query_text = false;
    if let Some(model) = embed_model
        && config.weight_semantic > 0.0
        // No vectors in the store → the semantic leg can contribute
        // nothing; skip the BERT forward pass entirely (perf: this made
        // every brain_context pay a full embed on un-embedded DBs).
        && store_has_embeddings(store)
    {
        let query_text = resolved_inputs.join(" ");
        // nw-686: an all-UID seed set whose nodes carry no usable label
        // (unknown prefix, or empty/whitespace text) leaves `query_text`
        // empty. Embedding the empty string used to stand in for the raw
        // UID; skip the leg cleanly instead, the same as "no hits".
        if query_text.trim().is_empty() {
            semantic_no_query_text = true;
        } else {
            ensure_brain_context_not_cancelled(cancel)?;
            let query_embedding = model.embed_query(&query_text);
            // Inference is a synchronous, potentially long-running boundary. A
            // timeout/disconnect can arrive while it is blocked, including on an
            // inference error. Preserve cancellation as an incomplete query rather
            // than degrading that error into a cacheable semantic miss.
            ensure_brain_context_not_cancelled(cancel)?;
            semantic_reason = "query_inference_failed";
            if let Ok(query_emb) = query_embedding {
                semantic_reason = "vector_search_failed";
                if store
                    .embedding_index_dimension()
                    .is_some_and(|d| d != query_emb.len())
                {
                    semantic_reason = "dimension_mismatch";
                }

                let pipeline = model.pipeline_for_dimension(query_emb.len());
                let mismatch = match pipeline {
                    Ok(pipeline) if pipeline.provider != "opaque-runtime" => {
                        store.embedding_pipeline_mismatch(&pipeline)?
                    }
                    Ok(_) => None,
                    Err(_) => {
                        semantic_reason = "pipeline_unavailable";
                        None
                    }
                };
                let search = if let Some(diagnostic) = mismatch {
                    semantic_reason = "pipeline_mismatch";
                    semantic_detail = Some(diagnostic);
                    Err(anyhow::anyhow!("pipeline mismatch"))
                } else if semantic_reason == "pipeline_unavailable" {
                    Err(anyhow::anyhow!("query pipeline unavailable"))
                } else if semantic_reason == "dimension_mismatch" {
                    Err(anyhow::anyhow!("query dimension mismatch"))
                } else {
                    crate::vector_search::vector_knn_all_cancellable(
                        store,
                        &query_emb,
                        config.semantic_limit,
                        cancel,
                    )
                };
                match search {
                    Ok(hits) => {
                        semantic_applied = true;
                        if config.always_blend_semantic {
                            // Same antipattern as the fusion dedup below (nw-322):
                            // `seed_uids.contains` is O(seeds) per semantic hit, and
                            // `project:` scope makes `seeds` corpus-sized. `seen` is
                            // already the dedup witness for this exact vector.
                            for (uid, _score) in hits.iter().take(config.semantic_seed_limit) {
                                if seen.insert(uid.clone()) {
                                    seed_uids.push(uid.clone());
                                    // nw-102: remember these are nearest-neighbour
                                    // guesses, not resolutions of the query text.
                                    semantic_seed_count += 1;
                                }
                            }
                        }
                        semantic_hits = hits;
                    }
                    // A cancelled query (timeout / disconnect) is incomplete, not a
                    // benign miss: propagate it so the caller returns an error the
                    // cache refuses to store — never a truncated-but-"complete" Ok.
                    // Other embedding/search failures still degrade gracefully to no
                    // semantic signal (the original tolerant behavior).
                    Err(e)
                        if e.downcast_ref::<nestweaver_store::StoreError>()
                            .is_some_and(|s| s.is_cancelled()) =>
                    {
                        return Err(e);
                    }
                    Err(error) => {
                        if matches!(
                            error.downcast_ref::<nestweaver_store::StoreError>(),
                            Some(nestweaver_store::StoreError::EmbeddingArtifactCorrupt)
                        ) {
                            semantic_reason = "vector_artifact_corrupt";
                        }
                    }
                }
            }
        }
    }

    // Run unified PPR with optional intent tuning.
    let damping = intent.map_or(0.85, |i| i.damping());
    // nw-181: this path already carries the daemon's disconnect/timeout flag,
    // so hand it to PPR — the most expensive stage — instead of letting a
    // 193k-node push loop run for a client that is already gone.
    tracing::debug!(
        elapsed_ms = profile_start.elapsed().as_millis() as u64,
        "brain context seed resolution complete"
    );
    let walk = store
        .personalized_pagerank_with_floor(
            &seed_uids,
            damping,
            20,
            &GraphScope::unified(),
            intent,
            cancel.map(|flag| flag.as_ref()),
            // A capped hydration (`investigate`) never refills, so it walks
            // at the standard floor and caches no below-floor tail.
            if render_cap.is_some() {
                nestweaver_store::PPR_MIN_SCORE
            } else {
                CONTEXT_PPR_FLOOR
            },
            // No engine-side limit here: the default keep.
            nestweaver_store::PPR_BELOW_FLOOR_KEEP,
        )
        .map_err(|e| anyhow::anyhow!(e))?;
    tracing::debug!(
        elapsed_ms = profile_start.elapsed().as_millis() as u64,
        "brain context PageRank complete"
    );
    let SplitWalk {
        ranked: mut ppr,
        pool: refill_pool,
        deep_owners,
        pool_cut,
    } = split_refill_pool(walk, &seed_uids);

    // nw-609: bound each container expansion to its most central members.
    // Every member personalized the walk above, so the PPR score of a member
    // IS its centrality within its own container (notes the rest of the vault
    // links to accumulate mass) -- a ranking no stored score provides for
    // notes, since global PageRank is code-only. The cap is the one seed-resolution cap
    // (`SEED_NAME_MATCH_LIMIT`) and the cut is disclosed through the same
    // `seeds_truncated` / `seed_matches_total` fields a bare name uses.
    // Demoted members are not dropped outright: one that scores like any
    // other non-seed stays a candidate and surfaces in `connected` in score
    // order; the rest never reach fusion or hydration (see below).
    // nw-113 Minor 1: the members the cut drops never reach `connected`, and
    // the refill below must not bring them back.
    let mut container_dropped = std::collections::HashSet::new();
    if !container_expansions.is_empty() {
        let cut = cap_container_expansions(
            &container_expansions,
            &ppr,
            &directly_named,
            container_member_limit(),
            &mut seed_name_tally,
        );
        seed_uids.retain(|uid| !cut.demoted.contains(uid));
        direct_seed_uids.retain(|uid| !cut.demoted.contains(uid));
        // nw-609 review: bounded hydration -- see `cap_container_expansions`.
        ppr.retain(|(uid, _)| !cut.dropped.contains(uid));
        container_dropped = cut.dropped;
    }

    // ── Hybrid retrieval: fuse PPR + BM25 + semantic ──────────────────────
    //
    // Feature F7 (PRF half): when `config.prf` is set, the BM25 leg runs a
    // two-pass pseudo-relevance-feedback expansion (`search_prf`) instead of a
    // single-pass `search`. The mined expansion terms are surfaced on the
    // result for auditing.
    let mut expansion_terms: Vec<String> = Vec::new();
    let fused: Vec<(String, f64)> = if let Some(tantivy) = tantivy {
        let bm25_query = resolved_inputs.join(" ");
        // nw-686: same empty-label case as the semantic leg above -- an
        // all-UID seed set with no usable text skips BM25 cleanly (as "no
        // hits") instead of searching Tantivy for the empty string.
        let bm25_hits = if bm25_query.trim().is_empty() {
            Vec::new()
        } else if config.prf {
            match tantivy.search_prf(&bm25_query, config.bm25_limit, nestweaver_store_stoplist()) {
                Ok((hits, terms)) => {
                    expansion_terms = terms;
                    hits
                }
                Err(_) => tantivy
                    .search(&bm25_query, config.bm25_limit)
                    .unwrap_or_default(),
            }
        } else {
            tantivy
                .search(&bm25_query, config.bm25_limit)
                .unwrap_or_default()
        };
        weighted_score_fuse(
            &ppr,
            &bm25_hits,
            &semantic_hits,
            config.weight_ppr,
            config.weight_bm25,
            config.weight_semantic,
        )
    } else {
        ppr.clone()
    };

    let seed_set: std::collections::HashSet<&str> = seed_uids.iter().map(|s| s.as_str()).collect();
    let mut seeds: Vec<BrainNode> = Vec::new();
    let mut connected: Vec<BrainNode> = Vec::new();
    // Reviewed disclosure fix: counts every fused candidate that passes
    // `admit` (or exists at all, when `admit` is `None`), BEFORE either
    // partition's cap decides whether to hydrate it. This is the TRUE
    // pre-cap population `BrainContextResult::admitted_before_cap` reports —
    // `seeds.len() + connected.len()` after this loop already lost that
    // number the moment the cap truncated anything.
    let mut admitted_before_cap: usize = 0;

    tracing::debug!(
        elapsed_ms = profile_start.elapsed().as_millis() as u64,
        candidates = fused.len(),
        "brain context hydration starting"
    );
    let mut hydrated_batch = HashMap::new();
    for (index, (uid, score)) in fused.iter().enumerate() {
        if index > 0 && index % 50 == 0 {
            tracing::debug!(
                elapsed_ms = profile_start.elapsed().as_millis() as u64,
                processed = index,
                "brain context hydration progress"
            );
        }
        // Reviewed regression fix: `admit` runs BEFORE either partition's cap
        // counter, on the bare UID, so a scope-agnostic global score cannot
        // let an out-of-scope candidate consume a slot a lower-ranked
        // in-scope one needed. `fused` is scope-agnostic
        // (`GraphScope::unified()`), so without this an out-of-scope
        // candidate that merely outranks an in-scope one by global score
        // would fill the cap first, and the caller's OWN post-hydration
        // scope filter — which runs strictly after this function returns —
        // would then have nothing left to select from.
        if let Some(cap) = render_cap
            && let Some(admit) = cap.admit
            && !admit(uid.as_str())
        {
            continue;
        }
        if render_cap.is_some() {
            admitted_before_cap += 1;
        }
        let is_seed = seed_set.contains(uid.as_str());
        // nw-322 (leg 3): skip the `render_brain_node` round-trip entirely
        // once THIS partition (seeds or connected, capped independently —
        // see `RenderCap`) has as many hydrated nodes as the caller asked
        // for. `fused` is already sorted by descending score, so each
        // partition's cap keeps exactly its own highest-scoring members
        // among candidates `admit` let through; scanning continues (rather
        // than breaking) because the other partition may still be under its
        // own cap.
        if let Some(cap) = render_cap {
            let (bucket_len, bucket_cap) = if is_seed {
                (seeds.len(), cap.seeds)
            } else {
                (connected.len(), cap.connected)
            };
            if bucket_len >= bucket_cap {
                continue;
            }
        }
        if render_cap.is_none() && index % 128 == 0 {
            ensure_brain_context_not_cancelled(cancel)?;
            let end = (index + 128).min(fused.len());
            hydrated_batch = render_brain_nodes_batch(store, &fused[index..end])?;
        }
        let node = if render_cap.is_none() {
            hydrated_batch.remove(uid).flatten()
        } else {
            render_brain_node(store, uid, *score)?
        };
        let Some(node) = node else {
            continue;
        };
        if is_seed {
            seeds.push(node);
        } else {
            connected.push(node);
        }
    }

    // nw-113: owners rank after every other connected node and only
    // `CONTEXT_MODULE_OWNER_CAP` are listed, as in code context. Applied
    // before pinning so a seed the caller named keeps its pinned place.
    tracing::debug!(
        elapsed_ms = profile_start.elapsed().as_millis() as u64,
        seeds = seeds.len(),
        connected = connected.len(),
        "brain context hydration complete"
    );
    let module_owners_omitted = rank_module_owners_last(&mut connected, |node| {
        nestweaver_schema::uid::is_module_owner_uid(&node.uid)
    });
    // nw-113: refill the places the hidden owners would have taken, as in
    // code context. Brain context has no engine-side limit, so it returns as
    // many real symbols as owners were hidden and the caller's limit cuts.
    // Not for a capped hydration (`investigate`), whose entries never list
    // owners and whose cap is its own.
    let mut below_floor_rows_cut = 0;
    if render_cap.is_none() {
        let owners_listed = connected
            .iter()
            .filter(|node| nestweaver_schema::uid::is_module_owner_uid(&node.uid))
            .count();
        // nw-113 Minor 1: the BM25 and semantic legs can list a node the
        // walk scored under the floor; it is not listed twice.
        let listed: std::collections::HashSet<&str> = seeds
            .iter()
            .chain(&connected)
            .map(|node| node.uid.as_str())
            .collect();
        let pool: Vec<&(String, f64)> = refill_pool
            .iter()
            .filter(|(uid, _)| !listed.contains(uid.as_str()) && !container_dropped.contains(uid))
            .collect();
        let (take, _, cut) = refill_count(
            module_owners_omitted + deep_owners,
            connected.len(),
            None,
            pool.len(),
            pool_cut,
        );
        below_floor_rows_cut = cut;
        let mut refill = Vec::with_capacity(take);
        for (uid, score) in pool.into_iter().take(take) {
            if let Some(node) = render_brain_node(store, uid, *score)? {
                refill.push(node);
            }
        }
        insert_refill(&mut connected, owners_listed, refill);
    }
    pin_direct_seeds_in_connected(&seeds, &mut connected, &direct_seed_uids);
    // nw-670 re-review N7: only notes/sections the caller NAMED pin their
    // code — not every member a `vlt:`/`repo:` container seed expanded to.
    let named_note_seeds = explicitly_named_seeds(&direct_seed_uids, &directly_named);
    let newly_rendered = pin_note_seed_code_links(
        store,
        &seeds,
        &mut connected,
        &direct_seed_uids,
        &named_note_seeds,
        &ppr,
        render_cap.and_then(|cap| cap.admit),
    )?;
    // N7: pins count toward a hydration cap (investigate) and its pre-cap
    // disclosure like any other admitted candidate.
    if let Some(cap) = render_cap {
        admitted_before_cap += newly_rendered;
        connected.truncate(cap.connected);
    }

    // Cover cancellation after inference/vector work but before the completed
    // result crosses the engine boundary into single-flight/cache publication.
    ensure_brain_context_not_cancelled(cancel)?;
    Ok(BrainContextResult {
        seeds,
        connected,
        unresolved_seeds: unresolved,
        expansion_terms,
        semantic_applied,
        // nw-686: a label-less UID seed set (`semantic_no_query_text`) is
        // excluded here -- the leg simply had nothing to embed, which is not
        // an unavailable/degraded vector store and would otherwise misreport
        // a healthy store as `vectors_unavailable` for every such query.
        semantic_unavailable: (semantic_requested && !semantic_applied && !semantic_no_query_text).then(|| serde_json::json!({
            "component": "semantic", "reason": semantic_reason, "pipeline": semantic_detail,
            "stage": match semantic_reason {
                "model_unavailable" => "model_load",
                "query_inference_failed" => "query_inference",
                "pipeline_mismatch" | "dimension_mismatch" | "pipeline_unavailable" => "pipeline_validation",
                "vector_artifact_corrupt" | "vectors_unavailable" => "vector_artifact",
                _ => "vector_search",
            },
            "remediation": "verify the configured embedding model and vector artifacts, then retry or rebuild embeddings"
        })),
        semantic_seed_count,
        degraded_components: if semantic_requested && !semantic_applied && !semantic_no_query_text {
            vec!["semantic".to_string()]
        } else {
            Vec::new()
        },
        // nw-393. Reported unconditionally: the seed cap is the engine's own,
        // it is not a policy any caller stated, and the `None` case already
        // encodes "no bare-name input was capped by it".
        seed_matches_total: seed_name_tally.total(),
        seed_matches_total_relation: seed_name_tally.total_relation(),
        seeds_truncated: seed_name_tally.truncated(),
        seed_resolution_limit: seed_name_tally.resolved().map(|_| SEED_NAME_MATCH_LIMIT),
        admitted_before_cap: render_cap.map(|_| admitted_before_cap),
        module_owners_omitted,
        below_floor_rows_cut,
    })
}

/// The PRF stoplist: the engine's built-in cross-domain [`crate::cross_domain::STOPLIST`].
///
/// Reused here so the store crate (which owns the PRF term-mining but cannot
/// depend on the engine) need not maintain a second stoplist — the engine
/// threads this list into `TantivyIndex::search_prf`.
pub fn nestweaver_store_stoplist() -> &'static [&'static str] {
    // The cross-domain STOPLIST is code-identifier oriented; PRF mines prose
    // (note/section text), so augment it with common English stopwords to keep
    // them out of expansion terms (query-drift guard). Combined once, leaked.
    static COMBINED: std::sync::OnceLock<Vec<&'static str>> = std::sync::OnceLock::new();
    COMBINED.get_or_init(|| {
        const ENGLISH: &[&str] = &[
            "the", "and", "for", "with", "that", "this", "from", "are", "was", "were", "but",
            "not", "you", "your", "its", "into", "over", "per", "via", "has", "have", "had",
            "will", "would", "can", "could", "should", "than", "then", "them", "they", "their",
            "what", "when", "which", "while", "about", "also", "been", "being", "does", "done",
            "each", "more", "most", "much", "such", "some", "only", "other", "these", "those",
            "there", "here", "because", "between", "all", "any", "out", "use", "used", "uses",
        ];
        crate::cross_domain::STOPLIST
            .iter()
            .copied()
            .chain(ENGLISH.iter().copied())
            .collect()
    })
}

/// Put query-resolved seeds at the front of `connected` so a tight token
/// budget cannot spend itself on semantic extras and omit the named seed.
///
/// `brain_context` JSON (the agent-visible payload) is the connected list.
/// Direct seeds used to live only in `seeds`, which that payload omits unless
/// `include_seeds` is set — and when they *were* copied into `connected`
/// (empty-connected fallback), they trailed KNN extras in fused order.
fn pin_direct_seeds_in_connected(
    seeds: &[BrainNode],
    connected: &mut Vec<BrainNode>,
    direct_seed_uids: &[String],
) {
    if direct_seed_uids.is_empty() {
        return;
    }
    let direct: std::collections::HashSet<&str> =
        direct_seed_uids.iter().map(String::as_str).collect();
    let mut pinned: Vec<BrainNode> = Vec::new();
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    for node in seeds.iter().chain(connected.iter()) {
        if direct.contains(node.uid.as_str()) && seen.insert(node.uid.clone()) {
            pinned.push(node.clone());
        }
    }
    if pinned.is_empty() {
        return;
    }
    connected.retain(|node| !direct.contains(node.uid.as_str()));
    pinned.append(connected);
    *connected = pinned;
}

/// nw-670 re-review N7: the direct seeds the caller NAMED, excluding the
/// members a `vlt:`/`repo:` container seed expanded to.
fn explicitly_named_seeds(
    direct_seed_uids: &[String],
    directly_named: &std::collections::HashSet<String>,
) -> Vec<String> {
    direct_seed_uids
        .iter()
        .filter(|uid| directly_named.contains(*uid))
        .cloned()
        .collect()
}

/// nw-670 re-review F2: at most this many symbols a note/section seed links
/// to directly are guaranteed a place in `connected`.
pub(crate) const NOTE_SEED_CODE_LINK_SLOTS: usize = 8;

/// nw-670 re-review F2: put the code a NOTE (or section) seed links to
/// directly right after the pinned seeds, strongest link first.
///
/// Hybrid fusion caps a candidate reached only through PPR at the PPR
/// weight (0.40 after tanh saturation), while entries that ALSO match BM25
/// or semantic search score higher — so a note seed's own `ClaimLedger` /
/// `readCsvRows` links ranked below every section that repeated a query
/// word, and "context for this note" came back without the code it names.
/// This narrowly guarantees those links slots, bounded by
/// [`NOTE_SEED_CODE_LINK_SLOTS`], and leaves the global fusion weights (and
/// symbol-seeded queries) untouched. `admit` is the caller's scope filter.
/// Returns how many pinned nodes were hydrated here (not already in
/// `connected`), for the caller's cap accounting. `named_seed_uids` are the
/// seeds the caller named explicitly (N7).
fn pin_note_seed_code_links(
    store: &GraphStore,
    seeds: &[BrainNode],
    connected: &mut Vec<BrainNode>,
    direct_seed_uids: &[String],
    named_seed_uids: &[String],
    ppr: &[(String, f64)],
    admit: Option<&dyn Fn(&str) -> bool>,
) -> Result<usize, anyhow::Error> {
    let direct: std::collections::HashSet<&str> =
        direct_seed_uids.iter().map(String::as_str).collect();
    let named: std::collections::HashSet<&str> =
        named_seed_uids.iter().map(String::as_str).collect();
    let mut note_seeds: Vec<String> = Vec::new();
    for node in seeds.iter().chain(connected.iter()) {
        if named.contains(node.uid.as_str())
            && (node.uid.starts_with("note:") || node.uid.starts_with("sec:"))
            && !note_seeds.contains(&node.uid)
        {
            note_seeds.push(node.uid.clone());
        }
    }
    if note_seeds.is_empty() {
        return Ok(0);
    }
    let ppr_score: std::collections::HashMap<&str, f64> = ppr
        .iter()
        .map(|(uid, score)| (uid.as_str(), *score))
        .collect();
    let mut edges = store
        .references_code_edges_from(&note_seeds)
        .map_err(|e| anyhow::anyhow!("read note seeds' code links: {e}"))?;
    edges.sort_by(|a, b| {
        b.2.total_cmp(&a.2).then_with(|| {
            let score = |uid: &str| ppr_score.get(uid).copied().unwrap_or(0.0);
            score(&b.1).total_cmp(&score(&a.1))
        })
    });
    let mut linked: Vec<BrainNode> = Vec::new();
    let mut hydrated = 0usize;
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    for (_, symbol, _) in &edges {
        if linked.len() >= NOTE_SEED_CODE_LINK_SLOTS {
            break;
        }
        if direct.contains(symbol.as_str())
            || !seen.insert(symbol.clone())
            || admit.is_some_and(|admit| !admit(symbol))
        {
            continue;
        }
        let node = match connected.iter().find(|node| &node.uid == symbol) {
            Some(existing) => Some(existing.clone()),
            None => {
                let node = render_brain_node(
                    store,
                    symbol,
                    ppr_score.get(symbol.as_str()).copied().unwrap_or(0.0),
                )?;
                hydrated += usize::from(node.is_some());
                node
            }
        };
        linked.extend(node);
    }
    if linked.is_empty() {
        return Ok(0);
    }
    let pinned: std::collections::HashSet<String> =
        linked.iter().map(|node| node.uid.clone()).collect();
    connected.retain(|node| !pinned.contains(&node.uid));
    let front = connected
        .iter()
        .take_while(|node| direct.contains(node.uid.as_str()))
        .count();
    connected.splice(front..front, linked);
    Ok(hydrated)
}

/// Tanh-based score normalization.
///
/// Divides each score by the median of non-zero scores, then applies `tanh`
/// to compress into (0, 1]. This is robust to outliers and works across
/// heterogeneous score distributions (PPR, BM25, cosine similarity).
fn tanh_normalize(scores: &[f64]) -> Vec<f64> {
    if scores.is_empty() {
        return vec![];
    }
    let nonzero: Vec<f64> = scores.iter().copied().filter(|s| *s > 0.0).collect();
    if nonzero.is_empty() {
        return vec![0.0; scores.len()];
    }
    let median = {
        let mut sorted = nonzero.clone();
        sorted.sort_by(|a, b| a.partial_cmp(b).unwrap());
        sorted[(sorted.len() - 1) / 2]
    };
    let scale = if median > 0.0 { median } else { 1.0 };
    scores.iter().map(|s| (s / scale).tanh()).collect()
}

/// Weighted score fusion (convex combination) of PPR, BM25, and semantic signals.
///
/// Each signal's raw scores are normalized via [`tanh_normalize`], then combined
/// as: `score(d) = w_ppr * norm_ppr(d) + w_bm25 * norm_bm25(d) + w_semantic * norm_sem(d)`.
///
/// Returns a fused list sorted descending by combined score.
pub fn weighted_score_fuse(
    ppr: &[(String, f64)],
    bm25: &[nestweaver_store::SearchHit],
    semantic: &[(String, f64)],
    w_ppr: f64,
    w_bm25: f64,
    w_semantic: f64,
) -> Vec<(String, f64)> {
    use std::collections::HashMap;

    let mut ppr_scores: HashMap<&str, f64> = HashMap::new();
    for (uid, score) in ppr {
        ppr_scores.insert(uid, *score);
    }

    let mut bm25_scores: HashMap<&str, f64> = HashMap::new();
    for hit in bm25 {
        bm25_scores.insert(&hit.uid, hit.score as f64);
    }

    let mut sem_scores: HashMap<&str, f64> = HashMap::new();
    for (uid, score) in semantic {
        sem_scores.insert(uid, *score);
    }

    // nw-322 (leg 2). This dedup was `if !all_uids.contains(uid)` — a linear
    // scan inside a loop over the union, so O(n²) in the union size. It is
    // invisible on a normal query, where n is the PPR frontier above
    // `min_score` plus the BM25 hits (thousands), and quadratic on
    // `investigate --scope project:<slug>`, which seeds PPR with the project's
    // ENTIRE membership while `ppr.rs` emits every seed unconditionally: n
    // becomes corpus-sized there and only there.
    //
    // The `HashSet` witness preserves insertion order exactly — the `Vec` still
    // decides the order, the set only answers "seen?" — so this is a
    // complexity change and not a behaviour change. `brain_context` and
    // `project_context` share this path, so it is the same saving for the two
    // most-called tools in the catalogue.
    let mut seen: std::collections::HashSet<&str> = std::collections::HashSet::new();
    let mut all_uids: Vec<&str> = Vec::new();
    for uid in ppr_scores
        .keys()
        .chain(bm25_scores.keys())
        .chain(sem_scores.keys())
    {
        if seen.insert(uid) {
            all_uids.push(uid);
        }
    }

    // Stable accumulation order also prevents floating-point normalization drift.
    all_uids.sort_unstable();

    let ppr_raw: Vec<f64> = all_uids
        .iter()
        .map(|u| ppr_scores.get(u).copied().unwrap_or(0.0))
        .collect();
    let bm25_raw: Vec<f64> = all_uids
        .iter()
        .map(|u| bm25_scores.get(u).copied().unwrap_or(0.0))
        .collect();
    let sem_raw: Vec<f64> = all_uids
        .iter()
        .map(|u| sem_scores.get(u).copied().unwrap_or(0.0))
        .collect();

    let ppr_norm = tanh_normalize(&ppr_raw);
    let bm25_norm = tanh_normalize(&bm25_raw);
    let sem_norm = tanh_normalize(&sem_raw);

    let mut results: Vec<(String, f64)> = all_uids
        .iter()
        .enumerate()
        .map(|(i, uid)| {
            let score = w_ppr * ppr_norm[i] + w_bm25 * bm25_norm[i] + w_semantic * sem_norm[i];
            (uid.to_string(), score)
        })
        .collect();

    results.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    results
}

fn looks_like_note_path(input: &str) -> bool {
    input.contains('/') || input.contains('\\') || input.to_lowercase().ends_with(".md")
}

/// A path-qualified wikilink (`Workspaces/Payments/Decisions`) omits `.md`,
/// so a path query without it also matches `<path>.md`.
fn note_path_matches(file_path: &str, query: &str) -> bool {
    let fp = file_path.replace('\\', "/").to_lowercase();
    let q = query
        .replace('\\', "/")
        .trim_start_matches("./")
        .to_lowercase();
    let matches = |q: &str| fp == q || fp.ends_with(&format!("/{q}"));
    matches(&q) || (q.contains('/') && !q.ends_with(".md") && matches(&format!("{q}.md")))
}

fn notes_matching_title(
    notes: &[nestweaver_schema::Note],
    title: &str,
) -> Vec<nestweaver_schema::Note> {
    let needle = title.to_lowercase();
    notes
        .iter()
        .filter(|n| n.title.to_lowercase() == needle)
        .cloned()
        .collect()
}

fn notes_matching_path(
    notes: &[nestweaver_schema::Note],
    path: &str,
) -> Vec<nestweaver_schema::Note> {
    notes
        .iter()
        .filter(|n| note_path_matches(&n.file_path, path))
        .cloned()
        .collect()
}

fn ambiguous_notes_error(input: &str, notes: &[nestweaver_schema::Note]) -> anyhow::Error {
    let listing = notes
        .iter()
        .map(|n| format!("  {} [Note] {}:0", n.uid, n.file_path))
        .collect::<Vec<_>>()
        .join("\n");
    anyhow::anyhow!(
        "Ambiguous: '{input}' matches {} notes (pass a UID or path):\n{listing}",
        notes.len()
    )
}

/// Per-call memo of the whole-table reads seed resolution falls back on.
///
/// QA (#12): every unresolved seed re-listed every note, every tag (twice),
/// every project and re-read the extensions sidecar, ~90 ms per seed, so the
/// 256-seed cap cost ~24 s. Each table is now read at most once per call and
/// shared by every seed, which makes the cap cheap without changing what
/// any single seed resolves to.
struct SeedLookups<'a> {
    store: &'a GraphStore,
    db_path: Option<&'a std::path::Path>,
    notes: Option<Vec<nestweaver_schema::Note>>,
    tags: Option<Vec<nestweaver_schema::Tag>>,
    projects: Option<Vec<nestweaver_schema::Project>>,
    extensions: Option<crate::extensions::ExtensionStore>,
    symbols: Option<nestweaver_store::SymbolNameTable>,
}

impl<'a> SeedLookups<'a> {
    fn new(store: &'a GraphStore, db_path: Option<&'a std::path::Path>) -> Self {
        Self {
            store,
            db_path,
            notes: None,
            tags: None,
            projects: None,
            extensions: None,
            symbols: None,
        }
    }

    fn notes(&mut self) -> Result<&[nestweaver_schema::Note], anyhow::Error> {
        if self.notes.is_none() {
            self.notes = Some(
                self.store
                    .list_notes(None)
                    .map_err(|e| anyhow::anyhow!(e))?,
            );
        }
        Ok(self.notes.as_deref().unwrap_or_default())
    }

    fn tag_uid(&mut self, name: &str) -> Result<Option<String>, anyhow::Error> {
        let needle = name.trim().to_lowercase();
        if needle.is_empty() {
            return Ok(None);
        }
        if self.tags.is_none() {
            self.tags = Some(self.store.list_tags(None).map_err(|e| anyhow::anyhow!(e))?);
        }
        Ok(self
            .tags
            .as_deref()
            .unwrap_or_default()
            .iter()
            .find(|t| t.name == needle)
            .map(|t| t.uid.clone()))
    }

    fn projects(&mut self) -> &[nestweaver_schema::Project] {
        if self.projects.is_none() {
            self.projects = Some(self.store.list_projects().unwrap_or_default());
        }
        self.projects.as_deref().unwrap_or_default()
    }

    fn extensions(&mut self) -> Option<&crate::extensions::ExtensionStore> {
        let db_path = self.db_path?;
        if self.extensions.is_none() {
            self.extensions = Some(crate::extensions::load_extensions(db_path));
        }
        self.extensions.as_ref()
    }

    fn symbols(&mut self) -> Result<&nestweaver_store::SymbolNameTable, anyhow::Error> {
        if self.symbols.is_none() {
            self.symbols = Some(
                self.store
                    .symbol_name_table()
                    .map_err(|e| anyhow::anyhow!(e))?,
            );
        }
        self.symbols
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("symbol name table unavailable"))
    }

    /// Unique note title or vault-relative path becomes a seed. Two+ title
    /// matches refuse instead of silently unioning every homonym.
    fn note_seeds(&mut self, trimmed: &str) -> Result<Option<Vec<String>>, anyhow::Error> {
        let notes = self.notes()?;
        if looks_like_note_path(trimmed) {
            let path_hits = notes_matching_path(notes, trimmed);
            match path_hits.len() {
                0 => {}
                1 => return Ok(Some(path_hits.into_iter().map(|n| n.uid).collect())),
                _ => return Err(ambiguous_notes_error(trimmed, &path_hits)),
            }
        }
        let title_hits = notes_matching_title(notes, trimmed);
        match title_hits.len() {
            0 => Ok(None),
            1 => Ok(Some(title_hits.into_iter().map(|n| n.uid).collect())),
            _ => Err(ambiguous_notes_error(trimmed, &title_hits)),
        }
    }
}

/// Per container seed (nw-609), PER CONTAINER -- two `vlt:` seeds get this
/// bound each:
///
/// - a `repo:` seed is pre-ranked by stored symbol PageRank and only its top
///   `CONTAINER_MEMBER_LIMIT` symbols enter the walk at all (mirroring
///   `project_context`'s `PROJECT_SYMBOL_SEED_LIMIT`);
/// - of the members that entered the walk, at most `CONTAINER_MEMBER_LIMIT`
///   stay in its result -- [`SEED_NAME_MATCH_LIMIT`] as seeds, the rest as
///   non-seed candidates. Every member beyond that is dropped from BOTH
///   `seeds` and `connected`, before hydration.
///
/// A repository can hold tens of thousands of symbols; nw-609's review found
/// every one personalizing PPR and then hydrated, before any limit or budget
/// (nw-322).
pub const CONTAINER_MEMBER_LIMIT: usize = 100;

#[cfg(test)]
thread_local! {
    /// Test seam: lowers [`CONTAINER_MEMBER_LIMIT`] for this thread so an
    /// end-to-end test can exercise the cut with a few dozen members instead
    /// of thousands.
    static CONTAINER_MEMBER_LIMIT_OVERRIDE: std::cell::Cell<Option<usize>> =
        const { std::cell::Cell::new(None) };
}

/// [`CONTAINER_MEMBER_LIMIT`], or the test override.
fn container_member_limit() -> usize {
    #[cfg(test)]
    if let Some(limit) = CONTAINER_MEMBER_LIMIT_OVERRIDE.with(std::cell::Cell::get) {
        return limit;
    }
    CONTAINER_MEMBER_LIMIT
}

/// A container seed's members as they enter the walk, and how many members
/// the container holds in all (the disclosed `seed_matches_total`).
struct ContainerMembers {
    uids: Vec<String>,
    total: usize,
}

/// Prefix of the error a brain-context call ends in when its only seeds are
/// containers that exist but hold nothing (a `vlt:` vault with no notes, a
/// `repo:` with no indexed symbols). Distinct from `No seeds resolved.`,
/// which means an input matched nothing at all.
pub const EMPTY_SEED_CONTAINER: &str = "Seed container is empty:";

fn empty_seed_container_message(uids: &[String]) -> String {
    let described: Vec<String> = uids
        .iter()
        .map(|uid| {
            if uid.starts_with("repo:") {
                format!("repository {uid} has no indexed symbols")
            } else {
                format!("vault {uid} has no notes")
            }
        })
        .collect();
    let mut remedies = Vec::new();
    if uids.iter().any(|uid| !uid.starts_with("repo:")) {
        remedies.push(
            "add notes to the vault and refresh it (`nestweaver brain refresh <vault root>`)",
        );
    }
    if uids.iter().any(|uid| uid.starts_with("repo:")) {
        remedies.push("re-index the repository (`nestweaver index --repo <path> --force`)");
    }
    format!(
        "{EMPTY_SEED_CONTAINER} {}, so there is nothing to seed from. To use it, {}; or seed \
         from a note, tag or symbol instead.",
        described.join("; "),
        remedies.join(", and ")
    )
}

/// Members of a container seed (nw-609): a vault's notes for `vlt:`, a
/// repository's top [`CONTAINER_MEMBER_LIMIT`] symbols by stored PageRank for
/// `repo:` (pre-ranked in the store, before the walk). `None` for any other UID form, which seeds PPR as itself.
///
/// Both containers had the same defect: neither a Vault nor a Repo node is in
/// any PPR scope, and `render_brain_node` renders neither, so the seed passed
/// the existence check and then produced nothing. `proj:` is NOT a container
/// here -- Project nodes and their membership edges are in
/// `GraphScope::unified()`, so PPR already expands them.
///
/// Every vault note enters the walk: notes carry no stored centrality to
/// pre-rank by (global PageRank is code-only), and the walk itself is what
/// ranks them. What bounds the cost is the post-walk cut in
/// [`cap_container_expansions`], which drops every member beyond
/// [`CONTAINER_MEMBER_LIMIT`] before fusion and hydration.
///
/// `list_notes_with_integrity` rather than `list_notes_lite`, which swallows
/// query errors into an empty list: an error here must surface, not
/// masquerade as an empty vault and become a "No seeds resolved" answer
/// about the wrong thing.
fn container_seed_members(
    store: &GraphStore,
    uid: &str,
) -> Result<Option<ContainerMembers>, anyhow::Error> {
    let mut uids: Vec<String> = if uid.starts_with("vlt:") {
        let (notes, _integrity) = store
            .list_notes_with_integrity(Some(uid))
            .map_err(|e| anyhow::anyhow!(e))?;
        notes.into_iter().map(|n| n.uid).collect()
    } else if uid.starts_with("repo:") {
        let (uids, total) = store
            .repo_symbol_seed_candidates(uid, container_member_limit())
            .map_err(|e| anyhow::anyhow!(e))?;
        return Ok(Some(ContainerMembers { uids, total }));
    } else {
        return Ok(None);
    };
    uids.sort_unstable();
    uids.dedup();
    let total = uids.len();
    Ok(Some(ContainerMembers { uids, total }))
}

/// What [`cap_container_expansions`] decided: the members that leave the
/// seed set, and the subset of those that must also leave the walk's result.
struct ContainerCut {
    demoted: std::collections::HashSet<String>,
    dropped: std::collections::HashSet<String>,
}

/// Per container: keep the top [`SEED_NAME_MATCH_LIMIT`] members by PPR
/// score (ties by UID, so the cut is deterministic) as seeds; then, up to
/// `member_limit` members in all, the best-scoring demoted members that
/// clear `PPR_MIN_SCORE` stay in the result as non-seed candidates; every
/// other member is dropped from the result -- from `seeds` AND `connected`.
/// Records each expansion in `tally`.
///
/// A member some input named DIRECTLY is not ranked here at all: it is a
/// seed regardless, and letting it take one of the container's slots made
/// the result hold one seed fewer than the direct seed plus the container's
/// disclosed count. The container's disclosed membership excludes it too.
///
/// Pure (no store), so the bound is unit-tested with a synthetic walk.
///
/// nw-609 review: the non-seed bar alone does not bound this. Every member
/// was a seed, so each still holds its own share of the personalization
/// mass, and a 2000-note vault's members all clear `1e-4`; PPR also returns
/// every seed regardless of score. Without the hard cap each one reached
/// fusion and a `render_brain_node` lookup before any limit or budget
/// (nw-322).
fn cap_container_expansions(
    container_expansions: &[ContainerMembers],
    ppr: &[(String, f64)],
    directly_named: &std::collections::HashSet<String>,
    member_limit: usize,
    tally: &mut SeedNameMatchTally,
) -> ContainerCut {
    let score: std::collections::HashMap<&str, f64> =
        ppr.iter().map(|(uid, s)| (uid.as_str(), *s)).collect();
    let score_of = |uid: &str| score.get(uid).copied().unwrap_or(0.0);
    let mut kept: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut survivors: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut candidates: std::collections::HashSet<String> = std::collections::HashSet::new();
    for members in container_expansions {
        let named_members = members
            .uids
            .iter()
            .filter(|uid| directly_named.contains(*uid))
            .count();
        let mut ranked: Vec<&String> = members
            .uids
            .iter()
            .filter(|uid| !directly_named.contains(*uid))
            .collect();
        ranked.sort_by(|a, b| score_of(b).total_cmp(&score_of(a)).then_with(|| a.cmp(b)));
        let take = ranked.len().min(SEED_NAME_MATCH_LIMIT);
        // The container's full membership (less the named members), not only
        // what entered the walk: a repo pre-ranked to its top symbols was cut
        // there too.
        let matched = members
            .total
            .saturating_sub(named_members)
            .max(ranked.len());
        tally.record_expansion(matched, take);
        kept.extend(ranked[..take].iter().map(|uid| (*uid).clone()));
        survivors.extend(
            ranked[take..]
                .iter()
                .filter(|uid| score_of(uid) > nestweaver_store::PPR_MIN_SCORE)
                .take(member_limit.saturating_sub(take))
                .map(|uid| (*uid).clone()),
        );
        candidates.extend(ranked[take..].iter().map(|uid| (*uid).clone()));
    }
    // `kept` wins over `candidates`: a member of two containers may be kept
    // by one and cut by the other.
    let demoted: std::collections::HashSet<String> = candidates
        .into_iter()
        .filter(|uid| !kept.contains(uid))
        .collect();
    let dropped = demoted
        .iter()
        .filter(|uid| !survivors.contains(*uid))
        .cloned()
        .collect();
    ContainerCut { demoted, dropped }
}

/// Existence is an identity check, not rendering: rendering may supply
/// fallback labels for orphan nodes. Only NotFound means an unresolved seed.
fn brain_seed_uid_exists(store: &GraphStore, uid: &str) -> Result<bool, anyhow::Error> {
    let exists = match uid.split_once(':').map(|(prefix, _)| prefix) {
        Some("sym") => store.lookup_symbol(uid).map(|_| true),
        Some("note") => store.lookup_note(uid).map(|_| true),
        Some("head") => store.lookup_heading(uid).map(|_| true),
        Some("sec") => store.lookup_section(uid).map(|_| true),
        Some("tag") => store.lookup_tag(uid).map(|_| true),
        Some("vlt") => store.lookup_vault(uid).map(|_| true),
        Some("repo") => store.lookup_repo(uid).map(|repo| repo.is_some()),
        Some("proj") => store.project_exists(uid),
        _ => return Ok(false),
    };
    match exists {
        Ok(exists) => Ok(exists),
        Err(nestweaver_store::StoreError::NotFound) => Ok(false),
        Err(error) => Err(error.into()),
    }
}

/// nw-686: the retrieval text a UID seed stands for. Embedding or BM25-
/// searching the raw UID matched hash-heavy headings instead of the node
/// itself. `Ok(None)` means "no label to search with" (unknown prefix, or a
/// node whose label is empty/whitespace) -- callers must skip the leg
/// cleanly in that case rather than feed it an empty string.
fn brain_seed_query_text(store: &GraphStore, uid: &str) -> Result<Option<String>, anyhow::Error> {
    let text = match uid.split_once(':').map(|(prefix, _)| prefix) {
        Some("sym") => store.lookup_symbol(uid).map(|s| Some(s.name)),
        Some("note") => store.lookup_note(uid).map(|n| Some(n.title)),
        Some("head") => store.lookup_heading(uid).map(|h| Some(h.text)),
        Some("sec") => store.lookup_section(uid).and_then(|s| match s.heading_uid {
            Some(h) => store.lookup_heading(&h).map(|h| Some(h.text)),
            None => store.lookup_note(&s.note_uid).map(|n| Some(n.title)),
        }),
        Some("tag") => store.lookup_tag(uid).map(|t| Some(t.name)),
        Some("vlt") => store.lookup_vault(uid).map(|v| Some(v.name)),
        Some("repo") => store
            .lookup_repo(uid)
            .map(|r| r.map(|r| r.name.unwrap_or(r.url))),
        // nw-686: no uid-keyed getter exists for Project (only
        // `lookup_project_by_name` and `project_exists`); `list_projects`
        // is the one already-established "cheap" fallback in this file
        // (`lookup_repo` above does the identical list-then-find scan for
        // Repo), so reuse that pattern rather than add a new query path.
        Some("proj") => store
            .list_projects()
            .map(|projects| projects.into_iter().find(|p| p.uid == uid).map(|p| p.name)),
        _ => Ok(None),
    };
    match text {
        Ok(t) => Ok(t.filter(|t: &String| !t.trim().is_empty())),
        Err(nestweaver_store::StoreError::NotFound) => Ok(None),
        Err(error) => Err(error.into()),
    }
}

/// Hydrate a bounded chunk with primary-key batch reads. If any batch cannot
/// be decoded, the original per-node path preserves its precise error and
/// missing-node behavior. This changes neither ranking nor the result cap.
fn render_brain_nodes_batch(
    store: &GraphStore,
    inputs: &[(String, f64)],
) -> Result<HashMap<String, Option<BrainNode>>, anyhow::Error> {
    let attempt = || -> Result<HashMap<String, Option<BrainNode>>, anyhow::Error> {
        let ids = |prefix: &str| -> Vec<String> {
            inputs
                .iter()
                .filter(|(uid, _)| uid.starts_with(prefix))
                .map(|(uid, _)| uid.clone())
                .collect()
        };
        let symbols: HashMap<_, _> = store
            .lookup_symbols_by_uids(&ids("sym:"))?
            .into_iter()
            .map(|symbol| (symbol.uid.clone(), symbol))
            .collect();
        let sections: HashMap<_, _> = store
            .lookup_sections_by_uids(&ids("sec:"))?
            .into_iter()
            .map(|section| (section.uid.clone(), section))
            .collect();
        let mut heading_ids = ids("head:");
        heading_ids.extend(
            sections
                .values()
                .filter_map(|section| section.heading_uid.clone()),
        );
        heading_ids.sort();
        heading_ids.dedup();
        let (headings, integrity) = store.lookup_headings_by_uids_with_integrity(&heading_ids)?;
        if !integrity.is_complete() {
            anyhow::bail!("heading batch has corrupt rows");
        }
        let headings: HashMap<_, _> = headings
            .into_iter()
            .map(|heading| (heading.uid.clone(), heading))
            .collect();
        let mut note_ids = ids("note:");
        note_ids.extend(sections.values().map(|section| section.note_uid.clone()));
        note_ids.extend(headings.values().map(|heading| heading.note_uid.clone()));
        note_ids.sort();
        note_ids.dedup();
        let notes: HashMap<_, _> = store
            .lookup_notes_by_uids(&note_ids)?
            .into_iter()
            .map(|note| (note.uid.clone(), note))
            .collect();
        let mut out = HashMap::with_capacity(inputs.len());
        for (uid, score) in inputs {
            let node = if uid.starts_with("sym:") {
                symbols.get(uid).map(|symbol| BrainNode {
                    uid: symbol.uid.clone(),
                    kind: format!("Symbol/{}", symbol.kind),
                    title: symbol.display_name().into_owned(),
                    location: format!("{}:{}", symbol.file_path, symbol.start_line),
                    relevance: *score,
                    inline_body: None,
                    body_complete: true,
                })
            } else if uid.starts_with("note:") {
                notes.get(uid).map(|note| BrainNode {
                    uid: note.uid.clone(),
                    kind: format!("Note/{}", note.note_kind),
                    title: note.title.clone(),
                    location: note.file_path.clone(),
                    relevance: *score,
                    inline_body: None,
                    body_complete: true,
                })
            } else if uid.starts_with("head:") {
                let heading = headings.get(uid);
                Some(BrainNode {
                    uid: uid.clone(),
                    kind: "Heading".to_string(),
                    title: heading.map_or_else(|| uid.clone(), |heading| heading.text.clone()),
                    location: heading
                        .and_then(|heading| notes.get(&heading.note_uid))
                        .map_or_else(String::new, |note| note.file_path.clone()),
                    relevance: *score,
                    inline_body: None,
                    body_complete: true,
                })
            } else if uid.starts_with("sec:") {
                let section = sections.get(uid);
                let title = match section {
                    Some(section) => {
                        let note = notes.get(&section.note_uid);
                        section
                            .heading_uid
                            .as_ref()
                            .and_then(|id| headings.get(id))
                            .map(|heading| heading.text.clone())
                            .unwrap_or_else(|| {
                                let preview = section
                                    .text_content
                                    .chars()
                                    .take(60)
                                    .collect::<String>()
                                    .replace('\n', " ");
                                let ellipsis = if section.text_content.len() > 60 {
                                    "..."
                                } else {
                                    ""
                                };
                                format!(
                                    "{} \u{2014} {preview}{ellipsis}",
                                    note.map_or("Untitled", |note| note.title.as_str())
                                )
                            })
                    }
                    None => uid.clone(),
                };
                Some(BrainNode {
                    uid: uid.clone(),
                    kind: "Section".to_string(),
                    title,
                    location: section
                        .and_then(|section| notes.get(&section.note_uid))
                        .map_or_else(String::new, |note| note.file_path.clone()),
                    relevance: *score,
                    inline_body: None,
                    body_complete: true,
                })
            } else {
                render_brain_node(store, uid, *score)?
            };
            out.insert(uid.clone(), node);
        }
        Ok(out)
    };
    match attempt() {
        Ok(nodes) => Ok(nodes),
        Err(error) => {
            GraphStore::check_read_deadline()?;
            tracing::debug!(%error, "brain context batch hydration fell back to individual reads");
            inputs
                .iter()
                .map(|(uid, score)| Ok((uid.clone(), render_brain_node(store, uid, *score)?)))
                .collect()
        }
    }
}

/// Resolve a UID to a printable `BrainNode` by dispatching on UID prefix.
/// Returns Ok(None) if the node can't be found (silently dropped from
/// results — should only happen for stale/orphan UIDs).
pub(crate) fn render_brain_node(
    store: &GraphStore,
    uid: &str,
    score: f64,
) -> Result<Option<BrainNode>, anyhow::Error> {
    if uid.starts_with("sym:") {
        match store.lookup_symbol(uid) {
            Ok(s) => Ok(Some(BrainNode {
                title: s.display_name().into_owned(),
                uid: s.uid,
                kind: format!("Symbol/{}", s.kind),
                location: format!("{}:{}", s.file_path, s.start_line),
                relevance: score,
                inline_body: None,
                body_complete: true,
            })),
            Err(nestweaver_store::StoreError::NotFound) => Ok(None),
            Err(e) => Err(anyhow::anyhow!(e)),
        }
    } else if uid.starts_with("note:") {
        match store.lookup_note(uid) {
            Ok(n) => Ok(Some(BrainNode {
                uid: n.uid,
                kind: format!("Note/{}", n.note_kind),
                title: n.title,
                location: n.file_path,
                relevance: score,
                inline_body: None,
                body_complete: true,
            })),
            Err(nestweaver_store::StoreError::NotFound) => Ok(None),
            Err(e) => Err(anyhow::anyhow!(e)),
        }
    } else if uid.starts_with("head:") {
        // Look up the Heading node for its text; fall back to UID.
        let (title, location) = match store.lookup_heading(uid) {
            Ok(h) => {
                let parent_path = store
                    .lookup_note(&h.note_uid)
                    .map(|n| n.file_path)
                    .unwrap_or_default();
                (h.text, parent_path)
            }
            Err(_) => (uid.to_string(), String::new()),
        };
        Ok(Some(BrainNode {
            uid: uid.to_string(),
            kind: "Heading".to_string(),
            title,
            location,
            relevance: score,
            inline_body: None,
            body_complete: true,
        }))
    } else if uid.starts_with("sec:") {
        // Look up the Section node and derive a readable title from the
        // parent note title + section body preview.
        let (title, location) = match store.lookup_section(uid) {
            Ok(sec) => {
                let parent_note = store.lookup_note(&sec.note_uid).ok();
                let heading_text = sec
                    .heading_uid
                    .as_deref()
                    .and_then(|h_uid| store.lookup_heading(h_uid).ok())
                    .map(|h| h.text);

                let title = if let Some(heading) = heading_text {
                    heading
                } else {
                    // No heading -- build "{parent_note_title} -- {first_60_chars}..."
                    let note_title = parent_note
                        .as_ref()
                        .map(|n| n.title.as_str())
                        .unwrap_or("Untitled");
                    let body_preview: String = sec
                        .text_content
                        .chars()
                        .take(60)
                        .collect::<String>()
                        .replace('\n', " ");
                    let ellipsis = if sec.text_content.len() > 60 {
                        "..."
                    } else {
                        ""
                    };
                    format!("{note_title} \u{2014} {body_preview}{ellipsis}")
                };

                let loc = parent_note.map(|n| n.file_path).unwrap_or_default();
                (title, loc)
            }
            Err(_) => (uid.to_string(), String::new()),
        };
        Ok(Some(BrainNode {
            uid: uid.to_string(),
            kind: "Section".to_string(),
            title,
            location,
            relevance: score,
            inline_body: None,
            body_complete: true,
        }))
    } else if uid.starts_with("tag:") {
        let tag_name = store
            .lookup_tag(uid)
            .map(|t| t.name)
            .unwrap_or_else(|_| uid.to_string());
        Ok(Some(BrainNode {
            uid: uid.to_string(),
            kind: "Tag".to_string(),
            title: if tag_name.is_empty() {
                uid.to_string()
            } else {
                tag_name
            },
            location: String::new(),
            relevance: score,
            inline_body: None,
            body_complete: true,
        }))
    } else {
        Ok(None)
    }
}

/// Feature F6 — per-path dampen/boost ranking priors.
///
/// Apply a continuous, query-independent prior on result relevance keyed by
/// file-path glob. For each node, the rule whose glob matches the node's
/// `location` and appears **last** in the merged (dampen-then-boost) rule list
/// wins (last-match-wins); the node's `relevance` is multiplied by that rule's
/// multiplier and the **final product** is clamped to
/// `[RANKING_MULTIPLIER_MIN, RANKING_MULTIPLIER_MAX]`. A node whose location
/// matches no rule is left unchanged.
///
/// Must be applied AFTER fusion (RRF is rank-only, so applying before it
/// no-ops) and BEFORE the caller's sort / truncation. Empty `rules` → no-op.
///
/// The matcher is rebuilt per call from `rules`; callers invoke this once per
/// result set so the cost is negligible. Invalid globs are skipped (and warned)
/// rather than failing the whole query.
pub fn apply_ranking_priors(nodes: &mut [BrainNode], rules: &RankingConfig) {
    if rules.is_empty() || nodes.is_empty() {
        return;
    }

    // Compile each rule's glob into a matcher, preserving order. A rule whose
    // glob fails to compile is dropped (logged) — one bad glob must not break
    // ranking for the rest.
    let ordered = rules.ordered_rules();
    let compiled: Vec<(globset::GlobMatcher, f64)> = ordered
        .iter()
        .filter_map(|rule| match globset::Glob::new(&rule.glob) {
            Ok(g) => Some((g.compile_matcher(), rule.multiplier)),
            Err(e) => {
                tracing::warn!(glob = %rule.glob, error = %e, "skipping invalid ranking glob");
                None
            }
        })
        .collect();
    if compiled.is_empty() {
        return;
    }

    for node in nodes.iter_mut() {
        // `location` may carry a trailing `:line` (Symbol nodes render as
        // `path:line`); strip it so the glob matches the path itself.
        let path = node
            .location
            .rsplit_once(':')
            .filter(|(_, line)| !line.is_empty() && line.chars().all(|c| c.is_ascii_digit()))
            .map(|(p, _)| p)
            .unwrap_or(node.location.as_str());

        // Last-match-wins: scan in order and keep the multiplier of the last
        // matching rule.
        let mut chosen: Option<f64> = None;
        for (matcher, multiplier) in &compiled {
            if matcher.is_match(path) {
                chosen = Some(*multiplier);
            }
        }

        if let Some(multiplier) = chosen {
            node.relevance =
                (node.relevance * multiplier).clamp(RANKING_MULTIPLIER_MIN, RANKING_MULTIPLIER_MAX);
        }
    }
}

/// Dry-run companion to [`apply_ranking_priors`] for a single location.
///
/// Given a node's file-path `location` and the ranking `rules`, returns the
/// last matching rule (its glob + multiplier, last-match-wins) — or `None` when
/// nothing matches — alongside the `final_relevance` that
/// [`apply_ranking_priors`] would produce from `base_relevance`. Used by the
/// `nestweaver ranking explain` CLI dry-run so the binary need not depend on
/// `globset` or duplicate the matching/clamping math.
pub fn explain_ranking_prior(
    location: &str,
    base_relevance: f64,
    rules: &RankingConfig,
) -> (Option<(String, f64)>, f64) {
    // Strip a trailing `:line` (Symbol locations render as `path:line`).
    let path = location
        .rsplit_once(':')
        .filter(|(_, line)| !line.is_empty() && line.chars().all(|c| c.is_ascii_digit()))
        .map(|(p, _)| p)
        .unwrap_or(location);

    let mut matched: Option<(String, f64)> = None;
    for rule in rules.ordered_rules() {
        match globset::Glob::new(&rule.glob) {
            Ok(g) if g.compile_matcher().is_match(path) => {
                matched = Some((rule.glob.clone(), rule.multiplier));
            }
            Ok(_) => {}
            Err(e) => {
                tracing::warn!(glob = %rule.glob, error = %e, "skipping invalid ranking glob");
            }
        }
    }

    let final_relevance = match &matched {
        Some((_, multiplier)) => {
            (base_relevance * multiplier).clamp(RANKING_MULTIPLIER_MIN, RANKING_MULTIPLIER_MAX)
        }
        None => base_relevance,
    };
    (matched, final_relevance)
}

/// Feature F8 — tiered inline bodies.
///
/// Populate `inline_body` on each node whose **normalized** relevance clears
/// `threshold`. Relevance is normalized against the maximum relevance in
/// `nodes`, so the threshold (e.g. 0.75) is meaningful regardless of the raw
/// PPR/RRF score scale. Bodies are truncated to `max_body_tokens`
/// (chars/4 estimate) and, when `token_budget` is `Some`, charged against the
/// budget in rank order: once the budget would be exceeded, lower-ranked nodes
/// are left metadata-only (`inline_body = None`) — the node itself is never
/// dropped.
///
/// Source of the body by kind:
/// - `Section` → the stored `text_content`.
/// - `Note` → the concatenated text of its sections.
/// - `Symbol/*` → the symbol's source span, read from `root` via the
///   `read_symbols` span logic.
/// - other kinds (Heading, Tag) → no inline body.
///
/// Callers opt in by calling this at all; it is never invoked on the
/// default (off) path.
/// Resolves a symbol's `repo_uid` to a [`ContentReader`] for reading its source
/// span. In server mode callers pass a resolver that yields a `GitBareReader`
/// for the repo's bare clone; in local mode they pass `None` and reads fall back
/// to a `FilesystemReader` rooted at `root`.
///
/// [`ContentReader`]: crate::content_reader::ContentReader
pub type InlineBodyReaderResolver<'a> =
    dyn Fn(&str) -> Option<Box<dyn crate::content_reader::ContentReader>> + 'a;

pub fn populate_inline_bodies(
    store: &GraphStore,
    nodes: &mut [BrainNode],
    root: &std::path::Path,
    threshold: f64,
    max_body_tokens: usize,
    token_budget: Option<usize>,
    reader_resolver: Option<&InlineBodyReaderResolver>,
) {
    populate_inline_bodies_with_overrides(
        store,
        nodes,
        root,
        threshold,
        max_body_tokens,
        token_budget,
        &InlineBodyOverrides {
            reader_resolver,
            always_include: &std::collections::HashSet::new(),
        },
    )
}

/// nw-476 (quality review, round 3). Bundles [`populate_inline_bodies_with_overrides`]'s
/// two less-common knobs into one value, keeping that function (and
/// [`populate_inline_bodies`]) at 7 positional parameters instead of 8 —
/// under clippy's `too_many_arguments` threshold without an `#[allow]`.
#[derive(Clone, Copy)]
pub struct InlineBodyOverrides<'a> {
    pub reader_resolver: Option<&'a InlineBodyReaderResolver<'a>>,
    /// UIDs that bypass the normalized-relevance threshold check entirely —
    /// they inline (budget permitting) regardless of their `relevance`
    /// value. See [`populate_inline_bodies_with_overrides`] for why this
    /// exists.
    pub always_include: &'a std::collections::HashSet<String>,
}

/// nw-476 (quality review, round 3). Like [`populate_inline_bodies`], but
/// `overrides.always_include` names UIDs that bypass the normalized-
/// relevance threshold check entirely — they inline (budget permitting)
/// regardless of their `relevance` value. Additive: `populate_inline_bodies`
/// is now a thin wrapper over this function with an empty override set, so
/// its signature and every existing call site are unchanged.
///
/// Added for `investigate()`'s render-cap-injection fix (nw-476, quality
/// review): a pinned exact match rescued from beyond `RenderCap`'s margin
/// gets its `relevance` set to an honest display-only floor (`0.0`, since
/// its true fused score was never computed — see the injection site in
/// `investigate.rs`), and that floor must NOT also decide inlining
/// eligibility for the very entry this fix exists to surface. `matched_query
/// == Some(Exact)` entries are always in `always_include`, independent of
/// what `relevance` says.
pub fn populate_inline_bodies_with_overrides(
    store: &GraphStore,
    nodes: &mut [BrainNode],
    root: &std::path::Path,
    threshold: f64,
    max_body_tokens: usize,
    token_budget: Option<usize>,
    overrides: &InlineBodyOverrides<'_>,
) {
    let InlineBodyOverrides {
        reader_resolver,
        always_include,
    } = *overrides;
    let max_relevance = nodes.iter().map(|n| n.relevance).fold(0.0_f64, f64::max);
    if max_relevance <= 0.0 && always_include.is_empty() {
        return;
    }
    let max_body_chars = max_body_tokens.saturating_mul(4);
    let mut used_tokens = 0usize;

    // One reader call per source file shares read_symbols' parsed-file cache.
    // Keep the original node order below for the inline token budget.
    let mut groups: std::collections::HashMap<(String, String), Vec<String>> =
        std::collections::HashMap::new();
    for node in nodes.iter().filter(|node| node.uid.starts_with("sym:")) {
        let eligible = always_include.contains(&node.uid)
            || (if max_relevance > 0.0 {
                node.relevance / max_relevance
            } else {
                0.0
            }) >= threshold;
        if eligible && let Ok(symbol) = store.lookup_symbol(&node.uid) {
            groups
                .entry((symbol.repo_uid, symbol.file_path))
                .or_default()
                .push(node.uid.clone());
        }
    }
    let mut bodies = std::collections::HashMap::new();
    for ((repo_uid, _file_path), uids) in groups {
        let reader = reader_resolver.and_then(|resolve| resolve(&repo_uid));
        let result = if let Some(reader) = reader {
            Some(crate::read_symbols::read_symbols(
                store,
                &uids,
                reader.as_ref(),
                0,
                None,
            ))
        } else {
            let local_root;
            let reader_root = if root == std::path::Path::new(OWNING_REPO_SOURCE_ROOT) {
                local_root = crate::read_symbols::repo_local_root(store, &repo_uid);
                local_root.as_deref()
            } else {
                Some(root)
            };
            reader_root.map(|path| {
                let reader = crate::content_reader::FilesystemReader::new(path);
                crate::read_symbols::read_symbols(store, &uids, &reader, 0, None)
            })
        };
        if let Some(result) = result {
            bodies.extend(
                result
                    .symbols
                    .into_iter()
                    .filter(|window| !window.body.is_empty())
                    .map(|window| {
                        (
                            window.uid,
                            truncate_body_to_chars(window.body, max_body_chars),
                        )
                    }),
            );
        }
    }

    for node in nodes.iter_mut() {
        if !always_include.contains(&node.uid) {
            // `max_relevance` can still be `<= 0.0` here (e.g. every OTHER
            // node also has non-positive relevance while `always_include`
            // is non-empty) — guard the division rather than let a `0.0 /
            // 0.0` NaN silently pass or fail the threshold unpredictably.
            let normalized = if max_relevance > 0.0 {
                node.relevance / max_relevance
            } else {
                0.0
            };
            if normalized < threshold {
                continue;
            }
        }
        let body = if node.uid.starts_with("sym:") {
            bodies.get(&node.uid).cloned()
        } else {
            fetch_node_body(store, &node.uid, root, reader_resolver)
                .filter(|body| !body.is_empty())
                .map(|body| truncate_body_to_chars(body, max_body_chars))
        };
        let Some((body, complete)) = body else {
            continue;
        };
        // Token-budget gate: charge inline bodies ahead of metadata. The first
        // qualifying node is always allowed (mirrors read_symbols), so a single
        // oversized body never starves the whole result.
        if let Some(budget) = token_budget {
            let cost = estimate_tokens(&body);
            if used_tokens > 0 && used_tokens + cost > budget {
                continue;
            }
            used_tokens += cost;
        }
        node.inline_body = Some(body);
        node.body_complete = complete;
    }
}

/// Resolve a node UID to its source body for inline embedding. Returns `None`
/// for kinds without a meaningful body (Heading, Tag) or on lookup failure.
/// Sentinel used by callers that omit a source root. An empty root remains
/// a refused reader (for an explicitly rejected root).
pub const OWNING_REPO_SOURCE_ROOT: &str = "nestweaver:owning-repository-root";

fn fetch_node_body(
    store: &GraphStore,
    uid: &str,
    root: &std::path::Path,
    reader_resolver: Option<&InlineBodyReaderResolver>,
) -> Option<String> {
    if uid.starts_with("sym:") {
        // In server mode the source lives in a bare clone, not on disk. Resolve
        // the symbol's repo and ask the caller-supplied resolver for the right
        // reader (a GitBareReader); only fall back to the filesystem when no
        // resolver is given (local mode) or the repo can't be resolved —
        // otherwise a FilesystemReader over a bare repo returns an empty body.
        if let Some(resolve) = reader_resolver
            && let Ok(sym) = store.lookup_symbol(uid)
            && let Some(reader) = resolve(&sym.repo_uid)
        {
            let res = crate::read_symbols::read_symbols(
                store,
                &[uid.to_string()],
                reader.as_ref(),
                0,
                None,
            );
            return res.symbols.into_iter().next().map(|w| w.body);
        }
        let local_root;
        let root = if root == std::path::Path::new(OWNING_REPO_SOURCE_ROOT) {
            let symbol = store.lookup_symbol(uid).ok()?;
            local_root = crate::read_symbols::repo_local_root(store, &symbol.repo_uid)?;
            local_root.as_path()
        } else {
            root
        };
        let reader = crate::content_reader::FilesystemReader::new(root);
        let res = crate::read_symbols::read_symbols(store, &[uid.to_string()], &reader, 0, None);
        return res.symbols.into_iter().next().map(|w| w.body);
    }
    if uid.starts_with("sec:") {
        return store.lookup_section(uid).ok().map(|s| s.text_content);
    }
    if uid.starts_with("note:") {
        let sections = store.sections_in_note(uid).ok()?;
        if sections.is_empty() {
            return None;
        }
        let mut combined: Vec<(u32, String)> = sections
            .into_iter()
            .map(|s| (s.start_line, s.text_content))
            .collect();
        combined.sort_by_key(|(line, _)| *line);
        return Some(
            combined
                .into_iter()
                .map(|(_, t)| t)
                .collect::<Vec<_>>()
                .join("\n\n"),
        );
    }
    None
}

// ── List helpers ──────────────────────────────────────────────────────────────

/// List all repos, optionally filtered by instance ID.
pub fn list_repos(
    store: &GraphStore,
    instance_id: Option<&str>,
) -> Result<Vec<Repo>, anyhow::Error> {
    store
        .list_repos(instance_id)
        .map_err(|e| anyhow::anyhow!(e))
}

/// List all services, optionally filtered by instance ID.
pub fn list_services(
    store: &GraphStore,
    instance_id: Option<&str>,
) -> Result<Vec<Service>, anyhow::Error> {
    store
        .list_services(instance_id)
        .map_err(|e| anyhow::anyhow!(e))
}

/// One service that matched a `service-summary` name, enough to disambiguate by.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct ServiceCandidate {
    pub uid: String,
    pub name: String,
    pub repo_uid: String,
}

/// An entry point of a service, as `service-summary --help` has always promised.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct ServiceEntryPoint {
    pub uid: String,
    pub name: String,
    pub kind: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub entry_point_kind: Option<String>,
    pub file_path: String,
    pub start_line: u32,
}

/// The ONE answer `service-summary` has, on every route.
///
/// nw-311. Two defects met here. (a) `--help` says "Show a service summary with
/// entry points" and nothing anywhere ever queried one. (b) The direct CLI path
/// warned on an ambiguous name and listed every candidate UID, while the daemon
/// path — which runs first and `return`s on success, so the correct code below
/// it is unreachable whenever a daemon is up, which is the default — resolved
/// with `.find()` server-side and returned a bare `Service` that had nowhere to
/// put "6 others matched". Same command, two answers, and the caller could not
/// detect the substitution.
///
/// `service` is flattened so the payload stays a superset of the bare `Service`
/// both routes used to emit: an existing consumer keeps working and gains the
/// disclosure, rather than being broken into noticing it.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct ServiceSummary {
    #[serde(flatten)]
    pub service: Service,
    /// How many services the name matched. `> 1` means the answer below is ONE
    /// of several and the caller asked a question with more than one answer.
    pub matched: usize,
    /// Every other candidate, so the caller can re-ask unambiguously.
    #[serde(default)]
    pub alternatives: Vec<ServiceCandidate>,
    /// The entry points `--help` promises.
    #[serde(default)]
    pub entry_points: Vec<ServiceEntryPoint>,
}

impl ServiceSummary {
    /// The human-facing ambiguity warning, written ONCE.
    ///
    /// Both CLI routes render this. The previous divergence was not a missing
    /// feature but a warning that existed on one route and had no home on the
    /// other; extracting it is what stops a third route from losing it again.
    pub fn ambiguity_warning(&self, requested: &str) -> Option<String> {
        if self.matched <= 1 {
            return None;
        }
        let mut out = format!(
            "warning: '{requested}' matches {} services; showing the first — \
             pass the full UID to disambiguate:\n",
            self.matched
        );
        out.push_str(&format!("  {} ({})\n", self.service.uid, self.service.name));
        for candidate in &self.alternatives {
            out.push_str(&format!("  {} ({})\n", candidate.uid, candidate.name));
        }
        Some(out)
    }
}

/// Resolve a service by name or UID and describe it fully.
///
/// `repo` is the disambiguator 6.4.0 already shipped for `impact` ("apply
/// `--repo` to uniquely-resolving names, not just ambiguous ones") and which
/// this command was left without. It is resolved through
/// [`crate::resolve_repo_selector`], the canonical resolver, so an unknown
/// selector is an error rather than a silent empty match.
///
/// Returns `Ok(None)` when nothing matched — "not found" is not an error here,
/// it is an answer with its own exit code.
pub fn service_summary(
    store: &GraphStore,
    name: &str,
    instance_id: Option<&str>,
    repo: Option<&str>,
) -> Result<Option<ServiceSummary>, anyhow::Error> {
    let services = list_services(store, instance_id)?;

    let repo_uid = match repo {
        Some(selector) => {
            let repos = store
                .list_repos(instance_id)
                .map_err(|e| anyhow::anyhow!(e))?;
            // Typed like every repo filter, so a caller can tell not found,
            // ambiguous and malformed apart.
            Some(
                crate::resolve_repo_selector(&repos, selector)
                    .map_err(|error| {
                        anyhow::Error::new(crate::node_scope::RepoFilterUnresolved::new(
                            selector, &error,
                        ))
                    })?
                    .uid
                    .clone(),
            )
        }
        None => None,
    };

    let mut matches: Vec<&Service> = services
        .iter()
        .filter(|s| s.name == name || s.uid == name)
        .filter(|s| repo_uid.as_deref().is_none_or(|uid| s.repo_uid == uid))
        .collect();
    // Deterministic: the store's row order is not a ranking, and "the first
    // match" must not depend on it.
    matches.sort_by(|a, b| a.uid.cmp(&b.uid));

    let Some(chosen) = matches.first().copied() else {
        return Ok(None);
    };

    let entry_points = store
        .symbols_in_service(&chosen.uid)
        .map_err(|e| anyhow::anyhow!(e))?
        .into_iter()
        .filter(|symbol| symbol.is_entry_point)
        .map(|symbol| ServiceEntryPoint {
            uid: symbol.uid,
            name: symbol.name,
            kind: symbol.kind.to_string(),
            entry_point_kind: symbol.entry_point_kind.map(|kind| format!("{kind:?}")),
            file_path: symbol.file_path,
            start_line: symbol.start_line,
        })
        .collect();

    Ok(Some(ServiceSummary {
        service: chosen.clone(),
        matched: matches.len(),
        alternatives: matches
            .iter()
            .skip(1)
            .map(|s| ServiceCandidate {
                uid: s.uid.clone(),
                name: s.name.clone(),
                repo_uid: s.repo_uid.clone(),
            })
            .collect(),
        entry_points,
    }))
}

/// Estimate the number of tokens in `text` using the (len + 3) / 4 rule.
fn estimate_tokens(text: &str) -> usize {
    text.len().div_ceil(4)
}

/// [`generate_repo_map`]'s text, plus enough to tell a COMPLETE map from a
/// CUT one and to attribute each file to the repo it came from.
///
/// nw-397. `--token-budget 3000/20000/999999999` all returned only
/// `token_count`: no `truncated`, `files_returned` or `files_total`, so a
/// caller could not distinguish a map that fit from one that stopped
/// mid-listing — the same shape as nw-357/nw-362, both already fixed on
/// other surfaces by adding exactly these fields. `truncated()` mirrors
/// [`crate::hubs::HubNodes::truncated`]/[`crate::bridges::BridgeNodes::truncated`]'s
/// `>` (not `!=`) definition for the same reason: a caller who asked for more
/// than exists was given everything, which is not a cut.
pub struct RepoMap {
    pub map: String,
    /// Files whose full symbol listing made it into `map` before the budget
    /// was exhausted. A file whose HEADER was written but whose symbol list
    /// was cut mid-way does not count — this is "how many files you can
    /// trust are complete", not "how many headers appear".
    pub files_returned: usize,
    /// Files that had at least one symbol and were therefore candidates for
    /// inclusion — the population `files_returned` was cut from.
    pub files_total: usize,
}

impl RepoMap {
    pub fn truncated(&self) -> bool {
        self.files_total > self.files_returned
    }
}

/// [`generate_repo_map`], with truncation counts and repo attribution
/// retained. Prefer this on any surface that publishes a `truncated`, a
/// `files_returned`/`files_total`, or attributes a file to a repo.
pub fn generate_repo_map_bounded(
    store: &GraphStore,
    token_budget: usize,
) -> Result<RepoMap, anyhow::Error> {
    let mut ranked = store
        .symbols_by_pagerank(None)
        .map_err(|e| anyhow::anyhow!(e))?;
    // nw-113: a `<module>` owner declares nothing, so it is no skeleton line
    // (it printed as an empty `Module`), and a file whose only symbol is its
    // owner has no entry.
    ranked.retain(|sym| !sym.is_module_owner());

    // nw-645: rank by CALLABLE PageRank. Raw order let a `require`-bound
    // `Constant` (`const knex = require('knex')`) that the resolver credits
    // with every `knex.select(...)` call outrank the real hubs, so the
    // skeleton opened on freeplay's imgix.js/knex.js instead of GraphStore.
    // This is the same kind filter `hubs` ranks by (`is_callable_kind`, whose
    // doc carries the evidence), applied as a stable partition of the
    // PageRank order: callables first, then Constants/Properties/Modules/…
    // So a file is placed by its best callable symbol, a file with none sorts
    // after every file that has one, and inside a file callables list first.
    // Nothing is dropped: a graph with no callable symbol at all still gets a
    // full skeleton in raw PageRank order, and `files_total` is unchanged.
    let (mut symbols, bindings): (Vec<Symbol>, Vec<Symbol>) = ranked
        .into_iter()
        .partition(|sym| crate::hubs::is_callable_kind(&sym.kind.to_string()));
    symbols.extend(bindings);

    // Group symbols by (repo_uid, file_path) — NOT file_path alone — while
    // preserving the PageRank order of files. The first occurrence of a key
    // determines its position.
    //
    // nw-369(b). A file_path-only key silently MERGED two repos' symbols
    // under one header whenever they shared a bare path: `src/server.ts`
    // exists in both `coyote-server` and `shot-insights-service` on the live
    // 44-repo graph, so this was not a hypothetical — it was ALSO a
    // correctness bug (one file's contents shown as the union of two
    // unrelated files), not just an attribution gap.
    let mut file_order: Vec<(String, String)> = Vec::new();
    let mut file_symbols: std::collections::HashMap<(String, String), Vec<&Symbol>> =
        std::collections::HashMap::new();

    for sym in &symbols {
        let key = (sym.repo_uid.clone(), sym.file_path.clone());
        if !file_symbols.contains_key(&key) {
            file_order.push(key.clone());
        }
        file_symbols.entry(key).or_default().push(sym);
    }
    let files_total = file_order.len();

    // Resolve repo_uid -> display name ONCE, using the same convention
    // `repo_display_name` applies everywhere else in this binary, rather than
    // re-deriving a second naming rule here. Only consulted when the map
    // actually spans more than one repo: a single-repo map's file paths are
    // already unambiguous, so prefixing them would add noise with no
    // disambiguating value.
    let repos = store.list_repos(None).map_err(|e| anyhow::anyhow!(e))?;
    let repo_names: std::collections::HashMap<&str, String> = repos
        .iter()
        .map(|r| (r.uid.as_str(), repo_display_name(r)))
        .collect();
    let multi_repo = file_order
        .iter()
        .map(|(repo_uid, _)| repo_uid.as_str())
        .collect::<std::collections::HashSet<_>>()
        .len()
        > 1;

    let mut output = String::new();
    let mut tokens_used = 0usize;
    let mut files_returned = 0usize;

    'outer: for key @ (repo_uid, file_path) in &file_order {
        let syms = match file_symbols.get(key) {
            Some(s) => s,
            None => continue,
        };

        // Build the file header line, attributed to its repo on a multi-repo
        // map so `src/server.ts` in two different repos cannot be confused
        // for the same file.
        let header = if multi_repo {
            let repo_name = repo_names
                .get(repo_uid.as_str())
                .map(String::as_str)
                .unwrap_or("unknown-repo");
            format!("[{repo_name}] {file_path}\n")
        } else {
            format!("{file_path}\n")
        };
        let header_tokens = estimate_tokens(&header);
        if tokens_used + header_tokens > token_budget {
            break;
        }
        output.push_str(&header);
        tokens_used += header_tokens;

        for sym in syms {
            let line = format!("  {} {}\n", sym.kind, sym.signature);
            let line_tokens = estimate_tokens(&line);
            if tokens_used + line_tokens > token_budget {
                break 'outer;
            }
            output.push_str(&line);
            tokens_used += line_tokens;
        }
        // Only reached when every symbol of this file was written — a file
        // cut mid-listing (the `break 'outer` above) never increments this,
        // so `files_returned` counts complete files, not headers printed.
        files_returned += 1;
    }

    Ok(RepoMap {
        map: output,
        files_returned,
        files_total,
    })
}

/// Generate a structural repo-map skeleton, ordered by PageRank (highest first)
/// over callable symbols — see [`generate_repo_map_bounded`] (nw-645).
///
/// The output groups symbols by file path:
/// ```text
/// src/main.js
///   function greet(name)
///   function hello(name)
/// src/utils.js
///   function formatDate(date)
/// ```
/// On a map spanning more than one repo, each header is attributed:
/// `[repo-name] src/main.js` (nw-369(b)) — see [`generate_repo_map_bounded`]
/// for the reason a single-repo map is left unprefixed.
///
/// Generation stops when the estimated token count of the accumulated output
/// would exceed `token_budget`. This wrapper DISCARDS the truncation counts
/// and repo attribution now tracked internally — use
/// [`generate_repo_map_bounded`] on any surface that needs to say whether the
/// map it returned was complete, or which repo a file came from.
pub fn generate_repo_map(store: &GraphStore, token_budget: usize) -> Result<String, anyhow::Error> {
    generate_repo_map_bounded(store, token_budget).map(|result| result.map)
}

/// Expand a search query by appending canonical names for any taxonomy alias
/// found as a whole word in the query.
///
/// For example, if the alias map contains `"Parallel Paths" → ["PP"]` and the
/// query is `"PP"`, the returned string is `"PP Parallel Paths"`. This bridges
/// the vocabulary gap so that brain_search finds notes titled with the canonical
/// name even when the user searches by abbreviation.
///
/// Rules:
/// - Only aliases with length >= 2 are considered (avoids single-letter noise).
/// - Matching is case-insensitive and whole-word only.
/// - At most 10 canonical expansions are appended (prevents query explosion).
/// - When no alias matches, the original query is returned unchanged.
pub fn expand_query_with_aliases(
    query: &str,
    aliases: &std::collections::HashMap<String, Vec<String>>,
) -> String {
    if aliases.is_empty() {
        return query.to_string();
    }

    // Build reverse map: alias (lowercase) -> list of canonical names.
    let mut reverse: std::collections::HashMap<String, Vec<String>> =
        std::collections::HashMap::new();
    for (canonical, alias_list) in aliases {
        for alias in alias_list {
            let key = alias.to_lowercase();
            if key.len() >= 2 {
                reverse.entry(key).or_default().push(canonical.clone());
            }
        }
    }

    // Collect query words (lowercased) for whole-word matching.
    let query_words: Vec<String> = query.split_whitespace().map(|w| w.to_lowercase()).collect();

    let mut expansions: Vec<String> = Vec::new();
    for (alias, canonicals) in &reverse {
        if query_words.iter().any(|w| w == alias) {
            for c in canonicals {
                if !expansions.contains(c) && expansions.len() < 10 {
                    expansions.push(c.clone());
                }
            }
        }
    }

    if expansions.is_empty() {
        return query.to_string();
    }
    format!("{} {}", query, expansions.join(" "))
}

// nw-393. The seed cap is the ONE cap in the context pipeline that no caller
// can raise, so a disclosure of it is the only thing that distinguishes "this
// name has five definitions" from "this name has two hundred and you were
// handed five of them". Both routes are tested because the cap sat inlined in
// two separate seed loops (`build_context` and the brain hybrid path) and a
// fix to one of them is how the two routes start disagreeing.
#[cfg(test)]
mod seed_resolution_disclosure_tests {
    use nestweaver_schema::{Symbol, SymbolKind, Visibility};
    use nestweaver_store::GraphStore;

    use super::{
        HybridSearchConfig, SEED_NAME_MATCH_LIMIT, build_brain_context_hybrid_with_aliases,
        build_context,
    };

    fn symbol(uid: &str, name: &str) -> Symbol {
        Symbol {
            uid: format!("sym:{uid}"),
            name: name.to_string(),
            kind: SymbolKind::Function,
            repo_uid: "repo:test".to_string(),
            file_path: format!("src/{uid}.rs"),
            start_line: 1,
            end_line: 2,
            signature: format!("fn {name}()"),
            summary: None,
            content_hash: uid.to_string(),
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

    /// `count` distinct symbols whose names all contain `validate`, and one
    /// control that does not — so a total that accidentally counted the whole
    /// symbol table would be caught rather than passing by coincidence.
    fn store_with_validate_definitions(count: usize) -> GraphStore {
        let store = GraphStore::in_memory().unwrap();
        for i in 0..count {
            store
                .insert_symbol(&symbol(&format!("v{i}"), &format!("validate{i}")))
                .unwrap();
        }
        store.insert_symbol(&symbol("other", "unrelated")).unwrap();
        store
    }

    fn brain_context_for(
        store: &GraphStore,
        seed: &str,
    ) -> Result<super::BrainContextResult, anyhow::Error> {
        build_brain_context_hybrid_with_aliases(
            store,
            &[seed.to_string()],
            None,
            &HybridSearchConfig::default(),
            &std::collections::HashMap::new(),
            None,
            None,
            None,
            None,
        )
    }

    #[test]
    fn a_seed_name_with_more_definitions_than_the_cap_cannot_report_a_complete_seed_set() {
        let store = store_with_validate_definitions(50);

        let result = build_context(&store, &["validate".to_string()]).unwrap();

        let total = result
            .seed_matches_total
            .expect("a bare-name seed must report what it matched");
        assert_eq!(
            total, 50,
            "the honest match count is computed by the same scan that returns the seeds"
        );
        assert_eq!(
            result.seed_matches_total_relation.as_deref(),
            Some("eq"),
            "50 is far below SYMBOL_SEARCH_COUNT_CAP, so the count is a census not a floor"
        );
        assert_eq!(
            result.seeds_truncated,
            Some(true),
            "45 of 50 definitions never entered the PPR personalization vector"
        );
        assert_eq!(
            result.seed_resolution_limit,
            Some(SEED_NAME_MATCH_LIMIT),
            "naming the cut without naming the bound leaves the caller unable to judge the loss"
        );
    }

    /// Counterweight. The disclosure must not fire on a name that genuinely has
    /// exactly as many definitions as the cap allows — that case is
    /// indistinguishable from the bug by seed COUNT alone, which is precisely
    /// why the count was never a disclosure.
    #[test]
    fn a_seed_name_with_exactly_the_cap_many_definitions_is_not_reported_as_truncated() {
        let store = store_with_validate_definitions(SEED_NAME_MATCH_LIMIT);

        let result = build_context(&store, &["validate".to_string()]).unwrap();

        assert_eq!(
            result.seed_matches_total,
            Some(SEED_NAME_MATCH_LIMIT),
            "every definition matched"
        );
        assert_eq!(
            result.seeds_truncated,
            Some(false),
            "a complete seed set must not be reported as cut"
        );
        assert_eq!(
            result.seed_resolution_limit,
            Some(SEED_NAME_MATCH_LIMIT),
            "the bound is echoed whenever it was in force — `limit: 5, truncated: false` \
             says more than an absent field, exactly as `token_budget` does"
        );
    }

    /// A UID-seeded query is not bounded by this cap at all. Reporting
    /// `0 of 0` there would be a second false disclosure, not a fix.
    #[test]
    fn a_seed_form_the_cap_does_not_bound_reports_no_seed_truncation_at_all() {
        let store = store_with_validate_definitions(50);

        let result = build_context(&store, &["sym:v0".to_string()]).unwrap();

        assert_eq!(
            result.seed_matches_total, None,
            "UID lookup is exhaustive; it has no match total to disclose"
        );
        assert_eq!(result.seeds_truncated, None);
        assert_eq!(result.seed_resolution_limit, None);
    }

    /// QA #12: 256 seeds cost ~24 s because every unresolved seed re-read
    /// the notes, tags, projects and the symbol table. One call now reads the
    /// symbol table once however many seeds it resolves.
    #[test]
    fn brain_context_reads_the_symbol_table_once_for_many_seeds() {
        let store = store_with_validate_definitions(3);
        let mut seeds: Vec<String> = (0..40).map(|i| format!("no_such_seed_{i}")).collect();
        seeds.push("validate1".to_string());
        let before = nestweaver_store::symbol_table_fetches_on_this_thread();
        let result = build_brain_context_hybrid_with_aliases(
            &store,
            &seeds,
            None,
            &HybridSearchConfig::default(),
            &std::collections::HashMap::new(),
            None,
            None,
            None,
            None,
        )
        .unwrap();
        let fetches = nestweaver_store::symbol_table_fetches_on_this_thread() - before;
        assert!(
            fetches <= 2,
            "symbol table fetched {fetches} times for 41 seeds"
        );
        assert!(
            result.seeds.iter().any(|seed| seed.uid == "sym:v1"),
            "{:?}",
            result.seeds
        );
        assert_eq!(result.unresolved_seeds.len(), 40);
    }

    /// QA #2: a repo scope narrows bare-name seed resolution BEFORE the
    /// per-seed cap, so out-of-scope matches cannot fill the cap and leave
    /// the scoped repo's own definition unresolved.
    #[test]
    fn a_repo_scope_applies_before_the_seed_cap() {
        let store = GraphStore::in_memory().unwrap();
        for i in 0..(SEED_NAME_MATCH_LIMIT + 3) {
            store
                .insert_symbol(&symbol(&format!("other{i}"), "Parse"))
                .unwrap();
        }
        let mut mine = symbol("zz_mine", "Parse");
        mine.repo_uid = "repo:uuid".to_string();
        store.insert_symbol(&mine).unwrap();
        let config = HybridSearchConfig {
            seed_scope_repo_uids: Some(std::collections::HashSet::from(["repo:uuid".to_string()])),
            ..HybridSearchConfig::default()
        };
        let result = build_brain_context_hybrid_with_aliases(
            &store,
            &["Parse".to_string()],
            None,
            &config,
            &std::collections::HashMap::new(),
            None,
            None,
            None,
            None,
        )
        .unwrap();
        assert!(
            result.seeds.iter().any(|seed| seed.uid == "sym:zz_mine"),
            "{:?}",
            result.seeds
        );
        assert_eq!(result.seed_matches_total, Some(1));
    }

    #[test]
    fn brain_context_discloses_the_same_seed_cut_the_code_route_does() {
        let store = store_with_validate_definitions(50);

        let result = brain_context_for(&store, "validate").unwrap();

        assert_eq!(
            result.seed_matches_total,
            Some(50),
            "`brain context` resolves seeds through its own loop and must not \
             under-report where `nestweaver context` reports"
        );
        assert_eq!(result.seeds_truncated, Some(true));
        assert_eq!(result.seed_resolution_limit, Some(SEED_NAME_MATCH_LIMIT));
    }

    /// Counterweight for the brain route.
    #[test]
    fn brain_context_does_not_report_a_seed_cut_that_did_not_happen() {
        let store = store_with_validate_definitions(SEED_NAME_MATCH_LIMIT);

        let result = brain_context_for(&store, "validate").unwrap();

        assert_eq!(result.seed_matches_total, Some(SEED_NAME_MATCH_LIMIT));
        assert_eq!(result.seeds_truncated, Some(false));
        assert_eq!(result.seed_resolution_limit, Some(SEED_NAME_MATCH_LIMIT));
    }
}

#[cfg(test)]
mod render_brain_node_tests {
    use nestweaver_schema::{Note, NoteKind, Section};
    use nestweaver_store::GraphStore;

    use super::{render_brain_node, render_brain_nodes_batch};

    #[test]
    fn batched_context_hydration_matches_single_node_reads() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("one.md"), "# Heading\n\nText #topic\n").unwrap();
        let (_, store) =
            crate::index_md::index_markdown_directory_in_memory(dir.path(), "default", "v")
                .unwrap();
        let mut ids: Vec<String> = store
            .list_notes(None)
            .unwrap()
            .into_iter()
            .map(|n| n.uid)
            .collect();
        ids.extend(
            store
                .list_all_headings()
                .unwrap()
                .into_iter()
                .map(|h| h.uid),
        );
        ids.extend(
            store
                .list_all_sections()
                .unwrap()
                .into_iter()
                .map(|s| s.uid),
        );
        ids.extend(
            store
                .list_tags(None)
                .unwrap()
                .into_iter()
                .map(|tag| tag.uid),
        );
        ids.extend([
            "note:missing".to_string(),
            "head:missing".to_string(),
            "sec:missing".to_string(),
        ]);
        let inputs: Vec<_> = ids
            .into_iter()
            .enumerate()
            .map(|(index, uid)| (uid, index as f64 / 10.0))
            .collect();
        let mut batched = render_brain_nodes_batch(&store, &inputs).unwrap();
        for (uid, score) in inputs {
            let expected = render_brain_node(&store, &uid, score).unwrap();
            assert_eq!(
                serde_json::to_value(batched.remove(&uid).unwrap()).unwrap(),
                serde_json::to_value(expected).unwrap(),
                "{uid}"
            );
        }
    }

    #[test]
    fn section_with_heading_uses_heading_text() {
        let store = GraphStore::in_memory().unwrap();
        let note = Note {
            uid: "note:test-note".to_string(),
            vault_uid: "vault:test".to_string(),
            file_path: "notes/test.md".to_string(),
            title: "Test Note".to_string(),
            note_kind: NoteKind::General,
            word_count: 100,
            content_hash: "abc".to_string(),
            frontmatter: None,
            frontmatter_raw: None,
            created_at: None,
            modified_at: None,
            pagerank_score: None,
            embedding: None,
        };
        store.insert_note(&note).unwrap();

        let heading = nestweaver_schema::Heading {
            uid: "head:test-heading".to_string(),
            note_uid: "note:test-note".to_string(),
            level: 2,
            text: "My Heading".to_string(),
            slug: "my-heading".to_string(),
            start_line: 1,
            end_line: 5,
            content_hash: "def".to_string(),
            embedding: None,
        };
        store.insert_heading(&heading).unwrap();

        let section = Section {
            uid: "sec:test-section-with-heading".to_string(),
            note_uid: "note:test-note".to_string(),
            heading_uid: Some("head:test-heading".to_string()),
            start_line: 1,
            end_line: 5,
            text_hash: "ghi".to_string(),
            text_content: "Some body text here".to_string(),
            word_count: 4,
            pagerank_score: None,
        };
        store.insert_section(&section).unwrap();

        let node = render_brain_node(&store, "sec:test-section-with-heading", 0.5)
            .unwrap()
            .expect("section should resolve");
        assert_eq!(node.title, "My Heading");
        assert_eq!(node.kind, "Section");
    }

    #[test]
    fn section_without_heading_falls_back_to_body_preview() {
        let store = GraphStore::in_memory().unwrap();
        let note = Note {
            uid: "note:fallback-note".to_string(),
            vault_uid: "vault:test".to_string(),
            file_path: "notes/fallback.md".to_string(),
            title: "Fallback Note".to_string(),
            note_kind: NoteKind::General,
            word_count: 50,
            content_hash: "abc2".to_string(),
            frontmatter: None,
            frontmatter_raw: None,
            created_at: None,
            modified_at: None,
            pagerank_score: None,
            embedding: None,
        };
        store.insert_note(&note).unwrap();

        let section = Section {
            uid: "sec:test-section-no-heading".to_string(),
            note_uid: "note:fallback-note".to_string(),
            heading_uid: None,
            start_line: 0,
            end_line: 3,
            text_hash: "jkl".to_string(),
            text_content: "This is the preamble text before any heading".to_string(),
            word_count: 8,
            pagerank_score: None,
        };
        store.insert_section(&section).unwrap();

        let node = render_brain_node(&store, "sec:test-section-no-heading", 0.42)
            .unwrap()
            .expect("section should resolve");
        assert_eq!(node.kind, "Section");
        // Fallback title should be: "{note_title} -- {body_preview}"
        assert!(
            node.title.starts_with("Fallback Note \u{2014} "),
            "expected fallback title starting with note title; got: {}",
            node.title
        );
        assert!(
            node.title.contains("preamble"),
            "expected body preview in title; got: {}",
            node.title
        );
        assert_eq!(node.location, "notes/fallback.md");
    }
}

#[cfg(test)]
mod ranking_prior_tests {
    use super::{BrainNode, apply_ranking_priors};
    use crate::config::{GlobRule, RankingConfig};

    fn node(uid: &str, location: &str, relevance: f64) -> BrainNode {
        BrainNode {
            uid: uid.to_string(),
            kind: "Note".to_string(),
            title: uid.to_string(),
            location: location.to_string(),
            relevance,
            inline_body: None,
            body_complete: true,
        }
    }

    fn dampen(glob: &str, multiplier: f64) -> GlobRule {
        GlobRule {
            glob: glob.to_string(),
            multiplier,
        }
    }

    #[test]
    fn dampen_rule_reduces_matching_node_relevance() {
        let mut nodes = vec![node("note:old", "_logs/2020/jan.md", 1.0)];
        let rules = RankingConfig {
            dampen: vec![dampen("_logs/2020/**", 0.3)],
            boost: vec![],
            enable_prf: false,
            track_interactions: false,
            test_path_patterns: vec![],
            git_activity_weight: 1.2,
        };
        apply_ranking_priors(&mut nodes, &rules);
        assert!(
            (nodes[0].relevance - 0.3).abs() < 1e-9,
            "expected 1.0 * 0.3 = 0.3, got {}",
            nodes[0].relevance
        );
    }

    #[test]
    fn node_matching_nothing_is_unchanged() {
        let mut nodes = vec![node("note:keep", "src/main.rs", 0.7)];
        let rules = RankingConfig {
            dampen: vec![dampen("_logs/2020/**", 0.3)],
            boost: vec![dampen("Projects/*/sync.md", 1.5)],
            enable_prf: false,
            track_interactions: false,
            test_path_patterns: vec![],
            git_activity_weight: 1.2,
        };
        apply_ranking_priors(&mut nodes, &rules);
        assert!(
            (nodes[0].relevance - 0.7).abs() < 1e-9,
            "non-matching node must be unchanged, got {}",
            nodes[0].relevance
        );
    }

    #[test]
    fn last_matching_rule_wins() {
        // Two rules both match; the later one (boost, 2.0) must win over the
        // earlier dampen (0.3). dampen rules come first in the merged order.
        let mut nodes = vec![node("note:x", "Projects/app/sync.md", 1.0)];
        let rules = RankingConfig {
            dampen: vec![dampen("Projects/**", 0.3)],
            boost: vec![dampen("Projects/*/sync.md", 2.0)],
            enable_prf: false,
            track_interactions: false,
            test_path_patterns: vec![],
            git_activity_weight: 1.2,
        };
        apply_ranking_priors(&mut nodes, &rules);
        assert!(
            (nodes[0].relevance - 2.0).abs() < 1e-9,
            "last matching rule (2.0) must win, got {}",
            nodes[0].relevance
        );
    }

    #[test]
    fn final_product_is_clamped_to_bounds() {
        // Boost product above the ceiling clamps to 5.0.
        let mut high = vec![node("note:hi", "critical/x.md", 4.0)];
        let rules_hi = RankingConfig {
            dampen: vec![],
            boost: vec![dampen("critical/**", 5.0)],
            enable_prf: false,
            track_interactions: false,
            test_path_patterns: vec![],
            git_activity_weight: 1.2,
        };
        apply_ranking_priors(&mut high, &rules_hi);
        assert!(
            (high[0].relevance - 5.0).abs() < 1e-9,
            "4.0 * 5.0 must clamp to 5.0, got {}",
            high[0].relevance
        );

        // Dampen product below the floor clamps to 0.05.
        let mut low = vec![node("note:lo", "archive/x.md", 0.1)];
        let rules_lo = RankingConfig {
            dampen: vec![dampen("archive/**", 0.05)],
            boost: vec![],
            enable_prf: false,
            track_interactions: false,
            test_path_patterns: vec![],
            git_activity_weight: 1.2,
        };
        apply_ranking_priors(&mut low, &rules_lo);
        assert!(
            (low[0].relevance - 0.05).abs() < 1e-9,
            "0.1 * 0.05 = 0.005 must clamp up to 0.05, got {}",
            low[0].relevance
        );
    }

    #[test]
    fn strips_trailing_line_number_from_symbol_location() {
        // Symbol nodes render location as `path:line`; the glob matches the path.
        let mut nodes = vec![node("sym:f", "src/legacy/foo.rs:42", 1.0)];
        let rules = RankingConfig {
            dampen: vec![dampen("src/legacy/**", 0.5)],
            boost: vec![],
            enable_prf: false,
            track_interactions: false,
            test_path_patterns: vec![],
            git_activity_weight: 1.2,
        };
        apply_ranking_priors(&mut nodes, &rules);
        assert!(
            (nodes[0].relevance - 0.5).abs() < 1e-9,
            "expected path glob to match despite :line suffix, got {}",
            nodes[0].relevance
        );
    }

    #[test]
    fn empty_config_is_noop() {
        let mut nodes = vec![node("note:x", "anything/here.md", 0.9)];
        apply_ranking_priors(&mut nodes, &RankingConfig::default());
        assert!((nodes[0].relevance - 0.9).abs() < 1e-9);
    }
}

#[cfg(test)]
mod inline_body_tests {
    use super::{BrainNode, populate_inline_bodies};
    use nestweaver_schema::{Note, NoteKind, Section};
    use nestweaver_store::GraphStore;
    use std::fs;

    fn node(uid: &str, kind: &str, relevance: f64) -> BrainNode {
        BrainNode {
            uid: uid.to_string(),
            kind: kind.to_string(),
            title: uid.to_string(),
            location: String::new(),
            relevance,
            inline_body: None,
            body_complete: true,
        }
    }

    #[test]
    fn omitted_inline_root_uses_each_symbols_repository_and_preserves_refusal() {
        let dir = tempfile::tempdir().unwrap();
        let merged = GraphStore::in_memory().unwrap();
        let mut uids = Vec::new();
        for (name, canary) in [("one", "first-repo-canary"), ("two", "second-repo-canary")] {
            let root = dir.path().join(name);
            fs::create_dir_all(&root).unwrap();
            fs::write(
                root.join("main.js"),
                format!("function sharedName() {{ return '{canary}'; }}\n"),
            )
            .unwrap();
            let (_, store) = crate::index::index_directory_in_memory(
                &root,
                name,
                &format!("https://example.com/{name}"),
                "sha",
            )
            .unwrap();
            for repo in store.list_repos(None).unwrap() {
                merged.insert_repo(&repo).unwrap();
            }
            for symbol in store.list_all_symbols().unwrap() {
                if symbol.name == "sharedName" {
                    uids.push((symbol.uid.clone(), canary));
                }
                merged.insert_symbol(&symbol).unwrap();
            }
        }
        assert_eq!(uids.len(), 2);
        for (uid, canary) in uids {
            let body = super::fetch_node_body(
                &merged,
                &uid,
                std::path::Path::new(super::OWNING_REPO_SOURCE_ROOT),
                None,
            )
            .unwrap();
            assert!(body.contains(canary));
            let refused = super::fetch_node_body(&merged, &uid, std::path::Path::new(""), None)
                .unwrap_or_default();
            assert!(
                refused.is_empty(),
                "an explicit rejected root stays refused"
            );
        }
    }

    fn store_with_section() -> GraphStore {
        let store = GraphStore::in_memory().unwrap();
        let note = Note {
            uid: "note:n".to_string(),
            vault_uid: "vault:v".to_string(),
            file_path: "notes/n.md".to_string(),
            title: "N".to_string(),
            note_kind: NoteKind::General,
            word_count: 10,
            content_hash: "h".to_string(),
            frontmatter: None,
            frontmatter_raw: None,
            created_at: None,
            modified_at: None,
            pagerank_score: None,
            embedding: None,
        };
        store.insert_note(&note).unwrap();
        let sec = Section {
            uid: "sec:high".to_string(),
            note_uid: "note:n".to_string(),
            heading_uid: None,
            start_line: 0,
            end_line: 2,
            text_hash: "th".to_string(),
            text_content: "THE BODY OF THE HIGH RELEVANCE SECTION".to_string(),
            word_count: 7,
            pagerank_score: None,
        };
        store.insert_section(&sec).unwrap();
        let sec_lo = Section {
            uid: "sec:low".to_string(),
            note_uid: "note:n".to_string(),
            heading_uid: None,
            start_line: 3,
            end_line: 5,
            text_hash: "tl".to_string(),
            text_content: "low relevance body".to_string(),
            word_count: 3,
            pagerank_score: None,
        };
        store.insert_section(&sec_lo).unwrap();
        store
    }

    #[test]
    fn populates_above_threshold_only() {
        let store = store_with_section();
        // Max relevance is 1.0 → sec:high normalizes to 1.0 (>= 0.75),
        // sec:low normalizes to 0.5 (< 0.75).
        let mut nodes = vec![
            node("sec:high", "Section", 1.0),
            node("sec:low", "Section", 0.5),
        ];
        let root = std::env::temp_dir();
        populate_inline_bodies(&store, &mut nodes, &root, 0.75, 800, None, None);
        assert_eq!(
            nodes[0].inline_body.as_deref(),
            Some("THE BODY OF THE HIGH RELEVANCE SECTION"),
            "above-threshold node should have inline body"
        );
        assert!(
            nodes[1].inline_body.is_none(),
            "below-threshold node should NOT have inline body"
        );
    }

    #[test]
    fn off_by_default_no_call_means_none() {
        // Sanity: constructing a node leaves inline_body None; the populate
        // path is the only thing that sets it.
        let n = node("sec:high", "Section", 1.0);
        assert!(n.inline_body.is_none());
    }

    #[test]
    fn token_budget_leaves_lower_ranked_metadata_only() {
        let store = store_with_section();
        let mut nodes = vec![
            node("sec:high", "Section", 1.0),
            node("sec:low", "Section", 0.9),
        ];
        // Both normalize above threshold (1.0 and 0.9). Budget only fits the
        // first body (~10 tokens for 38 chars). The lower-ranked node keeps
        // its slot but gets no inline body.
        let root = std::env::temp_dir();
        populate_inline_bodies(&store, &mut nodes, &root, 0.75, 800, Some(11), None);
        assert!(nodes[0].inline_body.is_some(), "top node fits the budget");
        assert!(
            nodes[1].inline_body.is_none(),
            "lower-ranked node should be metadata-only once budget exhausts"
        );
        // Node itself is never dropped.
        assert_eq!(nodes.len(), 2);
    }

    #[test]
    fn truncates_to_max_body_tokens() {
        let store = store_with_section();
        let mut nodes = vec![node("sec:high", "Section", 1.0)];
        // max_body_tokens = 2 → 8 chars.
        let root = std::env::temp_dir();
        populate_inline_bodies(&store, &mut nodes, &root, 0.75, 2, None, None);
        let body = nodes[0].inline_body.as_deref().unwrap();
        assert!(
            body.len() <= 8,
            "body should be truncated to ~8 chars, got {body:?}"
        );
    }

    #[test]
    fn symbol_body_read_from_disk() {
        use crate::index::index_directory_in_memory;
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("repo");
        fs::create_dir_all(&src).unwrap();
        fs::write(
            src.join("main.js"),
            "function greet(name) {\n  return hello(name);\n}\n",
        )
        .unwrap();
        let (_r, store) =
            index_directory_in_memory(&src, "test", "https://example.com/repo", "abc123").unwrap();
        let sym = store.lookup_symbols_by_name("greet").unwrap();
        let uid = sym[0].uid.clone();
        let mut nodes = vec![node(&uid, "Symbol/Function", 1.0)];
        populate_inline_bodies(&store, &mut nodes, &src, 0.75, 800, None, None);
        let body = nodes[0].inline_body.as_deref().expect("symbol body");
        assert!(body.contains("function greet"), "got: {body:?}");
    }

    #[test]
    fn batched_symbols_match_ordered_single_reads_and_budget() {
        use crate::index::index_directory_in_memory;
        let dir = tempfile::tempdir().unwrap();
        fs::write(
            dir.path().join("main.js"),
            "function first() { return 1; }\nfunction second() { return 2; }\n",
        )
        .unwrap();
        let (_, store) =
            index_directory_in_memory(dir.path(), "test", "https://example.com/repo", "abc123")
                .unwrap();
        let first = store.lookup_symbols_by_name("first").unwrap()[0]
            .uid
            .clone();
        let second = store.lookup_symbols_by_name("second").unwrap()[0]
            .uid
            .clone();
        for budget in [None, Some(1), Some(100)] {
            let mut nodes = vec![
                node(&first, "Symbol/Function", 1.0),
                node(&second, "Symbol/Function", 0.9),
            ];
            let mut expected = Vec::new();
            let mut used = 0;
            for uid in [&first, &second] {
                let body = super::fetch_node_body(&store, uid, dir.path(), None).unwrap();
                let (body, complete) = super::truncate_body_to_chars(body, 16);
                let cost = super::estimate_tokens(&body);
                if budget.is_some_and(|limit| used > 0 && used + cost > limit) {
                    expected.push(None);
                } else {
                    used += cost;
                    expected.push(Some((body, complete)));
                }
            }
            populate_inline_bodies(&store, &mut nodes, dir.path(), 0.0, 4, budget, None);
            for (node, expected) in nodes.iter().zip(expected) {
                assert_eq!(
                    node.inline_body.as_ref(),
                    expected.as_ref().map(|(body, _)| body)
                );
                if let Some((_, complete)) = expected {
                    assert_eq!(node.body_complete, complete);
                }
            }
        }
    }

    /// In server mode the source lives in a bare clone with no working tree, so
    /// the default `FilesystemReader` path returns an empty body. Threading a
    /// reader resolver that yields a `GitBareReader` for the symbol's repo must
    /// populate the body from the bare clone instead.
    #[test]
    fn inline_bodies_populated_in_server_mode() {
        use crate::content_reader::{ContentReader, GitBareReader};
        use crate::index::index_directory_in_memory;
        use std::process::Command;

        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("repo");
        fs::create_dir_all(&src).unwrap();
        fs::write(
            src.join("main.js"),
            "function greet(name) {\n  return hello(name);\n}\n",
        )
        .unwrap();

        // Make `src` a git repo and bare-clone it — the server-mode source.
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
        git(&["add", "."]);
        git(&["commit", "-m", "init"]);
        let bare = dir.path().join("repo.git");
        Command::new("git")
            .args([
                "clone",
                "--bare",
                &src.display().to_string(),
                &bare.display().to_string(),
            ])
            .output()
            .unwrap();

        let (_r, store) =
            index_directory_in_memory(&src, "test", "https://example.com/repo", "abc123").unwrap();
        let uid = store.lookup_symbols_by_name("greet").unwrap()[0]
            .uid
            .clone();
        let repo_uid = store.lookup_symbol(&uid).unwrap().repo_uid;

        // Bug repro: with no resolver and a bare-clone "root" (no working tree),
        // the FilesystemReader path cannot read the source, so the body is empty.
        let mut nodes = vec![node(&uid, "Symbol/Function", 1.0)];
        populate_inline_bodies(&store, &mut nodes, &bare, 0.75, 800, None, None);
        assert!(
            nodes[0].inline_body.is_none(),
            "FilesystemReader over a bare clone should yield no body (the server-mode bug)"
        );

        // Fix: a resolver that yields a GitBareReader for the symbol's repo reads
        // the span straight from the bare clone.
        let bare_path = bare.clone();
        let expected_repo = repo_uid.clone();
        let resolver = move |ru: &str| -> Option<Box<dyn ContentReader>> {
            if ru == expected_repo {
                GitBareReader::from_head(&bare_path)
                    .ok()
                    .map(|r| Box::new(r) as Box<dyn ContentReader>)
            } else {
                None
            }
        };
        let mut nodes = vec![node(&uid, "Symbol/Function", 1.0)];
        populate_inline_bodies(&store, &mut nodes, &bare, 0.75, 800, None, Some(&resolver));
        let body = nodes[0]
            .inline_body
            .as_deref()
            .expect("server-mode symbol body should be read via GitBareReader");
        assert!(body.contains("function greet"), "got: {body:?}");
    }
}

#[cfg(test)]
mod repo_map_tests {
    use std::fs;

    use nestweaver_schema::{Repo, Symbol, SymbolKind, Visibility};
    use nestweaver_store::{GraphScope, GraphStore};

    use super::{generate_repo_map, generate_repo_map_bounded};
    use crate::index::index_directory_in_memory;

    fn make_repo(uid: &str, name: &str) -> Repo {
        Repo {
            uid: uid.to_string(),
            url: format!("https://example.com/{name}"),
            indexed_sha: "abc123".to_string(),
            staleness_commits_behind: 0,
            instance_id: "default".to_string(),
            name: Some(name.to_string()),
            root_path: None,
        }
    }

    fn make_symbol(uid: &str, name: &str, repo_uid: &str, file_path: &str) -> Symbol {
        Symbol {
            uid: uid.to_string(),
            name: name.to_string(),
            kind: SymbolKind::Function,
            repo_uid: repo_uid.to_string(),
            file_path: file_path.to_string(),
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

    fn make_test_repo() -> (tempfile::TempDir, std::path::PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("repo");
        fs::create_dir_all(&src).unwrap();
        fs::write(
            src.join("main.js"),
            "function greet(name) { return hello(name); }\nfunction hello(name) { return name; }",
        )
        .unwrap();
        fs::write(
            src.join("utils.js"),
            "function formatDate(date) { return date; }",
        )
        .unwrap();
        (dir, src)
    }

    #[test]
    fn repo_map_respects_token_budget() {
        let (_dir, src) = make_test_repo();
        let (_result, store) =
            index_directory_in_memory(&src, "test", "https://example.com/repo", "abc123").unwrap();
        store
            .compute_pagerank(0.85, 20, &GraphScope::code_only())
            .unwrap();

        // Very small budget — output must be within budget.
        let budget = 20;
        let map = generate_repo_map(&store, budget).unwrap();
        let tokens = map.len().div_ceil(4);
        assert!(
            tokens <= budget,
            "token count {tokens} exceeds budget {budget}; output was:\n{map}"
        );
    }

    /// nw-113: an owner is not a declaration, so repo-map never lists it,
    /// and a file whose only symbol is its owner has no entry at all.
    #[test]
    fn repo_map_hides_module_owners() {
        let (_dir, src) = make_test_repo();
        fs::write(src.join("boot.js"), "formatDate(1);\n").unwrap();
        fs::write(
            src.join("start.js"),
            "function start() { return 1; }\nstart();\n",
        )
        .unwrap();
        let (_result, store) =
            index_directory_in_memory(&src, "test", "https://example.com/repo", "abc123").unwrap();
        assert!(
            store
                .symbols_in_file("boot.js")
                .unwrap()
                .iter()
                .any(|s| s.is_module_owner()),
            "fixture mints an owner"
        );
        store
            .compute_pagerank(0.85, 20, &GraphScope::code_only())
            .unwrap();
        let map = generate_repo_map_bounded(&store, 100_000).unwrap();
        assert!(!map.map.contains("Module"), "{}", map.map);
        assert!(!map.map.contains("boot.js"), "{}", map.map);
        assert!(map.map.contains("start.js"), "{}", map.map);
        assert_eq!(map.files_total, 3, "{}", map.map);
    }

    #[test]
    fn repo_map_includes_symbols() {
        let (_dir, src) = make_test_repo();
        let (_result, store) =
            index_directory_in_memory(&src, "test", "https://example.com/repo", "abc123").unwrap();
        store
            .compute_pagerank(0.85, 20, &GraphScope::code_only())
            .unwrap();

        let map = generate_repo_map(&store, 4096).unwrap();
        assert!(!map.is_empty(), "repo map should not be empty");
        // At least one function name should appear.
        assert!(
            map.contains("greet") || map.contains("hello") || map.contains("formatDate"),
            "repo map should contain a function name; got:\n{map}"
        );
    }

    /// nw-397 LEG 2. A budget too small for the whole map must say so:
    /// `truncated`, and `files_returned < files_total`. The prior shape
    /// (`generate_repo_map`, a bare `String`) made a cut map byte-identical
    /// on its face to a complete one — `token_count` was the only signal.
    #[test]
    fn a_budget_cut_repo_map_discloses_truncation() {
        let (_dir, src) = make_test_repo();
        let (_result, store) =
            index_directory_in_memory(&src, "test", "https://example.com/repo", "abc123").unwrap();
        store
            .compute_pagerank(0.85, 20, &GraphScope::code_only())
            .unwrap();

        // Two files exist (main.js, utils.js). A budget that fits only the
        // first file's header must cut the second.
        let cut = generate_repo_map_bounded(&store, 20).unwrap();
        assert!(
            cut.truncated(),
            "a 20-token budget over two files' worth of symbols must be cut: \
             files_returned={} files_total={}",
            cut.files_returned,
            cut.files_total
        );
        assert!(
            cut.files_returned < cut.files_total,
            "files_returned ({}) must be less than files_total ({}) when truncated",
            cut.files_returned,
            cut.files_total
        );

        // COUNTERWEIGHT: a generous budget over the SAME graph is NOT
        // truncated, and returns every file — proving the assertion above
        // depends on the budget, not on some property of the fixture that is
        // always true.
        let whole = generate_repo_map_bounded(&store, 16_000).unwrap();
        assert!(
            !whole.truncated(),
            "a 16000-token budget must fit this two-file fixture whole"
        );
        assert_eq!(whole.files_returned, whole.files_total);
        assert_eq!(whole.files_total, 2, "the fixture has exactly two files");
    }

    fn make_symbol_of_kind(uid: &str, name: &str, file_path: &str, kind: SymbolKind) -> Symbol {
        Symbol {
            kind,
            ..make_symbol(uid, name, "repo:a", file_path)
        }
    }

    /// nw-645. The skeleton (repo-map, and generate-guide's AGENTS.md
    /// "Architecture" block, which calls the same function) used to order
    /// files by their single highest-PageRank symbol of ANY kind, so a
    /// `require`-bound `Constant` that the resolver credits with every
    /// member-access call (`const knex = require('knex')`) put `imgix.js` /
    /// `knex.js` above `GraphStore`. Files must be ranked by their best
    /// CALLABLE symbol (the `hubs` kind filter, `is_callable_kind`).
    #[test]
    fn skeleton_ranks_files_by_callable_pagerank_not_constants() {
        use nestweaver_schema::{EdgeType, ResolvedEdge};
        let store = GraphStore::in_memory().unwrap();
        store.insert_repo(&make_repo("repo:a", "fixture")).unwrap();
        let symbols = [
            (
                "sym:graphstore",
                "GraphStore",
                "src/store.rs",
                SymbolKind::Class,
            ),
            ("sym:knex", "knex", "src/knex.js", SymbolKind::Constant),
            (
                "sym:add",
                "addImageParams",
                "src/knex.js",
                SymbolKind::Function,
            ),
            (
                "sym:themes",
                "THEMES",
                "src/themes.js",
                SymbolKind::Constant,
            ),
            ("sym:size", "size", "src/themes.js", SymbolKind::Property),
        ];
        for (uid, name, file, kind) in symbols {
            store
                .insert_symbol(&make_symbol_of_kind(uid, name, file, kind))
                .unwrap();
        }
        let edge = |source: &str, target: &str| ResolvedEdge {
            source_uid: source.to_string(),
            target_uid: target.to_string(),
            edge_type: EdgeType::Calls,
            confidence: 1.0,
            link_type: None,
            evidence: vec![],
        };
        // Twelve callers hammer the constants (mis-resolved receiver calls);
        // eight of them genuinely call GraphStore.
        for n in 0..12 {
            let uid = format!("sym:caller{n}");
            store
                .insert_symbol(&make_symbol(
                    &uid,
                    &format!("caller{n}"),
                    "repo:a",
                    "src/callers.js",
                ))
                .unwrap();
            for target in ["sym:knex", "sym:themes", "sym:size"] {
                store.insert_edge(&edge(&uid, target)).unwrap();
            }
            if n < 8 {
                store.insert_edge(&edge(&uid, "sym:graphstore")).unwrap();
            }
        }
        store
            .compute_pagerank(0.85, 20, &GraphScope::code_only())
            .unwrap();
        // Precondition: the fixture really does reproduce the defect's shape —
        // a Constant outranks the callable hub on raw PageRank.
        let ranked = store.symbols_by_pagerank(None).unwrap();
        assert_ne!(
            ranked[0].name, "GraphStore",
            "fixture must let a constant lead"
        );

        let result = generate_repo_map_bounded(&store, 16_000).unwrap();
        let headers: Vec<&str> = result
            .map
            .lines()
            .filter(|line| !line.starts_with(' '))
            .collect();
        assert_eq!(
            headers.first(),
            Some(&"src/store.rs"),
            "the callable hub's file must lead: {}",
            result.map
        );
        assert_eq!(
            headers.last(),
            Some(&"src/themes.js"),
            "a file with no callable symbol must not lead — it ranks last: {}",
            result.map
        );
        // Nothing is hidden: the constants-only file is still listed.
        assert_eq!(result.files_total, 4, "{}", result.map);
        assert!(result.map.contains("THEMES"), "{}", result.map);
        // Within a file, callables are listed before bindings too.
        let knex_block: Vec<&str> = result
            .map
            .split("src/knex.js\n")
            .nth(1)
            .unwrap()
            .lines()
            .take_while(|line| line.starts_with(' '))
            .collect();
        assert!(knex_block[0].contains("addImageParams"), "{knex_block:?}");
    }

    /// nw-645 COUNTERWEIGHT: a graph with no callable symbol at all (nothing
    /// for the callable ranking to use) still yields a skeleton, ordered by
    /// raw PageRank, rather than an empty map.
    #[test]
    fn skeleton_without_callables_still_lists_files() {
        let store = GraphStore::in_memory().unwrap();
        store.insert_repo(&make_repo("repo:a", "fixture")).unwrap();
        store
            .insert_symbol(&make_symbol_of_kind(
                "sym:c",
                "LIMIT",
                "src/consts.js",
                SymbolKind::Constant,
            ))
            .unwrap();
        store
            .compute_pagerank(0.85, 20, &GraphScope::code_only())
            .unwrap();
        let result = generate_repo_map_bounded(&store, 16_000).unwrap();
        assert_eq!(result.files_total, 1);
        assert_eq!(result.files_returned, 1);
        assert!(result.map.contains("src/consts.js"), "{}", result.map);
        assert!(result.map.contains("LIMIT"), "{}", result.map);
    }

    /// nw-369(b). Two DIFFERENT repos that happen to share a bare file path
    /// must not be merged under one header — that is a correctness bug, not
    /// just an attribution gap, since it would present the union of two
    /// unrelated files' symbols as though they were one file's contents. On a
    /// multi-repo map each header must additionally be attributed to its
    /// repo, so a reader can tell them apart.
    #[test]
    fn distinct_repos_sharing_a_bare_path_are_not_merged_and_are_attributed() {
        let store = GraphStore::in_memory().unwrap();
        store
            .insert_repo(&make_repo("repo:a", "coyote-server"))
            .unwrap();
        store
            .insert_repo(&make_repo("repo:b", "shot-insights-service"))
            .unwrap();
        store
            .insert_symbol(&make_symbol(
                "sym:a:1",
                "handleA",
                "repo:a",
                "src/server.ts",
            ))
            .unwrap();
        store
            .insert_symbol(&make_symbol(
                "sym:b:1",
                "handleB",
                "repo:b",
                "src/server.ts",
            ))
            .unwrap();
        store
            .compute_pagerank(0.85, 20, &GraphScope::code_only())
            .unwrap();

        let result = generate_repo_map_bounded(&store, 16_000).unwrap();
        assert_eq!(
            result.files_total, 2,
            "two repos' src/server.ts are two DIFFERENT files, not one: {}",
            result.map
        );
        assert!(
            result.map.contains("handleA"),
            "repo A's symbol must be present: {}",
            result.map
        );
        assert!(
            result.map.contains("handleB"),
            "repo B's symbol must be present: {}",
            result.map
        );
        assert!(
            result.map.contains("[coyote-server] src/server.ts"),
            "repo A's header must be attributed by name: {}",
            result.map
        );
        assert!(
            result.map.contains("[shot-insights-service] src/server.ts"),
            "repo B's header must be attributed by name: {}",
            result.map
        );

        // COUNTERWEIGHT: a SINGLE-repo map over the same file path is left
        // unprefixed — the attribution prefix is a multi-repo disambiguation,
        // not decoration added unconditionally.
        let single = GraphStore::in_memory().unwrap();
        single
            .insert_repo(&make_repo("repo:a", "coyote-server"))
            .unwrap();
        single
            .insert_symbol(&make_symbol(
                "sym:a:1",
                "handleA",
                "repo:a",
                "src/server.ts",
            ))
            .unwrap();
        single
            .compute_pagerank(0.85, 20, &GraphScope::code_only())
            .unwrap();
        let single_result = generate_repo_map_bounded(&single, 16_000).unwrap();
        assert!(
            single_result.map.contains("src/server.ts")
                && !single_result.map.contains("[coyote-server]"),
            "a single-repo map must not carry an attribution prefix: {}",
            single_result.map
        );
    }
}

#[cfg(test)]
mod expand_query_tests {
    use std::collections::HashMap;

    use super::expand_query_with_aliases;

    #[test]
    fn expands_matching_alias() {
        let mut aliases: HashMap<String, Vec<String>> = HashMap::new();
        aliases.insert(
            "Parallel Paths".to_string(),
            vec!["PP".to_string(), "ParPaths".to_string()],
        );
        let result = expand_query_with_aliases("PP", &aliases);
        assert!(
            result.starts_with("PP "),
            "should start with original query; got: {result}"
        );
        assert!(
            result.contains("Parallel Paths"),
            "should contain canonical name; got: {result}"
        );
    }

    #[test]
    fn no_match_returns_unchanged() {
        let mut aliases: HashMap<String, Vec<String>> = HashMap::new();
        aliases.insert("Authentication".to_string(), vec!["Auth".to_string()]);
        let result = expand_query_with_aliases("database migration", &aliases);
        assert_eq!(result, "database migration");
    }

    #[test]
    fn skips_short_aliases() {
        let mut aliases: HashMap<String, Vec<String>> = HashMap::new();
        aliases.insert("Something".to_string(), vec!["X".to_string()]);
        let result = expand_query_with_aliases("X", &aliases);
        // Single-char alias "X" should be skipped (len < 2).
        assert_eq!(result, "X");
    }

    #[test]
    fn case_insensitive_matching() {
        let mut aliases: HashMap<String, Vec<String>> = HashMap::new();
        aliases.insert("Authentication".to_string(), vec!["auth".to_string()]);
        let result = expand_query_with_aliases("Auth", &aliases);
        assert!(
            result.contains("Authentication"),
            "should match case-insensitively; got: {result}"
        );
    }

    #[test]
    fn caps_at_ten_expansions() {
        let mut aliases: HashMap<String, Vec<String>> = HashMap::new();
        // Create 15 canonical names all sharing the same alias.
        for i in 0..15 {
            aliases.insert(format!("Canonical{i}"), vec!["shared".to_string()]);
        }
        let result = expand_query_with_aliases("shared", &aliases);
        // Count space-separated tokens after the original query word.
        let expansion_count = result.split_whitespace().count() - 1; // minus "shared"
        assert!(
            expansion_count <= 10,
            "should cap at 10 expansions; got {expansion_count} in: {result}"
        );
    }

    #[test]
    fn empty_aliases_returns_unchanged() {
        let aliases: HashMap<String, Vec<String>> = HashMap::new();
        let result = expand_query_with_aliases("anything", &aliases);
        assert_eq!(result, "anything");
    }

    #[test]
    fn whole_word_only() {
        let mut aliases: HashMap<String, Vec<String>> = HashMap::new();
        aliases.insert("Authentication".to_string(), vec!["auth".to_string()]);
        // "authorize" contains "auth" as a substring but not as a whole word.
        let result = expand_query_with_aliases("authorize", &aliases);
        assert_eq!(
            result, "authorize",
            "should not match partial words; got: {result}"
        );
    }

    #[test]
    fn multiple_aliases_expand_independently() {
        let mut aliases: HashMap<String, Vec<String>> = HashMap::new();
        aliases.insert("Authentication".to_string(), vec!["Auth".to_string()]);
        aliases.insert(
            "Device Pairing".to_string(),
            vec!["Pairing".to_string(), "BTP".to_string()],
        );
        let result = expand_query_with_aliases("Auth Pairing", &aliases);
        assert!(
            result.contains("Authentication"),
            "should expand Auth; got: {result}"
        );
        assert!(
            result.contains("Device Pairing"),
            "should expand Pairing; got: {result}"
        );
    }
}

#[cfg(test)]
mod dedup_heading_section_tests {
    use super::{BrainContextResult, BrainNode, dedup_heading_section_pairs};

    fn node(uid: &str, kind: &str, title: &str, loc: &str, rel: f64) -> BrainNode {
        BrainNode {
            uid: uid.to_string(),
            kind: kind.to_string(),
            title: title.to_string(),
            location: loc.to_string(),
            relevance: rel,
            inline_body: None,
            body_complete: true,
        }
    }

    fn make(connected: Vec<BrainNode>) -> BrainContextResult {
        BrainContextResult {
            seeds: vec![],
            connected,
            unresolved_seeds: vec![],
            expansion_terms: vec![],
            semantic_applied: false,
            semantic_unavailable: None,
            semantic_seed_count: 0,
            degraded_components: vec![],
            ..Default::default()
        }
    }

    #[test]
    fn drops_heading_when_section_with_same_file_and_title_present() {
        let mut r = make(vec![
            node("h1", "Heading", "Overview", "notes/foo.md", 0.5),
            node("s1", "Section", "Overview", "notes/foo.md", 0.4),
        ]);
        dedup_heading_section_pairs(&mut r);
        assert_eq!(r.connected.len(), 1);
        assert_eq!(r.connected[0].uid, "s1");
    }

    #[test]
    fn keeps_heading_when_no_matching_section() {
        let mut r = make(vec![
            node("h1", "Heading", "Overview", "notes/foo.md", 0.5),
            node("s2", "Section", "Different Title", "notes/foo.md", 0.4),
        ]);
        dedup_heading_section_pairs(&mut r);
        assert_eq!(r.connected.len(), 2);
    }

    #[test]
    fn collapses_locations_with_line_or_anchor_suffix() {
        // Heading carries `file:line`, Section carries `file#anchor`; both
        // should collapse to the same file stem.
        let mut r = make(vec![
            node("h1", "Heading", "Setup", "notes/bar.md:42", 0.5),
            node("s1", "Section", "Setup", "notes/bar.md#setup", 0.4),
        ]);
        dedup_heading_section_pairs(&mut r);
        assert_eq!(r.connected.len(), 1);
        assert_eq!(r.connected[0].kind, "Section");
    }

    #[test]
    fn no_op_when_no_sections_present() {
        let mut r = make(vec![
            node("h1", "Heading", "A", "x.md", 0.5),
            node("h2", "Heading", "B", "x.md", 0.4),
        ]);
        dedup_heading_section_pairs(&mut r);
        assert_eq!(r.connected.len(), 2);
    }

    #[test]
    fn ignores_unrelated_kinds() {
        let mut r = make(vec![
            node("n1", "Note/PRD", "Spec", "notes/spec.md", 0.6),
            node("s1", "Section", "Spec", "notes/spec.md", 0.5),
        ]);
        dedup_heading_section_pairs(&mut r);
        // Note nodes are never dropped, only Heading nodes.
        assert_eq!(r.connected.len(), 2);
    }
}

#[cfg(test)]
mod pin_direct_seeds_tests {
    use super::{
        BrainNode, GraphStore, explicitly_named_seeds, pin_direct_seeds_in_connected,
        pin_note_seed_code_links,
    };

    fn node(uid: &str) -> BrainNode {
        BrainNode {
            uid: uid.to_string(),
            kind: "Symbol/Function".to_string(),
            title: uid.to_string(),
            location: "src/lib.rs".to_string(),
            relevance: 1.0,
            inline_body: None,
            body_complete: true,
        }
    }

    #[test]
    fn a_named_seed_is_moved_to_the_front_of_connected() {
        let seeds = vec![node("sym:Long")];
        let mut connected = vec![node("sym:extra1"), node("sym:extra2")];
        pin_direct_seeds_in_connected(&seeds, &mut connected, &["sym:Long".to_string()]);
        assert_eq!(connected[0].uid, "sym:Long");
        assert_eq!(
            connected.iter().map(|n| n.uid.as_str()).collect::<Vec<_>>(),
            vec!["sym:Long", "sym:extra1", "sym:extra2"]
        );
    }

    /// nw-670 re-review N7: a container seed's expanded members are direct
    /// seeds but not NAMED ones, so they do not pin their code.
    #[test]
    fn container_members_are_not_named_seeds() {
        let direct = vec!["note:named".to_string(), "note:member".to_string()];
        let named: std::collections::HashSet<String> =
            ["note:named".to_string(), "vlt:v".to_string()]
                .into_iter()
                .collect();
        assert_eq!(
            explicitly_named_seeds(&direct, &named),
            vec!["note:named".to_string()]
        );
    }

    /// nw-670 re-review F2 counterweight: only Note/Section seeds pin their
    /// code links; a symbol seed leaves `connected` exactly as fused.
    #[test]
    fn a_symbol_seed_pins_no_code_links() {
        let store = GraphStore::in_memory().unwrap();
        let seeds = vec![node("sym:Long")];
        let mut connected = vec![node("sym:a"), node("sym:b")];
        pin_note_seed_code_links(
            &store,
            &seeds,
            &mut connected,
            &["sym:Long".to_string()],
            &["sym:Long".to_string()],
            &[],
            None,
        )
        .unwrap();
        assert_eq!(
            connected.iter().map(|n| n.uid.as_str()).collect::<Vec<_>>(),
            vec!["sym:a", "sym:b"]
        );
    }

    #[test]
    fn a_seed_already_in_connected_is_not_duplicated() {
        let seeds = vec![node("sym:Long")];
        let mut connected = vec![node("sym:extra"), node("sym:Long")];
        pin_direct_seeds_in_connected(&seeds, &mut connected, &["sym:Long".to_string()]);
        assert_eq!(
            connected.iter().map(|n| n.uid.as_str()).collect::<Vec<_>>(),
            vec!["sym:Long", "sym:extra"]
        );
    }
}

#[cfg(test)]
mod fusion_tests {
    use super::*;
    use nestweaver_store::SearchHit;

    #[test]
    fn test_tanh_normalize_basic() {
        let scores = vec![0.5, 0.3, 0.1, 0.05, 0.01];
        let normalized = tanh_normalize(&scores);
        for v in &normalized {
            assert!(*v > 0.0 && *v <= 1.0);
        }
        for i in 1..normalized.len() {
            assert!(normalized[i - 1] >= normalized[i]);
        }
    }

    #[test]
    fn test_tanh_normalize_empty() {
        let normalized = tanh_normalize(&[]);
        assert!(normalized.is_empty());
    }

    #[test]
    fn test_tanh_normalize_all_zero() {
        let normalized = tanh_normalize(&[0.0, 0.0, 0.0]);
        assert_eq!(normalized, vec![0.0, 0.0, 0.0]);
    }

    #[test]
    fn test_weighted_score_fuse_three_signals() {
        let ppr = vec![("a".to_string(), 0.5), ("b".to_string(), 0.3)];
        let bm25 = vec![
            SearchHit {
                uid: "b".to_string(),
                kind: "function".into(),
                title: "b".into(),
                vault_uid: "v".into(),
                note_uid: String::new(),
                score: 10.0,
            },
            SearchHit {
                uid: "c".to_string(),
                kind: "function".into(),
                title: "c".into(),
                vault_uid: "v".into(),
                note_uid: String::new(),
                score: 8.0,
            },
        ];
        let semantic = vec![("a".to_string(), 0.9), ("c".to_string(), 0.7)];

        let results = weighted_score_fuse(&ppr, &bm25, &semantic, 0.40, 0.25, 0.35);
        let uids: Vec<&str> = results.iter().map(|(u, _)| u.as_str()).collect();
        assert!(uids.contains(&"a"));
        assert!(uids.contains(&"b"));
        assert!(uids.contains(&"c"));
    }

    #[test]
    fn test_weighted_score_fuse_empty_semantic() {
        let ppr = vec![("a".to_string(), 0.5)];
        let bm25 = vec![SearchHit {
            uid: "a".to_string(),
            kind: "function".into(),
            title: "a".into(),
            vault_uid: "v".into(),
            note_uid: String::new(),
            score: 5.0,
        }];
        let results = weighted_score_fuse(&ppr, &bm25, &[], 0.70, 0.30, 0.0);
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].0, "a");
    }

    /// nw-322 (leg 2). `weighted_score_fuse` deduped its union with
    /// `Vec::contains` — a linear scan inside a loop over the union, i.e.
    /// O(n²). n is small for an ordinary query and corpus-sized for
    /// `investigate --scope project:<slug>`, which is the only scope that seeds
    /// PPR with the project's whole membership while PPR emits every seed.
    ///
    /// A latency assertion is flaky by construction, so this is sized to
    /// discriminate ORDERS of magnitude, not milliseconds. Measured on this
    /// machine by running this exact test against both implementations:
    /// 16.9s with the `Vec::contains` dedup, 0.2s with the set witness, at
    /// n = 60,000. The 5s bound sits between them with more than an order of
    /// magnitude of headroom on each side.
    #[test]
    fn weighted_score_fuse_dedup_is_linear_in_the_union_size() {
        let n = 60_000usize;
        let ppr: Vec<(String, f64)> = (0..n)
            .map(|i| (format!("sym:repo:test:{i:012x}"), 1.0 / (i + 1) as f64))
            .collect();

        let start = std::time::Instant::now();
        let fused = weighted_score_fuse(&ppr, &[], &[], 1.0, 0.0, 0.0);
        let elapsed = start.elapsed();

        assert_eq!(fused.len(), n, "dedup must not drop distinct uids");
        assert!(
            elapsed < std::time::Duration::from_secs(5),
            "fusing {n} distinct uids took {elapsed:?} — the dedup is not linear"
        );
    }

    /// The dedup must still DEDUPE, and must still keep first-seen order.
    /// A `HashSet` witness that replaced the `Vec` outright would change the
    /// order the union is built in, which decides tie-breaking downstream.
    #[test]
    fn weighted_score_fuse_dedup_keeps_one_row_per_uid() {
        let ppr = vec![
            ("a".to_string(), 0.9),
            ("b".to_string(), 0.5),
            ("a".to_string(), 0.1),
        ];
        let bm25 = vec![SearchHit {
            uid: "b".to_string(),
            kind: "function".into(),
            title: "b".into(),
            vault_uid: "v".into(),
            note_uid: String::new(),
            score: 5.0,
        }];
        let fused = weighted_score_fuse(&ppr, &bm25, &[("a".to_string(), 0.2)], 0.5, 0.3, 0.2);
        let uids: Vec<&str> = fused.iter().map(|(uid, _)| uid.as_str()).collect();
        assert_eq!(uids.len(), 2, "one row per distinct uid, got {uids:?}");
        assert!(uids.contains(&"a") && uids.contains(&"b"), "{uids:?}");
    }
}

#[cfg(test)]
mod instance_validation_tests {
    use nestweaver_schema::{Project, Repo, Symbol, SymbolKind, Visibility};
    use nestweaver_store::GraphStore;

    use super::lookup_symbol;

    /// In-memory store holding one repo (with the given `instance_id`) plus a
    /// symbol living in it, mirroring the live DB where repos/symbols share a
    /// db-path-hash instance.
    fn store_with_repo_instance(instance_id: &str) -> GraphStore {
        let store = GraphStore::in_memory().unwrap();
        let repo = Repo {
            uid: "repo:1".to_string(),
            url: "https://github.com/example/repo".to_string(),
            indexed_sha: "abc123".to_string(),
            staleness_commits_behind: 0,
            instance_id: instance_id.to_string(),
            name: None,
            root_path: None,
        };
        store.insert_repo(&repo).unwrap();
        let symbol = Symbol {
            uid: "sym:1".to_string(),
            name: "anything".to_string(),
            kind: SymbolKind::Function,
            repo_uid: "repo:1".to_string(),
            file_path: "src/lib.rs".to_string(),
            start_line: 1,
            end_line: 5,
            signature: "fn anything()".to_string(),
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
        };
        store.insert_symbol(&symbol).unwrap();
        store
    }

    /// Insert a Project node carrying `instance_id` — models the third
    /// instance-id convention (logical config name) that `list-projects`
    /// surfaces to users.
    fn insert_test_project(store: &GraphStore, uid: &str, instance_id: &str) {
        let project = Project {
            uid: uid.to_string(),
            name: uid.to_string(),
            summary: None,
            instance_id: instance_id.to_string(),
        };
        store.insert_project(&project).unwrap();
    }

    #[test]
    fn unknown_instance_bails_with_valid_list() {
        let store = store_with_repo_instance("c37ccf01");
        let err = match lookup_symbol(&store, "anything", Some("nope")) {
            Err(e) => e,
            Ok(_) => panic!("expected an error for an unknown instance"),
        };
        let msg = format!("{err:#}");
        assert!(msg.contains("unknown instance 'nope'"), "{msg}");
        assert!(msg.contains("c37ccf01"), "{msg}");
    }

    #[test]
    fn project_only_instance_gets_merge_guidance() {
        // A user who saw "Instance: kory-brain" in list-projects and typed it must
        // get the consolidation instruction, not a dead end.
        let store = store_with_repo_instance("c37ccf01");
        insert_test_project(&store, "proj", "kory-brain");
        let err = match lookup_symbol(&store, "anything", Some("kory-brain")) {
            Err(e) => e,
            Ok(_) => panic!("expected merge guidance for a project-only instance"),
        };
        let msg = format!("{err:#}");
        assert!(msg.contains("names projects or vaults"), "{msg}");
        assert!(
            msg.contains("instance merge --from c37ccf01 --to kory-brain"),
            "{msg}"
        );
    }
}

#[cfg(test)]
mod pagerank_hydration_tests {
    use nestweaver_schema::{Repo, Symbol, SymbolKind, Visibility};
    use nestweaver_store::{GraphScope, GraphStore};

    use super::{LookupResult, lookup_symbol};

    fn symbol(uid: &str) -> Symbol {
        Symbol {
            uid: uid.to_string(),
            name: "anything".to_string(),
            kind: SymbolKind::Function,
            repo_uid: "repo:1".to_string(),
            file_path: "src/lib.rs".to_string(),
            start_line: 1,
            end_line: 5,
            signature: "fn anything()".to_string(),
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

    /// nw-547: `symbol --json` (via `lookup_symbol`, the single implementation
    /// shared by the daemon `symbol_lookup` RPC and the CLI's direct route)
    /// must report the REAL pagerank score — the same value `ranking rank` /
    /// `hubs` read from the store's PageRank cache — not the DB
    /// `pagerank_score` COLUMN, which is never populated and always reads
    /// back as `Some(0.0)`.
    #[test]
    fn lookup_symbol_reports_the_real_pagerank_score() {
        let store = GraphStore::in_memory().unwrap();
        store
            .insert_repo(&Repo {
                uid: "repo:1".to_string(),
                url: "https://example.com/repo".to_string(),
                indexed_sha: "abc123".to_string(),
                staleness_commits_behind: 0,
                instance_id: "test".to_string(),
                name: None,
                root_path: None,
            })
            .unwrap();
        store.insert_symbol(&symbol("sym:1")).unwrap();

        // Force a real PageRank compute (mirrors what `hubs`/`ranking rank`
        // trigger) so this test compares against a genuinely computed score
        // rather than an accidental default.
        store
            .compute_pagerank(0.85, 20, &GraphScope::code_only())
            .unwrap();
        let expected = *store
            .pagerank_scores()
            .unwrap()
            .get("sym:1")
            .expect("computed score");
        assert!(
            expected > 0.0,
            "sanity: even a lone node gets a nonzero baseline PageRank score"
        );

        let detail = match lookup_symbol(&store, "sym:1", None).unwrap() {
            LookupResult::Found(detail) => detail,
            LookupResult::NotFound => panic!("symbol not found"),
            LookupResult::Ambiguous(_) => panic!("unexpectedly ambiguous"),
        };
        assert_eq!(
            detail.symbol.pagerank_score,
            Some(expected),
            "symbol --json's pagerank_score must match ranking rank / hubs for the same uid"
        );
    }

    /// Counterweight: when the PageRank cache is genuinely unavailable (a
    /// dirty index publication in flight — the same condition `hubs`/
    /// `ranking rank` fail closed on), the field must be `None`/`null`, never
    /// a fabricated `0.0` masquerading as a real answer.
    #[test]
    fn lookup_symbol_reports_no_score_when_ranking_is_unavailable() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("test.lbug");
        let marker_path = std::path::PathBuf::from(format!("{}.index-dirty", db_path.display()));
        let store = GraphStore::open_or_create(&db_path).unwrap();
        store.insert_symbol(&symbol("sym:1")).unwrap();

        let publication = store.acquire_index_publication_lease().unwrap();
        store
            .with_index_publication_rank_barrier(|| -> Result<u64, nestweaver_store::StoreError> {
                std::fs::write(&marker_path, b"dirty")
                    .map_err(|error| nestweaver_store::StoreError::Query(error.to_string()))?;
                publication.reserve_generation()
            })
            .unwrap();
        assert!(
            matches!(
                store.pagerank_scores(),
                Err(nestweaver_store::StoreError::RankingUnavailable)
            ),
            "sanity: the dirty publication must actually block ranking"
        );

        let detail = match lookup_symbol(&store, "sym:1", None).unwrap() {
            LookupResult::Found(detail) => detail,
            LookupResult::NotFound => panic!("symbol not found"),
            LookupResult::Ambiguous(_) => panic!("unexpectedly ambiguous"),
        };
        assert_eq!(
            detail.symbol.pagerank_score, None,
            "genuinely unavailable ranking must surface as None, not a fabricated 0.0"
        );
    }
}

#[cfg(test)]
mod semantic_leg_tests {
    use nestweaver_schema::{Symbol, SymbolKind, Visibility};
    use nestweaver_store::GraphStore;

    use super::{EmbedQueryFn, HybridSearchConfig, build_brain_context_hybrid_with_aliases};

    /// Embed model that records how often the (expensive) BERT forward pass
    /// ran, so tests can prove the semantic leg was skipped entirely.
    struct CountingEmbed {
        calls: std::sync::atomic::AtomicUsize,
    }

    struct WrongDimensionEmbed;
    struct FailingEmbed;
    struct BlockingFailingEmbed {
        inference_started: std::sync::Arc<std::sync::Barrier>,
        cancellation_published: std::sync::Arc<std::sync::Barrier>,
    }

    impl CountingEmbed {
        fn call_count(&self) -> usize {
            self.calls.load(std::sync::atomic::Ordering::SeqCst)
        }
    }

    impl EmbedQueryFn for CountingEmbed {
        fn embed_query(&self, _text: &str) -> anyhow::Result<Vec<f32>> {
            self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(vec![0.0; 4])
        }
    }

    impl EmbedQueryFn for WrongDimensionEmbed {
        fn embed_query(&self, _text: &str) -> anyhow::Result<Vec<f32>> {
            Ok(vec![1.0, 0.0])
        }
    }

    impl EmbedQueryFn for FailingEmbed {
        fn embed_query(&self, _text: &str) -> anyhow::Result<Vec<f32>> {
            anyhow::bail!("probe inference failed")
        }
    }

    impl EmbedQueryFn for BlockingFailingEmbed {
        fn embed_query(&self, _text: &str) -> anyhow::Result<Vec<f32>> {
            self.inference_started.wait();
            self.cancellation_published.wait();
            anyhow::bail!("inference failed after cancellation")
        }
    }

    fn store_with_symbol() -> GraphStore {
        let store = GraphStore::in_memory().unwrap();
        store.insert_symbol(&payment_symbol()).unwrap();
        store
    }

    /// The fixture symbol both the in-memory and file-backed helpers insert.
    fn payment_symbol() -> Symbol {
        Symbol {
            uid: "sym:payment".to_string(),
            name: "Payment".to_string(),
            kind: SymbolKind::Function,
            repo_uid: "repo:test".to_string(),
            file_path: "src/payment.rs".to_string(),
            start_line: 1,
            end_line: 2,
            signature: "fn Payment()".to_string(),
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

    fn run_context(
        store: &GraphStore,
        model: Option<&dyn EmbedQueryFn>,
        weight_semantic: f64,
    ) -> super::BrainContextResult {
        let config = HybridSearchConfig {
            weight_semantic,
            ..HybridSearchConfig::default()
        };
        build_brain_context_hybrid_with_aliases(
            store,
            &["Payment".to_string()],
            None,
            &config,
            &std::collections::HashMap::new(),
            None,
            None,
            model,
            None,
        )
        .expect("brain_context must preserve graph results")
    }

    #[test]
    fn batched_direct_seeds_preserve_labels_duplicates_and_missing_identity() {
        struct RecordingEmbed(std::sync::Mutex<Vec<String>>);
        impl EmbedQueryFn for RecordingEmbed {
            fn embed_query(&self, text: &str) -> anyhow::Result<Vec<f32>> {
                self.0.lock().unwrap().push(text.into());
                Ok(vec![1.0, 0.0, 0.0, 0.0])
            }
        }
        let store = store_with_symbol();
        let mut blank = payment_symbol();
        blank.uid = "sym:blank".into();
        blank.name = "   ".into();
        store.insert_symbol(&blank).unwrap();
        store
            .insert_note(&nestweaver_schema::Note {
                uid: "note:seed".into(),
                vault_uid: "vlt:test".into(),
                file_path: "seed.md".into(),
                title: "Seed note".into(),
                note_kind: nestweaver_schema::NoteKind::General,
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
        assert!(store.add_embedding("sym:payment", vec![1.0, 0.0, 0.0, 0.0]));
        let model = RecordingEmbed(std::sync::Mutex::new(Vec::new()));
        let inputs = vec![
            " note:seed ".into(),
            "sym:payment".into(),
            "sym:missing".into(),
            "sym:blank".into(),
            "sym:payment".into(),
        ];
        let result = build_brain_context_hybrid_with_aliases(
            &store,
            &inputs,
            None,
            &HybridSearchConfig::default(),
            &std::collections::HashMap::new(),
            None,
            None,
            Some(&model),
            None,
        )
        .unwrap();
        assert_eq!(*model.0.lock().unwrap(), vec!["Seed note Payment Payment"]);
        assert_eq!(result.unresolved_seeds, vec!["sym:missing"]);
        assert!(result.seeds.iter().any(|seed| seed.uid == "sym:blank"));
    }

    #[test]
    fn release_context_requires_resolved_seed() {
        struct RecordingEmbed(std::sync::Mutex<Vec<String>>);
        impl EmbedQueryFn for RecordingEmbed {
            fn embed_query(&self, text: &str) -> anyhow::Result<Vec<f32>> {
                self.0.lock().unwrap().push(text.to_string());
                Ok(vec![1.0, 0.0, 0.0, 0.0])
            }
        }
        let store = store_with_symbol();
        assert!(store.add_embedding("sym:payment", vec![1.0, 0.0, 0.0, 0.0]));
        let model = RecordingEmbed(std::sync::Mutex::new(Vec::new()));
        let config = HybridSearchConfig::default();
        let aliases = std::collections::HashMap::new();
        for invalid in [
            "absent-input-qzv987",
            "sym:absent",
            "note:absent",
            "head:absent",
            "sec:absent",
            "tag:absent",
            "repo:absent",
            "vlt:absent",
            "proj:absent",
        ] {
            let error = build_brain_context_hybrid_with_aliases(
                &store,
                &[invalid.into()],
                None,
                &config,
                &aliases,
                None,
                None,
                Some(&model),
                None,
            )
            .expect_err("unknown input must not invent semantic neighbors");
            assert!(
                error.to_string().starts_with("No seeds resolved."),
                "{error}"
            );
            assert!(error.to_string().contains(invalid), "{error}");
            assert!(
                model.0.lock().unwrap().is_empty(),
                "invalid seeds must not invoke inference"
            );
        }
        let mixed = build_brain_context_hybrid_with_aliases(
            &store,
            &[
                "Payment".into(),
                "absent-input-qzv987".into(),
                "head:absent".into(),
            ],
            None,
            &config,
            &aliases,
            None,
            None,
            Some(&model),
            None,
        )
        .unwrap();
        assert!(
            mixed.semantic_applied,
            "vectors and model must actually be used by the positive control"
        );
        assert_eq!(*model.0.lock().unwrap(), ["Payment"]);
        assert_eq!(
            mixed.unresolved_seeds,
            ["absent-input-qzv987", "head:absent"]
        );
        assert!(!mixed.seeds.is_empty() || !mixed.connected.is_empty());
        let cancelled = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
        let error = build_brain_context_hybrid_with_aliases(
            &store,
            &["sym:absent".into()],
            None,
            &config,
            &aliases,
            None,
            None,
            Some(&model),
            Some(&cancelled),
        )
        .expect_err("cancellation must retain priority over unresolved input");
        assert!(
            error
                .downcast_ref::<nestweaver_store::StoreError>()
                .is_some_and(nestweaver_store::StoreError::is_cancelled)
        );
    }

    #[test]
    fn uid_seed_embeds_the_nodes_name_not_the_uid() {
        struct RecordingEmbed(std::sync::Mutex<Vec<String>>);
        impl EmbedQueryFn for RecordingEmbed {
            fn embed_query(&self, text: &str) -> anyhow::Result<Vec<f32>> {
                self.0.lock().unwrap().push(text.to_string());
                Ok(vec![1.0, 0.0, 0.0, 0.0])
            }
        }
        let store = store_with_symbol();
        assert!(store.add_embedding("sym:payment", vec![1.0, 0.0, 0.0, 0.0]));
        let model = RecordingEmbed(std::sync::Mutex::new(Vec::new()));
        let result = build_brain_context_hybrid_with_aliases(
            &store,
            &["sym:payment".into()],
            None,
            &HybridSearchConfig::default(),
            &std::collections::HashMap::new(),
            None,
            None,
            Some(&model),
            None,
        )
        .unwrap();
        assert!(result.semantic_applied);
        assert_eq!(
            *model.0.lock().unwrap(),
            ["Payment"],
            "the semantic leg must embed the label"
        );
    }

    #[test]
    fn note_uid_seed_embeds_the_notes_title_not_the_uid() {
        struct RecordingEmbed(std::sync::Mutex<Vec<String>>);
        impl EmbedQueryFn for RecordingEmbed {
            fn embed_query(&self, text: &str) -> anyhow::Result<Vec<f32>> {
                self.0.lock().unwrap().push(text.to_string());
                Ok(vec![1.0, 0.0, 0.0, 0.0])
            }
        }
        let store = store_with_symbol();
        assert!(store.add_embedding("sym:payment", vec![1.0, 0.0, 0.0, 0.0]));
        let note = nestweaver_schema::Note {
            uid: "note:code-link-reconciler".to_string(),
            vault_uid: "vault:test".to_string(),
            file_path: "notes/code-link-reconciler.md".to_string(),
            title: "Code link reconciler".to_string(),
            note_kind: nestweaver_schema::NoteKind::General,
            word_count: 100,
            content_hash: "abc".to_string(),
            frontmatter: None,
            frontmatter_raw: None,
            created_at: None,
            modified_at: None,
            pagerank_score: None,
            embedding: None,
        };
        store.insert_note(&note).unwrap();
        assert!(store.add_embedding("note:code-link-reconciler", vec![1.0, 0.0, 0.0, 0.0]));
        let model = RecordingEmbed(std::sync::Mutex::new(Vec::new()));
        let result = build_brain_context_hybrid_with_aliases(
            &store,
            &["note:code-link-reconciler".into()],
            None,
            &HybridSearchConfig::default(),
            &std::collections::HashMap::new(),
            None,
            None,
            Some(&model),
            None,
        )
        .unwrap();
        assert!(result.semantic_applied);
        assert_eq!(
            *model.0.lock().unwrap(),
            ["Code link reconciler"],
            "the semantic leg must embed the note's title, not its uid"
        );
    }

    #[test]
    fn semantic_leg_skipped_when_store_has_no_embeddings() {
        // Regression: brain_context used to pay a full BERT forward pass per
        // call even on databases with zero embedding vectors, where the
        // semantic leg can contribute nothing (p50 24-27s in debug builds).
        let store = store_with_symbol();
        assert_eq!(store.embedding_count(), 0);
        let model = CountingEmbed { calls: 0.into() };

        let result = run_context(&store, Some(&model), 0.35);
        let detail = result
            .semantic_unavailable
            .as_ref()
            .expect("typed degradation");
        assert_eq!(detail["reason"], "vectors_unavailable");
        assert_eq!(detail["stage"], "vector_artifact");

        assert_eq!(
            model.call_count(),
            0,
            "no embedding vectors in the DB → the semantic leg must not run the BERT embed"
        );
        assert!(!result.semantic_applied);
        assert_eq!(result.degraded_components, ["semantic"]);
    }

    #[test]
    fn semantic_leg_runs_when_store_has_embeddings() {
        // Control: once vectors exist, the semantic leg fires as before.
        let store = store_with_symbol();
        assert!(store.add_embedding("sym:payment", vec![0.0; 4]));
        let model = CountingEmbed { calls: 0.into() };

        let result = run_context(&store, Some(&model), 0.35);

        assert_eq!(
            model.call_count(),
            1,
            "embedding vectors present → the semantic leg must embed the query"
        );
        assert!(result.semantic_applied);
        assert!(result.degraded_components.is_empty());
    }

    #[test]
    fn uid_seed_with_no_label_is_not_reported_as_degraded_semantic() {
        // nw-686: a `proj:` uid whose project name is blank resolves (it
        // exists) but yields no usable label -- `brain_seed_query_text`
        // returns `None` for it, so `resolved_inputs` stays empty and the
        // joined query text is empty. The store otherwise has healthy
        // embeddings. This must read as "the semantic leg didn't apply to
        // this query", not as a degraded/unavailable vector store.
        struct RecordingEmbed(std::sync::Mutex<Vec<String>>);
        impl EmbedQueryFn for RecordingEmbed {
            fn embed_query(&self, text: &str) -> anyhow::Result<Vec<f32>> {
                self.0.lock().unwrap().push(text.to_string());
                Ok(vec![1.0, 0.0, 0.0, 0.0])
            }
        }
        let store = store_with_symbol();
        assert!(store.add_embedding("sym:payment", vec![1.0, 0.0, 0.0, 0.0]));
        store
            .insert_project(&nestweaver_schema::Project {
                uid: "proj:blank".to_string(),
                name: "   ".to_string(),
                summary: None,
                instance_id: "default".to_string(),
            })
            .unwrap();
        let model = RecordingEmbed(std::sync::Mutex::new(Vec::new()));
        let config = HybridSearchConfig {
            weight_semantic: 0.35,
            ..HybridSearchConfig::default()
        };

        let result = build_brain_context_hybrid_with_aliases(
            &store,
            &["proj:blank".into()],
            None,
            &config,
            &std::collections::HashMap::new(),
            None,
            None,
            Some(&model),
            None,
        )
        .unwrap();

        assert!(
            model.0.lock().unwrap().is_empty(),
            "a label-less uid seed must not embed the empty string"
        );
        assert!(!result.semantic_applied);
        assert!(
            result.degraded_components.is_empty(),
            "a healthy store must not report semantic as degraded just because this \
             particular seed set had no text: {:?}",
            result.degraded_components
        );
        assert!(
            result.semantic_unavailable.is_none(),
            "no alarming disclosure for a leg that simply did not apply: {:?}",
            result.semantic_unavailable
        );
    }

    /// Review finding: the error tells operators to re-embed, so re-embedding
    /// MUST actually repair the corpus. It did not.
    ///
    /// `flush_embedding_index` decides between rewriting the base and appending
    /// a journal via `base_exists && artifact_envelope().is_some()`, and its
    /// comment states the invariant it relies on: a corrupt file "is
    /// deliberately cleared during open and therefore has no adopted
    /// envelope". Deferring the checksum broke that — the corrupt file now
    /// loads structurally and KEEPS its envelope, so flush appended a journal
    /// on top of an unusable foundation and compaction then refused to replace
    /// it. Semantic search stayed dead forever while the error said to
    /// re-embed.
    ///
    /// This is the whole recovery loop, end to end.
    #[test]
    fn a_full_re_embed_repairs_a_corrupt_artifact_and_restores_semantic_search() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("graph.lbug");
        let sidecar = crate::sidecar_path(&db, ".embeddings.bin");
        {
            let store = GraphStore::create(&db).unwrap();
            store.insert_symbol(&payment_symbol()).unwrap();
            store.set_embedding_metadata("test-model", 4).unwrap();
            assert!(store.add_embedding("sym:payment", vec![0.0; 4]));
            store.flush_embedding_index().unwrap();
        }
        let mut bytes = std::fs::read(&sidecar).unwrap();
        *bytes.last_mut().unwrap() ^= 0xff;
        std::fs::write(&sidecar, &bytes).unwrap();

        // Corrupt: semantic search must be unavailable, and the row must read
        // as un-embedded so a re-embed picks it up again.
        {
            let store = GraphStore::open(&db).unwrap();
            assert!(
                store.try_vector_search(&[0.0; 4], 1).is_err(),
                "a corrupt artifact must fail closed"
            );
            assert!(
                !store.has_embedding("sym:payment"),
                "a corrupt row must read as un-embedded so a re-embed refills it"
            );

            // The re-embed itself.
            assert!(store.add_embedding("sym:payment", vec![1.0, 0.0, 0.0, 0.0]));
            store
                .flush_embedding_index()
                .expect("flushing a re-embed over a corrupt base must repair it");
        }

        // Reopen: the artifact must now be valid and semantic search must work.
        let store = GraphStore::open(&db).unwrap();
        let hits = store
            .try_vector_search(&[1.0, 0.0, 0.0, 0.0], 1)
            .expect("a repaired artifact must serve semantic search");
        assert_eq!(
            hits.first().map(|(uid, _)| uid.as_str()),
            Some("sym:payment"),
            "the re-embedded vector must be searchable after repair"
        );
        assert!(store.has_embedding("sym:payment"));
    }

    /// Review finding on nw-184: deferring the payload checksum to first use
    /// meant a CORRUPT sidecar loaded structurally, `store_has_embeddings`
    /// reported true, the semantic leg ran, the corrupt base was silently
    /// dropped, and `vector_knn_all` returned Ok(vec![]) — so the result
    /// claimed `semantic_applied: true` over zero contribution. Before the
    /// deferral, the load simply failed and the leg was skipped.
    ///
    /// A corrupt artifact must degrade EXACTLY like an unavailable model.
    #[test]
    fn a_corrupt_embedding_artifact_degrades_semantic_instead_of_claiming_success() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("graph.lbug");
        let sidecar = crate::sidecar_path(&db, ".embeddings.bin");
        {
            let store = GraphStore::create(&db).unwrap();
            store.insert_symbol(&payment_symbol()).unwrap();
            store.set_embedding_metadata("test-model", 4).unwrap();
            assert!(store.add_embedding("sym:payment", vec![0.0; 4]));
            store.flush_embedding_index().unwrap();
        }
        assert!(sidecar.exists(), "fixture must produce a v2 sidecar");

        // Flip the last payload byte: structurally intact, checksum broken.
        let mut bytes = std::fs::read(&sidecar).unwrap();
        *bytes.last_mut().unwrap() ^= 0xff;
        std::fs::write(&sidecar, &bytes).unwrap();

        let store = GraphStore::open(&db).unwrap();
        let model = CountingEmbed { calls: 0.into() };
        let result = run_context(&store, Some(&model), 0.35);
        let detail = result
            .semantic_unavailable
            .as_ref()
            .expect("typed degradation");
        assert_eq!(detail["reason"], "vector_artifact_corrupt");
        assert_eq!(detail["stage"], "vector_artifact");

        assert!(
            !result.semantic_applied,
            "a corrupt artifact must not report semantic_applied"
        );
        assert_eq!(
            result.degraded_components,
            ["semantic"],
            "the degradation must be disclosed to the caller"
        );
        assert!(
            !result.seeds.is_empty() || !result.connected.is_empty(),
            "graph/PPR results must still survive a corrupt embedding artifact"
        );
    }

    #[test]
    fn requested_semantic_leg_degrades_when_model_is_not_ready() {
        let store = store_with_symbol();
        assert!(store.add_embedding("sym:payment", vec![0.0; 4]));

        let result = run_context(&store, None, 0.35);
        let detail = result
            .semantic_unavailable
            .as_ref()
            .expect("typed degradation");
        assert_eq!(detail["reason"], "model_unavailable");
        assert_eq!(detail["stage"], "model_load");

        assert!(!result.semantic_applied);
        assert_eq!(result.degraded_components, ["semantic"]);
        assert!(
            !result.seeds.is_empty() || !result.connected.is_empty(),
            "graph/PPR results must survive"
        );
    }

    #[test]
    fn requested_semantic_leg_degrades_when_inference_fails() {
        let store = store_with_symbol();
        assert!(store.add_embedding("sym:payment", vec![0.0; 4]));

        let result = run_context(&store, Some(&FailingEmbed), 0.35);
        let detail = result
            .semantic_unavailable
            .as_ref()
            .expect("typed degradation");
        assert_eq!(detail["reason"], "query_inference_failed");
        assert_eq!(detail["stage"], "query_inference");

        assert!(!result.semantic_applied);
        assert_eq!(result.degraded_components, ["semantic"]);
        assert!(
            !result.seeds.is_empty() || !result.connected.is_empty(),
            "graph/PPR results must survive"
        );
    }

    #[test]
    fn cancellation_during_failed_inference_is_not_degraded_to_success() {
        let store = store_with_symbol();
        assert!(store.add_embedding("sym:payment", vec![0.0; 4]));
        let inference_started = std::sync::Arc::new(std::sync::Barrier::new(2));
        let cancellation_published = std::sync::Arc::new(std::sync::Barrier::new(2));
        let model = BlockingFailingEmbed {
            inference_started: inference_started.clone(),
            cancellation_published: cancellation_published.clone(),
        };
        let cancel = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let cancel_from_worker = cancel.clone();
        let canceller = std::thread::spawn(move || {
            inference_started.wait();
            cancel_from_worker.store(true, std::sync::atomic::Ordering::Release);
            cancellation_published.wait();
        });
        let config = HybridSearchConfig {
            weight_semantic: 0.35,
            ..HybridSearchConfig::default()
        };

        let err = build_brain_context_hybrid_with_aliases(
            &store,
            &["Payment".to_string()],
            None,
            &config,
            &std::collections::HashMap::new(),
            None,
            None,
            Some(&model),
            Some(&cancel),
        )
        .expect_err("cancellation during failed inference must remain a cancellation error");
        canceller.join().unwrap();

        assert!(
            err.downcast_ref::<nestweaver_store::StoreError>()
                .is_some_and(nestweaver_store::StoreError::is_cancelled),
            "expected StoreError::Cancelled, got: {err:#}"
        );
    }

    #[test]
    fn zero_semantic_weight_is_not_reported_as_degraded() {
        let store = store_with_symbol();

        let result = run_context(&store, None, 0.0);

        assert!(!result.semantic_applied);
        assert!(result.degraded_components.is_empty());
    }

    #[test]
    fn wrong_dimension_query_embedding_cannot_create_semantic_seeds() {
        let store = store_with_symbol();
        assert!(store.add_embedding("sym:payment", vec![1.0, 0.0, 0.0, 0.0]));
        let config = HybridSearchConfig {
            weight_semantic: 0.35,
            ..HybridSearchConfig::default()
        };

        let err = build_brain_context_hybrid_with_aliases(
            &store,
            &["not-a-real-seed".to_string()],
            None,
            &config,
            &std::collections::HashMap::new(),
            None,
            None,
            Some(&WrongDimensionEmbed),
            None,
        )
        .expect_err("wrong-dimensional query vectors must not inject semantic seeds");

        assert!(format!("{err:#}").contains("No seeds resolved"));
    }

    /// nw-446 (criteria 1-3): `brain context`'s "No seeds resolved" message
    /// must name `investigate` as the command for a natural-language
    /// question, with the user's ACTUAL argument embedded so the remedy is
    /// copy-pasteable (owner decision Q2, no auto-routing — this command
    /// keeps failing closed, it only names the command that would work).
    #[test]
    fn no_seeds_resolved_names_investigate_for_questions() {
        let store = store_with_symbol();
        let config = HybridSearchConfig::default();

        let question = "how does the daemon decide when to reindex a repository";
        let err = build_brain_context_hybrid_with_aliases(
            &store,
            &[question.to_string()],
            None,
            &config,
            &std::collections::HashMap::new(),
            None,
            None,
            None,
            None,
        )
        .expect_err("a multi-word question resolves no seeds");
        let msg = format!("{err:#}");

        // Counterweight: the existing "here's everything I tried" disclosure
        // (including the unresolved list) must survive, and stay LAST per
        // the verdict, not be replaced by the investigate hint.
        assert!(
            msg.starts_with("No seeds resolved."),
            "the is_no_seed_resolution_error prefix contract must be preserved; got: {msg}"
        );
        assert!(
            msg.contains("symbol names. Semantic enrichment requires a resolved input seed"),
            "expected the existing enumerated strategies to survive; got: {msg}"
        );
        assert!(
            msg.contains("`nestweaver investigate '"),
            "expected a backtick-quoted, copy-pasteable investigate remedy; got: {msg}"
        );
        assert!(
            msg.contains(question),
            "expected the remedy to embed the user's actual argument verbatim; got: {msg}"
        );
        let investigate_pos = msg.find("nestweaver investigate").unwrap();
        let unresolved_pos = msg.find("Unresolved:").unwrap();
        assert!(
            investigate_pos < unresolved_pos,
            "the unresolved list must come last, per the verdict; got: {msg}"
        );
    }

    /// Counterweight: a seed that DOES resolve must not pay any of this —
    /// the happy path stays untouched (no hint text, no behavior change).
    #[test]
    fn a_resolvable_seed_is_unaffected_by_the_investigate_hint() {
        let store = store_with_symbol();
        let config = HybridSearchConfig::default();

        let result = build_brain_context_hybrid_with_aliases(
            &store,
            &["Payment".to_string()],
            None,
            &config,
            &std::collections::HashMap::new(),
            None,
            None,
            None,
            None,
        )
        .expect("a resolvable symbol name must still succeed");

        assert!(
            !result.seeds.is_empty(),
            "Payment should resolve to at least one seed"
        );
    }

    #[test]
    fn duplicate_note_titles_are_ambiguous_not_unioned() {
        let store = GraphStore::in_memory().unwrap();
        store
            .insert_vault(&nestweaver_schema::Vault {
                uid: "vlt:notes".to_string(),
                name: "Notes".to_string(),
                root_path: "/tmp/notes".to_string(),
                instance_id: "local".to_string(),
            })
            .unwrap();
        for (uid, path) in [
            ("note:notes:one", "folder1/Same.md"),
            ("note:notes:two", "folder2/Same.md"),
        ] {
            store
                .insert_note(&nestweaver_schema::Note {
                    uid: uid.to_string(),
                    vault_uid: "vlt:notes".to_string(),
                    file_path: path.to_string(),
                    title: "Same".to_string(),
                    note_kind: nestweaver_schema::NoteKind::General,
                    word_count: 1,
                    content_hash: uid.to_string(),
                    frontmatter: None,
                    frontmatter_raw: None,
                    created_at: None,
                    modified_at: None,
                    pagerank_score: None,
                    embedding: None,
                })
                .unwrap();
        }

        let err = build_brain_context_hybrid_with_aliases(
            &store,
            &["Same".to_string()],
            None,
            &HybridSearchConfig::default(),
            &std::collections::HashMap::new(),
            None,
            None,
            None,
            None,
        )
        .expect_err("duplicate titles must refuse");
        let msg = format!("{err:#}");
        assert!(
            msg.contains("Ambiguous"),
            "expected an ambiguity refusal, got: {msg}"
        );
        assert!(
            msg.contains("note:notes:one") && msg.contains("note:notes:two"),
            "candidates must be listed: {msg}"
        );

        let pinned = build_brain_context_hybrid_with_aliases(
            &store,
            &["folder1/Same.md".to_string()],
            None,
            &HybridSearchConfig::default(),
            &std::collections::HashMap::new(),
            None,
            None,
            None,
            None,
        )
        .expect("a vault-relative path must pin one note");
        let seed_uids: Vec<&str> = pinned.seeds.iter().map(|n| n.uid.as_str()).collect();
        assert_eq!(seed_uids, vec!["note:notes:one"]);
    }
}

#[cfg(test)]
mod service_summary_tests {
    use nestweaver_schema::{Repo, Service, Symbol, SymbolKind, Visibility};
    use nestweaver_store::GraphStore;

    use super::service_summary;

    fn symbol(uid: &str, name: &str, repo: &str, entry: bool) -> Symbol {
        Symbol {
            uid: uid.to_string(),
            name: name.to_string(),
            kind: SymbolKind::Function,
            repo_uid: repo.to_string(),
            file_path: "src/index.js".to_string(),
            start_line: 7,
            end_line: 9,
            signature: format!("function {name}()"),
            summary: None,
            content_hash: "hash".to_string(),
            embedding: None,
            pagerank_score: None,
            is_entry_point: entry,
            entry_point_kind: None,
            visibility: Visibility::Inferred,
            type_info: None,
            framework_hint: None,
            canonical_id: None,
        }
    }

    /// `n` repos each holding a service with the SAME name, exactly the
    /// 44-repo shape the report hit.
    fn store_with_same_named_service_in_n_repos(name: &str, n: usize) -> GraphStore {
        let store = GraphStore::in_memory().unwrap();
        for i in 0..n {
            let repo_uid = format!("repo:test:{i:012x}");
            store
                .insert_repo(&Repo {
                    uid: repo_uid.clone(),
                    url: format!("https://github.com/example/r{i}"),
                    indexed_sha: "abc123".to_string(),
                    staleness_commits_behind: 0,
                    instance_id: "test".to_string(),
                    name: Some(format!("r{i}")),
                    root_path: None,
                })
                .unwrap();
            let svc_uid = format!("svc:{repo_uid}:{i:012x}");
            store
                .insert_service(&Service {
                    uid: svc_uid.clone(),
                    name: name.to_string(),
                    repo_uid: repo_uid.clone(),
                    summary: None,
                    summary_hash: None,
                    embedding: None,
                })
                .unwrap();
            // One entry point and one ordinary symbol per service, so the
            // filter has something to exclude.
            let entry = symbol(&format!("sym:{repo_uid}:entry"), "handler", &repo_uid, true);
            let plain = symbol(&format!("sym:{repo_uid}:plain"), "helper", &repo_uid, false);
            store.insert_symbol(&entry).unwrap();
            store.insert_symbol(&plain).unwrap();
            store
                .batch_insert_service_symbol_edges(&[
                    (svc_uid.as_str(), entry.uid.as_str()),
                    (svc_uid.as_str(), plain.uid.as_str()),
                ])
                .unwrap();
        }
        store
    }

    /// nw-311 / F-DC-14. `service-summary` silently picked 1 of 7 identically
    /// named services: the daemon route resolved with `.find()` server-side and
    /// returned a bare `Service` with nowhere to put "6 others matched", while
    /// the direct route's warning sat below a `return` that a running daemon
    /// always took first. The caller got a confident answer about a service
    /// they did not ask about and no way to detect the substitution.
    ///
    /// WHERE ELSE DOES THIS PROPERTY NEED TO HOLD? Not "warn on the daemon
    /// route too" — that is what created the divergence, twice. The resolution
    /// AND the warning text now live in one function that both routes call, so
    /// a third route inherits them instead of reimplementing them.
    #[test]
    fn service_summary_discloses_every_candidate_it_did_not_choose() {
        let store = store_with_same_named_service_in_n_repos("src/services", 7);

        let summary = service_summary(&store, "src/services", None, None)
            .unwrap()
            .expect("the service resolves");

        assert_eq!(
            summary.matched, 7,
            "the count must survive resolution; discarding it is the defect"
        );
        assert_eq!(
            summary.alternatives.len(),
            6,
            "every candidate the caller did NOT get must be named so they can \
             re-ask unambiguously: {:?}",
            summary.alternatives
        );
        let warning = summary
            .ambiguity_warning("src/services")
            .expect("an ambiguous match must warn");
        assert!(warning.contains("matches 7 services"), "{warning}");
        assert_eq!(
            warning.matches("svc:").count(),
            7,
            "the warning must list every candidate uid, including the chosen \
             one: {warning}"
        );

        // A unique name must NOT warn — a disclosure that always fires is noise.
        let unique = store_with_same_named_service_in_n_repos("api", 1);
        let only = service_summary(&unique, "api", None, None)
            .unwrap()
            .unwrap();
        assert_eq!(only.matched, 1);
        assert!(only.ambiguity_warning("api").is_none());
    }

    /// The daemon RPC used to return a bare `Service` and `src/main.rs` still
    /// does `serde_json::from_value::<Service>(value)` on it. The envelope
    /// FLATTENS the chosen service precisely so that call keeps working — an
    /// older CLI against a newer daemon must not start reporting "not found".
    /// Asserted, not assumed: a `#[serde(flatten)]` that stopped flattening
    /// would break that caller silently and no test here would have noticed.
    #[test]
    fn the_envelope_is_still_readable_as_a_bare_service() {
        let store = store_with_same_named_service_in_n_repos("api", 3);
        let summary = service_summary(&store, "api", None, None).unwrap().unwrap();
        let wire = serde_json::to_value(&summary).unwrap();

        assert_eq!(
            wire["uid"],
            serde_json::json!(summary.service.uid),
            "the service's own fields must be at the TOP level: {wire}"
        );
        let as_service: Service =
            serde_json::from_value(wire.clone()).expect("still parses as a bare Service");
        assert_eq!(as_service.uid, summary.service.uid);
        assert_eq!(as_service.name, "api");

        // And the envelope round-trips as itself, disclosure intact.
        let back: super::ServiceSummary = serde_json::from_value(wire).unwrap();
        assert_eq!(back.matched, 3);
        assert_eq!(back.alternatives.len(), 2);
        assert_eq!(back.entry_points.len(), summary.entry_points.len());
    }

    /// `--help` says "Show a service summary with entry points". `Service` has
    /// six fields, none of them an entry point, and neither handler ever
    /// queried `SERVICE_HAS_SYMBOL` — a command documented output it had no
    /// route to produce.
    #[test]
    fn service_summary_returns_the_entry_points_its_help_promises() {
        let store = store_with_same_named_service_in_n_repos("api", 1);
        let summary = service_summary(&store, "api", None, None).unwrap().unwrap();

        assert_eq!(
            summary.entry_points.len(),
            1,
            "one of the two linked symbols is an entry point: {:?}",
            summary.entry_points
        );
        assert_eq!(summary.entry_points[0].name, "handler");
        assert_eq!(summary.entry_points[0].file_path, "src/index.js");
    }

    /// 6.4.0 already shipped this exact fix for `impact` ("apply `--repo` to
    /// uniquely-resolving names, not just ambiguous ones") and two commands
    /// were left behind. An unknown selector must ERROR rather than silently
    /// matching nothing, which is the failure mode the canonical resolver
    /// exists to prevent.
    #[test]
    fn a_repo_filter_disambiguates_and_an_unknown_one_is_an_error() {
        let store = store_with_same_named_service_in_n_repos("src/services", 7);

        let scoped = service_summary(&store, "src/services", None, Some("r3"))
            .unwrap()
            .expect("the r3 service resolves");
        assert_eq!(scoped.matched, 1, "the repo filter must narrow the match");
        assert!(scoped.alternatives.is_empty());
        assert!(scoped.service.repo_uid.ends_with(&format!("{:012x}", 3)));

        assert!(
            service_summary(&store, "src/services", None, Some("no-such-repo")).is_err(),
            "an unresolvable repo selector must fail loudly, not answer about \
             whichever repo the store returned first"
        );
    }
}

#[cfg(test)]
mod hardening_order_tests {
    use super::*;
    #[test]
    fn equal_scores_have_stable_uid_order_across_hash_seeds() {
        let scores: Vec<_> = (0..100)
            .rev()
            .map(|i| (format!("sym:{i:03}"), 1.0))
            .collect();
        let expected: Vec<_> = (0..100).map(|i| format!("sym:{i:03}")).collect();
        for _ in 0..100 {
            let got = weighted_score_fuse(&scores, &[], &[], 1.0, 0.0, 0.0);
            assert_eq!(
                got.iter().map(|r| r.0.clone()).collect::<Vec<_>>(),
                expected
            );
        }
    }
    #[test]
    fn unequal_scores_are_not_rounded_to_ties() {
        let got = weighted_score_fuse(
            &[("a".into(), 1.0), ("z".into(), 1.0001)],
            &[],
            &[],
            1.0,
            0.0,
            0.0,
        );
        assert_eq!(got[0].0, "z");
    }
}

#[cfg(test)]
mod vault_seed_tests {
    //! nw-609. `brain context vlt:<uid>` exited 0 with `seeds_expanded: 0` and
    //! `connected: []`: the seed passed the existence check, but a Vault node
    //! is in no PPR scope and `render_brain_node` renders no `vlt:` UID, so
    //! the only seed evaporated between resolution and output.
    use nestweaver_schema::{Note, NoteKind, Tag, Vault};
    use nestweaver_store::GraphStore;

    use super::{
        HybridSearchConfig, SEED_NAME_MATCH_LIMIT, build_brain_context_hybrid_with_aliases,
    };

    fn note(uid: &str, vault: &str, title: &str) -> Note {
        Note {
            uid: uid.to_string(),
            vault_uid: vault.to_string(),
            file_path: format!("{title}.md"),
            title: title.to_string(),
            note_kind: NoteKind::General,
            word_count: 1,
            content_hash: uid.to_string(),
            frontmatter: None,
            frontmatter_raw: None,
            created_at: None,
            modified_at: None,
            pagerank_score: None,
            embedding: None,
        }
    }

    fn vault(uid: &str) -> Vault {
        Vault {
            uid: uid.to_string(),
            name: uid.to_string(),
            root_path: format!("/tmp/{uid}"),
            instance_id: "local".to_string(),
        }
    }

    fn repo(uid: &str) -> nestweaver_schema::Repo {
        nestweaver_schema::Repo {
            uid: uid.to_string(),
            url: format!("https://example.com/{uid}"),
            indexed_sha: "abc".to_string(),
            staleness_commits_behind: 0,
            instance_id: "default".to_string(),
            name: Some(uid.to_string()),
            root_path: None,
        }
    }

    fn symbol(uid: &str, repo: &str) -> nestweaver_schema::Symbol {
        nestweaver_schema::Symbol {
            uid: uid.to_string(),
            name: uid.to_string(),
            kind: nestweaver_schema::SymbolKind::Function,
            repo_uid: repo.to_string(),
            file_path: "src/f.rs".to_string(),
            start_line: 1,
            end_line: 2,
            signature: "fn f()".to_string(),
            summary: None,
            content_hash: "h".to_string(),
            embedding: None,
            pagerank_score: None,
            is_entry_point: false,
            entry_point_kind: None,
            visibility: nestweaver_schema::Visibility::Inferred,
            type_info: None,
            framework_hint: None,
            canonical_id: None,
        }
    }

    fn run(store: &GraphStore, seed: &str) -> anyhow::Result<super::BrainContextResult> {
        build_brain_context_hybrid_with_aliases(
            store,
            &[seed.to_string()],
            None,
            &HybridSearchConfig::default(),
            &std::collections::HashMap::new(),
            None,
            None,
            None,
            None,
        )
    }

    fn fixture() -> GraphStore {
        let store = GraphStore::in_memory().unwrap();
        store.insert_vault(&vault("vlt:a")).unwrap();
        store.insert_vault(&vault("vlt:b")).unwrap();
        store.insert_vault(&vault("vlt:empty")).unwrap();
        for i in 0..3 {
            store
                .insert_note(&note(&format!("note:a:{i}"), "vlt:a", &format!("A{i}")))
                .unwrap();
        }
        store.insert_note(&note("note:b:0", "vlt:b", "B0")).unwrap();
        store
            .insert_tag(&Tag {
                uid: "tag:a:x".to_string(),
                vault_uid: "vlt:a".to_string(),
                name: "x".to_string(),
            })
            .unwrap();
        store
    }

    #[test]
    fn a_vault_seed_expands_to_its_member_notes() {
        let store = fixture();
        let result = run(&store, "vlt:a").expect("an existing vault must not be a no-op");
        let mut seeds: Vec<&str> = result.seeds.iter().map(|n| n.uid.as_str()).collect();
        seeds.sort_unstable();
        assert_eq!(
            seeds,
            ["note:a:0", "note:a:1", "note:a:2"],
            "the vault's own notes, and only them (note:b:0 is another vault's)"
        );
        assert!(result.unresolved_seeds.is_empty());
        // Nothing was cut: the disclosure says so rather than staying silent.
        assert_eq!(result.seeds_truncated, Some(false));
        assert_eq!(result.seed_matches_total, Some(3));
    }

    /// Eight notes; the five with the HIGHEST UIDs are wikilinked by every
    /// other note. A UID-order cut would keep `00..04`; a centrality cut keeps
    /// the hubs `03..07`, so this pins that the kept seeds are the vault's
    /// most central members, not an arbitrary slice.
    #[test]
    fn a_vault_seed_is_bounded_and_discloses_the_cut() {
        use nestweaver_schema::Section;
        let store = GraphStore::in_memory().unwrap();
        store.insert_vault(&vault("vlt:big")).unwrap();
        let members = SEED_NAME_MATCH_LIMIT + 3;
        let uid = |i: usize| format!("note:big:{i:02}");
        for i in 0..members {
            store
                .insert_note(&note(&uid(i), "vlt:big", &format!("N{i:02}")))
                .unwrap();
            store
                .insert_section(&Section {
                    uid: format!("sec:big:{i:02}"),
                    note_uid: uid(i),
                    heading_uid: None,
                    start_line: 1,
                    end_line: 2,
                    text_hash: "t".to_string(),
                    text_content: "body".to_string(),
                    word_count: 1,
                    pagerank_score: None,
                })
                .unwrap();
        }
        let section_edges: Vec<(String, String)> = (0..members)
            .map(|i| (uid(i), format!("sec:big:{i:02}")))
            .collect();
        let section_edges: Vec<(&str, &str)> = section_edges
            .iter()
            .map(|(a, b)| (a.as_str(), b.as_str()))
            .collect();
        store
            .batch_insert_note_section_edges(&section_edges)
            .unwrap();
        let hubs = (members - SEED_NAME_MATCH_LIMIT)..members;
        let mut links: Vec<(String, String)> = Vec::new();
        for from in 0..members {
            for to in hubs.clone() {
                if from != to {
                    links.push((format!("sec:big:{from:02}"), uid(to)));
                }
            }
        }
        let links: Vec<(&str, &str, f32, &str, &str)> = links
            .iter()
            .map(|(a, b)| (a.as_str(), b.as_str(), 1.0, "N", "N"))
            .collect();
        store.batch_insert_wikilink_to_note_edges(&links).unwrap();

        let result = run(&store, "vlt:big").unwrap();
        let mut kept: Vec<&str> = result.seeds.iter().map(|n| n.uid.as_str()).collect();
        kept.sort_unstable();
        let expected: Vec<String> = hubs.clone().map(uid).collect();
        assert_eq!(
            kept, expected,
            "the hubs are the vault's most central notes"
        );
        assert_eq!(result.seeds_truncated, Some(true));
        assert_eq!(result.seed_matches_total, Some(members));
        assert_eq!(result.seed_resolution_limit, Some(SEED_NAME_MATCH_LIMIT));
        // The cut demotes, it does not drop: the rest are still reachable.
        let connected: std::collections::HashSet<&str> =
            result.connected.iter().map(|n| n.uid.as_str()).collect();
        for i in 0..(members - SEED_NAME_MATCH_LIMIT) {
            assert!(
                connected.contains(uid(i).as_str()),
                "{} demoted, not lost",
                uid(i)
            );
        }
    }

    /// A note named directly stays a seed even when its vault's cut would
    /// have demoted it.
    #[test]
    fn a_directly_named_note_survives_its_vaults_cut() {
        let store = GraphStore::in_memory().unwrap();
        store.insert_vault(&vault("vlt:big")).unwrap();
        for i in 0..(SEED_NAME_MATCH_LIMIT + 3) {
            store
                .insert_note(&note(
                    &format!("note:big:{i:02}"),
                    "vlt:big",
                    &format!("N{i:02}"),
                ))
                .unwrap();
        }
        let last = format!("note:big:{:02}", SEED_NAME_MATCH_LIMIT + 2);
        let result = build_brain_context_hybrid_with_aliases(
            &store,
            &["vlt:big".to_string(), last.clone()],
            None,
            &HybridSearchConfig::default(),
            &std::collections::HashMap::new(),
            None,
            None,
            None,
            None,
        )
        .unwrap();
        assert!(
            result.seeds.iter().any(|n| n.uid == last),
            "{last} was named directly: {:?}",
            result.seeds
        );
    }

    /// nw-609 review (e): a directly named note that is ALSO one of its
    /// vault's most central members used to fill one of the vault's own seed
    /// slots, so the result held one seed fewer than the direct seed plus the
    /// vault's disclosed `seed_resolution` count. The container now ranks
    /// only the members nobody named, so the two add up.
    #[test]
    fn a_directly_named_top_member_does_not_take_a_container_seed_slot() {
        let store = GraphStore::in_memory().unwrap();
        store.insert_vault(&vault("vlt:big")).unwrap();
        let members = SEED_NAME_MATCH_LIMIT + 3;
        for i in 0..members {
            store
                .insert_note(&note(
                    &format!("note:big:{i:02}"),
                    "vlt:big",
                    &format!("N{i:02}"),
                ))
                .unwrap();
        }
        // Scores tie, so UID order decides: `00` would be a container seed.
        let first = "note:big:00".to_string();
        let result = build_brain_context_hybrid_with_aliases(
            &store,
            &["vlt:big".to_string(), first.clone()],
            None,
            &HybridSearchConfig::default(),
            &std::collections::HashMap::new(),
            None,
            None,
            None,
            None,
        )
        .unwrap();
        assert!(result.seeds.iter().any(|n| n.uid == first));
        assert_eq!(
            result.seeds.len(),
            1 + SEED_NAME_MATCH_LIMIT,
            "the named note plus the vault's own {SEED_NAME_MATCH_LIMIT}: {:?}",
            result.seeds
        );
        // The vault's disclosure counts what the VAULT contributed.
        assert_eq!(result.seed_matches_total, Some(members - 1));
    }

    /// A `vlt:` seed for a vault with no notes is not a bogus uid: it is its
    /// own error, [`EMPTY_SEED_CONTAINER`], so callers can tell "that vault
    /// is empty" from "no such vault". A bogus uid stays "No seeds resolved".
    #[test]
    fn a_vault_with_no_notes_is_its_own_error_not_a_miss() {
        let store = fixture();
        let err = run(&store, "vlt:empty").expect_err("an empty vault expands to nothing");
        let msg = format!("{err:#}");
        assert!(msg.starts_with(super::EMPTY_SEED_CONTAINER), "{msg}");
        assert!(msg.contains("vault vlt:empty has no notes"), "{msg}");
        assert!(!msg.contains("No seeds resolved"), "{msg}");

        let bogus = format!("{:#}", run(&store, "vlt:bogus").unwrap_err());
        assert!(bogus.starts_with("No seeds resolved."), "{bogus}");
        // An unresolvable input beside the empty vault is still a miss.
        let mixed = build_brain_context_hybrid_with_aliases(
            &store,
            &["vlt:empty".to_string(), "vlt:bogus".to_string()],
            None,
            &HybridSearchConfig::default(),
            &std::collections::HashMap::new(),
            None,
            None,
            None,
            None,
        )
        .unwrap_err();
        assert!(
            format!("{mixed:#}").starts_with("No seeds resolved."),
            "{mixed:#}"
        );
    }

    /// The empty-container remedy fits the container: a repo with no
    /// symbols is re-indexed, it does not get notes added.
    #[test]
    fn an_empty_repo_seed_gets_the_index_remedy() {
        let store = GraphStore::in_memory().unwrap();
        store.insert_repo(&repo("repo:bare")).unwrap();
        let msg = format!("{:#}", run(&store, "repo:bare").unwrap_err());
        assert!(msg.starts_with(super::EMPTY_SEED_CONTAINER), "{msg}");
        assert!(
            msg.contains("repository repo:bare has no indexed symbols"),
            "{msg}"
        );
        assert!(msg.contains("nestweaver index --repo"), "{msg}");
        assert!(!msg.to_lowercase().contains("add notes"), "{msg}");

        let vault = format!("{:#}", run(&fixture(), "vlt:empty").unwrap_err());
        assert!(vault.contains("add notes"), "{vault}");
        assert!(!vault.contains("index --repo"), "{vault}");
    }

    /// The same defect on the `repo:` twin: a Repo node is in no PPR scope
    /// either, so `repo:<uid>` was the identical silent no-op.
    #[test]
    fn a_repo_seed_expands_to_its_member_symbols() {
        let store = GraphStore::in_memory().unwrap();
        store.insert_repo(&repo("repo:r")).unwrap();
        store.insert_symbol(&symbol("sym:r:f", "repo:r")).unwrap();
        store
            .insert_symbol(&symbol("sym:other:g", "repo:other"))
            .unwrap();
        let result = run(&store, "repo:r").expect("an existing repo must not be a no-op");
        let seeds: Vec<&str> = result.seeds.iter().map(|n| n.uid.as_str()).collect();
        assert_eq!(seeds, ["sym:r:f"]);
        assert_eq!(result.seeds_truncated, Some(false));
    }

    fn members(uids: impl IntoIterator<Item = String>) -> super::ContainerMembers {
        let uids: Vec<String> = uids.into_iter().collect();
        super::ContainerMembers {
            total: uids.len(),
            uids,
        }
    }

    /// nw-609 review: every member personalizes PPR and PPR returns every
    /// seed regardless of score, so without the cut each member of a
    /// 2000-note vault reached fusion and a `render_brain_node` lookup before
    /// any limit or budget (nw-322). A synthetic walk where every member
    /// clears the non-seed bar -- as each does, holding its own share of the
    /// personalization mass -- keeps exactly `member_limit` of them.
    #[test]
    fn the_container_cut_keeps_member_limit_of_a_2000_member_walk() {
        let uids: Vec<String> = (0..2000).map(|i| format!("note:v:{i:04}")).collect();
        let ppr: Vec<(String, f64)> = uids.iter().map(|uid| (uid.clone(), 5e-4)).collect();
        let mut tally = super::SeedNameMatchTally::default();
        let cut = super::cap_container_expansions(
            &[members(uids.clone())],
            &ppr,
            &std::collections::HashSet::new(),
            100,
            &mut tally,
        );
        assert_eq!(cut.demoted.len(), 2000 - SEED_NAME_MATCH_LIMIT);
        assert_eq!(cut.dropped.len(), 2000 - 100, "only member_limit survive");
        assert_eq!(tally.total(), Some(2000));
        assert_eq!(tally.resolved(), Some(SEED_NAME_MATCH_LIMIT));
        assert_eq!(tally.truncated(), Some(true));
    }

    /// nw-609 review (c): the demoted members that survive are the
    /// best-scoring ones, not the first by UID; a member under the non-seed
    /// bar never survives.
    #[test]
    fn surviving_demoted_members_are_chosen_by_score() {
        // 12 members; score rises with the index, except `03` which is under
        // the bar. Limit 8 = 5 seeds + 3 survivors.
        let uids: Vec<String> = (0..12).map(|i| format!("note:v:{i:02}")).collect();
        let ppr: Vec<(String, f64)> = uids
            .iter()
            .enumerate()
            .map(|(i, uid)| {
                (
                    uid.clone(),
                    if i == 3 { 1e-6 } else { 0.01 * (i + 1) as f64 },
                )
            })
            .collect();
        let mut tally = super::SeedNameMatchTally::default();
        let cut = super::cap_container_expansions(
            &[members(uids.clone())],
            &ppr,
            &std::collections::HashSet::new(),
            8,
            &mut tally,
        );
        // Seeds: 11..07. Survivors: the next three by score, 06, 05, 04.
        let kept: std::collections::BTreeSet<&str> = uids
            .iter()
            .map(String::as_str)
            .filter(|uid| !cut.dropped.contains(*uid))
            .collect();
        let expected: std::collections::BTreeSet<&str> =
            (4..12).map(|i| uids[i].as_str()).collect();
        assert_eq!(kept, expected);
        for uid in &uids[4..7] {
            assert!(cut.demoted.contains(uid), "{uid} is a survivor, not a seed");
        }
    }

    /// The one end-to-end check of the cut, through the real walk and store
    /// with the limit lowered to 10 via the test seam: a 30-note vault keeps
    /// at most 10 members in seeds + connected, and a 30-symbol repo lets
    /// only its top 10 by stored PageRank into the walk at all.
    #[test]
    fn container_seeds_hydrate_at_most_the_member_limit() {
        struct Reset;
        impl Drop for Reset {
            fn drop(&mut self) {
                super::CONTAINER_MEMBER_LIMIT_OVERRIDE.with(|limit| limit.set(None));
            }
        }
        super::CONTAINER_MEMBER_LIMIT_OVERRIDE.with(|limit| limit.set(Some(10)));
        let _reset = Reset;

        let store = GraphStore::in_memory().unwrap();
        store.insert_vault(&vault("vlt:v")).unwrap();
        for i in 0..30 {
            store
                .insert_note(&note(
                    &format!("note:v:{i:02}"),
                    "vlt:v",
                    &format!("V{i:02}"),
                ))
                .unwrap();
        }
        store.insert_repo(&repo("repo:big")).unwrap();
        for i in 0..30 {
            let mut sym = symbol(&format!("sym:big:{i:02}"), "repo:big");
            // Highest stored PageRank on the HIGHEST uids, so a UID-order
            // cut and a PageRank cut disagree.
            sym.pagerank_score = Some(f64::from(i));
            store.insert_symbol(&sym).unwrap();
        }

        let result = run(&store, "vlt:v").unwrap();
        assert_eq!(result.seeds.len(), SEED_NAME_MATCH_LIMIT);
        assert_eq!(result.seed_matches_total, Some(30));
        let hydrated: std::collections::HashSet<&str> = result
            .seeds
            .iter()
            .chain(&result.connected)
            .map(|n| n.uid.as_str())
            .collect();
        assert!(
            hydrated.len() <= 10,
            "hydrated {}: {hydrated:?}",
            hydrated.len()
        );

        // What enters the walk for a repo: only its top 10 by stored PageRank.
        let walked = super::container_seed_members(&store, "repo:big")
            .unwrap()
            .expect("repo: is a container");
        assert_eq!(walked.total, 30);
        let mut walked_uids = walked.uids.clone();
        walked_uids.sort_unstable();
        let expected: Vec<String> = (20..30).map(|i| format!("sym:big:{i:02}")).collect();
        assert_eq!(walked_uids, expected);

        let result = run(&store, "repo:big").unwrap();
        assert_eq!(result.seeds.len(), SEED_NAME_MATCH_LIMIT);
        assert_eq!(result.seed_matches_total, Some(30));
        for node in result.seeds.iter().chain(&result.connected) {
            let index: usize = node.uid.rsplit(':').next().unwrap().parse().unwrap();
            assert!(index >= 20, "{} is outside the PageRank top 10", node.uid);
        }
    }

    /// COUNTERWEIGHT: `note:` and `tag:` UID seeds still expand exactly as
    /// before, and are not routed through the vault expansion.
    #[test]
    fn note_and_tag_seeds_still_expand() {
        let store = fixture();
        let result = run(&store, "note:a:1").unwrap();
        let seeds: Vec<&str> = result.seeds.iter().map(|n| n.uid.as_str()).collect();
        assert_eq!(seeds, ["note:a:1"]);
        assert_eq!(result.seeds_truncated, None, "a UID seed is not capped");
        let result = run(&store, "tag:a:x").unwrap();
        let seeds: Vec<&str> = result.seeds.iter().map(|n| n.uid.as_str()).collect();
        assert_eq!(seeds, ["tag:a:x"]);
    }
}

#[cfg(test)]
mod context_deadline_boundary_tests {
    use super::*;
    #[test]
    fn context_cancel_guard_honors_deadline_without_cancel_flag() {
        let store = GraphStore::in_memory().unwrap();
        let result = store.with_read_deadline(std::time::Instant::now(), || {
            ensure_brain_context_not_cancelled(None)
        });
        assert!(matches!(
            result
                .unwrap_err()
                .downcast_ref::<nestweaver_store::StoreError>(),
            Some(nestweaver_store::StoreError::Cancelled(
                nestweaver_store::CancelReason::Timeout
            ))
        ));
        ensure_brain_context_not_cancelled(None).unwrap();
    }
}
