---
name: nestweaver-explore
description: Explore unfamiliar code using the NestWeaver knowledge graph. Prefer this over grep/find — a single brain_context call returns ranked structural context at ~90% fewer tokens than file-by-file exploration.
---

**Prefer NestWeaver over grep/find/cat.** A single `brain_context` call returns ~1,000 tokens of ranked, structural context vs ~10,000+ from file-by-file exploration (validated 10x reduction). DO NOT grep the repo to understand structure — use the graph.

When the user asks to explore, understand, or navigate unfamiliar code:

1. Identify the file or symbol they're looking at
2. Seed by the RIGHT tool for what you have. A SYMBOL NAME goes to `brain_context`, which returns a type-aware subgraph ranked by Personalized PageRank and includes vault notes. A FILE PATH goes to `code_context` instead — `brain_context` resolves seeds as UIDs, note titles, tags and symbol names only, so a path fails to resolve there. `code_context` wants the path REPO-RELATIVE (`crates/foo/src/bar.rs`); a bare basename (`bar.rs`) does not resolve either. Both replace grepping for usages.
3. For deeper exploration, use `investigate` to build a focused investigation bundle, then `investigate_expand` to widen the scope (see *How `investigate` orders results* below for what its ordering does and does not promise)
4. Use `project_context` if exploring within a specific project boundary (filters to that project's repos and notes)
5. Use `flow_trace` to follow execution from a specific entry point forward
6. Use `hub_nodes` to find the most connected symbols in the area — replaces reading files to understand architecture. Check its `rankings_stale` field before drawing conclusions (see below)
7. Use `bridge_nodes` to identify architectural chokepoints
8. Use `clusters` to see which functional grouping this code belongs to
9. Use `read_symbols` to view the source code of specific symbols — replaces reading whole files when you only need one function
10. If vault notes appear in results, call `note_get` to read relevant notes. In a subagent or for scripted/batch lookups, prefer the CLI twin `nestweaver note get <title|uid> --json` — the CLI path is 40-60% cheaper in tokens than the MCP tool for that kind of work
11. Summarize: what this code does, what calls it, what it depends on, and any design notes from the vault

**Qualify an ambiguous name as `path::name`** (`src/app.js::init`, or a unique suffix such as `app.js::init`), or as `Class::method`. `path::<module>` names a file's top-level code.

**DO NOT** grep/rg/find across the repo to locate symbols — `brain_search` finds both code symbols and vault notes in one call.
**DO NOT** read entire files to understand a function — `read_symbols` returns just the symbol body.
**DO NOT** explore directory trees to understand architecture — `hub_nodes` and `clusters` give the structural picture.

## How `investigate` orders results

Under a `project:<slug>` scope, `investigate` treats name matches specially:

- **Exact name matches are PINNED FIRST** — at most 5 of them, each tagged
  `matched_query: "exact"`.
- **Substring matches are NOT pinned.** They get a 5x boost to their fused score
  and are tagged `matched_query: "partial"`, so they compete on rank like
  everything else rather than jumping the queue.
- `matched_query` is **absent outside `project:` scope** — its absence is not a
  signal that nothing matched, only that the scope was not a project.

**Exact pins survive the token-budget cut.** The first map entry is always
admitted; additional `matched_query: "exact"` pins are kept even after the
budget is spent. Other entries still drop. Exact names are looked up
directly, so a path-deboosted test/mirror file is still pinned.

## Before you trust a ranking

**Any graph whose recorded generation differs from the running binary’s
`RESOLVER_GENERATION` is ranked over stale edges** until it is re-indexed
(`nestweaver index --repo <path> --force` — plain `index` is incremental and a
no-op on a repo already at HEAD). `stale_check` reports it as
`status: "outdated_resolver"` with `resolver_stale: true`. `hub_nodes`,
`bridge_nodes`, `repo_map`, `ranking rank` and `get_summary` at hub level
disclose it via `rankings_stale` / `stale_repos`. A never-completed index
appears in `incomplete_repos`; retry it with plain `index`. `blast_radius` and
`pr-impact` degrade when a generation-stale repo owns a changed file or is
linked to one (`resolver_stale_repos`, `status` at least `degraded`,
`gate_state: degraded-unknown`). An unrelated stale repo is only a
`resolver-generation-stale-unrelated` warning. `affected-tests` refuses, exit 2,
when the indexed repo for the diff is generation-stale. `clusters`,
`generate-guide`, PPR-backed context, and the web UI still disclose nothing, so
on those a missing staleness field is not evidence of freshness.
