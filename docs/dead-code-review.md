# Reviewing unreachable symbols

`dead-code` lists review candidates from static reachability analysis. Missing references, dynamic calls, framework registration and external consumers can make live code appear unreachable. No confidence tier authorizes deletion.

The existing `low`, `medium`, and `high` filters remain accepted. Low includes all candidates; Medium excludes explicitly public candidates. High has no validated population and returns no rows with `high_confidence_available: false` and `confidence_filter_status: "unavailable_no_validated_population"`. An empty High response does not establish that the codebase has no dead code. All responses containing candidates carry `review_only: true`.

Check `coverage` and its disclosures before using counts. Resolver-stale graphs refuse analysis and name the required reindex operations. Repository scope filters the results and totals after the global reachability walk; it does not remove other repositories' entry points from the walk. With a repository scope, `entry_points` and `module_owner_roots` count that scope's own roots, like the other totals; `walk_roots` is the whole-graph walk's root count. Coverage reads degraded only when the whole-graph walk had no root, so a library reached only from another repository is not degraded, and the text warning "no entry point was found" is printed only when `walk_roots` is 0.

```sh
nestweaver dead-code --repo my-library --limit 100 --json
```

For a complete result set, retain the first response's `graph_generation` and `page_token`. If `next_offset` is non-null, request it with the same repository and confidence filters:

```sh
nestweaver dead-code --repo my-library --limit 100 --offset 100 --generation GENERATION --page-token TOKEN --json
```

Use actual returned values in place of `GENERATION`, `TOKEN`, and the example offset. Repeat until `next_offset` is null. Preserve UIDs when comparing sets. Every response stays bounded to 1–1000 rows; each request still performs a whole-graph reachability walk. `truncated` retains its population-count meaning (`returned < matching_count`); `has_more` and `next_offset` identify whether another page remains.

Pages belong to the selected local database. CLI and hybrid MCP dead-code requests do not merge or substitute upstream graphs. Directly connecting to a remote MCP endpoint queries that endpoint's own database. A token from a different database, repository scope, confidence filter, graph generation, or changed candidate population refuses the continuation. Index publication in progress also refuses pages. A graph that changed since the first page refuses with reason `page_generation_changed`; a `--generation` (MCP `expected_generation`) that does not match the listing's `graph_generation` on an unchanged graph refuses with reason `page_generation_mismatch`, so pass the value from the first page. Restart at offset zero after publication finishes. An offset past the end of the result set refuses with reason `page_offset_out_of_range` and carries `matching_count`, so the caller can pick a valid offset or restart at zero. Refusal responses have `refused: true` and no candidate array; CLI exits 2.

MCP uses `repos`, `limit`, `offset`, `expected_generation`, and `page_token` for the same contract. Restricted callers remain subject to the existing whole-graph authorization refusal. The token is a consistency marker, not authorization.

JS/TS list-form exports root their local top-level runtime declarations, including aliases and `as default`. Re-exports from another module, type-only exports, and nested names are excluded from that rule. Existing indexes require the release's coordinated resolver migration and daemon-owned reindex to receive changed persisted entry-point flags.

An indexed function, class or constant in a `main` or `app` file (`.ts`, `.tsx`, `.js`, `.jsx`, `.mjs`, `.cjs`, `.mts`, `.cts`) is an entry point unless its name starts with `_`, in any directory. The stem match ignores case, so the Expo and React Native root `App.tsx` roots like `app.tsx`; `Apple.tsx` or `app-utils.ts` do not match. A capitalized `Main.tsx` or `App.tsx` component elsewhere in the tree is rooted too, so dead-code review does not list its exports. `server` stays an exact lower-case stem and takes only the extensions without `.tsx` or `.jsx`.

`package.json` `exports` subpath patterns with one `*` (for example `"./features/*": "./src/features/*.js"`) and directory targets (`"main": "lib/"`, which roots `lib/index.{js,cjs,mjs,ts,tsx,jsx}`) are entry points. Patterns are stored as written and matched against the indexed Node-loadable files (js, cjs, mjs, ts, tsx, jsx, mts, cts) when `dead-code` runs, so a file added later is covered without editing the manifest; a Rust or other-language symbol under a matching path is not rooted. A broad pattern such as `"./*"` roots most of its package, which hides dead code there. `null` exclusions and the `imports` field are not honoured. A manifest sidecar written by an older release is rebuilt by the daemon or a staged publication, not by a plain local `index`; until then `dead-code` omits manifest roots and reports `manifest_load_error`. A Rust constant referenced only through an inline format capture (`{NAME}`, `{NAME:?}`, `{:>WIDTH$}`) in a format-family macro counts as read; macros nested inside another macro's arguments are not scanned.
