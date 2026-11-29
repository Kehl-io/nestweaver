use nestweaver_store::GraphStore;

use crate::config::{DEFAULT_RESULT_LIMIT, InstanceConfig};
use crate::guide_rules::{self, OwnedRule};

/// Upper bound, in bytes, on a guide input sent over the wire: the serialized
/// [`GuideConfigProjection`] and the hard-rules override text (nw-690 review).
pub const GUIDE_INPUT_MAX_BYTES: usize = 1024 * 1024;

/// The ONLY parts of an instance config the guide generators render.
///
/// nw-690 review (B1): `generate-guide --config` used to send the whole TOML
/// over the RPC, and `brain_guide` is a federated (Merge) tool, so
/// `[[upstream]] token`, `[authz]` and `[git]` reached remote servers. A
/// client now sends this projection instead: declared links, feature bundles
/// and projects, each cut to the fields the renderer prints. Anything not
/// named here (credentials, endpoints, authorization, a project's
/// `wiki_sources` or its external-ref URLs) cannot travel, by construction.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GuideConfigProjection {
    #[serde(default)]
    pub links: Vec<GuideLink>,
    #[serde(default)]
    pub features: Vec<GuideFeature>,
    #[serde(default)]
    pub projects: Vec<GuideProject>,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GuideLink {
    pub from: String,
    pub to: String,
    pub link_type: String,
    #[serde(default)]
    pub description: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GuideFeature {
    pub name: String,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub repos: Vec<String>,
    #[serde(default)]
    pub entry_points: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GuideProject {
    pub name: String,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub aliases: Vec<String>,
    #[serde(default)]
    pub vault_folder: Option<String>,
    #[serde(default)]
    pub repos: Vec<String>,
    /// `(label, type)` only: the URL is not rendered, so it is not sent.
    #[serde(default)]
    pub external_refs: Vec<(String, Option<String>)>,
}

/// A fixed, credential-free skeleton the projection is rendered through, so
/// the generators keep taking an `InstanceConfig`.
const GUIDE_RENDER_SKELETON: &str = r#"
instance_id = "guide-render"

[snapshot_storage]
backend = "local"
path = "/nonexistent/guide-render/snapshots"

[workspace]
backend = "local"
path = "/nonexistent/guide-render/workspace"

[inference]
endpoint = "http://127.0.0.1:9"
embedding_model = "none"
summary_model = "none"

[git]
# Render-only placeholder; it must still be a method the config loader
# accepts (nw-828 rejects unknown values at load), and it carries no secret.
credential_method = "ssh"
"#;

impl GuideConfigProjection {
    pub fn from_config(config: &InstanceConfig) -> Self {
        Self {
            links: config
                .links
                .iter()
                .flatten()
                .map(|link| GuideLink {
                    from: link.from.clone(),
                    to: link.to.clone(),
                    link_type: link.link_type.clone(),
                    description: link.description.clone(),
                })
                .collect(),
            features: config
                .features
                .iter()
                .flatten()
                .map(|feature| GuideFeature {
                    name: feature.name.clone(),
                    description: feature.description.clone(),
                    repos: feature.repos.clone(),
                    entry_points: feature.entry_points.clone(),
                })
                .collect(),
            projects: config
                .projects
                .iter()
                .map(|project| GuideProject {
                    name: project.name.clone(),
                    description: project.description.clone(),
                    aliases: project.aliases.clone(),
                    vault_folder: project.vault_folder.clone(),
                    repos: project.repos.clone(),
                    external_refs: project
                        .external_refs
                        .iter()
                        .map(|r| (r.label.clone(), r.ref_type.clone()))
                        .collect(),
                })
                .collect(),
        }
    }

    /// An `InstanceConfig` carrying exactly this projection, for the
    /// generators. Rendering it produces the same guide as the full config.
    pub fn to_render_config(&self) -> Result<InstanceConfig, anyhow::Error> {
        use crate::config::{ExternalRefConfig, FeatureConfig, LinkConfig, ProjectConfig};
        let mut config = InstanceConfig::from_toml_str(GUIDE_RENDER_SKELETON)?;
        config.links = (!self.links.is_empty()).then(|| {
            self.links
                .iter()
                .map(|link| LinkConfig {
                    from: link.from.clone(),
                    to: link.to.clone(),
                    link_type: link.link_type.clone(),
                    description: link.description.clone(),
                    endpoints: None,
                    identifiers: None,
                    contract: None,
                    materialize: false,
                })
                .collect()
        });
        config.features = (!self.features.is_empty()).then(|| {
            self.features
                .iter()
                .map(|feature| FeatureConfig {
                    name: feature.name.clone(),
                    description: feature.description.clone(),
                    repos: feature.repos.clone(),
                    entry_points: feature.entry_points.clone(),
                })
                .collect()
        });
        config.projects = self
            .projects
            .iter()
            .map(|project| ProjectConfig {
                name: project.name.clone(),
                description: project.description.clone(),
                aliases: project.aliases.clone(),
                vault_folder: project.vault_folder.clone(),
                repos: project.repos.clone(),
                features: Vec::new(),
                components: Vec::new(),
                parent: None,
                tags: Vec::new(),
                wiki_sources: Vec::new(),
                external_refs: project
                    .external_refs
                    .iter()
                    .map(|(label, ref_type)| ExternalRefConfig {
                        label: label.clone(),
                        url: String::new(),
                        ref_type: ref_type.clone(),
                    })
                    .collect(),
            })
            .collect();
        Ok(config)
    }
}

/// Structured metadata for a single MCP tool, used to dynamically generate
/// tool documentation tables in skills and guides. Created in the MCP crate
/// (which owns the tool registry) and bridged into engine via the binary crate.
pub struct ToolDocEntry {
    pub name: String,
    pub category: String,
    pub purpose: String,
    pub key_params: Vec<String>,
}

/// Emit the canonical hard-rule block, honoring an optional runtime override.
///
/// Built-in rules are *helpful, not enforced* (see [`crate::guide_rules`]):
/// instruction-following by an LLM is probabilistic, so this block is
/// defense-in-depth front-of-context guidance, not a hard constraint.
fn render_rules(rules: Option<&[OwnedRule]>) -> String {
    match rules {
        Some(custom) => guide_rules::render_owned_rules_markdown(custom),
        None => guide_rules::render_rules_markdown(guide_rules::HARD_RULES),
    }
}

/// Generate AGENTS.md content from the indexed graph.
///
/// Returns a markdown string that summarizes the indexed repositories,
/// architectural skeleton, knowledge vaults, and available MCP tools.
/// Intended to be written to `AGENTS.md` at the workspace root so AI
/// agents pick it up automatically at session start.
///
/// Pass an optional `InstanceConfig` to include declared `[[features]]` and
/// `[[links]]` sections in the output. When `None`, those sections are omitted
/// but the cross-repo edges discovered in the graph are still shown.
pub fn generate_guide(
    store: &GraphStore,
    config: Option<&InstanceConfig>,
) -> Result<String, anyhow::Error> {
    generate_guide_with_rules(store, config, None)
}

/// Like [`generate_guide`] but allows overriding the built-in hard rules with
/// a runtime-loaded set (e.g. from `generate-guide --rules-from <file>`).
///
/// The hard-rule block is placed at the TOP of the document and the
/// frontmatter carries `rules_version` so downstream tooling can detect drift.
/// Rules are helpful, not enforced — see [`crate::guide_rules`].
pub fn generate_guide_with_rules(
    store: &GraphStore,
    config: Option<&InstanceConfig>,
    rules: Option<&[OwnedRule]>,
) -> Result<String, anyhow::Error> {
    generate_guide_with_tools(store, config, rules, &[])
}

/// Like [`generate_guide_with_rules`] but accepts dynamic MCP tool metadata.
///
/// When `tool_docs` is non-empty the "Available MCP tools" section is rendered
/// from the live registry (the full tool set); when empty it falls back to the
/// curated legacy table for backward compatibility. Callers with access to the
/// MCP registry (the CLI, the daemon's `brain_guide`) should always pass the
/// live entries so the guide never drifts from the actual tool set.
pub fn generate_guide_with_tools(
    store: &GraphStore,
    config: Option<&InstanceConfig>,
    rules: Option<&[OwnedRule]>,
    tool_docs: &[ToolDocEntry],
) -> Result<String, anyhow::Error> {
    let mut out = String::new();

    // ── Frontmatter (carries the rules_version stamp) ─────────────────────
    out.push_str("---\n");
    out.push_str(&format!("rules_version: {}\n", guide_rules::RULES_VERSION));
    out.push_str("---\n\n");

    out.push_str("# Codebase Intelligence Guide\n\n");
    out.push_str("> Auto-generated by NestWeaver. Do not edit manually.\n\n");

    // ── Hard rules (front-of-context, highest attention) ──────────────────
    out.push_str(&render_rules(rules));

    // Section 1: Repositories
    out.push_str("## Repositories\n\n");
    let repos = store.list_repos(None).unwrap_or_default();
    if repos.is_empty() {
        out.push_str("No repositories indexed yet.\n\n");
    } else {
        for repo in &repos {
            let sha_short = if repo.indexed_sha.len() >= 8 {
                &repo.indexed_sha[..8]
            } else {
                &repo.indexed_sha
            };
            out.push_str(&format!("- `{}` (sha: {})\n", repo.url, sha_short));
        }
        out.push('\n');
    }

    // Section 2: Architecture overview (repo map)
    out.push_str("## Architecture\n\n");
    match crate::query::generate_repo_map(store, 2000) {
        Ok(map) => {
            out.push_str("```\n");
            out.push_str(&map);
            out.push_str("\n```\n\n");
        }
        Err(error) => {
            // A dirty index publication fails the map closed (the ranking.rs
            // module contract): say so instead of the affirmative-but-false
            // "No symbols indexed yet." Any other failure keeps that wording.
            if let Some(nestweaver_store::StoreError::RankingUnavailable) =
                error.downcast_ref::<nestweaver_store::StoreError>()
            {
                out.push_str(
                    "Repo map temporarily unavailable — index publication in progress. Check \
                     `brain_status`'s `index_publication.dirty` / `index_publication.marker_age_s` \
                     for progress.\n\n",
                );
            } else {
                out.push_str("No symbols indexed yet.\n\n");
            }
        }
    }

    // Section 3: Cross-repo links discovered in the graph
    let cross_links = store
        .list_all_cross_repo_links(DEFAULT_RESULT_LIMIT)
        .unwrap_or_default();
    if !cross_links.is_empty() {
        // Build a repo-uid → short name map from indexed repos.
        let repo_name: std::collections::HashMap<String, String> = repos
            .iter()
            .map(|r| {
                // Derive a short name: last path component of the URL.
                let short = r
                    .url
                    .trim_end_matches('/')
                    .rsplit('/')
                    .next()
                    .unwrap_or(&r.url)
                    .trim_end_matches(".git")
                    .to_string();
                (r.uid.clone(), short)
            })
            .collect();

        // Group by (source_repo_uid, target_repo_uid, link_type) to collect shared symbols.
        use std::collections::BTreeMap;
        let mut groups: BTreeMap<(String, String, String), Vec<String>> = BTreeMap::new();
        for link in &cross_links {
            let src_repo = link
                .source_repo_uid
                .as_deref()
                .map(|u| repo_name.get(u).cloned().unwrap_or_else(|| u.to_string()))
                .unwrap_or_else(|| "?".to_string());
            let tgt_repo = link
                .target_repo_uid
                .as_deref()
                .map(|u| repo_name.get(u).cloned().unwrap_or_else(|| u.to_string()))
                .unwrap_or_else(|| "?".to_string());
            groups
                .entry((src_repo, tgt_repo, link.link_type.clone()))
                .or_default()
                .push(link.source_name.clone());
        }

        out.push_str("## Cross-Repository Links\n\n");
        out.push_str("| From | To | Type | Shared Symbols |\n");
        out.push_str("|------|----|------|---------------|\n");
        for ((src, tgt, ltype), mut symbols) in groups {
            symbols.sort();
            symbols.dedup();
            let syms_preview: Vec<&str> = symbols.iter().take(5).map(|s| s.as_str()).collect();
            let syms_str = if symbols.len() > 5 {
                format!("{}, … (+{})", syms_preview.join(", "), symbols.len() - 5)
            } else {
                syms_preview.join(", ")
            };
            out.push_str(&format!("| {src} | {tgt} | {ltype} | {syms_str} |\n"));
        }
        out.push('\n');
    }

    // Section 4: Declared links from instance config
    if let Some(cfg) = config {
        if let Some(links) = &cfg.links
            && !links.is_empty()
        {
            out.push_str("## Declared Links\n\n");
            out.push_str("| From | To | Type | Description |\n");
            out.push_str("|------|----|------|-------------|\n");
            for link in links {
                let desc = link.description.as_deref().unwrap_or("");
                out.push_str(&format!(
                    "| {} | {} | {} | {} |\n",
                    link.from, link.to, link.link_type, desc
                ));
            }
            out.push('\n');
        }

        // Section 5: Feature bundles from instance config
        if let Some(features) = &cfg.features
            && !features.is_empty()
        {
            out.push_str("## Feature Bundles\n\n");
            for feat in features {
                out.push_str(&format!("### {}\n\n", feat.name));
                if let Some(desc) = &feat.description {
                    out.push_str(&format!("> {desc}\n\n"));
                }
                out.push_str(&format!("- **Repos:** {}\n", feat.repos.join(", ")));
                out.push_str(&format!(
                    "- **Entry Points:** {}\n",
                    feat.entry_points.join(", ")
                ));
                out.push('\n');
            }
        }
    }

    // Section 6: Projects
    let projects = store.list_projects().unwrap_or_default();
    let empty_projects: Vec<crate::config::ProjectConfig> = Vec::new();
    let config_projects: &[crate::config::ProjectConfig] = config
        .map(|c| c.projects.as_slice())
        .unwrap_or(&empty_projects);
    // Merge: start from store projects, then add any config entries not already present.
    let mut all_project_names: Vec<String> = projects.iter().map(|p| p.name.clone()).collect();
    for cp in config_projects {
        if !all_project_names
            .iter()
            .any(|n| n.eq_ignore_ascii_case(&cp.name))
        {
            all_project_names.push(cp.name.clone());
        }
    }
    if !all_project_names.is_empty() {
        out.push_str("## Projects\n\n");
        for project_name in &all_project_names {
            // Find the store project (may be None if only in config).
            let store_project = projects
                .iter()
                .find(|p| p.name.eq_ignore_ascii_case(project_name));
            // Find the config project entry (if any).
            let cfg_project = config_projects
                .iter()
                .find(|cp| cp.name.eq_ignore_ascii_case(project_name));

            out.push_str(&format!("### {project_name}\n\n"));

            // Description from config.
            if let Some(desc) = cfg_project.and_then(|cp| cp.description.as_deref()) {
                out.push_str(&format!("- **Description:** {desc}\n"));
            } else if let Some(desc) = store_project.and_then(|p| p.summary.as_deref()) {
                out.push_str(&format!("- **Description:** {desc}\n"));
            }

            // Aliases from config.
            if let Some(cp) = cfg_project
                && !cp.aliases.is_empty()
            {
                out.push_str(&format!("- **Aliases:** {}\n", cp.aliases.join(", ")));
            }

            // Vault folder from config.
            if let Some(folder) = cfg_project.and_then(|cp| cp.vault_folder.as_deref()) {
                out.push_str(&format!("- **Vault folder:** {folder}\n"));
            }

            // Repos from config.
            if let Some(cp) = cfg_project
                && !cp.repos.is_empty()
            {
                out.push_str(&format!("- **Repos:** {}\n", cp.repos.join(", ")));
            }

            // Component count from store.
            if let Some(p) = store_project {
                let component_count = store
                    .list_project_component_uids(&p.uid)
                    .unwrap_or_default()
                    .len();
                if component_count > 0 {
                    out.push_str(&format!("- **Components:** {component_count}\n"));
                }
            }

            // External refs from config.
            if let Some(cp) = cfg_project
                && !cp.external_refs.is_empty()
            {
                let refs_str: Vec<String> = cp
                    .external_refs
                    .iter()
                    .map(|r| {
                        if let Some(ref_type) = &r.ref_type {
                            format!("{} ({})", r.label, ref_type)
                        } else {
                            r.label.clone()
                        }
                    })
                    .collect();
                out.push_str(&format!("- **External refs:** {}\n", refs_str.join(", ")));
            }

            // Recent activity: max(note.modified_at) from project notes.
            if let Some(p) = store_project {
                let note_uids = store.list_project_note_uids(&p.uid).unwrap_or_default();
                let recent: Option<String> = note_uids
                    .iter()
                    .filter_map(|uid| store.lookup_note(uid).ok())
                    .filter_map(|n| n.modified_at)
                    .max();
                if let Some(ts) = recent {
                    out.push_str(&format!("- **Recent activity:** {ts}\n"));
                }
            }

            out.push('\n');
        }
    }

    // Section 7: Knowledge vaults
    let vaults = store.list_vaults(None).unwrap_or_default();
    if !vaults.is_empty() {
        out.push_str("## Knowledge Vaults\n\n");
        for vault in &vaults {
            let notes = store.list_notes(Some(&vault.uid)).unwrap_or_default();
            out.push_str(&format!("### {} ({} notes)\n\n", vault.name, notes.len()));
            for note in notes.iter().take(20) {
                out.push_str(&format!("- {}\n", note.title));
            }
            if notes.len() > 20 {
                out.push_str(&format!("- ... and {} more\n", notes.len() - 20));
            }
            out.push('\n');
        }
    }

    // Section 8: Available tools. Rendered from the live MCP registry when
    // provided (the full tool set, grouped by category); otherwise a curated
    // fallback for callers without registry access.
    if !tool_docs.is_empty() {
        out.push_str("This codebase is indexed by NestWeaver.\n\n");
        render_dynamic_tool_tables(&mut out, tool_docs);
    } else {
        out.push_str("## NestWeaver Tools\n\n");
        out.push_str("This codebase is indexed by NestWeaver. Available MCP tools:\n\n");
        out.push_str("| Tool | Use when |\n");
        out.push_str("|------|----------|\n");
        out.push_str("| `brain_context` | Exploring unfamiliar code — seeds are symbol names, note titles or tags (use `code_context` for a file path) |\n");
        out.push_str("| `brain_search` | Finding symbols or notes by keyword |\n");
        out.push_str("| `note_get` | Reading a vault note's full content |\n");
        out.push_str("| `backlinks` | Finding what links TO a note |\n");
        out.push_str("| `brain_impact` | Checking blast radius before modifying a function |\n");
        out.push_str("| `cross_repo_contracts` | Finding cross-service symbol relationships |\n");
        out.push_str("| `brain_status` | Checking what's indexed |\n");
        out.push('\n');
    }

    out.push_str("## When to Use MCP vs CLI vs Grep\n\n");
    out.push_str("NestWeaver provides three retrieval channels. Choose by context:\n\n");
    out.push_str("| Question type | Best tool | Why |\n");
    out.push_str("|---|---|---|\n");
    out.push_str("| \"What's connected to X?\" | MCP `brain_context` | Ranked structural subgraph via PPR |\n");
    out.push_str("| \"Find symbol/note by name\" | MCP `brain_search` | BM25 over indexed text, returns both code + notes |\n");
    out.push_str("| \"What calls this function?\" | MCP `brain_impact` | Confidence-weighted reverse dependency walk |\n");
    out.push_str(
        "| \"What does this function call?\" | MCP `flow_trace` | Forward call-chain tree |\n",
    );
    out.push_str("| \"Read a symbol's source\" | MCP `read_symbols` | Returns just the symbol span, not the whole file |\n");
    out.push_str("| \"Read a note's content\" | MCP `note_get` | Full markdown body or specific sections |\n");
    out.push_str("| \"What links to this note?\" | MCP `backlinks` | Reverse wikilink graph |\n");
    out.push_str("| \"Get project context\" | MCP `project_context` | All notes + symbols for a named project |\n");
    out.push_str("| \"What will break if I change X?\" | MCP `blast_radius` | File-level change impact with risk scores |\n");
    out.push_str(
        "| \"Orient on unfamiliar topic\" | MCP `investigate` | One-call map with summaries |\n",
    );
    out.push_str("| Ask a QUESTION, not a name | MCP `investigate` | `nestweaver context` resolves a symbol name, UID, or repo-relative file path. `brain context` resolves a title, tag, symbol name, or UID, and does not expand file paths. A question goes to `investigate` |\n");
    out.push_str("| \"Find text by regex\" | MCP `regex_search` | Searches indexed text — NOT `grep`/`rg` |\n");
    out.push_str(
        "| \"Is the index stale?\" | MCP `stale_check` | Per-repo SHA-vs-HEAD **and** resolver generation |\n",
    );
    out.push_str("| Batch/scripted queries | CLI `nestweaver context --json`, `nestweaver search --json`, `nestweaver impact --json` | 40-60% fewer tokens (no schema overhead) |\n");
    out.push_str("| Subagent code exploration | CLI `nestweaver context <seed> --json` | CLI is cheaper for focused lookups |\n");
    out.push_str("| Read a note from a script/subagent | CLI `nestweaver note get <title\\|uid>` | Read-only CLI twin of MCP `note_get`; takes a title or a `note:` UID and exits 2 on a miss, so a script branches on the miss instead of parsing output |\n");
    out.push_str("| Diff a repo from a script/subagent | CLI `nestweaver brain diff <repo>` | Read-only CLI twin of MCP `brain_diff`; same 1-1000 `--limit` bound the tool schema declares. LOCAL REPOS ONLY — no remote fetch |\n");
    out.push_str("| Known-path file read | `Read` tool | Graph can't beat a direct file read |\n");
    out.push('\n');
    out.push_str("**Token economy:** MCP tools cost ~200-500 tokens per call in schema overhead. CLI via Bash costs ~50 tokens. For single targeted queries, the difference is noise. For 5+ queries in a session, CLI saves 1000+ tokens.\n\n");
    out.push_str("**Key rule:** Never use `grep`/`rg`/`find` on an indexed path when a NestWeaver tool exists for the question. Use `regex_search` instead of `rg`, `read_symbols` instead of `Read` for symbol spans, `brain_search` instead of `grep` for name lookups.\n\n");

    // Section 9: CLI + Web
    out.push_str("## Quick Start\n\n");
    out.push_str("```bash\n");
    out.push_str("# Re-index (incremental — only changed files)\n");
    out.push_str("nestweaver index --repo .\n\n");
    out.push_str("# Search for a symbol\n");
    out.push_str("nestweaver search <name>\n\n");
    out.push_str("# Get context for a function\n");
    out.push_str("nestweaver context <name>\n\n");
    out.push_str("# Launch the web UI\n");
    out.push_str("nestweaver ui\n");
    out.push_str("```\n\n");

    // Section 10: Web UI
    out.push_str("## Web UI\n\n");
    out.push_str(
        "NestWeaver includes an interactive graph visualization accessible from a browser.\n\n",
    );
    out.push_str("```bash\n");
    out.push_str("nestweaver ui --db ./nestweaver.lbug --port 8080\n");
    out.push_str("nestweaver ui --db ./nestweaver.lbug --port 8080 --watch  # live re-indexing\n");
    out.push_str("```\n\n");
    // nw-752: `?engine=wasm` loads the snapshot for the status bar. `wasmPpr`
    // has no callers, so this sentence must not claim local query execution.
    out.push_str("Open `http://localhost:8080` after starting. Append `?engine=wasm` to load a WebAssembly copy of the graph snapshot. The browser downloads a MessagePack snapshot and the status bar shows its node and edge counts. Queries, including PPR, run on the server.\n\n");
    out.push_str("**API endpoints** (served by the running UI process):\n\n");
    out.push_str("| Endpoint | Description |\n");
    out.push_str("|----------|-------------|\n");
    out.push_str(
        "| `GET /api/v1/version` | `{\"graph_generation\": N, \"pagerank_generation\": N}` |\n",
    );
    out.push_str("| `GET /api/v1/snapshot.msgpack` | MessagePack-encoded graph (`X-Graph-Generation` header) |\n");
    // `graph:updated` was listed here for a long time and is NOT emitted by
    // anything. It was wired to `CodeWatcher::on_change` once; that wiring is
    // gone, and the only `GraphEvent` construction
    // (`nestweaver-web/src/rank_events.rs`) always sets
    // `pagerank:recomputed`, with `full_refresh` emitted by
    // `routes/events.rs` on lag. An agent told to wait for `graph:updated`
    // to detect a re-index waits forever, which is worse than being told
    // nothing -- and because this generator regenerates the agent guide,
    // fixing the emitted markdown alone would have been undone on the next
    // `nestweaver setup`.
    out.push_str("| `GET /api/v1/events` | SSE stream: `pagerank:recomputed`, `full_refresh` |\n");
    out.push('\n');

    Ok(out)
}

/// Generate a SKILL.md conforming to the Agent Skills open standard.
///
/// Returns a skill document with YAML frontmatter (`name`, `description`)
/// and a markdown body that teaches an AI agent how to use NestWeaver
/// effectively: when to activate, which MCP tools to call, common
/// workflows, graph query patterns, and response interpretation.
///
/// The `description` field acts as a classifier prompt so the agent
/// activates this skill at the right time.
pub fn generate_skill(
    store: &GraphStore,
    config: Option<&InstanceConfig>,
) -> Result<String, anyhow::Error> {
    generate_skill_with_rules(store, config, None)
}

/// Like [`generate_skill`] but allows overriding the built-in hard rules.
pub fn generate_skill_with_rules(
    store: &GraphStore,
    config: Option<&InstanceConfig>,
    rules: Option<&[OwnedRule]>,
) -> Result<String, anyhow::Error> {
    generate_skill_with_tools(store, config, rules, &[])
}

/// Like [`generate_skill_with_rules`] but accepts dynamic tool metadata.
///
/// When `tool_docs` is non-empty the "Available MCP tools" section is generated
/// dynamically from the provided entries. When empty, falls back to the legacy
/// hardcoded tables for backward compatibility.
pub fn generate_skill_with_tools(
    store: &GraphStore,
    config: Option<&InstanceConfig>,
    rules: Option<&[OwnedRule]>,
    tool_docs: &[ToolDocEntry],
) -> Result<String, anyhow::Error> {
    let mut out = String::new();

    // ── YAML frontmatter ─────────────────────────────────────────────────
    out.push_str("---\n");
    out.push_str("name: nestweaver\n");
    out.push_str(&format!("rules_version: {}\n", guide_rules::RULES_VERSION));
    out.push_str("description: |\n");
    out.push_str(
        "  Use when exploring codebase structure, understanding dependencies, analyzing\n",
    );
    out.push_str(
        "  change impact, navigating architecture, or retrieving knowledge-vault notes.\n",
    );
    out.push_str("  Do NOT use for simple text search, file reading, or tasks unrelated to code\n");
    out.push_str("  structure and project knowledge.\n");
    out.push_str("---\n\n");

    // ── Hard rules (front-of-context, highest attention) ──────────────────
    out.push_str(&render_rules(rules));

    // ── Trigger logic ────────────────────────────────────────────────────
    out.push_str("## When to activate\n\n");
    out.push_str("Activate this skill when the task involves:\n\n");
    out.push_str("- Understanding how a function, module, or file fits into the codebase\n");
    out.push_str("- Checking what will break before modifying a symbol (blast radius)\n");
    out.push_str("- Tracing call chains or execution flow from an entry point\n");
    out.push_str("- Navigating cross-repository dependencies or shared contracts\n");
    out.push_str("- Retrieving project knowledge from Obsidian vaults or markdown notes\n");
    out.push_str("- Getting a structural overview of the architecture\n");
    out.push_str("- Assessing risk of a set of changed files before commit\n\n");

    out.push_str("Do NOT activate when:\n\n");
    out.push_str("- The user just wants to read a specific file (use normal file reading)\n");
    out.push_str("- The task is plain text search with no structural intent (use grep/ripgrep)\n");
    out.push_str("- The question is about runtime behavior, logs, or deployment\n\n");

    // ── Vocabulary ───────────────────────────────────────────────────────
    out.push_str("## Key concepts\n\n");
    out.push_str("- **Seeds**: Starting points for a graph walk. Can be symbol names, qualified names (`path::name`, `path::<module>`, `Class::method`), note titles, tag names (with or without `#`), or UIDs (`sym:`, `note:`, `head:`, `sec:`, `tag:`). Seeds are names, not questions: a natural-language question resolves to no seed (exit 2, `No seeds resolved`); use `investigate` for a question.\n");
    out.push_str("- **PPR (Personalized PageRank)**: The ranking algorithm. Walks the code+notes graph from seeds and scores every reachable node by structural proximity. Higher rank = closer relationship to the seeds.\n");
    out.push_str("- **Context**: A token-budgeted, PPR-ranked list of symbols, notes, and sections relevant to given seeds. The primary retrieval primitive.\n");
    out.push_str(
        "- **Brain**: The unified graph combining code symbols and markdown vault notes.\n",
    );
    out.push_str("- **Vault**: An indexed collection of markdown notes (e.g. an Obsidian vault). Notes are linked to code via wikilinks and tags.\n");
    out.push_str("- **Confidence**: A 0.0\u{2013}1.0 score on edges indicating how certain the resolver is about a relationship (e.g. an import or call). 1.0 = definite, <0.5 = heuristic guess.\n");
    out.push_str("- **Token budget**: Approximate output cap in tokens (chars / 4). Controls how much context is returned.\n\n");

    // ── MCP tools ────────────────────────────────────────────────────────
    if !tool_docs.is_empty() {
        render_dynamic_tool_tables(&mut out, tool_docs);
    } else {
        render_legacy_tool_tables(&mut out);
    }

    // ── Decision tree ────────────────────────────────────────────────────
    out.push_str("\n## What to Use When\n\n");
    out.push_str("| I want to... | Use this |\n");
    out.push_str("|---|---|\n");
    out.push_str("| Understand a topic or module | `brain_context` seeded with the name, filtered by repo |\n");
    out.push_str("| Find where something is defined | `brain_search` |\n");
    out.push_str("| Check impact before changing code | `brain_impact` or `blast_radius` |\n");
    out.push_str("| Trace execution from a function | `flow_trace` |\n");
    out.push_str("| Read a symbol's source code | `read_symbols` (not Read on the whole file) |\n");
    out.push_str("| Read a vault note | `note_get` |\n");
    out.push_str("| Explore unfamiliar code | `investigate` then `investigate_expand` |\n");
    out.push_str("| Find which tests to run | `affected_tests` |\n");
    out.push_str("| Check if the index is current | `stale_check` |\n");
    out.push_str("| Search by regex | `regex_search` (not grep) |\n");
    out.push_str("| See architectural hotspots | `hub_nodes` or `bridge_nodes` |\n");
    out.push_str("| Find module boundaries | `clusters` |\n\n");

    // ── Anti-patterns ────────────────────────────────────────────────────
    out.push_str("## What NOT to Do\n\n");
    out.push_str("- **Don't grep or find in indexed repos** — use `brain_search` or `regex_search` instead\n");
    out.push_str(
        "- **Don't read entire files** — use `read_symbols` for the specific symbol span\n",
    );
    out.push_str(
        "- **Don't skip the graph** — always query NestWeaver before reading source files\n",
    );
    out.push_str("- **Don't use broad seeds** — `brain_context \"auth\"` returns noise; use `brain_context \"AuthService.validate\"` instead\n");
    out.push_str("- **In subagents:** use the CLI (`nestweaver search --json`) not MCP — 40-60% fewer tokens. Two more MCP tools now have read-only CLI twins for exactly this: `note_get` → `nestweaver note get <title|uid>` (exits 2 on a miss, so a script branches instead of parsing), and `brain_diff` → `nestweaver brain diff <repo>` (same 1-1000 `--limit` bound the tool schema declares; local repos only, no remote fetch)\n\n");

    // ── Workflows ────────────────────────────────────────────────────────
    out.push_str("## Common workflows\n\n");

    out.push_str("### Understanding a function\n\n");
    out.push_str("1. `brain_context` with the function name as a seed. Review the ranked list of related symbols and notes.\n");
    out.push_str(
        "2. If you need the full call chain forward, use `flow_trace` on the same symbol.\n",
    );
    out.push_str("3. If you need to know what depends on it (callers), use `brain_impact`.\n\n");

    out.push_str("### Starting work on a task\n\n");
    out.push_str("1. `brain_context` seeded with the NAMES involved in the task — symbols, note titles or tags (e.g. `[\"LoginHandler\", \"SessionStore\"]`). This returns the most structurally relevant symbols and notes. Free-text keywords are not seeds: find the names with `brain_search` first, or send a question to `investigate`.\n");
    out.push_str("2. If a project exists for this area, use `project_context` instead for project-scoped results.\n");
    out.push_str("3. Drill into specific notes with `note_get` when `brain_context` surfaces a relevant title.\n\n");

    out.push_str("### Before modifying code\n\n");
    out.push_str(
        "1. `brain_impact` on the symbol you plan to change. Check the depth-grouped callers.\n",
    );
    out.push_str("2. `detect_changes` with the list of files you expect to modify. Review the risk assessment.\n");
    out.push_str("3. If cross-repo, also call `cross_repo_contracts` to see if other services share the symbol.\n\n");

    out.push_str("### Exploring architecture\n\n");
    out.push_str("1. `brain_guide` for the full architecture overview.\n");
    out.push_str("2. `clusters` to see functional communities of tightly-connected symbols.\n");
    out.push_str("3. `brain_context` seeded with module or type names for targeted exploration; add `path_prefix` to restrict it to a directory (a directory is not a seed).\n\n");

    out.push_str("### Working with vault notes\n\n");
    out.push_str("1. `brain_search` with keywords to find relevant notes.\n");
    out.push_str("2. `note_get` to read the full body of a matched note.\n");
    out.push_str("3. `backlinks` to discover what links to a specific note.\n");
    out.push_str("4. Use `since` or `recency_weight` parameters on `brain_context` to prioritize recent notes.\n\n");

    // ── Token efficiency ────────────────────────────────────────────────
    out.push_str("## Token efficiency\n\n");

    out.push_str("### Choosing the right retrieval tool\n\n");
    out.push_str("- **`brain_search`** for locating named symbols or notes by keyword — direct BM25/substring lookup, cheaper than a full PPR walk. Returns both notes and code symbols in one call (per-kind cap, not cross-kind), so you never need separate queries.\n");
    out.push_str("- **`brain_context`** for structural exploration — when you need to understand what's *connected* to something, not just find it by name.\n");
    out.push_str("- **`get_summary`** for token-efficient overviews of files or clusters — much cheaper than reading entire source files.\n");
    out.push_str("- **Name vs. question.** `nestweaver context` / `code_context` resolve a symbol name, UID, or repo-relative file path. `brain_context` / `nestweaver brain context` resolve a note title, tag, symbol name, or UID, and do not expand file paths. A natural-language question is not a name — send it to `investigate`.\n\n");

    out.push_str("### Progressive disclosure with investigate\n\n");
    out.push_str("Use the investigate chain to go from broad orientation to precise source without reading every file upfront:\n\n");
    out.push_str(
        "1. `investigate(\"topic\")` — returns a map with summaries and a few inline bodies\n",
    );
    out.push_str("2. `investigate_hydrate(bundle_id)` — fills remaining bodies (may truncate long sources)\n");
    out.push_str("3. For entries where `body_complete` is `false`: call `read_symbols(uid)` to get the full untruncated source\n\n");
    out.push_str("The `body_complete` field tells you whether an inlined body is the full source (`true` or absent) or was truncated at the per-body cap (`false`). Only call `read_symbols` when the truncated tail matters for your task — skip it otherwise to save tokens.\n\n");
    out.push_str("`investigate_expand` fetches the full untruncated body when the source can be re-read (`body_complete` true or absent). If a previously truncated body can't be re-fetched, `body_complete` can still be `false` — check it the same way as after hydrate.\n\n");

    out.push_str("### Other tips\n\n");
    out.push_str("- The `summary` field on investigate entries is the first non-empty line of the body (capped at 200 chars), not an LLM-generated summary. Use it for quick scanning, not for understanding content.\n");
    out.push_str("- Use `response_format: \"concise\"` on `brain_context` and `brain_search` when you only need titles and kinds (good for scanning many results).\n");
    out.push_str("- Filter `brain_context` with `kinds`, `repos`, `path_prefix`, or `tags` to narrow results before they consume your token budget (`brain_search` takes no filters).\n\n");

    // ── Query patterns ───────────────────────────────────────────────────
    out.push_str("## Graph query patterns\n\n");

    out.push_str("### Seeding context effectively\n\n");
    out.push_str(
        "- **Symbol name**: `seeds: [\"handleLogin\"]` — best for function-level exploration\n",
    );
    out.push_str("- **Multiple seeds**: `seeds: [\"LoginHandler\", \"SessionStore\", \"issue_token\"]` — broader topic exploration; PPR walks from all seeds simultaneously. Every seed is still a name: a bare topic word such as `auth` resolves to nothing or to noise\n");
    out.push_str("- **File path**: seed `code_context` or `nestweaver context` with a repo-relative path such as `src/auth/handler.rs`. `brain_context` does not expand file paths.\n");
    out.push_str("- **Note title**: `seeds: [\"Architecture Decision Records\"]` — anchor on vault knowledge\n");
    out.push_str("- **Tag**: `seeds: [\"#deprecated\"]` — all nodes with that tag\n");
    out.push_str("- **UID**: `seeds: [\"sym:abc123\"]` — precise node targeting when you have a UID from a previous call\n\n");

    out.push_str("### Filtering results\n\n");
    out.push_str("- `kinds: [\"Symbol\"]` — code only, no notes\n");
    out.push_str("- `kinds: [\"Note\", \"Section\"]` — notes only, no code\n");
    out.push_str("- `repos: [\"backend\"]` — restrict to one repo\n");
    out.push_str("- `path_prefix: \"src/auth/\"` — restrict to a directory\n");
    out.push_str(
        "- `tags: [\"api\"]` / `exclude_tags: [\"draft\"]` — tag-based filtering on notes\n\n",
    );

    out.push_str("### Tuning retrieval\n\n");
    out.push_str("- Increase `token_budget` (default 2000) for broader context\n");
    out.push_str("- Adjust `weight_ppr` / `weight_bm25` / `weight_semantic` to balance structural, textual and semantic relevance (defaults: 0.40 / 0.25 / 0.35, set by `[embedding]` in the instance config; the semantic leg is skipped until `nestweaver embed` has run)\n");
    out.push_str("- Set `recency_weight: 0.7` to boost recently-modified notes\n");
    out.push_str("- Use `since: \"2026-01-01T00:00:00Z\"` to filter out old notes\n\n");

    // ── Interpreting results ─────────────────────────────────────────────
    out.push_str("## Interpreting results\n\n");

    out.push_str("### PPR rankings in brain_context\n\n");
    out.push_str("Results are ordered by PPR score (highest first). The score reflects structural proximity to your seeds in the code+notes graph:\n\n");
    out.push_str("- **Top results** (highest PPR): Directly connected to your seeds — immediate callers, callees, or same-file symbols\n");
    out.push_str("- **Mid-range results**: Two or three hops away — used by the same module or referenced in related notes\n");
    out.push_str("- **Tail results**: Distant but still reachable — broader context that may or may not be relevant\n\n");

    out.push_str("### Confidence scores\n\n");
    out.push_str("Edges carry a confidence value from 0.0 to 1.0:\n\n");
    out.push_str("- **1.0**: Definite relationship (e.g. explicit import, direct function call parsed from AST)\n");
    out.push_str("- **0.7\u{2013}0.9**: High confidence (e.g. resolved cross-file reference with matching signature)\n");
    out.push_str("- **0.3\u{2013}0.6**: Heuristic match (e.g. name-based resolution without full type information)\n");
    out.push_str("- **<0.3**: Speculative (e.g. substring match on symbol names across repos)\n\n");

    out.push_str("### Impact depth groups\n\n");
    out.push_str("In `brain_impact` results, symbols are grouped by depth:\n\n");
    out.push_str("- **Depth 1**: Direct callers/dependents — these will definitely be affected\n");
    out.push_str("- **Depth 2**: Callers of callers — likely affected, review recommended\n");
    out.push_str("- **Depth 3+**: Transitive dependents — possibly affected, check if the change propagates\n\n");

    out.push_str("### investigate ordering under `project:<slug>` scope\n\n");
    out.push_str("Ordering changes under `project:<slug>` scope ONLY, because that scope seeds every project member unconditionally — a query naming one specific member symbol would otherwise lose to a flood of stronger-scoring member notes and never appear at all.\n\n");
    out.push_str("- `matched_query: \"exact\"` — the query text (or one of its tokens) is a case-sensitive full match on the symbol's name. These are PINNED first, at most 5, ahead of everything else regardless of fused score.\n");
    out.push_str("- `matched_query: \"partial\"` — a substring match. NOT pinned: it gets a 5x fused-score boost and keeps whatever ranked position that earns it.\n");
    out.push_str("- `matched_query` is absent entirely outside `project:` scope (`vault`, `repo:<name>`, `all`), and absent under `project:` scope too when neither exact nor partial applies — which is most entries.\n\n");
    out.push_str("**Exact pins survive the token-budget cut.** The first map entry is always admitted; additional `matched_query: \"exact\"` pins are kept even after the budget is spent. Other entries still drop. Exact names are looked up directly, so a path-deboosted test/mirror file is still pinned; remaining misses are true name collisions beyond the resolver's cap of 5 exact matches.\n\n");

    out.push_str("### Ranked reads during an index publication\n\n");
    out.push_str("A ranked read no longer fails closed during a `brain watcher batch` publication — it SUCCEEDS and discloses the open window on the response: `publication_in_progress: true`, `marker_age_s`, `in_flight_note_paths` (capped at 20) and `in_flight_note_paths_truncated`. Treat those results as answered against a graph that is still being written to: the named notes are mid-publication.\n\n");
    out.push_str("Two cases still fail closed rather than disclosing: a full `index` publication, and a WEDGED watcher marker (which needs human recovery — there is no MCP tool for it). `brain_status` is excluded from the disclosure keys because it already carries its own `index_publication` object.\n\n");
    out.push_str("**Known gap:** the disclosure reaches every MCP route, but CLI `--json` verbs that reshape the response into a typed struct before printing (e.g. `nestweaver hubs --json`) drop these keys silently. If you need the disclosure, call the MCP tool rather than the reshaping CLI verb.\n\n");

    out.push_str("### brain_status: embedding seed progress\n\n");
    out.push_str("Inside `embedding_status`, seven keys describe an in-flight (or most recently attempted) model-artifact download: `seed_active`, `seed_bytes_done`, `seed_bytes_total`, `seed_origin`, `seed_attempt`, `seed_max_attempts`, `seed_next_retry_at`. While one is in flight, `state` reads `\"seeding\"` — a new state that takes precedence over `ready`/`embedding`, and semantic retrieval genuinely is unavailable for that window.\n\n");
    out.push_str("`seed_bytes_total` is a growing LOWER BOUND, not a fixed target: the artifact set is resolved file by file, so the total climbs as each new file starts. `0` means \"not yet known\", not \"nothing to download\". A percentage derived from these two numbers can therefore go DOWN — do not report it as progress toward a known end. Prefer the boolean `seed_active`, and read `seed_next_retry_at` (nonzero with `seed_active: false`) to tell \"retry scheduled\" from \"gave up\".\n\n");

    // ── Indexed codebase ─────────────────────────────────────────────────
    out.push_str("## Indexed codebase\n\n");

    let repos = store.list_repos(None).unwrap_or_default();
    if repos.is_empty() {
        out.push_str("No repositories indexed yet.\n\n");
    } else {
        for repo in &repos {
            let sha_short = if repo.indexed_sha.len() >= 8 {
                &repo.indexed_sha[..8]
            } else {
                &repo.indexed_sha
            };
            out.push_str(&format!("- `{}` (sha: {})\n", repo.url, sha_short));
        }
        out.push('\n');
    }

    // Vaults
    let vaults = store.list_vaults(None).unwrap_or_default();
    if !vaults.is_empty() {
        out.push_str("### Vaults\n\n");
        for vault in &vaults {
            let notes = store.list_notes(Some(&vault.uid)).unwrap_or_default();
            out.push_str(&format!("- **{}** ({} notes)\n", vault.name, notes.len()));
        }
        out.push('\n');
    }

    // Projects
    let projects = store.list_projects().unwrap_or_default();
    let empty_projects: Vec<crate::config::ProjectConfig> = Vec::new();
    let config_projects: &[crate::config::ProjectConfig] = config
        .map(|c| c.projects.as_slice())
        .unwrap_or(&empty_projects);
    let mut all_project_names: Vec<String> = projects.iter().map(|p| p.name.clone()).collect();
    for cp in config_projects {
        if !all_project_names
            .iter()
            .any(|n| n.eq_ignore_ascii_case(&cp.name))
        {
            all_project_names.push(cp.name.clone());
        }
    }
    if !all_project_names.is_empty() {
        out.push_str("### Projects\n\n");
        for name in &all_project_names {
            out.push_str(&format!("- {name}\n"));
        }
        out.push('\n');
    }

    // Condensed repo map
    if let Ok(map) = crate::query::generate_repo_map(store, 1000) {
        out.push_str("### Architecture map\n\n");
        out.push_str("```\n");
        out.push_str(&map);
        out.push_str("\n```\n");
    }

    Ok(out)
}

// ── Tool table rendering helpers ─────────────────────────────────────────────

/// Render MCP tool tables dynamically from `ToolDocEntry` metadata.
fn render_dynamic_tool_tables(out: &mut String, tool_docs: &[ToolDocEntry]) {
    out.push_str("## Available MCP tools\n\n");

    // Group tools by category, preserving a stable order.
    let category_order = [
        "Core retrieval",
        "Analysis",
        "Investigation",
        "Code search",
        "Status & maintenance",
        "Extensions",
        "Vault health",
        "Memory",
    ];
    let mut by_category: std::collections::BTreeMap<String, Vec<&ToolDocEntry>> =
        std::collections::BTreeMap::new();
    for doc in tool_docs {
        by_category
            .entry(doc.category.clone())
            .or_default()
            .push(doc);
    }

    for category in &category_order {
        if let Some(tools) = by_category.get(*category) {
            out.push_str(&format!("### {category}\n\n"));
            out.push_str("| Tool | Purpose | Key parameters |\n");
            out.push_str("|------|---------|----------------|\n");
            for tool in tools {
                let params = if tool.key_params.is_empty() {
                    "\u{2014}".to_string()
                } else {
                    tool.key_params.join(", ")
                };
                // ~120 chars for table readability, cut on a word boundary.
                let purpose_short = short_purpose(&tool.purpose, 120);
                out.push_str(&format!(
                    "| `{}` | {} | {} |\n",
                    tool.name, purpose_short, params
                ));
            }
            out.push('\n');
        }
    }
}

/// A tool purpose shortened to at most `max_chars` characters for a table
/// cell. QA #11: a hard character cut published fragments such as "Retur"
/// into every generated guide. A purpose that fits is returned whole; one
/// whose first sentence fits is cut there; otherwise the cut falls on the
/// last word boundary and is marked with an ellipsis.
fn short_purpose(purpose: &str, max_chars: usize) -> String {
    let purpose = purpose.trim();
    if purpose.chars().count() <= max_chars {
        return purpose.to_string();
    }
    let window: String = purpose.chars().take(max_chars).collect();
    if let Some(end) = window.find(". ") {
        return window[..=end].to_string();
    }
    let cut = window
        .rfind(char::is_whitespace)
        .map_or(window.as_str(), |space| &window[..space]);
    format!("{}\u{2026}", cut.trim_end_matches([',', ';', ':', ' ']))
}

/// Render the legacy hardcoded tool tables (used when no dynamic metadata is available).
fn render_legacy_tool_tables(out: &mut String) {
    out.push_str("## Available MCP tools\n\n");

    out.push_str("### Core retrieval\n\n");
    out.push_str("| Tool | Purpose | Key parameters |\n");
    out.push_str("|------|---------|----------------|\n");
    out.push_str("| `brain_context` | PPR-ranked context from seeds. **Call this first** for any structural question. | `seeds` (required), `token_budget`, `kinds`, `repos`, `vaults`, `tags`, `since`, `recency_weight` |\n");
    out.push_str("| `brain_search` | BM25 full-text search across notes, headings, sections, and tags. Use for keyword lookup. | `query`, `limit` |\n");
    out.push_str("| `project_context` | PPR-ranked context scoped to a named project and its components. | `project`, `token_budget`, `kinds`, `include_components` |\n");
    out.push_str("| `note_get` | Full markdown body of a specific note, with frontmatter and outline. | `uid` or `title`, `sections`, `include_body` |\n");
    out.push_str(
        "| `backlinks` | All notes that wikilink TO a target note. | `uid` or `title` |\n\n",
    );

    out.push_str("### Analysis\n\n");
    out.push_str("| Tool | Purpose | Key parameters |\n");
    out.push_str("|------|---------|----------------|\n");
    out.push_str("| `brain_impact` | Blast radius: all symbols that call/import/extend the target, grouped by depth. | `symbol`, `depth`, `limit` |\n");
    out.push_str("| `flow_trace` | Forward call chain from a symbol (what it calls, transitively). | `symbol`, `depth` |\n");
    out.push_str("| `detect_changes` | Risk assessment for a list of changed files. Maps files to affected flows. | `files` |\n");
    out.push_str("| `cross_repo_contracts` | Symbols shared across repositories with confidence scores. | `symbol`, `limit` |\n");
    out.push_str(
        "| `clusters` | Functional communities detected by Louvain-style local moving. | `min_size`, `repo` |\n\n",
    );

    out.push_str("### Status and maintenance\n\n");
    out.push_str("| Tool | Purpose |\n");
    out.push_str("|------|---------|\n");
    out.push_str(
        "| `brain_status` | Counts of vaults, notes, symbols, repos. Call to verify indexing. \
         On a daemon it also reports embedding state (including `pass_*` progress for an \
         in-flight embedding pass) and write-lock liveness (`write_queue_depth`, \
         `write_holder`), which is how you tell \"stuck\" apart from \"still working\". |\n",
    );
    out.push_str(
        "| `stale_check` | Compare indexed SHA to current git HEAD, and check whether the edges were built by the current resolver generation (`status: \"outdated_resolver\"`). Shows if re-indexing is needed — re-index with `--force`, which is required for the generation case. |\n",
    );
    out.push_str("| `brain_diff` | Files and symbols changed since a given SHA. Useful before code review. |\n");
    out.push_str(
        "| `brain_guide` | Auto-generated architecture overview of the indexed codebase. |\n",
    );
    out.push_str(
        "| `brain_add_source` | Index a new repo or vault at runtime. Pass an absolute path. |\n\n",
    );

    out.push_str("### Extensions\n\n");
    out.push_str("| Tool | Purpose |\n");
    out.push_str("|------|---------|\n");
    out.push_str("| `set_extension` | Attach custom metadata (e.g. `team_owner`, `deprecated`) to any node. |\n");
    out.push_str(
        "| `query_extensions` | Find nodes with a specific extension property value. |\n\n",
    );
}

/// One rendered Architecture bullet for a hub summary. Uses the structured
/// `file_path` when present; older sidecar entries without one fall back to
/// the bare name.
fn hub_summary_line(s: &crate::summaries::Summary) -> String {
    match &s.file_path {
        Some(fp) => format!("- `{}` — {}", fp, s.target_name),
        None => format!("- {}", s.target_name),
    }
}

/// The Architecture hub bullets for the agent guide, served from the
/// generation-gated summary sidecar when it is warm (avoiding the live hub
/// scan), otherwise computed live and written back (best-effort) to warm the
/// cache for the next caller. Returns an empty list when nothing is indexed.
fn architecture_hub_lines(store: &GraphStore) -> Vec<String> {
    use crate::summaries::{
        SummaryLevel, generate_hub_summaries_bounded, load_summaries, merge_and_save_summaries,
    };

    // Warm cache: generation gating in `load_summaries` guarantees these are
    // never stale relative to the graph.
    if let Some(db) = store.db_path()
        && let Ok(Some(cached)) = load_summaries(db, store.graph_generation())
    {
        let lines: Vec<String> = cached
            .iter()
            .filter(|s| s.level == SummaryLevel::Hub)
            .take(10)
            .map(hub_summary_line)
            .collect();
        if !lines.is_empty() {
            return lines;
        }
    }

    // Cold cache (missing sidecar, stale generation, or no hub entries):
    // compute live, then best-effort warm the sidecar for subsequent callers
    // (merging with entries at other levels, mirroring `get_summary`).
    //
    // nw-361: the BOUNDED generator, not `generate_summaries`. Identical
    // output — `generate_summaries(Hub)` delegates to it — but it returns the
    // candidate population, and this is a WRITER of the sidecar `get_summary`
    // reads back. A writer that persists a capped set without recording what
    // it dropped reintroduces exactly the defect one warm read later.
    match generate_hub_summaries_bounded(store) {
        Ok(bounded) if !bounded.summaries.is_empty() => {
            let hub_summaries = bounded.summaries;
            if let Some(db) = store.db_path() {
                merge_and_save_summaries(
                    db,
                    store.graph_generation(),
                    SummaryLevel::Hub,
                    &hub_summaries,
                    bounded.matched_total.saturating_sub(hub_summaries.len()),
                );
            }
            hub_summaries
                .iter()
                .take(10)
                .map(hub_summary_line)
                .collect()
        }
        _ => Vec::new(),
    }
}

/// Generate CLAUDE.md content from the indexed graph.
///
/// Returns a markdown string suitable for writing to `CLAUDE.md` at the
/// workspace root so Claude Code picks it up automatically at session start.
pub fn generate_claude_md(
    store: &GraphStore,
    config: Option<&InstanceConfig>,
) -> Result<String, anyhow::Error> {
    generate_claude_md_with_rules(store, config, None)
}

/// Like [`generate_claude_md`] but allows overriding the built-in hard rules.
pub fn generate_claude_md_with_rules(
    store: &GraphStore,
    config: Option<&InstanceConfig>,
    rules: Option<&[OwnedRule]>,
) -> Result<String, anyhow::Error> {
    let _ = config; // reserved for future use (feature bundles, declared links)

    let mut out = String::new();

    out.push_str("# Project Instructions\n\n");

    // ── Hard rules (front-of-context, highest attention) ──────────────────
    out.push_str(&render_rules(rules));

    // ── Architecture section: top hub nodes by centrality ─────────────────
    // Served from the generation-gated summary cache when warm; live scan
    // (which also warms the cache) otherwise.
    out.push_str("## Architecture\n\n");
    let hub_lines = architecture_hub_lines(store);
    if hub_lines.is_empty() {
        out.push_str("No symbols indexed yet.\n\n");
    } else {
        out.push_str("Key modules (by centrality):\n\n");
        for line in &hub_lines {
            out.push_str(line);
            out.push('\n');
        }
        out.push('\n');
    }

    // ── Code Intelligence section ─────────────────────────────────────────
    out.push_str("## Code Intelligence\n\n");
    out.push_str("This project is indexed by NestWeaver. Use these MCP tools:\n\n");
    out.push_str("- `brain_context` — PPR-ranked structural context from symbol seeds\n");
    out.push_str("- `brain_impact` — blast radius before modifying code\n");
    out.push_str("- `brain_search` — full-text search across code and notes\n");
    out.push_str("- `blast_radius` — assess a set of CHANGED FILES, with a trust contract\n");
    out.push_str("- `flow_trace` — trace forward execution flow from a symbol\n");
    out.push_str("- `project_context` — project-scoped notes and symbols\n");
    out.push_str("- `detect_changes` — assess risk after changes\n");

    // These tools report how much they actually established. An agent that
    // ignores those fields will present a partial or unanchored answer as a
    // complete one, which is the failure mode the fields exist to prevent —
    // so the guide has to say so explicitly rather than assume it is read.
    out.push_str("\n### Read the trust fields before trusting a result\n\n");
    out.push_str(
        "- `status` / `gate_state` — these are two different axes (nw-467). A run \
         that stopped at its configured traversal budget is `partial` but still \
         gates `ok`: it is BOUNDED, not broken, and at the default depth that is \
         the normal state. A run that is stale, errored, refused or cancelled is \
         `degraded-unknown` — that one is not a clean result and must not be \
         reported as one. Gate on `gate_state`; read `status` alongside \
         `coverage.traversal_truncated` to know how much was explored.\n",
    );
    out.push_str(
        "- `truncated` (with `truncated_by_depth` / `truncated_by_threshold`) — an \
         empty or short result may be a budget limit, not an absence. `total` is \
         `null` when genuinely unknown; it is not zero.\n",
    );
    out.push_str(
        "- `truncated_by` (on `project_context`) — `token_budget` means your \
         `token_budget` cut rows (raise it); `output_cap` means the transport's byte cap cut \
         rows after that on a non-federated response (narrow the scope instead; a \
         federated, merged response still reports `token_budget`). `more_available` \
         counts every undelivered row; `tokens_used` is an estimate of roughly one \
         token per four bytes, recomputed from the delivered payload only after a \
         byte cut.\n",
    );
    out.push_str(
        "- `semantic_applied` / `degraded_components` — retrieval that fell back to \
         lexical ranking orders results differently. Say so rather than implying \
         relevance you did not get. `degraded_components` has exactly one value \
         today, `\"semantic\"`; treat any other string as a newer server, not as \
         something you can interpret. `brain_search` is keyword/BM25-only, so it \
         always reports `semantic_applied: false` with an empty \
         `degraded_components` — that is not a degradation, and the fields are \
         emitted rather than omitted so their absence is never mistaken for an \
         older server. On `brain_context` / `project_context` / `investigate`, \
         where a semantic leg genuinely exists, `semantic_applied: false` DOES \
         mean lexical-only ranking. `investigate` omits `degraded_components` \
         when empty; the other two always emit it.\n",
    );
    out.push_str(
        "- `publication_in_progress` — a ranked read now SUCCEEDS during a `brain \
         watcher batch` publication instead of failing closed, and says so with \
         `marker_age_s`, `in_flight_note_paths` (max 20) and \
         `in_flight_note_paths_truncated`. The answer came from a graph still \
         being written to; the named notes are mid-publication. A full `index` \
         publication still fails closed, and a WEDGED marker still blocks and \
         needs human recovery. Known gap: CLI `--json` verbs that reshape the \
         response into a typed struct (e.g. `nestweaver hubs --json`) drop these \
         keys — call the MCP tool if you need the disclosure.\n",
    );
    out.push_str(
        "- `notifications` / `note` — read them. A caveat like `cochange-no-coverage` \
         means an empty list is unmined history, not evidence of no coupling.\n",
    );

    Ok(out)
}

/// Generate a Cursor rule file with MDC frontmatter.
///
/// Returns content suitable for writing to `.cursor/rules/nestweaver.mdc`.
pub fn generate_cursor_rule(
    store: &GraphStore,
    config: Option<&InstanceConfig>,
) -> Result<String, anyhow::Error> {
    generate_cursor_rule_with_rules(store, config, None)
}

/// Like [`generate_cursor_rule`] but allows overriding the built-in hard rules.
pub fn generate_cursor_rule_with_rules(
    store: &GraphStore,
    config: Option<&InstanceConfig>,
    rules: Option<&[OwnedRule]>,
) -> Result<String, anyhow::Error> {
    let _ = (store, config); // no dynamic content needed for the base rule

    let mut out = String::new();

    out.push_str("---\n");
    out.push_str("description: Use NestWeaver for structural codebase understanding and blast radius analysis\n");
    out.push_str("globs:\n");
    out.push_str("alwaysApply: true\n");
    out.push_str(&format!("rules_version: {}\n", guide_rules::RULES_VERSION));
    out.push_str("---\n\n");

    out.push_str(&render_rules(rules));

    out.push_str("When exploring unfamiliar code, use the `brain_context` MCP tool with relevant symbol names as seeds to get PPR-ranked structural context.\n\n");
    out.push_str("Before modifying functions with many callers, use `brain_impact` to check blast radius.\n\n");
    out.push_str("For architecture questions, use `brain_guide` to get the auto-generated codebase intelligence guide.\n\n");
    out.push_str("When working on a named project, use `project_context` to get project-scoped notes and symbols.\n\n");
    out.push_str("After making changes, use `detect_changes` to assess risk.\n");

    Ok(out)
}

/// Generate an AGENTS.md file for Codex with a Codex-specific header.
///
/// Returns the same content as `generate_guide` but prefixed with a
/// Codex-oriented header explaining the file's purpose.
pub fn generate_agents_md(
    store: &GraphStore,
    config: Option<&InstanceConfig>,
) -> Result<String, anyhow::Error> {
    generate_agents_md_with_rules(store, config, None, None)
}

/// Like [`generate_agents_md`] but allows overriding the built-in hard rules
/// and the tool count in the header.
///
/// When `tool_count` is `None`, defaults to the current MCP registry size.
pub fn generate_agents_md_with_rules(
    store: &GraphStore,
    config: Option<&InstanceConfig>,
    rules: Option<&[OwnedRule]>,
    tool_count: Option<usize>,
) -> Result<String, anyhow::Error> {
    let mut out = String::new();

    const DEFAULT_MCP_TOOL_COUNT: usize = 40;
    let count = tool_count.unwrap_or(DEFAULT_MCP_TOOL_COUNT);
    out.push_str("# AGENTS.md — Codebase Intelligence Guide\n\n");
    out.push_str("> Auto-generated by NestWeaver. This file helps AI agents understand the codebase structure.\n");
    out.push_str(&format!("> NestWeaver provides {count} MCP tools for code intelligence. Run `nestweaver mcp` to start the server.\n\n"));

    let guide = generate_guide_with_rules(store, config, rules)?;
    out.push_str(&guide);

    Ok(out)
}

#[cfg(test)]
mod tests {
    #[test]
    fn short_purpose_never_cuts_mid_word() {
        use super::short_purpose;
        assert_eq!(short_purpose("Short one.", 120), "Short one.");
        let long = "Find notes and symbols by keyword. Returns ranked rows with UIDs for every follow-up call an agent may want to make later on.";
        assert_eq!(
            short_purpose(long, 60),
            "Find notes and symbols by keyword."
        );
        let no_sentence = "Trace reverse dependencies of a symbol to understand what might break if it changes and Returns confidence";
        assert_eq!(
            short_purpose(no_sentence, 100),
            "Trace reverse dependencies of a symbol to understand what might break if it changes and Returns\u{2026}"
        );
        // A cut inside the word keeps the whole word out rather than "Retur".
        assert_eq!(
            short_purpose(no_sentence, 92),
            "Trace reverse dependencies of a symbol to understand what might break if it changes and\u{2026}"
        );
    }

    use super::*;

    const SECRET_CONFIG: &str = r#"
instance_id = "proj-test"

[snapshot_storage]
backend = "local"
path = "/tmp/s"

[workspace]
backend = "local"
path = "/tmp/w"

[inference]
endpoint = "http://localhost:11434"
embedding_model = "nomic-embed-text"
summary_model = "none"

[git]
credential_method = "gh"

[[upstream]]
url = "https://upstream.example"
token = "SECRET-UPSTREAM-TOKEN"

[[links]]
from = "app"
to = "svc"
type = "http-api"
description = "app calls svc"
endpoints = ["/secret-endpoint"]

[[features]]
name = "billing"
description = "billing bundle"
repos = ["app"]
entry_points = ["charge"]

[[projects]]
name = "Proj"
description = "a project"
aliases = ["P"]
vault_folder = "Workspaces/Proj"
repos = ["app"]
external_refs = [{ label = "Board", url = "https://secret.example/board", ref_type = "tracker" }]
"#;

    /// nw-690 review (B1): the projection renders the same guide as the full
    /// config, and carries none of the fields the renderer does not print.
    #[test]
    fn guide_projection_renders_like_the_full_config_and_carries_no_secrets() {
        let config = InstanceConfig::from_toml_str(SECRET_CONFIG).unwrap();
        let projection = GuideConfigProjection::from_config(&config);
        let wire = serde_json::to_string(&projection).unwrap();
        for secret in [
            "SECRET-UPSTREAM-TOKEN",
            "upstream.example",
            "secret-endpoint",
            "secret.example",
        ] {
            assert!(!wire.contains(secret), "{secret} leaked: {wire}");
        }
        let store = GraphStore::in_memory().unwrap();
        let rendered = projection.to_render_config().unwrap();
        let full = generate_guide_with_tools(&store, Some(&config), None, &[]).unwrap();
        let via = generate_guide_with_tools(&store, Some(&rendered), None, &[]).unwrap();
        assert_eq!(full, via);
        assert!(full.contains("app calls svc") && full.contains("Board (tracker)"));
        let round: GuideConfigProjection = serde_json::from_str(&wire).unwrap();
        assert_eq!(round, projection);
    }

    /// A dirty index publication fails `generate_repo_map` closed (the
    /// ranking.rs module contract): the guide must say the map is temporarily
    /// unavailable, not claim "No symbols indexed yet." — an affirmative
    /// false statement about the graph.
    #[test]
    fn guide_repo_map_reports_unavailable_during_dirty_publication() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("test.lbug");
        let store = nestweaver_store::GraphStore::open_or_create(&db_path).unwrap();
        std::fs::write(format!("{}.index-dirty", db_path.display()), b"dirty").unwrap();

        let guide = generate_guide(&store, None).unwrap();

        assert!(
            guide.contains("Repo map temporarily unavailable"),
            "the dirty window must read as transient, not empty: {guide}"
        );
        assert!(
            !guide.contains("No symbols indexed yet."),
            "a dirty window must not claim the graph is empty: {guide}"
        );
        // nw-475 (Task 5.2): point the reader at the concrete `brain_status`
        // fields that disclose this same marker (`index_publication.dirty` /
        // `marker_age_s`, tools.rs `brain_status_json`), not just at the
        // vague fact that status exists.
        assert!(
            guide.contains("index_publication.dirty"),
            "must name the concrete status field to check: {guide}"
        );
        assert!(
            guide.contains("marker_age_s"),
            "must name the concrete status field to check: {guide}"
        );
    }

    #[test]
    fn generate_guide_produces_valid_markdown() {
        let store = nestweaver_store::GraphStore::in_memory().unwrap();
        let guide = generate_guide(&store, None).unwrap();
        assert!(guide.contains("# Codebase Intelligence Guide"));
        assert!(guide.contains("## NestWeaver Tools"));
        assert!(guide.contains("brain_context"));
    }

    #[test]
    fn guide_and_skill_render_dynamic_tool_registry_when_provided() {
        // Regression guard: the tools section must come from the live registry
        // passed by callers (CLI, daemon brain_guide), never a hand-curated
        // subset. A probe tool that only exists here proves the dynamic path.
        let store = nestweaver_store::GraphStore::in_memory().unwrap();
        let tools = vec![ToolDocEntry {
            name: "zzz_probe_tool".to_string(),
            category: "Core retrieval".to_string(),
            purpose: "A probe tool that only exists in this test.".to_string(),
            key_params: vec!["seeds".to_string()],
        }];

        // With dynamic tool docs: categorized "Available MCP tools" table that
        // includes the probe tool; the curated legacy heading is dropped.
        let guide = generate_guide_with_tools(&store, None, None, &tools).unwrap();
        assert!(guide.contains("## Available MCP tools"));
        assert!(guide.contains("zzz_probe_tool"));
        assert!(!guide.contains("## NestWeaver Tools"));

        let skill = generate_skill_with_tools(&store, None, None, &tools).unwrap();
        assert!(skill.contains("## Available MCP tools"));
        assert!(skill.contains("zzz_probe_tool"));

        // With no tool docs: both fall back to the curated legacy tables.
        let guide_legacy = generate_guide_with_tools(&store, None, None, &[]).unwrap();
        assert!(guide_legacy.contains("## NestWeaver Tools"));
        assert!(!guide_legacy.contains("zzz_probe_tool"));
    }

    #[test]
    fn generate_skill_produces_yaml_frontmatter() {
        let store = nestweaver_store::GraphStore::in_memory().unwrap();
        let skill = generate_skill(&store, None).unwrap();
        assert!(skill.starts_with("---\n"));
        assert!(skill.contains("name: nestweaver"));
        assert!(skill.contains("description: |"));
        assert!(skill.contains("Do NOT use for simple text search"));
        assert!(skill.contains("brain_context"));
    }

    /// The SKILL.md stated weight defaults of 0.7 / 0.3 (the real compiled
    /// defaults are 0.40 / 0.25 / 0.35) and seeded `brain_context` with free
    /// text, contradicting its own rule that seeds are names.
    #[test]
    fn generate_skill_states_real_weights_and_name_seeds() {
        let store = nestweaver_store::GraphStore::in_memory().unwrap();
        let skill = generate_skill(&store, None).unwrap();
        let defaults = crate::query::HybridSearchConfig::default();
        let stated = format!(
            "{:.2} / {:.2} / {:.2}",
            defaults.weight_ppr, defaults.weight_bm25, defaults.weight_semantic
        );
        assert!(skill.contains(&stated), "SKILL.md must state {stated}");
        assert!(!skill.contains("0.7 / 0.3"));
        for free_text in [
            "[\"auth\", \"session\", \"token\"]",
            "[\"authentication\", \"login\"]",
            "directory prefixes)",
            "seeds from symbols, files,",
        ] {
            assert!(!skill.contains(free_text), "{free_text}");
        }
    }

    #[test]
    fn generate_skill_contains_required_sections() {
        let store = nestweaver_store::GraphStore::in_memory().unwrap();
        let skill = generate_skill(&store, None).unwrap();
        // Trigger logic
        assert!(skill.contains("## When to activate"));
        assert!(skill.contains("Do NOT activate when"));
        // Vocabulary
        assert!(skill.contains("## Key concepts"));
        assert!(skill.contains("Seeds"));
        assert!(skill.contains("PPR (Personalized PageRank)"));
        assert!(skill.contains("Confidence"));
        // Tools table
        assert!(skill.contains("## Available MCP tools"));
        assert!(skill.contains("brain_impact"));
        assert!(skill.contains("flow_trace"));
        assert!(skill.contains("detect_changes"));
        assert!(skill.contains("stale_check"));
        assert!(skill.contains("set_extension"));
        assert!(skill.contains("query_extensions"));
        // Workflows
        assert!(skill.contains("## Common workflows"));
        assert!(skill.contains("### Understanding a function"));
        assert!(skill.contains("### Before modifying code"));
        // Query patterns
        assert!(skill.contains("## Graph query patterns"));
        assert!(skill.contains("### Seeding context effectively"));
        // Interpreting results
        assert!(skill.contains("## Interpreting results"));
        assert!(skill.contains("### Confidence scores"));
        assert!(skill.contains("### Impact depth groups"));
    }

    #[test]
    fn generate_cursor_rule_produces_mdc_frontmatter() {
        let store = nestweaver_store::GraphStore::in_memory().unwrap();
        let rule = generate_cursor_rule(&store, None).unwrap();
        assert!(rule.starts_with("---\n"));
        assert!(rule.contains("alwaysApply: true"));
        assert!(rule.contains("brain_context"));
    }

    #[test]
    fn generate_guide_contains_hard_rules_and_version() {
        let store = nestweaver_store::GraphStore::in_memory().unwrap();
        let guide = generate_guide(&store, None).unwrap();
        assert!(
            guide.contains("**HARD RULE:**"),
            "guide must contain hard-rule lines"
        );
        assert!(
            guide.contains("rules_version:"),
            "guide frontmatter must carry rules_version"
        );
        // Hard rules should appear near the top, before the tools section.
        let rule_pos = guide.find("**HARD RULE:**").unwrap();
        let tools_pos = guide.find("## NestWeaver Tools").unwrap();
        assert!(rule_pos < tools_pos, "rules must be front-of-context");
    }

    #[test]
    fn rules_from_override_replaces_builtin_rules() {
        let store = nestweaver_store::GraphStore::in_memory().unwrap();
        let custom = vec![crate::guide_rules::OwnedRule {
            id: "custom-1".into(),
            title: "Custom override".into(),
            body: "This is a custom rule.".into(),
        }];
        let guide = generate_guide_with_rules(&store, None, Some(&custom)).unwrap();
        assert!(guide.contains("**HARD RULE:** Custom override"));
        // The built-in rule must no longer be present.
        assert!(!guide.contains("Close your own loopholes"));
    }

    #[test]
    fn generate_skill_contains_hard_rules() {
        let store = nestweaver_store::GraphStore::in_memory().unwrap();
        let skill = generate_skill(&store, None).unwrap();
        assert!(skill.contains("**HARD RULE:**"));
        assert!(skill.contains("rules_version:"));
    }

    #[test]
    fn generate_agents_md_produces_codex_header() {
        let store = nestweaver_store::GraphStore::in_memory().unwrap();
        let agents_md = generate_agents_md(&store, None).unwrap();
        assert!(agents_md.starts_with("# AGENTS.md"));
        // Default tool count mirrors the current registry size for library callers.
        assert!(
            agents_md.contains("40 MCP tools"),
            "AGENTS.md should reflect current tool count (40)"
        );
        assert!(agents_md.contains("# Codebase Intelligence Guide"));
    }

    #[test]
    fn generate_agents_md_accepts_custom_tool_count() {
        let store = nestweaver_store::GraphStore::in_memory().unwrap();
        let agents_md = generate_agents_md_with_rules(&store, None, None, Some(42)).unwrap();
        assert!(
            agents_md.contains("42 MCP tools"),
            "AGENTS.md should use the provided tool count"
        );
    }

    #[test]
    fn generate_skill_with_tools_renders_dynamic_tables() {
        let store = nestweaver_store::GraphStore::in_memory().unwrap();
        let tool_docs = vec![
            ToolDocEntry {
                name: "brain_context".to_string(),
                category: "Core retrieval".to_string(),
                purpose: "PPR-ranked context from seeds.".to_string(),
                key_params: vec!["seeds".to_string()],
            },
            ToolDocEntry {
                name: "brain_impact".to_string(),
                category: "Analysis".to_string(),
                purpose: "Blast radius analysis.".to_string(),
                key_params: vec!["symbol".to_string()],
            },
            ToolDocEntry {
                name: "investigate".to_string(),
                category: "Investigation".to_string(),
                purpose: "Automated investigation.".to_string(),
                key_params: vec!["question".to_string()],
            },
        ];
        let skill = generate_skill_with_tools(&store, None, None, &tool_docs).unwrap();
        // Dynamic tables should be present
        assert!(skill.contains("### Core retrieval"));
        assert!(skill.contains("### Analysis"));
        assert!(skill.contains("### Investigation"));
        assert!(skill.contains("| `brain_context` |"));
        assert!(skill.contains("| `brain_impact` |"));
        assert!(skill.contains("| `investigate` |"));
        // Legacy-only categories should NOT be present since we didn't provide them
        assert!(!skill.contains("### Extensions"));
    }

    #[test]
    fn generate_skill_with_empty_tools_falls_back_to_legacy() {
        let store = nestweaver_store::GraphStore::in_memory().unwrap();
        let skill = generate_skill_with_tools(&store, None, None, &[]).unwrap();
        // Legacy tables include Extensions section
        assert!(skill.contains("### Extensions"));
        assert!(skill.contains("set_extension"));
    }

    #[test]
    fn generate_claude_md_produces_valid_output() {
        let store = nestweaver_store::GraphStore::in_memory().unwrap();
        let output = generate_claude_md(&store, None).unwrap();
        assert!(output.contains("# Project Instructions"));
        assert!(output.contains("## Architecture"));
        assert!(output.contains("## Code Intelligence"));
        assert!(output.contains("brain_context"));
        assert!(output.contains("brain_impact"));
        assert!(output.contains("brain_search"));
        assert!(output.contains("project_context"));
        assert!(output.contains("detect_changes"));
        // The flagship analysis tools and the trust contract must reach every
        // generated guide — an agent that never learns to read `gate_state`
        // will present a degraded result as a clean one.
        assert!(
            output.contains("blast_radius"),
            "guide must list blast_radius"
        );
        assert!(output.contains("flow_trace"), "guide must list flow_trace");
        assert!(
            output.contains("gate_state"),
            "guide must tell agents to read the trust fields"
        );
    }

    fn make_symbol(uid: &str, name: &str, file_path: &str) -> nestweaver_schema::Symbol {
        nestweaver_schema::Symbol {
            uid: uid.to_string(),
            name: name.to_string(),
            kind: nestweaver_schema::SymbolKind::Function,
            repo_uid: "repo-1".to_string(),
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
            visibility: nestweaver_schema::Visibility::Inferred,
            type_info: None,
            framework_hint: None,
            canonical_id: None,
        }
    }

    fn make_edge(src: &str, tgt: &str) -> nestweaver_schema::ResolvedEdge {
        nestweaver_schema::ResolvedEdge {
            source_uid: src.to_string(),
            target_uid: tgt.to_string(),
            edge_type: nestweaver_schema::EdgeType::Calls,
            confidence: 1.0,
            link_type: None,
            evidence: vec![],
        }
    }

    #[test]
    fn claude_md_architecture_served_from_warm_summary_cache() {
        // Seed the sidecar with a hub whose name/file_path CANNOT come from a
        // live scan (the store's graph is empty), then assert the seeded entry
        // is rendered — proving the cache short-circuits the live scan.
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("guide.lbug");
        let store = nestweaver_store::GraphStore::open_or_create(&db_path).unwrap();

        let seeded = crate::summaries::Summary {
            level: crate::summaries::SummaryLevel::Hub,
            target_uid: "sym:seeded".to_string(),
            target_name: "seeded_hub_fn".to_string(),
            content: "seeded_hub_fn (src/seeded.rs) — hub [bridge]: 5 callers, 5 callees (total degree 10)".to_string(),
            token_estimate: 20,
            file_path: Some("src/seeded.rs".to_string()),
        };
        crate::summaries::save_summaries(
            &db_path,
            store.graph_generation(),
            &[seeded],
            &crate::summaries::cap_provenance(crate::summaries::SummaryLevel::Hub, 0),
        )
        .unwrap();

        let output = generate_claude_md(&store, None).unwrap();
        assert!(
            output.contains("- `src/seeded.rs` — seeded_hub_fn"),
            "seeded cache entry must be rendered without a live scan:\n{output}"
        );
        assert!(!output.contains("No symbols indexed yet."));
    }

    #[test]
    fn claude_md_architecture_cold_cache_scans_live_and_warms_sidecar() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("guide.lbug");
        let store = nestweaver_store::GraphStore::open_or_create(&db_path).unwrap();

        // Star topology: hub calls A..D, so "hub_fn" is the top hub.
        store
            .insert_symbol(&make_symbol("hub", "hub_fn", "src/hub.rs"))
            .unwrap();
        for name in ["A", "B", "C", "D"] {
            store
                .insert_symbol(&make_symbol(name, &format!("fn_{name}"), "src/leaf.rs"))
                .unwrap();
            store.insert_edge(&make_edge("hub", name)).unwrap();
        }

        // No sidecar exists yet → live scan path.
        let output = generate_claude_md(&store, None).unwrap();
        assert!(
            output.contains("- `src/hub.rs` — hub_fn"),
            "cold cache must still render live hubs:\n{output}"
        );

        // The live path must have warmed the sidecar with hub-level entries.
        let cached = crate::summaries::load_summaries(&db_path, store.graph_generation())
            .unwrap()
            .expect("sidecar should be warmed after a cold-cache guide render");
        assert!(
            cached.iter().any(|s| {
                s.level == crate::summaries::SummaryLevel::Hub
                    && s.file_path.as_deref() == Some("src/hub.rs")
            }),
            "warmed sidecar must contain the hub with its structured file_path"
        );
    }
}
