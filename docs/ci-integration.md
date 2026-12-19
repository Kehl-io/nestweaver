# CI Integration Guide

NestWeaver's CI integration posts **cross-repo blast radius analysis** directly
on pull requests and merge requests. When a developer changes a function
signature, renames a type, or removes an export, NestWeaver identifies every
caller across every indexed repo and comments on the PR with a severity-ranked
impact report — before the change merges.

## Quick Start: GitHub Actions

Add this workflow to `.github/workflows/nestweaver.yml`:

```yaml
name: NestWeaver Impact Analysis
on:
  pull_request:
    types: [opened, synchronize]

jobs:
  impact:
    runs-on: ubuntu-latest
    permissions:
      pull-requests: write          # required for PR comments
    steps:
      - uses: actions/checkout@v7
        with:
          fetch-depth: 0            # full history needed for diff
      - uses: Kehl-io/nestweaver/.github/actions/nestweaver-impact@v12.2.6
        with:
          server: ${{ secrets.NESTWEAVER_URL }}
          token: ${{ secrets.NESTWEAVER_TOKEN }}
          version: "12.2.6"
```

That's it. The action diffs the PR against the base branch, sends the changed
symbols to your NestWeaver server, and posts a comment with the results.

**Pin the action to a release tag.** There is no moving major tag (`@v1`,
`@v12`); reference an exact release such as `@v12.2.6` (or a commit SHA) and
bump it when you upgrade. The `version` input (default `latest`) separately
selects which CLI release the action installs; set it to the same release to
keep the action and the CLI in step.

## Quick Start: GitLab CI

Add this to your `.gitlab-ci.yml`:

```yaml
include:
  - remote: 'https://raw.githubusercontent.com/Kehl-io/nestweaver/main/ci/gitlab-template.yml'

nestweaver-impact:
  extends: .nestweaver-impact
  variables:
    NESTWEAVER_URL: $NESTWEAVER_URL
    NESTWEAVER_TOKEN: $NESTWEAVER_TOKEN
    GITLAB_TOKEN: $GITLAB_TOKEN
```

The template runs on `merge_request_event` pipelines, analyses the diff, and
posts a note on the MR.

## Required Variables / Secrets

| Variable | Platform | Description |
|---|---|---|
| `NESTWEAVER_URL` | Both | gRPC URL of the NestWeaver server (e.g. `https://nestweaver.internal:9378`) |
| `NESTWEAVER_TOKEN` | Both | API bearer token for authenticating with the server |
| `GITHUB_TOKEN` | GitHub | Automatically provided by Actions — used to post PR comments. Ensure the workflow has `pull-requests: write` permission. |
| `GITLAB_TOKEN` | GitLab | **Project Access Token** with `api` scope and Developer role or higher. See note below. |

### GitLab token gotcha

GitLab's `CI_JOB_TOKEN` **cannot** post merge request comments — the Notes API
is explicitly out of scope for job tokens (see
[GitLab issue #464591](https://gitlab.com/gitlab-org/gitlab/-/issues/464591)).
You must create a Project Access Token:

1. Go to **Settings > Access Tokens**.
2. Create a token with the **`api`** scope and **Developer** (or higher) role.
3. Add it as a **masked** CI/CD variable named `GITLAB_TOKEN`.

## Configuration Options

Both the GitHub Action and GitLab template accept two optional flags that
control when the CI job exits non-zero:

### `fail-on-breaking`

Only fails the job when the impact report contains **BREAKING** severity
changes — a removed function still called elsewhere, a changed signature with
downstream callers, etc. Server errors (unreachable server, timeout) still
exit 0 so a NestWeaver outage doesn't block your entire pipeline.

**Use case:** Gate merges on cross-repo breaking changes without coupling
pipeline availability to the NestWeaver server.

GitHub Actions:
```yaml
- uses: Kehl-io/nestweaver/.github/actions/nestweaver-impact@v12.2.6
  with:
    server: ${{ secrets.NESTWEAVER_URL }}
    token: ${{ secrets.NESTWEAVER_TOKEN }}
    version: "12.2.6"
    fail-on-breaking: true
```

GitLab CI:
```yaml
nestweaver-impact:
  extends: .nestweaver-impact
  variables:
    NESTWEAVER_FAIL_ON_BREAKING: "true"
```

### `fail-on-error`

Fails the job if the NestWeaver server is unreachable or returns an error.
Opt-in strict mode for teams that require impact analysis on every PR and
treat a missing report as a pipeline failure.

GitHub Actions:
```yaml
- uses: Kehl-io/nestweaver/.github/actions/nestweaver-impact@v12.2.6
  with:
    server: ${{ secrets.NESTWEAVER_URL }}
    token: ${{ secrets.NESTWEAVER_TOKEN }}
    version: "12.2.6"
    fail-on-error: true
```

GitLab CI:
```yaml
nestweaver-impact:
  extends: .nestweaver-impact
  variables:
    NESTWEAVER_FAIL_ON_ERROR: "true"
```

### Other inputs and outputs

The GitHub Action also accepts `severity` (minimum severity to report:
`breaking`, `warning` or `info`; default `info`), `comment` (post a PR comment;
default `true`) and `version` (CLI release to install; default `latest`). It
sets two step outputs: `has-breaking` (`true`/`false`) and `impact-count` (the
total number of impacted symbols).

### Defaults

Both flags default to `false`. With defaults, a server outage logs a warning
and the job exits 0 — the PR is never blocked by NestWeaver infrastructure
issues.

### Additional GitLab options

The GitLab template also accepts `NESTWEAVER_MIN_SEVERITY` to filter the
report. Valid values: `breaking`, `warning`, `info` (default: `info`).

### GitLab Code Quality report (MR widget)

The GitLab template also emits a **Code Quality** report
(`gl-code-quality-report.json`, in the CodeClimate format) and wires it via
`artifacts.reports.codequality`, so impacted callers surface as inline
annotations in the merge-request **Code Quality** widget — in addition to the
posted comment. It is generated from `impact.json` and is **always** written
(an empty `[]` when the server is unavailable or there are no impacts), so the
report reference never dangles.

- **Severity map:** Breaking → `critical`, Warning → `major`, Info → `info`.
- **`check_name`:** `nestweaver/impact`.
- **`fingerprint`:** a stable blake3 hash of the affected + change canonical IDs
  and the affected file, so GitLab deduplicates and tracks the same finding
  across commits.
- **`location`:** the affected caller's repo-relative file and line
  (`lines.begin` clamped to ≥ 1).

To generate the report yourself:

```sh
nestweaver format-comment --input impact.json --codequality-out gl-code-quality-report.json
```

## Example PR Comment Output

When the action runs, it posts (or updates) a comment like this:

```markdown
## NestWeaver Impact Analysis

| Severity | Count | Repos Affected |
|----------|-------|----------------|
| BREAKING | 3     | billing-service, admin-dashboard |
| WARNING  | 2     | notification-service |

<details>
<summary>BREAKING: processPayment — signature changed (3 callers)</summary>

| Caller | File | Line | Issue |
|--------|------|------|-------|
| billing-service | src/webhook.rs | 42 | Missing parameter `idempotencyKey` |
| admin-dashboard | src/refund.tsx | 118 | Missing parameter `idempotencyKey` |
| billing-service | src/retry.rs | 87 | Missing parameter `idempotencyKey` |

</details>

<details>
<summary>WARNING: PaymentStatus — new variant added (2 consumers)</summary>

| Consumer | File | Line | Issue |
|----------|------|------|-------|
| notification-service | src/handlers/payment.rs | 34 | Non-exhaustive match on PaymentStatus |
| notification-service | src/templates.rs | 91 | Non-exhaustive match on PaymentStatus |

</details>
```

The comment is updated in-place on subsequent pushes (identified by a hidden
marker), so the PR never accumulates duplicate comments.

For large PRs, the comment shows the top 50 symbols by severity. The full
report is always available as a CI artifact (`impact.json`, retained for 30
days).

## API Contract Diff (spec-level)

The impact report above catches **code-symbol** breaks (a removed function, a
changed signature). To catch **API-contract** breaks — a removed response field,
a changed field type, a newly-required request field — diff two versions of an
OpenAPI spec directly. This needs no server and no graph; it reads two files.

```bash
# Fails the job (exit 1) if any BREAKING change is found between the base and
# head versions of the spec.
nestweaver contracts diff \
  --base <(git show "$BASE_SHA:api/openapi.yaml") \
  --head api/openapi.yaml \
  --fail-on-breaking
```

BREAKING = endpoint removed, response field removed, field type changed, a
request field made newly required, or a request-parameter or success-status
change a caller would notice: a parameter that became required, changed type or
moved location (for example from query to header), a removed path parameter,
or a removed `2xx` response code that no remaining code or range covers (`200`
replaced by `2XX` is not breaking). Compatible additions (a new endpoint, a new
optional field or parameter, a relaxed requirement, a removed optional
query/header/cookie parameter) are reported as INFO and do not fail the job.
Parameter and response-status changes are new in this release, so
`--fail-on-breaking` can now fail on specs that used to pass. Add `--json` for a
machine-readable report. See `nestweaver contracts diff --help`.

## Blast Radius as SARIF (code scanning / PR annotations)

The impact report posts a PR **comment**. To surface blast radius as inline
**code-scanning annotations** on the PR's "Files changed" tab (and in the
Security tab), emit [SARIF](https://sarifweb.azurewebsites.net/) and upload it.
This needs no server — `pr-impact` runs against a local `nestweaver.lbug` index
and drives the same hardened blast-radius engine as everything else.

```yaml
# .github/workflows/blast-radius.yml
name: Blast Radius
on: pull_request
permissions:
  contents: read
  security-events: write   # required to upload SARIF
jobs:
  blast-radius:
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@v7
        with: { fetch-depth: 0 }   # need the merge-base
      # ... install nestweaver and build/restore the index (nestweaver.lbug) ...
      # Standard artifacts use the daemon even if a bypass is requested.
      # Direct-store tests belong to a separate unpublished CI artifact;
      # see docs/testing/release-daemon-fixtures.md for its required gates.
      # After upgrading NestWeaver, re-index once: `stale-check` does not
      # detect a resolver-generation bump. See "Index freshness gate".
      - name: Blast radius (SARIF)
        run: |
          base="$(git merge-base "origin/${GITHUB_BASE_REF}" HEAD)"
          nestweaver pr-impact --base "$base" --sarif > blast-radius.sarif
      - uses: github/codeql-action/upload-sarif@v4
        with:
          sarif_file: blast-radius.sarif
          category: nestweaver-blast-radius
```

The SARIF carries the full trust contract. Two rendering tiers apply on
GitHub: **results and tool-execution notifications render in the PR / Security
tab**, while the namespaced `nestweaver/*` property bags are preserved but NOT
displayed by GitHub's UI — they are for machine consumers (gating scripts,
SARIF viewers, downstream tooling) reading the file directly:

- **`invocations[].executionSuccessful` + `toolExecutionNotifications`** — a
  degraded/incomplete run is visible, never silently reported as "clean".
- **`run.properties["nestweaver/gateState"]`** — `ok` / `degraded-unknown` /
  `risk-flagged`. A degraded run is `degraded-unknown`, never `risk-flagged`.

  **Changed in 9.4.0 (nw-467) — gate on this, not on `status`.** `gateState` and
  `status` are two axes. A run that stopped at its configured traversal depth is
  `status: partial` and now gates `ok`: it is *bounded*, not degraded. Previously
  any non-`complete` status forced `degraded-unknown`, and because the default
  depth of 3 truncates on essentially every non-trivial change, `ok` was
  effectively unreachable — measured on a real graph, depth 3, 5, 8 and 15 (the
  schema maximum) all truncate. That made the field carry no information, so
  consumers learned to ignore it and then missed it when it fired for a real
  reason. `degraded-unknown` is now reserved for stale, errored, refused or
  cancelled runs.

  **If your gate script tests `status == "complete"`, it never passed under
  default settings and should move to `gateState != "degraded-unknown"`.** The
  bound itself is not hidden: `nestweaver/coverage.traversalTruncated` and the
  `depth-truncated` entry in `nestweaver/blindSpots` report it exactly as before.
- **`nestweaver/coverage`** (repos in scope / not indexed / stale / truncated)
  and **`nestweaver/blindSpots`** — the inherent static gaps (`dynamic-dispatch`,
  `reflection`, `config-wiring`, `codegen`) plus run-specific ones
  (`pruned-below-threshold` for score-threshold pruning, `depth-truncated` for the
  depth cap, `not-indexed`) — so "no impact" is distinguishable from "incomplete
  coverage".
- **`result.rank`** ranks affected symbols by impact score; **`nw/contract-break`**
  results carry `severitySource: contract-verified` (a real signature diff),
  distinct from the reach-based cross-repo hints (`severitySource: reach-only`).

### Field naming: MCP JSON vs SARIF

The trust contract is one contract serialized on two surfaces with different
casing conventions — this is deliberate, not drift. MCP/JSON tool output uses
`snake_case` (Rust serde defaults); the SARIF *property-bag keys* follow the
SARIF ecosystem's `camelCase` convention, namespaced under `nestweaver/`.
Integrators parsing both surfaces should map:

| MCP / JSON (snake_case) | SARIF property bag (camelCase key)                |
| ----------------------- | ------------------------------------------------- |
| `gate_state`            | `run.properties["nestweaver/gateState"]`          |
| `status`                | `run.properties["nestweaver/status"]`             |
| `risk_level`            | `run.properties["nestweaver/riskLevel"]`          |
| `affected_symbol_count` | `run.properties["nestweaver/affectedSymbolCount"]` |
| `returned_affected_symbol_count` | `run.properties["nestweaver/returnedAffectedSymbolCount"]` |
| `affected_symbols_truncated` | `run.properties["nestweaver/affectedSymbolsTruncated"]` |
| `blind_spots`           | `run.properties["nestweaver/blindSpots"]`         |
| `analysis_direction`    | `run.properties["nestweaver/analysisDirection"]`  |
| `coverage`              | `run.properties["nestweaver/coverage"]`           |
| (per-result severity provenance) | `result.properties["nestweaver/severitySource"]` |

`affected_symbol_count` is the authorized total before the presentation
`limit`; `returned_affected_symbol_count` is the number of rows actually
serialized. Authorization redaction always precedes count exposure and SARIF
rendering, so hidden symbols cannot influence these totals or appear as SARIF
results.

Two things do **not** change casing across surfaces:

- **Enum values** are identical everywhere (e.g. `degraded-unknown`,
  `dynamic-dispatch`, `contract-verified`).
- **The `coverage` object's inner keys** stay `snake_case` inside the SARIF
  property bag too (`stale_repos`, etc.) — the object is embedded verbatim;
  only the top-level property-bag *keys* are camelCase.

This is advisory: the workflow never fails the build. To gate, add a separate
step that inspects `gateState`/`nw/contract-break` and exits non-zero, or use
`pr-impact --base "$base" --strict`. By default `--strict` exits non-zero **only
on a contract-verified breaking change** (a decidable signature break), never on
the risk heuristic and never on a degraded/incomplete run. Tune it per team via
the `[pr_impact]` section of `nestweaver-instance.toml`:

```toml
[pr_impact]
# Block --strict on a contract-verified breaking change (BreakTier::Breaking).
strict_block_on_breaking = true   # default
# Also block on a *complete* High-risk (heuristic) run (GateState::RiskFlagged).
strict_block_on_high_risk = false # default — the risk score stays advisory
```

**Locally**, the same output is one command away — `nestweaver hooks --install`
adds an advisory pre-push check (`nestweaver hooks --help`; it runs
`nestweaver pr-impact --base` against the merge-base), and `--sarif` can be opened
in the VS Code *SARIF Viewer* extension for inline review before you push. Run
from a subdirectory, `hooks --install` binds the database at the repository
root unless you pass `--db`. `hooks --uninstall` removes only NestWeaver's own
hook; when it is not installed, an older backup is left alone.

## Selecting tests with `affected-tests`

`nestweaver affected-tests` maps a change to the test files it should run, in
priority tiers, with a `recommendation` (`run-full-suite` on any degraded run).
It needs a local index of the repository under test.

```bash
# Diff against a ref. This compares the ref to the WORKING TREE
# (`git diff --name-only <ref>`), so uncommitted edits are included and it is
# NOT the merge-base diff; pass a merge-base sha if that is what you want.
nestweaver affected-tests --base-ref "$(git merge-base origin/main HEAD)" --json

# Or name the changed files (repo-relative) yourself.
nestweaver affected-tests --files src/auth.rs,src/db.rs --repo my-service --json
```

The selection is scoped to ONE repository, and repo-relative paths resolve in
that repository only:

- With `--base-ref`, the default is the indexed repo checked out at the
  working directory's git root.
- With `--files`, the default is the only indexed repo. When several repos are
  indexed, `--repo <name or UID>` is required; without it the command refuses
  with exit **64** ("could belong to any of N indexed repositories … pass
  --repo").
- `--repo` naming no indexed repo exits **2**.
- `--files` and `--base-ref` cannot be combined (exit 64). Over MCP, passing
  `changed_files`/`files` together with `base_ref` is likewise refused, and the
  `repo` argument names the repository `base_ref` diffs.

`--json` names the repository it diffed, and each changed symbol carries its
`repo_uid`. The Git calls that compute the diff run with the repository's own
programs (fsmonitor, hooks, filter and diff drivers) disabled, and pass
`--ignore-submodules=dirty`, so a submodule's own filter programs never run
either. A submodule whose recorded commit moved still shows as changed.

## Measuring your own miss rate

`affected_tests` selections are recorded locally (`<db>.rts_selections.jsonl`;
opt out with `NESTWEAVER_RTS_NO_RECORD=1`). Feed it ground truth from the
periodic full-suite run the selection wedge already requires, and NestWeaver
reports its own measured recall — the number competitors like Facebook PTS
(>99.9% faulty-change recall) and Launchable (empirical confidence curves)
publish, computed on *your* history:

```yaml
# after the periodic FULL test run (same sha the selection ran against):
- name: Report full-suite outcome to NestWeaver
  if: always()
  run: |
    if [ -s failed-test-files.txt ]; then
      nestweaver rts-eval record-truth --sha "$GITHUB_SHA" \
        --failed-test-files $(cat failed-test-files.txt) \
        --total-test-files "$(wc -l < all-test-files.txt)"
    else
      nestweaver rts-eval record-truth --sha "$GITHUB_SHA" --none-failed \
        --total-test-files "$(wc -l < all-test-files.txt)"
    fi
- name: Selection quality report
  run: nestweaver rts-eval report --json
```

`rts-eval report` joins selections with truth by commit sha and emits rolling
**file recall** (of the test files that failed in full runs, how many the
selection had included — the safety-relevant number), **change recall**
(failing runs where ≥1 failed file was selected), **selection breadth**
(honestly *not* labelled precision — unexecuted selected tests have unknown
outcomes), and a file-count **time-saved proxy**. Below 10 joined pairs the
report refuses to print percentages at all, and `affected_tests` results only
carry the in-band `measured` field once that bar clears — an unmeasured
selection never reads as a measured guarantee.

## How accurate is this, honestly?

Published research measures static regression test selection against *dynamic*
(coverage-traced) selection as the oracle. The result you should know before
trusting `affected_tests`:

| Approach | Safety violations vs dynamic oracle | Source |
| --- | --- | --- |
| Dynamic, file-level (Ekstazi) | analytically safe (proof, not a statistic) | ISSTA 2015 |
| Static, **class**-level | 0.2% of revisions (avg magnitude 6.8%) | FSE 2016, 985 revisions / 22 projects |
| Static, **method/symbol**-level | **10.6% of revisions (avg 15.6%)** | FSE 2016 |
| Reflection-unaware static | 5.8% average safety violation | OOPSLA 2019, 1173 versions / 24 projects |

NestWeaver's selection is static and symbol-granular — the row with the worst
published safety record — and **reflection is the dominant named cause** of
static RTS false negatives, which is exactly why `dynamic-dispatch` and
`reflection` are declared blind spots on every result.

What we do about it, rather than hiding it:

- **We never claim safety.** The tiers are a prioritized signal; `status`,
  `gate_state`, and `recommendation` tell CI when not to trust them.
- **Degraded runs widen, never narrow** — `recommendation: run-full-suite`.
- **Unrecognized file types widen too** — a changed file whose extension the
  indexer doesn't know (Makefile, CI YAML, `.sql`, `.proto`, …) can't be mapped
  to symbols, so the result reports `status: partial` with
  `recommendation: run-full-suite` instead of silently reporting `complete`.
  Markdown-only changes stay `complete` (docs can't break code).
- **Changed and recently-failed tests are always included** regardless of what
  the graph says, so the common miss cases are covered by rule rather than by
  traversal.
- **We measure our own miss rate** (see above) instead of asserting one. No
  coverage-based vendor publishes an accuracy number at all; the only published
  figures in this space come from ML-based tools.

The honest summary: run `affected_tests` for fast feedback, keep a periodic
full-suite run as the safety net, and use `rts-eval report` to learn what your
*actual* recall is on your codebase rather than trusting anyone's marketing.

## Index freshness gate

`affected_tests` and blast-radius results are only as current as the index.
`stale-check` doubles as a CI freshness gate, with four distinct exit codes:

| Exit | Meaning | CI response |
|------|---------|-------------|
| `0` | Every repo is current and completely indexed | proceed |
| `1` | **The check itself failed** (bad `--db`, unreachable daemon, git error) | investigate — this is not a staleness signal |
| `2` | At least one repo needs re-indexing | re-index, then re-run |
| `64` | The command was invoked incorrectly (unknown flag, bad value) | fix the invocation — `EX_USAGE` from `sysexits.h` |

Usage errors exit `64`, not clap's default of `2`. They used to share `2` with
"needs re-indexing", so `nestweaver stale-chekc` and real drift were the same
signal and a gate could not tell a typo from a finding.

Exit `1` is reserved for a check that could not answer, following the same
convention as `terraform plan -detailed-exitcode` and `git diff --exit-code`.
Collapsing "found drift" into the error code is how a gate ends up unable to
distinguish a stale graph from a crashed check — the two need opposite
responses.

These conditions produce exit `2`:

| `status` | Meaning |
|----------|---------|
| `stale` | indexed SHA is behind git HEAD |
| `incomplete` | the SHA was recorded but the content never landed (interrupted index) — the repo compares equal to HEAD while serving an empty graph |
| `missing` | the registered working tree is absent |
| `unverifiable` | the path exists, but NestWeaver could not verify the registered checkout. The result omits live HEAD. |
| `outdated_resolver` | the repo is at HEAD and fully indexed, but its edges were written by an older resolver generation (**new in 9.0.0**) |

`outdated_resolver` is the only one no git comparison can find: such a repo sits
exactly *at* HEAD with every file unchanged. It reuses exit `2` deliberately —
the remedy is identical, and every gate already written against `2` therefore
catches a resolver-generation upgrade with no edit. The independent
`resolver_stale` boolean on each row carries the fact even when `status` reports
a git reason instead, and `resolver_stale_repos` lists the URLs.

**Re-index with `--force`.** `nestweaver index --repo <path>` is incremental and
is a no-op on an `outdated_resolver` repo — it reports `0 modified`, writes
nothing, and leaves the old generation recorded. Only `--force` clears it.

For `unverifiable`, check the path before updating the index. Restore the
registered checkout if it moved. For a deliberately indexed Git subdirectory
that predates checkout provenance, confirm the enclosing checkout and
explicitly re-index the intended directory to record its binding.

**Gate on `any_needs_reindex`** (or on exit `2`). `any_stale` and `is_stale`
mean *behind HEAD* specifically, so a repo that is at HEAD but incompletely
indexed reports `is_stale: false` with `needs_reindex: true`. The JSON also
carries two arrays so a job can name what to act on: `needs_reindex_repos` is
the actionable set matching the exit code, and `stale_repos` is the
behind-HEAD subset. Gate on `needs_reindex_repos` — `stale_repos` will not
name an `incomplete`, `missing`, `unverifiable` or `outdated_resolver` repo. A third array,
`resolver_stale_repos`, names the generation-stale subset. Note that
`stale_repos` means *behind HEAD* on this command and *generation-stale repo
UIDs* on `hub_nodes`/`bridge_nodes` — different populations under one name,
which is why the new list did not reuse it.

```yaml
- name: Fail if the NestWeaver index needs re-indexing
  run: |
    # `run:` executes under `bash -e`, so a non-zero exit would abort the
    # step before `case` ever runs. Capture the status instead.
    rc=0
    nestweaver stale-check --db nestweaver.lbug || rc=$?   # 0 ok · 1 failed · 2 re-index · 64 bad usage
    case $rc in
      0) ;;
      2) echo "::error::NestWeaver index is out of date"; exit 1 ;;
      64) echo "::error::stale-check was invoked incorrectly"; exit 1 ;;
      *) echo "::error::stale-check could not run"; exit 1 ;;
    esac
```

Read/lookup commands against a non-existent database also fail (exit 1,
`db_not_found`) instead of creating an empty DB and reporting success — a CI
job pointed at the wrong `--db` path fails loudly rather than passing on an
empty graph.

### The resolver-generation upgrade, and what this gate used to miss

Through 8.x, `stale-check` derived `status` from three conditions only —
`missing`, `incomplete`, and indexed-SHA-behind-`HEAD`. **It never consulted
`<db>.resolver_generation.json`**, so when a NestWeaver upgrade bumped
`RESOLVER_GENERATION` every repo in an existing graph reported `ok` and the gate
exited `0` while the graph's edges were the ones the *old* resolver wrote.
Verified against a generation-3 sidecar on the 8.x binary: `up to date`, exit 0.

**9.0.0 bumps `RESOLVER_GENERATION` 3 → 4 and adds the fourth rung.** A
generation-stale repo now reports `status: "outdated_resolver"` with
`resolver_stale: true` and `needs_reindex: true`, and the command exits `2`. The
gate recipe above needs no change — `any_needs_reindex` and exit `2` already
cover it. **This is a behaviour change to a CI-facing exit code:** a job pointed
at a graph built by 8.x will start failing on the first run after the upgrade,
which is the intended signal.

Until each repo is re-indexed, its rankings are computed over stale edges, C and
C++ `MEMBER_OF` edges do not exist at all, and C++ `IMPORTS` edges are missing.

To name the generation-stale subset specifically:

```yaml
- name: Report which repos predate the current resolver generation
  run: |
    nestweaver stale-check --json --db nestweaver.lbug \
      | jq -r '.resolver_stale_repos[]'
```

`hubs`, `bridges`, `repo-map`, `ranking rank` and `summary --level hub` also
disclose it (`rankings_stale` / `stale_repos` on `--json`, a stderr warning
otherwise). `blast-radius` / `pr-impact`, `detect-changes` and
`affected-tests` degrade their answer (and list the repo in
`resolver_stale_repos`) when a stale repository owns a changed file or is
linked to one; any other stale repository is only named in a
`resolver-generation-stale-unrelated` warning. `clusters`, `generate-guide`,
PPR-backed `context` and the web UI do not disclose it. Do not read the absence
of a warning on those as evidence of freshness.

`detect-changes` and `blast-radius` report the same `risk` and `gate_state` for
the same files. One difference is deliberate and disclosed: when only
`detect-changes`'s process-traversal work budget runs out, `status` is
`partial`, `work_budget_exceeded` is `true` and a `change-impact-work-budget`
warning is printed, but `gate_state` stays the shared `blast-radius` verdict.
The 60-second read deadline, an incomplete symbol scan, a stale resolver and
unassessed changed files still gate `degraded-unknown`. Counts: `detect-changes`
`changed_symbol_count` is the symbols defined in the changed files (the same
name and population `blast-radius` uses), and `dependent_symbol_count` is the
transitive dependents, equal to `blast-radius`'s `affected_symbol_count`. It is
null when no blast-radius verdict was produced, and
`dependent_symbol_count_relation` is `gte` when the count is a floor. Its
own `affected_symbol_count` is the legacy name for the changed count, and
`blast_radius` is changed symbols plus affected processes; neither is the
dependent count.

**`dead-code` does not disclose — it refuses**, and it exits `2` doing so. Its
output is a list of symbols to *delete*, computed by walking forward from entry
points, so a missing edge can only fail to reach a live symbol: the error is
one-directional and points at deleting live code. On a generation-stale graph
every route (CLI direct, CLI via daemon, `--json`, MCP `dead_code`) returns
`refused: true` with `reason: "outdated_resolver"`, `resolver_stale_repos`, and
a `remedies` array whose `command` is a ready-to-run
`nestweaver index --repo <path> --force`. There is **no `unreachable_symbols`
key** on a refusal and no override flag: re-index and re-run.

```yaml
- name: Dead-code review candidates
  run: |
    rc=0
    nestweaver dead-code --json --db nestweaver.lbug > dead-code.json || rc=$?
    case $rc in
      0) ;;
      2) echo "::error::dead-code refused — re-index first"
         jq -r '.remedies[].command' dead-code.json; exit 1 ;;
      *) echo "::error::dead-code could not run"; exit 1 ;;
    esac
```

### Exit `2` is overloaded across commands

`stale-check` uses `2` for "needs re-index"; `dead-code` uses `2` for "refused,
re-index first" (the same `EXIT_NEEDS_REINDEX`, **new in 9.0.0** — it exited `0`
with a list through 8.x); `pr-impact --strict` uses `2` (`EXIT_STRICT_BLOCK`)
for "blocked on a contract-verified breaking change"; most other commands use
`2` for "not found". A shared `case $rc in 2) ... esac` helper reused across
two of these does the wrong thing. Interpret `2` per-command.

## Networking

### GitHub-hosted runners

GitHub-hosted runners run on GitHub's infrastructure and need to reach your
NestWeaver server over the public internet. Recommended setup:

- Expose the NestWeaver gRPC port behind TLS (e.g. via a load balancer or
  reverse proxy).
- Authenticate with a bearer token (`NESTWEAVER_TOKEN`).
- Restrict access by IP range if desired — GitHub publishes their runner IP
  ranges via the [meta API](https://api.github.com/meta).

### Self-hosted runners (GitHub or GitLab)

Self-hosted runners typically share a network with the NestWeaver server.
Point `NESTWEAVER_URL` at the internal address (e.g.
`http://nestweaver.internal:9378`) — no TLS or public exposure required.

### GitLab CI

GitLab CI runners are usually self-hosted and already on the same network as
the NestWeaver server. If you use GitLab SaaS with shared runners, the same
public-facing TLS setup as GitHub-hosted runners applies.

## Troubleshooting

### Server unreachable

- Verify `NESTWEAVER_URL` is correct and includes the port.
- Check firewall rules between the CI runner and the NestWeaver server.
- If using TLS, confirm the certificate is valid and the runner trusts the CA.
- Enable `fail-on-error: true` temporarily to surface connection errors as
  job failures instead of silent warnings.

### Token issues

- Confirm `NESTWEAVER_TOKEN` is set and not expired.
- Check the token has the correct scope for impact analysis.
- Ensure the secret is not accidentally masked in a way that truncates it
  (GitLab masks values shorter than 8 characters).

### No comment posted (GitHub)

- The workflow must have `pull-requests: write` permission. Add the
  `permissions` block shown in the Quick Start example.
- If the repo is in an organization with restricted default permissions,
  explicitly grant the permission in the workflow file.

### No comment posted (GitLab)

- `CI_JOB_TOKEN` will **not** work — use a Project Access Token with `api`
  scope. See the [GitLab token gotcha](#gitlab-token-gotcha) section above.
- Verify the token's role is Developer or higher.

### Large PRs truncated

The PR comment shows the top 50 symbols ranked by severity. The full
untruncated report is saved as a CI artifact (`impact.json`). Download it
from the job's artifact page or via the API for programmatic consumption.

### Pipeline blocked unexpectedly

If the job is failing when you don't expect it to, check which flags are
enabled. With `fail-on-breaking: true`, any BREAKING impact will fail the job.
With `fail-on-error: true`, server connectivity issues will also fail it.
Set both to `false` (the default) while debugging.
