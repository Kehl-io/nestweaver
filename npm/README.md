<p align="center">
  <img src="https://raw.githubusercontent.com/Kehl-io/nestweaver/main/npm/media/logo.svg" width="360" alt="NestWeaver">
</p>

<p align="center">
  <strong>Your codebase as a queryable graph, built for AI agents.</strong>
</p>

<p align="center">
  <a href="https://docs.nestweaver.kehl.io">Docs</a> ·
  <a href="https://nestweaver.kehl.io">Website</a> ·
  <a href="https://github.com/Kehl-io/nestweaver">Source</a>
</p>

NestWeaver indexes a repository into a structural graph: symbols, calls, imports, and notes. Agents query that graph instead of reading the tree file by file. This package installs the CLI. It does not download anything at install time.

<p align="center">
  <img src="https://raw.githubusercontent.com/Kehl-io/nestweaver/main/npm/media/demo.svg" width="700" alt="Terminal: index a repo, then ask for context around a symbol">
</p>

## Install and query

Upgrading an existing database? **Before you run the install command below**,
quit editors and agents that run `nestweaver mcp`, stop the old daemon
(`nestweaver daemon --db <db> stop`) and run `nestweaver backup save <file>`
with the version you are upgrading from. Make sure nothing still launches an
older binary (an editor MCP configuration pinned to an old path, a second npm
install or a source build): an older client restarts the shared daemon on its
own, older version. 12.3.0 does not change the storage
format (LadybugDB 0.22.3, storage format 49), but a downgrade means reinstalling
the previous binary and restoring that backup. Then follow
[After you upgrade](#after-you-upgrade) below.

```sh
npm install --global nestweaver

nestweaver index --repo .
nestweaver search "main"
nestweaver context processPayment
nestweaver setup
```

`index` takes `--repo`. `search` matches symbol names. `context` returns the symbols around a name, a UID, or a repo-relative file path. `setup` writes the MCP config for the agent it detects. Cursor gets six tools (`--lite`); other MCP-capable agents get the full set of 43.

The database defaults to `./nestweaver.lbug` in the current directory. Pass `--db` when you query from somewhere else.

## See the graph

`nestweaver ui` opens a local workspace on port 3000: an overview of what is indexed, then the source and callers for the symbol you pick.

<p align="center">
  <img src="https://raw.githubusercontent.com/Kehl-io/nestweaver/main/npm/media/web-ui.png" width="720" alt="NestWeaver web UI showing the sample-graph overview">
</p>

<p align="center">
  <img src="https://raw.githubusercontent.com/Kehl-io/nestweaver/main/npm/media/web-ui-symbol.png" width="720" alt="NestWeaver web UI with run_query selected, its source, and its callees">
</p>

After setup, reconnect the client and verify `brain_status`, a known symbol with
`brain_search`, and its callers with `brain_impact`. A config file alone does not
prove MCP activation. See the [agent verification guide](https://github.com/Kehl-io/nestweaver/blob/main/docs/guide/agent-integration.md).
The package's `mcpName` is registry ownership metadata; a registry listing requires
a separate submission.

## What agents get

- **43 MCP tools** for context, impact, tests, and vault notes. The six-tool lite set is `brain_context`, `brain_search`, `brain_impact`, `brain_status`, `brain_guide`, and `detect_changes`.
- **32 languages**, parsed with Tree-sitter, including JavaScript, TypeScript, Python, Go, Rust, Java, C, and C++.
- **Impact and review.** `pr-impact` scores a diff. `affected-tests` lists tests to run. `dead-code` is a review list, not a deletion list.
- **Markdown vaults** indexed next to the code, so notes and symbols share one graph.

Full command and tool reference: [docs.nestweaver.kehl.io](https://docs.nestweaver.kehl.io).

## How this package installs

There is no `postinstall` script. The package depends on one platform binary (`nestweaver-darwin-arm64`, `nestweaver-darwin-x64`, `nestweaver-linux-arm64`, or `nestweaver-linux-x64`). npm, pnpm, and Yarn install the one that matches your machine.

macOS and Linux, x86_64 and arm64. Linux builds need glibc 2.35 (Ubuntu 22.04 and Debian 12, or newer). macOS builds need 13.3. There is no Windows build, no musl/Alpine build, no crates.io package, and no Homebrew formula.

If optional dependencies were skipped, `nestweaver` exits 1 and names the platform package to install. A verified GitHub Release archive, or a source build, is documented in [INSTALL.md](https://github.com/Kehl-io/nestweaver/blob/main/INSTALL.md).

## After you upgrade

If a command with 12.3.0 is stuck after
`version mismatch — requesting graceful daemon restart`, an editor or agent
running an older `nestweaver mcp` is still open (or the old daemon was not
stopped): close it and the command finishes.
`nestweaver daemon --db <db> stop --force` also ends the wait, at the cost of
any write still in flight.

Keep the same `--db` and `--config` bindings for each command, then, in this order:

1. Validate your instance config with the new binary:
   `nestweaver config validate <instance.toml>`. The old binary's check can pass
   a config the 12.3.0 daemon refuses.
2. **Force-index every repository once when moving to resolver generation 25**
   (introduced in 12.3.0 with parsed cache **19**; 12.2.9 used 24 and 18).
   If you already force-indexed for this generation, do not repeat this step.
   An incremental index can skip a repository already at Git HEAD.

   ```sh
   nestweaver stale-check
   nestweaver index --repo /path/to/repo --force
   ```

   Until then `stale-check` exits 2 and reports `outdated_resolver`, and
   `dead-code` refuses.
3. Vaults are re-derived on daemon startup (Markdown derivation **5**). If a
   vault still reports that it needs refreshing, run
   `nestweaver brain refresh /path/to/vault`. After that, a 12.2.9 binary cannot
   refresh the vault; a downgrade means restoring your backup.
4. Run `nestweaver setup --force --db <db>` in each project to refresh the
   generated skill and rules (`--force` also rebinds an existing MCP
   registration that names a different database, so pass yours), and
   `nestweaver clusters` once to renumber cluster ids.
5. Restart editors and agents, then check that
   `nestweaver daemon --db <db> status` shows the same version for the daemon
   and client, and that both match `nestweaver --version`.
   If the daemon version differs, quit or update whatever launched it and run a
   daemon-backed command (for example `nestweaver stale-check`) with the new
   binary.

The [12.3.0 upgrade notes](https://github.com/Kehl-io/nestweaver/blob/main/CHANGELOG.md)
list every change, including the security fix that makes `[authz]` withhold
vault content from restricted callers. See also the
[storage and rollback guide](https://github.com/Kehl-io/nestweaver/blob/main/docs/guide/publication-rebuild.md#ladybugdb-022-storage-format-and-rollback)
and the [release notes](https://github.com/Kehl-io/nestweaver/releases/latest).

## License

MIT. Issues and source: [github.com/Kehl-io/nestweaver](https://github.com/Kehl-io/nestweaver).
