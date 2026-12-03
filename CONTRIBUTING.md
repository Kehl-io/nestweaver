# Contributing to NestWeaver

## Reporting Issues

Open a [GitHub issue](https://github.com/Kehl-io/nestweaver/issues) with:

- What you expected vs. what happened
- Steps to reproduce
- NestWeaver version (`nestweaver --version`)
- OS and Rust version

For security vulnerabilities, see [SECURITY.md](.github/SECURITY.md) instead.

## Submitting Changes

1. Fork the repo and create a branch from `main`
2. Make your changes with tests
3. Run the full check suite (see below)
4. Open a pull request against `main`

PRs should be focused — one feature or fix per PR. If a change touches
multiple crates, that's fine as long as it's one logical change.

## Pull request titles and changelog entries

Use a descriptive plain-language PR title, without a conventional-commit prefix.
Keep conventional subjects on the individual commits. Release Please walks
those commits and also parses the merge's PR title as a synthetic commit;
making both conventional can add a second, differently worded entry for the
same work. CI checks the PR-title rule before builds. Generated release PRs
retain their conventional release title. A one-commit PR whose title exactly
matches that commit also remains supported by the existing exact-description
dedupe, preserving dependency-bot titles without manual renaming.

For a PR with two conventional change commits, the changelog should retain both
changes and gain no third change from the merge title. Existing exact-duplicate
cleanup remains a separate safeguard; do not remove legitimate changes merely
because they share a PR.

## Review rule: sibling gaps

**When the same property must hold in two places, make the second place CALL
the first, or make the property a TYPE. Do not write it twice and remember to
check the twin.**

"Remember to check the twin" has failed at least ten times in this repo. Every
instance of this class that has stayed fixed was fixed structurally; every one
patched by mirroring came back. This is a review rule rather than a lint
because the two legs it covers are not syntactically expressible — "these two
functions should agree" is not a pattern a checker can match, and a semantic
divergence between routes is what the parity harness exists for. Where the
property *can* be checked mechanically it already is (see the CLI/MCP bounds
sweep in `src/main.rs`, which probes every declared bound through the real
parser).

### The canon

Worked examples that shipped, so this is a canon rather than an exhortation:

| Example | The shape |
| --- | --- |
| `render_cost` | The CLI's twin was DELETED and the function made `pub` so the CLI calls it. The copy had drifted to the wrong branch and was charging a concise response at the detailed rate. |
| `property_matches` | The CLI calls the MCP predicate instead of restating it. |
| `repo_head` | One implementation behind both `stale-check` routes. |
| `DbWriteLease` | `#[must_use]` moved onto the TYPE rather than each producer, so no caller can forget it. |
| `provenance_seam::Unstamped` | The field is private to its module, so `stamp` is the only way to construct the stamped form — the property is unforgeable rather than remembered. |
| `PublicationRootLock` | Destructive routes take the lock BY REFERENCE and continue through its canonical root, so a route cannot hold a lock that does not cover what it deletes. |
| `render_optional_count`, `MAX_IMPACT_DEPTH` | Shared renderer and shared constant, rather than two spellings of one number. |

### The caveat that saves you from a regression

**"Sibling A has a guard sibling B lacks" does not always mean B should take it.**
Blindly mirroring a sibling's write-gate onto `brain_memory_consolidate` would
have made every dry-run PREVIEW queue behind in-flight writes — a guard that is
correct for the mutating path and wrong for the read-only one. Establish that
the property genuinely belongs in both places before unifying; sometimes the
honest answer is that the twins legitimately differ, and then the divergence
belongs in a comment rather than in a shared function.

## Architecture

See [CLAUDE.md](CLAUDE.md) for the full crate dependency diagram and
conventions — read the diagram there rather than a paraphrase here, which is
what let this section fall out of sync with it. The short version: `schema`,
`storage`, and `algorithms` have zero internal dependencies; `algorithms` is
the WASM-compatible pure-compute layer, so `nestweaver-wasm` depends on it
alone and, notably, does *not* depend on `schema`. No single crate depends on
all the others — `engine` depends on `schema`/`parser`/`resolver`/`store`/
`storage`/`algorithms` (plus `embed` behind a feature); the root `nestweaver`
binary is the one that aggregates almost everything, transitively.

## Commit Convention

All commits must follow [Conventional Commits](https://www.conventionalcommits.org/).

Format: `<type>(<scope>): <description>`

### Types

| Type | When to use |
|------|-------------|
| `feat` | New feature or capability |
| `fix` | Bug fix |
| `refactor` | Code change that doesn't add features or fix bugs |
| `test` | Adding or updating tests |
| `docs` | Documentation only |
| `chore` | Build process, tooling, or dependency updates |
| `ci` | CI/CD configuration |
| `perf` | Performance improvement |

### Scopes

The authoritative list is `rules.scope-enum` in
[`.commitlintrc.yml`](.commitlintrc.yml) — read it there rather than from a copy
here, which is how the list below fell out of date once already. As of
2026-08-30 it holds 24 scopes: the original `schema`, `parser`, `resolver`,
`store`, `storage`, `engine`, `mcp`, `cli`, `ci`, `deps`, `docs`, `release`,
plus `brain`, `client`, `context`, `daemon`, `federation`, `impact`,
`investigate`, `parity`, `proto`, `queries`, `rankings`, `summaries` — added to
match scopes that were already in use in commit history since `v8.0.0`.

**The enum drifted from practice once already, because commitlint runs only as
a pre-commit hook, not in CI** — a scope outside the enum only ever fails
locally, and only for someone with the hook installed. That gap is why the
enum could describe a stale set of scopes for a while without anything
red across it. Before adding a scope that is not in the enum, add it to
`.commitlintrc.yml` in the same commit; do not rely on the gap staying open.

### Examples

```
feat(parser): add Go interface satisfaction detection
fix(resolver): handle circular import cycles in Python
test(store): add concurrent read safety test
docs(cli): improve --help text for impact command
```

## Development

### Setup

```sh
# Clone and install native build prerequisites (see INSTALL.md for each OS)
git clone https://github.com/Kehl-io/nestweaver.git
cd nestweaver
eval "$(scripts/fetch-lbug-source.sh)"   # sets LBUG_SOURCE_DIR; see INSTALL.md
cargo build

# Install pre-commit hooks (requires pre-commit and Node.js for commitlint)
pre-commit install
pre-commit install --hook-type commit-msg

# Task runner used by the recipes below (see `just --list`)
cargo install just
```

Keep `.cargo/config.toml` in place. It forces the Ladybug dependency to build
from source instead of a prebuilt archive, which avoids zstd link errors; the
initial native build can take several minutes. See
[INSTALL.md](INSTALL.md#build-from-source) for CMake, C++, OpenSSL, zstd,
`pkg-config`, and Protocol Buffers prerequisites.

Every `cargo` command needs `LBUG_SOURCE_DIR` pointing at a LadybugDB checkout
at the tag `scripts/fetch-lbug-source.sh` pins, until a published `lbug` crate
builds from source again. Export it from your shell profile, or re-run the
`eval` line above in each new shell; the script reuses an existing clone.

#### Only one copy of zstd may be linked

`liblbug.a` vendors zstd, exports its symbols, and is linked `+whole-archive`,
so every binary already contains a complete libzstd. Rust code reaches that copy
through `nestweaver_store::zstd`.

Do not add the `zstd` crate as a dependency. It pulls in `zstd-sys`, which
compiles a **second** complete copy, and `rust-lld` — the default linker on
x86_64 Linux — then refuses to link anything, with dozens of duplicate `ZSTD_*`
symbols. That is what `-Wl,--allow-multiple-definition` used to suppress; the
flag never merged the copies, it only told the linker to pick one definition
silently while the other stayed in the binary.

CI passes `-C link-arg=-fuse-ld=mold` for speed; `mold` is optional locally.

### Check suite

Run all of these before submitting a PR:

```sh
cargo test                                                  # all tests
cargo clippy --workspace --all-targets -- -D warnings       # lint
cargo fmt --all -- --check                                  # formatting
```

The clippy line is `--workspace`, **not** `--all-features`: `--all-features`
reaches `metal = ["candle-core/metal", …]`, which pulls `objc2` and does not
compile on Linux — the same exemption the `just test-crate` section below
describes. This is the invocation CI runs and the one PR bodies report clean.

### Useful commands

```sh
# Run tests for a single crate — use the recipe, not bare `cargo test -p`
just test-crate nestweaver-parser

# Run a specific test. nestweaver-store has no features of its own; for a
# crate that does, pass the features `just test-crate` prints (see below)
cargo test -p nestweaver-store -- ranking::tests::pagerank

# Build release binary
cargo build --release

# Index a test repo and query it
nestweaver index --repo ./testdata/js
nestweaver context greet              # task-focused subgraph via PPR
nestweaver context simple.js          # seed from all symbols in a file
nestweaver search "greet"
nestweaver symbol "greet"

# Multi-repo commands
nestweaver suggest-links --db ./all.lbug                                   # detect manifest deps + shared symbols
nestweaver list-links --config ./nestweaver-instance.toml
nestweaver list-features --config ./nestweaver-instance.toml
nestweaver context --feature <name> --config ./nestweaver-instance.toml --db ./all.lbug
```

#### Why `just test-crate` and not `cargo test -p`

A bare `cargo test -p <crate>` resolves features for that package alone, while a
workspace run unifies them across every dependent. The result is a per-crate run
that covers less than you assume and still prints `ok`. Measured on `5e9e0f0`:

| crate | `cargo test -p` | `-p --all-features` | `cargo test --workspace` |
| --- | --- | --- | --- |
| `nestweaver-daemon` | 238 | **264** | **264** |
| `nestweaver-mcp` | 154 | **180** | **180** |

This cost two implementers and a reviewer real time during PR #245, each briefly
treating the gap as a discrepancy in the suite rather than a feature-set
difference.

`just test-crate` starts from all of the package's own features rather than a
hand-written list: every feature unification can activate on a package is one
of that package's own features, so that set is a **superset** of the unified
set and can never cover less. Hand-maintained lists are guesswork —
`--features embed` is the obvious guess and leaves `nestweaver-mcp` at 154,
because what it actually needs is `daemon` (`nestweaver-daemon` depends on it
as `features = ["daemon"]`).

The recipe reads the feature list from `cargo metadata` and passes it with
`--no-default-features`, leaving out two kinds of feature:

- off macOS, `metal` and every feature that enables it, directly or
  transitively (`nestweaver-embed`, the root `nestweaver` and
  `nestweaver-daemon` have one), because `metal` pulls `objc2`, which does not
  compile on Linux;
- everywhere, the CI-only `ci-direct-tests`.

Without `python3` it falls back to a plain `cargo test -p <crate>` and says so.
Without `just` installed, the equivalent is `cargo test -p <crate>
--no-default-features --features <the package's features minus those>`.

One consequence worth expecting either way: switching a working tree between
`-p` and `--workspace` re-resolves features, which re-fingerprints the build and
forces a full `lbug` C++ rebuild. Pick one shape per tree and stay with it.

#### Which command runs the test you just wrote

`just test-crate <crate>` covers a crate's own unit and integration tests. It
does **not** cover the workspace-root integration tests — the `tests/*.rs`
files beside `src/main.rs` (`cli_test.rs`, `daemon_test.rs`,
`ready_regression_test.rs`, `error_remedy_test.rs`, and the rest). Those belong
to the root `nestweaver` package, which is one of the two packages the recipe
exempts, so a green `just test-crate` says nothing about them. Run them by
name:

```sh
cargo test --test cli_test                   # one root integration binary
cargo test --test daemon_test -- --nocapture
cargo test                                   # everything, root tests included
```

**A change to any `tests/*.rs` file must be checked against
`every_cli_invocation_pins_its_daemon_routing` in `tests/cli_test.rs`.** It is a
suite-wide lint: every CLI invocation in the root integration tests has to pin
its own daemon routing explicitly, so a test cannot silently acquire (or lose)
a daemon depending on ambient state. The failure mode to know about is that
**pinning inside a shared helper does not satisfy it** — the guard reads call
SITES, not what a helper does on their behalf, so extracting a helper that pins
correctly still leaves every caller unpinned as far as the guard is concerned.
Each call site needs its own explicit pin. This is deliberate rather than a
limitation of the check: a helper's pin is invisible at the call site, which is
exactly where a reader decides whether a test is hermetic.

### Tests must never touch the real model cache

**nw-483: no test may read from or write to the real platform embedding model
cache.** Tests use an isolated tempdir, always.

CI enforces this rather than trusting review. The `metal-smoke`,
`build-and-check` and `daemon-tests` jobs each carry a paired **`Record real
model cache baseline`** step before their test steps and a **`Verify no test
reached the real model cache`** step after, and the second fails the job if the
cache directory appeared during the run.

The trap is that this is a CI-ONLY failure. **Any new test that constructs
`EmbedConfig::default()` or `EmbeddingConfig::default()` without overriding
`cache_dir` will turn CI red and pass on your machine**, because locally that
directory almost always already exists — the baseline step records it as
pre-existing and the verify step has nothing to flag. A test that reaches it is
also not merely untidy: it makes the suite depend on a multi-gigabyte artifact
that may or may not be present, which is how a hermetic run becomes a network
download.

Override `cache_dir` to a `TempDir` in every config a test builds, including
ones it builds indirectly through a fixture.

### Daemon embedding test seams

Two seams exist so daemon embedding behaviour can be tested without a real
model or a real download. Prefer them over inventing a third:

- **`DaemonState.artifact_seeder`** — the injection point for artifact seeding.
  Production wires `production_artifact_seeder`; `DaemonState`'s test
  constructors default to a fake instead, so a test exercises the real RPC
  handler, the real reload channel and the real `brain_status` wiring with
  nothing crossing the network. It is a struct field, not a new env var,
  deliberately: an env var would be process-global and could leak between
  parallel tests.
- **`write_complete_hf_cache`** — builds a hand-made cache directory that
  satisfies the loader's artifact checks, so a test can set up the "cache is
  present and complete" state (and, by deleting from it, the missing-artifact
  state that auto-repair keys on) without a download.

New daemon embedding tests live in `server.rs`'s test module alongside the
existing `DaemonState` fixtures rather than in `embedding_repair.rs`, even
though the functions moved — they exercise the full RPC/`DaemonState` wiring,
not those functions in isolation.

### CI runtime policy

Required CI retains workspace tests, daemon integration, standard-artifact
acceptance, browser tests, macOS/Metal portability, formatting and security
checks. Linux compilation jobs use matching debug profiles so they can restore
the same Rust cache. Only a successful Build & Tests run on main writes that
shared cache; Clippy, daemon and browser jobs restore it. This prevents a faster
partial build from occupying an immutable cache key before the complete build.

Informational coverage runs weekly or through `coverage.yml`'s manual dispatch.
Coverage-only workflow edits use the always-on Required CI policy and syntax
checks without compiling Rust. A full instrumented rebuild is not part of
ordinary PR validation or every main push.

### Optional mutation testing

`mutation.yml` runs `cargo-mutants` on demand over the packages touched between
an explicit base and the selected candidate. It does not run automatically on
PRs. Use it when investigating whether regression tests detect a particular
mistake; the useful output is the list of individual surviving mutants.

Run ordinary CI successfully for the exact candidate first, then supply that
run's ID and the comparison base:

```sh
gh workflow run mutation.yml --ref <candidate-branch> \
  -f base_ref=main -f ci_run_id=<successful-CI-run-id>
```

The workflow verifies the prerequisite's exact SHA, workflow path and current
attempt before compiling. Required CI, Build & Tests, Daemon Integration Tests
and Standard artifact daemon acceptance must each have actually passed; a green
docs-only run with skipped runtime jobs is insufficient. It resolves the base
and candidate once and uses the same merge-base range for the diff and package
selection. When selecting
main itself, provide an earlier base commit to measure a nonempty change.

The pinned contract, so a change here is a deliberate one:

| Setting | Value | Why |
| --- | --- | --- |
| tool version | `cargo-mutants@27.1.0` | Exit codes and `outcomes.json` shape are parsed by the reporting step; an unpinned install can change both. |
| `--baseline skip` | — | The verified successful exact-head CI run supplies ordinary baseline evidence. The workspace and selected-package feature sets can still differ; the mutation pre-warm builds its actual selected package union. |
| `--in-place` | — | The runner's checkout is disposable, `persist-credentials: false`, nothing pushes from it, and no later step reads mutated source. Conflicts with `-j` in cargo-mutants' own arg parsing, which is a reason not to add `-j` here. |
| `--build-timeout 300` | per build | Bounds the build phase, which `--timeout` does not reach. |
| `--timeout 600` | per test run | Bounds one mutant's test run. The selected-package union uses nextest with fail-fast; this timeout is separate from the total budget. |
| pre-warm | `PREWARM_BUDGET: 30m` | Builds the selected package union before the mutation budget starts, matching the mutation test graph. |
| job timeout | 80 minutes | Covers the 30m pre-warm plus the 35m `MUTANTS_BUDGET` plus setup. |

The optional workflow retains honest failure reporting. It does not turn
incomplete measurements into successful mutation coverage:

- a genuine cargo-mutants error or timeout, or a run that tested zero mutants
  when it should have tested some, is a **real job failure**;
- surviving mutants (exit 2) still **pass**, with a report table;
- "no Rust package in the diff" and "the diff generated zero mutants" stay
  green, because there was genuinely nothing to measure.

**When the pre-warm cannot finish inside `PREWARM_BUDGET`** — a diff too wide
to warm in 30 minutes — mutation execution is skipped and the diagnostic
workflow fails with an incomplete/no-signal report. No mutation coverage is
measured, and the summary states that explicitly. This path never prints an
all-clear.

## Release gate

Release Please intentionally uses the workflow's `GITHUB_TOKEN`. GitHub may
suppress the resulting `pull_request` event entirely or hold its workflow in
`action_required` with zero jobs. This repository uses that as an explicit gate
rather than adding another long-lived credential. After the release workflow
has finished synchronizing the lockfile and marked the PR ready, a maintainer
must approve a held CI run or explicitly dispatch `CI` from the release PR's
latest branch. For example, after checking the current PR head:

```sh
PR=123
HEAD_REF=$(gh pr view "$PR" --json headRefName --jq .headRefName)
HEAD_SHA=$(gh pr view "$PR" --json headRefOid --jq .headRefOid)
gh workflow run ci.yml --ref "$HEAD_REF"
# Before merge, require the successful Required CI check to report HEAD_SHA.
printf 'expected release PR head: %s\n' "$HEAD_SHA"
```

Do not approve, dispatch, or merge against an earlier head; another automation
commit dismisses approval and makes that CI evidence stale.

Protect `main` with a ruleset that requires pull requests, a CODEOWNER approval,
and the **Required CI** check from the GitHub Actions app. Require the branch to
be up to date, dismiss approvals after every push, and give neither admins nor
the release automation actor a bypass. Conditional jobs such as Rustfmt and
Cold Metal must not be named individually in the ruleset: `Required CI` fails
closed when any applicable non-advisory job is failed, cancelled, missing, or
unexpectedly skipped. A workflow held in `action_required`, a workflow that
creates zero jobs, and an invalid workflow all leave `Required CI` absent, so
the ruleset must treat the missing check as blocking. If repository Actions
policy still holds the trusted automation actor for approval, approve that run
explicitly; never merge around the absent check.

Also protect `v*` tags from update and deletion, and restrict creation to the
release automation identity. Require full-SHA action pins in repository Actions
settings. Create a protected `release` environment, allow only `main`, require a
maintainer reviewer. In npm, configure a GitHub Actions trusted publisher on
the launcher and each of the four platform packages. Use owner `Kehl-io`,
repository `nestweaver`, workflow `release-please.yml`, and environment
`release`. Enable direct `npm publish`; separate dist-tag management is not
needed. The workflow uses OIDC, not a stored npm token. These repository rules,
environment protections, and Actions approval settings live in GitHub; the
workflow file cannot install them by itself. The dry-run canary refuses to pass
unless the applied branch rules include PR review, CODEOWNER review, strict
up-to-date checks, and the `Required CI` check from a specific GitHub App.

The public release is intentionally last. Release Please first creates a
private draft without a tag. The workflow then checks out the exact release
SHA and builds all four targets in parallel with that SHA's main `CI` push
run. It checksums each archive, extracts and smoke-tests the consumer
layout, creates provenance attestations, and validates the exact eight-file
bundle. Before publication, a protected-environment job proves Cargo, manifest,
npm, and tag versions agree, validates the exact npm tarball contents and
integrity, authenticates to npm, and observes whether the immutable version is
already present. The publication job requires that exact SHA's successful main
`CI` push run and `Required CI` job before replacing assets through the validated
release ID, compares every remote size and SHA-256 digest, and downloads each
exact asset ID for a byte-for-byte check against the verified local files. Only
then does it publish the draft and create the tag. npm publication is idempotent
and depends on that completed transition; immediately before npm publication it
downloads the public assets again and rechecks the four checksum pairs and
provenance. A failed or absent target leaves only a private draft and cannot
publish npm.

Run the lightweight local policy checks with:

```sh
bash scripts/verify-required-ci.sh --self-test
bash scripts/verify-release-bundle.sh --self-test     # GNU coreutils only
bash scripts/verify-release-package.sh --self-test    # GNU coreutils only
bash -n scripts/observe-release-visibility.sh scripts/verify-release-canary-pr.sh
```

**Two of those do not run on macOS.** `verify-release-bundle.sh` and
`verify-release-package.sh` use `find -printf`, which is a GNU extension that
BSD `find` does not implement, so on macOS they exit 1 with
`find: -printf: unknown primary or operator` before testing anything. That is a
portability gap in the scripts, not a failure you introduced — they run on
ubuntu in `Required CI` and in the release workflow, which is the only place
they are load-bearing. `verify-required-ci.sh --self-test` and the `bash -n`
checks work everywhere.

The `metal-smoke` job (Cold Metal daemon smoke, macOS-only, in `Required CI`
itself) runs the opposite direction of coverage: `--workspace --lib`,
`tests/daemon_test.rs`, and `tests/ready_regression_test.rs` (nw-461) all run
there too, so a macOS-only regression in the Rust suite — the kind that
`find -printf` above misses in the other direction — is caught by CI instead
of only on a contributor's own Mac (the project is developed on macOS and
released from Linux runners, so both directions of platform divergence are
real; see the nw-461 backlog item for three that were not caught until a human
hit them).

The release workflow also has positive and negative controls. They build and
attest artifacts but never call Release Please, create a tag/release, or publish
npm. Each run creates a temporary automation-authored canary branch and PR,
observes that the real ruleset blocks it while `Required CI` is absent or held
in `action_required`, then closes the PR and deletes the branch. It also queries
GitHub tags, public/private releases, and the exact synthetic npm version before
and after the matrix; the evidence is observed state, not a skipped-job claim:

```sh
SHA=$(git rev-parse origin/main)
gh workflow run release-please.yml --ref main -f operation=dry-run -f candidate_sha="$SHA" -f fault_mode=none
gh workflow run release-please.yml --ref main -f operation=dry-run -f candidate_sha="$SHA" -f fault_mode=fail -f fault_target=x86_64-unknown-linux-gnu
gh workflow run release-please.yml --ref main -f operation=dry-run -f candidate_sha="$SHA" -f fault_mode=omit -f fault_target=aarch64-apple-darwin
```

Preserve the `release-gate-evidence-*` artifact from each run. The `none` run
must validate all eight files. The `fail` and `omit` runs must show that an
incomplete matrix is rejected while the exact synthetic tag, release, and npm
version remain absent. The evidence must also contain the canary PR's blocked
merge state and absent/`action_required` workflow observation.

A private draft can be resumed only from the completed release workflow run
whose artifacts and attestations belong to the same exact SHA. Release
bundles and npm packages are kept for 1 day, so `resume` and `recover-npm`
must run within 24 hours of the source run; after that, delete the draft and
re-run the release. Resume deletes
and deterministically replaces only that release ID's private assets. If that
source run is incomplete, delete only the explicitly bound private draft and
then repair/re-run Release Please; cleanup refuses a public release or visible
tag. If the repair changes the release source, prepare a replacement release PR
for the still-unpublished version, using its generated `release-please--`
branch name, title, release-note body and `autorelease: pending` label.
Require the normal checks on its exact head
before merging. Release Please then binds the replacement draft to that merge
commit; do not re-label the old merged PR or move a public tag to newer code.
If GitHub publication succeeded but npm did not, the npm-only recovery
revalidates the public release, exact tag/SHA, eight remote digests, package
contents, and registry identity before publishing or accepting an already
identical immutable version:

```sh
gh workflow run release-please.yml --ref main -f operation=resume \
  -f candidate_sha="$SHA" -f release_id="$RELEASE_ID" \
  -f release_tag="$TAG" -f source_run_id="$SOURCE_RUN_ID"
gh workflow run release-please.yml --ref main -f operation=cleanup-draft \
  -f candidate_sha="$SHA" -f release_id="$RELEASE_ID" -f release_tag="$TAG"
gh workflow run release-please.yml --ref main -f operation=recover-npm \
  -f candidate_sha="$SHA" -f release_id="$RELEASE_ID" \
  -f release_tag="$TAG" -f source_run_id="$SOURCE_RUN_ID"
```

### Code conventions

- `thiserror` for all public error types in library crates
- `anyhow` only in the binary and engine integration code
- `tracing` for logging, never `println!` in library crates
- No `unwrap()` or `expect()` in library code outside of tests
- Parameterized queries for all LadybugDB operations (no string interpolation)
