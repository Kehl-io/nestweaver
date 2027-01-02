# Changelog

## Unreleased

## [12.5.0](https://github.com/Kehl-io/nestweaver/compare/v12.4.6...v12.5.0) (2027-01-02)


### Features

* **store:** upgrade LadybugDB to 0.24.1 with format-55 recovery ([d9d5d5d](https://github.com/Kehl-io/nestweaver/commit/d9d5d5d43a183d9cc66e40f6c2a4c735228b04a9))


### Bug Fixes

* **cli:** honor the configured clone workspace in full backups ([9d6306f](https://github.com/Kehl-io/nestweaver/commit/9d6306f862a5a3bc4fdff2babbbd6cb052af7b5e))
* **deps:** qualify Rust dependency updates and preserve runtime compatibility ([4c5ed8f](https://github.com/Kehl-io/nestweaver/commit/4c5ed8fe90b28da8cff02b9b1a0a4df18a5d7efb))
* **engine:** bound Walkdir 3 and reject incomplete publication and backup walks ([7fd71b5](https://github.com/Kehl-io/nestweaver/commit/7fd71b5381825646d8e05f84d658759b94edc9fb))
* **engine:** validate external embedding indices before storing vectors ([3ca56d8](https://github.com/Kehl-io/nestweaver/commit/3ca56d8df9df78642fd60d5b8f9407f0472ca567))
* keep graph controls below mobile search results ([381262c](https://github.com/Kehl-io/nestweaver/commit/381262ca247a9c35e3ef0479c48094abcf3f7a57))
* **store:** surface record bounds corruption recovery ([3cccdb7](https://github.com/Kehl-io/nestweaver/commit/3cccdb7583362757a6c1fd3d6142442b96b3d83a))

## [12.4.6](https://github.com/Kehl-io/nestweaver/compare/v12.4.5...v12.4.6) (2027-01-01)


### Upgrade notes

- Before installing, stop the existing daemon and editor/agent clients, then run `nestweaver backup save <file> --db <db> --config <config>` with the old binary. Keep the archive outside the database directory. LadybugDB 0.23.1 and storage format 53 are unchanged from 12.4.5. To roll back, stop the new daemon and restore the archive into a fresh directory with the old binary using `nestweaver backup restore <file> --data-dir <fresh-dir>`.
- Resolver generation 33 and parsed cache 26 require reindexing repositories marked `outdated_resolver`. Validate the instance configuration, then run `nestweaver stale-check --db <db> --config <config>` and reindex each reported repository with `nestweaver index --repo <path> --db <db> --config <config> --force`. Inspect `unverifiable` entries before indexing. Upgrade read-only snapshot replicas before or together with their origin.
- Markdown derivation remains at 7. If a vault still needs a refresh, use `nestweaver brain refresh <vault> --db <db> --config <config>`. Verify repository and vault reads and update any pinned client binary paths before reconnecting.
- When repository or project authorization rules are configured, the local web UI now refuses to start by default. Use an authorized CLI or MCP client. On a trusted machine, an operator can explicitly set `authz.allow_unrestricted_loopback_ui = true` to serve the unrestricted local UI.

### Bug Fixes

* **brain:** confirm saved perspective deletion ([69efd34](https://github.com/Kehl-io/nestweaver/commit/69efd348e5b29d0accd90096952103f76620ede0))
* **brain:** isolate corrupt saved views and publish updates atomically ([983cd2c](https://github.com/Kehl-io/nestweaver/commit/983cd2ccb2b1858d5b8a8c3e2614c940a2c790f7))
* **brain:** render note details before related reads finish ([8e8c63f](https://github.com/Kehl-io/nestweaver/commit/8e8c63ff40c64f8ef205f40847adf47831cca54a))
* **brain:** report persisted admin queue and current write ownership ([71b8fb4](https://github.com/Kehl-io/nestweaver/commit/71b8fb4d3aa09d3c5773ac93c8267b0daaeedb1d))
* **brain:** use displayed admin repository names for removal ([b8f9cb2](https://github.com/Kehl-io/nestweaver/commit/b8f9cb27d1874abb2dc07c215c911899d5cf0603))
* classify shared Git exclude failure as a source change ([dfe5481](https://github.com/Kehl-io/nestweaver/commit/dfe5481d8fa025ae60d4af1c048a4a85c22761b5))
* **cli:** explain interrupted indexing and vault recovery ([9349013](https://github.com/Kehl-io/nestweaver/commit/93490136f23b582eaa1812e18e29b3893be4407f))
* **cli:** stop supervision when authorization disallows serving ([a460744](https://github.com/Kehl-io/nestweaver/commit/a460744fce352a2e6573a4e3bc13f5ab3b250db2))
* **clusters:** qualify cached sidecars and stale membership coverage (nw-1025) ([429b2a0](https://github.com/Kehl-io/nestweaver/commit/429b2a051fe37b750ef99cb5afd0961f4b120a49))
* **daemon:** close inherited caller descriptors at startup ([9dda06a](https://github.com/Kehl-io/nestweaver/commit/9dda06a75155bc0397af31473bc92f9bcca71b8d))
* **daemon:** disclose effective authorization policy to operators ([8a067eb](https://github.com/Kehl-io/nestweaver/commit/8a067ebe54a3c474c1c52723ee531375ed4ceec6))
* **daemon:** identify automatic reindex retry costs ([a056262](https://github.com/Kehl-io/nestweaver/commit/a0562629509f658dab8f373746429546e42309a8))
* **daemon:** pin automatic vault policy to the watched root ([d6456aa](https://github.com/Kehl-io/nestweaver/commit/d6456aaa6107c36bf69a27b9db038937001e5cd6))
* **daemon:** reject vault root changes during policy inventory ([3e6f52d](https://github.com/Kehl-io/nestweaver/commit/3e6f52d305bf9fcd67ba0edda63df2363c9011dd))
* **daemon:** renew search debt before publishing vault policy ([d5eee55](https://github.com/Kehl-io/nestweaver/commit/d5eee55bc056b78f8a56a0bfea919b13f0072610))
* **daemon:** require opt-in to unrestricted loopback UI ([93bef84](https://github.com/Kehl-io/nestweaver/commit/93bef84dbfc4addbf9e96249eb1a370d2a8692c0))
* **daemon:** resume vault watching when its root returns ([1b46ea8](https://github.com/Kehl-io/nestweaver/commit/1b46ea8a5df991be03c65d503dfe3a67ca9eef7c))
* **daemon:** retain excluded vault debt until policy publication ([52bc9eb](https://github.com/Kehl-io/nestweaver/commit/52bc9eb58e527a241e0058832a0ef70b7c39a5d7))
* **daemon:** reuse a proven vault policy search rebuild ([7f22861](https://github.com/Kehl-io/nestweaver/commit/7f228613dc7689d8294c8bf8c19d3a78bee97056))
* **docs:** match full HTTPS repository URLs in authorization example ([7e49a5b](https://github.com/Kehl-io/nestweaver/commit/7e49a5b5a1d0d6f4c01da4c9e6bce25a9123b36b))
* **docs:** show one configured query token in authorization examples ([7966503](https://github.com/Kehl-io/nestweaver/commit/796650375e2e72c7bcec850d4a08be9c1bd46f22))
* **engine:** invalidate pre-recovery SQLite parser facts ([f849212](https://github.com/Kehl-io/nestweaver/commit/f849212865f12cb4228cfc10bd4b03d69da0d434))
* exclude retired Tantivy writers from rebuild proof ([f3bbf7c](https://github.com/Kehl-io/nestweaver/commit/f3bbf7cbcf3971a689f32eff664c70466c390335))
* **federation:** require usable upstream replies on fallback routes ([ad6accc](https://github.com/Kehl-io/nestweaver/commit/ad6accc499218f3985fe93d349bf697f82424333))
* **graph:** normalize changed-file paths at admission (nw-1055) ([40e855d](https://github.com/Kehl-io/nestweaver/commit/40e855d020217a71d4ca0e37ce34fe3c3424db5d))
* **impact:** bound stale resolver details by complete remedies ([28ce08c](https://github.com/Kehl-io/nestweaver/commit/28ce08ced059476e409835819d50ac935e1f337d))
* **impact:** keep refusal details on coalesced reads ([3453ec9](https://github.com/Kehl-io/nestweaver/commit/3453ec92f1c923ff742b5a5755d98abd944405ae))
* **impact:** report structured stale resolver refusals ([e282377](https://github.com/Kehl-io/nestweaver/commit/e282377111e561aca4ef0c15025735fcf2371cf3))
* keep unreadable vault retries out of graph publication ([4e540a7](https://github.com/Kehl-io/nestweaver/commit/4e540a7f3877f797b23bf9b3fb800f11fbb809c8))
* **markdown:** stop rescanning unterminated wikilinks (nw-1065) ([2e70d69](https://github.com/Kehl-io/nestweaver/commit/2e70d69bf2313b2a423ef1616ec88b5e15463bd1))
* **mcp:** share the initialize result across transports ([05bafb0](https://github.com/Kehl-io/nestweaver/commit/05bafb0e82fd1a4e6c541d57e04e9996fde4ca51))
* **parser:** fence repeated SQLite trigger recovery ([f34d833](https://github.com/Kehl-io/nestweaver/commit/f34d833db0f462735ee4fbba7b98cfdadf1da6e3))
* **parser:** recover statements after SQLite triggers ([3775f91](https://github.com/Kehl-io/nestweaver/commit/3775f9184da97820c68b362209361081704f5fd1))
* preserve regression-sensitive indexing, setup, and web state ([a58d84e](https://github.com/Kehl-io/nestweaver/commit/a58d84e44f85ce72bbf7aa64f871a80c35695628))
* refresh stale startup unreadable directory details ([8e11aad](https://github.com/Kehl-io/nestweaver/commit/8e11aad5f1e588df39fe3e4e56d5f37a8656a8d8))
* **resolver:** disclose ambiguous same-package call guesses (nw-1038) ([2b75ad6](https://github.com/Kehl-io/nestweaver/commit/2b75ad6f1ca474fef76913dc49c4a83c3c2dc2fd))
* retry tracked unwatchable directories while idle ([7f069e0](https://github.com/Kehl-io/nestweaver/commit/7f069e02c163d36aa7f9ed4d3796db5ffc7bb863))
* reuse bounded automatic reindex preparation on one retry ([58051dd](https://github.com/Kehl-io/nestweaver/commit/58051dda7005586feb174acd919186be1d4d2b7a))
* **setup:** explain blocked paths and accept blank configuration ([259db90](https://github.com/Kehl-io/nestweaver/commit/259db90ff643b65c0df3baeaeed3b77b3fbad7ea))
* **vault:** distinguish retries for interrupted first adds ([cece611](https://github.com/Kehl-io/nestweaver/commit/cece611b8322d27d84fd94b851734b0d1bef458a))
* verify the selected daemon before attaching the macOS UI ([57d4b06](https://github.com/Kehl-io/nestweaver/commit/57d4b060f0dd2b17f9aad7787485e2249a80bd1b))
* **watcher:** keep deferred wikilink sources separate from landed notes ([d4b3daf](https://github.com/Kehl-io/nestweaver/commit/d4b3daf42cab27eeb3cad7d24aba27f7547331dd))
* **watcher:** retain code-link debt when symbol lookup fails ([76c18ee](https://github.com/Kehl-io/nestweaver/commit/76c18ee87c62b67e5dbfbbb2f21296a3044827e9))
* **web:** retain shared state in Context timing helper ([de452c3](https://github.com/Kehl-io/nestweaver/commit/de452c3e8dc38138eef8e1a8fd33fd233de1b7cb))

## [12.4.5](https://github.com/Kehl-io/nestweaver/compare/v12.4.4...v12.4.5) (2026-12-26)

### Upgrade notes

- If you are already on 12.4.4, this patch introduces no storage migration, resolver or cache generation change, or vault refresh requirement. Follow the [installation and upgrade guidance](https://docs.nestweaver.kehl.io/getting-started/) for backups and upgrades from older versions.
- Daemon cleanup preserves diagnostics and launch agents when the database location is unavailable. Automatic reindex can recover from slow local Git without publishing an unverified revision.
- VS Code chat resolves symbol names to canonical IDs for impact analysis and reports the actual affected callers.

### Bug Fixes

* **daemon:** retain GC state when database locations are unavailable (nw-1001) ([e3cb28c](https://github.com/Kehl-io/nestweaver/commit/e3cb28cf7bbe4163bc820e9bbce9b4398aa7a3a4))
* **daemon:** spare GC state for unavailable publication aliases (nw-1001) ([31193cb](https://github.com/Kehl-io/nestweaver/commit/31193cb21683c68c02c34e169dadd47d357efcc4))
* tolerate slow local Git reindex validation (nw-issues.29) ([15b927b](https://github.com/Kehl-io/nestweaver/commit/15b927babd46de47f97bea102f6202758a561030))
* **vscode:** prioritize impact intent and count affected symbols (nw-issues.32) ([065c2ff](https://github.com/Kehl-io/nestweaver/commit/065c2ffe97bcea611ec3e04bd3a9175da255b0f7))
* **vscode:** resolve chat impact by symbol UID (nw-issues.32) ([64c0479](https://github.com/Kehl-io/nestweaver/commit/64c04796cca68066c3be001ffde56acb7090827c))

## [12.4.4](https://github.com/Kehl-io/nestweaver/compare/v12.4.3...v12.4.4) (2026-12-23)

### Upgrade notes

- Back up with the prior binary before installing this release. Stop its daemon and editor/agent clients, then run `nestweaver backup save <file> --db <db> --config <config>`. Keep the archive outside the database directory. Update every client and service binary path before reconnecting. For rollback, stop the new daemon and restore that archive into a fresh directory using the prior binary (`nestweaver backup restore <file> --data-dir <fresh-dir>`). The archive restores the graph as it was when saved. LadybugDB 0.23.1 and storage format 53 remain unchanged from 12.4.3.
- Resolver generation 31 and parsed cache 25 include exact C/C++ value references and additional C# and Scala resolution fixes. Validate your instance config, then run `nestweaver stale-check --db <db> --config <config>` and force-index repositories marked `outdated_resolver` using `nestweaver index --repo <path> --db <db> --config <config> --force`. Incomplete first indexes can be retried with plain `index`. An incremental index at the same commit may leave old edges in place.
- Markdown derivation 7 automatically re-derives eligible vaults. If a vault still needs a refresh, run `nestweaver brain refresh <vault> --db <db> --config <config>`. Verify repository and vault readback before restarting agents.
- Upgrade read-only snapshot replicas before their origin, or together with it. An older replica refuses snapshots carrying the newly indexed resolver generation at its next restart.
- Normalize finite, non-negative retrieval weights by their positive finite sum. Proportional weights yield the same relevance and ordering. Invalid effective weights are refused by configuration validation and query entry points.
- Restrict operational metrics to the admin token when repository or project authorization rules are enabled.
- Refuse configuration rewrites that would lose duplicate JSON keys or change numeric values. Supported rewrites still normalize whitespace and key order.

See the [installation and upgrade guidance](https://docs.nestweaver.kehl.io/getting-started/) for the full procedure.

### Bug Fixes

* allow bounded retirement of inherited inode authority ([7389791](https://github.com/Kehl-io/nestweaver/commit/7389791f133735f0737fba0f7dd17fb5d762f999))
* cancel active stdio requests when attached replica is lost ([7487ba5](https://github.com/Kehl-io/nestweaver/commit/7487ba5fcb8c5e59a75ec6d3e8719b441d43fb64))
* **daemon:** explicitly release GC admission locks ([c166748](https://github.com/Kehl-io/nestweaver/commit/c1667486b7b109bda0bd49c1569abd0434a26349))
* **deps:** qualify Rust dependency upgrades for release ([aac9513](https://github.com/Kehl-io/nestweaver/commit/aac951323488b4a2b3e8bf1bfb73c21d48a1aa29))
* distinguish scoped C and C++ values in dead-code reachability ([5ea85c2](https://github.com/Kehl-io/nestweaver/commit/5ea85c2d279f0c43dab53b2d75ec5af6e898181b))
* **engine:** explicitly release TLS install locks ([509bbbb](https://github.com/Kehl-io/nestweaver/commit/509bbbb96e44c24c945ace24ee6b19fde99cc881))
* **engine:** release config locks before inherited handles close ([a32ed3c](https://github.com/Kehl-io/nestweaver/commit/a32ed3cc895105589788fb0137cece57b8f49fd8))
* explicitly release transient daemon and registry locks ([67e6988](https://github.com/Kehl-io/nestweaver/commit/67e6988ad4ab123c5b789b3cf15facd56a1efb15))
* harden daemon lifecycle, polling and replica sessions ([13824a1](https://github.com/Kehl-io/nestweaver/commit/13824a14c74a761548db75fe8af18af5a1ee2542))
* initialize the daemon metrics registry before the first scrape ([5d6dc79](https://github.com/Kehl-io/nestweaver/commit/5d6dc79ac7d18f4f2b097e6984e68eff5e4c7ca9))
* preserve index correctness across watcher, resolver and ranking paths ([9aafb5e](https://github.com/Kehl-io/nestweaver/commit/9aafb5e3ba5fc5cd51f80b6a564887eefaca4da0))
* preserve migrated clones when path-conditioned Git origins change ([5d3b80a](https://github.com/Kehl-io/nestweaver/commit/5d3b80aaee0d4f5eabb38e883da574806a88df07))
* preserve partial mutation state in response budget refusals ([3b01811](https://github.com/Kehl-io/nestweaver/commit/3b01811acf5fe3a0e9f3a22617aef8e8a97efff6))
* preserve unaffected repository schedules during configuration reload ([8b96e85](https://github.com/Kehl-io/nestweaver/commit/8b96e85cb627053eb6fe8be54d744d6bc792daab))
* **publication:** explicitly release unshared publication ownership ([f3de545](https://github.com/Kehl-io/nestweaver/commit/f3de545352cc838ca08161ea491178b5aa6810ec))
* reconcile shared Git excludes across registered worktrees ([948225e](https://github.com/Kehl-io/nestweaver/commit/948225e09080ee2f7da3ebf36f6d1402b0044566))
* refuse legacy clone migration when effective Git origins disagree ([4dfc4d6](https://github.com/Kehl-io/nestweaver/commit/4dfc4d6bb028924b238b4db826202b7851e7427c))
* refuse unreadable shared Git exclusion policy safely ([ecd8fa9](https://github.com/Kehl-io/nestweaver/commit/ecd8fa93baa37b3193344a3313c59af6aecd7fa6))
* retain database ownership and expose uncertain storage outcomes ([12310ea](https://github.com/Kehl-io/nestweaver/commit/12310eab9710680f49f70ea0be0918d6f02d574b))
* retain database writer authority through runtime drain ([df562ec](https://github.com/Kehl-io/nestweaver/commit/df562ecd2b465a65f1b7b140adef7e1b83046745))
* secure clone migration, configuration rewrites and retrieval policies ([21dddb1](https://github.com/Kehl-io/nestweaver/commit/21dddb1378832150496a7ac7b1744f651d341513))
* skip incumbent attestation before a cold launchd start ([49ef37b](https://github.com/Kehl-io/nestweaver/commit/49ef37b752fcf7a780e3d2f27de9615c807bf306))
* **store:** preserve mandatory bulk-copy checkpoints when periodic checkpoints are deferred ([41f95bd](https://github.com/Kehl-io/nestweaver/commit/41f95bd462e711fea3e40ca2b2fbfbe8871a0368))
* use borrowed path for replica socket connector ([d61caac](https://github.com/Kehl-io/nestweaver/commit/d61caacc08f6b11a879ad9d6181066dbd6d2f8cc))


### Performance Improvements

* avoid ancestor walks for noncandidate value reads ([a499a9e](https://github.com/Kehl-io/nestweaver/commit/a499a9e6cdbc0e1946cc62fd3c947cd25a154548))
* **daemon:** limit vault refresh preflight and status snapshot work ([c186f7e](https://github.com/Kehl-io/nestweaver/commit/c186f7e8733f10e4af8a469cba779f2119136bb8))

## [12.4.3](https://github.com/Kehl-io/nestweaver/compare/v12.4.2...v12.4.3) (2026-12-19)


### Upgrade notes

- **Upgrade all clients using the same daemon.** Starting with 12.4.3, clients
  refuse to replace a newer or unorderable running daemon. Previous client
  versions lack this guard. Update editor and service binary paths before
  reconnecting; for an intentional downgrade, stop the verified running daemon
  with its own binary and use the supported backup/restore procedure.
- **Verify registered checkout paths.** Live source reads, watcher jobs and
  repository refreshes now validate checkout ownership. If a previously
  indexed Git-backed subdirectory is reported as `unverifiable`, verify that
  the intended checkout is present and explicitly index that directory again
  with the same database and instance configuration to record its provenance.
  Restore a missing or replaced checkout before indexing; avoid indexing an
  unrelated replacement. Run `nestweaver stale-check` to inspect the result.
- **No new storage or index generation in this patch.** LadybugDB 0.23.1,
  storage format 53, resolver generation 29, parsed cache 23 and Markdown
  derivation 6 remain the same as 12.4.2. A global force-index or vault refresh
  is unnecessary for an otherwise current 12.4.2 database. For older
  databases, back up with the previous binary before upgrading and follow the
  applicable storage and stale-index instructions.
- **Rebuild refusals retain the database binding.** The diagnostic names the
  affected logical database path and distinguishes an unverified format
  from a proven obsolete format. Follow the reported recovery guidance;
  preserve the stopped database and its recovery files when format or WAL
  evidence is incomplete.


### Bug Fixes

* **client:** preserve newer running daemons ([4eb7cd9](https://github.com/Kehl-io/nestweaver/commit/4eb7cd9196f1f071a97b487bc2d4b7a6efc58198))
* **cli:** preserve build refusal errors across entry points ([53941c1](https://github.com/Kehl-io/nestweaver/commit/53941c11ebc9503ce2257174de9fa27035bdadbd))
* **cli:** preserve logical database anchor in rebuild guidance ([de95736](https://github.com/Kehl-io/nestweaver/commit/de95736bc0fcfa5140f403c2bd4584400047d797))
* **cli:** preserve the database path in rebuild refusals ([ffd10ce](https://github.com/Kehl-io/nestweaver/commit/ffd10ceb2b3beb27818dce71d4d263ebfde913b3))
* **daemon:** verify queued checkout ownership before publication ([3e0e2ab](https://github.com/Kehl-io/nestweaver/commit/3e0e2abb5604c2b368eadc91459f43ca6366520b))
* **engine:** account for the watcher publication lease revision ([0e168f6](https://github.com/Kehl-io/nestweaver/commit/0e168f68a40059d00b63a560a3ee242a469895b5))
* **engine:** avoid repeating watcher resolver discovery ([98d6f66](https://github.com/Kehl-io/nestweaver/commit/98d6f665c29943350c36a4bd1a2e9b104f24896a))
* **engine:** check remembered source readability despite unchanged stat ([43df57d](https://github.com/Kehl-io/nestweaver/commit/43df57dad57245b03165689b8ecc3155fe382d08))
* **engine:** distinguish unavailable checkout evidence ([d7032ae](https://github.com/Kehl-io/nestweaver/commit/d7032ae4e8dbca110c8eafdf36eccdd95a0fadbc))
* **engine:** keep watcher retry paths scoped to readable source events ([d966132](https://github.com/Kehl-io/nestweaver/commit/d966132a689597882c80e795f000db6663476f35))
* **engine:** preserve checkout identity across filesystem aliases ([ee25b9d](https://github.com/Kehl-io/nestweaver/commit/ee25b9d8990c4b6f9e778513dbc860a57116d95f))
* **engine:** preserve non-Git directory revision labels ([2081629](https://github.com/Kehl-io/nestweaver/commit/208162941465d6baf87a80cc06aa62c3de2b8232))
* **engine:** retain investigation refresh failure on hydrate ([2217eb7](https://github.com/Kehl-io/nestweaver/commit/2217eb7b29b475bf2dccbaa3cdf2e781abf8dfee))
* **engine:** verify checkout ownership before watcher publication ([09bc5e3](https://github.com/Kehl-io/nestweaver/commit/09bc5e3858fc94c3dff0264dbbbe231032c90c95))
* **engine:** verify indexed checkout ownership before reading ([e724ba4](https://github.com/Kehl-io/nestweaver/commit/e724ba4ddc20dd8b2faba006d046656a31cac1d2))
* **engine:** verify unborn checkouts and reconcile final source deletion ([cb96cee](https://github.com/Kehl-io/nestweaver/commit/cb96ceed0eb4093e4227d725e9a6f5e04ac31d57))
* **mcp:** recheck live source and refs before responding ([385c0a9](https://github.com/Kehl-io/nestweaver/commit/385c0a969f8f988fe1f5528e974864b677fc2589))
* **mcp:** simplify checkout staleness warning ([214b4a0](https://github.com/Kehl-io/nestweaver/commit/214b4a02b289bca77385833278b1ac21ab3395fc))
* **store:** clarify unverified engine format refusals ([a0ced80](https://github.com/Kehl-io/nestweaver/commit/a0ced80bfc1e1107885df8b7888b3ae4e6057685))

## [12.4.2](https://github.com/Kehl-io/nestweaver/compare/v12.4.1...v12.4.2) (2026-12-15)


### Upgrade notes

1. **Force-index every repository once.** This release uses resolver
   generation 29 and parsed cache 23, up from 28 and 22. Generation
   compatibility is an exact match, so every repository indexed by an earlier
   release reads as stale. Run `nestweaver stale-check` with your database and
   config, and run `nestweaver index --repo <path> --force` for each
   repository it reports as `outdated_resolver`; until then `dead-code`
   refuses and rankings are disclosed as stale. JavaScript and TypeScript
   repositories gain calls through destructured whole-module bindings and the
   any-case `App`/`Main` entry roots (nw-809). This release does not change
   the storage format or Markdown derivation.
2. **Restricted callers no longer receive host identity from `HealthCheck`.**
   Under an enabled `[authz]` policy, `HealthCheck` no longer sends the
   database path, the path fingerprint or the instance id to a
   repository-restricted caller; those fields are empty. No client reads them
   over a remote connection, and local-socket callers are always admin, so no
   client action is needed (nw-1098, nw-h6k5).
3. **Regenerate the macOS launch agent to change the index timeout.**
   `nestweaver daemon start` now writes `NESTWEAVER_INDEX_TIMEOUT_SECS`, when
   it is set to a valid value in its shell, into the launch agent. Export it, then run `daemon start` (or
   `daemon restart`) again whenever you change or unset it (nw-1024).
4. **Upgrade read-only snapshot replicas before or with their origin.** Once
   an upgraded origin has force-indexed a repository (note 1), the snapshots
   it builds carry resolver generation 29. A replica from an older release
   refuses such a snapshot and stops at its next restart. Upgrade every
   replica first, or together with the origin (nw-3glg).
5. **Update scripts that parse printed remedies or `brain status` skip
   counts.** Remedy text now uses the `--repo=<path> --db=<path>` form
   (previously `--repo <path>`, with no database), including the
   `StaleRepoRemedy` command that MCP callers receive. In
   `brain status --json` and MCP `brain_status`, `skipped_notes.count` no
   longer includes notes still owed a watcher replay (they are listed only
   under `reconciliation_pending_notes`), and `skipped_notes` gains `rows`
   (nw-ubqp, nw-p8p1).

### Bug Fixes

* **brain status:** stop asking for a manual refresh while the daemon re-derives, and print compatibility rows as text (nw-1066, nw-1124) ([f9e576b](https://github.com/Kehl-io/nestweaver/commit/f9e576b05a70f31293919d51ed1a1ffd1a5172be))
* **brain:** keep a consolidated note's modification time and permissions (nw-1086) ([f1ddf5e](https://github.com/Kehl-io/nestweaver/commit/f1ddf5e302303e49a272b6e5cb0bd5dad24daf27))
* **brain:** name the vault in index progress, and tell MCP callers how to initialize an uninitialized database (nw-1063, nw-991) ([66e1972](https://github.com/Kehl-io/nestweaver/commit/66e19724b4511c8a246ba55028315e33997c53c3))
* **cli:** keep daemon warnings and harden restart and restore checks ([0a74ad7](https://github.com/Kehl-io/nestweaver/commit/0a74ad79322094cfa425442634192419227d5d12))
* **cli:** name the read-only replica instead of reporting database not found at its anchor (nw-1106) ([84677f9](https://github.com/Kehl-io/nestweaver/commit/84677f96c9caa4dd57ab29b3739bb2fcc738ae6c))
* **cli:** plain error output, usage exit codes and hidden-flag tips (nw-1072, nw-1074, nw-1010, nw-1012) ([2aada64](https://github.com/Kehl-io/nestweaver/commit/2aada6470ba8904be86f8b2daa888a7f3c04b779))
* **cli:** refuse non-database paths and make lifecycle remedies work ([90d8806](https://github.com/Kehl-io/nestweaver/commit/90d880614fbb36f35b2ec09f51fc3ebe7adec662))
* **cli:** route contracts and instance reads past an unreadable database ([a4071a1](https://github.com/Kehl-io/nestweaver/commit/a4071a113cbb40c11a8c5863ab2eed359fd32f80))
* **daemon:** dash-leading --db, macOS index timeout, one-time config warnings and gc counts (nw-1076, nw-1024, nw-1112, nw-1114) ([365a560](https://github.com/Kehl-io/nestweaver/commit/365a5601e77ce33a8a2dc957a851648a5c0ebdb9))
* **daemon:** incremental labels, --force repair hint, repo naming and eligibility cache (nw-1057, nw-1000, nw-1016, nw-1018) ([b073483](https://github.com/Kehl-io/nestweaver/commit/b0734839a38d4aa8512fea9ac2cfdc87724cb09a))
* **daemon:** refuse a second daemon on a running replica's working copy (nw-1109) ([45ea106](https://github.com/Kehl-io/nestweaver/commit/45ea106b8a3595e8a6a445b2dbccfb8242b445ec))
* **daemon:** report systemd-user supervision only when the user manager confirms the unit runs this daemon ([ff6ea5c](https://github.com/Kehl-io/nestweaver/commit/ff6ea5c3d147af36d4d4a4eab5a08609c732657c))
* **daemon:** wait for a new status key's own observation in server mode (nw-1042) ([9f5e028](https://github.com/Kehl-io/nestweaver/commit/9f5e0285b65fcbb0bbeb8d5ba11f11ec49d6ca67))
* **daemon:** withhold the host database path from restricted HealthCheck callers (nw-1098) ([c7971cd](https://github.com/Kehl-io/nestweaver/commit/c7971cd5afdba88975e2cc62ae1a5027b5bd7700))
* **engine:** order suggest-links output deterministically (nw-1053) ([f1010ba](https://github.com/Kehl-io/nestweaver/commit/f1010ba32cf2de14b21bb2853339beeadb3c1a7e))
* **engine:** skip the repository symbol scan on a forced index ([e08bf4a](https://github.com/Kehl-io/nestweaver/commit/e08bf4a01294142fdfdd7bbe299850d79fda75b3))
* **engine:** split a wrong page generation from a changed graph ([572a479](https://github.com/Kehl-io/nestweaver/commit/572a4795307d674e3002b5bdad8936058104e51f))
* **index:** print database-specific repairs and true incremental counts ([fd0d9aa](https://github.com/Kehl-io/nestweaver/commit/fd0d9aab48556299b128a3814b8f188a807d2528))
* **js:** resolve names destructured from whole-module bindings and root any-case App/Main entry files (nw-809) ([fc3754e](https://github.com/Kehl-io/nestweaver/commit/fc3754e45d74d4a5f90f662de926983ef4d5b2d6))
* let the daemon answer for an unreadable database and fix CI tests ([7bd6131](https://github.com/Kehl-io/nestweaver/commit/7bd6131aa2473b5382c43a972339564533de2f6a))
* **mcp,web:** hide mutating tools and perspective writes on a read-only replica (nw-1013) ([bc98602](https://github.com/Kehl-io/nestweaver/commit/bc986023594a808b9d25cb3d3308f7bbfd43b73f))
* **mcp:** attach stdio MCP to a verified read-only replica when the anchor has no file (nw-1085) ([d9cc122](https://github.com/Kehl-io/nestweaver/commit/d9cc122ae872170d22dc93c41b57fc17eb8049d6))
* **mcp:** dead_code remedies, extension key rules and brain_search counts (nw-1082, nw-1125, nw-1083, nw-996, nw-1087, nw-999) ([0f2e117](https://github.com/Kehl-io/nestweaver/commit/0f2e1172bde56369011cdf7fbee8624cdc5f0cb9))
* **mcp:** judge upstream replies per tool and tighten clusters and extension inputs ([6a0457e](https://github.com/Kehl-io/nestweaver/commit/6a0457e5271f6b7f69fd8a27946c1b06e5ff351e))
* **replica:** keep investigate bundles in memory instead of writing a sidecar into a snapshot replica (nw-1102) ([f3b74f4](https://github.com/Kehl-io/nestweaver/commit/f3b74f4573f05aeda340238f3257b6cf70523f28))
* **restore:** print a portable, standalone daemon status command (nw-1155) ([ad2ae6b](https://github.com/Kehl-io/nestweaver/commit/ad2ae6b59e4acd63fbbc761e7bafe68c6fb09337))
* **server:** keep scp remotes matchable and scrub repo display names ([0ad8c24](https://github.com/Kehl-io/nestweaver/commit/0ad8c24a944d7bfd31bbfcb3a1f7ce7a0dc1e754))
* **server:** manual-poll webhooks, private-CA status, auth throttling and denied replies (nw-1099, nw-1105, nw-1107, nw-1110, nw-1015) ([a7ecd5c](https://github.com/Kehl-io/nestweaver/commit/a7ecd5cc51b666b81ffdbe8a604005c5660a7588))
* **server:** validate poll values, CA files and query bounds ([386861f](https://github.com/Kehl-io/nestweaver/commit/386861fedd782d2a6be8bf16f907493e6ba56be1))
* **server:** withhold repo credentials and throttle failed auth ([9d3262b](https://github.com/Kehl-io/nestweaver/commit/9d3262b0451974300379efabbaef133ae7d80388))
* **stale-check:** call an interrupted first index incomplete instead of a resolver problem (nw-1115) ([a66eff2](https://github.com/Kehl-io/nestweaver/commit/a66eff2db2d37f8001041825229a518a68958c5e))
* **store,engine:** honour symbol-load deadlines and fold cluster edges cheaply (nw-1037, nw-1017) ([7001e27](https://github.com/Kehl-io/nestweaver/commit/7001e270d33ceaeb318575d5caacdbd8665dda12))
* **store,web:** page tagged notes after the note join and send the tag total on the first page only (nw-1139) ([62099a0](https://github.com/Kehl-io/nestweaver/commit/62099a083596cf6bd471f6584bcca6351474a07b))
* **store:** list services for one instance without the nested query the engine rejects ([415a1f0](https://github.com/Kehl-io/nestweaver/commit/415a1f094a1b12002124e180ac01552250e04b57))
* **watcher:** disclose unreadable directories found by the startup walk on non-inotify hosts (nw-666) ([d7be344](https://github.com/Kehl-io/nestweaver/commit/d7be3444a40b14425b8b52fef97f710d8d3b5bb8))
* **watcher:** keep one unreadable owed note from failing the whole replay, and keep it owed (nw-666) ([f7c599d](https://github.com/Kehl-io/nestweaver/commit/f7c599d46726963d5f799f076934b68c747f2654))
* **watcher:** name the path kind in unreadable changed-note rows and never suggest chmod on the current directory (nw-666) ([0d631f7](https://github.com/Kehl-io/nestweaver/commit/0d631f77dd0c3b53c221efa8f501c21c67aee4a6))
* **watcher:** stop rewriting the skipped-notes file after every batch while a directory is unwatchable (nw-1145) ([0a00d90](https://github.com/Kehl-io/nestweaver/commit/0a00d908f4cbdd9af555f3459160ace404b9db07))
* **watch:** keep a vault intact when its root moves or a note is unreadable ([068bac7](https://github.com/Kehl-io/nestweaver/commit/068bac7415a4f2822c19893a58aaa1ad8a6e70be))
* **watch:** refuse a batch when the vault root moves mid-batch ([ee04a40](https://github.com/Kehl-io/nestweaver/commit/ee04a4091808b88f695924e5982c9108602e561e))
* **web:** add a document heading and label task checkboxes in note previews ([ea70bcc](https://github.com/Kehl-io/nestweaver/commit/ea70bcc655ddd2e35a2f2db93d01d06184ffeb71))
* **web:** keep a saved view when the server refuses to delete it and show why ([f3dfc00](https://github.com/Kehl-io/nestweaver/commit/f3dfc0083c1b12751fb90ce102c5459b1f49ad92))
* **web:** keep graph labels inside the bundled font so they never fetch fonts from a CDN ([1f4e42b](https://github.com/Kehl-io/nestweaver/commit/1f4e42b640686aaf386a79b42496dd17f10e55a7))
* **web:** keep the breadcrumb on one row and the Inspector toggle on screen at phone widths ([b0be53f](https://github.com/Kehl-io/nestweaver/commit/b0be53ff106d3d09d862028a8a7b5c3e24a95131))
* **web:** let keyboard users reach and scroll source, signature and JSON blocks ([6b0495f](https://github.com/Kehl-io/nestweaver/commit/6b0495ff8cf3724b40bd0b16f523fecaa4db3984))
* **web:** make search results a valid listbox and meet contrast ([2d6d6ef](https://github.com/Kehl-io/nestweaver/commit/2d6d6ef2c514cb7ecf56394706f7d0c2f4ec3224))
* **web:** make the header search box an accessible combobox with arrow-key navigation ([2732409](https://github.com/Kehl-io/nestweaver/commit/27324096844b172fa92ce2c55cb4d3f0de0f84ab))
* **web:** make the perspective delete button reachable by keyboard and touch (nw-1130) ([34b9793](https://github.com/Kehl-io/nestweaver/commit/34b97932da96e4e0675682680cd6874d5de8e010))
* **web:** name the note title and folder separately in Notes rows ([9337814](https://github.com/Kehl-io/nestweaver/commit/9337814ab2d46dab4759ccfbb90cd425ed1a2895))
* **web:** say the impact request timed out instead of blaming rank computation ([d63aea5](https://github.com/Kehl-io/nestweaver/commit/d63aea5f0b42a9553619ffddf34876a606809599))
* **web:** select search results on click and bound llm query echoes ([cef72ac](https://github.com/Kehl-io/nestweaver/commit/cef72ac2f664a3479b217c8b9c7abebccc57ffbc))
* **web:** share one note or source read between the panels that show the same node ([fcc95d2](https://github.com/Kehl-io/nestweaver/commit/fcc95d20b58a83d6b929d3bf6b239de6fccf8b1c))
* **web:** show one node-action strip in the Details pane ([3beb107](https://github.com/Kehl-io/nestweaver/commit/3beb1074c78576e246188a248e02ff79adf6433e))
* **web:** stop offering Load more at the tag total and keep tag-view focus and retries honest ([cb8a031](https://github.com/Kehl-io/nestweaver/commit/cb8a031ed204bbe39f6e625fcafd87edc8dc270b))
* **web:** stop old build output leaking styles into the next frontend build ([afc3c65](https://github.com/Kehl-io/nestweaver/commit/afc3c658c8e31e8ad7f878b487e9ff27e7646a13))


### Performance Improvements

* **web:** load impact layer edges in one query among the reached nodes (nw-1132) ([0c11be5](https://github.com/Kehl-io/nestweaver/commit/0c11be53fdb4fc7415454d35d4b1267ea7550123))

## [12.4.1](https://github.com/Kehl-io/nestweaver/compare/v12.4.0...v12.4.1) (2026-12-09)


### Bug Fixes

* **backup:** quote database paths in daemon reset guidance ([feb2bbd](https://github.com/Kehl-io/nestweaver/commit/feb2bbde7276641de59354c0c22ba6e7318e6f09))
* **ci:** isolate the local Git catch-up fixture on macOS ([fcdd81b](https://github.com/Kehl-io/nestweaver/commit/fcdd81ba15f275ae28065d8fcaee43e8a8e8dad3))
* **daemon:** preserve TLS provider with rustls 0.23.48 ([01f396e](https://github.com/Kehl-io/nestweaver/commit/01f396e35f4c342d707391adacdc241f278432bd))
* **deps:** update serde_json for RustSec advisories ([31cbff8](https://github.com/Kehl-io/nestweaver/commit/31cbff8ca95f79444a87d6ab609164ced34b90d3))
* **engine:** preserve index and restore recovery guidance ([07bd958](https://github.com/Kehl-io/nestweaver/commit/07bd95880966981a1b1ce9a9147f9aba4f18246b))
* **engine:** preserve new symbol identities in remaining graph paths ([e0f25aa](https://github.com/Kehl-io/nestweaver/commit/e0f25aafed01dafe730d0949477b3a29276b9c59))
* **engine:** preserve symbol annotations and recovery boundaries ([de900b6](https://github.com/Kehl-io/nestweaver/commit/de900b687208b8f1038a52340ae8f934131aa349))
* **engine:** remove superseded UID imports ([238cd95](https://github.com/Kehl-io/nestweaver/commit/238cd95acc39141a9738c6fd8d97af5016d086ef))
* **engine:** repair index publication and restore regressions ([804f0ef](https://github.com/Kehl-io/nestweaver/commit/804f0effe87902aa8acc2d78175a912567fce4f5))
* **index:** bind automatic Git reads to the registered checkout ([e2d8a1e](https://github.com/Kehl-io/nestweaver/commit/e2d8a1eb9a8d28c4a37237cee0637e637fff372f))
* **index:** catch up local Git revisions without a watcher ([434cb4d](https://github.com/Kehl-io/nestweaver/commit/434cb4d4adf9be8b0c2a68e8dd5943447168e660))
* **index:** handle newlines in registered Git worktree paths ([a206079](https://github.com/Kehl-io/nestweaver/commit/a2060799d548440097a36c41c6cb0359ade34148))
* **index:** harden policy and replay observations ([9c0750b](https://github.com/Kehl-io/nestweaver/commit/9c0750b35782a8d6f7ae8a8c7134a30659f4adcd))
* **index:** keep automatic local reindexing responsive and durable ([94f36ec](https://github.com/Kehl-io/nestweaver/commit/94f36ecac8664f192f40c293a5a3e20412281f28))
* **index:** preserve restore and service graph compatibility ([90d7020](https://github.com/Kehl-io/nestweaver/commit/90d702029622aca7936825b32bbd96bf98b5fe6e))
* **index:** reconcile watcher repair debt during automatic catch-up ([f8325ad](https://github.com/Kehl-io/nestweaver/commit/f8325ad5e9a72a4befade72002be74c3a0c09ec2))
* **index:** revalidate only content-relevant checkout inputs ([a933ac9](https://github.com/Kehl-io/nestweaver/commit/a933ac94cc89665334d8d0f8810f01831a28930e))
* **index:** scope local Git reads to their checkout ([ed392c5](https://github.com/Kehl-io/nestweaver/commit/ed392c57628246b271fe7431068e8c9966707ba0))
* **parser:** preserve snapshot compatibility and split export visibility ([f06f835](https://github.com/Kehl-io/nestweaver/commit/f06f835f150bdfaa20a782f1bbd7743769f08814))
* **restore:** keep the stop command copyable in diagnostics ([c3b9ebe](https://github.com/Kehl-io/nestweaver/commit/c3b9ebefc7a9e885230c7a95e55bb255fcbfed1e))
* **restore:** print copyable startup recovery commands ([c6ac0d6](https://github.com/Kehl-io/nestweaver/commit/c6ac0d6a7d9d8cc14c46401ce2362e06a4b3f8b5))
* **watch:** bind Git reads to the watched checkout ([7c0a7f1](https://github.com/Kehl-io/nestweaver/commit/7c0a7f15d99a9d576411304fe47e3474c4683307))


### Performance Improvements

* **index:** batch embedding liveness checks after publication ([88b6180](https://github.com/Kehl-io/nestweaver/commit/88b6180b78e30a578c2e5437b353561e7da9ffc1))

## [12.4.0](https://github.com/Kehl-io/nestweaver/compare/v12.3.1...v12.4.0) (2026-12-06)


### Upgrade notes

1. **Before installing 12.4.0**, quit editors and agents that run
   `nestweaver mcp`, stop the daemon with the previous binary or its service
   manager, and save an archive outside the database directory with the old
   binary: `nestweaver backup save <file> --db <db> --config <config>`.
   Update any editor or service that points to a pinned binary before restarting it.
2. **Install and validate.** Check `nestweaver --version` and run
   `nestweaver config validate <config>`. LadybugDB 0.23.1 upgrades a format-49
   database to format 53 at the first writable checkpoint. Older releases
   cannot open an upgraded database. NestWeaver attempts to retain an engine
   recovery copy and reports it as `storage_upgrade_snapshot` in `brain status`.
   Keep the archive you created in step 1 for rollback.
3. **Re-index and check vaults.** Run `nestweaver stale-check` with the same
   database and config. Force-index repositories it reports as
   `outdated_resolver` before relying on their graph edges or rankings.
   12.4.0 uses resolver generation 26 and parsed cache 20, up from 25 and 19
   in 12.3.1. The daemon re-derives eligible vaults for Markdown derivation 6.
   Run `nestweaver brain refresh <vault>` if status still calls for it.
4. **Restart agents and verify.** Confirm the daemon and client both report
   12.4.0. Check a known repository symbol and a known vault note if you use
   a vault.
5. **To roll back**, stop the 12.4.0 daemon, install the version that saved the
   archive, and use that version to run
   `nestweaver backup restore <file> --data-dir <fresh-dir>`. Verify the restored
   database before pointing your clients at it. The archive contains the state
   as of the backup. See the
   [storage and rollback guide](https://github.com/Kehl-io/nestweaver/blob/v12.4.0/docs/guide/publication-rebuild.md#ladybugdb-023-upgrade)
   for the engine recovery copy and its limits.

### Features

* integrate the high and medium NestWeaver backlog candidate ([396272b](https://github.com/Kehl-io/nestweaver/commit/396272b00cd2a435dddad512d753ff9824abf22e))


### Bug Fixes

* avoid redundant vault scans and explain inactive publications ([974bd71](https://github.com/Kehl-io/nestweaver/commit/974bd7182832f343d82a06ade9caef2415c29e5a))
* close resolver disclosure and shared validation gaps ([8227557](https://github.com/Kehl-io/nestweaver/commit/8227557f35be2ae03247774159c681958b41e77d))
* **deps:** remove the vulnerable optional rkyv dependency ([567d0c4](https://github.com/Kehl-io/nestweaver/commit/567d0c471a0022f6d63ca054afbe8bb3703e5e10))
* drain daemon tasks and qualify vault and UI witnesses ([41c69d2](https://github.com/Kehl-io/nestweaver/commit/41c69d2b723a26da995d768997d0583d4fe69b77))
* preserve refused databases and accurate CLI disclosures ([0389f29](https://github.com/Kehl-io/nestweaver/commit/0389f2965103ad6fbc249114b475c5fa628e5be1))
* qualify backlog compatibility and publication follow-ups ([d72149e](https://github.com/Kehl-io/nestweaver/commit/d72149efd483c1d90736a7f65dd101eb1c88cd17))
* qualify vault publication, Unicode links and context budgets ([d5ba795](https://github.com/Kehl-io/nestweaver/commit/d5ba79525802cb5fb73085d0036d938650a7c403))
* scope project inventory and pin guarded SSH transport ([f2ec70f](https://github.com/Kehl-io/nestweaver/commit/f2ec70fd3cc051e161cd9a6e8ef32496e56d5657))

## [12.3.1](https://github.com/Kehl-io/nestweaver/compare/v12.3.0...v12.3.1) (2026-12-04)


### Bug Fixes

* **daemon:** keep stop probes from recreating socket directories ([#571](https://github.com/Kehl-io/nestweaver/issues/571)) ([250071b](https://github.com/Kehl-io/nestweaver/commit/250071b41d1e8686f049076ed907e7aee387e776))
* **release:** publish npm packages using trusted publishing ([#569](https://github.com/Kehl-io/nestweaver/issues/569)) ([2c3e6f4](https://github.com/Kehl-io/nestweaver/commit/2c3e6f4e44d2b41ef2777937c4b3670181caa485))

## [12.3.0](https://github.com/Kehl-io/nestweaver/compare/v12.2.9...v12.3.0) (2026-12-02)


### Upgrade notes

Read these before installing 12.3.0, and follow them in this order. Keep your
usual `--db` and `--config` bindings on every command.

1. **Quit editors and agents first, and stop the old daemon.** Quit every
   editor and agent that runs `nestweaver mcp` (or stop their `nestweaver mcp`
   processes), and stop anything else that could launch the old binary (see
   step 3). An MCP session from 12.2.9 or earlier keeps a 12.2.9 daemon from
   exiting, so `daemon stop` and the upgrade's automatic daemon replacement
   would wait for it. Then stop the old daemon with the previous binary:
   `nestweaver daemon --db <db> stop`. A daemon run by a service manager is
   not replaced automatically: stop the service instead, and start it again
   with the new binary after installing.
2. **Back up with the previous binary.** Run `nestweaver backup save <file>`
   with the binary you are upgrading from, writing outside the database's own
   files. 12.3.0 changes no storage format: it keeps LadybugDB 0.22.3 (storage
   format 49), as 12.2.7 through 12.2.9 did. To roll back: quit editors and
   agents, stop the 12.3.0 daemon with the 12.3.0 binary
   (`nestweaver daemon --db <db> stop`), reinstall the previous binary, and
   restore with it: `nestweaver backup restore <file> --data-dir <dir> --force`
   (`--force` because the data directory already holds the upgraded database).
   That returns the database to its pre-upgrade state and discards anything
   written since, including a vault 12.3.0 re-derived (see step 7). Never
   point the previous binary at a database 12.3.0 has opened.
3. **Make sure nothing will launch an older binary.** An editor MCP
   configuration pinned to an old path, a second installation (for example a
   second npm install or a source build) or an MCP server started before the
   upgrade restarts the shared daemon on its own, older version, even when the
   running daemon is newer.
4. **Install 12.3.0.** The first command after installing replaces a 12.2.9
   (or earlier) daemon that is still running. If a command is stuck right
   after the line `version mismatch — requesting graceful daemon restart`, the
   old daemon was not stopped or an older `nestweaver mcp` session is still
   open: close that editor or agent, or stop its `nestweaver mcp` process, and
   the waiting command finishes. Once the wait has lasted ten seconds and the
   command has seen the old daemon stop accepting connections, it prints (not
   on the macOS launchd stop path): "The daemon has stopped accepting
   connections and has not exited. An editor or agent running `nestweaver mcp`
   is the usual cause: closing it ends the wait. Otherwise it may still be
   finishing work, and waiting is safe. As a last resort,
   `nestweaver daemon --db <path> stop --force` ends it now, but forcing a
   daemon that is still writing can lose that write." 12.3.0 itself bounds
   this wait at ten seconds, but the daemon being replaced is the old one, so
   the bound does not help on this upgrade.
5. **Validate the instance config with the new binary:**
   `nestweaver config validate <instance.toml>`. Do not rely on the old
   binary's check: 12.2.9 catches only a byte-identical duplicate `url`,
   negative or non-finite weights, weights that do not sum to 1.0 and duplicate
   names. 12.3.0 also refuses two `[[repos]]` entries whose absolute local
   `url`s name the same existing directory (through `..`, `.`, a trailing slash
   or a symlink). The daemon now refuses to start, and `daemon restart` and the
   automatic restart after an upgrade refuse before stopping the running
   daemon, on a negative or non-finite `[embedding]` weight or a duplicate
   url or directory; weights that do not sum to 1.0 and a duplicate repository
   `name` only warn at daemon start, but `config validate` still rejects them.
   If you skip this, daemon-backed commands fail with the daemon's refusal
   until you fix the config. A config given as a FIFO, socket or device
   (`--config <(...)`, `--config /dev/stdin`) or a directory is no longer
   read: write it to a regular file.
6. **Force re-index every repository once.** Resolver generation 25 (was 24)
   and parsed cache 19 (was 18) change persisted symbols and edges, and
   compatibility is an exact match. Until a repository is re-indexed,
   `stale-check` exits 2 with `outdated_resolver`, `dead-code` refuses, and
   rankings are disclosed as stale. Run
   `nestweaver index --repo <path> --force` for each repository. A plain
   incremental index can skip a repository that is already at its Git HEAD.
7. **Vaults are re-derived (Markdown derivation 5, was 4).** The daemon
   re-derives eligible vaults at startup; run `nestweaver brain refresh
   <vault>` for any vault that still reports stale derivation. After that, a
   12.2.9 binary cannot refresh the vault: its `brain refresh` and `brain add`
   fail with `Markdown derivation version 5 is newer than this reader`. Going
   back means restoring the step 2 backup.
8. **Security: `[authz]` now covers vaults.** Once any `[authz.rules]` entry
   exists, the query token and unauthenticated callers no longer receive vault
   content: the vault tools (`note_get`, `backlinks`, `brain_broken_links`,
   `brain_orphan_documents`, `brain_topic_clusters`, `brain_tag_graph`,
   `brain_doc_stats`, `brain_memory_*`), their gRPC RPCs and the vault and
   project listings are refused, `brain_search` returns code symbols only, and
   the health check withholds watcher detail. Before 12.3.0 a restricted token,
   even one whose rules matched no repository, could read every vault on the
   server. The admin token, the local socket and stdio use, and installs
   without `[authz]` rules are unchanged. A hybrid client whose upstream token
   is restricted gets no error and no vault content from that upstream: vault
   results come from the local side only, and
   `_meta.upstream_attempts[].outcome` is `rejected`. Rules grant
   repositories, not vaults; until per-vault grants exist, serve a vault that
   a restricted token must read from a separate server instance without
   `[authz]` rules.
9. **Re-run `nestweaver setup devin --all`** to write `.devin/mcp_config.json`.
   The old project-root `devin.json` was never read by Devin and can be
   deleted. Plain `nestweaver setup devin` refuses and writes nothing unless
   it detects a `.devin/` directory or `devin` on `PATH`, so a project whose
   only Devin file was `devin.json` needs `--all`.
10. **Re-run `nestweaver setup --force --db <db>` in each project**, with the
    database your editors use, to refresh the generated skill and rules files
    (for example `.claude/skills/nestweaver/SKILL.md` and
    `.cursor/rules/nestweaver.mdc`). `--force` also rewrites the `--db` (and
    `--config`) of an existing NestWeaver MCP registration that names a
    different database, so pass the one you use.
    Without `--force`, setup leaves existing files as they are, and agents keep
    reading the old text, including the changed `unset_extension` parameters
    (`key` plus exactly one of `uid` and `uid_digest`). `.github/copilot-instructions.md` is
    never overwritten.
11. **Run `nestweaver clusters` once after upgrading.** Cluster ids are now
    numbered by size, then lowest member uid, so every code-graph and topic
    cluster id changes once. A clusters result computed by 12.2.9 keeps its old
    ids until you rerun it, and the stale-clusters notice depends on the graph
    generation, so a database nothing has written to since may serve the old
    ids without saying so. Rerun it (with `--resolution N` for a pinned
    resolution) before using `cluster <id>`, `hub_nodes`, `bridge_nodes` or
    `detect_changes` cluster ids.
12. **Stale-resolver disclosure has a gap.** Until a repository is re-indexed,
    `hubs`, `bridges`, `repo-map`, `ranking rank` and `summary --level hub` say
    their rankings are stale and `dead-code`, `affected-tests` and
    `blast-radius` refuse or degrade, but `context`, `symbol`, `clusters`,
    `cluster <id>`, `summary --level file` and `cluster`, and the text output
    of `flow-trace` do not, so a missing warning there does not mean the
    graph is current.
13. **Older manifest sidecars are rebuilt by the daemon or a staged
    publication.** The manifest fingerprint is unchanged, so nothing is
    blocked and there is no manual step. Until the rebuild, `dead-code` can
    omit entry points declared by manifests (including the new npm `exports`
    patterns) and says so in `manifest_load_error`.
14. **MCP over stdio must send a valid `initialize` first.** `tools/list` and
    `tools/call` answer JSON-RPC -32600 ("server not initialized") until an
    `initialize` request has returned a result, so a client that ignores a
    failed `initialize` is locked out. `initialize` must carry
    `protocolVersion`, `capabilities` and a `clientInfo` with string `name` and
    `version`. HTTP is unchanged.
15. **`daemon gc` can reclaim more temporary daemons.** Daemons started by
    12.3.0 record a `daemon.meta.json`, so `gc` can identify the database of
    such a daemon even when its log is empty; a daemon whose database
    volume is unmounted has its state directory (logs only) removed.
16. **Implicit project detection no longer follows symlinks.** A project
    folder, entry note or container reached through a symlink is skipped;
    `detect-implicit-projects --dry-run` lists these as symlink skips.
17. **With daemon-terminated TLS (`--tls-cert` or ACME), the unauthenticated
    `/auth/device`, `/auth/token` and MCP requests are now rate limited per
    direct TCP peer address**, as the plaintext listener already was: 60
    requests a minute for `/auth`, 120 for unauthenticated MCP.
    `X-Forwarded-For` and `X-Real-IP` no longer choose the bucket, so every
    client behind one TCP proxy or load balancer shares that proxy's bucket.
    Authenticated MCP requests are still limited per bearer token.
18. **Restart editors and agents**, then check that
    `nestweaver daemon --db <db> status` prints `Version: 12.3.0 (client
    12.3.0)`. If the daemon version differs, quit or update whatever launched
    it and run a daemon-backed command (for example `nestweaver stale-check`)
    with the new binary.

### Known issues

1. An older client still replaces a newer running daemon with its own version,
   so make sure nothing launches an older binary after upgrading (upgrade
   note 3).
2. A change to a file under a symlinked directory that points outside a vault
   stops the vault watcher (`watched note escapes vault`); `brain status`
   reports it. Restart `brain watch` after moving the target into the vault or
   removing the link. 12.2.9 behaves the same.
3. On Linux, reaching the inotify watch limit while a watcher is running
   leaves newly created directories unwatched, with only a `notify error`
   warning in the log. Raise `fs.inotify.max_user_watches` and restart the
   watcher.

### Features

* **cli:** add --json to brain add, brain remove, brain reindex-search and detect-implicit-projects ([af0582b](https://github.com/Kehl-io/nestweaver/commit/af0582b333e09437638b5cce08970ba27695f159))
* count npm exports patterns and directory targets as entry points and read every root manifest ([390803e](https://github.com/Kehl-io/nestweaver/commit/390803ed924b1ea4c47f8491aca8d38545156893))
* **mcp:** let repository-restricted callers run clusters over repositories they can see ([76da071](https://github.com/Kehl-io/nestweaver/commit/76da0714c45acab1918a3047d42ad9892e97b60b))


### Bug Fixes

* bound the index watchdog's announcement, refuse pr-impact only for a non-repository, and keep brain remove --json's not-found document on stdout ([f0f8ea9](https://github.com/Kehl-io/nestweaver/commit/f0f8ea9de4660f1b7afb6f2e58ff86dcc554c20a))
* keep a refused macOS stop's launch agent, tighten the daemon state directory only when it is too open, and make wikilink blanking and heading-path lookup linear ([2636d3a](https://github.com/Kehl-io/nestweaver/commit/2636d3aeab0a7b77c501406a1c489b368b530f8c))
* **authz:** withhold the watcher detail from restricted callers and say why a hybrid upstream refused ([a9c92f2](https://github.com/Kehl-io/nestweaver/commit/a9c92f2d2628b46e29efd45960a36380bad930c3))
* **authz:** withhold vault content from repository-restricted callers ([cfcab57](https://github.com/Kehl-io/nestweaver/commit/cfcab57719b21e159aff4baeff303e3cd94834f8))
* **brain:** resolve heading-path anchors and stop binding empty or colliding slugs ([4b509e2](https://github.com/Kehl-io/nestweaver/commit/4b509e257cf36d2148a6ce694e6f036e35a5206c))
* **brain:** resolve headings containing a hash and order stored headings ([0e948b8](https://github.com/Kehl-io/nestweaver/commit/0e948b82ba18af350cde9f837527fc274325552b))
* **brain:** stop reporting vault coverage degraded for policy skips ([14e180f](https://github.com/Kehl-io/nestweaver/commit/14e180f4dcc138ccaeb92d447e3346a16c315311))
* check clusters sidecar staleness in cluster &lt;id&gt; without opening the store ([d81d357](https://github.com/Kehl-io/nestweaver/commit/d81d3574d0ab23b3e0273c2abd64125bda883d34))
* **ci:** collect macOS crash reports from every test binary ([bd08bdb](https://github.com/Kehl-io/nestweaver/commit/bd08bdbe9b2254eac2e1edfe76a63473d597253e))
* **cli:** name a missing git repository in pr-impact and type two more refusals ([2ba18c0](https://github.com/Kehl-io/nestweaver/commit/2ba18c01f986d7cae5338ca1f2de3b32e49f870c))
* **cli:** report an unresolved brain context seed as not found ([46a2fa9](https://github.com/Kehl-io/nestweaver/commit/46a2fa91d6565326b80e584edd7825d47d3da626))
* **cli:** stop suggesting the hidden --no-daemon flag in unknown-argument errors ([21948e4](https://github.com/Kehl-io/nestweaver/commit/21948e4091986a8a3016dfae63b1483bd8609852))
* **cli:** take brain refresh coverage from the shared predicate ([1ee3c35](https://github.com/Kehl-io/nestweaver/commit/1ee3c35004173468223108bafac19afaa71d1501))
* close the remaining replica write paths and pin the read-only route allowlist ([872535b](https://github.com/Kehl-io/nestweaver/commit/872535b30e0c68add80f3d38293f49933226cbab))
* **daemon:** announce an index timeout before cancelling and say when a vault index committed anyway ([0466d2c](https://github.com/Kehl-io/nestweaver/commit/0466d2c5295ec98cae53810e670d62083d8a3b16))
* **daemon:** apply no timeout to a vault index unless one is configured ([aeab712](https://github.com/Kehl-io/nestweaver/commit/aeab712a39868ebfd3d0138d05fb6f1e18284419))
* **daemon:** bound the identity-repair reload and make a repeated repair a no-op ([a790d00](https://github.com/Kehl-io/nestweaver/commit/a790d00ca1a5f5ddce89371af449a4ec6d8c32d5))
* **daemon:** bound the manifest-recovery reassurance and default to showing the remedy ([31bc877](https://github.com/Kehl-io/nestweaver/commit/31bc877518dbc42af0c57f3aff075e86f8dc3802))
* **daemon:** build the drain probe's timer inside its runtime (fixes an unreleased panic in the new macOS stop wait) ([7f16899](https://github.com/Kehl-io/nestweaver/commit/7f1689942667b9831410f61e83133b3c651c7598))
* **daemon:** check the instance directory before trusting daemon metadata ([e70df42](https://github.com/Kehl-io/nestweaver/commit/e70df425f7648066895cc232d3da87d6d09798dd))
* **daemon:** keep a real push with a null checkout sha and ignore non-branch refs in webhooks ([73f206b](https://github.com/Kehl-io/nestweaver/commit/73f206b97508914541406ca64d4075b18e4d02e5))
* **daemon:** load the embedding model after an identity repair instead of asking for a restart ([846e720](https://github.com/Kehl-io/nestweaver/commit/846e7201917462954ffeae08abb7b1b2c192028d))
* **daemon:** make daemon gc --dry-run preview every sweep from the real plan ([7d1188a](https://github.com/Kehl-io/nestweaver/commit/7d1188aa6b260c1bc71deff7771a86f06e1a210a))
* **daemon:** make the gc dry run take no locks and re-judge at apply ([d74738a](https://github.com/Kehl-io/nestweaver/commit/d74738a893a64e754eafd63c32ef272c3b3e300a))
* **daemon:** only tell an operator the daemon is stuck when that is known, and offer a forced stop only as a last resort ([abb84d3](https://github.com/Kehl-io/nestweaver/commit/abb84d3db086ebcdd13e2bc41f7f7488f5b7b5db))
* **daemon:** rate limit auth endpoints by TCP peer when the daemon terminates TLS ([05cb90e](https://github.com/Kehl-io/nestweaver/commit/05cb90e7c428be8328df2b9ca73404c2a703ed7b))
* **daemon:** record instance metadata so inspect-runtime can name the database ([7b8908d](https://github.com/Kehl-io/nestweaver/commit/7b8908d4b3069884f39e8d1c4dd21d3919d52ca4))
* **daemon:** refuse only harmful config at start and check it before a restart ([cf9d7d2](https://github.com/Kehl-io/nestweaver/commit/cf9d7d2a86a4182ab58e6e7e1384b78070fa2a27))
* **daemon:** reindex from a webhook only on a push to the tracked branch ([9cdebb5](https://github.com/Kehl-io/nestweaver/commit/9cdebb524cfc04dd48c71c3f4d4dc71c3b29af81))
* **daemon:** report a refused macOS stop request and print the busy line only for a loaded job ([ef6d99a](https://github.com/Kehl-io/nestweaver/commit/ef6d99aee310f845feb546e49f8ba418ee41a4e5))
* **daemon:** say manifest recovery is retrying instead of advising a forced reindex ([0605cd6](https://github.com/Kehl-io/nestweaver/commit/0605cd6e2367b63379a5b3d6a1dd5c17320e2be4))
* **daemon:** stop a cancelled or timed-out vault index before it takes the write gate ([1db3603](https://github.com/Kehl-io/nestweaver/commit/1db3603d42b8694daa66dad07c11ba33298a0b12))
* **daemon:** stop daemon stop, restart and upgrade replacement hanging while an MCP session is connected ([78f9f80](https://github.com/Kehl-io/nestweaver/commit/78f9f80cbd00b2c7cad9cb87831dd0dc60b47e20))
* **daemon:** validate config the same way at validate, start and reload ([336c065](https://github.com/Kehl-io/nestweaver/commit/336c06542d165e960ce2fa4231c4d6dcc65484c0))
* **daemon:** wait for a draining daemon on macOS stop instead of calling it wedged ([2759f4f](https://github.com/Kehl-io/nestweaver/commit/2759f4f9deb324f8b6095691fade6dd08d29ac53))
* disclose a clusters sidecar computed at a different graph generation ([ad84486](https://github.com/Kehl-io/nestweaver/commit/ad844866de7e3254d3744d2eb459a18e4f8520e1))
* **engine:** bump resolver generation to 25, parsed cache to 19 and Markdown derivation to 5 ([fa2fbd8](https://github.com/Kehl-io/nestweaver/commit/fa2fbd814d30d06857a02b7f5de49f13aa293627))
* **engine:** keep topic cluster labels stable across last-bit rank differences ([0ae7166](https://github.com/Kehl-io/nestweaver/commit/0ae7166394362d4bda63f0363c668fe4749d3cf4))
* **engine:** list the queried key first on oversized extension entries ([6d23646](https://github.com/Kehl-io/nestweaver/commit/6d23646a7e8a6e07967adefe6b41723fc37b1ff3))
* **engine:** make topic and code clusters reproducible across index orders ([0f20748](https://github.com/Kehl-io/nestweaver/commit/0f207487f023606e4942ecd43a6e63a2581ccc7a))
* expand npm entry patterns at dead-code analysis and keep the manifest fingerprint ([4f259b7](https://github.com/Kehl-io/nestweaver/commit/4f259b74e67267ec1b294a0ef6e5847430c639cc))
* **federation:** apply the per-kind search cap across differently cased kinds ([3dba797](https://github.com/Kehl-io/nestweaver/commit/3dba7975165c7ad8570de040c566cbd08d32a207))
* **impact:** keep the detect-changes gate when only the traversal budget ran out ([54b4ea0](https://github.com/Kehl-io/nestweaver/commit/54b4ea068e8f2119a73b6b34cc44a10c3b88dfc2))
* **impact:** mark the dependent count as absent or a lower bound when it is ([3af2903](https://github.com/Kehl-io/nestweaver/commit/3af290388a4563caf5531ddb00cc68b771cc6d03))
* implicit project detection no longer follows symlinks ([a2e8489](https://github.com/Kehl-io/nestweaver/commit/a2e8489bb5df19d342d4e8240cf9c42b35d68ed1))
* keep writing derived caches for a read-only handle on a normal database ([fd4ac6c](https://github.com/Kehl-io/nestweaver/commit/fd4ac6cc25ecb03e9abc2e5f6a2b60592dc696c7))
* make a read-only snapshot replica refuse UI writes and stop listing mutating tools ([1d28fd3](https://github.com/Kehl-io/nestweaver/commit/1d28fd30753dc5650d30d3336997be0a624c908d))
* **mcp:** count CRLF and LF stdio frames the same against the frame limit ([f243578](https://github.com/Kehl-io/nestweaver/commit/f243578e6190afe9be75e6816906d84e99856ec4))
* **mcp:** declare the uid or uid_digest rule in the unset_extension schema and record the catalogue size ([c33cca7](https://github.com/Kehl-io/nestweaver/commit/c33cca7c09523e29b0a537673936eccd66001aa2))
* **mcp:** disclose a first-symbol budget overrun for bare repositories ([c6fd382](https://github.com/Kehl-io/nestweaver/commit/c6fd382ce589c239aac8ff5fbaa818c32cdde759))
* **mcp:** refuse an unscoped clusters call from a restricted caller before the response cache ([c302a0c](https://github.com/Kehl-io/nestweaver/commit/c302a0c3e00c39f177135e8b6ad01a25c0fb906a))
* **mcp:** refuse tools/list and tools/call on stdio until initialize has succeeded ([44db0ab](https://github.com/Kehl-io/nestweaver/commit/44db0ab924c0460a3fc59f650062c937e3e66164))
* **mcp:** report a committed unset_extension and reach oversized legacy entries ([1f37e8c](https://github.com/Kehl-io/nestweaver/commit/1f37e8c0bf8727294a68f04008002ea18924aac0))
* **mcp:** report schema errors before the unset_extension either-or rule ([91e9f4e](https://github.com/Kehl-io/nestweaver/commit/91e9f4e57c74d73a4103b8562e5d670d1770d145))
* **mcp:** report the output cap honestly in project_context and name deleted sources ([d398363](https://github.com/Kehl-io/nestweaver/commit/d398363c3b879ec33ea8b748dae6c1876b291609))
* **mcp:** scope the output-cap reconciliation to project_context and settle its counts ([fc1d1bb](https://github.com/Kehl-io/nestweaver/commit/fc1d1bb272cbca5938eed8eeb574d2cae8c2626c))
* **parser:** count Rust format-string inline captures as constant reads ([36677bd](https://github.com/Kehl-io/nestweaver/commit/36677bd5da70d9223dd86fac4d3bb32c55434452))
* **parser:** drop Scala bindings in braceless blocks and avoid a read-symbols copy ([29e3c44](https://github.com/Kehl-io/nestweaver/commit/29e3c44168ca164ace195cd0cbebee436f21a18e))
* **parser:** give abstract-class members a parent and match explicit-field typing ([1e996af](https://github.com/Kehl-io/nestweaver/commit/1e996af3f7caafa189352c5a84f70301fbac0df0))
* **parser:** ignore block ids inside code when extracting block references ([d042667](https://github.com/Kehl-io/nestweaver/commit/d04266749213dbaa7c2224d78ee9e411869a0d11))
* **parser:** select the format string by macro argument position ([73259ec](https://github.com/Kehl-io/nestweaver/commit/73259ec6e1893398160cd9824599f6bb72f40a44))
* **parser:** treat TypeScript constructor parameter properties as class fields ([a32b5f2](https://github.com/Kehl-io/nestweaver/commit/a32b5f2c49b142e19cab1b6fd440ab75d27b8ac1))
* **parser:** trim symbol end lines, drop Scala method-local bindings, type C macros ([05a5d4b](https://github.com/Kehl-io/nestweaver/commit/05a5d4bcad4a5337f4ffab2e2edcf81205eff1a0))
* **resolver:** infer Go receivers from parenthesized value composites ([5a16e7c](https://github.com/Kehl-io/nestweaver/commit/5a16e7c00d21a856049873fb26d6ae85233d9bd6))
* **resolver:** let Swift bind within the C family and prefer same-language candidates ([c102f17](https://github.com/Kehl-io/nestweaver/commit/c102f17ecc051d61e7a6832ab3ac494129b4f78c))
* **resolver:** resolve methods on indexed elements of typed Go slices ([dd7b6d2](https://github.com/Kehl-io/nestweaver/commit/dd7b6d228916d20db5bcfad943882b12fe666add))
* **resolver:** stop cross-language and one-line-function false CALLS edges ([b659c1f](https://github.com/Kehl-io/nestweaver/commit/b659c1f920636ae35a134c7a38ac70ec291fa99b))
* root only Node-loadable files from npm entry patterns and list manifest files once ([d309b2f](https://github.com/Kehl-io/nestweaver/commit/d309b2f5456e4bb7ec9ae2f8637690f1b4699ec2))
* **server:** retry a settings-only config change whose queueing failed ([c08c83d](https://github.com/Kehl-io/nestweaver/commit/c08c83dd68580d658a4736dd4bc2a1555ce05b9d))
* **setup:** write the Devin MCP registration to .devin/mcp_config.json ([236dd8e](https://github.com/Kehl-io/nestweaver/commit/236dd8e8c04b3d58aedcfdd31edd95c3dc4f4b87))
* **watcher:** keep disclosing and recovering unwatchable directories under notify 9 ([056c3b3](https://github.com/Kehl-io/nestweaver/commit/056c3b3374a453e23d6385d1adfa78c87a5c0207))
* **web:** count a tag's notes exactly as they are listed and document the tag filter ([9e64ced](https://github.com/Kehl-io/nestweaver/commit/9e64ced2444aa9c289b367b64bf0cd4d0220a518))
* **web:** keep header search and footer usable at phone width ([e0bcbed](https://github.com/Kehl-io/nestweaver/commit/e0bcbed99bc5f57ae1ff0a2b008b507029db45bd))
* **web:** list a tag's notes with a direct query so the tag view works on large vaults ([44dd0ec](https://github.com/Kehl-io/nestweaver/commit/44dd0ec22182cbad5df75e00bbf153552b63d458))
* **web:** reject a canvas or presentation PUT whose body id differs from the URL id ([941bbcb](https://github.com/Kehl-io/nestweaver/commit/941bbcbca273b18bfcdd8eeeea070064b1bd7608))
* **web:** show a selected tag and its notes instead of Not found ([36cf6f4](https://github.com/Kehl-io/nestweaver/commit/36cf6f491ed961b7cfcd63757391876564a906f9))

### Dependency updates

* Update Rust dependencies (clap, owo-colors, jsonschema 0.63, anyhow, tree-sitter-c-sharp 0.24, tree-sitter-php, tree-sitter-scala, comrak 1.2, lru, cc, ignore, notify 9, globset, tokio-rustls-acme 0.11) and the pinned GitHub Actions tool installer; the database engine stays at LadybugDB 0.22.3 ([18e8ce2](https://github.com/Kehl-io/nestweaver/commit/18e8ce29a52a41fbb060e075883c944850b9545c))

## [12.2.9](https://github.com/Kehl-io/nestweaver/compare/v12.2.8...v12.2.9) (2026-11-25)


### Dependency updates

* Update cc, clap, comrak, jsonschema, lru, tokio-rustls-acme, and walkdir ([ebe3599](https://github.com/Kehl-io/nestweaver/commit/ebe35994ad7602955c02119594608b318a7576a3))
  The ACME client and public TLS listener share an explicit ring provider.
  [PR #560](https://github.com/Kehl-io/nestweaver/pull/560)
* Update the pinned GitHub Actions tool installer ([76fa46f](https://github.com/Kehl-io/nestweaver/commit/76fa46f0416a598c95e28d3199683796238fb7bc))
  [PR #559](https://github.com/Kehl-io/nestweaver/pull/559)

### Upgrade notes

Back up with the previous binary before upgrading. 12.2.9 retains resolver
generation 24, parsed-cache version 18, Markdown derivation 4, and LadybugDB
0.22.3 storage format 49. A current 12.2.8 graph can be opened directly.
Run `stale-check` and force-index any repository reported as
`outdated_resolver`. Refresh a vault if the daemon still reports that it
needs refreshing after startup.

## [12.2.8](https://github.com/Kehl-io/nestweaver/compare/v12.2.7...v12.2.8) (2026-11-22)

### Highlights

* Reuse lexical information while parsing Rust pointer types and nested
  macros, and share source parsing across inline symbol bodies.
* Read unchanged declarations with same-line annotations, PowerShell return
  types, and Elixir module attributes.
* Parse CRLF note frontmatter and extract links and tags from Markdown prose
  while ignoring code, HTML comments, and math.

### Upgrade notes

NestWeaver 12.2.8 uses resolver generation **24** and parsed-cache version
**18**. Cache 18 reparses changed parser queries, while generation 24 marks
existing graph rows stale. Run `nestweaver index --repo <path> --force` once
per repository after upgrading to rebuild stored symbols and CALLS edges.
Pascal declaration spans, SystemVerilog function and task spans, and some
Objective-C and SQL symbols change. Rust UIDs stay stable. Rust module paths
can add or correct CALLS edges, with workspace crate aliases inferred from
conventional crate directory names.
SQLite trigger grammar failures also disclose a partial-parse warning while
keeping symbols recovered before the trigger error available.

Markdown derivation version **4** updates eligible vaults on daemon startup.
If a vault still reports that it needs refreshing, run
`nestweaver brain refresh <vault>` with its usual configuration and database.

### Bug Fixes

* **deps:** patch Quinn versions flagged by RustSec ([dc98e25](https://github.com/Kehl-io/nestweaver/commit/dc98e256f53ddbfa0fe365f1c47acd34d840ece9))
* **deps:** upgrade url for RUSTSEC-2026-0592 ([b65bbde](https://github.com/Kehl-io/nestweaver/commit/b65bbde668b8dd4d7642b568f9a090ba3eed33b4))
* **engine:** ignore quoted header delimiters ([2635e73](https://github.com/Kehl-io/nestweaver/commit/2635e7347ab955487080f98a28fe8b1b4ca2825c))
* **engine:** preserve alias lookup key type ([b4b2686](https://github.com/Kehl-io/nestweaver/commit/b4b268631dfb868d177975a3030d23202446ee4c))
* **engine:** preserve destructured header names ([6483003](https://github.com/Kehl-io/nestweaver/commit/64830032f4f11322a4bf616b63c453a0bfb93774))
* **engine:** restrict source name checks to headers ([c441075](https://github.com/Kehl-io/nestweaver/commit/c441075ab3840159e1f505d066def043f2c293a1))
* **engine:** validate declaration after annotation groups ([311e798](https://github.com/Kehl-io/nestweaver/commit/311e798c3bc7a94faaaa18a62be0210893db9621))
* **index:** preserve partial SQL warnings across cache loss ([f51c502](https://github.com/Kehl-io/nestweaver/commit/f51c50236db007393e05ac1ae473154cb19a2d91))
* **index:** preserve resolver coverage during Cargo alias edits ([72e9e17](https://github.com/Kehl-io/nestweaver/commit/72e9e1709ed3ac8f5ff28506eac4465a9f203276))
* **index:** report partial SQL coverage on warm full indexes ([a691889](https://github.com/Kehl-io/nestweaver/commit/a6918895f9fa793e549f77ccf9ce9fb345852183))
* **index:** verify SQL coverage when diagnostic provenance is absent ([72342a0](https://github.com/Kehl-io/nestweaver/commit/72342a0e73b2c2d6dd91fb65c59a49c02f4d522f))
* **mcp:** reject unexpected registry server fields ([47c1927](https://github.com/Kehl-io/nestweaver/commit/47c1927ac29942b2b84366510a33b70f0c413d5e))
* **parser,resolver:** repair query captures and Rust module paths ([44a496d](https://github.com/Kehl-io/nestweaver/commit/44a496d593cf4b44326dfcf13a4c11f60f5cef38))
* **parser:** mark private Elixir guards private ([5dee914](https://github.com/Kehl-io/nestweaver/commit/5dee914ffdb84294ae0db64d7eca2ba9add7cf55))
* **resolver:** preserve proven Rust path receivers ([4972021](https://github.com/Kehl-io/nestweaver/commit/49720216c61b2171369278e8145b8b8f0668249b))
* **resolver:** reject ambiguous Rust module targets ([2eae533](https://github.com/Kehl-io/nestweaver/commit/2eae5339877f1cba45d0e87b474dbb7bd19ecddb))
* **resolver:** require caller-relative or imported module paths ([e45048a](https://github.com/Kehl-io/nestweaver/commit/e45048a77accf92ecb221143ce197da7f320c17a))
* **resolver:** validate scoped imports and conventional crate aliases ([e124f30](https://github.com/Kehl-io/nestweaver/commit/e124f303b891aaf549b6011ad741071d48720f9e))
* **resolver:** verify root Rust library qualifiers against Cargo ([c0e6050](https://github.com/Kehl-io/nestweaver/commit/c0e60509a0378c428a75bf9efbf7517bcee09d38))
* satisfy parser and source-reader lint checks ([053af7f](https://github.com/Kehl-io/nestweaver/commit/053af7f326655ab55b56a31284461612a4eabeee))
* **sql:** disclose partial SQLite trigger coverage ([2fbc782](https://github.com/Kehl-io/nestweaver/commit/2fbc78238ded01c350febe221d86d442275e08d9))
* **store:** preserve existing WAL quarantine artifacts ([aef0921](https://github.com/Kehl-io/nestweaver/commit/aef0921fcb47dc8c4b526de9d7727543a38b0284))
* **store:** require exact live impact symbol hydration ([11ea01b](https://github.com/Kehl-io/nestweaver/commit/11ea01b65059b3b7c08b2187cb67ed070331362b))
* **vault:** preserve CRLF frontmatter and Markdown prose boundaries ([bdb53d7](https://github.com/Kehl-io/nestweaver/commit/bdb53d7b7d63cc88e99473b0006155b82b89609e))
* **watcher:** preserve manifest routing and scope Cargo resolver inputs ([eed46b3](https://github.com/Kehl-io/nestweaver/commit/eed46b33b4a0c35929e4581f9ff7d23cfea8088c))


### Performance Improvements

* **engine:** batch inline source reads by repository ([915d698](https://github.com/Kehl-io/nestweaver/commit/915d6983bcc55a832c7ed131621a3604b62f3804))
* **engine:** bound cached inline body sizes ([44194c2](https://github.com/Kehl-io/nestweaver/commit/44194c2ec96289319d3f66159660e127fe7510c1))
* **index:** skip partial cache lookup without SQL ([6c6fee4](https://github.com/Kehl-io/nestweaver/commit/6c6fee4b6c28588c5ffea489d2bac0aff8564059))
* **parser:** discard temporary origin ranges ([ccc177f](https://github.com/Kehl-io/nestweaver/commit/ccc177fa37d3ef6005b4a87f5264fd18b2fb8a94))
* **parser:** index Rust pointer origins once per parse ([3492f2f](https://github.com/Kehl-io/nestweaver/commit/3492f2fd53a3ac1b320c68c3c3e8f7f222959ecf))
* **parser:** index scoped pointer origin intervals ([6049eb8](https://github.com/Kehl-io/nestweaver/commit/6049eb89e5a883c588622711aa7a37d7705282a4))
* **parser:** reuse scope in nested Rust macros ([9f6b2ea](https://github.com/Kehl-io/nestweaver/commit/9f6b2eadf9114fdd4169084ff1776250fea212f7))
* **parser:** share pointer origins across type extraction ([dfe4444](https://github.com/Kehl-io/nestweaver/commit/dfe4444e149576defc71d78863cbc806e88ac609))

## [12.2.7](https://github.com/Kehl-io/nestweaver/compare/v12.2.6...v12.2.7) (2026-11-12)


### Bug Fixes

* **release:** locate vendored OpenSSL from Cargo build metadata so Rust 1.100's output-directory layout can build all four native packages.

* **algorithms:** iterate incoming edges without indexed range ([6c20f86](https://github.com/Kehl-io/nestweaver/commit/6c20f862a1a284d3962ae56024445e6d96487869))
* **deps:** align native source and invalidate old parser facts ([0a67bef](https://github.com/Kehl-io/nestweaver/commit/0a67befe742c6016e9fea1da9d88fe32dedd5790))
* **store:** preserve fractional ranks through artifact JSON round trips ([4cee56c](https://github.com/Kehl-io/nestweaver/commit/4cee56c626898e669ab59c4d0da2bd1bba818f9c))

### Upgrade notes

12.2.7 uses resolver generation **23** and parsed-cache version **17**;
12.2.6 used 22/16. After upgrading, force re-index every repository once with
`nestweaver index --repo <path> --force`, retaining the usual `--db` and
`--config` bindings. An unchanged incremental index can preserve old facts.
`stale-check` exits 2 until the resolver generation matches.

LadybugDB advances from 0.22.1 to **0.22.3**, retaining storage format **49**.
This patch adds a torn-WAL read-bounds fix without a new storage-format
migration. Stop the old daemon and save a backup with the previous binary
before installing. Keep that binary and backup for rollback; older engines
crossing storage format 47→49 cannot reopen the upgraded database. See the
[storage and rollback guide](https://github.com/Kehl-io/nestweaver/blob/v12.2.7/docs/guide/publication-rebuild.md#ladybugdb-022-storage-format-and-rollback).

Markdown derivation remains **3**. An otherwise current 12.2.6 vault needs no
blanket refresh for this release. Refresh affected vaults when crossing an
earlier derivation upgrade or when diagnostics request it. Installing the
package does not upgrade or re-index a live vault.

### Release details

- Scala grammar 0.26.9 recovers Scala 2 `given`/`enum` declarations, calls and
  return bindings; cache invalidation and a resolver bump also cover unchanged
  source. Tree-sitter advances to 0.27.2, UUID to 1.29.2 and openssl-sys to 0.9.118.
- Fractional PageRank scores survive JSON round trips exactly, preventing
  checksum rejection of valid artifacts. One-ULP payload changes still fail
  integrity validation; the artifact schema and checksum remain unchanged.
- Native source and ABI pins agree on LadybugDB 0.22.3. Equivalent iterator
  and Boolean cleanups satisfy Rust 1.100 Clippy without changing ranking,
  publication admission or vault-path matching.

Validation includes native Scala cache/graph upgrade regressions, exact-float
and tamper controls, complete parser/store/engine suites and a disposable
0.22.1→0.22.3 read/write/reopen→0.22.1 read witness. Historical ignored tests,
manual checkpoint soak and affected-host qualifications remain separate.


## [12.2.6](https://github.com/Kehl-io/nestweaver/compare/v12.2.5...v12.2.6) (2026-11-08)


### Bug Fixes

* **brain:** recover partial context and reconcile vault policies ([fca4fd4](https://github.com/Kehl-io/nestweaver/commit/fca4fd46cea79302b547aac68e7169a0754cb13d))
* **context:** preserve Related refresh and align export usage tests ([0559714](https://github.com/Kehl-io/nestweaver/commit/055971485d9ba24b5896690f671b039bb42dd82b))
* preserve ambiguity, bridge repair and folder scrolling ([adb724c](https://github.com/Kehl-io/nestweaver/commit/adb724c237ae81f1b9d7a2da63bcab29be4abf82))
* retain query database identity and historical Compare evidence ([15b27f0](https://github.com/Kehl-io/nestweaver/commit/15b27f01e1829a9da7b2d48277f89159029e90d0))

### Upgrade notes

12.2.6 uses resolver generation 22 and parsed-cache version 16; 12.2.5 used
21/15. Force re-index each repository once with `index --repo <path> --force`,
keeping the installation's normal `--db` and `--config` bindings. Plain
incremental indexing can skip unchanged graphs and does not replace this step.
Markdown derivation remains version 3: vaults already current on 12.2.5 do not
need a blanket vault refresh. When crossing an older Markdown derivation
upgrade, or when diagnostics request it, refresh each affected registered vault
with `brain refresh <vault>` using the same bindings.

LadybugDB remains 0.22.1, as in 12.2.5. Before upgrading, stop the old daemon and
save a backup with the previous binary. Earlier 0.21.2 storage format 47 can
migrate to 49 on a writable open; downgrading across that boundary requires the
old binary and pre-upgrade backup. See the [storage and rollback guide](https://github.com/Kehl-io/nestweaver/blob/v12.2.6/docs/guide/publication-rebuild.md#ladybugdb-022-storage-format-and-rollback).
Installing the package does not upgrade or re-index a live vault.

### Release details

* Keep useful ranked context when another input is ambiguous, with bounded per-input diagnostics preserved across MCP, CLI and two-tier composition; explicit tags retain tag resolution.
* Reconcile valid vault ignore-policy changes automatically and schedule repair of retained notes' code references after full replacement.
* Name the selected database in daemon-query storage diagnostics, preserve historical Compare export evidence and keep final file-tree rows reachable beneath selected-folder headers.
* Resolve anonymous JavaScript/TypeScript default callables to their own body-call owners and correct destructured-parameter component spans; this is not object-literal callable support.
* Verify all four exact native npm packages before publishing the launcher. Registry publication and clean-install verification still follow the protected release workflow.

Validation covers the scoped changes in the [original batch ledger](https://github.com/Kehl-io/nestweaver/blob/v12.2.6/docs/validation/retrieval-small-backlog.md), [database/Compare ledger](https://github.com/Kehl-io/nestweaver/blob/v12.2.6/docs/validation/diagnostic-and-compare-export.md) and [corrective review ledger](https://github.com/Kehl-io/nestweaver/blob/v12.2.6/docs/validation/pr543-review-corrections.md). Explicit affected-host, historical-measurement and future-publication qualifications remain; passing CI is not a universal regression guarantee.

## [12.2.5](https://github.com/Kehl-io/nestweaver/compare/v12.2.4...v12.2.5) (2026-11-06)


### Bug Fixes

* **auth:** accept the Bearer scheme case-insensitively ([8658553](https://github.com/Kehl-io/nestweaver/commit/8658553a16dbe8010f14eb887e2db1722dd6c6dc))
* **build:** align LadybugDB source pin with 0.22.1 ([e33884b](https://github.com/Kehl-io/nestweaver/commit/e33884b9998105273545c9128c1f3769c9c5eb83))
* **ci:** select OpenSSL 3 for native macOS builds ([3fad8aa](https://github.com/Kehl-io/nestweaver/commit/3fad8aa21bc0c7d728a373a05f241c881d44d500))
* **cli:** enter runtime before upstream status probes ([92630b9](https://github.com/Kehl-io/nestweaver/commit/92630b964cb720ef693d6ae2d8f7d7d2a38f7649))
* **client:** preserve live diagnostics during indexing ([2dd2eaa](https://github.com/Kehl-io/nestweaver/commit/2dd2eaa2d76cb10c4d3f687f5cb5e462f04cff57))
* close indexing and discovery regression gaps ([f7abf1a](https://github.com/Kehl-io/nestweaver/commit/f7abf1ac8b9291ba76f716f7ca27c195eabb1da2))
* **daemon:** find system-unit sockets across runtime candidates ([644e35d](https://github.com/Kehl-io/nestweaver/commit/644e35d8a1879f03aa90536ea2f2ced9bb43a90b))
* **daemon:** harden network binding, MCP limits, device flow, restore and socket paths ([86984bf](https://github.com/Kehl-io/nestweaver/commit/86984bfcf9b9dbc78d8f84d1a12d258e92efc8ad))
* **daemon:** make admin repo removal, config persistence, reload and webhooks correct ([07babc3](https://github.com/Kehl-io/nestweaver/commit/07babc384ac30d0dc0343a14b671295a24c01955))
* **daemon:** make indexing worker, scheduler and shutdown drain robust ([5b8d071](https://github.com/Kehl-io/nestweaver/commit/5b8d0712286d56a70bb9153669ff30c3066a6cd5))
* **daemon:** probe exact branch refs and recover a poisoned reaper queue ([ad2d0d1](https://github.com/Kehl-io/nestweaver/commit/ad2d0d13edb9990cb4354c427d080d1d9fb433a8))
* **deps:** adapt grammar queries and engine compatibility coverage ([87614ad](https://github.com/Kehl-io/nestweaver/commit/87614adbd4283bf599ca26b8056f66c5143986bb))
* **deps:** patch cmark and zip security advisories ([4f8ec4c](https://github.com/Kehl-io/nestweaver/commit/4f8ec4cadba270e47a3defda7e30ddd270708d9f))
* **deps:** preserve checkpoint diagnostics and align the lbug ABI guard ([6497770](https://github.com/Kehl-io/nestweaver/commit/6497770dccd69ec04d3f6e2fcb6cc51007742e9d))
* **engine:** bound full-refresh rescans and validate credential method ([178f5c4](https://github.com/Kehl-io/nestweaver/commit/178f5c402b53a468413837667aeea46f1663a37c))
* **engine:** close SSRF gaps, honor git credentials and clone root, poll concurrently ([1e0c100](https://github.com/Kehl-io/nestweaver/commit/1e0c10039a9b3ded8f907e83116308d6738b938c))
* **engine:** give the guide render skeleton a loadable credential method ([8723d7a](https://github.com/Kehl-io/nestweaver/commit/8723d7a862fc72cacc17c7ec8d9abe9c0f9f0529))
* **engine:** key schedule dedupe on repo id and canonical url and keep overrides ([bcd457d](https://github.com/Kehl-io/nestweaver/commit/bcd457d749519ed40b4ac5455ca7b24922bb4c17))
* **engine:** make server-mode bare-clone indexing match a local index ([2d56853](https://github.com/Kehl-io/nestweaver/commit/2d56853721ca70ba31b0b95868f58f6dd64d1509))
* **engine:** reconcile resolver inputs on watcher restart ([5af1b9e](https://github.com/Kehl-io/nestweaver/commit/5af1b9e7d2ba7e216034c1985c8bb9a165f53940))
* **engine:** track contained resolver config alias events ([8a14740](https://github.com/Kehl-io/nestweaver/commit/8a147408c4995a5437d1e44ab5548b029ee5dcc9))
* **engine:** update an existing poll schedule row instead of stacking duplicates ([1b91cd3](https://github.com/Kehl-io/nestweaver/commit/1b91cd3154854f8b051e5877108a1344f8316859))
* **federation:** harden upstream routing, health, TLS trust and discovery ([a50fe46](https://github.com/Kehl-io/nestweaver/commit/a50fe464aa79855ef62e3d6a4537ca65b2158f4d))
* **federation:** merge federated results by canonical identity, never by title ([83bf670](https://github.com/Kehl-io/nestweaver/commit/83bf670f2c47b5879ceacb7658278b2681c70370))
* **git:** preserve guarded credentials for lazy blob reads ([e77e493](https://github.com/Kehl-io/nestweaver/commit/e77e493b0085e5951282cf7abc461e2c01dc9bd8))
* harden indexing, routed reads and session ownership ([754b436](https://github.com/Kehl-io/nestweaver/commit/754b436eb31a42e89f2b2c09823a019c37c95f13))
* **index:** distinguish frontmatter document identities ([ff4429f](https://github.com/Kehl-io/nestweaver/commit/ff4429f391a923cb06588b758977660eccfa83e4))
* preserve peer mode and validate vault status summaries ([da697e9](https://github.com/Kehl-io/nestweaver/commit/da697e9b80f73d440f88c4713fe7a84ba781d831))
* protect web note reads and normalize search and MCP results ([96c357d](https://github.com/Kehl-io/nestweaver/commit/96c357de6e495cfeebd345c186c796c509025154))
* **server:** complete server-mode hardening and replica reads ([73acbbb](https://github.com/Kehl-io/nestweaver/commit/73acbbb517d6f8810094862a3677c9958fd5c7d2))
* **server:** harden indexing, federation, and replica reads ([62973bf](https://github.com/Kehl-io/nestweaver/commit/62973bf49ad285bd36001588d2573f6e50f00a89))
* tighten search limits and clarify CLI and web results ([0560315](https://github.com/Kehl-io/nestweaver/commit/0560315b8070fb090bec1e82d91a08181d3c63d9))
* **web:** preserve indexed notes, search truncation and keyboard actions ([806c13c](https://github.com/Kehl-io/nestweaver/commit/806c13c4c357519af89cba510d97f885579e4747))
* **web:** recover a poisoned job queue and harden admin auth parsing ([c874a06](https://github.com/Kehl-io/nestweaver/commit/c874a063f9145018d20971789f353edf96d065d6))
* **web:** recover a poisoned job queue and report unqueued repos on reload ([2f9ad95](https://github.com/Kehl-io/nestweaver/commit/2f9ad9551661bd0bfae70a6ecc3a302a37d482c8))

## [12.2.4](https://github.com/Kehl-io/nestweaver/compare/v12.2.3...v12.2.4) (2026-10-28)


### Bug Fixes

* **engine:** invalidate Scala caches with Rust dependency updates ([#526](https://github.com/Kehl-io/nestweaver/issues/526)) ([9f1aeed](https://github.com/Kehl-io/nestweaver/commit/9f1aeedd5c194bc6e412a9652c107edcd5b087ea))
* harden indexing, dependencies, and backup recovery ([#528](https://github.com/Kehl-io/nestweaver/issues/528)) ([c538ad0](https://github.com/Kehl-io/nestweaver/commit/c538ad0d1183035a9a3761238e57cf72ff84b605))

### Upgrade notes

Resolver generation 19 / parsed cache 13 require `index --repo <path> --force`
once per repository, with the installation's usual `--db` and `--config` bindings.
Refresh each registered vault with `brain refresh <vault>` for Markdown derivation
version 3. Plain incremental indexing does not migrate unchanged graphs.

### Release details

* Restore PHP function namespace and `use function` alias resolution across directories; conservatively refresh callers when declarations change.
* Repair selected-file metadata freshness across source, ownership and workspace changes.
* Resolve encoded Markdown URL paths and proven absolute paths within the originating vault.
* Recover interrupted restores using retry-owned write authority while preserving incumbents.
* Refresh frontend dependencies and CI dependency pins; patch the build-time Markdown parser to pulldown-cmark 0.13.5 for RUSTSEC-2026-0414.
* Add npm MCP ownership metadata and a version-matched `server.json` for a separately approved registry submission. Local MCP remains stdio with 43 tools (six in lite mode); installing a package does not index repositories or register a listing.

## [12.2.3](https://github.com/Kehl-io/nestweaver/compare/v12.2.2...v12.2.3) (2026-10-27)


### Upgrade notes

12.2.3 is a release-hardening update. It repairs Go receiver and lexical-scope
resolution, incremental call-edge recovery, backup/restore and publication
safety, authenticated device approval, Objective-C source reads, file-URI vault
watching, source freshness and embedding-model recovery. Crypto dependency
advisories are addressed without expanding the existing audit exceptions.

**Re-index every repository once with `nestweaver index --repo <path> --force`**
after upgrading: resolver generation is now 17 (12 in 12.2.2), and parsed cache
is 11 (previously 8). Preserve your usual database and config bindings. Then
run `nestweaver brain refresh <vault>` once per registered vault. A plain index
at HEAD can leave old edges unchanged; `stale-check` exits 2 until repaired.


### Bug Fixes

* address validation findings and fixture ownership ([c97a607](https://github.com/Kehl-io/nestweaver/commit/c97a607e950687fb54a16427f2ed3c75994e1ebc))
* bind compatibility metadata to admission witness ([1a6bb7e](https://github.com/Kehl-io/nestweaver/commit/1a6bb7e88d44004cbc1009dde18182e5ad27ec27))
* complete direct compatibility and vault refresh proof ([1b4f492](https://github.com/Kehl-io/nestweaver/commit/1b4f492472c465e11b236c334e1d8fbfc64e5e95))
* **deps:** clear crypto timing advisories ([be006b3](https://github.com/Kehl-io/nestweaver/commit/be006b332306ea22af3f8345152311add448825f))
* encode restored lock checksums consistently ([8e214f2](https://github.com/Kehl-io/nestweaver/commit/8e214f27fb899408e4149992953e1f9a0c5454c0))
* **go:** resolve remaining slice range receiver forms ([8a515ce](https://github.com/Kehl-io/nestweaver/commit/8a515ce4c695b4cfd6bfaf84db63b3c61f1881e0))
* **go:** resolve remaining slice range receiver forms ([#521](https://github.com/Kehl-io/nestweaver/issues/521)) ([8a515ce](https://github.com/Kehl-io/nestweaver/commit/8a515ce4c695b4cfd6bfaf84db63b3c61f1881e0))
* handle optional publication identities ([d12fe39](https://github.com/Kehl-io/nestweaver/commit/d12fe390d2ef20cd4769247419afeab947e79a6e))
* harden publication safety and resolver correctness ([68319bc](https://github.com/Kehl-io/nestweaver/commit/68319bceed815dbcea434ed324bf1b00230fccb1))
* harden publication, restore, and resolver correctness ([219b39f](https://github.com/Kehl-io/nestweaver/commit/219b39f98bf12ca3229a2d1a98574df37500378f))
* include authenticated device approval production assets ([5c0f5fa](https://github.com/Kehl-io/nestweaver/commit/5c0f5faaeefcee5e8816f8c24c56c6963e11f9ee))
* make interrupted restore ownership and finalization durable ([8b49646](https://github.com/Kehl-io/nestweaver/commit/8b496466051086a1609cc46c6e6099ecd0e77d56))
* **parser:** respect Go initializer and clause lifetimes ([#523](https://github.com/Kehl-io/nestweaver/issues/523)) ([2a89d37](https://github.com/Kehl-io/nestweaver/commit/2a89d37989c8a55652bb2f88da2b98cd77332869))
* preserve live restore incumbents without deletion authority ([9b2f7f8](https://github.com/Kehl-io/nestweaver/commit/9b2f7f81d873279604ac3b82a408b6e9b796fac5))
* repair code handling and streamline CI ([#520](https://github.com/Kehl-io/nestweaver/issues/520)) ([794149e](https://github.com/Kehl-io/nestweaver/commit/794149e5c9e6bc54131a6cdab9fc52689c60f980))
* repair Go inference, reads, approvals, and URI watches; trim CI ([794149e](https://github.com/Kehl-io/nestweaver/commit/794149e5c9e6bc54131a6cdab9fc52689c60f980))
* repair Go ranges, Objective-C reads, device approval, and URI watches ([33a6d2f](https://github.com/Kehl-io/nestweaver/commit/33a6d2fc99f9175f216457d5442566acbcb9b81a))
* **resolver:** infer remaining Go slice range forms safely ([94abe83](https://github.com/Kehl-io/nestweaver/commit/94abe8312ffdca97b44fc590ab78c0ec5cd657c2))
* **resolver:** initialize range evidence in prebuilt type environments ([53190f1](https://github.com/Kehl-io/nestweaver/commit/53190f1f8f32b7f5708387879e3f3e6a03e3841e))
* **resolver:** preserve exact Go owners during incremental resolution ([f2214a2](https://github.com/Kehl-io/nestweaver/commit/f2214a286bfd71c18d092c929b0d195ca2004436))
* restore Go edges, embedding recovery and source freshness ([#522](https://github.com/Kehl-io/nestweaver/issues/522)) ([657934e](https://github.com/Kehl-io/nestweaver/commit/657934e4a35c377cb59ea4442fa39804aae0a7e9))
* satisfy MCP conditional lint checks ([3cbb8c4](https://github.com/Kehl-io/nestweaver/commit/3cbb8c40224903ca72e4e9278f57d0ea60fd63f8))
* traverse restore inventories through directory descriptors ([26929a6](https://github.com/Kehl-io/nestweaver/commit/26929a6ae3aaecc84c8246a85c1b9cba4b46e1e2))

## [12.2.2](https://github.com/Kehl-io/nestweaver/compare/v12.2.1...v12.2.2) (2026-10-23)


### Bug Fixes

* address PR 501 review findings ([9646249](https://github.com/Kehl-io/nestweaver/commit/964624909f0ef5de427f1563facab090d1b93db6))
* **audit:** ignore zip extract advisories pinned by candle-core ([df31d1c](https://github.com/Kehl-io/nestweaver/commit/df31d1c3a5cfd7b951fa78aacf55119b141f581c))
* block fsmonitor execution in base_ref diffs; fail closed on unreadable resolver generations ([b64f2e2](https://github.com/Kehl-io/nestweaver/commit/b64f2e2f2c30e473f0a6d1a28276fe6b0e08e9ee))
* **cli:** accept project-context scope filters ([f70c640](https://github.com/Kehl-io/nestweaver/commit/f70c6408b7928be90c9deb7f1aa70ea783f0df8e))
* **cli:** add count-patterns --max-millis and exit 75 on truncated counts ([b44b05f](https://github.com/Kehl-io/nestweaver/commit/b44b05faff10979ceb891ba67b00ce8dd970bafb))
* **cli:** address review of the cli fix round ([b570a96](https://github.com/Kehl-io/nestweaver/commit/b570a96937bdce8877dac5a751907b86dd31abd2))
* **cli:** bind toml_edit Array positions before mutating the array ([5772b2a](https://github.com/Kehl-io/nestweaver/commit/5772b2a8b76a3c5b786a218e9cae7b668fc651c1))
* **cli:** disclose resolver metadata verification failures ([90f7cd6](https://github.com/Kehl-io/nestweaver/commit/90f7cd686dea7b869aa78a27010d184da9717839))
* **client:** stop naming a nonexistent systemd unit in the restart hint ([e7221bb](https://github.com/Kehl-io/nestweaver/commit/e7221bbd073b88f15c0e88516f0496a905015177))
* **cli:** keep the not-found exit when stderr is closed ([8420cc6](https://github.com/Kehl-io/nestweaver/commit/8420cc6c63593492ea9600bb93cbb413b99cd358))
* **cli:** phase-4 test fixes for the cli area ([df7703e](https://github.com/Kehl-io/nestweaver/commit/df7703e636507e08b237a9f8607bcd0ed9fe8fb7))
* **cli:** report live commits-behind from list-repos ([1b9a7dd](https://github.com/Kehl-io/nestweaver/commit/1b9a7dd6832596cfe8edeec30aa943aad091b5a2))
* **cli:** report pre-push-impact and argument mistakes as usage errors ([fca8f3b](https://github.com/Kehl-io/nestweaver/commit/fca8f3bb39819f6ab20fba09b2614c67031f736c))
* **cli:** scope affected-tests to the repository it diffed ([cd0f611](https://github.com/Kehl-io/nestweaver/commit/cd0f611395436816aa0eaf467ef250e67c77da44))
* **cli:** score repo-map generations from the opened database ([0514f60](https://github.com/Kehl-io/nestweaver/commit/0514f60b1c50468a0219bf86c3f15173450e1e30))
* **cli:** send the daemon absolute config and root paths ([ac46d70](https://github.com/Kehl-io/nestweaver/commit/ac46d70e534cd8d279b225f60229874e30c9cc62))
* **cli:** setup review — no writes through escaping dir links, foreign entries keep their config ([9fa0ea0](https://github.com/Kehl-io/nestweaver/commit/9fa0ea04d45a8c34d185efc41fb995867e30292e))
* **cli:** setup writes Kiro/OpenCode registrations where they are read; Cline prints instead ([87cec84](https://github.com/Kehl-io/nestweaver/commit/87cec84706af07a624de84024649e5c76c5085bd))
* close forged git-dir layouts and disclose unrestored committed sources ([2eaca0a](https://github.com/Kehl-io/nestweaver/commit/2eaca0a26828c24fc0b5df30f96993f52477a9f5))
* close review holes in incremental index, sidecars, and drain ([34254d1](https://github.com/Kehl-io/nestweaver/commit/34254d13005217ba205ec5f2bbb06caf2d41d3a9))
* **daemon:** cap set_extension key and value sizes ([2d99cd3](https://github.com/Kehl-io/nestweaver/commit/2d99cd3bdd4cc9a32c7b92510a944f3ee928ec2a))
* **daemon:** clear a stale code-watcher warning and name its own restart ([1cf7d0a](https://github.com/Kehl-io/nestweaver/commit/1cf7d0a493f64a7fd96b4bcf9319ef04d4f6f4e9))
* **daemon:** keep repo-filter classes on contract drift and service summary; pin PatternCount truncation fields ([376430d](https://github.com/Kehl-io/nestweaver/commit/376430da63b25181bfc17fe1931fb207c05fe095))
* **daemon:** prune_stale keeps sources whose root cannot be checked ([015e609](https://github.com/Kehl-io/nestweaver/commit/015e6094ed3df3835cb1f7ac22c76eec55eb7ea6))
* **daemon:** record last_indexed_at after a vault index ([a5a6fd3](https://github.com/Kehl-io/nestweaver/commit/a5a6fd3f3a2f899d67fdc3e73243c1e9574526c0))
* **daemon:** stop a vault watcher when its vault is removed ([f87029e](https://github.com/Kehl-io/nestweaver/commit/f87029ef27a418ce5cc0449d5d528db31a1e8b44))
* **deps:** bump rustls-webpki and webpki roots for new advisories ([29c1a01](https://github.com/Kehl-io/nestweaver/commit/29c1a011c3956221252feaec7e02b07ced2d8f81))
* **deps:** clear Security Audit on main ([646f3e4](https://github.com/Kehl-io/nestweaver/commit/646f3e43db8b7ad1dd6ef5ec9a2ef425730c0078))
* **docs:** match publication rebuild's cancelled-operation contract ([77ad277](https://github.com/Kehl-io/nestweaver/commit/77ad277fd16b2a3cb36d509aa8b6ba426da62fc1))
* **engine,mcp:** preserve source coverage and validate live Git diffs ([a0ae0ce](https://github.com/Kehl-io/nestweaver/commit/a0ae0ce06ad5c27e045c920889e387f6d955e0cb))
* **engine:** address durability review findings ([2c26200](https://github.com/Kehl-io/nestweaver/commit/2c2620032d276cfa376b1fccfb745dde78fc18f5))
* **engine:** anchor Dart `new` captures and cover Scala applied types ([711f4cf](https://github.com/Kehl-io/nestweaver/commit/711f4cff41844692a0129a127c73ce52cdc6e358))
* **engine:** bound unresolved seeds echoed into gRPC status ([631e494](https://github.com/Kehl-io/nestweaver/commit/631e4945840de2dbba8440fd6bd245ee08de84fc))
* **engine:** bump resolver generation to 12 for package-based import resolution ([b0adc9f](https://github.com/Kehl-io/nestweaver/commit/b0adc9f23bc65bdd7a171db870d49eb7dd3d24e6))
* **engine:** compile the vault-name marker test without Debug on result types ([06ce0d6](https://github.com/Kehl-io/nestweaver/commit/06ce0d66034b3e4c4e0d3200dc06694c532154c5))
* **engine:** disable fsmonitor with an empty value on every Git version ([9e5afdc](https://github.com/Kehl-io/nestweaver/commit/9e5afdc8fb1938cd122df3853e81d42c71fc67a8))
* **engine:** disclose an unlistable commit tree on daemon indexes ([f6e3a1d](https://github.com/Kehl-io/nestweaver/commit/f6e3a1dca54eb9f93bf1f55c3620bf3ce2759759))
* **engine:** disclose rather than fail unverifiable unchanged-SHA coverage ([9746407](https://github.com/Kehl-io/nestweaver/commit/974640784bfb884c8fb67f3ea0b9c9f0bebaa0d6))
* **engine:** flag an uncountable commit distance in the repo listing ([e1b6612](https://github.com/Kehl-io/nestweaver/commit/e1b661258f2a09b9317fdf4d8acd8edeabcbb62a))
* **engine:** Go module context on single-file passes; one Go package index per survey ([cca8cfa](https://github.com/Kehl-io/nestweaver/commit/cca8cfaea9dd591944c76d9340405f1dfe2ad0ea))
* **engine:** isolate every git call that reads an indexed repository ([38420b9](https://github.com/Kehl-io/nestweaver/commit/38420b926e1353307e475d9c9b5db6e092dc777b))
* **engine:** keep auto-maintenance out of isolated Git calls ([20c674c](https://github.com/Kehl-io/nestweaver/commit/20c674c6eed6c7107ace5d41377d4c549c86bfef))
* **engine:** keep indexing when a committed source is unreadable ([fca7847](https://github.com/Kehl-io/nestweaver/commit/fca78473bb72901c8d15b801b6e27cac80eddefa))
* **engine:** keep tracked gitignored sources out of watcher batches ([74ad732](https://github.com/Kehl-io/nestweaver/commit/74ad7325c1cbe24dbccac9c27db510c8179c9714))
* **engine:** keep unreadable contract-language sources failing closed ([98ff02a](https://github.com/Kehl-io/nestweaver/commit/98ff02ae498d44fe106d27b4e2965f6ddd750780))
* **engine:** keep watcher ignore verdicts when one directory is unreadable ([e15f006](https://github.com/Kehl-io/nestweaver/commit/e15f006c6c179c2f903eb902bed5bc9612c5d5ed))
* **engine:** key skipped-note disclosure by vault ([da3e26c](https://github.com/Kehl-io/nestweaver/commit/da3e26c02c19251ca32b2920dd5e1ff6fb72b7ba))
* **engine:** match the walk's ignore rules in watcher batches ([e828efa](https://github.com/Kehl-io/nestweaver/commit/e828efa3432a6cf54b1acae7cc98ab50c2dc804c))
* **engine:** move blast_radius's Command import into its tests ([352f66f](https://github.com/Kehl-io/nestweaver/commit/352f66f97b970330309597046b61f3a3c89b2162))
* **engine:** re-resolve importers on a non-force full index ([0576a6e](https://github.com/Kehl-io/nestweaver/commit/0576a6eed91b1d99081bb4ef2f13b38020b4459c))
* **engine:** re-resolve importers when a deleted target is recreated ([bfa7a55](https://github.com/Kehl-io/nestweaver/commit/bfa7a5597a3f07077c3e3063c1005e3bcc4670ea))
* **engine:** reconcile durable WIP with merged Go import resolution ([b183507](https://github.com/Kehl-io/nestweaver/commit/b1835079c07c65af3b92637a5e1e53fe5477e243))
* **engine:** record HEAD after a source-free commit ([74cdc93](https://github.com/Kehl-io/nestweaver/commit/74cdc9344779920301d72186706e4002f720b9a3))
* **engine:** report read_symbols suggestions per not-found target ([c4078d1](https://github.com/Kehl-io/nestweaver/commit/c4078d1ca20426a1959462e7dbd9e2ba15b4972e))
* **engine:** republish files changed while the index waited ([f4052b1](https://github.com/Kehl-io/nestweaver/commit/f4052b156fac6171779eea33306213d408138013))
* **engine:** resolve Obsidian-link frontmatter relationships ([bd7b909](https://github.com/Kehl-io/nestweaver/commit/bd7b909c4264a066316ca38e08da67b270c76c9b))
* **engine:** restore missing sources before recording HEAD ([12b6287](https://github.com/Kehl-io/nestweaver/commit/12b62877662d334e2baf31e0cfb3fb4503fde8bb))
* **engine:** retire failed publications and honor ignored sources ([8f76ee7](https://github.com/Kehl-io/nestweaver/commit/8f76ee70803ab0f0436b6f6f0b0bf422fc97ab07))
* **engine:** skip never-published bad specs on incremental index; report them degraded ([a173649](https://github.com/Kehl-io/nestweaver/commit/a17364948c5e9d3bd094c14a5fa473777d2720d2))
* **engine:** skip unreadable and vanished sources instead of failing the index ([a0d2189](https://github.com/Kehl-io/nestweaver/commit/a0d2189f54e4fb61a6d3f724e71451185cd9ed69))
* **engine:** stop isolated Git calls running repository fsmonitor and hooks ([42078c0](https://github.com/Kehl-io/nestweaver/commit/42078c08529f3e74de934dd16837556dcd399ea0))
* **engine:** treat a status code and its range as equivalent; pair only single path renames ([adaa402](https://github.com/Kehl-io/nestweaver/commit/adaa40271a33598a3b605d1078171433d3cd621c))
* **engine:** yield the write gate when a watcher owns publication ([d667d7d](https://github.com/Kehl-io/nestweaver/commit/d667d7dd9b30d250be06be41b3c281bfcdfaabab))
* **extensions:** write the sidecar compactly and refuse blank or bidi uids ([695d8dc](https://github.com/Kehl-io/nestweaver/commit/695d8dcca35c48f67c52c7862c28311c79f35f30))
* **git:** keep isolated status/diff out of submodule working trees ([693edc3](https://github.com/Kehl-io/nestweaver/commit/693edc3d4d32155d18d21e851f6871ce03302b99))
* harden durability, watching, git isolation, MCP and CLI from the post-[#501](https://github.com/Kehl-io/nestweaver/issues/501) bug hunt ([832af81](https://github.com/Kehl-io/nestweaver/commit/832af8137c619cd67f68ea54559297baefc50295))
* **hooks:** blank both quote kinds in one pass; reject metacharacters in a legacy db word ([09781e2](https://github.com/Kehl-io/nestweaver/commit/09781e24ab2af43f3c4ea0036486d6677ff86bfd))
* **integrations:** end option parsing in hook commands; launcher reports SIGPIPE deaths ([33a023e](https://github.com/Kehl-io/nestweaver/commit/33a023ec888907fb4fb951245bd3e3ddd0b8acb3))
* keep post-yield indexes and repo listings honest ([72edbce](https://github.com/Kehl-io/nestweaver/commit/72edbcef72dfa89ca5c8cb3dcebf5c06216c2d9d))
* keep yielded indexes and repo-scoped diffs honest ([34f0d99](https://github.com/Kehl-io/nestweaver/commit/34f0d99b0e61a3b1806e6d30d322838e774c6742))
* **mcp:** accept ordinary layouts and make base_ref fixtures deterministic ([a6ca7bf](https://github.com/Kehl-io/nestweaver/commit/a6ca7bf156fed027606da77daf7e9d061713908a))
* **mcp:** accept submodule gitfiles only; keep refusing --separate-git-dir ([a0f8a55](https://github.com/Kehl-io/nestweaver/commit/a0f8a5584ff56e851cf9360e66d74d18f7dadb88))
* **mcp:** answer invalid UTF-8 on stdio with a parse error ([87bae11](https://github.com/Kehl-io/nestweaver/commit/87bae11bd36e60dfe5c9d18625e8a2062ce046eb))
* **mcp:** apply brain_memory_consolidate limit before applying proposals ([238613f](https://github.com/Kehl-io/nestweaver/commit/238613ff106d6c8ad0407b4eb034c9509f6fc4ce))
* **mcp:** bound context seeds and other client-supplied lists ([c977260](https://github.com/Kehl-io/nestweaver/commit/c977260762ac29b36ae02b7f490a60d8a5de987a))
* **mcp:** describe all four get_summary levels; cut guide purposes on word boundaries ([0109987](https://github.com/Kehl-io/nestweaver/commit/01099877aab9304b7b07472f1229a5eddde66586))
* **mcp:** diff affected-tests only in that repository ([cf11bfa](https://github.com/Kehl-io/nestweaver/commit/cf11bfae2ee945db109474e0f5d61cce227d2673))
* **mcp:** explain layout refusals only when Git metadata exists ([e6cd9c7](https://github.com/Kehl-io/nestweaver/commit/e6cd9c7c8a40d5789fc286de9362f411f6e9f02f))
* **mcp:** forward global safe.directory entries to inspection Git ([31a6222](https://github.com/Kehl-io/nestweaver/commit/31a6222600e1a08506621b4b4e94337745825884))
* **mcp:** inspect Git config without repository startup reads ([d88e781](https://github.com/Kehl-io/nestweaver/commit/d88e7814113c01196435d8acc73abe9a8edea422))
* **mcp:** isolate live Git inspection and resolver diagnostics ([be63e2f](https://github.com/Kehl-io/nestweaver/commit/be63e2f538efacfdd99f5efdd9da2e2d14949e5d))
* **mcp:** keep connected counters in step with output-budget cuts ([3d3e5f9](https://github.com/Kehl-io/nestweaver/commit/3d3e5f93182dc4a159235e389b5a7fa967aa6a6a))
* **mcp:** keep Git auto-maintenance and old-Git fsmonitor out of inspection ([a0f8b5b](https://github.com/Kehl-io/nestweaver/commit/a0f8b5b24066e5fe8d88c76b40f027b1a331839e))
* **mcp:** name detect_changes' symbol population changed_symbol_count ([846bdda](https://github.com/Kehl-io/nestweaver/commit/846bddabfe8211e332131bfa64cc939d786b08e9))
* **mcp:** name the repository affected-tests diffs ([f5766d7](https://github.com/Kehl-io/nestweaver/commit/f5766d77e19629ddd3337e481426aab0080c8ec8))
* **mcp:** neutralize Git filter drivers during racy-index inspection ([a7f52db](https://github.com/Kehl-io/nestweaver/commit/a7f52db96182491a817603741b5fe2d0263b3a60))
* **mcp:** parse commondir exactly as Git does ([a318db7](https://github.com/Kehl-io/nestweaver/commit/a318db796706dcf7774bcfce550318d33980389d))
* **mcp:** pass the new cancel argument in the count_patterns kinds test ([ac5dd05](https://github.com/Kehl-io/nestweaver/commit/ac5dd0530f21b9fbd2552d6062289bb9702bdcf7))
* **mcp:** pin core.hooksPath for affected_tests Git inspection ([f6c6b13](https://github.com/Kehl-io/nestweaver/commit/f6c6b13cef956752e168ca50d36d79a1c378212f))
* **mcp:** refuse affected_tests files with base_ref; name brain_diff git causes ([0fc33f9](https://github.com/Kehl-io/nestweaver/commit/0fc33f92f9efec514b9ba07ce058d7caea06353e))
* **mcp:** refuse ambiguous brain_remove_source targets across repos and vaults ([90b7b21](https://github.com/Kehl-io/nestweaver/commit/90b7b21b6fa2dffab929b188d3aef92f9e0fd830))
* **mcp:** refuse control-character source names and list poisoned ones escaped ([a51635a](https://github.com/Kehl-io/nestweaver/commit/a51635a720c4d7fdae35c536833bd8f927570607))
* **mcp:** refuse core.worktree gitfiles that borrow a foreign commondir ([997783e](https://github.com/Kehl-io/nestweaver/commit/997783e4a8c6e826120cd342cee146ef2e0f73e0))
* **mcp:** report a rejected memory consolidation instead of success ([f0351f6](https://github.com/Kehl-io/nestweaver/commit/f0351f6ee96ed28b306763a0e57149089b610478))
* **mcp:** resolve orphan-document vault names and report missing note sections ([c41b397](https://github.com/Kehl-io/nestweaver/commit/c41b397f9ee475f6d14acfa6e5e15abf60166382))
* **mcp:** resolve path-qualified note lookups without .md ([a665a2b](https://github.com/Kehl-io/nestweaver/commit/a665a2b27131b715617ef0a8f027f18177c0559e))
* **parser:** keep inline code text in indexed note titles ([137532c](https://github.com/Kehl-io/nestweaver/commit/137532c0b90384a3b52f4c2b13f21686f3abb0fb))
* post-[#515](https://github.com/Kehl-io/nestweaver/issues/515) regressions (resolver false edges, JVM precedence, submodule filters, watcher parity, count-patterns, hooks) ([5647fe3](https://github.com/Kehl-io/nestweaver/commit/5647fe3a0fb2f5dcea4f15cdebba8db243a821f5))
* release-readiness hardening (security, durability, indexing, CLI/MCP, integrations) ([ef91068](https://github.com/Kehl-io/nestweaver/commit/ef9106861d2bab14702a12a2a25aeb2771674212))
* **resolver:** a single-type import does not import nested types ([f8b6ac1](https://github.com/Kehl-io/nestweaver/commit/f8b6ac1b767cd99ad50b9f2950afaa483e7a9592))
* **resolver:** address resolve-calls review findings ([059dfcb](https://github.com/Kehl-io/nestweaver/commit/059dfcbe07bcd255cebecc30d935d624b20ccbe8))
* **resolver:** address resolve-imports review findings ([ef9bd2e](https://github.com/Kehl-io/nestweaver/commit/ef9bd2e1106fc341d713473f68282265260ec708))
* **resolver:** drop unused same_go_package; add go_imports to test graphs ([efa75b1](https://github.com/Kehl-io/nestweaver/commit/efa75b1ce842803b5e032a0a4a31f7ee2ea5344c))
* **resolver:** end a go.mod block without holding its borrow; rustfmt ([d67da21](https://github.com/Kehl-io/nestweaver/commit/d67da21b91dfc9eb230d2bb1d11ce3de17d8a81a))
* **resolver:** finish call-receiver typing and return-type extraction ([5002a9d](https://github.com/Kehl-io/nestweaver/commit/5002a9d24d40ae51fccdd469a0c791792718e9d7))
* **resolver:** JVM import precedence and go:build ignore files ([f2eea7d](https://github.com/Kehl-io/nestweaver/commit/f2eea7dd7869380b8dc2a17fc69839f5fb9e28f6))
* **resolver:** same-package Go visibility survives unknown package clauses ([208a283](https://github.com/Kehl-io/nestweaver/commit/208a283d84771ee733f354b1a1b9df49abe5f508))
* **resolver:** stop the unique-method fallback linking through library return types ([dc87bb4](https://github.com/Kehl-io/nestweaver/commit/dc87bb4839c0f689a4198787e4df02cca8d21031))
* review findings for the backlog branch (git-dir validation, restore disclosure, tests) ([fc08261](https://github.com/Kehl-io/nestweaver/commit/fc082617d1130213637d9c5b2b55bc9cae07d2e3))
* **sec:** address review of the security fixes ([6a6b0fc](https://github.com/Kehl-io/nestweaver/commit/6a6b0fc05c94ddaafb9d9d11fcfd156b17182829))
* **sec:** complete reader containment, test fixtures and instance-id checks ([a5940b1](https://github.com/Kehl-io/nestweaver/commit/a5940b1b3fba4c6b5badbcebcfbba882868030ff))
* **sec:** same --root containment on the direct and daemon routes ([5c2028c](https://github.com/Kehl-io/nestweaver/commit/5c2028c21b004af5e3f81159f88dc18d3623c4b8))
* stop indexing running repository fsmonitor and hooks; test-crate and restart-hint fixes ([71c72f3](https://github.com/Kehl-io/nestweaver/commit/71c72f3a49ec3f8c5bf76a5950c09935234300b0))
* **store:** count only prefilter rejections in regex scanned_candidates ([93119d9](https://github.com/Kehl-io/nestweaver/commit/93119d9ab353602b44a03a6cfea9b07776d37b04))
* **store:** do not call the live daemon an unexpected exit ([1687bca](https://github.com/Kehl-io/nestweaver/commit/1687bcaa3a629bf20b10883cbbcedbfb27b69d00))
* **store:** do not fail trigram publish when meta.json is briefly missing ([7ea063c](https://github.com/Kehl-io/nestweaver/commit/7ea063cc4385ba6fb0c468deaff5750f64af02eb))
* **store:** do not panic brain_search on a bare star exist query ([6ebe6e5](https://github.com/Kehl-io/nestweaver/commit/6ebe6e568bfb5930bf73fe613bfc3d4fea770726))
* **store:** refuse field-exists search queries as a usage error ([c665d77](https://github.com/Kehl-io/nestweaver/commit/c665d774528c369d3be59a402351718480bb9087))
* **store:** report a bulk COPY whose checkpoint failed as not written ([d43f2b7](https://github.com/Kehl-io/nestweaver/commit/d43f2b7e795e8385f5cbe14a5b5bd90c1fb52efe))
* **store:** search markdown headings and anchor regex per line ([ff653e6](https://github.com/Kehl-io/nestweaver/commit/ff653e6748fd38dc19d5ee7bf52f4f8067031601))
* **watch:** bound ignored-path churn, honour stop, reconcile ignore edits ([db9d8a4](https://github.com/Kehl-io/nestweaver/commit/db9d8a4e858e50b7a4dd83e3fa450e250d122628))
* **watcher:** keep edges of files a batch cannot re-parse; reuse the parse cache ([44f219a](https://github.com/Kehl-io/nestweaver/commit/44f219acc6f92cc2dacbf22c5eeff6aa63f8a620))
* **watcher:** resolve batches with the index's resolver so the graph matches a full index ([e65a337](https://github.com/Kehl-io/nestweaver/commit/e65a3373cda9de2bbff27350d69e495b71c035d3))
* **web:** disclose llm/query semantic limits without hiding engine errors ([d595299](https://github.com/Kehl-io/nestweaver/commit/d59529975c1518333216bf89df2102fa9b228f27))
* **web:** open /source files from the repository root, not from / ([9f1990d](https://github.com/Kehl-io/nestweaver/commit/9f1990d5a6374d215abecbad687ff59b35842e6e))
* **web:** stop claiming WASM runs queries in the browser ([d26e509](https://github.com/Kehl-io/nestweaver/commit/d26e5098aa58ac6d3457981416cb51472d809c38))
* **web:** strip leading frontmatter from the note preview ([8be2437](https://github.com/Kehl-io/nestweaver/commit/8be2437a89d3e2c6bd0173bbfb2771450f2281fe))

## [12.2.1](https://github.com/Kehl-io/nestweaver/compare/v12.1.0...v12.2.1) (2026-10-16)


### Features

* **mcp:** give every tool a real wire description and raise the catalogue budget to 40,000 bytes ([1eb9a2b](https://github.com/Kehl-io/nestweaver/commit/1eb9a2b9830df7455d9b420a4b04e6cbe8188465))


### Bug Fixes

* **cli:** exit 2 on feature, summary-target and expand misses; 64 on a bad summary level (B9, B6) ([d19380b](https://github.com/Kehl-io/nestweaver/commit/d19380be19c8b6e2267f743f7e98202f5c0cf8da))
* **cli:** keep pr-impact --repo ambiguous and malformed classes on every route (B4 review) ([87fb578](https://github.com/Kehl-io/nestweaver/commit/87fb578e060a3286b234db20e9935a57fa56495f))
* **cli:** resolve pr-impact --files against the working repo or --repo (B4) ([759b1bf](https://github.com/Kehl-io/nestweaver/commit/759b1bfc507f87c5cb079bee8fad207c4b3135a7))
* **cli:** show manifest recovery and the last watcher failure in brain status text (review Minor 10) ([9a8ba29](https://github.com/Kehl-io/nestweaver/commit/9a8ba29338fbcf55954ac1ca05e1766077123921))
* **daemon:** bound the manifest gate hold and refuse a persistently slow repo (I1) ([4f6f252](https://github.com/Kehl-io/nestweaver/commit/4f6f252e1cff8d23b0cfd6b4c78e8443e79d9b56))
* **daemon:** check the embedding pipeline once per pass and make is_empty O(1) (D5) ([cfb86ca](https://github.com/Kehl-io/nestweaver/commit/cfb86cabfe54457b21859d3ab2fb58cdf117b89d))
* **daemon:** give each manifest capture its own budget after the gate (D3) ([9e75053](https://github.com/Kehl-io/nestweaver/commit/9e75053dc5f21ce1f1bf522ee7e5e0f2d8075065))
* **daemon:** log the full error chain when a watcher exits (D4) ([3a83913](https://github.com/Kehl-io/nestweaver/commit/3a8391311937975e1d8ddbdee9c0097cdd8a2149))
* **engine:** disclose a replay stopped by a collision as a failed reconciliation (V1 review) ([ee776d8](https://github.com/Kehl-io/nestweaver/commit/ee776d8a7e0c4145eb27154c77641e86b1a3fa97))
* **engine:** expose dead-code walk_roots and gate the no-seed warning on it (M2 review) ([9accc13](https://github.com/Kehl-io/nestweaver/commit/9accc1328c3a1d53684f856904c0549b32e6ec97))
* **engine:** label module owners in the web top-symbols list, snapshot and Cypher export (R1, B5) ([57df3d8](https://github.com/Kehl-io/nestweaver/commit/57df3d8425f466b73ad22e1c79dfd443e257a5cf))
* **engine:** make a failed watcher batch recoverable instead of stranding notes (V1) ([73c38f0](https://github.com/Kehl-io/nestweaver/commit/73c38f0cf7842f35bc335462254f1d772f382ee6))
* **engine:** name a part-way watched batch correctly and re-queue its search docs (V1 review) ([c22bdcf](https://github.com/Kehl-io/nestweaver/commit/c22bdcf3617b696b7fafa41871f579f5336f40e6))
* **engine:** never drop a file-looking qualifier in read_symbols (I5) ([cd203a6](https://github.com/Kehl-io/nestweaver/commit/cd203a6805f19f6fcaab6dd9e180926945a69247))
* **engine:** release the write lease during watched-batch collision backoff (V1 review) ([adced27](https://github.com/Kehl-io/nestweaver/commit/adced27ed1f52f03b0e958aab6c3a2e9228a317f))
* **engine:** report a qualifier that names nothing as not found with suggestions (B1, M1) ([12c82e1](https://github.com/Kehl-io/nestweaver/commit/12c82e107c92ffeba30abf21cefd9ec88766a9c2))
* **engine:** scope dead-code entry_points and module_owner_roots to the repos filter (M2) ([56f3ae8](https://github.com/Kehl-io/nestweaver/commit/56f3ae8092b0aeeff5fa1bdcbfc27cbb02c87a75))
* **engine:** start no write transaction before the index holds its write gate (D2) ([00a75cf](https://github.com/Kehl-io/nestweaver/commit/00a75cf1a8d41a545eaf114ccf89920a32f427a4))
* **engine:** suggest typo matches and a named file's members in did_you_mean (M4) ([5748214](https://github.com/Kehl-io/nestweaver/commit/5748214c22519c0f04e9046ed809f5c652bd5db0))
* **investigate:** never save a bundle sampled under a live publication (I3) ([d11d942](https://github.com/Kehl-io/nestweaver/commit/d11d942d84f6504e637beb3287346d101a763fb2))
* **investigate:** report scope mistakes as user errors once and answer through a live watcher batch (V4) ([a9c9f6e](https://github.com/Kehl-io/nestweaver/commit/a9c9f6e794f5a7bff2fc6df200fbc7c94a3d0fcd))
* **mcp:** always keep a clusters page's first row so member continuation progresses (B2) ([43a8bbe](https://github.com/Kehl-io/nestweaver/commit/43a8bbeb7150f389c284fd05bab5a56513997803))
* **mcp:** disclose brain_impact rows cut by the output budget and send them once (M3) ([5ab35b5](https://github.com/Kehl-io/nestweaver/commit/5ab35b58b07518810e92bf7b0deac2999d907f22))
* **mcp:** reinforce only used results at terminal success (B3 review) ([da89d64](https://github.com/Kehl-io/nestweaver/commit/da89d64483afab7db397f1b8775c9efee50bd84e))
* post-12.1.0 regression fixes for daemon, vault watcher, ranking and lookups ([7d88735](https://github.com/Kehl-io/nestweaver/commit/7d88735ba7426ad38ed4a703057fde015563a862))
* **rankings:** apply interaction memory as a re-rank of reached nodes only (B3) ([8041ced](https://github.com/Kehl-io/nestweaver/commit/8041cedd8f6a967d83946ecf6cc62cf43a200943))
* **rankings:** keep code-only PageRank warm across code-link publications (D1) ([9861436](https://github.com/Kehl-io/nestweaver/commit/9861436ed840c818e6671fcb245b05b958d3d95b))
* **rankings:** re-save a warm PageRank sidecar after a code-link publication (D1 review) ([b086754](https://github.com/Kehl-io/nestweaver/commit/b0867548db51937a5ccdcf81c3e6d0c73c793e8d))
* **store:** keep definite corruption verdicts through transient phrases and a live daemon (I2) ([2be3b57](https://github.com/Kehl-io/nestweaver/commit/2be3b57c479fd1662da784043b755ac4659696e3))
* **store:** never report a transient condition as database corruption (V2) ([0bd46db](https://github.com/Kehl-io/nestweaver/commit/0bd46db568df2a1885287d1e230b975cbbc8c5aa))
* **web:** label module owners in JSON without renaming the shared Symbol (R1 review) ([175573d](https://github.com/Kehl-io/nestweaver/commit/175573d17a07552a3380d1f6c61cef5c0f224220))


### Performance Improvements

* **engine:** fetch the symbol table once per did_you_mean miss and per read (I4) ([be24a3a](https://github.com/Kehl-io/nestweaver/commit/be24a3a4703330f3f09534743e3b8b0edbde000b))
* **store:** reuse the prepared statement's write flag in the write observer (D2) ([36278bb](https://github.com/Kehl-io/nestweaver/commit/36278bba476654917499e64766c8218e36856a3e))


### Miscellaneous Chores

* release 12.2.1 ([f69c387](https://github.com/Kehl-io/nestweaver/commit/f69c3874c271d321a1357d496ecf6dcd6ac2d744))

## [12.1.0](https://github.com/Kehl-io/nestweaver/compare/v12.0.4...v12.1.0) (2026-10-15)


### Features

* **engine:** read_symbols on &lt;module&gt; returns the file's top-level code (nw-113) ([00191d1](https://github.com/Kehl-io/nestweaver/commit/00191d18bb059a746fbe136bb31b74e686f0aa42))
* **parser:** index .mjs, .cjs, .mts and .cts as JS and TS (nw-113) ([168ae3d](https://github.com/Kehl-io/nestweaver/commit/168ae3d7cca58c6319c8870368951d049bcd3b3b))
* **parser:** mint a &lt;module&gt; owner for calls outside every code-bearing span (nw-113) ([75c686e](https://github.com/Kehl-io/nestweaver/commit/75c686e84cbb531156ef8c97eb2d159311aa4fc1))
* **schema:** module_init entry kind and a shared code-bearing rule (nw-113) ([2e2691b](https://github.com/Kehl-io/nestweaver/commit/2e2691be21c7ed67be89756461cde81e5d54bca5))


### Bug Fixes

* **affected-tests:** report a top-level-code selection as selected_by (nw-113) ([ec59686](https://github.com/Kehl-io/nestweaver/commit/ec5968663fbfc5bc63c3e75b6ab4dd03c1c2fb1b))
* **blast-radius:** list top-level callees apart and keep them out of risk (nw-113) ([520a94b](https://github.com/Kehl-io/nestweaver/commit/520a94b186b52ae5c17192ed4ee2ba08a7f1660b))
* **cli:** brain context heading counts omitted owners like context (nw-113) ([e858d02](https://github.com/Kehl-io/nestweaver/commit/e858d0260a0ef51f713e2b0c5954fca14fadebe3))
* **cli:** context header says module owners are listed last (nw-113) ([1835a6a](https://github.com/Kehl-io/nestweaver/commit/1835a6af2e9221a64aeb32d2f02216536849116c))
* **cli:** give symbol, flow-trace and both contexts the impact did-you-mean (nw-113) ([11e184c](https://github.com/Kehl-io/nestweaver/commit/11e184cbc7126aff438fc13d81b618418810b8e6))
* **cli:** help names path::name specs, module owner lookup and token-budget truncation (nw-113) ([387a696](https://github.com/Kehl-io/nestweaver/commit/387a69613cc9ceb75fc8b317a1b601646fafb533))
* **cli:** label module owners path::&lt;module&gt; in symbol output and candidates (nw-113) ([d56775e](https://github.com/Kehl-io/nestweaver/commit/d56775eda89b071f684f7f79ea752446aac0b377))
* **cli:** name owners in context headings only when there are some (nw-113) ([a17e38c](https://github.com/Kehl-io/nestweaver/commit/a17e38c40cbc7e5b449e5c03f2172fa19a7634a5))
* **cli:** say a read-symbols body was truncated, not 0 dropped (nw-113) ([223ea84](https://github.com/Kehl-io/nestweaver/commit/223ea84af52af1206f11d663ac10bbf3072d3be6))
* **context:** keep real rows under the floor and disclose the cut (nw-113) ([101d8b8](https://github.com/Kehl-io/nestweaver/commit/101d8b88939019cf1b68b94f782787e8ac146c55))
* **context:** list the same three owners on every route (nw-113) ([4fcc84e](https://github.com/Kehl-io/nestweaver/commit/4fcc84e5275cc757e2aa3820b79d643552a96229))
* **context:** rank module owners last and cap them at three (nw-113) ([9fe58b2](https://github.com/Kehl-io/nestweaver/commit/9fe58b2f2c63c70b4ca33b0620de3b5f039be5e9))
* **context:** size the below-floor keep to the requested limit (nw-113) ([1118db9](https://github.com/Kehl-io/nestweaver/commit/1118db9ed053eedcb4c1d2b13c4666201cdc1e60))
* **daemon:** prune the authority registry in daemon gc ([6386874](https://github.com/Kehl-io/nestweaver/commit/63868746181dea57d949ff88c13f77652010d522))
* **engine:** affected-tests lists each test file once, in its best tier (nw-799) ([d8eee49](https://github.com/Kehl-io/nestweaver/commit/d8eee49f1a9b3e0c98a5d1c7e48ef828e373b009))
* **engine:** announce long CPU-budget waits so they do not read as a stall (nw-812 re-review N5) ([be7a9b2](https://github.com/Kehl-io/nestweaver/commit/be7a9b2fa45cef8dd45e31c892a58002b476dc2a))
* **engine:** budget index CPU over runningboardd's rolling 180s window (nw-812) ([b503f8d](https://github.com/Kehl-io/nestweaver/commit/b503f8d09a4381dffc901d32e3f79d80c9e2b025))
* **engine:** build type environments before taking the write gate (nw-812) ([cdd262d](https://github.com/Kehl-io/nestweaver/commit/cdd262d0a2e66e269e657ec018170ea22b8d607d))
* **engine:** bump resolver generation to 10 for block-scoped callables (nw-113) ([ea06af7](https://github.com/Kehl-io/nestweaver/commit/ea06af7397676fc4fcfa71aa588f278960cdcfdd))
* **engine:** bump resolver generation to 11 and parsed cache to 7 (nw-787) ([b050b01](https://github.com/Kehl-io/nestweaver/commit/b050b01c94c5113fdab323ca6fc3b94f98c4ea9f))
* **engine:** cap owner callers in symbol summaries (nw-113) ([86b88ae](https://github.com/Kehl-io/nestweaver/commit/86b88aea3ca580bf646bf37c0d2f3ed895077c8c))
* **engine:** ceiling and logging for direct-dependent re-resolution (nw-113) ([2765c33](https://github.com/Kehl-io/nestweaver/commit/2765c33a46af8a256b0891dd6de807f47cf644ea))
* **engine:** claim the write reserve per index until its write ends (nw-812 re-review N3) ([56c5f03](https://github.com/Kehl-io/nestweaver/commit/56c5f03ad873e33d2efb2d933d99c279f6268b71))
* **engine:** count a test file selected by its top-level code (nw-113) ([bb2e7d0](https://github.com/Kehl-io/nestweaver/commit/bb2e7d0390f63a609fc36995fc4c80a989c1ca8b))
* **engine:** dead-code header counts module owners on their own (nw-113) ([ae6cb2f](https://github.com/Kehl-io/nestweaver/commit/ae6cb2fb4c368696f268c20e429ae5719c26eacd))
* **engine:** diff impact ignores the module owner (nw-113) ([9033051](https://github.com/Kehl-io/nestweaver/commit/9033051d162fef9b3f7f43e6247a5762bc019495))
* **engine:** disclose dropped read-symbols qualifiers and fit ambiguity hints (nw-113) ([acf9aa7](https://github.com/Kehl-io/nestweaver/commit/acf9aa7ce99f6a48decb764e032da2d102a73713))
* **engine:** floor the opt-in index CPU budget at 12% (nw-814) ([e9af80d](https://github.com/Kehl-io/nestweaver/commit/e9af80d7bc7932be2df75ab89cb3901f49396945))
* **engine:** hide module owners from repo-map (nw-113) ([df039e8](https://github.com/Kehl-io/nestweaver/commit/df039e89db6dc57085a4d06a51495469ec045f47))
* **engine:** keep MEMBER_OF and type-aware this-calls in watcher passes (nw-113) ([39ea4d0](https://github.com/Kehl-io/nestweaver/commit/39ea4d0d15a8f00cd3050527f95a95d1b574a8f6))
* **engine:** keep module owners out of community detection (nw-113) ([1e693ff](https://github.com/Kehl-io/nestweaver/commit/1e693ff6f1ee82fd30a1826e05a09e5a8da7e462))
* **engine:** keep the module owner out of summaries and cluster names (nw-113) ([032e8a5](https://github.com/Kehl-io/nestweaver/commit/032e8a538818ee53da6b71de9f5ae03b5e2d44e0))
* **engine:** label and cap module owners in brain and feature context (nw-113) ([c51e093](https://github.com/Kehl-io/nestweaver/commit/c51e093020ddec1f4a3eeb331be244ee702e5055))
* **engine:** label owners in graphml, symbol json and file summaries (nw-113) ([3c62142](https://github.com/Kehl-io/nestweaver/commit/3c621426baf42b4bd99a4afeb195b25ccc8aeda5))
* **engine:** label the module owner file::&lt;module&gt; in Mermaid export (nw-113) ([f596de9](https://github.com/Kehl-io/nestweaver/commit/f596de9c34863783e8d952023045a8c44425048c))
* **engine:** let daemon shutdown interrupt index CPU-budget waits (nw-812 review I2) ([cffce4c](https://github.com/Kehl-io/nestweaver/commit/cffce4c94510b69f16c227ba7f96f1c3c3d9d67c))
* **engine:** line-owner helpers and name search skip the module owner (nw-113) ([7166b31](https://github.com/Kehl-io/nestweaver/commit/7166b31f08eb42c50384ccc0744a483f762c7b2e))
* **engine:** look up and label module owners by file (nw-113) ([e48a48a](https://github.com/Kehl-io/nestweaver/commit/e48a48ac8471b762ef3fb761a9ee17a13ac3fac8))
* **engine:** make the index CPU budget opt-in (nw-814) ([6fd7215](https://github.com/Kehl-io/nestweaver/commit/6fd7215d2a7aa1e1d56373ed3ebc574e87c4dca6))
* **engine:** make the index CPU budget process-wide (nw-812 review C1) ([258bb7e](https://github.com/Kehl-io/nestweaver/commit/258bb7eb3dbc2e1522198cc4270902b32e1d5c10))
* **engine:** mark detect-changes processes affected by top-level code (nw-113) ([97f59ec](https://github.com/Kehl-io/nestweaver/commit/97f59ec0ac28841cd38583f30f5c55530cf06f31))
* **engine:** member-of picks the enclosing same-named class; document generation 11 (nw-787) ([c8313b3](https://github.com/Kehl-io/nestweaver/commit/c8313b305510b287bb0847dd96d8235d0ea836b1))
* **engine:** Mermaid labels an owner by its repo-relative path (nw-113) ([2ddeae3](https://github.com/Kehl-io/nestweaver/commit/2ddeae3fcdb34f6e02665167b3f97a2fb2592b60))
* **engine:** module owners seed dead-code reachability (nw-113) ([55fc351](https://github.com/Kehl-io/nestweaver/commit/55fc351af1bd962046d5ff6f37745f417ed9cea3))
* **engine:** name owner processes by path; only calling owners are processes (nw-113) ([5e641c6](https://github.com/Kehl-io/nestweaver/commit/5e641c690c203d401e782460d55527e9dad8d812))
* **engine:** parsed cache 6 for the &lt;module&gt; owner (nw-113) ([9a41f39](https://github.com/Kehl-io/nestweaver/commit/9a41f39ef87423ff264ae92064c20a84226efda6))
* **engine:** read_symbols never adds the owner as a neighbour or relocates it (nw-113) ([006c003](https://github.com/Kehl-io/nestweaver/commit/006c0033949d7af3b0610ab94d032792e81b7ad8))
* **engine:** read-symbols truncates one symbol larger than the token budget (nw-804) ([b34c488](https://github.com/Kehl-io/nestweaver/commit/b34c48847a04d8ba2acac199bd8f81e99af6794c))
* **engine:** refill context lists when owners sink under the floor (nw-113 I1) ([c3f6dd3](https://github.com/Kehl-io/nestweaver/commit/c3f6dd3dd1d6c09a0b77f164ff135e99e279803f))
* **engine:** refill context lists with real symbols behind capped owners (nw-113) ([7904c18](https://github.com/Kehl-io/nestweaver/commit/7904c18712d8c073a175335757f7e4d3a5eff708))
* **engine:** report pr-impact on files that are only top-level code (nw-113) ([517e613](https://github.com/Kehl-io/nestweaver/commit/517e6131e1e5e70a048f764dd0ad3357dde19195))
* **engine:** reserve CPU headroom for the unthrottled write phase (nw-812 review C2) ([ad606b7](https://github.com/Kehl-io/nestweaver/commit/ad606b7c4425d4107142ff652f02f8b0f46779f7))
* **engine:** resolve qualified seeds in brain and feature context (nw-113) ([f3581b2](https://github.com/Kehl-io/nestweaver/commit/f3581b214a1869d20d61604b0302161dad43532d))
* **engine:** sample the CPU window between indexes (nw-812 re-review N1) ([6ac9da6](https://github.com/Kehl-io/nestweaver/commit/6ac9da6d7e422a464189eb4bc75833536387dd30))
* **engine:** skip already-listed nodes when refilling brain context (nw-113) ([abcbc78](https://github.com/Kehl-io/nestweaver/commit/abcbc78514eda3fdbdd5c3f6c77d48747820e931))
* **engine:** stop forced indexes stalling on the CPU throttle (nw-812) ([2724e0c](https://github.com/Kehl-io/nestweaver/commit/2724e0c20a2ea7603b91290d5cdc00b8dc82988c))
* **engine:** stop re-waiting when outside CPU saturates the window (nw-812 re-review N2) ([62b7b02](https://github.com/Kehl-io/nestweaver/commit/62b7b0258fd2b28879d89a86acb6ae4960cf4de7))
* **engine:** suggest path::name specs for a qualified miss (nw-113) ([86e5fae](https://github.com/Kehl-io/nestweaver/commit/86e5fae69976863eadc8dd6973d8e747be63809d))
* **engine:** the re-resolution cap never drops direct dependents (nw-113) ([2b6db18](https://github.com/Kehl-io/nestweaver/commit/2b6db18b7fc33b969061ec1f42da952838317eab))
* **engine:** tidy the nw-812 throttle review minors ([ce353d6](https://github.com/Kehl-io/nestweaver/commit/ce353d63ddbee800b414a93a3e05e329db58252f))
* **engine:** watcher re-resolution sees symbol-less barrel files (nw-113) ([7dce732](https://github.com/Kehl-io/nestweaver/commit/7dce732824fa8c0505e3d55318d0e40d8cf209e8))
* **federation:** carry module_owners_omitted through the context merge (nw-113) ([3bb1e92](https://github.com/Kehl-io/nestweaver/commit/3bb1e92e2115d54c5ce2f8c18aee341d80787d98))
* **federation:** re-apply the module owner cap after a context merge (nw-113) ([5d1582a](https://github.com/Kehl-io/nestweaver/commit/5d1582a73c3435810739a76f3eda54f639c6fb54))
* **impact:** module owners are not changed symbols or tests (nw-113) ([63f7185](https://github.com/Kehl-io/nestweaver/commit/63f71858119de713d0e9f7ee5bf20057abd03c9c))
* **investigate:** module owners are never entries; label owner neighbours (nw-113) ([c0ed377](https://github.com/Kehl-io/nestweaver/commit/c0ed3771fb03bb97cf0507708c6d158c8b6e1dca))
* **mcp:** describe path::name lookup and module owner rules in tool descriptions (nw-113) ([b08e5f1](https://github.com/Kehl-io/nestweaver/commit/b08e5f16d2aedf1182a08b63cc7ad033e8bbc3c5))
* **mcp:** label a module owner flow root by its file (nw-113) ([c0cd42e](https://github.com/Kehl-io/nestweaver/commit/c0cd42ea4a2c480f53203605536c574a70cc78d5))
* nested function scope, authority registry pruning, opt-in index CPU budget (nw-787, nw-789, nw-811, nw-814) ([1dd5c87](https://github.com/Kehl-io/nestweaver/commit/1dd5c8798177dc87f48f8e10f6cb1d600ad9a00d))
* **parser:** bare-parameter arrows are functions in .js (nw-113) ([0eec774](https://github.com/Kehl-io/nestweaver/commit/0eec77493532ede075bacdbc7f3ed07dbc58c621))
* **parser:** compile tree-sitter queries outside the global cache lock (nw-812) ([670dfaa](https://github.com/Kehl-io/nestweaver/commit/670dfaae775bed409c1e6928ae9d244a3eeaacf4))
* **parser:** generator functions are Function symbols in JS/TS (nw-791, nw-113) ([4ca955b](https://github.com/Kehl-io/nestweaver/commit/4ca955b5071b6172a0e35e2f9246618bb095add6))
* **parser:** generators scope their parameters and vars, and CommonJS generators are functions (nw-113) ([743fd07](https://github.com/Kehl-io/nestweaver/commit/743fd076f579b00b83ab9d4dcf3e9319ce36c2fd))
* **parser:** hoist ESM import bindings to the top of their scope (nw-803) ([5efc90d](https://github.com/Kehl-io/nestweaver/commit/5efc90dacc95d149dd619975e4c65613245470a6))
* **parser:** keep one-line module-level homonyms file-wide and widen strict detection (nw-787) ([44f2a1e](https://github.com/Kehl-io/nestweaver/commit/44f2a1e9bfb39c3d14145ae667a4122ac5340fd4))
* **parser:** key the compiled query cache by grammar so .ts and .tsx keep their type bindings (nw-805) ([a81eb15](https://github.com/Kehl-io/nestweaver/commit/a81eb15f1e697b2adaef582f5d1c86b9016712e2))
* **parser:** lowercase JSX tags never mint a module owner (nw-113) ([3cf5062](https://github.com/Kehl-io/nestweaver/commit/3cf50622f9f19abfa28b96f4c12382082435b81b))
* **parser:** no module owner for a broken file with no real symbols (nw-113) ([0147641](https://github.com/Kehl-io/nestweaver/commit/014764195f62371ec24c3d2bfd8a6b2de8c0d188))
* **parser:** one line-based rule mints the &lt;module&gt; owner (nw-113) ([fe06bbf](https://github.com/Kehl-io/nestweaver/commit/fe06bbfc80a6002805fdb8f2f4f723f8c8fbb148))
* **parser:** read export import x = require as a whole-module import (nw-113) ([d8e76c2](https://github.com/Kehl-io/nestweaver/commit/d8e76c21ec0a5a1dd323e68188803c3821b4702f))
* **parser:** record the visible region of nested function declarations (nw-787) ([876f0c4](https://github.com/Kehl-io/nestweaver/commit/876f0c4f7f66944b5e65cca2375152bcd051632e))
* **parser:** scope a bare arrow parameter to its arrow (nw-113) ([8d3c17c](https://github.com/Kehl-io/nestweaver/commit/8d3c17c97fea66410fa485ef2a00e9fe2f5edd26))
* **parser:** scope an expression-body arrow to the arrow (nw-113) ([922f186](https://github.com/Kehl-io/nestweaver/commit/922f186a87eecb9926700ba8ed3f22430162ac7b))
* **parser:** scope catch parameters and for-loop variables to their clause (nw-800) ([aaf3342](https://github.com/Kehl-io/nestweaver/commit/aaf33423e9d7ab1a7d9d10e5341e741e42795ed2))
* **read-symbols:** fit ambiguity hints and try shorter qualified readings (nw-113) ([2750c99](https://github.com/Kehl-io/nestweaver/commit/2750c99f08e5f61beb01d9a89a2537e6f7816cef))
* **resolver:** a block-scoped callable shadows an import only inside its block (nw-113) ([52c0421](https://github.com/Kehl-io/nestweaver/commit/52c0421c78054968427d04882bd2fcb1e0ac8c75))
* **resolver:** a function written above a require sees its binding (nw-113) ([1c75376](https://github.com/Kehl-io/nestweaver/commit/1c75376f9a31568d92d1159953f2b07247830c5e))
* **resolver:** a sibling's nested homonym no longer hides the caller's own (nw-113) ([0c1f298](https://github.com/Kehl-io/nestweaver/commit/0c1f29844d38356534194200a190539cc0c0270b))
* **resolver:** an import below a one-line function is module scope (nw-113) ([519da4c](https://github.com/Kehl-io/nestweaver/commit/519da4cb92415eb15350cedfaa61d76acf7d3e3c))
* **resolver:** attribute top-level and block-scoped calls correctly (nw-113) ([fec5c64](https://github.com/Kehl-io/nestweaver/commit/fec5c6483d8c77c11cec2b0ad0b2d083e226ecd6))
* **resolver:** bind a nested function only from its innermost function scope (nw-113) ([72ac16a](https://github.com/Kehl-io/nestweaver/commit/72ac16a43cc292d2e83d43af1558def7f101b982))
* **resolver:** bind TS import x = require() like an import (nw-801) ([c583821](https://github.com/Kehl-io/nestweaver/commit/c58382122443204f2648b8d0dedeef2ad14b133d))
* **resolver:** decide module-level declarators by symbol nesting and scope await using (nw-113) ([5172803](https://github.com/Kehl-io/nestweaver/commit/51728038237532ae6d11f07de272dc5b321e9377))
* **resolver:** let a block-local shadow an unresolved import in single-file passes (nw-113) ([5fb79a4](https://github.com/Kehl-io/nestweaver/commit/5fb79a4987d8827dedadc787bd72237c64cb53e9))
* **resolver:** let a nested function shadow an unresolved import in single-file passes (nw-113) ([5615479](https://github.com/Kehl-io/nestweaver/commit/5615479c7a84c0262be884d7f936a99bcc6c7c75))
* **resolver:** never bind an imported receiver's member to a same-file name (nw-113) ([710d463](https://github.com/Kehl-io/nestweaver/commit/710d4632a67e8d4fb275d5a838517da15b764d67))
* **resolver:** no sibling edge for a bare call rejecting a same-file method (nw-789) ([4809214](https://github.com/Kehl-io/nestweaver/commit/4809214c475c0712dfa89557912a08ab448953e4))
* **resolver:** only a symbol's own declarator scopes it (nw-113) ([fad9ded](https://github.com/Kehl-io/nestweaver/commit/fad9dedb278bf38c92ed4cd74ab9054e768396da))
* **resolver:** resolve module-format directory indexes and entry files (nw-113) ([51aaa25](https://github.com/Kehl-io/nestweaver/commit/51aaa2542be6e98a8a1d4c661171c33729bb6190))
* **resolver:** scope a declarator by its widest own binding (nw-113) ([060f654](https://github.com/Kehl-io/nestweaver/commit/060f654d024c22e0a251dc9588a58fc2d5e24b09))
* **resolver:** scope nested function declarations and never bind a bare call to a method (nw-787, nw-789) ([6fb5bbc](https://github.com/Kehl-io/nestweaver/commit/6fb5bbcfc21eb0dece1d7d599678a773f9c91cdd))
* **resolver:** scope only block-level declarators, leave assignment forms and module scope unranked (nw-113) ([f8f1bdd](https://github.com/Kehl-io/nestweaver/commit/f8f1bdd87863d99474ff2299e99e0c39d5b95408))
* **resolver:** the module owner sorts first in any input order (nw-113) ([6a17d57](https://github.com/Kehl-io/nestweaver/commit/6a17d5724d05731dfc09a2a2f04be215069ed33e))
* **resolver:** top-level calls are owned by the module, not a guessed function (nw-113) ([1b07531](https://github.com/Kehl-io/nestweaver/commit/1b0753137efe6edda97c204d6932f95f41cf644d))
* **store:** a qualifier naming no file or container is not found (nw-113) ([5b75dcf](https://github.com/Kehl-io/nestweaver/commit/5b75dcf8800ce640767e3468622125d814f7e79e))
* **store:** anchor real databases in the account registry; scope gc --db (nw-811) ([c5a6345](https://github.com/Kehl-io/nestweaver/commit/c5a63457eb70c3e7ce93781bd79a12872cd624b9))
* **store:** bound the below-floor tail of context PPR walks (nw-113 I2) ([a004139](https://github.com/Kehl-io/nestweaver/commit/a004139360a31714a875087b499446a175fb3a7e))
* **store:** make authority records self-describing and prunable ([f5f527d](https://github.com/Kehl-io/nestweaver/commit/f5f527d9769d562c2664f9aa0b837e8109765a90))
* **store:** narrow qualified lookups by file and container chain together (nw-113) ([7674e91](https://github.com/Kehl-io/nestweaver/commit/7674e91e362251c11e3fac44224fe15fed8956e0))
* **store:** never embed or vector-surface the module owner (nw-113) ([51a90e8](https://github.com/Kehl-io/nestweaver/commit/51a90e8c4f4e943bd3baa7507d81cd46c46e5173))
* **summaries:** name the module owner path::&lt;module&gt; in symbol summaries (nw-113) ([80da506](https://github.com/Kehl-io/nestweaver/commit/80da506946f0be31144b338161802ac9924eb676))
* **summaries:** skip owner-only files that import nothing (nw-113) ([7cc98bf](https://github.com/Kehl-io/nestweaver/commit/7cc98bf513e930597afbf7e63ce9a286a7096b30))
* **web:** label module owners in impact and file symbol lists (nw-113) ([31a13d7](https://github.com/Kehl-io/nestweaver/commit/31a13d782191a92077b52e782173677464ce3e8a))


### Performance Improvements

* **engine:** skip the transitive hop once direct dependents fill the cap (nw-113) ([eaa6c62](https://github.com/Kehl-io/nestweaver/commit/eaa6c62828b46358ee3a91ed50ba7a7d34d5ae02))
* **resolver:** index a file's scoped bindings once, not per candidate (nw-113) ([e034c65](https://github.com/Kehl-io/nestweaver/commit/e034c65f0a6164c57cd27f09124a3cdfd4506590))
* **resolver:** look up import bindings by name, not by scan (nw-113) ([e371c52](https://github.com/Kehl-io/nestweaver/commit/e371c52d669c8fb70b42e895036c126406dee242))

## [12.0.4](https://github.com/Kehl-io/nestweaver/compare/v12.0.3...v12.0.4) (2026-10-14)


### Bug Fixes

* **ci:** stop the release lockfile step failing silently when unchanged (nw-784) ([e07b1e4](https://github.com/Kehl-io/nestweaver/commit/e07b1e41de0821723dde9ba4f90611e56a8a025a))
* **daemon:** classify a database's supervision by its identity, not its spelling (nw-729) ([c6c590b](https://github.com/Kehl-io/nestweaver/commit/c6c590b4ea80ccb3508d407ff75cdd3773f10234))
* **daemon:** keep a restart from stranding the daemon on an unreadable agent (nw-729) ([6bfae35](https://github.com/Kehl-io/nestweaver/commit/6bfae35b0f6adc3bcbacaca1758fcfcdb324b64d))
* **daemon:** only an explicit start may rewrite an existing launch agent ([8b03c19](https://github.com/Kehl-io/nestweaver/commit/8b03c19ce3255d73f228060960877f593e3c1f2b))
* **daemon:** only an explicit start may rewrite an existing launch agent (nw-729) ([558192e](https://github.com/Kehl-io/nestweaver/commit/558192e32d19da477f05b9ea1439e8b5cad7f27a))
* **daemon:** review follow-ups for launch agent ownership (nw-729) ([ba5c82d](https://github.com/Kehl-io/nestweaver/commit/ba5c82d02555fe8431d8f402f5851a20ea7688b6))
* **deps:** update rustls for security advisories ([9e5a38c](https://github.com/Kehl-io/nestweaver/commit/9e5a38c0fb137537c0bfedab50d08729f63c53d2))
* **engine:** queue directory ownership changes so watchability recovers on macOS (nw-783) ([fa90d73](https://github.com/Kehl-io/nestweaver/commit/fa90d7341f5619274c3cc9f3d6fccab194e1e2e4))
* silent release lockfile failure and macOS watcher recovery flake ([7e72da6](https://github.com/Kehl-io/nestweaver/commit/7e72da6e74936265012f80953ecc92d07456c904))

## [12.0.3](https://github.com/Kehl-io/nestweaver/compare/v12.0.2...v12.0.3) (2026-10-14)


### Bug Fixes

* **cli:** admit a published database by its logical anchor (nw-779) ([7185b53](https://github.com/Kehl-io/nestweaver/commit/7185b534e3300405b0a2c96ca393a5f1b1ae6da7))
* **daemon:** follow a published anchor in preflights and lock probes ([d3a089a](https://github.com/Kehl-io/nestweaver/commit/d3a089a9bca5c3e049ed1605a837cc78da312d1f))
* **daemon:** keep live launch agents and published databases in gc (nw-781) ([04866f6](https://github.com/Kehl-io/nestweaver/commit/04866f6ab70e25908bda58a6d2f09b5e1546852d))
* **daemon:** supervise one database the same under every spelling (nw-729) ([06bcd29](https://github.com/Kehl-io/nestweaver/commit/06bcd29ffcd6e8872b421fa4bf7753cc2cc8d87a))
* treat a published database as present in gc, CLI admission and daemon supervision ([4988e16](https://github.com/Kehl-io/nestweaver/commit/4988e16c1b6bc3de22f579ba55c9323af4d903ec))

## [12.0.2](https://github.com/Kehl-io/nestweaver/compare/v12.0.1...v12.0.2) (2026-10-13)


### Bug Fixes

* **backup:** drain live connections before snapshot checkpoint ([aab4da8](https://github.com/Kehl-io/nestweaver/commit/aab4da86143e18ac8d71a7f625e3c44265a0f41d))
* **ci:** bound changelog uploads and seed complete Metal caches ([09e36d2](https://github.com/Kehl-io/nestweaver/commit/09e36d236e01069555daa5d699150b2cad7a51ab))
* **ci:** require runtime evidence for mutation canary helpers ([2c6de87](https://github.com/Kehl-io/nestweaver/commit/2c6de8712ec69beadf0fe42c7d2f1dca32fed4db))
* **ci:** use cargo-mutants subcommand for canary version probe ([b805795](https://github.com/Kehl-io/nestweaver/commit/b8057959eef77a5d4f42edcb93cbc1570149515b))
* **deps:** patch quinn-proto security advisories ([2fb0928](https://github.com/Kehl-io/nestweaver/commit/2fb092820efcd2f7445d141fec7fb6c18e2066d0))
* **deps:** update quinn-proto for security advisories ([6eff982](https://github.com/Kehl-io/nestweaver/commit/6eff98225a89df07c9a4fd4d03146d643cca323c))
* **release:** bind PR locator to stable branch head ([2e8f496](https://github.com/Kehl-io/nestweaver/commit/2e8f496e23a2500429dec49cc9656f8cf03b4aff))
* **release:** wait for exact release PR head convergence ([df84ca2](https://github.com/Kehl-io/nestweaver/commit/df84ca2f35779e2b13b394d0711b16a85ed2d23e))


### Performance Improvements

* **ci:** avoid duplicate native builds and speed migration fixtures ([5c01603](https://github.com/Kehl-io/nestweaver/commit/5c01603b8203487bcd069133384c06393fd0cb0e))
* **ci:** separate coverage and observe Metal builds ([f0b0d69](https://github.com/Kehl-io/nestweaver/commit/f0b0d69ea64853ad4507cb62f01a365f81282cd7))
* **store:** avoid forced checkpoints for incremental memberships ([2ec509d](https://github.com/Kehl-io/nestweaver/commit/2ec509d170699db18546cd543c02b8563682198c))

## [12.0.1](https://github.com/Kehl-io/nestweaver/compare/v12.0.0...v12.0.1) (2026-10-10)


### Bug Fixes

* address review feedback on backlog PR ([3cfb793](https://github.com/Kehl-io/nestweaver/commit/3cfb7935271e7434edefb72fc4f121c2668fa0eb))
* address unblocked NestWeaver backlog ([b723640](https://github.com/Kehl-io/nestweaver/commit/b723640c63ea2b91e828784f3a96b167ef928a43))
* address unblocked NestWeaver backlog ([054f4ac](https://github.com/Kehl-io/nestweaver/commit/054f4aced5496343b2e2e054fad55f52b3428412))

## [12.0.0](https://github.com/Kehl-io/nestweaver/compare/v11.0.1...v12.0.0) (2026-10-07)


### ⚠ BREAKING CHANGES

* Resolver generation advances from 8 to 9. After upgrading, run `nestweaver index --repo <path> --db <existing-db-path> --force` for each existing repository before stale checks or dead-code analysis. Parsed cache version 5 automatically reparses prior cached references during indexing.

### Bug Fixes

* **app:** discover published databases and forward selected config ([b4c7059](https://github.com/Kehl-io/nestweaver/commit/b4c7059aaf6eb4a821d4e203e1cc39e5779b408a))
* **app:** recognize CRLF configuration line boundaries ([7b13f5d](https://github.com/Kehl-io/nestweaver/commit/7b13f5d65e9a677f9273a81248943945a5ac56c0))
* **app:** retain logical publication aliases when selecting databases ([042b9b0](https://github.com/Kehl-io/nestweaver/commit/042b9b081c197ddd90f74bde4f5f6e8534c427ad))
* attribute imports to actual binding users ([5233ae6](https://github.com/Kehl-io/nestweaver/commit/5233ae65730f13afbe453827d6f7cb0388b0b84d))
* **cli:** preserve logical publication aliases in index targets ([9e6bc08](https://github.com/Kehl-io/nestweaver/commit/9e6bc0809addd027ad4dc8cef68345e5e78d5207))
* **cli:** resolve publication status to the logical journal root ([d69dace](https://github.com/Kehl-io/nestweaver/commit/d69dace53b948e814131daa609f02ff80d254c2b))
* **cli:** validate existing databases and honor pinned configs ([649546f](https://github.com/Kehl-io/nestweaver/commit/649546f0c0c9d62432c8921bc47adfbd2c543c03))
* keep context reads and UI health observations responsive ([4cee496](https://github.com/Kehl-io/nestweaver/commit/4cee496f0909a188d2a4dc0fa5caa2926346e290))
* make project retrieval bounded and deterministic ([b55723b](https://github.com/Kehl-io/nestweaver/commit/b55723b8ddb7f0983dcceabc6875e9a6d4d6cd82))
* **mcp:** enforce total error budget and describe exact project selection ([7eedb85](https://github.com/Kehl-io/nestweaver/commit/7eedb853faaae0fe9c07af2bb42145b337b9d852))
* preserve affordable project context categories ([728facc](https://github.com/Kehl-io/nestweaver/commit/728faccbe99476a5648f789aa4adb2f8184bb8dc))
* preserve context workspace read timeout classification ([97227f5](https://github.com/Kehl-io/nestweaver/commit/97227f569840202de8e0abf5eabc26ad8f87c636))
* preserve exact imported local export forwarding ([ff54c72](https://github.com/Kehl-io/nestweaver/commit/ff54c727e4f930f31e0e7552ce338d3d98e45cb4))
* preserve Rust associated calls and publisher-owned ranks ([6be7442](https://github.com/Kehl-io/nestweaver/commit/6be7442fd16e7372d8f5a4732ff5690808dc577a))
* preserve watcher repair debts and isolate freshness probes ([081988e](https://github.com/Kehl-io/nestweaver/commit/081988e7c3402f8675e81fb238aa1d5d982c77b9))
* reconcile watcher downtime and report local freshness ([35adf47](https://github.com/Kehl-io/nestweaver/commit/35adf471e396e8da648beef215ddb6c94c613bb2))
* **release:** accept actions app author for changelog dedupe ([155ef0f](https://github.com/Kehl-io/nestweaver/commit/155ef0f75f96c52d28def610b0f73e99a64d9831))
* repair resolution, indexing recovery and client review regressions ([bdefc33](https://github.com/Kehl-io/nestweaver/commit/bdefc33f60e75c3b402bbd80a4c51df62454f203))
* require exact public import names during resolution ([dbd0181](https://github.com/Kehl-io/nestweaver/commit/dbd0181b79a06aaa5da00402847c8543f7555e18))
* resolve delivery regression contracts and test fixtures ([34d01c0](https://github.com/Kehl-io/nestweaver/commit/34d01c07884ba62f5078f5151bb7e25ab64eb8bb))
* resolve sibling inline Rust types and reuse indexing evidence ([1957620](https://github.com/Kehl-io/nestweaver/commit/195762084374c22515a454b625c7cb2a18c0662e))
* **resolver:** avoid donating receiver types to composed expressions ([c45dae1](https://github.com/Kehl-io/nestweaver/commit/c45dae1ce5695693675deddc3cef2bbe6300931a))
* **resolver:** preserve direct parent type constructor calls ([fc45647](https://github.com/Kehl-io/nestweaver/commit/fc4564704d1caf51e902d3a2a3422d13aff01711))
* restore exact receiver provenance and complete tool summaries ([c3f72db](https://github.com/Kehl-io/nestweaver/commit/c3f72db1f5de8c68bd8574d18196cce0a5eaf4b1))
* restore precise callers and complete MCP note access ([5afa781](https://github.com/Kehl-io/nestweaver/commit/5afa781b953bedf487e827c7576936984226bc75))
* retain Rust macro method receiver evidence ([5e987c9](https://github.com/Kehl-io/nestweaver/commit/5e987c91a7172b87ea7c32d8c5829b2b03276895))
* retain UI listener when pidfile ownership is unknown ([30571a8](https://github.com/Kehl-io/nestweaver/commit/30571a87b4c06b7c48e716ea451c2fcab37125bc))
* satisfy required lint checks for user-pain delivery ([134bf37](https://github.com/Kehl-io/nestweaver/commit/134bf377f15afcbd67b1b29efa98f44fdbb4b1fb))
* **store:** narrow project membership compatibility errors ([20ca125](https://github.com/Kehl-io/nestweaver/commit/20ca12591d87b9c15d9a390c0a220cc20d721b44))
* **ui:** isolate detail inspection and scope repository catalogs ([6447d2d](https://github.com/Kehl-io/nestweaver/commit/6447d2d559fd713601c45c34b48b35c0b06e3194))
* **ui:** preserve scenes and refresh scoped evidence after commits ([ed246e3](https://github.com/Kehl-io/nestweaver/commit/ed246e3be17eec9f7559d0f7e3e3cdd404fc98a1))
* **ui:** retain active lens during Impact refresh ([21bfa17](https://github.com/Kehl-io/nestweaver/commit/21bfa17b06d2a21ea69e0505d7f48723034f10b6))
* **web:** bound workspace retrieval before hydration ([eb2c415](https://github.com/Kehl-io/nestweaver/commit/eb2c4158bc7ee6d6a8ecbf9beb87a6e0fd9489b7))
* **web:** classify native context interruptions as retryable timeouts ([e2e74c9](https://github.com/Kehl-io/nestweaver/commit/e2e74c924d647e1fc271e82942584a960f185eb5))
* **web:** preserve authoritative scoped top rankings ([e27892b](https://github.com/Kehl-io/nestweaver/commit/e27892b5c98c4abc9f9630261bb160fb3937e6ef))

## [11.0.1](https://github.com/Kehl-io/nestweaver/compare/v11.0.0...v11.0.1) (2026-10-05)


### Bug Fixes

* **backup:** refuse destructive restore and accept old sidecars ([b480009](https://github.com/Kehl-io/nestweaver/commit/b480009bc2c8a65640b660c115b316e7c3abd45c))
* **backup:** report recovery when a restore is refused ([74c4925](https://github.com/Kehl-io/nestweaver/commit/74c492513046a7dd30b5ab348a5d0ce4f62290c1))
* **daemon:** attach hidden launchd jobs and count session activity ([27c31f6](https://github.com/Kehl-io/nestweaver/commit/27c31f6f4a8580676a29d67903ceee474e44f457))
* **daemon:** avoid unused mut in linux socket candidates ([eb7f6bb](https://github.com/Kehl-io/nestweaver/commit/eb7f6bbe7fe719fb7c9acbcbfed13e4ef277eb9d))
* **daemon:** hold the write lock for requested trigram refresh ([4dc6183](https://github.com/Kehl-io/nestweaver/commit/4dc61836e8295b5ec1d0af54f0dd6344c166b7d4))
* **daemon:** report the launchd socket and drop dead watchers ([4423853](https://github.com/Kehl-io/nestweaver/commit/44238539d006accb301f8fed4d9ea4b93d90faa6))
* **index:** stop duplicating MEMBER_OF on incremental index ([fc613ab](https://github.com/Kehl-io/nestweaver/commit/fc613ab7190ea93daf107c9cb994784b257e79d9))
* refuse destructive backups and serialize trigram refresh ([37793e2](https://github.com/Kehl-io/nestweaver/commit/37793e216f38d811d537726528fb9f401c576c0f))
* **resolve:** stop false name matches on calls and cross-repo links ([f73b513](https://github.com/Kehl-io/nestweaver/commit/f73b513b7364cf53f57f19f9e7aa3e1427d78450))
* **vault:** refuse a second instance before the vault is committed ([b1fe204](https://github.com/Kehl-io/nestweaver/commit/b1fe20459c274b204767ec63840c83d6637ae08c))
* **watcher:** reconcile notes when a vault directory moves ([2a02457](https://github.com/Kehl-io/nestweaver/commit/2a02457143896acd09488f68f3492a9f54cdb4ca))
## [11.0.0](https://github.com/Kehl-io/nestweaver/compare/v10.3.1...v11.0.0) (2026-10-01)


### ⚠ BREAKING CHANGES

* **store:** Rebuild required. This release updates LadybugDB to 0.21.1, which changes how text keys are hashed. The on-disk format marker did not change, so NestWeaver now refuses to open databases built by earlier versions and prints `nestweaver::db_rebuild_required` with the exact command. Stop the daemon, run `nestweaver backup save <file>`, then `nestweaver publication rebuild --config <instance.toml>`. The old database stays in place until the new one validates. To roll back, reinstall the previous version and restore your backup. Do not open a rebuilt database with an older NestWeaver.

### Features

* **brain:** add refresh --json and --fail-on-skip (nw-196) ([75203d7](https://github.com/Kehl-io/nestweaver/commit/75203d7ee4870219c8580b3462d28e7677a6ade3))
* **projects:** list each project's member repos ([734df46](https://github.com/Kehl-io/nestweaver/commit/734df463bd3674c76d917aeb278fbc8c5dcfda2b))
* **store:** refuse databases built by lbug before 0.21 ([5503042](https://github.com/Kehl-io/nestweaver/commit/55030421cebdc1ddc4412d52ed3ea243a8e537de))


### Bug Fixes

* **analysis:** disclose unrelated resolver-stale repos instead of degrading ([61c1841](https://github.com/Kehl-io/nestweaver/commit/61c184159f8ef81933d86842f2aa90a9ca28c151))
* **analysis:** follow every chain of repo links to a changed file ([1a7eb44](https://github.com/Kehl-io/nestweaver/commit/1a7eb44f7bdc9f3c9446422e2def546466f10413))
* **app:** show why the daemon refused a database instead of an exit code ([c8dd6de](https://github.com/Kehl-io/nestweaver/commit/c8dd6de5eef62f06d9e281608bc6f819e255b0b5))
* **backup:** back up a pre-0.21 database before rebuilding it ([0e68b08](https://github.com/Kehl-io/nestweaver/commit/0e68b080a99c457935ea8a4b19845cfec4239bf3))
* batch 10 — retrieval correctness (parser shadowing, regex planner, server relink, manifests) ([c705c5d](https://github.com/Kehl-io/nestweaver/commit/c705c5d92b875a8e5019cf2d7bf5e09082f8559a))
* batch 8 — broken documented workflows and honest output ([92c6187](https://github.com/Kehl-io/nestweaver/commit/92c6187cf23dbed87b7239cc00c1f86212cc7a98))
* **brain:** name blocked vault paths, retry time and remedy (nw-694) ([85c3ee5](https://github.com/Kehl-io/nestweaver/commit/85c3ee5cd52de5834ce5cb5d78b92fb08f37795a))
* **brain:** print one unresolved-links line in doc-stats text (nw-554) ([e0da8d7](https://github.com/Kehl-io/nestweaver/commit/e0da8d77c3b73f24061313edc94a68bf961e2f36))
* **brain:** report brainignore-only vault skips as complete coverage (nw-196) ([52c32a6](https://github.com/Kehl-io/nestweaver/commit/52c32a62c99a259c89a21ed55a4954da95d7b4cc))
* **cli:** bound the cluster miss hint and correct the exit-code help ([f0a1429](https://github.com/Kehl-io/nestweaver/commit/f0a1429560037f4d350986d78d499b2d2a9a3c6c))
* **cli:** carry the investigate hint in brain context not-found (nw-511) ([6258ef5](https://github.com/Kehl-io/nestweaver/commit/6258ef5f69d92379b2ddd08c5f3ad54160412599))
* **cli:** classify cross-repo-refs --repo like every repo filter ([55b5bc8](https://github.com/Kehl-io/nestweaver/commit/55b5bc8c519fdb6f1a5d9e890a6238f7f46fd2f4))
* **cli:** classify every remaining repo filter and enum flag ([a5b63b2](https://github.com/Kehl-io/nestweaver/commit/a5b63b2254377ac6b285eaf119e09884466af7b8))
* **cli:** emit the mcp clusters envelope from clusters --json (nw-559) ([096d406](https://github.com/Kehl-io/nestweaver/commit/096d40620cdc5f0dd0a5996ddde5dc558155d482))
* **cli:** exit 1 for an oversized guide input and say a remedy once (nw-690) ([bd7d7c6](https://github.com/Kehl-io/nestweaver/commit/bd7d7c61b3f98982d620ebdcd394329d4b0085c3))
* **cli:** exit 1 when resolved symbols have no readable source (nw-539, nw-706) ([afbe16e](https://github.com/Kehl-io/nestweaver/commit/afbe16eacf27032c26ba0fe4f145482c62bb1e07))
* **cli:** exit 1 with unreadable_root for a bad read-symbols --root (nw-539) ([42018cf](https://github.com/Kehl-io/nestweaver/commit/42018cf06593e782a0877d54f9070ec7b1cd841e))
* **cli:** keep generate-guide config and rules off upstreams (nw-690) ([42d5f46](https://github.com/Kehl-io/nestweaver/commit/42d5f463e9a9fbd8ee6bc80776dd8fdafac4c81b))
* **cli:** keep the failure class of every repo filter ([22a98bb](https://github.com/Kehl-io/nestweaver/commit/22a98bb53b6fdc2e79874ac43714135a89285880))
* **cli:** open the publication CURRENT selects, not the base database ([442617c](https://github.com/Kehl-io/nestweaver/commit/442617c82f2a73f2eeb6a508be97ae015dbb82ab))
* **cli:** read interaction history through the publication CURRENT ([6fa7c4d](https://github.com/Kehl-io/nestweaver/commit/6fa7c4d13c107c5db5a8172ad41ea4eae0b23709))
* **cli:** report only the root cause for a missing context seed (nw-550) ([5c19ea7](https://github.com/Kehl-io/nestweaver/commit/5c19ea7d114716f9114ff2aec51b3629a2861c36))
* **cli:** route summary text and generate-guide --config via daemon (nw-690) ([acecefe](https://github.com/Kehl-io/nestweaver/commit/acecefe4640ea990bf5e2e06c54569442c69f499))
* **context:** code the empty-container 409 and fit its remedy to the container ([06382a6](https://github.com/Kehl-io/nestweaver/commit/06382a62da61a761ca427b23810a142246be4a0c))
* **context:** tell an empty vault seed apart from a bogus uid ([3b2915d](https://github.com/Kehl-io/nestweaver/commit/3b2915d78f1ac67a5649cd1b66710a72a15b4574))
* **cross-repo:** append parses, merge cache writers, supersede stale passes ([d1dcb3c](https://github.com/Kehl-io/nestweaver/commit/d1dcb3c4a2dde0bd236a8f2e0ce11da79d264640))
* **cross-repo:** let only a new mark supersede a refusing pass ([e7bce9b](https://github.com/Kehl-io/nestweaver/commit/e7bce9bc8c99a3514b47d43c14636723a4963a99))
* **daemon:** cap withheld-derivation paths and pin git-bare v1 fingerprint ([87de62b](https://github.com/Kehl-io/nestweaver/commit/87de62b242ac8dd5c42cb01be9547df85ddbb317))
* **daemon:** claim only what the crash record proves ([ccee099](https://github.com/Kehl-io/nestweaver/commit/ccee0991c594d5c132c107e2f950f47f83b42297))
* **daemon:** disclose a storage-engine crash instead of a transport error ([f79cd73](https://github.com/Kehl-io/nestweaver/commit/f79cd738fc10b2386f2a85a0bb3fd9e88bc1bbfa))
* **daemon:** disclose a storage-engine crash instead of a transport error ([c1cc49d](https://github.com/Kehl-io/nestweaver/commit/c1cc49d34bf68513ea297dbaf1bd1f0692d5532e))
* **daemon:** escalate a starved reopen with a bounded hold-off of new reads ([52d2033](https://github.com/Kehl-io/nestweaver/commit/52d2033752d0b78bc377565d837eb19483239b03))
* **daemon:** heal default-stamped derivation records in the migrator (nw-693) ([8bc40e8](https://github.com/Kehl-io/nestweaver/commit/8bc40e8759952aeae735732b2580931e54f6b974))
* **daemon:** leave no empty crash record behind a refused start ([4917569](https://github.com/Kehl-io/nestweaver/commit/4917569b4875e7c16c71cb0b88c19794e6e024c6))
* **daemon:** leave no pidfile behind when a start is refused before spawning ([6916ee2](https://github.com/Kehl-io/nestweaver/commit/6916ee2baf2e8682824ff9dd1375baa0c80dcb16))
* **daemon:** pay manifest debt over superseded eligibility policies (nw-680) ([f29d05d](https://github.com/Kehl-io/nestweaver/commit/f29d05dc49febbcf5aa5dfa18eb5bea38a3a6090))
* **daemon:** recover a deferred checkpoint and preflight a stuck frozen log ([668007a](https://github.com/Kehl-io/nestweaver/commit/668007a285e55db57ea201a3986ccb9f24823050))
* **daemon:** stamp vault derivation with the live instance id (nw-693) ([7f951c8](https://github.com/Kehl-io/nestweaver/commit/7f951c81ce2faf39dda1850d88ad29e46dde86ca))
* **daemon:** treat a forced stop and SIGINT as deliberate exits ([f6acb16](https://github.com/Kehl-io/nestweaver/commit/f6acb16bb4dd8aa5eb03541b00a04554539e73b6))
* **federation:** flag a two-tier miss on both tiers as not found (nw-557) ([a62d399](https://github.com/Kehl-io/nestweaver/commit/a62d3990037402b66ce36f2aad2aa585a8309311))
* **federation:** keep a not-found read when both tiers miss (nw-557) ([4bb8e9f](https://github.com/Kehl-io/nestweaver/commit/4bb8e9f4f7d8737c255edc487131fdcf3ad5a6b3))
* gate honesty, exact wikilinks, typed repo-filter errors, vault names ([a9659e3](https://github.com/Kehl-io/nestweaver/commit/a9659e3b2ee6b517a1365737202642bef3d7eaf0))
* **index:** infer cross-repo call links over the whole graph ([05bab9f](https://github.com/Kehl-io/nestweaver/commit/05bab9fad7d92af6627c9f2c8b36decfb20e99b3))
* **index:** make cross-repo name-inferred links order-independent ([6ff3d42](https://github.com/Kehl-io/nestweaver/commit/6ff3d423be7afb0fef79387dbe8fdad1714b2f20))
* **index:** record no cross-repo link debt beside a refused pre-cutover database ([e841463](https://github.com/Kehl-io/nestweaver/commit/e841463a742293f946a670948fa6a1893d2f2a29))
* **index:** stamp the resolver generation only on full runs (nw-688) ([0cb859f](https://github.com/Kehl-io/nestweaver/commit/0cb859fd520bb8df700ca7118ed340aca0bb9a8a))
* **investigate:** exit 2 on an unknown bundle; drop a dead watcher counter ([75b2fdc](https://github.com/Kehl-io/nestweaver/commit/75b2fdc2f4d31594cc1fcea2eff274d3c5e99af3))
* **investigate:** honour --json, name a moved root, suggest real flags ([c247d33](https://github.com/Kehl-io/nestweaver/commit/c247d33befa4cb6367f51fcf03ebc7293ae9a6b6))
* **manifest:** embed refusals in the snapshot and back off probes (nw-705) ([da12523](https://github.com/Kehl-io/nestweaver/commit/da12523d0137dd20b4fef3901c66f99a1e481d03))
* **manifest:** keep the healthy sidecar shape for backups and older readers (nw-705) ([bb31b60](https://github.com/Kehl-io/nestweaver/commit/bb31b604abc1e07f5393483a5e7fae57bdf93778))
* **manifest:** rebuild manifests per repo and name refused ones (nw-705) ([7eef237](https://github.com/Kehl-io/nestweaver/commit/7eef237bdb2197f48387c7c2018969d46b595444))
* **mcp:** accept cli flag names as tool aliases and refuse conflicts (nw-558) ([8ec9b83](https://github.com/Kehl-io/nestweaver/commit/8ec9b83b72f4fa94c81a8005beae29492a99e72d))
* **mcp:** answer an unknown tool name with json-rpc -32602 (nw-576) ([e39cf99](https://github.com/Kehl-io/nestweaver/commit/e39cf99d0dbaf6d867aeb8e2094d5b91417185d4))
* **mcp:** answer initialize with a json-rpc error on a bad --config (nw-656) ([6ed4552](https://github.com/Kehl-io/nestweaver/commit/6ed4552be73bada25d8fa4d796594920cbcd2dbd))
* **mcp:** print a bad --config first and bound the request wait (nw-656) ([b641dff](https://github.com/Kehl-io/nestweaver/commit/b641dff05548c7ab5817f8d1a81339eb8efee49d))
* **mcp:** put message in every not-found envelope (nw-557) ([200f74b](https://github.com/Kehl-io/nestweaver/commit/200f74bdde45e934a48bcc36e994da0cf2e96c7f))
* **mcp:** reject empty identifier and query arguments in every schema (nw-577) ([7528f11](https://github.com/Kehl-io/nestweaver/commit/7528f1166ae493419f56f1e7b660d28b1ad7174a))
* **mcp:** report a missing clusters cluster_id as a not-found miss (nw-557) ([f106170](https://github.com/Kehl-io/nestweaver/commit/f106170f7ab36c15ce0fa80a5e049190c903346e))
* **mcp:** report an unknown brain_diff repo as a not-found miss (nw-557) ([44bc8ca](https://github.com/Kehl-io/nestweaver/commit/44bc8caeed8c17b775995d35b0f767033f4a07f9))
* **mcp:** report every lookup miss as one isError not-found envelope (nw-557) ([6f1a3d0](https://github.com/Kehl-io/nestweaver/commit/6f1a3d0967224d922c9f29b752028bd6a6b9ae85))
* **parser:** invalidate cached js parses for the test-title change (nw-688) ([b4ace2f](https://github.com/Kehl-io/nestweaver/commit/b4ace2fe483cedeb99878ab321fa02f35b4bfe21))
* **parser:** stop jest test titles shadowing js definitions (nw-688) ([f655728](https://github.com/Kehl-io/nestweaver/commit/f65572829a097aabe961202d5392765409aa5a2e))
* **projects:** disclose a removed declared repo before rematerializing ([43d2379](https://github.com/Kehl-io/nestweaver/commit/43d2379a22891646aaffe35b9068848f045ec67a))
* **publication:** apply per-repo exclude and unskip during rebuild ([bcfb377](https://github.com/Kehl-io/nestweaver/commit/bcfb3774b504442eaeaa3e971b1d2ef44ab2510d))
* **publication:** apply per-repo exclude and unskip during rebuild ([73811c8](https://github.com/Kehl-io/nestweaver/commit/73811c8c8623a07defb5a737ba7ba40fc39375a2))
* **publication:** apply per-repo exclude and unskip during rebuild ([1d14643](https://github.com/Kehl-io/nestweaver/commit/1d1464335a0cf6da6af0d1917224cebe494ddb8e))
* **publication:** build note-to-code links before sealing a rebuild ([2e63bd8](https://github.com/Kehl-io/nestweaver/commit/2e63bd89deb9fa8cc903eba0201e4a5cd3e858fa))
* **publication:** current links on rebuild, scoped resume, order-independent cross-repo links ([c7c30e3](https://github.com/Kehl-io/nestweaver/commit/c7c30e384ab93d1e82c3db2a2c5ba4fec79810ba))
* **publication:** fingerprint preserved interaction history in a canonical order ([9bd4f5f](https://github.com/Kehl-io/nestweaver/commit/9bd4f5fd831028520496df39212501faa7623b23))
* **publication:** fingerprint preserved interaction history in a canonical order ([80d8815](https://github.com/Kehl-io/nestweaver/commit/80d8815bae7588c3108537e8fdbc60cd382991b1))
* **publication:** infer cross-repo call links once over the whole rebuilt graph ([b0c85f4](https://github.com/Kehl-io/nestweaver/commit/b0c85f45ef48a1d47c0ecf0aa606068bc958c496))
* **publication:** let publication rebuild replace a pre-0.21 database ([7df2bdf](https://github.com/Kehl-io/nestweaver/commit/7df2bdf0f41d2230b6111ca01f5f3fae44f49ae3))
* **publication:** never drop inferred cross-repo links on a lost parse cache ([e67080c](https://github.com/Kehl-io/nestweaver/commit/e67080cdc17e165f29337a10a4c9e403afdde72c))
* **publication:** re-embed a changed note's headings on a scoped resume ([687e981](https://github.com/Kehl-io/nestweaver/commit/687e981c0e8515d9d9b3ba47d7796252b1e046e6))
* **publication:** resume a rebuild by re-indexing only changed sources ([cbf8d9f](https://github.com/Kehl-io/nestweaver/commit/cbf8d9fff51aa62d02e55e5b70f2ba33ab58cd67))
* **publication:** seal vault index sidecars in a rebuilt slot ([92c58cd](https://github.com/Kehl-io/nestweaver/commit/92c58cdffc7f7a4edbee819a921c62045b4885fe))
* **publication:** stamp rebuilt vaults through the daemon's full-refresh rule ([9a80b0a](https://github.com/Kehl-io/nestweaver/commit/9a80b0af981052d117bd7d34c2063123ef71ae02))
* **regex:** give each regex-search row its column and matched text (nw-549) ([1c0652b](https://github.com/Kehl-io/nestweaver/commit/1c0652bb5b5e65a6f943caf0972dc3692353fe38))
* **resolver:** keep cross-repo links for indexed repos' packages (nw-688) ([fc51b1b](https://github.com/Kehl-io/nestweaver/commit/fc51b1b6822bde26c245fb5a8ae52365c60df499))
* **snapshot:** fence snapshots and backups at the lbug 0.21 cutover ([49fdbf2](https://github.com/Kehl-io/nestweaver/commit/49fdbf218bcc94aadb73fdca15cd99ccab6fcaca))
* status during derivation, vault disclosure gaps, API/CLI quick wins ([46c5ede](https://github.com/Kehl-io/nestweaver/commit/46c5ede1d107049e70e5e6eeaea9d638ef7825a0))
* **status:** answer and disclose a running vault derivation ([ad53316](https://github.com/Kehl-io/nestweaver/commit/ad53316e8d2ea5df322c6c64598eb951b72b6ea0))
* **status:** name unscoped projects and date changed notes to the last pass ([3eeb90e](https://github.com/Kehl-io/nestweaver/commit/3eeb90e3dfc5f791a35d675412b8f24c9ada8a22))
* **store:** bind the engine-format sidecar to its database file ([c6adbf0](https://github.com/Kehl-io/nestweaver/commit/c6adbf0c008f8fdf515db69c74980f98564f693f))
* **store:** check a slot's identity before writing and never adopt via a stray sidecar ([9136707](https://github.com/Kehl-io/nestweaver/commit/9136707727ad98722768fd833c66ae016b8dbb52))
* **store:** close review gaps in the lbug 0.21 recovery and cutover paths ([d5c403e](https://github.com/Kehl-io/nestweaver/commit/d5c403e6c2b8996e96b8652751a30414277e28e2))
* **store:** keep wide regex alternations trigram-selective (nw-697) ([1ab3294](https://github.com/Kehl-io/nestweaver/commit/1ab32944c7f241e1653b553a37bd085366edb1b3))
* **store:** never quarantine a wal beside a frozen checkpoint log ([f3cb6cf](https://github.com/Kehl-io/nestweaver/commit/f3cb6cfb766b3c09bcf31a39aced8672ff5d5f63))
* **store:** never quarantine a wal beside a frozen checkpoint log ([2e76036](https://github.com/Kehl-io/nestweaver/commit/2e76036993e3114f54504c2b2059f057c47c063f))
* **store:** never quarantine a wal beside a frozen checkpoint log ([604a022](https://github.com/Kehl-io/nestweaver/commit/604a022306f8ecfe09a912c18337902354d56a1b))
* **store:** plan regex trigrams from required inner literals (nw-697) ([7db14ec](https://github.com/Kehl-io/nestweaver/commit/7db14ece313d083a4eebc585fcbff9b2a7a8bd8f))
* **store:** re-derive the WAL recovery arms for lbug 0.21 ([a9ee989](https://github.com/Kehl-io/nestweaver/commit/a9ee989a90c0609edb03a6314ac558ced5f4bec5))
* **summary:** return an over-budget first summary and flag it (nw-644) ([b6f0f4c](https://github.com/Kehl-io/nestweaver/commit/b6f0f4c7e94974c8f760a2527ba41678da31db0d))
* tool contract — one not-found envelope, aliases, key names, empty args ([53a1e89](https://github.com/Kehl-io/nestweaver/commit/53a1e89f323eb4136237303e35b3c7dce9d4de87))
* **vault:** disclose symlinked notes and directories as skipped ([c084e87](https://github.com/Kehl-io/nestweaver/commit/c084e8785736853738945b4c6ef77609becc9ed9))
* **vault:** drop a note that grows past the size limit ([6787b28](https://github.com/Kehl-io/nestweaver/commit/6787b28fac1bf6159af637feef466630e11c4b09))
* **vault:** keep a registered vault's name when --name is omitted ([1d29df7](https://github.com/Kehl-io/nestweaver/commit/1d29df73b898da41bb72d2f9afc00683487bd5ec))
* **vault:** keep symlink skip rows across watcher batches ([efe6e0f](https://github.com/Kehl-io/nestweaver/commit/efe6e0fd86a739fc007208a914286ecb4137864e))
* **vault:** refuse a rename onto a name another root holds ([2e8c6fa](https://github.com/Kehl-io/nestweaver/commit/2e8c6fa3caf95969a099c5edc5c42cff9a69581d))
* **vault:** resolve exact unique wikilinks and list only broken links ([699d982](https://github.com/Kehl-io/nestweaver/commit/699d982f0b118c28858d98638cc2c66d3135fb55))
* **watch:** pay cross-repo link debt inside a direct watch ([6b30d98](https://github.com/Kehl-io/nestweaver/commit/6b30d981849012e7641154a996ede6a73ee0ea56))
* **web:** add a skip link and make the files tree one tab stop (nw-565) ([799494b](https://github.com/Kehl-io/nestweaver/commit/799494b6e35b18867727bd8bb9ded002794d9754))
* **web:** add a tablet inspector drawer and announce results (nw-593) ([faae7e1](https://github.com/Kehl-io/nestweaver/commit/faae7e1c5e37ce2e5ad20f0f2735c00b556ff4bd))
* **web:** announce a repeated live message again (nw-593) ([050bb24](https://github.com/Kehl-io/nestweaver/commit/050bb24c11f223e9b571c8c5c61e46c78891b8e3))
* **web:** answer every API error as JSON, and 404 the admin API off server mode ([e2d8ced](https://github.com/Kehl-io/nestweaver/commit/e2d8ced092fd3afd532f104d8251e391bfdcf49e))
* **web:** batch 11 — accessibility, deep links and state fixes ([7143554](https://github.com/Kehl-io/nestweaver/commit/71435545125e14303b6bb00ea5be96a84c6c4584))
* **web:** dismiss start here on selection and fit to the choice (nw-572) ([89c3528](https://github.com/Kehl-io/nestweaver/commit/89c3528ab40c76d4e561353d10bf4bab7f56daa4))
* **web:** drop the camera fit target on deselect or workspace change (nw-572) ([0d25fde](https://github.com/Kehl-io/nestweaver/commit/0d25fdecdbbc4d975b60a5ee1bcaec49df13f01f))
* **web:** filter overview landmarks by kind on the server (nw-595) ([7506c7a](https://github.com/Kehl-io/nestweaver/commit/7506c7ae3379a5b94572820aa7ef00bf2c4c783b))
* **web:** give the admin API its own 404 and keep repeated error headers ([1e6be08](https://github.com/Kehl-io/nestweaver/commit/1e6be085550a05134df2b63213679fcc27e02742))
* **web:** honour ?kind= as an overview landmark filter (nw-595) ([ebafafb](https://github.com/Kehl-io/nestweaver/commit/ebafafb32797cc66fb0f7ef6626391447cfc28ea))
* **web:** keep a loaded wasm snapshot when /version is unreadable (nw-570) ([b075f0b](https://github.com/Kehl-io/nestweaver/commit/b075f0baf6bbb4a99f6ba51c399399974336454e))
* **web:** keep a targeted camera fit when the selection moves (nw-572) ([4235a4d](https://github.com/Kehl-io/nestweaver/commit/4235a4dc57340d881e40d9926cc82a8d5f8fec2f))
* **web:** keep the selection crumb visible at 1280px (nw-663) ([0a4dd63](https://github.com/Kehl-io/nestweaver/commit/0a4dd63a447f18a024db71fb488a97172f145a60))
* **web:** let global shortcuts through the files tree type-ahead (nw-565) ([1f3f79a](https://github.com/Kehl-io/nestweaver/commit/1f3f79a57dd7ef7c91673862dde852e3b2f63948))
* **web:** one fetch and one not-found state for a missing node (nw-567) ([899b0ae](https://github.com/Kehl-io/nestweaver/commit/899b0ae8f0e9e382c7868015a8f35ca510644b13))
* **web:** open deep links without representation as graph (nw-571) ([42921f1](https://github.com/Kehl-io/nestweaver/commit/42921f1346452b2447251ce490990fdf73b5849a))
* **web:** recover a not-found node after a graph update (nw-567) ([49a04d2](https://github.com/Kehl-io/nestweaver/commit/49a04d2a887da1e43be9becc4ce28850161de024))
* **web:** refocus the last inspector pane and close it on widen (nw-593) ([bce6a0a](https://github.com/Kehl-io/nestweaver/commit/bce6a0ae0e29547ef76257e9b1d6b1b9f9974981))
* **web:** reject a notes cursor that is not a note uid of the vault ([7e070e0](https://github.com/Kehl-io/nestweaver/commit/7e070e0d0263c90ec1270aa6e2e3d0b251daaf5e))
* **web:** reject blank context seeds and bound the request ([cf7aace](https://github.com/Kehl-io/nestweaver/commit/cf7aace04dc085b4f8360ff820ba5ce47bb9817e))
* **web:** replace the live-region node per announcement (nw-593) ([025ad4e](https://github.com/Kehl-io/nestweaver/commit/025ad4ed902c48dbd2b52d36f13ed7e2b18c8f6a))
* **web:** report kind-filtered overview totals in _meta (nw-595) ([3ee9490](https://github.com/Kehl-io/nestweaver/commit/3ee9490b8edc8ca527fdaf31a0332df2389e8680))
* **web:** resolve path dialog targets by name (nw-568) ([95864da](https://github.com/Kehl-io/nestweaver/commit/95864dad7032bd115e0679c411eb31b4e563457b))
* **web:** revalidate evidence without blanking it on graph updates (nw-567) ([cb49843](https://github.com/Kehl-io/nestweaver/commit/cb49843650b0d4b4e9df7cc493fe4000bda674dc))
* **web:** scope path name resolution to the active workspace (nw-568) ([b5c7b4a](https://github.com/Kehl-io/nestweaver/commit/b5c7b4a7139696e43f4d4b63e2e74f4fb0c7af4a))
* **web:** share one wasm engine and keep engine=wasm in the url (nw-570) ([cb6bc9c](https://github.com/Kehl-io/nestweaver/commit/cb6bc9c41c5a65b6ebec7c3cf6b73ec879f244c4))
* **worker:** relink notes in one debounced, stoppable task (nw-677) ([359c0d5](https://github.com/Kehl-io/nestweaver/commit/359c0d594162de6bf6493c8160b437308fa717db))
* **worker:** relink notes to code after a server code index (nw-677) ([2fefe7e](https://github.com/Kehl-io/nestweaver/commit/2fefe7e21eaef8fb4d7472f0f2f8cd213b659305))
* **worker:** wake the relinker at startup and retry unsettled passes (nw-677) ([66192ce](https://github.com/Kehl-io/nestweaver/commit/66192ceb25f4de5276f79582a16de5caa57a4b75))


### Performance Improvements

* **cross-repo:** release the relinker's parse cache when idle ([3b36c60](https://github.com/Kehl-io/nestweaver/commit/3b36c606d97699a34bcd19fe1152d2cdb9b47181))


### Miscellaneous Chores

* release 11.0.0 ([c6d227e](https://github.com/Kehl-io/nestweaver/commit/c6d227ee991fccb6135b7565e610dc4a8a7dac5e))

## [10.3.1](https://github.com/Kehl-io/nestweaver/compare/v10.3.0...v10.3.1) (2026-09-26)


### Bug Fixes

* batch 6 — web/vault exposure and silent wrong answers ([9163d71](https://github.com/Kehl-io/nestweaver/commit/9163d71b6a035d3959ee39a27a99451f5a5a8285))
* bound /source reads and pin symlinked repo roots (nw-682) ([da52940](https://github.com/Kehl-io/nestweaver/commit/da529408d4f053ddfe5a379c51da72542607d0d6))
* **brain:** honour a committed .brainignore when indexing a vault from a bare clone (nw-684) ([26fc5b9](https://github.com/Kehl-io/nestweaver/commit/26fc5b9094a1af5d4e9684bdf0e6e15e1e6a148c))
* **brain:** name the real cause when a server-mode .brainignore is refused (nw-684) ([ccd2714](https://github.com/Kehl-io/nestweaver/commit/ccd27142e9e2aaad192607c4e18535a091d2ec86))
* **brain:** pin invalid .brainignore refusals on the daemon routes (nw-684) ([f2d5b37](https://github.com/Kehl-io/nestweaver/commit/f2d5b37264834d60e59bc1da259013828f8332f9))
* **brain:** refuse to index a vault whose .brainignore is unreadable or invalid (nw-684) ([ec53ec5](https://github.com/Kehl-io/nestweaver/commit/ec53ec5104ff81f49fcaa6663cf0322af423bbfe))
* **brain:** reject dangling brainignore policy links (nw-684) ([ed5e11d](https://github.com/Kehl-io/nestweaver/commit/ed5e11dcfb8951c458e8a4a7d05f737c512ea8b0))
* **brain:** tighten .brainignore refusal messages and leave no state behind (nw-684) ([0430fa6](https://github.com/Kehl-io/nestweaver/commit/0430fa6423d9713b9c8350ba8ca4b614f1e6d14d))
* close batch 6 validation gaps ([ea759e5](https://github.com/Kehl-io/nestweaver/commit/ea759e547c1cc5199a77b64d5ca00604de9530f2))
* **context:** do not report semantic as degraded when a uid seed has no label (nw-686) ([1d999f2](https://github.com/Kehl-io/nestweaver/commit/1d999f279bacb8f450e90e4218e913f7ed29c05e))
* **context:** search a uid seed by its label, not the uid string (nw-686) ([8521610](https://github.com/Kehl-io/nestweaver/commit/8521610e3d745475e44981b91d0124311980be02))
* **daemon:** name an unreadable .brainignore before any vault sidecar write (nw-684) ([150bdb3](https://github.com/Kehl-io/nestweaver/commit/150bdb301d2e04641905c22293973ba1d2a2125c))
* drop malformed hosts instead of mapping them to a sentinel (nw-682) ([4bc56f6](https://github.com/Kehl-io/nestweaver/commit/4bc56f64e638af123882717242c7227c7313f3fd))
* **engine:** detect drifted read_symbols spans (nw-689) ([6f23a95](https://github.com/Kehl-io/nestweaver/commit/6f23a958f1815f9524002e6d7cdfdff47965a8c6))
* **engine:** keep vault_folder project membership current for new notes (nw-679) ([1f3bbf7](https://github.com/Kehl-io/nestweaver/commit/1f3bbf71ada69aa00fba509535ecea5697a7367f))
* **engine:** scope note links to the project before preferring definitions (nw-685) ([4659145](https://github.com/Kehl-io/nestweaver/commit/465914536a1bee86c1f8e2a4e9e4d50748dc5437))
* **engine:** verify read_symbols spans against indexed signatures (nw-689) ([5c4df06](https://github.com/Kehl-io/nestweaver/commit/5c4df06f4dddc6dc42ac3ed1d9e6823ebcfd4262))
* harden /source reads — size cap, symlink redirects, empty files (nw-682) ([85f8f3f](https://github.com/Kehl-io/nestweaver/commit/85f8f3f2bd69316147f372ff2a44dbd92f3c2840))
* **investigate:** do not seed longer partial matches when the exact name resolved (nw-529) ([092fbdb](https://github.com/Kehl-io/nestweaver/commit/092fbdb09e9dbecda5d4e64030ff384d247ff157))
* keep the repo picker usable after errors and preserve focus (nw-683) ([db1f3ec](https://github.com/Kehl-io/nestweaver/commit/db1f3ec629796efb8b8f960cb5af16c0b2d338df))
* let the UI pick a repo when a file path is shared (nw-683) ([8901f32](https://github.com/Kehl-io/nestweaver/commit/8901f329275f781130176904df0601f1f6ec1079))
* **parser:** recurse UMD guards for CommonJS re-exports, gate on lang (nw-687) ([3e3e11f](https://github.com/Kehl-io/nestweaver/commit/3e3e11f66d9d90574953c454b28ac9e73f773e02))
* **parser:** root direct CommonJS function exports (nw-687) ([8490715](https://github.com/Kehl-io/nestweaver/commit/849071568a47c6a4b00df28a59e593cad7a3ef95))
* **parser:** treat CommonJS exports as exported, like ES exports (nw-687) ([4aac2e1](https://github.com/Kehl-io/nestweaver/commit/4aac2e1e9093bb1ab78c268710514f9088d7e2fb))
* **queries:** define CommonJS module.exports functions in JS and TS (nw-687) ([7abe922](https://github.com/Kehl-io/nestweaver/commit/7abe922b1184ebb6b8425bdc6e82974eecd5411c))
* **read-symbols:** use current parsed boundaries for stale spans (nw-689) ([472cedd](https://github.com/Kehl-io/nestweaver/commit/472ceddeebbcf7e97ac1467c924977468e1dc3d5))
* refuse non-loopback Host and Origin on the UI server (nw-682) ([fa4222a](https://github.com/Kehl-io/nestweaver/commit/fa4222a34587a95ac707ab72f458d4b93a544a1b))
* report oversized non-UTF-8 boundaries as too large in /source (nw-682) ([6c050c1](https://github.com/Kehl-io/nestweaver/commit/6c050c12154719141083d288e67c3a65ab58be47))
* request source by repo and explain ambiguous paths in the UI (nw-683) ([89257ec](https://github.com/Kehl-io/nestweaver/commit/89257ec3a9af17aaf0f7e15085719e7d5f965d0d))
* require same-origin and check the URI authority in the UI host guard (nw-682) ([8a24da8](https://github.com/Kehl-io/nestweaver/commit/8a24da864df4346b362f5416ad47720c1cb128ef))
* **resolver:** bump resolver generation to 7 for CommonJS definitions (nw-687) ([886fb5c](https://github.com/Kehl-io/nestweaver/commit/886fb5c961d96cbe14f2997a85eaa9c5a6739d14))
* **resolver:** resolve mixed-language repositories per file ([019d576](https://github.com/Kehl-io/nestweaver/commit/019d576a60aff962780e60add22bf974f5cf580c))
* send CSP, nosniff and frame-deny headers from the UI server (nw-625) ([6eb35fc](https://github.com/Kehl-io/nestweaver/commit/6eb35fcf2e3f63b9a4255c1cba10d9e80503eca1))
* serve /source only for indexed files of a named repo (nw-682, nw-683) ([4ee9168](https://github.com/Kehl-io/nestweaver/commit/4ee9168868b7bdfe8536e731b01cbbd34834c195))
* **web:** pin source path components during open (nw-682) ([1f5e893](https://github.com/Kehl-io/nestweaver/commit/1f5e893901819f1da45d0d307339759c3fc923d7))
* **web:** resolve file source ownership before choosing a repo (nw-683) ([fad93c6](https://github.com/Kehl-io/nestweaver/commit/fad93c62437f72249707700a5471317df82b5e42))

## [10.3.0](https://github.com/Kehl-io/nestweaver/compare/v10.2.2...v10.3.0) (2026-09-25)


### Features

* batch 5 — precise note-to-code links and project membership ([#434](https://github.com/Kehl-io/nestweaver/issues/434)) ([6434c9c](https://github.com/Kehl-io/nestweaver/commit/6434c9cc8b10ccd03888429297503c9343e63a4a))

## [10.2.2](https://github.com/Kehl-io/nestweaver/compare/v10.2.1...v10.2.2) (2026-09-24)


### Bug Fixes

* batch 4 — watcher reconciliation, seeds, frontmatter, explorer ([#431](https://github.com/Kehl-io/nestweaver/issues/431)) ([7032421](https://github.com/Kehl-io/nestweaver/commit/7032421ca0c1f2f162d720e63b430cab284760ec))

## [10.2.1](https://github.com/Kehl-io/nestweaver/compare/v10.2.0...v10.2.1) (2026-09-24)


### Bug Fixes

* batch 3 — stop silent loss of notes and dead-code false negatives ([33f4fd0](https://github.com/Kehl-io/nestweaver/commit/33f4fd007b2fcc9799b9713acfeb8cdbc88ca783))
* batch 3 — stop silent loss of notes and dead-code false negatives ([#429](https://github.com/Kehl-io/nestweaver/issues/429)) ([33f4fd0](https://github.com/Kehl-io/nestweaver/commit/33f4fd007b2fcc9799b9713acfeb8cdbc88ca783))
* **cli:** exit with the usage code on schema-invalid tool arguments ([14e74f4](https://github.com/Kehl-io/nestweaver/commit/14e74f47ad708dfb59e156ea5f9e44b69536577f))
* **daemon:** clear a removed vault's skipped-notes debt ([16ea763](https://github.com/Kehl-io/nestweaver/commit/16ea763471d1e79508fcbf745bdd9e125adff15b))
* **daemon:** demote vault derivation when a since refresh finds a gap ([7ed66d8](https://github.com/Kehl-io/nestweaver/commit/7ed66d89f7c6133c8bb2cf272c9a1d820c7d5ba8))
* **engine:** classify walk errors by cause before disclosing them ([e292cd9](https://github.com/Kehl-io/nestweaver/commit/e292cd96aee98318e79b48c4ecc6f5dccb033c1c))
* **engine:** clear stale directory rows on a vault since refresh ([517fc3e](https://github.com/Kehl-io/nestweaver/commit/517fc3ec978692a4af3695e1a6d35fefc17c1293))
* **engine:** disclose directories the walk cannot read ([29d8d25](https://github.com/Kehl-io/nestweaver/commit/29d8d252f5b609243c2169d17b3faca30a022d6b))
* **engine:** reconcile vault notes changed while no watcher ran ([9eb67a3](https://github.com/Kehl-io/nestweaver/commit/9eb67a378d2c777e1deb3c440a5b1fd0c15ad6ea))
* **engine:** report owed vault reconciliation uncapped in status ([bb73aeb](https://github.com/Kehl-io/nestweaver/commit/bb73aeb33276d3a798c24bae0889b32bd98f8e27))
* **engine:** retain content under unreadable directories ([ff8f001](https://github.com/Kehl-io/nestweaver/commit/ff8f0016b07297da8062a39b3afa5d5d43e02262))
* **engine:** retry and disclose failed vault startup reconciliation ([ad7a823](https://github.com/Kehl-io/nestweaver/commit/ad7a8230f87169289764021284bc7aa352aa753e))
* **engine:** scope owed vault reconciliation debt to its vault ([8954971](https://github.com/Kehl-io/nestweaver/commit/8954971185a21a6e8daaa8737148bfbe5c825c52))
* **engine:** serialize and atomically write the skipped-notes sidecar ([a6676a6](https://github.com/Kehl-io/nestweaver/commit/a6676a6f672a23571a46c521842757b377a93575))
* **parser:** count svelte directive names and skip html comments ([4b4a2cd](https://github.com/Kehl-io/nestweaver/commit/4b4a2cdeb4c6829fd2ab4644fce6d2d4f5905f12))
* **parser:** root component symbols the template markup uses ([6076834](https://github.com/Kehl-io/nestweaver/commit/60768344f634d6adca97dd470fd450bfa7e13eb7))
* **parser:** root only framework hooks in component route files ([e85529b](https://github.com/Kehl-io/nestweaver/commit/e85529b0f1f9a159635b88b84f4502f77f429ef8))

## [10.2.0](https://github.com/Kehl-io/nestweaver/compare/v10.1.2...v10.2.0) (2026-09-24)


### Features

* **cli:** scope clusters to a repo and gate its cache on generation ([354a52e](https://github.com/Kehl-io/nestweaver/commit/354a52ef0cc475181246073ee8c9ddc9fffe7366))


### Bug Fixes

* batch 2 — correctness and usability cleanup ([e921323](https://github.com/Kehl-io/nestweaver/commit/e921323cfb77e98d805f1548bb760dab31ac6c57))
* batch 2 — correctness and usability cleanup ([#427](https://github.com/Kehl-io/nestweaver/issues/427)) ([e921323](https://github.com/Kehl-io/nestweaver/commit/e921323cfb77e98d805f1548bb760dab31ac6c57))
* **brain:** keep vault registrations honest across merge, prune, corruption ([63903cd](https://github.com/Kehl-io/nestweaver/commit/63903cd7d7fe48009eb908b3690e670e10a8a98b))
* **brain:** name vaults a wal move-aside dropped from the graph ([257bf82](https://github.com/Kehl-io/nestweaver/commit/257bf82e5c6cab6ba7ee825acef71893b4e2958f))
* **cli:** disclose clusters cache identity in json (nw-646) ([bc35052](https://github.com/Kehl-io/nestweaver/commit/bc350527797b890ac42a744766873b6bc6339cc7))
* **cli:** populate repo identity in list-repos/stale-check json ([b150028](https://github.com/Kehl-io/nestweaver/commit/b150028f10a3eb83d8ddc86d963d37f95fc998d9))
* **cli:** print detect-changes notes at their real level ([2d53426](https://github.com/Kehl-io/nestweaver/commit/2d53426575de175dda989d00dad3589d2a5bb7ad))
* **cli:** send omitted investigate-expand/hydrate root through as None ([efb7760](https://github.com/Kehl-io/nestweaver/commit/efb7760010eac8983f4221cc01c7c0f2d46b5082))
* **cli:** treat a malformed dead-code page_token as exit-2 usage error ([cee44d8](https://github.com/Kehl-io/nestweaver/commit/cee44d88e20f5784ceccdb6f3d39ae36cfe515ea))
* **cli:** validate dead-code page_token shape before choosing a route ([418da71](https://github.com/Kehl-io/nestweaver/commit/418da71bd21b6633cb666d3ecac8cf857d9313ef))
* **daemon:** pin a 120s ephemeral idle timeout in the alternating-db test ([d99d5dc](https://github.com/Kehl-io/nestweaver/commit/d99d5dc99641c72c0f9c3b55a47a252e81308ffc))
* **daemon:** strip --force advice in suggest_links_json too ([c1ad7a5](https://github.com/Kehl-io/nestweaver/commit/c1ad7a5f92a3d05e2ec4095a57762cf8bd968162))
* **engine:** hydrate symbol pagerank_score from the ranking cache ([9173792](https://github.com/Kehl-io/nestweaver/commit/917379219c6a68e48856ca4fd661f971bbccb76c))
* **engine:** rank repo-map skeleton files by callable pagerank ([d500481](https://github.com/Kehl-io/nestweaver/commit/d500481518c42a8b8739c1d52f578c280a1ca810))
* **engine:** take detect-changes risk and gate from blast radius ([b782bb8](https://github.com/Kehl-io/nestweaver/commit/b782bb8bfca975bbd0f511fe36e0c4bd7cbd5247))
* keep the ui home crumb legible when the breadcrumb row is tight (nw-658) ([8931a05](https://github.com/Kehl-io/nestweaver/commit/8931a05da789ed35fbd1db85409be74df945ce73))
* **mcp:** resolve investigate_expand/hydrate root from repo local_root ([c8cab8b](https://github.com/Kehl-io/nestweaver/commit/c8cab8b57f7ec206f8b5ce219e1d218563b0f921))
* stop ui breadcrumb segments overlapping (nw-658) ([7127464](https://github.com/Kehl-io/nestweaver/commit/7127464f57e2dc4881efeac528b1cc4ab25f97dd))
* **store:** refresh every regex shard search distrusts ([dc72c28](https://github.com/Kehl-io/nestweaver/commit/dc72c28780263ecfbd3483e895586acd87cd08b9))
* strip --force advice from nested rebuild error too ([77bf312](https://github.com/Kehl-io/nestweaver/commit/77bf312a3ee21cdf46e105e1213275c8330c1f5f))

## [10.1.2](https://github.com/Kehl-io/nestweaver/compare/v10.1.1...v10.1.2) (2026-09-23)


### Bug Fixes

* **ci:** inject add_repo's DNS resolver so its test is hermetic ([0356f7b](https://github.com/Kehl-io/nestweaver/commit/0356f7b4282c7541bba7a8f1cd98adf2ccfedb5a))
* cli honesty and quick-win cleanup batch ([16853e1](https://github.com/Kehl-io/nestweaver/commit/16853e15b66fb700fd2ce48a3099a0499e527f2a))
* cli honesty and quick-win cleanup batch ([#425](https://github.com/Kehl-io/nestweaver/issues/425)) ([16853e1](https://github.com/Kehl-io/nestweaver/commit/16853e15b66fb700fd2ce48a3099a0499e527f2a))
* **cli:** print impact did-you-mean suggestions to stderr, log lookup failures ([31d2cec](https://github.com/Kehl-io/nestweaver/commit/31d2cec00bdc8cf4f7597818df94f7822f0565e4))
* **cli:** report an unreadable wal in repair --json instead of clean ([eba29b5](https://github.com/Kehl-io/nestweaver/commit/eba29b5cc1c1d853c3e2553e7d29bb66af10ce7c))
* **cli:** report unresolved blast-radius --repo as not_found ([1612ed5](https://github.com/Kehl-io/nestweaver/commit/1612ed5298600b5fe7e61d2fef5fef7342616996))
* **cli:** report unresolved brain diff repo as not_found ([dcf9ad2](https://github.com/Kehl-io/nestweaver/commit/dcf9ad2c5daf7dd592cf743133b050375dad1a53))
* **engine:** default entry_points so a feature row can't invalidate config ([8637eb3](https://github.com/Kehl-io/nestweaver/commit/8637eb38b7d239a55024e7b5b930c0e47fe762e9))
* **engine:** default FeatureConfig.repos so it can't invalidate config either ([0ffc28f](https://github.com/Kehl-io/nestweaver/commit/0ffc28fe4b6b7e09de46f66f3646e509b5be6656))
* **engine:** disclose unparsable source files as parse_error skips ([e56c51e](https://github.com/Kehl-io/nestweaver/commit/e56c51e55474d74fb7bfba4e8d066a81d7df80a0))
* **engine:** drop unparsable sources on the code watcher route too ([f26831b](https://github.com/Kehl-io/nestweaver/commit/f26831b5dd356656e0b093ce9ee61f3b630384e4))
* keep ui selection when escape closes search (nw-532) ([c517e89](https://github.com/Kehl-io/nestweaver/commit/c517e8952a45f1ebf9646d3a059031288a291e39))
* make ui escape-deselect skip overlays it did not close (nw-532) ([273f490](https://github.com/Kehl-io/nestweaver/commit/273f4902e0d78f092c9f5ba25dbe6d6fef418c5f))
* **mcp:** accept symbol as an alias of name in cross_repo_contracts ([7bfc8d1](https://github.com/Kehl-io/nestweaver/commit/7bfc8d1a27690d298e57470ef2e6facfd8511761))
* **mcp:** document symbol alias in cross_repo_contracts description ([b6286e0](https://github.com/Kehl-io/nestweaver/commit/b6286e0948071b4217678bd65411c6aaf6ca5687))
* **mcp:** report a missing memory related uid as not_found ([3cf53d6](https://github.com/Kehl-io/nestweaver/commit/3cf53d6aa7414524e80482e1ce28c4ccb598af60))
* **mcp:** surface did-you-mean candidates on impact not_found ([0d658aa](https://github.com/Kehl-io/nestweaver/commit/0d658aa4a513d326f406c75d3ea18bfe0c73c84c))
* **store:** count a retired trigram scope only once acknowledged ([56886cc](https://github.com/Kehl-io/nestweaver/commit/56886cc47ccfcf3fdd1d111ebf046c7393844bb4))
* **store:** defer a trigram scope advanced mid-refresh instead of failing ([e4d63af](https://github.com/Kehl-io/nestweaver/commit/e4d63af69c4e5f6716f7e446d1d1324361da5b5c))

## [10.1.1](https://github.com/Kehl-io/nestweaver/compare/v10.1.0...v10.1.1) (2026-09-23)


### Bug Fixes

* **engine:** skip target only where a build tool put it ([#422](https://github.com/Kehl-io/nestweaver/issues/422)) ([bd6e352](https://github.com/Kehl-io/nestweaver/commit/bd6e3527c5bf64ec753f98805c0191a4fe0fee80))

## [10.1.0](https://github.com/Kehl-io/nestweaver/compare/v10.0.9...v10.1.0) (2026-09-22)


### Features

* **guide:** update only the marked section of AGENTS.md ([de0a51b](https://github.com/Kehl-io/nestweaver/commit/de0a51b1397d77e8de01ca970f9ad74342f527e3))
* **guide:** update only the marked section of AGENTS.md ([22af422](https://github.com/Kehl-io/nestweaver/commit/22af422087632195b7b23abf8ac2f7fa3f62591a))


### Bug Fixes

* **daemon:** recover blocked vault derivation and stamp past policy skips ([#418](https://github.com/Kehl-io/nestweaver/issues/418)) ([c748ea6](https://github.com/Kehl-io/nestweaver/commit/c748ea6baeffd406125e8418f975764b0ed76fbb))

## [10.0.9](https://github.com/Kehl-io/nestweaver/compare/v10.0.8...v10.0.9) (2026-09-21)


### Bug Fixes

* expire leftover watcher-batch ranking exception ([966b1d1](https://github.com/Kehl-io/nestweaver/commit/966b1d1861903f1c91ed1b6221267618ca987f05))
* serve ranked HTTP context during watcher-batch publication ([21635c0](https://github.com/Kehl-io/nestweaver/commit/21635c0fd0bac04a3c912760dbad000abd0bbad2))
* serve ranked HTTP context during watcher-batch publication ([5213f64](https://github.com/Kehl-io/nestweaver/commit/5213f64e4406998bb7f3a737d0d9e6743dff6392))
* yield write gate when publication lease is held ([f26d10a](https://github.com/Kehl-io/nestweaver/commit/f26d10a950a009563a762075b965a89be55eed6d))

## [10.0.8](https://github.com/Kehl-io/nestweaver/compare/v10.0.7...v10.0.8) (2026-09-20)


### Bug Fixes

* redact lbug build paths in ranking-sidecar warnings ([892e5fe](https://github.com/Kehl-io/nestweaver/commit/892e5fe6f2be9632cee2c8c55af6f02b5b4dcb26))
* redact lbug build paths in ranking-sidecar warnings ([d444fb2](https://github.com/Kehl-io/nestweaver/commit/d444fb299b0e703f807295ff2537c437c075854b))

## [10.0.7](https://github.com/Kehl-io/nestweaver/compare/v10.0.6...v10.0.7) (2026-09-20)


### Bug Fixes

* address PR 411 review callouts for F, E3, G, and D ([bc73f7f](https://github.com/Kehl-io/nestweaver/commit/bc73f7fe3c673e9c0b72a55b2b3d33de76c76dc5))
* **analysis:** fail closed on unassessed changes and empty test selection ([1f8a0eb](https://github.com/Kehl-io/nestweaver/commit/1f8a0eba517db368e7f02a96bc67f5f3212157a6))
* avoid unused assignment in vault derivation wait helper ([80f2bf6](https://github.com/Kehl-io/nestweaver/commit/80f2bf66c2cb3ddbba4012eab37bd7bef657244d))
* **ci:** reject incomplete mutation runs and add bounded canaries ([716ba05](https://github.com/Kehl-io/nestweaver/commit/716ba05d26a59db761f8b67db032a24a5f960ae3))
* **ci:** separate shipping daemon acceptance from CI bypass suites ([0e0958d](https://github.com/Kehl-io/nestweaver/commit/0e0958dd9553c211494f901d894a082b69cead47))
* commit CALLS with force-reindex symbol replacement ([0d927c1](https://github.com/Kehl-io/nestweaver/commit/0d927c13db235574eb76a9208b0e738d5595bf92))
* **context:** require resolved seeds and preserve missing heading links ([eae3ace](https://github.com/Kehl-io/nestweaver/commit/eae3ace5ba21834988b389a934dd1013e12237f7))
* **daemon:** route scoped selectors through authorized daemon reads ([87a81e3](https://github.com/Kehl-io/nestweaver/commit/87a81e37f8ec42b2b9997b1f806a3c217b3b309d))
* **daemon:** validate embedding identity within the owning daemon ([2848a01](https://github.com/Kehl-io/nestweaver/commit/2848a01a96a817ee0ccce78cb704e2184c0ad12a))
* fold prepare_index_resolution args for clippy ([494790f](https://github.com/Kehl-io/nestweaver/commit/494790f1d181a26a865153e3206e3fce7a1fa507))
* keep blocked source errors ahead of stale --force advice ([ec2fd33](https://github.com/Kehl-io/nestweaver/commit/ec2fd33d7fc67bd24b86be2edff43866330f66de))
* keep Local/Features Compare and disclose missing dead-code db path ([c7b8f1b](https://github.com/Kehl-io/nestweaver/commit/c7b8f1becb80e66df6e5a79dfafd50efdbeb7218))
* keep review-critical suggestion and test-selection gates honest ([c963f3d](https://github.com/Kehl-io/nestweaver/commit/c963f3d14f4b17e453525f656495f2a21378767e))
* land remaining solid-release D, F, G, and E3 source ([ef23fe6](https://github.com/Kehl-io/nestweaver/commit/ef23fe69eeb2cdfbc2ecb8f2b668f5f16c018276))
* **notes:** preserve lookup outcomes across daemon transports ([ceda634](https://github.com/Kehl-io/nestweaver/commit/ceda63427ff1d875a154d19396d82cc08b1dd397))
* omit --force from watching stale-generation suggestions ([a504e54](https://github.com/Kehl-io/nestweaver/commit/a504e546ddbb3ec67056a462823e7b95b0c2517a))
* refuse daemon bypass outside GitHub Actions CI ([99f473d](https://github.com/Kehl-io/nestweaver/commit/99f473d62d09a677c288cc34a798081886542e6b))
* **release:** gate on required checks and bound immutable registry retries ([b4a999b](https://github.com/Kehl-io/nestweaver/commit/b4a999b2bf617ce4b8fc09e3d7680752f3f7a9d7))
* restore CI compile and Graph Explorer locators ([b51d76a](https://github.com/Kehl-io/nestweaver/commit/b51d76af6d6074e2e0b180128d670f26d137962d))
* restore Required CI contracts for fallback, derivation, and E2E ([6aaa1ac](https://github.com/Kehl-io/nestweaver/commit/6aaa1acf8cce642c57fa93331523cc350a331935))
* restore sidecar error remedies and in-memory derivation admit ([71a8b8f](https://github.com/Kehl-io/nestweaver/commit/71a8b8f16fda63b6f2cfa35adbc3088bae6652f9))
* **runtime:** restrict explicit daemon bypass to CI test builds ([8bf5e3c](https://github.com/Kehl-io/nestweaver/commit/8bf5e3c3f7ca64bcb58dc2c8df019fab3231a2d3))
* solid-release remaining D/F/G/E3 (crash still gathering evidence) ([029883a](https://github.com/Kehl-io/nestweaver/commit/029883aa4481e86534a796c11365f36d936eb4a8))
* wait for current selector results during force-index overlap ([14e9fff](https://github.com/Kehl-io/nestweaver/commit/14e9ffff2991ff04d6f55524d719ddbdab315366))

## [10.0.6](https://github.com/Kehl-io/nestweaver/compare/v10.0.5...v10.0.6) (2026-09-19)


### Bug Fixes

* **cli,mcp,engine:** refuse ambiguous duplicate note titles ([7b3362b](https://github.com/Kehl-io/nestweaver/commit/7b3362bb7db034e100a6f7b91e876b23309c499a))
* **cli,mcp:** bound backlinks occurrences ([ccfc341](https://github.com/Kehl-io/nestweaver/commit/ccfc341b455674309a69f8334efdb37e282406b8))
* **client:** adopt live daemon after pidfile inode replacement ([66c895f](https://github.com/Kehl-io/nestweaver/commit/66c895f9ed5081ad59a8a8e6f8c13ba95a37ede9))
* **client:** only unlink a pidfile after proving the owner is gone ([53ffb3e](https://github.com/Kehl-io/nestweaver/commit/53ffb3eb924ffde9ce364305959e349dfed736bb))
* **cli:** parse note and symbol UIDs from ambiguous context errors ([0a3c5a0](https://github.com/Kehl-io/nestweaver/commit/0a3c5a03042bc0efbcfadf3e841516dee84b194d))
* **cli:** treat unknown hubs --repo as not-found and cap selector length ([c0619fd](https://github.com/Kehl-io/nestweaver/commit/c0619fd169809846ef34417372a68b9792df3a75))
* **daemon,cli:** scope daemon gc --db to one instance ([0b7197a](https://github.com/Kehl-io/nestweaver/commit/0b7197a9e01910568017163ddd6a6ee35482ebd8))
* **engine,cli,mcp:** refuse ambiguous flow-trace and context seeds ([c4de800](https://github.com/Kehl-io/nestweaver/commit/c4de800a76cc866e0505f35c25b9ea275ba13ea8))
* **engine:** keep read-symbols, context seeds, and hubs honest under caps ([3e1c30d](https://github.com/Kehl-io/nestweaver/commit/3e1c30d7c04ec3473b9c0cb63386b13ff2609d3d))
* **mcp,cli:** look up contract UIDs as UIDs and satisfy clippy/fmt ([a48cfdd](https://github.com/Kehl-io/nestweaver/commit/a48cfddea513fdc11496d2271a330ee4191c5fe7))
* **mcp,schema,web:** drop dead resolvers and impact-only ambiguity note ([435e90c](https://github.com/Kehl-io/nestweaver/commit/435e90c9da7caabfe12381313188fd018f21d0d9))
* **mcp:** boot WAL-corrupt as a JSON-RPC error envelope ([3853385](https://github.com/Kehl-io/nestweaver/commit/3853385cccc612351177e2af509418ec330c46d8))
* **mcp:** emit boot envelope only before the stdio session ([16e817c](https://github.com/Kehl-io/nestweaver/commit/16e817cb9ac6cf377a8328cf31535d0690574e50))
* **mcp:** stop advertising first-match for contract names ([bec5019](https://github.com/Kehl-io/nestweaver/commit/bec5019d5a715e3c0cfaa7462c8773eceb61881c))
* **web:** cap HTTP backlinks like notes-list ([9976d2c](https://github.com/Kehl-io/nestweaver/commit/9976d2cbe88315b30385459fa9ba1dded7ea994c))
* **web:** cap notes list offset ([337a950](https://github.com/Kehl-io/nestweaver/commit/337a95000f1affe591d75845bea33bc2c42e9138))
* **web:** dispatch file and note deep links to the typed APIs ([4b07c33](https://github.com/Kehl-io/nestweaver/commit/4b07c3330e59180253d84aba18d490e5a0a03d83))
* **web:** do not reject valid context seeds that contain angle brackets ([578b037](https://github.com/Kehl-io/nestweaver/commit/578b037a7d9a9893358e8ed6e516cf8c9bc9e603))
* **web:** drop graph-missing notes from search hits ([57dccac](https://github.com/Kehl-io/nestweaver/commit/57dccacee1512eeb0088451728fb99fb9e543992))
* **web:** honor limit on GET /api/v1/brain/notes ([d960639](https://github.com/Kehl-io/nestweaver/commit/d9606397a15de6acd52c2e855d5636d355492e78))
* **web:** honor search scope and pin search Detail selection ([fdeb360](https://github.com/Kehl-io/nestweaver/commit/fdeb3606a3d7aa082fa3c1a95242869d906eb48b))
* **web:** return 4xx for unresolved context seeds ([1501c23](https://github.com/Kehl-io/nestweaver/commit/1501c2306e2f13fa1433c9206d85db92deba97c3))
* **web:** scope phrase search and remount detail on uid change ([57c026b](https://github.com/Kehl-io/nestweaver/commit/57c026b52ddb270a906f26634abdaf28556fe058))
* **web:** stop advertising HTTP 300 without Location for symbol names ([399819a](https://github.com/Kehl-io/nestweaver/commit/399819a79a4de99191a990524e092ef547b1672c))
* **web:** treat notes list limit=0 as empty ([a8a2a9c](https://github.com/Kehl-io/nestweaver/commit/a8a2a9c1501768a502e5552e4f88fcdcea0d2beb))

## [10.0.5](https://github.com/Kehl-io/nestweaver/compare/v10.0.4...v10.0.5) (2026-09-18)


### Bug Fixes

* **brain:** allow the incremental vault reindex wrapper's extra note-limit argument ([628d08a](https://github.com/Kehl-io/nestweaver/commit/628d08aca40c1e3e1d4203a95565d5c3caaf338f))
* **brain:** expose skipped notes on typed status and inherit note limits ([5a219f6](https://github.com/Kehl-io/nestweaver/commit/5a219f637ccd522a22bc2fd762d96d0d3646067a))
* **brain:** honor max_note_bytes on local vault index and watch ([e53a1ee](https://github.com/Kehl-io/nestweaver/commit/e53a1ee153f7b5452af6cec66d36c19a12b49609))
* **brain:** make the note size limit configurable and disclose skipped notes ([80f459a](https://github.com/Kehl-io/nestweaver/commit/80f459aa0b84a9dda30d808155d852bf2d57411b))
* **cli:** classify missing cross-repo-refs symbols as not-found ([2eb0c73](https://github.com/Kehl-io/nestweaver/commit/2eb0c73502b6e56da40c4ab5bac72101adc55ceb))
* **cli:** collapse nested skipped-note status checks for clippy ([9f4ae29](https://github.com/Kehl-io/nestweaver/commit/9f4ae29f9bf7cfa9b7c2d9f9cd3a0f5bfa4b1bb5))
* **cli:** disclose memory truncation and match cross-repo-refs help to behavior ([987c484](https://github.com/Kehl-io/nestweaver/commit/987c484dca8f652a5569be3e53922320926bc0bb))
* **cli:** dispatch memory tools and cross-repo-refs through MCP ([5647fdc](https://github.com/Kehl-io/nestweaver/commit/5647fdc7a5c00cdf879b87f44fd9ac84596022c1))
* **cli:** resolve read-symbols from each repo's recorded root when --root is omitted ([f9ec081](https://github.com/Kehl-io/nestweaver/commit/f9ec08150c2fa9cf62cd7228e19258f8338ea0df))
* **deps:** bump actions/download-artifact from 7.0.0 to 8.0.1 ([3f14ad9](https://github.com/Kehl-io/nestweaver/commit/3f14ad998d71da0327814f217a8c498facbfe8d8))
* **deps:** bump toml_edit ([82d1193](https://github.com/Kehl-io/nestweaver/commit/82d11930045ac89037a81c8182e6a060883f60c3))
* **investigate:** do not mark expand successful when a truncated body cannot be refreshed ([2180260](https://github.com/Kehl-io/nestweaver/commit/2180260b53efcd202d34b3e5dfffd73d6f954c9d))
* **investigate:** look up exact symbol names and keep pins through the token budget ([74c6e6c](https://github.com/Kehl-io/nestweaver/commit/74c6e6c0b84bc3df750de06d89be2c17486fc79f))
* **mcp:** align symbol-only kinds skip and keep extra exact pins ([b86fb14](https://github.com/Kehl-io/nestweaver/commit/b86fb14aac71b074ba1567e441289353f3a26914))
* **mcp:** do not seed project notes when project_context asks only for symbols ([e88c4ff](https://github.com/Kehl-io/nestweaver/commit/e88c4fff53bc98700b1d23bf1467fe4fc175a257))
* **stale-check:** treat a finished empty index as complete, not incomplete ([7158332](https://github.com/Kehl-io/nestweaver/commit/71583324f42eb83caca31c05c23453a4f91477f2))
* **watcher:** key the manifest cache by repo UID ([92dcba6](https://github.com/Kehl-io/nestweaver/commit/92dcba655e1980a6033122e3af0366043b10797c))

## [10.0.4](https://github.com/Kehl-io/nestweaver/compare/v10.0.3...v10.0.4) (2026-09-17)


### Bug Fixes

* **dead-code:** make manifest entry files reach every route, scoped and disclosed ([#398](https://github.com/Kehl-io/nestweaver/issues/398)) ([739ca89](https://github.com/Kehl-io/nestweaver/commit/739ca89f5221915463293d823227113da1cf8f4f))

## [10.0.3](https://github.com/Kehl-io/nestweaver/compare/v10.0.2...v10.0.3) (2026-09-16)


### Bug Fixes

* honesty for status, empty search, unknown risk, tag seeds, and read_symbols root ([#394](https://github.com/Kehl-io/nestweaver/issues/394)) ([083de8f](https://github.com/Kehl-io/nestweaver/commit/083de8f9e3d49c72ae54a1eab7155a34fb2ff8d9))
* remediate unblocked backlog items (2026-09) ([#396](https://github.com/Kehl-io/nestweaver/issues/396)) ([3032390](https://github.com/Kehl-io/nestweaver/commit/3032390e3a4213731e18ef4f9f1f5e3e9d2972b1))

## [10.0.2](https://github.com/Kehl-io/nestweaver/compare/v10.0.1...v10.0.2) (2026-09-14)


### Bug Fixes

* **deps:** upgrade Rust dependencies and migrate Tree-sitter APIs ([f120568](https://github.com/Kehl-io/nestweaver/commit/f1205680dd9166e31f2b1c8b8cc027976ca523cc))
* preserve watched graphs and emit interoperable GraphML ([#392](https://github.com/Kehl-io/nestweaver/issues/392)) ([0212ba6](https://github.com/Kehl-io/nestweaver/commit/0212ba6d9f5f534984478ad85a94ba1cc578ddc0))

### Upgrade notes

This release updates LadybugDB from 0.19.1 to 0.20.4 and changes the database storage format. Before upgrading, stop NestWeaver and save a database backup using the currently installed version. Older NestWeaver executables cannot open databases written in the new format; rollback requires restoring the pre-upgrade backup. Upgrade, restart, graph preservation, search, and backup restoration were validated on isolated databases, including a copy of a real-world knowledge vault.

## [10.0.1](https://github.com/Kehl-io/nestweaver/compare/v10.0.0...v10.0.1) (2026-09-13)


### Bug Fixes

* emit hook JSON so Cursor does not block Task subagents ([#384](https://github.com/Kehl-io/nestweaver/issues/384)) ([5149d22](https://github.com/Kehl-io/nestweaver/commit/5149d22cd885107fa5d8f047a00d87e1fff86847))
* resolve 18 scoped backlog items with validated acceptance evidence ([#389](https://github.com/Kehl-io/nestweaver/issues/389)) ([900deba](https://github.com/Kehl-io/nestweaver/commit/900debaf460fe2615afa3980e48da793dfe270b1))

## [10.0.0](https://github.com/Kehl-io/nestweaver/compare/v9.3.0...v10.0.0) (2026-09-09)


### ⚠ BREAKING CHANGES

* a consumer gating on `status == "complete"` never passed under default settings and should move to `gate_state != "degraded-unknown"`. The MCP tool descriptions, the shipped agent guide and docs/ci-integration.md are updated to say so. SARIF is unaffected: `executionSuccessful` only keys off `Failed`.

### Bug Fixes

* bug-fix round — three customer reports plus four backlog items ([#383](https://github.com/Kehl-io/nestweaver/issues/383)) ([ce594ce](https://github.com/Kehl-io/nestweaver/commit/ce594ce7191372ea7ae592ba4210f5927fa1b36b))
* harden daemon GC and cross-transport contracts ([#379](https://github.com/Kehl-io/nestweaver/issues/379)) ([c242b43](https://github.com/Kehl-io/nestweaver/commit/c242b43a1b12b0b4412e7f3c9d4016b6b9d96429))
* harden scoped retrieval and mutation diagnostics ([#381](https://github.com/Kehl-io/nestweaver/issues/381)) ([1596139](https://github.com/Kehl-io/nestweaver/commit/15961390f6c4623b9d6aae7ea1cbc79dbbdb6983))
* verify hooks, backup activity, UI ports and trigram deltas ([#382](https://github.com/Kehl-io/nestweaver/issues/382)) ([de8bf69](https://github.com/Kehl-io/nestweaver/commit/de8bf69623a0ddb3f6b5b18c860bf243e3f1dc84))

## [9.3.0](https://github.com/Kehl-io/nestweaver/compare/v9.2.0...v9.3.0) (2026-09-08)


### Features

* **mcp:** add unset_extension, reusing the gated RPC rather than a second path ([8aee280](https://github.com/Kehl-io/nestweaver/commit/8aee2803734699ff8aacbd101ba24f2ff92dc7d7))
* **parser:** give Vue, Svelte and Astro components an entry-point model ([b673b91](https://github.com/Kehl-io/nestweaver/commit/b673b918a0d0747f9a0ed1d54937731694ea8182))


### Bug Fixes

* address verified CLI MCP and publication regressions ([5ea8a49](https://github.com/Kehl-io/nestweaver/commit/5ea8a4942e38e6548650d9f6e907b0e47ca18edc))
* **ci:** stop the npm smoke gate failing once the pinned version is published ([5b07b1c](https://github.com/Kehl-io/nestweaver/commit/5b07b1c42d11f9c46464afbe240cdc19172d2849))
* **cli,daemon:** route the two sidecar DELETES through the daemon write gate ([8b0f242](https://github.com/Kehl-io/nestweaver/commit/8b0f2423e36ac450f9a804221ec92fb1e60c12f1))
* **client:** scale the daemon boot ceiling with the graph on disk ([afa125f](https://github.com/Kehl-io/nestweaver/commit/afa125f4583ebb4d134bcd060cf9de7d7796c315))
* **cli:** make blast-radius's needs-reindex exit code fire on federated calls ([a12430e](https://github.com/Kehl-io/nestweaver/commit/a12430ebf0a7186dd84c26fb5b80b5a282a74764))
* **cli:** render and read both tiers in impact and blast-radius ([0a3fa23](https://github.com/Kehl-io/nestweaver/commit/0a3fa236a9ff9e4a684d6e2f928dc82340511d4e))
* **engine:** bump RESOLVER_GENERATION for the component entry-point change ([b08cedf](https://github.com/Kehl-io/nestweaver/commit/b08cedf1d06debf1ba1524accd6680e92aba4db0))
* **federation:** recognise an unresolved repo filter by type, not by prose ([a7845fc](https://github.com/Kehl-io/nestweaver/commit/a7845fcbb114638aa7b54c43fed3d96796ff8ff1))
* **parser:** mint a Vue component for `<script setup>` too ([708d3ba](https://github.com/Kehl-io/nestweaver/commit/708d3badf4d6a8d6f8b7ead05addacfb3c7b0f9e))
* preserve restart preflight safety diagnostics ([bf0c474](https://github.com/Kehl-io/nestweaver/commit/bf0c474a6d5a346353951ab2caa9eedb3ba9256c))
* **release:** make both release verifiers runnable on macOS ([3758cce](https://github.com/Kehl-io/nestweaver/commit/3758cce124a7a76f8c2c9c2ca20e0244bce374a8))
* **release:** remove the SIGPIPE-shaped pipelines from the changelog deduper ([2af115f](https://github.com/Kehl-io/nestweaver/commit/2af115f2f8e235f75ee0080ea87354189b7413e6))
* **release:** use a portable checksum helper in the package verifier ([a1cc088](https://github.com/Kehl-io/nestweaver/commit/a1cc088aecdc15ad5223dce80452f89563eb4861))
* report manifest presence errors during deletion reconciliation ([88b2eb6](https://github.com/Kehl-io/nestweaver/commit/88b2eb6402808d49a0b79840881d8f7a21b96e33))
* **store,engine:** stop a version upgrade failing the first index ([d19d567](https://github.com/Kehl-io/nestweaver/commit/d19d56772e3b9d31575f223aefd155fab6350385))

## [9.2.0](https://github.com/Kehl-io/nestweaver/compare/v9.1.0...v9.2.0) (2026-09-06)


### Bug Fixes

* **release:** give the last three output-gated jobs a status function ([e2fa21f](https://github.com/Kehl-io/nestweaver/commit/e2fa21f8fe70b2353e7876f794bd26bb3ceea9e5))
* **release:** stop preflight failing on a correct tarball via SIGPIPE ([2753428](https://github.com/Kehl-io/nestweaver/commit/27534286db2af8aa08b301a4f89fa4faf2b150ae))
* **release:** stop the changelog dedup self-test depending on which release is newest ([0c4aa35](https://github.com/Kehl-io/nestweaver/commit/0c4aa353497150db07cd5f7eaae3539582b7c4d9))
* **cli,client:** surface two disclosures that were computed and dropped, and let a long-running command say so ([74ea5bc](https://github.com/Kehl-io/nestweaver/commit/74ea5bc398b2f38d0ddf54f63ceac79a246fd275))
* **cli,daemon,federation:** forward --no-embed across the proto boundary; make it a per-command field ([7d4d001](https://github.com/Kehl-io/nestweaver/commit/7d4d0014d7c654e19c3db3b3cddd433ac7ed66ce))
* **cli,engine,mcp:** give the direct route a semantic model, disclose what shaped an answer, and bound investigate's hydration ([06a70c2](https://github.com/Kehl-io/nestweaver/commit/06a70c25f157fd324c9f27e695951469363837ad))
* **cli,mcp:** --no-embed genuinely disables semantic ranking or is refused; disambiguate four stale_repos populations in docs ([2c3c7b4](https://github.com/Kehl-io/nestweaver/commit/2c3c7b4085b99e19b25f1a9b2e95b683ddc9030f))
* **cli:** close the nw-217b sweep's third hole (kebab/snake schema-key lookup) and revert nw-360's exit code ([2b89ead](https://github.com/Kehl-io/nestweaver/commit/2b89ead2a56789e900f35e55c129170b93e70cb9))
* **client:** shorten the idle timeout autostart uses for ephemeral --db paths ([140d4f1](https://github.com/Kehl-io/nestweaver/commit/140d4f1bc80de3d4f0bdc6413cf7ef133e379116))
* **client:** two-tier blast_radius no longer kills the federated response (nw-428 review) ([705559f](https://github.com/Kehl-io/nestweaver/commit/705559fec921f3e240717c57e17d5b6b40724e75))
* **cli:** explicit daemon start/status validate the database; repair reclaims orphaned sidecars ([c4619fa](https://github.com/Kehl-io/nestweaver/commit/c4619fa6286ae6bfa1a7ecd0745a2df914006314))
* **cli:** reclassify brain add/remove as real MCP twins in declared_cli_mcp_twin ([6c9b338](https://github.com/Kehl-io/nestweaver/commit/6c9b338200c4ffc1410666a5a0b9662008fa98fc))
* **cli:** repair the nw-217b bounds sweep and close nw-431/nw-432/nw-397/nw-360/nw-379 ([17299b3](https://github.com/Kehl-io/nestweaver/commit/17299b3e56147a3dabbbd928f7dac5fb1acb75c4))
* **cli:** wire repo-map/cluster/cross-repo-contracts/hubs/bridges to the engine and mcp fixes ([0d4131e](https://github.com/Kehl-io/nestweaver/commit/0d4131e242134c2199465bcc9c7dca50f27bb776))
* **daemon,client:** observable launchd-stop timeout; explicit escape for the ephemeral idle-timeout heuristic ([0fa2b6f](https://github.com/Kehl-io/nestweaver/commit/0fa2b6ff0463f192ec65df258f07e3e9168202aa))
* **daemon:** gc names a live daemon whose database no longer exists ([64dd910](https://github.com/Kehl-io/nestweaver/commit/64dd910ef805cb2e5adf01be5f2abaaae44e6116))
* **daemon:** wait for launchd to actually release a job before proceeding ([d9349c7](https://github.com/Kehl-io/nestweaver/commit/d9349c7f1aabebda8b093ae6f1e3e2b560c907b1))
* **engine,cli:** reorder RenderCap's scope filter ahead of its cap, disclose what it drops, and drop a per-candidate DB hit from the hot loop ([5ae23ef](https://github.com/Kehl-io/nestweaver/commit/5ae23ef32e3f25efcf76b72e5dd3aa483d40a21e))
* **engine,mcp:** rule Extension callable with enforcement, disclose the hub/bridge kind exclusion ([cf60c35](https://github.com/Kehl-io/nestweaver/commit/cf60c356d368fae191b4ecea1e4ea4067e2ed121))
* **engine:** cluster --resolution reads a resolution-keyed sidecar instead of whatever ran last ([26b3903](https://github.com/Kehl-io/nestweaver/commit/26b39034a3bb2e79b1856574d0d853018edd3eba))
* **engine:** curate the vault skip-dirs list deliberately instead of admitting everything the 9-entry list happened not to name (nw-436 review) ([31ca15b](https://github.com/Kehl-io/nestweaver/commit/31ca15be14c6c5550603570eb627482eb072a76f))
* **engine:** disclose file-level `[[repos]] exclude` prunes (nw-437) ([8fbe62b](https://github.com/Kehl-io/nestweaver/commit/8fbe62b663facf252be9ac4d24f8c1f47e4d2e67))
* **engine:** give backup_restore its own exclusive restore authority ([e74675d](https://github.com/Kehl-io/nestweaver/commit/e74675d3ccfa343eb46d4424f94f30fa7c994d42))
* **engine:** give the vault skip-dir disclosure its own honest remedy, and stop degrading every vault's coverage forever (nw-436 review) ([3fbfd6f](https://github.com/Kehl-io/nestweaver/commit/3fbfd6ffc666cf75eb03920cb9cc6fbf1dcc4836))
* **engine:** hubs/bridges stop ranking non-callable symbol kinds and bridges fails closed during a dirty publication ([af39a49](https://github.com/Kehl-io/nestweaver/commit/af39a49f372cd0b1b028e189bc79982762f3ad1f))
* **engine:** investigate repo: scope now excludes vault notes (nw-378) ([be4ebc6](https://github.com/Kehl-io/nestweaver/commit/be4ebc6210fc1eeebb54ae5706b7efc924b7ae48))
* **engine:** order rts-eval timestamps by instant, not by bytes ([15e2f35](https://github.com/Kehl-io/nestweaver/commit/15e2f359247a38d0dd773b4e8aaf0688e9f24e98))
* **engine:** repo-map discloses truncation and stops merging same-path files from different repos ([50cb6a7](https://github.com/Kehl-io/nestweaver/commit/50cb6a750de9cf1733ea05f87bd4caa0f83bd63d))
* **engine:** review round 2 — visibility parity, remedy text, project: scope leak ([c94d27e](https://github.com/Kehl-io/nestweaver/commit/c94d27e8108672a08e64f2b4e434583733ff5579))
* **engine:** stop vault indexing from inheriting the code repo skip-dirs list, and disclose every prune it makes (nw-436, nw-196) ([6e29dbd](https://github.com/Kehl-io/nestweaver/commit/6e29dbdc536e8ab903612f8f964c064ff0106ebe))
* **engine:** verify per-database write leases before trusting Borrowed ([ceade73](https://github.com/Kehl-io/nestweaver/commit/ceade732e211381fdeaa5979732e3267541e7676))
* **mcp:** blast_radius resolves --repo by name/uid, refuses unresolvable (nw-428) ([5f9e85c](https://github.com/Kehl-io/nestweaver/commit/5f9e85cd988d91b93e0ac846575673a32e04a6ec))
* **mcp:** cross_repo_contracts attributes rows to a repo, and publication messages stop asserting TRANSIENT past the expected window ([1b0c42c](https://github.com/Kehl-io/nestweaver/commit/1b0c42c007e86a0d94c8800b58534cf3d9ae6fea))
* **npm:** declare a minimum supported Node version (nw-433) ([057fac9](https://github.com/Kehl-io/nestweaver/commit/057fac9db54012a670894d5e07b6357b539b66ec))
* **npm:** declare the engines floor the package actually needs, not the LTS policy floor ([542fdb0](https://github.com/Kehl-io/nestweaver/commit/542fdb02f757e89720f1cc6fb48b2c6eaa1f3964))
* **npm:** make isMuslLinux fail open when the report is unreadable, not just undefined-glibc (nw-433) ([903c932](https://github.com/Kehl-io/nestweaver/commit/903c9328f79021f588914ed17aa96853b76d11f1))
* **npm:** resolve the bin script through npm's install symlinks (nw-433) ([dae8b30](https://github.com/Kehl-io/nestweaver/commit/dae8b30a11f5016afee6471b15026cfb87752ee8))
* **npm:** stop declaring a libc constraint that refuses every macOS install (nw-433) ([eac6410](https://github.com/Kehl-io/nestweaver/commit/eac6410a2166242cebfb41edf2502a320fea795b))
* **parser,engine:** gate languages_without_entry_points on a capability check (nw-435) ([ffe3eb3](https://github.com/Kehl-io/nestweaver/commit/ffe3eb3100d5498b72c6fd695923f2e4e23a1ac4))
* **parser,engine:** model script/module top-level as an entry point (nw-435) ([774b1c4](https://github.com/Kehl-io/nestweaver/commit/774b1c4e6c4ee81fdde6ae294e5a8f846bdb30fb))
* **parser:** capture C++ calls with explicit template arguments (nw-434) ([d93548b](https://github.com/Kehl-io/nestweaver/commit/d93548b8595732049db5e02314de61b04b4d4206))
* post-9.1.0 regression sweep — 26 items, incl. the npm install blocker ([06e4790](https://github.com/Kehl-io/nestweaver/commit/06e47906dab1ac7ed5105b129b248daf2ee697aa))
* **release,npm:** dedupe merge-commit changelog entries and ship per-platform npm packages ([827034e](https://github.com/Kehl-io/nestweaver/commit/827034e8601c83007838cdd4f62ff6fde02f8847))
* **release:** give the last three output-gated jobs a status function ([111d3e9](https://github.com/Kehl-io/nestweaver/commit/111d3e9aa1bbc528bc9efbaa8b41400e7447403b))
* **release:** give the last three output-gated jobs a status function ([e2fa21f](https://github.com/Kehl-io/nestweaver/commit/e2fa21f8fe70b2353e7876f794bd26bb3ceea9e5))
* **release:** scope changelog dedup to one section, drop the impossible gitHead check ([147bd6b](https://github.com/Kehl-io/nestweaver/commit/147bd6bafe85580acf4914e1d0647bc6ec23461b))
* resolver enclosing-symbol kinds, per-platform npm packages, and retrieval correctness under scope ([3deca27](https://github.com/Kehl-io/nestweaver/commit/3deca272f9c4346afc8c83efee5e7c2f7f0704a0))
* **resolver:** apply can_contain_code to find_enclosing_symbol's exact-match branch ([3bc825b](https://github.com/Kehl-io/nestweaver/commit/3bc825b8ee49b3b68e28a307bb1408e5af57a9bb))
* stop the disclosure work leaking ticket ids into user-facing help ([9ee5345](https://github.com/Kehl-io/nestweaver/commit/9ee5345c4df91107846fce664a61ba85081b81b8))
* **store,engine:** stop discarding collected regex candidates; bound the watcher's write-gate hold ([d36ec9a](https://github.com/Kehl-io/nestweaver/commit/d36ec9ad502d37db58d93d323691dbb7f93f0f36))
* **store:** bound regex verification by the remaining deadline, not a fresh one ([ab7244d](https://github.com/Kehl-io/nestweaver/commit/ab7244d8aa827e25b078f870e98eedfdd110bae4))
* **store:** clear the namespace-claim registry before the OS flock releases ([8fb453c](https://github.com/Kehl-io/nestweaver/commit/8fb453ccaaf34995d16dddae5d41247f240fc2bf))
* **store:** reclaim orphaned Tantivy migration staging directories ([b9e6b05](https://github.com/Kehl-io/nestweaver/commit/b9e6b05105764ccadeaf86de392a2a6342cf3654))
* **store:** recover a crash-orphaned regex generation instead of deleting it ([25057a7](https://github.com/Kehl-io/nestweaver/commit/25057a7665506c122167cb3df265fe3af9be8ab2))
* **store:** refuse to adopt a crash-orphaned generation on schema mismatch ([dc518ba](https://github.com/Kehl-io/nestweaver/commit/dc518ba19312de09359d43d23815bb7640ea2797))
* **store:** sanity-check a candidate before reclaiming it as staging residue ([9b7958a](https://github.com/Kehl-io/nestweaver/commit/9b7958afadbe283cb4da195cd0d98b60e91b8af4))


### Reverts

* **parser:** drop the synthetic script/module entry-point symbol (nw-435) ([32682c0](https://github.com/Kehl-io/nestweaver/commit/32682c0d210db73a0240d1788e0b9580e4885dca))


### Miscellaneous Chores

* release 9.2.0 ([54f0b02](https://github.com/Kehl-io/nestweaver/commit/54f0b02b20c78eb7f319bdaa0be89987e601f69e))

## [9.1.0](https://github.com/Kehl-io/nestweaver/compare/v9.0.5...v9.1.0) (2026-09-04)


### Features

* **cli:** sweep CLI flag bounds against their MCP schema twins, and write down the sibling-gap rule (nw-217b, nw-217c) ([19a995f](https://github.com/Kehl-io/nestweaver/commit/19a995fd3cd3bd767b9197194cb2d27a350e00b7))
* **release,npm:** attempt npm provenance, and document the install-script failure users actually hit (nw-423, nw-358) ([786ab50](https://github.com/Kehl-io/nestweaver/commit/786ab50b2249a3ba1c68cf79a9bbb145e3f5e3ac))


### Bug Fixes

* **cli:** make `cluster` name the resolution its answer came from (nw-401) ([9d199d9](https://github.com/Kehl-io/nestweaver/commit/9d199d92683e0312c7a32ddba880aa93c5448425))
* close every finding from the independent review ([8454f03](https://github.com/Kehl-io/nestweaver/commit/8454f03c77d65bd8e2e25d2186efdd742d4d1e4d))
* close every route an independent review found still reproducing ([836b630](https://github.com/Kehl-io/nestweaver/commit/836b63024a72a17c06ab6ae0f9f3124437a6e0e9))
* close nw-373, advance nw-316, and land nw-217's remaining legs ([1bafb3f](https://github.com/Kehl-io/nestweaver/commit/1bafb3fec701b77e5e5d70fb8a12dc0187472c2e))
* close the CLI twins for the scope filters and the resolver-stale gate ([838943c](https://github.com/Kehl-io/nestweaver/commit/838943c9d69ec4df21d3141ff05464af923b8d42))
* close writer-lease and consolidation-receipt gaps from PR [#352](https://github.com/Kehl-io/nestweaver/issues/352) review ([1069f1d](https://github.com/Kehl-io/nestweaver/commit/1069f1da43842977651ea2f847a2cef52c414f33))
* correct PR [#352](https://github.com/Kehl-io/nestweaver/issues/352)'s release, writer-lease and consolidation defects ([f402870](https://github.com/Kehl-io/nestweaver/commit/f40287070b5d2a3d7e46713eaa984594f7d26f98))
* disclosure, bounds and coverage sweep across 13 items ([37bc066](https://github.com/Kehl-io/nestweaver/commit/37bc0668d79c93ad11503b428b7c912a87a65824))
* disclosure, bounds and coverage sweep across 13 items ([429e563](https://github.com/Kehl-io/nestweaver/commit/429e563919c511e7c61d5bcdf8661f01ec6030c6))
* **engine,cli,mcp:** stop blast-radius degrades opening with dead-code's sentence ([5d8cc18](https://github.com/Kehl-io/nestweaver/commit/5d8cc1878a4c9977a2faee0c25fc7159edcd2d7b))
* **engine,mcp:** break bundle locks held by dead processes; restore the resolver descriptor on the restricted route ([5307930](https://github.com/Kehl-io/nestweaver/commit/53079301c5bb72a296bc895b3c1c722e8c9f50f5))
* **engine,store,web:** close adversarial-review findings ([057a869](https://github.com/Kehl-io/nestweaver/commit/057a869564012d08f48ba58c7f8fdfe6854ef199))
* **engine:** finish nw-395 — refuse unlocked bundle writes, and stop calling an unreadable store expired ([558ea06](https://github.com/Kehl-io/nestweaver/commit/558ea061bd8e4010fa2a1837ff1b41d56acf0c55))
* **engine:** tell the caller whether a resolver-stale repository is theirs (nw-424) ([aee8168](https://github.com/Kehl-io/nestweaver/commit/aee8168767d5c513f4456963446032ba3c3f8363))
* **engine:** truncate PR comments at a char boundary, not a byte index (nw-402) ([842b208](https://github.com/Kehl-io/nestweaver/commit/842b2084aaff241893397eda58855cc843e8147f))
* harden high-priority safety contracts ([a23ac52](https://github.com/Kehl-io/nestweaver/commit/a23ac52f7cacbc169bb012186b7ba0e441a58daa))
* make resolver-staleness actionable, attempt npm provenance, sort stale_repos at the emitter ([c53f2e9](https://github.com/Kehl-io/nestweaver/commit/c53f2e9ee52429e656e5d351b623c0bddf90a0f5))
* make writer leases portable across scratch roots ([c146495](https://github.com/Kehl-io/nestweaver/commit/c1464954b67f98eddee0b7c1ac524b3467568b45))
* **npm,ci:** close review findings — dead rate-limit branch, credential in argv, vacuous test ([7c026c2](https://github.com/Kehl-io/nestweaver/commit/7c026c2f80cf86a988b632d7e1e43987f2ba93da))
* **npm,release:** reconcile the release gate with the installer contract this branch changed ([8066e8e](https://github.com/Kehl-io/nestweaver/commit/8066e8e43e206015d16ffc0fe4f27ba455f3b631))
* **npm:** make the installer's claims true and stop it failing every published version ([c67aaca](https://github.com/Kehl-io/nestweaver/commit/c67aaca61b845b9b6787795514c7737efdcfad12))
* pre-release batch — truncation panic, macOS annotation noise, cluster resolution disclosure ([811935b](https://github.com/Kehl-io/nestweaver/commit/811935bb162f9188813c2bca15794ec7e92475d3))
* **project-context:** disclose which config answered, and reroute --config instead of forwarding it (nw-316) ([cf6f3ef](https://github.com/Kehl-io/nestweaver/commit/cf6f3ef285911291bbe01b4fc00de2bce807584e))
* **publication:** make discard prove its root lock covers what it deletes (nw-373) ([c5c956a](https://github.com/Kehl-io/nestweaver/commit/c5c956a454677a63450be9a31f8508a6c138f13c))
* **release:** let release-context read the draft it validates ([00e2e80](https://github.com/Kehl-io/nestweaver/commit/00e2e80e022d12ac68f9f439427d334e2a947f5b))
* **release:** let release-context read the draft it validates ([2652777](https://github.com/Kehl-io/nestweaver/commit/26527773b225eaf6ffe5c333cf1a814aab44a244))
* restore #[cfg(test)] on nw316_route_tests ([856177f](https://github.com/Kehl-io/nestweaver/commit/856177fdb51c7fda123676dbc30995afc68641c0))
* **schema:** stop provenance stamping from destroying keys it does not own ([a0086c8](https://github.com/Kehl-io/nestweaver/commit/a0086c80949fe8a3a10a7684fb522bfa9824f479))
* security, coverage-disclosure and merge-gate sweep across 12 items ([3d46ec2](https://github.com/Kehl-io/nestweaver/commit/3d46ec23fd1ef8ea79889806aa7ac2d482b3911b))
* security, coverage-disclosure and merge-gate sweep across 12 items ([1062565](https://github.com/Kehl-io/nestweaver/commit/1062565f72c93f18897db7b524f9af3a42704a33))
* separate portable lock authorities ([2887b14](https://github.com/Kehl-io/nestweaver/commit/2887b14468db3ffbd60fa34485dc800437f85c50))
* stabilize safety checks under CI concurrency ([939c8af](https://github.com/Kehl-io/nestweaver/commit/939c8af9833df4763f7c35723aa6a30895389bb3))
* **web:** make every durable admin mutation shutdown-visible ([33085e2](https://github.com/Kehl-io/nestweaver/commit/33085e2406a38d3eac164b04f8700b668ef00f69))


### Reverts

* unpublish v9.1.0 (never actually released, corrupting release-please) ([3701a27](https://github.com/Kehl-io/nestweaver/commit/3701a274b8c1fb7ddead26db00be546b9da1ec50))

## [9.0.5](https://github.com/Kehl-io/nestweaver/compare/v9.0.4...v9.0.5) (2026-09-01)


### Bug Fixes

* **release:** use verified GNU linker contract ([#349](https://github.com/Kehl-io/nestweaver/issues/349)) ([6972765](https://github.com/Kehl-io/nestweaver/commit/6972765d9b8633a8cb8c43bdaf7a8e56ab88cb8e))

## [9.0.4](https://github.com/Kehl-io/nestweaver/compare/v9.0.3...v9.0.4) (2026-09-01)


### Bug Fixes

* **release:** bundle GCC runtime and smoke-test artifacts ([#346](https://github.com/Kehl-io/nestweaver/issues/346)) ([150e229](https://github.com/Kehl-io/nestweaver/commit/150e2292c08c8342165e12cf2cf91db54c63f4c6))

## [9.0.3](https://github.com/Kehl-io/nestweaver/compare/v9.0.2...v9.0.3) (2026-09-01)


### Bug Fixes

* **proto:** support Ubuntu 22.04 protoc ([42905f9](https://github.com/Kehl-io/nestweaver/commit/42905f9af7a5ef5ba2ace15c232291138fc1938c))
* **proto:** support Ubuntu 22.04 protoc ([3458714](https://github.com/Kehl-io/nestweaver/commit/34587146d5cfcd5f6a87fd07154f3fc9414b2d1f))

## [9.0.2](https://github.com/Kehl-io/nestweaver/compare/v9.0.1...v9.0.2) (2026-09-01)


### Bug Fixes

* **ci:** make Linux release builds portable ([eee4334](https://github.com/Kehl-io/nestweaver/commit/eee4334fd879ed37074e8603ef14ddcb638d972f))
* **ci:** make v9 Linux release builds portable ([dcc5b3d](https://github.com/Kehl-io/nestweaver/commit/dcc5b3d18dd633a18460640aade81371d3b641da))

## [9.0.1](https://github.com/Kehl-io/nestweaver/compare/v9.0.0...v9.0.1) (2026-09-01)


### Bug Fixes

* **ci:** pin gcc-12 on the 22.04 Linux runners so the release actually builds ([91d9390](https://github.com/Kehl-io/nestweaver/commit/91d939040f10d338fef282a90cfe12c5b4d5b047))
* **ci:** pin gcc-12 on the 22.04 Linux runners so the release actually builds ([b037812](https://github.com/Kehl-io/nestweaver/commit/b037812c71c2f59dbf655951b561a34042d40e15))
* **ci:** stop the release-PR lookup racing the label that identifies it ([44ae901](https://github.com/Kehl-io/nestweaver/commit/44ae9012aa01d1386a504e429335dfbee45a7046))
* **ci:** stop the release-PR lookup racing the label that identifies it ([81628db](https://github.com/Kehl-io/nestweaver/commit/81628db30edcbd311c74bed465b1e82c122bf591))

## [9.0.0](https://github.com/Kehl-io/nestweaver/compare/v8.0.0...v9.0.0) (2026-09-01)


### ⚠ BREAKING CHANGES

* **engine:** `nestweaver_engine::admin::compute_claude_hook_patch` now returns `Result<serde_json::Value, anyhow::Error>` instead of `serde_json::Value`, and returns `Err` for any `existing` that is not a JSON object — including `Value::Null`, which its documentation previously suggested passing. Library callers must handle the `Result`; pass
* **cli,setup:** `nestweaver admin install-hook` and `nestweaver setup` no longer refuse a symbolic link. abbde5d8 listed "is a symbolic link" as one of four conditions under which `install-hook` exits 1; that condition is now narrower — only a link whose target does not exist, or which cannot be resolved (a cycle), is refused. A working link is FOLLOWED: the merge lands on the file the link names and the link is left intact. Relative to 8.x the net contract still differs, which is why this footer stays: 8.x wrote through a link with a non-atomic `fs::write` and exited 0 in every case, including a dangling one, where it CREATED the target outside the project. Both of those now behave differently — the write is atomic and aimed at the canonical target, and the dangling case exits 1 naming the target and the command to re-run.
* **cli:** `nestweaver admin install-hook` now exits 1 instead of 0 when `.claude/settings.local.json` cannot be safely rewritten — it is unparseable, is not a JSON object, contains comments, or is a symbolic link. It previously exited 0 in all four cases, having overwritten the file. The success message also changed: "Hook installed (idempotent) to <path>" is now either "Hook installed to <path> (every other setting preserved)" or "Hook already present in <path> (nothing written)". `nestweaver setup` gains the same refusals on the config files it merges into, though auto-setup treats them as non-fatal as it always has.
* **cli,engine:** `server init-tls` now REFUSES a directory that already holds any of `ca.pem`, `ca-key.pem`, `server.pem`, `server-key.pem`, `client.pem` or `client-key.pem`, exiting 64 (`EXIT_USAGE`) with nothing written to stdout and the refusal on stderr. Through 8.x it printed a warning, overwrote the CA and its private key, and exited 0. A job that re-runs `init-tls` over a populated directory will now fail on its first run after upgrading to 9.0.0; that is the intended signal. Pass `--force` to replace the bundle — the refusal prints the exact invocation. `--force` replaces the WHOLE managed set, so a run that omits `--client` over a bundle that had one REMOVES `client.pem` and `client-key.pem` rather than leaving them signed by a CA that no longer exists; pass `--client` to reissue them. The replaced bundle is kept at `<output-dir>/.nestweaver-tls.backup/`, and the directory now also carries a `.nestweaver-tls.lock`. The shipped `docker-compose.yml` is unaffected: its `init-tls` service is already guarded by `if [ ! -f .../server.pem ]`.
* **cli,mcp,engine:** `dead-code` now REFUSES on a resolver-generation-stale graph instead of printing a list. On every route — CLI direct, CLI via daemon, `--json` on both, and MCP `dead_code` — a graph whose repos are below `RESOLVER_GENERATION` yields `refused: true` with `reason: "outdated_resolver"`, `resolver_stale_repos`, `needs_reindex: true` and a `remedies` array, and NO `unreachable_symbols` key at all; the CLI writes nothing to stdout in text mode and the refusal to stderr. THIS CHANGES A CI-FACING EXIT CODE: `dead-code` returned `0` with a list on a generation-stale graph through 8.x and now returns `2` (`EXIT_NEEDS_REINDEX`, the code `stale-check` already uses for the same condition), so a job that runs `dead-code` will fail on its first run after upgrading to 9.0.0 until the graph is re-indexed. That is the intended signal. Fix it with `nestweaver index --repo <path> --force` for each repo the refusal names — `--force` is required, because a generation-stale repo is already at HEAD and the incremental path writes nothing. There is no override flag. A consumer that must keep reading a list from an un-re-indexed graph has no supported way to do so, which is the point.
* **cli:** `--no-daemon` and `NESTWEAVER_NO_DAEMON=1` now only REQUEST a daemon bypass; `NESTWEAVER_ALLOW_NO_DAEMON` is the sole variable that permits it. `CI` and `GITHUB_ACTIONS` no longer confer permission. A requested but unpermitted bypass is disclosed on stderr and the command routes through an autostarted daemon anyway rather than failing, so a CI job that passed `--no-daemon` expecting an isolated direct store will keep exiting 0 while silently using a daemon. Set `NESTWEAVER_ALLOW_NO_DAEMON=1` alongside `--no-daemon` to restore the previous behaviour.
* **mcp:** MCP result provenance moved from the outer `tools/call` envelope to the result payload, and its keys lost the `nestweaver.io/` prefix. A raw HTTP MCP client reading `result._meta["nestweaver.io/sources"]`, `nestweaver.io/scope` or `nestweaver.io/stale_repos` now reads nothing; read `_meta.sources`, `_meta.scope` and `_meta.stale_repos` on the payload instead. The payload location is what the server's `initialize` instructions already promised and what both CLI routes already emitted. MCP over stdio previously sent no provenance at all and now sends it in the same place.
* **cli,mcp,daemon:** `RESOLVER_GENERATION` is bumped 3 -> 4, so every graph indexed by an earlier release is stale by design and must be re-indexed. Until it is, rankings (`hubs`, `bridges`, `repo-map`, `clusters`, PageRank order everywhere) are computed over the edges the old resolver wrote, C and C++ `MEMBER_OF` edges do not exist at all, and C++ `IMPORTS` edges are missing. Detect it with `nestweaver stale-check`: a generation-stale repo now reports `status: "outdated_resolver"` with `resolver_stale: true` and `needs_reindex: true`, and the command exits `2`. Fix it with `nestweaver index --repo <path> --force` for each repo — `--force` is required, because such a repo is already at HEAD and the incremental path writes nothing. Vaults are unaffected. THIS CHANGES A CI-FACING EXIT CODE: `stale-check` returned `0` on a generation-stale graph through 8.x and now returns `2`, so a job gating on `any_needs_reindex` or on exit `2` will fail on its first run after the upgrade until the graph is re-indexed. That is the intended signal.
* **engine:** `MarkdownIndexResult.wikilinks_resolved` / `wikilinks_unresolved`, `MarkdownSinceResult.wikilinks_resolved`, and `DocStats.total_wikilinks` / `broken_wikilinks` / `low_confidence_wikilinks` are renamed, as are the corresponding `brain_add` and `brain_doc_stats` JSON keys and two CLI summary lines. `DocStats` is `Serialize`/`Deserialize`, so this is a JSON contract change and belongs in the same release as the disclosure.
* **cli:** let --include-components stay unset so the documented default governs

### Features

* **cli:** add selective delete verbs for the two authored sidecars ([de42f33](https://github.com/Kehl-io/nestweaver/commit/de42f33c3c4ba1adbcc7279c822db6ee0bc9b54c))
* **cli:** let --include-components stay unset so the documented default governs ([c011da6](https://github.com/Kehl-io/nestweaver/commit/c011da6f76c5e1198f7c004039033a66cb673add))
* **engine,cli,daemon:** per-repo exclude globs for tracked code ([f8793c7](https://github.com/Kehl-io/nestweaver/commit/f8793c75b2e0a0e4fd08e2ab0accc9c090bbad40))
* **engine:** add selective delete for interaction and extension sidecars ([7c9608c](https://github.com/Kehl-io/nestweaver/commit/7c9608c7f511e3fd7300a852a1ad2dac1cf08ff4))
* **impact:** make the result-set cap a property of the CONTRACT, not of the transport (nw-357) ([1bdb6a1](https://github.com/Kehl-io/nestweaver/commit/1bdb6a101ce7d22279851a640cc0de39f261622d))
* **mcp:** derive tool annotations from MUTATING_TOOLS (nw-293) ([8533ba0](https://github.com/Kehl-io/nestweaver/commit/8533ba0c8f3dcf6188cbe4d74efc6635dcf7addc))
* **mcp:** window broken-links so the tiers a reviewer needs are reachable ([ced4305](https://github.com/Kehl-io/nestweaver/commit/ced4305bc317b3fe9164d75413f51592bb2d1e20))


### Bug Fixes

* **backup:** authorize `backup restore` on the database write lease, not a pidfile ([7709127](https://github.com/Kehl-io/nestweaver/commit/770912785860287fb4cc148cd67db195bbbd6541))
* **backup:** prove a restore cutover complete before deleting the last copy ([b9ae3ac](https://github.com/Kehl-io/nestweaver/commit/b9ae3ac003d6b1fc66aed38fd7d93c39435bee84))
* **brain:** say how many notes matched before --max-suggestions cut the row (nw-362a) ([6a95f76](https://github.com/Kehl-io/nestweaver/commit/6a95f768b07b7f9075bf94b08464d9289ca4f592))
* **ci:** make the release fail when it cannot publish, and verify that it did (nw-115) ([4599d8e](https://github.com/Kehl-io/nestweaver/commit/4599d8e201ab19fa8d9e775bd7f28b048f25838e))
* **ci:** ship Linux archives against a declared glibc baseline, and enforce it ([c2e0835](https://github.com/Kehl-io/nestweaver/commit/c2e0835b77a6741ad28cf438f315d92f1c3128c9))
* **ci:** sync the release lockfile however the release PR got there ([819dbd5](https://github.com/Kehl-io/nestweaver/commit/819dbd5ff47246b62ad8d0b07a227b8f160d6aac))
* **ci:** sync the release lockfile however the release PR got there ([af44f35](https://github.com/Kehl-io/nestweaver/commit/af44f35a74b0f8f270fce86a0abddd95f6671670))
* **cli,engine,mcp:** report the pre-cap total for every capped summary level ([a81858b](https://github.com/Kehl-io/nestweaver/commit/a81858b7ec01698e9dccef0e47c8e2220a33d988))
* **cli,engine:** make `server init-tls` refuse to destroy a CA it did not mint ([0a2f152](https://github.com/Kehl-io/nestweaver/commit/0a2f152fb28bd17cd2384504fa73b6a24887c745))
* **cli,mcp,daemon:** make stale-check see the resolver generation, and disclose it on repo-map (nw-370) ([8c3bd9c](https://github.com/Kehl-io/nestweaver/commit/8c3bd9cd0ab974ffc70f440a6cd6867be0b507b6))
* **cli,mcp,engine:** make dead-code refuse a deletion list on a stale graph (nw-372) ([d4cf67d](https://github.com/Kehl-io/nestweaver/commit/d4cf67d9b2f22402994584d409a3e8180b91dc72))
* **cli,mcp:** charge the token budget at the rate the renderer spends (nw-316) ([aa5f4da](https://github.com/Kehl-io/nestweaver/commit/aa5f4daaaf91bb58e60384e6d0229116611f2a69))
* **cli,mcp:** forward the clusters bounds to the daemon, clamped to its schema ([ae55333](https://github.com/Kehl-io/nestweaver/commit/ae553333f5310304a178402ed1c6c401d128bf68))
* **cli,setup:** resolve a symlinked user config instead of refusing it ([c925d49](https://github.com/Kehl-io/nestweaver/commit/c925d49af9d3a3b3fd4b1d518d856eec4d7c381e))
* **cli:** bound context --limit and name the cap that actually truncated (nw-259) ([6f1bd48](https://github.com/Kehl-io/nestweaver/commit/6f1bd481074cbc3dc12183a9a7eab20293b776e4))
* **cli:** carry the daemon's pre-cut total through `brain context` ([753229b](https://github.com/Kehl-io/nestweaver/commit/753229b5596dd3102ca33ca55b795e82b6b15a51))
* **cli:** classify broken wikilinks over the population, not the page ([6b36f54](https://github.com/Kehl-io/nestweaver/commit/6b36f54523c07fea6fae91b4cc4e35e267d3407d))
* **cli:** classify the corrupt-WAL diagnostic in the exhaustive matcher ([b01b313](https://github.com/Kehl-io/nestweaver/commit/b01b313f47c1f0d5797faeedd20089c7957b85f4))
* **cli:** disclose an unhonourable daemon bypass instead of refusing it ([d08e287](https://github.com/Kehl-io/nestweaver/commit/d08e2877fe61f81f9794a560b981fe213c83773d))
* **cli:** disclose stale rankings on the default plain-text route (nw-365) ([8ba08fc](https://github.com/Kehl-io/nestweaver/commit/8ba08fc4a592558a387ec51e68cb2e79521e946f))
* **client:** name the per-command instance override in the --config refusal ([341d7af](https://github.com/Kehl-io/nestweaver/commit/341d7af5ee7a03897506ced442361663e0362d6e))
* **client:** refuse to autostart a daemon against an unreadable write-ahead log ([c79b2d1](https://github.com/Kehl-io/nestweaver/commit/c79b2d1bf38a99762e781e93c9f2f4ad7f7369e8))
* **client:** report a daemon that will never boot instead of waiting it out ([415a5d6](https://github.com/Kehl-io/nestweaver/commit/415a5d603a03d14aba316c058b7599a63935cfba))
* **cli:** give every corruption mode a named, accurate, followable remedy (nw-285) ([1e4de63](https://github.com/Kehl-io/nestweaver/commit/1e4de6389350151b1f5abc178b192ebfd4527099))
* **cli:** give the CLI one `--json` emitter, so provenance has one author there too (nw-347) ([1ac3c59](https://github.com/Kehl-io/nestweaver/commit/1ac3c59428f957dbaa0c0635b38cacd4301fcf4c))
* **cli:** instance merge must honour a granted daemon bypass ([af9a758](https://github.com/Kehl-io/nestweaver/commit/af9a75863cfed6f3622bb94a85189c2dcce5925f))
* **cli:** make help text true, and fix the three places code was wrong instead ([3932db6](https://github.com/Kehl-io/nestweaver/commit/3932db6b78c7809d6ca308e1c7229ecc5035469a))
* **cli:** make project-context's direct route call the tool instead of restating it (nw-316, nw-218) ([1fb1a54](https://github.com/Kehl-io/nestweaver/commit/1fb1a547f927bd1571a6faf405bac97f34d67278))
* **cli:** make the impact floor clause idempotent instead of unconditional ([fd42507](https://github.com/Kehl-io/nestweaver/commit/fd4250734ca2d849ebd827055e829bbb3bed39f2))
* **cli:** name the unsupported --format/--scope pair instead of relaying the transport ([a8f6a2a](https://github.com/Kehl-io/nestweaver/commit/a8f6a2af8b8acf0466f33f255a51b4c4f252ca92))
* **cli:** one recovery runbook for an unreadable WAL, on all three paths (nw-332, nw-333) ([9412007](https://github.com/Kehl-io/nestweaver/commit/941200746c7ab57d5323a0fd8b8dcc9fe4763fa4))
* **cli:** parse and normalise `--since` at the clap boundary (nw-295) ([1c54b3f](https://github.com/Kehl-io/nestweaver/commit/1c54b3faa045ff3128fb9dedf1e489dc20ec3d0a))
* **cli:** probe readability on the vault guards that only stat it ([1f49d76](https://github.com/Kehl-io/nestweaver/commit/1f49d76dc4334fd40575efa79c9b305f1f8f3eb6))
* **cli:** put ranking staleness on the hubs/bridges JSON payload ([f3f7b3d](https://github.com/Kehl-io/nestweaver/commit/f3f7b3d2ae71f636adc9289c0ce150f2829837bf))
* **cli:** read-symbols sends the caller's root and stops printing blank bodies (nw-340) ([85f856a](https://github.com/Kehl-io/nestweaver/commit/85f856a1e6cc06f1950a4dc826b58aa568725298))
* **cli:** refuse wholly-inferred writes and make error remedies executable ([f69f633](https://github.com/Kehl-io/nestweaver/commit/f69f6330b6866a2cca6fd7143222164e4cc590b1))
* **cli:** reject an invalid export enum at parse time, as a usage error (nw-312) ([d565547](https://github.com/Kehl-io/nestweaver/commit/d565547f13bb0f756744f8d28c9503f31350b10f))
* **cli:** render clusters through one bounded renderer on both routes ([7267fe6](https://github.com/Kehl-io/nestweaver/commit/7267fe60214469442a3244bfc68934ffa5442ea6))
* **cli:** render the impact truncation note from one producer (nw-317 leg 1) ([7f01542](https://github.com/Kehl-io/nestweaver/commit/7f0154278df93fb71fa8c3d9c903017dda127599))
* **cli:** repair must not exit 0 over a database it never opened ([5a883bb](https://github.com/Kehl-io/nestweaver/commit/5a883bbb4a60afc28e612ca786e2384234dde8c1))
* **cli:** resolve a service once and render what the resolver returns (nw-311) ([2c3d61e](https://github.com/Kehl-io/nestweaver/commit/2c3d61e718109eb558880b12d0a65b4bce2d0cee))
* **cli:** stop `admin install-hook` from deleting the settings it merges into ([abbde5d](https://github.com/Kehl-io/nestweaver/commit/abbde5d85461a34714afc4d2b2dc46ec58534653))
* **cli:** take the adaptive cluster resolution from its one authority (F-DC-7) ([6df6dcb](https://github.com/Kehl-io/nestweaver/commit/6df6dcb0e36f9b066e521a82fbb429d15f78a7fa))
* **cli:** tell stale checkpoint debris apart from a live checkpoint ([3f85362](https://github.com/Kehl-io/nestweaver/commit/3f85362d2f7d41dd994443e7f7814cecab619867))
* **context:** disclose on brain_context's MACHINE routes that the answer was cut (nw-353) ([cae16cc](https://github.com/Kehl-io/nestweaver/commit/cae16cc6ac3327acc8ec31c066ee5fef77b174e1))
* **context:** put the truncation CAUSE in the payload, not only in the prose ([dd7318f](https://github.com/Kehl-io/nestweaver/commit/dd7318fd91f720bb513af7cedc490453f12a8f5e))
* **daemon,docs:** end the progress race on an observation, and cite the right tickets ([5deff62](https://github.com/Kehl-io/nestweaver/commit/5deff620390087e143be667cedace018d70d05aa))
* **daemon,engine,mcp:** let a daemon re-open a search index it could not open at boot ([40decec](https://github.com/Kehl-io/nestweaver/commit/40dececab06e2e15759a9b5a5327066225583cc6))
* **daemon,engine:** resolve the data instance live, at all six readers ([d1bb956](https://github.com/Kehl-io/nestweaver/commit/d1bb956fa538abd3c0972ccc3b070777a2b24807))
* **daemon:** reclaim a watcher whose owning client process is gone ([6a45256](https://github.com/Kehl-io/nestweaver/commit/6a45256b3a597e5ec1cb635e3efd6681924cf687))
* **engine,cli,mcp:** stop visibility alone from promoting dead code to High (nw-291) ([b27fc8a](https://github.com/Kehl-io/nestweaver/commit/b27fc8a65c4f767344668d835f647a0dbdda6031))
* **engine,daemon:** substitute the instances the merge remedy already knows ([570cc5d](https://github.com/Kehl-io/nestweaver/commit/570cc5de39ee706b4b59ae1e4b4a0860a7590493))
* **engine,mcp,federation:** report the pre-cap total for code_context (nw-320) ([fd8550a](https://github.com/Kehl-io/nestweaver/commit/fd8550a74e847c28d8db8850ce1ffa03faa42cf0))
* **engine,schema:** make body fetch total over the UID space and say why it failed (nw-301) ([b6a38d6](https://github.com/Kehl-io/nestweaver/commit/b6a38d632b0a6727dbaa62dd3f0d6b836afdb1e7))
* **engine,store,daemon:** resolve a service once, with its candidates and entry points (nw-311) ([4375c49](https://github.com/Kehl-io/nestweaver/commit/4375c497719e49fd96ea21ded850c6e6ba3194fc))
* **engine,store,mcp:** parse and normalise `since` at the boundary (nw-295) ([2300701](https://github.com/Kehl-io/nestweaver/commit/23007011f3c49917e3282718410fc95f1eea81c0))
* **engine:** a cfg-gated twin of a reachable symbol is not dead code ([d51f7b7](https://github.com/Kehl-io/nestweaver/commit/d51f7b7b7434c5ff0f102c6e6e6ed28b981d0645))
* **engine:** a path-qualified wikilink re-enters the proximity ladder ([3006148](https://github.com/Kehl-io/nestweaver/commit/3006148130c5598cab8e4a3f6ebedaff3e5743a3))
* **engine:** a scan that dropped a row must not report a clean merge gate ([d6b2922](https://github.com/Kehl-io/nestweaver/commit/d6b29229c56b3c063c188ad3ce7a2386136226d7))
* **engine:** a Spring controller class is not a route implementer ([3f7fffa](https://github.com/Kehl-io/nestweaver/commit/3f7fffa5babae403c21dff68dca53cf7e76f9550))
* **engine:** bump RESOLVER_GENERATION 3 -&gt; 4 ([2cc960b](https://github.com/Kehl-io/nestweaver/commit/2cc960b5df3df1cd0bd49da0e3ff3de691791a41))
* **engine:** bump RESOLVER_GENERATION to 2 for the lane-A resolver fixes ([d292794](https://github.com/Kehl-io/nestweaver/commit/d2927949d21ce3cdb31090e4a09624bd5da05ab3))
* **engine:** carry the manifest cache across every generation advance (nw-289) ([c5ae05f](https://github.com/Kehl-io/nestweaver/commit/c5ae05f47b55c1c3d8e9f930909f7038f5221319))
* **engine:** clear a stale unavailable_reason when the entry has a body (nw-301) ([de069f0](https://github.com/Kehl-io/nestweaver/commit/de069f01e005fe6215ac19be10474f91c8c43b57))
* **engine:** disclose every pruned directory and stop hiding native modules ([39ee90f](https://github.com/Kehl-io/nestweaver/commit/39ee90f96219161e1ffc2970b18a94d4ce51db65))
* **engine:** give the graphml export test the note field the vault index added ([77c87e1](https://github.com/Kehl-io/nestweaver/commit/77c87e10ae91899ba13ab36acace23429595b993))
* **engine:** key memory-lint templates by template, not by NoteKind ([081abc3](https://github.com/Kehl-io/nestweaver/commit/081abc395aac256038f566dcefe513e1541f4c0d))
* **engine:** resolve wikilinks by filename before title, and by nearest ancestor ([ad94698](https://github.com/Kehl-io/nestweaver/commit/ad94698932affa708942b85630875e8bc165a97a))
* **engine:** skip a binary source file instead of voiding the whole index ([f083edd](https://github.com/Kehl-io/nestweaver/commit/f083eddbde9a4c26767e4aa21de73531a32f983c))
* **engine:** stop `compute_claude_hook_patch` discarding the document it is given ([940127f](https://github.com/Kehl-io/nestweaver/commit/940127fce0a3616d3404e0ac2681c417dfcfdad9))
* **engine:** stop backup refusing a healthy graph over a stale derived cache ([ac13afd](https://github.com/Kehl-io/nestweaver/commit/ac13afd9759b029c901ed7fe888ce7c1479a954b))
* **engine:** stop calling a seedless dead-code walk "complete" coverage ([771fb3c](https://github.com/Kehl-io/nestweaver/commit/771fb3c17cfa418a3395005308805fe9459bdbf2))
* **engine:** treat an unreadable vault root as an error, not an empty vault ([9844a67](https://github.com/Kehl-io/nestweaver/commit/9844a67e8251211eb595c4079dd2ef17c8311acb))
* **investigate:** count all five caps, not only the token budget (nw-362b) ([b29dfe9](https://github.com/Kehl-io/nestweaver/commit/b29dfe9e1fcb796ecfb2cb2ae660fc332573e46d))
* **mcp,engine:** bound the clusters listing and unify the cluster ID space (nw-299, F-DC-7, F-DC-11, F-MCP-6) ([c15df32](https://github.com/Kehl-io/nestweaver/commit/c15df324cab4873f5277bfbd2d6bbef68f457fe8))
* **mcp,schema:** record only resolvable node UIDs as interaction seeds ([10081dd](https://github.com/Kehl-io/nestweaver/commit/10081ddc77094e6c61d983ec6fbadadcb3066b9f))
* **mcp:** create the bounds/total/truncation seam and bound every limit param (nw-304) ([4819a70](https://github.com/Kehl-io/nestweaver/commit/4819a701d1f48c1662d3feb52978230c04966b52))
* **mcp:** escape U+2028/U+2029 on the JSON-RPC wire ([d54d4d3](https://github.com/Kehl-io/nestweaver/commit/d54d4d33a5e550ca100c3c3ebaa41b8c7ca72409))
* **mcp:** give summary one shape and one pair of count names (nw-321) ([359ca48](https://github.com/Kehl-io/nestweaver/commit/359ca48dca36500398e6f9c3b729bc283af6a1b3))
* **mcp:** make brain_status's read-failure disclosure reachable by a test (nw-260) ([325621f](https://github.com/Kehl-io/nestweaver/commit/325621fe47be6376791c395563b437dcf0a1d253))
* **mcp:** stamp result provenance at BOTH dispatch seams, not one (nw-315) ([d51dee1](https://github.com/Kehl-io/nestweaver/commit/d51dee1a0b8502cee1007af5f907f469de490a6d))
* **npm:** claim the real package name, and stop the tarball shipping a home directory (nw-115) ([ad7378f](https://github.com/Kehl-io/nestweaver/commit/ad7378fd99c7b9af3347a968df2b65e0d07b26f3))
* **parser:** a symbol's span must cover its body — six languages, not one ([904a2dc](https://github.com/Kehl-io/nestweaver/commit/904a2dc4b1fcd7678947dca39f5f99eda26515e4))
* **parser:** bind C and C++ members to their enclosing class ([aab7902](https://github.com/Kehl-io/nestweaver/commit/aab790250ba04313beb1f4f328f6eec78b151f2a))
* **parser:** capture the function a serde attribute names as a string ([516610a](https://github.com/Kehl-io/nestweaver/commit/516610aa45471ddb2fec773499e7ddd3cf7651b5))
* **parser:** dispatch .h to the C++ grammar, not C ([6c877c9](https://github.com/Kehl-io/nestweaver/commit/6c877c9b2f1ced0ab1bbbc26b490fff3de203161))
* **parser:** give Rust impl blocks an identity distinct from the struct (nw-330, nw-349 cause 5) ([c21a587](https://github.com/Kehl-io/nestweaver/commit/c21a587344857d3087e9cf2a34638828c0866ca6))
* **parser:** give the graph the reachability edges it was missing (nw-291) ([66d180f](https://github.com/Kehl-io/nestweaver/commit/66d180fa6f191190a4ccfc5affc8db8fc4bc0c32))
* **parser:** span Python and SystemVerilog definitions on the declaration ([19845a0](https://github.com/Kehl-io/nestweaver/commit/19845a0a3a201faa0645bfca6ab7c09b98657458))
* **parser:** three modelling defects — julia call sites, reference context, SFC export kinds ([01c3d16](https://github.com/Kehl-io/nestweaver/commit/01c3d16f3f6b44fa96af11fa72910543669798ea))
* **proto,daemon,federation,mcp:** let an unset boolean stay unset across the RPC (nw-316, partial) ([91af830](https://github.com/Kehl-io/nestweaver/commit/91af8300e86ccf40cd739fa76ad96fb744bd064d))
* **rankings:** read the daemon's own stale_repos instead of recomputing a weaker one (nw-358) ([0dd98b0](https://github.com/Kehl-io/nestweaver/commit/0dd98b08d47b9baef71cecd4e2f71ecbddbe5b5c))
* remediate the v8.0.0 post-release bug hunt (nw-284..nw-331) ([b1ac8a4](https://github.com/Kehl-io/nestweaver/commit/b1ac8a40a762eac3047d524671890deecfe2fb71))
* **resolver,parser:** close the two escape hatches that kept the nw-308 gate ineffective ([5a100c2](https://github.com/Kehl-io/nestweaver/commit/5a100c26cad24df047234e7fd45fdb680277a9bb))
* **resolver,queries:** resolve TS/JS imports and capture new/re-export references ([3fe2665](https://github.com/Kehl-io/nestweaver/commit/3fe26659d00d3e9b2a978a5b412b3ee8ce8f1721))
* **resolver:** gate every name-only tier on the receiver, and resolve Rust uniform paths ([a739eb6](https://github.com/Kehl-io/nestweaver/commit/a739eb63f58ede396c8c630b77ca07eff2459649))
* **resolver:** resolve C++ #include instead of discarding it ([53af1b3](https://github.com/Kehl-io/nestweaver/commit/53af1b3f18318105d699e31e733e3cc7669dadea))
* **resolver:** tell a module-scope reference apart from a degenerate-span guess (nw-349) ([87e800c](https://github.com/Kehl-io/nestweaver/commit/87e800c51a947e26f2751b7651d94ad6ac6b18de))
* **schema,mcp,federation:** author result provenance once, at the tool layer (nw-315) ([1cc9bdf](https://github.com/Kehl-io/nestweaver/commit/1cc9bdf507d1076593908273d1d33238471e1cee))
* **schema,store,engine:** index the raw frontmatter so both search surfaces agree ([6d99b96](https://github.com/Kehl-io/nestweaver/commit/6d99b96d54317cbbb22eaae0ad4ea68b9f47ac7d))
* second backlog remediation pass — 42 ready items, four lanes ([a442624](https://github.com/Kehl-io/nestweaver/commit/a4426242c9a8f5cf2a0805a9d4836efdad10ce82))
* **store,cli:** classify the engine's SECOND corrupt-WAL phrasing, and execute the runbook (nw-332, nw-346) ([7dbe70c](https://github.com/Kehl-io/nestweaver/commit/7dbe70c850b4bf21261dd4efc213b0e9658c025f))
* **store,daemon:** reload the git-activity sidecar the daemon just wrote (nw-258) ([bf5b8d3](https://github.com/Kehl-io/nestweaver/commit/bf5b8d3b866aa9c21daee2636619d3fbfe8bb8af))
* **store,engine,parser:** persist visibility, drop discard bindings, rank dead code by importance ([6882244](https://github.com/Kehl-io/nestweaver/commit/68822441e0c151780dbe511e5bb57d08af794f66))
* **store,engine:** emit the vault's edges in the graphml export ([2644b4a](https://github.com/Kehl-io/nestweaver/commit/2644b4a04489ceb83c106dcfe870bc7fe50b7d4b))
* **store,mcp:** derive the intent enum from its parser and move the impact note down (nw-317) ([dc8e24b](https://github.com/Kehl-io/nestweaver/commit/dc8e24b824350e18ea55190ef9428fc401394f19))
* **store,mcp:** rank broken wikilinks by severity, and count the population ([1f5d4b3](https://github.com/Kehl-io/nestweaver/commit/1f5d4b31494ebd2e22a6dccc2a20ab039d892977))
* **store:** a merge moves the recorded data instance identity (nw-264) ([c66144a](https://github.com/Kehl-io/nestweaver/commit/c66144a4e918b61b8f72054b29874eb4f1fcbb32))
* **store:** count regex occurrences, not the nodes that contain one ([694da93](https://github.com/Kehl-io/nestweaver/commit/694da93663b0d85c782512896e35829e65d16329))
* **store:** disclose notes that predate frontmatter indexing, with a remedy that was run ([f00877c](https://github.com/Kehl-io/nestweaver/commit/f00877cc9fa45d263d926a0a8f632c8da7aaf406))
* **store:** give engine corruption a type, classified once at the FFI boundary (nw-346) ([32d494b](https://github.com/Kehl-io/nestweaver/commit/32d494b8d4318cb5d295dc14f83a33bb141e9bef))
* **store:** latch the engine thread bound so a test cannot disarm it (nw-265) ([9716562](https://github.com/Kehl-io/nestweaver/commit/971656223d3046563614ff8ebb75d3af1528c1d7))
* **store:** make a crash inside a database open attributable ([39437db](https://github.com/Kehl-io/nestweaver/commit/39437db95e2492e609c0c24ee7982488e36dff64))
* **store:** make a degraded whole-corpus scan observable to the caller, not just the log ([74f82da](https://github.com/Kehl-io/nestweaver/commit/74f82da050241333a132ed93b117fdeeb4ddc5a5))
* **store:** one poisoned note must not take the whole index dark ([204e116](https://github.com/Kehl-io/nestweaver/commit/204e1166ee320b25d0c587b0db2ad7ba845e2807))
* **store:** place the reindex recovery lock outside every publication slot (nw-263, nw-255) ([81f685e](https://github.com/Kehl-io/nestweaver/commit/81f685eb5964603f7c463f494818c73a25bba04d))
* **store:** run schema migrations on the path that reads the database ([741cfbf](https://github.com/Kehl-io/nestweaver/commit/741cfbf7c502a764372c70e2b2af607a2729248b))
* **summaries:** make the generator's cap a property of the STORED set, not of the code path (nw-361) ([410482a](https://github.com/Kehl-io/nestweaver/commit/410482ae0c592f3fd136e3022545ca14a8daa9e5))
* third backlog remediation pass — C++ header dispatch, truncation honesty, recovery ([0a7c460](https://github.com/Kehl-io/nestweaver/commit/0a7c4601f070a72b64d1a9f91e37bd30fd6f0777))


### Performance Improvements

* **engine:** make the score-fusion dedup linear (nw-322, leg 2) ([116f451](https://github.com/Kehl-io/nestweaver/commit/116f4516feabeed85d7fc4b6245b03526a6d43b4))


### Documentation

* **cli:** record that only NESTWEAVER_ALLOW_NO_DAEMON permits a bypass ([b3ca6ec](https://github.com/Kehl-io/nestweaver/commit/b3ca6ecf34c81adf2dadbdd80c896ad34c0c8a67))
* **mcp:** record the `_meta` relocation as the wire break it is (nw-315) ([3863735](https://github.com/Kehl-io/nestweaver/commit/38637356a06130bde34c1a1dafebdb82cdedfd0c))


### Code Refactoring

* **engine:** name the population every link count measures ([c6e05b4](https://github.com/Kehl-io/nestweaver/commit/c6e05b49b6b2afeba5a3810b380c5d4bb500bdf8))

## [8.0.0](https://github.com/Kehl-io/nestweaver/compare/v7.0.0...v8.0.0) (2026-08-27)


### ⚠ BREAKING CHANGES

* **engine,mcp,cli:** PageRank artifacts must declare `algorithm_parameters`, so `backup` and `publish` refuse a sidecar written before this change until a re-index regenerates it. `stale-check --json` gains `needs_reindex_repos`, and its text banner now reads "NEEDS REINDEX" rather than "INDEX IS STALE".
* **mcp,daemon:** a database now carries its own instance identity, minted at creation and adopted thereafter. **No re-index is required to upgrade.** An earlier commit in this release changed a config-less daemon to store under instance "default" rather than a db-path hash, which would have re-keyed an existing graph; that was superseded later in the same release — a config-less command now ADOPTS the identity already recorded in the database rather than forking it. An explicitly stated `--instance` or `--config` still wins, so config-driven instance switching is unchanged. MCP tools now reject undeclared arguments instead of ignoring them.
* **cli,daemon:** a write that states no instance against a database already holding MORE THAN ONE instance is now REFUSED rather than resolved. Under 7.0.0 it silently picked the db-path hash. The error names every instance present and the command to consolidate them. This affects mixed-convention databases — see `docs/guide/instance-id-migration.md`. Naming an instance with `--instance` or a `--config` resolves it.
* **cli:** `--refresh-wiki-hours` on `watch` and `brain watch` now refuses at invocation instead of silently doing nothing. It never functioned on EITHER route — the "Wiki refresh scheduled" message printed before the execution path was chosen, so the claim was false whether or not a daemon was running. Use `nestweaver materialize-projects --config <path>`.
* **cli,export:** `stale-check` now exits 2 (not 1) when a repo needs re-indexing; exit 1 means the check failed. Gate on `any_needs_reindex` or exit 2. `export --format graphml` now includes the vault subgraph by default; pass `--scope code` for the previous output. The default format, `cypher`, is code-only and is unaffected — only graphml honours `--scope`.
* **embeddings:** `GraphStore::delete_symbols_in_file` and `delete_symbols_in_file_on` return `Vec<String>` instead of `usize`. Callers wanting the count use `.len()`.
* **index:** `GraphStore::update_symbol_file_paths` and `update_symbol_file_paths_on` are removed. A rename re-keys symbols; delete and re-insert them instead.

### Features

* **cli:** let a human read back what agents annotate, and say who can repair ([5453853](https://github.com/Kehl-io/nestweaver/commit/5453853c5e5bf2aeee191465ad3a98ee719ded80))
* **daemon,cli:** give `context` its own RPC so both routes run one algorithm ([2460331](https://github.com/Kehl-io/nestweaver/commit/246033190170e0a764d5ae5367b5e69c3b1e73c9))
* **mcp:** add code_context, the code-only counterpart to brain_context ([b0cc037](https://github.com/Kehl-io/nestweaver/commit/b0cc037e8b8f16eae7ee69c7902939be13ff130e))


### Bug Fixes

* **cache:** stop staging the response cache through a shared temp name ([5817f77](https://github.com/Kehl-io/nestweaver/commit/5817f7780868f167a6ec5e07bd7532e2753fd24f))
* **ci,store,daemon:** close the v8.0.0 test-quality debt — mutation scope, unlocked recovery, dead lifecycle guards ([c0838ff](https://github.com/Kehl-io/nestweaver/commit/c0838ff3b99bb0798b52b9a73586208f64c827d0))
* **ci:** derive the package list from the same diff that generates mutants ([dc6caa9](https://github.com/Kehl-io/nestweaver/commit/dc6caa9ee4198b2705c480ea5159751413336c00))
* **ci:** mutate the packages the diff touches, not the whole workspace ([dadd45b](https://github.com/Kehl-io/nestweaver/commit/dadd45b4267efcfb7ffa39e0d18787bd62058de3))
* **ci:** mutate the workspace, not just the root package, and bound the job ([6c30bc4](https://github.com/Kehl-io/nestweaver/commit/6c30bc40db7cd848816a0a89982ef9da597b0b3d))
* **cli,ci:** make the daemon bypass explicit where CI relied on it implicitly ([68ec6da](https://github.com/Kehl-io/nestweaver/commit/68ec6da664a4c7d86409adc0516117f88d049045))
* **cli,export:** give stale-check an honest exit contract and export the whole graph ([aa3720a](https://github.com/Kehl-io/nestweaver/commit/aa3720afb4e4d9f6537179e125f168dab93326ec))
* **cli,mcp,daemon:** contract divergences — one route fixed, its twin left behind ([2d2134b](https://github.com/Kehl-io/nestweaver/commit/2d2134bdfaeda1201c7935ac669d24a62824078b))
* **cli,mcp,daemon:** stop five commands claiming things they never verified ([#284](https://github.com/Kehl-io/nestweaver/issues/284)) ([c211e5c](https://github.com/Kehl-io/nestweaver/commit/c211e5cff878e7ba3d08ae5cd5327dc104daf53a))
* **cli,mcp,daemon:** three contracts that said one thing and did another ([fdab0e8](https://github.com/Kehl-io/nestweaver/commit/fdab0e8a0398c3628c9a9572be8a27d3ab2fb965))
* **cli:** make `brain remove` behave like its two sibling vault commands ([a3da11d](https://github.com/Kehl-io/nestweaver/commit/a3da11d7a722849d3d372a6bc4268a37b164badb))
* **cli:** resolve watch-stop's database the way every config-aware command does ([45be48b](https://github.com/Kehl-io/nestweaver/commit/45be48b4c9743f93e777c81ea8c3c86cd0465d79))
* **cli:** stop `brain status` printing an unreadable count as zero ([d2fc406](https://github.com/Kehl-io/nestweaver/commit/d2fc40677e3d45ea80cf72ac43112cad4d909e91))
* **cli:** stop brain remove warning on success, and make the crash detector work ([a0ed21e](https://github.com/Kehl-io/nestweaver/commit/a0ed21ea285d6962d55eb9485e71237c00d4c29a))
* **cli:** stop usage errors and "needs re-index" sharing exit code 2 ([b666502](https://github.com/Kehl-io/nestweaver/commit/b666502056c30375aa022b5a0fc6cac164cc2214))
* **cli:** two routes that answered differently than the tool they mirror ([22535af](https://github.com/Kehl-io/nestweaver/commit/22535afa9bd8ef2ead3e8935114cdd58016bb7cb))
* **daemon,cli,engine:** nw-246 was unfixed on the default path ([8b4bf8e](https://github.com/Kehl-io/nestweaver/commit/8b4bf8e422e8484e799441c4e81bee0ca73c4591))
* **daemon,cli:** HOLD the write lease for the duration, do not probe and hope ([f147062](https://github.com/Kehl-io/nestweaver/commit/f147062da86ebb7cabe14ddf6b1893aa586dd9a2))
* **daemon,cli:** let the lock decide who may write, not an environment variable ([d133e21](https://github.com/Kehl-io/nestweaver/commit/d133e21447c4d4c80bb6ff6655f28696602f7880))
* **daemon,cli:** reclaim an orphaned watcher, and stop the reconciler racing teardown ([2478f3c](https://github.com/Kehl-io/nestweaver/commit/2478f3cf797b60092632d997de0e2a84a69a99ce))
* **daemon,config,mcp,cli:** close five validated reports; document a sixth ([#285](https://github.com/Kehl-io/nestweaver/issues/285)) ([327c2f0](https://github.com/Kehl-io/nestweaver/commit/327c2f08d99a19fd5b473871faf74911278b6dbc))
* **daemon,mcp,index:** check daemon version on the paths users take, and stop leaking vectors on a full re-index ([3e5c121](https://github.com/Kehl-io/nestweaver/commit/3e5c121ada408faf752ef8a138235afb613c734c))
* **daemon:** refuse a stale-version incumbent instead of reporting success ([#283](https://github.com/Kehl-io/nestweaver/issues/283)) ([4eedf2e](https://github.com/Kehl-io/nestweaver/commit/4eedf2ea2396f38087d6317913c7c4d0690e9973))
* **daemon:** serialize brain_memory_consolidate's file moves behind the write gate ([e78ea02](https://github.com/Kehl-io/nestweaver/commit/e78ea02de40097d494c5e60795b1127d9fcb7c11))
* **daemon:** stop reporting success for embeds and vault indexes that failed ([9b837ac](https://github.com/Kehl-io/nestweaver/commit/9b837ac260b4e7658199a54fdf1bcad68a6dbba1))
* **daemon:** track watcher tasks so shutdown awaits them before releasing the lock ([2fc6ea0](https://github.com/Kehl-io/nestweaver/commit/2fc6ea077f8caf70e185e88be7820a341eaf750e))
* **embeddings,cli,mcp:** close the review findings against 7.0.0's own fixes ([3e857e7](https://github.com/Kehl-io/nestweaver/commit/3e857e7aec4692e1115939b9fb3e959bf1a96d9c))
* **embeddings,daemon,mcp:** close the review findings against 7.0.0's own fixes ([a42df2f](https://github.com/Kehl-io/nestweaver/commit/a42df2f9670ae3d9abc164d703f2999edd7dd712))
* **embeddings:** restore the test attribute the new test displaced ([7e2a360](https://github.com/Kehl-io/nestweaver/commit/7e2a360e3af070b91b6b5e1bb48afc7a37027f6e))
* **embeddings:** stop a tombstoned pending upsert wedging every later flush ([073ee06](https://github.com/Kehl-io/nestweaver/commit/073ee0600460286418cc207ca38b9e21306f1711))
* **embeddings:** tombstone deleted nodes so dead vectors stop being scored ([#281](https://github.com/Kehl-io/nestweaver/issues/281)) ([520a5d9](https://github.com/Kehl-io/nestweaver/commit/520a5d9bf4b8fad23f088a3ae9ed190d1fb68f4a))
* **engine,mcp,cli:** close five defects review found in this branch ([3666c1e](https://github.com/Kehl-io/nestweaver/commit/3666c1efa8d180e6877512245d3a0235022d976a))
* **engine,store,cli:** declare pagerank parameters, match tag descendants, seal publication slots ([1187d18](https://github.com/Kehl-io/nestweaver/commit/1187d18fcd5f426a1e5bebee8a0307cae6a8c456))
* **engine:** validate the slot on rollback, not just on activation ([28c3ff7](https://github.com/Kehl-io/nestweaver/commit/28c3ff7cc426e3f145e1475841d0eca7beb81623))
* **export,cli,daemon:** make --scope reach the route users actually take ([3d92649](https://github.com/Kehl-io/nestweaver/commit/3d926496ad2f4d5c50fbd3ed7ffb2078f54e0c40))
* **export,store,mcp:** make a scoped export the subgraph it names ([4ef762e](https://github.com/Kehl-io/nestweaver/commit/4ef762ebad8e6c507f52b36dec7f5ce5d7056a01))
* **export:** make msgpack honour --scope on both routes ([9504eb6](https://github.com/Kehl-io/nestweaver/commit/9504eb68b405d51698692e08387fb5dfa1a3d1e4))
* **federation,mcp,cli:** re-honour code_context's limit across a merge ([b293e70](https://github.com/Kehl-io/nestweaver/commit/b293e7053fa23265f8e55ec815db4616569d8ad0))
* **federation,mcp:** stop the structured merger dropping required fields ([7d2598e](https://github.com/Kehl-io/nestweaver/commit/7d2598ee96ee0f04ecd5c432388b3e1a905bd846))
* **federation:** restore the #[test] my insertion stole ([5d05ed3](https://github.com/Kehl-io/nestweaver/commit/5d05ed3d0c3e03dc5b3b0d24f9ba5ac3b8dd1694))
* give the database its own instance identity, established at creation ([1ca38f5](https://github.com/Kehl-io/nestweaver/commit/1ca38f51a275d8198ea0ffb0ab441aad4e9643a6))
* **impact:** report the same `total` the daemon does, including when pruned ([fc6c55f](https://github.com/Kehl-io/nestweaver/commit/fc6c55f8355102d78273280474708f8e1e6c8c9c))
* **index:** stop a parseable-to-parseable rename failing the whole index ([#280](https://github.com/Kehl-io/nestweaver/issues/280)) ([970f57e](https://github.com/Kehl-io/nestweaver/commit/970f57e86880b57b2079371395b9103a0ccf41c3))
* **mcp,cli,daemon:** stop turning failed reads into confident answers ([52b167d](https://github.com/Kehl-io/nestweaver/commit/52b167da68bf4cc272cff69ea4e617f3c3190eff))
* **mcp,cli:** stop reporting a failed read as a confident zero ([d0c2b5c](https://github.com/Kehl-io/nestweaver/commit/d0c2b5ce178be23868885900726ad326005979b8))
* **mcp,daemon,cli:** close two MCP/CLI parity gaps — code_context and stale-ranking disclosure ([181020b](https://github.com/Kehl-io/nestweaver/commit/181020b0ae743c818c5eeeff0d0f964b3e90d7af))
* **mcp,daemon:** server-authoritative instance identity, and strict tool schemas ([b80001c](https://github.com/Kehl-io/nestweaver/commit/b80001c16b3f2ba4f35db598dd033ff8f0cd400b))
* **mcp,federation:** stop restating which tools mutate ([282eef7](https://github.com/Kehl-io/nestweaver/commit/282eef7c168fc8d525867451b2953a9755083811))
* **mcp:** apply the bounds and defaults the schemas advertise ([79c5b4c](https://github.com/Kehl-io/nestweaver/commit/79c5b4c7d3e95f5d2791426516c31c0ec3fc797b))
* **mcp:** disclose stale rankings to the agent, not just to the human ([b7014a6](https://github.com/Kehl-io/nestweaver/commit/b7014a68c51a69057792e104ec12a646b92f2f9e))
* **mcp:** drop a redundant rebinding clippy rejected ([71cf485](https://github.com/Kehl-io/nestweaver/commit/71cf48526f08abbf739473d890ba4e01571fc5ea))
* **mcp:** reject scalar JSON-RPC params at the envelope ([dd18631](https://github.com/Kehl-io/nestweaver/commit/dd18631d7847e2402f9f550285b5aa4522557054))
* nine delta findings, two of them regressions we introduced ([7d87c0f](https://github.com/Kehl-io/nestweaver/commit/7d87c0fae47cbe12c38cd8380218f45e793c40c3))
* **nw-246:** scope the guard to the SILENT fork, not to stated intent ([a5d9148](https://github.com/Kehl-io/nestweaver/commit/a5d9148a0ea33dbdd58605edaed91a8504897398))
* **pagerank:** check a declared configuration against this build's, not itself ([3ebe34a](https://github.com/Kehl-io/nestweaver/commit/3ebe34a581143f16f651daae78f5fdf793710ca7))
* **publication,cli,mcp:** refuse symlinked slots and stop guessing staleness ([57bd286](https://github.com/Kehl-io/nestweaver/commit/57bd286acf5b8fcfed866c1e3e6639c4a98f31e2))
* **ranking:** give the git-activity sidecar a repo dimension, and load it ([3b2d539](https://github.com/Kehl-io/nestweaver/commit/3b2d539d30e1eb3a2667d5788cedf7af3fba9cdb))
* **setup:** stop `setup` destroying the settings file it is editing ([97d6912](https://github.com/Kehl-io/nestweaver/commit/97d69121ea9d9b4b4daf439d5313dd17bd7c8fd0))
* six route divergences, three closed by sharing rather than restating ([1a6a281](https://github.com/Kehl-io/nestweaver/commit/1a6a281cf23257ecbd72b179241223444239fd09))
* **store,engine:** remove a duplicated #[test] and a now-unused import ([684b2d1](https://github.com/Kehl-io/nestweaver/commit/684b2d109da4b5673404f0398bb06e59ed816879))
* **store:** bound the address-space reservation on EVERY open, not just writes ([d67d031](https://github.com/Kehl-io/nestweaver/commit/d67d0310545c49eb03f66b69916b5377a0439fc4))
* **store:** bound the engine thread pool on READ opens too ([16186d7](https://github.com/Kehl-io/nestweaver/commit/16186d73d9a960db536d084db978c049e3856d88))
* **store:** bound the engine thread pool on READ opens too (nw-240, UNVERIFIED) ([0564e85](https://github.com/Kehl-io/nestweaver/commit/0564e851bf6ce673e4e4a7bce6d41cdc90846ce9))
* **store:** drop an import orphaned by moving the const guard ([b527a01](https://github.com/Kehl-io/nestweaver/commit/b527a0191e9525b5bca56c98d1023c3d3ff845a9))
* **store:** enforce the bound at compile time, not with a hollow assert ([ac902d2](https://github.com/Kehl-io/nestweaver/commit/ac902d2d78e164c10659e049899e3e9edbf66d79))
* **store:** invalidate the regex scope on a plain index write ([926194b](https://github.com/Kehl-io/nestweaver/commit/926194b7df9d25b6f404b705a4a7ecd74ef0c239))
* **store:** stop unlocked opens from clobbering an index migration ([3929692](https://github.com/Kehl-io/nestweaver/commit/39296924a7d668407d25b6022f74d7a9cef47b69))
* **test:** render stale-check help on a deeper stack ([ec88027](https://github.com/Kehl-io/nestweaver/commit/ec8802771a93ab71ce321a8485dd7507b20fa6b0))

## [7.0.0](https://github.com/Kehl-io/nestweaver/compare/v6.4.0...v7.0.0) (2026-08-22)


### ⚠ BREAKING CHANGES

* **index:** floor the --since threshold, rename file_meta_nanos, correct the platform claim
* **index:** the `<db>.filemeta.json` change-detection sidecar moves to v3 (nanosecond mtimes), and `resolution_cache::CACHE_VERSION` is bumped in lockstep as its pairing test requires. A v2 sidecar stores SECONDS in the field v3 reads as NANOSECONDS, so it is DISCARDED rather than reinterpreted — reusing it would be indistinguishable from a real edit. The first index after upgrading is therefore a FULL RE-INDEX for every existing database. This is the documented fail-open: it costs one re-index and can never mis-classify a file. Embeddings are keyed separately and are not invalidated.

### Bug Fixes

* **cli,setup,tests:** daemon gc needs no database; codex shares the MCP argv builder ([2714965](https://github.com/Kehl-io/nestweaver/commit/2714965fcaf66456af79d2435a1297aa467ab5c3))
* **daemon,setup,tests:** count the reconcile write, reconcile existing registrations, isolate the gc test ([8e68eea](https://github.com/Kehl-io/nestweaver/commit/8e68eea39c4d301363b64c67a0d8c25c44112382))
* **daemon,setup:** close PR 275 review gaps ([0ea8c4a](https://github.com/Kehl-io/nestweaver/commit/0ea8c4ae1f2191edeed6c0817740cbd4e9197827))
* **index,tests:** refresh the cached stat on a content match, and de-flake the investigate parity test ([9edcd46](https://github.com/Kehl-io/nestweaver/commit/9edcd461dab9c77ea8fcb09207f523fec48ced68))
* **index:** compare size as well as mtime, so same-second edits are not lost ([3697824](https://github.com/Kehl-io/nestweaver/commit/3697824a74449dab08bd6234331bda2457c117d2))
* **index:** floor the --since threshold, rename file_meta_nanos, correct the platform claim ([bdb8e31](https://github.com/Kehl-io/nestweaver/commit/bdb8e311ecb1b7906edf1d578b7a16cf2356c269))
* **index:** keep nanosecond mtimes so same-second edits are never lost ([72b1f9a](https://github.com/Kehl-io/nestweaver/commit/72b1f9a73216252d4c2da79796e8b8964b954dba))
* **regex:** give the trigram reconciler an owner, and move interaction tracking into config ([0f10e28](https://github.com/Kehl-io/nestweaver/commit/0f10e28ee44d3e242f6f94a820c23d4a9615ebf2))
* **setup:** distinguish explicit and bare config candidates ([3125048](https://github.com/Kehl-io/nestweaver/commit/3125048fe7d9d0e4b31c2298865a2ad75bc350c8))

## [6.4.0](https://github.com/Kehl-io/nestweaver/compare/v6.3.0...v6.4.0) (2026-08-21)


### Features

* **config:** accept trigram refresh through `[indexing] with_trigrams` ([19a2ff5](https://github.com/Kehl-io/nestweaver/commit/19a2ff5675cb5073b9f9636a7655df325c1125b1))
* **publication:** reclaim slots nothing can still reach ([27714be](https://github.com/Kehl-io/nestweaver/commit/27714be40d363e666fd37fea2d2cb051bd549948))


### Bug Fixes

* address four review findings, all confirmed real ([6f045e0](https://github.com/Kehl-io/nestweaver/commit/6f045e05545e27e6eb272f0286de8e361d3c95d3))
* address second review round — cross-process lock, corruption recovery, migration reach ([26a6e3a](https://github.com/Kehl-io/nestweaver/commit/26a6e3ab0e75a9c9b05b4551cf1b12cd2af5c10e))
* **blast-radius:** disclose when cluster data is absent, not just when it fails ([1560bbc](https://github.com/Kehl-io/nestweaver/commit/1560bbc81649c64c058cf406d3f97f835378e8ac))
* **brain add:** surface per-file skip reasons on the daemon path ([9f4d034](https://github.com/Kehl-io/nestweaver/commit/9f4d034e31ae1cf42bc0b62e87e7258aca961f0d))
* **cli:** bound clusters and summary output, and report what was dropped ([4a05074](https://github.com/Kehl-io/nestweaver/commit/4a0507418934dc9c768e67fb508e2fa1c7a1da10))
* **cli:** bound daemon RPCs with a client-side timeout ([386d976](https://github.com/Kehl-io/nestweaver/commit/386d9760490b0722bb6629158c211759bf97009f))
* close six CLI and vault contract defects ([9bc2050](https://github.com/Kehl-io/nestweaver/commit/9bc20509f7ce9816ba15b11686e0d2156da3d827))
* **contracts:** index OpenAPI 3.1 specs instead of aborting on them ([862946e](https://github.com/Kehl-io/nestweaver/commit/862946eb63606ad3063461f7b868312424472ffa))
* **contracts:** mint HTTP contracts from Express and Fastify routes ([ecda521](https://github.com/Kehl-io/nestweaver/commit/ecda52117ff3990d9961788372aa836270db0bb7))
* **daemon:** anchor instance identity to the base db so a cutover cannot orphan the daemon ([a9d91b2](https://github.com/Kehl-io/nestweaver/commit/a9d91b20efc4a56dd29de1b5fc9261e052e8cd07))
* **daemon:** make the daemon test suite pass on macOS, and gate it in CI ([f3e2529](https://github.com/Kehl-io/nestweaver/commit/f3e2529c77055f79439facd426df6b1c157d8a0c))
* **dead-code:** stop reporting exported symbols as high-confidence dead code ([90dfa3e](https://github.com/Kehl-io/nestweaver/commit/90dfa3eb2573b28722994c02e43df01230706e64))
* **embed:** treat config_sentence_transformers.json as the optional artifact it is ([8f85604](https://github.com/Kehl-io/nestweaver/commit/8f85604b147477ed4e5c8841d1f66755ae3dbf58))
* **eval:** score seeds, and reject mistyped judgment keys ([4c4672f](https://github.com/Kehl-io/nestweaver/commit/4c4672f0adf04eef68ce0ac84002a025d60a41b1))
* harden publication and query lifecycle regressions ([c7d513d](https://github.com/Kehl-io/nestweaver/commit/c7d513d784174621fc4237fecd2ad0f13eba8750))
* **impact:** apply --repo to uniquely-resolving names, not just ambiguous ones ([a0e1662](https://github.com/Kehl-io/nestweaver/commit/a0e1662aa64b8a641a3d1533cdfcbea9d683f245))
* **indexing:** survive non-UTF-8 sources; explain OpenAPI 3.1 failures ([c0d6475](https://github.com/Kehl-io/nestweaver/commit/c0d6475afa317436a052b25c9f2bed55cb47f6ae))
* **lint:** make `clippy --workspace --all-targets -D warnings` pass on macOS ([01c585b](https://github.com/Kehl-io/nestweaver/commit/01c585b8a2c67e9e3e3235bbd6dbb6806b294317))
* **parser:** index only module-scope JS consts, not block-locals ([8c059e1](https://github.com/Kehl-io/nestweaver/commit/8c059e1ba7c011c3979ec2fadf65839f1630d1cd))
* **parser:** index wikilinks in YAML frontmatter ([aa2e7de](https://github.com/Kehl-io/nestweaver/commit/aa2e7debf96a9053e31e95357a46bb55e057f9ec))
* **parser:** recover calls written inside Rust macro bodies ([5a453b9](https://github.com/Kehl-io/nestweaver/commit/5a453b9594bbd722cfcfdff518f0ccd74808337d))
* **parser:** report note line numbers as file-absolute, not body-relative ([1074a86](https://github.com/Kehl-io/nestweaver/commit/1074a865a1bd668875db640597e6cf7f33d96720))
* **parser:** stop indexing markdown anchors and hex colours as tags ([b50c8eb](https://github.com/Kehl-io/nestweaver/commit/b50c8ebf758635106725939da6ebda94088da9ab))
* **pr-impact:** emit the full contract on the empty-diff path ([1bc33ea](https://github.com/Kehl-io/nestweaver/commit/1bc33ea2b1669e90efd433be4d717cb2978396f0))
* **projects:** recognise the Workspaces layout, and stop writing silently ([b1b40eb](https://github.com/Kehl-io/nestweaver/commit/b1b40eb49ef820beda82af14032aed5407baf617))
* **publication:** give an unacknowledged cancellation a way out ([5d84db2](https://github.com/Kehl-io/nestweaver/commit/5d84db24357e67d2c33bde35dc41edb74f563298))
* **publication:** verify the PageRank fingerprint, and classify permanent failures ([0a804e4](https://github.com/Kehl-io/nestweaver/commit/0a804e4f542955361b164872809ab2354b3112ee))
* **ranking:** let PPR abandon work for a disconnected client ([b5f48f7](https://github.com/Kehl-io/nestweaver/commit/b5f48f718e693d2de2730851fc900da588257c2d))
* **regex:** AND a literal's trigrams instead of ORing them ([e09f1e7](https://github.com/Kehl-io/nestweaver/commit/e09f1e7d1949405d86630dcb522935911164e456))
* **resolver:** resolve a named import to the symbol it names ([b96a13a](https://github.com/Kehl-io/nestweaver/commit/b96a13a1ee9909698a766f30de48249168676995))
* **resolver:** resolve fully-qualified calls without a matching use ([69dc065](https://github.com/Kehl-io/nestweaver/commit/69dc06576826d6a5c9600480204f813d4d4a90aa))
* **resolver:** stop method calls binding to unrelated same-named symbols ([0ed3d77](https://github.com/Kehl-io/nestweaver/commit/0ed3d7700b5a4167e6542bf421f129b00875bdd0))
* **robustness:** stop sizing allocations from untrusted lengths ([72a75cd](https://github.com/Kehl-io/nestweaver/commit/72a75cd7b11462756a1ff45b700eea2ae91c40b7))
* **tests:** repair the two pre-existing macOS integration failures, and nw-137 ([508fc54](https://github.com/Kehl-io/nestweaver/commit/508fc54df542d2933b727f0d76f6b65f8aca7236))
* **trigrams:** carry the policy across the daemon RPC as three states, not a bool ([753f124](https://github.com/Kehl-io/nestweaver/commit/753f12468fcb93ee594002908456aa8a97abfb05))
* v6.3.0 hardening — close every ready high/medium bug ([195a895](https://github.com/Kehl-io/nestweaver/commit/195a89551b7d12cd75d2b6f0d76d8ed2648fff9d))
* **vault:** resolve .md-suffixed and path-qualified wikilinks ([889b593](https://github.com/Kehl-io/nestweaver/commit/889b593d30afbae1ca8b6a180b616c61f63de30f))


### Performance Improvements

* **hubs:** select top-N with a bounded heap instead of sorting the corpus ([f2c8f67](https://github.com/Kehl-io/nestweaver/commit/f2c8f671ed96aeeb1ee1041251870447ef9ee886))
* **ranking:** hand PPR an Arc handle instead of deep-copying the graph ([818b721](https://github.com/Kehl-io/nestweaver/commit/818b7218915798006ec07c801f34f9588f7ecdde))
* **regex:** collect a scope's sections with one scan, not one query per note ([7415ef6](https://github.com/Kehl-io/nestweaver/commit/7415ef69a3068e80604124d47d5373bfa90b1e09))
* **store:** defer the embeddings payload checksum to first vector access ([c5a1844](https://github.com/Kehl-io/nestweaver/commit/c5a1844b87c96efe000322fd2c7e0922bad05eda))
* **store:** hydrate UIDs through the primary-key index, not an OR chain ([d69ddfa](https://github.com/Kehl-io/nestweaver/commit/d69ddfa528349a79b384e54f8b5b52a6f9512047))

## [6.3.0](https://github.com/Kehl-io/nestweaver/compare/v6.2.0...v6.3.0) (2026-08-20)


### Features

* publish database-bound regex and embedding indexes ([#270](https://github.com/Kehl-io/nestweaver/issues/270)) ([c1f891d](https://github.com/Kehl-io/nestweaver/commit/c1f891df79e48ae6ef31fde6fe4649d1aaefbdad))

## [6.2.0](https://github.com/Kehl-io/nestweaver/compare/v6.1.1...v6.2.0) (2026-08-18)


### Features

* **index:** harden source coverage and trigram refresh ([#267](https://github.com/Kehl-io/nestweaver/issues/267)) ([b40d7d9](https://github.com/Kehl-io/nestweaver/commit/b40d7d98ae27d57f6865fc54bb5165a0461c8864))

## [6.1.1](https://github.com/Kehl-io/nestweaver/compare/v6.1.0...v6.1.1) (2026-08-17)


### Bug Fixes

* **cli:** honor configured database across commands ([ad0619f](https://github.com/Kehl-io/nestweaver/commit/ad0619fb0e50e65253b52ea74d99f2969f65fbf2))
* **daemon:** scope writer leases to mutation batches ([dcef9a7](https://github.com/Kehl-io/nestweaver/commit/dcef9a770189c228bc297932bc76fcad5e9eb9bf))
* **engine:** settle watchers and preserve project state ([6066b75](https://github.com/Kehl-io/nestweaver/commit/6066b7586b13fe29a779a4c696033c006b4195ea))
* harden database routing, watchers, and graph replacement ([9bf9ba8](https://github.com/Kehl-io/nestweaver/commit/9bf9ba88128bc999994ecd4bec623423668f788c))
* **store:** make bulk graph replacement failure-safe ([598d0c1](https://github.com/Kehl-io/nestweaver/commit/598d0c1787fdcbfff1738ff72f1357926fcd2f23))

## [6.1.0](https://github.com/Kehl-io/nestweaver/compare/v6.0.0...v6.1.0) (2026-08-16)


### Features

* **daemon:** count served brain status documents in a witness counter ([5a5d952](https://github.com/Kehl-io/nestweaver/commit/5a5d9524b105b028e568a1a59071efb2a996cdb7))


### Bug Fixes

* **cli:** align the still-draining message and drain docs with live-index semantics ([631a7ae](https://github.com/Kehl-io/nestweaver/commit/631a7aee9261361a556d5bf232f691d7011954d2))
* **cli:** cover the owner-release gate in restart restore, honest restore remedies ([892620e](https://github.com/Kehl-io/nestweaver/commit/892620eb87faf9509ca2e7499da13b1b8cbca834))
* **cli:** do not claim the incumbent was stopped when its flock is still held ([f27eeb0](https://github.com/Kehl-io/nestweaver/commit/f27eeb0e0fab4555bf08c194457ce965d090f656))
* **client:** adopt a pidfile-less daemon on socket peer credentials ([eb98284](https://github.com/Kehl-io/nestweaver/commit/eb982843859f9a4a59d143cf73fe60d731e95b29))
* **cli:** forward every brain status warning to text output ([352fc56](https://github.com/Kehl-io/nestweaver/commit/352fc564add453c863abbfa72c97319c6ddecce4))
* **cli:** keep the UI port answering across a daemon outage ([9ad09e3](https://github.com/Kehl-io/nestweaver/commit/9ad09e308995132405bfdc2cedb1490c2cec91a3))
* **cli:** no dangling "see warning" pointer for an in-flight publication ([b1d0872](https://github.com/Kehl-io/nestweaver/commit/b1d0872c7e4c1c3b59218cff982d7e3c47f36b73))
* **cli:** say only what the pidfile-flock probe establishes after a failed restart ([01c11fe](https://github.com/Kehl-io/nestweaver/commit/01c11fe772d420ed6d702053d021451223f74f09))
* **cli:** scope the bypass warning's in-band marker claim to brain status ([5fd954e](https://github.com/Kehl-io/nestweaver/commit/5fd954ee1f88d0c9caf924d5b725da644c7c0b3d))
* **cli:** serve the daemon brain status schema on the direct path ([49cbecb](https://github.com/Kehl-io/nestweaver/commit/49cbecb33d7b6c58ae1e15ccb396803a506bd080))
* **cli:** un-wedge restart/start --config behind a dead launchd incumbent ([f5df1c4](https://github.com/Kehl-io/nestweaver/commit/f5df1c492a5dba14f4b3ff8215204012c3da629d))
* **cli:** verify the daemon's UI port before claiming recovery ([2757e00](https://github.com/Kehl-io/nestweaver/commit/2757e00103ffd040f2cdd8338780381a0cb5a727))
* **daemon:** correct gc help text and race docs, dedupe sweep roots ([c826d62](https://github.com/Kehl-io/nestweaver/commit/c826d6240a645b7819d37e770b8d3ef930138ad7))
* **daemon:** distinguish a live index job from a stuck flag in the drain ([471f61b](https://github.com/Kehl-io/nestweaver/commit/471f61b1880f9afc48159e1703d806e0d16d864f))
* **daemon:** gate daemon restart on the database write lock, not the pidfile lock ([54ff6e1](https://github.com/Kehl-io/nestweaver/commit/54ff6e197aaf8d7441b8b77b96f70110bb9d6d6c))
* **daemon:** reclaim orphaned runtime and socket-fallback dirs ([97015f8](https://github.com/Kehl-io/nestweaver/commit/97015f80ca48c4534507a9b3f093cadca4ee583d))
* **engine:** fail closed when the owner PageRank cache is wiped before sidecar save ([56dfa59](https://github.com/Kehl-io/nestweaver/commit/56dfa5928d2983f5528eb1a2e5019d00ace9632a))
* **engine:** fold the is_wedged gate into needs_forced_repair ([1e099aa](https://github.com/Kehl-io/nestweaver/commit/1e099aa9617c8878d6074d9036b485e20b382030))
* **engine:** fold the is_wedged gate into needs_forced_repair + pin the read-only boot gate ([242a65e](https://github.com/Kehl-io/nestweaver/commit/242a65ed00f69650c14c093102ae374fc8c89d33))
* **engine:** publish the fresh PageRank sidecar before retiring the dirty marker ([fd7e918](https://github.com/Kehl-io/nestweaver/commit/fd7e91844dabba393bc10fd6c3ef480f9e2dd980))
* **mcp:** derive brain_status warnings and publication from one path, one read ([f2c0976](https://github.com/Kehl-io/nestweaver/commit/f2c0976a877cc4d7d839bd4e8a954cf61a11fccd))
* **mcp:** give the wedged-publication warning a kind and share the builder ([66f698e](https://github.com/Kehl-io/nestweaver/commit/66f698e30d78ebccc75d524f9ed17880e6c079d1))
* **store:** fail ranking queries closed during dirty index publication ([98978e4](https://github.com/Kehl-io/nestweaver/commit/98978e4e5d82a14cd650bef4b415338317e610ce))
* **store:** name the ranking-unavailable refusal as a StoreError variant ([8e232d5](https://github.com/Kehl-io/nestweaver/commit/8e232d5981468b8ae5e0917b9703c5bcc709c92c))

## [6.0.0](https://github.com/Kehl-io/nestweaver/compare/v5.0.0...v6.0.0) (2026-08-14)


### ⚠ BREAKING CHANGES

* **daemon:** for the whole drain window every write in the system hard-fails with `UNAVAILABLE` and no successor daemon starts, because autostart adopts the draining daemon on its held pidfile flock. "Retry against the daemon that starts next" therefore means polling until the current one exits — 21 minutes on a large index in review testing. This is the intended, honest behaviour, but it is a larger user-visible change than "new writes are refused" suggests: a CI job or agent loop that writes during a stop will fail for the entire drain rather than block or queue.
* **daemon:** write RPCs now fail with `UNAVAILABLE` once the daemon has begun shutting down, instead of being accepted and extending the drain. A client that submits a write between `daemon stop` (or the Shutdown RPC) and the daemon's exit will see that error where it previously saw the write succeed. It is retryable against the daemon that starts next.
* **daemon:** `nestweaver daemon stop` no longer SIGKILLs a daemon that is still draining when the stop grace expires. It reports what is in flight, leaves the daemon running and serving reads, and exits non-zero instead of exiting zero after a kill. Scripts that treated `daemon stop` as a guaranteed terminate — or that relied on its exit status being zero — must now pass `--force` (SIGTERM, 10s, then SIGKILL) or send `kill -9` themselves. `NESTWEAVER_STOP_GRACE_SECS` is no longer a kill deadline; it only bounds how long the command watches.

### Bug Fixes

* **build:** link one copy of zstd instead of suppressing the duplicate ([359571e](https://github.com/Kehl-io/nestweaver/commit/359571e60d6ba56f913905b3263ee3efe9fa035a))
* **daemon:** drain on SIGTERM with listeners up, never SIGKILL on a timer ([fd1adf4](https://github.com/Kehl-io/nestweaver/commit/fd1adf402a435ea10f60994a3bd29d523501a1bf))
* **daemon:** fail fast on refused writes and stop misreporting a clean stop ([cbdf70c](https://github.com/Kehl-io/nestweaver/commit/cbdf70c081c455ade9f1e422a888520fa844bf1f))
* **daemon:** refuse new writes during the drain and keep listening for SIGTERM ([aa9126c](https://github.com/Kehl-io/nestweaver/commit/aa9126c4f064d7c4540d88a81fed306cd177d19d))
* **federation:** carry honesty fields through the structured merge ([26d3979](https://github.com/Kehl-io/nestweaver/commit/26d3979b15bad5e34ba26031f6a26f55978f7ce6))
* index-publication recovery, one copy of zstd, federated honesty fields ([62ca4c1](https://github.com/Kehl-io/nestweaver/commit/62ca4c125767d54d090d7121b43f6082147b4de9))
* **index:** atomic marker rewrite; correct two overclaiming comments ([f29850c](https://github.com/Kehl-io/nestweaver/commit/f29850ce095d66deb4d88a598684831dc1bdffb4))
* **index:** rank unified on recovery, add repair --force, stop waiting on wedges ([c42098f](https://github.com/Kehl-io/nestweaver/commit/c42098f5f5531e12bb670d50e0bfee86cbf993bf))
* **index:** recover abandoned index publications and surface the condition ([c779c27](https://github.com/Kehl-io/nestweaver/commit/c779c271ce3df4065090f0ac24e9a400d4ccf269))
* **store:** reject truncated zstd input instead of decoding it short ([eebbd44](https://github.com/Kehl-io/nestweaver/commit/eebbd4432632c478ad7a334351fa12a5e51347a6))

## [5.0.0](https://github.com/Kehl-io/nestweaver/compare/v4.1.2...v5.0.0) (2026-08-13)


### ⚠ BREAKING CHANGES

* **store:** `ResponseCache::open` takes a third argument, the caller's response-shape version. It is public API of `nestweaver-store`, so this is a breaking signature change and b42d580 mislabelled it as a patch-level fix.

### Features

* **cli:** show embed progress and name what a blocked write is waiting on ([c0ce343](https://github.com/Kehl-io/nestweaver/commit/c0ce34316e9f8e79de951f9af6c481ee710c48b2))
* **daemon:** report embed-pass progress and write-lock contention ([2d392a0](https://github.com/Kehl-io/nestweaver/commit/2d392a04f64bf96ab514f7604a7e2df8cb944265))
* **proto:** expose embed-pass progress and write-path depth on brain_status ([5e55b62](https://github.com/Kehl-io/nestweaver/commit/5e55b62d0cf38667d4b386e9762cc14c680db087))


### Bug Fixes

* **cli:** accept leading global flags before the daemon subcommand ([d054cd2](https://github.com/Kehl-io/nestweaver/commit/d054cd2439a147105c6582c067501a87252c6b67))
* **client:** stop an auto-start from unlinking a live daemon's socket ([b11b823](https://github.com/Kehl-io/nestweaver/commit/b11b82385f024d6dcbb6c2b52f13e375fb9b54ef))
* **cli:** keep the wait notifier from going silent or misattributing progress ([7abbec4](https://github.com/Kehl-io/nestweaver/commit/7abbec45a96088846e4a9a207e1c61a1fa0b98c5))
* **cli:** let `daemon stop` reach a daemon selected by NESTWEAVER_DB ([c2644b9](https://github.com/Kehl-io/nestweaver/commit/c2644b9d6247e699fe57c3e51601f24f808848d0))
* **cli:** match the daemon subcommand by argv position, not by token membership ([fcc3079](https://github.com/Kehl-io/nestweaver/commit/fcc3079cfa338f8333c3c90a5efa88c60064e8cc))
* **cli:** restore macOS cmdline identity for pidfile-sourced PIDs ([1b88d97](https://github.com/Kehl-io/nestweaver/commit/1b88d97ea0cbfd20b1f628df860f8cb2ef89719d))
* **cli:** restore parent tracing on the daemonize error path ([6f36030](https://github.com/Kehl-io/nestweaver/commit/6f36030c77292b3170eb0d9b260365f61b9741ae))
* **cli:** stop `daemon start` from silencing the daemon's own log file ([f12c859](https://github.com/Kehl-io/nestweaver/commit/f12c859f7ccd591c11df853cfcd933204aa3578a))
* **cli:** stop a failed daemon start from leaving a pidfile naming a dead PID ([c848828](https://github.com/Kehl-io/nestweaver/commit/c8488286470b0fefd56174d4921c09030968dd3e))
* **daemon:** make an embed-progress snapshot indivisible ([c141036](https://github.com/Kehl-io/nestweaver/commit/c14103659165f418f0e56394b013e99ceca92611))
* **daemon:** make every writer stamp the write gate, not just RPC handlers ([ac1d283](https://github.com/Kehl-io/nestweaver/commit/ac1d2834d5c6eedb1b5327f49d8aa159fd70e6e9))
* **daemon:** never signal a process on database-lock evidence alone ([cfa0c0e](https://github.com/Kehl-io/nestweaver/commit/cfa0c0e32088747e6dac4a750ad22a2be8252e99))
* **daemon:** prove runtime ownership with the database lock, not the pidfile path ([aae7181](https://github.com/Kehl-io/nestweaver/commit/aae7181e7cdaca0e7c018fe22418c3682e3cf77c))
* **daemon:** prove state-dir ownership with the database lock, not the pidfile ([6e0e0f2](https://github.com/Kehl-io/nestweaver/commit/6e0e0f246f2a7c4edc8b7a7904be4c6864cc386c))
* **daemon:** re-bound the shutdown drain and correct its remedy advice ([6ce7982](https://github.com/Kehl-io/nestweaver/commit/6ce798236f07b9607a0e1f4e8d95eefb217f0cd6))
* **daemon:** report both ownership proofs, and stop empty pidfiles from refusing ([d202213](https://github.com/Kehl-io/nestweaver/commit/d2022139d38fd95e5f85eaa4936f075714e5de6d))
* **daemon:** stop an overlapping embed pass from falsifying status ([9bcab05](https://github.com/Kehl-io/nestweaver/commit/9bcab05cd24d903f832b866965788d8d9b7a02f0))
* **daemon:** stop the drain ceiling claiming a shutdown it cannot force ([fa1b82f](https://github.com/Kehl-io/nestweaver/commit/fa1b82ff0e1bb95de4620c901e64c40fcc256a26))
* **federation:** carry brain_search honesty fields through the hybrid merge ([90feaa4](https://github.com/Kehl-io/nestweaver/commit/90feaa41fa00e66cc529138203cbbc70785c72fc))
* **federation:** drop the unreachable honesty marker and correct three stale claims ([94863dd](https://github.com/Kehl-io/nestweaver/commit/94863dd880a78232179734b259dc9410100a501d))
* **mcp:** emit semantic honesty fields from in-process brain_search ([d0a2053](https://github.com/Kehl-io/nestweaver/commit/d0a20538acd5bae2450b969da4c63643b4b35ecf))
* **store:** narrow the response-shape digest and correct its decode claim ([3e46d74](https://github.com/Kehl-io/nestweaver/commit/3e46d741fe233b52d5cdf65fac03ff5d8cc8f0d4))
* **store:** stop the response cache serving pre-upgrade response shapes ([b42d580](https://github.com/Kehl-io/nestweaver/commit/b42d580b36fa48e5be1777679b59dd6fa2da8630))
* Wave A honesty cluster + hardening pass ([a94bfc4](https://github.com/Kehl-io/nestweaver/commit/a94bfc40a1f6215a6781e041fdbfa90a002bcf6b))

## [4.1.2](https://github.com/Kehl-io/nestweaver/compare/v4.1.1...v4.1.2) (2026-08-11)


### Bug Fixes

* **daemon:** emit RunAtLoad in the generated launch agent, opt-in ([1080cc8](https://github.com/Kehl-io/nestweaver/commit/1080cc8592981bb9d4e91c4de25e925673241dad))
* **daemon:** honor persisted config intent at the daemon boundary ([23af6bf](https://github.com/Kehl-io/nestweaver/commit/23af6bf4253a6d238388b0693a37ec96f558471c))
* **daemon:** sweep orphaned daemon state directories ([bcd8307](https://github.com/Kehl-io/nestweaver/commit/bcd8307f77024ad0b47fcdc0f7e6e20275f2ebcb))
* **index:** degrade post-write contract-apply failures instead of failing ([b754cad](https://github.com/Kehl-io/nestweaver/commit/b754cade46e37f04516485d1ed68a8a6f1d9d318))
* **snapshot:** stop hardcoding a stale reader version in tests ([991da4c](https://github.com/Kehl-io/nestweaver/commit/991da4cfdd6810d499d40e057a5c57de322d1495))

## [4.1.1](https://github.com/Kehl-io/nestweaver/compare/v4.1.0...v4.1.1) (2026-08-10)


### Bug Fixes

* **ci:** satisfy integrated clippy checks ([1a8116f](https://github.com/Kehl-io/nestweaver/commit/1a8116ffb9f2790a3243586622e542706b6048e4))
* **cli:** close MCP and vault refresh regressions ([7793f5a](https://github.com/Kehl-io/nestweaver/commit/7793f5a18f82e73190d0355d1b9451f0adb0a207))
* **cli:** honor persisted intent on daemon fallback ([2b10d2a](https://github.com/Kehl-io/nestweaver/commit/2b10d2a88b54323b4055369765bec79af15ea0f0))
* close lifecycle and selector regressions ([c605ceb](https://github.com/Kehl-io/nestweaver/commit/c605cebdb33d330291505708675855180cc41538))
* close strict preflight and startup budget gaps ([b62a326](https://github.com/Kehl-io/nestweaver/commit/b62a326152e40dd64c470735d3884ee46ea9a554))
* close validated v4.1.0 end-to-end regressions ([e7950b1](https://github.com/Kehl-io/nestweaver/commit/e7950b156fd453756bc04073e0eb1dab03528756))
* **daemon:** finish default reset after slow start ([97f5803](https://github.com/Kehl-io/nestweaver/commit/97f5803924d2a40cac11fae04840d00594b29f96))
* **engine:** harden contract derivation identity ([aa17b85](https://github.com/Kehl-io/nestweaver/commit/aa17b85dd5d93043d2edb3d0caba1dc35bf8ca23))
* finalize integrated regression remediation ([04b9e75](https://github.com/Kehl-io/nestweaver/commit/04b9e75998ad98a3b6df9058e8d5605a1bb8ccaf))
* **graph:** preserve project and contract API identity ([6e9ce98](https://github.com/Kehl-io/nestweaver/commit/6e9ce98252b62b8066857d28f0d915b3b6cbfaa6))
* preserve daemon config across cold starts ([ab7a384](https://github.com/Kehl-io/nestweaver/commit/ab7a384d02ec044222ce25b9ae34b0170c9a32e9))
* **snapshot:** harden restore and embedding consistency ([ac8aaaa](https://github.com/Kehl-io/nestweaver/commit/ac8aaaa0fa413b60e386d4bef2ea908da07c156c))
* **snapshot:** preserve complete embedding state atomically ([928b3da](https://github.com/Kehl-io/nestweaver/commit/928b3dafcf1fb147eb9d6734bd712e518735076e))
* **snapshot:** scope reader capability fallback ([11191f3](https://github.com/Kehl-io/nestweaver/commit/11191f3f1e89737ab075ff73f84e29dcdbf45450))
* **store:** ignore orphan contract debt markers ([dff5552](https://github.com/Kehl-io/nestweaver/commit/dff5552a556710890a58be834297598728e6c6b6))
* **vault:** commit incremental refresh as one batch ([fb8a97c](https://github.com/Kehl-io/nestweaver/commit/fb8a97cf464c3691f2025283aa01ea764ccf6be5))
* **vault:** make incremental refresh replacements atomic ([5eaa926](https://github.com/Kehl-io/nestweaver/commit/5eaa926b790155de3441185a51f018a2413d5a1a))
* **vault:** preserve incremental resolver parity ([810071f](https://github.com/Kehl-io/nestweaver/commit/810071fdfca18e09dd1c071bf7d90c7218e1e40e))
* **vault:** remove newly ignored notes on refresh ([ccfa485](https://github.com/Kehl-io/nestweaver/commit/ccfa485db0169021d2dc4bc1c8dc1cade0a50f17))
* **vault:** scope unresolved refresh dependencies ([0323f5c](https://github.com/Kehl-io/nestweaver/commit/0323f5cb0e80753a34446e4374486983adcb37b6))

## [4.1.0](https://github.com/Kehl-io/nestweaver/compare/v4.0.0...v4.1.0) (2026-08-09)


### Features

* **cli:** report effective daemon config ([f5d79cb](https://github.com/Kehl-io/nestweaver/commit/f5d79cb9cd70d41366616c99b33ac2b30157071f))
* **daemon:** detect and report models in the legacy cache directory ([271b59a](https://github.com/Kehl-io/nestweaver/commit/271b59ac85a1076347144fe7ea8f785d18615482))
* **daemon:** expose effective config provenance ([dad38d6](https://github.com/Kehl-io/nestweaver/commit/dad38d66d839c2e186de97b58a4495e48233c1fd))
* **daemon:** persist live config provenance ([d1c7fdc](https://github.com/Kehl-io/nestweaver/commit/d1c7fdcbbd1d64e735b680f94f3efd91010e4ea4))
* **daemon:** ready-path embedding diagnostic names model and cache dir ([5bfb654](https://github.com/Kehl-io/nestweaver/commit/5bfb65407f4d3f039f6e3c1f481afffdb9fb4d96))
* **daemon:** report a committed-after-cancel index and name index --force ([4a319eb](https://github.com/Kehl-io/nestweaver/commit/4a319eb201c5fa10cfb3da6e8406cfbe47bb833a))
* **engine:** poll cancellation at the pre-write boundary ([d4486af](https://github.com/Kehl-io/nestweaver/commit/d4486af2997279447250dab57f994ce317457dae))
* **engine:** report contract derivation status honestly ([8e13c29](https://github.com/Kehl-io/nestweaver/commit/8e13c29336d90ef6b3754380e7cefb646c94aacb))
* **store:** add repo-wide resolved-edge delete ([f63c399](https://github.com/Kehl-io/nestweaver/commit/f63c3995469571434470324843e0d53f27c3f32d))


### Bug Fixes

* **brain:** report committed refresh deletions ([021958a](https://github.com/Kehl-io/nestweaver/commit/021958a498bb995700f22baf3f7c10d1be6fd041))
* **ci:** satisfy engine clippy checks ([791ebe5](https://github.com/Kehl-io/nestweaver/commit/791ebe519cb10108bd94955a5885761637ac6eac))
* **cli:** checkpoint the embedding index during long passes ([6f2275c](https://github.com/Kehl-io/nestweaver/commit/6f2275c1301d0322eb5b1b78e947ec32d7acf2e3))
* **cli:** embedding metadata truth — gated stamping, fingerprint reads, model guard, checkpointing ([0b8a0ec](https://github.com/Kehl-io/nestweaver/commit/0b8a0ec68eb7d894696417575cd4bee7d6d6a1d0))
* **client:** preserve config across version restarts ([2c71682](https://github.com/Kehl-io/nestweaver/commit/2c71682816bb3b6c8629ef00ce8db712b1d016a1))
* **client:** satisfy clippy path handling ([44eff5e](https://github.com/Kehl-io/nestweaver/commit/44eff5e3e2bc13a31af14d40744db594b950a425))
* **cli:** handle closed stdout quietly ([5a471af](https://github.com/Kehl-io/nestweaver/commit/5a471af5de0469c1345dac994626e518cb67b5e9))
* **cli:** preserve config across daemon restarts ([82c0dce](https://github.com/Kehl-io/nestweaver/commit/82c0dce96186fac3f0b47df0d32890021e8a3886))
* **cli:** read the recorded embedding fingerprint on direct embed paths ([3eed803](https://github.com/Kehl-io/nestweaver/commit/3eed8032fc811420f27a9c472fad940c41818fe7))
* **cli:** reject explicit config fallback ([197e260](https://github.com/Kehl-io/nestweaver/commit/197e260b439a5700b0221ff1328f58992d1eface))
* **cli:** stamp embedding metadata only from vectors the run produced ([a0f1784](https://github.com/Kehl-io/nestweaver/commit/a0f17845155a27e07a2c7249850a2fb149f73ace))
* **cli:** stamp the fingerprint at embed checkpoints mid-run ([a1ed98a](https://github.com/Kehl-io/nestweaver/commit/a1ed98adeaf76a717269df94808b87f647833e7b))
* close end-to-end CLI, daemon, watcher, and MCP regressions ([4a84444](https://github.com/Kehl-io/nestweaver/commit/4a8444444dde92174ea3421411f7664878f1904a))
* **contracts:** route list through daemon rpc ([06ca266](https://github.com/Kehl-io/nestweaver/commit/06ca2661874d82130bbac02d33090168b1213d63))
* **daemon:** cancelled-index honesty — non-terminal timeout warning, committed-after-cancel reporting, pre-write poll ([3b9fb9c](https://github.com/Kehl-io/nestweaver/commit/3b9fb9c9669542eb3f0f3ca88eda563056ec75fa))
* **daemon:** enforce explicit config identity ([15077f8](https://github.com/Kehl-io/nestweaver/commit/15077f87cc4efdbc53e46d70a49ca88d1b6d0a19))
* **daemon:** harden embedding cache diagnostics ([ca868b6](https://github.com/Kehl-io/nestweaver/commit/ca868b6c060182c531ca8f7ced8f58b2e0bd4f2d))
* **daemon:** isolate external embeddings from local cache ([5c5116b](https://github.com/Kehl-io/nestweaver/commit/5c5116b398b7fdca629b4c5ce789a924fc30d992))
* **daemon:** preserve and enforce effective config ([893e08d](https://github.com/Kehl-io/nestweaver/commit/893e08d9d64ee3008c1606c0ad90c629dca25ff6))
* **daemon:** reject unhonored explicit config ([f50d77d](https://github.com/Kehl-io/nestweaver/commit/f50d77d8187609e71050bdcdd298aa006a4a0596))
* **daemon:** report index timeout as a non-terminal stream warning ([7568b69](https://github.com/Kehl-io/nestweaver/commit/7568b690d9eed8df3b365ad62346eeb7645fd01c))
* **daemon:** send the terminal Done before skipping post-index phases on cancel ([2a8cc61](https://github.com/Kehl-io/nestweaver/commit/2a8cc61cdb86f367dc466e6b5f61b3c7116c3bca))
* **daemon:** stamp the fingerprint at embed RPC checkpoints mid-run ([5e23166](https://github.com/Kehl-io/nestweaver/commit/5e23166790637466436b2664ba113d9f4dafd231))
* **engine:** bump in-memory generation on a cancelled commit and drop a dead scope ([724bbb4](https://github.com/Kehl-io/nestweaver/commit/724bbb4273f53ad2cd92531cc753b630a0b0f4ab))
* **engine:** clear stale resolved edges whenever full resolution runs ([08cf08b](https://github.com/Kehl-io/nestweaver/commit/08cf08bfdad2d854fe07b7cc981e55d567b2563c))
* **engine:** contract derivation integrity — CSV pinning, UID dedup, atomicity, honest status ([6d04221](https://github.com/Kehl-io/nestweaver/commit/6d0422138edde0a47844723255ef851bd2f1fcf0))
* **engine:** deduplicate contract UIDs before the bulk COPY ([411b778](https://github.com/Kehl-io/nestweaver/commit/411b77854d2b146871c3ed0cc407d7865ceed8f1))
* **engine:** don't clobber dep records of files not actually re-resolved ([91a5fa3](https://github.com/Kehl-io/nestweaver/commit/91a5fa370dd27de56fb82a247351aec96eea4f23))
* **engine:** force full replacement when resolution deps are empty for the repo ([5a7c473](https://github.com/Kehl-io/nestweaver/commit/5a7c4734c7f213d115b180fea7120d1e578eb939))
* **engine:** keep .index-dirty and the generation counter dirty on a cancelled commit ([f33b4fc](https://github.com/Kehl-io/nestweaver/commit/f33b4fc671ed36f7fc9c4649acdb97e6499b7110))
* **engine:** make contract derivation atomic ([7c3b82a](https://github.com/Kehl-io/nestweaver/commit/7c3b82ac65cfa03f524795afab8f1f21416cde54))
* **engine:** platform-native embedding cache-dir default ([864d8ef](https://github.com/Kehl-io/nestweaver/commit/864d8ef03a5762f101e6ca249bfd3767ab3308c7))
* **engine:** stop duplicate resolved-edge accumulation on empty resolution-deps sidecar ([899e7cf](https://github.com/Kehl-io/nestweaver/commit/899e7cfe41632448419ec0affe638c89e4d051c0))
* **index:** refresh contracts during incremental indexing ([ca42d6c](https://github.com/Kehl-io/nestweaver/commit/ca42d6c5b543e07010789cfb0df41242ea64df12))
* **mcp:** stop reporting a degraded repo as clean ([4f9f067](https://github.com/Kehl-io/nestweaver/commit/4f9f067591ce3491575956fc7c1a9e52c1c07059))
* **mcp:** validate json-rpc envelopes ([f1bdfc9](https://github.com/Kehl-io/nestweaver/commit/f1bdfc9ff15387c1afaeb9bda7fe4c0ac6e56bec))
* **storage:** refuse same-dimension writes from a different recorded model ([0d67df4](https://github.com/Kehl-io/nestweaver/commit/0d67df46dc98b49ea877df74adc874061cc8b3e3))
* **storage:** stamp the embedding fingerprint with each checkpoint flush ([419de92](https://github.com/Kehl-io/nestweaver/commit/419de92a991de46961ceddf05823a9b64b63c2f4))
* **store:** pin the CSV dialect on every COPY ([553bd6d](https://github.com/Kehl-io/nestweaver/commit/553bd6d6c443abcbf24bf458e7d137131fc7a376))
* **watch:** publish contract refreshes atomically ([8f2be7d](https://github.com/Kehl-io/nestweaver/commit/8f2be7d8c171a797ed8e4bcc900a0bae8146cf1b))


### Performance Improvements

* **store:** add remove-repo hub-degree regression benchmark ([42a46d6](https://github.com/Kehl-io/nestweaver/commit/42a46d6ff8e9ec09b2d726752996bd1c0a59f2a5))

## [4.0.0](https://github.com/Kehl-io/nestweaver/compare/v3.0.0...v4.0.0) (2026-08-06)


### ⚠ BREAKING CHANGES

* **deps:** the on-disk storage format moves from version 42 to 43. Databases written by earlier releases (lbug 0.18.2) are still READ by this release without a re-index, but the migration is one-way and is applied automatically: the daemon rewrites the database to v43 on its shutdown checkpoint. Because the CLI auto-spawns a daemon, even a read-only command such as `search` or `list-repos` will upgrade the file once that daemon exits. After the upgrade, older builds fail to open the database with "Trying to read a database file with a different version. Database file version: 43, Current build storage version: 42".

### Bug Fixes

* **deps:** return lbug to upstream 0.19.1 ([7919574](https://github.com/Kehl-io/nestweaver/commit/7919574c6f016b5b418fd9a5e7869c2376c09b7a))

## [3.0.0](https://github.com/Kehl-io/nestweaver/compare/v2.7.1...v3.0.0) (2026-07-31)


### Upgrade Notes

* **Re-index your repositories after upgrading.** The import-edge fan-out fix
  (nw-103) changed how edges are *written*, not how they are read, so it runs at
  index time and cannot repair edges already in your database. Until a repo is
  re-indexed, `hubs`, `bridges`, `summary --level hub` and PageRank keep
  returning the pre-fix ranking for it — on a real 34-repo graph the upgraded
  binary still reported the exact corrupted ranking from the bug report, and
  re-indexing a single repo removed all of its artefacts from the top 10.

  ```sh
  nestweaver index --repo /path/to/each/repo
  ```

  You do not have to guess whether this affects you: `hubs` and `bridges` now
  report on stderr when a database contains repos indexed by an older resolver,
  and stay quiet once everything is current. Vault (`brain refresh`) data is
  unaffected — this applies to code repositories only.

### ⚠ BREAKING CHANGES

* **cli:** one JSON envelope for impact, and dead-code parity across paths ([#218](https://github.com/Kehl-io/nestweaver/issues/218))

  **`impact --json` / `brain_impact`.** Previously emitted three incompatible
  shapes: a bare node array for a complete walk, an object when the traversal was
  pruned, and a bare *candidate* array when the symbol name was ambiguous. The
  last was the dangerous one — structurally indistinguishable from a result set,
  so a mistyped name returned candidates that read as impacted symbols, and only
  the exit code disambiguated. Piped JSON never sees an exit code.

  Every outcome now returns one envelope discriminated by `status`
  (`ok` / `ambiguous` / `not_found`). The ambiguous form carries `candidates` and
  never `nodes`, so the two cannot be confused.

  ```jsonc
  // before (complete walk)        // after
  [ { "uid": "...", ... } ]        { "status": "ok", "nodes": [ { "uid": "...", ... } ] }
  ```

  *Migration:* read `status` first, then `nodes` (or `candidates`). A consumer
  that indexes the top-level value as an array must be updated.

  **`dead-code --json`.** `confidence` serialised as the PascalCase variant name
  on the direct path (`"Medium"`) and lowercase through the daemon (`"medium"`),
  so output depended on whether a daemon happened to be running. Lowercase wins —
  it already matches `Display`, the daemon, and the `--min-confidence` values
  callers pass in. The direct path now also reports its own local scope in `_meta`
  rather than omitting the field.

### Features

* **cli:** add blast-radius and flow-trace subcommands ([#219](https://github.com/Kehl-io/nestweaver/issues/219)) ([1133382](https://github.com/Kehl-io/nestweaver/commit/1133382c8a63afbdbe8d821a1c156e41e165f0f6))
* **cli:** detect nw-073 crash recurrence in diagnostics capabilities ([#200](https://github.com/Kehl-io/nestweaver/issues/200)) ([72b47d2](https://github.com/Kehl-io/nestweaver/commit/72b47d295d6193433eab231b6db6bd7c5c49de9c))


### Bug Fixes

* **client:** wait for a booting daemon, fail fast on a dead one ([#210](https://github.com/Kehl-io/nestweaver/issues/210)) ([7d82ac7](https://github.com/Kehl-io/nestweaver/commit/7d82ac71d0c6f17055b57ea4df1b4054e57e5a16))
* **cli:** make dead-code and investigate output format depend on the flag, not the daemon ([#208](https://github.com/Kehl-io/nestweaver/issues/208)) ([dbcbbcb](https://github.com/Kehl-io/nestweaver/commit/dbcbbcba3f862d47e0fb873c158c4e974fe98290))
* **cli:** make search limit honest and enforce float/enum flag contracts ([#206](https://github.com/Kehl-io/nestweaver/issues/206)) ([3981f48](https://github.com/Kehl-io/nestweaver/commit/3981f48a4bd134da0ee98b3e0a5602de01865564))
* **cli:** one JSON envelope for impact, and dead-code parity across paths ([#218](https://github.com/Kehl-io/nestweaver/issues/218)) ([85b8146](https://github.com/Kehl-io/nestweaver/commit/85b81463e00a74f095cebddaa42ada65c9e80846))
* **cli:** report db_not_found from every read-only open, not just some ([#209](https://github.com/Kehl-io/nestweaver/issues/209)) ([81039bb](https://github.com/Kehl-io/nestweaver/commit/81039bb87251a674239b7b6ec5511491d1cce620))
* **cli:** resolve brain refresh against the existing vault registration ([#212](https://github.com/Kehl-io/nestweaver/issues/212)) ([e21a2f7](https://github.com/Kehl-io/nestweaver/commit/e21a2f7b8b5c040cc64f3e2198173ad976b8ecbe))
* **daemon:** log boot timing so a stalled start is diagnosable ([#221](https://github.com/Kehl-io/nestweaver/issues/221)) ([1b2d32c](https://github.com/Kehl-io/nestweaver/commit/1b2d32c383c91372245b7e756d7fa2ee7655f753))
* **engine:** disclose when read_symbols exceeds the requested token budget ([#217](https://github.com/Kehl-io/nestweaver/issues/217)) ([9871af2](https://github.com/Kehl-io/nestweaver/commit/9871af233cee97a31fff32a005d31b5801b7395b))
* **engine:** disclose when the co-change sidecar does not cover a changed file ([#201](https://github.com/Kehl-io/nestweaver/issues/201)) ([82723b8](https://github.com/Kehl-io/nestweaver/commit/82723b858caf9000cc90b9773a1215c92108d495))
* **engine:** link declared gRPC contracts to their Rust/tonic implementations ([#215](https://github.com/Kehl-io/nestweaver/issues/215)) ([cee6a2e](https://github.com/Kehl-io/nestweaver/commit/cee6a2ecfff0de21c8d351b43a23011c87c85ca7))
* **engine:** repo-qualify the co-change sidecar instead of overwriting it ([#220](https://github.com/Kehl-io/nestweaver/issues/220)) ([4133a16](https://github.com/Kehl-io/nestweaver/commit/4133a167e9401ec316955ac85f8a6a39e92f1e69))
* **engine:** resolve path-qualified wikilinks, and stop indexing external urls ([#213](https://github.com/Kehl-io/nestweaver/issues/213)) ([3904efb](https://github.com/Kehl-io/nestweaver/commit/3904efb79561da41182e9cd95502b2837b159e58))
* **engine:** stop reporting resolved wikilinks as broken ([#205](https://github.com/Kehl-io/nestweaver/issues/205)) ([84ae503](https://github.com/Kehl-io/nestweaver/commit/84ae5030d743f51069e6b6bff971c15a0f36fc32))
* **engine:** suggest broken-link targets by filename stem, and stop over-promising ([#214](https://github.com/Kehl-io/nestweaver/issues/214)) ([987064c](https://github.com/Kehl-io/nestweaver/commit/987064cb01c5bbd2aa0380e4a7feb819965fcd53))
* **parser:** accept non-ASCII inline tag names ([#207](https://github.com/Kehl-io/nestweaver/issues/207)) ([a389fe1](https://github.com/Kehl-io/nestweaver/commit/a389fe10d814726ac1080612933d313eee8d72b1))
* **parser:** stop double-encoding non-ASCII in wikilinks and tags ([#204](https://github.com/Kehl-io/nestweaver/issues/204)) ([1d257dc](https://github.com/Kehl-io/nestweaver/commit/1d257dc0c7bc03908ce783b7d6a1b89105e5cafc))
* **store:** conserve the wikilink graph across an instance merge ([#211](https://github.com/Kehl-io/nestweaver/issues/211)) ([53ff548](https://github.com/Kehl-io/nestweaver/commit/53ff54872eb809ecdb5def69afe44368becb8054))
* **store:** label the edge type flow_trace followed to each callee ([#216](https://github.com/Kehl-io/nestweaver/issues/216)) ([2ba732d](https://github.com/Kehl-io/nestweaver/commit/2ba732df05c85b3e8962985d8842d97a52df2649))
* **daemon (data safety):** a SIGKILLed daemon left an orphaned WAL that made the database unopenable by *every* path, and the resulting error misclassified a live 5.6 GB database as missing — advising `index --repo`, which would have written a new database over recoverable data. The orphaned WAL is now quarantined by rename (never deleted, since a log can hold committed work) and diagnosis consults the filesystem instead of the error text; nw-126 ([#222](https://github.com/Kehl-io/nestweaver/issues/222)) ([4bade71](https://github.com/Kehl-io/nestweaver/commit/4bade712ce3f327045efb1fed6ad8fb3aa13a928))
* **daemon:** a daemon boot timeout silently fell back to the direct path — exit 0, nothing on stderr, an authoritative-looking result — while requesting that same bypass explicitly is refused with a WAL-corruption warning. Both routes now disclose the bypass, naming the RPC and the cause; nw-125 ([#222](https://github.com/Kehl-io/nestweaver/issues/222)) ([4bade71](https://github.com/Kehl-io/nestweaver/commit/4bade712ce3f327045efb1fed6ad8fb3aa13a928))
* **store:** `hubs` and `bridges` now report on stderr when a database holds repos indexed by an older resolver, so a stale ranking is visible rather than silently served — see Upgrade Notes; nw-124 ([#222](https://github.com/Kehl-io/nestweaver/issues/222)) ([4bade71](https://github.com/Kehl-io/nestweaver/commit/4bade712ce3f327045efb1fed6ad8fb3aa13a928))
* **index:** a no-op incremental index (zero changed files) walked every call site against the full graph, costing 3440.6s and exiting 1 with "index progress stream ended before completion" for work that had in fact succeeded. Measured on the same repo and command: **3440.6s exit 1 → 18s exit 0**. A timeout now reports a terminal error in-band naming the variable to raise, instead of truncating the stream; nw-127 ([#222](https://github.com/Kehl-io/nestweaver/issues/222)) ([4bade71](https://github.com/Kehl-io/nestweaver/commit/4bade712ce3f327045efb1fed6ad8fb3aa13a928))
* **daemon:** boot spent 77% of its time on a full-graph extension liveness walk; **53.9s → 9.5s**. Boot phase timings are now logged at bind so a slow start is diagnosable; nw-119 ([#222](https://github.com/Kehl-io/nestweaver/issues/222)) ([4bade71](https://github.com/Kehl-io/nestweaver/commit/4bade712ce3f327045efb1fed6ad8fb3aa13a928))
* **daemon:** boot-failure messages pointed at the stderr log, which is guaranteed not to contain the tracing error being hunted — the dated rolling file holds it. All ten operator-facing pointers now name the directory and distinguish the two files; nw-118 ([#222](https://github.com/Kehl-io/nestweaver/issues/222)) ([4bade71](https://github.com/Kehl-io/nestweaver/commit/4bade712ce3f327045efb1fed6ad8fb3aa13a928))
* **investigate:** the CLI's direct path is BM25-only while the daemon applies semantic ranking, so the two returned materially different orderings with nothing to explain why. `InvestigateResult` now carries `semantic_applied` and `degraded_components`, and the text renderer states that ranking is lexical-only; nw-120 ([#222](https://github.com/Kehl-io/nestweaver/issues/222)) ([4bade71](https://github.com/Kehl-io/nestweaver/commit/4bade712ce3f327045efb1fed6ad8fb3aa13a928))
* **brain:** `broken-links` printed a piped wikilink's *display alias* as though it were the link, so grepping the vault for the reported text found nothing. Wikilink edges now carry the target alongside the display text; backlinks still show the alias, which is correct there; nw-122 ([#222](https://github.com/Kehl-io/nestweaver/issues/222)) ([4bade71](https://github.com/Kehl-io/nestweaver/commit/4bade712ce3f327045efb1fed6ad8fb3aa13a928))
* **brain context:** semantic nearest neighbours were counted as resolved seeds, so a nonsense query exited 0 and printed a confident-looking result; nw-102 ([#222](https://github.com/Kehl-io/nestweaver/issues/222)) ([4bade71](https://github.com/Kehl-io/nestweaver/commit/4bade712ce3f327045efb1fed6ad8fb3aa13a928))
* **cli:** `brain status` on the direct path omitted the entire Embedding block, and the `impact` JSON envelope's key set varied by truncation path; nw-121, nw-123 ([#222](https://github.com/Kehl-io/nestweaver/issues/222)) ([4bade71](https://github.com/Kehl-io/nestweaver/commit/4bade712ce3f327045efb1fed6ad8fb3aa13a928))
* **cli,mcp,store:** `regex-search --json` omitted the honesty note MCP already returned; `query_extensions` key+value matching returned 0 results against array-valued properties (scalar-in-array membership now matches); `clusters --json` recomputed on every call while `--help` promised a cache; nw-097, nw-109, nw-075 ([#222](https://github.com/Kehl-io/nestweaver/issues/222)) ([4bade71](https://github.com/Kehl-io/nestweaver/commit/4bade712ce3f327045efb1fed6ad8fb3aa13a928))

## [2.7.1](https://github.com/Kehl-io/nestweaver/compare/v2.7.0...v2.7.1) (2026-07-29)


### Bug Fixes

* **blast-radius:** a truncated traversal must not report status Complete ([#198](https://github.com/Kehl-io/nestweaver/issues/198)) ([687b4a5](https://github.com/Kehl-io/nestweaver/commit/687b4a58ed61a6b4a8e76e4d25f80a556ede0bca))
* **cli:** surface honesty fields the text renderers were dropping, and enforce parity ([#196](https://github.com/Kehl-io/nestweaver/issues/196)) ([83349ea](https://github.com/Kehl-io/nestweaver/commit/83349eae6a537cac9080a55b0741869fb8f5b632))
* import edge fan-out corrupting hub ranking, and impact presenting a capped set as complete ([#195](https://github.com/Kehl-io/nestweaver/issues/195)) ([3f06f08](https://github.com/Kehl-io/nestweaver/commit/3f06f0885fb30b558020150507645ac9d9f7cb60))
* **list-projects:** fail on a missing database instead of reporting zero projects ([#197](https://github.com/Kehl-io/nestweaver/issues/197)) ([a6fa945](https://github.com/Kehl-io/nestweaver/commit/a6fa9452f9fd1c2feed5ce503990c57811e5d2c1))

## [2.7.0](https://github.com/Kehl-io/nestweaver/compare/v2.6.3...v2.7.0) (2026-07-28)


### Features

* add instance config validation command ([ef1bb40](https://github.com/Kehl-io/nestweaver/commit/ef1bb40f5e856996ae3a30213ce90b1e0689b854))
* **daemon:** add embedding preflight ([#189](https://github.com/Kehl-io/nestweaver/issues/189)) ([635d13d](https://github.com/Kehl-io/nestweaver/commit/635d13da5f794616872c52b2dcdb3e322caa6585))
* make embedding device selection explicit ([7c99573](https://github.com/Kehl-io/nestweaver/commit/7c99573146eaecce1ee79c6e8d8f26d955924a2e))
* report embedding device and readiness ([48d7a11](https://github.com/Kehl-io/nestweaver/commit/48d7a1103a537dfb94a6d4b779e399e43a632b71))


### Bug Fixes

* avoid fork daemonization on macOS ([1658e3f](https://github.com/Kehl-io/nestweaver/commit/1658e3f9e3ed8e4635edc4640d82c61990a8f5ca))
* **daemon:** honor embedding sidecar in incremental runs ([92dafe4](https://github.com/Kehl-io/nestweaver/commit/92dafe4371d2070d5e9a9306f571e189acfd6a03))
* **daemon:** make incremental embedding idempotent ([#188](https://github.com/Kehl-io/nestweaver/issues/188)) ([eaaa43c](https://github.com/Kehl-io/nestweaver/commit/eaaa43cb494d22aa563980505dafa362b582cdbb))
* **deps:** pin Ladybug filtered scan correction ([a0afec2](https://github.com/Kehl-io/nestweaver/commit/a0afec260b613e0d63f1b954ee66657faf6c1bc6))
* **embed:** honor cache remediation and fail fast ([ca9ad5d](https://github.com/Kehl-io/nestweaver/commit/ca9ad5dafd34752d910fa00228b45d5bcae4d5c8))
* **embed:** quote cache remediation arguments ([5640210](https://github.com/Kehl-io/nestweaver/commit/56402106d7fb67c5473039e4dd03b29c35696ac5))
* **embed:** resolve artifacts through configured cache ([5bc0ba3](https://github.com/Kehl-io/nestweaver/commit/5bc0ba32ca1d77093062a8f182be9ef227447466))
* harden embedding readiness publication ([8474cf1](https://github.com/Kehl-io/nestweaver/commit/8474cf1149ff27bc640083af6a7c14edc8413818))
* harden macOS daemon startup ([dee89de](https://github.com/Kehl-io/nestweaver/commit/dee89de0690ac0ea96457884765b6a0c13518ff7))
* honor follower cancellation in single flight ([9b5c0df](https://github.com/Kehl-io/nestweaver/commit/9b5c0dfe62a8cf1a05a96734aee7325b573f0521))
* preserve embedding compatibility ([e94dbe9](https://github.com/Kehl-io/nestweaver/commit/e94dbe9ab6de2b805aaae5ef9c8c6276eb067723))
* preserve local embed API ([0ab8a27](https://github.com/Kehl-io/nestweaver/commit/0ab8a27fdacc1ce4513ce57a6046e252a33eaa39))
* satisfy embedding clippy lints ([7973065](https://github.com/Kehl-io/nestweaver/commit/79730651c22b0c23a45ebbad23c87b44ec76df28))
* select CPU for auto without Metal ([f061283](https://github.com/Kehl-io/nestweaver/commit/f0612830cdb976f6799ddc1cdf156f5bb61b339a))
* **store:** cascade orphaned note fragments ([934b108](https://github.com/Kehl-io/nestweaver/commit/934b108cc90870e636d308b0279f4f0b6361d2ae))


### Performance Improvements

* **store:** add impact snapshot equivalence foundation ([7d759d8](https://github.com/Kehl-io/nestweaver/commit/7d759d87317e4910c96869a026c0898df3f30064))
* **store:** bulk-load impact snapshot endpoints ([4625a34](https://github.com/Kehl-io/nestweaver/commit/4625a34bcdaeb3d59130cbe9b1038ed9a15dff22))
* **store:** cache impact snapshots by generation ([b21abf6](https://github.com/Kehl-io/nestweaver/commit/b21abf6c854d64056e3f6137d0e2adbe95ae86cc))

## [2.6.3](https://github.com/Kehl-io/nestweaver/compare/v2.6.2...v2.6.3) (2026-07-25)


### Bug Fixes

* **ci:** gate releases on lockfile synchronization ([6b5cda6](https://github.com/Kehl-io/nestweaver/commit/6b5cda6f24546c1c1ba755545445aa656a283a06))
* **ci:** keep test artifacts within runner disk ([1f75f5c](https://github.com/Kehl-io/nestweaver/commit/1f75f5c6569c9cc80ad8bf109dd5d5566c3bc240))

## [2.6.2](https://github.com/Kehl-io/nestweaver/compare/v2.6.1...v2.6.2) (2026-07-25)


### Bug Fixes

* **ci:** pin tree-sitter-kotlin to an exact rev ([1e46e97](https://github.com/Kehl-io/nestweaver/commit/1e46e978a2aa5934f0ee101104b16184697e1b0b))
* **ci:** repair release builds (pin tree-sitter-kotlin) and speed up CI ([cc075cd](https://github.com/Kehl-io/nestweaver/commit/cc075cded83f2081b73d60bd8280ba10818661a6))

## [2.6.1](https://github.com/Kehl-io/nestweaver/compare/v2.6.0...v2.6.1) (2026-07-25)


### Bug Fixes

* **daemon:** bake NESTWEAVER_INDEX_CPU_PERCENT into the launchd plist ([906b1ae](https://github.com/Kehl-io/nestweaver/commit/906b1ae186fe9923bec699be71a997e1337d203c))
* **daemon:** reload launchd plist on install; add LowPriorityIO and ThrottleInterval ([c711a05](https://github.com/Kehl-io/nestweaver/commit/c711a050a4056b076cab35ad32903780c10de55d))
* **engine:** self-heal incomplete index on the server worker path ([8eb8854](https://github.com/Kehl-io/nestweaver/commit/8eb8854a95b9c68451720e90bd8f297a5580a9ab))
* **engine:** survive and self-heal mid-index process kills ([5ae091a](https://github.com/Kehl-io/nestweaver/commit/5ae091a1ea68d8c2bfec01bf0303b3f7a4172683))
* **mcp:** drop anyOf from tool schemas so strict providers accept them ([9205501](https://github.com/Kehl-io/nestweaver/commit/9205501ac91aebce809d602626575f9ee7ac7abc))
* **mcp:** drop anyOf from tool schemas, keep root "type": "object" ([c2e7810](https://github.com/Kehl-io/nestweaver/commit/c2e7810c6d8bc5631972ba20402427eba092feb0))
* **mcp:** move "type": "object" into anyOf items in tool schemas ([d2bdba3](https://github.com/Kehl-io/nestweaver/commit/d2bdba36a81a0848e1b726f34b38621e3bab0cc3))
* share the incomplete-index probe across stale-check paths ([ca2e54b](https://github.com/Kehl-io/nestweaver/commit/ca2e54b846ce56b770ee16d0d1c1c5211c2934cb))
* **store:** probe repo content across File and vault Note nodes ([f855313](https://github.com/Kehl-io/nestweaver/commit/f8553134183a71a86c138927d60deafa0befe39b))

## [2.6.0](https://github.com/Kehl-io/nestweaver/compare/v2.5.11...v2.6.0) (2026-07-24)


### Features

* **cli:** rts-eval record-truth and report subcommands + CI docs ([1615073](https://github.com/Kehl-io/nestweaver/commit/16150738e2270c4c74d69ee70199f7a8d3196041))
* **engine,mcp:** surface git co-change coupling in blast radius ([d8b5747](https://github.com/Kehl-io/nestweaver/commit/d8b57477c09ec6093a826c242e3672d0715bcf1d))
* **engine:** machine-readable run-full-suite recommendation on affected_tests ([d1c2f40](https://github.com/Kehl-io/nestweaver/commit/d1c2f402bfe7725f5a31ab96ceed014d3d9eadd6))
* **engine:** rts_eval measured-recall loop — recording, metrics, in-band disclosure ([7d8d96e](https://github.com/Kehl-io/nestweaver/commit/7d8d96e6df68b97c1b0867020e9c095dd8c3975f))
* **engine:** TIA-style always-include rules and stale-index disclosure for affected_tests ([7d78531](https://github.com/Kehl-io/nestweaver/commit/7d78531dbe521f9628a00fb31347d15f48e71bc7))
* **mcp:** compile advertised tool schemas for validation ([3496344](https://github.com/Kehl-io/nestweaver/commit/349634489d1a0c996098a55bbe04ff1372b1033a))
* **search:** expose bounded result cardinality alongside ranked hits ([127702e](https://github.com/Kehl-io/nestweaver/commit/127702e17e46c44aeb4465b90e24061d5d0467e5))


### Bug Fixes

* address PR review — rts-eval integrity, trigram rebuild safety, CI probe env ([f1ec712](https://github.com/Kehl-io/nestweaver/commit/f1ec712e23b0e32edabc792b4a5379ff0755522f))
* **affected_tests:** select Rust inline #[test] functions (nw-085 part B) ([46c9630](https://github.com/Kehl-io/nestweaver/commit/46c963039ba31e815c972420f06ecdb6131e3998))
* **affected-tests:** fail closed on symbol enumeration errors ([989c4d5](https://github.com/Kehl-io/nestweaver/commit/989c4d5d43065245cae49607e2a8654f470e8906))
* **authz:** close blast-radius response leaks ([79239f9](https://github.com/Kehl-io/nestweaver/commit/79239f9bcb3a529932fb039eeeb03473cd3d3942))
* **authz:** fail closed on unknown symbol ownership ([fbe665f](https://github.com/Kehl-io/nestweaver/commit/fbe665fd2a10f2d7a3df3eb0082ae77d1578d79a))
* blast-radius trust & accuracy batch — verdict integrity, live centrality boost, CI fail-safe signal, co-change tier ([8399125](https://github.com/Kehl-io/nestweaver/commit/83991255cf699f593898a32aa8d4269fbca81d04))
* **blast-radius:** report total affected count without authz leaks ([2e986e5](https://github.com/Kehl-io/nestweaver/commit/2e986e54cd950ed60130f80b562fb23879ecbbfc))
* bug-hunt batch — search integrity, MCP validation, daemon lifecycle, CLI correctness ([fbd8d54](https://github.com/Kehl-io/nestweaver/commit/fbd8d54ffa3f568e5d041acf71257c4460af3b70))
* **ci:** gate pid_exited_within_grace to macOS ([09fe2d7](https://github.com/Kehl-io/nestweaver/commit/09fe2d7fd9e9ab143c09653bb45601f044477cb0))
* **cli:** don't double-warn about the daemon bypass on autostart ([6112db2](https://github.com/Kehl-io/nestweaver/commit/6112db228bbf602a5e97ea2b773a27f1354c64e1))
* **cli:** hard-disable the daemon bypass outside CI ([56eed52](https://github.com/Kehl-io/nestweaver/commit/56eed5204c80bb136bbc490309f0feb2366ae27d))
* **cli:** impact --json parity, missing-db guard, and CLI nits (nw-086/087/088) ([66667f0](https://github.com/Kehl-io/nestweaver/commit/66667f0fb18620de0bcebd99a8357fe1d746272d))
* **clustering:** make Leiden community labels deterministic (nw-081) ([ab145df](https://github.com/Kehl-io/nestweaver/commit/ab145dff0030f1660b9107537b344ad2c3a336a9))
* **daemon:** committed admin mutations report success-with-warnings, never a bare error (nw-091 Bug 2) ([249cc17](https://github.com/Kehl-io/nestweaver/commit/249cc1796cb4660c4e82688a7d201717e7fa593a))
* **daemon:** self-heal wedged migration journals + operator abort-migration recovery ([cf22844](https://github.com/Kehl-io/nestweaver/commit/cf22844deeaa57dd5a0d80f49f782ecd95ef314a))
* **engine:** carry repo_uid on ChangedSymbolRef for selection recording ([74af722](https://github.com/Kehl-io/nestweaver/commit/74af722d2065e5ecceb03fc68c4ff7075d7fb343))
* **engine:** compute blast-radius risk and gate from the pre-truncation set ([aab53e2](https://github.com/Kehl-io/nestweaver/commit/aab53e2620d4b37dc30725c4c75ba2ca4730470b))
* **engine:** fail safe on unindexed changed source files ([70a6a78](https://github.com/Kehl-io/nestweaver/commit/70a6a78e5b86773c4dd53cbeb4a19817cf393e52))
* **engine:** hydrate changed-symbol PageRank from the ranking cache ([324ed79](https://github.com/Kehl-io/nestweaver/commit/324ed7958cba5a011b8d364c8fa51a924ecc683d))
* **engine:** make measured recall flakiness-aware, and document the honest prior ([0e479c2](https://github.com/Kehl-io/nestweaver/commit/0e479c2bac027ad9d96637f96479acc12f4577bf))
* **engine:** preserve handoffs on migration abort ([674ce7b](https://github.com/Kehl-io/nestweaver/commit/674ce7b031af5191b1d4bd6453373f4b4c026761))
* full-diff review round 5 — resolver spans, mutation wrappers, daemon/cli honesty ([94212b5](https://github.com/Kehl-io/nestweaver/commit/94212b5f39ca3690d316fcf570802a805c0b6dd4))
* hunt-round-2 accuracy — watcher edge preservation, cross-crate resolution, impact honesty, perf ([c265750](https://github.com/Kehl-io/nestweaver/commit/c265750a5289a9a9dc4e76f9fb22c2d674e047c4))
* **investigate:** union per-token seeds for multi-word queries (nw-080) ([a4fa100](https://github.com/Kehl-io/nestweaver/commit/a4fa1006f3c7ecd02f1234defd6bb03d645087a6))
* **mcp:** bound schema validation errors ([262d810](https://github.com/Kehl-io/nestweaver/commit/262d8108eeaeb9a08d96321e245e3d050c27b2b5))
* **mcp:** constrain scoped impact traversal ([39930e4](https://github.com/Kehl-io/nestweaver/commit/39930e4d0021dd6e6244dd152990cfc4999af6f6))
* **mcp:** honesty + validation nits across read_symbols/get_summary/investigate (nw-084) ([fff24f5](https://github.com/Kehl-io/nestweaver/commit/fff24f5c91f555e8904037362ba2ba83e32c3262))
* **mcp:** make brain search totals independent of display limits ([984c474](https://github.com/Kehl-io/nestweaver/commit/984c474031f74ecfa27294c3d3ebaa0773c684ba))
* **mcp:** repair the daemon-proxy write tools — remove/add source, extension cache (nw-089) ([a330d6e](https://github.com/Kehl-io/nestweaver/commit/a330d6eab35e363f134c3fbbcbf1cd88f4dcf2f2))
* **mcp:** scope local two-tier results ([46ee7d0](https://github.com/Kehl-io/nestweaver/commit/46ee7d01b8f7d9383951be9fc0d9e0166c7efe85))
* **mcp:** stop caching read_symbols (nw-077) ([192b222](https://github.com/Kehl-io/nestweaver/commit/192b22232b4d05276d726162d874c1d6114aeaf0))
* **mcp:** validate arguments before every transport dispatch ([64abd1a](https://github.com/Kehl-io/nestweaver/commit/64abd1ad36ccbe89b947d79b247f0780f6b03372))
* **mcp:** validate HTTP arguments before routing ([1084c9d](https://github.com/Kehl-io/nestweaver/commit/1084c9dceb01b096753a4a8980eaf764c4505da0))
* **mcp:** withhold org impact for restricted callers ([c7a6765](https://github.com/Kehl-io/nestweaver/commit/c7a6765121b26b82d3f998fc23beba13b003a8ab))
* **parser:** mark exported TS/JS declarations Public via export_statement ancestors ([934140a](https://github.com/Kehl-io/nestweaver/commit/934140ac2fb8d189a108683deea510be778516d9))
* **process:** bound detect_changes with an in-memory scoped trace (nw-078) ([bf1b163](https://github.com/Kehl-io/nestweaver/commit/bf1b16391d224e12cb98f16a8a9204d029b5a709))
* regex_search drops real matches; affected_tests base_ref; clusters paging (nw-076/088/090) ([1e4673d](https://github.com/Kehl-io/nestweaver/commit/1e4673df7eb4e4ae0a113557c6bcae16c486b628))
* **resolver:** never resolve Rust builtin crates to local modules ([d00d197](https://github.com/Kehl-io/nestweaver/commit/d00d19740de6f37e5c86d541c7669dd5fd43f68b))
* review round 2 + manual-test findings ([aeefa19](https://github.com/Kehl-io/nestweaver/commit/aeefa19f24fc85cff4ac5473c66b03cbe5465384))
* review round 3 — rts-eval cache/join/lock correctness, repo-name default ([a3b9eaf](https://github.com/Kehl-io/nestweaver/commit/a3b9eafd3db582368e7f83f0d08de1dd9f1c6653))
* review round 4 — rts-eval, embeddings, watcher, resolver, alias bindings ([1805da4](https://github.com/Kehl-io/nestweaver/commit/1805da462308f05e1080a0393fe9198d55314cb6))
* **search:** enforce authz and indexed ownership ([34930e7](https://github.com/Kehl-io/nestweaver/commit/34930e7305e47dfc75df7542fa5c5c5065480540))
* **search:** fail closed across hybrid transports ([a721484](https://github.com/Kehl-io/nestweaver/commit/a7214849d039ba18436e8e7bde42fe7c96f785db))
* **search:** harden counted result contracts ([d36f7d3](https://github.com/Kehl-io/nestweaver/commit/d36f7d3c5f7ddac58d6a48d461fc530272f8d1d7))
* **search:** keep legacy counts conservative ([a1a927f](https://github.com/Kehl-io/nestweaver/commit/a1a927f06619020f2ddc2616d48b67f9173d295f))
* **search:** preserve honest totals through daemon and federation ([87bc3dc](https://github.com/Kehl-io/nestweaver/commit/87bc3dcc81828f8856334dc56d6c2d55f33d89de))
* **search:** reject noncanonical symbol lines ([75ee4f6](https://github.com/Kehl-io/nestweaver/commit/75ee4f63e5750cc45f6319109fb279d6fee71737))
* **search:** reject reads from migrated index handles ([3e5196c](https://github.com/Kehl-io/nestweaver/commit/3e5196cebef5dcdc65f9900c3c5177b7eb2a21a0))
* **search:** use stable symbol identity across tiers ([81fb7e8](https://github.com/Kehl-io/nestweaver/commit/81fb7e80d10b88ae50273f1919e063b5d50b431e))
* **search:** validate hybrid identity proofs ([8a8966c](https://github.com/Kehl-io/nestweaver/commit/8a8966ca94471d5b56c29628cc642be2dd4266db))
* **store:** bound the engine thread pool on write opens to close the crash race ([33ae54d](https://github.com/Kehl-io/nestweaver/commit/33ae54d7cc0896645ba0dfc2220821bbc20e91e0))
* **store:** classify destructive mutation outcomes ([433b77a](https://github.com/Kehl-io/nestweaver/commit/433b77a167e2e2747bcc2fdc7873f50d2aedf428))
* **store:** loud NUL-corruption canary at the string-extraction choke point ([3358e48](https://github.com/Kehl-io/nestweaver/commit/3358e486d4aafa4fff0ac633c8f0ec8b549d5648))
* **store:** recover an abandoned index-publication generation reservation (nw-091 Bug 3A) ([481b6fc](https://github.com/Kehl-io/nestweaver/commit/481b6fc32e0ea585dadbd611aa9b55cc8bdb180a))
* **store:** repair impact-traversal display fields via primary-key lookups ([22159d8](https://github.com/Kehl-io/nestweaver/commit/22159d81eaa96caf33057821532f1cf90c7af833))
* **summary:** bound symbol-level summaries and push target down (nw-079) ([897e0fa](https://github.com/Kehl-io/nestweaver/commit/897e0fa4f313961646790787f02eb2f4f44ca4f6))


### Performance Improvements

* **affected_tests:** walk the reverse-impact graph in memory (nw-085 part A) ([6fe4eb4](https://github.com/Kehl-io/nestweaver/commit/6fe4eb424c2a68e86dd14b06a93f3dc0a55e08b7))

## [2.5.11](https://github.com/Kehl-io/nestweaver/compare/v2.5.10...v2.5.11) (2026-07-21)


### Bug Fixes

* user-reported 2.5.10 bugs — affected_tests crash/hang, top-level stale-check, trust-contract casing docs ([#165](https://github.com/Kehl-io/nestweaver/issues/165)) ([eb9d3e4](https://github.com/Kehl-io/nestweaver/commit/eb9d3e4f0782b7b6a6291a100346bf876ed80fb8))

## [2.5.10](https://github.com/Kehl-io/nestweaver/compare/v2.5.9...v2.5.10) (2026-07-20)


### Bug Fixes

* **release:** require macOS 13.3 ([790857a](https://github.com/Kehl-io/nestweaver/commit/790857a2213ea797b731487fd5e8fd41972056c4))

## [2.5.9](https://github.com/Kehl-io/nestweaver/compare/v2.5.8...v2.5.9) (2026-07-20)


### Bug Fixes

* **release:** use portable lipo syntax ([33c4620](https://github.com/Kehl-io/nestweaver/commit/33c462095c594eb230970bba89c8daf261c657a2))

## [2.5.8](https://github.com/Kehl-io/nestweaver/compare/v2.5.7...v2.5.8) (2026-07-20)


### Bug Fixes

* **release:** link Intel macOS compiler runtime ([d6e2bb2](https://github.com/Kehl-io/nestweaver/commit/d6e2bb24b6fe17798aee4176a6673730b9607917))

## [2.5.7](https://github.com/Kehl-io/nestweaver/compare/v2.5.6...v2.5.7) (2026-07-20)


### Bug Fixes

* **release:** build Intel macOS natively ([#157](https://github.com/Kehl-io/nestweaver/issues/157)) ([a7569d5](https://github.com/Kehl-io/nestweaver/commit/a7569d508ecc22ef04e31bfb2cd748aed4252f7a))

## [2.5.6](https://github.com/Kehl-io/nestweaver/compare/v2.5.5...v2.5.6) (2026-07-20)


### Bug Fixes

* **release:** build Linux ARM64 natively ([#155](https://github.com/Kehl-io/nestweaver/issues/155)) ([22df618](https://github.com/Kehl-io/nestweaver/commit/22df618e30d7aa9aaa5d66aa7d7cc21f15530bf6))

## [2.5.5](https://github.com/Kehl-io/nestweaver/compare/v2.5.4...v2.5.5) (2026-07-20)


### Bug Fixes

* **release:** avoid stale native build cache ([#153](https://github.com/Kehl-io/nestweaver/issues/153)) ([7bea500](https://github.com/Kehl-io/nestweaver/commit/7bea500a5817b86e3d27d4b3775332137e119799))

## [2.5.4](https://github.com/Kehl-io/nestweaver/compare/v2.5.3...v2.5.4) (2026-07-20)


### Bug Fixes

* **release:** pin ARM64 OpenSSL in CMake toolchain ([#151](https://github.com/Kehl-io/nestweaver/issues/151)) ([52e35c9](https://github.com/Kehl-io/nestweaver/commit/52e35c9af4c826485e7a2090cb019a79eaf4b239))

## [2.5.3](https://github.com/Kehl-io/nestweaver/compare/v2.5.2...v2.5.3) (2026-07-20)


### Bug Fixes

* **release:** isolate ARM64 OpenSSL discovery ([#149](https://github.com/Kehl-io/nestweaver/issues/149)) ([d0f4535](https://github.com/Kehl-io/nestweaver/commit/d0f4535bd23ce646e85a889066dd8c739751dcee))

## [2.5.2](https://github.com/Kehl-io/nestweaver/compare/v2.5.1...v2.5.2) (2026-07-20)


### Bug Fixes

* **release:** guard missing release PR output ([acfba65](https://github.com/Kehl-io/nestweaver/commit/acfba65201da0fb4fe19cb9e0a6107726a769b9c))

## [2.5.1](https://github.com/Kehl-io/nestweaver/compare/v2.5.0...v2.5.1) (2026-07-19)


### Bug Fixes

* **release:** synchronize Cargo lockfile in release PRs ([ed5c404](https://github.com/Kehl-io/nestweaver/commit/ed5c404ad295c9b1bce1b20d13722fd5ec0100e3))

## [2.5.0](https://github.com/Kehl-io/nestweaver/compare/v2.4.0...v2.5.0) (2026-07-19)


### Features

* **cli:** add nestweaver index --setup explicit opt-in (nw-023) ([243e3fa](https://github.com/Kehl-io/nestweaver/commit/243e3fa880475dec83f3e523a0ed4711c5775f98))
* **cli:** run gated auto-setup on the default daemon index path (nw-023) ([082d1a6](https://github.com/Kehl-io/nestweaver/commit/082d1a60277ce723de2e89843faf6ca1f338a3cc))
* **daemon,cli:** thread index --instance through the RPC; backup manifest uses logical instance (nw-019) ([0e875ce](https://github.com/Kehl-io/nestweaver/commit/0e875cee77b6025a02b955a4b97502ed1c8ba556))
* **engine:** --instance mismatch error explains the merge migration (nw-019) ([6578109](https://github.com/Kehl-io/nestweaver/commit/65781097bb3bbf1b310f073bdcae0b4db5946fd6))
* **setup:** add pure should_auto_setup gate predicate (nw-023) ([42af32b](https://github.com/Kehl-io/nestweaver/commit/42af32bbeaf3afb6f01d225ba440589579d4e69e))
* **store,cli:** instance merge reports repos that need re-indexing (nw-019) ([9bb8cbc](https://github.com/Kehl-io/nestweaver/commit/9bb8cbc814fa26a11d2bd6160af04bb0cef512b9))
* **web-ui:** impact request timeout+abort, honest loading state, debounced rank-ready refresh (nw-029) ([0aebde8](https://github.com/Kehl-io/nestweaver/commit/0aebde8230bcad6c0e8d759875689b07399c2963))
* **web,daemon:** pre-warm pagerank when serving the UI (nw-029) ([835f0cb](https://github.com/Kehl-io/nestweaver/commit/835f0cb7d95a3fbc9ca0479519f319d9c027925a))


### Bug Fixes

* **authz:** fail loud on repo-listing store errors, retry once; keep fail-closed for empty stores (nw-043) ([a1e9650](https://github.com/Kehl-io/nestweaver/commit/a1e96506975268ee049eaddf29b43a9a246e8d87))
* **authz:** UDS trusted-admin sees all repos under an enabled policy (nw-050) ([e7c52ad](https://github.com/Kehl-io/nestweaver/commit/e7c52adb3ae338ad4ae6e0a88b776d03fa3109ac))
* **backup:** bind staging to opened store ([0b1106b](https://github.com/Kehl-io/nestweaver/commit/0b1106be7e60ccb2c1d4549df06e38b560d59ee8))
* **build:** make lbug source resolution reproducible ([0d94aa3](https://github.com/Kehl-io/nestweaver/commit/0d94aa3ce7bfc3d78181f28d458286d777cae262))
* **build:** select the resolved lbug source version ([bd4376e](https://github.com/Kehl-io/nestweaver/commit/bd4376ea9fddf8858eadf9f9a26f8cf483aa3e06))
* **cli,daemon,engine:** honor config instance_id on ui-watch + no-daemon index; reject colons in instance_id (nw-046, nw-047, nw-052) ([176d77f](https://github.com/Kehl-io/nestweaver/commit/176d77fccc3eb8c0f91191eb1f85621c2fe4d5fc))
* **cli,daemon:** validate index --instance on the daemon path; fail (no setup) on a daemon index error (P2a, P2b) ([6e55169](https://github.com/Kehl-io/nestweaver/commit/6e55169387713fdd6bcdf80d427fbd437c1b7c10))
* **cli:** brain add/refresh honor config instance_id like brain watch (nw-019) ([bb48147](https://github.com/Kehl-io/nestweaver/commit/bb48147d17faeb99d2c2642074d045ad589009f5))
* **cli:** complete automatic setup retries ([5ae82dc](https://github.com/Kehl-io/nestweaver/commit/5ae82dc1deeb29e61fe1b7a2abf79913a95a6ad0))
* **cli:** gate index auto-setup to TTY + in-repo cwd, anchor writes to repo root (nw-023) ([cf3e269](https://github.com/Kehl-io/nestweaver/commit/cf3e269ffd587c0d5ba8545f9871149a311b95f4))
* **cli:** index status line reports the pagerank mechanism, not a per-run readiness guarantee (nw-029) ([466f64c](https://github.com/Kehl-io/nestweaver/commit/466f64c2fc2de0e1975a1f26463d81175ae4e9f1))
* **cli:** retry incomplete automatic setup ([04d256e](https://github.com/Kehl-io/nestweaver/commit/04d256e7cfa35844ca2f77714a27a603e2ca850c))
* **cli:** top-level watch honors config instance_id like brain watch (nw-019) ([09a9113](https://github.com/Kehl-io/nestweaver/commit/09a9113744bcd62c4ff3d88830181782da2a9c88))
* **cli:** validate --instance flag; snapshot build defaults to config instance not db-path hash (nw-052b, nw-053) ([4c16199](https://github.com/Kehl-io/nestweaver/commit/4c161992e7ddc4208d840b56809edbfda6768633))
* **cli:** validate snapshot build --instance so a colon can't reach the stamp label (nw-052b) ([05e7b93](https://github.com/Kehl-io/nestweaver/commit/05e7b938c7c5a4b3d4ddeda13189fbe095e7ef7b))
* close recovered publication and backup races ([987d23c](https://github.com/Kehl-io/nestweaver/commit/987d23c7269f8a2da6d232d41dc04de48a13f712))
* **daemon,engine,store:** prune-stale drops sidecar slices; invalidate PageRank on code deletions (P1a, P1b) ([e885e4d](https://github.com/Kehl-io/nestweaver/commit/e885e4d5cca4643d2c5f21c921a5f567295b2a4a))
* **daemon:** bump generation on remove-vault/remove-project/prune-stale so post-mutation queries aren't stale (nw-054) ([a49aa77](https://github.com/Kehl-io/nestweaver/commit/a49aa77a23a4ffd3958040b7a51b28b5248f90fb))
* **daemon:** finalize merge and purge cache state ([ec9a9d5](https://github.com/Kehl-io/nestweaver/commit/ec9a9d5b72d9bf3a602479e97b3ce00046e36ae3))
* **daemon:** finalize partial instance mutations ([aceb585](https://github.com/Kehl-io/nestweaver/commit/aceb5858318fa6f5d7c7c23725e873313ad1cfce))
* **daemon:** finalize partial repo deletions ([5af1f7b](https://github.com/Kehl-io/nestweaver/commit/5af1f7bf87f0295a0a3ea2e1e5d286e1afb55784))
* **daemon:** graph writes use the config's logical instance_id, hash stays runtime-only (nw-019) ([7df4477](https://github.com/Kehl-io/nestweaver/commit/7df44779e7be4c7806a3c97912b440625412c270))
* **daemon:** invalidate caches on remove-repo so post-mutation queries don't return deleted data (nw-054) ([8afd4c0](https://github.com/Kehl-io/nestweaver/commit/8afd4c0af5c37aee189c1b7cb4add33dac8b1820))
* **daemon:** reconcile failed instance mutations ([acbef67](https://github.com/Kehl-io/nestweaver/commit/acbef6762b55e4580005836b66d7bfe658886817))
* **daemon:** reconcile registered repo ownership ([f2cd1a7](https://github.com/Kehl-io/nestweaver/commit/f2cd1a75f8ef500374eec7a90fa9ffed2d008844))
* **daemon:** report generation exhaustion ([0cb2517](https://github.com/Kehl-io/nestweaver/commit/0cb25176ada43be6a9bbc171a1885588f3cc7ec7))
* **daemon:** validate all effective instance ids ([baf744a](https://github.com/Kehl-io/nestweaver/commit/baf744adbabdcf29b824625dc01e343cfa6e33f4))
* **daemon:** wait for listener readiness ([e1ceef7](https://github.com/Kehl-io/nestweaver/commit/e1ceef7f7ce402cbf32a47366201ca3ac91235b7))
* **deletions:** propagate reconciliation failures ([7a94fa6](https://github.com/Kehl-io/nestweaver/commit/7a94fa66f952accd0214d5a090b414b8b807a723))
* **deletions:** repair unknown search projections ([d993bea](https://github.com/Kehl-io/nestweaver/commit/d993beaef0460c51a174ec861d58d237763f06e5))
* **deletions:** scope search reconciliation ([4f1c86c](https://github.com/Kehl-io/nestweaver/commit/4f1c86c108c0400ecedfed27c920dbd6136bef6f))
* **deletions:** skip no-op vault reconciliation ([43161c0](https://github.com/Kehl-io/nestweaver/commit/43161c0a80141035f93d25677e3b8a72198749ad))
* durably retire legacy embedding sidecar ([fe416d0](https://github.com/Kehl-io/nestweaver/commit/fe416d00fffba4c73ecb31086470e91a8bad04f6))
* **engine,cli:** compute pagerank at full-index time; load sidecar from canonical path (nw-029) ([c530190](https://github.com/Kehl-io/nestweaver/commit/c53019085e540cdf1e1ca2190e50561cfba44ad7))
* **engine,cli:** compute pagerank on first-index fallback path; correct stale rank status message (nw-029) ([10c2160](https://github.com/Kehl-io/nestweaver/commit/10c2160f7fce161f37b3b55a6c76d94df4963bc5))
* **engine,daemon:** remove-repo drops sidecar slices so re-add re-indexes (nw-048, nw-045) ([8089db5](https://github.com/Kehl-io/nestweaver/commit/8089db5a88780b6389a57821af30827b628d132c))
* **engine:** close deletion finalization gaps ([cfeb9ac](https://github.com/Kehl-io/nestweaver/commit/cfeb9acb3bba7a6e58f480d1f1c7f1e373b4f9ec))
* **engine:** fail closed during index publication ([b63f24e](https://github.com/Kehl-io/nestweaver/commit/b63f24eba72e47ff92df0e428bc5b538ca3c16c6))
* **engine:** fail closed on watcher publication ([6a84cac](https://github.com/Kehl-io/nestweaver/commit/6a84cac8e9aea7183b670fcce7d273dc39023e0f))
* **engine:** fallback-path filemeta parity, re-identify slice hygiene, sidecar polish (nw-022) ([1b7b88a](https://github.com/Kehl-io/nestweaver/commit/1b7b88acb98eeb0850077b073c2d92fa8ad716b6))
* **engine:** finalize indexing graph commits ([d0d13fb](https://github.com/Kehl-io/nestweaver/commit/d0d13fb7285e68c7b7bab9565c83ce5371d508f5))
* **engine:** harden deletion-derived state reconciliation ([b69550d](https://github.com/Kehl-io/nestweaver/commit/b69550da3d1b662f94ddf2d7029ec8464cabbe3a))
* **engine:** per-repo filemeta sidecar (v2) with merge-save and union eviction (nw-022) ([b7a0661](https://github.com/Kehl-io/nestweaver/commit/b7a0661efa7f67560581a3bd868d1427783404f5))
* **engine:** per-repo resolution-deps keying to stop cross-repo stale-edge corruption (nw-045) ([1569a03](https://github.com/Kehl-io/nestweaver/commit/1569a03039168c03a68a8ff8ff8d6bfb634ad69f))
* **engine:** reconcile deletion-derived state ([c34bbfa](https://github.com/Kehl-io/nestweaver/commit/c34bbfa49bcf28fcaa49ece869389fe32a6ad900))
* **index:** require terminal done from daemon streams ([d5904c5](https://github.com/Kehl-io/nestweaver/commit/d5904c5a847b8bb0c58a4911330f4de6e912b2e4))
* **manifests:** migrate legacy suggestion sidecars ([625b5e2](https://github.com/Kehl-io/nestweaver/commit/625b5e2503a46dc8a87006322ca0b6aa19d6d64c))
* **mcp:** charge concise render cost in context budgeting (nw-019) ([67cc21a](https://github.com/Kehl-io/nestweaver/commit/67cc21a527430494a5a99c4462278c8d7f77ce23))
* **mcp:** whole_db_scope_digest walks per-repo filemeta, repo-qualified pairs (nw-022) ([4577e45](https://github.com/Kehl-io/nestweaver/commit/4577e458da5255f383ce2724d7e17f4cda2e9ef2))
* **merge:** harden extension migration recovery ([9555909](https://github.com/Kehl-io/nestweaver/commit/955590982d998e936c1efa78c4587a96db0264a3))
* **merge:** migrate extension metadata across instances ([965eb04](https://github.com/Kehl-io/nestweaver/commit/965eb043a11769de3ca06d49e7d66a1c6a68ef3f))
* **merge:** persist finalizer recovery context ([573121c](https://github.com/Kehl-io/nestweaver/commit/573121cd2913c4b31f3d9b3e6427ce222b4ee7ee))
* **projects:** delete nullable-name records ([44c552c](https://github.com/Kehl-io/nestweaver/commit/44c552c281237932f6baf4255a7f611ce7a59c78))
* **projects:** make deletion transactional ([21e7358](https://github.com/Kehl-io/nestweaver/commit/21e7358fb0964b52a07ff0cf3789d48efdf3448e))
* **projects:** reconcile ambiguous deletion state ([07de8c7](https://github.com/Kehl-io/nestweaver/commit/07de8c74b1e3122d7243b16b8a94a3b32ab288e6))
* **setup:** print the setup banner once per run and honor --quiet on auto-setup (nw-051) ([398492f](https://github.com/Kehl-io/nestweaver/commit/398492f6547b9b6b47733ba09873ccf7b4e12a8e))
* **store,engine:** harden PageRank deletion refresh ([1f715ea](https://github.com/Kehl-io/nestweaver/commit/1f715ea857c50ed7ac53b17619c0c4390702119a))
* **store:** clean source graph during instance merge ([6f90375](https://github.com/Kehl-io/nestweaver/commit/6f90375d7f0307c7ed0b57732b72edf24fb9c1cf))
* **store:** fail closed on unreadable index marker ([854b647](https://github.com/Kehl-io/nestweaver/commit/854b64749877890667142c7827b412817729e60d))
* **store:** harden symbol cache publication ([08e1a9a](https://github.com/Kehl-io/nestweaver/commit/08e1a9a901cc8f0330d548161eae472ef6733995))
* **store:** isolate dirty publication caches ([63ff385](https://github.com/Kehl-io/nestweaver/commit/63ff38578ded655524ea681a405750d28c1be7dd))
* **store:** make graph sidecars crash-safe ([a24f17f](https://github.com/Kehl-io/nestweaver/commit/a24f17f181aeb382aeb3f3adf9252f052a285aa7))
* **store:** preserve durable sidecar metadata ([07398ec](https://github.com/Kehl-io/nestweaver/commit/07398ecfd172466b9e365cf98c19e06a4b7cedd7))
* **store:** prevent dirty generation wraparound ([79eb645](https://github.com/Kehl-io/nestweaver/commit/79eb6453f7468caa0bba496fb0b719e587f06630))
* **store:** serialize index publication lifetimes ([9dfefef](https://github.com/Kehl-io/nestweaver/commit/9dfefef14874abafe61ed320a11ab8c313cf4b4a))
* **store:** single-flight the lazy PageRank compute (nw-029) ([4a78fc5](https://github.com/Kehl-io/nestweaver/commit/4a78fc51a120bb7204e6087a2cf8d6fb8226d9c8))
* **web-ui:** background-refresh impact graph on rank updates instead of flashing to loading (nw-029) ([71f0586](https://github.com/Kehl-io/nestweaver/commit/71f05862c382fbef4261183a1e8545b73865bfb1))
* **web:** preserve API errors and context table results ([4cbf8c9](https://github.com/Kehl-io/nestweaver/commit/4cbf8c9fe74f069e4b705a4fddd2750bd986872d))
* **web:** run pagerank-triggering handlers on blocking threads and emit pagerank:recomputed SSE (nw-029) ([bf535b3](https://github.com/Kehl-io/nestweaver/commit/bf535b368501cedc17b4213f98339f4a879eea62))
* **web:** stabilize frontend refresh behavior ([cd163ea](https://github.com/Kehl-io/nestweaver/commit/cd163ea421407e522dc069cf67d9193c974232b0))

## [2.4.0](https://github.com/Kehl-io/nestweaver/compare/v2.3.4...v2.4.0) (2026-07-16)


### Features

* **blast-radius:** production-grade trust core, contract-diff, per-repo authz, SARIF & pre-push hooks ([#138](https://github.com/Kehl-io/nestweaver/issues/138)) ([442b6f6](https://github.com/Kehl-io/nestweaver/commit/442b6f69d7471daa26a9c26586b20eeade841878))

## [2.3.4](https://github.com/Kehl-io/nestweaver/compare/v2.3.3...v2.3.4) (2026-07-13)


### Performance Improvements

* **web:** gaps endpoint — batch query + generation-gated cache (2.1s → 7ms) ([#133](https://github.com/Kehl-io/nestweaver/issues/133)) ([daebcc9](https://github.com/Kehl-io/nestweaver/commit/daebcc9dc3f0ae3c02ed370d0a71116bb54c2685))

## [2.3.3](https://github.com/Kehl-io/nestweaver/compare/v2.3.2...v2.3.3) (2026-07-12)


### Bug Fixes

* **web:** UI bug hunt — mode labels, notes cleanup, workspace scoping, detail panel polish ([#131](https://github.com/Kehl-io/nestweaver/issues/131)) ([e8a85e2](https://github.com/Kehl-io/nestweaver/commit/e8a85e2e280eb7c674b5a64cec3f2acce9bf5909))

## [2.3.2](https://github.com/Kehl-io/nestweaver/compare/v2.3.1...v2.3.2) (2026-07-11)


### Bug Fixes

* **web:** make the workspace catalog fast at scale + fix breadcrumb label ([#128](https://github.com/Kehl-io/nestweaver/issues/128)) ([140f2c2](https://github.com/Kehl-io/nestweaver/commit/140f2c27990ca6957d8e80b9688fe0df9fcef1cf))

## [2.3.1](https://github.com/Kehl-io/nestweaver/compare/v2.3.0...v2.3.1) (2026-07-09)


### Bug Fixes

* **dist:** repair npm install path and stamp app bundle version ([40dadf9](https://github.com/Kehl-io/nestweaver/commit/40dadf9a0cb714ffdf17698be212a2865356a0cf))
* **dist:** sync Cargo.lock workspace versions to 2.3.0 ([7a37392](https://github.com/Kehl-io/nestweaver/commit/7a3739203c58f70e539afbefb1c6359778f066b6))
* **guide:** generate-guide uses the live tool registry, emits raw markdown ([ada5f9e](https://github.com/Kehl-io/nestweaver/commit/ada5f9e7910b572047ce9061ae613cd6545a6260))

## [2.3.0](https://github.com/Kehl-io/nestweaver/compare/v2.2.1...v2.3.0) (2026-07-08)


### Features

* **web:** search-first task-lens UI overhaul with constellation view ([#122](https://github.com/Kehl-io/nestweaver/issues/122)) ([424d879](https://github.com/Kehl-io/nestweaver/commit/424d879858cd7b9c4d96354a5fec62cfafbd1a11))

## [2.2.1](https://github.com/Kehl-io/nestweaver/compare/v2.2.0...v2.2.1) (2026-07-07)


### Bug Fixes

* address code-review findings on embedding, wikilink, and schema fixes ([5d4317c](https://github.com/Kehl-io/nestweaver/commit/5d4317cf21d7e9387ed8a67f3fa0d53d14508e76))
* embedding model-switch, MCP crash recovery, wikilink resolution, and schema consistency ([899fec4](https://github.com/Kehl-io/nestweaver/commit/899fec4536358da0c4f487f98d04aa38935709a1))
* **embed:** honor --force flag in EmbeddingIndex dimension guard ([be4e64d](https://github.com/Kehl-io/nestweaver/commit/be4e64dd2c8894c3149e4500b16d68d8e6c4be80))
* **embed:** reject --model-id when routed through daemon ([cfd05bf](https://github.com/Kehl-io/nestweaver/commit/cfd05bf84473a2a802f4090cb750db73fddb938e))
* harden embedding add API and clusters sidecar write per review ([ed1d3bc](https://github.com/Kehl-io/nestweaver/commit/ed1d3bc4dd4ce458c15c02b2aa046ae77f2fbfe6))
* **mcp:** persist clusters sidecar and improve tool schema consistency ([a11162b](https://github.com/Kehl-io/nestweaver/commit/a11162bc5a62c85db5c1eafaeba9eaf4d7b422ce))
* **vault:** add global filename-stem resolution for wikilinks ([7911f23](https://github.com/Kehl-io/nestweaver/commit/7911f238d36d59cba92257cf7927a3bee3810a5f))

## [2.2.0](https://github.com/Kehl-io/nestweaver/compare/v2.1.1...v2.2.0) (2026-07-06)


### Features

* add --ca-cert to connect command for self-signed TLS ([9777c43](https://github.com/Kehl-io/nestweaver/commit/9777c43260478c3f08d6469e11e70b60d6e260d3))
* add ca_cert to upstream config for self-signed TLS support ([d28aa19](https://github.com/Kehl-io/nestweaver/commit/d28aa196fbdf8c7c4ff4fb6ae0590d4a4a0093c6))
* **backup:** split into stage_backup_from_store (under lock) + package_staged (lock-free) ([6bbb37c](https://github.com/Kehl-io/nestweaver/commit/6bbb37c459387e6d0088fee095559b65ad6886cc))
* **ci:** emit GitLab Code Quality report from impact analysis ([189d1cd](https://github.com/Kehl-io/nestweaver/commit/189d1cd40438c7ed87bda1dfc3c493c167260ae4))
* **ci:** GitLab CI template for impact analysis ([bfc12f7](https://github.com/Kehl-io/nestweaver/commit/bfc12f74aca684156c96b1595fecbaa7915ad4d1))
* **cli:** add 'server backup' alias for top-level backup command ([06dd238](https://github.com/Kehl-io/nestweaver/commit/06dd23871168be0046eb11e0b7578db1d48437f7))
* **cli:** add server status subcommand and connect --device flag ([3a1cb6a](https://github.com/Kehl-io/nestweaver/commit/3a1cb6aa3d20fd2342231a86c2ca9472551d4889))
* **cli:** backup save uses the single daemon Backup RPC ([53b4aa4](https://github.com/Kehl-io/nestweaver/commit/53b4aa4317e2d7bfa1bb29d253c035380588694a))
* **client:** confidence labeling on hybrid results ([2340c9a](https://github.com/Kehl-io/nestweaver/commit/2340c9a430699e6e3201b63e15226494dc6e3964))
* **client:** device-flow onboarding for connect ([7cfb7c1](https://github.com/Kehl-io/nestweaver/commit/7cfb7c17b95e09aacbfefd443a10d88910eab9a9))
* **client:** explicitly map all 40 MCP tools in routing matrix ([2c93ee3](https://github.com/Kehl-io/nestweaver/commit/2c93ee31c095b33ca7d67ff40481ae952def2a0c))
* **client:** fallback routing mode for HybridClient ([fbce72b](https://github.com/Kehl-io/nestweaver/commit/fbce72baf3499aac5cbd88e66e593aa08f81b55a))
* **client:** HybridClient shell — wraps DaemonClient, pass-through when no upstreams ([64a37c5](https://github.com/Kehl-io/nestweaver/commit/64a37c5177849513fbf15ae0ab599dd1107c8791))
* **client:** inject provenance metadata in hybrid responses ([d283c1c](https://github.com/Kehl-io/nestweaver/commit/d283c1ca7e636b0b74b7e37cf454584c9cab77ec))
* **client:** merge routing mode with parallel queries ([8a0401c](https://github.com/Kehl-io/nestweaver/commit/8a0401c08b6facc33e96a8d515e5609d04c1668f))
* **client:** mode-aware adaptive upstream timeout ([6f0dd25](https://github.com/Kehl-io/nestweaver/commit/6f0dd25e6f244b276a6541e4b1fda14f85f57682))
* **client:** offline fallback with 30s background health checks ([31cfff7](https://github.com/Kehl-io/nestweaver/commit/31cfff7a3f34c0da7479a21549724ea16ae39afd))
* **client:** per-tool routing matrix — maps MCP tools to routing categories ([88b12a5](https://github.com/Kehl-io/nestweaver/commit/88b12a5984d0b1e77a54cc9406e5da3b0e69c2aa))
* **client:** scope-hash dedup — identity tuple (repo, file, symbol, scope_hash) ([68762bf](https://github.com/Kehl-io/nestweaver/commit/68762bfc7266e199b2f8ea4b310f049f52943725))
* **client:** trace stitching for cross-boundary flow_trace ([aff83d9](https://github.com/Kehl-io/nestweaver/commit/aff83d9f62396712510d49fbab0e584ef546aff7))
* **client:** two-tier blast_radius with local + org-wide sections ([5b7da7b](https://github.com/Kehl-io/nestweaver/commit/5b7da7bdc5ccdfeca21f160faead810e178fb6da))
* **client:** upstream discovery and server.toml parser ([383856e](https://github.com/Kehl-io/nestweaver/commit/383856e05f16d500e1ea94087c4a4b4d1ddde74a))
* **client:** UpstreamHandle with auth injection, health tracking, repo glob matching ([7170ab5](https://github.com/Kehl-io/nestweaver/commit/7170ab52a26bc770c8f25da7c3a9172c765bec8a))
* **client:** weighted RRF merge (k=60, 1.5x local weight) for hybrid results ([cf09fe1](https://github.com/Kehl-io/nestweaver/commit/cf09fe12c27eda2454650be8b114b52c8520cdca))
* **cli:** nestweaver connect command for upstream registration ([87e43ef](https://github.com/Kehl-io/nestweaver/commit/87e43ef8ecc946bb67a5b83da4136406bf658c5f))
* **cli:** nestweaver pre-push-impact --local-changes command ([be46f9d](https://github.com/Kehl-io/nestweaver/commit/be46f9d0c582b3367616e526194bf3167a07a5c1))
* **cli:** nestweaver server init-tls for certificate generation ([7083398](https://github.com/Kehl-io/nestweaver/commit/7083398d6c11935644c193b30008f98940a5ad3b))
* **cli:** server unavailability fallback with fail-on-error option ([587869f](https://github.com/Kehl-io/nestweaver/commit/587869f27e5658d52e7c56c0523716728c1129bd))
* **cli:** show upstream info in nestweaver status ([2762b07](https://github.com/Kehl-io/nestweaver/commit/2762b07a921436009bce79b5db6a35492712ab03))
* **contracts:** field-level OpenAPI breaking-change diff (contracts diff) ([756f5d5](https://github.com/Kehl-io/nestweaver/commit/756f5d5be39dbc79872f7c1603e92342fe320f64))
* **daemon,mcp,engine:** wire query-timeout/disconnect cancellation end-to-end ([469dcac](https://github.com/Kehl-io/nestweaver/commit/469dcac15afe11cff943dea04dd1c6fb4a676919))
* **daemon:** ACME module (tokio-rustls-acme, TLS-ALPN-01) + no-feature guard ([5c8f3ca](https://github.com/Kehl-io/nestweaver/commit/5c8f3cae20e2c88f5d0ec2d88c4d57084957de2c))
* **daemon:** ACME opt-in surface + treat ACME as TLS for the bind gate ([7e94f9d](https://github.com/Kehl-io/nestweaver/commit/7e94f9db840eb42c0397a1d55ede4fe53878b233))
* **daemon:** add --server CLI flags (parsed, no behavior) ([4fb166d](https://github.com/Kehl-io/nestweaver/commit/4fb166deb402c049968c128932d313b0f56e093f))
* **daemon:** add 'daemon gc' and stop launchd agents for temp DBs ([1929513](https://github.com/Kehl-io/nestweaver/commit/19295135f0b272d64ae3b699bc0e58b42a9072b0))
* **daemon:** add RepoStates RPC for staleness comparison ([00a537c](https://github.com/Kehl-io/nestweaver/commit/00a537c72428c654a0669adedd2d44826c4c9b55))
* **daemon:** admin REST API for server management ([e4084cc](https://github.com/Kehl-io/nestweaver/commit/e4084ccae3435df71b66061803c5dfc2a56ae209))
* **daemon:** bearer token auth interceptor for TCP transport ([c4cebd6](https://github.com/Kehl-io/nestweaver/commit/c4cebd6905da678bc8ce28fba38f52ed92d7520a))
* **daemon:** cooperative cancellation + timeout/disconnect abort for index_repo ([9c91cfc](https://github.com/Kehl-io/nestweaver/commit/9c91cfcd624a917e385dccdc6538132219e74842))
* **daemon:** expose indexing status in BrainStatus response ([a7683f4](https://github.com/Kehl-io/nestweaver/commit/a7683f47249c1e8cb884ef7ba96465ca49d74dea))
* **daemon:** FlowTraceContinue RPC for cross-boundary trace stitching ([d4ecaba](https://github.com/Kehl-io/nestweaver/commit/d4ecabad7e3ac90eebe45add5894ba57be5bc486))
* **daemon:** in-process Backup RPC holding the write lock; drop Prepare/Finish handlers ([e3643e2](https://github.com/Kehl-io/nestweaver/commit/e3643e2ed6bb85c896b4f20b365552e288edbc1e))
* **daemon:** per-client rate limiting via token bucket ([ace1d05](https://github.com/Kehl-io/nestweaver/commit/ace1d0535d865166497fad7a790e891c905e117d))
* **daemon:** Prometheus metrics endpoint ([9da395f](https://github.com/Kehl-io/nestweaver/commit/9da395f239bcaaaa7cb90e70a7f6f48e0b9e91c6))
* **daemon:** query safeguards with per-tool timeouts and depth limits ([0999047](https://github.com/Kehl-io/nestweaver/commit/09990476a90cd14c3ac0e2556141b25a8adfedb5))
* **daemon:** read-only mode + write-RPC guards (snapshot-replica foundation) ([5e6a59a](https://github.com/Kehl-io/nestweaver/commit/5e6a59aef7338bd6e6e40aa972aa13966c116875))
* **daemon:** read-only snapshot replica serving (daemon run --server --snapshot) ([90619ae](https://github.com/Kehl-io/nestweaver/commit/90619ae2b4b511c24e31e417cc915d892575193f))
* **daemon:** TCP listener alongside UDS in server mode ([4fe1bab](https://github.com/Kehl-io/nestweaver/commit/4fe1bab43f22050ca88c6e374e003a9777de6cea))
* **daemon:** verify Gitea webhook signatures ([2fb6d73](https://github.com/Kehl-io/nestweaver/commit/2fb6d731c9341f6ea3fbe8e052144b2f316b991b))
* **daemon:** webhook endpoint with HMAC verification and dual-secret rotation ([9c0ba26](https://github.com/Kehl-io/nestweaver/commit/9c0ba26baa5f11ddc05d947b6505fdf9c3e595a0))
* **daemon:** wire ACME auto-TLS into both listeners (serve-loop integration) ([4b5779d](https://github.com/Kehl-io/nestweaver/commit/4b5779ddd73e631db0b67a7af4b4bf9d8046dc84))
* **docker:** Dockerfile and docker-compose for server deployment ([823f548](https://github.com/Kehl-io/nestweaver/commit/823f54850663bf931bdb398e3210ae6ca0f3e5fa))
* **embed:** default to thenlper/gte-base (768-dim, better retrieval) ([2b59490](https://github.com/Kehl-io/nestweaver/commit/2b594904f6383ff87e728d6b126f04c576fc6ac9))
* **embed:** support bearer auth for keyed remote embedding endpoints ([15ec1f8](https://github.com/Kehl-io/nestweaver/commit/15ec1f8713d834160d86c4deffbdfd5d8a305911))
* **engine,daemon:** cooperative cancel in index walk/parse + post-index phases ([3fd4663](https://github.com/Kehl-io/nestweaver/commit/3fd4663d16985b48e6bf968ea79a67a57592092a))
* **engine:** 2-hop transitive re-resolution for incremental updates ([b147393](https://github.com/Kehl-io/nestweaver/commit/b147393c46306e2ec1d77fcf7e598f7bef4fc0f0))
* **engine:** adaptive polling scheduler ([105895a](https://github.com/Kehl-io/nestweaver/commit/105895a008c0c97a164540565e18f4fd1390272d))
* **engine:** bare clone workspace management ([a518941](https://github.com/Kehl-io/nestweaver/commit/a518941a84b03558541db7729ae90f78b03ba4f1))
* **engine:** Chianti-style atomic change diffing ([4c62d27](https://github.com/Kehl-io/nestweaver/commit/4c62d27668734fee117510b74fef12be05d3c8aa))
* **engine:** circuit breaker per remote host for git fetch operations ([696bfae](https://github.com/Kehl-io/nestweaver/commit/696bfaedd514ef4dc4e7d6d3e9220b5d66861576))
* **engine:** compute canonical_id from scope chain at index time ([b622b59](https://github.com/Kehl-io/nestweaver/commit/b622b591f4312bce96e9d16dd6ef67a71c55efa5))
* **engine:** define ContentReader trait and FilesystemReader backend ([3a73139](https://github.com/Kehl-io/nestweaver/commit/3a7313957b94633c0c6eb804744d3e8626153214))
* **engine:** GitBareReader — ContentReader backend for bare git clones ([7cce0de](https://github.com/Kehl-io/nestweaver/commit/7cce0de9ffa2e7f3272bea2c07fae35339baf56a))
* **engine:** impact analysis with BREAKING/WARNING/INFO classification ([be29ee2](https://github.com/Kehl-io/nestweaver/commit/be29ee22c6123ebee903d5d6a298c10c15cc4a77))
* **engine:** materialize_snapshot — compat-gated private working copy for replicas ([4e49ac9](https://github.com/Kehl-io/nestweaver/commit/4e49ac92187c8e2ccb40aadee5516edb1c8321e4))
* **engine:** periodic full re-index with proportional threshold ([583635d](https://github.com/Kehl-io/nestweaver/commit/583635daaee4f02162248da665f2d9a09edc0aa3))
* **engine:** precomputed hub-node summaries (SummaryLevel::Hub) ([208ec7a](https://github.com/Kehl-io/nestweaver/commit/208ec7ae7d276dbef956ae3cd069a51086f29b4c))
* **engine:** serve agent-guide hubs from the generation-gated summary cache ([c8f217c](https://github.com/Kehl-io/nestweaver/commit/c8f217cd9c3cabdda5b335adcc36ee4fc8b5a9ec))
* **engine:** server-mode incremental and periodic-full reindexing ([b9ab69d](https://github.com/Kehl-io/nestweaver/commit/b9ab69d00fe5c2eb57d75fc9838892e94d795f90))
* **engine:** server-side read_symbols and regex_search behavior ([61c338f](https://github.com/Kehl-io/nestweaver/commit/61c338f1c6cab3fb681efeb45d898333138142a8))
* **engine:** SQLite-backed job queue for server indexing ([8bd0773](https://github.com/Kehl-io/nestweaver/commit/8bd0773378680bc9f00c18e721591f3b412da2fb))
* **engine:** support type="vault" repos and default to 8 index workers ([7481996](https://github.com/Kehl-io/nestweaver/commit/748199629c04a8e383d99f12a0f731d86748cee0))
* **engine:** transactional incremental index path for crash safety ([bf64dca](https://github.com/Kehl-io/nestweaver/commit/bf64dca10b24d29f694fb7379d89e886685958aa))
* **engine:** worker pool for server-mode indexing ([55c7fec](https://github.com/Kehl-io/nestweaver/commit/55c7fecaf27ba0abebb6ed6ec2df12ecdc6ee897))
* **engine:** working-tree diff for pre-push atomic changes ([dc67cce](https://github.com/Kehl-io/nestweaver/commit/dc67cce26e840eed13dc6ecf692d0cdff9cd07e2))
* hybrid server architecture (server mode, blobless indexing, client federation, CI integration) ([a683559](https://github.com/Kehl-io/nestweaver/commit/a683559fe05c7bbb99b9e24ea8f748b9c9ffabc3))
* **mcp,daemon:** federate two-tier results and staleness at the daemon /mcp boundary ([76c315f](https://github.com/Kehl-io/nestweaver/commit/76c315f5b4f875b46e838e5503ab83da0de5777f))
* **mcp:** expose server_mode in brain_status output ([32ade78](https://github.com/Kehl-io/nestweaver/commit/32ade78e112d507c602be74b3ca9c305713f72c9))
* **mcp:** full tool dispatch over HTTP ([91fb8b9](https://github.com/Kehl-io/nestweaver/commit/91fb8b9d2a423e6f082dc49e3fbf92261c719f42))
* **mcp:** HTTP endpoint with tools/list and initialize support ([ebc2c22](https://github.com/Kehl-io/nestweaver/commit/ebc2c22150a29ee2e76a07e1d5cc1aaa1f0c5b4d))
* **mcp:** session registry with DashMap and expiry ([93e28e3](https://github.com/Kehl-io/nestweaver/commit/93e28e3ce5341d1bb5243f9e66f0fa45b99bc7cf))
* **parser:** scope-chain extraction for all 32 supported languages ([a09f4e3](https://github.com/Kehl-io/nestweaver/commit/a09f4e31ac0f6b3a90f252d6418b50b3b74c3cdb))
* **project_context, mcp:** concise default + filters; /mcp boundary provenance (nw-017, research-backed) ([4efa1bb](https://github.com/Kehl-io/nestweaver/commit/4efa1bbe82fb295bad8dfa02015f12d974296cf3))
* **schema,store,engine:** decouple repo identity (git origin) from on-disk location (root_path) ([d32f29e](https://github.com/Kehl-io/nestweaver/commit/d32f29e7a224e9543aaaf245678d10bae3a25250))
* **schema:** canonical_symbol_id with scope-chain hash ([b36bdc8](https://github.com/Kehl-io/nestweaver/commit/b36bdc89483b4921f4d3ab800f4d378fd9aa9725))
* **store,engine:** cancellable vector-search primitives (foundation for query cancel) ([a72b91c](https://github.com/Kehl-io/nestweaver/commit/a72b91cf84ef11b16230d46417e4ce109523562c))
* **store:** add canonical_id field to Symbol nodes with ALTER TABLE migration ([5faf07b](https://github.com/Kehl-io/nestweaver/commit/5faf07b11cc7ed6707ea22c8d7bfe4e237a2640a))
* **symbol:** wire --instance into scoped resolution (nw-016, research-backed) ([ba35b5f](https://github.com/Kehl-io/nestweaver/commit/ba35b5f228c7af66b6cb37d70d9cdf3c39a39299))
* upstream RoutingMode (primary/merge/fallback) now overrides per-tool routing ([cf09905](https://github.com/Kehl-io/nestweaver/commit/cf099052da02079a498b4d6864a0486a016236ec))
* use upstream repo globs for routing instead of always picking first healthy ([ff72006](https://github.com/Kehl-io/nestweaver/commit/ff720061ec043c89f682058d5c47824fa19d1c54))
* **web:** admin dashboard pages for server management ([0d7edac](https://github.com/Kehl-io/nestweaver/commit/0d7edac7ed4da14a46f192b715dd0a79b04060bd))
* **web:** device-flow auth endpoints and complete IPv6 SSRF validation ([412a1b7](https://github.com/Kehl-io/nestweaver/commit/412a1b721e6e466d7104340b4e6927dc22960146))
* wire [[upstream]] from instance.toml into upstream discovery ([25bbc31](https://github.com/Kehl-io/nestweaver/commit/25bbc316b8831969834302d84b893d5d435f9e0d))
* wire server.indexing config and per-repo branch/poll to RepoConfig ([d8c89b6](https://github.com/Kehl-io/nestweaver/commit/d8c89b6fd16d46b880b2609b293e1eb00f118ca8))


### Bug Fixes

* --json daemon/direct parity + depth-clamp test (nw-016/nw-018) ([cceeeb4](https://github.com/Kehl-io/nestweaver/commit/cceeeb42f50005f63b81d1520cdd51d0e165222d))
* **#2,#4:** contracts --json on daemon path; reload_config parse-once ([92fa039](https://github.com/Kehl-io/nestweaver/commit/92fa0395f1cdd033a3f1822101a314bf2d1c397d))
* 3 bugs from final hardening round (embed no-daemon, bare-cap, auth guard) ([7613c46](https://github.com/Kehl-io/nestweaver/commit/7613c4651721d25f19c96ecabf921ea9e504b379))
* add --config flag to daemon run for container/foreground mode ([7d4f6b5](https://github.com/Kehl-io/nestweaver/commit/7d4f6b5ab131fbb29b33c45abe5c8e5e050cc21e))
* address review findings and CI failures (clippy, AdminStatus, hostname auth, timeout cleanup) ([6df2468](https://github.com/Kehl-io/nestweaver/commit/6df2468dc1fc31b9fc0ce69d6236010cdb99916a))
* admin add/remove repos update live scheduler and webhook state ([401c209](https://github.com/Kehl-io/nestweaver/commit/401c2092a9a2bd861e70fc1c5e81058b6acf5989))
* admin queue/status reports actual running jobs from job queue ([f4bd09d](https://github.com/Kehl-io/nestweaver/commit/f4bd09dcd44d6c87c783545f89da1e68d7f79a0b))
* admin remove_repo acquires write mutex to prevent graph races ([189399f](https://github.com/Kehl-io/nestweaver/commit/189399f2b2edfb85dfca9b8741cd3a32a158a8bf))
* admin version inherits workspace, MCP caps max_depth ([6aa1886](https://github.com/Kehl-io/nestweaver/commit/6aa1886679c504256139bd9f249e2b1467978681))
* **admin:** config ordering, db_size_bytes, device auth approval UI ([6878efe](https://github.com/Kehl-io/nestweaver/commit/6878efe56212d371e9c423b6d0676f687a266e84))
* **admin:** dead-letter retry uses correct identifier ([eea4d6e](https://github.com/Kehl-io/nestweaver/commit/eea4d6e03b61c8f0280f1929207d396a15e386f2))
* **admin:** reload_config runs startup-style repo reconciliation ([7715505](https://github.com/Kehl-io/nestweaver/commit/77155052680f5a73544a5bf266c6c317e3f501f5))
* **admin:** show pending jobs and drain state in queue status ([bf019e2](https://github.com/Kehl-io/nestweaver/commit/bf019e25d1c0f46718c2f4bd2d14ee5d3602dd22))
* AdminState test initializer + cargo fmt ([1549dc0](https://github.com/Kehl-io/nestweaver/commit/1549dc027e14c4b54b73013343c6afb037c3c170))
* **admin:** upsert handles cancelled jobs so remove/re-add works ([c17a097](https://github.com/Kehl-io/nestweaver/commit/c17a0976f6114d12ce799941f7b36edbdcc1e681))
* **admin:** wire add_repo, trigger_reindex, retry_dead_letter endpoints ([29f6387](https://github.com/Kehl-io/nestweaver/commit/29f63874d836d4deebdc7a46b094c6d660574f3f))
* **admin:** wire dismiss_dead_letter and reload_config endpoints ([c3ec0e6](https://github.com/Kehl-io/nestweaver/commit/c3ec0e6e2f2f64dafe63105fb35e9567b1b4903f))
* align admin API response shapes with React dashboard expectations ([090b79a](https://github.com/Kehl-io/nestweaver/commit/090b79a29bc781e74a40cf4fca7567bfd2e4660f))
* align docs poll_min/poll_max with code min_poll/max_poll, add serde aliases ([c46fe47](https://github.com/Kehl-io/nestweaver/commit/c46fe47c5eb97f7e14c3de56842c1b5a8144ef56))
* **app:** launch the daemon via launchd (Aqua agent) for GPU access ([c06aed7](https://github.com/Kehl-io/nestweaver/commit/c06aed7d9293a89f735547687fdffde71f063f14))
* **app:** stop endless daemon respawn loop that spammed crash notifications ([ef422e2](https://github.com/Kehl-io/nestweaver/commit/ef422e2f7e3d45f5eb97edc0505a794bf5257463))
* **backup:** bare clone detection, partial restore recovery, force WAL warning, legacy checksum handling ([f7bdfe2](https://github.com/Kehl-io/nestweaver/commit/f7bdfe2616af6e9470c83dc84567d2b19793fdf6))
* **backup:** hold write quiesce through entire backup copy operation ([357e8ef](https://github.com/Kehl-io/nestweaver/commit/357e8efd81201fe5fce20923abd6d97e6adc6e45))
* **backup:** populate manifest repo/symbol counts and compressed size ([a9e95d9](https://github.com/Kehl-io/nestweaver/commit/a9e95d9e553064a6d0e3bb6dc8bca21c89e32bd1))
* **backup:** recover from a leftover .restoring dir instead of deleting it ([92be8de](https://github.com/Kehl-io/nestweaver/commit/92be8de7d6ca4e3eb1c406fcf10788568ae1ecda))
* **backup:** rename clones/ to workspace/ on restore for daemon compatibility ([6a7bee3](https://github.com/Kehl-io/nestweaver/commit/6a7bee36408a76f45ae038a125dcf99bc1bfe084))
* **backup:** restore fails closed on an unreadable pidfile ([37da086](https://github.com/Kehl-io/nestweaver/commit/37da08615b94d564ba0c5d9868a6cc700f9fee0f))
* **backup:** restore refuses to run against a live daemon ([66a520e](https://github.com/Kehl-io/nestweaver/commit/66a520e97f66876abc4e92d437dc9dcb5bc66c16))
* **backup:** route through daemon to avoid lock conflicts ([b8d7b79](https://github.com/Kehl-io/nestweaver/commit/b8d7b795a64d46e5db661c1374ee6abfb10f2f5b))
* **backup:** verify checksums on inspect, atomic restore with cleanup ([36878ab](https://github.com/Kehl-io/nestweaver/commit/36878ab5cd84b26d3e6e6fad1f987f4c392906fa))
* bare-clone branch refs, webhook branch, CLI --config, timeout cap, stale docs ([236dfe6](https://github.com/Kehl-io/nestweaver/commit/236dfe64989649ed02f2783c7bb72ae13404dd65))
* blobless bare clone (--filter=blob:none) + spawn PollScheduler from daemon ([19e7491](https://github.com/Kehl-io/nestweaver/commit/19e74918b8f92308b9032d0c5c5502e5418cd330))
* bug-hunt fixes — empty-project resolution + project_context concise parity ([e2e74ae](https://github.com/Kehl-io/nestweaver/commit/e2e74aeb29b0e2ddefb862a484a14faa1a093d2c))
* **build,daemon:** wire acme feature to the binary; no-feature bind fails closed ([297f789](https://github.com/Kehl-io/nestweaver/commit/297f789525f0a387471a05c7f7a1fdc8ec15c773))
* cancel_repo uses status marker instead of DELETE to prevent ID reuse ([23e0af2](https://github.com/Kehl-io/nestweaver/commit/23e0af2417f1c0a89d5f411a5ec4da325dbf9828))
* CI action guards, Docker jq and comments, example env tokens ([afda4a2](https://github.com/Kehl-io/nestweaver/commit/afda4a27c371336e6c658ac95d6c95a6f20c8000))
* **ci,impact:** address 3 PR-review findings in the impact action + comment ([158ec6e](https://github.com/Kehl-io/nestweaver/commit/158ec6efe10939738d55584bc4ba6561fd6fd388))
* **ci:** correct command name and severity string in CI templates ([8ac7a37](https://github.com/Kehl-io/nestweaver/commit/8ac7a37a2e7f0494ad5808acda65c22b4a450176))
* **ci:** correct format-comment command in GitLab template ([6cc2f58](https://github.com/Kehl-io/nestweaver/commit/6cc2f5886e4131a208ffd0fc77e8213f49b177a1))
* **ci:** distinguish server error from clean analysis in GitLab template ([cd7ae5b](https://github.com/Kehl-io/nestweaver/commit/cd7ae5b02cb1f2cfdcd9742345ee2d7d9b28d584))
* **ci:** fail-closed comment dedup with bounded retry ([5d739c0](https://github.com/Kehl-io/nestweaver/commit/5d739c0073502379c94cdd5c7689c6a5ef57c5b7))
* **ci:** NUL-delimited diff parsing handles non-ASCII paths ([21e8986](https://github.com/Kehl-io/nestweaver/commit/21e8986023bcece975856549c3f101be9540976a))
* **circuit-breaker:** re-arm cooldown on failed half-open probe + single-probe gate ([f5357be](https://github.com/Kehl-io/nestweaver/commit/f5357be140129cf045014b8326b2778240851436))
* **circuit-breaker:** release probe permit if guarded closure panics ([b86ec9c](https://github.com/Kehl-io/nestweaver/commit/b86ec9c0c8088aad5d8e80dff36009bec7f9c9b7))
* **cli,mcp:** not-found/ambiguous status protocol for daemon impact (nw-016) ([9762ca8](https://github.com/Kehl-io/nestweaver/commit/9762ca88fdd4bcfa6ca197825b56ccf79b037d1a))
* **cli:** add 'ppi' as visible alias for 'pre-push-impact' ([2473d56](https://github.com/Kehl-io/nestweaver/commit/2473d56413d7a6fd2110b9dc3a8ac807d62d1eb4))
* **cli:** backup restore --start actually starts daemon ([bcea620](https://github.com/Kehl-io/nestweaver/commit/bcea620cb322679da05f13dfa2629694e2a4c9bd))
* **cli:** backup restore --start detaches daemon stdio ([5405e29](https://github.com/Kehl-io/nestweaver/commit/5405e29f3042dc6876f2b62281548ca6625d5312))
* **cli:** daemon stop grace accommodates the drain ceiling ([f487f41](https://github.com/Kehl-io/nestweaver/commit/f487f416735fb5ff9d4b8ef80911d5a1edb502bf))
* **cli:** daemon stop grace window widened to 60s (env-overridable) before SIGKILL ([7ec4274](https://github.com/Kehl-io/nestweaver/commit/7ec4274955a4d8723cc1e0c71161b048e1ad35d9))
* **client:** active health re-probe restores downed upstreams ([078c640](https://github.com/Kehl-io/nestweaver/commit/078c64006c4a093426eadeda5f20169c8cd60353))
* **client:** auto-spawned daemon uses fork path, not a leaked launchd agent ([b274747](https://github.com/Kehl-io/nestweaver/commit/b274747bf6fd0d267f7072146f708730cffbbe24))
* **client:** bounded ejection backoff and cap concurrent upstream ejections ([3722526](https://github.com/Kehl-io/nestweaver/commit/37225268681044ecf43a21c4b4ad916717bc7988))
* **client:** dedup handles all result field naming conventions ([e58c6f3](https://github.com/Kehl-io/nestweaver/commit/e58c6f3f0305c03789d31a768260f88362b28d39))
* **client:** dedup merged results on normalized repo identity, not raw URL ([d8b6a4a](https://github.com/Kehl-io/nestweaver/commit/d8b6a4a5902ed8b2c75bf9c77bc4dc7bdf826779))
* **client:** exclude locally-resolvable repos from flow-trace boundary detection ([59275ac](https://github.com/Kehl-io/nestweaver/commit/59275ac716ace491ae686c52fa95d6101f845cb4))
* **client:** FanOut concatenates rows instead of symbol-deduping (nw-018) ([c4addd7](https://github.com/Kehl-io/nestweaver/commit/c4addd744c9bfcc1d361560fe663954e8e315d32))
* **client:** harden routing error semantics + timeouts + autostart race (nw-015) ([2f58f09](https://github.com/Kehl-io/nestweaver/commit/2f58f0966c8ab1920cbb941f1ad211cf09ca5afd))
* **client:** improve hybrid flow trace routing ([3a0a714](https://github.com/Kehl-io/nestweaver/commit/3a0a714724f98183059e0bccc3624110c25087ff))
* **client:** inject bearer auth into upstream routed queries ([1ea9861](https://github.com/Kehl-io/nestweaver/commit/1ea9861aba9a6ba1c429d89a1ccf6bd0bb69c479))
* **client:** merge structured responses in fallback and populate stale_repos ([2dc03b8](https://github.com/Kehl-io/nestweaver/commit/2dc03b8bded3a7b30afd385d854d5a3dea31eef7))
* **client:** refresh staleness in the background, not per query ([10bce8d](https://github.com/Kehl-io/nestweaver/commit/10bce8d201d3649cdab4882d5958a49d4721ada3))
* **client:** replace timestamp-only trace IDs with unique IDs ([d2f16a4](https://github.com/Kehl-io/nestweaver/commit/d2f16a4d78a8426d89b710d3f4e5f37a0f5bb109))
* **client:** RRF merge accumulates duplicate contributions and sorts deterministically ([4d2244f](https://github.com/Kehl-io/nestweaver/commit/4d2244fe90e81a8ba6a3caf055c9c49b4c9ce6c6))
* **client:** two-tier impact dedup matches on instance-independent repo identity ([533393a](https://github.com/Kehl-io/nestweaver/commit/533393a46af442dff561df10845a1af23c690af0))
* **client:** upgrade fallback upstream-failure log to warn level ([e8e98ad](https://github.com/Kehl-io/nestweaver/commit/e8e98adfe3832177b01c128f1543f51059fcd8d2))
* **client:** use repo_uid for two-tier dedup and populate parent_span_id ([f5e3ad8](https://github.com/Kehl-io/nestweaver/commit/f5e3ad864d8af8747de1c20a4eee3863d20eb82f))
* **cli:** keep pre-push-impact JSON clean and verify daemon start ([fec93cb](https://github.com/Kehl-io/nestweaver/commit/fec93cb7a5abc7e6c87499533b401ab8df5060e0))
* **cli:** refuse snapshot build while a daemon holds the DB (no torn snapshots) ([59e7ad3](https://github.com/Kehl-io/nestweaver/commit/59e7ad38e950d109e8e554e04a7efec9b47c3613))
* **cli:** route all read commands through HybridClient ([4a8bf09](https://github.com/Kehl-io/nestweaver/commit/4a8bf09334acf4205ec9fb68f9caedff8844b7a7))
* **cli:** route read commands through HybridClient ([5dc7c02](https://github.com/Kehl-io/nestweaver/commit/5dc7c02d58aa37a2ce62f6b658e210292cd89dbf))
* **cli:** snapshot build derives quiesce guard from db path, no autospawn ([bb554af](https://github.com/Kehl-io/nestweaver/commit/bb554af376e817360c9d85f9fd160e9b85510285))
* **cli:** warn when backup runs with active daemon ([2f3c5c2](https://github.com/Kehl-io/nestweaver/commit/2f3c5c2d8ac30ac2aedbe75d365f2c215cfdb9a7))
* Combined tools query upstream for enrichment, preserving object shape ([412b6e2](https://github.com/Kehl-io/nestweaver/commit/412b6e2faefc3d42e825019ce1d116a0d4524d78))
* complete() no longer sets updated_at, preventing false requeue loops ([d6093bb](https://github.com/Kehl-io/nestweaver/commit/d6093bb042fd0341577bdab0f01730dd3b6b8329))
* **config:** remove_repo must not swallow sections after a [[repos]] block ([003e6a1](https://github.com/Kehl-io/nestweaver/commit/003e6a19b7ec6f8e2a9c9dd726b69eb81ddf9d08))
* **contracts,config:** comment-safe class scan; TOML-header block terminator ([bdcbff7](https://github.com/Kehl-io/nestweaver/commit/bdcbff75d7a7af6da1a324817b4ec44b6c4a8f18))
* **contracts,web:** suppress $ref path-item false-BREAKING; saturating context add ([16711dd](https://github.com/Kehl-io/nestweaver/commit/16711dd1735d3f7bcf966d108cbdcc876dafba0d))
* **contracts:** don't treat a method-level @RequestMapping as the class base path ([c15ceb6](https://github.com/Kehl-io/nestweaver/commit/c15ceb66311a196216f3edb53fce6804ee679c49))
* **contracts:** parse Spring annotation path args (value=/array forms) ([aa4f09f](https://github.com/Kehl-io/nestweaver/commit/aa4f09fdd959bdea5fa488c6c2746c9ff2b306a4))
* **daemon,embed:** GPU embedding in the daemon + per-DB model selection ([58e9c9f](https://github.com/Kehl-io/nestweaver/commit/58e9c9f5f5640bb2debca4ba880226312bc5e8c3))
* **daemon,mcp:** propagate DB query errors instead of silent empty (nw-014) ([bbba2ff](https://github.com/Kehl-io/nestweaver/commit/bbba2ffe385ed3e4ca71daa94c7f2e6da26ae8bc))
* **daemon:** ACME failure falls back to TLS (self-signed), never cleartext ([b594a57](https://github.com/Kehl-io/nestweaver/commit/b594a570bb47144fa156ef84cb75317c237c730a))
* **daemon:** adaptive polling, worker default, token length, msgpack export guard, vault wiring ([e2204d4](https://github.com/Kehl-io/nestweaver/commit/e2204d4f4885eea6f38e5d413818e86480cc7422))
* **daemon:** add secure_eq helper for constant-time token comparison ([188e447](https://github.com/Kehl-io/nestweaver/commit/188e447b8f143576f52c3afc9cd9b054d60d7d4d))
* **daemon:** add webhook body limit and handle TLS error in spawn ([4bfa668](https://github.com/Kehl-io/nestweaver/commit/4bfa668bc4a9c4a845baac1e77bd8ea362993eb8))
* **daemon:** apply TLS to MCP HTTP server when --tls-cert is set ([0b2265c](https://github.com/Kehl-io/nestweaver/commit/0b2265cfcd00888b62e57a009703cf75a017dd7b))
* **daemon:** await the worker pool on shutdown so in-flight writes finish ([f45dead](https://github.com/Kehl-io/nestweaver/commit/f45dead4a88aa0a5e75f80b1b51e20bed609b9b1))
* **daemon:** bind + serve the socket before loading the embed model ([76700ff](https://github.com/Kehl-io/nestweaver/commit/76700ffea948b65da188b8d56b0509592080f891))
* **daemon:** block export_graph file writes in server mode ([aebe458](https://github.com/Kehl-io/nestweaver/commit/aebe458ac8d762bc3689fff82bb66d6e86b39134))
* **daemon:** cap in-flight TLS handshakes and stop accept tasks on shutdown ([7a27fc0](https://github.com/Kehl-io/nestweaver/commit/7a27fc074d088d858c340feb22b0d74e86c7ffb7))
* **daemon:** claim instance flock before snapshot materialization ([ce08ca2](https://github.com/Kehl-io/nestweaver/commit/ce08ca2f8c356db8b9ba359b44398dea7337cdda))
* **daemon:** client disconnect cancels in-flight query via drop-guard ([b03bf1f](https://github.com/Kehl-io/nestweaver/commit/b03bf1f4b84a6e48d8532dc205c16b6d8291061c))
* **daemon:** constant-time comparison for GitLab webhook tokens ([fc04013](https://github.com/Kehl-io/nestweaver/commit/fc04013640d1944779a74fe102eaba3e72ff6f1e))
* **daemon:** drain actually stops worker and polling ([adf5669](https://github.com/Kehl-io/nestweaver/commit/adf56696f4c503eb0bf39f773d622abe23e242ad))
* **daemon:** enforce admin-only access on destructive RPCs ([f4f14a6](https://github.com/Kehl-io/nestweaver/commit/f4f14a64e4423385dad84a238cd0d0bcde5db132))
* **daemon:** error when only one of --tls-cert/--tls-key provided ([40d5d0e](https://github.com/Kehl-io/nestweaver/commit/40d5d0e0d662177c4b213d7d6b5e92346b9eb83c))
* **daemon:** gc probes pidfile flock — spare live daemons, reap crash-loopers ([d4580f7](https://github.com/Kehl-io/nestweaver/commit/d4580f715b86416c2c94ac05c7f3a3b8d41b7c46))
* **daemon:** grant UDS callers admin access, migrate legacy instance IDs on upgrade ([172281e](https://github.com/Kehl-io/nestweaver/commit/172281e36d392e32a254beb1115efee4bb2d2123))
* **daemon:** guard idle_timeout in server mode + wire poll counters ([2a038c9](https://github.com/Kehl-io/nestweaver/commit/2a038c9a2450acd0604c3086b73e3da28b6951bb))
* **daemon:** harden is_unsafe_index_root against macOS firmlink + case bypass ([6adb83a](https://github.com/Kehl-io/nestweaver/commit/6adb83a516653d45f183c0d1f705d45f9d30dfd7))
* **daemon:** idle timeout must not fire during an active index ([f889c81](https://github.com/Kehl-io/nestweaver/commit/f889c81531e68f44a664028e5604e5b18305767b))
* **daemon:** install file logger + cap embed-model load ([9639f53](https://github.com/Kehl-io/nestweaver/commit/9639f53446b4624d3eccb730405d2c6e93fbd53a))
* **daemon:** key rate limits by peer identity and enforce a webhook secret minimum ([f31669e](https://github.com/Kehl-io/nestweaver/commit/f31669ea325ea002fe25704ceb4317597041faaf))
* **daemon:** mount admin and metrics routes on server-mode HTTP router ([a1d3e75](https://github.com/Kehl-io/nestweaver/commit/a1d3e753ae70b1d475961cd2c074801c52b4dffa))
* **daemon:** per-connection TLS handshake timeout; atomic ACME cache writes ([60f602f](https://github.com/Kehl-io/nestweaver/commit/60f602f3f61f97c1988b39d0262eb9f2fa482c10))
* **daemon:** per-replica private working dir so co-located replicas don't clobber ([e340acf](https://github.com/Kehl-io/nestweaver/commit/e340acf6ca6daa669925bdd31755ece76a15ecc3))
* **daemon:** poll ls-remote runs off the runtime with a timeout and status check ([edb7687](https://github.com/Kehl-io/nestweaver/commit/edb76872afd70a686e567ce21593c4c6da467e36))
* **daemon:** propagate JobQueue::open error instead of panicking ([7588228](https://github.com/Kehl-io/nestweaver/commit/7588228e65572983bf8a3056729c06a3336af771))
* **daemon:** read-only replica does not mount webhook/job/admin-write surfaces ([610712e](https://github.com/Kehl-io/nestweaver/commit/610712eceaa4358d9c5806bca968a2e7f4bc499b))
* **daemon:** refuse to index a system root (prevents whole-disk walk + CPU peg) ([ec9b01a](https://github.com/Kehl-io/nestweaver/commit/ec9b01a889a75dd3f092b7a03e5223d7783a2a5e))
* **daemon:** reindex_search holds the write gate; tantivy rebuild is atomic ([769360c](https://github.com/Kehl-io/nestweaver/commit/769360c06eb762132105df6e747d9da89e42d6e7))
* **daemon:** reject all mutating RPCs at a single read-only chokepoint ([d4e83b7](https://github.com/Kehl-io/nestweaver/commit/d4e83b7ab5f3464e0c131981ab818e181193bd0f))
* **daemon:** seed polling from config repos with branch and poll overrides ([26a745a](https://github.com/Kehl-io/nestweaver/commit/26a745a9c62b7d4c0fb0567e033dbdfe7438295c))
* **daemon:** set drained at shutdown start so the worker stops claiming new jobs ([88d0aa9](https://github.com/Kehl-io/nestweaver/commit/88d0aa9f3fa3f0f854c63553e377128c267d9268))
* **daemon:** set_extension writes hold the write gate ([3d3ff60](https://github.com/Kehl-io/nestweaver/commit/3d3ff601928154f8a67542781e6a82bab9e00e7d))
* **daemon:** share JobQueue across webhook and worker to prevent crash ([787d456](https://github.com/Kehl-io/nestweaver/commit/787d456c8c05c1ab81c313f06d4c548811880f59))
* **daemon:** shutdown drain waits on indexing_active, not just active_writes ([385774d](https://github.com/Kehl-io/nestweaver/commit/385774df3275aa452fb3f3b98b615b58267b538a))
* **daemon:** spawn WorkerPool to consume index jobs ([2b47de7](https://github.com/Kehl-io/nestweaver/commit/2b47de776378e64b29a935b253dd48f915b8b4a1))
* **daemon:** validate and restrict watch_vault/watch_code paths ([2ae49a2](https://github.com/Kehl-io/nestweaver/commit/2ae49a2473c630024af2a84ddea17659c2917c44))
* **daemon:** validate TLS config before binding ports ([cbafe95](https://github.com/Kehl-io/nestweaver/commit/cbafe951893884016b0f4cb50374bae3329f8660))
* **daemon:** watcher embed writes hold the write gate (drain-visible, backup-safe) ([c4cbd96](https://github.com/Kehl-io/nestweaver/commit/c4cbd96a2e2450c50d461aa0eb531b59f2636dc9))
* **deploy:** docker-compose provisions TLS certs so the server boots ([be890ae](https://github.com/Kehl-io/nestweaver/commit/be890ae065cd1bfcd0aef223b990ae19e4f50785))
* device auth URL, missing admin gates, MCP tool allowlist, useAdminApi memoization ([b698c33](https://github.com/Kehl-io/nestweaver/commit/b698c3312223201f2494b84c9c3603d7ee5cb6c9))
* Docker CMD adds --db and --bind 0.0.0.0 for standalone use ([77b9ec7](https://github.com/Kehl-io/nestweaver/commit/77b9ec77cf9ba130b40afb29fb4b1d2053150bb4))
* Docker only exposes ports that daemon run --server starts ([22c9173](https://github.com/Kehl-io/nestweaver/commit/22c91736f899f5fdce800003ed11d3272f2bab2d))
* **docker:** trim build context and ship a valid server config ([a2408d2](https://github.com/Kehl-io/nestweaver/commit/a2408d27663e947847803a43925278133e045c3b))
* **docker:** update Rust version to 1.88 ([7c9ad3c](https://github.com/Kehl-io/nestweaver/commit/7c9ad3c1eb98fe81f17c4fc34c0fdbe8bad53793))
* docs docker-compose --config flag order and webhook env var name ([280de77](https://github.com/Kehl-io/nestweaver/commit/280de776c81596b9044b790c0199ee3a2618aff8))
* **embed,contracts:** guard dimension mismatch, response order, repo-name drift ([0311d8b](https://github.com/Kehl-io/nestweaver/commit/0311d8b3b1a7a8a859b858e58f95b9059f477e7e))
* **embed:** don't disable semantic search for remote-embedded indexes ([2ae55a6](https://github.com/Kehl-io/nestweaver/commit/2ae55a63e2ce9a3f95f18afb5ab3280bdb5988c6))
* enforce depth and result limits in server dispatch ([15c7b43](https://github.com/Kehl-io/nestweaver/commit/15c7b438f3e9b707deaf3f566535b353be8f1fe3))
* **engine:** atomic backup restore via rename dance ([2718eb2](https://github.com/Kehl-io/nestweaver/commit/2718eb26700ba620445d13d50bfec565655884ee))
* **engine:** batch unresolved wikilinks on the incremental/watcher path too ([dd2ffc0](https://github.com/Kehl-io/nestweaver/commit/dd2ffc043a4e1cbd9abde8c18b1ce034d3015cc6))
* **engine:** batch unresolved-wikilink inserts (was O(links) DoS) ([0f786eb](https://github.com/Kehl-io/nestweaver/commit/0f786ebc5176a42e0ca19413560202b3498c1b0e))
* **engine:** bound cat-file --batch reads and cap bare-clone blob size ([c0baae8](https://github.com/Kehl-io/nestweaver/commit/c0baae899ad6853c68ccb59484ccfcf611ac86d6))
* **engine:** bound local git one-shots with timeout + isolate cat-file batch ([7304742](https://github.com/Kehl-io/nestweaver/commit/73047421b802584a9e3349fb776d66eca523e5d9))
* **engine:** checksum sidecar files in backup manifest ([80e0cb0](https://github.com/Kehl-io/nestweaver/commit/80e0cb0b08c6ca8606a41d43cacac310231fd6cc))
* **engine:** classify optional parameter additions as Info, not Breaking ([e428d09](https://github.com/Kehl-io/nestweaver/commit/e428d09323b40f73507efe8010cd605347f9b20f))
* **engine:** document cross-repo edge limitation in resolver ([ae0f4ed](https://github.com/Kehl-io/nestweaver/commit/ae0f4ede59fe5f4d1a2c3a7bebbc8159c6a4d112))
* **engine:** enforce file-size cap on the local (filesystem) index path ([cb3b773](https://github.com/Kehl-io/nestweaver/commit/cb3b7736a9d77e6c4d92f5458d64b1229b62f856))
* **engine:** enforce SSRF allowlist at git clone/fetch/probe time (nw-007) ([6c80e60](https://github.com/Kehl-io/nestweaver/commit/6c80e60d9a5d32f4dbb205e91936f88559da567c))
* **engine:** fail-closed on DNS resolution and reject git:// scheme ([947baad](https://github.com/Kehl-io/nestweaver/commit/947baad4bf70c83d06748b23cb7d12c5132f5427))
* **engine:** generation-gate the summary sidecar (no stale summaries after reindex) ([003807a](https://github.com/Kehl-io/nestweaver/commit/003807ae237e96533656857be48470066126bb66))
* **engine:** git diff change detection handles non-ASCII paths ([397b47e](https://github.com/Kehl-io/nestweaver/commit/397b47eb7760fb08d66cd081f4f0b121c3eb494d))
* **engine:** git subprocesses time out and kill the child (no wedged fetch) ([5865237](https://github.com/Kehl-io/nestweaver/commit/5865237e576cb77069d66f735afeab3b6ce85002))
* **engine:** GitBareReader handles non-ASCII paths and skips symlinks/gitlinks ([e53648c](https://github.com/Kehl-io/nestweaver/commit/e53648c61779a0ff0f3d31c006a4bab052aee315))
* **engine:** hash-suffix bare-clone dirs to prevent same-basename collisions ([f175e73](https://github.com/Kehl-io/nestweaver/commit/f175e7336b4340be0c01cb1c1fe253ea0741e046))
* **engine:** inline symbol bodies use the active ContentReader in server mode ([d239854](https://github.com/Kehl-io/nestweaver/commit/d239854c6787f6452ceb68daaf430ae06ae7d934))
* **engine:** kill git's whole process group on timeout; split net vs clone timeouts ([7480f55](https://github.com/Kehl-io/nestweaver/commit/7480f5558214eccb0e538e089b3e8d2c54945d85))
* **engine:** load taxonomy aliases in server-mode indexer ([52e1df4](https://github.com/Kehl-io/nestweaver/commit/52e1df46b90c1383ad93f2c359b35363dd494a10))
* **engine:** persist vault indexing state ([27b2319](https://github.com/Kehl-io/nestweaver/commit/27b23198ff3c11f6043bb5e88ecea9ae02df3835))
* **engine:** populate affected fields for SignatureChanged impacts ([d8c358a](https://github.com/Kehl-io/nestweaver/commit/d8c358a7f6858d92456d0c6d2a3852c2bac1c1a2))
* **engine:** process bare-repo markdown files instead of skipping ([e51a4c1](https://github.com/Kehl-io/nestweaver/commit/e51a4c19a61dbb0bfed3af4464b776f98022d11d))
* **engine:** prune removed files on full reindex; re-resolve 2-hop dependents on incremental (nw-009, nw-008) ([f5bb401](https://github.com/Kehl-io/nestweaver/commit/f5bb4011f5ec3e8d78f74bc3779abf7e0bd56650))
* **engine:** remove unused variables in format_comment module ([05d5809](https://github.com/Kehl-io/nestweaver/commit/05d5809d570960feb3839ed456791b3e97141b2f))
* **engine:** skip paths with embedded newline in cat-file --batch ([7078560](https://github.com/Kehl-io/nestweaver/commit/7078560f667e36b855d1de9667eeca3fdc754165))
* **engine:** sort repos in format_comment for deterministic output ([1e7c455](https://github.com/Kehl-io/nestweaver/commit/1e7c45572cf7dea3fcdc5c541713545ec42acd7a))
* **engine:** use ContentReader for cross-domain note scanning ([d616a12](https://github.com/Kehl-io/nestweaver/commit/d616a12a2869fbb298d9d88c588e3daf994a3471))
* **engine:** validate URL scheme and reject private IPs in admin add_repo ([2e06750](https://github.com/Kehl-io/nestweaver/commit/2e06750f914308bd451fdf963486b45db5938c3b))
* **engine:** watcher adopts existing repo identity to prevent graph loss ([3f61db5](https://github.com/Kehl-io/nestweaver/commit/3f61db5d77b049a92e2ce7916c4eb3514cdd9927))
* **engine:** wire analyze_impact to actual graph traversal queries ([382e5db](https://github.com/Kehl-io/nestweaver/commit/382e5db23c5a52db2d6ccc0b2255cb3db9991751))
* fallback upstream mode uses LocalFirst instead of keeping Merge default ([86a9b15](https://github.com/Kehl-io/nestweaver/commit/86a9b15eca8336f295ce53e9688756f3bfbe192f))
* **federation:** bound the background staleness-refresh RPC with a timeout ([ffb37f3](https://github.com/Kehl-io/nestweaver/commit/ffb37f3102a56fb54d165149b02edcb5fcf365e9))
* **federation:** cycle-guard client-side trace subtree assembly ([9de85f7](https://github.com/Kehl-io/nestweaver/commit/9de85f78888e9421c3f78a185cd999c4d91ceea3))
* **federation:** fallback timeout cap honors the &lt;200ms budget ([4ed7b5e](https://github.com/Kehl-io/nestweaver/commit/4ed7b5eff5b59e51a9055dc2946d4d3f1ead3f87))
* **federation:** merge-mode local-failure fallback + accurate merged accounting ([8e0d6be](https://github.com/Kehl-io/nestweaver/commit/8e0d6bea2c37a85f56f2eea9b87c8c2bc62565b6))
* flow_trace includes repo_uid for boundary detection ([eb9053c](https://github.com/Kehl-io/nestweaver/commit/eb9053cf4e39ac14e33bd4f748418753fb7f753b))
* forward tool_name through TwoTier routing instead of hardcoding blast_radius ([9c4b35a](https://github.com/Kehl-io/nestweaver/commit/9c4b35af3688319fa015c7b781e734a5b67604cb))
* **graph:** report downstream cross-repo callers in impact analysis ([b79da8e](https://github.com/Kehl-io/nestweaver/commit/b79da8e2ac46e0e21209a24f86e526fa506119b7))
* gRPC admin gating, dedup cross-instance coalescing, SymbolMoved for renames, action install URL ([5e6b7e5](https://github.com/Kehl-io/nestweaver/commit/5e6b7e5cf5b74e3d7658e68829371b83f779adcb))
* harden review findings — canonicalize fallback, shutdown race, metadata JSON ([09a61d7](https://github.com/Kehl-io/nestweaver/commit/09a61d721e1c408f226baddb86f88afa68a02977))
* **hybrid:** add brain_search, brain_context, project_context, note_get, hub_nodes to dispatch ([c630826](https://github.com/Kehl-io/nestweaver/commit/c6308266d5a7360b67b76f81d898e8de9b12141a))
* **hybrid:** always query upstream when local results are empty ([52ac3cb](https://github.com/Kehl-io/nestweaver/commit/52ac3cbea706c9911a3b3163d74ac6e4339e5017))
* **hybrid:** inject provenance metadata in all query return paths ([42bc64f](https://github.com/Kehl-io/nestweaver/commit/42bc64f2a0756123289949a80a86ca46c6faf1a7))
* **hybrid:** org_wide_impact key, provenance injection, dedup identity, staleness ([514e46f](https://github.com/Kehl-io/nestweaver/commit/514e46fa8c9a080402d8577b1db68ebd43ef55e6))
* **hybrid:** wire org-wide blast_radius filtering to exclude local repos ([1d51811](https://github.com/Kehl-io/nestweaver/commit/1d5181167a6782a0aa99437728200a35c42da88a))
* **hybrid:** wire per-tool routing matrix into query dispatch ([38673ca](https://github.com/Kehl-io/nestweaver/commit/38673ca0093e3254c206c0d575cd983299c39b30))
* **impact:** classify dynamic-language param rename as breaking ([3392a1d](https://github.com/Kehl-io/nestweaver/commit/3392a1d0de8b91f63eb4efbc6bb0aa2f8da6845c))
* **impact:** classify SymbolMoved as Breaking per the PRD, not Warning ([fa7fb52](https://github.com/Kehl-io/nestweaver/commit/fa7fb52be941961c60c8f3d36b19eb5325ee9ff0))
* **impact:** depth-aware param parsing; required Option&lt;T&gt; param is Breaking ([fd9277f](https://github.com/Kehl-io/nestweaver/commit/fd9277f1fc94a4142cf5e54a6a41e94716d10fab))
* **impact:** language-aware breaking-change classification (fail toward breaking) ([f15120c](https://github.com/Kehl-io/nestweaver/commit/f15120ce6f104a32044264b5086802cbc233d7fb))
* **impact:** report all removals/additions when canonical_id collides ([74f0ee3](https://github.com/Kehl-io/nestweaver/commit/74f0ee34246900d96216899c8d5f688ce73771d8))
* include min_poll/max_poll in scheduler ReloadConfig so reload updates poll bounds ([11427d1](https://github.com/Kehl-io/nestweaver/commit/11427d13c680a02fb7ea764758b53a7512e34edc))
* **index:** make full re-index delete+insert atomic to prevent empty-repo reads ([108a3af](https://github.com/Kehl-io/nestweaver/commit/108a3af920466c28df8b305d90fc5e7ecf52c2f6))
* **index:** preserve outgoing edges from changed files during incremental indexing ([6710c40](https://github.com/Kehl-io/nestweaver/commit/6710c40108a8a019a1d44981073b8bb615b3e288))
* **jobs,daemon:** continuous lease reaper reclaims crashed in-flight jobs ([b3b2632](https://github.com/Kehl-io/nestweaver/commit/b3b26323af5052f7c0bc05ed3dcffe24a5aade98))
* **jobs:** allow re-enqueueing succeeded and dead_letter jobs ([707cc69](https://github.com/Kehl-io/nestweaver/commit/707cc695bfc33d9f421a63c3187332b1bf9170bd))
* **jobs:** guard fail/complete on running status and owner (no resurrecting cancelled jobs) ([2dbb638](https://github.com/Kehl-io/nestweaver/commit/2dbb638cf9a5fe9032a9c4b829e29b39069e27d3))
* **jobs:** webhook priority preservation, remove dead code ([ec53bef](https://github.com/Kehl-io/nestweaver/commit/ec53befff5091ae24c2769205beb0e1c04087293))
* **mcp,cli:** cap dead_code output so it can't blow an agent's context window ([1936d7e](https://github.com/Kehl-io/nestweaver/commit/1936d7e2d9f950b67135fca698fb35c10267cc83))
* **mcp,engine,store:** cooperatively cancel dead_code/impact/flow_trace walks on timeout ([cdea390](https://github.com/Kehl-io/nestweaver/commit/cdea390bdc084a9ca80399fcf9b523336f90a69e))
* **mcp:** apply rate limiting and depth caps to MCP-over-HTTP ([76c0247](https://github.com/Kehl-io/nestweaver/commit/76c0247d4cc8d69a181b7be89587e2bf9b831021))
* **mcp:** document server-mode response shapes in tool descriptions ([5eca388](https://github.com/Kehl-io/nestweaver/commit/5eca388b571753db4d9772156e6b65f9371d4fcf))
* **mcp:** evict idle rate-limiter buckets and stabilize the initialize key ([3e517a8](https://github.com/Kehl-io/nestweaver/commit/3e517a803ef93d0dc32b83db3f7bf7cc742e9411))
* **mcp:** never cache a cancelled or incomplete query result ([d2b8c9c](https://github.com/Kehl-io/nestweaver/commit/d2b8c9cd90189ab260a37995d5d969938dca4b7c))
* **mcp:** pass embed_model through HTTP dispatch and enforce session rate limit ([7c95158](https://github.com/Kehl-io/nestweaver/commit/7c951589a2fc3a185c26b954444eec13ac0fd968))
* **mcp:** read_symbols groups targets by repo; regex_search uses store ([0808153](https://github.com/Kehl-io/nestweaver/commit/080815310e7dca334b2b8d09f24ba36fafd03c98))
* **mcp:** read_symbols uses GitBareReader in server mode ([4911e42](https://github.com/Kehl-io/nestweaver/commit/4911e42a83cf6af3a5c50417cda2260294e5588e))
* **mcp:** reconcile federated /mcp provenance to one honest source of truth ([10cedc5](https://github.com/Kehl-io/nestweaver/commit/10cedc5ec464c7c4c17052fe0ef2a0040bed66e3))
* **mcp:** redirect regex_search to Tantivy FTS in server mode ([f60f94e](https://github.com/Kehl-io/nestweaver/commit/f60f94ed757eae8d4c6818d90073489be15c95f8))
* **mcp:** regex_search server-mode uses brain_search fallback ([4cb52cf](https://github.com/Kehl-io/nestweaver/commit/4cb52cf7fdc8a384cc031f2fa1631c3540d7ac59))
* **mcp:** reject mutating tools on a read-only replica before dispatch ([ddc253d](https://github.com/Kehl-io/nestweaver/commit/ddc253d9ebbc6c0b7b1159473f84e250ed1d5d1b))
* **mcp:** reject unknown session IDs with re-initialize prompt ([a7da390](https://github.com/Kehl-io/nestweaver/commit/a7da3907e2f583ebc2fb50d9f53340506c51e84e))
* **mcp:** reload Tantivy reader after reindex for fresh brain_search ([9c08cd2](https://github.com/Kehl-io/nestweaver/commit/9c08cd205e339ede7c0a14c167b82a1d01aadb38))
* **mcp:** reuse constant-time admin check for rate-limit classification ([be7d4d9](https://github.com/Kehl-io/nestweaver/commit/be7d4d9f4fe34b74cc1ffde2932dd632a7114589))
* **mcp:** server_note shown for any empty-body result in server mode ([d15d390](https://github.com/Kehl-io/nestweaver/commit/d15d390c43f408397a802eb65ff55133f5a5adbe))
* **mcp:** thread server_mode through the MCP-over-HTTP transport ([87dce7f](https://github.com/Kehl-io/nestweaver/commit/87dce7f6411b369bf9881830b3e5beb71a542f4b))
* **metrics:** count every job completion, not just first-ever per repo ([7c9c7cf](https://github.com/Kehl-io/nestweaver/commit/7c9c7cfe3ba6d97c48e12337495742388ba4b5a8))
* **metrics:** init Prometheus metrics at startup and expose on admin port ([9b9bce0](https://github.com/Kehl-io/nestweaver/commit/9b9bce0a94a972d8f1c7cabd6a6dce51688b9c3a))
* **metrics:** instrument key paths to populate metric values ([751cff0](https://github.com/Kehl-io/nestweaver/commit/751cff0c257e2faed9f6a88470c01f46250ece71))
* mount admin API on web UI port so dashboard SPA can reach its backend ([3f2950a](https://github.com/Kehl-io/nestweaver/commit/3f2950a218626c00d97fab71d709fcbf152121e4))
* normalize repo identifiers in job queue to prevent duplicate/colliding jobs ([1f3c1cd](https://github.com/Kehl-io/nestweaver/commit/1f3c1cd6355f950ec16ef624622562e0598145cb))
* output parity + MCP robustness (nw-016/nw-017 partial) ([eefc929](https://github.com/Kehl-io/nestweaver/commit/eefc92996698524d35d8fe2c3f0f548c3ad014bd))
* pass --config through CLI hybrid paths for upstream discovery ([c58ab1b](https://github.com/Kehl-io/nestweaver/commit/c58ab1b438f0c4c3a6ad8dca27da2560bafd630e))
* preserve project metadata through structured merge for project_context ([375e000](https://github.com/Kehl-io/nestweaver/commit/375e000342b8c6bf6e6245fb294637809b826f2e))
* preserve structured schemas in hybrid merge for brain_context/project_context ([f5b361c](https://github.com/Kehl-io/nestweaver/commit/f5b361c5b627ef2ad506bb7024c1a6b0e19926ff))
* production-readiness — silent path failures, depth DoS, startup hang ([c2d1936](https://github.com/Kehl-io/nestweaver/commit/c2d1936f8d778fecfa94988b6a5d19d3ed097d0b))
* re-queue repos that received pushes during active indexing ([d021394](https://github.com/Kehl-io/nestweaver/commit/d0213946f3940affd0011e369562704cf09dbb53))
* reload updates webhook state, docs accuracy, NESTWEAVER_BIND env ([bec1393](https://github.com/Kehl-io/nestweaver/commit/bec13937830d4b10332838b22bb1dfe00f6c094d))
* requeue flag, Combined routing, connect TLS, queue purge, status, docs ([987a539](https://github.com/Kehl-io/nestweaver/commit/987a53962453c426e88adc24726cedb9a4d0f5ac))
* resolve first-party compiler warnings + cargo fmt ([9032d19](https://github.com/Kehl-io/nestweaver/commit/9032d1947539e254da1e0fd32cf15d0327aa940e))
* resolve remaining test warnings ([5a75131](https://github.com/Kehl-io/nestweaver/commit/5a751316dba75d77d4fef6236b4157d8cd069196))
* route CLI commands through HybridClient for upstream query support ([cfa923e](https://github.com/Kehl-io/nestweaver/commit/cfa923eb854480ab3f2afa5d2b12d41ad0ed7f19))
* route Combined tools through local-only to preserve object schemas ([87e0402](https://github.com/Kehl-io/nestweaver/commit/87e0402e496895fb8ed875b1d2e3adc9dd02620a))
* **safeguards:** communicate depth clamping in response metadata ([24192c7](https://github.com/Kehl-io/nestweaver/commit/24192c7d00e9455aa5c2366fc6deead0576d2ac7))
* scheduler removal uses configured repo name to match seeding logic ([542db29](https://github.com/Kehl-io/nestweaver/commit/542db29db094b816e3a59339cdf004492b233a04))
* **scheduler:** add 7-day time-based backstop for full re-index ([802911f](https://github.com/Kehl-io/nestweaver/commit/802911f565cd3fabe2f69a579c0111325088fb36))
* **schema:** canonical_id fallback includes line number to prevent collisions ([aaaf0c4](https://github.com/Kehl-io/nestweaver/commit/aaaf0c4877d242226ce6fb9a9a5ea41cbc0d6b38))
* **schema:** key local/file:// repos on full path, not basename ([506fb85](https://github.com/Kehl-io/nestweaver/commit/506fb856874eeab97504481272861f18dc37cffe))
* **schema:** normalize repo URL before hashing repo_uid so URL forms reconcile ([dd2a108](https://github.com/Kehl-io/nestweaver/commit/dd2a108b73c822103fbcaf23ba3484bec8d7de13))
* **schema:** stabilize canonical symbol IDs across line shifts ([94ee67a](https://github.com/Kehl-io/nestweaver/commit/94ee67a5352a005f830a5e2742808a78fb9cadd2))
* **security:** add bearer token auth to MCP-over-HTTP endpoint ([55bf89b](https://github.com/Kehl-io/nestweaver/commit/55bf89b2a2b0059254fa5f52306cc5f08e1f88ba))
* **security:** add brain_memory_consolidate to gRPC mutating tools gate ([473989d](https://github.com/Kehl-io/nestweaver/commit/473989d8f779e9249f0dcd749146a7add0985609))
* **security:** constant-time token comparison in MCP HTTP handler ([d40163c](https://github.com/Kehl-io/nestweaver/commit/d40163c822ed40ab7ff39d8e4d9947981b91e898))
* **security:** constant-time token comparison via subtle crate + remove fragile unwrap ([a05c202](https://github.com/Kehl-io/nestweaver/commit/a05c202e2644c7d65f43588d6af6cf1c3b7b2181))
* **security:** guard_git_url rejects file:// and other non-remote schemes ([363dec7](https://github.com/Kehl-io/nestweaver/commit/363dec77fbd01d1536b1d149f6193a5bf980441b))
* **security:** harden auth, admin gates, MCP tool access, watch path validation ([02fc18d](https://github.com/Kehl-io/nestweaver/commit/02fc18d5d794809e213128f83cb37008ee144f40))
* **security:** isolate git from system/global config and credential helpers ([4e799c7](https://github.com/Kehl-io/nestweaver/commit/4e799c7835462c515eea65cbc87e3396f4dbd13d))
* **security:** require auth for /metrics on the network listener ([b17e4b5](https://github.com/Kehl-io/nestweaver/commit/b17e4b5bbe9c2879a77009e5ebc79a8e3328b930))
* **security:** separate git fetch refspec with -- to prevent flag injection ([15ac391](https://github.com/Kehl-io/nestweaver/commit/15ac3915fa37828d21b653fdb5d40a7d2eaf696e))
* **security:** single shared MUTATING_TOOLS const + non-loopback MCP auth assertion ([5edacf4](https://github.com/Kehl-io/nestweaver/commit/5edacf415a0cde10dae55f991788deaa51809e51))
* **security:** write upstream token file with 0600 permissions ([3ba69d5](https://github.com/Kehl-io/nestweaver/commit/3ba69d5226ca5417335a38b2070263bf62c757eb))
* **server:** close hybrid readiness gaps ([7a25fb7](https://github.com/Kehl-io/nestweaver/commit/7a25fb7378ecfa42b38c82b718c88c4c7e8ef38a))
* **server:** enforce auth, queue, response, and casing invariants at single chokepoints ([67a8dcf](https://github.com/Kehl-io/nestweaver/commit/67a8dcfe7987b61b4a913e187ca6e2c14458f4a5))
* **server:** flow trace provenance, workspace discovery, timeout cancellation, port overflow ([be7517b](https://github.com/Kehl-io/nestweaver/commit/be7517b152626f9b7b5ad0810705d41a3dc4090a))
* **server:** harden hybrid server readiness ([b127b20](https://github.com/Kehl-io/nestweaver/commit/b127b206b66ef8ab9bdfaa1815b890b978d60da0))
* **server:** read_symbols pins to indexed_sha; ship a consistent frontend bundle ([58b78c8](https://github.com/Kehl-io/nestweaver/commit/58b78c873c2fa467399cbecf99b5557e41956c07))
* **server:** stop add_repo corrupting configs + fail fast on malformed --config ([f267c60](https://github.com/Kehl-io/nestweaver/commit/f267c60031739743d81c9cdb916eaeed720c00aa))
* stable UDS hash, diff rename handling, SSRF CGNAT block ([0c9402c](https://github.com/Kehl-io/nestweaver/commit/0c9402c653382ffb8be8f8e6178ba90ae925d364))
* **store,mcp:** auto-recover stale WAL checkpoint (P1); brain_search limit:0 panic ([a5644d5](https://github.com/Kehl-io/nestweaver/commit/a5644d5242695b2dea4dace27ff37f7500377c8b))
* **store:** add canonical_id graph queries for cross-repo impact ([d15c7c0](https://github.com/Kehl-io/nestweaver/commit/d15c7c09c9e5aa5dcc0b0b883537de12d8bed8ad))
* **store:** callees_of follows IMPORTS edges for richer flow_trace ([0a1cc6f](https://github.com/Kehl-io/nestweaver/commit/0a1cc6f96626359ba3a957b44e29d2066b53d0e6))
* **store:** cancelled vector search returns Err, not empty Ok ([713f803](https://github.com/Kehl-io/nestweaver/commit/713f803f4e58342398664711c147526f51cd20c7))
* **store:** cap regex_search pattern length and compile size ([892e89f](https://github.com/Kehl-io/nestweaver/commit/892e89f4bbc9912b920ed35d69d27ef2235cbf80))
* **store:** don't recompile lbug's third_party libs when lbug builds from source ([b0914b4](https://github.com/Kehl-io/nestweaver/commit/b0914b45eeb69d2498168b236b3d0ed03717e51d))
* **store:** parameterize remaining Cypher queries in delete_vault_cascade ([a8426cf](https://github.com/Kehl-io/nestweaver/commit/a8426cfce58f9dab73a63f0fcc9b8eee89c1d2ca))
* **store:** reject dimension-mismatched embeddings to keep the sidecar valid ([e4c592a](https://github.com/Kehl-io/nestweaver/commit/e4c592a90f6436730246c7e3d314df612a093728))
* **store:** use MERGE for File nodes to prevent duplicate primary key on re-index ([9c2f52d](https://github.com/Kehl-io/nestweaver/commit/9c2f52d669ae589187e41595e1c292e8d34e435e))
* strip trailing slashes before .git in canonical_repo_id ([3b0d28a](https://github.com/Kehl-io/nestweaver/commit/3b0d28ad4dd1a83c5806d01d8b767e7ed1153343))
* support GitLab X-Gitlab-Token webhook authentication ([a87cccc](https://github.com/Kehl-io/nestweaver/commit/a87ccccfaacdac3acb30fb222965780b0488f50b))
* **test:** format_comment test uses correct ImpactReport JSON shape ([e1b3b8e](https://github.com/Kehl-io/nestweaver/commit/e1b3b8ef8ca4c0046f76250bbc46c85ce73ae810))
* **test:** line_shift test checks scoped symbols only, not top-level ([8514486](https://github.com/Kehl-io/nestweaver/commit/85144869e1d188d2d6db8f871484dbff2b667de6))
* **test:** update format_comment test to use correct command ([e2f68bb](https://github.com/Kehl-io/nestweaver/commit/e2f68bb45b0341d53f99170f1650562b5642f0a6))
* thread branch config through scheduler so polling respects per-repo branch ([fe4cdf7](https://github.com/Kehl-io/nestweaver/commit/fe4cdf7650f5f96eff32facb9116844ac33e1094))
* thread branch through job queue and worker so configured branches are indexed ([540cd52](https://github.com/Kehl-io/nestweaver/commit/540cd526557d5937009c22bbb968a3aa6cd386c1))
* track in-flight jobs so queue depth reflects running work ([f21e8fe](https://github.com/Kehl-io/nestweaver/commit/f21e8fe51e6d8c33f2ef9eb4b500c7020c82246c))
* use per-upstream configured timeout in server-preferred and fallback paths ([66306f9](https://github.com/Kehl-io/nestweaver/commit/66306f9c7a7092f4e25f35b8141c51e3be4ebd37))
* **vault:** atomic delete+insert reindex so readers never see an empty vault ([d7162c4](https://github.com/Kehl-io/nestweaver/commit/d7162c4264f23e7b8639462606fa0d5a9b0f4c9d))
* warn on ignored server flags, log bare-clone file skips, clean up dead code ([738621d](https://github.com/Kehl-io/nestweaver/commit/738621d3cb0ecacc38afea78fc1abe71a47867f0))
* **web,security:** drop permissive CORS from the loopback UI router ([0681558](https://github.com/Kehl-io/nestweaver/commit/068155814ba97d1c04556f1fbabe2f285a08cd93))
* **web,security:** stored XSS in exports, source panic, unbounded graph depth ([69e3757](https://github.com/Kehl-io/nestweaver/commit/69e37571d8d370e2daa583528e9128b346a59f4f))
* **web:** bound the device-flow endpoints and validate config-sourced repos ([a8a74af](https://github.com/Kehl-io/nestweaver/commit/a8a74af6f44fe8ea42db3624442fab58d59ca71a))
* **web:** harden repo URL SSRF validation ([a1fd53e](https://github.com/Kehl-io/nestweaver/commit/a1fd53ef13a71f127dfd1691d5adc541c6f2841b))
* webhook and worker use same jobs.sqlite path ([64b86ae](https://github.com/Kehl-io/nestweaver/commit/64b86ae816ff9e3ebcd208bef427b63d849ef67a))
* webhooks skip repos with poll=manual or not in config ([5b43328](https://github.com/Kehl-io/nestweaver/commit/5b433280b459dab700422da614db0c1d730c9d49))
* **web:** surface live gRPC/MCP connection counts to admin dashboard ([3b43bc9](https://github.com/Kehl-io/nestweaver/commit/3b43bc984dc9513e11c5a0dd96665fdd4a1dc584))
* wire HybridClient into MCP-over-HTTP query dispatch ([3ad1c6d](https://github.com/Kehl-io/nestweaver/commit/3ad1c6de7d52a982e454de28e7ff655289772a9d))
* wire scheduler command channel so /admin/api/reload updates live poll state ([6504ee4](https://github.com/Kehl-io/nestweaver/commit/6504ee46528a6f1a2cb0331aa7d5c78ac6ecc7f8))
* worker pool acquires daemon write_mutex before indexing ([2c26911](https://github.com/Kehl-io/nestweaver/commit/2c269118a3801412b2c335d32123a6642f6db146))
* worker skips cancelled jobs, queue UI fields, token env expansion, docs ([6b9ff66](https://github.com/Kehl-io/nestweaver/commit/6b9ff660406eac29e3c2fbb32d63750c1459eacf))
* **worker:** circuit-open rejections don't burn the retry budget ([3800eed](https://github.com/Kehl-io/nestweaver/commit/3800eed27a02623ec3e9ea968e6ac00ee08164d3))
* **worker:** drop ungated pre-delete; bulk_reindex_write owns atomic swap ([8f59338](https://github.com/Kehl-io/nestweaver/commit/8f593385e5214b341c51638590b84725511f3685))


### Performance Improvements

* **engine:** pool git cat-file --batch in GitBareReader ([c7aa72d](https://github.com/Kehl-io/nestweaver/commit/c7aa72d1cc724cc2c4b5a6144e3b47dcb0196b11))

## [2.1.1](https://github.com/Kehl-io/nestweaver/compare/v2.1.0...v2.1.1) (2026-06-25)


### Bug Fixes

* **daemon:** remove dual-Database pattern — use single store for reads and writes ([3fbc4f9](https://github.com/Kehl-io/nestweaver/commit/3fbc4f9c7f8e7657d94d4acd1bf12d8f0190841b))
* **daemon:** serialize write RPCs with tokio Mutex ([4320814](https://github.com/Kehl-io/nestweaver/commit/4320814b1fdc840641c867a905319ad2802dd395))
* **engine:** move SHA update to after bulk_index_write in full-index path ([7fe88e4](https://github.com/Kehl-io/nestweaver/commit/7fe88e4acfec26ca5bd27828ba95cacb5664fd0e))
* ensure frontend assets are embedded in release binaries ([2b5e371](https://github.com/Kehl-io/nestweaver/commit/2b5e371f4bbb342e929d703a397c7dfcc91cc81f))
* repo SHA stale reads — single store, write serialization, atomic SHA update ([1a110af](https://github.com/Kehl-io/nestweaver/commit/1a110af466f48cfde45026a22530137ba0e75e0d))
* **store:** wrap update_repo_sha DELETE+CREATE in explicit transaction ([735cc98](https://github.com/Kehl-io/nestweaver/commit/735cc9857bf00a993298536426b7bcdb4e97e637))

## [2.1.0](https://github.com/Kehl-io/nestweaver/compare/v2.0.1...v2.1.0) (2026-06-25)


### Features

* add competitive benchmark suite ([4953491](https://github.com/Kehl-io/nestweaver/commit/49534913825f10948a8d8d4ecd45d59d503b2476))
* **client:** graceful restart via Shutdown RPC ([c6f4b71](https://github.com/Kehl-io/nestweaver/commit/c6f4b712143e6dfd4120ec7c8e1d871b6d3ff349))
* **daemon:** graceful drain shutdown with configurable ceiling ([e51da65](https://github.com/Kehl-io/nestweaver/commit/e51da65184af0355cf290a9dac400c06305da3f5))


### Bug Fixes

* **benchmarks:** disable errexit in competitor functions to prevent silent crashes ([dbfa7d7](https://github.com/Kehl-io/nestweaver/commit/dbfa7d7ad499dc633b4be295d18d32d92d5db32b))
* **cli:** close sole-writer enforcement gaps ([b64da32](https://github.com/Kehl-io/nestweaver/commit/b64da32dae7de88daaed305fcc998a37de810a4d))
* remove leftover db_opened_at reference, fix clippy and fmt ([e7c55a1](https://github.com/Kehl-io/nestweaver/commit/e7c55a1b7fc44f871eeea958d7b167d35c0a724a))

## [2.0.1](https://github.com/Kehl-io/nestweaver/compare/v2.0.0...v2.0.1) (2026-06-24)


### Bug Fixes

* **daemon:** add refresh_db_opened_at to embed RPC ([c750f66](https://github.com/Kehl-io/nestweaver/commit/c750f66bbfa1bc0900c304b02f402f5d6ee58e57))
* **daemon:** change db_opened_at to AtomicU64 ([fd6f70d](https://github.com/Kehl-io/nestweaver/commit/fd6f70d007090bb9f12e13e68c1125492d706e04))
* **daemon:** refresh db_opened_at after write RPCs ([7f72dcf](https://github.com/Kehl-io/nestweaver/commit/7f72dcf756af9f5835ea747946104152b0c37e81))
* snapshot stamp.json bugs + materialize broken-pipe + release checksums ([dcd8ed2](https://github.com/Kehl-io/nestweaver/commit/dcd8ed2aefa86f724078558c283195be5200af75))
* **snapshot:** read embedding_model_id from [embedding] config ([0e88b1c](https://github.com/Kehl-io/nestweaver/commit/0e88b1c52a9d4cec92b14d57ae3e2ed3d117bb20))
* **snapshot:** use daemon-style instance_id for repo filtering ([9bd1123](https://github.com/Kehl-io/nestweaver/commit/9bd1123dec85338978cf60ca1eaa63347bc2b9a6))

## [2.0.0](https://github.com/Kehl-io/nestweaver/compare/v1.1.3...v2.0.0) (2026-06-23)


### ⚠ BREAKING CHANGES

* **app:** The macOS app bundle is now the recommended install method on Mac. The app provides a menubar status icon, Metal GPU acceleration for embeddings (~5x faster), automatic daemon lifecycle with crash recovery, daemon coexistence detection, and a managed web UI on port 9377. Favicon and app icon switched from dark to light variant (transparent background).

### Features

* **app:** add daemon coexistence, web UI lifecycle, and icon polish ([#98](https://github.com/Kehl-io/nestweaver/issues/98)) ([ffc95f1](https://github.com/Kehl-io/nestweaver/commit/ffc95f18a1446f4fc9b9d5ea89a8d11c2f3af561))
* **app:** native macOS app with menubar, Metal GPU, and managed daemon ([#100](https://github.com/Kehl-io/nestweaver/issues/100)) ([38cbbef](https://github.com/Kehl-io/nestweaver/commit/38cbbef666558262842846e3cd2cc76d2ca6f4e5))


### Bug Fixes

* **app:** use template image for menubar icon with transparent background ([7e30ce7](https://github.com/Kehl-io/nestweaver/commit/7e30ce7540a5088045d9c70525043494214bc990))

## [1.1.3](https://github.com/Kehl-io/nestweaver/compare/v1.1.2...v1.1.3) (2026-06-22)


### Bug Fixes

* **daemon:** detect stale daemon via DB mtime and auto-restart on connect ([a01badd](https://github.com/Kehl-io/nestweaver/commit/a01badd1ede54437df109ffe9b524d7cca31f235))
* **index:** resolve git HEAD SHA instead of hardcoding 'local' ([37a06dd](https://github.com/Kehl-io/nestweaver/commit/37a06dd65ded6bae4aafc4884b4355bfa4861dba))
* **mcp:** propagate store errors in brain_status instead of returning empty ([b698edb](https://github.com/Kehl-io/nestweaver/commit/b698edb5488e54f79e6309185f04f81b43c6fe76))

## [1.1.2](https://github.com/Kehl-io/nestweaver/compare/v1.1.1...v1.1.2) (2026-06-22)


### Performance Improvements

* indexing performance, daemon routing, and agent-friendly setup ([#94](https://github.com/Kehl-io/nestweaver/issues/94)) ([1f75479](https://github.com/Kehl-io/nestweaver/commit/1f7547904a66236969bd539fe9da52be5c269a4e))

## [1.1.1](https://github.com/Kehl-io/nestweaver/compare/v1.1.0...v1.1.1) (2026-06-21)


### Bug Fixes

* normalize repo URLs and update docs for v1.1 ([#91](https://github.com/Kehl-io/nestweaver/issues/91)) ([4e68c38](https://github.com/Kehl-io/nestweaver/commit/4e68c382496156c71ef77cf30055d31d3025b8d0))

## [1.1.0](https://github.com/Kehl-io/nestweaver/compare/v1.0.1...v1.1.0) (2026-06-20)


### Features

* update dependencies, launchd daemon, and macOS app bundle ([#88](https://github.com/Kehl-io/nestweaver/issues/88)) ([f6c299b](https://github.com/Kehl-io/nestweaver/commit/f6c299b7aec291668af2eb75204c1a3ede90631f))

## [1.0.1](https://github.com/Kehl-io/nestweaver/compare/v1.0.0...v1.0.1) (2026-06-20)


### Bug Fixes

* **embed:** use rustls instead of native-tls to fix cross-compilation ([1092704](https://github.com/Kehl-io/nestweaver/commit/1092704b0f0ef26b133a23f170236c673247f7fc))

## [1.0.0](https://github.com/Kehl-io/nestweaver/compare/v0.28.0...v1.0.0) (2026-06-20)


### ⚠ BREAKING CHANGES

* embedding seed layer — local model semantic search with Metal acceleration ([#82](https://github.com/Kehl-io/nestweaver/issues/82))

### Features

* embedding seed layer — local model semantic search with Metal acceleration ([#82](https://github.com/Kehl-io/nestweaver/issues/82)) ([eceb68d](https://github.com/Kehl-io/nestweaver/commit/eceb68da3f685d4e1d71a8e900397506a073beab))

## [0.28.0](https://github.com/Kehl-io/nestweaver/compare/v0.27.0...v0.28.0) (2026-06-18)


### Features

* **daemon:** eliminate all stop_daemon_if_running calls ([ec6d2c2](https://github.com/Kehl-io/nestweaver/commit/ec6d2c27ff5e6d50e25099f45aacb4528bb9fa04))
* enrich brain_guide/admin instructions with tool-routing table, add staleness warnings and token hints ([f5db6f7](https://github.com/Kehl-io/nestweaver/commit/f5db6f7d6e4590fa9df9869c26c98c5fd6c8d026))


### Bug Fixes

* bump gRPC message size limit from 64MB to 256MB (fixes export cypher) ([6306a48](https://github.com/Kehl-io/nestweaver/commit/6306a48a96224cf2398cbbdb090d7b81a3010d5d))
* **ci:** set NESTWEAVER_NO_DAEMON=1 for E2E tests ([2cb77a4](https://github.com/Kehl-io/nestweaver/commit/2cb77a497ca005864e1881232c7fa6aa2c011ee1))
* **cli:** add daemon RPCs for list-repos/services/projects/search/symbol ([55f2b50](https://github.com/Kehl-io/nestweaver/commit/55f2b507f966ac435aff73a7f9d7e42c6c7761a0))
* **cli:** graceful daemon fallback for ui/watch, fix collapsible-if clippy warnings ([9790a5e](https://github.com/Kehl-io/nestweaver/commit/9790a5eb62336717021e1276eaef3692c3757e2e))
* **cli:** guard --no-daemon for testing, route brain-remove/snapshot through daemon ([6450281](https://github.com/Kehl-io/nestweaver/commit/645028128aa4267ac0821462d3c81778a9684791))
* **cli:** guard --no-daemon in MCP server command consistently ([32f8472](https://github.com/Kehl-io/nestweaver/commit/32f8472fd80ee719eaafdcfc9fb87777aa150c0a))
* **cli:** route 10 read commands through daemon, improve lock error message ([5486618](https://github.com/Kehl-io/nestweaver/commit/5486618d838838be03fc0babd4bbcebfa34952de)), closes [#63](https://github.com/Kehl-io/nestweaver/issues/63)
* **cli:** route all 5 json-gated commands through daemon unconditionally ([8cb5152](https://github.com/Kehl-io/nestweaver/commit/8cb5152609cd0d907545031f9c8862814190ae86))
* **cli:** route context/cross-repo-refs/generate-guide/cluster through daemon ([7f8377a](https://github.com/Kehl-io/nestweaver/commit/7f8377af3c55811a1fb047406437f9c99e8dfede))
* **cli:** route export and ui commands through daemon stop/restart ([9063194](https://github.com/Kehl-io/nestweaver/commit/9063194cda6f38e65c96ad9f689edefd48e6b0bf))
* **cli:** route remove-repo/remove-project resolution through daemon RPCs ([800f549](https://github.com/Kehl-io/nestweaver/commit/800f549be3cffcd5434de2fa5e371c5559fcdc0e))
* **cli:** route repo-map/suggest-links/detect-implicit-projects/pr-impact through daemon ([8a57a4c](https://github.com/Kehl-io/nestweaver/commit/8a57a4c84f0cf29e0e9f99777e437794401ccafd))
* **cli:** route watch/export/ui through daemon (zero bypasses remaining) ([4bda18b](https://github.com/Kehl-io/nestweaver/commit/4bda18bc0ca3da9afaab93461cbe51a83e50d9a5))
* route CLI read commands through daemon (fixes [#63](https://github.com/Kehl-io/nestweaver/issues/63)) ([d71c53f](https://github.com/Kehl-io/nestweaver/commit/d71c53f7abeec61e743c342ee0b69530afc0bf72))
* **web:** commit AppState Arc&lt;TantivyIndex&gt; refactor (fixes CI build) ([6274f31](https://github.com/Kehl-io/nestweaver/commit/6274f31ef70653037de4e19d342823b9014ed888))

## [0.27.0](https://github.com/Kehl-io/nestweaver/compare/v0.26.3...v0.27.0) (2026-06-17)


### Features

* add remove-repo CLI command and daemon RPC ([f9f0bac](https://github.com/Kehl-io/nestweaver/commit/f9f0bac5b1771f3438fa85df3fa5e78eac519e43))
* **cli:** add remove-project and prune-stale commands ([cc7682a](https://github.com/Kehl-io/nestweaver/commit/cc7682abaca500bb74e20c88bdf9981352fa27eb))
* **cli:** add remove-repo command ([f0ad081](https://github.com/Kehl-io/nestweaver/commit/f0ad081aeaa6c91f1a05b8c824347ca96d35e19c))
* **client:** add remove_project and prune_stale methods ([0555361](https://github.com/Kehl-io/nestweaver/commit/05553616a6155879b585e4141da7902ad1ff61de))
* **client:** add remove_repo method ([1e1d8db](https://github.com/Kehl-io/nestweaver/commit/1e1d8dba04d24fbe54756764a8a856d5e29ad368))
* **daemon:** implement RemoveProject and PruneStale handlers ([7723612](https://github.com/Kehl-io/nestweaver/commit/772361257d648cdd7e9de0e757aa3017022761d4))
* **daemon:** implement RemoveRepo RPC handler ([29c3fdc](https://github.com/Kehl-io/nestweaver/commit/29c3fdcfd81b53cfcd7a636d31ae97c2e3cd0c45))
* **mcp:** add brain_remove_source and prune_stale tools ([f46ca49](https://github.com/Kehl-io/nestweaver/commit/f46ca49e6b2797da22913392a80d3662abfb249e))
* **proto:** add RemoveProject and PruneStale RPCs ([71a4126](https://github.com/Kehl-io/nestweaver/commit/71a412659a8bfc8555db342bd07164580608a3ce))
* **proto:** add RemoveRepo RPC message and service method ([5f72262](https://github.com/Kehl-io/nestweaver/commit/5f72262c1d0ad213f3e3bf054d91192ea1a7d0cd))


### Bug Fixes

* clippy/fmt fixes + docs for remove-project, prune-stale, brain_remove_source ([020254b](https://github.com/Kehl-io/nestweaver/commit/020254b0a7235aa473eb0c38489adaa62a1c7164))

## [0.26.3](https://github.com/Kehl-io/nestweaver/compare/v0.26.2...v0.26.3) (2026-06-17)


### Bug Fixes

* **mcp:** use stable state_dir for daemon socket path, not $TMPDIR ([6813314](https://github.com/Kehl-io/nestweaver/commit/6813314fa8f7eef6f722754eba8a5ae1f72b5032))

## [0.26.2](https://github.com/Kehl-io/nestweaver/compare/v0.26.1...v0.26.2) (2026-06-17)


### Bug Fixes

* **daemon:** derive socket path from stable per-user dir, not $TMPDIR ([#74](https://github.com/Kehl-io/nestweaver/issues/74)) ([2febd6e](https://github.com/Kehl-io/nestweaver/commit/2febd6ee1095b4c04f127d4aaa944cb6b2cf8409))

## [0.26.1](https://github.com/Kehl-io/nestweaver/compare/v0.26.0...v0.26.1) (2026-06-17)


### Bug Fixes

* **cli:** add --limit to broken-links, orphans, topic-clusters, tag-graph; surface staleness_commits_behind ([6971396](https://github.com/Kehl-io/nestweaver/commit/6971396a31fac3e8e81df16e9f5821173ee5c338))

## [0.26.0](https://github.com/Kehl-io/nestweaver/compare/v0.25.1...v0.26.0) (2026-06-16)


### Features

* **cli:** wire [limits].default_result_limit to CLI search and context commands ([d804176](https://github.com/Kehl-io/nestweaver/commit/d804176a9611fbdeae9610d8da0006a616f510a9))
* **config:** wire [limits].default_result_limit to runtime tool dispatch ([814c4bd](https://github.com/Kehl-io/nestweaver/commit/814c4bdd9016a9939bda0990bb01039e9eafe1b2))
* wire [limits].default_result_limit to runtime dispatch ([40a5c80](https://github.com/Kehl-io/nestweaver/commit/40a5c80ba1f3cc6c1a42dd568605bb133e456b75))


### Bug Fixes

* **mcp:** log instance config discovery, add automated tests for wired limits ([37e49da](https://github.com/Kehl-io/nestweaver/commit/37e49da5b6fc7947df73aa1c67f4351ea2d53c77))

## [0.25.1](https://github.com/Kehl-io/nestweaver/compare/v0.25.0...v0.25.1) (2026-06-16)


### Bug Fixes

* address code review findings for production readiness ([4ac2627](https://github.com/Kehl-io/nestweaver/commit/4ac262714641557675bc80e24802bbcb698ffd86))
* **daemon:** serialize env-mutating lifecycle tests to prevent flaky failures ([ed3eed3](https://github.com/Kehl-io/nestweaver/commit/ed3eed3e8e2b2964b502fa6004dc693f1b1025d4))
* **engine:** correct contract_drift boundary check, use store lookup for tag titles ([d1f034d](https://github.com/Kehl-io/nestweaver/commit/d1f034d28fb1d253706558d0f15ef07be9a9d9c5))
* **engine:** prevent double-concatenation of Spring/NestJS route prefixes in contract_drift ([c8110c8](https://github.com/Kehl-io/nestweaver/commit/c8110c8d873dc409113223819c7437ec6ddd4e5f))
* **engine:** resolve tag titles in brain_context instead of showing raw UIDs ([ac4c3a6](https://github.com/Kehl-io/nestweaver/commit/ac4c3a6cbd1702cadad08cdaed3a18fe88e40364))
* **mcp:** brain_search concise mode, stale_check commits behind, pagination limits ([b6db270](https://github.com/Kehl-io/nestweaver/commit/b6db270d50b7b86882eea90e4dd1b1ddba74d68f))
* **mcp:** centralize limit default, fix inner-class flow_trace in tools ([27b53ff](https://github.com/Kehl-io/nestweaver/commit/27b53ff192d7acb0cac6fd545daf8f71f138c3c8))
* **mcp:** collapse nested if-let blocks to satisfy clippy collapsible_if ([6cbcb75](https://github.com/Kehl-io/nestweaver/commit/6cbcb75476eaf377a87c66a847745faf6f5fa982))
* **mcp:** compute staleness_commits_behind in stale_check, add limit to broken_links and orphan_documents ([5bab151](https://github.com/Kehl-io/nestweaver/commit/5bab15128d201a9dde68acf7a32b130280e57ffb))
* **mcp:** fix flow_trace class expansion, add pagination to 8 tools, slug-tolerant note_get ([d796686](https://github.com/Kehl-io/nestweaver/commit/d79668623fefbc8326042aa60df231d5f2cb7938))
* **mcp:** respect concise mode in daemon search proxy, add note location, fix tag title fallback ([98ce6cc](https://github.com/Kehl-io/nestweaver/commit/98ce6cc5165f74afa0a1b75fc1808524be8a71db))
* **mcp:** slug-tolerant backlinks lookup, hub_nodes clustering hint, regex_search truncated clarity ([9b57f66](https://github.com/Kehl-io/nestweaver/commit/9b57f6642604b74ce8b7c12ded908c2b1ce0ddd8))
* **proto:** mark semantically-optional proto3 fields as optional ([e2b59a9](https://github.com/Kehl-io/nestweaver/commit/e2b59a9aa71116492f417b7cc1851d7c33384c6d))
* **store:** add members_of() query and fix inner-class flow_trace scoping ([f1d0f5c](https://github.com/Kehl-io/nestweaver/commit/f1d0f5c812f4ee647b6fb0d3f3cdae7dafed1a3a))


### Performance Improvements

* **store:** add lookup_tag() for O(1) tag resolution, replace list_tags() scans ([1b9f15b](https://github.com/Kehl-io/nestweaver/commit/1b9f15b0bffee59ee25cc820875a8a011c962fe0))

## [0.25.0](https://github.com/Kehl-io/nestweaver/compare/v0.24.0...v0.25.0) (2026-06-16)


### Features

* **client:** add materialize_projects, remove_vault, merge_instance, purge_instance methods ([952cd35](https://github.com/Kehl-io/nestweaver/commit/952cd35cd50546b43ee3f1df8c3b05946df72dfb))
* **daemon:** implement MaterializeProjects, RemoveVault, MergeInstance, PurgeInstance handlers ([3d17b1b](https://github.com/Kehl-io/nestweaver/commit/3d17b1b6b4ff5267e16ee3139e37eceff7293914))
* **proto:** add MaterializeProjects, RemoveVault, MergeInstance, PurgeInstance RPCs ([9c9e10d](https://github.com/Kehl-io/nestweaver/commit/9c9e10de2bac7b39f13a49a56a21298166f3cabe))
* route all database writes through daemon RPC ([ed2396d](https://github.com/Kehl-io/nestweaver/commit/ed2396d6ee54caa2013f8d698c095834fedccfad))


### Bug Fixes

* **cli:** keep direct-write fallback for index/brain-add when NESTWEAVER_NO_DAEMON=1 ([aa0ae50](https://github.com/Kehl-io/nestweaver/commit/aa0ae5084ffe3ace0aede3c6a74ea6f52606fc8c))
* **daemon:** decrement active_connections on early return in materialize_projects, restore dist ([575eae8](https://github.com/Kehl-io/nestweaver/commit/575eae888ff71264793e19b7fed45657b00e79ff))
* **daemon:** wrap unary handlers in spawn_blocking, add active_connections tracking, include discarded notes count ([6cf7298](https://github.com/Kehl-io/nestweaver/commit/6cf72981775fa628192344ac32653e492e1d9096))
* **ui:** open store read-write for watch mode, read-only for default UI ([5fc082d](https://github.com/Kehl-io/nestweaver/commit/5fc082d5a2412942ca18cc5da573d591fc445135))

## [0.24.0](https://github.com/Kehl-io/nestweaver/compare/v0.23.0...v0.24.0) (2026-06-16)


### Features

* **graph:** add node preview card component ([a6ea76f](https://github.com/Kehl-io/nestweaver/commit/a6ea76f61084dfbb25b0f2865d90d368bed86939))
* **graph:** add preview card state to store ([c67e851](https://github.com/Kehl-io/nestweaver/commit/c67e85144e557056fd2ecb733c13901c44392338))
* **graph:** add useNodePreview hook with LRU cache ([66b378e](https://github.com/Kehl-io/nestweaver/commit/66b378e5aac41559fe5a4043e8aa057041413ed3))
* **graph:** Obsidian-style visual reskin + click-to-preview UX ([e33eaf5](https://github.com/Kehl-io/nestweaver/commit/e33eaf5a2de5b370e36a62dafe0d27aa1f27c4f0))
* **graph:** populate context menu with grouped power actions ([5ff9e7a](https://github.com/Kehl-io/nestweaver/commit/5ff9e7a1295754742dfc79bcfc0eccf545392a5f))
* **graph:** wire click-to-preview and escape dismiss ([cd34cea](https://github.com/Kehl-io/nestweaver/commit/cd34cea1968b580c8bc70d19de0aeb4359c33f37))


### Bug Fixes

* **e2e:** don't toggle settings between view switches — flyout stays open ([3ac9efb](https://github.com/Kehl-io/nestweaver/commit/3ac9efb0e7fd77d0aaf6f5f55c95efefb761e6f2))
* **e2e:** fix settings flyout interactions — close after toggle, remove stale Export/Filter button refs ([0eef514](https://github.com/Kehl-io/nestweaver/commit/0eef5141f06f3550a398e376b1bb1ab3e191d21c))
* **e2e:** force-click view buttons in settings flyout to bypass visibility check ([966e3f9](https://github.com/Kehl-io/nestweaver/commit/966e3f95eae9eacbe232cc8281af2e5815bf182c))
* **e2e:** wait for settings flyout visibility before clicking view buttons ([7946460](https://github.com/Kehl-io/nestweaver/commit/7946460b790b26725c47dbd1847399ea66efd3ae))
* **graph:** render ExportMenu inline inside settings flyout to prevent overlay ([50f3ce5](https://github.com/Kehl-io/nestweaver/commit/50f3ce5c701c35e1d498dd63aa5e1420fc96d344))
* **graph:** review fixes — open-source-file path, context menu dismiss, button types ([c39effe](https://github.com/Kehl-io/nestweaver/commit/c39effe6b225d51a48449b06514c24bef9715a65))
* **graph:** show fallback node info when API detail unavailable ([4f08f9f](https://github.com/Kehl-io/nestweaver/commit/4f08f9fae1267e9c9ccb05af0d264789d05d0fc5))
* **graph:** wire right-click context menu via store, fix Escape handler conflict ([0d57c38](https://github.com/Kehl-io/nestweaver/commit/0d57c38bb2126bc8bae0632a7d8f72303975960f))
* reduce baseScale to 0.45 to compensate for larger hard-edge circle ([2328926](https://github.com/Kehl-io/nestweaver/commit/23289260997203583b37b07aeed320683a971578))
* restore base scale factor (0.62) for node sizing ([2bcf49c](https://github.com/Kehl-io/nestweaver/commit/2bcf49c2d8710c63f7e62d4a4b88b571ffc7b246))


### Performance Improvements

* remove bloom post-processing, update background to Catppuccin base ([d5a8525](https://github.com/Kehl-io/nestweaver/commit/d5a8525876f9f32db4062343c1a92560393d825c))

## [0.23.0](https://github.com/Kehl-io/nestweaver/compare/v0.22.0...v0.23.0) (2026-06-13)


### Features

* **cli:** accept --track-interactions on daemon start with redirect message ([7e99589](https://github.com/Kehl-io/nestweaver/commit/7e995892247c12b48afd11bd230804d6d35401ce))
* **cli:** add daemon routing to 10 high-frequency CLI commands ([edc58e5](https://github.com/Kehl-io/nestweaver/commit/edc58e55065f2bbc888aea5551bb04fcb3e806e9))
* **daemon:** extend try_daemon_json_rpc with 19 additional RPC method routes ([3c32110](https://github.com/Kehl-io/nestweaver/commit/3c32110c346d15cec1c7ec7af17461ad24844a73))
* **interactions:** lower flush threshold to 5 and add time-based auto-flush ([31a0bd7](https://github.com/Kehl-io/nestweaver/commit/31a0bd7b1c6fd5e2e838958e87ff734c02e4ea67))
* **mcp:** expand interaction tracking to cover more tools ([908ea8e](https://github.com/Kehl-io/nestweaver/commit/908ea8e4e9cfd505c7f7349f147395b2cdd5ac54))
* **project:** wire tags, parent, and features from ProjectConfig ([c3e059c](https://github.com/Kehl-io/nestweaver/commit/c3e059c584d8616f29f0b556df290041a69bbf80))
* **proto:** extend BrainContextRequest for daemon parity ([6578e58](https://github.com/Kehl-io/nestweaver/commit/6578e585c51ac020a67aab5850c840db00aed178))
* **schema:** add ALL_SYMBOL_EDGE_TYPES constant and from_rel_table_name lookup ([57d0cc3](https://github.com/Kehl-io/nestweaver/commit/57d0cc332d90cc8ddf97df38b25bae59ff02cf12))


### Bug Fixes

* **cli:** rename UnlinkedVault to DiscardedVault, clarify merge output ([970bf13](https://github.com/Kehl-io/nestweaver/commit/970bf1316d46fd08aa209ff99cb0989abb7e577b))
* **store:** preserve SECTION_TAGGED_WITH edges during vault reparent ([859b245](https://github.com/Kehl-io/nestweaver/commit/859b24524c678611828fcd1365b906108f2e5008))
* **store:** prevent data loss in merge_instance_ids via reparent_vault ([0fb6531](https://github.com/Kehl-io/nestweaver/commit/0fb65314261edfe9e379c28af9b08e0afe5e8993))
* **v0.22.0:** instance merge dataloss, interaction tracking, daemon parity, edge-type centralization ([6738965](https://github.com/Kehl-io/nestweaver/commit/67389652e22acb25e4f3d2fdd665f5e7bcbb0e97))

## [0.22.0](https://github.com/Kehl-io/nestweaver/compare/v0.21.0...v0.22.0) (2026-06-13)


### Features

* **brain:** wave-3 — diagnostics polish + brain context filters ([c2caeb6](https://github.com/Kehl-io/nestweaver/commit/c2caeb6137f92dff05c905f05131effd4c3cb9de))
* **instance-remove:** add --purge-graph to cascade-delete instance data ([269635f](https://github.com/Kehl-io/nestweaver/commit/269635f8b535eca630deb1e013a766aafc3bbea3))
* **proto:** forward since/recency_weight through ProjectContextRequest ([979ef1e](https://github.com/Kehl-io/nestweaver/commit/979ef1eca5ebac329958a9592875b255c5196d25))
* **seed-resolution:** graduated path-deboost + kind-priority for symbol lookup ([bbfcb22](https://github.com/Kehl-io/nestweaver/commit/bbfcb226e871409ab434f6efc1e3319f267ee36f))


### Bug Fixes

* **brain-remove:** match stored vault paths regardless of canonical form ([f813959](https://github.com/Kehl-io/nestweaver/commit/f8139590cf6570f58f327d4c89fa4e4daaf9d24e))
* **brain-status:** expose instance_id per row + forward collision warnings through daemon ([0a94cbd](https://github.com/Kehl-io/nestweaver/commit/0a94cbd3b9463e524f3d8cfb4d1c40e98caab293))
* **brain:** close four v0.21.0 regressions surfaced by live-DB audit ([1629156](https://github.com/Kehl-io/nestweaver/commit/16291562ec9f9a0cfb4450e909f7969e01ed435d))
* **engine,cli:** three minor gaps from v0.21.0 adoption validation ([85f44e1](https://github.com/Kehl-io/nestweaver/commit/85f44e124a3e8906b0df065d436129bc8af920bb))
* **engine:** RepoConfig.name resolves repo aliases for projects and features ([dee57d9](https://github.com/Kehl-io/nestweaver/commit/dee57d9cfc9f2834340651d5309da26a8eeb71fc))
* **mcp:** route brain_status through JSON pass-through RPC ([889fa06](https://github.com/Kehl-io/nestweaver/commit/889fa06a17ecc432ee5b8b5b5739328d3d771bb2))
* **project-context:** surface member symbols, not just notes ([cd753e7](https://github.com/Kehl-io/nestweaver/commit/cd753e7bf25112cfabf59571386ecb8b1ebf6188))
* **purge-instance:** sweep orphan symbol/file/note rows by UID prefix ([c8c9cdb](https://github.com/Kehl-io/nestweaver/commit/c8c9cdb31ee6c96557bdb92eea3ccfd1c93a0e09))
* **v0.21.0:** regression fixes, adoption validation, and performance ([326845e](https://github.com/Kehl-io/nestweaver/commit/326845e16e3b08873402dcb4cbb559a7040ef413))


### Performance Improvements

* **cross-domain:** batch edge commits in single transactions ([1597555](https://github.com/Kehl-io/nestweaver/commit/15975552fcdb1e631233b324c960c2686c938b63))
* **engine,cli,mcp:** dedup Heading/Section pairs + daemon path for project-context ([bf95636](https://github.com/Kehl-io/nestweaver/commit/bf956360fce2232f0387bf102671aaa9a7821641))
* **store:** single-query orphan sweep and allocation-free kind_rank ([c35ec60](https://github.com/Kehl-io/nestweaver/commit/c35ec6052358346bd6004f3c9f337ef971d589ce))

## [0.21.0](https://github.com/Kehl-io/nestweaver/compare/v0.20.0...v0.21.0) (2026-06-10)


### Features

* **cli:** add --token-budget to nestweaver context ([91d84b6](https://github.com/Kehl-io/nestweaver/commit/91d84b61aa4099533ba7c116a062d6603996a8eb))
* improve graph UI readiness ([384a0c2](https://github.com/Kehl-io/nestweaver/commit/384a0c2316faf4e362b9106af54377822b96566a))
* **store:** config-driven test path deboost patterns ([7bdb2eb](https://github.com/Kehl-io/nestweaver/commit/7bdb2eb1543f8703b301822463c5ef6c5512c002))
* **web:** add contextual graph actions ([90c5e8d](https://github.com/Kehl-io/nestweaver/commit/90c5e8df54cb675d569188f676ed825425f37ea9))
* **web:** add dense graph views ([46ec6f9](https://github.com/Kehl-io/nestweaver/commit/46ec6f96408eaed56be6fe3969d9de6723a1f6b5))
* **web:** add overview API ([9d0814f](https://github.com/Kehl-io/nestweaver/commit/9d0814fc181f1f3d24d972b3d292976af1ed154e))
* **web:** add overview frontend types ([450d1ab](https://github.com/Kehl-io/nestweaver/commit/450d1aba3e7f12cb105cffee6c857c57aeff0999))
* **web:** add overview guidance surfaces ([06ac75b](https://github.com/Kehl-io/nestweaver/commit/06ac75bba8fb3c047d407eae9d874c5846a65dd6))
* **web:** bring graph nodes to life ([88f6e7f](https://github.com/Kehl-io/nestweaver/commit/88f6e7ffa78f2fe46effd54a16765c378fdbb729))
* **web:** group graph controls ([71b6fa2](https://github.com/Kehl-io/nestweaver/commit/71b6fa286a4bf8b2c3fae55f6d9ab33a70e3864b))
* **web:** load overview graph by default ([b9cbec1](https://github.com/Kehl-io/nestweaver/commit/b9cbec19bf1a85b7bf5e36c0a75acd36784505e9))


### Bug Fixes

* **brain:** remove ghost vault rows by path match, not just computed UID ([b5c162b](https://github.com/Kehl-io/nestweaver/commit/b5c162b9d441d7fbd27af97e4d3b15323b643c80))
* **cli:** resolve clippy warnings in daemon routing guards ([7c393e7](https://github.com/Kehl-io/nestweaver/commit/7c393e7324cae30fc694a7cf5f567e1eec2a6f44))
* **cli:** route brain context and 5 docgraph commands through daemon ([a56137f](https://github.com/Kehl-io/nestweaver/commit/a56137f476344c1b8a54ece5c250444ac58ea160))
* **cli:** route impact, regex-search, hubs, stale-check, status through daemon ([5378550](https://github.com/Kehl-io/nestweaver/commit/5378550b37cbec202174715ec1bbe1636e0e59c8))
* **daemon:** route `brain reindex-search` through daemon RPC ([ce70e67](https://github.com/Kehl-io/nestweaver/commit/ce70e678c13e475493743631ce182d669b577d16))
* **proto:** add instance_id to IndexVaultRequest, thread through daemon and MCP ([5b6855e](https://github.com/Kehl-io/nestweaver/commit/5b6855ed781d0ab6002b70fa8df68c06f20ffa02))
* resolve 6 reported bugs — lock warning, intent, interactions, merge, seed ranking, limit ([cdb97b2](https://github.com/Kehl-io/nestweaver/commit/cdb97b21f340d0ae2c8a73dd83bcfef17eaedf27))
* restore lock-error semantics in open_store, cascade-delete vault notes during merge ([2335fc2](https://github.com/Kehl-io/nestweaver/commit/2335fc25a9aded6c1d53eda435112cd77b5b05db))
* **store:** prefer populated vault on collision merge, warn about unlinked notes ([5d40d2d](https://github.com/Kehl-io/nestweaver/commit/5d40d2df592dcdf478aec5f2b98f98d7f3ed9351))
* **store:** safe vault UID rewrite during instance merge, add --limit docs ([5efa26b](https://github.com/Kehl-io/nestweaver/commit/5efa26b68eb512190e6b7adbcd5d798cb3a3b128))
* **web:** address review findings — brand colors, a11y, dedup, dead code ([025d003](https://github.com/Kehl-io/nestweaver/commit/025d003d0610f5e174247225ed835838e181f780))
* **web:** allow search dropdown to escape header bounds ([24e40a6](https://github.com/Kehl-io/nestweaver/commit/24e40a6004125e9d184031f2f9142f9065743bff))
* **web:** balance overview landmarks ([fbea9d6](https://github.com/Kehl-io/nestweaver/commit/fbea9d6760d14371e6c20585c2916f9d66960c2f))
* **web:** gate overview actions by supported targets ([f6e9aa8](https://github.com/Kehl-io/nestweaver/commit/f6e9aa8ac761e34e93983f0761f41104d630f48e))
* **web:** guard overview graph updates ([3ead808](https://github.com/Kehl-io/nestweaver/commit/3ead808dd4bcb81a71d01f570d1eea7f31ee4ece))
* **web:** make overview entry points actionable ([80694f6](https://github.com/Kehl-io/nestweaver/commit/80694f6b08ad80308e4c3373273d90eb3cd716f5))
* **web:** migrate persisted graph mode ([03782ac](https://github.com/Kehl-io/nestweaver/commit/03782ac38bdf5ea3abd5aaa9cabb509ec365a323))
* **web:** polish guided overview verification ([88887cf](https://github.com/Kehl-io/nestweaver/commit/88887cffb19ffa9900dddf910426888026a1f543))
* **web:** preserve overview landmark labels ([641a732](https://github.com/Kehl-io/nestweaver/commit/641a73237dd8e36aa20c74508155920baed267ef))
* **web:** preserve repo git suffix in overview ([3e2cd7f](https://github.com/Kehl-io/nestweaver/commit/3e2cd7fe4c16e942bc0b7529a653a1f9aaf23447))
* **web:** refine guided overview browser pass ([35f3e6a](https://github.com/Kehl-io/nestweaver/commit/35f3e6ab250a653edea4fd847e6b27934ef3bd73))
* **web:** reset graph mode on page load ([8ead92b](https://github.com/Kehl-io/nestweaver/commit/8ead92b158f2a95282f6f33fd288016a548e1fad))
* **web:** scope e2e search click to dropdown, not graph label ([9ab17e4](https://github.com/Kehl-io/nestweaver/commit/9ab17e48e2cd5c9a814bdaad60ba763c911e6de5))
* **web:** sharpen graph nodes and labels ([106a6ef](https://github.com/Kehl-io/nestweaver/commit/106a6ef18e04828b7917100ed580c99402db1540))
* **web:** simplify graph nodes to led dots ([56bd04e](https://github.com/Kehl-io/nestweaver/commit/56bd04e7fba864d358c5f0cf212821d14bf40fc5))
* **web:** soften graph node borders ([6ab3b00](https://github.com/Kehl-io/nestweaver/commit/6ab3b00e7848ba598e862ea8f4239aa1422d1d19))

## [0.20.0](https://github.com/Kehl-io/nestweaver/compare/v0.19.0...v0.20.0) (2026-06-08)


### Features

* **brain:** support cross-vault wikilinks with vault:note prefix ([5e28d75](https://github.com/Kehl-io/nestweaver/commit/5e28d758dcf820ea6b5c772ac6daf3e22e7c0946))
* **guide:** add CLAUDE.md generation format ([3dde889](https://github.com/Kehl-io/nestweaver/commit/3dde889b154a5c0570f157c941373e4304f4e697))
* markdown knowledge graph enhancements — CLAUDE.md gen, AgentConfig, canvas/dataview/mermaid parsers ([857cbbb](https://github.com/Kehl-io/nestweaver/commit/857cbbb1fa4147b019331a73d22b5d391fdc2d1f))
* **parser:** add Dataview DQL query parser ([5408a9f](https://github.com/Kehl-io/nestweaver/commit/5408a9ff28cfdfbdf0326162256e2f7075c5b126))
* **parser:** add Mermaid flowchart/graph diagram parser ([4aef510](https://github.com/Kehl-io/nestweaver/commit/4aef51056c4a2ef5a44765bf77fc53b25d544274))
* **parser:** add Obsidian canvas file parser ([e2918c9](https://github.com/Kehl-io/nestweaver/commit/e2918c91b86e068c2c6afe6f00b528172884eae7))
* **parser:** extract checkboxes and ADR sections from markdown ([2ff7e0b](https://github.com/Kehl-io/nestweaver/commit/2ff7e0bbb6375f71544ef587684934008dac53af))
* **schema:** add NoteKind::AgentConfig for agentic instruction files ([06e2780](https://github.com/Kehl-io/nestweaver/commit/06e27805cf1690e2170bcf446f1db07acc75291e))
* **setup:** add PreToolUse hook to intercept grep/find, fix token savings claims to validated 10x ([e3bd6dc](https://github.com/Kehl-io/nestweaver/commit/e3bd6dc1a45ebdf4fabb52e1f7a0d5057950b05d))
* **setup:** install Claude Code hooks, add token-savings messaging to skills and cursor rules ([fdd4867](https://github.com/Kehl-io/nestweaver/commit/fdd48673e2f89142de989f9b555ebf1e0e294619))


### Bug Fixes

* address code review findings — AgentConfig round-trip, drive letter guard, leaked configs, dead code, dataview tag regex ([dc27560](https://github.com/Kehl-io/nestweaver/commit/dc275608f007157c2e261d2d1680afd6a6c5f2bb))
* **cli:** stop daemon before direct-mode index to prevent lock contention ([3f65f63](https://github.com/Kehl-io/nestweaver/commit/3f65f63e811e089e1cd5c0a6d075e4983bd1734d))
* collapse nested if-let per clippy ([6760593](https://github.com/Kehl-io/nestweaver/commit/67605938fc57150ff81168e1d7ddb9d137861f11))
* **mcp:** log cache serialization failures instead of silently skipping ([acf771f](https://github.com/Kehl-io/nestweaver/commit/acf771f1712e0806399e535ec3d7cef040b437ad))
* rustfmt formatting for new parser modules ([19b4177](https://github.com/Kehl-io/nestweaver/commit/19b4177dd85bedde21c548bf2f2a6c26ee0eb1ba))
* **store:** address review findings — transaction safety, ordering, cache version ([9fb2ce4](https://github.com/Kehl-io/nestweaver/commit/9fb2ce4f30baebbd60ff7962dd0766b726801d55))
* **store:** hash vec lengths in scope_hash to prevent prefix collisions ([242390b](https://github.com/Kehl-io/nestweaver/commit/242390bd42b1cb3ae6fa628fe1029efcdb2cd60f))


### Performance Improvements

* comprehensive performance audit — 35x index, 10000x cache, parallel resolution ([efbff3b](https://github.com/Kehl-io/nestweaver/commit/efbff3b938f9bb21ee8feddbdeef080493b19a65))
* **engine:** parallelize type environment construction with rayon ([b92a7c4](https://github.com/Kehl-io/nestweaver/commit/b92a7c48dbb693439ea3c1f5f9e3f8a364375f1e))
* **engine:** retain parsed source to avoid redundant disk re-reads ([0028f87](https://github.com/Kehl-io/nestweaver/commit/0028f87fc8d8f5281b567e707aa105231aee56aa))
* **engine:** use bulk delete for force re-index cleanup ([42be7a5](https://github.com/Kehl-io/nestweaver/commit/42be7a53d803b43a3c529a0a6d686f3ed553d060))
* **mcp:** hold response cache in-process with periodic flush ([bebc4d3](https://github.com/Kehl-io/nestweaver/commit/bebc4d3aad6af6c2ff2e663bd63ffa2bda104878))
* **parser:** cache compiled tree-sitter Query objects globally ([31dc3f5](https://github.com/Kehl-io/nestweaver/commit/31dc3f5082eb1d562bcb3f0fa1cb46245a9ff611))
* **resolver:** parallelize per-file reference resolution with rayon ([d67f3b4](https://github.com/Kehl-io/nestweaver/commit/d67f3b4e3f8437a9c630cc6b39e5582078919b74))
* **resolver:** use binary search for find_enclosing_symbol (O(n) → O(log n)) ([2423699](https://github.com/Kehl-io/nestweaver/commit/2423699a8c27f7914a7ecf8896600584db0d2278))
* **store:** add _on variants for markdown batch inserts ([d77e747](https://github.com/Kehl-io/nestweaver/commit/d77e747ba91dcf215a1309ad0d91c0f5b8eceaa1))
* **store:** batch symbol lookups to eliminate N+1 after PPR ([4220cad](https://github.com/Kehl-io/nestweaver/commit/4220cad448e2b75f1b22cb040d77ea1ff6a47198))
* **store:** batch Tantivy commits and use bulk section/heading loaders ([43468ed](https://github.com/Kehl-io/nestweaver/commit/43468ed0453127c2f9d6b68c712af451735edefc))
* **store:** cache PPR adjacency graph keyed on (generation, scope, intent) ([ffd3fba](https://github.com/Kehl-io/nestweaver/commit/ffd3fba5f631c61b66cea8d0203ecc38a929b694))
* **store:** cache symbol name index keyed on graph generation ([c577725](https://github.com/Kehl-io/nestweaver/commit/c5777259d56cc401150c101ff7598310c6dea6ee))
* **store:** replace per-row cascade deletes with bulk DETACH DELETE ([e6df168](https://github.com/Kehl-io/nestweaver/commit/e6df1687ff69f8ff18503560fb8a4367f74acc87))
* **store:** switch response cache to binary format (MessagePack + ZSTD) ([7fed80d](https://github.com/Kehl-io/nestweaver/commit/7fed80d507d175516d1bc46be578f666b6b96c17))
* **store:** wrap vault indexing in single transaction via bulk_vault_write ([9123576](https://github.com/Kehl-io/nestweaver/commit/9123576431dcefaf16834cb6326d5210915b5178))

## [0.19.0](https://github.com/Kehl-io/nestweaver/compare/v0.18.0...v0.19.0) (2026-06-05)


### Features

* **cli:** instance_id from config, instance merge, and duplicate vault warning ([160d40e](https://github.com/Kehl-io/nestweaver/commit/160d40e65a9149ffaddf28dd4ecc960dda59f142))


### Bug Fixes

* **ci:** eliminate zstd link errors and skip daemon tests on Linux ([c017d0f](https://github.com/Kehl-io/nestweaver/commit/c017d0f8b0dcfe13b47ce63de679ab7157958c67))
* **cli:** add stale-check subcommand, body_complete indicator, and snapshot output default ([ffce373](https://github.com/Kehl-io/nestweaver/commit/ffce3734b99f6db230339f4331acc9d4fdcf247c))
* **store:** deduplicate vaults during instance merge ([16bf188](https://github.com/Kehl-io/nestweaver/commit/16bf18803f463c9cb05b7f24bc283979bf35d01e))
* **store:** make insert_vault idempotent and remove obsolete binary ([494caae](https://github.com/Kehl-io/nestweaver/commit/494caaef0bbf2fcb6534e36c52d1f8d345b082b2))
* **store:** use DETACH DELETE pattern in merge_instance_ids ([dbd8bff](https://github.com/Kehl-io/nestweaver/commit/dbd8bff178acd5890e9b343d933b1af85a8413b4))
* **store:** use upsert_vault with DETACH DELETE pattern ([b9bd9c0](https://github.com/Kehl-io/nestweaver/commit/b9bd9c01afbfd225d096864ace99291f4b0f8f4e))
* vault idempotency, stale-check CLI, instance merge, and CI linker fix ([959d6ac](https://github.com/Kehl-io/nestweaver/commit/959d6aca05531b3aa0fa94e53b32e4dff28d72d6))

## [0.18.0](https://github.com/Kehl-io/nestweaver/compare/v0.17.0...v0.18.0) (2026-06-04)


### Features

* **cli:** route `brain search` through daemon Search RPC when available ([8bb519d](https://github.com/Kehl-io/nestweaver/commit/8bb519df69364ce4eb5297e700c1a3088f0ad692))
* **daemon:** load InstanceConfig for ranking-prior parity in tool dispatch ([c44ec9c](https://github.com/Kehl-io/nestweaver/commit/c44ec9c6c90a1a957bdb5532cd4bd2486d093766))
* **investigate:** surface body truncation via `body_complete` + newline-aware cuts ([c3cf283](https://github.com/Kehl-io/nestweaver/commit/c3cf283c5d59b4d09642fe8dc5011b3e6eefe2b5))


### Bug Fixes

* **ci:** add --workspace to clippy job and fix pre-existing test errors ([a50b217](https://github.com/Kehl-io/nestweaver/commit/a50b217a0300298c7b885219cf98cedddca028d6))
* **cli:** atomically detect running daemon via pidfile flock in daemon start ([b741b94](https://github.com/Kehl-io/nestweaver/commit/b741b94540e36e5b3adf543a5c12329b9f88e8f2))
* **cli:** silence stop_watch errors when daemon is already gone ([1dc8e3e](https://github.com/Kehl-io/nestweaver/commit/1dc8e3e8b7f4b443e310727de589f9e23df28175))
* **cli:** thread --config through autostart so auto-spawned daemons get ranking priors ([1d11e6d](https://github.com/Kehl-io/nestweaver/commit/1d11e6dcb262b4bf3bd16409ae00b0fa453248c3))
* daemon correctness, search parity, investigate fidelity, and agentic integration improvements ([b98069e](https://github.com/Kehl-io/nestweaver/commit/b98069ee5697890a27f1be4a7b3a76a47ed91e31))
* **engine:** route daemon writer-mode Tantivy index into BrainWatcher ([9681fb5](https://github.com/Kehl-io/nestweaver/commit/9681fb5b985822e993ff16204a524b35f495486a))
* **search:** treat `limit` as per-kind so symbols stop being squeezed out ([f37a0bd](https://github.com/Kehl-io/nestweaver/commit/f37a0bd3a51dbd9eb6308aff4945c514eebddb11))

## [0.17.0](https://github.com/Kehl-io/nestweaver/compare/v0.16.0...v0.17.0) (2026-06-04)


### Features

* edge evidence arrays + full language parity (27 tree-sitter, 19 type queries) ([c7a955d](https://github.com/Kehl-io/nestweaver/commit/c7a955d7e636619a57ea5c295adc6c43b9455867))
* **export:** read and surface edge evidence in cypher export ([4564879](https://github.com/Kehl-io/nestweaver/commit/456487924926827d54cdbc6da499bfdb3b6c7dd8))
* **parser:** add C/Elixir type queries, fix Swift receivers, add Lua self binding ([be91ebc](https://github.com/Kehl-io/nestweaver/commit/be91ebc0ff478dc57aee3648c8bb1ddc7ccfd146))
* **parser:** add constructor patterns to Kotlin, Dart, Swift, Scala, C#, SystemVerilog type queries ([8f6703e](https://github.com/Kehl-io/nestweaver/commit/8f6703eeae64d1683e3ab65cd377a6824babab2f))
* **parser:** add Go interface methods, array types + Python class attributes, instance properties ([59afd0b](https://github.com/Kehl-io/nestweaver/commit/59afd0b0de0d8bc0119da275c476d5d14b715104))
* **parser:** add interface method declarations and instance property captures across languages ([3ad76ae](https://github.com/Kehl-io/nestweaver/commit/3ad76aec180cc399e24c7a726a44acabebf4180b))
* **parser:** add type extraction queries for C++, C#, Kotlin, PHP, Dart, Swift, Scala, Ruby ([723b6ac](https://github.com/Kehl-io/nestweaver/commit/723b6acb7f9879b137bc33f0c9b43f64053a0b77))
* **parser:** add type queries and self bindings for remaining OOP languages ([5304c7b](https://github.com/Kehl-io/nestweaver/commit/5304c7b97ab9c987bbfe2b00e58a8f90cbeb6a70))
* **parser:** add visibility inference for Ruby, PowerShell, Fortran, Pascal, SystemVerilog, Julia ([fd2a360](https://github.com/Kehl-io/nestweaver/commit/fd2a36016093b26c052a5bb8b003e904c8c620b7))
* **parser:** expand receiver extraction to all languages for type_aware resolution ([e633458](https://github.com/Kehl-io/nestweaver/commit/e633458a12dd423b3f403395284cd026cda54842))
* **parser:** extend parent_name to fields/properties for MEMBER_OF expansion ([3727cc9](https://github.com/Kehl-io/nestweaver/commit/3727cc977d56af69c4c4c3643fd808662a56cd7e))
* **parser:** upgrade Fortran, Pascal, SystemVerilog from regex to tree-sitter ([47fc325](https://github.com/Kehl-io/nestweaver/commit/47fc32535c3a69f77b7eb77f5037a3299bb143c6))
* **parser:** upgrade Groovy, Zig, Objective-C from regex to tree-sitter ([66e0353](https://github.com/Kehl-io/nestweaver/commit/66e0353c10613543dcc44cc602457f5628390e99))
* **parser:** upgrade PowerShell, Julia, SQL, HCL from regex to tree-sitter ([c79c268](https://github.com/Kehl-io/nestweaver/commit/c79c268d7db4288edb4ab43a4009dffd875d751a))
* **resolver:** add import resolvers for Scala, Groovy, Fortran, Pascal, SystemVerilog, Zig, ObjC, Lua, PowerShell, Julia ([1e44272](https://github.com/Kehl-io/nestweaver/commit/1e44272d962f3b9e0be306caeba9af6d7d9e4d4a))
* **resolver:** improve assignment extraction with dotted paths and function calls ([9ac9e4f](https://github.com/Kehl-io/nestweaver/commit/9ac9e4f3d0cb1a02a6d686d9886fbe8f08843535))
* **resolver:** populate evidence array at each resolution step ([0ecd153](https://github.com/Kehl-io/nestweaver/commit/0ecd153584b4d2cc0837b1294a1edabc039d5760))
* **schema:** add EdgeEvidence struct and evidence field to ResolvedEdge ([b4513aa](https://github.com/Kehl-io/nestweaver/commit/b4513aa1a7ff0b34f52bfff5f106464cb7415d18))
* **store:** persist edge evidence as JSON property ([a268bcd](https://github.com/Kehl-io/nestweaver/commit/a268bcdfbb0eff90bd421397cd21591d908d37ae))
* **store:** surface FILE_HAS_SYMBOL as DEFINES edges in typed edge export ([049d745](https://github.com/Kehl-io/nestweaver/commit/049d745793d81e681d6a3ead2a5b93f51a5247b4))


### Bug Fixes

* add evidence to store/ranking tests, remove unused tree-sitter-sql dep ([b03a828](https://github.com/Kehl-io/nestweaver/commit/b03a8281b35f81af87be9834d5af6942620fabe6))
* address all minor review findings — deterministic resolvers, Ruby visibility docs, ObjC fallback docs, fix dotted assignment test ([9cac397](https://github.com/Kehl-io/nestweaver/commit/9cac397873e8d86491ce4d68901fe0c61a5639eb))
* address code review findings — remove misleading Julia visibility, fix self-referential assignments, remove redundant SV check ([3b593f2](https://github.com/Kehl-io/nestweaver/commit/3b593f2a73540277822bf411453ab5acca1bc8ef))
* implement real Elixir type extraction and re-enable HCL tree-sitter ([1a42390](https://github.com/Kehl-io/nestweaver/commit/1a42390ec03d4523e584666a42064bd544998226))
* resolve clippy warnings and remove dead regex parser files ([194d79a](https://github.com/Kehl-io/nestweaver/commit/194d79ad05f0167149e2638f20ad4f1c17827ca0))
* **resolver:** deterministic import resolution — prefer shortest path on ambiguous matches ([e845cb8](https://github.com/Kehl-io/nestweaver/commit/e845cb85b61c4b2344c2f92c156c20c30b286bc5))
* revert HCL to regex parser, fix Swift types query, relax Julia/PowerShell tests ([60d5bb7](https://github.com/Kehl-io/nestweaver/commit/60d5bb7268dbb99797ce47972429805e82b24617))
* rustfmt formatting ([d32025d](https://github.com/Kehl-io/nestweaver/commit/d32025d705c0030e7728984c97f4c7bf138f6715))
* rustfmt imports.rs ([ea2b21a](https://github.com/Kehl-io/nestweaver/commit/ea2b21a6fce7ca555a10edc1ffe42f216b60d1cd))
* use TypedEdge type alias to satisfy clippy complexity lint ([a881c47](https://github.com/Kehl-io/nestweaver/commit/a881c4728be7c9df20508194025c800e095a7ae1))

## [0.16.0](https://github.com/Kehl-io/nestweaver/compare/v0.15.0...v0.16.0) (2026-06-02)


### Features

* add watch config, simplify daemon lock error, apply lint fixes ([f9e1bf9](https://github.com/Kehl-io/nestweaver/commit/f9e1bf9129fac29101a5661c4c90e3381f5d21b3))
* **cli:** route brain watch through daemon when use_daemon=true ([78e2a1d](https://github.com/Kehl-io/nestweaver/commit/78e2a1d5955d3eaaae2e09dc77b018bba9877b82))
* **daemon:** implement WatchVault and StopWatch RPCs ([199cab1](https://github.com/Kehl-io/nestweaver/commit/199cab18e034f2f2a169044d1494463a0dd5abb7))
* implement stubbed features, daemon-subsumes-watcher, production hardening ([5542a6e](https://github.com/Kehl-io/nestweaver/commit/5542a6e0324ec4f67a2218a8908a8fbc19f879a9))
* **index:** emit MEMBER_OF edges from parent_name during indexing ([2f516a9](https://github.com/Kehl-io/nestweaver/commit/2f516a9ec03e3548125a0e0ff7359322f70b8f72))
* **parser:** expand Rust type queries with struct constructors and destructuring ([533feec](https://github.com/Kehl-io/nestweaver/commit/533feec02bfaf6c1d260dd4d0f7eecbbabb59539))
* **parser:** expand type queries for TS, Python, Go, Java ([e29b916](https://github.com/Kehl-io/nestweaver/commit/e29b9163e8c8c01909a97a79eea91d15e8e06cc7))
* **proto:** add WatchVault and StopWatch RPCs ([90b04c2](https://github.com/Kehl-io/nestweaver/commit/90b04c2709bc22b321352e11162e571b0c4ef4de))
* **resolver:** decompose chained dot receivers for type-aware resolution ([66be11d](https://github.com/Kehl-io/nestweaver/commit/66be11d9d4ec7b6be4293c49479228b2fc767fcd))


### Bug Fixes

* address final review minor items ([a3c9145](https://github.com/Kehl-io/nestweaver/commit/a3c91450365c4cd93883d8ce0a43fc06bd1e82c1))
* address review findings for production readiness ([48c3171](https://github.com/Kehl-io/nestweaver/commit/48c31716c6c886a99730cb5b4260af3f7d882128))
* **snapshot:** query actual embedding dimension from store ([f72b923](https://github.com/Kehl-io/nestweaver/commit/f72b923b1993e9f48bea04bb52be2549b24d59ba))

## [0.15.0](https://github.com/Kehl-io/nestweaver/compare/v0.14.0...v0.15.0) (2026-06-02)


### Features

* **cli:** implement snapshot build command ([04d2085](https://github.com/Kehl-io/nestweaver/commit/04d20856b076c5f7e59850e0e9f620fc29ec0cd7))
* **cli:** implement snapshot push command ([52930c0](https://github.com/Kehl-io/nestweaver/commit/52930c046eabdabe1fd9a54701cf38deff530d26))
* **engine:** implement memory consolidate --apply ([24fda7a](https://github.com/Kehl-io/nestweaver/commit/24fda7a72dda6d4b4211618fdc9329e9f76182e7))
* **engine:** rewrite wikilinks after consolidate --apply moves files ([228f95f](https://github.com/Kehl-io/nestweaver/commit/228f95f7f24e158bbe524d8fc81cded29832ebf0))
* implement stubbed snapshot and consolidate features ([fff4504](https://github.com/Kehl-io/nestweaver/commit/fff4504ebb3058490c95382cf3252650fd7b929c))
* **snapshot:** switch to per-file checksums covering sidecars ([c385735](https://github.com/Kehl-io/nestweaver/commit/c385735a86aacee1b1cccfec4ef517117aa8706f))


### Bug Fixes

* address code review findings ([2b25c5a](https://github.com/Kehl-io/nestweaver/commit/2b25c5a827b0be214fe9ea8b27113eb4dc4dbcfd))
* apply rustfmt and clippy fixes ([308e2a7](https://github.com/Kehl-io/nestweaver/commit/308e2a70d6aafb7de998f9e34b61375380fb4706))
* **cli:** verify snapshot integrity after instance pull ([518317d](https://github.com/Kehl-io/nestweaver/commit/518317dccab6a9a0c78997727f991fb40b66451e))
* **snapshot:** decouple min_compatible_engine from build version ([8fe7b8a](https://github.com/Kehl-io/nestweaver/commit/8fe7b8a5f620f33b392b8dd0c2b621d86186b267))
* **storage:** LocalBackend push/pull now copies subdirectories ([af9c0a1](https://github.com/Kehl-io/nestweaver/commit/af9c0a111ceaba4f6c5702b7db89f5556ddf7a08))

## [0.14.0](https://github.com/Kehl-io/nestweaver/compare/v0.13.0...v0.14.0) (2026-06-02)


### Features

* AST-based type extraction via tree-sitter queries (zero re-parse cost) ([a47cf37](https://github.com/Kehl-io/nestweaver/commit/a47cf371d03f43a0d2ef265917a091dad1c1de81))
* **parser:** add tree-sitter type query files for 5 languages ([8e2c0c1](https://github.com/Kehl-io/nestweaver/commit/8e2c0c18735007a628876b192627093bc8dcacd6))
* **parser:** walk tree-sitter AST for type bindings (zero re-parse cost) ([076bc30](https://github.com/Kehl-io/nestweaver/commit/076bc30bbbd9b4c789c6dbf41b4ad6cdd7b52b56))
* **resolver:** feed AST type bindings into TypeEnvironment as primary source ([3c431e4](https://github.com/Kehl-io/nestweaver/commit/3c431e4dfc670dba8129bab3931b349543a129bd))


### Bug Fixes

* collapse nested if-let per clippy::collapsible_if ([57bc87a](https://github.com/Kehl-io/nestweaver/commit/57bc87a5d9289988b59189c4d8763a08ec1e322a))
* critical bugs batch 2 — daemon fresh-DB, skill generation, UTF-8 panic, write-routing ([c7ecc09](https://github.com/Kehl-io/nestweaver/commit/c7ecc0950d339382fd04cf3d50fa7504971865d9))
* critical bugs batch 2 — daemon fresh-DB, skill tool count, daemon write-routing ([b17f4f3](https://github.com/Kehl-io/nestweaver/commit/b17f4f3ab8e255ab3a519817cc674ee77a0a53b2))
* rustfmt formatting ([e4a9199](https://github.com/Kehl-io/nestweaver/commit/e4a9199fc071663ccd533a0529b8ac1974fc4469))
* UTF-8 char-boundary panic in type extractors + daemon fresh-DB canonicalize ([f1f798b](https://github.com/Kehl-io/nestweaver/commit/f1f798b0c63f0e0303ee5a1d7a07c76236b98a94))

## [0.13.0](https://github.com/Kehl-io/nestweaver/compare/v0.12.1...v0.13.0) (2026-06-01)


### Features

* **blast_radius:** confidence-weighted edge traversal for impact analysis ([dca11a8](https://github.com/Kehl-io/nestweaver/commit/dca11a8c781529fb2020f4a4be84bde29e9939da))
* **daemon:** set process title to nestweaver-daemon-{id} for pgrep ([4f1dc4c](https://github.com/Kehl-io/nestweaver/commit/4f1dc4c3a8d80e80311b5546cb0cf940616ae9e1))
* **engine:** co-change mining from git history with Jaccard scoring ([2c3286b](https://github.com/Kehl-io/nestweaver/commit/2c3286bae2dde22fb5840fa9ba297ebfbae5e6aa))
* **index:** build TypeEnvironments per file during indexing (not yet used for resolution) ([bb59ca6](https://github.com/Kehl-io/nestweaver/commit/bb59ca6159aa53e244d17d1aac4439a629930dc3))
* **parser:** extract parent class/struct name for method symbols ([72e94e3](https://github.com/Kehl-io/nestweaver/commit/72e94e304580f7e394c7e3299f60e80f084f4a33))
* **parser:** extract receiver from method call expressions ([53fb5d2](https://github.com/Kehl-io/nestweaver/commit/53fb5d2b9980b373f935439c1ef70e6d08c0fa6b))
* **resolver:** add per-language type extractors for annotations and constructors ([bb3fba4](https://github.com/Kehl-io/nestweaver/commit/bb3fba4a1ecd0a6a7c6473eae33c334a4f36f078))
* **resolver:** cross-file return type propagation for type-aware resolution ([d2fd4bf](https://github.com/Kehl-io/nestweaver/commit/d2fd4bf86e78a23b071dcf054f5c5e52c5492941))
* **resolver:** MRO walk for inherited methods in type-aware resolution ([9b03f97](https://github.com/Kehl-io/nestweaver/commit/9b03f970f3eff541cf3827da1267504015ca37b2))
* **resolver:** type-aware member call resolution using TypeEnvironment ([1db986d](https://github.com/Kehl-io/nestweaver/commit/1db986d350cbb23d4c789d4719f52c20e88b9d95))
* **resolver:** TypeEnvironment with 4-tier inference and fixpoint propagation ([d0f8136](https://github.com/Kehl-io/nestweaver/commit/d0f8136d04368dacff82b2e8609a09d47e3d62cb))
* type-aware call resolution, confidence-weighted impact analysis, co-change mining ([8c82ba6](https://github.com/Kehl-io/nestweaver/commit/8c82ba62eab6d0f955f6a64de05538c4ec56a290))


### Bug Fixes

* **cli:** allow --db after daemon subcommand with global arg ([0549139](https://github.com/Kehl-io/nestweaver/commit/05491397ded1fb8ea767ad2c284fdecb7b864962))
* **daemon:** shorten socket path to fit macOS 104-byte sun_path limit ([528302a](https://github.com/Kehl-io/nestweaver/commit/528302a8894753faa691965537ab5e03d972524b))
* derive tool documentation from registry instead of hardcoded tables ([99f43b2](https://github.com/Kehl-io/nestweaver/commit/99f43b2d771448f463a5977afc26da09a52e2082))
* resolve all clippy warnings in resolver crate ([c9f57d5](https://github.com/Kehl-io/nestweaver/commit/c9f57d581d2bf4a542308942efbe2d64e9b62135))
* **setup:** protect existing skill/rule files from overwrite ([9675d75](https://github.com/Kehl-io/nestweaver/commit/9675d75cf7df05c599183233a25d628f0d63fd9a))
* use multiplicative confidence decay instead of linear (research-backed) ([9d38ecc](https://github.com/Kehl-io/nestweaver/commit/9d38ecc7be6914e41951a4038a66bc5dee8213a3))
* warn on deprecated --allow-mcp-add-sources and strip from existing configs ([4a405c1](https://github.com/Kehl-io/nestweaver/commit/4a405c10b5dd0200a73cda532d4d5f084ee0f1a1))

## [0.12.1](https://github.com/Kehl-io/nestweaver/compare/v0.12.0...v0.12.1) (2026-06-01)


### Bug Fixes

* **ci:** add protobuf-compiler to release build workflow ([534a2f3](https://github.com/Kehl-io/nestweaver/commit/534a2f333817a10dd43b26f67c7063dc66166a32))

## [0.12.0](https://github.com/Kehl-io/nestweaver/compare/v0.11.0...v0.12.0) (2026-06-01)


### Features

* add Codex and JetBrains integrations, fix Windsurf config path ([4ed6d10](https://github.com/Kehl-io/nestweaver/commit/4ed6d107ff8379ab0ef4d9357c7c7cc0f64f4da9))
* add npm package for binary distribution (@kehl-io/nestweaver) ([f461c82](https://github.com/Kehl-io/nestweaver/commit/f461c820a55afce4dcb31ff4eb78612f28a85e02))
* agent guidance — hard rules in guides + subagent hook (F14, F15) ([0f1e9a2](https://github.com/Kehl-io/nestweaver/commit/0f1e9a2de2106bba5a3d81852f7b81cca3879f8a))
* agent interaction memory — PPR bias from usage patterns ([3e568f6](https://github.com/Kehl-io/nestweaver/commit/3e568f638c09f6f2133731820bcd2048e1179e9b))
* **algorithms:** add impact analysis BFS and substring search ([54164e0](https://github.com/Kehl-io/nestweaver/commit/54164e07e9fb9ce79345dedbd6ac6dd1ae2c9a40))
* **algorithms:** create nestweaver-algorithms crate with InMemoryGraph and PPR ([d3d2941](https://github.com/Kehl-io/nestweaver/commit/d3d294134ffa6ea0fa770c2d08562070267a6836))
* API contract graph — Contract nodes, IMPLEMENTS edges, drift (F2-core) ([70fd961](https://github.com/Kehl-io/nestweaver/commit/70fd9616929d5e124d0f95d82d5e681f4898518b))
* brain.* document-graph tools (F9) ([f095275](https://github.com/Kehl-io/nestweaver/commit/f0952759762f559836708d1e82c3b24db681be42))
* **branding:** add fierce geometric raptor logo with full asset suite ([d16ebea](https://github.com/Kehl-io/nestweaver/commit/d16ebea9271a4d561c279f6aee451e4982036c1f))
* **cli:** add --allow-writes flag to setup command ([62d06e2](https://github.com/Kehl-io/nestweaver/commit/62d06e2587470d5ce7d7b2adfee1cfecdb60f9af))
* **cli:** add --daemon flag to route index through gRPC daemon ([96e707d](https://github.com/Kehl-io/nestweaver/commit/96e707d9fc44b59940096366317ddb3c0245b4a7))
* **cli:** add --name flag for repo display name override ([52e1c05](https://github.com/Kehl-io/nestweaver/commit/52e1c05a6a20a1d529e27301e8ff2eb44d08be48))
* **cli:** add --stats flag and output control flags ([52449fb](https://github.com/Kehl-io/nestweaver/commit/52449fb46b96360e7a7cab9b97dff43c5a9f2f25))
* **cli:** add --tools flag for MCP tool allowlisting ([9d3c419](https://github.com/Kehl-io/nestweaver/commit/9d3c4191e7a7ae42065230a2e64be43e79907be3))
* **cli:** add daemon start/stop/status subcommands ([b567702](https://github.com/Kehl-io/nestweaver/commit/b567702a31be4156d8554e269692239e7df6cf77))
* **cli:** add nestweaver setup command for auto-configuring AI coding tools ([a158bc5](https://github.com/Kehl-io/nestweaver/commit/a158bc510d21d602e113d9d0e1d927ca927284ee))
* **cli:** add shell completions, miette diagnostics, and zero-config index ([e483aaf](https://github.com/Kehl-io/nestweaver/commit/e483aaf735dad9875ce77b7e5da167671deed0d3))
* **cli:** add standard output control flags ([60b218a](https://github.com/Kehl-io/nestweaver/commit/60b218ad46ce414934836aad8b9c52bd78939dfd))
* **client:** add nestweaver-client crate with auto-start and version check ([43560a4](https://github.com/Kehl-io/nestweaver/commit/43560a4c554a333c3821e332ca41eb3df7604eaa))
* **cli:** expose materialize-projects and detect-implicit-projects as subcommands ([1c03b29](https://github.com/Kehl-io/nestweaver/commit/1c03b29fe0aea75c62637cd3e8a33e56b5a6378f))
* **cli:** restore materialize-projects and detect-implicit-projects subcommands ([a86c787](https://github.com/Kehl-io/nestweaver/commit/a86c7877e5f211e4884bf251e879e578fde089e0))
* **cli:** show declared projects from --config alongside materialized ones in list-projects ([f336f93](https://github.com/Kehl-io/nestweaver/commit/f336f9314027fe5e35a89a67c12dd814c8e81e57))
* daemon-based concurrent database access with performance optimizations ([a54c2a9](https://github.com/Kehl-io/nestweaver/commit/a54c2a9f082ab8bb5598f754c9fc51ac4c71827e))
* **daemon:** add nestweaver-daemon crate with gRPC server scaffold ([a608a36](https://github.com/Kehl-io/nestweaver/commit/a608a36d6429d5f8867a432675ac4163a86f037d))
* **daemon:** daily log rotation via tracing-appender with non-blocking writer ([c254458](https://github.com/Kehl-io/nestweaver/commit/c254458a2b52b49f087a96296686c0f48a85f951))
* **daemon:** implement IndexRepo and IndexVault streaming RPCs ([44940c2](https://github.com/Kehl-io/nestweaver/commit/44940c278dbb81c5f3ec1e88d22412b11069f6b8))
* default MCP and CLI to daemon mode, add --no-daemon escape hatch ([b3ff013](https://github.com/Kehl-io/nestweaver/commit/b3ff0138461f9105582400dca33d7b7de232fe89))
* **engine:** add .brainignore support for vault indexing exclusion patterns ([9effc18](https://github.com/Kehl-io/nestweaver/commit/9effc18f741d557520232232e72db31de4f32cfd))
* **engine:** add dead code detection via entry point reachability ([5f4221c](https://github.com/Kehl-io/nestweaver/commit/5f4221c81fa807f4a4ec6f6e8a321cf1a3e0b698))
* **engine:** add graph export to Cypher, GraphML, and Mermaid ([0a9e5f8](https://github.com/Kehl-io/nestweaver/commit/0a9e5f8e24b5b21795cb9a824f9f492a71267862))
* **engine:** add hierarchical code summaries for token-efficient retrieval ([9a26820](https://github.com/Kehl-io/nestweaver/commit/9a268209e2d31d424181646e33cf748bfac7e9b7))
* **engine:** add HTML-to-markdown conversion for wiki content ingestion ([28b071f](https://github.com/Kehl-io/nestweaver/commit/28b071f3f366925b44a18cc21790821228d9be43))
* **engine:** add hub and bridge node detection ([30de53d](https://github.com/Kehl-io/nestweaver/commit/30de53d2c9be7da84c8d15e6a1d8e14051ecaa87))
* **engine:** add InteractionTracker with event recording, consolidation, and decay ([175b54c](https://github.com/Kehl-io/nestweaver/commit/175b54c530826d9fb03c3f51de4012e3d7e153ef))
* **engine:** add MCP client module for calling external MCP servers ([360dde4](https://github.com/Kehl-io/nestweaver/commit/360dde49e29469ac612c3951ca43e40deec691b4))
* **engine:** add multi-format guide generation (skill, cursor-rule, agents-md) ([1e579a5](https://github.com/Kehl-io/nestweaver/commit/1e579a5b204a94a365f9cf8a8fb0e30038b9fe7b))
* **engine:** add PR blast radius analysis with risk scoring ([70e2b91](https://github.com/Kehl-io/nestweaver/commit/70e2b9119e14444f1fda2bfac0b4857dd6eab65e))
* **engine:** add progress bars to indexing pipeline ([e328690](https://github.com/Kehl-io/nestweaver/commit/e328690df1de77f1286d4db710ab0cc189fae4c6))
* **engine:** add ProjectConfig, WikiSourceConfig, and McpServerConfig to instance config ([ab5338a](https://github.com/Kehl-io/nestweaver/commit/ab5338a2797d7f36c152e82667d492d061992a8c))
* **engine:** add Projects section to generated codebase guide ([b106df2](https://github.com/Kehl-io/nestweaver/commit/b106df21fd0d5cef605ec578145cc16789c31626))
* **engine:** add read_symbols — symbol-window source reads (F5) ([2759894](https://github.com/Kehl-io/nestweaver/commit/2759894df248da9c99c46d70dc35d8167e635a87))
* **engine:** add setup support for 10 additional AI tools ([1daf7d2](https://github.com/Kehl-io/nestweaver/commit/1daf7d213395894953efab33cea22eea9748d2e7))
* **engine:** add watch mode for live code re-indexing ([13e2fba](https://github.com/Kehl-io/nestweaver/commit/13e2fba37bb6c93743c87f02992bd2dd537a1d07))
* **engine:** affected_tests — static RTS for PR test selection (F13) ([0965cbd](https://github.com/Kehl-io/nestweaver/commit/0965cbde7db2d7962642a7c03fed6cc853373622))
* **engine:** decompose wiki notes into headings and sections after ingestion ([7cdef14](https://github.com/Kehl-io/nestweaver/commit/7cdef148449d634fdfb5729cdb89e87a68c6290b))
* **engine:** expand brain_search queries with taxonomy aliases for better recall ([2eaa63b](https://github.com/Kehl-io/nestweaver/commit/2eaa63b9abc3a99399485b9362b2d9823558f434))
* **engine:** finish agent feedback loop — TerminalSuccess + interactions show (F1) ([cfd0120](https://github.com/Kehl-io/nestweaver/commit/cfd0120d8ffbda88faea783ee1954de69c13d1a8))
* **engine:** generate SKILL.md conforming to Agent Skills standard ([a4c2e38](https://github.com/Kehl-io/nestweaver/commit/a4c2e38798698cb0fce8830d0a4cc62ff524bcb4))
* **engine:** implement project materialization with explicit and implicit declaration ([2389472](https://github.com/Kehl-io/nestweaver/commit/2389472acc4348febe1f93c65952fbf02e7c3065))
* **engine:** ingest wiki sources via MCP client calls during project materialization ([38bc3b0](https://github.com/Kehl-io/nestweaver/commit/38bc3b0862a924b584a018cd554a1ce709c42836))
* **engine:** inline high-confidence result bodies (F8) ([6543f72](https://github.com/Kehl-io/nestweaver/commit/6543f720737eb8522f984f6dd7dd1fd06807f706))
* **engine:** investigate bundle primitive (F10) ([03f765e](https://github.com/Kehl-io/nestweaver/commit/03f765ec5233bf3ac8f93a1049330d184ddf6c92))
* **engine:** lightweight result reranker (F17) ([55bc2f8](https://github.com/Kehl-io/nestweaver/commit/55bc2f8b1bca17301a214bcbd0ccc6b692470a43))
* **engine:** per-path dampen/boost ranking priors (F6) ([c183679](https://github.com/Kehl-io/nestweaver/commit/c183679cba79011dba4517a7a784a9363b2fc278))
* **engine:** retrieval-quality eval harness (P0.3) ([be5955f](https://github.com/Kehl-io/nestweaver/commit/be5955f86f99fea79bbceaf1e1a3e41b42ccd966))
* **engine:** unify brain_search to return both vault notes and code symbols ([db07420](https://github.com/Kehl-io/nestweaver/commit/db07420e310ad86484531dc41e3bcfd9d10e954b))
* git-activity-dampened CodeRank (F12) ([61faf2d](https://github.com/Kehl-io/nestweaver/commit/61faf2d26e912d4c208082955ac4c35e3c34888a))
* **integrations:** add SessionStart hook and PreToolUse blast radius enrichment for Claude Code ([911d9b6](https://github.com/Kehl-io/nestweaver/commit/911d9b639d826441243f0d1f0c5eadbd5d7edc12))
* **mcp,cli:** add project_context tool, list-projects command, and project seed expansion ([ee01c63](https://github.com/Kehl-io/nestweaver/commit/ee01c63d06cf4236b1c5c7c5c88c41687f0aec3f))
* **mcp,cli:** add tags and exclude_tags filters to brain_context ([ea36168](https://github.com/Kehl-io/nestweaver/commit/ea361689d06eed2006a39d1fa3267770ebd9390e))
* **mcp:** add --lite mode exposing 6 core tools for tool-capped environments ([495e7b0](https://github.com/Kehl-io/nestweaver/commit/495e7b0b4aed1930f62640646229a052c6004006))
* **mcp:** add daemon proxy mode with --daemon flag ([a74e71c](https://github.com/Kehl-io/nestweaver/commit/a74e71c26224551ca5743f62b16609f763f4aca3))
* **mcp:** add intent to project_context, tool allowlist, and section title indexing ([36b238e](https://github.com/Kehl-io/nestweaver/commit/36b238e22d07b89b7f45f058d640792f315e90a4))
* **mcp:** add interaction telemetry hooks to MCP tool dispatch ([207b4cc](https://github.com/Kehl-io/nestweaver/commit/207b4cc66c8de2c26b3dffc4f731f2aeb2f62cce))
* **mcp:** improve tool descriptions and add response_format parameter ([d178db1](https://github.com/Kehl-io/nestweaver/commit/d178db1aed20d6d29684d2e7eb0a4f48977ce691))
* **mcp:** wire intent through brain_context and cache get_summary in sidecar ([626918b](https://github.com/Kehl-io/nestweaver/commit/626918b10e8347d15c179b8f3c9f3ae8d6254194))
* memory-bank semantics — typed edges, lint, consolidate, related (F11) ([8d35b37](https://github.com/Kehl-io/nestweaver/commit/8d35b37d552223d3a7a17f8b125c6134a7c4523f))
* next-gen R3F web UI, algorithms/WASM crates, and v0.9.1 retrieval quality + eval harness ([028d62f](https://github.com/Kehl-io/nestweaver/commit/028d62f0eb5de29ad112c6a309995087143ce604))
* **parser:** add JSX component edges and confidence-aware dead code BFS ([965e4c7](https://github.com/Kehl-io/nestweaver/commit/965e4c74bcef917e24a252b753b6e611263933fa))
* **parser:** add Julia, SQL, HCL, Fortran, and Pascal language support ([9638978](https://github.com/Kehl-io/nestweaver/commit/9638978fef35ca8797cbfb1fe3c5a63351ab80d2))
* **parser:** add Lua, Bash, Scala, and Elixir language support ([d3556c1](https://github.com/Kehl-io/nestweaver/commit/d3556c1cfec308d64c4f6d3772d8b209ebb50ae7))
* **parser:** add Vue, Svelte, Astro, and SystemVerilog language support ([97509e3](https://github.com/Kehl-io/nestweaver/commit/97509e37d72f48b7666079689d2a84ecb6851355))
* **parser:** add Zig, Objective-C, Groovy, and PowerShell language support ([d4472c5](https://github.com/Kehl-io/nestweaver/commit/d4472c584b81b84528eca76d54396b328cafb8ad))
* **parser:** enrich symbol extraction with constants, properties, types, and expanded queries ([201c27d](https://github.com/Kehl-io/nestweaver/commit/201c27d67b7a292f29e3fdbfc405f015518c2298))
* persisted graph_generation (P0.2) + ZSTD response cache (F16) ([283e352](https://github.com/Kehl-io/nestweaver/commit/283e352fa37b4f7aafc7d951ad989571f7174e0a))
* **proto:** add nestweaver-proto crate with daemon gRPC service definition ([b6d8c11](https://github.com/Kehl-io/nestweaver/commit/b6d8c1192be0c0730483efbb434edefe24091ea0))
* **proto:** typed protobuf messages for 6 hot-path RPCs ([3165186](https://github.com/Kehl-io/nestweaver/commit/316518643f80ad55519ae91f3b070c49b5faa01d))
* **resolver:** add file-level IMPORTS edges for every resolved import ([7ce74dc](https://github.com/Kehl-io/nestweaver/commit/7ce74dcfa7ee49296fc0554aedafd64963086fda))
* **resolver:** add monorepo workspace package and tsconfig path alias resolution ([2eff955](https://github.com/Kehl-io/nestweaver/commit/2eff955fe63bc7e1970f9f8bc1665de410a93a38))
* **resolver:** create IMPORTS edges from resolved import references ([5e65cf5](https://github.com/Kehl-io/nestweaver/commit/5e65cf5314617a465b8a2b451201a6f82c8ae4ec))
* **schema:** add Symbol.end_line spanning a symbol's full source range (P0.1) ([45abd76](https://github.com/Kehl-io/nestweaver/commit/45abd764fe51a95b32ec41591fe509e87119e840))
* **schema:** add USES and ACCESSES edge types with PPR weighting and workspace resolution ([8ab7c21](https://github.com/Kehl-io/nestweaver/commit/8ab7c21a57a00e2ad3870569b11d0f5efc212abb))
* **store:** add graph_generation counter and watcher shared-store support ([d9bc01d](https://github.com/Kehl-io/nestweaver/commit/d9bc01d8416aa6fdd348a302cd2d31be865aac55))
* **store:** add Project edge types and read/write methods ([12fd7e3](https://github.com/Kehl-io/nestweaver/commit/12fd7e367dffaec72b114f26a68302a933739cd3))
* **store:** add Project nodes and edges to unified PPR graph scope ([4b3966c](https://github.com/Kehl-io/nestweaver/commit/4b3966c2642f9044a597c60908e8ea09a9379bca))
* **store:** add upsert helpers for idempotent project materialization ([1c24c4f](https://github.com/Kehl-io/nestweaver/commit/1c24c4ffaaab90a1f4c733003c26985d72b574dd))
* **store:** BM25 pseudo-relevance feedback (PRF) (F7) ([a950cac](https://github.com/Kehl-io/nestweaver/commit/a950cac348c8678d34de899eb99b7a79109d6391))
* **store:** dynamic PPR with query-type-aware alpha and edge weighting ([55123a3](https://github.com/Kehl-io/nestweaver/commit/55123a3d062c3eb091a81fca716e300d14587877))
* **store:** trigram-accelerated regex_search + count_patterns (F3, F4) ([efaa376](https://github.com/Kehl-io/nestweaver/commit/efaa376ec7aad2bcda90af809ff6b86a7fe8761e))
* **vscode:** add CodeLens, [@nestweaver](https://github.com/nestweaver) chat participant, status bar, and graph enrichment ([fb4699b](https://github.com/Kehl-io/nestweaver/commit/fb4699b6ab3dd8caaadb42c35b9460cd261e0d7d))
* **wasm:** add nestweaver-wasm crate, msgpack export, and snapshot endpoint ([c94cd38](https://github.com/Kehl-io/nestweaver/commit/c94cd3842027181515026493cc6e14e6e1ae9447))
* **wasm:** build WASM binary and wire worker/bridge to real wasm-bindgen API ([afb466f](https://github.com/Kehl-io/nestweaver/commit/afb466fd2ed9b1ce860aa2b4d86b43c2d250bcf1))
* **web:** add --watch flag for live re-indexing and /api/v1/version endpoint ([e3d14be](https://github.com/Kehl-io/nestweaver/commit/e3d14be5505e17183c07c00e6d1c939a22e04b54))
* **web:** add d3-force-3d layout worker and useForceLayout hook ([0e4e72e](https://github.com/Kehl-io/nestweaver/commit/0e4e72e97e697e30df82a093676b8f22e4893686))
* **web:** add edge gradients, keyboard graph navigation, and node drag ([8c7e4a5](https://github.com/Kehl-io/nestweaver/commit/8c7e4a54c6950dd809c2753b45e619d1029b59d0))
* **web:** add edge particles, accessible node list view, and view mode toggle ([34d9c99](https://github.com/Kehl-io/nestweaver/commit/34d9c99ab160f24876b79a26f43341e540da5a5c))
* **web:** add glassmorphism, navigation history, URL deep-linking, reduced effects toggle ([4018d75](https://github.com/Kehl-io/nestweaver/commit/4018d75e838c4dbe7ab6b9d4e9456dd4331387b5))
* **web:** add node labels for seed, selected, and hovered nodes ([8df07a4](https://github.com/Kehl-io/nestweaver/commit/8df07a42810f409112be295d5bbe51abba2ef966))
* **web:** add Obsidian-style graph polish — animated settling, always-visible labels, click-to-focus ([76e28f5](https://github.com/Kehl-io/nestweaver/commit/76e28f544b92f54f7a2655b90491b5523399f2cd))
* **web:** add R3F packages and graphDataSlice + useGraphBridge data layer ([0b298cd](https://github.com/Kehl-io/nestweaver/commit/0b298cd8feed3dc287ea45519eb069c2c3dcb8cc))
* **web:** add R3F renderer core — GraphCanvas, NodeInstanceMesh, EdgeInstanceMesh, GPU picking ([59403d3](https://github.com/Kehl-io/nestweaver/commit/59403d31a01f1195c91ab674c9145e1581e9d5a8))
* **web:** add visual effects — breathing, glow, bloom, hover interactions ([464e079](https://github.com/Kehl-io/nestweaver/commit/464e07917011ae69e5a4be92e6baeaa0404a7940))
* **web:** add WASM engine bridge, snapshot sync, and engine mode toggle ([7906319](https://github.com/Kehl-io/nestweaver/commit/790631988cdee53b6c39b3c8dd50902937ce6769))
* **web:** implement SemanticZoom camera bridge and CommunityOverlay with 3D hulls ([48141bb](https://github.com/Kehl-io/nestweaver/commit/48141bbc5e3aeb700a5244cc5b9ef1ff63555b25))
* **web:** migrate auxiliary components and remove Sigma.js dependency ([a9afa1c](https://github.com/Kehl-io/nestweaver/commit/a9afa1c8fc0afba22fe862a243dca97edbacd0cb))
* **web:** migrate GraphPanel and mode hooks from Sigma.js to R3F ([18fcc85](https://github.com/Kehl-io/nestweaver/commit/18fcc85c6a4226085710ea4d7332d96a71ddd134))
* **web:** wire GlassPanel into panels and add impact ripple on selection ([b755127](https://github.com/Kehl-io/nestweaver/commit/b75512781b3a634a4c4dbf717da5a58fb83a3746))
* **web:** wire WASM engine end-to-end, fix navigation history, fix GlassPanel cursor light ([cec096e](https://github.com/Kehl-io/nestweaver/commit/cec096eebe4622f5cfa3b634aa5412f162fcc374))


### Bug Fixes

* --force re-index idempotency + broken-links surfaces unresolved wikilinks (QA) ([bec3d12](https://github.com/Kehl-io/nestweaver/commit/bec3d128e35c52507ec509de9897e95521b1abf6))
* add --config to read-only commands, EdgeType PPR classification, parallel parsing with rayon ([3c3392d](https://github.com/Kehl-io/nestweaver/commit/3c3392dd371bcba63f20ea1c0655cbd3915cd102))
* add generation field to SSE events and update GPU picking docs ([fc26c87](https://github.com/Kehl-io/nestweaver/commit/fc26c87995670c934aa9d0c8ee09af4bfbd19f10))
* add missing MCP schema params, fix timezone parsing, extract shared recency utils ([3ba9be5](https://github.com/Kehl-io/nestweaver/commit/3ba9be5a84e451d7958199324b700c1e74d6a074))
* address all code review low and nit findings ([03684dd](https://github.com/Kehl-io/nestweaver/commit/03684dd457b3d84ebf86d7618d84a48fa9ddef2e))
* address all remaining code review findings (14 fixes) ([a6e6777](https://github.com/Kehl-io/nestweaver/commit/a6e6777f0f1e262003667b5f0236e33d40bed6b6))
* address code review findings (12 fixes) ([b8c2e85](https://github.com/Kehl-io/nestweaver/commit/b8c2e857f1f22f9eb895716ae59e6000a694e150))
* address review findings (hook command, install URLs, JSON safety, CodeLens caching) ([428f2c3](https://github.com/Kehl-io/nestweaver/commit/428f2c3ef56ce9a8b0ca953089c908088b04d661))
* affected-tests reaches Jest/Vitest tests + consistent not-found exit codes (QA) ([dd0d48c](https://github.com/Kehl-io/nestweaver/commit/dd0d48cb4b545dbf42d996520be694b24c2ba122))
* auto-populate Tantivy after brain add/refresh, fix remaining user issues ([7ab2872](https://github.com/Kehl-io/nestweaver/commit/7ab2872152a89806477a6641936a2a36745e410f))
* auto-populate Tantivy after brain add/refresh, implement wiki refresh timer, fix WAL flush ([2f1c168](https://github.com/Kehl-io/nestweaver/commit/2f1c16857103c707bb69980531e402621d14ff95))
* **bench:** add intent parameter to brain benchmark ([bbd2d18](https://github.com/Kehl-io/nestweaver/commit/bbd2d185eaa9b77cdb19a13170565c4de4c3518b))
* brain_status last_indexed, clusters exit code + adaptive resolution, get_summary diagnostics ([8e9540b](https://github.com/Kehl-io/nestweaver/commit/8e9540ba4ace42e23464071b9502d46b993356dc))
* **ci:** add --allow-multiple-definition for aarch64-linux release builds ([00902cc](https://github.com/Kehl-io/nestweaver/commit/00902cc098df0bd9794e657822264422116cbffd))
* **ci:** add build deps and lbug cache warming to release build jobs ([b82ca97](https://github.com/Kehl-io/nestweaver/commit/b82ca97ca58f5e73e491e0d07cc82427d3140a1c))
* **ci:** add cargo build step before tests for lbug prebuilt download ([b189912](https://github.com/Kehl-io/nestweaver/commit/b189912338c1b714a565d5b5376269ee1769175a))
* **ci:** add linker config to clippy job and make audit advisory (non-blocking) ([d5ffaf2](https://github.com/Kehl-io/nestweaver/commit/d5ffaf2128275d9a67ad4bf2b61d846047244c06))
* **ci:** add protobuf-compiler to CI, fix rustfmt formatting ([7d0c617](https://github.com/Kehl-io/nestweaver/commit/7d0c617f60f484251438c82e5631afa0910a3838))
* **ci:** build nestweaver-store first to cache lbug prebuilt before full workspace build ([3e50674](https://github.com/Kehl-io/nestweaver/commit/3e50674853a51434a820e10959203097237cb200))
* **ci:** build test targets to ensure lbug library is available for test linking ([1173695](https://github.com/Kehl-io/nestweaver/commit/1173695706c331e3bb227e795673a22a4320a69a))
* **ci:** configure release-please for cargo workspace and update repo URLs to Kehl-io ([f6e7e3c](https://github.com/Kehl-io/nestweaver/commit/f6e7e3cf46a48ce12f41747c748c4909986bc9c6))
* **ci:** configure release-please to bump Cargo.toml workspace version automatically ([2d15106](https://github.com/Kehl-io/nestweaver/commit/2d15106fe3b9a52acaa7a59b3bb2ad803cd8d813))
* **ci:** install cmake and g++ for lbug native library build ([146be75](https://github.com/Kehl-io/nestweaver/commit/146be75e38dc5b2de2884f83d34352b78566f711))
* **ci:** install g++ cross-compiler for aarch64-linux release builds ([19ac794](https://github.com/Kehl-io/nestweaver/commit/19ac794767aff49e08a4d4129d059ee9ed7ee3db))
* **ci:** pre-download liblbug before build (LadybugDB recommended pattern) ([6eab138](https://github.com/Kehl-io/nestweaver/commit/6eab138352238cd35019c3e101d35e67037830b1))
* **ci:** resolve clippy lints and add NESTWEAVER_NO_DAEMON to CI test/coverage jobs ([a257b88](https://github.com/Kehl-io/nestweaver/commit/a257b8880cdeac6989c7224795a719b94464f3e2))
* **ci:** retry build after lbug prebuilt download race condition ([a0752d7](https://github.com/Kehl-io/nestweaver/commit/a0752d7c5759da67bfe5af7b107c5bef71deaac9))
* **ci:** run cargo build before clippy to trigger lbug prebuilt download ([1e83655](https://github.com/Kehl-io/nestweaver/commit/1e83655a6a524f1fe625841e3531e28725d5ce85))
* **ci:** show full build output for lbug debugging ([a08dbae](https://github.com/Kehl-io/nestweaver/commit/a08dbae8d5441a940308c0cd413afa41c284448f))
* **ci:** simplify release-please config and document required repo permissions ([1c8ba16](https://github.com/Kehl-io/nestweaver/commit/1c8ba166542f099131660644bb2173472e8098aa))
* **ci:** switch release-please to simple type for workspace.package.version compatibility ([30461cc](https://github.com/Kehl-io/nestweaver/commit/30461cc10d2f047f65bfbb6bfbd7ce4ddc65290d))
* **ci:** use LBUG_BUILD_FROM_SOURCE for release builds (reliable cross-platform) ([2bbf192](https://github.com/Kehl-io/nestweaver/commit/2bbf192af945d507cb2feedfbfd5c38deba1a424))
* **ci:** warm lbug cache for target architecture in release builds ([0c51629](https://github.com/Kehl-io/nestweaver/commit/0c51629063377141b06c6c1ebffd5de6f2c9a565))
* CLI alias resolver, SIGTERM handling, clusters exit code, brain status timestamps ([fb036eb](https://github.com/Kehl-io/nestweaver/commit/fb036eb340cce95d57978829b02a41176ebe4eca))
* **cli:** auto-wire manifests path in brain watch for manifest auto-refresh ([93a94b1](https://github.com/Kehl-io/nestweaver/commit/93a94b112bb3db69d4e16abb7a0682438f8c75fa))
* **cli:** collapse nested if to satisfy clippy::collapsible_if ([b59c3b4](https://github.com/Kehl-io/nestweaver/commit/b59c3b4252b4129c95b9588b4495b725fe0b416f))
* **client:** correct daemon spawn arg order and increase socket timeout to 5s ([745b46a](https://github.com/Kehl-io/nestweaver/commit/745b46a458a79b7d10302acbe2b256e75443bb4c))
* **client:** fix tonic UDS client connection for 0.13 ([6855634](https://github.com/Kehl-io/nestweaver/commit/685563433f8558e54fe3a34661980daa713901a9))
* **cli:** match --repo filter against repo display name, not just file path ([5db4215](https://github.com/Kehl-io/nestweaver/commit/5db421503d2e73c97481af12d4984fa75f2d408d))
* **cli:** restore --allow-writes flag on setup command ([d08e936](https://github.com/Kehl-io/nestweaver/commit/d08e9367445c6072c4bb6b2e997bdc5063a41e81))
* **cli:** thread --token-budget through project-context command ([d6a2136](https://github.com/Kehl-io/nestweaver/commit/d6a2136d492f3c0d6285396377e397bb0289d9d1))
* **cli:** write Claude Code MCP config to .mcp.json instead of .claude/settings.json ([2cc75cd](https://github.com/Kehl-io/nestweaver/commit/2cc75cd755eada04b9f0dcd2342918c576a92773))
* **daemon:** catch SIGTERM for graceful shutdown with socket/pidfile cleanup ([fb621a2](https://github.com/Kehl-io/nestweaver/commit/fb621a27ba75f02445dd9cbd6eb6c727ac9661c5))
* **daemon:** graceful shutdown via signal channel, open DB with write access, spawn_blocking for dispatch ([ccaf96c](https://github.com/Kehl-io/nestweaver/commit/ccaf96c86d1f8d0ebffb8c78e131555055d26683))
* **daemon:** use _with_store index variants to avoid DB lock re-acquisition ([1754e93](https://github.com/Kehl-io/nestweaver/commit/1754e9345fe93099efd437bf2b588d094826652e))
* **engine:** add timeout and EOF detection to MCP client to prevent wiki_sources hang ([63efb37](https://github.com/Kehl-io/nestweaver/commit/63efb372db8fe6e8dfe2249362b42e28a56c4a5b))
* **engine:** align sidecar paths between snapshot and index for pagerank/manifests ([a39de32](https://github.com/Kehl-io/nestweaver/commit/a39de32f3fba2bc01f7378844c1f4266bfce8922))
* **engine:** boost project-scoped content in PPR ranking for project_context queries ([5bcebeb](https://github.com/Kehl-io/nestweaver/commit/5bcebebabcf0e6e6a420262ee4dd5380bf0281aa))
* **engine:** clean existing project edges before re-materialization ([7516162](https://github.com/Kehl-io/nestweaver/commit/7516162e5676824a5037be40da678095344bcc55))
* **engine:** correct interaction memory implementation per research alignment ([a4b4985](https://github.com/Kehl-io/nestweaver/commit/a4b4985698089c071e2b68a36264d38becd2849a))
* **engine:** fix McpClient BufReader recreation and add notification skipping ([bde2ec3](https://github.com/Kehl-io/nestweaver/commit/bde2ec316701b8b3d18796f770622dcd0fadfc28))
* **engine:** improve dead code detection accuracy with IMPORTS edge traversal and entry point coverage ([b7bd060](https://github.com/Kehl-io/nestweaver/commit/b7bd060b512fcbc4c51c8ab78ccf1daca62ef6c4))
* **engine:** limit cluster summaries to top-50 largest, skip singletons ([0a7f777](https://github.com/Kehl-io/nestweaver/commit/0a7f777dc2e866353e561c9d0ab65c656375e5b9))
* **engine:** reduce dead code false positives with type exclusion, dedup, and manifest entry points ([a2f5431](https://github.com/Kehl-io/nestweaver/commit/a2f5431701b250de1d071ba80160a3c0a8c82539))
* **engine:** robust MCP client with timeout, poisoning, reuse, and configurable timeout_secs ([18c04e8](https://github.com/Kehl-io/nestweaver/commit/18c04e8cdaf23b731039facc6a9f94975d73c778))
* **engine:** use atomic writes for extension store sidecar ([0acfcd8](https://github.com/Kehl-io/nestweaver/commit/0acfcd8759b2d300f16092533f9619196c5d8bae))
* **engine:** wire project alias resolution through extension sidecar ([ae8b7f4](https://github.com/Kehl-io/nestweaver/commit/ae8b7f468f1286156ea9c45fe693670172a665f8))
* **grpc:** increase message size limit to 64MB for large responses (dead_code, clusters) ([3504d87](https://github.com/Kehl-io/nestweaver/commit/3504d87faed9e0df1472e3f7dcf42ab54e2d6cdf))
* hash-based instance ID to prevent socket path collisions and length overflow ([9639ee0](https://github.com/Kehl-io/nestweaver/commit/9639ee0dd9c89b62f2c64d8822f814a6db06df8e))
* hide deprecated --allow-writes flag from setup CLI help ([8c57598](https://github.com/Kehl-io/nestweaver/commit/8c5759818eb1f1d7d194b05230fb5f9882b9b4f7))
* **mcp,cli:** wire alias sidecar into brain_context for automatic seed resolution ([4273cf9](https://github.com/Kehl-io/nestweaver/commit/4273cf9f6061ae310a22db8e8268961196e2c354))
* **mcp:** align client protocol version with server ([859b11f](https://github.com/Kehl-io/nestweaver/commit/859b11ffdff216f6d07210a690cbd81a6cb99e91))
* **mcp:** correct project UID lookup in project_context tool ([93a8192](https://github.com/Kehl-io/nestweaver/commit/93a8192c8def0b91e3ab131fcb5a069b443005da))
* **mcp:** resolve ambiguous symbol names and repo display-name filter ([47196c1](https://github.com/Kehl-io/nestweaver/commit/47196c1257007b3bdfe33baa12c9bd39a5712a0f))
* **mcp:** resolve vault display names in vaults filter ([de25f50](https://github.com/Kehl-io/nestweaver/commit/de25f50699441a189ad74c3f1d01ae73e81df545))
* **mcp:** strip seeds array from default response to respect token budget ([6caf8f8](https://github.com/Kehl-io/nestweaver/commit/6caf8f885c705b9decc09e1a4511157719905387))
* **mcp:** tighten token budget with serialization-based final pass and relevance cost ([0f207b8](https://github.com/Kehl-io/nestweaver/commit/0f207b8e7c50e5880bab554d8b1e87ea82222fef))
* **mcp:** update tool count assertion for get_summary tool ([ede630a](https://github.com/Kehl-io/nestweaver/commit/ede630a48988aba66f22e028b9e111d13c331200))
* **mcp:** use ProjectContext intent as default for project_context tool ([65babbe](https://github.com/Kehl-io/nestweaver/commit/65babbef482852914b7b59cf1b7764436a66718f))
* **mcp:** validate hybrid search weights and clamp to non-negative ([62a3ab2](https://github.com/Kehl-io/nestweaver/commit/62a3ab2732cf501030d6731ef7476ccedccba0b5))
* **parser:** improve entry point detection for React, Next.js, and frontend frameworks ([ef9dd13](https://github.com/Kehl-io/nestweaver/commit/ef9dd13f9a775dd126ccc513b66803bcd1f35428))
* **parser:** use TSX grammar for .tsx files to fix JSX parse failures ([042f6ee](https://github.com/Kehl-io/nestweaver/commit/042f6ee5d9e18722dec009bbe1627726f5245a59))
* regex line numbers + install-hook dry-run delta + multi-handler coverage (QA) ([c34bc1d](https://github.com/Kehl-io/nestweaver/commit/c34bc1d0737ecaa85ff8d36a0e2119110aaac465))
* remove duplicate PID write, fix brain_add_source for plain markdown dirs, implement daemon restart ([587698d](https://github.com/Kehl-io/nestweaver/commit/587698def37bd90951e600fc6c173c5a1631a573))
* remove stale --allow-mcp-add-sources references from tool descriptions and setup configs ([1038439](https://github.com/Kehl-io/nestweaver/commit/10384397515519eec03c0429d2066d42f0be3d2e))
* remove unused variables in autostart error path ([b36c0be](https://github.com/Kehl-io/nestweaver/commit/b36c0bea6cd13266f603072789481c518d5422cb))
* repo_display_name in materialize, --db on list-links, positional watch, --repo filter on impact ([efbaeee](https://github.com/Kehl-io/nestweaver/commit/efbaeeec9b3dcb660b22a14a0fea273b210bbcca))
* resolve db from --config on brain read commands (Bug [#19](https://github.com/Kehl-io/nestweaver/issues/19)) ([e25c00e](https://github.com/Kehl-io/nestweaver/commit/e25c00e9c53d08c5561485dd49cb275bb4d47613))
* restore project-context results, reject wiki fetch errors, restore CLI subcommands ([47031e1](https://github.com/Kehl-io/nestweaver/commit/47031e1c3328356c083273251acc791cae4e5b45))
* restore render_cost, add --config to all commands, bump version to 0.9.0 ([4ce7f3b](https://github.com/Kehl-io/nestweaver/commit/4ce7f3bd77f950b4252b8ab287b8c9873c54478e))
* **schema:** add ProjectIncludesNote to EdgeType enum for completeness ([4b702b4](https://github.com/Kehl-io/nestweaver/commit/4b702b4f320ee57f4fecdcfb026275107a22af25))
* **store:** add missing PROJECT rel tables and confidence column to schema ([fc2c55d](https://github.com/Kehl-io/nestweaver/commit/fc2c55ddd1865fd9ea6c3fd46a2b3c7dfd9069bf))
* **store:** add missing USES and ACCESSES rel tables to schema bootstrap ([6ca9bbf](https://github.com/Kehl-io/nestweaver/commit/6ca9bbf4da0cbe1e55e16fabfec6aaff6545fad7))
* **store:** add read-only Tantivy mode to prevent writer lock blocking searches ([1ecb7ec](https://github.com/Kehl-io/nestweaver/commit/1ecb7ec449ec15afd5497998bb0fcd5e470ac8db))
* **store:** deduplicate project nodes by name on upsert, correct MCP token budget measurement ([340a143](https://github.com/Kehl-io/nestweaver/commit/340a143bc77a6472244e464e416ca566bc1a4397))
* **store:** run schema migrations on open() for v0.7 DB compatibility ([fb5e300](https://github.com/Kehl-io/nestweaver/commit/fb5e3004942c248306212bed7572b4b13e9fab3f))
* **store:** use asymmetric edge weighting in PPR (0.3x for reverse edges) ([5d783d0](https://github.com/Kehl-io/nestweaver/commit/5d783d0deeeccd941071f6cba4ae063f19335a4b))
* **store:** use parameterized queries for project edge lookups ([aa7beba](https://github.com/Kehl-io/nestweaver/commit/aa7beba76ec513fdc016c0a04af51243acb62a3d))
* **store:** use SYMBOL_COLUMNS in update_symbol_embedding query ([607d0fa](https://github.com/Kehl-io/nestweaver/commit/607d0fabd6958e62e805afe52ff33eca6a41237a))
* surface project member notes in project_context (Bug [#12](https://github.com/Kehl-io/nestweaver/issues/12)) ([38c9414](https://github.com/Kehl-io/nestweaver/commit/38c941408eed4ceaa011613abddffb86ed9a6876))
* **ui:** truncate labels at overview zoom instead of hiding them ([41d2db1](https://github.com/Kehl-io/nestweaver/commit/41d2db10b60c3cb4a3eadfdfbb3e0924c5b51ab8))
* update stale daemonize references to daemonize2 in comments ([ebb6bee](https://github.com/Kehl-io/nestweaver/commit/ebb6bee738bb21bf69c31579e6e513ad46662bfc))
* watcher lock detection, daemon log rotation, actionable error messages ([6f0fd50](https://github.com/Kehl-io/nestweaver/commit/6f0fd503e7e46f1a511aa482eca1c8ae0db462a2))
* **watcher:** remove stale title→UID mapping on note rename before adding new title ([0c86af1](https://github.com/Kehl-io/nestweaver/commit/0c86af1488c6333341d332c553a7e813c9358e24))
* **web:** fix E2E test assertions and CI build order for frontend embedding ([a2f2269](https://github.com/Kehl-io/nestweaver/commit/a2f22699f6e09be9d0bb481b8be522a0bb187c61))
* **web:** fix edge rendering with depthTest disabled for visibility ([d4bc6d9](https://github.com/Kehl-io/nestweaver/commit/d4bc6d900ea6bcb47845a2d66cef4f33184adc37))
* **web:** replace LineSegments with instanced quads for visible edge rendering ([f036a6a](https://github.com/Kehl-io/nestweaver/commit/f036a6a61437b014500017d77de7e15d83eb91fb))
* **web:** resolve TypeScript compilation errors ([bf67137](https://github.com/Kehl-io/nestweaver/commit/bf67137c99404d4448c1e2b410359e839bae29c9))
* **web:** run force layout to completion before rendering — no more flying nodes ([6cc0780](https://github.com/Kehl-io/nestweaver/commit/6cc07803039a00d6fe85a0aa5660a45817da67a5))
* **web:** strip Symbol/ prefix from kind in color lookup ([c488c28](https://github.com/Kehl-io/nestweaver/commit/c488c28281f1ffda15fa94c6e90a4874eb55503d))
* **web:** transparent dark logo background and theme-aware TopBar ([92dfff5](https://github.com/Kehl-io/nestweaver/commit/92dfff514d7ba4dbf39a2dcf968a356166972b6f))


### Performance Improvements

* **daemon:** skip Tantivy reindex after code repo indexing (Tantivy only indexes notes) ([b375e40](https://github.com/Kehl-io/nestweaver/commit/b375e4071d0f52fac34efe11a1e858c7312b604a))
* **engine:** tiered change detection for faster incremental indexing ([ca0f4f4](https://github.com/Kehl-io/nestweaver/commit/ca0f4f4d50ced1568b227e46e1c550da97a36273))
* **index:** defer PageRank computation to first query (lazy evaluation) ([b7b044c](https://github.com/Kehl-io/nestweaver/commit/b7b044c43f50dd351ed6e840b3ebfdab6e5c8323))
* **index:** parallelize markdown note parsing with rayon ([766f82e](https://github.com/Kehl-io/nestweaver/commit/766f82e5f82bfc76703a49db7857c69e2fc8f011))
* **pagerank:** add warm-start support for faster convergence after incremental updates ([c54a429](https://github.com/Kehl-io/nestweaver/commit/c54a4291e1d3d8de927200033e706a9226fb6713))
* **store:** bulk DETACH DELETE for file symbols instead of per-UID queries ([96b2fd3](https://github.com/Kehl-io/nestweaver/commit/96b2fd36d46d1336ea8d026ccb0dee296056ed53))
* **store:** wrap bulk index writes in transactions for 12x speedup ([0422b43](https://github.com/Kehl-io/nestweaver/commit/0422b43481c2ba3c82ba3518a01ab744d3275bcc))
* **tantivy:** update search index after daemon indexing operations ([da90564](https://github.com/Kehl-io/nestweaver/commit/da90564fa6a112629fb75d1e9815672dd7ad515f))
* **watcher:** bidirectional map for O(1) wikilink title lookup updates on rename ([e173612](https://github.com/Kehl-io/nestweaver/commit/e17361201a8cf9be0273affb96e0e14068e8a502))
* **watcher:** cache wikilink title lookup across batch, avoid per-note list_notes query ([5137d87](https://github.com/Kehl-io/nestweaver/commit/5137d871983375ba7f29bb60e2738aab19aace74))

## [0.11.0](https://github.com/Kehl-io/nestweaver/compare/nestweaver-v0.10.0...nestweaver-v0.11.0) (2026-05-29)


### Features

* agent guidance — hard rules in guides + subagent hook (F14, F15) ([0f1e9a2](https://github.com/Kehl-io/nestweaver/commit/0f1e9a2de2106bba5a3d81852f7b81cca3879f8a))
* **algorithms:** add impact analysis BFS and substring search ([54164e0](https://github.com/Kehl-io/nestweaver/commit/54164e07e9fb9ce79345dedbd6ac6dd1ae2c9a40))
* **algorithms:** create nestweaver-algorithms crate with InMemoryGraph and PPR ([d3d2941](https://github.com/Kehl-io/nestweaver/commit/d3d294134ffa6ea0fa770c2d08562070267a6836))
* API contract graph — Contract nodes, IMPLEMENTS edges, drift (F2-core) ([70fd961](https://github.com/Kehl-io/nestweaver/commit/70fd9616929d5e124d0f95d82d5e681f4898518b))
* brain.* document-graph tools (F9) ([f095275](https://github.com/Kehl-io/nestweaver/commit/f0952759762f559836708d1e82c3b24db681be42))
* **engine:** add read_symbols — symbol-window source reads (F5) ([2759894](https://github.com/Kehl-io/nestweaver/commit/2759894df248da9c99c46d70dc35d8167e635a87))
* **engine:** affected_tests — static RTS for PR test selection (F13) ([0965cbd](https://github.com/Kehl-io/nestweaver/commit/0965cbde7db2d7962642a7c03fed6cc853373622))
* **engine:** finish agent feedback loop — TerminalSuccess + interactions show (F1) ([cfd0120](https://github.com/Kehl-io/nestweaver/commit/cfd0120d8ffbda88faea783ee1954de69c13d1a8))
* **engine:** inline high-confidence result bodies (F8) ([6543f72](https://github.com/Kehl-io/nestweaver/commit/6543f720737eb8522f984f6dd7dd1fd06807f706))
* **engine:** investigate bundle primitive (F10) ([03f765e](https://github.com/Kehl-io/nestweaver/commit/03f765ec5233bf3ac8f93a1049330d184ddf6c92))
* **engine:** lightweight result reranker (F17) ([55bc2f8](https://github.com/Kehl-io/nestweaver/commit/55bc2f8b1bca17301a214bcbd0ccc6b692470a43))
* **engine:** per-path dampen/boost ranking priors (F6) ([c183679](https://github.com/Kehl-io/nestweaver/commit/c183679cba79011dba4517a7a784a9363b2fc278))
* **engine:** retrieval-quality eval harness (P0.3) ([be5955f](https://github.com/Kehl-io/nestweaver/commit/be5955f86f99fea79bbceaf1e1a3e41b42ccd966))
* git-activity-dampened CodeRank (F12) ([61faf2d](https://github.com/Kehl-io/nestweaver/commit/61faf2d26e912d4c208082955ac4c35e3c34888a))
* memory-bank semantics — typed edges, lint, consolidate, related (F11) ([8d35b37](https://github.com/Kehl-io/nestweaver/commit/8d35b37d552223d3a7a17f8b125c6134a7c4523f))
* next-gen R3F web UI, algorithms/WASM crates, and v0.9.1 retrieval quality + eval harness ([028d62f](https://github.com/Kehl-io/nestweaver/commit/028d62f0eb5de29ad112c6a309995087143ce604))
* persisted graph_generation (P0.2) + ZSTD response cache (F16) ([283e352](https://github.com/Kehl-io/nestweaver/commit/283e352fa37b4f7aafc7d951ad989571f7174e0a))
* **schema:** add Symbol.end_line spanning a symbol's full source range (P0.1) ([45abd76](https://github.com/Kehl-io/nestweaver/commit/45abd764fe51a95b32ec41591fe509e87119e840))
* **store:** add graph_generation counter and watcher shared-store support ([d9bc01d](https://github.com/Kehl-io/nestweaver/commit/d9bc01d8416aa6fdd348a302cd2d31be865aac55))
* **store:** BM25 pseudo-relevance feedback (PRF) (F7) ([a950cac](https://github.com/Kehl-io/nestweaver/commit/a950cac348c8678d34de899eb99b7a79109d6391))
* **store:** trigram-accelerated regex_search + count_patterns (F3, F4) ([efaa376](https://github.com/Kehl-io/nestweaver/commit/efaa376ec7aad2bcda90af809ff6b86a7fe8761e))
* **wasm:** add nestweaver-wasm crate, msgpack export, and snapshot endpoint ([c94cd38](https://github.com/Kehl-io/nestweaver/commit/c94cd3842027181515026493cc6e14e6e1ae9447))
* **wasm:** build WASM binary and wire worker/bridge to real wasm-bindgen API ([afb466f](https://github.com/Kehl-io/nestweaver/commit/afb466fd2ed9b1ce860aa2b4d86b43c2d250bcf1))
* **web:** add --watch flag for live re-indexing and /api/v1/version endpoint ([e3d14be](https://github.com/Kehl-io/nestweaver/commit/e3d14be5505e17183c07c00e6d1c939a22e04b54))
* **web:** add d3-force-3d layout worker and useForceLayout hook ([0e4e72e](https://github.com/Kehl-io/nestweaver/commit/0e4e72e97e697e30df82a093676b8f22e4893686))
* **web:** add edge gradients, keyboard graph navigation, and node drag ([8c7e4a5](https://github.com/Kehl-io/nestweaver/commit/8c7e4a54c6950dd809c2753b45e619d1029b59d0))
* **web:** add edge particles, accessible node list view, and view mode toggle ([34d9c99](https://github.com/Kehl-io/nestweaver/commit/34d9c99ab160f24876b79a26f43341e540da5a5c))
* **web:** add glassmorphism, navigation history, URL deep-linking, reduced effects toggle ([4018d75](https://github.com/Kehl-io/nestweaver/commit/4018d75e838c4dbe7ab6b9d4e9456dd4331387b5))
* **web:** add node labels for seed, selected, and hovered nodes ([8df07a4](https://github.com/Kehl-io/nestweaver/commit/8df07a42810f409112be295d5bbe51abba2ef966))
* **web:** add Obsidian-style graph polish — animated settling, always-visible labels, click-to-focus ([76e28f5](https://github.com/Kehl-io/nestweaver/commit/76e28f544b92f54f7a2655b90491b5523399f2cd))
* **web:** add R3F packages and graphDataSlice + useGraphBridge data layer ([0b298cd](https://github.com/Kehl-io/nestweaver/commit/0b298cd8feed3dc287ea45519eb069c2c3dcb8cc))
* **web:** add R3F renderer core — GraphCanvas, NodeInstanceMesh, EdgeInstanceMesh, GPU picking ([59403d3](https://github.com/Kehl-io/nestweaver/commit/59403d31a01f1195c91ab674c9145e1581e9d5a8))
* **web:** add visual effects — breathing, glow, bloom, hover interactions ([464e079](https://github.com/Kehl-io/nestweaver/commit/464e07917011ae69e5a4be92e6baeaa0404a7940))
* **web:** add WASM engine bridge, snapshot sync, and engine mode toggle ([7906319](https://github.com/Kehl-io/nestweaver/commit/790631988cdee53b6c39b3c8dd50902937ce6769))
* **web:** implement SemanticZoom camera bridge and CommunityOverlay with 3D hulls ([48141bb](https://github.com/Kehl-io/nestweaver/commit/48141bbc5e3aeb700a5244cc5b9ef1ff63555b25))
* **web:** migrate auxiliary components and remove Sigma.js dependency ([a9afa1c](https://github.com/Kehl-io/nestweaver/commit/a9afa1c8fc0afba22fe862a243dca97edbacd0cb))
* **web:** migrate GraphPanel and mode hooks from Sigma.js to R3F ([18fcc85](https://github.com/Kehl-io/nestweaver/commit/18fcc85c6a4226085710ea4d7332d96a71ddd134))
* **web:** wire GlassPanel into panels and add impact ripple on selection ([b755127](https://github.com/Kehl-io/nestweaver/commit/b75512781b3a634a4c4dbf717da5a58fb83a3746))
* **web:** wire WASM engine end-to-end, fix navigation history, fix GlassPanel cursor light ([cec096e](https://github.com/Kehl-io/nestweaver/commit/cec096eebe4622f5cfa3b634aa5412f162fcc374))


### Bug Fixes

* --force re-index idempotency + broken-links surfaces unresolved wikilinks (QA) ([bec3d12](https://github.com/Kehl-io/nestweaver/commit/bec3d128e35c52507ec509de9897e95521b1abf6))
* add generation field to SSE events and update GPU picking docs ([fc26c87](https://github.com/Kehl-io/nestweaver/commit/fc26c87995670c934aa9d0c8ee09af4bfbd19f10))
* affected-tests reaches Jest/Vitest tests + consistent not-found exit codes (QA) ([dd0d48c](https://github.com/Kehl-io/nestweaver/commit/dd0d48cb4b545dbf42d996520be694b24c2ba122))
* regex line numbers + install-hook dry-run delta + multi-handler coverage (QA) ([c34bc1d](https://github.com/Kehl-io/nestweaver/commit/c34bc1d0737ecaa85ff8d36a0e2119110aaac465))
* resolve db from --config on brain read commands (Bug [#19](https://github.com/Kehl-io/nestweaver/issues/19)) ([e25c00e](https://github.com/Kehl-io/nestweaver/commit/e25c00e9c53d08c5561485dd49cb275bb4d47613))
* surface project member notes in project_context (Bug [#12](https://github.com/Kehl-io/nestweaver/issues/12)) ([38c9414](https://github.com/Kehl-io/nestweaver/commit/38c941408eed4ceaa011613abddffb86ed9a6876))
* **web:** fix edge rendering with depthTest disabled for visibility ([d4bc6d9](https://github.com/Kehl-io/nestweaver/commit/d4bc6d900ea6bcb47845a2d66cef4f33184adc37))
* **web:** replace LineSegments with instanced quads for visible edge rendering ([f036a6a](https://github.com/Kehl-io/nestweaver/commit/f036a6a61437b014500017d77de7e15d83eb91fb))
* **web:** run force layout to completion before rendering — no more flying nodes ([6cc0780](https://github.com/Kehl-io/nestweaver/commit/6cc07803039a00d6fe85a0aa5660a45817da67a5))
* **web:** strip Symbol/ prefix from kind in color lookup ([c488c28](https://github.com/Kehl-io/nestweaver/commit/c488c28281f1ffda15fa94c6e90a4874eb55503d))

## [0.10.0](https://github.com/Kehl-io/nestweaver/compare/nestweaver-v0.9.0...nestweaver-v0.10.0) (2026-05-28)


### Features

* **cli:** show declared projects from --config alongside materialized ones in list-projects ([f336f93](https://github.com/Kehl-io/nestweaver/commit/f336f9314027fe5e35a89a67c12dd814c8e81e57))


### Bug Fixes

* add --config to read-only commands, EdgeType PPR classification, parallel parsing with rayon ([3c3392d](https://github.com/Kehl-io/nestweaver/commit/3c3392dd371bcba63f20ea1c0655cbd3915cd102))
* brain_status last_indexed, clusters exit code + adaptive resolution, get_summary diagnostics ([8e9540b](https://github.com/Kehl-io/nestweaver/commit/8e9540ba4ace42e23464071b9502d46b993356dc))
* **ci:** configure release-please to bump Cargo.toml workspace version automatically ([2d15106](https://github.com/Kehl-io/nestweaver/commit/2d15106fe3b9a52acaa7a59b3bb2ad803cd8d813))
* **engine:** add timeout and EOF detection to MCP client to prevent wiki_sources hang ([63efb37](https://github.com/Kehl-io/nestweaver/commit/63efb372db8fe6e8dfe2249362b42e28a56c4a5b))
* **engine:** robust MCP client with timeout, poisoning, reuse, and configurable timeout_secs ([18c04e8](https://github.com/Kehl-io/nestweaver/commit/18c04e8cdaf23b731039facc6a9f94975d73c778))
* **mcp:** tighten token budget with serialization-based final pass and relevance cost ([0f207b8](https://github.com/Kehl-io/nestweaver/commit/0f207b8e7c50e5880bab554d8b1e87ea82222fef))
* restore render_cost, add --config to all commands, bump version to 0.9.0 ([4ce7f3b](https://github.com/Kehl-io/nestweaver/commit/4ce7f3bd77f950b4252b8ab287b8c9873c54478e))
* **store:** deduplicate project nodes by name on upsert, correct MCP token budget measurement ([340a143](https://github.com/Kehl-io/nestweaver/commit/340a143bc77a6472244e464e416ca566bc1a4397))

## [0.9.0](https://github.com/Kehl-io/nestweaver/compare/nestweaver-v0.8.0...nestweaver-v0.9.0) (2026-05-28)


### Features

* agent interaction memory — PPR bias from usage patterns ([3e568f6](https://github.com/Kehl-io/nestweaver/commit/3e568f638c09f6f2133731820bcd2048e1179e9b))
* **cli:** add --name flag for repo display name override ([52e1c05](https://github.com/Kehl-io/nestweaver/commit/52e1c05a6a20a1d529e27301e8ff2eb44d08be48))
* **engine:** add InteractionTracker with event recording, consolidation, and decay ([175b54c](https://github.com/Kehl-io/nestweaver/commit/175b54c530826d9fb03c3f51de4012e3d7e153ef))
* **engine:** expand brain_search queries with taxonomy aliases for better recall ([2eaa63b](https://github.com/Kehl-io/nestweaver/commit/2eaa63b9abc3a99399485b9362b2d9823558f434))
* **engine:** unify brain_search to return both vault notes and code symbols ([db07420](https://github.com/Kehl-io/nestweaver/commit/db07420e310ad86484531dc41e3bcfd9d10e954b))
* **mcp:** add interaction telemetry hooks to MCP tool dispatch ([207b4cc](https://github.com/Kehl-io/nestweaver/commit/207b4cc66c8de2c26b3dffc4f731f2aeb2f62cce))


### Bug Fixes

* **cli:** collapse nested if to satisfy clippy::collapsible_if ([b59c3b4](https://github.com/Kehl-io/nestweaver/commit/b59c3b4252b4129c95b9588b4495b725fe0b416f))
* **cli:** match --repo filter against repo display name, not just file path ([5db4215](https://github.com/Kehl-io/nestweaver/commit/5db421503d2e73c97481af12d4984fa75f2d408d))
* **engine:** correct interaction memory implementation per research alignment ([a4b4985](https://github.com/Kehl-io/nestweaver/commit/a4b4985698089c071e2b68a36264d38becd2849a))
* **engine:** limit cluster summaries to top-50 largest, skip singletons ([0a7f777](https://github.com/Kehl-io/nestweaver/commit/0a7f777dc2e866353e561c9d0ab65c656375e5b9))
* repo_display_name in materialize, --db on list-links, positional watch, --repo filter on impact ([efbaeee](https://github.com/Kehl-io/nestweaver/commit/efbaeeec9b3dcb660b22a14a0fea273b210bbcca))

## [0.8.0](https://github.com/Kehl-io/nestweaver/compare/nestweaver-v0.7.0...nestweaver-v0.8.0) (2026-05-28)


### Features

* **cli:** add --allow-writes flag to setup command ([62d06e2](https://github.com/Kehl-io/nestweaver/commit/62d06e2587470d5ce7d7b2adfee1cfecdb60f9af))
* **cli:** add --tools flag for MCP tool allowlisting ([9d3c419](https://github.com/Kehl-io/nestweaver/commit/9d3c4191e7a7ae42065230a2e64be43e79907be3))
* **cli:** expose materialize-projects and detect-implicit-projects as subcommands ([1c03b29](https://github.com/Kehl-io/nestweaver/commit/1c03b29fe0aea75c62637cd3e8a33e56b5a6378f))
* **cli:** restore materialize-projects and detect-implicit-projects subcommands ([a86c787](https://github.com/Kehl-io/nestweaver/commit/a86c7877e5f211e4884bf251e879e578fde089e0))
* **engine:** add .brainignore support for vault indexing exclusion patterns ([9effc18](https://github.com/Kehl-io/nestweaver/commit/9effc18f741d557520232232e72db31de4f32cfd))
* **engine:** add HTML-to-markdown conversion for wiki content ingestion ([28b071f](https://github.com/Kehl-io/nestweaver/commit/28b071f3f366925b44a18cc21790821228d9be43))
* **mcp:** add intent to project_context, tool allowlist, and section title indexing ([36b238e](https://github.com/Kehl-io/nestweaver/commit/36b238e22d07b89b7f45f058d640792f315e90a4))
* **mcp:** wire intent through brain_context and cache get_summary in sidecar ([626918b](https://github.com/Kehl-io/nestweaver/commit/626918b10e8347d15c179b8f3c9f3ae8d6254194))
* **parser:** add JSX component edges and confidence-aware dead code BFS ([965e4c7](https://github.com/Kehl-io/nestweaver/commit/965e4c74bcef917e24a252b753b6e611263933fa))
* **parser:** enrich symbol extraction with constants, properties, types, and expanded queries ([201c27d](https://github.com/Kehl-io/nestweaver/commit/201c27d67b7a292f29e3fdbfc405f015518c2298))
* **resolver:** add file-level IMPORTS edges for every resolved import ([7ce74dc](https://github.com/Kehl-io/nestweaver/commit/7ce74dcfa7ee49296fc0554aedafd64963086fda))
* **resolver:** add monorepo workspace package and tsconfig path alias resolution ([2eff955](https://github.com/Kehl-io/nestweaver/commit/2eff955fe63bc7e1970f9f8bc1665de410a93a38))
* **resolver:** create IMPORTS edges from resolved import references ([5e65cf5](https://github.com/Kehl-io/nestweaver/commit/5e65cf5314617a465b8a2b451201a6f82c8ae4ec))
* **schema:** add USES and ACCESSES edge types with PPR weighting and workspace resolution ([8ab7c21](https://github.com/Kehl-io/nestweaver/commit/8ab7c21a57a00e2ad3870569b11d0f5efc212abb))
* **store:** add upsert helpers for idempotent project materialization ([1c24c4f](https://github.com/Kehl-io/nestweaver/commit/1c24c4ffaaab90a1f4c733003c26985d72b574dd))


### Bug Fixes

* address all code review low and nit findings ([03684dd](https://github.com/Kehl-io/nestweaver/commit/03684dd457b3d84ebf86d7618d84a48fa9ddef2e))
* auto-populate Tantivy after brain add/refresh, fix remaining user issues ([7ab2872](https://github.com/Kehl-io/nestweaver/commit/7ab2872152a89806477a6641936a2a36745e410f))
* auto-populate Tantivy after brain add/refresh, implement wiki refresh timer, fix WAL flush ([2f1c168](https://github.com/Kehl-io/nestweaver/commit/2f1c16857103c707bb69980531e402621d14ff95))
* **bench:** add intent parameter to brain benchmark ([bbd2d18](https://github.com/Kehl-io/nestweaver/commit/bbd2d185eaa9b77cdb19a13170565c4de4c3518b))
* CLI alias resolver, SIGTERM handling, clusters exit code, brain status timestamps ([fb036eb](https://github.com/Kehl-io/nestweaver/commit/fb036eb340cce95d57978829b02a41176ebe4eca))
* **cli:** restore --allow-writes flag on setup command ([d08e936](https://github.com/Kehl-io/nestweaver/commit/d08e9367445c6072c4bb6b2e997bdc5063a41e81))
* **cli:** thread --token-budget through project-context command ([d6a2136](https://github.com/Kehl-io/nestweaver/commit/d6a2136d492f3c0d6285396377e397bb0289d9d1))
* **engine:** boost project-scoped content in PPR ranking for project_context queries ([5bcebeb](https://github.com/Kehl-io/nestweaver/commit/5bcebebabcf0e6e6a420262ee4dd5380bf0281aa))
* **engine:** improve dead code detection accuracy with IMPORTS edge traversal and entry point coverage ([b7bd060](https://github.com/Kehl-io/nestweaver/commit/b7bd060b512fcbc4c51c8ab78ccf1daca62ef6c4))
* **engine:** reduce dead code false positives with type exclusion, dedup, and manifest entry points ([a2f5431](https://github.com/Kehl-io/nestweaver/commit/a2f5431701b250de1d071ba80160a3c0a8c82539))
* **mcp:** correct project UID lookup in project_context tool ([93a8192](https://github.com/Kehl-io/nestweaver/commit/93a8192c8def0b91e3ab131fcb5a069b443005da))
* **mcp:** strip seeds array from default response to respect token budget ([6caf8f8](https://github.com/Kehl-io/nestweaver/commit/6caf8f885c705b9decc09e1a4511157719905387))
* **mcp:** use ProjectContext intent as default for project_context tool ([65babbe](https://github.com/Kehl-io/nestweaver/commit/65babbef482852914b7b59cf1b7764436a66718f))
* **parser:** improve entry point detection for React, Next.js, and frontend frameworks ([ef9dd13](https://github.com/Kehl-io/nestweaver/commit/ef9dd13f9a775dd126ccc513b66803bcd1f35428))
* **parser:** use TSX grammar for .tsx files to fix JSX parse failures ([042f6ee](https://github.com/Kehl-io/nestweaver/commit/042f6ee5d9e18722dec009bbe1627726f5245a59))
* restore project-context results, reject wiki fetch errors, restore CLI subcommands ([47031e1](https://github.com/Kehl-io/nestweaver/commit/47031e1c3328356c083273251acc791cae4e5b45))
* **store:** add missing PROJECT rel tables and confidence column to schema ([fc2c55d](https://github.com/Kehl-io/nestweaver/commit/fc2c55ddd1865fd9ea6c3fd46a2b3c7dfd9069bf))
* **store:** add missing USES and ACCESSES rel tables to schema bootstrap ([6ca9bbf](https://github.com/Kehl-io/nestweaver/commit/6ca9bbf4da0cbe1e55e16fabfec6aaff6545fad7))
* **store:** add read-only Tantivy mode to prevent writer lock blocking searches ([1ecb7ec](https://github.com/Kehl-io/nestweaver/commit/1ecb7ec449ec15afd5497998bb0fcd5e470ac8db))
* **store:** run schema migrations on open() for v0.7 DB compatibility ([fb5e300](https://github.com/Kehl-io/nestweaver/commit/fb5e3004942c248306212bed7572b4b13e9fab3f))


### Performance Improvements

* **store:** wrap bulk index writes in transactions for 12x speedup ([0422b43](https://github.com/Kehl-io/nestweaver/commit/0422b43481c2ba3c82ba3518a01ab744d3275bcc))

## [0.7.0](https://github.com/Kehl-io/nestweaver/compare/nestweaver-v0.6.0...nestweaver-v0.7.0) (2026-05-27)


### Features

* **engine:** add dead code detection via entry point reachability ([5f4221c](https://github.com/Kehl-io/nestweaver/commit/5f4221c81fa807f4a4ec6f6e8a321cf1a3e0b698))
* **engine:** add graph export to Cypher, GraphML, and Mermaid ([0a9e5f8](https://github.com/Kehl-io/nestweaver/commit/0a9e5f8e24b5b21795cb9a824f9f492a71267862))
* **engine:** add hierarchical code summaries for token-efficient retrieval ([9a26820](https://github.com/Kehl-io/nestweaver/commit/9a268209e2d31d424181646e33cf748bfac7e9b7))
* **engine:** add hub and bridge node detection ([30de53d](https://github.com/Kehl-io/nestweaver/commit/30de53d2c9be7da84c8d15e6a1d8e14051ecaa87))
* **engine:** add PR blast radius analysis with risk scoring ([70e2b91](https://github.com/Kehl-io/nestweaver/commit/70e2b9119e14444f1fda2bfac0b4857dd6eab65e))
* **engine:** add setup support for 10 additional AI tools ([1daf7d2](https://github.com/Kehl-io/nestweaver/commit/1daf7d213395894953efab33cea22eea9748d2e7))
* **engine:** generate SKILL.md conforming to Agent Skills standard ([a4c2e38](https://github.com/Kehl-io/nestweaver/commit/a4c2e38798698cb0fce8830d0a4cc62ff524bcb4))
* **mcp:** improve tool descriptions and add response_format parameter ([d178db1](https://github.com/Kehl-io/nestweaver/commit/d178db1aed20d6d29684d2e7eb0a4f48977ce691))
* **parser:** add Julia, SQL, HCL, Fortran, and Pascal language support ([9638978](https://github.com/Kehl-io/nestweaver/commit/9638978fef35ca8797cbfb1fe3c5a63351ab80d2))
* **parser:** add Lua, Bash, Scala, and Elixir language support ([d3556c1](https://github.com/Kehl-io/nestweaver/commit/d3556c1cfec308d64c4f6d3772d8b209ebb50ae7))
* **parser:** add Vue, Svelte, Astro, and SystemVerilog language support ([97509e3](https://github.com/Kehl-io/nestweaver/commit/97509e37d72f48b7666079689d2a84ecb6851355))
* **parser:** add Zig, Objective-C, Groovy, and PowerShell language support ([d4472c5](https://github.com/Kehl-io/nestweaver/commit/d4472c584b81b84528eca76d54396b328cafb8ad))
* **store:** dynamic PPR with query-type-aware alpha and edge weighting ([55123a3](https://github.com/Kehl-io/nestweaver/commit/55123a3d062c3eb091a81fca716e300d14587877))


### Bug Fixes

* address all remaining code review findings (14 fixes) ([a6e6777](https://github.com/Kehl-io/nestweaver/commit/a6e6777f0f1e262003667b5f0236e33d40bed6b6))
* address code review findings (12 fixes) ([b8c2e85](https://github.com/Kehl-io/nestweaver/commit/b8c2e857f1f22f9eb895716ae59e6000a694e150))
* **mcp:** update tool count assertion for get_summary tool ([ede630a](https://github.com/Kehl-io/nestweaver/commit/ede630a48988aba66f22e028b9e111d13c331200))

## [0.6.0](https://github.com/Kehl-io/nestweaver/compare/nestweaver-v0.5.1...nestweaver-v0.6.0) (2026-05-27)


### Features

* **cli:** add --stats flag and output control flags ([52449fb](https://github.com/Kehl-io/nestweaver/commit/52449fb46b96360e7a7cab9b97dff43c5a9f2f25))
* **engine:** add watch mode for live code re-indexing ([13e2fba](https://github.com/Kehl-io/nestweaver/commit/13e2fba37bb6c93743c87f02992bd2dd537a1d07))


### Bug Fixes

* **ci:** add --allow-multiple-definition for aarch64-linux release builds ([00902cc](https://github.com/Kehl-io/nestweaver/commit/00902cc098df0bd9794e657822264422116cbffd))


### Performance Improvements

* **engine:** tiered change detection for faster incremental indexing ([ca0f4f4](https://github.com/Kehl-io/nestweaver/commit/ca0f4f4d50ced1568b227e46e1c550da97a36273))

## [0.5.1](https://github.com/Kehl-io/nestweaver/compare/nestweaver-v0.5.0...nestweaver-v0.5.1) (2026-05-27)


### Bug Fixes

* **ci:** install g++ cross-compiler for aarch64-linux release builds ([19ac794](https://github.com/Kehl-io/nestweaver/commit/19ac794767aff49e08a4d4129d059ee9ed7ee3db))

## [0.5.0](https://github.com/Kehl-io/nestweaver/compare/nestweaver-v0.4.0...nestweaver-v0.5.0) (2026-05-27)


### Features

* **cli:** add shell completions, miette diagnostics, and zero-config index ([e483aaf](https://github.com/Kehl-io/nestweaver/commit/e483aaf735dad9875ce77b7e5da167671deed0d3))
* **engine:** add progress bars to indexing pipeline ([e328690](https://github.com/Kehl-io/nestweaver/commit/e328690df1de77f1286d4db710ab0cc189fae4c6))


### Bug Fixes

* **ci:** use LBUG_BUILD_FROM_SOURCE for release builds (reliable cross-platform) ([2bbf192](https://github.com/Kehl-io/nestweaver/commit/2bbf192af945d507cb2feedfbfd5c38deba1a424))

## [0.4.0](https://github.com/Kehl-io/nestweaver/compare/nestweaver-v0.3.0...nestweaver-v0.4.0) (2026-05-27)


### Features

* **cli:** add standard output control flags ([60b218a](https://github.com/Kehl-io/nestweaver/commit/60b218ad46ce414934836aad8b9c52bd78939dfd))


### Bug Fixes

* **ci:** warm lbug cache for target architecture in release builds ([0c51629](https://github.com/Kehl-io/nestweaver/commit/0c51629063377141b06c6c1ebffd5de6f2c9a565))

## [0.3.0](https://github.com/Kehl-io/nestweaver/compare/nestweaver-v0.2.0...nestweaver-v0.3.0) (2026-05-27)


### Features

* add Codex and JetBrains integrations, fix Windsurf config path ([4ed6d10](https://github.com/Kehl-io/nestweaver/commit/4ed6d107ff8379ab0ef4d9357c7c7cc0f64f4da9))
* add npm package for binary distribution (@kehl-io/nestweaver) ([f461c82](https://github.com/Kehl-io/nestweaver/commit/f461c820a55afce4dcb31ff4eb78612f28a85e02))
* **branding:** add fierce geometric raptor logo with full asset suite ([d16ebea](https://github.com/Kehl-io/nestweaver/commit/d16ebea9271a4d561c279f6aee451e4982036c1f))
* **cli:** add nestweaver setup command for auto-configuring AI coding tools ([a158bc5](https://github.com/Kehl-io/nestweaver/commit/a158bc510d21d602e113d9d0e1d927ca927284ee))
* **engine:** add MCP client module for calling external MCP servers ([360dde4](https://github.com/Kehl-io/nestweaver/commit/360dde49e29469ac612c3951ca43e40deec691b4))
* **engine:** add multi-format guide generation (skill, cursor-rule, agents-md) ([1e579a5](https://github.com/Kehl-io/nestweaver/commit/1e579a5b204a94a365f9cf8a8fb0e30038b9fe7b))
* **engine:** add ProjectConfig, WikiSourceConfig, and McpServerConfig to instance config ([ab5338a](https://github.com/Kehl-io/nestweaver/commit/ab5338a2797d7f36c152e82667d492d061992a8c))
* **engine:** add Projects section to generated codebase guide ([b106df2](https://github.com/Kehl-io/nestweaver/commit/b106df21fd0d5cef605ec578145cc16789c31626))
* **engine:** decompose wiki notes into headings and sections after ingestion ([7cdef14](https://github.com/Kehl-io/nestweaver/commit/7cdef148449d634fdfb5729cdb89e87a68c6290b))
* **engine:** implement project materialization with explicit and implicit declaration ([2389472](https://github.com/Kehl-io/nestweaver/commit/2389472acc4348febe1f93c65952fbf02e7c3065))
* **engine:** ingest wiki sources via MCP client calls during project materialization ([38bc3b0](https://github.com/Kehl-io/nestweaver/commit/38bc3b0862a924b584a018cd554a1ce709c42836))
* **integrations:** add SessionStart hook and PreToolUse blast radius enrichment for Claude Code ([911d9b6](https://github.com/Kehl-io/nestweaver/commit/911d9b639d826441243f0d1f0c5eadbd5d7edc12))
* **mcp,cli:** add project_context tool, list-projects command, and project seed expansion ([ee01c63](https://github.com/Kehl-io/nestweaver/commit/ee01c63d06cf4236b1c5c7c5c88c41687f0aec3f))
* **mcp,cli:** add tags and exclude_tags filters to brain_context ([ea36168](https://github.com/Kehl-io/nestweaver/commit/ea361689d06eed2006a39d1fa3267770ebd9390e))
* **mcp:** add --lite mode exposing 6 core tools for tool-capped environments ([495e7b0](https://github.com/Kehl-io/nestweaver/commit/495e7b0b4aed1930f62640646229a052c6004006))
* **store:** add Project edge types and read/write methods ([12fd7e3](https://github.com/Kehl-io/nestweaver/commit/12fd7e367dffaec72b114f26a68302a933739cd3))
* **store:** add Project nodes and edges to unified PPR graph scope ([4b3966c](https://github.com/Kehl-io/nestweaver/commit/4b3966c2642f9044a597c60908e8ea09a9379bca))
* **vscode:** add CodeLens, [@nestweaver](https://github.com/nestweaver) chat participant, status bar, and graph enrichment ([fb4699b](https://github.com/Kehl-io/nestweaver/commit/fb4699b6ab3dd8caaadb42c35b9460cd261e0d7d))


### Bug Fixes

* add missing MCP schema params, fix timezone parsing, extract shared recency utils ([3ba9be5](https://github.com/Kehl-io/nestweaver/commit/3ba9be5a84e451d7958199324b700c1e74d6a074))
* address review findings (hook command, install URLs, JSON safety, CodeLens caching) ([428f2c3](https://github.com/Kehl-io/nestweaver/commit/428f2c3ef56ce9a8b0ca953089c908088b04d661))
* **ci:** add build deps and lbug cache warming to release build jobs ([b82ca97](https://github.com/Kehl-io/nestweaver/commit/b82ca97ca58f5e73e491e0d07cc82427d3140a1c))
* **ci:** add cargo build step before tests for lbug prebuilt download ([b189912](https://github.com/Kehl-io/nestweaver/commit/b189912338c1b714a565d5b5376269ee1769175a))
* **ci:** add linker config to clippy job and make audit advisory (non-blocking) ([d5ffaf2](https://github.com/Kehl-io/nestweaver/commit/d5ffaf2128275d9a67ad4bf2b61d846047244c06))
* **ci:** build nestweaver-store first to cache lbug prebuilt before full workspace build ([3e50674](https://github.com/Kehl-io/nestweaver/commit/3e50674853a51434a820e10959203097237cb200))
* **ci:** build test targets to ensure lbug library is available for test linking ([1173695](https://github.com/Kehl-io/nestweaver/commit/1173695706c331e3bb227e795673a22a4320a69a))
* **ci:** configure release-please for cargo workspace and update repo URLs to Kehl-io ([f6e7e3c](https://github.com/Kehl-io/nestweaver/commit/f6e7e3cf46a48ce12f41747c748c4909986bc9c6))
* **ci:** install cmake and g++ for lbug native library build ([146be75](https://github.com/Kehl-io/nestweaver/commit/146be75e38dc5b2de2884f83d34352b78566f711))
* **ci:** pre-download liblbug before build (LadybugDB recommended pattern) ([6eab138](https://github.com/Kehl-io/nestweaver/commit/6eab138352238cd35019c3e101d35e67037830b1))
* **ci:** retry build after lbug prebuilt download race condition ([a0752d7](https://github.com/Kehl-io/nestweaver/commit/a0752d7c5759da67bfe5af7b107c5bef71deaac9))
* **ci:** run cargo build before clippy to trigger lbug prebuilt download ([1e83655](https://github.com/Kehl-io/nestweaver/commit/1e83655a6a524f1fe625841e3531e28725d5ce85))
* **ci:** show full build output for lbug debugging ([a08dbae](https://github.com/Kehl-io/nestweaver/commit/a08dbae8d5441a940308c0cd413afa41c284448f))
* **ci:** simplify release-please config and document required repo permissions ([1c8ba16](https://github.com/Kehl-io/nestweaver/commit/1c8ba166542f099131660644bb2173472e8098aa))
* **ci:** switch release-please to simple type for workspace.package.version compatibility ([30461cc](https://github.com/Kehl-io/nestweaver/commit/30461cc10d2f047f65bfbb6bfbd7ce4ddc65290d))
* **cli:** auto-wire manifests path in brain watch for manifest auto-refresh ([93a94b1](https://github.com/Kehl-io/nestweaver/commit/93a94b112bb3db69d4e16abb7a0682438f8c75fa))
* **engine:** align sidecar paths between snapshot and index for pagerank/manifests ([a39de32](https://github.com/Kehl-io/nestweaver/commit/a39de32f3fba2bc01f7378844c1f4266bfce8922))
* **engine:** clean existing project edges before re-materialization ([7516162](https://github.com/Kehl-io/nestweaver/commit/7516162e5676824a5037be40da678095344bcc55))
* **engine:** fix McpClient BufReader recreation and add notification skipping ([bde2ec3](https://github.com/Kehl-io/nestweaver/commit/bde2ec316701b8b3d18796f770622dcd0fadfc28))
* **engine:** use atomic writes for extension store sidecar ([0acfcd8](https://github.com/Kehl-io/nestweaver/commit/0acfcd8759b2d300f16092533f9619196c5d8bae))
* **engine:** wire project alias resolution through extension sidecar ([ae8b7f4](https://github.com/Kehl-io/nestweaver/commit/ae8b7f468f1286156ea9c45fe693670172a665f8))
* **mcp,cli:** wire alias sidecar into brain_context for automatic seed resolution ([4273cf9](https://github.com/Kehl-io/nestweaver/commit/4273cf9f6061ae310a22db8e8268961196e2c354))
* **mcp:** align client protocol version with server ([859b11f](https://github.com/Kehl-io/nestweaver/commit/859b11ffdff216f6d07210a690cbd81a6cb99e91))
* **mcp:** validate hybrid search weights and clamp to non-negative ([62a3ab2](https://github.com/Kehl-io/nestweaver/commit/62a3ab2732cf501030d6731ef7476ccedccba0b5))
* **schema:** add ProjectIncludesNote to EdgeType enum for completeness ([4b702b4](https://github.com/Kehl-io/nestweaver/commit/4b702b4f320ee57f4fecdcfb026275107a22af25))
* **store:** use asymmetric edge weighting in PPR (0.3x for reverse edges) ([5d783d0](https://github.com/Kehl-io/nestweaver/commit/5d783d0deeeccd941071f6cba4ae063f19335a4b))
* **store:** use parameterized queries for project edge lookups ([aa7beba](https://github.com/Kehl-io/nestweaver/commit/aa7beba76ec513fdc016c0a04af51243acb62a3d))
* **ui:** truncate labels at overview zoom instead of hiding them ([41d2db1](https://github.com/Kehl-io/nestweaver/commit/41d2db10b60c3cb4a3eadfdfbb3e0924c5b51ab8))
* **web:** fix E2E test assertions and CI build order for frontend embedding ([a2f2269](https://github.com/Kehl-io/nestweaver/commit/a2f22699f6e09be9d0bb481b8be522a0bb187c61))
* **web:** resolve TypeScript compilation errors ([bf67137](https://github.com/Kehl-io/nestweaver/commit/bf67137c99404d4448c1e2b410359e839bae29c9))
* **web:** transparent dark logo background and theme-aware TopBar ([92dfff5](https://github.com/Kehl-io/nestweaver/commit/92dfff514d7ba4dbf39a2dcf968a356166972b6f))

## [0.2.0](https://github.com/Kehl-io/nestweaver/compare/nestweaver-v0.1.0...nestweaver-v0.2.0) (2026-05-27)


### Features

* add Codex and JetBrains integrations, fix Windsurf config path ([4ed6d10](https://github.com/Kehl-io/nestweaver/commit/4ed6d107ff8379ab0ef4d9357c7c7cc0f64f4da9))
* add npm package for binary distribution (@kehl-io/nestweaver) ([f461c82](https://github.com/Kehl-io/nestweaver/commit/f461c820a55afce4dcb31ff4eb78612f28a85e02))
* **branding:** add fierce geometric raptor logo with full asset suite ([d16ebea](https://github.com/Kehl-io/nestweaver/commit/d16ebea9271a4d561c279f6aee451e4982036c1f))
* **cli:** add nestweaver setup command for auto-configuring AI coding tools ([a158bc5](https://github.com/Kehl-io/nestweaver/commit/a158bc510d21d602e113d9d0e1d927ca927284ee))
* **engine:** add MCP client module for calling external MCP servers ([360dde4](https://github.com/Kehl-io/nestweaver/commit/360dde49e29469ac612c3951ca43e40deec691b4))
* **engine:** add multi-format guide generation (skill, cursor-rule, agents-md) ([1e579a5](https://github.com/Kehl-io/nestweaver/commit/1e579a5b204a94a365f9cf8a8fb0e30038b9fe7b))
* **engine:** add ProjectConfig, WikiSourceConfig, and McpServerConfig to instance config ([ab5338a](https://github.com/Kehl-io/nestweaver/commit/ab5338a2797d7f36c152e82667d492d061992a8c))
* **engine:** add Projects section to generated codebase guide ([b106df2](https://github.com/Kehl-io/nestweaver/commit/b106df21fd0d5cef605ec578145cc16789c31626))
* **engine:** decompose wiki notes into headings and sections after ingestion ([7cdef14](https://github.com/Kehl-io/nestweaver/commit/7cdef148449d634fdfb5729cdb89e87a68c6290b))
* **engine:** implement project materialization with explicit and implicit declaration ([2389472](https://github.com/Kehl-io/nestweaver/commit/2389472acc4348febe1f93c65952fbf02e7c3065))
* **engine:** ingest wiki sources via MCP client calls during project materialization ([38bc3b0](https://github.com/Kehl-io/nestweaver/commit/38bc3b0862a924b584a018cd554a1ce709c42836))
* **integrations:** add SessionStart hook and PreToolUse blast radius enrichment for Claude Code ([911d9b6](https://github.com/Kehl-io/nestweaver/commit/911d9b639d826441243f0d1f0c5eadbd5d7edc12))
* **mcp,cli:** add project_context tool, list-projects command, and project seed expansion ([ee01c63](https://github.com/Kehl-io/nestweaver/commit/ee01c63d06cf4236b1c5c7c5c88c41687f0aec3f))
* **mcp,cli:** add tags and exclude_tags filters to brain_context ([ea36168](https://github.com/Kehl-io/nestweaver/commit/ea361689d06eed2006a39d1fa3267770ebd9390e))
* **mcp:** add --lite mode exposing 6 core tools for tool-capped environments ([495e7b0](https://github.com/Kehl-io/nestweaver/commit/495e7b0b4aed1930f62640646229a052c6004006))
* **store:** add Project edge types and read/write methods ([12fd7e3](https://github.com/Kehl-io/nestweaver/commit/12fd7e367dffaec72b114f26a68302a933739cd3))
* **store:** add Project nodes and edges to unified PPR graph scope ([4b3966c](https://github.com/Kehl-io/nestweaver/commit/4b3966c2642f9044a597c60908e8ea09a9379bca))
* **vscode:** add CodeLens, [@nestweaver](https://github.com/nestweaver) chat participant, status bar, and graph enrichment ([fb4699b](https://github.com/Kehl-io/nestweaver/commit/fb4699b6ab3dd8caaadb42c35b9460cd261e0d7d))


### Bug Fixes

* add missing MCP schema params, fix timezone parsing, extract shared recency utils ([3ba9be5](https://github.com/Kehl-io/nestweaver/commit/3ba9be5a84e451d7958199324b700c1e74d6a074))
* address review findings (hook command, install URLs, JSON safety, CodeLens caching) ([428f2c3](https://github.com/Kehl-io/nestweaver/commit/428f2c3ef56ce9a8b0ca953089c908088b04d661))
* **ci:** add cargo build step before tests for lbug prebuilt download ([b189912](https://github.com/Kehl-io/nestweaver/commit/b189912338c1b714a565d5b5376269ee1769175a))
* **ci:** add linker config to clippy job and make audit advisory (non-blocking) ([d5ffaf2](https://github.com/Kehl-io/nestweaver/commit/d5ffaf2128275d9a67ad4bf2b61d846047244c06))
* **ci:** build nestweaver-store first to cache lbug prebuilt before full workspace build ([3e50674](https://github.com/Kehl-io/nestweaver/commit/3e50674853a51434a820e10959203097237cb200))
* **ci:** build test targets to ensure lbug library is available for test linking ([1173695](https://github.com/Kehl-io/nestweaver/commit/1173695706c331e3bb227e795673a22a4320a69a))
* **ci:** configure release-please for cargo workspace and update repo URLs to Kehl-io ([f6e7e3c](https://github.com/Kehl-io/nestweaver/commit/f6e7e3cf46a48ce12f41747c748c4909986bc9c6))
* **ci:** install cmake and g++ for lbug native library build ([146be75](https://github.com/Kehl-io/nestweaver/commit/146be75e38dc5b2de2884f83d34352b78566f711))
* **ci:** pre-download liblbug before build (LadybugDB recommended pattern) ([6eab138](https://github.com/Kehl-io/nestweaver/commit/6eab138352238cd35019c3e101d35e67037830b1))
* **ci:** retry build after lbug prebuilt download race condition ([a0752d7](https://github.com/Kehl-io/nestweaver/commit/a0752d7c5759da67bfe5af7b107c5bef71deaac9))
* **ci:** run cargo build before clippy to trigger lbug prebuilt download ([1e83655](https://github.com/Kehl-io/nestweaver/commit/1e83655a6a524f1fe625841e3531e28725d5ce85))
* **ci:** show full build output for lbug debugging ([a08dbae](https://github.com/Kehl-io/nestweaver/commit/a08dbae8d5441a940308c0cd413afa41c284448f))
* **ci:** simplify release-please config and document required repo permissions ([1c8ba16](https://github.com/Kehl-io/nestweaver/commit/1c8ba166542f099131660644bb2173472e8098aa))
* **ci:** switch release-please to simple type for workspace.package.version compatibility ([30461cc](https://github.com/Kehl-io/nestweaver/commit/30461cc10d2f047f65bfbb6bfbd7ce4ddc65290d))
* **cli:** auto-wire manifests path in brain watch for manifest auto-refresh ([93a94b1](https://github.com/Kehl-io/nestweaver/commit/93a94b112bb3db69d4e16abb7a0682438f8c75fa))
* **engine:** align sidecar paths between snapshot and index for pagerank/manifests ([a39de32](https://github.com/Kehl-io/nestweaver/commit/a39de32f3fba2bc01f7378844c1f4266bfce8922))
* **engine:** clean existing project edges before re-materialization ([7516162](https://github.com/Kehl-io/nestweaver/commit/7516162e5676824a5037be40da678095344bcc55))
* **engine:** fix McpClient BufReader recreation and add notification skipping ([bde2ec3](https://github.com/Kehl-io/nestweaver/commit/bde2ec316701b8b3d18796f770622dcd0fadfc28))
* **engine:** use atomic writes for extension store sidecar ([0acfcd8](https://github.com/Kehl-io/nestweaver/commit/0acfcd8759b2d300f16092533f9619196c5d8bae))
* **engine:** wire project alias resolution through extension sidecar ([ae8b7f4](https://github.com/Kehl-io/nestweaver/commit/ae8b7f468f1286156ea9c45fe693670172a665f8))
* **mcp,cli:** wire alias sidecar into brain_context for automatic seed resolution ([4273cf9](https://github.com/Kehl-io/nestweaver/commit/4273cf9f6061ae310a22db8e8268961196e2c354))
* **mcp:** align client protocol version with server ([859b11f](https://github.com/Kehl-io/nestweaver/commit/859b11ffdff216f6d07210a690cbd81a6cb99e91))
* **mcp:** validate hybrid search weights and clamp to non-negative ([62a3ab2](https://github.com/Kehl-io/nestweaver/commit/62a3ab2732cf501030d6731ef7476ccedccba0b5))
* **schema:** add ProjectIncludesNote to EdgeType enum for completeness ([4b702b4](https://github.com/Kehl-io/nestweaver/commit/4b702b4f320ee57f4fecdcfb026275107a22af25))
* **store:** use asymmetric edge weighting in PPR (0.3x for reverse edges) ([5d783d0](https://github.com/Kehl-io/nestweaver/commit/5d783d0deeeccd941071f6cba4ae063f19335a4b))
* **store:** use parameterized queries for project edge lookups ([aa7beba](https://github.com/Kehl-io/nestweaver/commit/aa7beba76ec513fdc016c0a04af51243acb62a3d))
* **ui:** truncate labels at overview zoom instead of hiding them ([41d2db1](https://github.com/Kehl-io/nestweaver/commit/41d2db10b60c3cb4a3eadfdfbb3e0924c5b51ab8))
* **web:** resolve TypeScript compilation errors ([bf67137](https://github.com/Kehl-io/nestweaver/commit/bf67137c99404d4448c1e2b410359e839bae29c9))
* **web:** transparent dark logo background and theme-aware TopBar ([92dfff5](https://github.com/Kehl-io/nestweaver/commit/92dfff514d7ba4dbf39a2dcf968a356166972b6f))
