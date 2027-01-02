# Installing NestWeaver

Install the CLI from npm or a verified pre-built archive from
[GitHub Releases](https://github.com/Kehl-io/nestweaver/releases/latest), or
build from source. There is currently no published crates.io package.

For an existing database, [quit editors, stop the old daemon and back up with
the previous binary before upgrading](#upgrading-an-existing-database).

## npm

Requires Node.js 18+ and one of the supported macOS/Linux platforms below.

```sh
npm install --global nestweaver
nestweaver --version
```

The `nestweaver` package has no install-time (`postinstall`) script. It ships
one prebuilt-binary package per platform (`nestweaver-darwin-arm64`,
`nestweaver-darwin-x64`, `nestweaver-linux-arm64`, `nestweaver-linux-x64`) as
an `optionalDependencies` entry -- the same pattern esbuild, swc, and Rollup
use. npm, pnpm, and Yarn install only the one matching your machine's `os`
and `cpu` through their own normal dependency resolution; the `nestweaver`
executable resolves and runs whichever one landed at invocation time. This
means:

- **No lifecycle scripts to allow.** pnpm 10+ blocks `postinstall` by
  default; there is no longer one to block, and no
  `pnpm.onlyBuiltDependencies` configuration is needed.
- **Nothing is downloaded from GitHub at install time.** The binary is part
  of the platform package's own npm tarball, verified by npm's standard
  package integrity check like any other dependency.
- An unsupported platform, or a lockfile/flag that skipped optional
  dependencies (`--omit=optional`, `--no-optional`), produces a clear error
  naming the exact optional package to install, rather than a wrapper that
  silently has no binary.

See the platform baselines below when installing on Linux or macOS.

## Pre-built CLI (recommended)

Open the latest GitHub Release and download the archive and matching `.sha256`
file for your platform. Release archive names follow this pattern:

| Platform | Release target |
| --- | --- |
| Linux x86_64 | `x86_64-unknown-linux-gnu` |
| Linux aarch64 | `aarch64-unknown-linux-gnu` |
| macOS Intel | `x86_64-apple-darwin` |
| macOS Apple Silicon | `aarch64-apple-darwin` |

### Platform baselines

These are the floors the release archives are built against, and they are
enforced in CI against the artifact itself rather than assumed from the build
host.

| Platform | Baseline | Covers |
| --- | --- | --- |
| Linux (both architectures) | **glibc 2.35** | Ubuntu 22.04 LTS and newer, Debian 12 |
| macOS | **13.3** | LadybugDB uses floating-point `std::format` |

Check your glibc with `ldd --version`. If it is older than 2.35 — including
RHEL/Rocky 9, RHEL 8, Ubuntu 20.04, and Debian 11 — the GNU archives will not
start, and the failure is a loader error naming a missing `GLIBC_` symbol
rather than anything from NestWeaver. Build from source on those systems.

Releases through v8.0.0 were built on `ubuntu-latest`, which moved to 24.04 and
raised the shipped floor to glibc 2.39 without anyone declaring it, so those
archives do not start on any of the distributions listed above. If you are on
v8.0.0 and hit a `GLIBC_` loader error, that is this defect; upgrade to 9.0.0
or later.

For the selected release tag and target, download
`nestweaver-<tag>-<target>.tar.gz` and
`nestweaver-<tag>-<target>.tar.gz.sha256`. Do not substitute a version number
in this guide; use the tag displayed by the release you selected.

Verify the archive before extracting it. Linux archives also contain a `lib/`
directory with the exact GCC 13 C++ runtime used by LadybugDB; keep that
directory beside the executable. Installing only the Linux `nestweaver` file
will leave its required runtime behind.

```sh
ARCHIVE="nestweaver-<tag>-<target>.tar.gz"
shasum -a 256 -c "$ARCHIVE.sha256"
INSTALL_DIR="/opt/nestweaver-<tag>"
sudo mkdir -p "$INSTALL_DIR"
sudo tar -xzf "$ARCHIVE" -C "$INSTALL_DIR"
sudo ln -sfn "$INSTALL_DIR/nestweaver" /usr/local/bin/nestweaver
nestweaver --version
```

On Linux, `sha256sum -c "$ARCHIVE.sha256"` is an equivalent checksum command.

Both macOS CLI archives are built with Metal support. To opt out explicitly and use CPU embeddings,
set:

```toml
[embedding]
accelerator = "cpu"
```

## Build from source

Building from source requires the current stable Rust toolchain (as used in
CI), CMake, a C++20 compiler, Python 3.9
or newer (LadybugDB's build generates a header with it), OpenSSL and zstd
development files, `pkg-config`, and Protocol Buffers:

```sh
# macOS with Homebrew (also install the Xcode Command Line Tools)
brew install cmake openssl@3 pkg-config protobuf zstd
# LadybugDB requires OpenSSL 3 even when Homebrew also has OpenSSL 4.
export OPENSSL_ROOT_DIR="$(brew --prefix openssl@3)"
export CMAKE_PREFIX_PATH="$OPENSSL_ROOT_DIR${CMAKE_PREFIX_PATH:+:$CMAKE_PREFIX_PATH}"

# Debian/Ubuntu
sudo apt-get update
sudo apt-get install -y cmake g++ libssl-dev libzstd-dev pkg-config protobuf-compiler
```

```sh
git clone https://github.com/Kehl-io/nestweaver.git
cd nestweaver
eval "$(scripts/fetch-lbug-source.sh)"
cargo install --locked --path .
nestweaver --version
```

The first source build compiles LadybugDB and can take several minutes. Keep
the checkout's `.cargo/config.toml`: it forces `LBUG_BUILD_FROM_SOURCE=1` so
the build compiles Ladybug from source, rather than linking a prebuilt archive
whose hidden ELF symbols cause zstd link errors.

**Use the pinned `LBUG_SOURCE_DIR`.** The source build uses LadybugDB
`v0.24.1`, matching the Rust dependency. `scripts/fetch-lbug-source.sh` makes a
shallow clone of that tag (no submodules) under `target/`, verifies its commit,
and prints the `export` line; `eval` applies it to the current shell. Pass a
directory to put the clone elsewhere, or point `LBUG_SOURCE_DIR` at your own
checkout of the same tag. Set it in every shell that runs `cargo`: the crate's
fallback source download can otherwise select upstream `main`.

No extra linker flags are needed. Exactly one copy of zstd is linked: the one
Ladybug vendors. Rust code uses it through `nestweaver_store::zstd` instead of
the `zstd` crate, which would compile a second copy and break the link on
`x86_64-unknown-linux-gnu`.

If OpenSSL is installed in a non-default location and the linker cannot find
`ssl` or `crypto`, expose that installation while building:

```sh
# macOS with Homebrew
LIBRARY_PATH="$(brew --prefix openssl@3)/lib" cargo install --locked --path .
```

Semantic embeddings are included by default. On macOS, build with Metal when
you want GPU-accelerated embeddings:

```sh
cargo install --locked --path . --features metal
```

There is no feature matrix table here because there is only one feature split
that changes user-visible behaviour, and it is this: **the nw-484 background
auto-repair of a missing model cache exists only in builds with the `embed`
feature.** It is on by default there (`[embedding] auto_repair_cache = true`,
opt-out), and it re-fetches only the model this database's own verified
identity already names — never a first-time download. A build without `embed`
— including `--no-default-features --features metal` — has no local cache to
repair and the key is not present at all, so a missing cache stays an
operator-initiated `nestweaver embed` away. The released archives and the npm
platform packages are `embed` builds; only a hand-configured source build can
land on the other side of this.

## macOS app

The native `NestWeaver.app` is source-build-only until a release job publishes
a `.app` bundle or DMG. Build it from a checkout with `app/build.sh`; that build
uses the Metal feature.

```sh
bash app/build.sh
open target/release/NestWeaver.app
```

## Upgrading an existing database

**Before upgrading**, quit editors and agents that run
`nestweaver mcp`, stop the old daemon using its binary or service manager, and
save an archive with the version you are upgrading from. Store it outside the
database directory.

```sh
nestweaver backup save <file> --db <db> --config <config>
```

The first writable checkpoint with LadybugDB 0.24.1 upgrades eligible databases
to storage format 55. NestWeaver 12.4.6 uses format 53 and refuses the upgraded
database. To roll back, stop the new daemon, install the version that saved
the archive, and use it to restore into a fresh data directory.

```sh
nestweaver backup restore <file> --data-dir <fresh-dir>
```

Verify the restored database before switching clients to it. See the
[storage and rollback guide](docs/guide/publication-rebuild.md#ladybugdb-024-upgrade)
for the engine recovery copy and how to recognize it in status. A database
built before LadybugDB 0.21 needs the
[publication rebuild procedure](docs/guide/publication-rebuild.md#storage-engine-upgrade-ladybugdb-021-rebuild-required).

After installing, validate your instance config with the new binary, and run
`nestweaver stale-check` with your database and config. Force-index each
repository marked `outdated_resolver` for the installed version. Builds with
the PHP, C#, and Swift grammar updates use resolver generation 34, parsed cache
27, and Markdown derivation 8. Tagged 12.4.6 uses 33, 26, and 7, respectively.
The daemon re-derives eligible vaults. Refresh any vault
still reported as needing it.

Update any editor or service pinned to the old binary, restart clients, and
confirm the daemon and client both report the new version. See the
[changelog](CHANGELOG.md) for the full upgrade steps and earlier releases.

### Historical 12.3.0 upgrade

**Storage compatibility comes first.** A database built before LadybugDB 0.21
is refused with `nestweaver::db_rebuild_required`. Back it up and follow the
[publication rebuild guide](docs/guide/publication-rebuild.md#storage-engine-upgrade-ladybugdb-021-rebuild-required)
and the error's recovery command. A forced re-index alone is not the remedy
for an incompatible storage format. A compatible format 47 database can still
migrate to format 49 on a writable open or checkpoint in 12.2.5 or later. Quit
editors and agents that run `nestweaver mcp`, stop the old daemon and back up
with the previous binary before upgrading. Downgrading after
migration requires restoring that backup with the previous binary. See the
[LadybugDB 0.22 storage and rollback guide](docs/guide/publication-rebuild.md#ladybugdb-022-storage-format-and-rollback).

**Before installing 12.3.0**, quit editors and agents that run `nestweaver mcp`
(an MCP session from 12.2.9 or earlier keeps the old daemon from exiting), stop
the old daemon with the previous binary (`nestweaver daemon --db <db> stop`; if
a service manager runs it, stop the service instead), and back up with that
binary: `nestweaver backup save <file>`. 12.3.0 itself changes no storage
format (LadybugDB 0.22.3, storage format 49, carried forward from 12.2.9); the
backup is what a downgrade restores. To downgrade, stop the 12.3.0 daemon,
reinstall the previous binary and run
`nestweaver backup restore <file> --data-dir <dir> --force` with it (`--force`
because the data directory already holds the upgraded database); never point
the previous binary at a database 12.3.0 has opened. Make sure nothing still
launches an older binary (an editor MCP configuration pinned to an old path, a
second npm install or a source build): an older client restarts the shared
daemon on its own, older version.

Then install 12.3.0. If a command with the new binary is stuck after
`version mismatch — requesting graceful daemon restart`, the old daemon was not
stopped or an editor is still open: close it.
`nestweaver daemon --db <db> stop --force` also ends the wait, at the cost of
any write still in flight. See
[daemon shutdown](docs/guide/daemon-shutdown.md#after-the-drain-connected-clients).

After installing, in this order. Keep your usual `--db` and `--config` bindings
on every command, and see the 12.3.0 section of the
[changelog](CHANGELOG.md) for the full upgrade notes.

1. Validate the instance config with the new binary, not the old one:
   `nestweaver config validate <instance.toml>`. 12.3.0 refuses a config with
   two `[[repos]]` entries that name the same directory under different
   spellings, which 12.2.9's check accepts. See [instance config](docs/guide/instance-config.md).
2. Force re-index each repository once. In 12.3.0, **`RESOLVER_GENERATION` is
   25** (12.3.0 uses generation 25/cache 19). Compatibility requires an exact
   match: a graph written by an older or newer resolver must be fully
   re-indexed before you trust its edges and rankings.

   ```sh
   nestweaver stale-check --db /path/to/nestweaver.lbug
   nestweaver index --repo /path/to/repo --db /path/to/nestweaver.lbug --force
   ```

   `stale-check` reports `outdated_resolver` and exits 2 for a resolver
   mismatch. **`--force` is required**: incremental indexing at git HEAD can
   report no changes and retain the old generation.
3. Refresh vaults. Markdown derivation version 5 updates eligible vaults on
   daemon startup. If a vault still reports that it needs refreshing, run
   `nestweaver brain refresh /path/to/vault`. After that a 12.2.9 binary cannot
   refresh the vault, so a downgrade means restoring the backup.
4. If you use `[authz]` rules, note that they now withhold vault content from
   restricted callers once any rule exists (a security fix: before 12.3.0 a
   restricted token could read every vault; the admin token, local use and
   installs without rules are unchanged, and a hybrid client with a restricted
   upstream token sees local vaults only); a restricted token that needs a
   vault needs a separate server instance (see [instance config](docs/guide/instance-config.md#authz--per-repository-and-vault-authorization)).
5. Re-run `nestweaver setup --force --db <db>` in each project, with the
   database your editors use, to refresh the generated skill and rules (plain
   `setup` leaves existing files alone, and `.github/copilot-instructions.md`
   is never overwritten; `--force` also rebinds an existing MCP registration
   that names a different database, so pass yours), and
   `nestweaver setup devin --all` to write `.devin/mcp_config.json`.
6. Run `nestweaver clusters` once: cluster ids are renumbered (by size, then
   lowest member uid), and a result computed by 12.2.9 can keep serving the old
   ids without a notice. A manifest sidecar written by an older release is
   rebuilt by the daemon or a staged publication, not by a plain local `index`;
   until then `dead-code` omits manifest-declared entry points and says so.
7. Restart editors and agents, then check that
   `nestweaver daemon --db <db> status` prints `Version: 12.3.0 (client 12.3.0)`.
   If the daemon version differs, quit or update whatever launched it and run a
   daemon-backed command (for example `nestweaver stale-check`) with the new
   binary.

What changed in generation 25 and parsed cache 19: TypeScript constructor
parameter properties become class fields, Rust format-string captures count as
constant reads, symbol end lines no longer include trailing blank lines, Scala
method-local `val`/`var` are no longer symbols, object-like C/C++ `#define`
macros are Constants, Go typed-slice and parenthesized-composite receivers
resolve, and same-directory `CALLS` edges now bind only within a language
family (JS/TS/Vue/Svelte/Astro, C/C++/Objective-C/Swift, or JVM), never across
languages such as Rust to C. Rejecting the old parse cache alone does not
repair the stored graph. Markdown derivation 5 also incorporates the earlier
encoded path, frontmatter wikilink and block reference fixes, and adds
heading-path wikilink anchors, collision-free duplicate heading slugs, no tags from wikilink text, and
block ids inside code no longer counting as block references.

Earlier releases for reference: 12.2.8 and 12.2.9 use generation 24/cache 18.
12.2.7 uses generation 23/cache 17 with Scala grammar 0.26.9 and LadybugDB
0.22.3 (storage format 49), and 12.2.6 uses generation 22 and parsed cache 16
(anonymous JS/TS default callable ownership and Svelte/Vue/Astro
destructured/default parameter spans). Force-index once after each crossing.

See the [README upgrade notes](README.md#upgrading--re-index-before-you-trust-a-ranking)
for the resolver history, Markdown derivation changes, and script/HTTP-client
migration details.

## Configure for your AI tool

```sh
nestweaver setup --db "$(pwd)/nestweaver.lbug"
```

## Index and verify

```sh
nestweaver index --repo . --db "$(pwd)/nestweaver.lbug"
nestweaver search "main" --db ./nestweaver.lbug
```

Index prints its selected database target on success. From another directory,
use that same absolute path with `--db` for search and MCP.

## Start the MCP server

```sh
nestweaver mcp --db "$(pwd)/nestweaver.lbug"
```

The daemon owns the database exclusively. It auto-starts on first use and logs
to `~/.local/state/nestweaver/<instance>/daemon.log`.

Daemon bypass is CI-only and is disabled in all standard development and
release artifacts, including when a runtime permit is set. Local CLI, MCP,
HTTP, fixtures, and recovery use a daemon. An unavailable daemon must be
reconnected or diagnosed; bypassing it is not a recovery option.

Internal CI direct-store suites use a separately built, unpublished
`ci-direct-tests` artifact, an explicit `NESTWEAVER_ALLOW_NO_DAEMON=1` permit,
and a GitHub Actions runner context. Ambient `CI=true` is not a permit. CI must
also test the standard artifact through a real isolated daemon with bypass
variables absent.

## Optional: Git history analysis

```sh
nestweaver index --repo . --with-git-activity
```

## Server mode

NestWeaver can connect to a shared upstream server for org-wide code
intelligence:

```sh
nestweaver connect <url> --token <bearer-token>
```

Or set the environment variable:

```sh
export NESTWEAVER_UPSTREAM=grpcs://nestweaver.example.com:9378
```

See [Server Mode](docs/server-mode.md) for routing behavior and configuration.
