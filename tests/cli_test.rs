use assert_cmd::Command;
use assert_cmd::assert::OutputAssertExt;
use nestweaver_engine::sidecar_path;
use predicates::prelude::PredicateBooleanExt;
use predicates::str::contains;
use std::process::Command as StdCommand;

fn nestweaver_cmd() -> Command {
    let mut cmd = Command::cargo_bin("nestweaver").unwrap();
    // nw-261: pin miette's render width so a diagnostic phrase cannot be split
    // mid-assertion by the runner's terminal geometry. A test asserting WHAT a
    // message says must not depend on HOW WIDE the terminal was. Tests that
    // exercise wrapping itself override or remove this deliberately.
    cmd.env("NESTWEAVER_DIAGNOSTIC_WIDTH", "1000");
    cmd.env("NESTWEAVER_NO_DAEMON", "1")
        .env("NESTWEAVER_ALLOW_NO_DAEMON", "1");
    cmd
}

#[test]
fn cli_ui_shows_help() {
    nestweaver_cmd()
        .args(["ui", "--help"])
        .assert()
        .success()
        .stdout(predicates::str::contains("--port"));
}

#[test]
fn cli_shows_version() {
    // Assert against the actual package version so this test survives release
    // bumps (release-please advances the workspace version on `main`).
    nestweaver_cmd()
        .arg("--version")
        .assert()
        .success()
        .stdout(contains(env!("CARGO_PKG_VERSION")));
}

#[test]
fn generate_guide_output_creates_marked_file() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("guide.lbug");
    nestweaver_store::GraphStore::open_or_create(&db).unwrap();
    let output = dir.path().join("AGENTS.md");

    nestweaver_cmd()
        .args([
            "generate-guide",
            "--db",
            db.to_str().unwrap(),
            "--output",
            output.to_str().unwrap(),
        ])
        .assert()
        .success()
        .stderr(contains("Guide written to"));

    let text = std::fs::read_to_string(&output).unwrap();
    assert!(text.starts_with("<!-- nestweaver:begin -->\n"), "{text}");
    assert!(text.contains("rules_version:"), "{text}");
    assert!(
        text.trim_end().ends_with("<!-- nestweaver:end -->"),
        "{text}"
    );
}

#[test]
fn generate_guide_output_updates_only_the_marked_section() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("guide.lbug");
    nestweaver_store::GraphStore::open_or_create(&db).unwrap();
    let output = dir.path().join("AGENTS.md");
    std::fs::write(
        &output,
        "KEEP-ABOVE\n<!-- nestweaver:begin -->\nOLD\n<!-- nestweaver:end -->\nKEEP-BELOW\n",
    )
    .unwrap();

    nestweaver_cmd()
        .args([
            "generate-guide",
            "--db",
            db.to_str().unwrap(),
            "--output",
            output.to_str().unwrap(),
        ])
        .assert()
        .success()
        .stderr(contains("Updated NestWeaver section"));

    let text = std::fs::read_to_string(&output).unwrap();
    assert!(text.starts_with("KEEP-ABOVE\n"), "{text}");
    assert!(text.contains("\nKEEP-BELOW\n"), "{text}");
    assert!(!text.contains("OLD"));
    assert!(text.contains("rules_version:"), "{text}");
}

#[test]
fn generate_guide_output_refuses_an_unmarked_file() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("guide.lbug");
    nestweaver_store::GraphStore::open_or_create(&db).unwrap();
    let output = dir.path().join("AGENTS.md");
    let original = "# Hand written\n";
    std::fs::write(&output, original).unwrap();

    nestweaver_cmd()
        .args([
            "generate-guide",
            "--db",
            db.to_str().unwrap(),
            "--output",
            output.to_str().unwrap(),
        ])
        .assert()
        .failure()
        .stderr(contains("no NestWeaver section markers"))
        .stderr(contains("left unchanged"));

    assert_eq!(std::fs::read_to_string(&output).unwrap(), original);
}

#[test]
fn cli_help_lists_commands() {
    nestweaver_cmd()
        .arg("--help")
        .assert()
        .success()
        .stdout(contains("symbol"))
        .stdout(contains("search"))
        .stdout(contains("impact"));
}

#[test]
fn publication_rebuild_rejects_no_embed_before_config_or_operation_setup() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("brain.lbug");
    let missing_config = dir.path().join("missing.toml");

    // nw-430 FIX 3 (review follow-up): `--no-embed` was demoted from a
    // `global = true` `Cli` flag to a field declared locally on only the
    // handful of variants with something to honor it — `PublicationCommands::
    // Rebuild` is one of them (to keep this refusal working), so the flag
    // must now appear AFTER `rebuild`, where clap parses that variant's own
    // arguments, not before `publication` where the removed global used to
    // live.
    nestweaver_cmd()
        .args(["publication", "rebuild", "--no-embed", "--config"])
        .arg(&missing_config)
        .arg("--db")
        .arg(&db)
        .assert()
        .failure()
        .stderr(contains(
            "--no-embed is incompatible with `publication rebuild`",
        ));

    assert!(!db.exists());
    assert!(!nestweaver_engine::publication::default_publication_root(&db).exists());

    // `PublicationCommands::Status` never had (and still does not have) a
    // `no_embed` field of its own — it was only ever reachable there via the
    // now-removed global flag. So the assertion this guarded ("read-only
    // publication commands are unaffected") is now a STRONGER, structural
    // one: `--no-embed` is not a recognized argument on `publication status`
    // at all, refused by clap itself rather than accepted-and-ignored.
    let root = dir.path().join("empty-publications");
    std::fs::create_dir_all(&root).unwrap();
    nestweaver_cmd()
        .args(["publication", "status", "--no-embed", "--root"])
        .arg(&root)
        .assert()
        .code(64)
        .stderr(contains("unexpected argument '--no-embed'"));
}

#[test]
fn mcp_help_hides_deprecated_flag_and_invalid_allowlists_fail_early() {
    nestweaver_cmd()
        .args(["mcp", "--help"])
        .assert()
        .success()
        .stdout(predicates::str::contains("allow-mcp-add-sources").not());

    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("brain.lbug");
    nestweaver_cmd()
        .args(["mcp", "--db"])
        .arg(&db)
        .args(["--tools", "context"])
        .write_stdin("")
        .assert()
        .failure()
        .stderr(contains("unknown MCP tool 'context'"));

    drop(nestweaver_store::GraphStore::open_or_create(&db).unwrap());
    let output = nestweaver_cmd()
        .args(["mcp", "--db"])
        .arg(&db)
        .arg("--allow-mcp-add-sources")
        .write_stdin("")
        .output()
        .unwrap();
    assert!(output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(
        stderr
            .matches("--allow-mcp-add-sources is deprecated")
            .count(),
        1
    );
}

#[test]
fn config_validate_accepts_minimal_fixture() {
    let config_path =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("examples/minimal-instance.toml");
    let output = nestweaver_cmd()
        .args(["config", "validate"])
        .arg(&config_path)
        .arg("--json")
        .output()
        .unwrap();

    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let result: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(result["valid"], true);
    assert_eq!(result["path"], config_path.display().to_string());
    assert_eq!(result["instance_id"], "minimal-example");
    assert_eq!(result["repo_count"], 0);
}

#[test]
fn config_validate_rejects_obsolete_instance_table() {
    let dir = tempfile::tempdir().unwrap();
    let config_path = dir.path().join("obsolete-instance.toml");
    std::fs::write(
        &config_path,
        r#"
[instance]
name = "obsolete-example"

[snapshot_storage]
backend = "local"
path = "/tmp/nestweaver/snapshots"

[workspace]
backend = "local"
path = "/tmp/nestweaver/workspace"

[inference]
endpoint = "http://localhost:11434"
embedding_model = "nomic-embed-text"
summary_model = "qwen2.5-coder:7b"

[git]
credential_method = "gh"

[[repos]]
path = "/tmp/nestweaver/repo"
"#,
    )
    .unwrap();

    let output = nestweaver_cmd()
        .args(["config", "validate"])
        .arg(&config_path)
        .arg("--json")
        .output()
        .unwrap();

    assert!(!output.status.success());
    let result: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(result["valid"], false);
    assert_eq!(result["path"], config_path.display().to_string());
    let error = result["error"].as_str().unwrap();
    assert!(error.contains("[instance]"), "error: {error}");
    assert!(error.contains("instance_id"), "error: {error}");
    assert!(error.contains("[[repos]]"), "error: {error}");
    assert!(error.contains("url"), "error: {error}");
    assert!(error.contains("path"), "error: {error}");
}

#[test]
fn config_validate_has_no_filesystem_side_effects() {
    let dir = tempfile::tempdir().unwrap();
    let config_path = dir.path().join("instance.toml");
    let db_path = dir.path().join("graph.lbug");
    let snapshot_path = dir.path().join("snapshots");
    let workspace_path = dir.path().join("workspace");
    let missing_repo = dir.path().join("missing-repo");
    std::fs::write(
        &config_path,
        format!(
            r#"
instance_id = "side-effect-check"
db = "{}"

[snapshot_storage]
backend = "local"
path = "{}"

[workspace]
backend = "local"
path = "{}"

[inference]
endpoint = "http://localhost:11434"
embedding_model = "nomic-embed-text"
summary_model = "qwen2.5-coder:7b"

[git]
credential_method = "gh"

[[repos]]
url = "{}"
"#,
            toml_basic_string(&db_path),
            toml_basic_string(&snapshot_path),
            toml_basic_string(&workspace_path),
            toml_basic_string(&missing_repo),
        ),
    )
    .unwrap();

    let output = nestweaver_cmd()
        .current_dir(dir.path())
        .args(["config", "validate"])
        .arg(&config_path)
        .arg("--json")
        .output()
        .unwrap();

    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let mut entries = std::fs::read_dir(dir.path())
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect::<Vec<_>>();
    entries.sort();
    assert_eq!(entries, vec![std::ffi::OsString::from("instance.toml")]);
}

/// `[authz]` rules grant repositories, not vaults. `config validate` says
/// so beside a passing result, and an advisory never changes validity or the
/// exit code.
#[test]
fn config_validate_advises_that_authz_rules_do_not_grant_vaults() {
    const REQUIRED_SECTIONS: &str = r#"
[snapshot_storage]
backend = "local"
path = "/tmp/advisory/snapshots"

[workspace]
backend = "local"
path = "/tmp/advisory/workspace"

[inference]
endpoint = "http://localhost:11434"
embedding_model = "nomic-embed-text"
summary_model = "qwen2.5-coder:7b"

[git]
credential_method = "gh"
"#;
    let dir = tempfile::tempdir().unwrap();
    let config_path = dir.path().join("instance.toml");
    std::fs::write(
        &config_path,
        r#"
instance_id = "authz-advisory"

[snapshot_storage]
backend = "local"
path = "/tmp/advisory/snapshots"

[workspace]
backend = "local"
path = "/tmp/advisory/workspace"

[inference]
endpoint = "http://localhost:11434"
embedding_model = "nomic-embed-text"
summary_model = "qwen2.5-coder:7b"

[git]
credential_method = "gh"

[[repos]]
url = "/srv/fx/alpha"

[[repos]]
url = "/srv/fx/pubvault"
type = "vault"

[authz.rules]
"advisory-fixture-token" = ["*/fx/alpha", "*/fx/pubvault"]
"#,
    )
    .unwrap();

    let json = nestweaver_cmd()
        .args(["config", "validate"])
        .arg(&config_path)
        .arg("--json")
        .output()
        .unwrap();
    assert!(json.status.success());
    let result: serde_json::Value = serde_json::from_slice(&json.stdout).unwrap();
    assert_eq!(result["valid"], true);
    let advisories = result["advisories"].as_array().expect("advisories");
    assert_eq!(advisories.len(), 2, "{advisories:?}");
    assert!(
        advisories[0]
            .as_str()
            .unwrap()
            .contains("\"*/fx/pubvault\" matches no repository but matches vault"),
        "{advisories:?}"
    );
    assert!(
        !String::from_utf8_lossy(&json.stdout).contains("advisory-fixture-token"),
        "an advisory must never carry a rule key"
    );

    let text = nestweaver_cmd()
        .args(["config", "validate"])
        .arg(&config_path)
        .output()
        .unwrap();
    assert!(text.status.success());
    let stderr = String::from_utf8_lossy(&text.stderr);
    assert!(
        stderr.contains("served to the admin token only"),
        "{stderr}"
    );
    assert!(
        String::from_utf8_lossy(&text.stdout).starts_with("Valid instance config"),
        "{}",
        String::from_utf8_lossy(&text.stdout)
    );

    // No `[authz]` rules, no advisories, and the JSON shape is unchanged.
    let plain = dir.path().join("plain.toml");
    std::fs::write(
        &plain,
        format!(
            "instance_id = \"plain\"\n{}\n[[repos]]\nurl = \"/srv/fx/pubvault\"\ntype = \"vault\"\n",
            REQUIRED_SECTIONS
        ),
    )
    .unwrap();
    let output = nestweaver_cmd()
        .args(["config", "validate"])
        .arg(&plain)
        .arg("--json")
        .output()
        .unwrap();
    let result: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert!(result.get("advisories").is_none(), "{result}");
}

/// nw-256: `stale_check`'s commit distance must be `null` when it cannot be
/// counted — never `0`.
///
/// The MCP route was fixed to `Option<u64>` in #310; the CLI kept
/// `.unwrap_or(0)`, so the two routes answered differently for the same repo.
/// That is the SECOND time this function pair diverged for this reason — the
/// comment recording the first (`is_stale`, nw-163) sits four lines below the
/// defect.
///
/// A zero here is not a missed detection, it is a self-contradiction: the
/// branch is only reached when HEAD already differs from the indexed SHA, so
/// the row reads "STALE, 0 commits behind".
///
/// Provoked the way it actually happens — a repo whose history was replaced
/// (re-clone, force-push, squash). HEAD reads fine, but `indexed_sha..HEAD`
/// spans no common ancestor and `git rev-list` fails.
#[test]
fn stale_check_reports_an_uncountable_commit_distance_as_null_not_zero() {
    let dir = tempfile::tempdir().unwrap();
    let repo_dir = dir.path().join("repo");
    let db_path = dir.path().join("test.lbug");
    std::fs::create_dir(&repo_dir).unwrap();

    let git = |args: &[&str]| {
        let status = StdCommand::new("git")
            .args(args)
            .current_dir(&repo_dir)
            .status()
            .expect("git command failed to spawn");
        assert!(status.success(), "git {args:?} failed with {status:?}");
    };
    git(&["init"]);
    git(&["config", "user.email", "test@test.com"]);
    git(&["config", "user.name", "Test"]);
    std::fs::write(repo_dir.join("a.js"), "function hello() {}").unwrap();
    git(&["add", "a.js"]);
    git(&["commit", "-m", "initial"]);

    nestweaver_cmd()
        .args([
            "index",
            "--repo",
            &repo_dir.display().to_string(),
            "--db",
            &db_path.display().to_string(),
        ])
        .assert()
        .success();

    // Replace the history wholesale. HEAD is still a perfectly readable sha —
    // it simply has no path back to the indexed one.
    std::fs::remove_dir_all(repo_dir.join(".git")).unwrap();
    git(&["init"]);
    git(&["config", "user.email", "test@test.com"]);
    git(&["config", "user.name", "Test"]);
    std::fs::write(repo_dir.join("a.js"), "function hello() { return 1; }").unwrap();
    git(&["add", "a.js"]);
    git(&["commit", "-m", "unrelated history"]);

    let output = nestweaver_cmd()
        .args([
            "stale-check",
            "--db",
            &db_path.display().to_string(),
            "--json",
        ])
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let parsed: serde_json::Value = serde_json::from_str(&stdout)
        .unwrap_or_else(|e| panic!("stale-check --json: {e}\n{stdout}"));

    let repos = parsed["repos"]
        .as_array()
        .unwrap_or_else(|| panic!("no `repos` array in:\n{stdout}"));
    let repo = repos.first().expect("exactly one repo was indexed");

    // The counterweight: the row really is stale. Without this, a `null` count
    // could just mean the whole check declined to look.
    assert_eq!(
        repo["is_stale"].as_bool(),
        Some(true),
        "the fixture must actually be stale for the count to be meaningful:\n{stdout}"
    );
    assert!(
        repo["staleness_commits_behind"].is_null(),
        "an uncountable commit distance must be null, not a fabricated 0 — \
         `stale, 0 commits behind` is a contradiction:\n{stdout}"
    );

    // And the human-facing renderer must not collapse it back to a real zero.
    let text = nestweaver_cmd()
        .args(["stale-check", "--db", &db_path.display().to_string()])
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&text.stdout);
    assert!(
        text.contains("unavailable"),
        "the text renderer must say the count is unavailable rather than print \
         the row as if nothing were behind:\n{text}"
    );
}

/// nw-257: `extensions list` documents its filtering as mirroring
/// `query_extensions` "exactly", and did not.
///
/// `property_matches` treats a scalar query as a membership test against an
/// array-valued property, because that is the shape real sidecars have
/// (`aliases: ["Widget","widget"]`) — nw-109 added it for exactly that reason.
/// The CLI restated the filter as equality only, so the audit command printed
/// "No extension annotations found." for data the agent matched.
///
/// The existing guards stop at clap: replacing the whole match arm with
/// `_ => true` passes both of them, and the one named
/// `the_filters_match_the_mcp_tools_two_modes` guards precisely the property
/// that was broken.
#[test]
fn extensions_list_matches_array_valued_properties_like_the_mcp_tool() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("test.lbug");
    drop(nestweaver_store::GraphStore::open_or_create(&db_path).unwrap());

    std::fs::write(
        sidecar_path(&db_path, ".extensions.json"),
        r#"{"sym:repo:widget": {"aliases": ["Widget", "widget"], "owner": "platform"}}"#,
    )
    .unwrap();

    let matched = nestweaver_cmd()
        .args([
            "extensions",
            "list",
            "--db",
            &db_path.display().to_string(),
            "--key",
            "aliases",
            "--value",
            "Widget",
        ])
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&matched.stdout);
    assert!(
        stdout.contains("sym:repo:widget"),
        "a scalar --value must match a member of an array-valued property, the \
         way `query_extensions` does:\n{stdout}"
    );

    // The counterweight: membership must not have become an any-of that
    // matches everything. A value that is in no array still finds nothing.
    let absent = nestweaver_cmd()
        .args([
            "extensions",
            "list",
            "--db",
            &db_path.display().to_string(),
            "--key",
            "aliases",
            "--value",
            "Gadget",
        ])
        .output()
        .unwrap();
    let absent = String::from_utf8_lossy(&absent.stdout);
    assert!(
        !absent.contains("sym:repo:widget"),
        "membership must stay a filter — a value in no array must not match:\n{absent}"
    );
}

/// nw-257: the audit command must not report "0 annotated node(s)" because it
/// could not read the sidecar.
///
/// `load_extensions` folds both a parse failure and an I/O failure into an
/// empty map. In a command whose entire purpose is reporting what is
/// annotated, that turns "I cannot tell you" into "there is nothing", and
/// exits 0 while doing it.
#[test]
fn extensions_list_fails_loudly_on_an_unreadable_sidecar() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("test.lbug");
    drop(nestweaver_store::GraphStore::open_or_create(&db_path).unwrap());

    // The counterweight, first: NO sidecar is not an error. Nothing has been
    // annotated yet, and "0 annotated node(s)" is the honest answer.
    nestweaver_cmd()
        .args(["extensions", "list", "--db", &db_path.display().to_string()])
        .assert()
        .success();

    std::fs::write(
        sidecar_path(&db_path, ".extensions.json"),
        "{ this is not json",
    )
    .unwrap();

    let output = nestweaver_cmd()
        .args(["extensions", "list", "--db", &db_path.display().to_string()])
        .output()
        .unwrap();
    assert!(
        !output.status.success(),
        "a sidecar that cannot be parsed must fail the audit, not be reported \
         as an empty one"
    );
    // Asserted POSITIVELY. `.stdout(contains("0 annotated node(s)").not())`
    // was the obvious way to write this and is the wrong one: a negative
    // substring check passes for every reason a string can be absent,
    // including a rendering change or a line wrap, so it would keep passing
    // after the fix was undone in some other way.
    let stderr = flatten_miette(&output.stderr);
    assert!(
        stderr.to_lowercase().contains("extension sidecar"),
        "the failure must name the sidecar as the thing it could not read:\n{stderr}"
    );
    assert!(
        !String::from_utf8_lossy(&output.stdout).contains("annotated node"),
        "an unreadable sidecar must not also print a count as though it had \
         looked:\n{}",
        String::from_utf8_lossy(&output.stdout)
    );
}

/// nw-244: PR #307 taught `brain remove` to honour `--config` like its two
/// sibling vault commands, but both of its guards stop at clap — one asserts
/// the flag is *accepted*, the other that it lands in the parsed struct.
/// Reverting the resolution itself leaves the flag parsing perfectly and the
/// whole suite green, which is precisely the nw-217 bug returning: the command
/// silently targets instance "default" and `./nestweaver.lbug`.
///
/// The behaviour that actually closes that hole is a REFUSAL. The direct
/// (no-daemon) store cannot honour a pinned instance config, so rather than
/// quietly acting on some other instance, `brain remove --config` fails and
/// names the config it could not honour. Silence is the defect; the error is
/// the fix.
///
/// Both halves are asserted, because the refusal alone would also be satisfied
/// by a command that is simply broken: with the same vault and the same store
/// addressed by `--db` instead, the remove must succeed.
#[test]
fn brain_remove_refuses_a_pinned_config_it_cannot_honor_rather_than_silently_defaulting() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("configured.lbug");
    let vault_dir = dir.path().join("vault");
    std::fs::create_dir(&vault_dir).unwrap();
    std::fs::write(vault_dir.join("note.md"), "# Note\n\nBody.\n").unwrap();

    let config_path = dir.path().join("instance.toml");
    std::fs::write(
        &config_path,
        format!(
            r#"instance_id = "vault-config-parity"
db = "{}"
repos = []

[snapshot_storage]
backend = "local"
path = "/tmp/nestweaver/vault-config-parity/snapshots"

[workspace]
backend = "local"
path = "/tmp/nestweaver/vault-config-parity/workspace"

[inference]
endpoint = "http://localhost:11434"
embedding_model = "nomic-embed-text"
summary_model = "qwen2.5-coder:7b"

[git]
credential_method = "gh"
"#,
            toml_basic_string(&db_path),
        ),
    )
    .unwrap();

    // Run from somewhere that is neither the configured DB's directory nor the
    // repository, so a fallback to `./nestweaver.lbug` cannot make anything
    // pass by accident.
    let unrelated_cwd = dir.path().join("unrelated-cwd");
    std::fs::create_dir(&unrelated_cwd).unwrap();

    nestweaver_cmd()
        .current_dir(&unrelated_cwd)
        .env_remove("NESTWEAVER_DB")
        .args(["brain", "add"])
        .arg(&vault_dir)
        .arg("--config")
        .arg(&config_path)
        .assert()
        .success();
    assert!(
        db_path.exists(),
        "`brain add --config` must have created the database the config names, \
         at {}; it went somewhere else",
        db_path.display()
    );

    let refused = nestweaver_cmd()
        .current_dir(&unrelated_cwd)
        .env_remove("NESTWEAVER_DB")
        .args(["brain", "remove"])
        .arg(&vault_dir)
        .arg("--config")
        .arg(&config_path)
        .output()
        .unwrap();
    assert!(
        !refused.status.success(),
        "`brain remove --config` must not silently succeed against some other \
         instance; that is the nw-217 defect"
    );
    let stderr = flatten_miette(&refused.stderr);
    assert!(
        stderr.contains("cannot be honored by the direct store"),
        "the refusal must say WHY, and name the config it could not honour — \
         a bare non-zero exit leaves the caller guessing:\n{stderr}"
    );
    // Compared with ALL whitespace removed, on both sides: miette breaks the
    // line wherever the width runs out, and on a long macOS
    // `/var/folders/...` temp path that break lands INSIDE the path itself.
    // Any check that tolerates wrapping only between words still fails there.
    let squeeze = |s: &str| -> String { s.chars().filter(|c| !c.is_whitespace()).collect() };
    assert!(
        squeeze(&stderr).contains(&squeeze(&config_path.display().to_string())),
        "the refusal must name the config path it could not honour:\n{stderr}"
    );

    // The counterweight: the very same removal, addressed without a config,
    // succeeds. Without this the refusal above would be indistinguishable from
    // a `brain remove` that cannot remove anything at all.
    nestweaver_cmd()
        .current_dir(&unrelated_cwd)
        .env_remove("NESTWEAVER_DB")
        .args(["brain", "remove"])
        .arg(&vault_dir)
        .args(["--db", &db_path.display().to_string()])
        .args(["--instance", "vault-config-parity"])
        .assert()
        .success();
}

#[test]
fn commands_honor_database_declared_by_config() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("configured.lbug");
    let store = nestweaver_store::GraphStore::open_or_create(&db_path).unwrap();
    store
        .insert_project(&nestweaver_schema::Project {
            uid: "proj:config-db:configured-project".to_string(),
            name: "configured-project".to_string(),
            summary: None,
            instance_id: "config-db".to_string(),
        })
        .unwrap();
    drop(store);

    let config_path = dir.path().join("instance.toml");
    std::fs::write(
        &config_path,
        format!(
            r#"instance_id = "config-db"
db = "{}"
repos = []

[snapshot_storage]
backend = "local"
path = "/tmp/nestweaver/config-db/snapshots"

[workspace]
backend = "local"
path = "/tmp/nestweaver/config-db/workspace"

[inference]
endpoint = "http://localhost:11434"
embedding_model = "nomic-embed-text"
summary_model = "qwen2.5-coder:7b"

[git]
credential_method = "gh"
"#,
            toml_basic_string(&db_path),
        ),
    )
    .unwrap();

    // Run away from both the configured DB and the repository so the default
    // `./nestweaver.lbug` cannot accidentally make either assertion pass.
    let unrelated_cwd = dir.path().join("unrelated-cwd");
    std::fs::create_dir(&unrelated_cwd).unwrap();

    for args in [
        &["list-repos", "--json"][..],
        &["search", "configured-project", "--json"][..],
        &["regex-search", "configured-project", "--json"][..],
        &["count-patterns", "configured-project", "--json"][..],
        &["suggest-links", "--json"][..],
        &["generate-guide", "--format", "agents-md"][..],
        &["hubs", "--json"][..],
        &["bridges", "--json"][..],
        &["clusters", "--json"][..],
        &["brain", "status", "--json"][..],
        // nw-280: `brain list` joins the matrix the moment it gained
        // `--config`, as the inventory guard in `main.rs` requires — a command
        // that takes both flags must be shown to HONOUR the config, not merely
        // to accept it.
        &["brain", "list", "--json"][..],
    ] {
        nestweaver_cmd()
            .current_dir(&unrelated_cwd)
            .env_remove("NESTWEAVER_DB")
            .args(args)
            .arg("--config")
            .arg(&config_path)
            .assert()
            .success();
    }

    for args in [
        &["context", "definitely-not-present"][..],
        &["impact", "definitely-not-present"][..],
        &["read-symbols", "definitely-not-present"][..],
    ] {
        nestweaver_cmd()
            .current_dir(&unrelated_cwd)
            .env_remove("NESTWEAVER_DB")
            .args(args)
            .arg("--config")
            .arg(&config_path)
            .assert()
            .code(2)
            .stderr(contains("Database not found").not());
    }

    nestweaver_cmd()
        .current_dir(&unrelated_cwd)
        .env_remove("NESTWEAVER_DB")
        .args(["mcp", "--config"])
        .arg(&config_path)
        .write_stdin("")
        .assert()
        .success();

    nestweaver_cmd()
        .current_dir(&unrelated_cwd)
        .env_remove("NESTWEAVER_DB")
        .args(["list-projects", "--config"])
        .arg(&config_path)
        .arg("--json")
        .assert()
        .success()
        .stdout(contains("configured-project"));

    let env_db_path = dir.path().join("environment.lbug");
    let env_store = nestweaver_store::GraphStore::open_or_create(&env_db_path).unwrap();
    env_store
        .insert_project(&nestweaver_schema::Project {
            uid: "proj:config-db:environment-project".to_string(),
            name: "environment-project".to_string(),
            summary: None,
            instance_id: "config-db".to_string(),
        })
        .unwrap();
    drop(env_store);
    let explicit_db_path = dir.path().join("explicit.lbug");
    let explicit_store = nestweaver_store::GraphStore::open_or_create(&explicit_db_path).unwrap();
    explicit_store
        .insert_project(&nestweaver_schema::Project {
            uid: "proj:config-db:explicit-project".to_string(),
            name: "explicit-project".to_string(),
            summary: None,
            instance_id: "config-db".to_string(),
        })
        .unwrap();
    drop(explicit_store);

    // --db > config.db > NESTWEAVER_DB > fallback.
    nestweaver_cmd()
        .current_dir(&unrelated_cwd)
        .env("NESTWEAVER_DB", &env_db_path)
        .args(["list-projects", "--config"])
        .arg(&config_path)
        .arg("--json")
        .assert()
        .success()
        .stdout(contains("configured-project"))
        .stdout(contains("environment-project").not());
    nestweaver_cmd()
        .current_dir(&unrelated_cwd)
        .env("NESTWEAVER_DB", &env_db_path)
        .args(["list-projects", "--db"])
        .arg(&explicit_db_path)
        .arg("--config")
        .arg(&config_path)
        .arg("--json")
        .assert()
        .success()
        .stdout(contains("explicit-project"))
        .stdout(contains("configured-project").not());
    nestweaver_cmd()
        .current_dir(&unrelated_cwd)
        .env("NESTWEAVER_DB", &env_db_path)
        .args(["list-projects", "--json"])
        .assert()
        .success()
        .stdout(contains("environment-project"));

    let invalid_config = dir.path().join("invalid.toml");
    std::fs::write(&invalid_config, "this is not valid = [toml").unwrap();
    nestweaver_cmd()
        .current_dir(&unrelated_cwd)
        .env("NESTWEAVER_DB", &env_db_path)
        .args(["list-projects", "--config"])
        .arg(&invalid_config)
        .arg("--json")
        .assert()
        .failure()
        .stderr(contains("loading --config"));

    nestweaver_cmd()
        .current_dir(&unrelated_cwd)
        .env_remove("NESTWEAVER_DB")
        .args(["project-context", "configured-project", "--config"])
        .arg(&config_path)
        .assert()
        .success()
        // nw-316: the phrase moved because the direct route stopped
        // re-implementing the tool. It used to print "<name> has no associated
        // notes or symbols" while the daemon route printed the TOOL's note,
        // "No notes or symbols are associated with this project yet." — one
        // condition, two sentences, chosen by transport. What this assertion
        // is actually for is the CONFIG resolution (the project named in
        // `--config`'s database was found at all), and that is unchanged.
        .stdout(contains(
            "No notes or symbols are associated with this project yet.",
        ))
        .stdout(contains("configured-project"));

    // nw-316: the response must STATE which instance config answered. Three
    // routes returned different result sets for the same project and budget and
    // nothing disclosed it; until an answer names the config that produced it,
    // config can be neither confirmed nor eliminated as the cause. Asserted
    // through the real binary because the value comes from ambient dispatch
    // state, which a unit test installs by hand and therefore cannot prove.
    nestweaver_cmd()
        .current_dir(&unrelated_cwd)
        .env_remove("NESTWEAVER_DB")
        .args([
            "project-context",
            "configured-project",
            "--json",
            "--config",
        ])
        .arg(&config_path)
        .assert()
        .success()
        .stdout(contains("\"answered_by\""))
        .stdout(contains("\"config_installed\": true"))
        // The instance named in `--config`, which is only reachable because
        // `--config` REROUTES to the direct path instead of being forwarded.
        .stdout(contains("config-db"));

    // Repository-scoped commands have a different final fallback
    // (`<repo>/nestweaver.lbug`), so cover their shared resolver explicitly.
    // `index` is finite; code `watch` uses the same resolver before entering
    // its long-running service loop.
    let repo = unrelated_cwd.join("configured-repo");
    std::fs::create_dir_all(&repo).unwrap();
    std::fs::write(repo.join("main.js"), "export function configuredDb() {}\n").unwrap();
    nestweaver_cmd()
        .current_dir(&unrelated_cwd)
        .env_remove("NESTWEAVER_DB")
        .args(["index", "--repo"])
        .arg(&repo)
        .arg("--config")
        .arg(&config_path)
        .assert()
        .success();
    assert!(
        !repo.join("nestweaver.lbug").exists(),
        "index must not create its repository-local fallback when config.db is set"
    );
    let configured = nestweaver_store::GraphStore::open(&db_path).unwrap();
    assert!(
        !configured.list_repos(None).unwrap().is_empty(),
        "the indexed repository must land in config.db"
    );
}

#[test]
fn installation_docs_only_claim_live_channels() {
    let repo_root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut docs = vec![
        "INSTALL.md",
        "README.md",
        "docs/guide/instance-config.md",
        "docs/server-mode.md",
        "docs/architecture/project-brain.md",
        "CLAUDE.md",
        "npm/README.md",
        "npm/bin/nestweaver",
    ];
    if repo_root.join("smithery.yaml").exists() {
        docs.push("smithery.yaml");
    }
    // THE PUBLISH LANDED, so the four npm lines are dropped exactly as the
    // previous comment here instructed. Evidence, because nw-115's whole point
    // is that a green release does not imply a published package and the claim
    // must be measured rather than assumed: `npm view nestweaver --json`
    // resolves `name: nestweaver`, `version: 9.0.5`, `dist-tags.latest: 9.0.5`,
    // `repository: git+https://github.com/Kehl-io/nestweaver.git` (so it is
    // THIS package, not a namesquat), and `bin: {nestweaver: bin/nestweaver}`
    // (so `npx`/`npm exec` resolve an executable). One version is published.
    // Re-measure before trusting this comment; the registry is not in-tree.
    //
    // `cargo install` and `brew install` stay: neither channel exists.
    let unsupported_commands = ["cargo install nestweaver", "brew install nestweaver"];

    for relative_path in docs {
        let contents = std::fs::read_to_string(repo_root.join(relative_path))
            .unwrap_or_else(|error| panic!("failed to read {relative_path}: {error}"));
        for command in unsupported_commands {
            assert!(
                !contents.contains(command),
                "{relative_path} advertises unavailable installation command `{command}`"
            );
        }
    }
}

/// Guards the Ladybug source-build configuration.
///
/// lbug's published prebuilt archive hides its zstd Huffman ASM symbols in the
/// ELF, which breaks the link on x86_64 Linux. Building lbug from source is the
/// fix, and it only works if every build path agrees: the workspace
/// `.cargo/config.toml` must force `LBUG_BUILD_FROM_SOURCE`, CI workflows must
/// append to that file rather than overwrite it, the Docker build context must
/// include it, and the image must install the native toolchain the source build
/// needs and resolve the committed lockfile with `--locked`.
///
/// Each of these has silently regressed before, and the failure only surfaces as
/// a link error in a release build, so assert them here.
#[test]
fn source_build_configuration_is_intact_and_reproducible() {
    let repo_root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let cargo_config = std::fs::read_to_string(repo_root.join(".cargo/config.toml")).unwrap();
    let ci_workflow = std::fs::read_to_string(repo_root.join(".github/workflows/ci.yml")).unwrap();
    let release_workflow =
        std::fs::read_to_string(repo_root.join(".github/workflows/release-please.yml")).unwrap();
    let dockerfile = std::fs::read_to_string(repo_root.join("Dockerfile")).unwrap();
    let dockerignore = std::fs::read_to_string(repo_root.join(".dockerignore")).unwrap();

    assert!(
        cargo_config.contains("LBUG_BUILD_FROM_SOURCE = { value = \"1\", force = true }"),
        "workspace builds must compile Ladybug from source instead of downloading a prebuilt archive"
    );
    for (workflow_name, workflow) in [
        ("ci.yml", ci_workflow.as_str()),
        ("release-please.yml", release_workflow.as_str()),
    ] {
        assert!(
            !workflow.contains(" > .cargo/config.toml"),
            "{workflow_name} must not overwrite the workspace source-build configuration"
        );
    }
    for native_dependency in [
        "cmake",
        "g++",
        "libssl-dev",
        "libzstd-dev",
        "pkg-config",
        "protobuf-compiler",
    ] {
        assert!(
            dockerfile.contains(native_dependency),
            "Dockerfile must install Ladybug source-build dependency `{native_dependency}`"
        );
    }
    assert!(
        !dockerignore.lines().any(|line| line.trim() == ".cargo/"),
        "the Docker build context must include the workspace source-build configuration"
    );
    assert!(
        dockerfile.contains("cargo build --locked --release --bin nestweaver"),
        "the Docker image must resolve the reviewed dependency lockfile without updating it"
    );
}

/// Guards the single-copy-of-zstd invariant.
///
/// `liblbug.a` vendors zstd, exports its `ZSTD_*` symbols, and is linked
/// `+whole-archive`, so every binary already contains a complete libzstd. Rust
/// code reaches it through `nestweaver_store::zstd`.
///
/// Adding the `zstd` crate back pulls in `zstd-sys`, which compiles a second
/// complete copy; `rust-lld` then fails every link with duplicate `ZSTD_*`
/// symbols. The historical response was `-Wl,--allow-multiple-definition`,
/// which suppressed the error without merging the copies — the linker picked
/// one definition silently and the other stayed in the binary. Assert both
/// halves here: no second copy in the tree, and no suppression flag anywhere.
#[test]
fn exactly_one_copy_of_zstd_is_linked() {
    let repo_root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));

    let lockfile = std::fs::read_to_string(repo_root.join("Cargo.lock")).unwrap();
    assert!(
        !lockfile.contains("name = \"zstd-sys\""),
        "zstd-sys is back in the dependency tree; it compiles a second complete \
         libzstd alongside the one liblbug.a already exports. Use \
         nestweaver_store::zstd instead of the `zstd` crate."
    );

    for relative_path in [
        ".cargo/config.toml",
        ".github/workflows/ci.yml",
        ".github/workflows/release-please.yml",
        "Dockerfile",
    ] {
        let contents = std::fs::read_to_string(repo_root.join(relative_path))
            .unwrap_or_else(|error| panic!("failed to read {relative_path}: {error}"));
        assert!(
            !contents.contains("allow-multiple-definition"),
            "{relative_path} still carries --allow-multiple-definition; it suppresses \
             duplicate symbols rather than removing the duplicate"
        );
    }
}

#[test]
fn embedding_docs_match_runtime_contract() {
    let repo_root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let documentation = [
        ("README.md", "README.md"),
        ("instance config guide", "docs/guide/instance-config.md"),
        ("server mode guide", "docs/server-mode.md"),
        (
            "annotated instance config",
            "examples/nestweaver-instance.toml",
        ),
    ]
    .map(|(label, relative_path)| {
        let contents = std::fs::read_to_string(repo_root.join(relative_path))
            .unwrap_or_else(|error| panic!("failed to read {relative_path}: {error}"));
        (label, contents)
    });

    let combined = documentation
        .iter()
        .map(|(_, contents)| contents.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    let combined_lowercase = combined.to_lowercase();

    for obsolete_claim in [
        "cpu fallback",
        "fallback to cpu",
        "downloads automatically",
        "daemon's main thread",
        "external-to-local fallback",
    ] {
        assert!(
            !combined_lowercase.contains(obsolete_claim),
            "embedding docs contain obsolete claim `{obsolete_claim}`"
        );
    }

    for required_contract in [
        "Metal in a Metal-enabled build; CPU only when Metal is not compiled",
        "A Metal failure is reported; `auto` does not retry on CPU",
        "`metal`",
        "`cpu`",
        "Daemon startup is cache-only",
        "nestweaver embed --db <path> --local --model-id <id> --cache-dir <path>",
        "nestweaver diagnostics capabilities --json",
        "nestweaver daemon --db <path> status",
        "nestweaver brain status --db <path> --json",
        "nestweaver daemon --db \"$DB\" start --config \"$CONFIG\"",
        "nestweaver embed --db \"$DB\" --local --model-id \"$MODEL\" --cache-dir \"$CACHE\" --force",
        "`requested_device`",
        "`selected_device`",
        "`fallback_used`",
        "`degraded_components`",
    ] {
        assert!(
            combined.contains(required_contract),
            "embedding docs are missing runtime contract `{required_contract}`"
        );
    }

    let required_by_document: &[(&str, &[&str])] = &[
        (
            "README.md",
            &[
                "**Device policy.**",
                "**Model selection and cache.**",
                "**External embedding endpoints.**",
                "**Readiness and diagnostics.**",
                "CONFIG=/absolute/path/to/nestweaver-instance.toml",
            ],
        ),
        (
            "instance config guide",
            &[
                "Device policies for the local backend are exact:",
                "An external endpoint is authoritative.",
                "Do not omit `--local`",
                "Switching from an external backend to a local model",
            ],
        ),
        (
            "server mode guide",
            &[
                "### Embedding backend and readiness",
                "### Embedding or semantic retrieval unavailable",
                "`metal_compiled = false`",
                "`selected_device = \"\"`",
                "--cache-dir \"$CACHE\" --force",
            ],
        ),
    ];
    for (label, required_claims) in required_by_document {
        let contents = documentation
            .iter()
            .find_map(|(candidate, contents)| (candidate == label).then_some(contents))
            .unwrap_or_else(|| panic!("{label} must be part of the documentation contract"));
        for required_claim in *required_claims {
            assert!(
                contents.contains(required_claim),
                "{label} is missing `{required_claim}`"
            );
        }
    }

    let example = documentation
        .iter()
        .find_map(|(label, contents)| (*label == "annotated instance config").then_some(contents))
        .expect("annotated instance config must be part of the documentation contract");
    for required_example_claim in [
        "accelerator = \"auto\"",
        "# auto:",
        "# metal:",
        "# cpu:",
        "# Daemon startup is cache-only",
    ] {
        assert!(
            example.contains(required_example_claim),
            "annotated instance config is missing `{required_example_claim}`"
        );
    }
}

fn workflow_step<'a>(workflow: &'a str, name: &str) -> &'a str {
    let marker = format!("      - name: {name}\n");
    let start = workflow
        .find(&marker)
        .unwrap_or_else(|| panic!("workflow is missing step `{name}`"));
    let remainder = &workflow[start + marker.len()..];
    remainder
        .split("\n      - ")
        .next()
        .expect("step body must be present")
}

fn release_matrix(workflow: &str) -> Vec<(String, Option<String>, Option<String>)> {
    let marker = "      matrix:\n        include:\n";
    let matrix = workflow
        .split_once(marker)
        .expect("release workflow must define an include matrix")
        .1
        .split_once("\n    steps:\n")
        .expect("release matrix must be followed by build steps")
        .0;
    let mut entries = Vec::new();
    let mut current: Option<(String, Option<String>, Option<String>)> = None;

    for line in matrix.lines().map(str::trim) {
        if let Some(target) = line.strip_prefix("- target: ") {
            if let Some(entry) = current.take() {
                entries.push(entry);
            }
            current = Some((target.trim_matches(['"', '\'']).to_string(), None, None));
        } else if let Some(os) = line.strip_prefix("os: ") {
            current.as_mut().expect("os must follow target").1 =
                Some(os.trim_matches(['"', '\'']).to_string());
        } else if let Some(features) = line.strip_prefix("features: ") {
            current.as_mut().expect("features must follow target").2 =
                Some(features.trim_matches(['"', '\'']).to_string());
        }
    }
    if let Some(entry) = current {
        entries.push(entry);
    }
    entries
}

/// The 22.04 runner pin fixes the glibc floor and BREAKS the C++ build unless
/// the toolchain and runtime are also controlled. 22.04's default GCC 11 lacks
/// both lbug's AVX-512 FP16 intrinsics and `std::format`; GCC 12 has the former
/// but its libstdc++ still lacks the latter. GCC 13 supplies both, but its
/// dynamic libstdc++ is newer than the one installed on stock 22.04, so the C++
/// and GCC runtimes must be shipped beside the release binary. The v9.0.3
/// static-runtime and v9.0.4 dynamic-runtime artifacts were both linked with
/// mold and both segfaulted on their first LadybugDB open even though their
/// version-only release checks passed. GNU ld plus the real database smoke is
/// the verified final-link contract.
///
/// v9.0.0 failed on the SIMD requirement and v9.0.1 failed on `std::format`
/// AFTER each tag was public. These constraints belong together and must be
/// preflighted on the architecture where each one applies.
#[test]
fn release_workflow_pins_a_portable_linux_cxx20_toolchain() {
    let repo_root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let workflow =
        std::fs::read_to_string(repo_root.join(".github/workflows/release-please.yml")).unwrap();
    let preflight = workflow_step(
        &workflow,
        "Verify the Linux C++20 and architecture toolchain",
    );
    let linker =
        std::fs::read_to_string(repo_root.join("scripts/gcc13-bundled-cxx-linker")).unwrap();

    for needle in ["gcc-13", "g++-13", "CC=gcc-13", "CXX=g++-13"] {
        assert!(
            workflow.contains(needle),
            "the Linux build must pin {needle}: ubuntu-22.04 defaults to GCC 11, \
             and GCC 12 still cannot compile lbug's use of std::format"
        );
    }
    assert!(
        preflight.contains("#include <format>") && preflight.contains("-std=c++20"),
        "the job must preflight the C++20 std::format support lbug requires"
    );
    assert!(
        preflight.contains("if [ \"${{ matrix.target }}\" = \"x86_64-unknown-linux-gnu\" ]; then")
            && preflight.contains("avx512fp16"),
        "the AVX-512 FP16 probe must run on x86_64 without being passed to the \
         native ARM64 compiler"
    );
    assert!(
        workflow.contains("scripts/gcc13-bundled-cxx-linker")
            && linker.contains("-Wl,-rpath,$ORIGIN/lib")
            && !linker.contains("libstdc++.a")
            && !repo_root.join("scripts/gcc13-static-cxx-linker").exists(),
        "the binary must dynamically load the compiler runtime bundled at \
         $ORIGIN/lib; static libstdc++ corrupts LadybugDB's Rust/C++ boundary"
    );
    assert!(
        workflow.contains("Stage Linux compiler runtime")
            && workflow.contains("g++-13 -print-file-name=libstdc++.so.6")
            && workflow.contains("gcc-13 -print-file-name=libgcc_s.so.1")
            && workflow.contains("cp -L")
            && workflow.contains("LICENSE-GCC-runtime")
            && workflow.contains("Library runpath:")
            && workflow.contains("$ORIGIN/lib")
            && workflow
                .contains("tar czf \"$ARCHIVE\" -C \"target/$TARGET/release\" nestweaver lib"),
        "the Linux archive must carry and resolve the exact GCC 13 runtimes it was built against"
    );
    assert!(
        workflow.contains("with IsolatedDaemon(sys.argv[1]) as fixture:")
            && workflow.contains("fixture.bootstrap()")
            && workflow.contains("fixture.check_standard_artifact_policy_in_ci()")
            && workflow.contains("--with-trigrams"),
        "release verification must open a real database and index code; \
         `--version` did not catch the v9.0.3 runtime segfault"
    );
    assert!(
        workflow.contains("workflow_dispatch:")
            && workflow.contains("operation:")
            && workflow.contains("options: [dry-run, resume, cleanup-draft, recover-npm]")
            && workflow.contains("needs.release-context.outputs.mode == 'dry-run'")
            && workflow.contains("needs.release-context.outputs.mode == 'publish'")
            && workflow.contains("verify-dry-run:")
            && workflow.contains("cleanup-canary:")
            && workflow.contains("scripts/observe-release-visibility.sh")
            && workflow.contains("scripts/verify-release-canary-pr.sh")
            && workflow.contains("CFLAGS: \"-DZSTD_DISABLE_ASM\"")
            && !workflow.contains("fuse-ld=mold")
            && workflow.contains("zstdnoasm-gnuld")
            && workflow.contains("/tmp/nw-release-*/daemon.log")
            && workflow.contains("visibility_after: $after, automation_pr: $canary"),
        "release dry-run must be mode-isolated and preserve observed tag/release/npm plus \
         automation-PR evidence; Linux must use the system linker and the same zstd \
         native-code contract as normal CI, with daemon evidence on functional-smoke failure"
    );
}

/// Ubuntu 22.04's protobuf-compiler is protoc 3.12. The schema uses proto3
/// optional fields, which that version refuses unless explicitly enabled.
/// Current protoc releases still accept the compatibility flag, so the build
/// script must carry it rather than making only one CI runner special.
#[test]
fn proto_build_supports_the_declared_ubuntu_2204_baseline() {
    let repo_root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let build_script =
        std::fs::read_to_string(repo_root.join("crates/nestweaver-proto/build.rs")).unwrap();

    assert!(
        build_script.contains(".protoc_arg(\"--experimental_allow_proto3_optional\")"),
        "the proto build must opt into proto3 optional fields for Ubuntu 22.04's protoc 3.12"
    );
}

/// Draft GitHub releases are visible only to callers with push access. The
/// release-context job deliberately re-reads the private draft created by
/// Release Please before allowing any build or publication work to proceed,
/// so `contents: read` fails closed with HTTP 403 and strands the release.
#[test]
fn release_context_can_read_the_private_draft_it_validates() {
    let repo_root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let workflow =
        std::fs::read_to_string(repo_root.join(".github/workflows/release-please.yml")).unwrap();
    let release_context = workflow
        .split_once("\n  release-context:\n")
        .expect("release workflow must define release-context")
        .1
        .split_once("\n  cleanup-draft:\n")
        .expect("release-context must precede cleanup-draft")
        .0;

    assert!(
        release_context.contains("\n      contents: write\n")
            && !release_context.contains("\n      contents: read\n"),
        "release-context must retain push-level release visibility: its first \
         independent read of a private draft otherwise fails with HTTP 403"
    );
}

/// The release PR is the ONE pull request in this repo that receives no CI:
/// release-please opens it with `GITHUB_TOKEN`, and GitHub deliberately does not
/// trigger workflows for bot-token-created PRs. Everything that would otherwise
/// be caught by a check has to be caught here instead.
///
/// This pins the specific hole that reached a cut: the lockfile-sync steps were
/// gated on `prs_created`, which release-please sets ONLY when it CREATES the
/// PR. On every later push it UPDATES the existing PR, `prs_created` is false,
/// and the sync never ran -- so `Cargo.toml` advanced to 9.0.0 while
/// `Cargo.lock` stayed at 8.0.0. `cargo build --locked` refuses that outright
/// ("cannot update the lock file ... because --locked was passed", exit 101),
/// so merging would have cut the tag and then failed all four binary builds,
/// publishing a release with no artifacts.
#[test]
fn release_workflow_syncs_the_lockfile_however_the_release_pr_got_there() {
    let repo_root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let workflow =
        std::fs::read_to_string(repo_root.join(".github/workflows/release-please.yml")).unwrap();

    let release_pr = workflow
        .split_once("\n  release-pr:\n")
        .expect("release workflow must define release-pr")
        .1
        .split_once("\n  prepare-release-lockfile:\n")
        .expect("release-pr must precede the read-only lockfile job")
        .0;
    for output in [
        "number: ${{ steps.release_pr.outputs.number }}",
        "branch: ${{ steps.release_pr.outputs.branch }}",
        "head_sha: ${{ steps.release_pr.outputs.head_sha }}",
    ] {
        assert!(
            release_pr.contains(output),
            "release-pr must export `{output}` across the job boundary"
        );
    }

    let prepare = workflow
        .split_once("\n  prepare-release-lockfile:\n")
        .expect("release workflow must define prepare-release-lockfile")
        .1
        .split_once("\n  publish-release-lockfile:\n")
        .expect("the read-only lockfile job must precede its publisher")
        .0;
    assert!(
        prepare.contains("permissions:\n      contents: read")
            && !prepare.contains("contents: write")
            && prepare.contains("cargo update --workspace")
            && prepare.contains("cargo metadata --locked"),
        "untrusted release-PR Cargo execution must remain in the read-only preparation job"
    );

    let publisher = workflow
        .split_once("\n  publish-release-lockfile:\n")
        .expect("release workflow must define publish-release-lockfile")
        .1
        .split_once("\n  build:\n")
        .expect("the lockfile publisher must precede release builds")
        .0;
    for lease_contract in [
        "repos/$GITHUB_REPOSITORY/git/commits/$RELEASE_PR_HEAD_SHA",
        "parents: [$parent]",
        "{sha: $sha, force: false}",
        "repos/$GITHUB_REPOSITORY/git/refs/heads/$RELEASE_PR_BRANCH",
    ] {
        assert!(
            publisher.contains(lease_contract),
            "lockfile publication must preserve exact-head lease contract `{lease_contract}`"
        );
    }
    assert!(
        !publisher.contains("actions/checkout")
            && !publisher.contains("cargo ")
            && !publisher.contains("--method PUT"),
        "the write-capable publisher must neither execute PR code nor use a blob-only Contents API lease"
    );
    // Assert on the GATES, not on the file text: the comments above these steps
    // name `prs_created` deliberately, to explain why it is the wrong condition.
    // A test that forbids the word would forbid the explanation.
    let gated_on_prs_created: Vec<&str> = workflow
        .lines()
        .map(str::trim)
        .filter(|line| line.starts_with("if:") && line.contains("prs_created"))
        .collect();
    assert!(
        gated_on_prs_created.is_empty(),
        "no step may be gated on `prs_created`: it is true only when \
         release-please CREATES the PR, so an UPDATED release PR silently skips \
         the step -- the defect this test exists to prevent. Found: {gated_on_prs_created:?}"
    );
    assert!(
        workflow.contains("autorelease: pending"),
        "the release PR must be locatable by its own label, for the UPDATE case \
         where release-please emits no `pr` output at all"
    );
    // Both lookups are required, and neither is sufficient alone. The label
    // alone RACES: PR #338 was created at 04:49:05 and the label lookup ran
    // within five seconds, matched nothing, and skipped the sync -- shipping a
    // 9.0.1 PR with a 9.0.0 lockfile, the exact defect the lookup was added to
    // fix. The action output alone misses the update case.
    assert!(
        workflow.contains("steps.release.outputs.pr"),
        "the job must prefer release-please's own `pr` output, which is \
         populated in-process and cannot race the label being attached"
    );
    assert!(
        workflow.contains("refusing to skip the lockfile sync"),
        "if the action reports creating a PR that cannot then be located, that \
         is an inconsistency and must fail the job -- silently skipping the \
         sync is how a release reaches `cargo build --locked` with a stale lock"
    );
    assert!(
        prepare.contains("cargo metadata --locked"),
        "the read-only job must PROVE --locked accepts the synchronized tree; \
         `cargo update` exiting 0 says the lock was refreshed, not that the \
         build job's --locked will accept it"
    );
}

/// `gh pr list --json author` reports the Release Please app as
/// `app/github-actions`. The pulls API still reports `github-actions[bot]`,
/// and the lockfile lease correctly keeps checking that. The changelog dedupe
/// step uses the list payload. Requiring only the pulls-API login made it
/// skip on 11.0.1 and leave merge-commit duplicates in the notes.
#[test]
fn release_changelog_dedupe_accepts_the_actions_app_author() {
    let repo_root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let workflow =
        std::fs::read_to_string(repo_root.join(".github/workflows/release-please.yml")).unwrap();
    let step = workflow_step(
        &workflow,
        "Deduplicate CHANGELOG.md on the release PR branch (nw-096)",
    );

    assert!(
        step.contains(".[0].author.login == \"github-actions[bot]\"")
            && step.contains(".[0].author.login == \"app/github-actions\""),
        "changelog dedupe must accept both author logins gh pr list has reported \
         for the Release Please app"
    );
    assert!(
        step.contains("no single trusted open release PR found"),
        "a release PR that fails the author, base, or fork check must skip the rewrite"
    );
}

/// The Linux entries pin an OLD runner deliberately: glibc is backward
/// compatible but not forward, so the build host's glibc is the compatibility
/// floor shipped to users. These were `ubuntu-latest`/`ubuntu-24.04-arm`, and
/// when `ubuntu-latest` moved to 24.04 the shipped floor rose to GLIBC_2.39
/// without any label changing -- which is why the public v8.0.0 GNU archive
/// cannot start on Ubuntu 22.04, Debian 12 or RHEL 9. Do NOT "modernise" these
/// back to `ubuntu-latest`. The floor is separately enforced against the built
/// artifact in the workflow's `Verify release binary` step, because a runner
/// pin is a claim about the build host and the artifact is what users run.
#[test]
fn release_workflow_matrix_assigns_metal_only_to_apple_targets() {
    let repo_root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let workflow =
        std::fs::read_to_string(repo_root.join(".github/workflows/release-please.yml")).unwrap();
    let entries = release_matrix(&workflow);
    let actual = entries
        .iter()
        .cloned()
        .map(|(target, os, features)| (target, (os, features)))
        .collect::<std::collections::BTreeMap<_, _>>();
    let expected = std::collections::BTreeMap::from([
        (
            "aarch64-apple-darwin".to_string(),
            (Some("macos-latest".to_string()), Some("metal".to_string())),
        ),
        (
            "aarch64-unknown-linux-gnu".to_string(),
            (Some("ubuntu-22.04-arm".to_string()), Some(String::new())),
        ),
        (
            "x86_64-apple-darwin".to_string(),
            (
                Some("macos-15-intel".to_string()),
                Some("metal".to_string()),
            ),
        ),
        (
            "x86_64-unknown-linux-gnu".to_string(),
            (Some("ubuntu-22.04".to_string()), Some(String::new())),
        ),
    ]);

    assert_eq!(
        entries.len(),
        actual.len(),
        "release matrix must not contain duplicate targets"
    );
    assert_eq!(
        actual, expected,
        "release target/os/features contract drifted"
    );
}

#[test]
fn release_workflow_build_quotes_target_and_conditionally_enables_features() {
    let repo_root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let workflow =
        std::fs::read_to_string(repo_root.join(".github/workflows/release-please.yml")).unwrap();
    let step = workflow_step(&workflow, "Build binary");

    for required in [
        "TARGET: ${{ matrix.target }}",
        "FEATURES: ${{ matrix.features }}",
        "if [ -n \"$FEATURES\" ]; then",
        "cargo build --locked --release --target \"$TARGET\" --features \"$FEATURES\"",
        "cargo build --locked --release --target \"$TARGET\"",
    ] {
        assert!(
            step.contains(required),
            "Build binary must contain `{required}`\nstep:\n{step}"
        );
    }
}

#[test]
fn release_workflow_stages_openssl_outside_build_script_out_dir() {
    let repo_root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let workflow =
        std::fs::read_to_string(repo_root.join(".github/workflows/release-please.yml")).unwrap();
    let step = workflow_step(&workflow, "Build target OpenSSL");

    assert!(
        !step.contains("OPENSSL_INSTALL=\"$(find"),
        "OpenSSL exports must not reference openssl-sys's self-deleting OUT_DIR\nstep:\n{step}"
    );
    assert!(
        !step.contains("$(find"),
        "OpenSSL source must come from this Cargo invocation, not a layout-dependent cache search\nstep:\n{step}"
    );
    for required in [
        "TARGET: ${{ matrix.target }}",
        "cargo build --locked --release --target \"$TARGET\" -p openssl-sys",
        "--message-format=json > \"$RUNNER_TEMP/openssl-build.jsonl\"",
        "OPENSSL_SOURCE=\"$(python3 scripts/release-openssl-source.py \"$RUNNER_TEMP/openssl-build.jsonl\")\"",
        "OPENSSL_INSTALL=\"$RUNNER_TEMP/nestweaver-openssl/$TARGET\"",
        "mkdir -p \"$OPENSSL_INSTALL\"",
        "cp -R \"$OPENSSL_SOURCE/.\" \"$OPENSSL_INSTALL/\"",
        "test -f \"$OPENSSL_INSTALL/lib/libssl.a\"",
        "test -f \"$OPENSSL_INSTALL/lib/libcrypto.a\"",
        "test -f \"$OPENSSL_INSTALL/include/openssl/ssl.h\"",
        "test -f \"$OPENSSL_INSTALL/include/openssl/opensslconf.h\"",
        "test -f \"$OPENSSL_INSTALL/lib/pkgconfig/openssl.pc\"",
        "echo \"OPENSSL_DIR=$OPENSSL_INSTALL\"",
        "echo \"OPENSSL_ROOT_DIR=$OPENSSL_INSTALL\"",
        "echo \"OPENSSL_LIB_DIR=$OPENSSL_INSTALL/lib\"",
        "echo \"OPENSSL_INCLUDE_DIR=$OPENSSL_INSTALL/include\"",
        "echo \"CMAKE_PREFIX_PATH=$OPENSSL_INSTALL\"",
    ] {
        assert!(
            step.contains(required),
            "OpenSSL staging must contain `{required}`\nstep:\n{step}"
        );
    }
}

#[test]
fn release_workflow_native_apple_verifies_metal_capability_and_artifact() {
    let repo_root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let workflow =
        std::fs::read_to_string(repo_root.join(".github/workflows/release-please.yml")).unwrap();
    let verify_binary = workflow_step(&workflow, "Verify release binary");

    for preserved in [
        "x86_64-apple-darwin) echo \"$FILE_INFO\" | grep -q 'x86_64'",
        "aarch64-apple-darwin) echo \"$FILE_INFO\" | grep -Eq 'arm64|ARM64'",
        "otool -L \"$BIN\"",
        "release binary has a non-system OpenSSL dependency",
    ] {
        assert!(
            verify_binary.contains(preserved),
            "release artifact validation must preserve `{preserved}`"
        );
    }

    let capability = workflow_step(&workflow, "Verify Apple Metal capability");
    for required in [
        "if: runner.os == 'macOS'",
        "TARGET: ${{ matrix.target }}",
        "BIN=\"target/$TARGET/release/nestweaver\"",
        "CAPABILITIES=\"$(\"$BIN\" diagnostics capabilities --json)\"",
        "jq -e '.metal_compiled == true' <<< \"$CAPABILITIES\"",
    ] {
        assert!(
            capability.contains(required),
            "Apple capability step must contain `{required}`\nstep:\n{capability}"
        );
    }
}

#[test]
fn ci_runs_release_workflow_contract_when_release_definition_changes() {
    let repo_root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let workflow = std::fs::read_to_string(repo_root.join(".github/workflows/ci.yml")).unwrap();
    let rust_filter = workflow
        .split_once("            rust:\n")
        .expect("CI must define the Rust change filter")
        .1
        .split_once("            frontend:\n")
        .expect("Rust filter must precede the frontend filter")
        .0;

    assert!(
        rust_filter.contains("- '.github/workflows/release-please.yml'"),
        "changing release-please.yml must select the Rust test job"
    );
    assert!(
        workflow.contains("cargo test --locked --workspace"),
        "selected Rust changes must execute the workspace tests containing this contract"
    );
}

#[test]
fn ci_runs_for_staging_pull_requests() {
    let repo_root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let workflow = std::fs::read_to_string(repo_root.join(".github/workflows/ci.yml")).unwrap();

    assert!(
        workflow.contains("  pull_request:\n    branches: [main, staging]"),
        "feature-to-staging pull requests must run the same CI gate as main"
    );
}

#[test]
fn ci_metal_smoke_is_required_and_narrowly_routed_to_apple_hardware_changes() {
    let repo_root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let workflow = std::fs::read_to_string(repo_root.join(".github/workflows/ci.yml")).unwrap();
    let filters = workflow
        .split_once("          filters: |\n")
        .expect("CI must define path filters")
        .1
        .split_once("\n\n  fmt:")
        .expect("change filters must precede CI jobs")
        .0;
    let metal_filter = filters
        .split_once("            metal:\n")
        .expect("CI must define a Metal smoke-test change filter")
        .1
        .split_once("            frontend:\n")
        .expect("Metal filter must precede the frontend filter")
        .0;

    for selected_path in [
        "crates/nestweaver-embed/**",
        "crates/nestweaver-daemon/src/lifecycle.rs",
        "crates/nestweaver-daemon/src/launchd.rs",
        "crates/nestweaver-daemon/src/server.rs",
        "crates/nestweaver-daemon/Cargo.toml",
        "crates/nestweaver-client/src/autostart.rs",
        "src/main.rs",
        "Cargo.toml",
        "Cargo.lock",
        ".github/workflows/ci.yml",
        ".github/workflows/release-please.yml",
        "tests/metal_smoke.rs",
        "tests/ready_regression_test.rs",
    ] {
        assert!(
            metal_filter.contains(&format!("- '{selected_path}'")),
            "Metal filter must select `{selected_path}`\nfilter:\n{metal_filter}"
        );
    }
    assert!(
        !metal_filter.contains("'**/*.rs'"),
        "Metal smoke must not run for every Rust change"
    );

    let job = workflow
        .split_once("\n  metal-smoke:\n")
        .expect("CI must define a metal-smoke job")
        .1
        .split_once("\n  fmt:\n")
        .expect("metal-smoke must be a top-level job")
        .0;
    for required in [
        "needs: changes",
        "if: needs.changes.outputs.metal == 'true'",
        concat!(
            "runs-on: ${{ github.event_name == 'workflow_dispatch' && inputs.macos_local_reindex",
            " && inputs.macos_xcode_27 && 'xcode-27' || 'macos-latest' }}"
        ),
        "test \"$(uname -m)\" = \"arm64\"",
    ] {
        assert!(
            job.contains(required),
            "metal-smoke job must contain `{required}`\njob:\n{job}"
        );
    }
    assert!(
        !job.contains("continue-on-error: true"),
        "Metal smoke is a required gate, not an informational job"
    );
}

#[test]
fn ci_metal_smoke_gates_offline_cold_and_warm_daemon_inference() {
    let repo_root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let workflow = std::fs::read_to_string(repo_root.join(".github/workflows/ci.yml")).unwrap();
    let job = workflow
        .split_once("\n  metal-smoke:\n")
        .expect("CI must define a metal-smoke job")
        .1
        .split_once("\n  fmt:\n")
        .expect("metal-smoke must be a top-level job")
        .0;

    let cache_setup = workflow_step(job, "Populate model cache on CPU");
    for required in [
        "--no-daemon",
        "--accelerator cpu",
        "--cache-dir \"$MODEL_CACHE\"",
        "--db \"$SETUP_DB\"",
    ] {
        assert!(
            cache_setup.contains(required),
            "network-enabled cache setup must contain `{required}`\nstep:\n{cache_setup}"
        );
    }

    let cache_contract = workflow_step(job, "Verify daemon cache-only contract");
    assert!(
        cache_contract.contains("daemon_embedding_startup_constructs_cached_model_offline"),
        "the hardware gate must execute the focused CacheOnly daemon contract"
    );

    let path_setup = workflow_step(job, "Configure isolated smoke paths");
    for required in [
        "RUNTIME_DIR=\"$HOME/.local/state/nestweaver/$INSTANCE_ID\"",
        "echo \"RUNTIME_DIR=$RUNTIME_DIR\"",
    ] {
        assert!(
            path_setup.contains(required),
            "path setup must export the exact per-instance runtime directory via `{required}`"
        );
    }

    let preflight = workflow_step(job, "Assert clean daemon preconditions");
    assert!(
        preflight.contains("apple_hardware::cold_daemon_preconditions_are_clean"),
        "the cold gate must select exactly the module-qualified precondition test"
    );

    let cold = workflow_step(job, "Cold Metal daemon inference");
    for required in [
        "index --repo testdata/js --db \"$TARGET_DB\" --config \"$TARGET_CONFIG\"",
        "requested_device == \"metal\"",
        "selected_device == \"metal\"",
        "fallback_used == false",
        "embed --db \"$TARGET_DB\" --scope symbols --force",
        "Embedding via daemon",
        "launchctl print",
        "test -f \"$PLIST_PATH\"",
    ] {
        assert!(
            cold.contains(required),
            "cold inference must contain `{required}`\nstep:\n{cold}"
        );
    }
    assert!(
        !cold.contains("--no-daemon"),
        "the cold gate must exercise normal client autostart"
    );

    let warm = workflow_step(job, "Restart and repeat warm Metal inference");
    for required in [
        "daemon --db \"$TARGET_DB\" stop",
        "brain status --db \"$TARGET_DB\" --config \"$TARGET_CONFIG\" --json",
        "requested_device == \"metal\"",
        "selected_device == \"metal\"",
        "fallback_used == false",
        "embed --db \"$TARGET_DB\" --scope symbols --force",
        "Embedding via daemon",
        "launchctl print",
        "test -f \"$PLIST_PATH\"",
    ] {
        assert!(
            warm.contains(required),
            "warm inference must contain `{required}`\nstep:\n{warm}"
        );
    }

    let hardware = workflow_step(job, "Verify cache-only Metal vector");
    assert!(
        hardware.contains("apple_hardware::metal_embedding_is_finite_normalized_and_uses_metal"),
        "the direct vector check must select exactly the module-qualified Metal test"
    );

    let evidence = workflow_step(job, "Collect Metal smoke evidence");
    for required in [
        "if: failure()",
        "OUTPUT_DIR=\"${OUTPUT_DIR:-$RUNNER_TEMP/nestweaver-metal-evidence-${GITHUB_RUN_ID}-${GITHUB_RUN_ATTEMPT}-${GITHUB_JOB}}\"",
        "diagnostics capabilities --json",
        "daemon.log",
    ] {
        assert!(
            evidence.contains(required),
            "failure evidence must contain `{required}`\nstep:\n{evidence}"
        );
    }
    let upload = workflow_step(job, "Upload Metal smoke evidence");
    for required in [
        "if: failure()",
        "actions/upload-artifact@",
        "metal-smoke-evidence",
        "${{ runner.temp }}/nestweaver-metal-evidence-${{ github.run_id }}-${{ github.run_attempt }}-metal-smoke",
    ] {
        assert!(
            upload.contains(required),
            "failure upload must contain `{required}`\nstep:\n{upload}"
        );
    }

    let cleanup = workflow_step(job, "Clean up isolated Metal daemon");
    for required in [
        "daemon_stopped=false",
        "daemon_stopped=true",
        "[ -n \"${INSTANCE_ID:-}\" ]",
        "[ \"${RUNTIME_DIR:-}\" = \"$HOME/.local/state/nestweaver/$INSTANCE_ID\" ]",
        "\"$HOME/.local/state/nestweaver/\"?*",
        "rm -rf -- \"$RUNTIME_DIR\"",
    ] {
        assert!(
            cleanup.contains(required),
            "cleanup must remove only the stopped instance's scoped runtime directory via \
             `{required}`\nstep:\n{cleanup}"
        );
    }
    let stop_position = cleanup
        .find("target/release/nestweaver daemon --db \"$TARGET_DB\" stop")
        .unwrap();
    let runtime_remove_position = cleanup.find("rm -rf -- \"$RUNTIME_DIR\"").unwrap();
    assert!(
        stop_position < runtime_remove_position,
        "the exact per-instance runtime directory may be removed only after the scoped daemon stop"
    );

    let setup_position = job.find("- name: Populate model cache on CPU").unwrap();
    let cold_position = job.find("- name: Cold Metal daemon inference").unwrap();
    let direct_position = job.find("- name: Verify cache-only Metal vector").unwrap();
    assert!(
        setup_position < cold_position && cold_position < direct_position,
        "CPU cache population must precede the daemon's first Metal operation, and direct Metal \
         verification must run only afterward"
    );
}

// nw-461: extend Cold Metal to tests/ready_regression_test.rs.
#[test]
fn ci_metal_smoke_runs_ready_regression_between_the_real_cache_guards() {
    let repo_root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let workflow = std::fs::read_to_string(repo_root.join(".github/workflows/ci.yml")).unwrap();
    let job = workflow
        .split_once("\n  metal-smoke:\n")
        .expect("CI must define a metal-smoke job")
        .1
        .split_once("\n  fmt:\n")
        .expect("metal-smoke must be a top-level job")
        .0;

    let ready_regression = workflow_step(
        job,
        "Ready-regression integration tests (macOS portability gate)",
    );
    // Same shape as the workspace/daemon steps above it: `--locked --release
    // --features metal`, so this step links a new test binary against
    // artifacts the job already built instead of forcing a second full
    // compile (see CONTRIBUTING.md's `just test-crate` / `-p` re-fingerprint
    // warning for why a differing shape is expensive here).
    for required in [
        "cargo test --locked --release --features metal,ci-direct-tests --test ready_regression_test",
        "--no-fail-fast",
    ] {
        assert!(
            ready_regression.contains(required),
            "ready-regression step must contain `{required}`\nstep:\n{ready_regression}"
        );
    }
    // No codesign call: it must reuse the binary the daemon-integration step
    // above already signed, not rebuild and leave a fresh unsigned one.
    assert!(
        !ready_regression.contains("codesign"),
        "ready-regression step must not re-codesign; it reuses the already-signed release binary"
    );

    // Land it between the nw-483 baseline and verify guards so any real
    // model-cache regression this suite introduces is still caught, and this
    // is additive coverage: the daemon/workspace steps stay unchanged.
    let baseline_position = job
        .find("- name: Record real model cache baseline (nw-483)")
        .unwrap();
    let daemon_integration_position = job
        .find("- name: Daemon integration tests (macOS portability gate)")
        .unwrap();
    let ready_regression_position = job
        .find("- name: Ready-regression integration tests (macOS portability gate)")
        .unwrap();
    let verify_position = job
        .find("- name: Verify no test reached the real model cache (nw-483)")
        .unwrap();
    assert!(
        baseline_position < daemon_integration_position
            && daemon_integration_position < ready_regression_position
            && ready_regression_position < verify_position,
        "ready-regression must run after daemon integration tests and stay between the nw-483 \
         baseline and verify guards"
    );
    assert!(
        job.contains(
            "cargo test --locked --release --features metal,ci-direct-tests --workspace --lib --no-fail-fast"
        ),
        "the pre-existing workspace --lib gate must stay in place unchanged"
    );
    assert!(
        job.contains(
            "cargo test --locked --release --features metal,ci-direct-tests --test daemon_test"
        ),
        "the pre-existing daemon_test gate must stay in place unchanged"
    );
}

#[test]
fn standalone_suggest_links_reads_canonical_manifest_sidecar() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("brain.lbug");
    let store = nestweaver_store::GraphStore::open_or_create(&db_path).unwrap();
    for (uid, url) in [
        ("repo:test:app", "https://example.test/app"),
        ("repo:test:dependency", "https://example.test/dependency"),
    ] {
        store
            .insert_repo(&nestweaver_schema::Repo {
                uid: uid.to_string(),
                url: url.to_string(),
                indexed_sha: "sha".to_string(),
                staleness_commits_behind: 0,
                instance_id: "test".to_string(),
                name: None,
                root_path: None,
            })
            .unwrap();
    }
    let manifests = std::collections::HashMap::from([
        (
            "repo:test:app".to_string(),
            nestweaver_engine::ManifestInfo {
                package_name: Some("app-package".to_string()),
                dependencies: vec!["dependency-package".to_string()],
                entry_files: Vec::new(),
                ..Default::default()
            },
        ),
        (
            "repo:test:dependency".to_string(),
            nestweaver_engine::ManifestInfo {
                package_name: Some("dependency-package".to_string()),
                dependencies: Vec::new(),
                entry_files: Vec::new(),
                ..Default::default()
            },
        ),
    ]);
    nestweaver_engine::save_manifest_cache_for_db(&manifests, &store, &db_path).unwrap();
    drop(store);

    nestweaver_cmd()
        .args([
            "suggest-links",
            "--json",
            "--db",
            &db_path.display().to_string(),
        ])
        .assert()
        .success()
        .stdout(contains("Depends on dependency-package (from manifest)"));
}

#[test]
fn cli_index_and_search() {
    let dir = tempfile::tempdir().unwrap();
    let repo_dir = dir.path().join("repo");
    let db_path = dir.path().join("test.lbug");
    std::fs::create_dir_all(&repo_dir).unwrap();
    std::fs::write(
        repo_dir.join("main.js"),
        "function greet(name) { return name; }",
    )
    .unwrap();

    // Index
    nestweaver_cmd()
        .args([
            "index",
            "--repo",
            &repo_dir.display().to_string(),
            "--db",
            &db_path.display().to_string(),
        ])
        .assert()
        .success();

    // Search
    nestweaver_cmd()
        .args([
            "search",
            "greet",
            "--json",
            "--db",
            &db_path.display().to_string(),
        ])
        .assert()
        .success()
        .stdout(contains("greet"));
}

#[test]
fn brain_search_json_count_contract_is_limit_independent() {
    let dir = tempfile::tempdir().unwrap();
    let repo_dir = dir.path().join("repo");
    let vault_dir = dir.path().join("vault");
    let db_path = dir.path().join("brain.lbug");
    std::fs::create_dir_all(&repo_dir).unwrap();
    std::fs::create_dir_all(&vault_dir).unwrap();
    std::fs::write(
        repo_dir.join("main.js"),
        "function cardinalityneedle() {}\n\
         function cardinalityneedleExtra() {}\n\
         function helper_cardinalityneedle() {}\n",
    )
    .unwrap();
    for (name, title) in [
        ("one.md", "cardinalityneedle"),
        ("two.md", "cardinalityneedle alpha"),
        ("three.md", "cardinalityneedle beta"),
    ] {
        std::fs::write(vault_dir.join(name), format!("# {title}\n\nbody\n")).unwrap();
    }

    nestweaver_cmd()
        .args(["index", "--repo"])
        .arg(&repo_dir)
        .arg("--db")
        .arg(&db_path)
        .assert()
        .success();
    nestweaver_cmd()
        .args(["brain", "add"])
        .arg(&vault_dir)
        .arg("--db")
        .arg(&db_path)
        .assert()
        .success();

    let search = |limit: &str| {
        let output = nestweaver_cmd()
            .args([
                "brain",
                "search",
                "cardinalityneedle",
                "--json",
                "--limit",
                limit,
                "--db",
            ])
            .arg(&db_path)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "brain search --limit {limit} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        serde_json::from_slice::<serde_json::Value>(&output.stdout).unwrap_or_else(|error| {
            panic!(
                "brain search --limit {limit} returned invalid JSON ({error}): {}",
                String::from_utf8_lossy(&output.stdout)
            )
        })
    };

    let narrow = search("1");
    let broad = search("20");

    nestweaver_cmd()
        .args([
            "brain",
            "search",
            "cardinalityneedle",
            "--limit",
            "1",
            "--db",
        ])
        .arg(&db_path)
        .assert()
        .success()
        .stdout(contains(" of "));

    assert_eq!(narrow["total_matches"], broad["total_matches"]);
    assert_eq!(
        narrow["total_matches_relation"],
        broad["total_matches_relation"]
    );
    assert_eq!(narrow["total_matches_relation"], "eq");
    assert_ne!(narrow["returned_matches"], broad["returned_matches"]);
    assert_eq!(
        narrow["returned_matches"].as_u64().unwrap(),
        narrow["results"].as_array().unwrap().len() as u64
    );
    assert_eq!(narrow["truncated"], true);
    assert_eq!(broad["truncated"], false);

    let broad_rows = broad["results"].as_array().unwrap();
    assert!(
        broad_rows
            .iter()
            .any(|row| row["kind"] == "note" && row["title"] == "cardinalityneedle")
    );
    assert!(
        broad_rows
            .iter()
            .any(|row| { row["kind"] == "Symbol/Function" && row["title"] == "cardinalityneedle" }),
        "same-title note and symbol must remain distinct rows: {broad}"
    );
    assert!(
        broad_rows
            .iter()
            .filter(|row| {
                row["kind"]
                    .as_str()
                    .is_some_and(|kind| kind.starts_with("Symbol/"))
            })
            .all(|row| {
                row["canonical_id"]
                    .as_str()
                    .is_some_and(|canonical_id| !canonical_id.is_empty())
            }),
        "CLI JSON must preserve canonical symbol IDs: {broad}"
    );
}

#[test]
fn cli_symbol_not_found_exit_2() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("test.lbug");
    // Create empty db via index of empty dir
    let repo_dir = dir.path().join("repo");
    std::fs::create_dir_all(&repo_dir).unwrap();
    nestweaver_cmd()
        .args([
            "index",
            "--repo",
            &repo_dir.display().to_string(),
            "--db",
            &db_path.display().to_string(),
        ])
        .assert()
        .success();

    nestweaver_cmd()
        .args([
            "symbol",
            "nonexistent",
            "--db",
            &db_path.display().to_string(),
        ])
        .assert()
        .code(2);
}

#[test]
fn cli_index_then_symbol_lookup() {
    let dir = tempfile::tempdir().unwrap();
    let repo_dir = dir.path().join("repo");
    let db_path = dir.path().join("test.lbug");
    std::fs::create_dir_all(&repo_dir).unwrap();
    std::fs::write(
        repo_dir.join("app.js"),
        "function myFunc(x) { return x + 1; }",
    )
    .unwrap();

    // Index
    nestweaver_cmd()
        .args([
            "index",
            "--repo",
            &repo_dir.display().to_string(),
            "--db",
            &db_path.display().to_string(),
        ])
        .assert()
        .success();

    // Symbol lookup returns success and prints name
    nestweaver_cmd()
        .args([
            "symbol",
            "myFunc",
            "--json",
            "--db",
            &db_path.display().to_string(),
        ])
        .assert()
        .success()
        .stdout(contains("myFunc"));
}

#[test]
fn cli_instance_list_empty() {
    // instance list should succeed even when no registry file exists yet.
    // We can't easily override the config dir in a subprocess, but we can at
    // minimum confirm the command exits successfully (it just reads or creates
    // the registry file in the default location).
    nestweaver_cmd()
        .args(["instance", "list"])
        .assert()
        .success();
}

#[test]
fn cli_snapshot_verify_nonexistent() {
    nestweaver_cmd()
        .args(["snapshot", "verify", "/nonexistent/path/to/snapshot"])
        .assert()
        .failure();
}

#[test]
fn cli_snapshot_build_and_verify() {
    let dir = tempfile::tempdir().unwrap();
    let repo_dir = dir.path().join("repo");
    let db_path = dir.path().join("test.lbug");
    let snapshot_dir = dir.path().join("snapshot-out");
    std::fs::create_dir_all(&repo_dir).unwrap();

    // Create a minimal git repo so index produces a valid database
    StdCommand::new("git")
        .args(["init"])
        .current_dir(&repo_dir)
        .output()
        .expect("git init failed");
    StdCommand::new("git")
        .args(["config", "user.email", "test@test.com"])
        .current_dir(&repo_dir)
        .output()
        .unwrap();
    StdCommand::new("git")
        .args(["config", "user.name", "Test"])
        .current_dir(&repo_dir)
        .output()
        .unwrap();
    std::fs::write(
        repo_dir.join("main.js"),
        "function greet(name) { return name; }",
    )
    .unwrap();
    StdCommand::new("git")
        .args(["add", "."])
        .current_dir(&repo_dir)
        .output()
        .unwrap();
    StdCommand::new("git")
        .args(["commit", "-m", "init"])
        .current_dir(&repo_dir)
        .output()
        .unwrap();

    // Index
    nestweaver_cmd()
        .args([
            "index",
            "--repo",
            &repo_dir.display().to_string(),
            "--db",
            &db_path.display().to_string(),
        ])
        .assert()
        .success();

    // Build snapshot
    nestweaver_cmd()
        .args([
            "snapshot",
            "build",
            "--db",
            &db_path.display().to_string(),
            "--output",
            &snapshot_dir.display().to_string(),
        ])
        .assert()
        .success()
        .stdout(contains("Snapshot built successfully"));

    // Verify expected files exist
    assert!(snapshot_dir.join("graph.lbug").exists());
    assert!(snapshot_dir.join("stamp.json").exists());
    assert!(snapshot_dir.join("manifest.json").exists());
    assert!(snapshot_dir.join("checksum.blake3").exists());

    // Verify integrity via CLI
    nestweaver_cmd()
        .args(["snapshot", "verify", &snapshot_dir.display().to_string()])
        .assert()
        .success()
        .stdout(contains("Snapshot verified OK"));

    // nw-052b residual: a colon in the snapshot `--instance` flag must be
    // rejected (it would otherwise land in the stamp label + output-dir name).
    nestweaver_cmd()
        .args([
            "snapshot",
            "build",
            "--db",
            &db_path.display().to_string(),
            "--output",
            &dir.path().join("snap-colon").display().to_string(),
            "--instance",
            "a:b",
        ])
        .assert()
        .failure()
        .stderr(contains("colon"));
}

/// Kills and reaps a spawned replica when dropped.
struct SnapshotReplica(std::process::Child);
impl Drop for SnapshotReplica {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Indexes a one-file repo, builds a snapshot of it, and starts a real
/// `daemon run --server --snapshot` replica whose anchor (`rep1/brain.lbug`)
/// has no database file. Returns the replica guard, the anchor's directory,
/// the replica's gRPC port and its private working-copy directory. `dir` is a
/// scratch directory owned by the caller.
fn spawn_snapshot_replica(
    dir: &std::path::Path,
) -> (SnapshotReplica, std::path::PathBuf, u16, std::path::PathBuf) {
    let repo_dir = dir.join("repo");
    let origin = dir.join("origin.lbug");
    let snapshot_dir = dir.join("snap1");
    std::fs::create_dir_all(&repo_dir).unwrap();
    for args in [
        &["init"][..],
        &["config", "user.email", "test@test.com"],
        &["config", "user.name", "Test"],
    ] {
        StdCommand::new("git")
            .args(args)
            .current_dir(&repo_dir)
            .output()
            .unwrap();
    }
    std::fs::write(
        repo_dir.join("main.js"),
        "function greet(name) { return name; }",
    )
    .unwrap();
    for args in [&["add", "."][..], &["commit", "-m", "init"]] {
        StdCommand::new("git")
            .args(args)
            .current_dir(&repo_dir)
            .output()
            .unwrap();
    }
    nestweaver_cmd()
        .args(["index", "--repo"])
        .arg(&repo_dir)
        .arg("--db")
        .arg(&origin)
        .assert()
        .success();
    // A local build indexes through an autostarted daemon, and a raw snapshot
    // refuses a database a daemon is serving. Stop it (a no-op on the direct
    // route).
    let _ = nestweaver_cmd()
        .arg("daemon")
        .arg("--db")
        .arg(&origin)
        .arg("stop")
        .output()
        .unwrap();
    nestweaver_cmd()
        .args(["snapshot", "build", "--db"])
        .arg(&origin)
        .arg("--output")
        .arg(&snapshot_dir)
        .assert()
        .success();

    let replica_dir = dir.join("rep1");
    let anchor = replica_dir.join("brain.lbug");
    let port_file = dir.join("replica.port");
    let replica_log = std::fs::File::create(dir.join("replica.stderr")).unwrap();
    let mut replica = SnapshotReplica(
        StdCommand::new(assert_cmd::cargo::cargo_bin("nestweaver"))
            .arg("daemon")
            .arg("--db")
            .arg(&anchor)
            .args(["run", "--server", "--bind", "127.0.0.1:0", "--snapshot"])
            .arg(&snapshot_dir)
            .arg("--port-file")
            .arg(&port_file)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(replica_log)
            .spawn()
            .unwrap(),
    );
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(120);
    let grpc_port = loop {
        if let Some(port) = std::fs::read_to_string(&port_file)
            .ok()
            .and_then(|text| text.lines().next()?.trim().parse::<u16>().ok())
        {
            break port;
        }
        if let Some(status) = replica.0.try_wait().unwrap() {
            panic!(
                "replica exited before serving ({status}): {}",
                std::fs::read_to_string(dir.join("replica.stderr")).unwrap_or_default()
            );
        }
        assert!(
            std::time::Instant::now() < deadline,
            "replica never wrote its port file: {}",
            std::fs::read_to_string(dir.join("replica.stderr")).unwrap_or_default()
        );
        std::thread::sleep(std::time::Duration::from_millis(50));
    };
    let working_dir = std::fs::read_dir(&replica_dir)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with("replica-work-"))
        })
        .expect("the replica materialised a private working copy");
    (replica, replica_dir, grpc_port, working_dir)
}

/// nw-1109: a running snapshot replica owns its private working copy. Pointing
/// stdio `mcp` at `replica-work-*/graph.lbug` is refused with the anchor to use,
/// and no second daemon is started on the replica's store; the replica keeps
/// serving reads and releases the working copy when it shuts down.
///
/// Route: stdio `mcp` takes the daemon route here on purpose (the no-daemon
/// variables are removed), which is the route that used to autostart a second
/// writable daemon. The replica is a real `daemon run --server --snapshot`.
/// The same replica also refuses `daemon run` and `daemon start` on the
/// working copy, each with the replica message, and a direct writable open of
/// the working copy fails.
/// Named `daemon_` so CI runs it in the daemon job, not the parallel main job.
#[test]
fn daemon_mcp_refuses_a_running_replicas_working_copy_and_starts_no_second_daemon() {
    let dir = tempfile::tempdir().unwrap();
    let (mut replica, replica_dir, grpc_port, working_dir) = spawn_snapshot_replica(dir.path());
    let working = working_dir.join("graph.lbug");
    assert!(working.is_file());
    let anchor = std::fs::canonicalize(&replica_dir)
        .unwrap()
        .join("brain.lbug");

    let init = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"nw-1109","version":"0"}}}"#;
    let output = nestweaver_cmd()
        .env_remove("NESTWEAVER_NO_DAEMON")
        .env_remove("NESTWEAVER_ALLOW_NO_DAEMON")
        .arg("mcp")
        .arg("--db")
        .arg(&working)
        .write_stdin(format!("{init}\n"))
        .timeout(std::time::Duration::from_secs(120))
        .output()
        .unwrap();
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(!output.status.success(), "mcp must refuse: {text}");
    let says_replica_working_copy = |text: &str| {
        text.contains("snapshot replica's private working copy")
            && text.contains("not a client path")
            && text.contains(&anchor.display().to_string())
    };
    assert!(
        says_replica_working_copy(&text),
        "the refusal must say the path is a replica working copy and name the anchor {}: {text}",
        anchor.display()
    );

    // `daemon run` reaches `run_server`'s own refusal (no client preflight runs
    // on this route).
    let output = nestweaver_cmd()
        .env_remove("NESTWEAVER_NO_DAEMON")
        .env_remove("NESTWEAVER_ALLOW_NO_DAEMON")
        .arg("daemon")
        .arg("--db")
        .arg(&working)
        .arg("run")
        .timeout(std::time::Duration::from_secs(120))
        .output()
        .unwrap();
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(!output.status.success(), "daemon run must refuse: {text}");
    assert!(says_replica_working_copy(&text), "daemon run: {text}");

    // `daemon start` refuses before it spawns. Linux only: there it is a plain
    // background spawn, never a service-manager registration.
    #[cfg(target_os = "linux")]
    {
        let output = nestweaver_cmd()
            .env_remove("NESTWEAVER_NO_DAEMON")
            .env_remove("NESTWEAVER_ALLOW_NO_DAEMON")
            .arg("daemon")
            .arg("--db")
            .arg(&working)
            .arg("start")
            .timeout(std::time::Duration::from_secs(120))
            .output()
            .unwrap();
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(!output.status.success(), "daemon start must refuse: {text}");
        assert!(says_replica_working_copy(&text), "daemon start: {text}");
    }
    // No second daemon: nothing serves the working copy's instance, and no
    // writable open left its files beside the replica's store.
    let working_instance = nestweaver_daemon::lifecycle::instance_id_from_db_path(&working);
    assert_eq!(
        nestweaver_daemon::lifecycle::accepting_daemon_socket(&working_instance),
        None,
        "a daemon was started on the replica working copy"
    );
    assert!(!working_dir.join("publications").exists());
    assert!(!working_dir.join("graph.lbug.extensions.json").exists());

    // The replica still serves reads from its snapshot.
    let rt = tokio::runtime::Runtime::new().unwrap();
    let found = rt.block_on(async {
        let mut client =
            nestweaver_proto::nest_weaver_daemon_client::NestWeaverDaemonClient::connect(format!(
                "http://127.0.0.1:{grpc_port}"
            ))
            .await
            .unwrap();
        client
            .search(nestweaver_proto::BrainSearchRequest {
                query: "greet".to_string(),
                limit: 5,
                response_format: None,
                include_bodies: false,
                prf: false,
                rerank: false,
                root: None,
            })
            .await
            .expect("a replica read")
            .into_inner()
    });
    assert!(
        found
            .results
            .iter()
            .any(|item| item.title.contains("greet")),
        "replica search found nothing: {found:?}"
    );

    // A direct writable open of the working copy fails while the replica runs,
    // after it has served reads. A plain `GraphStore::open` checks only the
    // POSIX lock on the graph file, which the replica re-arms on its lease
    // after its own read-only opens.
    assert!(
        nestweaver_store::GraphStore::open_or_create(&working).is_err(),
        "a direct writable open of a running replica's working copy must fail"
    );
    assert!(!working_dir.join("graph.lbug.extensions.json").exists());

    // Normal shutdown releases the working copy.
    assert_eq!(
        unsafe { libc::kill(replica.0.id() as libc::pid_t, libc::SIGTERM) },
        0
    );
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
    while replica.0.try_wait().unwrap().is_none() {
        assert!(
            std::time::Instant::now() < deadline,
            "replica did not shut down"
        );
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    assert_eq!(
        nestweaver_daemon::lifecycle::replica_working_copy_in_use(&working),
        None
    );
}

/// nw-1085: stdio `mcp --db <anchor>` attaches to a verified read-only replica
/// whose anchor path has no database file. It answers `initialize` and a
/// `brain_search` call from the replica, creates no anchor file and starts no
/// second daemon.
///
/// Route: the daemon route on every build (the no-daemon variables are
/// removed), so the replica probe in the `Commands::Mcp` arm runs. The replica
/// is the real `daemon run --server --snapshot` fixture shared with the
/// nw-1109 test above.
/// Named `daemon_` so CI runs it in the daemon job, not the parallel main job.
#[test]
fn daemon_mcp_attaches_to_a_verified_replica_whose_anchor_has_no_file() {
    let dir = tempfile::tempdir().unwrap();
    let (_replica, replica_dir, _grpc_port, _working_dir) = spawn_snapshot_replica(dir.path());
    let anchor = std::fs::canonicalize(&replica_dir)
        .unwrap()
        .join("brain.lbug");
    assert!(!anchor.exists(), "the anchor must have no database file");
    let instance = nestweaver_daemon::lifecycle::instance_id_from_db_path(&anchor);
    let sockets_before: Vec<_> = nestweaver_daemon::lifecycle::daemon_socket_candidates(&instance)
        .into_iter()
        .filter(|path| path.exists())
        .collect();

    let init = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"nw-1085","version":"0"}}}"#;
    let search = r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"brain_search","arguments":{"query":"greet"}}}"#;
    let output = nestweaver_cmd()
        .env_remove("NESTWEAVER_NO_DAEMON")
        .env_remove("NESTWEAVER_ALLOW_NO_DAEMON")
        .arg("mcp")
        .arg("--db")
        .arg(&anchor)
        .write_stdin(format!("{init}\n{search}\n"))
        .timeout(std::time::Duration::from_secs(120))
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    let frame = |id: u64| {
        stdout
            .lines()
            .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
            .find(|frame| frame["id"] == id)
            .unwrap_or_else(|| panic!("no frame with id {id} in: {stdout}\nstderr: {stderr}"))
    };
    let init_frame = frame(1);
    assert!(
        init_frame.get("error").is_none() && init_frame["result"].is_object(),
        "initialize must succeed: {init_frame}"
    );
    let search_frame = frame(2);
    assert!(
        search_frame.get("error").is_none(),
        "brain_search must not error: {search_frame}"
    );
    assert_ne!(search_frame["result"]["isError"], true, "{search_frame}");
    assert!(
        search_frame["result"].to_string().contains("greet"),
        "the replica's search result must contain the indexed symbol: {search_frame}"
    );
    assert!(!anchor.exists(), "no database file may be created");
    let sockets_after: Vec<_> = nestweaver_daemon::lifecycle::daemon_socket_candidates(&instance)
        .into_iter()
        .filter(|path| path.exists())
        .collect();
    assert_eq!(
        sockets_before, sockets_after,
        "the attach must not start a daemon"
    );
}

/// nw-1106: commands pointed at a running replica's file-less anchor must not
/// answer `db_not_found`. `list-repos` (a plain read) lists the replica's
/// repositories; the commands that write, or need a local database file, name
/// the read-only replica instead. With no daemon and no file the typed
/// `db_not_found` and its remedy are unchanged.
///
/// Route: the daemon route on every build (the no-daemon variables are
/// removed), against the real `daemon run --server --snapshot` fixture.
/// Named `daemon_` so CI runs it in the daemon job, not the parallel main job.
#[test]
fn daemon_replica_anchor_commands_name_the_read_only_replica_not_db_not_found() {
    let dir = tempfile::tempdir().unwrap();
    let (_replica, replica_dir, _grpc_port, _working_dir) = spawn_snapshot_replica(dir.path());
    let anchor = std::fs::canonicalize(&replica_dir)
        .unwrap()
        .join("brain.lbug");
    assert!(!anchor.exists(), "the anchor must have no database file");
    let run = |args: &[&str]| {
        let output = nestweaver_cmd()
            .env_remove("NESTWEAVER_NO_DAEMON")
            .env_remove("NESTWEAVER_ALLOW_NO_DAEMON")
            .args(args)
            .arg("--db")
            .arg(&anchor)
            .timeout(std::time::Duration::from_secs(120))
            .output()
            .unwrap();
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        (output.status.success(), text)
    };

    let (ok, text) = run(&["list-repos"]);
    assert!(ok, "list-repos must read from the replica: {text}");
    assert!(
        text.contains("Instance:") && !text.contains("db_not_found"),
        "list-repos must list the replica's repositories: {text}"
    );

    let archive = dir.path().join("out.tar").display().to_string();
    let refusals: [Vec<&str>; 6] = [
        vec!["remove-repo", "repo"],
        vec!["prune-stale"],
        vec!["compact-embeddings"],
        vec!["embed"],
        vec!["brain", "reindex-search"],
        vec!["backup", "save", archive.as_str()],
    ];
    for args in refusals {
        let (ok, text) = run(&args);
        assert!(!ok, "{args:?} must be refused on a replica anchor: {text}");
        assert!(
            text.contains("read-only snapshot replica"),
            "{args:?} must name the read-only replica: {text}"
        );
        assert!(
            text.contains("nestweaver::read_only_replica_anchor"),
            "{args:?} must carry the stable replica-anchor code: {text}"
        );
        assert!(
            !text.contains("list-repos"),
            "{args:?} must not advise the command that is refused: {text}"
        );
        assert!(
            !text.contains("db_not_found") && !text.contains("nestweaver index --repo"),
            "{args:?} must not answer db_not_found or its remedy: {text}"
        );
    }
    assert!(!anchor.exists(), "no database file may be created");

    // Unchanged: no daemon and no file is still `db_not_found` with its remedy.
    let missing = dir.path().join("no-daemon").join("brain.lbug");
    let output = nestweaver_cmd()
        .env_remove("NESTWEAVER_NO_DAEMON")
        .env_remove("NESTWEAVER_ALLOW_NO_DAEMON")
        .args(["list-repos", "--db"])
        .arg(&missing)
        .timeout(std::time::Duration::from_secs(120))
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success(), "{text}");
    assert!(
        text.contains("db_not_found") && text.contains("nestweaver index --repo"),
        "a missing database with no daemon keeps its typed diagnostic: {text}"
    );
}

/// nw-0mfo counterweight: a running replica's file-less anchor is not a
/// non-database, so the create-command admission check does not refuse it.
/// Whatever `index` then says about the replica, it is not `db_unusable`.
/// Route: the daemon route, against the real replica fixture. Named `daemon_`
/// so CI runs it in the daemon job.
#[test]
fn daemon_replica_anchor_is_not_refused_by_the_create_admission_check() {
    let dir = tempfile::tempdir().unwrap();
    let (_replica, replica_dir, _grpc_port, _working_dir) = spawn_snapshot_replica(dir.path());
    let anchor = std::fs::canonicalize(&replica_dir)
        .unwrap()
        .join("brain.lbug");
    assert!(!anchor.exists(), "the anchor must have no database file");
    let repo = dir.path().join("admission-repo");
    std::fs::create_dir_all(&repo).unwrap();
    std::fs::write(repo.join("main.js"), "function f() {}\n").unwrap();
    let output = nestweaver_cmd()
        .env_remove("NESTWEAVER_NO_DAEMON")
        .env_remove("NESTWEAVER_ALLOW_NO_DAEMON")
        .args(["index", "--repo"])
        .arg(&repo)
        .arg("--db")
        .arg(&anchor)
        .timeout(std::time::Duration::from_secs(120))
        .output()
        .unwrap();
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        !text.contains("db_unusable")
            && !text.contains("not a NestWeaver database")
            && !text.contains("is a directory"),
        "the replica anchor must pass the create admission check: {text}"
    );
}

#[test]
fn cli_snapshot_push_succeeds() {
    let dir = tempfile::tempdir().unwrap();
    let repo_dir = dir.path().join("repo");
    let db_path = dir.path().join("push.lbug");
    let snap_dir = dir.path().join("snapshot");
    let storage_dir = dir.path().join("storage");
    std::fs::create_dir_all(&repo_dir).unwrap();
    std::fs::create_dir_all(&storage_dir).unwrap();
    std::fs::write(repo_dir.join("a.js"), "export function a() { return 1; }\n").unwrap();

    nestweaver_cmd()
        .args(["index", "--repo"])
        .arg(&repo_dir)
        .arg("--db")
        .arg(&db_path)
        .assert()
        .success();
    nestweaver_cmd()
        .args(["snapshot", "build", "--db"])
        .arg(&db_path)
        .arg("--output")
        .arg(&snap_dir)
        .assert()
        .success();

    nestweaver_cmd()
        .args([
            "snapshot",
            "push",
            "--snapshot-dir",
            &snap_dir.display().to_string(),
            "--backend",
            "local",
            "--backend-path",
            &storage_dir.display().to_string(),
        ])
        .assert()
        .success()
        .stdout(contains("Snapshot pushed"));

    let versioned = storage_dir.join(format!("v{}", env!("CARGO_PKG_VERSION")));
    assert!(
        versioned.exists(),
        "expected versioned snapshot directory {} in storage",
        versioned.display()
    );
}

/// A snapshot written before the storage-engine cutover (here a minimal
/// format-0 one) is refused by `push`, and the refusal names the rebuild.
#[test]
fn cli_snapshot_push_refuses_a_pre_cutover_snapshot() {
    let dir = tempfile::tempdir().unwrap();
    let snap_dir = dir.path().join("snapshot");
    let storage_dir = dir.path().join("storage");
    std::fs::create_dir_all(&snap_dir).unwrap();
    std::fs::create_dir_all(&storage_dir).unwrap();

    let graph_bytes = b"fake-graph-data";
    let manifest_bytes = b"{\"repos\":[]}";
    let stamp_bytes = br#"{
        "instance_id": "push-test",
        "engine_version": "0.1.0",
        "min_compatible_engine": "0.1.0",
        "schema_hash_core": "c",
        "schema_hash_extensions": "e",
        "schema_hash_effective": "eff",
        "embedding_model_id": "model",
        "embedding_dimension": 0,
        "built_at": "2026-06-01T00:00:00Z",
        "repos": []
    }"#;
    std::fs::write(snap_dir.join("graph.lbug"), graph_bytes).unwrap();
    std::fs::write(snap_dir.join("manifest.json"), manifest_bytes).unwrap();
    std::fs::write(snap_dir.join("stamp.json"), stamp_bytes).unwrap();
    let checksums = [
        ("graph.lbug", graph_bytes.as_slice()),
        ("manifest.json", manifest_bytes.as_slice()),
        ("stamp.json", stamp_bytes.as_slice()),
    ]
    .iter()
    .map(|(name, data)| format!("{}  {name}", blake3::hash(data).to_hex()))
    .collect::<Vec<_>>()
    .join("\n")
        + "\n";
    std::fs::write(snap_dir.join("checksum.blake3"), &checksums).unwrap();

    nestweaver_cmd()
        .args([
            "snapshot",
            "push",
            "--snapshot-dir",
            &snap_dir.display().to_string(),
            "--backend",
            "local",
            "--backend-path",
            &storage_dir.display().to_string(),
        ])
        .assert()
        .failure()
        .stderr(contains("LadybugDB 0.21"))
        .stderr(contains("nestweaver publication rebuild"));
    assert!(!storage_dir.join("v0.1.0").exists());
}

#[test]
fn cli_service_summary_not_found() {
    let dir = tempfile::tempdir().unwrap();
    let repo_dir = dir.path().join("repo");
    let db_path = dir.path().join("test.lbug");
    std::fs::create_dir_all(&repo_dir).unwrap();

    nestweaver_cmd()
        .args([
            "index",
            "--repo",
            &repo_dir.display().to_string(),
            "--db",
            &db_path.display().to_string(),
        ])
        .assert()
        .success();

    nestweaver_cmd()
        .args([
            "service-summary",
            "nonexistent-service",
            "--db",
            &db_path.display().to_string(),
        ])
        .assert()
        .code(2);
}

#[test]
fn cli_cross_repo_refs_symbol_not_found() {
    let dir = tempfile::tempdir().unwrap();
    let repo_dir = dir.path().join("repo");
    let db_path = dir.path().join("test.lbug");
    std::fs::create_dir_all(&repo_dir).unwrap();

    nestweaver_cmd()
        .args([
            "index",
            "--repo",
            &repo_dir.display().to_string(),
            "--db",
            &db_path.display().to_string(),
        ])
        .assert()
        .success();

    nestweaver_cmd()
        .args([
            "cross-repo-refs",
            "nosuchsymbol",
            "--db",
            &db_path.display().to_string(),
        ])
        .assert()
        .code(2);
}

#[test]
fn cli_cross_repo_refs_empty_for_known_symbol() {
    let dir = tempfile::tempdir().unwrap();
    let repo_dir = dir.path().join("repo");
    let db_path = dir.path().join("test.lbug");
    std::fs::create_dir_all(&repo_dir).unwrap();
    std::fs::write(
        repo_dir.join("app.js"),
        "function myFunc(x) { return x + 1; }",
    )
    .unwrap();

    nestweaver_cmd()
        .args([
            "index",
            "--repo",
            &repo_dir.display().to_string(),
            "--db",
            &db_path.display().to_string(),
        ])
        .assert()
        .success();

    // myFunc is indexed but has no cross-repo links → success + "No cross-repo references"
    nestweaver_cmd()
        .args([
            "cross-repo-refs",
            "myFunc",
            "--db",
            &db_path.display().to_string(),
        ])
        .assert()
        .success()
        .stdout(contains("No cross-repo references"));
}

#[test]
fn cli_capability_aliases_execute_mcp_equivalent_contracts() {
    let dir = tempfile::tempdir().unwrap();
    let repo_dir = dir.path().join("repo");
    let vault_dir = dir.path().join("vault");
    let db_path = dir.path().join("test.lbug");
    std::fs::create_dir_all(&repo_dir).unwrap();
    std::fs::create_dir_all(&vault_dir).unwrap();
    std::fs::write(
        repo_dir.join("app.js"),
        "export function capabilityProbe(x) { return x + 1; }",
    )
    .unwrap();
    std::fs::write(vault_dir.join("Source.md"), "Links to [[Target]].").unwrap();
    std::fs::write(vault_dir.join("Target.md"), "# Target\n").unwrap();

    nestweaver_cmd()
        .args(["index", "--repo"])
        .arg(&repo_dir)
        .arg("--db")
        .arg(&db_path)
        .assert()
        .success();
    nestweaver_cmd()
        .args(["brain", "add"])
        .arg(&vault_dir)
        .arg("--db")
        .arg(&db_path)
        .assert()
        .success();

    let detect = nestweaver_cmd()
        .args(["detect-changes", "--files", "app.js", "--json", "--db"])
        .arg(&db_path)
        .output()
        .unwrap();
    assert!(
        detect.status.success(),
        "{}",
        String::from_utf8_lossy(&detect.stderr)
    );
    let detect: serde_json::Value = serde_json::from_slice(&detect.stdout).unwrap();
    assert!(detect["status"].is_string());
    assert!(detect["gate_state"].is_string());

    let contracts = nestweaver_cmd()
        .args(["cross-repo-contracts", "capabilityProbe", "--json", "--db"])
        .arg(&db_path)
        .output()
        .unwrap();
    assert!(
        contracts.status.success(),
        "{}",
        String::from_utf8_lossy(&contracts.stderr)
    );
    let contracts: serde_json::Value = serde_json::from_slice(&contracts.stdout).unwrap();
    assert_eq!(contracts["returned"], 0);
    assert_eq!(contracts["contracts_status"], "complete");
    assert!(contracts["uid"].as_str().unwrap().starts_with("sym:"));

    let backlinks = nestweaver_cmd()
        .args(["backlinks", "Target", "--json", "--db"])
        .arg(&db_path)
        .output()
        .unwrap();
    assert!(
        backlinks.status.success(),
        "{}",
        String::from_utf8_lossy(&backlinks.stderr)
    );
    let backlinks: serde_json::Value = serde_json::from_slice(&backlinks.stdout).unwrap();
    assert_eq!(backlinks["count"], 1);
    assert_eq!(backlinks["backlinks"][0]["source_note_title"], "Source");
}

/// nw-544: `detect-changes` and `blast-radius` must return the same risk and
/// gate for the same changed files — the item's fixture is an unindexed
/// `Makefile` plus `src/a.js`, whose function has five root callers (five
/// processes, which the old process-count bucketing read as `high`). Run
/// through the real CLI so the MCP tool wiring and the direct route's db-path
/// plumbing (cluster/co-change sidecars) are covered, not just the engine.
/// Index the nw-544 fixture: an unindexed `Makefile`, `src/a.js` with five
/// callers in `src/callers.js`, and a lone `src/leaf.js`. No cluster or
/// co-change sidecar is produced, as on a fresh install.
fn nw544_fixture() -> (tempfile::TempDir, std::path::PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let repo_dir = dir.path().join("repo");
    let db_path = dir.path().join("test.lbug");
    std::fs::create_dir_all(repo_dir.join("src")).unwrap();
    std::fs::write(repo_dir.join("Makefile"), "all:\n\techo build\n").unwrap();
    std::fs::write(
        repo_dir.join("src/a.js"),
        "export function sharedTarget(x) { return x + 1; }\n",
    )
    .unwrap();
    let mut callers = String::from("import { sharedTarget } from './a.js';\n");
    for n in 0..5 {
        callers.push_str(&format!(
            "export function caller{n}() {{ return sharedTarget({n}); }}\n"
        ));
    }
    std::fs::write(repo_dir.join("src/callers.js"), callers).unwrap();
    std::fs::write(
        repo_dir.join("src/leaf.js"),
        "export function lonelyLeaf() { return 42; }\n",
    )
    .unwrap();

    nestweaver_cmd()
        .args(["index", "--repo"])
        .arg(&repo_dir)
        .arg("--db")
        .arg(&db_path)
        .assert()
        .success();
    (dir, db_path)
}

#[test]
fn detect_changes_and_blast_radius_agree_on_risk_and_gate() {
    let (_dir, db_path) = nw544_fixture();

    let run = |command: &str, files: &[&str]| -> serde_json::Value {
        let mut cmd = nestweaver_cmd();
        cmd.arg(command);
        for file in files {
            cmd.args(["--files", file]);
        }
        let output = cmd.args(["--json", "--db"]).arg(&db_path).output().unwrap();
        assert!(
            output.status.success(),
            "{command} {files:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        serde_json::from_slice(&output.stdout).unwrap()
    };

    let cases: [&[&str]; 4] = [
        &["Makefile", "src/a.js"],
        &["src/a.js"],
        &["Makefile"],
        &["src/leaf.js"],
    ];
    for files in cases {
        let detect = run("detect-changes", files);
        let blast = run("blast-radius", files);
        assert_eq!(
            detect["risk"], blast["risk"],
            "{files:?}: risk differs\ndetect: {detect}\nblast: {blast}"
        );
        assert_eq!(
            detect["gate_state"], blast["gate_state"],
            "{files:?}: gate differs\ndetect: {detect}\nblast: {blast}"
        );
        // nw-698: the counts name their populations. Dependents equal
        // blast-radius's `affected_symbol_count`; the changed count equals its
        // `changed_symbol_count`.
        assert_eq!(
            detect["dependent_symbol_count"], blast["affected_symbol_count"],
            "{files:?}: dependent count differs\ndetect: {detect}\nblast: {blast}"
        );
        assert_eq!(
            detect["changed_symbol_count"], blast["changed_symbol_count"],
            "{files:?}: changed count differs\ndetect: {detect}\nblast: {blast}"
        );
        let expected_relation = if blast["status"] == "complete" {
            "eq"
        } else {
            "gte"
        };
        assert_eq!(
            detect["dependent_symbol_count_relation"], expected_relation,
            "{files:?}: relation differs\ndetect: {detect}\nblast: {blast}"
        );
        if files.contains(&"Makefile") {
            assert_ne!(detect["gate_state"], "ok", "{files:?}: {detect}");
            assert_ne!(detect["risk"], "low", "{files:?}: {detect}");
        }
    }

    // COUNTERWEIGHT: a genuinely low-risk change still reads low / ok in both.
    let leaf = run("detect-changes", &["src/leaf.js"]);
    assert_eq!(leaf["risk"], "low", "{leaf}");
    assert_eq!(leaf["gate_state"], "ok", "{leaf}");
}

/// nw-544 follow-up: detect-changes now carries blast radius's Note-level
/// disclosures (`clusters-not-computed`, `cochange-unavailable`), and its
/// text output printed EVERY notification as "Warning:", so a fresh install
/// got two false warnings on every ordinary run. Notes render at their real
/// level through the shared blast-radius renderer and are folded into a
/// count unless `--verbose`; JSON keeps them all.
#[test]
fn detect_changes_text_prints_notifications_at_their_real_level() {
    let (_dir, db_path) = nw544_fixture();
    let text = |files: &[&str], verbose: bool| -> String {
        let mut cmd = nestweaver_cmd();
        cmd.arg("detect-changes");
        for file in files {
            cmd.args(["--files", file]);
        }
        if verbose {
            cmd.arg("--verbose");
        }
        let output = cmd.arg("--db").arg(&db_path).output().unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).into_owned()
    };

    let json = {
        let output = nestweaver_cmd()
            .args(["detect-changes", "--files", "src/leaf.js", "--json", "--db"])
            .arg(&db_path)
            .output()
            .unwrap();
        serde_json::from_slice::<serde_json::Value>(&output.stdout).unwrap()
    };
    assert!(
        json["notifications"]
            .as_array()
            .unwrap()
            .iter()
            .any(|n| n["descriptor"] == "clusters-not-computed" && n["level"] == "note"),
        "JSON must keep the note: {json}"
    );

    let plain = text(&["src/leaf.js"], false);
    assert!(
        !plain.to_lowercase().contains("warning"),
        "an ordinary run must not print a warning for a note: {plain}"
    );
    assert!(
        !plain.contains("no cluster data"),
        "notes are folded unless --verbose: {plain}"
    );
    assert!(
        plain.contains("--verbose"),
        "folded notes must still be disclosed as a count: {plain}"
    );
    let verbose = text(&["src/leaf.js"], true);
    assert!(
        verbose.contains("[note] no cluster data"),
        "--verbose shows the note at its real level: {verbose}"
    );

    // nw-698: the count line names changed symbols versus transitive dependents.
    let counts = text(&["src/a.js"], false);
    let a_json = {
        let output = nestweaver_cmd()
            .args(["detect-changes", "--files", "src/a.js", "--json", "--db"])
            .arg(&db_path)
            .output()
            .unwrap();
        serde_json::from_slice::<serde_json::Value>(&output.stdout).unwrap()
    };
    let expected_dependents = if a_json["dependent_symbol_count_relation"] == "gte" {
        "; at least 5 transitive dependents"
    } else {
        "; 5 transitive dependents"
    };
    assert!(
        counts.contains("Changed: 1 symbols, ") && counts.contains(expected_dependents),
        "{counts}"
    );
    assert!(!counts.contains("blast radius"), "{counts}");

    // COUNTERWEIGHT: a genuine Warning still prints, as a warning.
    let makefile = text(&["Makefile"], false);
    assert!(
        makefile.contains("[warning] Makefile is an execution/build/configuration dependency"),
        "{makefile}"
    );
}

/// nw-608: registering an existing vault name at a NEW root (a copied DB
/// watched from a new checkout) forked it into two same-named vaults. `brain
/// add` and `brain watch` both refuse, naming the existing root; the graph
/// keeps one vault. Counterweight: re-adding the same root still refreshes.
#[test]
fn a_vault_name_already_held_by_another_root_is_refused_by_add_and_watch() {
    let dir = tempfile::tempdir().unwrap();
    let original = dir.path().join("scratch").join("vault");
    let copy = dir.path().join("scratch-watch").join("vault");
    for (root, body) in [(&original, "original"), (&copy, "copy")] {
        std::fs::create_dir_all(root).unwrap();
        std::fs::write(root.join("Orphan.md"), format!("# Orphan\n\n{body}\n")).unwrap();
    }
    let db_path = dir.path().join("brain.lbug");
    nestweaver_cmd()
        .args(["brain", "add"])
        .arg(&original)
        .args(["--name", "r4-vault", "--db"])
        .arg(&db_path)
        .assert()
        .success();

    for verb in ["add", "watch"] {
        let output = nestweaver_cmd()
            .args(["brain", verb])
            .arg(&copy)
            .args(["--name", "r4-vault", "--db"])
            .arg(&db_path)
            .timeout(std::time::Duration::from_secs(120))
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(!output.status.success(), "brain {verb}: {stderr}");
        assert!(
            stderr.contains("a vault named 'r4-vault' is already indexed at")
                && stderr.contains("brain remove"),
            "brain {verb}: {stderr}"
        );
    }

    // Counterweight: the same root under the same name still refreshes.
    nestweaver_cmd()
        .args(["brain", "add"])
        .arg(&original)
        .args(["--name", "r4-vault", "--db"])
        .arg(&db_path)
        .assert()
        .success();
    let list = nestweaver_cmd()
        .args(["brain", "list", "--json", "--db"])
        .arg(&db_path)
        .output()
        .unwrap();
    assert!(list.status.success());
    let stdout = String::from_utf8_lossy(&list.stdout);
    assert_eq!(stdout.matches("r4-vault").count(), 1, "{stdout}");
}

/// The same guard on the RENAME route: a vault already in the graph used to
/// skip the check entirely, so `brain add b --name other` followed by
/// `brain add b --name notes` (or `brain refresh b --name NOTES`) left two
/// vaults named `notes`. Refused like a new root, with the same message and
/// exit 1. Counterweight: renaming to a free name still works.
#[test]
fn renaming_a_registered_vault_to_a_name_another_root_holds_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let first = dir.path().join("a").join("notes");
    let second = dir.path().join("b").join("notes");
    for root in [&first, &second] {
        std::fs::create_dir_all(root).unwrap();
        std::fs::write(root.join("Orphan.md"), "# Orphan\n\nbody\n").unwrap();
    }
    let db_path = dir.path().join("brain.lbug");
    let brain = |args: &[&str]| {
        nestweaver_cmd()
            .arg("brain")
            .args(args)
            .arg("--db")
            .arg(&db_path)
            .timeout(std::time::Duration::from_secs(120))
            .output()
            .unwrap()
    };
    let path = |p: &std::path::Path| p.to_string_lossy().to_string();
    assert!(brain(&["add", &path(&first)]).status.success());
    assert!(
        brain(&["add", &path(&second), "--name", "other"])
            .status
            .success()
    );

    for args in [
        vec![
            "add".to_string(),
            path(&second),
            "--name".into(),
            "notes".into(),
        ],
        vec![
            "refresh".to_string(),
            path(&second),
            "--name".into(),
            "NOTES".into(),
        ],
    ] {
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        let output = brain(&args);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(1), "{args:?}: {stderr}");
        assert!(
            stderr.contains("a vault named 'notes' is already indexed at")
                && stderr.contains("brain remove"),
            "{args:?}: {stderr}"
        );
    }
    let list = brain(&["list", "--json"]);
    let vaults: serde_json::Value = serde_json::from_slice(&list.stdout).unwrap();
    let names: Vec<String> = vaults
        .as_array()
        .or_else(|| vaults["vaults"].as_array())
        .unwrap()
        .iter()
        .map(|v| v["name"].as_str().unwrap().to_lowercase())
        .collect();
    assert_eq!(
        names.iter().filter(|n| n.as_str() == "notes").count(),
        1,
        "{names:?}"
    );

    // Counterweight: a rename to a name no other root holds succeeds.
    assert!(
        brain(&["add", &path(&second), "--name", "second-notes"])
            .status
            .success()
    );
}

/// Without `--name`, `brain refresh` and `brain watch` keep a vault's
/// registered name. They used to default it to the directory name, which for
/// `b/notes` registered as `other` collided with `a/notes` and was refused.
#[test]
fn refresh_and_watch_without_a_name_keep_the_registered_name() {
    let dir = tempfile::tempdir().unwrap();
    let first = dir.path().join("a").join("notes");
    let second = dir.path().join("b").join("notes");
    for root in [&first, &second] {
        std::fs::create_dir_all(root).unwrap();
        std::fs::write(root.join("Orphan.md"), "# Orphan\n\nbody\n").unwrap();
    }
    let db_path = dir.path().join("brain.lbug");
    let brain = |args: &[&str], timeout: u64| {
        nestweaver_cmd()
            .arg("brain")
            .args(args)
            .arg("--db")
            .arg(&db_path)
            .timeout(std::time::Duration::from_secs(timeout))
            .output()
            .unwrap()
    };
    let path = |p: &std::path::Path| p.to_string_lossy().to_string();
    assert!(brain(&["add", &path(&first)], 120).status.success());
    assert!(
        brain(&["add", &path(&second), "--name", "other"], 120)
            .status
            .success()
    );
    let names = || {
        let list = brain(&["list", "--json"], 120);
        let vaults: serde_json::Value = serde_json::from_slice(&list.stdout).unwrap();
        let mut names: Vec<String> = vaults
            .as_array()
            .or_else(|| vaults["vaults"].as_array())
            .unwrap()
            .iter()
            .map(|v| v["name"].as_str().unwrap().to_string())
            .collect();
        names.sort();
        names
    };

    let refresh = brain(&["refresh", &path(&second)], 120);
    assert_eq!(
        refresh.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&refresh.stderr)
    );
    assert_eq!(names(), vec!["notes".to_string(), "other".to_string()]);

    // `brain watch` runs until stopped: it must still be running when the
    // timeout kills it, rather than exit refused.
    let watch = brain(&["watch", &path(&second)], 8);
    let stderr = String::from_utf8_lossy(&watch.stderr);
    assert!(
        watch.status.code().is_none_or(|code| code == 0),
        "watch must not be refused: {:?} {stderr}",
        watch.status
    );
    assert!(!stderr.contains("already indexed"), "{stderr}");
    assert_eq!(names(), vec!["notes".to_string(), "other".to_string()]);
}

fn index_vault_notes(vault_dir: &std::path::Path, db_path: &std::path::Path) {
    nestweaver_cmd()
        .args(["brain", "add"])
        .arg(vault_dir)
        .arg("--db")
        .arg(db_path)
        .assert()
        .success();
}

fn backlinks_json(
    db_path: &std::path::Path,
    extra: &[&str],
) -> (std::process::Output, serde_json::Value) {
    let mut cmd = nestweaver_cmd();
    cmd.args(["backlinks", "A", "--json", "--db"]).arg(db_path);
    cmd.args(extra);
    let output = cmd.output().unwrap();
    assert!(
        output.status.success(),
        "backlinks failed:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let payload: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    (output, payload)
}

/// Long.md with 2000 `[[A]]` occurrences used to dump every wikilink edge
/// (~655KB). Default `--limit` is 20; `--limit 1000` still truncates.
#[test]
fn backlinks_long_note_is_truncated_at_default_limit() {
    let dir = tempfile::tempdir().unwrap();
    let vault_dir = dir.path().join("vault");
    let db_path = dir.path().join("test.lbug");
    std::fs::create_dir_all(&vault_dir).unwrap();
    std::fs::write(vault_dir.join("A.md"), "# A\n").unwrap();
    let links = ["[[A]]"; 2000].join(" ");
    std::fs::write(vault_dir.join("Long.md"), format!("# Long\n\n{links}\n")).unwrap();
    index_vault_notes(&vault_dir, &db_path);

    let (output, payload) = backlinks_json(&db_path, &[]);
    let rows = payload["backlinks"]
        .as_array()
        .unwrap_or_else(|| panic!("envelope must carry `backlinks`: {payload}"));
    assert_eq!(rows.len(), 20, "default cap is 20: {payload}");
    assert_eq!(payload["count"], 20, "{payload}");
    assert_eq!(payload["limit"], 20, "{payload}");
    assert_eq!(payload["truncated"], true, "{payload}");
    let total = payload["total"]
        .as_u64()
        .unwrap_or_else(|| panic!("envelope must carry `total`: {payload}"));
    assert!(
        total >= 2000,
        "expected occurrence-level backlinks (>=2000 rows for 2000 [[A]] in Long.md); \
         got total={total}. If the indexer stores one row per source note, this \
         fixture cannot prove truncation: {payload}"
    );
    assert!(
        output.stdout.len() < 50_000,
        "default backlinks dump was {} bytes (unbounded occurrence dump)",
        output.stdout.len()
    );

    let (_output, limited) = backlinks_json(&db_path, &["--limit", "5"]);
    assert_eq!(limited["count"], 5, "{limited}");
    assert_eq!(
        limited["backlinks"].as_array().map(|rows| rows.len()),
        Some(5),
        "{limited}"
    );
    assert_eq!(limited["limit"], 5, "{limited}");
    assert_eq!(limited["truncated"], true, "{limited}");
    assert!(
        limited["total"].as_u64().unwrap_or(0) > 5,
        "total must exceed the page: {limited}"
    );

    let (_output, hard_max) = backlinks_json(&db_path, &["--limit", "1000"]);
    assert_eq!(hard_max["count"], 1000, "{hard_max}");
    assert_eq!(
        hard_max["backlinks"].as_array().map(|rows| rows.len()),
        Some(1000),
        "{hard_max}"
    );
    assert_eq!(hard_max["limit"], 1000, "{hard_max}");
    assert_eq!(hard_max["truncated"], true, "{hard_max}");
    assert!(
        hard_max["total"].as_u64().unwrap_or(0) >= 2000,
        "hard max must not dump all 2000: {hard_max}"
    );
}

#[test]
fn backlinks_omitted_limit_on_small_vault_is_not_truncated() {
    let dir = tempfile::tempdir().unwrap();
    let vault_dir = dir.path().join("vault");
    let db_path = dir.path().join("test.lbug");
    std::fs::create_dir_all(&vault_dir).unwrap();
    std::fs::write(vault_dir.join("A.md"), "# A\n").unwrap();
    std::fs::write(vault_dir.join("Source.md"), "Links to [[A]].\n").unwrap();
    index_vault_notes(&vault_dir, &db_path);

    let (_output, payload) = backlinks_json(&db_path, &[]);
    assert_eq!(payload["count"], 1, "{payload}");
    assert_eq!(
        payload["backlinks"].as_array().map(|rows| rows.len()),
        Some(1),
        "{payload}"
    );
    assert_eq!(payload["truncated"], false, "{payload}");
    assert_eq!(payload["total"], 1, "{payload}");
    assert_eq!(payload["limit"], 20, "{payload}");
}

#[test]
fn backlinks_truncated_human_output_names_the_limit() {
    let dir = tempfile::tempdir().unwrap();
    let vault_dir = dir.path().join("vault");
    let db_path = dir.path().join("test.lbug");
    std::fs::create_dir_all(&vault_dir).unwrap();
    std::fs::write(vault_dir.join("A.md"), "# A\n").unwrap();
    let links = ["[[A]]"; 30].join(" ");
    std::fs::write(vault_dir.join("Long.md"), format!("# Long\n\n{links}\n")).unwrap();
    index_vault_notes(&vault_dir, &db_path);

    nestweaver_cmd()
        .args(["backlinks", "A", "--limit", "5", "--db"])
        .arg(&db_path)
        .assert()
        .success()
        .stdout(contains("showing first 5 of"))
        .stdout(contains("pass --limit"));
}

#[test]
fn backlinks_limit_rejects_zero_and_over_max() {
    nestweaver_cmd()
        .args(["backlinks", "A", "--limit", "0"])
        .assert()
        .code(64)
        .stderr(contains("0 is not in 1..=1000"));

    nestweaver_cmd()
        .args(["backlinks", "A", "--limit", "1001"])
        .assert()
        .code(64)
        .stderr(contains("1001 is not in 1..=1000"));
}

#[test]
fn backlinks_help_documents_the_limit_bound() {
    nestweaver_cmd()
        .args(["backlinks", "--help"])
        .assert()
        .success()
        .stdout(contains("--limit"))
        .stdout(contains("1-1000"));
}

#[test]
fn duplicate_note_titles_exit_ambiguous_and_paths_pin() {
    let dir = tempfile::tempdir().unwrap();
    let vault_dir = dir.path().join("vault");
    let db_path = dir.path().join("test.lbug");
    std::fs::create_dir_all(vault_dir.join("folder1")).unwrap();
    std::fs::create_dir_all(vault_dir.join("folder2")).unwrap();
    std::fs::write(vault_dir.join("folder1").join("Same.md"), "# Same\n\none\n").unwrap();
    std::fs::write(vault_dir.join("folder2").join("Same.md"), "# Same\n\ntwo\n").unwrap();
    std::fs::write(vault_dir.join("Unique.md"), "# Unique\n").unwrap();
    index_vault_notes(&vault_dir, &db_path);

    let same = nestweaver_cmd()
        .args(["note", "get", "Same", "--json", "--db"])
        .arg(&db_path)
        .output()
        .unwrap();
    assert_eq!(
        same.status.code(),
        Some(3),
        "duplicate titles must exit 3\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&same.stdout),
        String::from_utf8_lossy(&same.stderr)
    );
    let payload: serde_json::Value = serde_json::from_slice(&same.stdout).unwrap();
    assert_eq!(payload["status"], "ambiguous", "{payload}");
    assert!(
        payload["candidate_uids"]
            .as_array()
            .is_some_and(|uids| uids.len() == 2),
        "{payload}"
    );

    let unique = nestweaver_cmd()
        .args(["note", "get", "Unique", "--json", "--db"])
        .arg(&db_path)
        .output()
        .unwrap();
    assert!(
        unique.status.success(),
        "unique titles must still resolve\n{}",
        String::from_utf8_lossy(&unique.stderr)
    );
    let unique_payload: serde_json::Value = serde_json::from_slice(&unique.stdout).unwrap();
    assert_eq!(unique_payload["title"], "Unique", "{unique_payload}");

    let pinned = nestweaver_cmd()
        .args(["note", "get", "folder1/Same.md", "--json", "--db"])
        .arg(&db_path)
        .output()
        .unwrap();
    assert!(
        pinned.status.success(),
        "a vault-relative path must pin one note\n{}",
        String::from_utf8_lossy(&pinned.stderr)
    );
    let pinned_payload: serde_json::Value = serde_json::from_slice(&pinned.stdout).unwrap();
    assert_eq!(pinned_payload["title"], "Same", "{pinned_payload}");
    assert!(
        pinned_payload["path"]
            .as_str()
            .is_some_and(|p| p.contains("folder1")),
        "{pinned_payload}"
    );

    let backlinks = nestweaver_cmd()
        .args(["backlinks", "Same", "--json", "--db"])
        .arg(&db_path)
        .output()
        .unwrap();
    assert_eq!(
        backlinks.status.code(),
        Some(3),
        "duplicate titles must exit 3 for backlinks\n{}",
        String::from_utf8_lossy(&backlinks.stderr)
    );

    let context = nestweaver_cmd()
        .args(["brain", "context", "Same", "--json", "--db"])
        .arg(&db_path)
        .output()
        .unwrap();
    assert_eq!(
        context.status.code(),
        Some(3),
        "duplicate titles must exit 3 for brain context\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&context.stdout),
        String::from_utf8_lossy(&context.stderr)
    );
    let context_payload: serde_json::Value = serde_json::from_slice(&context.stdout).unwrap();
    let context_uids = context_payload["candidate_uids"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    assert_eq!(context_uids.len(), 2, "{context_payload}");
    assert!(
        context_uids.iter().all(|uid| uid
            .as_str()
            .is_some_and(|s| s.starts_with("note:") && !s.starts_with("Ambiguous:"))),
        "{context_payload}"
    );
}

#[test]
fn e2e_index_and_query_js_repo() {
    let dir = tempfile::tempdir().unwrap();
    let repo_dir = dir.path().join("repo");
    let db_path = dir.path().join("test.lbug");
    std::fs::create_dir_all(repo_dir.join("src")).unwrap();

    // Multi-file JS repo
    std::fs::write(
        repo_dir.join("src/main.js"),
        r#"
const { greet } = require('./helper');

function main() {
    greet("world");
}

class App {
    run() { main(); }
}
    "#,
    )
    .unwrap();

    std::fs::write(
        repo_dir.join("src/helper.js"),
        r#"
function greet(name) {
    return formatGreeting(name);
}

function formatGreeting(name) {
    return "Hello, " + name + "!";
}

module.exports = { greet };
    "#,
    )
    .unwrap();

    // Index
    nestweaver_cmd()
        .args([
            "index",
            "--repo",
            &repo_dir.display().to_string(),
            "--db",
            &db_path.display().to_string(),
        ])
        .assert()
        .success();

    // Search finds symbols
    nestweaver_cmd()
        .args([
            "search",
            "greet",
            "--json",
            "--db",
            &db_path.display().to_string(),
        ])
        .assert()
        .success()
        .stdout(contains("greet"));

    // Symbol lookup works
    nestweaver_cmd()
        .args([
            "symbol",
            "App",
            "--json",
            "--db",
            &db_path.display().to_string(),
        ])
        .assert()
        .success()
        .stdout(contains("App"));

    // Symbol not found gives exit code 2
    nestweaver_cmd()
        .args([
            "symbol",
            "nonexistent_xyz",
            "--db",
            &db_path.display().to_string(),
        ])
        .assert()
        .code(2);

    // Impact analysis works
    nestweaver_cmd()
        .args([
            "impact",
            "greet",
            "--json",
            "--db",
            &db_path.display().to_string(),
        ])
        .assert()
        .success();

    // Repo-map works
    nestweaver_cmd()
        .args(["repo-map", "--json", "--db", &db_path.display().to_string()])
        .assert()
        .success();

    // List-repos works
    nestweaver_cmd()
        .args([
            "list-repos",
            "--json",
            "--db",
            &db_path.display().to_string(),
        ])
        .assert()
        .success()
        .stdout(contains("repo"));
}

// ── context command tests ─────────────────────────────────────────────────────

/// Helper: index a small JS repo with two files and a call relationship.
fn setup_context_db(dir: &tempfile::TempDir) -> std::path::PathBuf {
    let repo_dir = dir.path().join("repo");
    let db_path = dir.path().join("test.lbug");
    std::fs::create_dir_all(&repo_dir).unwrap();
    std::fs::write(
        repo_dir.join("main.js"),
        "function greet(name) { return hello(name); }\nfunction hello(name) { return name; }",
    )
    .unwrap();
    std::fs::write(
        repo_dir.join("utils.js"),
        "function formatDate(date) { return date; }",
    )
    .unwrap();

    nestweaver_cmd()
        .args([
            "index",
            "--repo",
            &repo_dir.display().to_string(),
            "--db",
            &db_path.display().to_string(),
        ])
        .assert()
        .success();

    db_path
}

#[test]
fn cli_context_basic() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = setup_context_db(&dir);

    let output = nestweaver_cmd()
        .args(["context", "greet", "--db", &db_path.display().to_string()])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();

    let stdout = String::from_utf8_lossy(&output);
    assert!(
        stdout.contains("greet"),
        "output should mention seed 'greet'; got:\n{stdout}"
    );
    assert!(
        stdout.contains("Seeds"),
        "output should have a Seeds section; got:\n{stdout}"
    );
}

#[test]
fn cli_context_not_found() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = setup_context_db(&dir);

    nestweaver_cmd()
        .args([
            "context",
            "zzz_no_such_symbol_xyz",
            "--db",
            &db_path.display().to_string(),
        ])
        .assert()
        .code(2);
}

#[test]
fn cli_context_json() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = setup_context_db(&dir);

    let output = nestweaver_cmd()
        .args([
            "context",
            "greet",
            "--json",
            "--db",
            &db_path.display().to_string(),
        ])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();

    let parsed: serde_json::Value =
        serde_json::from_slice(&output).expect("output should be valid JSON");

    assert!(
        parsed.get("seeds").is_some(),
        "JSON should have 'seeds' field"
    );
    assert!(
        parsed.get("connected").is_some(),
        "JSON should have 'connected' field"
    );
    assert!(
        parsed.get("cross_repo_links").is_some(),
        "JSON should have 'cross_repo_links' field"
    );
}

#[test]
fn cli_impact_on_empty_db_exits_not_found() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("empty.lbug");
    let repo_dir = dir.path().join("repo");
    std::fs::create_dir_all(&repo_dir).unwrap();

    // Create an empty DB
    nestweaver_cmd()
        .args([
            "index",
            "--repo",
            &repo_dir.display().to_string(),
            "--db",
            &db_path.display().to_string(),
        ])
        .assert()
        .success();

    nestweaver_cmd()
        .args([
            "impact",
            "noSuchSymbol",
            "--db",
            &db_path.display().to_string(),
        ])
        .assert()
        .code(2);
}

#[test]
fn cli_impact_json_is_one_envelope_for_every_outcome() {
    // nw-086 required a bare node ARRAY on success and an error OBJECT on
    // not-found. nw-111 REPLACES that contract: the shape used to change with the
    // outcome, and the ambiguous case returned a bare CANDIDATE array that was
    // structurally indistinguishable from a result set — a mistyped name looked
    // like a successful impact query, with only the exit code to tell them apart.
    //
    // Every outcome now returns one envelope discriminated by `status`. What
    // nw-086 actually cared about — that a --json consumer can always parse the
    // output — is preserved and strengthened.
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("t.lbug");
    let repo_dir = dir.path().join("repo");
    std::fs::create_dir_all(&repo_dir).unwrap();
    std::fs::write(
        repo_dir.join("m.js"),
        "function a(){ return b(); }\nfunction b(){ return 1; }\n",
    )
    .unwrap();
    nestweaver_cmd()
        .args([
            "index",
            "--repo",
            &repo_dir.display().to_string(),
            "--db",
            &db_path.display().to_string(),
        ])
        .assert()
        .success();

    // Found → envelope with status "ok" (a calls b, so impact(b) is non-empty).
    let out = nestweaver_cmd()
        .args([
            "impact",
            "b",
            "--db",
            &db_path.display().to_string(),
            "--json",
        ])
        .output()
        .unwrap();
    let v: serde_json::Value =
        serde_json::from_slice(&out.stdout).expect("impact --json (found) must be valid JSON");
    assert_eq!(
        v.get("status").and_then(|s| s.as_str()),
        Some("ok"),
        "impact --json (found) must be a status:ok envelope, got: {v}"
    );
    assert!(
        v.get("nodes").is_some_and(|n| n.is_array()),
        "the envelope must carry a nodes array, got: {v}"
    );

    // Not-found → JSON object with an `error` field, exit 2.
    let out = nestweaver_cmd()
        .args([
            "impact",
            "zzz_no_symbol",
            "--db",
            &db_path.display().to_string(),
            "--json",
        ])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2), "not-found exits 2");
    let v: serde_json::Value =
        serde_json::from_slice(&out.stdout).expect("impact --json (not-found) must be valid JSON");
    assert!(
        v.get("error").is_some(),
        "not-found --json must carry an error field, got: {v}"
    );
    assert_eq!(
        v.get("status").and_then(|s| s.as_str()),
        Some("not_found"),
        "not-found must be discriminated by status, got: {v}"
    );
    // Canonical route parity keeps the same keys for empty and populated
    // results. Status and exit code distinguish not-found from an empty hit.
    assert_eq!(v["nodes"], serde_json::json!([]));
    assert_eq!(v["impact_nodes"], v["nodes"]);
    assert!(v["target"].is_null());
    assert_eq!(v["returned"], 0);
}

#[test]
fn cli_read_on_missing_db_daemon_path_does_not_create_it() {
    // nw-087: a query against a NONEXISTENT db (parent dir exists) on the DAEMON
    // path must fail loudly — not autostart a daemon that materializes an empty
    // store, which would read as a false-green "0 results / complete" success.
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("typo_never_created.lbug");
    // Raw command WITHOUT the allow-hatch and WITHOUT any CI marker → routes
    // through the daemon path (the one that used to create the store).
    let mut cmd = Command::cargo_bin("nestweaver").unwrap();
    cmd.env_remove("NESTWEAVER_ALLOW_NO_DAEMON")
        .env_remove("NESTWEAVER_NO_DAEMON")
        .env_remove("CI")
        .env_remove("GITHUB_ACTIONS")
        .args([
            "impact",
            "anySymbol",
            "--db",
            &db_path.display().to_string(),
        ]);
    cmd.assert().failure();
    assert!(
        !db_path.exists(),
        "a read against a missing db must not create it (nw-087)"
    );
}

#[test]
fn cli_incremental_index_picks_up_new_symbol() {
    let dir = tempfile::tempdir().unwrap();
    let repo_dir = dir.path().join("repo");
    let db_path = dir.path().join("test.lbug");
    std::fs::create_dir_all(&repo_dir).unwrap();

    // Initialise a git repo in the temp directory.
    let git = |args: &[&str]| {
        let status = StdCommand::new("git")
            .args(args)
            .current_dir(&repo_dir)
            .status()
            .expect("git command failed to spawn");
        assert!(status.success(), "git {:?} failed with {:?}", args, status);
    };

    git(&["init"]);
    git(&["config", "user.email", "test@test.com"]);
    git(&["config", "user.name", "Test"]);

    // First commit: a.js with `hello`.
    std::fs::write(repo_dir.join("a.js"), "function hello() {}").unwrap();
    git(&["add", "a.js"]);
    git(&["commit", "-m", "initial"]);

    // First index run — no prior DB, so this is a full index.
    nestweaver_cmd()
        .args([
            "index",
            "--repo",
            &repo_dir.display().to_string(),
            "--db",
            &db_path.display().to_string(),
        ])
        .assert()
        .success();

    // Second commit: add b.js with `world`.
    std::fs::write(repo_dir.join("b.js"), "function world() {}").unwrap();
    git(&["add", "b.js"]);
    git(&["commit", "-m", "add world"]);

    // Second index run — should be incremental.
    let output = nestweaver_cmd()
        .args([
            "index",
            "--repo",
            &repo_dir.display().to_string(),
            "--db",
            &db_path.display().to_string(),
        ])
        .assert()
        .success()
        .get_output()
        .stderr
        .clone();

    let stderr = String::from_utf8_lossy(&output);
    assert!(
        stderr.contains("added") || stderr.contains("Incremental"),
        "expected incremental stats in stderr; got:\n{stderr}"
    );

    // The new symbol `world` should now be searchable.
    nestweaver_cmd()
        .args(["search", "world", "--db", &db_path.display().to_string()])
        .assert()
        .success()
        .stdout(contains("world"));
}

#[test]
fn setup_does_not_overwrite_existing_skill_file() {
    let dir = tempfile::tempdir().unwrap();
    let skill_dir = dir.path().join(".claude/skills/nestweaver");
    std::fs::create_dir_all(&skill_dir).unwrap();
    let skill_path = skill_dir.join("SKILL.md");
    std::fs::write(&skill_path, "# My custom skill content\n").unwrap();

    let db_path = dir.path().join("test.lbug");
    std::fs::write(&db_path, "").unwrap();

    let output = std::process::Command::new(env!("CARGO_BIN_EXE_nestweaver"))
        .args(["setup", "--db", db_path.to_str().unwrap(), "--all"])
        .current_dir(dir.path())
        // `--all` includes Windsurf, whose config is GLOBAL
        // (~/.codeium/windsurf/mcp_config.json): keep it inside the tempdir so
        // the test (and `--force`) never rebinds the developer's real entry.
        .env("HOME", dir.path())
        .env("NESTWEAVER_NO_DAEMON", "1")
        .env("NESTWEAVER_ALLOW_NO_DAEMON", "1")
        .output()
        .unwrap();

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("already exists"),
        "should report skill file already exists, got: {stdout}"
    );

    let content = std::fs::read_to_string(&skill_path).unwrap();
    assert_eq!(
        content, "# My custom skill content\n",
        "existing skill file must not be overwritten"
    );
}

#[test]
fn setup_force_overwrites_existing_skill_file() {
    let dir = tempfile::tempdir().unwrap();
    let skill_dir = dir.path().join(".claude/skills/nestweaver");
    std::fs::create_dir_all(&skill_dir).unwrap();
    let skill_path = skill_dir.join("SKILL.md");
    std::fs::write(&skill_path, "# My custom skill content\n").unwrap();

    let db_path = dir.path().join("test.lbug");
    std::fs::write(&db_path, "").unwrap();

    std::process::Command::new(env!("CARGO_BIN_EXE_nestweaver"))
        .args([
            "setup",
            "--db",
            db_path.to_str().unwrap(),
            "--all",
            "--force",
        ])
        .current_dir(dir.path())
        // `--all` includes Windsurf, whose config is GLOBAL
        // (~/.codeium/windsurf/mcp_config.json): keep it inside the tempdir so
        // the test (and `--force`) never rebinds the developer's real entry.
        .env("HOME", dir.path())
        .env("NESTWEAVER_NO_DAEMON", "1")
        .env("NESTWEAVER_ALLOW_NO_DAEMON", "1")
        .output()
        .unwrap();

    let content = std::fs::read_to_string(&skill_path).unwrap();
    assert_ne!(
        content, "# My custom skill content\n",
        "with --force, skill file should be regenerated"
    );
}

#[test]
fn setup_does_not_overwrite_existing_cursor_rule() {
    let dir = tempfile::tempdir().unwrap();
    let rule_dir = dir.path().join(".cursor/rules");
    std::fs::create_dir_all(&rule_dir).unwrap();
    let rule_path = rule_dir.join("nestweaver.mdc");
    std::fs::write(&rule_path, "custom cursor rule content").unwrap();

    let db_path = dir.path().join("test.lbug");
    std::fs::write(&db_path, "").unwrap();

    std::process::Command::new(env!("CARGO_BIN_EXE_nestweaver"))
        .args(["setup", "--db", db_path.to_str().unwrap(), "--all"])
        .current_dir(dir.path())
        // `--all` includes Windsurf, whose config is GLOBAL
        // (~/.codeium/windsurf/mcp_config.json): keep it inside the tempdir so
        // the test (and `--force`) never rebinds the developer's real entry.
        .env("HOME", dir.path())
        .env("NESTWEAVER_NO_DAEMON", "1")
        .env("NESTWEAVER_ALLOW_NO_DAEMON", "1")
        .output()
        .unwrap();

    let content = std::fs::read_to_string(&rule_path).unwrap();
    assert_eq!(
        content, "custom cursor rule content",
        "cursor rule must not be overwritten"
    );
}

#[test]
fn setup_strips_deprecated_args_from_existing_config() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("test.lbug");
    std::fs::write(&db_path, "").unwrap();

    let mcp_path = dir.path().join(".mcp.json");
    std::fs::write(
        &mcp_path,
        serde_json::json!({
            "mcpServers": {
                "nestweaver": {
                    "command": "nestweaver",
                    "args": ["mcp", "--db", "test.lbug", "--allow-mcp-add-sources"]
                }
            }
        })
        .to_string(),
    )
    .unwrap();

    let output = std::process::Command::new(env!("CARGO_BIN_EXE_nestweaver"))
        .args(["setup", "--db", db_path.to_str().unwrap(), "--all"])
        .current_dir(dir.path())
        // `--all` includes Windsurf, whose config is GLOBAL
        // (~/.codeium/windsurf/mcp_config.json): keep it inside the tempdir so
        // the test (and `--force`) never rebinds the developer's real entry.
        .env("HOME", dir.path())
        .env("NESTWEAVER_NO_DAEMON", "1")
        .env("NESTWEAVER_ALLOW_NO_DAEMON", "1")
        .output()
        .unwrap();

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("stripped deprecated"),
        "should report stripping deprecated flag on stderr, got: {stderr}"
    );

    let config: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&mcp_path).unwrap()).unwrap();
    let args = config["mcpServers"]["nestweaver"]["args"]
        .as_array()
        .unwrap();
    assert!(
        !args
            .iter()
            .any(|a| a.as_str() == Some("--allow-mcp-add-sources")),
        "deprecated flag should be removed from config, got: {args:?}"
    );
}

#[test]
fn daemon_status_accepts_db_after_subcommand() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("test.lbug");
    std::fs::write(&db_path, "").unwrap();

    let output = std::process::Command::new(env!("CARGO_BIN_EXE_nestweaver"))
        .args(["daemon", "status", "--db", db_path.to_str().unwrap()])
        .env("NESTWEAVER_NO_DAEMON", "1")
        .env("NESTWEAVER_ALLOW_NO_DAEMON", "1")
        .output()
        .unwrap();

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !stderr.contains("unexpected argument"),
        "daemon status should accept --db after subcommand, got: {stderr}"
    );
}

#[test]
fn cli_snapshot_stamp_has_repos_and_does_not_invent_embedding_model() {
    let dir = tempfile::tempdir().unwrap();
    let repo_dir = dir.path().join("repo");
    let db_path = dir.path().join("test.lbug");
    let snapshot_dir = dir.path().join("snapshot-out");
    std::fs::create_dir_all(&repo_dir).unwrap();

    // Create a minimal git repo
    StdCommand::new("git")
        .args(["init"])
        .current_dir(&repo_dir)
        .output()
        .unwrap();
    StdCommand::new("git")
        .args(["config", "user.email", "test@test.com"])
        .current_dir(&repo_dir)
        .output()
        .unwrap();
    StdCommand::new("git")
        .args(["config", "user.name", "Test"])
        .current_dir(&repo_dir)
        .output()
        .unwrap();
    std::fs::write(
        repo_dir.join("main.js"),
        "function greet(name) { return name; }",
    )
    .unwrap();
    StdCommand::new("git")
        .args(["add", "."])
        .current_dir(&repo_dir)
        .output()
        .unwrap();
    StdCommand::new("git")
        .args(["commit", "-m", "init"])
        .current_dir(&repo_dir)
        .output()
        .unwrap();

    // Index
    nestweaver_cmd()
        .args([
            "index",
            "--repo",
            &repo_dir.display().to_string(),
            "--db",
            &db_path.display().to_string(),
        ])
        .assert()
        .success();

    // Write a config file with a known embedding model_id
    let config_path = dir.path().join("instance.toml");
    std::fs::write(
        &config_path,
        format!(
            r#"
instance_id = "test-instance"
repos = []

[snapshot_storage]
backend = "local"
path = "{storage}"

[workspace]
backend = "local"
path = "{workspace}"

[inference]
endpoint = "http://localhost:11434"
embedding_model = "nomic-embed-text"
summary_model = "qwen2.5-coder:7b"

[git]
credential_method = "gh"

[embedding]
model_id = "sentence-transformers/all-MiniLM-L6-v2"
"#,
            storage = dir.path().join("storage").display(),
            workspace = dir.path().join("workspace").display(),
        ),
    )
    .unwrap();
    std::fs::create_dir_all(dir.path().join("storage")).unwrap();
    std::fs::create_dir_all(dir.path().join("workspace")).unwrap();

    // Build with a config whose model must not override persisted DB truth.
    nestweaver_cmd()
        .args([
            "snapshot",
            "build",
            "--db",
            &db_path.display().to_string(),
            "--config",
            &config_path.display().to_string(),
            "--output",
            &snapshot_dir.display().to_string(),
        ])
        .assert()
        .success();

    // Parse stamp.json and verify
    let stamp_json =
        std::fs::read_to_string(snapshot_dir.join("stamp.json")).expect("stamp.json should exist");
    let stamp: serde_json::Value =
        serde_json::from_str(&stamp_json).expect("stamp.json should be valid JSON");

    // Bug 1a: repos should NOT be empty — we indexed one repo
    let repos = stamp["repos"].as_array().expect("repos should be an array");
    assert!(
        !repos.is_empty(),
        "stamp.json repos should not be empty after indexing a repo"
    );

    // The repo URL should match the repo we indexed
    let repo_url = repos[0]["url"].as_str().unwrap();
    assert!(
        repo_url.contains("repo"),
        "repo URL '{repo_url}' should reference the indexed repo"
    );

    // This DB has no vector metadata. The config is compatibility input only;
    // it must not fabricate an embedding model in the signed stamp.
    let model_id = stamp["embedding_model_id"]
        .as_str()
        .expect("embedding_model_id should be a string");
    assert_eq!(
        model_id, "",
        "a DB without embedding metadata must stamp an empty model ID"
    );
    assert_ne!(
        model_id, "sentence-transformers/all-MiniLM-L6-v2",
        "[embedding].model_id must not override persisted DB truth"
    );
    assert_ne!(
        model_id, "nomic-embed-text",
        "[inference].embedding_model must not override persisted DB truth"
    );
}

#[test]
fn cli_daemon_run_server_help() {
    nestweaver_cmd()
        .args(["daemon", "run", "--help"])
        .assert()
        .success()
        .stdout(contains("--server"))
        .stdout(contains("--bind"))
        .stdout(contains("--tls-cert"))
        .stdout(contains("--tls-key"))
        .stdout(contains("--auth-token"))
        .stdout(contains("--admin-token"))
        .stdout(contains("--port-file"))
        .stdout(predicates::str::contains("--idle-timeout").not());
}

/// nw-334's class, in help text rather than in an error text: a string the
/// user ACTS on that nobody verified against the code.
///
/// `dead-code --limit` advertised "(1-1000, default: all)". The default is
/// `configured_result_limit()` — 50 — so omitting `--limit` to get every row
/// returned 50 with `truncated: true`, a state the help said could not arise.
/// There is no "all" to reach either: the parser rejects `0`, so no value of
/// the flag disables the cap.
///
/// `impact --limit` was the mirror image. Its rationale was written as a `///`
/// doc comment, which clap promotes to `long_help`, so `--help` answered "what
/// does --limit do?" with "nw-357. The `brain_impact` schema has carried a
/// `limit`…" and never named the default or the range at all.
///
/// Both are pinned here rather than only fixed, because a help string drifts
/// from behaviour silently — nothing compiles against it.
#[test]
fn cli_limit_help_states_the_default_the_code_actually_applies() {
    // The claim that replaced "default: all" must name the real default …
    nestweaver_cmd()
        .args(["dead-code", "--help"])
        .assert()
        .success()
        .stdout(contains("default 50"))
        .stdout(contains("default: all").not())
        .stdout(contains("confidence scoring based on visibility").not())
        .stdout(contains("review candidates"));

    // … and "there is no 'all'" must be true: the cap has no off switch.
    nestweaver_cmd()
        .args(["dead-code", "--limit", "0"])
        .assert()
        .failure()
        .stderr(contains("0 is not in 1..=1000"));

    // `--help` renders long_help, so a doc-comment narrative would surface
    // here and not in `-h`. The flag must be described, not changelogged.
    let long_help = nestweaver_cmd()
        .args(["impact", "--help"])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let long_help = String::from_utf8_lossy(&long_help);
    let limit_help = long_help
        .split("--limit <LIMIT>")
        .nth(1)
        .expect("impact --help must document --limit");
    let limit_help = limit_help.split("--json").next().unwrap_or(limit_help);
    assert!(
        !limit_help.contains("nw-357"),
        "`impact --limit` help is a ticket narrative, not user-facing help: {limit_help}"
    );
    assert!(
        limit_help.contains("default 50") && limit_help.contains("1-1000"),
        "`impact --limit` help must state its default and range: {limit_help}"
    );
}

/// nw-431 / nw-217b: out-of-range symbol search limits are usage errors.
/// nw-526: plain search help describes its own limit contract.
#[test]
fn search_limit_enforces_and_documents_symbol_search_bounds() {
    nestweaver_cmd()
        .args(["search", "anything", "--limit", "0"])
        .assert()
        .code(64)
        .stderr(contains("0 is not in 1..=1000"));

    nestweaver_cmd()
        .args(["search", "anything", "--limit", "1001"])
        .assert()
        .code(64)
        .stderr(contains("1001 is not in 1..=1000"));

    nestweaver_cmd()
        .args(["search", "--help"])
        .assert()
        .success()
        .stdout(contains("Maximum symbol-name substring matches"))
        .stdout(contains("1-1000"))
        .stdout(contains("brain_search").not());
}

/// nw-430 FIX 3 (review follow-up). `--no-embed` used to be a `global = true`
/// `Cli` flag, accepted (and silently ignored) by EVERY subcommand — `search`,
/// `hubs`, `bridges`, `blast-radius`, `dead-code`, `flow-trace`, `repo-map`,
/// `stale-check`, `daemon *`, all of them. It is now a field declared LOCALLY
/// on only the five variants with something to honor it (`project-context`,
/// `investigate`, `context`, `brain context`, `publication rebuild`), so
/// every other command refuses it as an UNKNOWN ARGUMENT at clap's own parse
/// time — the structural "absent from this command" branch of nw-430's own
/// Definition of Done, rather than a runtime check per command that could
/// bitrot. Because the flag is no longer global, it must now appear AFTER
/// the subcommand (clap does not recognize a subcommand's own flags before
/// the subcommand name), which is also the position a real caller would put
/// it in. Same clap parse-error exit code (64) either way — `EXIT_USAGE`,
/// the code every clap-rejected value in this binary already uses.
#[test]
fn search_rejects_no_embed_since_it_has_no_semantic_leg() {
    nestweaver_cmd()
        .args(["search", "anything", "--no-embed"])
        .assert()
        .code(64)
        .stderr(contains("unexpected argument '--no-embed'"));
}

/// nw-430 FIX 3 sweep: a sample of the OTHER commands that used to silently
/// accept-and-ignore `--no-embed` under the old global flag (verified
/// byte-identical output with and without it in the review that filed this
/// follow-up) now refuse it the same structural way `search` does above.
/// `daemon status` stands in for the whole `daemon` subtree — `daemon start
/// --no-embed` appeared throughout this codebase's OWN daemon-startup test
/// helpers (as an unrelated, always-inert flag), which is exactly the
/// "accepted everywhere, honored nowhere" shape this fix removes.
#[test]
fn other_commands_no_longer_accept_no_embed_at_all() {
    for args in [
        ["hubs", "--no-embed"].as_slice(),
        ["bridges", "--no-embed"].as_slice(),
        ["daemon", "--no-embed"].as_slice(),
    ] {
        nestweaver_cmd()
            .args(args)
            .assert()
            .code(64)
            .stderr(contains("unexpected argument '--no-embed'"));
    }
}

/// nw-430's twin refusal, for `context` without `--feature`. `context
/// --feature <name> --config <file>` is the one shape of `context` that
/// DOES reach a semantic leg (it calls the real `brain_context` tool) and is
/// deliberately NOT covered by this refusal — see the wiring in
/// `Commands::Context`'s feature-mode arm. Unlike `search`, `--no-embed` is
/// still a real (locally-declared) field on this variant — feature-mode
/// needs it — so this stays a RUNTIME refusal, not a parse-time one; see the
/// comment on this exact `if` in `src/main.rs` for why a single clap variant
/// serving two modes cannot be split at parse time.
#[test]
fn context_seed_mode_rejects_no_embed_since_it_has_no_semantic_leg() {
    nestweaver_cmd()
        .args(["context", "anything", "--no-embed"])
        .assert()
        .code(64)
        .stderr(contains("no BM25 or semantic leg"));

    nestweaver_cmd()
        .args(["context", "anything", "--no-embed", "--json"])
        .assert()
        .code(64)
        .stdout(contains("\"error\":\"invalid argument\""))
        .stdout(contains("\"argument\":\"--no-embed\""));
}

/// nw-430. Counterpart to the two refusals above: `project-context` and
/// `investigate` DO have a genuine semantic leg (via the daemon's loaded
/// embed model — see nw-316's Part A finding that the direct/no-daemon route
/// never has one), so `--no-embed` must be ACCEPTED on them, not refused.
/// This only proves the flag is not rejected at the CLI-parsing/dispatch
/// layer; the actual semantic-disabling behaviour is proven with a real
/// embed-model fixture in `crates/nestweaver-mcp/src/tools.rs`
/// (`project_context_no_embed_disables_semantic_without_false_degradation`,
/// `investigate_no_embed_disables_semantic_ranking`), and the field crossing
/// the proto wire is pinned directly (without any model) in
/// `crates/nestweaver-federation/src/dispatch.rs` and
/// `crates/nestweaver-daemon/src/server.rs` — this
/// `NESTWEAVER_NO_DAEMON=1` harness never reaches the daemon at all, so it
/// cannot exercise that seam.
#[test]
fn project_context_and_investigate_still_accept_no_embed() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("test.lbug");
    drop(nestweaver_store::GraphStore::open_or_create(&db_path).unwrap());

    nestweaver_cmd()
        .args(["project-context", "nonexistent-project", "--no-embed"])
        .args(["--db", &db_path.display().to_string()])
        .assert()
        .code(2) // NOT_FOUND, never EXIT_USAGE (64) — the flag itself is accepted.
        .stderr(contains("not found"));

    let investigate_output = nestweaver_cmd()
        .args(["investigate", "anything", "--no-embed"])
        .args(["--db", &db_path.display().to_string()])
        .output()
        .unwrap();
    assert_ne!(
        investigate_output.status.code(),
        Some(64),
        "--no-embed must not be refused on investigate (it has a genuine semantic leg via the daemon): {}",
        String::from_utf8_lossy(&investigate_output.stderr)
    );
}

/// nw-980: a blank project name is a usage error (exit 64) rejected by clap
/// before any routing, like the other blank positional arguments.
#[test]
fn project_context_blank_name_exits_usage() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("test.lbug");
    drop(nestweaver_store::GraphStore::open_or_create(&db_path).unwrap());
    nestweaver_cmd()
        .args(["project-context", " ", "--no-embed", "--db"])
        .arg(&db_path)
        .assert()
        .code(64)
        .stderr(contains("project name"));
}

/// nw-432 / nw-217b: `blast-radius --limit` help advertised "(1-10000)" and
/// enforced exactly that range, while the MCP `blast_radius` schema caps
/// `limit` at 1000 (`RESULT_LIMIT_MAX`) -- every value in 1001-10000 parsed
/// here and then failed at exit 1 with a raw JSON-Schema keyword error the
/// moment a daemon validated it. Help and enforcement now state the same
/// number the schema does, and the refusal is a clap usage error at exit 64.
#[test]
fn blast_radius_limit_enforces_the_blast_radius_schema_bound() {
    nestweaver_cmd()
        .args(["blast-radius", "--files", "src/lib.rs", "--limit", "1001"])
        .assert()
        .code(64)
        .stderr(contains("1001 is not in 1..=1000"));

    nestweaver_cmd()
        .args(["blast-radius", "--help"])
        .assert()
        .success()
        .stdout(contains("1-1000"))
        .stdout(contains("blast_radius"))
        .stdout(contains("1-10000").not());
}

/// nw-397: `repo-map --token-budget` had no `value_parser` at all --
/// `--token-budget 0` returned an empty map at exit 0 (indistinguishable
/// from an unindexed repo) and there was no upper ceiling either. Bounded to
/// 1..=16000, the same range every other `--token-budget` flag in this
/// binary (`context`, `investigate`, `investigate-hydrate`,
/// `project-context`) already enforces.
#[test]
fn repo_map_token_budget_enforces_the_codebase_wide_range() {
    nestweaver_cmd()
        .args(["repo-map", "--token-budget", "0"])
        .assert()
        .code(64)
        .stderr(contains("0 is not in 1..=16000"));

    nestweaver_cmd()
        .args(["repo-map", "--token-budget", "16001"])
        .assert()
        .code(64)
        .stderr(contains("16001 is not in 1..=16000"));
}

/// nw-217b's third hole (2026-09-04): the bounds sweep's schema-key lookup
/// compared the CLI's kebab-case long-flag name against the JSON schema's
/// snake_case property key with exact string equality, so `--max-suggestions`
/// never matched `max_suggestions` and this flag was never probed despite
/// having no bound at all -- `--max-suggestions 0` and `--max-suggestions 51`
/// both parsed while the MCP `brain_broken_links` schema declares
/// `minimum: 1, maximum: 50`.
#[test]
fn broken_links_max_suggestions_enforces_the_brain_broken_links_schema_bound() {
    nestweaver_cmd()
        .args(["brain", "broken-links", "--max-suggestions", "0"])
        .assert()
        .code(64)
        .stderr(contains("0 is not in 1..=50"));

    nestweaver_cmd()
        .args(["brain", "broken-links", "--max-suggestions", "51"])
        .assert()
        .code(64)
        .stderr(contains("51 is not in 1..=50"));
}

/// The same hole, the same day, a different command: `--top-tags-limit`
/// never matched the MCP `brain_doc_stats` schema's `top_tags_limit`
/// property for the same kebab/snake reason, and had no bound at all
/// (schema declares `minimum: 1, maximum: 1000`).
#[test]
fn doc_stats_top_tags_limit_enforces_the_brain_doc_stats_schema_bound() {
    nestweaver_cmd()
        .args(["brain", "doc-stats", "--top-tags-limit", "0"])
        .assert()
        .code(64)
        .stderr(contains("0 is not in 1..=1000"));

    nestweaver_cmd()
        .args(["brain", "doc-stats", "--top-tags-limit", "1001"])
        .assert()
        .code(64)
        .stderr(contains("1001 is not in 1..=1000"));
}

/// `count-patterns` had no `--max-millis`, so the CLI could never get a
/// complete count past the 10 s whole-call budget, and a budget-cut result
/// exited 0. The flag now exists with the MCP `count_patterns` schema's
/// bound, and `--help` documents the exit-75 incomplete-result code.
#[test]
fn count_patterns_max_millis_enforces_the_count_patterns_schema_bound() {
    nestweaver_cmd()
        .args(["count-patterns", "x", "--max-millis", "0"])
        .assert()
        .code(64)
        .stderr(contains("0 is not in 1..=600000"));

    nestweaver_cmd()
        .args(["count-patterns", "x", "--max-millis", "600001"])
        .assert()
        .code(64)
        .stderr(contains("600001 is not in 1..=600000"));

    nestweaver_cmd()
        .args(["count-patterns", "--help"])
        .assert()
        .success()
        .stdout(contains("--max-millis").and(contains("75")));

    nestweaver_cmd()
        .arg("--help")
        .assert()
        .success()
        .stdout(contains("75  incomplete"));
}

/// nw-379: an empty query used to mean "match everything" on `search` and
/// `investigate` while `regex-search`/`count-patterns` already refused it BY
/// NAME -- the project had already decided an empty query is invalid on two
/// commands and not the other two. All four now agree at exit 64.
#[test]
fn an_empty_query_or_pattern_is_a_usage_error_on_every_swept_command() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("scratch.lbug");
    {
        let _store = nestweaver_store::GraphStore::open_or_create(&db).unwrap();
    }

    for args in [
        vec!["search", ""],
        vec!["brain", "search", ""],
        vec!["investigate", ""],
        vec!["regex-search", ""],
        vec!["count-patterns", ""],
    ] {
        nestweaver_cmd()
            .args(&args)
            .args(["--db"])
            .arg(&db)
            .assert()
            .code(64)
            .stderr(contains("empty").and(contains("not allowed")));
    }
}

/// nw-480: `brain search "" --json` must fail at the CLI exactly like
/// top-level `search ""` — clap usage error, exit 64, reason on stderr — and
/// never reach the daemon as an Internal error. Like every clap rejection it
/// writes NOTHING to stdout: the `--json` help contract (pinned by
/// `the_json_error_contract_holds_as_behaviour_not_only_as_documentation`)
/// says exit 64 carries no envelope, so this must not become the exception.
#[test]
fn brain_search_empty_query_is_a_usage_error_like_search() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("scratch.lbug");
    {
        let _store = nestweaver_store::GraphStore::open_or_create(&db).unwrap();
    }

    for args in [
        ["search", "", "--json"].as_slice(),
        ["brain", "search", "", "--json"].as_slice(),
    ] {
        let assert = nestweaver_cmd()
            .args(args)
            .arg("--db")
            .arg(&db)
            .env("NESTWEAVER_NO_DAEMON", "1")
            .env("NESTWEAVER_ALLOW_NO_DAEMON", "1")
            .assert()
            .code(64)
            .stderr(contains("empty query strings are not allowed"));
        assert!(
            assert.get_output().stdout.is_empty(),
            "{args:?}: a clap usage error writes nothing to stdout, even with --json"
        );
    }
}

/// The help text used to advertise "orphaned daemon state directories" on
/// every platform without saying WHICH root — reading as broader coverage
/// than the sweep had (it touched only the persistent state root). It must
/// name exactly the three roots it sweeps.
#[test]
fn cli_daemon_gc_help_names_exactly_the_roots_it_sweeps() {
    nestweaver_cmd()
        .args(["daemon", "gc", "--help"])
        .assert()
        .success()
        .stdout(contains(".local/state/nestweaver"))
        .stdout(contains("XDG_RUNTIME_DIR"))
        .stdout(contains("/tmp/nw-sock-<uid>"));
}

#[test]
fn cli_connect_help() {
    nestweaver_cmd()
        .args(["connect", "--help"])
        .assert()
        .success()
        .stdout(contains("--token"))
        .stdout(contains("--mode"))
        .stdout(contains("--name"));
}

/// nw-010: a repo with a configured git origin remote indexes under the
/// origin identity (`url` = remote URL, read from git config — no network)
/// with its working tree recorded in `root_path`; a prior `file://` row for
/// the same path is pruned by uid on re-index. A repo WITHOUT an origin
/// keeps its `file://` identity, also with `root_path` set.
#[test]
fn cli_index_reidentifies_repo_under_origin_remote() {
    let dir = tempfile::tempdir().unwrap();
    let repo_dir = dir.path().join("repo");
    let db_path = dir.path().join("test.lbug");
    std::fs::create_dir_all(&repo_dir).unwrap();
    for args in [
        vec!["init"],
        vec!["config", "user.email", "test@test.com"],
        vec!["config", "user.name", "Test"],
    ] {
        StdCommand::new("git")
            .args(&args)
            .current_dir(&repo_dir)
            .output()
            .unwrap();
    }
    std::fs::write(
        repo_dir.join("main.js"),
        "function greet(name) { return name; }",
    )
    .unwrap();
    for args in [vec!["add", "."], vec!["commit", "-m", "init"]] {
        StdCommand::new("git")
            .args(&args)
            .current_dir(&repo_dir)
            .output()
            .unwrap();
    }

    // The CLI canonicalizes --repo before minting the identity.
    let canonical = std::fs::canonicalize(&repo_dir).unwrap();
    let file_url = format!("file://{}", canonical.display());

    // 1. No origin remote → file:// identity, root_path recorded.
    nestweaver_cmd()
        .args([
            "index",
            "--repo",
            &repo_dir.display().to_string(),
            "--db",
            &db_path.display().to_string(),
        ])
        .assert()
        .success();

    let old_uid = nestweaver_schema::repo_uid("default", &file_url);
    {
        let store = nestweaver_store::GraphStore::open(&db_path).unwrap();
        let repos = store.list_repos(None).unwrap();
        assert_eq!(repos.len(), 1);
        assert_eq!(repos[0].uid, old_uid);
        assert_eq!(repos[0].url, file_url);
        assert_eq!(
            repos[0].root_path.as_deref(),
            Some(canonical.display().to_string().as_str()),
            "root_path must be recorded for the no-origin fixture"
        );
    }

    // 2. Configure an origin remote and re-index → origin identity wins and
    //    the old file:// row is pruned by uid.
    StdCommand::new("git")
        .args([
            "remote",
            "add",
            "origin",
            "https://example.com/acme/demo.git",
        ])
        .current_dir(&repo_dir)
        .output()
        .unwrap();

    nestweaver_cmd()
        .args([
            "index",
            "--repo",
            &repo_dir.display().to_string(),
            "--db",
            &db_path.display().to_string(),
        ])
        .assert()
        .success();

    let new_uid = nestweaver_schema::repo_uid("default", "https://example.com/acme/demo.git");
    assert_ne!(new_uid, old_uid);
    {
        let store = nestweaver_store::GraphStore::open(&db_path).unwrap();
        let repos = store.list_repos(None).unwrap();
        assert_eq!(
            repos.len(),
            1,
            "old file:// row must be pruned; repos: {:?}",
            repos.iter().map(|r| &r.url).collect::<Vec<_>>()
        );
        assert_eq!(repos[0].uid, new_uid);
        assert_eq!(repos[0].url, "https://example.com/acme/demo.git");
        assert_eq!(
            repos[0].root_path.as_deref(),
            Some(canonical.display().to_string().as_str())
        );
        assert!(store.lookup_repo(&old_uid).unwrap().is_none());

        // Regression guard: the re-index above ran WITHOUT --force through
        // the incremental path. Files are unchanged on disk, so a trusted
        // filemeta sidecar would skip every write under the new uid while
        // the prune deletes the old copy — silently emptying the graph. The
        // repo's data must exist under the NEW uid.
        let symbols = store.symbol_names_by_repo(&new_uid).unwrap();
        assert!(
            symbols.iter().any(|n| n == "greet"),
            "symbol `greet` must exist under the new uid after re-identify, got {symbols:?}"
        );
        let files = store.list_files_by_repo(&new_uid).unwrap();
        assert!(
            !files.is_empty(),
            "files must be re-inserted under the new uid"
        );
    }

    // And the symbol stays reachable end-to-end via CLI search.
    nestweaver_cmd()
        .args([
            "search",
            "greet",
            "--json",
            "--db",
            &db_path.display().to_string(),
        ])
        .assert()
        .success()
        .stdout(contains("greet"));
}

#[test]
fn cli_contracts_diff_flags_breaking_change() {
    // A removed response field is a BREAKING change; --fail-on-breaking exits nonzero.
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().join("openapi.base.yaml");
    let head = dir.path().join("openapi.head.yaml");
    std::fs::write(
        &base,
        "openapi: 3.0.0\ninfo: {title: t, version: \"1\"}\npaths:\n  /x:\n    get:\n      responses:\n        '200':\n          description: ok\n          content: {application/json: {schema: {type: object, properties: {id: {type: string}, status: {type: string}}}}}\n",
    )
    .unwrap();
    std::fs::write(
        &head,
        "openapi: 3.0.0\ninfo: {title: t, version: \"1\"}\npaths:\n  /x:\n    get:\n      responses:\n        '200':\n          description: ok\n          content: {application/json: {schema: {type: object, properties: {id: {type: string}}}}}\n",
    )
    .unwrap();
    nestweaver_cmd()
        .args(["contracts", "diff", "--base"])
        .arg(&base)
        .arg("--head")
        .arg(&head)
        .arg("--fail-on-breaking")
        .assert()
        .failure()
        .stdout(contains("BREAKING"));
}

#[test]
fn cli_contracts_diff_clean_on_identical_specs() {
    let dir = tempfile::tempdir().unwrap();
    let spec = dir.path().join("openapi.yaml");
    std::fs::write(
        &spec,
        "openapi: 3.0.0\ninfo: {title: t, version: \"1\"}\npaths:\n  /x:\n    get:\n      responses:\n        '200':\n          description: ok\n          content: {application/json: {schema: {type: object, properties: {id: {type: string}}}}}\n",
    )
    .unwrap();
    nestweaver_cmd()
        .args(["contracts", "diff", "--base"])
        .arg(&spec)
        .arg("--head")
        .arg(&spec)
        .arg("--fail-on-breaking")
        .assert()
        .success()
        .stdout(contains("No API changes"));
}

/// nw-019: `brain refresh --config` (no `--instance` flag) must tag the vault
/// under the config's `instance_id`, not the literal "default". The vault UID
/// is `vlt:{instance}:{hash}`, so the instance is directly readable from
/// `brain list --json`. Mirrors `brain watch`/`brain add` precedence:
/// `--instance` flag > config's instance_id > "default".
#[test]
fn brain_refresh_uses_config_instance_id() {
    let dir = tempfile::tempdir().unwrap();
    let vault_dir = dir.path().join("vault");
    let db_path = dir.path().join("brain.lbug");
    std::fs::create_dir_all(&vault_dir).unwrap();
    std::fs::write(vault_dir.join("note.md"), "# Hello\n\nsome content\n").unwrap();

    // Instance config declaring a non-default instance_id. Only the fields
    // without serde defaults are required: instance_id, snapshot_storage,
    // workspace, inference, git.
    let config_path = dir.path().join("instance.toml");
    std::fs::write(
        &config_path,
        format!(
            r#"
instance_id = "vault-test"
repos = []

[snapshot_storage]
backend = "local"
path = "{storage}"

[workspace]
backend = "local"
path = "{workspace}"

[inference]
endpoint = "http://localhost:11434"
embedding_model = "nomic-embed-text"
summary_model = "qwen2.5-coder:7b"

[git]
credential_method = "gh"
"#,
            storage = dir.path().join("storage").display(),
            workspace = dir.path().join("workspace").display(),
        ),
    )
    .unwrap();
    std::fs::create_dir_all(dir.path().join("storage")).unwrap();
    std::fs::create_dir_all(dir.path().join("workspace")).unwrap();

    // Seed the DB: `brain add --config` creates the vault under the config's
    // instance ("vlt:vault-test:..."). `brain refresh` requires an existing DB.
    nestweaver_cmd()
        .args(["brain", "add"])
        .arg(&vault_dir)
        .arg("--config")
        .arg(&config_path)
        .arg("--db")
        .arg(&db_path)
        .assert()
        .success();

    // Refresh with --config but NO --instance flag. Pre-fix, refresh ignored
    // the config and resolved "default", cascade-deleting nothing and creating
    // a spurious second "vlt:default:..." vault. Post-fix it honors the config's
    // instance_id and re-indexes the same "vlt:vault-test:..." vault in place.
    nestweaver_cmd()
        .args(["brain", "refresh"])
        .arg(&vault_dir)
        .arg("--config")
        .arg(&config_path)
        .arg("--db")
        .arg(&db_path)
        .assert()
        .success();

    // Read the vault back and assert its UID carries the config's instance.
    let output = nestweaver_cmd()
        .args(["brain", "list", "--json", "--db"])
        .arg(&db_path)
        .output()
        .unwrap();
    let stdout = String::from_utf8(output.stdout).unwrap();
    let rows: serde_json::Value = serde_json::from_str(&stdout).unwrap();
    let uids: Vec<&str> = rows
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["uid"].as_str().unwrap())
        .collect();
    assert!(
        uids.iter().any(|u| u.starts_with("vlt:vault-test:")),
        "vault should be tagged under config instance_id 'vault-test', got uids: {uids:?}"
    );
    assert!(
        !uids.iter().any(|u| u.starts_with("vlt:default:")),
        "vault must NOT be tagged under the literal 'default' instance, got uids: {uids:?}"
    );
}

#[test]
fn brain_refresh_direct_reports_only_committed_atomic_deletions() {
    let dir = tempfile::tempdir().unwrap();
    let vault = dir.path().join("vault");
    let db = dir.path().join("brain.lbug");
    std::fs::create_dir_all(&vault).unwrap();
    std::fs::write(vault.join("a.md"), "# A\n\nalpha\n").unwrap();
    std::fs::write(vault.join("b.md"), "# B\n\nbeta\n").unwrap();

    nestweaver_cmd()
        .args(["brain", "refresh"])
        .arg(&vault)
        .args(["--instance", "direct-test", "--db"])
        .arg(&db)
        .assert()
        .success()
        .stdout(contains("dropped 0 stale note(s), reindexed 2 note(s)"))
        .stderr(
            contains("read-only")
                .not()
                .and(contains("delete_note_cascade").not()),
        );

    nestweaver_cmd()
        .args(["brain", "refresh"])
        .arg(&vault)
        .args(["--instance", "direct-test", "--db"])
        .arg(&db)
        .assert()
        .success()
        .stdout(contains("dropped 2 stale note(s), reindexed 2 note(s)"))
        .stderr(
            contains("read-only")
                .not()
                .and(contains("delete_note_cascade").not()),
        );

    std::fs::remove_file(vault.join("a.md")).unwrap();
    std::fs::write(vault.join("b.md"), "# B changed\n\nnew beta\n").unwrap();
    std::fs::write(vault.join("c.md"), "# C\n\ngamma\n").unwrap();
    nestweaver_cmd()
        .args(["brain", "refresh"])
        .arg(&vault)
        .args(["--instance", "direct-test", "--db"])
        .arg(&db)
        .assert()
        .success()
        .stdout(contains("dropped 2 stale note(s), reindexed 2 note(s)"))
        .stderr(
            contains("read-only")
                .not()
                .and(contains("delete_note_cascade").not()),
        );
}

/// nw-047: the no-daemon `index` direct-write path must resolve the instance
/// id as `--instance` > config `instance_id` > "default" (was
/// `instance.unwrap_or("default")`, which ignored the config). Without a
/// `--instance` flag, a `--config` naming `cfgname` must stamp repos under
/// `repo:cfgname:…`, not `repo:default:…`.
fn nw047_valid_config(dir: &std::path::Path, instance_id: &str) -> std::path::PathBuf {
    let config_path = dir.join(format!("instance-{instance_id}.toml"));
    std::fs::write(
        &config_path,
        format!(
            r#"
instance_id = "{instance_id}"
repos = []

[snapshot_storage]
backend = "local"
path = "{storage}"

[workspace]
backend = "local"
path = "{workspace}"

[inference]
endpoint = "http://localhost:11434"
embedding_model = "nomic-embed-text"
summary_model = "qwen2.5-coder:7b"

[git]
credential_method = "gh"
"#,
            storage = dir.join("storage").display(),
            workspace = dir.join("workspace").display(),
        ),
    )
    .unwrap();
    std::fs::create_dir_all(dir.join("storage")).unwrap();
    std::fs::create_dir_all(dir.join("workspace")).unwrap();
    config_path
}

#[test]
fn index_json_reports_degraded_source_coverage_and_fail_on_skip_is_strict() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    let mut source = String::from("pub fn oversized_marker() {}\n");
    source.push_str(&"// padding\n".repeat(200));
    assert!(source.len() > 1024);
    std::fs::write(repo.join("main.rs"), source).unwrap();

    let config = nw047_valid_config(dir.path(), "coverage-test");
    let mut config_body = std::fs::read_to_string(&config).unwrap();
    config_body.push_str("\n[indexing]\nmax_source_file_bytes = 1024\n");
    std::fs::write(&config, config_body).unwrap();

    let run = |db: &std::path::Path, fail_on_skip: bool| {
        let mut command = nestweaver_cmd();
        command
            .args(["index", "--repo"])
            .arg(&repo)
            .arg("--db")
            .arg(db)
            .arg("--config")
            .arg(&config)
            .args(["--force", "--json"]);
        if fail_on_skip {
            command.arg("--fail-on-skip");
        }
        command.output().unwrap()
    };

    let best_effort = run(&dir.path().join("best-effort.lbug"), false);
    assert!(best_effort.status.success(), "{best_effort:?}");
    let payload: serde_json::Value = serde_json::from_slice(&best_effort.stdout).unwrap();
    assert_eq!(payload["coverage_status"], "degraded");
    assert_eq!(payload["skipped_count"], 1);
    assert_eq!(payload["skipped_files"][0]["path"], "main.rs");
    assert_eq!(payload["skipped_files"][0]["reason_code"], "oversized");
    assert_eq!(payload["skipped_files"][0]["limit_bytes"], 1024);

    let strict = run(&dir.path().join("strict.lbug"), true);
    assert!(!strict.status.success());
    let strict_payload: serde_json::Value = serde_json::from_slice(&strict.stdout).unwrap();
    assert_eq!(strict_payload["coverage_status"], "degraded");
    assert_eq!(strict_payload["skipped_count"], 1);
}

/// nw-601: an unparsable `broken.js` was indexed as an empty file, so
/// `--fail-on-skip` was a no-op (`skipped_count: 0`, exit 0). Counterweights:
/// a repo of parseable files (one with a recoverable syntax error) still reads
/// `complete` and passes the strict gate, and a gitignored `ignored.js` —
/// unparsable on purpose — stays out entirely: not indexed, not reported.
#[test]
fn fail_on_skip_rejects_an_unparsable_source_file() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    let git_init = std::process::Command::new("git")
        .args(["init", "-q"])
        .current_dir(&repo)
        .output()
        .unwrap();
    assert!(git_init.status.success(), "{git_init:?}");
    std::fs::write(repo.join(".gitignore"), "ignored.js\n").unwrap();
    std::fs::write(repo.join("ignored.js"), "}}} ((( @@@ %%% ;;\n").unwrap();
    std::fs::write(repo.join("good.js"), "function good() { return 1; }\n").unwrap();
    std::fs::write(
        repo.join("partial.js"),
        "function partial() { return 1; }\nconst x = (;\n",
    )
    .unwrap();

    let run = |db: &std::path::Path| {
        nestweaver_cmd()
            .args(["index", "--repo"])
            .arg(&repo)
            .arg("--db")
            .arg(db)
            .args(["--force", "--json", "--fail-on-skip"])
            .output()
            .unwrap()
    };

    let healthy = run(&dir.path().join("healthy.lbug"));
    assert!(healthy.status.success(), "{healthy:?}");
    let payload: serde_json::Value = serde_json::from_slice(&healthy.stdout).unwrap();
    assert_eq!(payload["coverage_status"], "complete", "{payload:#}");
    assert_eq!(payload["skipped_count"], 0, "{payload:#}");
    assert_eq!(
        payload["files_processed"], 2,
        "only good.js and partial.js are indexed; ignored.js stays out: {payload:#}"
    );

    std::fs::write(repo.join("broken.js"), "}}} ((( @@@ %%% ;;\n").unwrap();
    let strict = run(&dir.path().join("strict.lbug"));
    assert!(!strict.status.success(), "{strict:?}");
    let payload: serde_json::Value = serde_json::from_slice(&strict.stdout).unwrap();
    assert_eq!(payload["coverage_status"], "degraded");
    assert_eq!(payload["skipped_count"], 1, "{payload:#}");
    assert_eq!(payload["skipped_files"][0]["path"], "broken.js");
    assert_eq!(payload["skipped_files"][0]["reason_code"], "parse_error");
}

/// nw-651: a subdirectory the walk cannot read used to be `tracing::warn!`ed
/// and nothing else — `index --json` read `coverage_status: "complete"` and
/// `--fail-on-skip` exited 0 with `locked/`'s source absent. It is now a
/// `read_error` row naming the directory; the index still completes (the
/// readable file is indexed, exit 0 without the gate). Counterweight: the same
/// unreadable directory, gitignored, is never descended and reads complete.
#[cfg(unix)]
#[test]
fn index_json_discloses_an_unreadable_subdirectory_and_fail_on_skip_trips() {
    use std::os::unix::fs::PermissionsExt;
    // SAFETY: `geteuid` takes no arguments, touches no memory and cannot fail.
    if unsafe { libc::geteuid() } == 0 {
        return;
    }
    struct Restore(std::path::PathBuf);
    impl Drop for Restore {
        fn drop(&mut self) {
            let _ = std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(0o755));
        }
    }
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("repo");
    std::fs::create_dir_all(repo.join("locked")).unwrap();
    let git_init = std::process::Command::new("git")
        .args(["init", "-q"])
        .current_dir(&repo)
        .output()
        .unwrap();
    assert!(git_init.status.success(), "{git_init:?}");
    std::fs::write(repo.join("good.js"), "function good() { return 1; }\n").unwrap();
    std::fs::write(repo.join("locked/hidden.js"), "function hidden() {}\n").unwrap();
    std::fs::set_permissions(repo.join("locked"), std::fs::Permissions::from_mode(0o000)).unwrap();
    let _restore = Restore(repo.join("locked"));

    let run = |db: &std::path::Path, fail_on_skip: bool| {
        let mut command = nestweaver_cmd();
        command
            .args(["index", "--repo"])
            .arg(&repo)
            .arg("--db")
            .arg(db)
            .args(["--force", "--json"]);
        if fail_on_skip {
            command.arg("--fail-on-skip");
        }
        command.output().unwrap()
    };

    let best_effort = run(&dir.path().join("best-effort.lbug"), false);
    assert!(best_effort.status.success(), "{best_effort:?}");
    let payload: serde_json::Value = serde_json::from_slice(&best_effort.stdout).unwrap();
    assert_eq!(payload["coverage_status"], "degraded", "{payload:#}");
    assert_eq!(payload["files_processed"], 1, "{payload:#}");
    let rows = payload["skipped_files"].as_array().unwrap();
    assert!(
        rows.iter()
            .any(|row| row["path"] == "locked" && row["reason_code"] == "read_error"),
        "{payload:#}"
    );

    let strict = run(&dir.path().join("strict.lbug"), true);
    assert!(!strict.status.success(), "{strict:?}");

    std::fs::write(repo.join(".gitignore"), "locked/\n").unwrap();
    let ignored = run(&dir.path().join("ignored.lbug"), true);
    assert!(ignored.status.success(), "{ignored:?}");
    let payload: serde_json::Value = serde_json::from_slice(&ignored.stdout).unwrap();
    assert_eq!(payload["coverage_status"], "complete", "{payload:#}");
    assert_eq!(payload["skipped_count"], 0, "{payload:#}");
}

#[test]
fn invalid_source_limit_fails_before_database_creation() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    std::fs::write(repo.join("main.rs"), "pub fn marker() {}\n").unwrap();
    let config = nw047_valid_config(dir.path(), "invalid-limit");
    let mut config_body = std::fs::read_to_string(&config).unwrap();
    config_body.push_str("\n[indexing]\nmax_source_file_bytes = 512\n");
    std::fs::write(&config, config_body).unwrap();
    let db = dir.path().join("must-not-exist").join("brain.lbug");

    nestweaver_cmd()
        .args(["index", "--repo"])
        .arg(&repo)
        .arg("--db")
        .arg(&db)
        .arg("--config")
        .arg(&config)
        .assert()
        .failure()
        .stderr(contains("max_source_file_bytes"));
    assert!(!db.exists());
    assert!(!db.parent().unwrap().exists());
}

fn nw047_repo_instances(db_path: &std::path::Path) -> Vec<String> {
    let output = nestweaver_cmd()
        .args(["list-repos", "--json", "--db"])
        .arg(db_path)
        .env("NESTWEAVER_NO_DAEMON", "1")
        .env("NESTWEAVER_ALLOW_NO_DAEMON", "1")
        .output()
        .unwrap();
    let stdout = String::from_utf8(output.stdout).unwrap();
    let rows: serde_json::Value = serde_json::from_str(&stdout).unwrap();
    rows.as_array()
        .unwrap()
        .iter()
        .map(|r| r["instance_id"].as_str().unwrap().to_string())
        .collect()
}

#[test]
fn no_daemon_index_uses_config_instance_id() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    std::fs::write(repo.join("main.js"), "function f() {}").unwrap();
    let db = dir.path().join("test.lbug");
    let config_path = nw047_valid_config(dir.path(), "cfgname");

    // Index with --config but NO --instance flag.
    nestweaver_cmd()
        .args(["index", "--repo"])
        .arg(&repo)
        .arg("--db")
        .arg(&db)
        .arg("--config")
        .arg(&config_path)
        .env("NESTWEAVER_NO_DAEMON", "1")
        .env("NESTWEAVER_ALLOW_NO_DAEMON", "1")
        .assert()
        .success();

    let instances = nw047_repo_instances(&db);
    assert!(
        instances.iter().any(|i| i == "cfgname"),
        "repo must be stamped under config instance 'cfgname', got: {instances:?}"
    );
    assert!(
        !instances.iter().any(|i| i == "default"),
        "repo must NOT fall back to 'default' when --config names an instance, got: {instances:?}"
    );
}

#[test]
fn no_daemon_index_empty_instance_flag_falls_back_to_config() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    std::fs::write(repo.join("main.js"), "function f() {}").unwrap();
    let db = dir.path().join("test.lbug");
    let config_path = nw047_valid_config(dir.path(), "cfgname");

    // `--instance ""` must be treated as unset (not a literal empty instance)
    // and fall through to the config's instance_id.
    nestweaver_cmd()
        .args(["index", "--repo"])
        .arg(&repo)
        .arg("--db")
        .arg(&db)
        .arg("--config")
        .arg(&config_path)
        .arg("--instance")
        .arg("")
        .env("NESTWEAVER_NO_DAEMON", "1")
        .env("NESTWEAVER_ALLOW_NO_DAEMON", "1")
        .assert()
        .success();

    let instances = nw047_repo_instances(&db);
    assert!(
        instances.iter().any(|i| i == "cfgname"),
        "empty --instance must fall back to config 'cfgname', got: {instances:?}"
    );
    assert!(
        !instances.iter().any(|i| i.is_empty()),
        "empty --instance must not be stored as a literal empty instance, got: {instances:?}"
    );
}

/// nw-052b: the `--instance` flag must be validated at the CLI choke point.
/// nw-052 rejected a colon only in a `--config`'s `instance_id` (config-load),
/// so `--instance "a:b"` still slipped through and stamped an ambiguous uid
/// `repo:a:b:<hash>`. Validating the RESOLVED instance in `resolve_instance_id`
/// closes the flag path: the command now exits non-zero with a colon error.
#[test]
fn no_daemon_index_rejects_colon_in_instance_flag() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    std::fs::write(repo.join("main.js"), "function f() {}").unwrap();
    let db = dir.path().join("test.lbug");

    nestweaver_cmd()
        .args(["index", "--repo"])
        .arg(&repo)
        .arg("--db")
        .arg(&db)
        .arg("--instance")
        .arg("a:b")
        .env("NESTWEAVER_NO_DAEMON", "1")
        .env("NESTWEAVER_ALLOW_NO_DAEMON", "1")
        .assert()
        .failure()
        .stderr(contains("colon"));
}

/// Flatten miette's rendered diagnostic into a single line.
///
/// miette hard-wraps a message to the terminal width and prefixes continuation
/// lines with `\u{2502}`, so a `contains("...")` on any phrase long enough to
/// span the wrap is really an assertion about the WIDTH — and the width here
/// depends on the length of the temp path, which differs between a macOS
/// `/var/folders/...` and a Linux `/tmp/...`. CI caught exactly that: the
/// message was correct and the assertion still failed.
fn flatten_miette(stderr: &[u8]) -> String {
    String::from_utf8_lossy(stderr)
        .replace('\u{2502}', " ")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn toml_basic_string(path: &std::path::Path) -> String {
    path.to_string_lossy()
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
}

fn write_disabled_watch_config(path: &std::path::Path) {
    let root = path.parent().unwrap();
    let storage = root.join("storage");
    let workspace = root.join("workspace");
    std::fs::create_dir_all(&storage).unwrap();
    std::fs::create_dir_all(&workspace).unwrap();
    std::fs::write(
        path,
        format!(
            r#"instance_id = "cfg-watch"
repos = []

[snapshot_storage]
backend = "local"
path = "{}"

[workspace]
backend = "local"
path = "{}"

[inference]
endpoint = "http://localhost:11434"
embedding_model = "nomic-embed-text"
summary_model = "qwen2.5-coder:7b"

[git]
credential_method = "gh"

[watch]
enabled = false
"#,
            toml_basic_string(&storage),
            toml_basic_string(&workspace)
        ),
    )
    .unwrap();
}

#[test]
fn toml_path_escaping_preserves_windows_separators() {
    let path = std::path::Path::new(r#"C:\Users\kory\workspace"#);
    assert_eq!(toml_basic_string(path), r#"C:\\Users\\kory\\workspace"#);
}

#[test]
fn no_daemon_brain_watch_rejects_invalid_instance_before_graph_mutation() {
    let dir = tempfile::tempdir().unwrap();
    let vault = dir.path().join("vault");
    let db = dir.path().join("brain.lbug");
    let config = dir.path().join("instance.toml");
    std::fs::create_dir_all(&vault).unwrap();
    std::fs::write(vault.join("note.md"), "# note").unwrap();
    write_disabled_watch_config(&config);

    nestweaver_cmd()
        .args(["brain", "watch"])
        .arg(&vault)
        .arg("--db")
        .arg(&db)
        .arg("--config")
        .arg(&config)
        .arg("--instance")
        .arg("a:b")
        .assert()
        .failure()
        .stderr(contains("colon"));

    assert!(!db.exists(), "invalid instance must not create the graph");
    assert!(
        !std::path::PathBuf::from(format!("{}.lock", db.display())).exists(),
        "invalid instance must not publish a watcher lock"
    );
}

#[test]
fn no_daemon_brain_watch_accepts_empty_and_valid_instances() {
    let dir = tempfile::tempdir().unwrap();
    let vault = dir.path().join("vault");
    let db = dir.path().join("brain.lbug");
    let config = dir.path().join("instance.toml");
    std::fs::create_dir_all(&vault).unwrap();
    write_disabled_watch_config(&config);

    for instance in ["", "valid-watch"] {
        nestweaver_cmd()
            .args(["brain", "watch"])
            .arg(&vault)
            .arg("--db")
            .arg(&db)
            .arg("--config")
            .arg(&config)
            .arg("--instance")
            .arg(instance)
            .assert()
            .success()
            .stderr(contains("Watching disabled"));
    }
}

#[test]
fn index_does_not_write_setup_files_into_unrelated_cwd() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().join("cwd");
    let repo = dir.path().join("repo");
    std::fs::create_dir_all(&cwd).unwrap();
    std::fs::create_dir_all(&repo).unwrap();
    std::fs::write(repo.join("main.js"), "function f() {}").unwrap();
    // Deterministic detection without relying on host PATH:
    std::fs::create_dir_all(cwd.join(".cursor")).unwrap();
    let db = dir.path().join("test.lbug");

    let out = std::process::Command::new(env!("CARGO_BIN_EXE_nestweaver"))
        .args([
            "index",
            "--repo",
            repo.to_str().unwrap(),
            "--db",
            db.to_str().unwrap(),
        ])
        .current_dir(&cwd)
        .env("NESTWEAVER_NO_DAEMON", "1")
        .env("NESTWEAVER_ALLOW_NO_DAEMON", "1")
        .output()
        .unwrap();
    assert!(out.status.success());

    for f in [
        ".mcp.json",
        "AGENTS.md",
        ".claude",
        ".codex",
        ".github",
        ".cursor/mcp.json",
        ".devin/mcp_config.json",
    ] {
        assert!(
            !cwd.join(f).exists(),
            "index must not write {f} into an unrelated cwd"
        );
    }
    // Piped output → stderr not a TTY → gate blocks even repo-root writes:
    assert!(
        !repo.join(".mcp.json").exists(),
        "non-TTY index must not write into the repo either"
    );
    // Skipped ≠ done: marker must NOT be written, so a future interactive index still gets setup.
    assert!(
        !dir.path().join("test.lbug.setup_done").exists(),
        "marker must only be written when setup actually ran"
    );
    // The hint must tell the user what they can do instead:
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("nestweaver setup"),
        "skip must print a hint, got: {stderr}"
    );
}

#[test]
fn index_setup_prints_banner_at_most_once_with_multiple_tools() {
    // nw-051: auto-setup used to reprint the "NestWeaver Setup" banner once per
    // detected tool. With two tools present it must still appear exactly once.
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    std::fs::write(repo.join("main.js"), "function f() {}").unwrap();
    // Two detectable tools anchored to the repo root.
    std::fs::create_dir_all(repo.join(".cursor")).unwrap();
    std::fs::create_dir_all(repo.join(".claude")).unwrap();
    let db = dir.path().join("test.lbug");

    let out = std::process::Command::new(env!("CARGO_BIN_EXE_nestweaver"))
        .args([
            "index",
            "--repo",
            repo.to_str().unwrap(),
            "--db",
            db.to_str().unwrap(),
            "--setup",
        ])
        .current_dir(&repo)
        .env("NESTWEAVER_NO_DAEMON", "1")
        .env("NESTWEAVER_ALLOW_NO_DAEMON", "1")
        .output()
        .unwrap();
    assert!(out.status.success());

    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let banner_count = combined.matches("NestWeaver Setup").count();
    assert_eq!(
        banner_count, 1,
        "banner must print exactly once regardless of tool count, got {banner_count}:\n{combined}"
    );
}

#[test]
fn index_setup_quiet_suppresses_setup_banner() {
    // nw-051: --setup --quiet should still configure tools but stay quiet.
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    std::fs::write(repo.join("main.js"), "function f() {}").unwrap();
    std::fs::create_dir_all(repo.join(".cursor")).unwrap();
    std::fs::create_dir_all(repo.join(".claude")).unwrap();
    let db = dir.path().join("test.lbug");

    let out = std::process::Command::new(env!("CARGO_BIN_EXE_nestweaver"))
        .args([
            "index",
            "--repo",
            repo.to_str().unwrap(),
            "--db",
            db.to_str().unwrap(),
            "--setup",
            "--quiet",
        ])
        .current_dir(&repo)
        .env("NESTWEAVER_NO_DAEMON", "1")
        .env("NESTWEAVER_ALLOW_NO_DAEMON", "1")
        .output()
        .unwrap();
    assert!(out.status.success());

    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        !combined.contains("NestWeaver Setup"),
        "--quiet must suppress the setup banner, got:\n{combined}"
    );
    // Setup still happened.
    assert!(
        repo.join(".cursor/mcp.json").exists(),
        "--setup must still configure tools under --quiet"
    );
}

#[test]
fn index_setup_flag_forces_setup_anchored_to_repo_root() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().join("cwd");
    let repo = dir.path().join("repo");
    std::fs::create_dir_all(&cwd).unwrap();
    std::fs::create_dir_all(&repo).unwrap();
    std::fs::write(repo.join("main.js"), "function f() {}").unwrap();
    // Detection anchored to the repo (base), not the cwd:
    std::fs::create_dir_all(repo.join(".cursor")).unwrap();
    let db = dir.path().join("test.lbug");

    let out = std::process::Command::new(env!("CARGO_BIN_EXE_nestweaver"))
        .args([
            "index",
            "--repo",
            repo.to_str().unwrap(),
            "--db",
            db.to_str().unwrap(),
            "--setup",
        ])
        .current_dir(&cwd)
        .env("NESTWEAVER_NO_DAEMON", "1")
        .env("NESTWEAVER_ALLOW_NO_DAEMON", "1")
        .output()
        .unwrap();
    assert!(out.status.success());

    assert!(
        repo.join(".cursor/mcp.json").exists(),
        "--setup must write configs at the indexed repo root even from a foreign, non-TTY cwd"
    );
    assert!(
        !cwd.join(".cursor/mcp.json").exists(),
        "cwd must stay clean"
    );
    assert!(
        dir.path().join("test.lbug.setup_done").exists(),
        "a forced run counts as done"
    );
}

#[test]
fn index_setup_failure_does_not_write_done_marker() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("repo");
    std::fs::create_dir_all(repo.join(".cursor")).unwrap();
    std::fs::write(repo.join("main.js"), "function f() {}").unwrap();
    std::fs::write(repo.join(".cursor/mcp.json"), "{ invalid json").unwrap();
    let db = dir.path().join("test.lbug");

    std::process::Command::new(env!("CARGO_BIN_EXE_nestweaver"))
        .args(["index", "--repo"])
        .arg(&repo)
        .arg("--db")
        .arg(&db)
        .arg("--setup")
        .env("NESTWEAVER_NO_DAEMON", "1")
        .env("NESTWEAVER_ALLOW_NO_DAEMON", "1")
        .assert()
        .success();

    assert!(!sidecar_path(&db, ".setup_done").exists());
}

#[test]
fn index_setup_retries_secondary_before_writing_done_marker() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("repo");
    std::fs::create_dir_all(repo.join(".cursor")).unwrap();
    std::fs::write(repo.join("main.js"), "function f() {}").unwrap();
    let rules_path = repo.join(".cursor/rules");
    std::fs::write(&rules_path, "blocks directory creation").unwrap();
    let db = dir.path().join("test.lbug");
    let marker = sidecar_path(&db, ".setup_done");

    std::process::Command::new(env!("CARGO_BIN_EXE_nestweaver"))
        .args(["index", "--repo"])
        .arg(&repo)
        .arg("--db")
        .arg(&db)
        .arg("--setup")
        .env("NESTWEAVER_NO_DAEMON", "1")
        .env("NESTWEAVER_ALLOW_NO_DAEMON", "1")
        .assert()
        .success();

    let registration_path = repo.join(".cursor/mcp.json");
    let registration = std::fs::read(&registration_path).unwrap();
    let config: serde_json::Value = serde_json::from_slice(&registration).unwrap();
    assert_eq!(config["mcpServers"]["nestweaver"]["command"], "nestweaver");
    assert_eq!(
        std::fs::read(&rules_path).unwrap(),
        b"blocks directory creation"
    );
    assert!(!rules_path.join("nestweaver.mdc").exists());
    assert!(!marker.exists());

    std::fs::remove_file(&rules_path).unwrap();
    std::process::Command::new(env!("CARGO_BIN_EXE_nestweaver"))
        .args(["index", "--repo"])
        .arg(&repo)
        .arg("--db")
        .arg(&db)
        .arg("--setup")
        .env("NESTWEAVER_NO_DAEMON", "1")
        .env("NESTWEAVER_ALLOW_NO_DAEMON", "1")
        .assert()
        .success();

    assert!(rules_path.join("nestweaver.mdc").exists());
    assert!(marker.exists());
    assert_eq!(std::fs::read(registration_path).unwrap(), registration);
}

// ── nw-087: missing-DB guard matrix ───────────────────────────────────
//
// A command run against a NONEXISTENT --db must fail loudly with the
// `db_not_found` diagnostic (exit 1) — never CREATE an empty DB, exit 0 on a
// typo'd path, or autostart a daemon that materializes an empty store. Each
// command is exercised twice: on the no-daemon path (NESTWEAVER_NO_DAEMON=1)
// and on the daemon-autostart path (both env vars removed), proving the guard
// fires before any daemon autostart.

/// Run `args` plus `--db <missing>` in a fresh tempdir, in both daemon-env
/// modes, and assert the full guard contract.
fn assert_missing_db_guard(args: &[&str]) {
    for no_daemon_env in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("nope.lbug");
        let db_arg = db_path.display().to_string();

        let mut cmd = Command::cargo_bin("nestweaver").unwrap();
        if no_daemon_env {
            cmd.env("NESTWEAVER_NO_DAEMON", "1")
                .env("NESTWEAVER_ALLOW_NO_DAEMON", "1");
        } else {
            // Same pattern as cli_read_on_missing_db_daemon_path_does_not_create_it:
            // no allow-hatch and no CI marker → the daemon-autostart path.
            cmd.env_remove("NESTWEAVER_ALLOW_NO_DAEMON")
                .env_remove("NESTWEAVER_NO_DAEMON")
                .env_remove("CI")
                .env_remove("GITHUB_ACTIONS");
        }
        let output = cmd
            .env_remove("NESTWEAVER_DB")
            .args(args)
            .arg("--db")
            .arg(&db_arg)
            .output()
            .unwrap();

        let mode = if no_daemon_env {
            "no-daemon"
        } else {
            "daemon-autostart"
        };
        assert_eq!(
            output.status.code(),
            Some(1),
            "{args:?} against a missing db must exit 1 ({mode} path); stdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        let mut combined = String::from_utf8_lossy(&output.stdout).into_owned();
        combined.push_str(&String::from_utf8_lossy(&output.stderr));
        assert!(
            combined.contains("db_not_found"),
            "{args:?} against a missing db must render the db_not_found diagnostic ({mode} path), got:\n{combined}"
        );
        assert!(
            !db_path.exists(),
            "{args:?} must not CREATE the missing db ({mode} path)"
        );
        // No sidecar files (`nope.lbug.*`) may appear either.
        for entry in std::fs::read_dir(dir.path()).unwrap() {
            let name = entry.unwrap().file_name();
            assert!(
                !name.to_string_lossy().starts_with("nope.lbug"),
                "{args:?} left sidecar {name:?} behind ({mode} path)"
            );
        }
        // No daemon may be left running for this db.
        let status = Command::cargo_bin("nestweaver")
            .unwrap()
            .env_remove("NESTWEAVER_DB")
            .args(["daemon", "--db", &db_arg, "status"])
            .output()
            .unwrap();
        let status_out = format!(
            "{}{}",
            String::from_utf8_lossy(&status.stdout),
            String::from_utf8_lossy(&status.stderr)
        );
        assert!(
            status_out.contains("not running"),
            "{args:?} must not leave a daemon running for the missing db ({mode} path); `daemon status` says:\n{status_out}"
        );
    }
}

#[test]
fn cli_missing_db_prune_stale() {
    assert_missing_db_guard(&["prune-stale"]);
}

#[test]
fn cli_missing_db_remove_repo() {
    assert_missing_db_guard(&["remove-repo", "anything"]);
}

#[test]
fn cli_missing_db_export() {
    assert_missing_db_guard(&["export", "--format", "mermaid"]);
}

#[test]
fn cli_missing_db_hubs() {
    assert_missing_db_guard(&["hubs"]);
}

#[test]
fn cli_missing_db_brain_search() {
    assert_missing_db_guard(&["brain", "search", "anything"]);
}

#[test]
fn cli_missing_db_instance_merge() {
    assert_missing_db_guard(&["instance", "merge", "--from", "a", "--to", "b"]);
}

/// nw-634: `list-repos --json` and `stale-check --json` must both carry the
/// row's `uid`, `root_path`, and a resolved `display_name` — the same
/// identity `resolve_repo_selector` / `repo_display_name` already compute
/// for `--repo` selectors and unknown-repo errors, not a second naming rule.
///
/// This repo is indexed with no explicit name override, so the counterweight
/// lives right here too: the raw `name` field must stay `null` rather than
/// being silently backfilled with the URL-derived fallback — only the
/// additive `display_name` field is guaranteed non-null.
#[test]
fn list_repos_and_stale_check_json_carry_uid_and_display_name() {
    let dir = tempfile::tempdir().unwrap();
    let repo_dir = dir.path().join("repo");
    let db_path = dir.path().join("test.lbug");
    std::fs::create_dir(&repo_dir).unwrap();

    let git = |args: &[&str]| {
        let status = StdCommand::new("git")
            .args(args)
            .current_dir(&repo_dir)
            .status()
            .expect("git command failed to spawn");
        assert!(status.success(), "git {args:?} failed with {status:?}");
    };
    git(&["init"]);
    git(&["config", "user.email", "test@test.com"]);
    git(&["config", "user.name", "Test"]);
    std::fs::write(repo_dir.join("a.js"), "function hello() {}").unwrap();
    git(&["add", "a.js"]);
    git(&["commit", "-m", "initial"]);

    // The CLI canonicalizes --repo before minting the identity, so
    // root_path comparisons below must go through the same canonical form
    // (macOS's /tmp is a symlink into /private/tmp).
    let canonical_repo_dir = std::fs::canonicalize(&repo_dir).unwrap();

    nestweaver_cmd()
        .args([
            "index",
            "--repo",
            &repo_dir.display().to_string(),
            "--db",
            &db_path.display().to_string(),
        ])
        .env("NESTWEAVER_NO_DAEMON", "1")
        .env("NESTWEAVER_ALLOW_NO_DAEMON", "1")
        .assert()
        .success();

    let list_repos_out = nestweaver_cmd()
        .args([
            "list-repos",
            "--json",
            "--db",
            &db_path.display().to_string(),
        ])
        .env("NESTWEAVER_NO_DAEMON", "1")
        .env("NESTWEAVER_ALLOW_NO_DAEMON", "1")
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&list_repos_out.stdout);
    let repos: serde_json::Value = serde_json::from_str(&stdout)
        .unwrap_or_else(|e| panic!("list-repos --json: {e}\n{stdout}"));
    let row = repos
        .as_array()
        .and_then(|rows| rows.first())
        .unwrap_or_else(|| panic!("no repo row in:\n{stdout}"));
    assert!(row["uid"].is_string(), "missing uid:\n{stdout}");
    assert_eq!(
        row["root_path"].as_str(),
        Some(canonical_repo_dir.display().to_string().as_str()),
        "{stdout}"
    );
    assert!(
        row["name"].is_null(),
        "no --name override was given, so the raw field must stay null \
         rather than being backfilled with the URL-derived fallback:\n{stdout}"
    );
    assert!(
        row["display_name"].as_str().is_some_and(|s| !s.is_empty()),
        "display_name must always resolve, even without an override:\n{stdout}"
    );

    let stale_check_out = nestweaver_cmd()
        .args([
            "stale-check",
            "--json",
            "--db",
            &db_path.display().to_string(),
        ])
        .env("NESTWEAVER_NO_DAEMON", "1")
        .env("NESTWEAVER_ALLOW_NO_DAEMON", "1")
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&stale_check_out.stdout);
    let parsed: serde_json::Value = serde_json::from_str(&stdout)
        .unwrap_or_else(|e| panic!("stale-check --json: {e}\n{stdout}"));
    let row = parsed["repos"]
        .as_array()
        .and_then(|rows| rows.first())
        .unwrap_or_else(|| panic!("no repo row in:\n{stdout}"));
    assert!(row["uid"].is_string(), "missing uid:\n{stdout}");
    assert_eq!(
        row["root_path"].as_str(),
        Some(canonical_repo_dir.display().to_string().as_str()),
        "{stdout}"
    );
    assert!(
        row["name"].is_null(),
        "counterweight: an unconfigured repo's name stays null on stale-check \
         rows too:\n{stdout}"
    );
    assert!(
        row["display_name"].as_str().is_some_and(|s| !s.is_empty()),
        "display_name must always resolve on stale-check rows too:\n{stdout}"
    );

    // nw-661: `brain status --json` repo entries carry the same identity. The
    // daemon serves status from a background snapshot, so poll until it
    // reflects the freshly indexed repo.
    let mut status = serde_json::Value::Null;
    let mut stdout = String::new();
    for _ in 0..60 {
        let status_out = nestweaver_cmd()
            .args(["brain", "status", "--json", "--db"])
            .arg(&db_path)
            .env("NESTWEAVER_NO_DAEMON", "1")
            .env("NESTWEAVER_ALLOW_NO_DAEMON", "1")
            .output()
            .unwrap();
        stdout = String::from_utf8_lossy(&status_out.stdout).into_owned();
        status = serde_json::from_str(&stdout)
            .unwrap_or_else(|e| panic!("brain status --json: {e}\n{stdout}"));
        if status["repos"].as_array().is_some_and(|r| !r.is_empty()) {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(500));
    }
    let entry = &status["repos"][0];
    assert_eq!(
        entry["uid"], row["uid"],
        "brain status repo entry must carry the repo uid:\n{stdout}"
    );
    assert_eq!(
        entry["display_name"], row["display_name"],
        "brain status repo entry must carry the resolved display_name:\n{stdout}"
    );
}

/// nw-1057: two repositories that share a display name and a relative path
/// must print distinguishable `search` rows, and `list-repos` text must carry
/// the display name its JSON form already has.
#[test]
fn search_and_list_repos_text_tell_same_named_repositories_apart() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("dup.lbug");
    for side in ["a", "b"] {
        let repo_dir = dir.path().join(side).join("client");
        std::fs::create_dir_all(&repo_dir).unwrap();
        std::fs::write(repo_dir.join("x.js"), "function shared() {}\n").unwrap();
        nestweaver_cmd()
            .args(["index", "--repo"])
            .arg(&repo_dir)
            .arg("--db")
            .arg(&db_path)
            .assert()
            .success();
    }
    let text = |args: &[&str]| {
        let out = nestweaver_cmd()
            .args(args)
            .arg("--db")
            .arg(&db_path)
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        String::from_utf8(out.stdout).unwrap()
    };

    let search = text(&["search", "shared"]);
    let rows: Vec<&str> = search
        .lines()
        .filter(|line| line.contains("shared (Function)"))
        .collect();
    assert_eq!(rows.len(), 2, "{search}");
    assert_ne!(rows[0], rows[1], "rows must be distinguishable:\n{search}");
    assert!(rows.iter().all(|row| row.contains("client")), "{search}");

    let listing = text(&["list-repos"]);
    assert_eq!(
        listing.matches("Name:     client").count(),
        2,
        "list-repos text prints the display name of each repository:\n{listing}"
    );
}

/// nw-560: `investigate-expand` with an OMITTED `--root`, run from a working
/// directory OUTSIDE every indexed repo, must still return a non-empty body
/// by resolving the symbol's owning repo's recorded `local_root` — not by
/// reading the process cwd. This exercises the CLI's DIRECT (no-daemon)
/// route end to end (`nestweaver_cmd()` pins `NESTWEAVER_NO_DAEMON`), the
/// route where main.rs used to `Some(detect_repo_root())` an unrelated
/// directory-walk guess instead of passing `None` through to the engine's
/// per-symbol resolution.
#[test]
fn investigate_expand_omitted_root_resolves_from_outside_the_repo() {
    let dir = tempfile::tempdir().unwrap();
    let repo_dir = dir.path().join("repo");
    let db_path = dir.path().join("test.lbug");
    std::fs::create_dir_all(&repo_dir).unwrap();
    std::fs::write(
        repo_dir.join("app.js"),
        "function myFunc(x) { return x + 1; }",
    )
    .unwrap();

    nestweaver_cmd()
        .args([
            "index",
            "--repo",
            &repo_dir.display().to_string(),
            "--db",
            &db_path.display().to_string(),
        ])
        .env("NESTWEAVER_NO_DAEMON", "1")
        .env("NESTWEAVER_ALLOW_NO_DAEMON", "1")
        .assert()
        .success();

    // Build the bundle with an explicit root so bundle creation itself
    // (out of this item's scope) is not what is under test here.
    let investigate_out = nestweaver_cmd()
        .args([
            "investigate",
            "myFunc",
            "--root",
            &repo_dir.display().to_string(),
            "--json",
            "--db",
            &db_path.display().to_string(),
        ])
        .env("NESTWEAVER_NO_DAEMON", "1")
        .env("NESTWEAVER_ALLOW_NO_DAEMON", "1")
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&investigate_out.stdout);
    let investigated: serde_json::Value = serde_json::from_str(&stdout)
        .unwrap_or_else(|e| panic!("investigate --json: {e}\n{stdout}"));
    let bundle_id = investigated["bundle_id"]
        .as_str()
        .unwrap_or_else(|| panic!("no bundle_id in:\n{stdout}"))
        .to_string();
    let asset_id = investigated["entries"]
        .as_array()
        .and_then(|entries| {
            entries
                .iter()
                .find(|e| e["uid"].as_str().is_some_and(|u| u.starts_with("sym:")))
        })
        .and_then(|e| e["asset_id"].as_str())
        .unwrap_or_else(|| panic!("no symbol entry in:\n{stdout}"))
        .to_string();

    // A directory outside the repo AND outside the db's own directory —
    // the working directory a bare `nestweaver mcp --db ...` launch would
    // actually have.
    let unrelated_cwd = dir.path().join("unrelated-cwd");
    std::fs::create_dir_all(&unrelated_cwd).unwrap();

    let expand_out = nestweaver_cmd()
        .args([
            "investigate-expand",
            &bundle_id,
            "--targets",
            &asset_id,
            "--json",
            "--db",
            &db_path.display().to_string(),
        ])
        .current_dir(&unrelated_cwd)
        .env("NESTWEAVER_NO_DAEMON", "1")
        .env("NESTWEAVER_ALLOW_NO_DAEMON", "1")
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&expand_out.stdout);
    let expanded: serde_json::Value = serde_json::from_str(&stdout)
        .unwrap_or_else(|e| panic!("investigate-expand --json: {e}\n{stdout}"));
    let entry = expanded["expanded"]
        .as_array()
        .and_then(|entries| entries.first())
        .unwrap_or_else(|| panic!("no expanded entry in:\n{stdout}"));
    assert_eq!(
        entry["expanded"], true,
        "entry must be marked expanded even with root omitted, run outside \
         every indexed repo: {stdout}"
    );
    assert!(
        entry["inline_body"].as_str().is_some_and(|b| !b.is_empty()),
        "body must be read from the symbol's repo local_root when --root is \
         omitted, even though the process cwd is outside every indexed \
         repo — not left empty by defaulting to that cwd: {stdout}"
    );
    assert!(
        entry["unavailable_reason"].is_null(),
        "no unavailable_reason expected once local_root resolution \
         succeeds: {stdout}"
    );
}

#[test]
fn cli_missing_db_stale_check() {
    assert_missing_db_guard(&["stale-check"]);
}

#[test]
fn cli_missing_db_list_repos() {
    assert_missing_db_guard(&["list-repos"]);
}

#[test]
fn cli_missing_db_brain_orphans() {
    assert_missing_db_guard(&["brain", "orphans"]);
}

#[test]
fn cli_missing_db_brain_topic_clusters() {
    assert_missing_db_guard(&["brain", "topic-clusters"]);
}

#[test]
fn cli_missing_db_brain_tag_graph() {
    assert_missing_db_guard(&["brain", "tag-graph"]);
}

#[test]
fn cli_missing_db_brain_doc_stats() {
    assert_missing_db_guard(&["brain", "doc-stats"]);
}

#[test]
fn cli_missing_db_memory_lint() {
    assert_missing_db_guard(&["memory", "lint"]);
}

#[test]
fn cli_missing_db_memory_consolidate() {
    assert_missing_db_guard(&["memory", "consolidate"]);
}

#[test]
fn cli_missing_db_memory_related() {
    assert_missing_db_guard(&["memory", "related", "note:x"]);
}

// ── create-operations create missing --db parent dirs ──────────────────────
//
// `index` / `brain add` MATERIALIZE the database, so a --db pointing into a
// not-yet-existing directory must be created — never fail with the circular
// db_not_found diagnostic ("Run `nestweaver index` to create a database")
// while running index.

#[test]
fn cli_index_creates_missing_db_parent_dirs() {
    let dir = tempfile::tempdir().unwrap();
    let repo_dir = dir.path().join("repo");
    std::fs::create_dir_all(&repo_dir).unwrap();
    std::fs::write(
        repo_dir.join("main.js"),
        "function greet(name) { return name; }",
    )
    .unwrap();
    let db_path = dir.path().join("missing").join("parent").join("test.lbug");

    nestweaver_cmd()
        .args(["index", "--repo"])
        .arg(&repo_dir)
        .arg("--db")
        .arg(&db_path)
        .assert()
        .success();
    assert!(
        db_path.exists(),
        "index must create the db in a previously missing parent dir"
    );
}

#[test]
fn cli_brain_add_creates_missing_db_parent_dirs() {
    let dir = tempfile::tempdir().unwrap();
    let vault_dir = dir.path().join("vault");
    std::fs::create_dir_all(&vault_dir).unwrap();
    std::fs::write(vault_dir.join("note.md"), "# Hello\n\nworld\n").unwrap();
    let db_path = dir.path().join("missing").join("parent").join("brain.lbug");

    nestweaver_cmd()
        .args(["brain", "add"])
        .arg(&vault_dir)
        .arg("--db")
        .arg(&db_path)
        .assert()
        .success();
    assert!(
        db_path.exists(),
        "brain add must create the db in a previously missing parent dir"
    );
}

// ── --stats is honored by list-repos and search ────────────────────────────

#[test]
fn cli_list_repos_and_search_honor_stats_flag() {
    let dir = tempfile::tempdir().unwrap();
    let repo_dir = dir.path().join("repo");
    let db_path = dir.path().join("test.lbug");
    std::fs::create_dir_all(&repo_dir).unwrap();
    std::fs::write(
        repo_dir.join("main.js"),
        "function greet(name) { return name; }",
    )
    .unwrap();

    nestweaver_cmd()
        .args(["index", "--repo"])
        .arg(&repo_dir)
        .arg("--db")
        .arg(&db_path)
        .assert()
        .success();

    // Both commands must print a "stats:" line (stderr) under --stats,
    // matching the hubs/brain-search pattern.
    nestweaver_cmd()
        .args(["list-repos", "--stats", "--db"])
        .arg(&db_path)
        .assert()
        .success()
        .stderr(contains("stats:"));

    nestweaver_cmd()
        .args(["search", "greet", "--stats", "--db"])
        .arg(&db_path)
        .assert()
        .success()
        .stderr(contains("stats:"));
}

// ── `instance abort-migration` journal recovery ────────────────────────

/// The instance-migration journal lives at `<db>.extensions.migration.json`
/// (see `instance_extension_migration_journal_path` in
/// crates/nestweaver-engine/src/extensions.rs).
fn migration_journal_path(db_path: &std::path::Path) -> std::path::PathBuf {
    let mut path = db_path.as_os_str().to_owned();
    path.push(".extensions.migration.json");
    std::path::PathBuf::from(path)
}

/// Create a scratch DB and leave a syntactically VALID, parseable journal in
/// the `graph_applied` phase — produced by the real engine writer so the
/// version, fingerprint, and operation-id invariants all hold.
fn scratch_db_with_graph_applied_journal(dir: &std::path::Path) -> std::path::PathBuf {
    let db_path = dir.join("test.lbug");
    let store = nestweaver_store::GraphStore::open_or_create(&db_path).unwrap();
    drop(store);
    let mappings = vec![nestweaver_store::InstanceUidRemap {
        source_uid: nestweaver_schema::vault_uid("from", "/tmp/nw-abort-migration-test/vault"),
        destination_uid: nestweaver_schema::vault_uid("to", "/tmp/nw-abort-migration-test/vault"),
    }];
    let migration =
        nestweaver_engine::prepare_instance_extension_migration(&db_path, "from", "to", &mappings)
            .unwrap();
    nestweaver_engine::mark_instance_extension_migration_graph_applied(&db_path, &migration)
        .unwrap();
    db_path
}

#[test]
fn cli_abort_migration_wedged_valid_journal_requires_force() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = scratch_db_with_graph_applied_journal(dir.path());
    let db_arg = db_path.display().to_string();
    let journal_path = migration_journal_path(&db_path);
    assert!(journal_path.exists(), "precondition: journal was written");

    // A graph-applied journal is REFUSED without --force: the graph was
    // already mutated, so aborting would leave it half-migrated.
    nestweaver_cmd()
        .args(["instance", "abort-migration", "--db", &db_arg])
        .assert()
        .code(1)
        .stderr(contains("graph"));
    assert!(
        journal_path.exists(),
        "a refused abort must leave the journal in place"
    );

    // With --force the journal is discarded and the command succeeds.
    nestweaver_cmd()
        .args(["instance", "abort-migration", "--db", &db_arg, "--force"])
        .assert()
        .code(0);
    assert!(
        !journal_path.exists(),
        "--force must remove the wedged journal"
    );
}

#[test]
fn cli_abort_migration_corrupt_journal_force_discards() {
    // A journal that fails to parse carries no trustworthy phase
    // information. Without --force the abort refuses; with --force the corrupt
    // journal is discarded (phase reported as unknown) so the daemon can boot.
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("test.lbug");
    let store = nestweaver_store::GraphStore::open_or_create(&db_path).unwrap();
    drop(store);
    let db_arg = db_path.display().to_string();
    let journal_path = migration_journal_path(&db_path);
    std::fs::write(&journal_path, b"\x00\xff not json at all {{{").unwrap();

    nestweaver_cmd()
        .args(["instance", "abort-migration", "--db", &db_arg])
        .assert()
        .code(1)
        .stderr(contains("--force"));
    assert!(
        journal_path.exists(),
        "a refused abort must leave the corrupt journal in place"
    );

    nestweaver_cmd()
        .args(["instance", "abort-migration", "--db", &db_arg, "--force"])
        .assert()
        .code(0)
        .stderr(contains("Force-discarded an unreadable migration journal"));
    assert!(
        !journal_path.exists(),
        "--force must remove the corrupt journal"
    );
}

// ── release help-text contract ───────────────────────────────────────────
// The unit guard in src/main.rs proves every command and visible arg carries
// *some* help string. These assert that the specific commands shipped in this
// release describe what they actually do, which a presence check cannot.

#[test]
fn cli_help_documents_the_commands_shipped_in_this_release() {
    // (argv, substring the help must contain)
    let cases: &[(&[&str], &str)] = &[
        (&["config", "validate", "--help"], "without creating files"),
        (&["diagnostics", "capabilities", "--help"], "metal"),
        (&["instance", "abort-migration", "--help"], "journal"),
        (&["embed", "--help"], "--force"),
    ];

    for (args, expected) in cases {
        let output = nestweaver_cmd()
            .args(*args)
            .output()
            .unwrap_or_else(|e| panic!("failed to run `{}`: {e}", args.join(" ")));
        assert!(
            output.status.success(),
            "`nestweaver {}` exited {:?}: {}",
            args.join(" "),
            output.status.code(),
            String::from_utf8_lossy(&output.stderr)
        );
        let help = String::from_utf8_lossy(&output.stdout).to_lowercase();
        assert!(
            help.contains(&expected.to_lowercase()),
            "`nestweaver {}` help does not mention {expected:?}. Full help:\n{help}",
            args.join(" ")
        );
    }
}

/// Every direct CLI invocation in the test suite must pin its daemon routing.
///
/// CI exports `NESTWEAVER_NO_DAEMON=1` for the whole job while local runs do
/// not, so an invocation that neither sets nor clears it takes a different code
/// path on each — which is how the embed-preflight test passed locally and
/// failed only on CI.
///
/// This checks each binary-invocation chain individually, not merely whether
/// the file mentions the variable somewhere: the file that carried the bug
/// already pinned routing on 28 other invocations.
///
/// Scoped to invocations that pass `--db`, since daemon routing is only
/// selected for local-database commands — a `server status --url ...` call
/// talks to a remote server over HTTP and has no routing to pin.
#[test]
fn every_cli_invocation_pins_its_daemon_routing() {
    let suite_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests");
    let mut unpinned = Vec::new();

    for entry in std::fs::read_dir(&suite_dir).expect("read tests/") {
        let path = entry.expect("dir entry").path();
        if path.extension().and_then(|e| e.to_str()) != Some("rs") {
            continue;
        }
        let name = path.file_name().unwrap().to_string_lossy().to_string();
        let src = std::fs::read_to_string(&path).expect("read test source");

        // Build the constructor token at runtime so this scanner does not
        // match its own source when it scans tests/cli_test.rs.
        let needle = format!("CARGO_BIN_EXE_{}", "nestweaver");
        for (idx, _) in src.match_indices(needle.as_str()) {
            // Skip mentions inside comments (docs, not invocations).
            let line_start = src[..idx].rfind('\n').map_or(0, |i| i + 1);
            if src[line_start..idx].trim_start().starts_with("//") {
                continue;
            }
            // The builder chain runs from the constructor to whichever
            // terminal call executes it.
            let rest = &src[idx..];
            let end = [
                "\n        .output()",
                "\n        .status()",
                "\n        .assert()",
            ]
            .iter()
            .filter_map(|t| rest.find(t))
            .min()
            .unwrap_or_else(|| rest.len().min(1200));
            let chain = &rest[..end];
            // Only local-database commands select a daemon route.
            if !chain.contains("\"--db\"") {
                continue;
            }
            if !chain.contains("NESTWEAVER_NO_DAEMON") {
                let line = src[..idx].matches('\n').count() + 1;
                unpinned.push(format!("{name}:{line}"));
            }
        }
    }

    unpinned.sort();
    assert!(
        unpinned.is_empty(),
        "these CLI invocations do not pin daemon routing — set \
         .env(\"NESTWEAVER_NO_DAEMON\", \"1\") for the direct path, or \
         .env_remove(\"NESTWEAVER_NO_DAEMON\") for the daemon path: {unpinned:?}"
    );
}

/// Bypass requests (`NESTWEAVER_NO_DAEMON=1` / `NESTWEAVER_ALLOW_NO_DAEMON=1`)
/// are confined to classified files, and the per-file count only goes down
/// (nw-519, first slice: inventory and ratchet).
///
/// A "bypass request" is one line of a top-level `tests/*.rs` file that is not
/// a comment line (`//`, `///`, `//!`) and that sets either bypass variable to
/// `"1"`, i.e. contains `"NESTWEAVER_NO_DAEMON", "1"` or
/// `"NESTWEAVER_ALLOW_NO_DAEMON", "1"`. One line counts once, so the usual
/// `.env(NO_DAEMON, "1").env(ALLOW_NO_DAEMON, "1")` pair counts as two.
/// `env_remove` calls, comment mentions, the `--no-daemon` flag and
/// `tests/support/*` are not counted. The needles are assembled at runtime so
/// this scanner does not match its own source, and the table below holds only
/// file names and numbers.
///
/// Categories:
/// - `ci-control`: the test needs direct-store semantics (corrupt database,
///   repair, crash hooks, the direct leg of a direct-versus-daemon parity
///   check). The bypass is the point and is expected to stay.
/// - `migrate`: local bootstrap debt. Move these onto the private-daemon
///   helpers (`daemon_cmd` / `isolate_nestweaver_cmd` in `daemon_test.rs`).
///
/// The ceiling is a ratchet in both directions: a count above the ceiling, an
/// unlisted file or a stale entry fails; a count below the ceiling also fails
/// until the ceiling is lowered, so the numbers only ever go down. On any
/// failure the message prints the full current table in copy-paste form.
#[test]
fn bypass_requests_are_confined_to_classified_files() {
    // (file, category, max count, one-line rationale)
    const TABLE: &[(&str, &str, usize)] = &[
        // Direct leg of the direct-versus-daemon parity matrix.
        ("parity_test.rs", "ci-control", 14),
        // Corrupt-WAL and repair rows need the direct store.
        ("error_remedy_test.rs", "ci-control", 2),
        // Rebuild-worker crash/retry hooks run against the direct store.
        ("publication_creation_test.rs", "ci-control", 8),
        // Fixture bootstrap through the bypass; move to a private daemon.
        ("ready_regression_test.rs", "migrate", 14),
        // Index helper only; smallest migration.
        ("ci_integration_test.rs", "migrate", 2),
        // Index and serve helpers bootstrap through the bypass.
        ("server_test.rs", "migrate", 50),
        // Daemon tests that still bootstrap or compare through the bypass.
        ("daemon_test.rs", "migrate", 8),
        // `nestweaver_cmd()` pins the bypass for every test that uses it.
        ("cli_test.rs", "migrate", 67),
    ];

    // The count is textual and recognises only the one-line spelling
    // `"NESTWEAVER_X", "1"` in top-level `tests/*.rs` files. A call wrapped
    // across lines, a constant holding the variable name, `tests/helpers/` and
    // per-crate test directories are not seen, so keep new bypass requests in
    // that one-line form.
    let needles: Vec<String> = ["NO_DAEMON", "ALLOW_NO_DAEMON"]
        .iter()
        .map(|var| format!("\"NESTWEAVER_{var}\", \"1\""))
        .collect();

    let suite_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests");
    let mut counts: std::collections::BTreeMap<String, usize> = std::collections::BTreeMap::new();
    for entry in std::fs::read_dir(&suite_dir).expect("read tests/") {
        let path = entry.expect("dir entry").path();
        if path.extension().and_then(|e| e.to_str()) != Some("rs") {
            continue;
        }
        let name = path.file_name().unwrap().to_string_lossy().to_string();
        let src = std::fs::read_to_string(&path).expect("read test source");
        let n = src
            .lines()
            .filter(|l| !l.trim_start().starts_with("//"))
            .filter(|l| needles.iter().any(|needle| l.contains(needle.as_str())))
            .count();
        if n > 0 {
            counts.insert(name, n);
        }
    }

    let mut problems = Vec::new();
    for (file, count) in &counts {
        match TABLE.iter().find(|(f, _, _)| f == file) {
            None => problems.push(format!(
                "tests/{file} has {count} bypass request(s) but is not in the table. \
                 Use the private-daemon helpers instead; if it genuinely needs direct-store \
                 semantics, add it as `ci-control` with a rationale and justify it in review."
            )),
            Some((_, _, max)) if count > max => problems.push(format!(
                "tests/{file} now has {count} bypass request(s); the allowed count is {max}. \
                 Migrate the new test to the private-daemon helpers, or justify raising the \
                 ceiling in review."
            )),
            Some((_, _, max)) if count < max => problems.push(format!(
                "tests/{file} now has {count} bypass request(s), below the ceiling of {max}. \
                 Lower its ceiling to {count} so the count only goes down."
            )),
            Some(_) => {}
        }
    }
    for (file, _, max) in TABLE {
        if !counts.contains_key(*file) {
            problems.push(format!(
                "tests/{file} is in the table (ceiling {max}) but has no bypass requests; \
                 remove the entry."
            ));
        }
    }

    let current: String = counts
        .iter()
        .map(|(file, count)| {
            let category = TABLE
                .iter()
                .find(|(f, _, _)| f == file)
                .map_or("CATEGORY", |(_, c, _)| *c);
            format!("        (\"{file}\", \"{category}\", {count}),\n")
        })
        .collect();
    assert!(
        problems.is_empty(),
        "bypass-request ratchet:\n- {}\n\nCurrent table (copy into TABLE; give new files a category \
         and a rationale comment):\n{current}",
        problems.join("\n- ")
    );
}

// ── text/JSON honesty parity ─────────────────────────────────────────────
//
// The engine computes caveats correctly; the failures this guards against are
// text renderers that DROP them. Six separate findings in the v2.7.0 CLI sweep
// were this one defect (nw-097, nw-107, nw-110, nw-111), so the class needs an
// enforced contract rather than six point fixes.
//
// The rule: if --json reports a caveat, the human output must say so too.
// A caller reading a terminal must not be told less than a caller parsing JSON.

/// Build a throwaway indexed repo and return (tempdir, db path).
fn honesty_fixture() -> (tempfile::TempDir, String) {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("repo");
    std::fs::create_dir_all(repo.join("src")).unwrap();
    std::fs::write(
        repo.join("src/lib.js"),
        "export function alpha() { return beta(); }\nexport function beta() { return 1; }\n",
    )
    .unwrap();
    std::fs::write(
        repo.join("src/lib.test.js"),
        "import { alpha } from './lib';\ntest('alpha', () => { alpha(); });\n",
    )
    .unwrap();

    let db = dir.path().join("honesty.lbug").display().to_string();
    nestweaver_cmd()
        .args(["index", "--repo", &repo.display().to_string(), "--db", &db])
        .assert()
        .success();
    (dir, db)
}

/// `affected-tests` must not print a clean zero while privately recommending a
/// full suite (nw-107).
#[test]
fn affected_tests_text_surfaces_status_warning_and_recommendation() {
    let (_dir, db) = honesty_fixture();

    // A path that resolves to no indexed symbols — the analysis is degraded,
    // and the JSON path says so.
    let args = ["affected-tests", "--files", "zzz/not/real.js", "--db", &db];

    let json_out = nestweaver_cmd().args(args).arg("--json").output().unwrap();
    let json: serde_json::Value =
        serde_json::from_slice(&json_out.stdout).expect("affected-tests --json must be valid JSON");

    // Only assert parity when the JSON actually reports a caveat; if the
    // analysis came back complete there is nothing for text to surface, and a
    // test that asserted otherwise would be testing the fixture, not the code.
    let status = json.get("status").and_then(|v| v.as_str()).unwrap_or("");
    if status == "complete" {
        return;
    }

    let text_out = nestweaver_cmd().args(args).output().unwrap();
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&text_out.stdout),
        String::from_utf8_lossy(&text_out.stderr)
    )
    .to_lowercase();

    assert!(
        text.contains(status),
        "--json reported status {status:?} but the text output never mentions it. \
         A developer sees a clean result while the tool privately knows the \
         selection is incomplete.\n\n{text}"
    );

    if let Some(rec) = json.get("recommendation").and_then(|v| v.as_str())
        && rec == "run-full-suite"
    {
        assert!(
            text.contains("full suite"),
            "--json recommends running the full suite; the text output must say so — \
             this is the command where the cost of silence is skipped tests.\n\n{text}"
        );
    }

    if let Some(notes) = json.get("notifications").and_then(|v| v.as_array())
        && !notes.is_empty()
    {
        assert!(
            text.contains("warning") || text.contains("not assessed"),
            "--json carries {} notification(s) that text never shows.\n\n{text}",
            notes.len()
        );
    }
}

/// `regex-search` must not report "No matches" when it merely ran out of budget
/// (nw-097, nw-111). A genuine empty result must still read cleanly.
#[test]
fn regex_search_text_distinguishes_no_matches_from_budget_exhaustion() {
    let (_dir, db) = honesty_fixture();

    // Genuine miss: a pattern that truly is not present.
    let miss = nestweaver_cmd()
        .args([
            "regex-search",
            "zzqq_definitely_absent_pattern_41",
            "--db",
            &db,
            "--max-millis",
            "60000",
        ])
        .output()
        .unwrap();
    let miss_text = String::from_utf8_lossy(&miss.stdout).to_lowercase();
    assert!(
        miss_text.contains("no matches"),
        "a genuine miss should still read as a plain no-match: {miss_text}"
    );
    assert!(
        !miss_text.contains("budget"),
        "a genuine miss must NOT warn about the budget — crying wolf on every \
         empty result is how a real truncation warning gets ignored: {miss_text}"
    );

    // Budget exhaustion: assert parity only if the engine actually reports it,
    // since a tiny fixture may complete within any budget.
    let args = ["regex-search", "alpha", "--db", &db, "--max-millis", "1"];
    let json_out = nestweaver_cmd().args(args).arg("--json").output().unwrap();
    let json: serde_json::Value =
        serde_json::from_slice(&json_out.stdout).expect("regex-search --json must be valid JSON");
    let truncated = json
        .get("truncated")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let empty = json
        .get("results")
        .and_then(|v| v.as_array())
        .is_some_and(|a| a.is_empty());
    if !(truncated && empty) {
        return;
    }

    let text_out = nestweaver_cmd().args(args).output().unwrap();
    let text = String::from_utf8_lossy(&text_out.stdout).to_lowercase();
    assert!(
        text.contains("budget") || text.contains("cut short") || text.contains("truncat"),
        "--json reported truncated:true with zero results, but text printed a bare \
         no-match — an actively false claim that matches do not exist.\n\n{text}"
    );
}

/// A read-only command must never report success for a database that isn't there.
///
/// nw-106: `list-projects` swallowed the store-open error on the daemon path and
/// returned `{"materialized": []}` at exit 0, so a missing database was
/// indistinguishable from "no projects defined" — and text mode suggested adding
/// `[[projects]]` to a config, an actively wrong remedy. A CI gate or agent reads
/// "zero projects" and proceeds on a false premise.
#[test]
fn list_projects_fails_on_a_missing_database() {
    let missing = "/nonexistent/dir/definitely-not-here.lbug";

    for extra in [vec![], vec!["--json"]] {
        let output = nestweaver_cmd()
            .args(["list-projects", "--db", missing])
            .args(&extra)
            .output()
            .unwrap();

        assert!(
            !output.status.success(),
            "list-projects must exit non-zero for a missing --db (mode {extra:?}); \
             17 of 18 comparable commands already do"
        );

        let stderr = String::from_utf8_lossy(&output.stderr).to_lowercase();
        assert!(
            stderr.contains("not found") || stderr.contains("db_not_found"),
            "the error must name the real problem — a missing database — rather than \
             leaking a raw store error or suggesting a config change: {stderr}"
        );
        assert!(
            !String::from_utf8_lossy(&output.stdout).contains("materialized"),
            "no result payload should be emitted for a database that does not exist"
        );
    }
}

/// `daemon gc` must not require a database.
///
/// Omitting `--db` sweeps globally, sparing live instances by ownership proof
/// (write lock, pidfile lock) rather than by matching a database path.
/// `--db PATH` scopes the sweep to that instance. Requiring `--db` made the
/// one command whose purpose is cleaning up after databases that no longer
/// exist refuse to run without naming one that does, and contradicted its
/// own `--help`, which lists `--db` as optional with no default.
#[test]
fn daemon_gc_runs_without_a_database() {
    // `gc` is DESTRUCTIVE: it sweeps orphaned per-instance directories under the
    // state root, the runtime root and the /tmp socket-fallback root. Run
    // unisolated it would operate on the developer's (or the CI runner's) real
    // roots and could reclaim a concurrently-running daemon's directories — the
    // exact class of interference that shows up elsewhere as a vanished socket.
    //
    // Point all three roots at one scratch tree, which is the same isolation
    // `daemon_test.rs` uses and which `NESTWEAVER_SOCK_FALLBACK_DIR` exists for.
    let scratch = tempfile::tempdir().expect("scratch dir");
    let output = nestweaver_cmd()
        .args(["daemon", "gc"])
        .env_remove("NESTWEAVER_DB")
        .env("XDG_STATE_HOME", scratch.path().join("state"))
        .env("XDG_RUNTIME_DIR", scratch.path().join("runtime"))
        .env(
            "NESTWEAVER_SOCK_FALLBACK_DIR",
            scratch.path().join("fallback"),
        )
        .output()
        .expect("daemon gc must run");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !stderr.contains("No database path provided"),
        "daemon gc must not demand a database it never reads; got: {stderr}"
    );
    assert!(
        output.status.success(),
        "daemon gc must succeed with no --db and no NESTWEAVER_DB; stderr: {stderr}"
    );
}

/// The help text is the contract the previous behaviour broke, so pin it: if
/// `--db` ever becomes genuinely required here, the help must say so.
#[test]
fn daemon_gc_help_presents_db_as_optional() {
    let scratch = tempfile::tempdir().expect("scratch dir");
    let output = nestweaver_cmd()
        .args(["daemon", "gc", "--help"])
        .env("XDG_STATE_HOME", scratch.path().join("state"))
        .env("XDG_RUNTIME_DIR", scratch.path().join("runtime"))
        .env(
            "NESTWEAVER_SOCK_FALLBACK_DIR",
            scratch.path().join("fallback"),
        )
        .output()
        .expect("daemon gc --help must run");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("--db"), "help must mention --db");
    assert!(
        !stdout.contains("required"),
        "daemon gc --help presents --db as optional; keep behaviour and help in step"
    );
}

/// `daemon gc --db PATH` reaps only that instance's orphaned dirs.
#[test]
fn daemon_gc_db_reaps_only_that_instance() {
    let scratch = tempfile::tempdir().expect("scratch dir");
    let db_a = scratch.path().join("a.lbug");
    let db_b = scratch.path().join("b.lbug");
    let id_a = nestweaver_daemon::instance_id_from_db_path(&db_a);
    let id_b = nestweaver_daemon::instance_id_from_db_path(&db_b);
    let state = scratch.path().join("state");
    let runtime = scratch.path().join("runtime");
    let fallback = scratch.path().join("fallback");
    for (name, db) in [(&id_a, db_a.as_path()), (&id_b, db_b.as_path())] {
        let dir = state.join("nestweaver").join(name);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("daemon.log"),
            format!(
                "[daemon] starting for {} (instance label-{name})\n",
                db.display()
            ),
        )
        .unwrap();
        std::fs::create_dir_all(runtime.join("nestweaver").join(name)).unwrap();
        std::fs::create_dir_all(fallback.join(name)).unwrap();
    }

    let output = nestweaver_cmd()
        .args(["daemon", "gc", "--db"])
        .arg(&db_a)
        .env_remove("NESTWEAVER_DB")
        .env("XDG_STATE_HOME", &state)
        .env("XDG_RUNTIME_DIR", &runtime)
        .env("NESTWEAVER_SOCK_FALLBACK_DIR", &fallback)
        .output()
        .expect("daemon gc --db must run");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "daemon gc --db must succeed; stderr: {stderr}"
    );
    assert!(
        !state.join("nestweaver").join(&id_a).exists(),
        "scoped gc must reap the named instance"
    );
    assert!(
        state.join("nestweaver").join(&id_b).exists(),
        "scoped gc must leave other instances alone"
    );
}

/// nw-785. `daemon gc --dry-run` previews every sweep and changes nothing:
/// it lists would-remove, keep and unidentified entries with reasons, no
/// longer says the sweeps were skipped, and leaves the whole scratch tree
/// (contents, mtimes and modes, including no new runtime directory)
/// identical.
///
/// Route: runs the CLI binary directly (`daemon gc` never goes through the
/// daemon), so it behaves the same with and without the `ci-direct-tests`
/// feature. Every root, `HOME` and the authority registry are scratch.
/// Debug builds only: a release build ignores `NESTWEAVER_AUTHORITY_DIR` and
/// would read the real registry.
#[cfg(all(unix, debug_assertions))]
#[test]
fn daemon_gc_dry_run_previews_every_sweep_and_changes_nothing() {
    use std::os::unix::fs::PermissionsExt;

    fn snapshot(
        root: &std::path::Path,
    ) -> std::collections::BTreeMap<std::path::PathBuf, (Option<Vec<u8>>, std::time::SystemTime, u32)>
    {
        fn walk(
            dir: &std::path::Path,
            out: &mut std::collections::BTreeMap<
                std::path::PathBuf,
                (Option<Vec<u8>>, std::time::SystemTime, u32),
            >,
        ) {
            for entry in std::fs::read_dir(dir).unwrap().flatten() {
                let path = entry.path();
                let meta = std::fs::symlink_metadata(&path).unwrap();
                let bytes = (!meta.is_dir()).then(|| std::fs::read(&path).unwrap_or_default());
                out.insert(
                    path.clone(),
                    (bytes, meta.modified().unwrap(), meta.permissions().mode()),
                );
                if meta.is_dir() {
                    walk(&path, out);
                }
            }
        }
        let mut out = std::collections::BTreeMap::new();
        let meta = std::fs::symlink_metadata(root).unwrap();
        out.insert(
            root.to_path_buf(),
            (None, meta.modified().unwrap(), meta.permissions().mode()),
        );
        walk(root, &mut out);
        out
    }

    // The recorded database paths must exercise the non-temporary GC policy.
    let scratch = tempfile::tempdir_in("/var/tmp").expect("non-temp scratch dir");
    let state = scratch.path().join("state");
    let runtime = scratch.path().join("runtime");
    let fallback = scratch.path().join("fallback");
    let home = scratch.path().join("home");
    let authority = scratch.path().join("authority");
    for dir in [&state, &runtime, &fallback, &home, &authority] {
        std::fs::create_dir_all(dir).unwrap();
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    let seed = |id: &str, boot: Option<&str>| {
        let dir = state.join("nestweaver").join(id);
        std::fs::create_dir_all(&dir).unwrap();
        let log = match boot {
            Some(db) => format!("[daemon] starting for {db} (instance label-{id})\n"),
            None => "rotated away\n".to_string(),
        };
        std::fs::write(dir.join("daemon.log"), log).unwrap();
    };
    let deleted_db = scratch.path().join("deleted.lbug");
    let unavailable_db = scratch.path().join("offline").join("brain.lbug");
    seed("aaaaaaaa", Some(deleted_db.to_str().unwrap()));
    seed("bbbbbbbb", Some("/bin/sh"));
    seed("cccccccc", None);
    seed("dddddddd", Some(unavailable_db.to_str().unwrap()));

    let before = snapshot(scratch.path());
    let output = nestweaver_cmd()
        .args(["daemon", "gc", "--dry-run"])
        .env_remove("NESTWEAVER_DB")
        .env_remove("TMPDIR")
        .env("HOME", &home)
        .env("XDG_STATE_HOME", &state)
        .env("XDG_RUNTIME_DIR", &runtime)
        .env("NESTWEAVER_SOCK_FALLBACK_DIR", &fallback)
        .env("NESTWEAVER_AUTHORITY_DIR", &authority)
        .output()
        .expect("daemon gc --dry-run must run");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "dry run must succeed; stdout: {stdout}; stderr: {stderr}"
    );
    assert!(
        stdout.contains("would remove: aaaaaaaa (database is gone and its write lock is free"),
        "{stdout}"
    );
    assert!(
        stdout.contains("spare: dddddddd (database location unavailable"),
        "{stdout}"
    );
    assert!(stdout.contains("keep: bbbbbbbb"), "{stdout}");
    assert!(stdout.contains("unidentified: cccccccc"), "{stdout}");
    assert!(
        !stdout.contains("sweeps skipped") && !stdout.contains("sweeps are not part"),
        "the dry run no longer skips sweeps: {stdout}"
    );
    assert_eq!(
        snapshot(scratch.path()),
        before,
        "a dry run must change nothing, including creating no runtime directory"
    );
}

/// nw-1114. A registry root that is not private is a warning for the real
/// `daemon gc` (exit 0), and the dry run previews the same sweep, so it warns
/// the same way and exits 0 rather than failing.
///
/// Route: the CLI binary directly (`daemon gc` never goes through the daemon).
/// Every root, `HOME` and the registry are scratch. Debug builds only: a
/// release build ignores `NESTWEAVER_AUTHORITY_DIR`.
#[cfg(all(unix, debug_assertions))]
#[test]
fn daemon_gc_dry_run_warns_about_a_non_private_registry_and_exits_zero() {
    use std::os::unix::fs::PermissionsExt;

    let scratch = tempfile::tempdir().expect("scratch dir");
    let state = scratch.path().join("state");
    let runtime = scratch.path().join("runtime");
    let fallback = scratch.path().join("fallback");
    let home = scratch.path().join("home");
    let authority = scratch.path().join("authority");
    for dir in [&state, &runtime, &fallback, &home, &authority] {
        std::fs::create_dir_all(dir).unwrap();
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    std::fs::set_permissions(&authority, std::fs::Permissions::from_mode(0o777)).unwrap();

    let run = |extra: &[&str]| {
        let mut args = vec!["daemon", "gc"];
        args.extend_from_slice(extra);
        nestweaver_cmd()
            .args(args)
            .env_remove("NESTWEAVER_DB")
            .env("HOME", &home)
            .env("XDG_STATE_HOME", &state)
            .env("XDG_RUNTIME_DIR", &runtime)
            .env("NESTWEAVER_SOCK_FALLBACK_DIR", &fallback)
            .env("NESTWEAVER_AUTHORITY_DIR", &authority)
            .output()
            .expect("daemon gc must run")
    };
    let dry = run(&["--dry-run"]);
    let real = run(&[]);
    let dry_err = String::from_utf8_lossy(&dry.stderr);
    let real_err = String::from_utf8_lossy(&real.stderr);
    assert!(real.status.success(), "real run: {real_err}");
    assert!(
        real_err.contains("authority registry not swept"),
        "the real run warns: {real_err}"
    );
    assert!(
        dry.status.success(),
        "the dry run must exit 0 like the real run; stderr: {dry_err}"
    );
    assert!(
        dry_err.contains("authority registry not swept"),
        "the dry run carries the same warning: {dry_err}"
    );
}

/// nw-246 (second hole), direct route: the ambiguity refusal must be
/// REACHABLE.
///
/// `resolve_instance_id_for_db` returned the recorded identity before ever
/// consulting `observed_instance_ids`, which made the refusal below dead code
/// for any database that has a record. `ensure_data_instance_id` runs on every
/// repo index and never replaces an existing value, so that is every database
/// created or indexed under 8.0.0 — only a pre-nw-246 database could reach a
/// refusal the runbook promises for everyone.
///
/// The sequence is entirely supported behaviour, which is what makes it bad:
/// two STATED indexes pass by design (instance switching is a feature), and
/// leave a database holding two instances whose record still names the first.
/// A config-less index then adopted that record and silently re-keyed the
/// repo — the nw-246 fork, produced by the guard meant to prevent it.
///
/// Reverting the ordering leaves the whole suite green without this test. That
/// is why it exists.
#[test]
fn a_recorded_identity_does_not_mask_an_ambiguous_database() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("test.lbug");

    let mut repos = Vec::new();
    for name in ["first", "second", "third"] {
        let repo = dir.path().join(name);
        std::fs::create_dir_all(&repo).unwrap();
        let git = |args: &[&str]| {
            let status = StdCommand::new("git")
                .args(args)
                .current_dir(&repo)
                .status()
                .expect("git failed to spawn");
            assert!(status.success(), "git {args:?} failed");
        };
        git(&["init"]);
        git(&["config", "user.email", "test@test.com"]);
        git(&["config", "user.name", "Test"]);
        std::fs::write(repo.join("a.js"), format!("function {name}() {{}}")).unwrap();
        git(&["add", "a.js"]);
        git(&["commit", "-m", "init"]);
        repos.push(repo);
    }

    // Two STATED indexes. Both must succeed — instance switching is a
    // supported operation, and a guard that refused these would have retired
    // the capability rather than closed the hole.
    for (repo, instance) in [(&repos[0], "one"), (&repos[1], "two")] {
        nestweaver_cmd()
            .args([
                "index",
                "--repo",
                &repo.display().to_string(),
                "--db",
                &db_path.display().to_string(),
                "--instance",
                instance,
            ])
            .assert()
            .success();
    }

    // Now the database holds two instances and its record names "one". A
    // config-less index has no safe default.
    let refused = nestweaver_cmd()
        .args([
            "index",
            "--repo",
            &repos[2].display().to_string(),
            "--db",
            &db_path.display().to_string(),
        ])
        .output()
        .unwrap();
    assert!(
        !refused.status.success(),
        "a config-less index against a database holding two instances must be \
         refused; adopting the recorded one silently re-keys the repo"
    );
    let stderr = flatten_miette(&refused.stderr);
    assert!(
        stderr.contains("one") && stderr.contains("two"),
        "the refusal must name the instances it found:\n{stderr}"
    );

    // Counterweight: stating an instance still resolves it. Without this, the
    // refusal is indistinguishable from an index that has stopped working.
    nestweaver_cmd()
        .args([
            "index",
            "--repo",
            &repos[2].display().to_string(),
            "--db",
            &db_path.display().to_string(),
            "--instance",
            "one",
        ])
        .assert()
        .success();
}

/// nw-246 (third hole): `nestweaver index` must actually RECORD the instance.
///
/// `ensure_data_instance_id`'s only caller was
/// `index_directory_with_store_inner`, which is not the funnel the CLI index
/// reaches — the CLI goes through `index_into_store_with_write_gate`. So the
/// call ran on no real path, `data_instance_id()` returned `None` for every
/// database, and the mint-once mechanism the whole item rests on was inert.
///
/// Nothing failed visibly, which is why it survived: `resolve_instance_id_for_db`
/// falls back to inferring the instance from existing UIDs, and inference gives
/// the same answer as the record in every single-instance case. The two only
/// disagree where it matters — and there, silence looked like agreement.
///
/// Asserted against the store directly because the record has no CLI surface;
/// `brain status` reports OBSERVED instances, which is the fallback, not this.
#[test]
fn indexing_records_the_data_instance_id() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("test.lbug");
    let repo = dir.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    let git = |args: &[&str]| {
        let status = StdCommand::new("git")
            .args(args)
            .current_dir(&repo)
            .status()
            .expect("git failed to spawn");
        assert!(status.success(), "git {args:?} failed");
    };
    git(&["init"]);
    git(&["config", "user.email", "test@test.com"]);
    git(&["config", "user.name", "Test"]);
    std::fs::write(repo.join("a.js"), "function hello() {}").unwrap();
    git(&["add", "a.js"]);
    git(&["commit", "-m", "init"]);

    nestweaver_cmd()
        .args([
            "index",
            "--repo",
            &repo.display().to_string(),
            "--db",
            &db_path.display().to_string(),
            "--instance",
            "recorded-one",
        ])
        .assert()
        .success();

    let store = nestweaver_store::GraphStore::open_read_only(&db_path).unwrap();
    assert_eq!(
        store.data_instance_id().unwrap().as_deref(),
        Some("recorded-one"),
        "an index must record the instance its data belongs to; without it the \
         database can only ever INFER its identity from existing UIDs, and the \
         inference agrees with the record in exactly the cases where neither \
         matters"
    );
}

/// `nestweaver` with no daemon-bypass permit: the commands below refuse or
/// answer before any store or daemon is touched.
fn plain_cmd() -> Command {
    let mut cmd = Command::cargo_bin("nestweaver").unwrap();
    cmd.env("NESTWEAVER_DIAGNOSTIC_WIDTH", "1000")
        .env_remove("NESTWEAVER_NO_DAEMON")
        .env_remove("NESTWEAVER_ALLOW_NO_DAEMON");
    cmd
}

/// Usage mistakes exit 64 (`EX_USAGE`), never 1: a missing change source, a
/// misspelled `--format`/`--min-severity`, `list-features` without
/// `--config` (as `list-links` already did) and a bare `interactions show`.
#[test]
fn usage_mistakes_exit_64() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("absent.lbug").display().to_string();
    for args in [
        vec!["pre-push-impact", "--db", &db],
        vec!["pre-push-impact", "--local-changes", "--format", "xml"],
        vec![
            "pre-push-impact",
            "--local-changes",
            "--min-severity",
            "fatal",
        ],
        vec!["list-features"],
        vec!["interactions", "show", "--db", &db],
    ] {
        plain_cmd().args(&args).assert().code(64);
    }
    plain_cmd()
        .args(["pre-push-impact", "--db", &db])
        .assert()
        .stderr(contains("--local-changes or --diff is required"));
}

/// Files changed with no symbol-level change is not "no local changes".
#[test]
fn pre_push_impact_says_files_changed_without_symbol_changes() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path();
    let git = |args: &[&str]| {
        let status = StdCommand::new("git")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .args(["-c", "user.email=t@example.com", "-c", "user.name=T"])
            .args(["-c", "commit.gpgsign=false"])
            .args(args)
            .current_dir(repo)
            .status()
            .unwrap();
        assert!(status.success(), "git {args:?}");
    };
    git(&["init", "-q"]);
    std::fs::write(repo.join("README.md"), "one\n").unwrap();
    git(&["add", "README.md"]);
    git(&["commit", "-q", "-m", "init"]);

    plain_cmd()
        .args(["pre-push-impact", "--local-changes", "--repo"])
        .arg(repo)
        .assert()
        .success()
        .stdout(contains("No local changes detected."));

    std::fs::write(repo.join("README.md"), "two\n").unwrap();
    plain_cmd()
        .args(["pre-push-impact", "--local-changes", "--repo"])
        .arg(repo)
        .assert()
        .success()
        .stdout(
            contains("1 file(s) changed, but no symbol-level changes")
                .and(contains("No local changes detected.").not()),
        );
}

/// nw-268: `pre-push-impact --max-depth` is bounded at parse time.
///
/// It had no `value_parser`, so a mistyped `--max-depth 100000` arrived as a
/// real instruction and became an unbounded transitive graph walk. The gRPC
/// half accepted whatever it was sent, while its own sibling traversal
/// (`remaining_depth`) had clamped at 64 all along — two limits, one absent.
///
/// Asserts WHICH error, not merely that the command failed. My first version
/// checked only a non-zero exit and passed with the bound removed, because
/// `pre-push-impact` without `--local-changes` or `--diff` already exits
/// non-zero for an unrelated reason. A refusal is only evidence when it is the
/// refusal you asked for.
#[test]
fn pre_push_impact_depth_is_bounded_at_parse_time() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("test.lbug");
    drop(nestweaver_store::GraphStore::open_or_create(&db_path).unwrap());

    let depth_error = |depth: &str| -> String {
        let out = nestweaver_cmd()
            .args([
                "pre-push-impact",
                "--db",
                &db_path.display().to_string(),
                "--max-depth",
                depth,
            ])
            .output()
            .unwrap();
        assert!(
            !out.status.success(),
            "`--max-depth {depth}` unexpectedly succeeded"
        );
        String::from_utf8_lossy(&out.stderr).to_lowercase()
    };

    // Past the ceiling: a PARSE error naming the range.
    let past = depth_error("100000");
    assert!(
        past.contains("invalid value") || past.contains("not in"),
        "an out-of-range --max-depth must be refused by the parser, naming the \
         range — not accepted and turned into an unbounded walk:\n{past}"
    );

    // The counterweight: an in-range depth must get PAST parsing. It still
    // fails, on the missing `--local-changes`/`--diff` — which is exactly the
    // error that made the naive version of this test vacuous, so asserting it
    // here is what proves the two cases are distinguishable at all.
    let ok = depth_error("8");
    assert!(
        ok.contains("--local-changes") || ok.contains("--diff"),
        "a depth within the bound must parse and fail later, on the missing \
         change source:\n{ok}"
    );

    // The boundary, as LITERALS. Deriving these from the constant would make
    // the test agree with whatever the constant says.
    let at_limit = depth_error("64");
    assert!(
        at_limit.contains("--local-changes") || at_limit.contains("--diff"),
        "64 is the documented ceiling and must parse:\n{at_limit}"
    );
    let past_limit = depth_error("65");
    assert!(
        past_limit.contains("invalid value") || past_limit.contains("not in"),
        "65 is past the documented ceiling and must be refused by the parser:\n{past_limit}"
    );
}

/// nw-269 / nw-277: this is the COUNTERWEIGHT half, and it is named for what
/// it actually asserts.
///
/// It was called `an_unreadable_count_is_never_rendered_as_zero`, which is not
/// what it does: a per-vault `list_notes` failure cannot be provoked from the
/// CLI without corrupting a store mid-run, so this only ever exercised the
/// readable case. A test whose NAME claims the guarantee while its body checks
/// the opposite direction is worse than no test — it answers the question for
/// anyone who greps for it.
///
/// The guarantee itself is pinned by value in
/// `optional_count_rendering_tests::unknown_and_zero_do_not_render_alike`,
/// which asserts both directions against the shared renderer. This one earns
/// its place as the other half of that pair: a renderer that called EVERYTHING
/// unavailable would satisfy the unit test's "unknown != zero" assertion and
/// fail here.
#[test]
fn a_readable_database_reports_real_counts_not_unavailable() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("test.lbug");
    drop(nestweaver_store::GraphStore::open_or_create(&db_path).unwrap());

    // A vault with genuinely nothing in it must still say "0 notes" — the
    // counterweight. Without it, a renderer that called EVERYTHING unavailable
    // would pass the assertion that matters.
    let output = nestweaver_cmd()
        .args(["brain", "status", "--db", &db_path.display().to_string()])
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success(),
        "brain status on an empty database must succeed:\n{stdout}"
    );
    assert!(
        !stdout.contains("unavailable (could not be read"),
        "a database that reads fine must report real counts, not unavailable:\n{stdout}"
    );
}

/// nw-270: `summary --json` must disclose the symbol cap.
///
/// `SymbolSummaries` carries `matched_total` and `capped` — its own doc says
/// "so callers can report honest truncation" — and this caller kept only
/// `summaries`. `truncated` was then computed against the ALREADY-CAPPED
/// length, so a 500-of-N answer reported `total: 500, truncated: false`. The
/// cap was invisible in exactly the field that exists to disclose it.
///
/// Needs a corpus larger than `DEFAULT_SYMBOL_SUMMARY_CAP` (500) for the cap
/// to bind at all — a smaller fixture cannot distinguish the states and the
/// test would pass either way.
#[test]
fn summary_json_discloses_the_symbol_cap() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("test.lbug");
    let repo = dir.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();

    let mut src = String::new();
    for i in 0..640 {
        src.push_str(&format!("export function fn{i}() {{ return {i}; }}\n"));
    }
    std::fs::write(repo.join("many.js"), src).unwrap();
    let git = |args: &[&str]| {
        let status = StdCommand::new("git")
            .args(args)
            .current_dir(&repo)
            .status()
            .expect("git failed to spawn");
        assert!(status.success(), "git {args:?} failed");
    };
    git(&["init"]);
    git(&["config", "user.email", "test@test.com"]);
    git(&["config", "user.name", "Test"]);
    git(&["add", "many.js"]);
    git(&["commit", "-m", "init"]);

    nestweaver_cmd()
        .args([
            "index",
            "--repo",
            &repo.display().to_string(),
            "--db",
            &db_path.display().to_string(),
        ])
        .assert()
        .success();

    let output = nestweaver_cmd()
        .args([
            "summary",
            "--db",
            &db_path.display().to_string(),
            "--level",
            "symbol",
            "--token-budget",
            "0",
            "--json",
        ])
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let parsed: serde_json::Value = serde_json::from_str(stdout.trim())
        .unwrap_or_else(|e| panic!("summary --json: {e}\n{}", &stdout[..stdout.len().min(400)]));

    let returned = parsed["returned"].as_u64().expect("returned");
    let total = parsed["total"].as_u64().expect("total");
    let truncated = parsed["truncated"].as_bool().expect("truncated");

    // The counterweight: the cap must actually have bound. If the indexer
    // produced fewer than 500 symbols this proves nothing, and would pass
    // against the unfixed code.
    assert_eq!(
        returned, 500,
        "the fixture must exceed the 500-symbol cap for this to test anything; \
         got {returned} returned of {total}"
    );
    assert!(
        truncated,
        "a capped answer must report truncated: true — reporting false is the \
         defect:\n returned={returned} total={total}"
    );
    assert!(
        total > returned,
        "`total` must count what MATCHED, not what survived the cap; \
         returned == total beside truncated:true is a contradiction \
         (returned={returned}, total={total})"
    );

    // nw-277: the TEXT route must disclose it too. The nw-270 fix reached
    // `--json` and stopped there, leaving the default output — the one most
    // people actually read — showing 500 summaries with nothing saying the
    // rest exist.
    let text = nestweaver_cmd()
        .args([
            "summary",
            "--db",
            &db_path.display().to_string(),
            "--level",
            "symbol",
            "--token-budget",
            "0",
        ])
        .output()
        .unwrap();
    let notice = String::from_utf8_lossy(&text.stderr);
    assert!(
        notice.contains("capped") || notice.contains("showing"),
        "the text route must say the output was capped, not just the JSON \
         one:\n{notice}"
    );
}

/// nw-273: `--refresh-wiki-hours` must REFUSE, not claim to have scheduled
/// something.
///
/// The periodic refresh thread is spawned only on the direct-watcher fallback
/// and reaches the daemon via `DaemonClient::connect`, which autostarts one —
/// and nw-267 gave the direct watcher the write lease, so that autostart now
/// correctly fails. The thread swallowed it into `tracing::warn!`. On the
/// daemon route the thread is never spawned at all. Both routes printed
/// "Wiki refresh scheduled every {h}h" regardless.
///
/// Our own fix produced this: nw-267's blast radius was not traced to the
/// feature sitting beside it.
#[test]
fn refresh_wiki_hours_refuses_rather_than_claiming_to_schedule() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("test.lbug");
    let vault = dir.path().join("vault");
    let repo = dir.path().join("repo");
    std::fs::create_dir_all(&vault).unwrap();
    std::fs::create_dir_all(&repo).unwrap();
    std::fs::write(vault.join("n.md"), "# n\n").unwrap();
    drop(nestweaver_store::GraphStore::open_or_create(&db_path).unwrap());

    let config = dir.path().join("instance.toml");
    std::fs::write(
        &config,
        format!(
            r#"instance_id = "wiki-refusal"
db = "{}"
repos = []

[snapshot_storage]
backend = "local"
path = "/tmp/nestweaver/wiki-refusal/snapshots"

[workspace]
backend = "local"
path = "/tmp/nestweaver/wiki-refusal/workspace"

[inference]
endpoint = "http://localhost:11434"
embedding_model = "nomic-embed-text"
summary_model = "qwen2.5-coder:7b"

[git]
credential_method = "gh"
"#,
            toml_basic_string(&db_path),
        ),
    )
    .unwrap();

    let cfg = config.display().to_string();
    let vault_s = vault.display().to_string();
    let repo_s = repo.display().to_string();
    for (label, args) in [
        (
            "watch",
            vec![
                "watch",
                &repo_s,
                "--config",
                &cfg,
                "--refresh-wiki-hours",
                "6",
            ],
        ),
        (
            "brain watch",
            vec![
                "brain",
                "watch",
                &vault_s,
                "--config",
                &cfg,
                "--refresh-wiki-hours",
                "6",
            ],
        ),
    ] {
        // Timed out deliberately. Without the refusal these commands START A
        // WATCHER and block forever, so a regression would HANG this test
        // rather than fail it — CI would eventually kill the job and report a
        // timeout instead of the assertion that explains why. A test whose
        // failure mode is a hang tells you almost nothing.
        let out = nestweaver_cmd()
            .args(&args)
            .timeout(std::time::Duration::from_secs(20))
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);

        assert!(
            !out.status.success(),
            "`{label} --refresh-wiki-hours` must refuse; it honours nothing.\
             \nstdout:\n{stdout}\nstderr:\n{stderr}"
        );
        assert!(
            stderr.contains("not implemented"),
            "`{label}` must say the flag is not implemented:\n{stderr}"
        );
        assert!(
            stderr.contains("materialize-projects"),
            "`{label}`'s refusal must name the remedy the user can actually \
             run:\n{stderr}"
        );
        // The specific lie this replaces. A refusal that still printed it
        // would be no better than the no-op.
        assert!(
            !stdout.contains("Wiki refresh scheduled")
                && !stderr.contains("Wiki refresh scheduled"),
            "`{label}` must not still claim it scheduled a refresh:\n{stdout}\n{stderr}"
        );
    }
}

/// nw-281: `extensions list` must fail on a missing `--db`, like its siblings.
///
/// It resolved a db path and read the sidecar beside it without ever checking
/// the database existed — so a typo'd `--db` reported "0 annotated node(s)"
/// and exited 0. In an auditing command that is the same defect nw-257 fixed
/// one layer up: a fact about this invocation presented as a fact about the
/// store. 36 other read commands call `require_existing_db`; this one did not.
#[test]
fn extensions_list_refuses_a_database_that_does_not_exist() {
    let dir = tempfile::tempdir().unwrap();
    let missing = dir.path().join("not-created.lbug");

    let refused = nestweaver_cmd()
        .args(["extensions", "list", "--db", &missing.display().to_string()])
        .output()
        .unwrap();
    assert!(
        !refused.status.success(),
        "a missing --db must be an error, not an empty audit"
    );
    assert!(
        !String::from_utf8_lossy(&refused.stdout).contains("annotated node"),
        "and it must not print a count as though it had looked:\n{}",
        String::from_utf8_lossy(&refused.stdout)
    );

    // The counterweight: a database that DOES exist with no sidecar is still
    // a successful, empty audit — that is a real answer, not a failure.
    let present = dir.path().join("real.lbug");
    drop(nestweaver_store::GraphStore::open_or_create(&present).unwrap());
    nestweaver_cmd()
        .args(["extensions", "list", "--db", &present.display().to_string()])
        .assert()
        .success();
}

/// nw-280: the three commands the upgrade runbook names must all accept
/// `--config`.
///
/// `instance-id-migration.md` step 4 — "verify one convention everywhere" —
/// tells a config-driven user to add `--config` to `list-repos`,
/// `list-projects` and `brain list`. The first two took it; `brain list` did
/// not, so the verification step could not be run as written. Dropping the
/// flag doesn't rescue it either: without `--config` the command silently
/// reads `./nestweaver.lbug`, which is the wrong database, and reports a clean
/// result — a verification step that cannot fail.
#[test]
fn every_command_the_upgrade_runbook_names_accepts_a_pinned_config() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("configured.lbug");
    drop(nestweaver_store::GraphStore::open_or_create(&db_path).unwrap());

    let config_path = dir.path().join("instance.toml");
    std::fs::write(
        &config_path,
        format!(
            r#"instance_id = "runbook-parity"
db = "{}"
repos = []

[snapshot_storage]
backend = "local"
path = "/tmp/nestweaver/runbook-parity/snapshots"

[workspace]
backend = "local"
path = "/tmp/nestweaver/runbook-parity/workspace"

[inference]
endpoint = "http://localhost:11434"
embedding_model = "nomic-embed-text"
summary_model = "qwen2.5-coder:7b"

[git]
credential_method = "gh"
"#,
            toml_basic_string(&db_path),
        ),
    )
    .unwrap();

    // Run from somewhere else entirely, so a fallback to `./nestweaver.lbug`
    // cannot succeed by accident — which is the failure mode being guarded.
    let unrelated_cwd = dir.path().join("unrelated-cwd");
    std::fs::create_dir(&unrelated_cwd).unwrap();

    for args in [
        &["list-repos", "--json"][..],
        &["list-projects", "--json"][..],
        &["brain", "list", "--json"][..],
    ] {
        let out = nestweaver_cmd()
            .current_dir(&unrelated_cwd)
            .env_remove("NESTWEAVER_DB")
            .args(args)
            .arg("--config")
            .arg(&config_path)
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            out.status.success(),
            "`{args:?} --config` must work — the upgrade runbook tells users to \
             run exactly this:\n{stderr}"
        );
        // Specifically NOT an unknown-argument rejection, which is how this
        // failed before: a bare non-zero exit would also be produced by a
        // missing database, and the two mean very different things.
        assert!(
            !stderr.contains("unexpected argument"),
            "`{args:?}` must ACCEPT --config, not reject it as unknown:\n{stderr}"
        );
    }
}

// ── nw-284 / S2: a mutating command may infer its source OR its target ────

/// nw-284 / S2. A bare `nestweaver index` — neither source nor target stated —
/// must refuse, because it would otherwise index the current directory into
/// whatever `NESTWEAVER_DB` happens to name. This fired against the production
/// graph during the 8.0.0 post-release hunt (102 files, 2329 symbols, repos
/// 43 -> 44) and exited 0.
///
/// The test owns its environment end to end: cwd is a temp dir, NESTWEAVER_DB
/// is set to a path inside that same temp dir, and no assertion depends on any
/// inherited variable.
#[test]
fn index_refuses_when_neither_repo_nor_db_was_stated() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().join("some-checkout");
    std::fs::create_dir_all(&cwd).unwrap();
    std::fs::write(cwd.join("a.py"), "def f():\n    return 1\n").unwrap();
    let ambient_db = dir.path().join("ambient.lbug");

    nestweaver_cmd()
        .current_dir(&cwd)
        .env("NESTWEAVER_DB", &ambient_db)
        .arg("index")
        .assert()
        .code(64)
        // names the inferred SOURCE
        .stderr(contains(cwd.display().to_string()))
        // names the inferred TARGET and where it came from
        .stderr(contains(ambient_db.display().to_string()))
        .stderr(contains("NESTWEAVER_DB"))
        // offers a remedy that actually discriminates
        .stderr(contains("--repo").and(contains("--db")));

    // The refusal must be total: nothing was written to the ambient target.
    assert!(
        !ambient_db.exists(),
        "a refused index must not create or touch the ambient database"
    );
}

/// The companion half of S2, and the reason the guard is not "make --repo
/// required": stating EITHER end is intent, and must still work.
#[test]
fn index_still_runs_when_only_one_end_was_stated() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().join("some-checkout");
    std::fs::create_dir_all(&cwd).unwrap();
    std::fs::write(cwd.join("a.py"), "def f():\n    return 1\n").unwrap();
    let stated_db = dir.path().join("stated.lbug");
    let ambient_db = dir.path().join("ambient.lbug");

    // Source inferred from cwd, target stated -> allowed.
    nestweaver_cmd()
        .current_dir(&cwd)
        .env("NESTWEAVER_DB", &ambient_db)
        .args(["index", "--db"])
        .arg(&stated_db)
        .assert()
        .success();
    assert!(stated_db.exists());
    assert!(!ambient_db.exists());

    // Target inferred from the environment, source stated -> also allowed.
    let second = dir.path().join("second.lbug");
    nestweaver_cmd()
        .current_dir(dir.path())
        .env("NESTWEAVER_DB", &second)
        .args(["index", "--repo"])
        .arg(&cwd)
        .assert()
        .success();
    assert!(second.exists());
}

/// S2 is a property, not a fix to `index`. `watch` shares the shape
/// byte-for-byte and is strictly worse — it writes for as long as it runs — so
/// it must refuse identically.
#[test]
fn watch_refuses_when_neither_repo_nor_db_was_stated() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().join("some-checkout");
    std::fs::create_dir_all(&cwd).unwrap();
    let ambient_db = dir.path().join("ambient.lbug");

    // Bounded on purpose. Without the guard `watch` does not exit — it starts
    // watching and writes to the ambient database for as long as it runs,
    // which is precisely why this arm is a refusal and not a warning. An
    // unbounded assert here would hang the suite on a regression instead of
    // reporting one.
    nestweaver_cmd()
        .current_dir(&cwd)
        .env("NESTWEAVER_DB", &ambient_db)
        .arg("watch")
        .timeout(std::time::Duration::from_secs(30))
        .assert()
        .code(64)
        .stderr(contains("NESTWEAVER_DB"));
    assert!(!ambient_db.exists());
}

/// `ui --watch` re-indexes continuously and had NO `--repo` flag at all, so
/// its source was not even statable. The flag added by this fix is what makes
/// the guard satisfiable rather than a dead end.
#[test]
fn ui_watch_refuses_a_wholly_inferred_write_and_can_be_corrected() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().join("some-checkout");
    std::fs::create_dir_all(&cwd).unwrap();
    let ambient_db = dir.path().join("ambient.lbug");

    nestweaver_cmd()
        .current_dir(&cwd)
        .env("NESTWEAVER_DB", &ambient_db)
        .args(["ui", "--watch"])
        .assert()
        .code(64)
        .stderr(contains("NESTWEAVER_DB"));

    // The remedy the refusal names must exist on this command.
    nestweaver_cmd()
        .args(["ui", "--help"])
        .assert()
        .success()
        .stdout(contains("--repo"));
}

/// nw-312. The documented exit-code contract is 0 ok / 1 error / 2 not-found /
/// 64 usage, and 8.0.0 specifically split usage errors out so a caller could
/// tell "you asked wrongly" from "it went wrong". An invalid enum value is a
/// usage error, and `--format`/`--scope` were bare `String`s with the legal
/// values enumerated only in prose — so validation happened in the handler and
/// arrived as a generic error, exit 1.
///
/// The internal inconsistency is both the evidence and the counterweight:
/// `--top` on the SAME command is a `usize`, so clap's own parse rejects a bad
/// value and the binary already answers 64. The classification exists; these
/// two arguments took a different route to it.
#[test]
fn export_rejects_an_invalid_enum_as_a_usage_error() {
    let dir = tempfile::tempdir().unwrap();
    let repo_dir = dir.path().join("repo");
    let db_path = dir.path().join("test.lbug");
    std::fs::create_dir_all(&repo_dir).unwrap();
    std::fs::write(
        repo_dir.join("main.js"),
        "export function greet(n) { return n; }",
    )
    .unwrap();
    nestweaver_cmd()
        .args([
            "index",
            "--repo",
            &repo_dir.display().to_string(),
            "--db",
            &db_path.display().to_string(),
        ])
        .assert()
        .success();

    // `--top 0` is the control: a bad value on this same command, already 64.
    for argv in [
        vec!["export", "--format", "bogus"],
        vec!["export", "--scope", "bogus"],
        vec!["export", "--top", "not-a-number"],
    ] {
        let output = nestweaver_cmd()
            .args(&argv)
            .args(["--db", &db_path.display().to_string()])
            .output()
            .unwrap();
        assert_eq!(
            output.status.code(),
            Some(64),
            "{argv:?} exited {:?}; `--top not-a-number` on this same command \
             exits 64, so the classification exists and this path bypassed it.\
             \nstderr:\n{}",
            output.status.code(),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    // Counterweight: every documented value must still be ACCEPTED, or a
    // `value_parser` built from the wrong list would satisfy the above.
    for (format, scope) in [
        ("cypher", "code"),
        ("graphml", "all"),
        ("graphml", "vault"),
        ("mermaid", "code"),
    ] {
        nestweaver_cmd()
            .args([
                "export",
                "--format",
                format,
                "--scope",
                scope,
                "--db",
                &db_path.display().to_string(),
            ])
            .assert()
            .success();
    }

    // nw-360 deliberately supersedes the old semantic-refusal exit 1:
    // individually valid but incompatible argv also exits 64, with its own
    // named diagnostic and remedy. A missing DB proves preflight precedes access.
    let missing_db = dir.path().join("unsupported-pair-must-not-create.lbug");
    assert!(!missing_db.exists());
    let output = nestweaver_cmd()
        .args([
            "export",
            "--format",
            "msgpack",
            "--scope",
            "vault",
            "--db",
            &missing_db.display().to_string(),
        ])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(
        output.status.code(),
        Some(64),
        "argv-only incompatible combinations are usage errors before DB access, \
         per nw-360; stderr:\n{stderr}"
    );
    assert!(
        stderr.contains("export_scope_unsupported"),
        "the valid values must produce the named combination refusal: {stderr}"
    );
    assert!(
        stderr.contains("--format graphml") && stderr.contains("--scope vault"),
        "the remedy must name a supported alternative for this scope: {stderr}"
    );
    assert!(!missing_db.exists(), "argv refusal must not create the DB");
}

/// A read-only `ui` writes nothing, so S2 does not apply to it. Pinned so a
/// later widening of the guard cannot quietly break plain `nestweaver ui`.
#[test]
fn ui_without_watch_is_not_subject_to_the_s2_guard() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().join("some-checkout");
    std::fs::create_dir_all(&cwd).unwrap();
    let ambient_db = dir.path().join("ambient.lbug");

    // Port 0 is refused by the server, so this cannot bind and hang; what
    // matters is only that it is NOT the usage refusal.
    let output = nestweaver_cmd()
        .current_dir(&cwd)
        .env("NESTWEAVER_DB", &ambient_db)
        .args(["ui", "--no-open", "--port", "0"])
        .timeout(std::time::Duration::from_secs(20))
        .output()
        .unwrap();
    assert_ne!(
        output.status.code(),
        Some(64),
        "plain `ui` reads; S2 must not refuse it: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

// ── nw-285: a corrupt database must fail closed, not die on a signal ─────

/// nw-285 / F-CLI-3. Opening a corrupted `.lbug` killed the process with
/// SIGSEGV (exit 139) and printed nothing at all — indistinguishable from
/// being killed by something else. The fault is in the vendored lbug C++
/// (`StorageManager::recover` -> `PrimaryKeyIndex::load`), a pinned crates.io
/// dependency, so this pins OUR half of the contract: whatever the engine does
/// internally, the process terminates NORMALLY with a diagnosable message.
///
/// Corruption starts well PAST the header on purpose. A header/magic-byte
/// check would pass the real reproduction — which overwrote 40%-60% of a
/// 5.6 GB file — and would therefore pass its own regression test while
/// missing the fault. That is the exact failure class this release exists to
/// remove, so the fixture is built to rule it out.
///
/// Several ranges are exercised because WHICH range faults is a function of
/// where this fixture's index pages happen to land: some return an ordinary
/// `Err`, some take the process down. Both are acceptable outcomes; dying on a
/// signal is not. Asserting the invariant over the set is what keeps this test
/// honest at fixture scale instead of pinning one lucky offset.
#[test]
#[cfg(unix)]
fn opening_a_corrupted_database_never_dies_on_a_signal() {
    use std::io::{Seek, SeekFrom, Write};
    use std::os::unix::process::ExitStatusExt;

    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    // Enough symbols that the on-disk index has real structure to corrupt: a
    // near-empty database keeps all its data in the WAL, where this recipe
    // would touch nothing and the test would pass vacuously.
    for i in 0..120 {
        let mut body = String::new();
        for j in 0..20 {
            body.push_str(&format!(
                "def f{i}_{j}(x):\n    return x + {j}\n\nclass C{i}_{j}:\n    def g(self):\n        return f{i}_{j}(1)\n\n"
            ));
        }
        std::fs::write(repo.join(format!("m{i}.py")), body).unwrap();
    }
    let pristine = dir.path().join("pristine.lbug");
    nestweaver_cmd()
        .args(["index", "--db"])
        .arg(&pristine)
        .arg("--repo")
        .arg(&repo)
        .assert()
        .success();

    let size = std::fs::metadata(&pristine).unwrap().len();
    assert!(
        size > 1024 * 1024,
        "the fixture database is {size} bytes — too small for the corruption to \
         land on real on-disk index structures, which would make this test pass \
         for the wrong reason"
    );

    let mut crashed_at_least_once = false;
    let mut failed_closed_at_least_once = false;
    for (index, (from, to)) in [(0.005, 0.2), (0.05, 0.95), (0.4, 0.6)].iter().enumerate() {
        let db = dir.path().join(format!("corrupt{index}.lbug"));
        std::fs::copy(&pristine, &db).unwrap();
        // Keep the engine-format sidecar with its database, so the open goes
        // straight to the engine rather than through the marker probe.
        std::fs::copy(
            nestweaver_store::engine_format::sidecar_path(&pristine),
            nestweaver_store::engine_format::sidecar_path(&db),
        )
        .unwrap();
        let start = (size as f64 * from) as u64;
        let end = (size as f64 * to) as u64;
        assert!(
            start > 8192,
            "corruption must begin past any header, or a header check could \
             satisfy this test without touching the fault"
        );
        {
            let mut file = std::fs::OpenOptions::new().write(true).open(&db).unwrap();
            file.seek(SeekFrom::Start(start)).unwrap();
            file.write_all(&vec![0xFFu8; (end - start) as usize])
                .unwrap();
            file.sync_all().unwrap();
        }

        let output = nestweaver_cmd()
            .args(["brain", "status", "--db"])
            .arg(&db)
            .arg("--json")
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr).to_string();

        // THE PRIMARY ASSERTION.
        assert!(
            output.status.signal().is_none(),
            "corrupting {from}-{to} of the database killed the process with \
             signal {:?} (139 == SIGSEGV); it must fail closed instead. \
             stderr: {stderr}",
            output.status.signal()
        );

        if output.status.code() == Some(0) {
            // This range did not disturb anything the open reads. Not a
            // failure — just a range that proves nothing.
            continue;
        }

        // Whatever the engine did, the user must be able to act on it.
        // Matched on the FILE NAME, not the full path: miette hard-wraps the
        // rendered diagnostic at the terminal width, so a long temp path is
        // split across lines and a whole-path `contains` would fail on a
        // message that does name it.
        let file_name = db.file_name().unwrap().to_string_lossy().to_string();
        assert!(
            stderr.contains(&file_name),
            "the error must name the database it could not open: {stderr}"
        );
        // LadybugDB 0.21 validates index headers on open and returns an
        // ordinary error for most of the damage 0.20 faulted on. Failing
        // closed WITH a corruption diagnostic is the other honest outcome.
        if stderr.contains("nestweaver::db_corrupt") {
            failed_closed_at_least_once = true;
        }
        if stderr.contains("the storage engine crashed while reading it") {
            crashed_at_least_once = true;
            failed_closed_at_least_once = true;
            assert!(
                stderr.contains("restore") || stderr.contains("re-index"),
                "a crash attribution must offer a way out: {stderr}"
            );
        }
    }

    // If NO range either faulted or failed closed with a corruption
    // diagnostic, this fixture exercised nothing and the test would be green
    // while proving nothing: say so rather than pass. (Whether a crash still
    // occurs at all depends on the engine version; the invariant above, never
    // dying on a signal, is what must hold.)
    let _ = crashed_at_least_once;
    assert!(
        failed_closed_at_least_once,
        "no corruption range reached either the crash guard or a corruption \
         diagnostic, so this run exercised neither"
    );
}

// ── nw-309: an exists-but-unopenable --db must fail on the store ─────────

/// nw-309 / F-CLI-1. A `--db` path that EXISTS but is not a database was
/// admitted to the daemon-autostart route, and the client's boot-readiness
/// wait has no failure channel for a daemon that never gets far enough to
/// publish a live PID — so the caller paid the full 30s boot ceiling before
/// the direct path produced the correct exit 1. A genuinely NONEXISTENT path
/// was fast, because that case had a guard.
///
/// Pinned to the DAEMON route (`env_remove`) because the stall only existed on
/// the route that dials. The ceiling is left at its default and the budget is
/// far under it, so this test cannot be satisfied by shortening the timeout —
/// only by giving the decision a failure channel.
#[test]
fn a_db_that_is_not_a_database_fails_fast_without_paying_the_boot_ceiling() {
    let dir = tempfile::tempdir().unwrap();
    let fake = dir.path().join("fake.lbug");
    std::fs::write(&fake, b"hello not a db").unwrap();

    let start = std::time::Instant::now();
    let output = Command::cargo_bin("nestweaver")
        .unwrap()
        .args(["stale-check", "--db"])
        .arg(&fake)
        .env_remove("NESTWEAVER_NO_DAEMON")
        .env_remove("NESTWEAVER_ALLOW_NO_DAEMON")
        .env_remove("NESTWEAVER_DB")
        .env("NESTWEAVER_DAEMON_BOOT_TIMEOUT_SECS", "30")
        .timeout(std::time::Duration::from_secs(60))
        .output()
        .unwrap();
    let elapsed = start.elapsed();
    let stderr = String::from_utf8_lossy(&output.stderr).to_string();

    assert_ne!(output.status.code(), Some(0), "a broken DB must not exit 0");
    assert!(
        elapsed < std::time::Duration::from_secs(10),
        "took {elapsed:?} against a 30s ceiling — an unopenable database is \
         still being handed to the daemon route, where 'will never boot' is \
         indistinguishable from 'still booting'. stderr: {stderr}"
    );
    // And the failure must say what is wrong, not just that something is.
    assert!(
        stderr.contains("fake.lbug"),
        "the error must name the path: {stderr}"
    );
    assert!(
        stderr.contains("not a NestWeaver database"),
        "the error must say WHY it is unusable: {stderr}"
    );
}

/// The companion: a genuinely missing `--db` keeps its existing, different
/// answer. nw-309 is about closing the gap between "missing" and "present but
/// broken", not about collapsing them into one message.
#[test]
fn a_missing_db_still_reports_db_not_found() {
    let dir = tempfile::tempdir().unwrap();
    let missing = dir.path().join("nope.lbug");

    nestweaver_cmd()
        .args(["stale-check", "--db"])
        .arg(&missing)
        .assert()
        .failure()
        .stderr(contains("nope.lbug"));
    assert!(
        !missing.exists(),
        "a failed lookup must not create a database"
    );
}

// ---------------------------------------------------------------------------
// nw-297 — a summary printed beside a truncated list must describe the
// POPULATION, not the page.
// ---------------------------------------------------------------------------

/// Build a vault with a known, unequal split of BROKEN links: six ambiguous
/// ones (a title two notes share) and three that resolve to nothing at all,
/// plus two low-confidence links (a stem two notes share, narrowed by the
/// source's folder) that are listed separately and are not broken.
///
/// Any page shorter than the broken population is a sample, which is exactly
/// the shape that made a 226-unresolved vault print `0 unresolved`.
fn broken_links_vault(root: &std::path::Path) -> std::path::PathBuf {
    let vault = root.join("vault");
    for dir in ["one", "two", "sources", "elsewhere"] {
        std::fs::create_dir_all(vault.join(dir)).unwrap();
    }
    for i in 1..=6 {
        // Two notes share the title, so `[[Dup Title i]]` is ambiguous.
        for (dir, stem) in [("one", "first"), ("two", "second")] {
            std::fs::write(
                vault.join(format!("{dir}/{stem}-{i}.md")),
                format!("---\ntitle: Dup Title {i}\n---\n\nbody\n"),
            )
            .unwrap();
        }
        std::fs::write(
            vault.join(format!("sources/src{i}.md")),
            format!("---\ntitle: Source {i}\n---\n\nSee [[Dup Title {i}]]\n"),
        )
        .unwrap();
    }
    for i in 1..=3 {
        std::fs::write(
            vault.join(format!("sources/miss{i}.md")),
            format!("---\ntitle: Miss {i}\n---\n\nSee [[Nonexistent Note {i}]]\n"),
        )
        .unwrap();
    }
    for i in 1..=2 {
        for dir in ["sources", "elsewhere"] {
            std::fs::write(
                vault.join(format!("{dir}/shared-{i}.md")),
                format!("---\ntitle: Shared {dir} {i}\n---\n\nbody\n"),
            )
            .unwrap();
        }
        std::fs::write(
            vault.join(format!("sources/near{i}.md")),
            format!("---\ntitle: Near {i}\n---\n\nSee [[shared-{i}]]\n"),
        )
        .unwrap();
    }
    vault
}

fn indexed_broken_links_db(dir: &tempfile::TempDir) -> std::path::PathBuf {
    let vault = broken_links_vault(dir.path());
    let db = dir.path().join("brain.lbug");
    nestweaver_cmd()
        .args(["brain", "add"])
        .arg(&vault)
        .arg("--db")
        .arg(&db)
        .assert()
        .success();
    db
}

/// The headline classification must not move when `--limit` moves. A page of
/// four said `0 unresolved (genuinely broken)` on a vault holding three.
#[test]
fn broken_links_classification_counts_the_population_not_the_page() {
    let dir = tempfile::tempdir().unwrap();
    let db = indexed_broken_links_db(&dir);

    let full = nestweaver_cmd()
        .args(["brain", "broken-links", "--limit", "100", "--db"])
        .arg(&db)
        .assert()
        .success();
    let full = String::from_utf8(full.get_output().stdout.clone()).unwrap();
    assert!(
        full.contains("3 unresolved and 6 ambiguous (broken); 2 more resolved"),
        "the whole population is 3 unresolved / 6 ambiguous / 2 low-confidence: {full}"
    );

    let page = nestweaver_cmd()
        .args(["brain", "broken-links", "--limit", "4", "--db"])
        .arg(&db)
        .assert()
        .success();
    let page = String::from_utf8(page.get_output().stdout.clone()).unwrap();
    assert!(
        page.contains("Broken / ambiguous wikilinks (4 of 9)"),
        "the page itself is still bounded by --limit: {page}"
    );
    assert!(
        page.contains("3 unresolved and 6 ambiguous (broken); 2 more resolved"),
        "the classification describes the population, not the page: {page}"
    );
}

/// `--json` must carry the same split, so an agent does not have to re-derive
/// it from a page that cannot answer the question.
#[test]
fn broken_links_json_carries_the_population_split() {
    let dir = tempfile::tempdir().unwrap();
    let db = indexed_broken_links_db(&dir);

    let out = nestweaver_cmd()
        .args(["brain", "broken-links", "--limit", "4", "--json", "--db"])
        .arg(&db)
        .assert()
        .success();
    let out = String::from_utf8(out.get_output().stdout.clone()).unwrap();
    let value: serde_json::Value = serde_json::from_str(&out).unwrap();

    assert_eq!(value["total"], 9, "payload: {out}");
    assert_eq!(value["returned"], 4, "payload: {out}");
    assert_eq!(
        value["unresolved"], 3,
        "the genuinely-broken count is a property of the vault: {out}"
    );
    assert_eq!(value["ambiguous"], 6, "payload: {out}");
    assert_eq!(
        value["low_confidence_total"], 2,
        "and so is the benign count, which is not in `total`: {out}"
    );
    assert_eq!(value["low_confidence"].as_array().unwrap().len(), 2);
}

/// `memory lint` is the second surface onto the same `broken_links` call, so it
/// corroborated the first only because it shared the defect.
#[test]
fn memory_lint_splits_the_broken_wikilink_count() {
    let dir = tempfile::tempdir().unwrap();
    let db = indexed_broken_links_db(&dir);

    let out = nestweaver_cmd()
        .args(["memory", "lint", "--db"])
        .arg(&db)
        .assert()
        .success();
    let out = String::from_utf8(out.get_output().stdout.clone()).unwrap();
    assert!(
        out.contains(
            "broken wikilinks:      9 (3 unresolved, 6 ambiguous on this page; \
             2 low-confidence resolutions listed separately, not broken)"
        ),
        "the bare length conflates two categories: {out}"
    );
}

// ---------------------------------------------------------------------------
// nw-287 — a precondition must test the operation the caller will perform.
// ---------------------------------------------------------------------------

/// `chmod 000` on a directory leaves `stat(2)` working — that needs `+x` on the
/// PARENT, not on the directory itself — so `exists()` and `is_dir()` both pass
/// on a vault that cannot be ENUMERATED. Only `read_dir` fails, two layers down,
/// where the empty scan was indistinguishable from "the user deleted every
/// note": `brain refresh` reported rc=0 and dropped the whole vault.
fn unreadable_vault(dir: &tempfile::TempDir) -> (std::path::PathBuf, std::path::PathBuf) {
    use std::os::unix::fs::PermissionsExt;
    let vault = dir.path().join("vault");
    std::fs::create_dir_all(&vault).unwrap();
    std::fs::write(
        vault.join("keep.md"),
        "---\ntitle: Keep Me\n---\n\nimportant content\n",
    )
    .unwrap();
    let db = dir.path().join("brain.lbug");
    nestweaver_cmd()
        .args(["brain", "add"])
        .arg(&vault)
        .arg("--db")
        .arg(&db)
        .assert()
        .success();
    std::fs::set_permissions(&vault, std::fs::Permissions::from_mode(0o000)).unwrap();
    (vault, db)
}

fn make_readable_again(vault: &std::path::Path) {
    use std::os::unix::fs::PermissionsExt;
    let _ = std::fs::set_permissions(vault, std::fs::Permissions::from_mode(0o755));
}

fn note_count(db: &std::path::Path) -> String {
    let out = nestweaver_cmd()
        .args(["brain", "status", "--db"])
        .arg(db)
        .assert()
        .success();
    String::from_utf8(out.get_output().stdout.clone()).unwrap()
}

#[test]
fn brain_refresh_refuses_a_vault_it_cannot_enumerate() {
    if unsafe { libc::geteuid() } == 0 {
        eprintln!("skipped: root ignores directory permissions");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let (vault, db) = unreadable_vault(&dir);

    let assertion = nestweaver_cmd()
        .args(["brain", "refresh"])
        .arg(&vault)
        .arg("--db")
        .arg(&db)
        .timeout(std::time::Duration::from_secs(60))
        .assert();
    let output = assertion.get_output().clone();
    make_readable_again(&vault);

    let stderr = String::from_utf8_lossy(&output.stderr).to_string();
    assert!(
        !output.status.success(),
        "an unreadable vault is an error, not an empty vault: stderr={stderr}"
    );
    assert!(
        stderr.contains("cannot be read"),
        "the error must say the directory could not be READ, not that it is not a \
         directory — it is one: {stderr}"
    );

    let status = note_count(&db);
    assert!(
        status.contains("Notes:     1"),
        "the indexed note must survive a refresh that could not see it: {status}"
    );
}

#[test]
fn brain_watch_refuses_a_vault_it_cannot_enumerate() {
    if unsafe { libc::geteuid() } == 0 {
        eprintln!("skipped: root ignores directory permissions");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let (vault, db) = unreadable_vault(&dir);

    let assertion = nestweaver_cmd()
        .args(["brain", "watch"])
        .arg(&vault)
        .arg("--db")
        .arg(&db)
        .timeout(std::time::Duration::from_secs(60))
        .assert();
    let output = assertion.get_output().clone();
    make_readable_again(&vault);

    let stderr = String::from_utf8_lossy(&output.stderr).to_string();
    assert!(
        !output.status.success(),
        "watch must refuse before it starts a watcher on a directory it cannot \
         enumerate: stderr={stderr}"
    );
    assert!(
        stderr.contains("cannot be read"),
        "the error must name the readability failure: {stderr}"
    );
}

#[test]
fn detect_implicit_projects_preview_explains_missing_entry_notes() {
    let fixture = ExistingDbCliFixture::new();
    let vault = fixture.db.parent().unwrap().join("vault");
    nestweaver_store::GraphStore::open_or_create(&fixture.db).unwrap();
    for (folder, note) in [
        ("Projects/Alpha", "Intro.md"),
        ("Workspaces/Beta", "Intro.md"),
        ("Projects/Gamma", "Gamma.md"),
        ("Workspaces/Delta", "_Overview.md"),
    ] {
        let path = vault.join(folder);
        std::fs::create_dir_all(&path).unwrap();
        std::fs::write(path.join(note), "# Project\n").unwrap();
    }
    std::fs::write(vault.join("Projects/README.md"), "# Projects\n").unwrap();
    fixture
        .command()
        .args(["daemon", "--db"])
        .arg(&fixture.db)
        .arg("start")
        .assert()
        .success();
    let generation = sidecar_path(&fixture.db, ".generation");
    let generation_before = std::fs::read(&generation).ok();
    fixture
        .command()
        .args(["detect-implicit-projects", "--dry-run", "--vault"])
        .arg(&vault)
        .arg("--db")
        .arg(&fixture.db)
        .assert()
        .success()
        .stdout(contains("2 implicit project(s)"))
        .stdout(contains("  Gamma\n"))
        .stdout(contains("  Delta\n"))
        .stdout(contains(
            r#"Skipped "Projects/Alpha": expected "Alpha.md" or "_Overview.md""#,
        ))
        .stdout(contains(
            r#"Skipped "Workspaces/Beta": expected "Beta.md" or "_Overview.md""#,
        ))
        .stdout(contains("Projects/README.md").not());
    assert_eq!(std::fs::read(&generation).ok(), generation_before);
}

/// nw-937: a dry run names a symlinked project folder and says which position
/// the symlink is at, instead of dropping it silently.
///
/// Route: the daemon route locally and the direct route in `ci-direct-tests`
/// builds; the printed line is the same on both. Dropping the
/// `print_symlinks` call for a dry run fails it.
#[cfg(unix)]
#[test]
fn daemon_route_detect_implicit_projects_preview_names_a_symlinked_project_folder() {
    let fixture = ExistingDbCliFixture::new();
    let root = fixture.db.parent().unwrap();
    let vault = root.join("vault");
    let outside = root.join("outside");
    nestweaver_store::GraphStore::open_or_create(&fixture.db).unwrap();
    std::fs::create_dir_all(vault.join("Workspaces/Real")).unwrap();
    std::fs::write(vault.join("Workspaces/Real/_Overview.md"), "# Real\n").unwrap();
    std::fs::create_dir_all(&outside).unwrap();
    std::fs::write(outside.join("_Overview.md"), "# Linked\n").unwrap();
    std::os::unix::fs::symlink(&outside, vault.join("Workspaces/Linked")).unwrap();
    fixture
        .command()
        .args(["daemon", "--db"])
        .arg(&fixture.db)
        .arg("start")
        .assert()
        .success();
    fixture
        .command()
        .args(["detect-implicit-projects", "--dry-run", "--vault"])
        .arg(&vault)
        .arg("--db")
        .arg(&fixture.db)
        .assert()
        .success()
        .stdout(contains("  Real\n"))
        .stdout(contains("symlink at folder position"))
        .stdout(contains("Workspaces/Linked"));
}

/// The same `!exists() || !is_dir()` shape guards `detect-implicit-projects`,
/// which enumerates the vault too. Not named in the nw-287 report — found by
/// asking where else the property has to hold.
#[test]
fn detect_implicit_projects_refuses_a_vault_it_cannot_enumerate() {
    if unsafe { libc::geteuid() } == 0 {
        eprintln!("skipped: root ignores directory permissions");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let (vault, db) = unreadable_vault(&dir);

    let assertion = nestweaver_cmd()
        .args(["detect-implicit-projects", "--vault"])
        .arg(&vault)
        .arg("--db")
        .arg(&db)
        .timeout(std::time::Duration::from_secs(60))
        .assert();
    let output = assertion.get_output().clone();
    make_readable_again(&vault);

    let stderr = String::from_utf8_lossy(&output.stderr).to_string();
    assert!(
        !output.status.success(),
        "an unreadable vault is an error here too: stderr={stderr}"
    );
    assert!(
        stderr.contains("cannot be read"),
        "the error must name the readability failure: {stderr}"
    );
}

// ---------------------------------------------------------------------------
// nw-308 / F-DC-13 — `hubs` / `bridges` must disclose stale rankings on the
// JSON payload, not only on stderr.
// ---------------------------------------------------------------------------

/// Index a small repo and return its database path.
fn indexed_ranking_db(dir: &tempfile::TempDir) -> std::path::PathBuf {
    let repo = dir.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    std::fs::write(
        repo.join("a.js"),
        "import { b } from './b.js';\nexport function a() { return b(); }\n",
    )
    .unwrap();
    std::fs::write(
        repo.join("b.js"),
        "export function b() { return 1; }\nexport function c() { return b(); }\n",
    )
    .unwrap();
    let db = dir.path().join("graph.lbug");
    nestweaver_cmd()
        .args(["index", "--repo"])
        .arg(&repo)
        .arg("--db")
        .arg(&db)
        .assert()
        .success();
    db
}

fn ranking_json(db: &std::path::Path, command: &str) -> serde_json::Value {
    let out = nestweaver_cmd()
        .args([command, "--json", "--db"])
        .arg(db)
        .assert()
        .success();
    let stdout = String::from_utf8(out.get_output().stdout.clone()).unwrap();
    serde_json::from_str(&stdout).unwrap_or_else(|e| panic!("{command} --json: {e}\n{stdout}"))
}

/// A database whose resolver-generation record is absent is exactly the
/// upgrade case: every repo's edges predate the current resolver, so every
/// ranking is stale. `warn_stale_resolver_rankings` already says so — on
/// stderr, where the `--json` consumer most likely to act on it cannot see it.
fn forget_resolver_generation(db: &std::path::Path) {
    let sidecar = sidecar_path(db, ".resolver_generation.json");
    std::fs::remove_file(&sidecar).unwrap();
}

/// Split one printed command line into argv words the way a POSIX shell does
/// for the quoting `shell_quote` emits: single quotes, backslash escapes
/// outside them, and whitespace between words.
fn split_shell_words(line: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut word = String::new();
    let mut in_word = false;
    let mut quoted = false;
    let mut chars = line.chars();
    while let Some(c) = chars.next() {
        match c {
            '\'' if !quoted => {
                quoted = true;
                in_word = true;
            }
            '\'' => quoted = false,
            '\\' if !quoted => {
                if let Some(next) = chars.next() {
                    word.push(next);
                    in_word = true;
                }
            }
            c if c.is_whitespace() && !quoted => {
                if in_word {
                    words.push(std::mem::take(&mut word));
                    in_word = false;
                }
            }
            c => {
                word.push(c);
                in_word = true;
            }
        }
    }
    if in_word {
        words.push(word);
    }
    words
}

#[test]
fn split_shell_words_reads_shell_quote_output_back() {
    let path = "/tmp/a b/it's";
    let line = format!(
        "nestweaver index {} --force",
        nestweaver_engine::shell_flag("repo", path)
    );
    let expected: Vec<String> = vec![
        "nestweaver".into(),
        "index".into(),
        format!("--repo={path}"),
        "--force".into(),
    ];
    assert_eq!(split_shell_words(&line), expected);
}

/// A two-file JavaScript repository with a space in its directory name.
fn write_two_file_repo(repo: &std::path::Path) {
    std::fs::create_dir_all(repo).unwrap();
    std::fs::write(
        repo.join("a.js"),
        "import { b } from './b.js';\nexport function a() { return b(); }\n",
    )
    .unwrap();
    std::fs::write(repo.join("b.js"), "export function b() { return 1; }\n").unwrap();
}

/// nw-ubqp: the `index --force` repair printed on a resolver-stale incremental
/// run names the diagnosed database. Copied as printed and run from another
/// directory, it repairs that database and builds no stray `nestweaver.lbug`.
/// Route: the hint is the daemon's Done line, so the daemon route.
#[test]
fn index_force_remedy_round_trips_from_another_directory() {
    let fixture = ExistingDbCliFixture::new();
    let root = fixture.db.parent().unwrap().to_path_buf();
    let repo = root.join("r 2");
    write_two_file_repo(&repo);
    nestweaver_cmd()
        .args(["index", "--repo"])
        .arg(&repo)
        .arg("--db")
        .arg(&fixture.db)
        .assert()
        .success();
    forget_resolver_generation(&fixture.db);

    let first_cwd = root.join("first-cwd");
    std::fs::create_dir(&first_cwd).unwrap();
    let output = fixture
        .command()
        .current_dir(&first_cwd)
        .args(["index", "--repo"])
        .arg(&repo)
        .arg("--db")
        .arg(&fixture.db)
        .timeout(std::time::Duration::from_secs(120))
        .output()
        .unwrap();
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(output.status.code(), Some(0), "{text}");
    let start = text
        .find("run: nestweaver index")
        .unwrap_or_else(|| panic!("no printed repair: {text}"))
        + "run: ".len();
    let line = text[start..].lines().next().unwrap().trim();
    let words = split_shell_words(line);
    assert_eq!(words[0], "nestweaver", "{line}");
    assert!(
        words.iter().any(|word| word.starts_with("--db=")),
        "the repair must name the database: {line}"
    );

    let other_cwd = root.join("other-cwd");
    std::fs::create_dir(&other_cwd).unwrap();
    let repaired = fixture
        .command()
        .current_dir(&other_cwd)
        .args(&words[1..])
        .timeout(std::time::Duration::from_secs(120))
        .output()
        .unwrap();
    assert_eq!(
        repaired.status.code(),
        Some(0),
        "{line}: {}",
        String::from_utf8_lossy(&repaired.stderr)
    );

    let stale = fixture
        .command()
        .args(["stale-check", "--db"])
        .arg(&fixture.db)
        .timeout(std::time::Duration::from_secs(60))
        .output()
        .unwrap();
    assert_eq!(
        stale.status.code(),
        Some(0),
        "the printed repair must clear the diagnosed database: {}{}",
        String::from_utf8_lossy(&stale.stdout),
        String::from_utf8_lossy(&stale.stderr)
    );
    for dir in [&repo, &first_cwd, &other_cwd] {
        assert!(
            !dir.join("nestweaver.lbug").exists(),
            "the repair built a stray database in {}",
            dir.display()
        );
    }
}

/// Assert that `dead-code --db <db>` on a resolver-stale graph names `--db=`
/// with that database and `--repo=` with the repository in every printed
/// repair, on stderr and in the `--json` `remedies[].command`.
fn assert_dead_code_remedies_name_the_database(
    command: impl Fn() -> Command,
    db: &std::path::Path,
    repo: &std::path::Path,
) {
    let db_flag = nestweaver_engine::shell_flag("db", &db.display().to_string());
    let repo_flag = nestweaver_engine::shell_flag("repo", &repo.display().to_string());

    let text = command()
        .args(["dead-code", "--db"])
        .arg(db)
        .timeout(std::time::Duration::from_secs(120))
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&text.stderr);
    assert_eq!(text.status.code(), Some(2), "{stderr}");
    assert!(
        stderr.contains(&db_flag) && stderr.contains(&repo_flag),
        "expected {db_flag} and {repo_flag} in: {stderr}"
    );

    let json = command()
        .args(["dead-code", "--json", "--db"])
        .arg(db)
        .timeout(std::time::Duration::from_secs(120))
        .output()
        .unwrap();
    assert_eq!(
        json.status.code(),
        Some(2),
        "{}",
        String::from_utf8_lossy(&json.stderr)
    );
    let payload = one_json_document(&json);
    let remedies = payload["remedies"]
        .as_array()
        .unwrap_or_else(|| panic!("no remedies: {payload}"));
    assert!(!remedies.is_empty(), "{payload}");
    for remedy in remedies {
        let printed = remedy["command"].as_str().unwrap_or_default();
        assert!(
            printed.contains(&db_flag) && printed.contains(&repo_flag),
            "expected {db_flag} and {repo_flag} in: {remedy}"
        );
    }
}

/// nw-ubqp, direct route.
#[test]
fn dead_code_remedies_name_the_database_direct_route() {
    let dir = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(dir.path()).unwrap();
    let repo = root.join("r 1");
    write_two_file_repo(&repo);
    let db = root.join("g.lbug");
    nestweaver_cmd()
        .args(["index", "--repo"])
        .arg(&repo)
        .arg("--db")
        .arg(&db)
        .assert()
        .success();
    forget_resolver_generation(&db);
    assert_dead_code_remedies_name_the_database(nestweaver_cmd, &db, &repo);
}

/// nw-ubqp, daemon route: the daemon's remedies are database-free, and the CLI
/// names its own `--db` in them.
#[test]
fn dead_code_remedies_name_the_database_daemon_route() {
    let fixture = ExistingDbCliFixture::new();
    let root = fixture.db.parent().unwrap().to_path_buf();
    let repo = root.join("r 1");
    write_two_file_repo(&repo);
    nestweaver_cmd()
        .args(["index", "--repo"])
        .arg(&repo)
        .arg("--db")
        .arg(&fixture.db)
        .assert()
        .success();
    forget_resolver_generation(&fixture.db);
    assert_dead_code_remedies_name_the_database(|| fixture.command(), &fixture.db, &repo);
}

#[test]
fn hubs_json_discloses_stale_rankings() {
    let dir = tempfile::tempdir().unwrap();
    let db = indexed_ranking_db(&dir);

    // Freshly indexed: current by construction, and the disclosure must not
    // cry wolf.
    let fresh = ranking_json(&db, "hubs");
    assert_eq!(
        fresh["rankings_stale"], false,
        "a repo indexed by this binary is not stale: {fresh}"
    );
    assert!(
        fresh["hubs"].is_array(),
        "the rows keep their own key: {fresh}"
    );

    forget_resolver_generation(&db);
    let stale = ranking_json(&db, "hubs");
    assert_eq!(
        stale["rankings_stale"], true,
        "no generation record means every repo predates the current resolver: {stale}"
    );
    assert!(
        stale["stale_repos"]
            .as_array()
            .is_some_and(|a| !a.is_empty()),
        "and the payload must name which repos, so the caller can re-index them: {stale}"
    );
}

/// `bridges` is the same shape one screen away. Fixing only `hubs` would be
/// the same scoping error this remediation is about.
#[test]
fn bridges_json_discloses_stale_rankings() {
    let dir = tempfile::tempdir().unwrap();
    let db = indexed_ranking_db(&dir);

    let fresh = ranking_json(&db, "bridges");
    assert_eq!(fresh["rankings_stale"], false, "payload: {fresh}");
    assert!(fresh["bridges"].is_array(), "payload: {fresh}");

    forget_resolver_generation(&db);
    let stale = ranking_json(&db, "bridges");
    assert_eq!(stale["rankings_stale"], true, "payload: {stale}");
    assert!(
        stale["stale_repos"]
            .as_array()
            .is_some_and(|a| !a.is_empty()),
        "payload: {stale}"
    );
}

// ── nw-313 + nw-281(b): the selective delete verbs ─────────────────────────
//
// `interactions clear` and the extension teardown are both all-or-nothing, so
// one poisoned entry could only be removed by destroying every accumulated
// signal beside it. The engine primitives (`remove_node_score`,
// `remove_extension_key_durable`) landed with the sidecar work; these are the
// user-facing verbs, and the property they must hold is SELECTIVITY — the
// neighbouring entries have to survive, which is the whole reason the verbs
// exist and the one thing `clear` cannot do.

/// Seed a two-node interaction sidecar so "the other node survived" is
/// assertable rather than assumed.
fn seed_interaction_sidecar(db_path: &std::path::Path) {
    std::fs::write(
        sidecar_path(db_path, ".interactions.json"),
        r#"{"version":1,"last_compacted":0.0,"node_scores":{
             "sym:repo:keep":  {"access_count":3,"query_seed_count":1,
                                "result_used_count":1,"result_shown_count":2,
                                "last_accessed":1.0,"content_hash_at_access":null,
                                "distinct_sessions":1,"computed_score":0.5},
             "sym:repo:forget":{"access_count":9,"query_seed_count":4,
                                "result_used_count":0,"result_shown_count":9,
                                "last_accessed":2.0,"content_hash_at_access":null,
                                "distinct_sessions":2,"computed_score":0.9}}}"#,
    )
    .unwrap();
}

#[test]
fn interactions_forget_removes_one_node_and_leaves_the_rest() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("test.lbug");
    drop(nestweaver_store::GraphStore::open_or_create(&db_path).unwrap());
    seed_interaction_sidecar(&db_path);

    nestweaver_cmd()
        .args([
            "interactions",
            "forget",
            "sym:repo:forget",
            "--db",
            &db_path.display().to_string(),
        ])
        .assert()
        .success()
        .stdout(contains("sym:repo:forget"));

    let after = std::fs::read_to_string(sidecar_path(&db_path, ".interactions.json")).unwrap();
    assert!(
        !after.contains("sym:repo:forget"),
        "the named node's interaction memory must be gone:\n{after}"
    );
    assert!(
        after.contains("sym:repo:keep"),
        "SELECTIVITY is the entire point of this verb — `clear` already removes \
         everything, and a forget that took the neighbours with it would be \
         `clear` with a longer name:\n{after}"
    );
}

#[test]
fn interactions_forget_separates_nothing_to_forget_from_success() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("test.lbug");
    drop(nestweaver_store::GraphStore::open_or_create(&db_path).unwrap());
    seed_interaction_sidecar(&db_path);

    // Idempotent verbs are not errors, but the caller must still be able to
    // tell "I removed it" from "there was nothing there" — otherwise a typo'd
    // UID reports the same success as a real deletion.
    let output = nestweaver_cmd()
        .args([
            "interactions",
            "forget",
            "sym:repo:never-recorded",
            "--db",
            &db_path.display().to_string(),
        ])
        .output()
        .unwrap();
    assert_eq!(
        output.status.code(),
        Some(2),
        "a uid with no recorded memory must exit NOT_FOUND, not SUCCESS: {}",
        String::from_utf8_lossy(&output.stdout)
    );
}

#[test]
fn extensions_unset_removes_one_key_and_leaves_the_rest() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("test.lbug");
    drop(nestweaver_store::GraphStore::open_or_create(&db_path).unwrap());
    std::fs::write(
        sidecar_path(&db_path, ".extensions.json"),
        r#"{"sym:repo:widget": {"owner": "platform", "tier": "gold"},
            "sym:repo:other":  {"owner": "search"}}"#,
    )
    .unwrap();

    nestweaver_cmd()
        .args([
            "extensions",
            "unset",
            "sym:repo:widget",
            "owner",
            "--db",
            &db_path.display().to_string(),
        ])
        .assert()
        .success();

    let after = std::fs::read_to_string(sidecar_path(&db_path, ".extensions.json")).unwrap();
    let store: serde_json::Value = serde_json::from_str(&after).unwrap();
    assert!(
        store["sym:repo:widget"]["owner"].is_null(),
        "the named key must be gone:\n{after}"
    );
    assert_eq!(
        store["sym:repo:widget"]["tier"], "gold",
        "the node's OTHER properties must survive — the only delete that \
         existed removed all of them:\n{after}"
    );
    assert_eq!(
        store["sym:repo:other"]["owner"], "search",
        "and so must the same key on a DIFFERENT node:\n{after}"
    );
}

#[test]
fn extensions_unset_separates_nothing_to_remove_from_success() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("test.lbug");
    drop(nestweaver_store::GraphStore::open_or_create(&db_path).unwrap());
    std::fs::write(
        sidecar_path(&db_path, ".extensions.json"),
        r#"{"sym:repo:widget": {"owner": "platform"}}"#,
    )
    .unwrap();

    let output = nestweaver_cmd()
        .args([
            "extensions",
            "unset",
            "sym:repo:widget",
            "tier",
            "--db",
            &db_path.display().to_string(),
        ])
        .output()
        .unwrap();
    assert_eq!(
        output.status.code(),
        Some(2),
        "a key that was never set must exit NOT_FOUND: {}",
        String::from_utf8_lossy(&output.stdout)
    );
}

/// nw-996: a legacy uid over the 1,024-byte limit is addressed by its digest.
fn oversized_extension_fixture(
    len: usize,
) -> (tempfile::TempDir, std::path::PathBuf, String, String) {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("test.lbug");
    drop(nestweaver_store::GraphStore::open_or_create(&db_path).unwrap());
    let uid = format!("sym:legacy:{}", "u".repeat(len - "sym:legacy:".len()));
    assert_eq!(uid.len(), len);
    std::fs::write(
        sidecar_path(&db_path, ".extensions.json"),
        serde_json::json!({ uid.clone(): {"team": "core"}, "sym:other": {"team": "x"} })
            .to_string(),
    )
    .unwrap();
    let digest = nestweaver_engine::extensions::uid_digest(&uid);
    (dir, db_path, uid, digest)
}

#[test]
fn extensions_unset_by_uid_digest_removes_an_oversized_entry_and_list_omits_it() {
    let (_dir, db_path, uid, digest) = oversized_extension_fixture(2_000);
    let db = db_path.display().to_string();

    // `list` prints a short handle, never the whole uid.
    let listed = nestweaver_cmd()
        .args(["extensions", "list", "--db", &db])
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&listed.stdout);
    assert!(
        !stdout.contains(&uid),
        "the oversized uid must not be printed in full"
    );
    assert!(stdout.contains(&format!("uid_digest={digest}")), "{stdout}");
    assert!(stdout.contains("bytes=2000"), "{stdout}");
    assert!(stdout.contains("prefix=sym:legacy:"), "{stdout}");

    let removed = nestweaver_cmd()
        .args([
            "extensions",
            "unset",
            "--uid-digest",
            &digest,
            "team",
            "--db",
            &db,
        ])
        .output()
        .unwrap();
    assert_eq!(removed.status.code(), Some(0), "{removed:?}");
    let text = String::from_utf8_lossy(&removed.stdout);
    assert!(text.contains("Removed extension property 'team'"), "{text}");
    assert!(text.contains(&digest), "{text}");
    let after = std::fs::read_to_string(sidecar_path(&db_path, ".extensions.json")).unwrap();
    assert!(!after.contains(&uid), "the entry must be gone");
    assert!(after.contains("sym:other"));

    let listed = nestweaver_cmd()
        .args(["extensions", "list", "--db", &db])
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&listed.stdout);
    assert!(!stdout.contains(&digest), "a later list omits it: {stdout}");
}

#[test]
fn extensions_unset_by_a_digest_that_matches_nothing_leaves_the_sidecar_alone() {
    let (_dir, db_path, _uid, _digest) = oversized_extension_fixture(2_000);
    let db = db_path.display().to_string();
    let sidecar = sidecar_path(&db_path, ".extensions.json");
    let before = std::fs::read(&sidecar).unwrap();
    let nothing = "0".repeat(64);
    let output = nestweaver_cmd()
        .args([
            "extensions",
            "unset",
            "--uid-digest",
            &nothing,
            "team",
            "--db",
            &db,
        ])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2), "{output:?}");
    assert!(String::from_utf8_lossy(&output.stdout).contains("No extension property"));
    assert_eq!(std::fs::read(&sidecar).unwrap(), before);
}

/// The digest route matches only uids strictly over the limit.
#[test]
fn extensions_unset_by_digest_does_not_remove_a_uid_at_the_limit() {
    let (_dir, db_path, _uid, digest) = oversized_extension_fixture(1_024);
    let db = db_path.display().to_string();
    let sidecar = sidecar_path(&db_path, ".extensions.json");
    let before = std::fs::read(&sidecar).unwrap();
    let output = nestweaver_cmd()
        .args([
            "extensions",
            "unset",
            "--uid-digest",
            &digest,
            "team",
            "--db",
            &db,
        ])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2), "{output:?}");
    assert!(String::from_utf8_lossy(&output.stdout).contains("No extension property"));
    assert_eq!(std::fs::read(&sidecar).unwrap(), before);
}

#[test]
fn extensions_unset_refuses_both_a_uid_and_a_digest() {
    let (_dir, db_path, _uid, digest) = oversized_extension_fixture(2_000);
    let db = db_path.display().to_string();
    let (code, stderr) = exit_code_of(&[
        "extensions",
        "unset",
        "sym:other",
        "--uid-digest",
        &digest,
        "team",
        "--db",
        &db,
    ]);
    assert_eq!(code, Some(64), "{stderr}");
    // Neither form is also a usage error.
    let (code, stderr) = exit_code_of(&["extensions", "unset", "--db", &db]);
    assert_eq!(code, Some(64), "{stderr}");
}

// ── nw-1074 / nw-1012: missing or blank arguments exit 64, unknown targets 2 ──

fn exit_code_of(args: &[&str]) -> (Option<i32>, String) {
    let output = nestweaver_cmd().args(args).output().unwrap();
    (
        output.status.code(),
        String::from_utf8_lossy(&output.stderr).to_string(),
    )
}

#[test]
fn hooks_without_an_action_is_a_usage_error() {
    assert_eq!(exit_code_of(&["hooks"]).0, Some(64));
}

#[test]
fn investigate_expand_without_targets_is_a_usage_error() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("test.lbug");
    drop(nestweaver_store::GraphStore::open_or_create(&db).unwrap());
    let db = db.display().to_string();
    assert_eq!(
        exit_code_of(&["investigate-expand", "x", "--db", &db]).0,
        Some(64)
    );
    // Counterweight: with targets the usage check passes (the lookup then
    // answers on its own terms, never as a usage error).
    assert_ne!(
        exit_code_of(&["investigate-expand", "x", "--targets", "uid", "--db", &db]).0,
        Some(64)
    );
}

#[test]
fn instance_remove_of_an_unknown_id_is_not_found_and_an_existing_one_is_removed() {
    let dir = tempfile::tempdir().unwrap();
    let config_home = dir.path().join("config");
    std::fs::create_dir_all(config_home.join("nestweaver")).unwrap();
    let registry = config_home.join("nestweaver").join("registry.json");
    std::fs::write(
        &registry,
        r#"{"instances":[{"id":"present","config_path":"/unused","snapshot_path":null}]}"#,
    )
    .unwrap();
    let run = |id: &str| {
        nestweaver_cmd()
            .env("XDG_CONFIG_HOME", &config_home)
            .env("HOME", dir.path())
            .args(["instance", "remove", id])
            .output()
            .unwrap()
    };
    let missing = run("nope");
    assert_eq!(missing.status.code(), Some(2), "{missing:?}");
    assert!(
        String::from_utf8_lossy(&missing.stderr).contains("not found in registry"),
        "{missing:?}"
    );
    // `dirs::config_dir` ignores XDG_CONFIG_HOME on macOS, so the seeded
    // registry is only found on other platforms.
    #[cfg(not(target_os = "macos"))]
    {
        let present = run("present");
        assert_eq!(present.status.code(), Some(0), "{present:?}");
    }
}

#[test]
fn extensions_set_with_a_refused_argument_is_a_usage_error_before_any_rpc() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("test.lbug");
    drop(nestweaver_store::GraphStore::open_or_create(&db).unwrap());
    let db = db.display().to_string();
    let (code, stderr) = exit_code_of(&["extensions", "set", "", "k", "1", "--db", &db]);
    assert_eq!(code, Some(64), "{stderr}");
    assert!(!stderr.contains("RPC failed"), "{stderr}");
    let (code, stderr) = exit_code_of(&[
        "extensions",
        "set",
        "sym:a",
        "last_indexed_at",
        "1",
        "--db",
        &db,
    ]);
    assert_eq!(code, Some(64), "{stderr}");
    assert!(!stderr.contains("RPC failed"), "{stderr}");
}

/// nw-1012: a blank positional selector is a usage error on every command that
/// used to resolve it to the first candidate, to "not found", or to an
/// internal error. `cluster "a"` is the counterweight (still resolves).
#[test]
fn blank_positional_selectors_are_usage_errors() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("test.lbug");
    drop(nestweaver_store::GraphStore::open_or_create(&db).unwrap());
    let db = db.display().to_string();
    for args in [
        vec!["cluster", ""],
        vec!["cluster", "   "],
        vec!["remove-project", ""],
        vec!["service-summary", ""],
        vec!["remove-repo", ""],
        vec!["ranking", "rank", ""],
        vec!["ranking", "explain", ""],
        vec!["extensions", "unset", "", "k"],
        vec!["extensions", "unset", "sym:a", ""],
        vec!["extensions", "set", "", "k", "1"],
        vec!["extensions", "set", "sym:a", "", "1"],
        vec!["extensions", "set", "sym:a", " ", "1"],
        vec!["extensions", "unset", "   ", "k"],
        vec!["cross-repo-contracts", ""],
        vec!["cross-repo-contracts", "   "],
    ] {
        let mut full = args.clone();
        full.extend(["--db", &db]);
        let (code, stderr) = exit_code_of(&full);
        assert_eq!(code, Some(64), "{args:?}: {stderr}");
    }
    assert_ne!(exit_code_of(&["cluster", "a", "--db", &db]).0, Some(64));
    // nw-1012/nw-1083: `unset` refuses only the empty key, so a legacy
    // whitespace-only key stays removable (the daemon accepts it); a blank
    // uid is still refused above.
    assert_ne!(
        exit_code_of(&["extensions", "unset", "sym:a", " ", "--db", &db]).0,
        Some(64)
    );
}

/// nw-1012: an admission refusal under `--json` carries its own code, the
/// shipped `nestweaver::db_unusable`.
#[test]
fn json_envelope_for_a_non_database_file_carries_the_admission_code() {
    let dir = tempfile::tempdir().unwrap();
    let notes = dir.path().join("notes.txt");
    std::fs::write(&notes, "this is not a database, just some prose\n").unwrap();
    let output = nestweaver_cmd()
        .args(["symbol", "x", "--json", "--db"])
        .arg(&notes)
        .output()
        .unwrap();
    let envelope: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("a JSON envelope on stdout");
    assert_eq!(envelope["code"], "nestweaver::db_unusable", "{envelope}");
}

/// nw-0mfo: write and daemon-route commands refuse a `--db` that is a text file
/// or a directory before any daemon is spawned on it. Nothing is created beside
/// the user's path, and a `--json` caller gets the admission envelope.
#[test]
fn write_commands_refuse_a_non_database_db_without_spawning_a_daemon() {
    let dir = tempfile::tempdir().unwrap();
    let text = dir.path().join("notdb.lbug");
    std::fs::write(&text, "this is not a database, just some prose\n").unwrap();
    let directory = dir.path().join("adir.lbug");
    std::fs::create_dir(&directory).unwrap();

    let json_commands: [&[&str]; 3] = [
        &["prune-stale"],
        &["compact-embeddings"],
        &["contracts", "list"],
    ];
    let text_commands: [&[&str]; 4] = [
        &["remove-repo", "x"],
        &["remove-project", "x"],
        &["extensions", "set", "sym:a", "k", "1"],
        &["extensions", "unset", "sym:a", "k"],
    ];
    for db in [&text, &directory] {
        for args in json_commands {
            let output = nestweaver_cmd()
                .args(args)
                .args(["--json", "--db"])
                .arg(db)
                .output()
                .unwrap();
            assert!(!output.status.success(), "{args:?} on {}", db.display());
            let envelope: serde_json::Value = serde_json::from_slice(&output.stdout)
                .unwrap_or_else(|error| panic!("{args:?}: no JSON envelope ({error})"));
            assert_eq!(
                envelope["code"], "nestweaver::db_unusable",
                "{args:?}: {envelope}"
            );
        }
        for args in text_commands {
            let output = nestweaver_cmd()
                .args(args)
                .arg("--db")
                .arg(db)
                .output()
                .unwrap();
            assert!(!output.status.success(), "{args:?} on {}", db.display());
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(
                stderr.contains("not a NestWeaver database") || stderr.contains("is a directory"),
                "{args:?}: {stderr}"
            );
            assert!(!stderr.contains("write lock"), "{args:?}: {stderr}");
        }
    }
    let litter: Vec<String> = std::fs::read_dir(dir.path())
        .unwrap()
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .filter(|name| name.ends_with(".publications") || name.ends_with(".write.lock"))
        .collect();
    assert!(litter.is_empty(), "refused commands left {litter:?}");
}

/// nw-0mfo, the rest of the card's list: the commands that may create their
/// database (`index`, `daemon start`, `pull`) and the ones that copy or export
/// it refuse a directory and a header-garbage file with the typed admission
/// refusal, before any daemon, pidfile, socket or sidecar exists. `backup
/// save` and `snapshot build` therefore also refuse a garbage file now.
/// Route: the daemon route (the fixture scrubs the no-daemon variables), in an
/// isolated runtime tree so a stray pidfile or socket would be seen.
#[test]
fn create_and_copy_commands_refuse_a_non_database_db_without_litter() {
    // (name, takes --json). The argv for each is built below from the
    // fixture root and the database path.
    let commands: [(&str, bool); 8] = [
        ("index", true),
        ("daemon start", false),
        ("pull", false),
        ("export", false),
        ("snapshot build", false),
        ("backup save", false),
        ("rerank export-training", false),
        ("instance identity", true),
    ];
    let argv = |name: &str, root: &std::path::Path, db: &std::path::Path| {
        let words: Vec<std::ffi::OsString> = match name {
            "index" => vec![
                "index".into(),
                "--repo".into(),
                root.join("repo").into(),
                "--db".into(),
                db.into(),
            ],
            "daemon start" => vec!["daemon".into(), "--db".into(), db.into(), "start".into()],
            "pull" => vec![
                "pull".into(),
                "https://example.invalid/owner/repo.git".into(),
                "--db".into(),
                db.into(),
            ],
            "export" => vec!["export".into(), "--db".into(), db.into()],
            "snapshot build" => vec![
                "snapshot".into(),
                "build".into(),
                "--output".into(),
                root.join("snapshot-out").into(),
                "--db".into(),
                db.into(),
            ],
            "backup save" => vec![
                "backup".into(),
                "save".into(),
                root.join("out.nwsnap.zst").into(),
                "--db".into(),
                db.into(),
            ],
            "rerank export-training" => vec![
                "rerank".into(),
                "export-training".into(),
                "--db".into(),
                db.into(),
            ],
            "instance identity" => vec![
                "instance".into(),
                "identity".into(),
                "--db".into(),
                db.into(),
            ],
            other => panic!("no argv for {other}"),
        };
        words
    };
    let litter = |name: &str| {
        name.ends_with(".rerank-training.jsonl")
            || name == "daemon.pid"
            || name == "daemon.sock"
            || name.ends_with(".spawnlock")
            || name.ends_with(".publications")
            || name.ends_with(".write.lock")
            || name == "out.nwsnap.zst"
            || name == "snapshot-out"
    };
    let mut failures = Vec::new();
    for shape in ["directory", "text"] {
        for (name, takes_json) in commands {
            for json in [false, true] {
                if json && !takes_json {
                    continue;
                }
                let fixture = ExistingDbCliFixture::new();
                let root = fixture.db.parent().unwrap().to_path_buf();
                std::fs::create_dir(root.join("repo")).unwrap();
                std::fs::write(root.join("repo").join("main.js"), "function f() {}\n").unwrap();
                match shape {
                    "directory" => std::fs::create_dir(&fixture.db).unwrap(),
                    _ => std::fs::write(&fixture.db, b"important user notes\n").unwrap(),
                }
                let before = fixture.tree();
                let mut command = fixture.command();
                command.args(argv(name, &root, &fixture.db));
                if json {
                    command.arg("--json");
                }
                let output = match command.output() {
                    Ok(output) => output,
                    Err(error) => {
                        failures.push(format!(
                            "{shape} {name}: bounded invocation failed: {error}"
                        ));
                        continue;
                    }
                };
                let stderr = String::from_utf8_lossy(&output.stderr);
                if output.status.success() {
                    failures.push(format!("{shape} {name}: exited 0: {stderr}"));
                }
                if json {
                    match serde_json::from_slice::<serde_json::Value>(&output.stdout) {
                        Ok(envelope) if envelope["code"] == "nestweaver::db_unusable" => {}
                        other => failures.push(format!(
                            "{shape} {name} --json: no admission envelope: {other:?}"
                        )),
                    }
                } else if !(stderr.contains("not a NestWeaver database")
                    || stderr.contains("is a directory"))
                {
                    failures.push(format!("{shape} {name}: not the typed refusal: {stderr}"));
                }
                let after = fixture.tree();
                let created: Vec<_> = after
                    .keys()
                    .filter(|path| !before.contains_key(*path))
                    .filter(|path| {
                        path.file_name()
                            .is_some_and(|file| litter(&file.to_string_lossy()))
                    })
                    .collect();
                if !created.is_empty() {
                    failures.push(format!("{shape} {name}: left {created:?}"));
                }
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// nw-0mfo counterweight: `index` still creates a database at a fresh path
/// and initialises a zero-byte file.
#[test]
fn index_admits_a_fresh_db_path_and_a_zero_byte_file() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    std::fs::write(repo.join("main.js"), "function f() {}\n").unwrap();
    let fresh = dir.path().join("fresh.lbug");
    let zero = dir.path().join("zero.lbug");
    std::fs::write(&zero, b"").unwrap();
    for db in [&fresh, &zero] {
        let output = nestweaver_cmd()
            .args(["index", "--repo"])
            .arg(&repo)
            .arg("--db")
            .arg(db)
            .output()
            .unwrap();
        assert_eq!(
            output.status.code(),
            Some(0),
            "{}: {}",
            db.display(),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            std::fs::metadata(db).unwrap().len() > 0,
            "{} must hold a database",
            db.display()
        );
    }
}

// ── nw-295: `--since` was never parsed ────────────────────────────────────
//
// `since` went straight into `WHERE n.modified_at >= $since`. `modified_at` is
// a String column, so that is a LEXICOGRAPHIC comparison which cannot fail:
// `"garbage"` leads with `'g'` (0x67) and every stored timestamp with `'2'`
// (0x32), so an unparseable value matched no note and silently dropped every
// Note and Section from the answer — byte-identical to `--since 2099-12-31`.
//
// The failure direction is the harmful one. It does not no-op; it narrows the
// result toward emptiness while reporting success, so the caller reads "this
// project has no notes" off a typo.

/// Every `--since` that reaches a lexicographic comparison, with the command
/// name and the flag's own value. `brain refresh` is deliberately in the list:
/// it already validated (via `parse_iso8601_to_system_time`) before nw-295, and
/// its presence here is what makes this a sweep over the flag rather than a
/// re-statement of the two sites that were broken.
const SINCE_ACCEPTING_COMMANDS: &[&[&str]] = &[
    &["project-context", "anything"],
    &["brain", "context", "anything"],
];

#[test]
fn an_unparseable_since_is_refused_rather_than_silently_matching_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("test.lbug");
    drop(nestweaver_store::GraphStore::open_or_create(&db_path).unwrap());

    for command in SINCE_ACCEPTING_COMMANDS {
        let output = nestweaver_cmd()
            .args(*command)
            .args(["--db", &db_path.display().to_string()])
            .args(["--since", "garbage"])
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            !output.status.success(),
            "`{}` --since garbage must FAIL. Exiting 0 with a filtered answer is \
             how a typo reads as 'this project has no recent notes'.\nstdout={}\nstderr={stderr}",
            command.join(" "),
            String::from_utf8_lossy(&output.stdout)
        );
        assert!(
            stderr.contains("since") || stderr.contains("garbage"),
            "the refusal must name the flag or the value it rejected, or the \
             caller cannot tell it apart from any other failure:\n{stderr}"
        );
    }
}

/// The counterweight, and the one that matters most: a validator that rejects
/// a currently-working input is a regression dressed as a fix. A bare
/// `YYYY-MM-DD` is not RFC 3339, is the natural thing to type, and works
/// today — an Rfc3339-only parser would break it.
#[test]
fn a_bare_calendar_date_is_still_accepted_by_since() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("test.lbug");
    drop(nestweaver_store::GraphStore::open_or_create(&db_path).unwrap());

    for command in SINCE_ACCEPTING_COMMANDS {
        for value in [
            "2026-01-31",
            "2026-01-31T00:00:00Z",
            "2026-01-31T02:00:00+02:00",
        ] {
            let output = nestweaver_cmd()
                .args(*command)
                .args(["--db", &db_path.display().to_string()])
                .args(["--since", value])
                .output()
                .unwrap();
            let stderr = String::from_utf8_lossy(&output.stderr);
            // The command may still fail for its OWN reasons (no such project
            // in an empty graph); what it may not do is reject the timestamp.
            assert!(
                !stderr.contains("--since") && !stderr.contains(&format!("'{value}'")),
                "`{}` --since {value} must be accepted:\n{stderr}",
                command.join(" ")
            );
        }
    }
}

// ── F-DC-11: `summary --level cluster` computed `total` AFTER the cap ──────
//
// `generate_cluster_summaries` truncated to 50 and returned a bare `Vec`,
// which has nowhere to say "I dropped some". The CLI then took `total` from
// the already-capped vector, so a 71,184-community graph reported
// `{returned: 50, total: 50, truncated: false}` — the cap made invisible in
// exactly the two fields that exist to disclose it.
//
// The honesty machinery already existed for `SummaryLevel::Symbol`
// (`generate_symbol_summaries_bounded` -> `cap_dropped`) and was wired for
// that level only.

/// 60 modules with three functions each, calling only within their own module.
/// That is 60 disjoint components of size 3 — comfortably over the cap of 50,
/// and with no cross-module edge that could let the clusterer merge them.
fn write_sixty_disjoint_communities(root: &std::path::Path) {
    let src = root.join("src");
    std::fs::create_dir_all(&src).unwrap();
    for i in 1..=60 {
        std::fs::write(
            src.join(format!("m{i}.js")),
            format!(
                "export function alpha{i}() {{ return beta{i}() + gamma{i}(); }}\n\
                 export function beta{i}() {{ return gamma{i}(); }}\n\
                 export function gamma{i}() {{ return {i}; }}\n"
            ),
        )
        .unwrap();
    }
}

#[test]
fn summary_at_cluster_level_reports_the_pre_cap_match_count() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("test.lbug");
    write_sixty_disjoint_communities(dir.path());

    nestweaver_cmd()
        .args(["index", "--repo"])
        .arg(dir.path())
        .arg("--db")
        .arg(&db_path)
        .assert()
        .success();

    let output = nestweaver_cmd()
        .args(["summary", "--level", "cluster", "--json"])
        .arg("--db")
        .arg(&db_path)
        .args(["--token-budget", "0"])
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let value: serde_json::Value = serde_json::from_str(&stdout)
        .unwrap_or_else(|e| panic!("summary --json must emit JSON ({e}):\n{stdout}"));

    let returned = value["returned"].as_u64().unwrap();
    let total = value["total"].as_u64().unwrap();
    let truncated = value["truncated"].as_bool().unwrap();

    // The counterweight first: if the cap did not bite, this test proves
    // nothing and must say so rather than passing vacuously.
    assert_eq!(
        returned, 50,
        "this fixture exists to exercise the 50-cluster cap; if it did not \
         bite, the assertions below are vacuous:\n{stdout}"
    );
    assert!(
        total > returned,
        "`total` must count what MATCHED, not what survived the cap. Reporting \
         `total == returned` beside a capped list is not merely imprecise — it \
         is the one number a caller would use to decide whether to look \
         further, saying there is nothing further to look at. \
         got total={total}, returned={returned}"
    );
    assert!(
        truncated,
        "`returned == total` and `truncated: false` together are a claim that \
         the answer is complete. It was not."
    );
}

/// The third offender, and the reason this file sweeps all four levels rather
/// than fixing the one that was reported. `HUB_COUNT` is an internal 30 that
/// the caller never stated, so `total: 30` is not a truncation notice — it is
/// a claim that the graph HAS thirty hubs.
///
/// `File` is uncapped and `Symbol`'s cap is 500, so on this fixture only
/// `Cluster` (50) and `Hub` (30) can bite; measured before the fix, both
/// reported `total == returned` and `truncated: false`.
#[test]
fn summary_at_hub_level_reports_the_candidate_population() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("test.lbug");
    write_sixty_disjoint_communities(dir.path());

    nestweaver_cmd()
        .args(["index", "--repo"])
        .arg(dir.path())
        .arg("--db")
        .arg(&db_path)
        .assert()
        .success();

    let output = nestweaver_cmd()
        .args(["summary", "--level", "hub", "--json"])
        .arg("--db")
        .arg(&db_path)
        .args(["--token-budget", "0"])
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let value: serde_json::Value = serde_json::from_str(&stdout)
        .unwrap_or_else(|e| panic!("summary --json must emit JSON ({e}):\n{stdout}"));

    let returned = value["returned"].as_u64().unwrap();
    let total = value["total"].as_u64().unwrap();
    assert_eq!(
        returned, 30,
        "this fixture exists to exercise the internal 30-hub bound; if it did \
         not bite the assertion below is vacuous:\n{stdout}"
    );
    assert!(
        total > returned,
        "180 symbols carry code edges in this fixture, so 30 is a selection \
         from a much larger candidate set, not the size of it. \
         got total={total}, returned={returned}"
    );
    assert!(
        value["truncated"].as_bool().unwrap(),
        "a bound the caller never asked for and cannot see must at minimum be \
         disclosed:\n{stdout}"
    );
}

// ── nw-289 (deeper property): a generation advance orphans its artifacts ───
//
// `.manifests.json` is an identity- AND generation-bound artifact: its
// envelope records `source_graph_generation`, and `load_manifest_cache_for_db`
// refuses to decode it when that no longer matches the live graph. The
// deletion path already handles this — it reads the manifest payload at
// generation N, advances to N+1, and republishes at N+1. The index/watcher
// path advances the generation and does not.
//
// A markdown/vault index cannot change any code manifest, so the payload stays
// correct while its BINDING goes stale. The graph then has no manifests for as
// long as nobody runs a code index, and every CLI consumer loads them with
// `.unwrap_or_default()` — so the failure is not an error, it is
// `dead-code` losing its manifest-driven entry points and `suggest-links`
// losing its cross-repo signal, both silently.

#[test]
fn a_vault_index_does_not_orphan_the_code_manifest_cache() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("repo");
    let vault = dir.path().join("vault");
    std::fs::create_dir_all(repo.join("src")).unwrap();
    std::fs::create_dir_all(&vault).unwrap();
    std::fs::write(
        repo.join("package.json"),
        r#"{"name":"demo-pkg","version":"1.2.3","dependencies":{"left-pad":"^1.0.0"}}"#,
    )
    .unwrap();
    std::fs::write(
        repo.join("src/a.js"),
        "export function hello(){return 1;}\n",
    )
    .unwrap();
    std::fs::write(vault.join("n.md"), "# Note\n").unwrap();

    let db_path = dir.path().join("test.lbug");

    nestweaver_cmd()
        .args(["index", "--repo"])
        .arg(&repo)
        .arg("--db")
        .arg(&db_path)
        .assert()
        .success();

    // Baseline: the code index leaves the cache readable. If it did not, the
    // assertion after the vault index would prove nothing about the vault.
    {
        let store = nestweaver_store::GraphStore::open_or_create(&db_path).unwrap();
        let manifests = nestweaver_engine::load_manifest_cache_for_db(&store, &db_path)
            .expect("a code index must leave its own manifest cache readable");
        assert!(
            !manifests.is_empty(),
            "the fixture must actually produce manifests, or the test below is \
             vacuous"
        );
    }

    nestweaver_cmd()
        .args(["brain", "add"])
        .arg(&vault)
        .arg("--db")
        .arg(&db_path)
        .assert()
        .success();

    let store = nestweaver_store::GraphStore::open_or_create(&db_path).unwrap();
    let manifests = nestweaver_engine::load_manifest_cache_for_db(&store, &db_path).expect(
        "indexing a VAULT advanced the graph generation and left the code \
         manifest cache bound to the previous one. A markdown index cannot \
         change a code manifest, so the payload is still correct — only its \
         binding went stale, and every CLI consumer swallows that with \
         `.unwrap_or_default()`",
    );
    assert!(
        !manifests.is_empty(),
        "and it must still carry the manifests, not merely decode to an empty \
         map — an invalidation that silently becomes 'this repo has no \
         manifests' is the same outcome with a different spelling"
    );
}

// ── F-DC-7: the adaptive cluster resolution has exactly one definition ─────
//
// Community IDs are ASSIGNMENT-dependent, so two runs at different
// resolutions produce two different ID SPACES rather than two orderings of
// one. Five copies of the 0.3/0.5 rule existed; the fifth
// (`generate_cluster_summaries`) was hard-coded to 1.0, which is how
// `summary --level cluster` came to emit IDs that `cluster <id>` could not
// resolve — 26 of 50.
//
// A behavioural test cannot catch the recurrence: every surviving copy agreed
// with the authority, so an end-to-end assertion passes on a tree with all of
// them restored. The defect appears only when one copy is edited and the
// others are not. What IS checkable is that no second copy exists.
//
// This lives in the integration suite, not beside the code, because a sweep
// that scans `src/main.rs` from within `src/main.rs` matches its own predicate
// and its own fixture. The alternative — teaching it to skip its own module —
// is the over-skipping that once let a `src/main.rs` check pass against a tree
// with the known bugs restored, by cutting the file at line 548 of 29,000.

fn cli_source() -> String {
    std::fs::read_to_string(std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/main.rs"))
        .expect("src/main.rs must be readable")
}

#[test]
fn the_adaptive_cluster_resolution_is_not_open_coded_in_the_cli() {
    let source = cli_source();
    // Matched as a PAIR: either literal alone appears legitimately — 0.5 is a
    // common default and 10_000 a common bound — so either alone would be a
    // sweep that cries wolf and gets deleted.
    let offenders: Vec<&str> = source
        .lines()
        .map(str::trim)
        .filter(|line| line.contains("10_000") && line.contains("0.3"))
        .collect();
    assert!(
        offenders.is_empty(),
        "the adaptive cluster resolution must come from \
         `nestweaver_engine::default_cluster_resolution`, not be restated in \
         the CLI — a private copy silently re-partitions the graph and makes \
         the IDs every other command emits unaddressable. Found:\n{}",
        offenders.join("\n")
    );
}

/// The counterweight. A sweep's silence means nothing unless it can be shown
/// to SEE the shape it forbids, and to be reading the whole file.
#[test]
fn the_cluster_resolution_sweep_can_detect_what_it_forbids() {
    let restored = "                    let adaptive = if count > 10_000 { 0.3 } else { 0.5 };";
    assert!(
        restored.trim().contains("10_000") && restored.trim().contains("0.3"),
        "the predicate must match the literal form the removed copies had"
    );

    let source = cli_source();
    assert!(
        source.lines().count() > 30_000,
        "the sweep reads {} lines of src/main.rs; if that ever collapses to a \
         prefix, the test above passes by not looking",
        source.lines().count()
    );
}

// ── nw-311 / D2-E4: `service-summary` renders the pre-resolver shape ───────
//
// `nestweaver_engine::query::service_summary` is the single resolver: it
// returns the chosen service FLATTENED alongside `matched`, `alternatives` and
// `entry_points`, and carries the ambiguity text as
// `ServiceSummary::ambiguity_warning`. The CLI calls neither. Its daemon
// branch deserializes the envelope back down to a bare `Service` — which still
// succeeds, because the service is flattened, so nothing looks broken — and
// its direct branch re-implements the resolution with its own
// `list_services` + filter and its own copy of the warning.
//
// Two consequences. The daemon route drops the ambiguity disclosure entirely,
// which is the divergence nw-311 is about. And BOTH routes drop the entry
// points, which `--help` has always promised: "Show a service summary with
// entry points".

/// Two services with the same name, in two repos, each with one entry-point
/// symbol and one ordinary symbol so the entry-point filter has something to
/// exclude. Persistent (not in-memory) because the CLI opens by path.
fn seed_ambiguous_services(db_path: &std::path::Path) {
    use nestweaver_schema::{Repo, Service, Symbol, SymbolKind, Visibility};

    let store = nestweaver_store::GraphStore::open_or_create(db_path).unwrap();
    for i in 0..2 {
        let repo_uid = format!("repo:test:{i:012x}");
        store
            .insert_repo(&Repo {
                uid: repo_uid.clone(),
                url: format!("https://github.com/example/r{i}"),
                indexed_sha: "abc123".to_string(),
                staleness_commits_behind: 0,
                instance_id: "default".to_string(),
                name: Some(format!("r{i}")),
                root_path: None,
            })
            .unwrap();
        let svc_uid = format!("svc:{repo_uid}:{i:012x}");
        store
            .insert_service(&Service {
                uid: svc_uid.clone(),
                name: "checkout".to_string(),
                repo_uid: repo_uid.clone(),
                summary: None,
                summary_hash: None,
                embedding: None,
            })
            .unwrap();
        let mk = |suffix: &str, name: &str, entry: bool| Symbol {
            uid: format!("sym:{repo_uid}:{suffix}"),
            name: name.to_string(),
            kind: SymbolKind::Function,
            repo_uid: repo_uid.clone(),
            file_path: format!("src/{suffix}.rs"),
            start_line: 1,
            end_line: 2,
            signature: format!("fn {name}()"),
            summary: None,
            content_hash: format!("{repo_uid}:{suffix}"),
            embedding: None,
            pagerank_score: None,
            is_entry_point: entry,
            entry_point_kind: None,
            visibility: Visibility::Inferred,
            type_info: None,
            framework_hint: None,
            canonical_id: None,
        };
        let entry = mk("entry", "handler", true);
        let plain = mk("plain", "helper", false);
        store.insert_symbol(&entry).unwrap();
        store.insert_symbol(&plain).unwrap();
        store
            .batch_insert_service_symbol_edges(&[
                (svc_uid.as_str(), entry.uid.as_str()),
                (svc_uid.as_str(), plain.uid.as_str()),
            ])
            .unwrap();
    }
    drop(store);
}

#[test]
fn service_summary_json_carries_the_resolvers_disclosure() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("test.lbug");
    seed_ambiguous_services(&db_path);

    let output = nestweaver_cmd()
        .args(["service-summary", "checkout", "--json"])
        .arg("--db")
        .arg(&db_path)
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let value: serde_json::Value = serde_json::from_str(&stdout)
        .unwrap_or_else(|e| panic!("--json must emit JSON ({e}):\n{stdout}"));

    // The flattened `Service` must still be there — the envelope is a
    // SUPERSET, so an existing consumer keeps working.
    assert!(
        value.get("uid").is_some() && value["name"] == "checkout",
        "the payload must stay a superset of the bare Service it replaced:\n{stdout}"
    );
    assert_eq!(
        value["matched"], 2,
        "two services carry this name; a payload that cannot say so is how \
         `service-summary` silently answered one of several questions:\n{stdout}"
    );
    assert_eq!(
        value["alternatives"].as_array().map(Vec::len),
        Some(1),
        "the candidate it did NOT choose must be listed, or the caller cannot \
         re-ask unambiguously:\n{stdout}"
    );
    assert_eq!(
        value["entry_points"].as_array().map(Vec::len),
        Some(1),
        "`--help` says 'Show a service summary with entry points'; the one \
         entry-point symbol must be there and the ordinary symbol must \
         not:\n{stdout}"
    );
}

#[test]
fn service_summary_text_warns_about_ambiguity_and_lists_entry_points() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("test.lbug");
    seed_ambiguous_services(&db_path);

    let output = nestweaver_cmd()
        .args(["service-summary", "checkout"])
        .arg("--db")
        .arg(&db_path)
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);

    assert!(
        stderr.contains("matches 2 services"),
        "an ambiguous name must warn, on stderr, naming the count:\n{stderr}"
    );
    assert!(
        stdout.contains("handler"),
        "the entry point `--help` promises must actually be printed:\n{stdout}"
    );
    assert!(
        !stdout.contains("helper"),
        "and only ENTRY POINTS — listing every symbol in the service would be \
         a different command:\n{stdout}"
    );
}

/// nw-261. Wrap position must not be an ambient input to the suite.
///
/// The failure this closes is real and has fired: a phrase the code emits
/// contiguously arrives at a `stderr.contains(...)` assertion split across
/// miette's box-drawing gutter, so the assertion fails for a RENDERING reason
/// while the message is exactly right. The audit found nine more assertions
/// with the same exposure in `tests/daemon_test.rs`, all inside one
/// Linux-gated test nobody can reproduce locally.
///
/// Flattening each assertion is the local fix and it only protects the
/// assertions someone remembered to flatten. `NESTWEAVER_DIAGNOSTIC_WIDTH`
/// pins the wrap column instead, which does two things flattening cannot:
/// it covers assertions nobody has audited, and it makes the property
/// TESTABLE — a wrap that previously depended on the tempdir path and the
/// terminal can now be forced.
///
/// The first assertion is the vacuity guard, and it is the same one
/// `flatten_diagnostic_recovers_a_phrase_miette_wrapped` uses: if the fixture
/// does not actually reproduce the wrap, the test below it proves nothing.
#[test]
fn a_diagnostic_phrase_survives_a_narrow_render() {
    // Chosen because width 40 wraps between `--repo` and `<path>`, which is
    // what makes the vacuity guard below meaningful.
    const PHRASE: &str = "index --repo <path>";
    let dir = tempfile::tempdir().unwrap();
    let missing = dir.path().join("nope.lbug");

    let narrow = nestweaver_cmd()
        .env("NESTWEAVER_DIAGNOSTIC_WIDTH", "40")
        .args(["hubs", "--db"])
        .arg(&missing)
        .output()
        .unwrap();
    let raw = String::from_utf8_lossy(&narrow.stderr).to_string();

    assert!(
        raw.contains("nestweaver index"),
        "the fixture must reach the diagnostic at all: {raw}"
    );
    assert!(
        !raw.contains(PHRASE),
        "the fixture must reproduce the WRAP at width 40, or this test proves \
         nothing — `NESTWEAVER_DIAGNOSTIC_WIDTH` is not being honoured and the \
         render used the ambient width: {raw}"
    );
    assert!(
        flatten_miette(&narrow.stderr).contains(PHRASE),
        "flattening must recover a phrase miette wrapped, which is the whole \
         reason a width-dependent assertion is a false failure: {raw}"
    );

    // Counterweight: unset must be TODAY's behaviour exactly. A knob that
    // changed the default would be a user-visible rendering change shipped to
    // make a test convenient.
    let ambient = nestweaver_cmd()
        .env_remove("NESTWEAVER_DIAGNOSTIC_WIDTH")
        .args(["hubs", "--db"])
        .arg(&missing)
        .output()
        .unwrap();
    assert!(
        flatten_miette(&ambient.stderr).contains(PHRASE),
        "{}",
        String::from_utf8_lossy(&ambient.stderr)
    );
}

/// nw-1072: a report written to a pipe is not hard-wrapped, so a long path and
/// the `nestweaver <command>` remedy stay in one piece for whatever reads the
/// pipe. Fails while the handler wraps at miette's default 80 columns.
#[test]
fn a_piped_error_report_keeps_a_long_path_and_remedy_on_one_line() {
    let dir = tempfile::tempdir().unwrap();
    let missing = dir
        .path()
        .join("a-deliberately-long-directory-name-to-pass-eighty-columns")
        .join("does-not-exist-with-a-long-enough-name.lbug");

    let output = nestweaver_cmd()
        .env_remove("NESTWEAVER_DIAGNOSTIC_WIDTH")
        .args(["hubs", "--db"])
        .arg(&missing)
        .output()
        .unwrap();
    let raw = String::from_utf8_lossy(&output.stderr).to_string();
    assert!(
        raw.contains(&missing.display().to_string()),
        "the path must stay on one line: {raw}"
    );
    assert!(
        raw.contains("`nestweaver index --repo <path>`"),
        "the remedy must stay in one piece: {raw}"
    );
}

/// nw-1072: `--no-color` and `--plain` turn colour off in clap's own usage
/// errors, not just in tracing. `CLICOLOR_FORCE` makes clap colour a pipe, so
/// the test needs no terminal; the control proves the colour is really there.
#[test]
fn no_color_and_plain_flags_remove_colour_from_usage_errors() {
    let run = |extra: &[&str]| {
        let output = nestweaver_cmd()
            .env("CLICOLOR_FORCE", "1")
            .env_remove("NO_COLOR")
            .args(extra)
            .args(["search", "--bogus"])
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(64));
        String::from_utf8_lossy(&output.stderr).to_string()
    };
    assert!(
        run(&[]).contains('\x1b'),
        "control: a forced-colour usage error carries escapes"
    );
    for flag in ["--no-color", "--plain"] {
        let before = run(&[flag]);
        assert!(
            !before.contains('\x1b'),
            "{flag} before the command: {before:?}"
        );
        // The flag is global: after the subcommand it counts too.
        let after = nestweaver_cmd()
            .env("CLICOLOR_FORCE", "1")
            .env_remove("NO_COLOR")
            .args(["search", "--bogus", flag])
            .output()
            .unwrap();
        assert_eq!(after.status.code(), Some(64));
        assert!(
            !String::from_utf8_lossy(&after.stderr).contains('\x1b'),
            "{flag} after the command: {after:?}"
        );
        // Counterweight: after `--` the token is a positional, not the flag.
        let positional = nestweaver_cmd()
            .env("CLICOLOR_FORCE", "1")
            .env_remove("NO_COLOR")
            .args(["search", "--bogus", "--", flag])
            .output()
            .unwrap();
        assert_eq!(positional.status.code(), Some(64));
        assert!(
            String::from_utf8_lossy(&positional.stderr).contains('\x1b'),
            "{flag} after `--` must not count: {positional:?}"
        );
    }
}

/// nw-1072: `main()` really hands the flags and `NO_COLOR` to the error-report
/// handler. `FORCE_COLOR` makes miette colour a pipe (control), and `--no-color`,
/// `--plain` and `NO_COLOR` each beat it.
#[test]
fn error_report_colour_follows_flags_and_no_color_over_force_color() {
    let dir = tempfile::tempdir().unwrap();
    let missing = dir.path().join("absent.lbug");
    let run = |extra: &[&str], no_color: Option<&str>| {
        let mut cmd = nestweaver_cmd();
        cmd.env("FORCE_COLOR", "1")
            .env_remove("NO_COLOR")
            .env_remove("CLICOLOR_FORCE");
        if let Some(value) = no_color {
            cmd.env("NO_COLOR", value);
        }
        let output = cmd
            .args(extra)
            .args(["hubs", "--db"])
            .arg(&missing)
            .output()
            .unwrap();
        String::from_utf8_lossy(&output.stderr).to_string()
    };
    assert!(
        run(&[], None).contains('\x1b'),
        "control: a forced-colour report carries escapes"
    );
    for flag in ["--no-color", "--plain"] {
        let report = run(&[flag], None);
        assert!(!report.contains('\x1b'), "{flag}: {report:?}");
    }
    let report = run(&[], Some("1"));
    assert!(!report.contains('\x1b'), "NO_COLOR=1: {report:?}");
}

/// nw-259(a). A token-budget cut must not tell the caller it hit `--limit`.
///
/// The `context` arm carries three caps and had one `truncated` boolean and one
/// `limit` field to explain all of them, so a BUDGET cut set `truncated` and
/// left `limit` at whatever the earlier cap set — reporting "TRUNCATED at limit
/// 500 — pass --limit for more" for a cut `--limit` did not make and cannot
/// undo. An agent following that remedy raises `--limit`, gets the same rows,
/// and has no next move. That is an nw-334 instance none of the four shipped
/// tiers can see: it is not a `CliDiagnostic`, not an environment variable, and
/// not a backtick-quoted subcommand.
///
/// The counterweight is the second half: a genuine LIMIT cut must still say
/// `--limit`, or deleting the message entirely would pass.
#[test]
fn a_context_budget_cut_names_the_budget_and_a_limit_cut_names_the_limit() {
    let dir = tempfile::tempdir().unwrap();
    let repo_dir = dir.path().join("repo");
    let db_path = dir.path().join("test.lbug");
    std::fs::create_dir_all(&repo_dir).unwrap();
    std::fs::write(
        repo_dir.join("a.js"),
        "export function mainA(x){return helperB(x)+helperC(x);}\n\
         export function helperB(n){return helperC(n)+1;}\n\
         export function helperC(n){return n*3;}\n\
         export function extraB(n){return n-1;}\n\
         export function otherC(n){return n+7;}\n",
    )
    .unwrap();
    nestweaver_cmd()
        .args([
            "index",
            "--repo",
            &repo_dir.display().to_string(),
            "--db",
            &db_path.display().to_string(),
        ])
        .assert()
        .success();

    // `--stats` is what prints the truncation clause.
    let budget = nestweaver_cmd()
        .args([
            "--stats",
            "context",
            "mainA",
            "--token-budget",
            "1",
            "--db",
            &db_path.display().to_string(),
        ])
        .output()
        .unwrap();
    let stderr = flatten_miette(&budget.stderr);
    assert!(
        stderr.contains("TRUNCATED"),
        "the fixture must actually truncate, or this test proves nothing: {stderr}"
    );
    assert!(
        !stderr.contains("pass --limit for more"),
        "a token-budget cut prescribed `--limit`, which cannot change the \
         outcome — the budget is what cut, and it cut LAST: {stderr}"
    );
    assert!(
        stderr.contains("--token-budget"),
        "the message must name the cap that actually cut: {stderr}"
    );

    let limited = nestweaver_cmd()
        .args([
            "--stats",
            "context",
            "mainA",
            "--limit",
            "1",
            "--db",
            &db_path.display().to_string(),
        ])
        .output()
        .unwrap();
    let stderr = flatten_miette(&limited.stderr);
    assert!(
        stderr.contains("pass --limit for more"),
        "a real limit cut must still say so, or deleting the message would \
         satisfy the assertions above: {stderr}"
    );
}

/// nw-366. `frontmatter_raw` is an additive column populated by
/// `ALTER TABLE ... DEFAULT ''`, which fills the COLUMN and not the DATA. Every
/// note indexed by 8.0.0 therefore reads back empty, both regex collectors
/// `continue` past it, and an upgrader who does not re-index keeps nw-298's
/// symptom on a binary that contains the fix — silently.
///
/// Two halves, and the second is the one this project keeps getting wrong:
///
///  1. `brain status` must DISCLOSE the deficit, and
///  2. the remedy it prints must be EXECUTED here, not asserted as a string.
///
/// The ticket proposed `brain add --force`. There is no `--force` on `Add` or
/// on `Refresh` — shipping that string would have reintroduced the exact class
/// of defect (nw-328, nw-318, nw-259a) this fix is disclosing. `brain refresh
/// <root>` is run below and its effect is measured.
#[test]
fn a_pre_column_note_is_disclosed_and_the_printed_remedy_actually_fixes_it() {
    let dir = tempfile::tempdir().unwrap();
    let vault = dir.path().join("vault");
    std::fs::create_dir_all(&vault).unwrap();
    std::fs::write(
        vault.join("note.md"),
        "---\nstatus: loadbearingtoken\n---\n\n# A note\n\nBody text.\n",
    )
    .unwrap();
    let db = dir.path().join("scratch.lbug");

    // A real index, so the row shape is the product's own and not a fixture's.
    nestweaver_cmd()
        .args(["brain", "add"])
        .arg(&vault)
        .arg("--db")
        .arg(&db)
        .assert()
        .success();

    // Now reproduce the pre-column state exactly: the Note row keeps its parsed
    // `frontmatter` (8.0.0 wrote that) and loses `frontmatter_raw` (the column
    // did not exist). `content_hash` is PRESERVED — so this also tests the
    // claim the remedy rests on, that the vault path has no unchanged-file
    // short-circuit. If `brain refresh` skipped the file, the assertions below
    // would fail and the remedy would be wrong.
    {
        let store = nestweaver_store::GraphStore::open(&db).unwrap();
        let notes = store.list_notes(None).unwrap();
        assert_eq!(notes.len(), 1, "precondition: one indexed note");
        for note in notes {
            assert!(
                note.frontmatter_raw.is_some(),
                "precondition: this binary DOES write frontmatter_raw"
            );
            store.delete_note_cascade(&note.uid).unwrap();
            let mut legacy = note.clone();
            legacy.frontmatter_raw = None;
            store.insert_note(&legacy).unwrap();
        }
        assert_eq!(
            store
                .count_notes_predating_frontmatter_indexing(None)
                .unwrap(),
            1,
            "precondition: the deficit is present"
        );
    }

    // Half 1 — the deficit is DISCLOSED, and the disclosure names the vault the
    // remedy has to be pointed at.
    let status = nestweaver_cmd()
        .args(["brain", "status", "--db"])
        .arg(&db)
        .output()
        .unwrap();
    let rendered = format!(
        "{}{}",
        String::from_utf8_lossy(&status.stdout),
        String::from_utf8_lossy(&status.stderr)
    );
    assert!(
        rendered.contains("brain refresh"),
        "a deficit nobody can see is the defect itself: {rendered}"
    );
    assert!(
        rendered.contains(vault.to_str().unwrap()),
        "and the remedy must name WHICH vault to refresh: {rendered}"
    );
    assert!(
        !rendered.contains("--force"),
        "there is no --force on `brain add` or `brain refresh`; printing one \
         would be the very defect being disclosed: {rendered}"
    );

    // Half 2 — RUN the remedy that was printed, then measure.
    nestweaver_cmd()
        .args(["brain", "refresh"])
        .arg(&vault)
        .arg("--db")
        .arg(&db)
        .assert()
        .success();

    {
        let store = nestweaver_store::GraphStore::open_read_only(&db).unwrap();
        assert_eq!(
            store
                .count_notes_predating_frontmatter_indexing(None)
                .unwrap(),
            0,
            "the printed remedy must actually clear the deficit"
        );
        let hits = store
            .regex_search("loadbearingtoken", None, None, Some(10), Some(5_000))
            .unwrap();
        assert!(
            hits.results.iter().any(|r| r.kind == "Frontmatter"),
            "and the SYMPTOM must be gone: frontmatter text that is in the file \
             must be findable again, which is what the count stands in for: {:?}",
            hits.results
        );
    }

    // The counterweight: the disclosure must not fire on a healthy vault, or it
    // becomes noise that trains the operator to ignore it.
    let clean = nestweaver_cmd()
        .args(["brain", "status", "--db"])
        .arg(&db)
        .output()
        .unwrap();
    let clean_rendered = format!(
        "{}{}",
        String::from_utf8_lossy(&clean.stdout),
        String::from_utf8_lossy(&clean.stderr)
    );
    assert!(
        !clean_rendered.contains("brain refresh"),
        "a healthy vault must produce no backfill warning: {clean_rendered}"
    );
}

/// nw-367. `<db>.wal.checkpoint` left by a crash makes every read-only open
/// report *"Cannot open database in read-only mode while checkpoint is in
/// progress. Please retry later."* as a bare `nestweaver::error` with no help
/// text — advice to WAIT for a state that nothing later removes.
///
/// Round 2 declined to classify it because a checkpoint genuinely can be in
/// progress. It IS decidable: the engine takes `F_WRLCK` POSIX record locks on
/// `<db>.checkpoint.{intent,apply}.lock`, the kernel releases them when the
/// holder dies, and `releaseCheckpointLocks` runs AFTER the artifacts are
/// removed — so "no lock held, artifacts present" cannot describe a healthy
/// checkpoint.
///
/// This must NOT reach the corrupt-WAL runbook. That runbook moves the frozen
/// WAL aside, which discards committed transactions and then demands a full
/// re-index. A read-write open replays it and removes the debris itself — and
/// this test RUNS that, rather than asserting the sentence.
#[test]
fn stale_checkpoint_debris_is_named_and_its_remedy_is_executed() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("scratch.lbug");
    {
        let _store = nestweaver_store::GraphStore::open_or_create(&db).unwrap();
    }

    // The observed state, built with plain file operations: a frozen WAL plus
    // both lock files, and NO process holding either lock. The lock files are
    // present deliberately — the item claimed they were causal and they are
    // not (a lock file that merely exists returns early in the engine), so
    // including them proves the classification does not depend on them.
    let frozen = dir.path().join("scratch.lbug.wal.checkpoint");
    std::fs::write(&frozen, b"").unwrap();
    std::fs::write(dir.path().join("scratch.lbug.checkpoint.apply.lock"), b"").unwrap();
    std::fs::write(dir.path().join("scratch.lbug.checkpoint.intent.lock"), b"").unwrap();

    let output = nestweaver_cmd()
        .args(["brain", "status", "--db"])
        .arg(&db)
        .output()
        .unwrap();
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );

    assert!(
        combined.contains("db_checkpoint_debris"),
        "no process holds either checkpoint lock or the database write lock, so \
         this is debris and must be a NAMED condition — not `nestweaver::error` \
         with no remedy at all: {combined}"
    );
    assert!(
        !combined.contains("Please retry later"),
        "a state that never clears must not tell the operator to wait: {combined}"
    );
    assert!(
        !combined.contains("MOVE ASIDE"),
        "and it must NOT reach the corrupt-WAL runbook: moving a frozen WAL \
         aside discards committed transactions. A read-write open replays it: \
         {combined}"
    );

    // The remedy, RUN. `nestweaver daemon --db <path> start` is named in the
    // help because starting the daemon is the canonical read-write open; the
    // operation it performs on the database is exactly this one, and doing it
    // here keeps the test free of a spawned process.
    {
        let _store = nestweaver_store::GraphStore::open(&db).unwrap();
    }
    assert!(
        !frozen.exists(),
        "the engine's own recovery path must have replayed the frozen log and \
         removed it — that is what makes the printed remedy true"
    );
    nestweaver_store::GraphStore::open_read_only(&db)
        .expect("and the read-only open the operator was trying to make now succeeds");
}

/// The counterweight, and the reason round 2 declined to classify at all: a
/// checkpoint that IS in progress must keep today's transient message. Held
/// here by a real `fcntl` write lock taken by this test process, which is
/// precisely the evidence the classifier consults.
#[test]
fn a_genuinely_held_checkpoint_lock_stays_transient() {
    use std::os::unix::io::AsRawFd;

    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("scratch.lbug");
    {
        let _store = nestweaver_store::GraphStore::open_or_create(&db).unwrap();
    }
    std::fs::write(dir.path().join("scratch.lbug.wal.checkpoint"), b"").unwrap();

    let apply_path = dir.path().join("scratch.lbug.checkpoint.apply.lock");
    let apply = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(&apply_path)
        .unwrap();
    let mut fl: libc::flock = unsafe { std::mem::zeroed() };
    fl.l_type = libc::F_WRLCK as libc::c_short;
    fl.l_whence = libc::SEEK_SET as libc::c_short;
    fl.l_start = 0;
    fl.l_len = 0;
    assert_eq!(
        unsafe { libc::fcntl(apply.as_raw_fd(), libc::F_SETLK, &fl) },
        0,
        "precondition: this test process holds the checkpoint write lock"
    );

    // Only the CI direct-test artifact honors NESTWEAVER_NO_DAEMON. Elsewhere the
    // command routes through a daemon, whose writable open waits for the apply
    // lock this test holds, so without a deadline a local run hangs the whole
    // test binary instead of failing.
    let output = nestweaver_cmd()
        .args(["brain", "status", "--db"])
        .arg(&db)
        .timeout(std::time::Duration::from_secs(60))
        .output()
        .unwrap();
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        output.status.code().is_some(),
        "`brain status` did not exit normally (timed out after 60s, or killed by a \
         signal) while this test held the checkpoint apply lock. A timeout usually \
         means it was routed through the daemon, because the no-daemon bypass needs \
         the ci-direct-tests artifact: {combined}"
    );
    assert!(
        combined.contains("checkpoint is in progress")
            || combined.contains("checkpoint recovery is pending"),
        "precondition: the engine still refuses the read-only open: {combined}"
    );
    assert!(
        !combined.contains("db_checkpoint_debris"),
        "a LIVE checkpoint must not be called debris — that is an \
         unconditional attribution wearing the other hat: {combined}"
    );
    drop(apply);
}

/// nw-359 leg (2). `repair` never opens the database when the publication
/// marker is clean, so on a database that cannot be opened at all it prints
/// three true sentences — Database, Marker, "Index publication is CLEAN —
/// nothing to repair" — and exits 0.
///
/// (The item said it "prints nothing". It does not; the code prints three
/// lines. The precise version is the one with a fix: every sentence it prints
/// is TRUE and the EXIT CODE is the lie, and exit 0 is the one answer an
/// unattended caller acts on.)
#[test]
fn repair_does_not_report_success_over_a_database_it_cannot_open() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("scratch.lbug");
    {
        let _store = nestweaver_store::GraphStore::open_or_create(&db).unwrap();
    }
    // The nw-332 state, built without a crash: garbage in the WAL with no
    // `.shadow` beside it makes every open report an unreadable log.
    std::fs::write(dir.path().join("scratch.lbug.wal"), vec![0xABu8; 4096]).unwrap();
    let _ = std::fs::remove_file(dir.path().join("scratch.lbug.shadow"));

    let output = nestweaver_cmd()
        .args(["repair", "--db"])
        .arg(&db)
        .output()
        .unwrap();
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert_ne!(
        output.status.code(),
        Some(0),
        "exit 0 declares a repair that did not happen, on a database that \
         cannot be opened: {combined}"
    );
    assert!(
        combined.contains("MOVE ASIDE"),
        "and it must reach the ONE runbook, not a second phrasing: {combined}"
    );

    // The same probe must ALSO see nw-367's state, which is why nw-367 had to
    // land first: without its discriminator this arm would either miss the
    // condition or send a frozen WAL to the move-aside runbook, which discards
    // committed transactions.
    let debris_dir = tempfile::tempdir().unwrap();
    let debris_db = debris_dir.path().join("scratch.lbug");
    {
        let _store = nestweaver_store::GraphStore::open_or_create(&debris_db).unwrap();
    }
    std::fs::write(debris_dir.path().join("scratch.lbug.wal.checkpoint"), b"").unwrap();
    let debris = nestweaver_cmd()
        .args(["repair", "--db"])
        .arg(&debris_db)
        .output()
        .unwrap();
    let debris_out = format!(
        "{}{}",
        String::from_utf8_lossy(&debris.stdout),
        String::from_utf8_lossy(&debris.stderr)
    );
    assert_ne!(debris.status.code(), Some(0), "{debris_out}");
    assert!(
        debris_out.contains("db_checkpoint_debris"),
        "and it must carry nw-367's classification, not the corrupt-WAL \
         runbook: {debris_out}"
    );
}

/// The counterweight, and it is what keeps the probe from being a blanket
/// refusal: a HEALTHY database with a clean publication marker must still
/// report clean and still exit 0. Without this, `repair` could satisfy the
/// test above by failing always.
#[test]
fn repair_still_reports_a_clean_publication_on_a_healthy_database() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("scratch.lbug");
    {
        let _store = nestweaver_store::GraphStore::open_or_create(&db).unwrap();
    }

    let output = nestweaver_cmd()
        .args(["repair", "--db"])
        .arg(&db)
        .output()
        .unwrap();
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(output.status.code(), Some(0), "{combined}");
    assert!(
        combined.contains("CLEAN"),
        "a healthy database is still reported clean: {combined}"
    );

    // And the JSON route must agree on BOTH facts, or the two routes disagree
    // about whether a repair happened — the class this repo keeps re-finding.
    let json = nestweaver_cmd()
        .args(["repair", "--json", "--db"])
        .arg(&db)
        .output()
        .unwrap();
    assert_eq!(json.status.code(), Some(0));
    let payload: serde_json::Value =
        serde_json::from_slice(&json.stdout).expect("repair --json emits JSON");
    assert_eq!(payload["after"]["dirty"], serde_json::json!(false));
    assert_eq!(payload["error"], serde_json::Value::Null);
}

/// nw-359 leg (1). The product ships a runbook whose FIRST instruction is to
/// stop everything that opens this database, because starting a daemon against
/// a log whose records do not parse IS the crash-restart loop that took a graph
/// down for seven hours (nw-332). The product then auto-started one against
/// exactly that state, and what the operator saw was "daemon process exited
/// before becoming healthy" — a message about the spawn, describing a problem
/// in the database.
///
/// Autostart was a TRANSPORT decision made with no knowledge of STORAGE state:
/// not one frame in `ensure_daemon_impl` opened, stat'd or classified the
/// database. The guard is not new machinery — the store already classifies this
/// as `CorruptionKind::WalUnreadable` at the FFI boundary.
#[test]
fn a_command_that_would_autostart_refuses_an_unreadable_wal_and_names_the_database() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("scratch.lbug");
    {
        let _store = nestweaver_store::GraphStore::open_or_create(&db).unwrap();
    }
    std::fs::write(dir.path().join("scratch.lbug.wal"), vec![0xABu8; 4096]).unwrap();
    let _ = std::fs::remove_file(dir.path().join("scratch.lbug.shadow"));

    let state = tempfile::tempdir().unwrap();
    let runtime = tempfile::tempdir().unwrap();
    let sock = tempfile::tempdir().unwrap();

    // The DEFAULT route, the one that auto-starts — which is the whole point of
    // the item. `env_remove` rather than absence: an inherited
    // NESTWEAVER_NO_DAEMON would silently move this test off the path it exists
    // to cover, and `every_cli_invocation_pins_its_daemon_routing` requires the
    // choice to be explicit for exactly that reason.
    let output = StdCommand::new(env!("CARGO_BIN_EXE_nestweaver"))
        .args(["brain", "status", "--db"])
        .arg(&db)
        .env_remove("NESTWEAVER_NO_DAEMON")
        .env("XDG_STATE_HOME", state.path())
        .env("XDG_RUNTIME_DIR", runtime.path())
        .env("NESTWEAVER_SOCK_FALLBACK_DIR", sock.path())
        .env("NESTWEAVER_DAEMON_BOOT_TIMEOUT_SECS", "10")
        .output()
        .unwrap();
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );

    assert!(
        !combined.contains("did not become healthy")
            && !combined.contains("exited before becoming healthy"),
        "the refusal must name the DATABASE state, not report a spawn that was \
         never allowed to happen: {combined}"
    );
    assert!(
        combined.contains("db_wal_corrupt"),
        "and it must carry the corrupt-WAL classification so the CLI renders \
         the runbook rather than a transport error: {combined}"
    );
}

/// The counterweight, and it is the half that makes the guard honest: a
/// database that is merely UNREPLAYED, or carrying nw-367's checkpoint debris,
/// must still be allowed to start a daemon — a read-write open is the CORRECT
/// remedy for both, and for the debris it is the remedy this release prints. A
/// guard that refused there would be nw-333's unconditional attribution
/// pointing the other way.
#[test]
fn the_autostart_guard_only_refuses_a_log_no_open_can_replay() {
    use nestweaver_daemon::lifecycle::db_wal_unreadable;

    let dir = tempfile::tempdir().unwrap();

    // A database that does not exist yet: a cold start creating one.
    assert!(db_wal_unreadable(&dir.path().join("absent.lbug")).is_none());

    // A healthy database.
    let healthy = dir.path().join("healthy.lbug");
    {
        let _store = nestweaver_store::GraphStore::open_or_create(&healthy).unwrap();
    }
    assert!(db_wal_unreadable(&healthy).is_none());

    // nw-367's checkpoint debris: a read-only open is refused, and starting a
    // read-write daemon is the PUBLISHED remedy. Refusing here would break the
    // instruction shipped in the same release.
    let debris = dir.path().join("debris.lbug");
    {
        let _store = nestweaver_store::GraphStore::open_or_create(&debris).unwrap();
    }
    std::fs::write(dir.path().join("debris.lbug.wal.checkpoint"), b"").unwrap();
    assert!(
        nestweaver_store::GraphStore::open_read_only(&debris).is_err(),
        "precondition: the read-only open really is refused"
    );
    assert!(
        db_wal_unreadable(&debris).is_none(),
        "checkpoint debris must still be allowed to start a daemon — that IS \
         its remedy"
    );

    // And the one state it does refuse.
    let corrupt = dir.path().join("corrupt.lbug");
    {
        let _store = nestweaver_store::GraphStore::open_or_create(&corrupt).unwrap();
    }
    std::fs::write(dir.path().join("corrupt.lbug.wal"), vec![0xABu8; 4096]).unwrap();
    assert!(db_wal_unreadable(&corrupt).is_some());
}

/// nw-359 leg (3). `run` resolves the daemon decision exactly once, in
/// `resolve_use_daemon`, and `Commands::Instance` dropped it on the floor:
/// `run_instance` took no `use_daemon` at all, so `instance merge` connected —
/// and therefore auto-started a daemon — with the caller's bypass nowhere in
/// sight and nothing said about it.
///
/// The item's stated trigger was wrong and is corrected here. Bare
/// `NESTWEAVER_NO_DAEMON=1` routing through the daemon is CORRECT by policy:
/// The internal CI feature, `NESTWEAVER_ALLOW_NO_DAEMON`, and a GitHub
/// Actions runner context must all be present to grant a bypass. The case that
/// matters is the one where the bypass IS granted.
///
/// The cost is concrete and is already recorded elsewhere in this repo:
/// `tests/error_remedy_test.rs` stops the daemon by hand after running this
/// exact command, with a comment noting that the auto-started daemon holds the
/// write lease "for its idle timeout — an hour" and would otherwise break the
/// re-index that follows. That workaround IS the bug report.
#[test]
fn instance_merge_discloses_that_it_cannot_honour_a_granted_bypass() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("scratch.lbug");
    {
        let _store = nestweaver_store::GraphStore::open_or_create(&db).unwrap();
    }

    let output = nestweaver_cmd()
        .args(["instance", "merge", "--from", "a", "--to", "b", "--db"])
        .arg(&db)
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr).to_string();

    assert!(
        stderr.contains("cannot be honoured"),
        "a bypass that is granted and then silently not honoured is the defect: \
         {stderr}"
    );
    assert!(
        stderr.contains("write lease"),
        "and the disclosure must name the COST, not just the fact — the lease \
         is what blocks the follow-up index: {stderr}"
    );
    assert!(
        stderr.contains(&format!("nestweaver daemon --db {} stop", db.display())),
        "and it must carry the command that releases it, substituted for THIS \
         database: {stderr}"
    );
}

/// The counterweight, and it is what keeps the disclosure from becoming noise:
/// with no bypass granted there is nothing to disclose. Bare
/// `NESTWEAVER_NO_DAEMON=1` without the opt-in is the SAME case — the bypass
/// was requested and REFUSED, so the daemon route is correct and expected — and
/// that is the half the item had backwards.
#[test]
fn instance_merge_says_nothing_when_no_bypass_was_granted() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("scratch.lbug");
    {
        let _store = nestweaver_store::GraphStore::open_or_create(&db).unwrap();
    }
    let state = tempfile::tempdir().unwrap();
    let runtime = tempfile::tempdir().unwrap();
    let sock = tempfile::tempdir().unwrap();

    let output = StdCommand::new(env!("CARGO_BIN_EXE_nestweaver"))
        .args(["instance", "merge", "--from", "a", "--to", "b", "--db"])
        .arg(&db)
        // Requested but NOT granted: policy says route through the daemon, and
        // no warning is owed for behaviour that is correct.
        .env("NESTWEAVER_NO_DAEMON", "1")
        .env_remove("NESTWEAVER_ALLOW_NO_DAEMON")
        .env("XDG_STATE_HOME", state.path())
        .env("XDG_RUNTIME_DIR", runtime.path())
        .env("NESTWEAVER_SOCK_FALLBACK_DIR", sock.path())
        .env("NESTWEAVER_DAEMON_BOOT_TIMEOUT_SECS", "30")
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr).to_string();
    assert!(
        !stderr.contains("cannot be honoured"),
        "no bypass was granted, so nothing was dishonoured: {stderr}"
    );

    // Clean up whatever this test started, in its own runtime tree.
    let _ = StdCommand::new(env!("CARGO_BIN_EXE_nestweaver"))
        .args(["daemon", "--db"])
        .arg(&db)
        .arg("stop")
        .env_remove("NESTWEAVER_NO_DAEMON")
        .env("XDG_STATE_HOME", state.path())
        .env("XDG_RUNTIME_DIR", runtime.path())
        .env("NESTWEAVER_SOCK_FALLBACK_DIR", sock.path())
        .output();
}

/// nw-359 leg (1) / nw-396 leg (1). The explicit `daemon start` handler
/// (`src/main.rs`'s `DaemonAction::Start` arm) built and spawned its child
/// directly and never consulted the `db_wal_unreadable` guard client
/// autostart already uses — so `daemon start --db <corrupt-wal>` printed
/// `Child PID: ...` and spawned a daemon against the exact state the
/// corruption runbook's own step 0 says to stop everything against, then
/// failed with a spawn-shaped message that named nothing about the database.
/// Fixing leg (1) — refusing BEFORE any child exists — also closes nw-396 leg
/// (1) for this route: with no child ever spawned, there is no
/// "did not become healthy" message to improve, because it never happens.
#[test]
fn daemon_start_refuses_an_unreadable_wal_before_spawning_a_child() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("scratch.lbug");
    {
        let _store = nestweaver_store::GraphStore::open_or_create(&db).unwrap();
    }
    std::fs::write(dir.path().join("scratch.lbug.wal"), vec![0xABu8; 4096]).unwrap();
    let _ = std::fs::remove_file(dir.path().join("scratch.lbug.shadow"));

    let state = tempfile::tempdir().unwrap();
    let runtime = tempfile::tempdir().unwrap();
    let sock = tempfile::tempdir().unwrap();

    let output = StdCommand::new(env!("CARGO_BIN_EXE_nestweaver"))
        .args(["daemon", "--db"])
        .arg(&db)
        .arg("start")
        // A direct daemon-lifecycle subcommand, not a query/write route
        // NESTWEAVER_NO_DAEMON could redirect — pinned anyway so the
        // suite-wide routing lint (`every_cli_invocation_pins_its_daemon_routing`)
        // can see that explicitly, same as every other --db invocation.
        .env_remove("NESTWEAVER_NO_DAEMON")
        .env("XDG_STATE_HOME", state.path())
        .env("XDG_RUNTIME_DIR", runtime.path())
        .env("NESTWEAVER_SOCK_FALLBACK_DIR", sock.path())
        .env("NESTWEAVER_DAEMON_BOOT_TIMEOUT_SECS", "10")
        .output()
        .unwrap();
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );

    assert_ne!(output.status.code(), Some(0), "{combined}");
    assert!(
        !combined.contains("Child PID"),
        "the ORIGINAL bug: a daemon child was spawned before the refusal ran: \
         {combined}"
    );
    assert!(
        !combined.contains("did not become healthy")
            && !combined.contains("exited before becoming healthy"),
        "must refuse before spawning, not report a spawn that was never \
         allowed to happen: {combined}"
    );
    assert!(
        combined.contains("db_wal_corrupt"),
        "must carry the corrupt-WAL classification so the CLI renders the \
         runbook rather than a transport/spawn error: {combined}"
    );

    // Nothing must be left running or registered — a refusal before spawn
    // means there is nothing to clean up.
    let status = StdCommand::new(env!("CARGO_BIN_EXE_nestweaver"))
        .args(["daemon", "--db"])
        .arg(&db)
        .arg("status")
        .env_remove("NESTWEAVER_NO_DAEMON")
        .env("XDG_STATE_HOME", state.path())
        .env("XDG_RUNTIME_DIR", runtime.path())
        .env("NESTWEAVER_SOCK_FALLBACK_DIR", sock.path())
        .output()
        .unwrap();
    let status_combined = format!(
        "{}{}",
        String::from_utf8_lossy(&status.stdout),
        String::from_utf8_lossy(&status.stderr)
    );
    assert!(
        status_combined.contains("Daemon is not running."),
        "no daemon may have been left running: {status_combined}"
    );
}

/// nw-396 leg (2). Four states that used to be byte-identical at the CLI —
/// `daemon status` never opened or stat'd `--db` at all, so a typo'd path was
/// indistinguishable from a healthy, merely-stopped database.
#[test]
fn daemon_status_distinguishes_an_unusable_db_from_a_stopped_daemon() {
    let state = tempfile::tempdir().unwrap();
    let runtime = tempfile::tempdir().unwrap();
    let sock = tempfile::tempdir().unwrap();
    let run_status = |db: &std::path::Path| -> (bool, String) {
        let output = StdCommand::new(env!("CARGO_BIN_EXE_nestweaver"))
            .args(["daemon", "--db"])
            .arg(db)
            .arg("status")
            .env_remove("NESTWEAVER_NO_DAEMON")
            .env("XDG_STATE_HOME", state.path())
            .env("XDG_RUNTIME_DIR", runtime.path())
            .env("NESTWEAVER_SOCK_FALLBACK_DIR", sock.path())
            .output()
            .unwrap();
        (
            output.status.success(),
            format!(
                "{}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            ),
        )
    };

    // Corrupt WAL: actionable, must fail, must name the remedy.
    let dir = tempfile::tempdir().unwrap();
    let corrupt = dir.path().join("corrupt.lbug");
    {
        let _store = nestweaver_store::GraphStore::open_or_create(&corrupt).unwrap();
    }
    std::fs::write(dir.path().join("corrupt.lbug.wal"), vec![0xABu8; 4096]).unwrap();
    let _ = std::fs::remove_file(dir.path().join("corrupt.lbug.shadow"));
    let (ok, out) = run_status(&corrupt);
    assert!(!ok, "a corrupt WAL is an actionable defect: {out}");
    assert!(out.contains("unreadable write-ahead log"), "{out}");
    assert!(out.contains("nestweaver repair --db"), "{out}");

    // Directory: actionable, must fail, and (review follow-up, FIX 2) must
    // name a remedy like the other three actionable arms do.
    let as_dir = dir.path().join("a-directory.lbug");
    std::fs::create_dir_all(&as_dir).unwrap();
    let (ok, out) = run_status(&as_dir);
    assert!(!ok, "a directory is not a database: {out}");
    assert!(out.contains("is a directory"), "{out}");
    assert!(
        out.contains("nestweaver index --repo"),
        "the directory refusal must name a remedy, not just the problem: {out}"
    );

    // 0-byte file: actionable, must fail.
    let zero_byte = dir.path().join("zero.lbug");
    std::fs::write(&zero_byte, b"").unwrap();
    let (ok, out) = run_status(&zero_byte);
    assert!(!ok, "a 0-byte file has never been indexed: {out}");
    assert!(out.contains("0 bytes"), "{out}");

    // Nonexistent path: NOT an error — merely worth a note distinguishing it
    // from a healthy, stopped daemon at a real path.
    let missing = dir.path().join("does-not-exist.lbug");
    let (ok, out) = run_status(&missing);
    assert!(ok, "a fresh, never-indexed path is not a defect: {out}");
    assert!(out.contains("does not exist yet"), "{out}");

    // The counterweight: a genuinely healthy, merely-stopped database must
    // keep the plain, unembellished sentence with no defect note at all —
    // otherwise every state above could pass by making every `daemon status`
    // output "actionable", including a perfectly fine one.
    let healthy = dir.path().join("healthy.lbug");
    {
        let _store = nestweaver_store::GraphStore::open_or_create(&healthy).unwrap();
    }
    let (ok, out) = run_status(&healthy);
    assert!(ok, "{out}");
    assert!(out.contains("Daemon is not running."), "{out}");
    for marker in [
        "is a directory",
        "0 bytes",
        "unreadable write-ahead log",
        "does not exist yet",
    ] {
        assert!(
            !out.contains(marker),
            "a healthy, stopped database must not carry any defect note ({marker}): {out}"
        );
    }
}

/// nw-368. `nestweaver_store::reclaim_orphaned_tantivy_staging` existed but
/// nothing in the CLI ever called it: three separate recovery routes tried
/// against a live repro (a full `reindex-search`, `repair`, a daemon
/// start/stop cycle) all left an orphaned migration staging directory
/// behind. This test does not re-derive the store's own crash-reproduction
/// (that lives in `nestweaver-store`'s own suite); it proves the WIRING —
/// `repair` finds and reports a directory in the exact recognized shape
/// (the staging prefix, containing `meta.json`).
#[test]
fn repair_reclaims_an_orphaned_tantivy_migration_staging_directory() {
    let dir = tempfile::tempdir().unwrap();
    // The reclaim takes a recovery lock under `reindex_lock_root()`, which
    // honours `XDG_STATE_HOME` — isolate it from the operator's real
    // `~/.local/state/nestweaver` rather than leaving a lock file there.
    let state = tempfile::tempdir().unwrap();
    let db = dir.path().join("scratch.lbug");
    {
        let _store = nestweaver_store::GraphStore::open_or_create(&db).unwrap();
    }
    std::fs::create_dir_all(dir.path().join("scratch.lbug.tantivy")).unwrap();
    let staging = dir.path().join(format!(
        "{}orphan",
        nestweaver_store::TANTIVY_REINDEX_STAGING_PREFIX
    ));
    std::fs::create_dir_all(&staging).unwrap();
    std::fs::write(staging.join("meta.json"), b"{}").unwrap();

    // --dry-run must find it, report it, and not touch it.
    let dry = nestweaver_cmd()
        .args(["repair", "--db"])
        .arg(&db)
        .arg("--dry-run")
        .env("XDG_STATE_HOME", state.path())
        .output()
        .unwrap();
    let dry_out = format!(
        "{}{}",
        String::from_utf8_lossy(&dry.stdout),
        String::from_utf8_lossy(&dry.stderr)
    );
    assert!(
        staging.exists(),
        "--dry-run must never delete anything: {dry_out}"
    );
    assert!(dry_out.contains("would be reclaimed"), "{dry_out}");
    assert!(dry_out.contains("orphan"), "{dry_out}");

    // The real run reclaims it and says so.
    let output = nestweaver_cmd()
        .args(["repair", "--db"])
        .arg(&db)
        .env("XDG_STATE_HOME", state.path())
        .output()
        .unwrap();
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        !staging.exists(),
        "the orphaned staging directory must be removed: {combined}"
    );
    assert!(
        combined.contains("Reclaimed 1 orphaned Tantivy migration staging director"),
        "{combined}"
    );
}

/// The counterweight: a database with no staging directory at all must not
/// mention Tantivy staging reclaim anywhere in `repair`'s output — otherwise
/// the test above could pass on a build that always prints the sentence.
#[test]
fn repair_says_nothing_about_tantivy_staging_when_there_is_none() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("scratch.lbug");
    {
        let _store = nestweaver_store::GraphStore::open_or_create(&db).unwrap();
    }
    let output = nestweaver_cmd()
        .args(["repair", "--db"])
        .arg(&db)
        .output()
        .unwrap();
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        !combined.contains("Tantivy migration staging"),
        "{combined}"
    );
    assert!(!combined.contains("Reclaimed"), "{combined}");
}

/// Review follow-up (FIX 5). `--dry-run` used to filter only by name-prefix
/// and `is_dir()`, while the real reclaim additionally requires
/// `looks_like_tantivy_staging` (empty, or containing `meta.json`) — so a
/// directory that merely shares the staging prefix by coincidence (a
/// person's own directory, not a crash artifact) would show as "would be
/// reclaimed" in the preview and then survive a real run untouched. This
/// proves the preview now applies the same narrowing.
#[test]
fn repair_dry_run_does_not_overstate_a_prefix_coincidence_as_reclaimable() {
    let dir = tempfile::tempdir().unwrap();
    let state = tempfile::tempdir().unwrap();
    let db = dir.path().join("scratch.lbug");
    {
        let _store = nestweaver_store::GraphStore::open_or_create(&db).unwrap();
    }
    std::fs::create_dir_all(dir.path().join("scratch.lbug.tantivy")).unwrap();
    // Shares the exact staging prefix, but is neither empty nor carries a
    // `meta.json` marker — a coincidence, not migration residue.
    let coincidence = dir.path().join(format!(
        "{}not-a-migration",
        nestweaver_store::TANTIVY_REINDEX_STAGING_PREFIX
    ));
    std::fs::create_dir_all(&coincidence).unwrap();
    std::fs::write(coincidence.join("my_own_file.txt"), b"do not touch").unwrap();

    let dry = nestweaver_cmd()
        .args(["repair", "--db"])
        .arg(&db)
        .arg("--dry-run")
        .env("XDG_STATE_HOME", state.path())
        .output()
        .unwrap();
    let dry_out = format!(
        "{}{}",
        String::from_utf8_lossy(&dry.stdout),
        String::from_utf8_lossy(&dry.stderr)
    );
    assert!(
        !dry_out.contains("would be reclaimed"),
        "a prefix coincidence must not be previewed as reclaimable: {dry_out}"
    );

    // Confirm the real path agrees: it must ALSO refuse to touch it.
    let real = nestweaver_cmd()
        .args(["repair", "--db"])
        .arg(&db)
        .env("XDG_STATE_HOME", state.path())
        .output()
        .unwrap();
    let real_out = format!(
        "{}{}",
        String::from_utf8_lossy(&real.stdout),
        String::from_utf8_lossy(&real.stderr)
    );
    assert!(
        coincidence.exists(),
        "the real run must agree with the preview and leave it alone: {real_out}"
    );
    assert!(!real_out.contains("Reclaimed"), "{real_out}");
}

/// nw-401. `save_clusters` writes both the canonical `<db>.clusters.json` and
/// a resolution-keyed `<db>.clusters.<resolution>.json`, and nothing in the
/// tree pruned the keyed copies: one accumulates per distinct `--resolution`
/// a caller has ever used, forever. This proves `repair` reclaims every keyed
/// sidecar EXCEPT the one matching the canonical file's current resolution,
/// and never touches the canonical file itself.
#[test]
fn repair_reclaims_a_stale_resolution_keyed_cluster_sidecar_but_keeps_the_current_one() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("scratch.lbug");
    {
        let _store = nestweaver_store::GraphStore::open_or_create(&db).unwrap();
    }

    let stale = nestweaver_engine::ClusteringOutput {
        resolution: 0.5,
        modularity: 0.42,
        communities: vec![nestweaver_engine::CommunityInfo {
            id: 1,
            name: "stale".to_string(),
            cohesion: 0.9,
            member_count: 3,
            members: vec![],
            key_files: vec![],
        }],
    };
    nestweaver_engine::save_clusters(&db, &stale, 1).unwrap();

    let current = nestweaver_engine::ClusteringOutput {
        resolution: 5.0,
        modularity: 0.9,
        communities: vec![nestweaver_engine::CommunityInfo {
            id: 1,
            name: "current".to_string(),
            cohesion: 0.3,
            member_count: 9,
            members: vec![],
            key_files: vec![],
        }],
    };
    nestweaver_engine::save_clusters(&db, &current, 1).unwrap();

    let canonical_path = dir.path().join("scratch.lbug.clusters.json");
    let stale_path = nestweaver_engine::sidecar_path_for_resolution(&db, 0.5);
    let current_path = nestweaver_engine::sidecar_path_for_resolution(&db, 5.0);
    assert!(canonical_path.exists(), "precondition");
    assert!(stale_path.exists(), "precondition");
    assert!(current_path.exists(), "precondition");

    let output = nestweaver_cmd()
        .args(["repair", "--db"])
        .arg(&db)
        .output()
        .unwrap();
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );

    assert!(
        !stale_path.exists(),
        "the stale (0.5) keyed sidecar must be reclaimed: {combined}"
    );
    assert!(
        current_path.exists(),
        "the CURRENT (5.0) keyed sidecar must survive — it matches the \
         canonical file's resolution: {combined}"
    );
    assert!(
        canonical_path.exists(),
        "the canonical sidecar itself must never be touched: {combined}"
    );
    assert!(
        combined.contains("Reclaimed 1 orphaned resolution-keyed cluster sidecar"),
        "{combined}"
    );

    // The canonical (last-writer-wins) and pinned-current loads must both
    // still work after reclaim.
    let canonical = nestweaver_engine::load_clusters(&db).unwrap().unwrap();
    assert_eq!(canonical.communities[0].name, "current");
    let pinned = nestweaver_engine::load_clusters_for_resolution(&db, 5.0)
        .unwrap()
        .unwrap();
    assert_eq!(pinned.communities[0].name, "current");
}

/// The counterweight: a database with only ONE resolution ever computed must
/// not have `repair` remove anything — the keyed sidecar for the only
/// (therefore current) resolution must survive, and `repair` must say
/// nothing about cluster sidecar reclaim at all.
#[test]
fn repair_keeps_the_only_resolution_a_database_has_ever_computed() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("scratch.lbug");
    {
        let _store = nestweaver_store::GraphStore::open_or_create(&db).unwrap();
    }
    let only = nestweaver_engine::ClusteringOutput {
        resolution: 1.0,
        modularity: 0.5,
        communities: vec![],
    };
    nestweaver_engine::save_clusters(&db, &only, 1).unwrap();
    let only_path = nestweaver_engine::sidecar_path_for_resolution(&db, 1.0);
    assert!(only_path.exists(), "precondition");

    let output = nestweaver_cmd()
        .args(["repair", "--db"])
        .arg(&db)
        .output()
        .unwrap();
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        only_path.exists(),
        "the only resolution ever computed must survive: {combined}"
    );
    assert!(!combined.contains("cluster sidecar"), "{combined}");
}

/// nw-646. A clusters sidecar built at an OLDER graph generation than the
/// live graph is stale even when its `--resolution` matches — the old gate
/// checked resolution alone, so `clusters --json` served a cache whose
/// modularity did not match anything currently on disk. This pins the fix:
/// a matching generation is a genuine cache hit (the fabricated sidecar's
/// distinctive modularity comes back verbatim), and advancing the graph
/// generation without touching resolution forces a fresh compute.
#[test]
fn clusters_cache_is_gated_on_graph_generation_not_just_resolution() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("scratch.lbug");
    let generation_path = std::path::PathBuf::from(format!("{}.generation", db_path.display()));
    {
        let _store = nestweaver_store::GraphStore::open_or_create(&db_path).unwrap();
    }

    // Fabricate a sidecar with a distinctive modularity, tagged generation 5,
    // and pin the live graph's persisted generation to the SAME value.
    let fabricated = nestweaver_engine::ClusteringOutput {
        resolution: 1.0,
        modularity: 0.918273,
        communities: vec![],
    };
    nestweaver_engine::save_clusters(&db_path, &fabricated, 5).unwrap();
    std::fs::write(&generation_path, "5").unwrap();

    // Cache HIT: generation matches (5 == 5), resolution matches (1.0).
    let hit = nestweaver_cmd()
        .args(["clusters", "--json", "--resolution", "1.0", "--db"])
        .arg(&db_path)
        .output()
        .unwrap();
    let hit_out = format!(
        "{}{}",
        String::from_utf8_lossy(&hit.stdout),
        String::from_utf8_lossy(&hit.stderr)
    );
    assert!(
        hit_out.contains("Using cached clusters"),
        "matching generation must reuse the cache: {hit_out}"
    );
    assert!(
        hit_out.contains("0.918273"),
        "a genuine cache hit must return the SIDECAR's own modularity: {hit_out}"
    );
    // nw-646 follow-up: the stderr status line is human-only — a `--json`
    // caller (script, MCP client) needs the same cache identity IN the
    // payload, not just on stderr.
    let hit_payload: serde_json::Value = serde_json::from_slice(&hit.stdout).unwrap();
    assert_eq!(
        hit_payload["graph_generation"],
        serde_json::json!(5),
        "the JSON payload must name the generation the cache hit was served at: {hit_payload}"
    );
    assert_eq!(
        hit_payload["cached"],
        serde_json::json!(true),
        "a genuine cache hit must disclose `cached: true` in the JSON payload: {hit_payload}"
    );

    // A sidecar stamped for this graph by an older clustering implementation
    // still has valid IDs for readers, but cannot satisfy the compute cache.
    let sidecar = nestweaver_engine::sidecar_path(&db_path, ".clusters.json");
    let mut legacy: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&sidecar).unwrap()).unwrap();
    legacy.as_object_mut().unwrap().remove("algorithm_version");
    std::fs::write(&sidecar, serde_json::to_vec(&legacy).unwrap()).unwrap();
    let old_algorithm = nw662_json(&["clusters", "--json", "--resolution", "1.0"], &db_path);
    assert_eq!(old_algorithm["graph_generation"], serde_json::json!(5));
    assert_eq!(old_algorithm["cached"], serde_json::json!(false));

    // Advance the graph generation (simulating a reindex) WITHOUT touching
    // resolution or the sidecar file directly.
    std::fs::write(&generation_path, "6").unwrap();

    let miss = nestweaver_cmd()
        .args(["clusters", "--json", "--resolution", "1.0", "--db"])
        .arg(&db_path)
        .output()
        .unwrap();
    let miss_out = format!(
        "{}{}",
        String::from_utf8_lossy(&miss.stdout),
        String::from_utf8_lossy(&miss.stderr)
    );
    assert!(
        !miss_out.contains("Using cached clusters"),
        "a generation mismatch must NOT be reported as a cache hit: {miss_out}"
    );
    assert!(
        !miss_out.contains("0.918273"),
        "a stale generation must trigger a fresh compute, not replay the fabricated \
         sidecar's modularity: {miss_out}"
    );
    let miss_payload: serde_json::Value = serde_json::from_slice(&miss.stdout).unwrap();
    assert_eq!(
        miss_payload["graph_generation"],
        serde_json::json!(6),
        "a fresh compute's JSON payload must name the NEW generation it ran at: {miss_payload}"
    );
    assert_eq!(
        miss_payload["cached"],
        serde_json::json!(false),
        "a fresh compute must disclose `cached: false` in the JSON payload: {miss_payload}"
    );

    // The freshly-computed sidecar must now carry the NEW generation.
    let (_, saved_generation) = nestweaver_engine::load_clusters_with_generation(&db_path)
        .unwrap()
        .unwrap();
    assert_eq!(saved_generation, Some(6));
}

/// nw-662. A two-repo graph whose clusters sidecar was saved at
/// `sidecar_generation` while the database's `.generation` file says
/// `graph_generation`. The sidecar holds one community with the stored id 7.
fn nw662_cluster_sidecar_fixture(
    sidecar_generation: u64,
    graph_generation: u64,
) -> (tempfile::TempDir, std::path::PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("scratch.lbug");
    write_two_repo_cluster_fixture(&db_path);
    let stored = nestweaver_engine::ClusteringOutput {
        resolution: 1.0,
        modularity: 0.5,
        communities: vec![nestweaver_engine::CommunityInfo {
            id: 7,
            name: "stored-community".to_string(),
            cohesion: 0.9,
            member_count: 2,
            members: vec![],
            key_files: vec![],
        }],
    };
    nestweaver_engine::save_clusters(&db_path, &stored, sidecar_generation).unwrap();
    std::fs::write(
        nestweaver_engine::sidecar_path(&db_path, ".generation"),
        graph_generation.to_string(),
    )
    .unwrap();
    (dir, db_path)
}

fn nw662_json(args: &[&str], db_path: &std::path::Path) -> serde_json::Value {
    let output = nestweaver_cmd()
        .args(args)
        .arg("--db")
        .arg(db_path)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{args:?}: {}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap()
}

/// nw-662. `hubs --json` and `bridges --json` disclose a clusters sidecar
/// computed at another graph generation, and stay silent when it is current.
#[test]
fn hubs_and_bridges_json_disclose_a_stale_clusters_sidecar() {
    let (_stale_dir, stale_db) = nw662_cluster_sidecar_fixture(5, 6);
    let (_fresh_dir, fresh_db) = nw662_cluster_sidecar_fixture(6, 6);
    for command in ["hubs", "bridges"] {
        let stale = nw662_json(&[command, "--json"], &stale_db);
        assert_eq!(
            stale["clusters_stale"],
            serde_json::json!(true),
            "{command}: {stale}"
        );
        assert_eq!(
            stale["clusters_sidecar_generation"],
            serde_json::json!(5),
            "{command}: {stale}"
        );
        let fresh = nw662_json(&[command, "--json"], &fresh_db);
        assert!(fresh.get("clusters_stale").is_none(), "{command}: {fresh}");
        assert!(
            fresh.get("clusters_sidecar_generation").is_none(),
            "{command}: {fresh}"
        );
    }
}

/// nw-662. `cluster <id> --json` serves the STORED id from a stale sidecar and
/// says so; a current sidecar carries no `stale` key. A sidecar newer than the
/// graph is stale too.
#[test]
fn cluster_id_json_discloses_a_stale_sidecar_without_renumbering() {
    let (_stale_dir, stale_db) = nw662_cluster_sidecar_fixture(5, 6);
    let stale = nw662_json(&["cluster", "7", "--json"], &stale_db);
    assert_eq!(stale["id"], serde_json::json!(7), "{stale}");
    assert_eq!(stale["name"], serde_json::json!("stored-community"));
    assert_eq!(stale["stale"], serde_json::json!(true), "{stale}");
    assert_eq!(stale["sidecar_generation"], serde_json::json!(5), "{stale}");

    let (_newer_dir, newer_db) = nw662_cluster_sidecar_fixture(9, 6);
    let newer = nw662_json(&["cluster", "7", "--json"], &newer_db);
    assert_eq!(newer["stale"], serde_json::json!(true), "{newer}");
    assert_eq!(newer["sidecar_generation"], serde_json::json!(9), "{newer}");

    let (_fresh_dir, fresh_db) = nw662_cluster_sidecar_fixture(6, 6);
    let fresh = nw662_json(&["cluster", "7", "--json"], &fresh_db);
    assert_eq!(fresh["id"], serde_json::json!(7), "{fresh}");
    assert!(fresh.get("stale").is_none(), "{fresh}");
}

/// nw-662. With no readable generation file `cluster <id>` still serves the
/// sidecar and makes no staleness claim, with nothing on stderr.
#[test]
fn cluster_id_makes_no_staleness_claim_without_a_generation_file() {
    let (_dir, db_path) = nw662_cluster_sidecar_fixture(5, 6);
    std::fs::remove_file(nestweaver_engine::sidecar_path(&db_path, ".generation")).unwrap();
    let output = nestweaver_cmd()
        .args(["cluster", "7", "--json", "--db"])
        .arg(&db_path)
        .output()
        .unwrap();
    assert!(output.status.success());
    let payload: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(payload["id"], serde_json::json!(7), "{payload}");
    assert!(payload.get("stale").is_none(), "{payload}");
    assert!(
        !String::from_utf8_lossy(&output.stderr).contains("Note:"),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn write_two_repo_cluster_fixture(db_path: &std::path::Path) {
    use nestweaver_schema::{EdgeType, Repo, ResolvedEdge, Symbol, SymbolKind, Visibility};

    let store = nestweaver_store::GraphStore::open_or_create(db_path).unwrap();
    for repo_uid in ["repo-a", "repo-b"] {
        store
            .insert_repo(&Repo {
                uid: repo_uid.to_string(),
                url: format!("https://example.test/{repo_uid}"),
                indexed_sha: String::new(),
                staleness_commits_behind: 0,
                instance_id: "default".to_string(),
                name: None,
                root_path: None,
            })
            .unwrap();
    }
    let mk = |uid: &str, repo_uid: &str| Symbol {
        uid: uid.to_string(),
        name: uid.to_string(),
        kind: SymbolKind::Function,
        repo_uid: repo_uid.to_string(),
        file_path: "src/lib.rs".to_string(),
        start_line: 1,
        end_line: 1,
        signature: format!("fn {uid}()"),
        summary: None,
        content_hash: format!("h_{uid}"),
        embedding: None,
        pagerank_score: None,
        is_entry_point: false,
        entry_point_kind: None,
        visibility: Visibility::Inferred,
        type_info: None,
        framework_hint: None,
        canonical_id: None,
    };
    for (uid, repo) in [
        ("a0", "repo-a"),
        ("a1", "repo-a"),
        ("b0", "repo-b"),
        ("b1", "repo-b"),
    ] {
        store.insert_symbol(&mk(uid, repo)).unwrap();
    }
    for (src, dst) in [("a0", "a1"), ("a1", "a0"), ("b0", "b1"), ("b1", "b0")] {
        store
            .insert_edge(&ResolvedEdge {
                source_uid: src.to_string(),
                target_uid: dst.to_string(),
                edge_type: EdgeType::Calls,
                confidence: 1.0,
                link_type: None,
                evidence: vec![],
            })
            .unwrap();
    }
}

/// nw-479. `clusters --repo <repo>` must return ONLY that repo's members —
/// never a symbol from a repo outside the scope.
#[test]
fn clusters_cli_repo_scope_returns_only_the_scoped_repos_members() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("scratch.lbug");
    write_two_repo_cluster_fixture(&db_path);

    let output = nestweaver_cmd()
        .args([
            "clusters",
            "--repo",
            "repo-a",
            "--resolution",
            "1.0",
            "--json",
            "--db",
        ])
        .arg(&db_path)
        .output()
        .unwrap();
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(output.status.success(), "{combined}");
    let payload: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(
        payload["scope"]["id_space"],
        serde_json::json!("repo_scoped")
    );
    let clusters = payload["clusters"].as_array().expect("clusters array");
    assert!(!clusters.is_empty(), "{combined}");
    for cluster in clusters {
        for member in cluster["members"].as_array().unwrap() {
            let uid = member["uid"].as_str().unwrap();
            assert!(
                uid.starts_with('a'),
                "a repo-a scoped call must never return a repo-b symbol: {uid}"
            );
        }
    }
}

/// nw-479. An unknown `--repo` selector is an ERROR (exit 2, named), never a
/// silent empty scope — matching `hubs --repo`/`bridges --repo`.
#[test]
fn clusters_cli_rejects_an_unknown_repo() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("scratch.lbug");
    write_two_repo_cluster_fixture(&db_path);

    let output = nestweaver_cmd()
        .args(["clusters", "--repo", "no-such-repo", "--json", "--db"])
        .arg(&db_path)
        .output()
        .unwrap();
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(output.status.code(), Some(2), "{combined}");
    assert!(combined.contains("no-such-repo"), "{combined}");
}

/// COUNTERWEIGHT: omitting `--repo` must leave unscoped `clusters` output
/// unchanged — no `scope` key, and the command still succeeds.
#[test]
fn clusters_cli_without_repo_is_unscoped_and_unchanged() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("scratch.lbug");
    write_two_repo_cluster_fixture(&db_path);

    let output = nestweaver_cmd()
        .args(["clusters", "--resolution", "1.0", "--json", "--db"])
        .arg(&db_path)
        .output()
        .unwrap();
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(output.status.success(), "{combined}");
    let payload: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert!(
        payload.get("scope").is_none(),
        "an unscoped call must not carry a scope object: {combined}"
    );
}

/// nw-360, the residual of nw-312. `d565547f` closed the spelling half — a
/// bogus `--format` or `--scope` now exits 64 at parse time — and deliberately
/// preserved this case as a semantic refusal. The later nw-360 owner decision
/// supersedes that exit-1 policy: argv-only incompatible pairs also exit 64.
///
/// What is wrong is the SHAPE. Two individually valid enums whose COMBINATION
/// is unsupported reached the user as a raw RPC error naming neither value:
/// `PossibleValuesParser` is per-argument and cannot see the other one, the
/// daemon's own good sentence arrived as a `tonic::Status` wrapped in
/// `.context("export_graph RPC failed")`, and `into_diagnostic` had no arm for
/// it — so it fell to `CliDiagnostic::General` and printed the transport's
/// words instead of the condition's. Measured 2026-09-04: this held for
/// `msgpack` (a named diagnostic already, but at exit 1) while `cypher` and
/// `mermaid` still fell through to the raw RPC error — the same refusal, two
/// different shapes depending on which code-only format asked. All three now
/// get the same named diagnostic and argv-only exit 64.
#[test]
fn an_unsupported_format_scope_pair_is_named_not_relayed() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("scratch.lbug");
    {
        let _store = nestweaver_store::GraphStore::open_or_create(&db).unwrap();
    }

    // All three code-only formats must be named identically -- `msgpack` was
    // already fixed; `cypher` and `mermaid` are the divergence this test now
    // closes.
    for format in ["msgpack", "cypher", "mermaid"] {
        let output = nestweaver_cmd()
            .args(["export", "--format", format, "--scope", "vault", "--db"])
            .arg(&db)
            .output()
            .unwrap();
        let combined = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );

        assert!(
            !combined.contains("RPC failed") && !combined.contains("invalid argument"),
            "the transport's words are not this condition's words ({format}): {combined}"
        );
        assert!(
            combined.contains("export_scope_unsupported"),
            "an unsupported COMBINATION must be a named condition ({format}): {combined}"
        );
        assert!(
            combined.contains("graphml"),
            "and the remedy must name a format that DOES satisfy --scope vault, or \
             it is a refusal with no next step ({format}): {combined}"
        );
        assert_eq!(
            output.status.code(),
            Some(64),
            "argv-only incompatible combination is a usage error, per nw-360 \
             ({format}): {combined}"
        );
    }
}

/// The parity half, and the reason the check is a client-side PRE-FLIGHT rather
/// than two validations: the direct route and the daemon route must refuse the
/// same pair with the same words. They already disagreed once on this exact
/// argument — the daemon rejected a vault scope while the direct path emitted a
/// code-only file and reported success.
#[test]
fn both_export_routes_refuse_the_pair_identically() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("scratch.lbug");
    {
        let _store = nestweaver_store::GraphStore::open_or_create(&db).unwrap();
    }
    let state = tempfile::tempdir().unwrap();
    let runtime = tempfile::tempdir().unwrap();
    let sock = tempfile::tempdir().unwrap();

    let bypassed = nestweaver_cmd()
        .args(["export", "--format", "msgpack", "--scope", "vault", "--db"])
        .arg(&db)
        .output()
        .unwrap();

    // The DEFAULT route. The pre-flight sits above the route split, so this
    // must not even reach the daemon — and therefore must not autostart one.
    let routed = StdCommand::new(env!("CARGO_BIN_EXE_nestweaver"))
        .args(["export", "--format", "msgpack", "--scope", "vault", "--db"])
        .arg(&db)
        // This route is built raw rather than through `nestweaver_cmd`, so it
        // does not inherit the helper's width pin. Both sides must render at the
        // same width or this compares GEOMETRY, not words -- which is what it
        // was accidentally doing before, passing only because both routes
        // happened to wrap at the same ambient terminal width.
        .env("NESTWEAVER_DIAGNOSTIC_WIDTH", "1000")
        .env_remove("NESTWEAVER_NO_DAEMON")
        .env("XDG_STATE_HOME", state.path())
        .env("XDG_RUNTIME_DIR", runtime.path())
        .env("NESTWEAVER_SOCK_FALLBACK_DIR", sock.path())
        .env("NESTWEAVER_DAEMON_BOOT_TIMEOUT_SECS", "10")
        .output()
        .unwrap();

    assert_eq!(
        String::from_utf8_lossy(&bypassed.stderr),
        String::from_utf8_lossy(&routed.stderr),
        "one condition, one sentence, whichever route the caller happened to take"
    );
    assert_eq!(bypassed.status.code(), routed.status.code());
    assert_eq!(
        std::fs::read_dir(runtime.path().join("nestweaver"))
            .map(|entries| entries.count())
            .unwrap_or(0),
        0,
        "an argument-only refusal must not start a daemon to deliver itself"
    );
}

/// The counterweight: the pair that IS supported must still work, or the
/// pre-flight could satisfy the tests above by refusing every export.
#[test]
fn a_supported_format_scope_pair_still_exports() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("scratch.lbug");
    {
        let _store = nestweaver_store::GraphStore::open_or_create(&db).unwrap();
    }
    nestweaver_cmd()
        .args(["export", "--format", "graphml", "--scope", "vault", "--db"])
        .arg(&db)
        .assert()
        .success();
    nestweaver_cmd()
        .args(["export", "--format", "msgpack", "--scope", "code", "--db"])
        .arg(&db)
        .assert()
        .success();
}

// ── `server init-tls` is key rotation, not initialization ─────────────────

#[test]
fn init_tls_client_help_describes_optional_certificate() {
    nestweaver_cmd()
        .args(["server", "init-tls", "--help"])
        .assert()
        .success()
        .stdout(predicates::str::contains("does not enable mutual TLS"));
}

/// The six files `server init-tls` owns, mirroring
/// `nestweaver_engine::tls::MANAGED_FILES`.
const TLS_MANAGED: [&str; 6] = [
    "ca.pem",
    "ca-key.pem",
    "server.pem",
    "server-key.pem",
    "client.pem",
    "client-key.pem",
];

fn tls_snapshot(dir: &std::path::Path) -> Vec<(&'static str, Vec<u8>)> {
    TLS_MANAGED
        .iter()
        .filter_map(|name| std::fs::read(dir.join(name)).ok().map(|b| (*name, b)))
        .collect()
}

/// The reported defect, end to end, through the real binary.
///
/// Steps 1-4 of the filed reproduction: generate a bundle with a client cert,
/// confirm the client verifies, re-run WITHOUT any destructive option, and
/// look at what the directory holds. Measured on 8.0.0 that second run exited
/// 0, replaced `ca.pem` and the CA private key, left `client.pem` byte
/// identical, and produced a directory whose client certificate failed with
/// `unable to get local issuer certificate`.
///
/// The refusal's remedy is then EXECUTED verbatim, because a message naming a
/// flag is worth nothing until the string it prints has been run.
#[test]
fn init_tls_refuses_to_destroy_an_existing_ca_and_its_force_remedy_runs() {
    let dir = tempfile::tempdir().unwrap();
    let tls = dir.path().join("tls");

    nestweaver_cmd()
        .args([
            "server",
            "init-tls",
            "--output-dir",
            tls.to_str().unwrap(),
            "--san",
            "localhost",
            "--client",
        ])
        .assert()
        .success()
        .stdout(predicates::str::contains("mutual TLS is not enforced"));
    let before = tls_snapshot(&tls);
    assert_eq!(before.len(), 6, "the first run writes the whole bundle");

    // Step 3: the exact invocation that destroyed the CA on 8.0.0.
    let refused = nestweaver_cmd()
        .args([
            "server",
            "init-tls",
            "--output-dir",
            tls.to_str().unwrap(),
            "--san",
            "localhost",
        ])
        .output()
        .unwrap();
    assert_eq!(
        refused.status.code(),
        Some(64),
        "a destructive replacement without --force must exit EXIT_USAGE"
    );
    assert!(
        refused.stdout.is_empty(),
        "a refusal must not print a success report: {}",
        String::from_utf8_lossy(&refused.stdout)
    );
    let stderr = String::from_utf8_lossy(&refused.stderr).to_string();
    assert!(
        stderr.contains("refusing to replace the TLS bundle already in"),
        "{stderr}"
    );
    assert!(
        stderr.contains("would also retire client.pem and client-key.pem"),
        "the refusal must disclose what a replacement costs: {stderr}"
    );
    assert_eq!(
        tls_snapshot(&tls),
        before,
        "a refused run must not touch one byte, least of all the CA private key"
    );

    // The remedy, taken from the message and run as printed.
    let remedy = stderr
        .lines()
        .map(str::trim)
        .find(|line| line.starts_with("nestweaver server init-tls"))
        .unwrap_or_else(|| panic!("refusal must print a runnable command: {stderr}"))
        .to_string();
    assert_eq!(
        remedy,
        format!(
            "nestweaver server init-tls --output-dir {} --san localhost --force",
            tls.display()
        ),
        "the remedy must be the caller's own invocation plus --force"
    );
    let argv: Vec<&str> = remedy.split_whitespace().skip(1).collect();
    let forced = nestweaver_cmd().args(&argv).output().unwrap();
    assert_eq!(
        forced.status.code(),
        Some(0),
        "the printed remedy must work: {}",
        String::from_utf8_lossy(&forced.stderr)
    );

    // It did what the refusal said it would do, and nothing else.
    let after = tls_snapshot(&tls);
    assert_eq!(
        after.iter().map(|(n, _)| *n).collect::<Vec<_>>(),
        ["ca.pem", "ca-key.pem", "server.pem", "server-key.pem"],
        "the client certificate the destroyed CA signed must not survive it"
    );
    for (name, bytes) in &after {
        let old = before.iter().find(|(n, _)| n == name).unwrap();
        assert_ne!(&old.1, bytes, "{name} should have been replaced");
    }
    // And the destroyed CA is recoverable rather than gone.
    let backup = tls.join(".nestweaver-tls.backup");
    assert_eq!(tls_snapshot(&backup), before);
}

/// A PARTIAL directory is an existing bundle. `ca.pem` alone was the only
/// thing checked on 8.0.0, so a directory missing exactly that file was
/// overwritten with no warning printed at all.
#[test]
fn init_tls_refuses_on_partial_directories_in_both_directions() {
    for missing in [
        vec!["ca.pem", "ca-key.pem"],
        vec!["client.pem", "client-key.pem"],
    ] {
        let dir = tempfile::tempdir().unwrap();
        let tls = dir.path().join("tls");
        nestweaver_cmd()
            .args([
                "server",
                "init-tls",
                "--output-dir",
                tls.to_str().unwrap(),
                "--client",
            ])
            .assert()
            .success();
        for name in &missing {
            std::fs::remove_file(tls.join(name)).unwrap();
        }
        let before = tls_snapshot(&tls);

        let out = nestweaver_cmd()
            .args(["server", "init-tls", "--output-dir", tls.to_str().unwrap()])
            .output()
            .unwrap();
        assert_eq!(
            out.status.code(),
            Some(64),
            "a directory missing {missing:?} is still a bundle"
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        for (name, _) in &before {
            assert!(
                stderr.contains(name),
                "the refusal must enumerate {name}: {stderr}"
            );
        }
        assert_eq!(tls_snapshot(&tls), before);
    }
}

/// An install interrupted part way through is rolled back by the next run,
/// which says so — the directory never keeps a mix of two bundles.
///
/// The interrupt is DETERMINISTIC: the on-disk state a kill leaves is planted
/// directly, using the same dot-file names `install` writes. Killing a real
/// process instead would put the fatal signal inside a window microseconds
/// wide and pass on unfixed code most of the time, which is not a test.
/// `nestweaver_engine::tls`'s own suite walks every reachable interrupt point;
/// this asserts the CLI surfaces the recovery rather than performing it in
/// silence.
#[test]
fn init_tls_rolls_back_a_half_replaced_directory_and_says_so() {
    let dir = tempfile::tempdir().unwrap();
    let tls = dir.path().join("tls");
    nestweaver_cmd()
        .args([
            "server",
            "init-tls",
            "--output-dir",
            tls.to_str().unwrap(),
            "--client",
        ])
        .assert()
        .success();
    let original = tls_snapshot(&tls);
    assert_eq!(original.len(), 6);

    // The state a crash between "old bundle moved aside" and "new bundle in
    // place" leaves: three files retired, two of them already replaced by a
    // different run's bundle.
    let retired = tls.join(".nestweaver-tls.retired");
    std::fs::create_dir(&retired).unwrap();
    let interloper = dir.path().join("other");
    nestweaver_cmd()
        .args([
            "server",
            "init-tls",
            "--output-dir",
            interloper.to_str().unwrap(),
            "--client",
        ])
        .assert()
        .success();
    for name in TLS_MANAGED {
        std::fs::rename(tls.join(name), retired.join(name)).unwrap();
    }
    for name in ["ca.pem", "ca-key.pem"] {
        std::fs::copy(interloper.join(name), tls.join(name)).unwrap();
    }
    std::fs::write(
        tls.join(".nestweaver-tls.journal"),
        serde_json::json!({ "retiring": TLS_MANAGED, "installing": TLS_MANAGED }).to_string(),
    )
    .unwrap();
    // As it stands the directory is a split bundle: a CA from one run beside
    // nothing it signed.
    assert_eq!(tls_snapshot(&tls).len(), 2);

    let out = nestweaver_cmd()
        .args(["server", "init-tls", "--output-dir", tls.to_str().unwrap()])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("rolled back an interrupted `server init-tls` install"),
        "a silent recovery is indistinguishable from nothing having gone wrong: {stderr}"
    );
    assert_eq!(
        out.status.code(),
        Some(64),
        "the restored bundle is an existing bundle, so the run still refuses"
    );
    assert_eq!(
        tls_snapshot(&tls),
        original,
        "the bundle that preceded the interrupted install must be restored whole"
    );
    for debris in [
        ".nestweaver-tls.journal",
        ".nestweaver-tls.retired",
        ".nestweaver-tls.staging",
    ] {
        assert!(!tls.join(debris).exists(), "{debris} left behind");
    }
}

/// Two simultaneous invocations must not interleave into a split bundle. On
/// 8.0.0 both exited 0 and the directory was left with a `ca.pem` and a
/// `ca-key.pem` from different processes — reproducible, but only sometimes,
/// which is why the lock is asserted directly rather than raced for.
#[cfg(unix)]
#[test]
fn init_tls_stands_down_while_another_install_holds_the_directory() {
    use std::os::unix::io::AsRawFd;

    let dir = tempfile::tempdir().unwrap();
    let tls = dir.path().join("tls");
    nestweaver_cmd()
        .args([
            "server",
            "init-tls",
            "--output-dir",
            tls.to_str().unwrap(),
            "--client",
        ])
        .assert()
        .success();
    let before = tls_snapshot(&tls);

    // Stand in for an install in progress by holding the lock it holds.
    let lock = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(tls.join(".nestweaver-tls.lock"))
        .expect("an installed bundle leaves the lock file behind");
    assert_eq!(
        unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) },
        0
    );

    let blocked = nestweaver_cmd()
        .args([
            "server",
            "init-tls",
            "--output-dir",
            tls.to_str().unwrap(),
            "--client",
            "--force",
        ])
        .output()
        .unwrap();
    assert_eq!(
        blocked.status.code(),
        Some(1),
        "a contended directory is a transient runtime condition, not a usage error"
    );
    let stderr = String::from_utf8_lossy(&blocked.stderr);
    assert!(
        stderr.contains("already installing into"),
        "the loser must say why it stood down: {stderr}"
    );
    assert_eq!(
        tls_snapshot(&tls),
        before,
        "a run that stood down must not have written anything"
    );

    // Releasing the lock lets the same command through.
    assert_eq!(unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_UN) }, 0);
    drop(lock);
    nestweaver_cmd()
        .args([
            "server",
            "init-tls",
            "--output-dir",
            tls.to_str().unwrap(),
            "--client",
            "--force",
        ])
        .assert()
        .success();

    // And under real contention the directory is still one coherent bundle.
    let children: Vec<_> = (0..6)
        .map(|_| {
            StdCommand::new(env!("CARGO_BIN_EXE_nestweaver"))
                .args([
                    "server",
                    "init-tls",
                    "--output-dir",
                    tls.to_str().unwrap(),
                    "--client",
                    "--force",
                    "--validity-days",
                    "3650",
                ])
                .env("NESTWEAVER_DIAGNOSTIC_WIDTH", "1000")
                .env("NESTWEAVER_NO_DAEMON", "1")
                .env("NESTWEAVER_ALLOW_NO_DAEMON", "1")
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::piped())
                .spawn()
                .unwrap()
        })
        .collect();
    let outputs: Vec<_> = children
        .into_iter()
        .map(|c| c.wait_with_output().unwrap())
        .collect();
    assert!(outputs.iter().any(|o| o.status.success()));
    for out in outputs.iter().filter(|o| !o.status.success()) {
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(stderr.contains("already installing into"), "{stderr}");
    }
    assert_eq!(
        tls_snapshot(&tls)
            .iter()
            .map(|(n, _)| *n)
            .collect::<Vec<_>>(),
        TLS_MANAGED
    );
    // `openssl verify` is what the filed reproduction used; run it when the
    // host has it so this asserts exactly what the bug report asserted.
    if StdCommand::new("openssl").arg("version").output().is_ok() {
        for leaf in ["server.pem", "client.pem"] {
            let verify = StdCommand::new("openssl")
                .args(["verify", "-CAfile"])
                .arg(tls.join("ca.pem"))
                .arg(tls.join(leaf))
                .output()
                .unwrap();
            assert!(
                verify.status.success(),
                "{leaf} does not verify under the installed ca.pem: {}",
                String::from_utf8_lossy(&verify.stderr)
            );
        }
    }
}

// ── `admin install-hook` must never destroy content it did not write ────────
//
// The defect, reproduced by hand before any of this was written: a temp
// directory holding `.claude/settings.local.json` with one `//` comment — JSONC,
// which Claude Code itself accepts in this very file — and a live API key.
// `nestweaver admin install-hook` exited 0, printed "Hook installed
// (idempotent) to .claude/settings.local.json", and left the file containing
// NOTHING but NestWeaver's hook. `MY_API_KEY` and the permission grants were
// gone.
//
// Mechanism: the handler read the file, folded ANY `serde_json` failure into
// `Value::Null`, merged its hook into that, and `fs::write`-truncated the
// result over the user's settings.
//
// These run the real binary with its CWD inside a temp directory, because the
// settings path is resolved RELATIVE TO THE CWD — that is exactly what makes
// the command dangerous, so it is what the tests must exercise.

/// The reproduction, verbatim.
#[test]
fn install_hook_does_not_eat_a_secret_out_of_a_commented_settings_file() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join(".claude")).unwrap();
    let settings = dir.path().join(".claude/settings.local.json");
    // Unknown keys ride along here rather than only in the well-formed-file
    // test below, because THIS is the fixture on which preservation actually
    // failed. On well-formed JSON the old merge already preserved everything.
    let original = "{\n  // project-local overrides\n  \
                    \"env\": { \"MY_API_KEY\": \"sk-live-do-not-lose-me\" },\n  \
                    \"permissions\": { \"allow\": [\"Bash(git status:*)\"] },\n  \
                    \"aKeyFromSomeFutureRelease\": { \"nested\": [1, 2] }\n}\n";
    std::fs::write(&settings, original).unwrap();

    let output = nestweaver_cmd()
        .current_dir(dir.path())
        .args(["admin", "install-hook"])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr).to_string();

    assert_eq!(
        std::fs::read_to_string(&settings).unwrap(),
        original,
        "the settings file must be byte-for-byte what it was: {stderr}"
    );
    assert!(
        !output.status.success(),
        "exiting 0 is how this went unnoticed — the user was told the hook was \
         installed while their key was being deleted: {stderr}"
    );
    // Honest about what it did and did not do, and about WHY comments are the
    // problem rather than pretending the file is corrupt.
    assert!(stderr.contains("contains JSON comments"), "{stderr}");
    assert!(stderr.contains("changed nothing"), "{stderr}");
    assert!(
        stderr.contains("nestweaver admin install-hook --dry-run"),
        "a refusal has to hand back something runnable: {stderr}"
    );
}

/// The remedy the refusal above prints, executed. A message naming a command
/// that cannot run on the file that triggered it is not a remedy.
///
/// The refusal is asserted here too, and deliberately: without it this test
/// passes on the unfixed binary, because both remedies happen to work on code
/// that never refuses. A remedy test whose precondition is not checked is a
/// test of nothing.
#[test]
fn the_refusals_remedy_runs_on_the_very_file_that_triggered_it() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join(".claude")).unwrap();
    let settings = dir.path().join(".claude/settings.local.json");
    let original = "{\n  // project-local overrides\n  \
                    \"env\": { \"MY_API_KEY\": \"sk-live-do-not-lose-me\" }\n}\n";
    std::fs::write(&settings, original).unwrap();

    // The precondition: it refuses, and the refusal names the remedy below.
    let refusal = nestweaver_cmd()
        .current_dir(dir.path())
        .args(["admin", "install-hook"])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&refusal.stderr).to_string();
    assert!(!refusal.status.success(), "{stderr}");
    assert!(
        stderr.contains("nestweaver admin install-hook --dry-run"),
        "{stderr}"
    );
    assert!(
        stderr.contains("remove the comments"),
        "the second remedy has to be named too: {stderr}"
    );

    // Remedy 1: `--dry-run` prints the entry to add by hand.
    let dry = nestweaver_cmd()
        .current_dir(dir.path())
        .args(["admin", "install-hook", "--dry-run"])
        .assert()
        .success();
    let printed = String::from_utf8_lossy(&dry.get_output().stdout).to_string();
    let delta: serde_json::Value = serde_json::from_str(&printed).unwrap();
    assert_eq!(delta["hooks"]["PreToolUse"][0]["matcher"], "Task|Agent");
    assert_eq!(
        std::fs::read_to_string(&settings).unwrap(),
        original,
        "the remedy must not write either"
    );

    // Remedy 2: remove the comments and run it again.
    std::fs::write(
        &settings,
        "{\n  \"env\": { \"MY_API_KEY\": \"sk-live-do-not-lose-me\" }\n}\n",
    )
    .unwrap();
    nestweaver_cmd()
        .current_dir(dir.path())
        .args(["admin", "install-hook"])
        .assert()
        .success();
    let after: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&settings).unwrap()).unwrap();
    assert_eq!(after["env"]["MY_API_KEY"], "sk-live-do-not-lose-me");
    assert_eq!(after["hooks"]["PreToolUse"][0]["matcher"], "Task|Agent");
}

/// Well-formed JSON that NestWeaver does not own survives — in both shapes it
/// comes in.
///
/// The first half (an object with keys from the future) is a FLOOR, not a
/// reproduction: on a well-formed object the old merge already preserved
/// everything, so that half passes on the unfixed binary. It is kept because
/// the merge is what a future change would break, and the reproduction test
/// above now carries an unknown key of its own so the property is covered by
/// something that can fail.
///
/// The second half is the well-formed case the old code DID destroy. Valid JSON
/// that is not an object — `[]`, `"text"`, `null` — parsed fine, and then
/// `compute_claude_hook_patch` replaced anything non-object with `{}` and wrote
/// the hook over it. Nothing here is unreadable; it is simply not this
/// command's to replace.
#[test]
fn install_hook_preserves_every_key_it_does_not_own() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join(".claude")).unwrap();
    let settings = dir.path().join(".claude/settings.local.json");
    let original = serde_json::json!({
        "env": { "MY_API_KEY": "sk-live-do-not-lose-me" },
        "permissions": { "allow": ["Bash(git status:*)"], "deny": ["Bash(rm:*)"] },
        "model": "opus",
        "hooks": { "PreToolUse": [ { "matcher": "Edit", "hooks": [] } ] },
        "aKeyFromSomeFutureRelease": { "nested": [1, 2, { "deep": true }] }
    });
    std::fs::write(&settings, serde_json::to_string_pretty(&original).unwrap()).unwrap();

    nestweaver_cmd()
        .current_dir(dir.path())
        .args(["admin", "install-hook"])
        .assert()
        .success();

    let after: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&settings).unwrap()).unwrap();
    for key in ["env", "permissions", "model", "aKeyFromSomeFutureRelease"] {
        assert_eq!(after[key], original[key], "`{key}` must survive in value");
    }
    let matchers: Vec<&str> = after["hooks"]["PreToolUse"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|entry| entry["matcher"].as_str())
        .collect();
    assert_eq!(
        matchers,
        vec!["Edit", "Task|Agent"],
        "the user's own matcher is not NestWeaver's to move or drop"
    );

    // Well-formed, not an object, and not NestWeaver's to replace.
    for content in ["[1, 2]", "\"just a string\"", "null"] {
        let other = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(other.path().join(".claude")).unwrap();
        let path = other.path().join(".claude/settings.local.json");
        std::fs::write(&path, content).unwrap();

        let output = nestweaver_cmd()
            .current_dir(other.path())
            .args(["admin", "install-hook"])
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr).to_string();

        assert!(!output.status.success(), "on {content}: {stderr}");
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            content,
            "valid JSON that is not an object was replaced wholesale: {stderr}"
        );
        assert!(
            stderr.contains("not an object"),
            "on {content}, say what it found: {stderr}"
        );
    }
}

#[test]
fn install_hook_run_twice_neither_duplicates_the_hook_nor_touches_the_file() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join(".claude")).unwrap();
    let settings = dir.path().join(".claude/settings.local.json");
    std::fs::write(&settings, "{\"env\": {\"MY_API_KEY\": \"sk-live\"}}").unwrap();

    nestweaver_cmd()
        .current_dir(dir.path())
        .args(["admin", "install-hook"])
        .assert()
        .success()
        .stderr(contains("Hook installed"));
    let after_first = std::fs::read_to_string(&settings).unwrap();

    nestweaver_cmd()
        .current_dir(dir.path())
        .args(["admin", "install-hook"])
        .assert()
        .success()
        .stderr(contains("already present").and(contains("nothing written")));

    assert_eq!(
        std::fs::read_to_string(&settings).unwrap(),
        after_first,
        "a second run has nothing to add, so it must not rewrite the file at all"
    );
    let after: serde_json::Value = serde_json::from_str(&after_first).unwrap();
    assert_eq!(after["hooks"]["PreToolUse"].as_array().unwrap().len(), 1);
    assert_eq!(after["env"]["MY_API_KEY"], "sk-live");
}

/// An interrupted write must leave the original intact.
///
/// A hard link is a second name for the SAME inode. `fs::write` opens that
/// inode and TRUNCATES it before writing a byte, so the user's settings are
/// destroyed first and a crash in between leaves an empty file. A temp file
/// plus rename never touches the old inode — which is why the witness still
/// holds the original bytes at every instant of the write, and why a crash is
/// survivable.
#[test]
fn install_hook_replaces_the_settings_file_instead_of_truncating_it_in_place() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join(".claude")).unwrap();
    let settings = dir.path().join(".claude/settings.local.json");
    let witness = dir.path().join("witness.json");
    let original = "{\"env\": {\"MY_API_KEY\": \"sk-live-do-not-lose-me\"}}";
    std::fs::write(&settings, original).unwrap();
    std::fs::hard_link(&settings, &witness).unwrap();

    nestweaver_cmd()
        .current_dir(dir.path())
        .args(["admin", "install-hook"])
        .assert()
        .success();

    assert_eq!(
        std::fs::read_to_string(&witness).unwrap(),
        original,
        "the original inode was truncated in place — a crash mid-write would \
         have left the user with nothing"
    );
    let after: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&settings).unwrap()).unwrap();
    assert_eq!(after["env"]["MY_API_KEY"], "sk-live-do-not-lose-me");
    assert_eq!(after["hooks"]["PreToolUse"][0]["matcher"], "Task|Agent");

    let leftovers: Vec<_> = std::fs::read_dir(dir.path().join(".claude"))
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    assert_eq!(
        leftovers.len(),
        1,
        "a failed or completed atomic write leaves no temp file: {leftovers:?}"
    );
}

/// THE DOTFILES CASE, end to end through the real binary.
///
/// `.claude/settings.local.json` is a symbolic link into a dotfiles repository
/// outside the project. `abbde5d8` refused it; that refusal was correct for
/// `server init-tls`, which was writing a CA private key through a link and
/// landing it outside `--output-dir`, and wrong for a user config the user
/// deliberately linked. The hook goes into the file the link names, every other
/// setting in it survives, and the link is still a link afterwards — a rename
/// over the LINK would have replaced it with a regular file, which breaks the
/// dotfiles checkout just as silently as the truncation this command started
/// with.
#[cfg(unix)]
#[test]
fn install_hook_follows_a_symlinked_settings_file_into_a_dotfiles_repo() {
    let dir = tempfile::tempdir().unwrap();
    let project = dir.path().join("project");
    let dotfiles = dir.path().join("dotfiles");
    std::fs::create_dir_all(project.join(".claude")).unwrap();
    std::fs::create_dir_all(&dotfiles).unwrap();
    let target = dotfiles.join("settings.local.json");
    std::fs::write(
        &target,
        "{ \"env\": { \"SHARED_KEY\": \"sk-live-shared\" } }\n",
    )
    .unwrap();
    let link = project.join(".claude/settings.local.json");
    std::os::unix::fs::symlink(&target, &link).unwrap();

    let output = nestweaver_cmd()
        .current_dir(&project)
        .args(["admin", "install-hook"])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr).to_string();

    assert!(output.status.success(), "{stderr}");
    let after: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&target).unwrap()).unwrap();
    assert_eq!(
        after["env"]["SHARED_KEY"], "sk-live-shared",
        "the user's key must survive the merge: {after}"
    );
    assert_eq!(
        after["hooks"]["PreToolUse"][0]["matcher"], "Task|Agent",
        "the hook must land in the file the link names: {after}"
    );
    assert!(
        std::fs::symlink_metadata(&link)
            .unwrap()
            .file_type()
            .is_symlink(),
        "the link itself is content NestWeaver did not write: {stderr}"
    );
    assert_eq!(std::fs::read_link(&link).unwrap(), target);
    // No temp file may be left beside the link: the replacement is staged in
    // the RESOLVED target's directory, so the rename cannot cross a filesystem.
    let beside: Vec<_> = std::fs::read_dir(project.join(".claude"))
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    assert_eq!(beside.len(), 1, "{beside:?}");

    // Second run is idempotent and still does not disturb the link.
    nestweaver_cmd()
        .current_dir(&project)
        .args(["admin", "install-hook"])
        .assert()
        .success();
    assert!(
        std::fs::symlink_metadata(&link)
            .unwrap()
            .file_type()
            .is_symlink()
    );
}

/// A DANGLING link is still refused: there is nothing to merge into, and
/// creating the target would write settings to a path the command was never
/// pointed at. The remedy it prints is executed here.
#[cfg(unix)]
#[test]
fn install_hook_refuses_a_dangling_symlinked_settings_file() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join(".claude")).unwrap();
    let missing = dir.path().join("elsewhere/gone.json");
    let link = dir.path().join(".claude/settings.local.json");
    std::os::unix::fs::symlink(&missing, &link).unwrap();

    let output = nestweaver_cmd()
        .current_dir(dir.path())
        .args(["admin", "install-hook"])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr).to_string();

    assert!(!output.status.success(), "{stderr}");
    assert!(stderr.contains("gone.json"), "name it: {stderr}");
    // The CLI classifier rewrites any message containing "path" and "does not
    // exist" into `repo_not_found` — which retitled the first draft of this
    // refusal "Repository path does not exist" and dropped the sentence naming
    // the link. Pin the two clauses that survive only if it does not fire.
    assert!(stderr.contains("symbolic link"), "misclassified: {stderr}");
    assert!(
        stderr.contains("changed nothing"),
        "misclassified: {stderr}"
    );
    assert!(
        !missing.exists(),
        "nothing may be created out there: {stderr}"
    );

    // The remedy it prints, executed verbatim against the same tree.
    std::fs::create_dir_all(missing.parent().unwrap()).unwrap();
    std::fs::write(&missing, "{}\n").unwrap();
    nestweaver_cmd()
        .current_dir(dir.path())
        .args(["admin", "install-hook"])
        .assert()
        .success();
    let after: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&missing).unwrap()).unwrap();
    assert_eq!(after["hooks"]["PreToolUse"][0]["matcher"], "Task|Agent");
}

/// Unparseable input is a refusal, not an empty object.
#[test]
fn install_hook_refuses_unparseable_settings_and_names_the_position() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join(".claude")).unwrap();
    let settings = dir.path().join(".claude/settings.local.json");
    let original = "{\n  \"env\": { \"MY_API_KEY\": \"sk-live\" },\n}\n";
    std::fs::write(&settings, original).unwrap();

    let output = nestweaver_cmd()
        .current_dir(dir.path())
        .args(["admin", "install-hook"])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr).to_string();

    assert!(!output.status.success(), "{stderr}");
    assert_eq!(std::fs::read_to_string(&settings).unwrap(), original);
    assert!(stderr.contains("not valid JSON"), "{stderr}");
    assert!(stderr.contains("settings.local.json"), "{stderr}");
    assert!(
        stderr.contains("line 3") && stderr.contains("column"),
        "the parse position has to be in the message: {stderr}"
    );

    // The remedy: fix the syntax at that position and run it again.
    std::fs::write(
        &settings,
        "{\n  \"env\": { \"MY_API_KEY\": \"sk-live\" }\n}\n",
    )
    .unwrap();
    nestweaver_cmd()
        .current_dir(dir.path())
        .args(["admin", "install-hook"])
        .assert()
        .success();
    let after: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&settings).unwrap()).unwrap();
    assert_eq!(after["env"]["MY_API_KEY"], "sk-live");
}

/// nw-399 / nw-400. The `--json` error contract, pinned as BEHAVIOUR.
///
/// The unit test in `src/main.rs` guards the WORDS of the contract in `--help`.
/// It cannot guard the facts, and that gap is not hypothetical: the first
/// version of that contract promised `{"error":"invalid argument"}` for exit
/// 64, the documentation test passed, and the promise was false — clap raises a
/// usage error before `--json` is ever read.
///
/// It is also the test nw-399 was missing. Its two existing tests call the
/// payload builder directly and assert the help string exists, so removing every
/// `print_json_not_found` call site leaves both green. This one goes through the
/// real arm, so a revert fails it.
#[test]
fn the_json_error_contract_holds_as_behaviour_not_only_as_documentation() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("repo");
    std::fs::create_dir_all(repo.join("src")).unwrap();
    std::fs::write(repo.join("src/lib.rs"), "pub fn present() -> i32 { 1 }\n").unwrap();
    let db = dir.path().join("t.lbug");

    let index = std::process::Command::new(env!("CARGO_BIN_EXE_nestweaver"))
        .args([
            "index",
            "--repo",
            repo.to_str().unwrap(),
            "--db",
            db.to_str().unwrap(),
        ])
        .env("NESTWEAVER_NO_DAEMON", "1")
        .env("NESTWEAVER_ALLOW_NO_DAEMON", "1")
        .output()
        .unwrap();
    assert!(index.status.success(), "fixture index failed: {index:?}");

    // 1. TARGET NOT FOUND -> exit 2 AND a JSON envelope keyed `error`.
    //    This is the arm nw-399 wired; before it, stdout was zero bytes.
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_nestweaver"))
        .args([
            "context",
            "zzNoSuchSymbol",
            "--db",
            db.to_str().unwrap(),
            "--json",
        ])
        .env("NESTWEAVER_NO_DAEMON", "1")
        .env("NESTWEAVER_ALLOW_NO_DAEMON", "1")
        .output()
        .unwrap();
    assert_eq!(
        out.status.code(),
        Some(2),
        "not found must be the documented code 2"
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    let parsed: serde_json::Value = serde_json::from_str(stdout.trim())
        .unwrap_or_else(|e| panic!("--json must emit a JSON object, got {stdout:?}: {e}"));
    assert_eq!(
        parsed["error"], "not found",
        "the envelope must be keyed `error` so a script can branch on it, not on prose: {parsed}"
    );

    // 2. COUNTERWEIGHT: a target that EXISTS must not be reported as missing.
    //    Without this, deleting the lookup entirely would satisfy the assertion
    //    above.
    let ok = std::process::Command::new(env!("CARGO_BIN_EXE_nestweaver"))
        .args(["context", "present", "--db", db.to_str().unwrap(), "--json"])
        .env("NESTWEAVER_NO_DAEMON", "1")
        .env("NESTWEAVER_ALLOW_NO_DAEMON", "1")
        .output()
        .unwrap();
    assert_eq!(
        ok.status.code(),
        Some(0),
        "a resolvable seed must succeed: {ok:?}"
    );
    let ok_json: serde_json::Value =
        serde_json::from_str(String::from_utf8_lossy(&ok.stdout).trim()).expect("json");
    assert!(
        ok_json.get("error").is_none(),
        "a success payload carries no error key"
    );

    // 3. THE EXCEPTION THE CONTRACT NOW STATES: a clap-rejected flag exits 64
    //    and writes NOTHING to stdout. Pinned so the help text cannot drift back
    //    to promising an envelope here.
    let bad = std::process::Command::new(env!("CARGO_BIN_EXE_nestweaver"))
        .args([
            "brain",
            "topic-clusters",
            "--db",
            db.to_str().unwrap(),
            "--limit",
            "0",
            "--json",
        ])
        // Routing pinned even though clap rejects before either route is reached:
        // `every_cli_invocation_pins_its_daemon_routing` requires it of any `--db`
        // invocation, so a reader can tell which path a test exercises without
        // reasoning about how far the command gets.
        .env("NESTWEAVER_NO_DAEMON", "1")
        .env("NESTWEAVER_ALLOW_NO_DAEMON", "1")
        .output()
        .unwrap();
    assert_eq!(
        bad.status.code(),
        Some(64),
        "an out-of-range flag is a usage error"
    );
    assert!(
        bad.stdout.is_empty(),
        "clap rejects before --json is read. If this ever fails, the --help contract can \
         finally promise an envelope for 64 — until then it must keep saying it cannot."
    );
    assert!(
        String::from_utf8_lossy(&bad.stderr).contains("1..=1000"),
        "the usage error must name the bound, not an MCP tool: {:?}",
        String::from_utf8_lossy(&bad.stderr)
    );
}

// ── nw-439: hubs/bridges/repo-map/count-patterns under a dirty publication ──

/// A pid guaranteed not to name a live process: spawn a child and reap it.
/// Same technique as the engine's and MCP's own copies of this helper — a
/// third copy here rather than sharing one across crates, because this file
/// is an integration test binary with no visibility into either crate's
/// private test modules.
fn nw439_reaped_child_pid() -> u32 {
    let mut child = std::process::Command::new("true").spawn().unwrap();
    let pid = child.id();
    child.wait().unwrap();
    pid
}

/// Real measurement, not a mock: index a genuine two-symbol repo into a
/// scratch DB, then leave the SAME file-based `.index-dirty` marker a real
/// indexing writer leaves mid-publication, and prove `hubs`, `bridges` and
/// `repo-map` now refuse IDENTICALLY (same exit code, same WEDGED framing,
/// same marker/remedy disclosure) while `count-patterns` keeps answering with
/// its stale-scope disclosure — the parity nw-439 was filed over.
///
/// Before this change: `bridges` alone answered with a full ranked payload at
/// exit 0 (it never consulted the dirty-publication contract at all), and
/// `repo-map` failed with a bare, remedyless `StoreError` string (it has no
/// MCP/daemon twin, so it never passed through the wait+classify machinery
/// `hubs` benefits from via the daemon route). Both are asserted against
/// directly below.
///
/// COVERAGE NOTE: `nestweaver_cmd()` forces the `--no-daemon` direct path
/// (see its `NESTWEAVER_NO_DAEMON`/`NESTWEAVER_ALLOW_NO_DAEMON` env vars), so
/// this only exercises that route's WEDGED framing. The daemon route's
/// `classify_index_publication_error` reads the SAME marker but escalates to
/// WEDGED only past `is_wedged()`'s own criteria, and a fresh-enough marker
/// there reports the milder TRANSIENT text instead — pre-existing behavior,
/// untouched by this fix, and not exercised here.
#[test]
fn hubs_bridges_and_repo_map_refuse_identically_during_a_dirty_publication() {
    let dir = tempfile::tempdir().unwrap();
    let repo_dir = dir.path().join("repo");
    std::fs::create_dir_all(&repo_dir).unwrap();
    std::fs::write(
        repo_dir.join("main.rs"),
        "fn helper() -> i32 { 42 }\nfn main() { helper(); }\n",
    )
    .unwrap();
    let db_path = dir.path().join("test.lbug");

    nestweaver_cmd()
        .args(["index", "--repo"])
        .arg(&repo_dir)
        .arg("--db")
        .arg(&db_path)
        .assert()
        .success();

    // Sanity: all four commands answer cleanly before the marker exists.
    for args in [
        vec!["hubs", "--top", "2", "--json"],
        vec!["bridges", "--top", "2", "--json"],
        vec!["repo-map", "--json"],
    ] {
        let mut full = args.clone();
        full.extend(["--db"]);
        nestweaver_cmd()
            .args(&full)
            .arg(&db_path)
            .assert()
            .success();
    }

    // Leave the marker: a dead writer pid and a free canonical lease, so
    // `is_wedged()` reads `true` deterministically (no live process, no
    // background indexer to race) — the same WEDGED shape the CLI's own
    // `nestweaver-mcp` tests exercise.
    let dead_pid = nw439_reaped_child_pid();
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    std::fs::write(
        sidecar_path(&db_path, ".index-dirty"),
        nestweaver_store::index_publication::format_marker_payload(dead_pid, nanos, None),
    )
    .unwrap();

    let hubs = nestweaver_cmd()
        .args(["hubs", "--top", "2", "--json", "--db"])
        .arg(&db_path)
        .output()
        .unwrap();
    let bridges = nestweaver_cmd()
        .args(["bridges", "--top", "2", "--json", "--db"])
        .arg(&db_path)
        .output()
        .unwrap();
    let repo_map = nestweaver_cmd()
        .args(["repo-map", "--json", "--db"])
        .arg(&db_path)
        .output()
        .unwrap();
    let count_patterns = nestweaver_cmd()
        .args([
            "count-patterns",
            "helper",
            "--kinds",
            "Symbol",
            "--json",
            "--db",
        ])
        .arg(&db_path)
        .output()
        .unwrap();

    for (name, output) in [
        ("hubs", &hubs),
        ("bridges", &bridges),
        ("repo-map", &repo_map),
    ] {
        assert_eq!(
            output.status.code(),
            Some(1),
            "{name} must fail closed on a dirty publication like its siblings: {:?}",
            String::from_utf8_lossy(&output.stderr)
        );
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains("WEDGED"),
            "{name} must carry the same WEDGED framing hubs always had: {stderr}"
        );
        assert!(
            stderr.contains(&dead_pid.to_string()),
            "{name} must name the marker's writer pid: {stderr}"
        );
        assert!(
            stderr.contains("nestweaver repair"),
            "{name} must name an executable remedy (nw-334), not just refuse: {stderr}"
        );
        assert!(
            stderr.contains("not a dirty git working tree"),
            "{name} must correct the wrong conclusion a reader could draw: {stderr}"
        );
        assert!(
            output.stdout.is_empty(),
            "{name} must not emit a payload alongside a hard failure: {:?}",
            String::from_utf8_lossy(&output.stdout)
        );
    }

    // count-patterns is the model this item asks the other three to match
    // POLICY with, not OUTPUT with: it degrades-with-disclosure rather than
    // failing closed, because an approximate text-count answer remains
    // meaningful mid-publication in a way a PageRank-derived ranking does not.
    // Its own `stale_index`/`ready_scopes`/`dirty_scopes` bookkeeping tracks
    // TRIGRAM SCOPE readiness, a different subsystem from the generic
    // `.index-dirty` publication marker this fixture plants by hand (it only
    // moves under a REAL concurrent indexing writer, which this test does not
    // run) — so this asserts the parity claim nw-439 is actually about
    // (count-patterns keeps answering while its siblings refuse), not the
    // specific field values, which the ticket's own live-graph evidence
    // already covers.
    assert_eq!(
        count_patterns.status.code(),
        Some(0),
        "count-patterns must keep answering rather than fail closed like its \
         ranked siblings, even while a dirty publication marker is present: {:?}",
        String::from_utf8_lossy(&count_patterns.stderr)
    );
    let payload: serde_json::Value = serde_json::from_slice(&count_patterns.stdout).unwrap();
    assert!(
        payload[0].get("stale_index").is_some(),
        "count-patterns must still carry its staleness-disclosure field: {payload}"
    );

    // COUNTERWEIGHT: remove the marker and all four answer normally again —
    // proving every assertion above keyed on the marker's presence, not on
    // some other state the fixture happened to change along the way.
    std::fs::remove_file(sidecar_path(&db_path, ".index-dirty")).unwrap();
    for args in [
        vec!["hubs", "--top", "2", "--json"],
        vec!["bridges", "--top", "2", "--json"],
        vec!["repo-map", "--json"],
    ] {
        let mut full = args.clone();
        full.extend(["--db"]);
        nestweaver_cmd()
            .args(&full)
            .arg(&db_path)
            .assert()
            .success();
    }
}

/// nw-435, surfaced. `languages_without_entry_points` is a `pub` field on
/// `DeadCodeResult`, consulted by `coverage_is_complete()` to decide
/// "complete" vs "degraded" (see `language_with_zero_entry_points_degrades_coverage_even_with_another_languages_entry`
/// in `nestweaver-engine/src/dead_code.rs`, which proves the FIELD is
/// computed correctly) — but it was never serialized into either the CLI's
/// `DeadCodeJson` or the MCP tool's JSON, so a caller had no way to learn
/// WHICH language caused a degrade it could plainly see (`coverage:
/// "degraded"` with `undecodable_symbols: 0` and a healthy `entry_points`
/// count, both looking fine). Polyglot repos are the norm, so this is the
/// common case a degraded run hits, not an edge case.
///
/// Asserted on the ACTUAL COMMAND OUTPUT (the CLI's `--json`, the CLI's
/// plain-text rendering, and the MCP tool's `structuredContent`) — the
/// engine-level test above already proves the field is computed; this one
/// proves it actually reaches a caller on every surface, which is where the
/// prior struct-level test could not have caught the omission.
#[test]
fn dead_code_names_the_language_causing_a_degrade_on_every_surface() {
    let dir = tempfile::tempdir().unwrap();
    let repo_dir = dir.path().join("repo");
    std::fs::create_dir_all(&repo_dir).unwrap();
    // Rust contributes a REAL entry point (`fn main`), keeping the
    // whole-corpus `entry_points` count healthy. Bash contributes analysed
    // symbols (two functions) but no entry point of its own — the exact
    // shape nw-435 leg 1 fixed at the struct level.
    std::fs::write(
        repo_dir.join("main.rs"),
        "fn helper() -> i32 { 42 }\nfn main() { helper(); }\n",
    )
    .unwrap();
    std::fs::write(
        repo_dir.join("deploy.sh"),
        "#!/bin/bash\ndeploy_app() {\n  echo deploying\n}\n\ncleanup() {\n  echo cleanup\n}\n",
    )
    .unwrap();
    let db_path = dir.path().join("test.lbug");

    nestweaver_cmd()
        .args(["index", "--repo"])
        .arg(&repo_dir)
        .arg("--db")
        .arg(&db_path)
        .assert()
        .success();

    // ── JSON surface.
    let json_output = nestweaver_cmd()
        .args(["dead-code", "--json", "--db"])
        .arg(&db_path)
        .output()
        .unwrap();
    assert!(
        json_output.status.success(),
        "dead-code --json failed: {}",
        String::from_utf8_lossy(&json_output.stderr)
    );
    let payload: serde_json::Value = serde_json::from_slice(&json_output.stdout).unwrap();
    assert_eq!(
        payload["coverage"],
        serde_json::json!("degraded"),
        "fixture-adequacy check: this fixture must genuinely degrade, or \
         everything below is vacuous: {payload}"
    );
    assert_eq!(
        payload["undecodable_symbols"],
        serde_json::json!(0),
        "the degrade here must come from the entry-point gap, not a store \
         decode failure — otherwise this is not exercising nw-435's case: {payload}"
    );
    assert!(
        payload["entry_points"].as_u64().unwrap_or(0) > 0,
        "the whole-corpus entry_points count must stay healthy (rust has a \
         real main) — a zero here would mean nw-351's OLDER check caught it \
         instead, which is a different bug: {payload}"
    );
    assert_eq!(
        payload["languages_without_entry_points"],
        serde_json::json!(["bash"]),
        "the one field this fix adds must actually be present and name bash: {payload}"
    );

    // ── Plain-text surface: the human-readable output must say WHICH
    // language, not just that something degraded.
    let text_output = nestweaver_cmd()
        .args(["dead-code", "--db"])
        .arg(&db_path)
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&text_output.stdout);
    assert!(
        text.contains("bash"),
        "the text rendering must name the responsible language, not just \
         say something is degraded: {text}"
    );
    assert!(
        text.contains("DEGRADED"),
        "the text rendering must still carry its DEGRADED banner: {text}"
    );

    // ── MCP surface, over stdio, the same route an agent actually calls.
    use std::io::Write as _;
    use std::process::Stdio;
    let frames = [
        serde_json::json!({
            "jsonrpc": "2.0", "id": 1, "method": "initialize",
            "params": { "protocolVersion": "2024-11-05", "capabilities": {}, "clientInfo": { "name": "t", "version": "1" } }
        }),
        serde_json::json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }),
        serde_json::json!({
            "jsonrpc": "2.0", "id": 2, "method": "tools/call",
            "params": { "name": "dead_code", "arguments": {} }
        }),
    ];
    let input = frames
        .iter()
        .map(|frame| serde_json::to_string(frame).unwrap())
        .collect::<Vec<_>>()
        .join("\n")
        + "\n";
    let mut child = std::process::Command::new(assert_cmd::cargo::cargo_bin("nestweaver"))
        .env("NESTWEAVER_DIAGNOSTIC_WIDTH", "1000")
        .env("NESTWEAVER_NO_DAEMON", "1")
        .env("NESTWEAVER_ALLOW_NO_DAEMON", "1")
        .args(["mcp", "--db"])
        .arg(&db_path)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("failed to spawn nestweaver mcp");
    child
        .stdin
        .as_mut()
        .unwrap()
        .write_all(input.as_bytes())
        .unwrap();
    drop(child.stdin.take());
    let mcp_output = child.wait_with_output().expect("failed to read mcp output");
    let mcp_stdout = String::from_utf8_lossy(&mcp_output.stdout).to_string();
    let frame: serde_json::Value = mcp_stdout
        .lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .find(|value| value["id"] == serde_json::json!(2))
        .unwrap_or_else(|| panic!("no tools/call frame in MCP stdout:\n{mcp_stdout}"));
    assert!(
        frame["result"]["isError"] != serde_json::json!(true),
        "MCP dead_code returned an error: {}",
        frame["result"]
    );
    let mcp_payload = &frame["result"]["structuredContent"];
    assert_eq!(
        mcp_payload["languages_without_entry_points"],
        serde_json::json!(["bash"]),
        "the MCP tool's own JSON must carry the same field the CLI does: {mcp_payload}"
    );

    // ── COUNTERWEIGHT: give bash an entry point too (a `main` function, the
    // convention bash's `detect_entry_point` recognises), and the degrade must
    // clear on every surface — proving the assertions above depend on the
    // gap this fixture built, not on some property of bash files in general.
    std::fs::write(
        repo_dir.join("deploy.sh"),
        "#!/bin/bash\ndeploy_app() {\n  echo deploying\n}\n\nmain() {\n  deploy_app\n}\n\nmain\n",
    )
    .unwrap();
    nestweaver_cmd()
        .args(["index", "--repo"])
        .arg(&repo_dir)
        .arg("--db")
        .arg(&db_path)
        .arg("--force")
        .assert()
        .success();
    let cleared_output = nestweaver_cmd()
        .args(["dead-code", "--json", "--db"])
        .arg(&db_path)
        .output()
        .unwrap();
    assert!(
        cleared_output.status.success(),
        "dead-code --json (counterweight) failed: {}",
        String::from_utf8_lossy(&cleared_output.stderr)
    );
    let cleared: serde_json::Value = serde_json::from_slice(&cleared_output.stdout).unwrap();
    assert_eq!(
        cleared["languages_without_entry_points"],
        serde_json::json!([]),
        "once bash has its own entry point the field must go empty, not \
         merely stay unread: {cleared}"
    );
    assert_eq!(
        cleared["coverage"],
        serde_json::json!("complete"),
        "and the degrade this whole field exists to explain must clear too: {cleared}"
    );
}

/// nw-657: a MALFORMED `--page-token` (right type, wrong shape — not 64
/// lowercase-hex characters) used to bail through `anyhow::ensure!` inside
/// the MCP handler `dead_code_page_arguments`, which the daemon route
/// surfaced as exit 1 "Internal error" — indistinguishable from a real bug,
/// and inconsistent with the documented exit-2 contract a well-formed-but-
/// WRONG token already gets (`page_population_or_database_changed`). This
/// exercises the real CLI, direct (non-daemon) route.
#[test]
fn dead_code_malformed_page_token_is_a_usage_error_not_an_internal_error() {
    let dir = tempfile::tempdir().unwrap();
    let repo_dir = dir.path().join("repo");
    std::fs::create_dir_all(&repo_dir).unwrap();
    std::fs::write(
        repo_dir.join("main.rs"),
        "fn helper() {}\nfn main() { helper(); }\n",
    )
    .unwrap();
    let db_path = dir.path().join("test.lbug");

    nestweaver_cmd()
        .args(["index", "--repo"])
        .arg(&repo_dir)
        .arg("--db")
        .arg(&db_path)
        .assert()
        .success();

    let output = nestweaver_cmd()
        .args([
            "dead-code",
            "--json",
            "--page-token",
            "not-a-valid-token",
            "--db",
        ])
        .arg(&db_path)
        .output()
        .unwrap();
    assert_eq!(
        output.status.code(),
        Some(2),
        "a malformed page_token must refuse with the documented exit 2, not \
         exit 1 Internal error: stdout={} stderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("not-a-valid-token"),
        "the refusal must name the bad token: {stderr}"
    );
    let payload: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(payload["refused"], serde_json::json!(true));
    assert_eq!(payload["reason"], serde_json::json!("page_token_malformed"));

    // ── COUNTERWEIGHT: a well-formed 64-char lowercase-hex token that simply
    // does not match this population must be unaffected — still exit 2, but
    // the pre-existing value-mismatch reason, not the new shape reason.
    let wrong_but_well_formed = "a".repeat(64);
    let mismatch = nestweaver_cmd()
        .args(["dead-code", "--json", "--page-token"])
        .arg(&wrong_but_well_formed)
        .arg("--db")
        .arg(&db_path)
        .output()
        .unwrap();
    assert_eq!(mismatch.status.code(), Some(2));
    let mismatch_payload: serde_json::Value = serde_json::from_slice(&mismatch.stdout).unwrap();
    assert_eq!(
        mismatch_payload["reason"],
        serde_json::json!("page_population_or_database_changed"),
        "a well-formed-but-wrong token must keep its existing reason: {mismatch_payload}"
    );

    // ── COUNTERWEIGHT: valid paging (no page_token, first page) is unaffected.
    let valid = nestweaver_cmd()
        .args(["dead-code", "--json", "--db"])
        .arg(&db_path)
        .output()
        .unwrap();
    assert!(
        valid.status.success(),
        "ordinary first-page paging must be unaffected: {}",
        String::from_utf8_lossy(&valid.stderr)
    );
}

/// nw-5thz: `dead-code --offset N` without the continuation flags is refused
/// with a remedy that names the CLI's flags, not the MCP argument names.
#[test]
fn dead_code_continuation_refusal_names_the_cli_flags() {
    let dir = tempfile::tempdir().unwrap();
    let repo_dir = dir.path().join("repo");
    std::fs::create_dir_all(&repo_dir).unwrap();
    std::fs::write(
        repo_dir.join("main.rs"),
        "fn helper() {}\nfn main() { helper(); }\n",
    )
    .unwrap();
    let db_path = dir.path().join("test.lbug");
    nestweaver_cmd()
        .args(["index", "--repo"])
        .arg(&repo_dir)
        .arg("--db")
        .arg(&db_path)
        .assert()
        .success();

    let output = nestweaver_cmd()
        .args(["dead-code", "--offset", "2", "--json", "--db"])
        .arg(&db_path)
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("--generation"), "{stderr}");
    assert!(stderr.contains("--page-token"), "{stderr}");
    assert!(!stderr.contains("expected_generation"), "{stderr}");
    let payload: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(
        payload["reason"],
        serde_json::json!("page_continuation_required")
    );
    let note = payload["note"].as_str().unwrap();
    assert!(
        note.contains("--generation") && note.contains("--page-token"),
        "{note}"
    );
    assert!(!note.contains("expected_generation"), "{note}");
}

/// nw-657 daemon-route parity: the direct (non-daemon) CLI route above never
/// actually exhibited the exit-1 "Internal error" symptom the item describes
/// — its own `DeadCodePageRequest` construction never called the MCP
/// handler's `dead_code_page_arguments`, so a malformed token there just fell
/// through to the hash-mismatch refusal (exit 2, generic reason) even before
/// this fix. The route that actually broke was `use_daemon`: it used to send
/// the token straight to the `dead_code` RPC, which dispatches through the
/// MCP tool's strict JSON schema and failed as a raw schema-validation error
/// (exit 1). The fix moved the shape check into the CLI handler itself,
/// BEFORE either route is chosen, so a malformed token is refused (exit 2)
/// without ever reaching the daemon at all — which makes "prove the daemon
/// route was actually taken" a real thing to verify: this test first spawns
/// a genuine daemon for this database with an ordinary (well-formed) call and
/// confirms its pidfile, so the malformed-token call below runs in an
/// environment where the daemon route is genuinely live and available, not
/// merely configured. Isolated HOME + XDG dirs (same shape as
/// `a_command_that_would_autostart_refuses_an_unreadable_wal_and_names_the_database`)
/// so this spawns its own throwaway daemon rather than touching a real one.
#[test]
fn dead_code_malformed_page_token_daemon_route_matches_direct_route() {
    let dir = tempfile::tempdir().unwrap();
    let repo_dir = dir.path().join("repo");
    std::fs::create_dir_all(&repo_dir).unwrap();
    std::fs::write(
        repo_dir.join("main.rs"),
        "fn helper() {}\nfn main() { helper(); }\n",
    )
    .unwrap();
    let db_path = dir.path().join("test.lbug");

    nestweaver_cmd()
        .args(["index", "--repo"])
        .arg(&repo_dir)
        .arg("--db")
        .arg(&db_path)
        .assert()
        .success();

    let home = tempfile::tempdir().unwrap();
    let state = tempfile::tempdir().unwrap();
    let runtime = tempfile::tempdir().unwrap();
    let sock = tempfile::tempdir().unwrap();

    fn isolate(
        cmd: &mut StdCommand,
        home: &std::path::Path,
        state: &std::path::Path,
        runtime: &std::path::Path,
        sock: &std::path::Path,
    ) {
        cmd.env_remove("NESTWEAVER_NO_DAEMON")
            .env("HOME", home)
            .env("XDG_CONFIG_HOME", home.join("config"))
            .env("XDG_CACHE_HOME", home.join("cache"))
            .env("XDG_DATA_HOME", home.join("data"))
            .env("XDG_STATE_HOME", state)
            .env("XDG_RUNTIME_DIR", runtime)
            .env("NESTWEAVER_SOCK_FALLBACK_DIR", sock)
            .env("NESTWEAVER_DAEMON_BOOT_TIMEOUT_SECS", "30");
    }

    /// RAII: stops the throwaway daemon on drop, even if an assertion below
    /// panics — otherwise a failed run leaks a live daemon process pointed at
    /// a deleted temp DB.
    struct DaemonStopGuard {
        db_path: std::path::PathBuf,
        home: std::path::PathBuf,
        state: std::path::PathBuf,
        runtime: std::path::PathBuf,
        sock: std::path::PathBuf,
    }
    impl Drop for DaemonStopGuard {
        fn drop(&mut self) {
            // `every_cli_invocation_pins_its_daemon_routing` scans for a
            // literal `NESTWEAVER_NO_DAEMON` mention between the binary
            // constructor and the terminal call — inline it here too, even
            // though `isolate()` below does the same thing, since the
            // scanner reads source text, not the `isolate()` helper's body.
            let mut stop = StdCommand::new(env!("CARGO_BIN_EXE_nestweaver"));
            stop.env_remove("NESTWEAVER_NO_DAEMON")
                .args(["daemon", "--db"])
                .arg(&self.db_path)
                .arg("stop");
            isolate(
                &mut stop,
                &self.home,
                &self.state,
                &self.runtime,
                &self.sock,
            );
            let _ = stop.output();
        }
    }
    let _guard = DaemonStopGuard {
        db_path: db_path.clone(),
        home: home.path().to_path_buf(),
        state: state.path().to_path_buf(),
        runtime: runtime.path().to_path_buf(),
        sock: sock.path().to_path_buf(),
    };

    // ── Baseline: an ordinary well-formed call through the daemon-route
    // environment, proving the daemon route is actually live for this DB —
    // not just that `use_daemon` would have been selected.
    let mut baseline = StdCommand::new(env!("CARGO_BIN_EXE_nestweaver"));
    baseline
        .env_remove("NESTWEAVER_NO_DAEMON")
        .args(["dead-code", "--json", "--db"])
        .arg(&db_path);
    isolate(
        &mut baseline,
        home.path(),
        state.path(),
        runtime.path(),
        sock.path(),
    );
    let baseline_output = baseline.output().unwrap();
    assert!(
        baseline_output.status.success(),
        "the baseline daemon-route call must succeed: stdout={} stderr={}",
        String::from_utf8_lossy(&baseline_output.stdout),
        String::from_utf8_lossy(&baseline_output.stderr)
    );
    let instance_id = nestweaver_daemon::instance_id_from_db_path(&db_path);
    let pidfile = runtime
        .path()
        .join("nestweaver")
        .join(&instance_id)
        .join("daemon.pid");
    assert!(
        pidfile.exists(),
        "the daemon route was NOT actually taken — no pidfile at {}: this test's \
         isolation or the daemon-route CLI plumbing broke, and everything below \
         would be exercising the direct route instead",
        pidfile.display()
    );
    let daemon_pid_before = std::fs::read_to_string(&pidfile).unwrap();

    // ── The actual regression check: a malformed page_token, in an
    // environment where a live daemon for this DB is confirmed running.
    let mut malformed = StdCommand::new(env!("CARGO_BIN_EXE_nestweaver"));
    malformed
        .env_remove("NESTWEAVER_NO_DAEMON")
        .args([
            "dead-code",
            "--json",
            "--page-token",
            "not-a-valid-token",
            "--db",
        ])
        .arg(&db_path);
    isolate(
        &mut malformed,
        home.path(),
        state.path(),
        runtime.path(),
        sock.path(),
    );
    let output = malformed.output().unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    assert_eq!(
        output.status.code(),
        Some(2),
        "the daemon-route environment must refuse a malformed page_token with \
         exit 2, not exit 1 'Internal error' — this is the route that actually \
         exhibited nw-657: stdout={} stderr={stderr}",
        String::from_utf8_lossy(&output.stdout)
    );
    assert!(
        stderr.contains("not-a-valid-token"),
        "the daemon-route environment's refusal must also name the bad token: {stderr}"
    );
    // Same daemon, undisturbed: the shape check short-circuited client-side
    // and never touched it.
    assert_eq!(
        std::fs::read_to_string(&pidfile).unwrap_or_default(),
        daemon_pid_before,
        "the malformed-token call must not have restarted or otherwise \
         disturbed the already-live daemon"
    );
}

/// nw-435 leg 2 (precision), end to end. `detect_python`/`detect_bash` only
/// ever recognised a function literally named `main`, so a Python module or
/// bash script whose top level was bare statements had NO entry point at all
/// — every function it defined was walked as dead, even ones a bare top-level
/// call actually runs. The fix is a `parse.rs` post-pass: a call/command with
/// no enclosing function body roots its same-file `Function` callee. This
/// exercises it through the real CLI index + `dead-code --json` route, not
/// just the parser in isolation.
#[test]
fn dead_code_does_not_report_functions_run_by_a_script() {
    let dir = tempfile::tempdir().unwrap();
    let repo_dir = dir.path().join("repo");
    std::fs::create_dir_all(&repo_dir).unwrap();
    std::fs::write(
        repo_dir.join("script.py"),
        "def helper():\n    return 1\n\ndef unused_helper():\n    return 2\n\nhelper()\n",
    )
    .unwrap();
    std::fs::write(
        repo_dir.join("script.sh"),
        "greet() {\n  echo hi\n}\n\nunused() {\n  :\n}\n\ngreet\n",
    )
    .unwrap();
    let db_path = dir.path().join("test.lbug");

    nestweaver_cmd()
        .args(["index", "--repo"])
        .arg(&repo_dir)
        .arg("--db")
        .arg(&db_path)
        .assert()
        .success();

    let json_output = nestweaver_cmd()
        .args(["dead-code", "--json", "--db"])
        .arg(&db_path)
        .output()
        .unwrap();
    assert!(
        json_output.status.success(),
        "dead-code --json failed: {}",
        String::from_utf8_lossy(&json_output.stderr)
    );
    let payload: serde_json::Value = serde_json::from_slice(&json_output.stdout).unwrap();
    let unreachable_names: Vec<String> = payload["unreachable_symbols"]
        .as_array()
        .expect("unreachable_symbols is an array")
        .iter()
        .map(|s| s["name"].as_str().unwrap().to_string())
        .collect();

    assert!(
        !unreachable_names.contains(&"helper".to_string()),
        "helper() is called at Python module scope and must not be reported dead: {payload}"
    );
    assert!(
        !unreachable_names.contains(&"greet".to_string()),
        "greet is invoked at bash top level and must not be reported dead: {payload}"
    );

    // COUNTERWEIGHT: a genuinely never-called function in the same script must
    // still be reported dead, proving the fix is scoped to "called at top
    // level" rather than "everything in a directly-run script is alive".
    assert!(
        unreachable_names.contains(&"unused_helper".to_string()),
        "unused_helper is never called and must still be reported dead: {payload}"
    );
    assert!(
        unreachable_names.contains(&"unused".to_string()),
        "unused is never invoked and must still be reported dead: {payload}"
    );
}

/// nw-490, end to end. Swift's `main.swift` executes its top-level statements
/// directly — the same "script executed directly" class nw-435 fixed for
/// Python/bash, extended to Swift by the `parse.rs` post-pass gated on
/// `is_swift_top_level_entry_file` (file named `main.swift`, or a Swift file
/// whose first line starts with `#!`). This exercises it through the real
/// CLI index + `dead-code --json` route, not just the parser in isolation.
#[test]
fn dead_code_does_not_report_swift_main_swift_top_level_calls() {
    let dir = tempfile::tempdir().unwrap();
    let repo_dir = dir.path().join("repo");
    std::fs::create_dir_all(repo_dir.join("app/Sources")).unwrap();
    std::fs::create_dir_all(repo_dir.join("scripts")).unwrap();
    std::fs::write(
        repo_dir.join("app/Sources/main.swift"),
        "func helper() {}\n\nfunc unused() {}\n\nclass AppDelegate {}\n\nhelper()\nAppDelegate()\n",
    )
    .unwrap();
    std::fs::write(
        repo_dir.join("scripts/tool.swift"),
        "#!/usr/bin/env swift\n\nfunc shebang_helper() {}\n\nfunc shebang_unused() {}\n\nshebang_helper()\n",
    )
    .unwrap();
    let db_path = dir.path().join("test.lbug");

    nestweaver_cmd()
        .args(["index", "--repo"])
        .arg(&repo_dir)
        .arg("--db")
        .arg(&db_path)
        .assert()
        .success();

    let json_output = nestweaver_cmd()
        .args(["dead-code", "--json", "--db"])
        .arg(&db_path)
        .output()
        .unwrap();
    assert!(
        json_output.status.success(),
        "dead-code --json failed: {}",
        String::from_utf8_lossy(&json_output.stderr)
    );
    let payload: serde_json::Value = serde_json::from_slice(&json_output.stdout).unwrap();
    let unreachable_names: Vec<String> = payload["unreachable_symbols"]
        .as_array()
        .expect("unreachable_symbols is an array")
        .iter()
        .map(|s| s["name"].as_str().unwrap().to_string())
        .collect();

    assert!(
        !unreachable_names.contains(&"helper".to_string()),
        "helper() is called at main.swift top level and must not be reported dead: {payload}"
    );
    assert!(
        !unreachable_names.contains(&"AppDelegate".to_string()),
        "AppDelegate() is a bare top-level constructor call and must not be reported dead: {payload}"
    );
    assert!(
        !unreachable_names.contains(&"shebang_helper".to_string()),
        "shebang_helper() is called at the top level of a #!-shebang Swift \
         script and must not be reported dead: {payload}"
    );

    // COUNTERWEIGHT: never-called siblings in the same files must still be
    // reported dead, proving the fix is scoped to "called at top level"
    // rather than "everything in a main.swift/shebang file is alive".
    assert!(
        unreachable_names.contains(&"unused".to_string()),
        "unused is never called and must still be reported dead: {payload}"
    );
    assert!(
        unreachable_names.contains(&"shebang_unused".to_string()),
        "shebang_unused is never called and must still be reported dead: {payload}"
    );
}

/// nw-491, end to end. bash `trap NAME SIGSPEC` registers `NAME` as a
/// signal-handler callback with the shell runtime -- `queries/bash.scm` had
/// no capture for a command's own ARGUMENTS, only its own name, so `trap
/// cleanup EXIT` referenced the literal word `trap` and never `cleanup`. The
/// handler then had in-degree zero and nw-435's top-level-call rooting could
/// not help either, since its `top_level_called` set is populated from
/// `Call` references and `trap` produces none pointing at the handler. The
/// fix is a registration-macro-style `parse.rs` post-pass,
/// `collect_bash_trap_targets`, modelled on the existing Rust
/// `criterion_group!` promotion. This exercises it through the real CLI
/// index + `dead-code --json` route, not just the parser in isolation.
#[test]
fn dead_code_does_not_report_bash_trap_handlers() {
    let dir = tempfile::tempdir().unwrap();
    let repo_dir = dir.path().join("repo");
    std::fs::create_dir_all(&repo_dir).unwrap();
    std::fs::write(
        repo_dir.join("run.sh"),
        concat!(
            "trap cleanup EXIT\n",
            "trap - INT\n",
            "\n",
            "cleanup() {\n",
            "  echo cleaning up\n",
            "}\n",
            "\n",
            "unused_helper() {\n",
            "  :\n",
            "}\n",
        ),
    )
    .unwrap();
    let db_path = dir.path().join("test.lbug");

    nestweaver_cmd()
        .args(["index", "--repo"])
        .arg(&repo_dir)
        .arg("--db")
        .arg(&db_path)
        .assert()
        .success();

    let json_output = nestweaver_cmd()
        .args(["dead-code", "--json", "--db"])
        .arg(&db_path)
        .output()
        .unwrap();
    assert!(
        json_output.status.success(),
        "dead-code --json failed: {}",
        String::from_utf8_lossy(&json_output.stderr)
    );
    let payload: serde_json::Value = serde_json::from_slice(&json_output.stdout).unwrap();
    let unreachable_names: Vec<String> = payload["unreachable_symbols"]
        .as_array()
        .expect("unreachable_symbols is an array")
        .iter()
        .map(|s| s["name"].as_str().unwrap().to_string())
        .collect();

    assert!(
        !unreachable_names.contains(&"cleanup".to_string()),
        "cleanup is registered by `trap cleanup EXIT` and must not be reported dead: {payload}"
    );

    // COUNTERWEIGHT: a genuinely never-called, never-trapped function in the
    // same script must still be reported dead, proving the fix is scoped to
    // "registered by trap" rather than "everything in a script with a trap
    // is alive".
    assert!(
        unreachable_names.contains(&"unused_helper".to_string()),
        "unused_helper is never called or trapped and must still be reported dead: {payload}"
    );
}

/// nw-492 (Task 2.7A), end to end via the no-daemon route `nestweaver_cmd()`
/// pins (`NESTWEAVER_NO_DAEMON=1` + `NESTWEAVER_ALLOW_NO_DAEMON=1`). Mirrors
/// the real witness: a nested, wasm-bindgen-style glue package declares its
/// `main` in a `package.json` that is NOT at the repo root, and the root
/// itself has no `package.json` at all (nothing here should need one to
/// work). Before the fix, `parse_manifest` only ever read a repo-ROOT
/// `package.json`, so this nested manifest was never parsed, its `main` file
/// contributed no entry point, and the file's own top-level symbols
/// (including a list-form, aliased export) were reported dead.
#[test]
fn nested_package_json_main_roots_every_symbol_in_its_entry_file() {
    let dir = tempfile::tempdir().unwrap();
    let repo_dir = dir.path().join("repo");
    std::fs::create_dir_all(repo_dir.join("crates/wasm")).unwrap();
    std::fs::write(
        repo_dir.join("crates/wasm/package.json"),
        r#"{"name": "glue", "main": "nestweaver_wasm.js"}"#,
    )
    .unwrap();
    std::fs::write(
        repo_dir.join("crates/wasm/nestweaver_wasm.js"),
        concat!(
            "export class WasmGraph {\n",
            "  helper() { return privateHelper(); }\n",
            "}\n",
            "function privateHelper() { return 1; }\n",
            "function initSync() { return privateHelper(); }\n",
            "function __wbg_init() { return privateHelper(); }\n",
            "export { initSync, __wbg_init as default };\n",
        ),
    )
    .unwrap();
    // COUNTERWEIGHT fixture: a sibling module with no package.json entry
    // pointing at it. Its export must still be reported dead (at Low
    // confidence, per `infer_confidence`'s public-visibility tier) — proving
    // this fix roots only the declared entry FILE, not "every export in the
    // repo".
    std::fs::write(
        repo_dir.join("crates/wasm/other.js"),
        "export function unusedExport() { return 1; }\n",
    )
    .unwrap();
    // node_modules must be ignored by manifest discovery exactly like the
    // main index walk already ignores it for symbols — a dependency's
    // package.json must not root anything, and its own file must never be
    // indexed at all.
    std::fs::create_dir_all(repo_dir.join("node_modules/some-dep")).unwrap();
    std::fs::write(
        repo_dir.join("node_modules/some-dep/package.json"),
        r#"{"name": "some-dep", "main": "index.js"}"#,
    )
    .unwrap();
    std::fs::write(
        repo_dir.join("node_modules/some-dep/index.js"),
        "export function shouldNeverBeIndexed() { return 1; }\n",
    )
    .unwrap();
    let db_path = dir.path().join("test.lbug");

    nestweaver_cmd()
        .args(["index", "--repo"])
        .arg(&repo_dir)
        .arg("--db")
        .arg(&db_path)
        .assert()
        .success();

    let json_output = nestweaver_cmd()
        .args(["dead-code", "--json", "--db"])
        .arg(&db_path)
        .output()
        .unwrap();
    assert!(
        json_output.status.success(),
        "dead-code --json failed: {}",
        String::from_utf8_lossy(&json_output.stderr)
    );
    let payload: serde_json::Value = serde_json::from_slice(&json_output.stdout).unwrap();
    let unreachable: Vec<&serde_json::Value> = payload["unreachable_symbols"]
        .as_array()
        .expect("unreachable_symbols is an array")
        .iter()
        .collect();
    let unreachable_names: Vec<String> = unreachable
        .iter()
        .map(|s| s["name"].as_str().unwrap().to_string())
        .collect();

    // Nested glue rooted: the manifest-declared entry file's inline export,
    // its private callee, and both names in the trailing list-form/aliased
    // export must all be reachable.
    for name in ["WasmGraph", "privateHelper", "initSync", "__wbg_init"] {
        assert!(
            !unreachable_names.contains(&name.to_string()),
            "{name} is rooted by crates/wasm/package.json's \"main\" and must \
             not be reported dead: {payload}"
        );
    }

    // Non-entry export still reported, at Low confidence specifically (not
    // just present) — pins that this fix does not become "every export is a
    // root", which is the exact defect nw-492's original spec was rejected
    // for.
    let unused_export = unreachable
        .iter()
        .find(|s| s["name"].as_str() == Some("unusedExport"))
        .unwrap_or_else(|| panic!("unusedExport must still be reported dead: {payload}"));
    assert_eq!(
        unused_export["confidence"].as_str(),
        Some("low"),
        "a public export outside any manifest entry file stays at Low \
         confidence, never excluded: {payload}"
    );

    // node_modules ignored, end to end: a dependency's declared entry never
    // roots anything, and its file's own export is never even indexed.
    assert!(
        !unreachable_names.contains(&"shouldNeverBeIndexed".to_string()),
        "node_modules must be skipped entirely, so this symbol should not \
         exist in the graph at all: {payload}"
    );
}

/// Hybrid `nestweaver mcp --db <wal-corrupt fixture>` must not die with
/// empty stdout. A JSON-RPC error frame belongs on stdout so the client is
/// not BrokenPipe'd.
#[test]
fn mcp_wal_corrupt_boot_emits_jsonrpc_error_on_stdout() {
    let scratch = tempfile::Builder::new()
        .prefix("nw-pidfile-reap-")
        .tempdir_in("/tmp")
        .unwrap();
    let db = scratch.path().join("scratch.lbug");
    {
        let _store = nestweaver_store::GraphStore::open_or_create(&db).unwrap();
    }
    std::fs::write(scratch.path().join("scratch.lbug.wal"), vec![0xABu8; 4096]).unwrap();
    let _ = std::fs::remove_file(scratch.path().join("scratch.lbug.shadow"));

    let home = scratch.path().join("home");
    std::fs::create_dir_all(&home).unwrap();
    let instance_id = nestweaver_daemon::instance_id_from_db_path(&db);
    let pidfile = home
        .join("runtime")
        .join("nestweaver")
        .join(instance_id)
        .join("daemon.pid");
    std::fs::create_dir_all(pidfile.parent().unwrap()).unwrap();
    std::fs::write(&pidfile, "2147483647").unwrap();

    let init = serde_json::json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": { "protocolVersion": "2024-11-05" }
    });
    let mut child = StdCommand::new(env!("CARGO_BIN_EXE_nestweaver"))
        .args(["mcp", "--db"])
        .arg(&db)
        .env_remove("NESTWEAVER_NO_DAEMON")
        .env_remove("NESTWEAVER_ALLOW_NO_DAEMON")
        .env_remove("NESTWEAVER_UPSTREAM")
        .env("HOME", &home)
        .env("XDG_CONFIG_HOME", home.join("config"))
        .env("XDG_CACHE_HOME", home.join("cache"))
        .env("XDG_DATA_HOME", home.join("data"))
        .env("XDG_STATE_HOME", home.join("state"))
        .env("XDG_RUNTIME_DIR", home.join("runtime"))
        .env("NESTWEAVER_SOCK_FALLBACK_DIR", home.join("sock"))
        .env("NESTWEAVER_DIAGNOSTIC_WIDTH", "1000")
        .env("NESTWEAVER_DAEMON_BOOT_TIMEOUT_SECS", "10")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("spawn nestweaver mcp");
    {
        use std::io::Write;
        let stdin = child.stdin.as_mut().unwrap();
        writeln!(stdin, "{}", serde_json::to_string(&init).unwrap()).unwrap();
    }
    drop(child.stdin.take());
    let output = child.wait_with_output().unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_ne!(output.status.code(), Some(0), "WAL-corrupt MCP must fail");
    assert!(
        !stdout.trim().is_empty(),
        "WAL-corrupt MCP must not exit with empty stdout (stderr was):\n{stderr}"
    );
    let frame: serde_json::Value = stdout
        .lines()
        .find_map(|line| serde_json::from_str(line).ok())
        .unwrap_or_else(|| panic!("stdout must contain a JSON-RPC frame, got: {stdout:?}"));
    assert_eq!(frame["jsonrpc"], "2.0");
    assert!(
        frame.get("error").is_some(),
        "boot failure must be a JSON-RPC error object: {frame}"
    );
    let message = frame["error"]["message"].as_str().unwrap_or("");
    assert!(
        message.contains("db_wal_corrupt")
            || message.contains("checksum")
            || message.contains("Checksum")
            || message.contains("unreadable write-ahead")
            || message.contains("WAL file is corrupted")
            || message.contains("write-ahead log"),
        "stdout error.message must identify WAL corruption, not merely stderr:\n\
         message={message:?}\nstderr={stderr}"
    );
}

// ─── nw-548 / nw-553 / nw-524 / nw-481: CLI not-found honesty quick wins ────
//
// Four sibling defects, all the same shape: a miss that should be a NAMED
// not-found (exit 2, a JSON envelope) instead fell through to a generic
// Internal-error path (exit 1, empty stdout) or a confident empty success
// (exit 0). Each test below reproduces the item's exact repro and pins the
// fix; each has a counterweight proving the surrounding success path is
// untouched.

/// nw-548: `blast-radius --repo <unknown> --json` used to exit 1 with empty
/// stdout and an Internal-error stderr wrap (the daemon RPC bubbled straight
/// through the handler's bare `?`). `hubs`/`bridges` already special-case
/// this via `error_is_unresolved_repo_filter`/`report_unresolved_repo_filter`;
/// this arm now calls the same two functions.
#[test]
fn blast_radius_unknown_repo_is_a_named_not_found() {
    let dir = tempfile::tempdir().unwrap();
    let repo_dir = dir.path().join("repo");
    let db_path = dir.path().join("test.lbug");
    std::fs::create_dir_all(&repo_dir).unwrap();
    std::fs::write(
        repo_dir.join("main.js"),
        "function greet(n) { return n; }\n",
    )
    .unwrap();
    nestweaver_cmd()
        .args(["index", "--repo"])
        .arg(&repo_dir)
        .arg("--db")
        .arg(&db_path)
        .assert()
        .success();

    let output = nestweaver_cmd()
        .args([
            "blast-radius",
            "--files",
            "main.js",
            "--repo",
            "no-such-repo",
            "--json",
            "--db",
        ])
        .arg(&db_path)
        .output()
        .unwrap();
    assert_eq!(
        output.status.code(),
        Some(2),
        "unknown --repo must be exit 2 (not_found), not a generic Internal error: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let payload: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap_or_else(|e| {
        panic!(
            "blast-radius --repo <unknown> --json must still write a JSON envelope to stdout \
             (was previously empty), got {e}: {:?}",
            String::from_utf8_lossy(&output.stdout)
        )
    });
    assert_eq!(payload["status"], "not_found");

    // Counterweight: a real --repo still works.
    nestweaver_cmd()
        .args([
            "blast-radius",
            "--files",
            "main.js",
            "--repo",
            "repo",
            "--json",
            "--db",
        ])
        .arg(&db_path)
        .assert()
        .success();
}

/// nw-553: `brain diff <unknown> --json` used to exit 1 with empty stdout,
/// wrapping the underlying not-found as an Internal error. The tool now
/// resolves `repo` via the shared `resolve_repo_filter` (the same typed
/// `RepoFilterUnresolved` `blast_radius`/`hubs`/`bridges` raise) instead of
/// the untyped `resolve_repo_selector`, and the CLI arm catches it the same
/// way those commands do.
#[test]
fn brain_diff_unknown_repo_is_a_named_not_found() {
    let dir = tempfile::tempdir().unwrap();
    let repo_dir = dir.path().join("repo");
    let db_path = dir.path().join("test.lbug");
    std::fs::create_dir_all(&repo_dir).unwrap();
    // A real git repo (not just a directory), so the counterweight below can
    // assert an actual SUCCESS from `brain diff` rather than merely "not the
    // exit-2 refusal" -- `brain diff` needs git history to answer at all.
    let git = |args: &[&str]| {
        let status = StdCommand::new("git")
            .args(args)
            .current_dir(&repo_dir)
            .status()
            .expect("git command failed to spawn");
        assert!(status.success(), "git {args:?} failed with {status:?}");
    };
    git(&["init"]);
    git(&["config", "user.email", "test@test.com"]);
    git(&["config", "user.name", "Test"]);
    std::fs::write(
        repo_dir.join("main.js"),
        "function greet(n) { return n; }\n",
    )
    .unwrap();
    git(&["add", "main.js"]);
    git(&["commit", "-m", "initial"]);
    nestweaver_cmd()
        .args(["index", "--repo"])
        .arg(&repo_dir)
        .arg("--db")
        .arg(&db_path)
        .assert()
        .success();

    let output = nestweaver_cmd()
        .args(["brain", "diff", "nosuchrepo", "--json", "--db"])
        .arg(&db_path)
        .output()
        .unwrap();
    assert_eq!(
        output.status.code(),
        Some(2),
        "unknown repo must be exit 2 (not_found), not a generic Internal error: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let payload: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap_or_else(|e| {
        panic!(
            "brain diff <unknown> --json must still write a JSON envelope to stdout \
             (was previously empty), got {e}: {:?}",
            String::from_utf8_lossy(&output.stdout)
        )
    });
    assert_eq!(payload["status"], "not_found");

    // Counterweight: `brain diff` on the real (now genuinely git-backed)
    // repo actually SUCCEEDS -- not merely "isn't exit 2 for some other
    // reason", which would also pass on an unrelated crash.
    let real = nestweaver_cmd()
        .args(["brain", "diff", "repo", "--json", "--db"])
        .arg(&db_path)
        .output()
        .unwrap();
    assert_eq!(
        real.status.code(),
        Some(0),
        "a real repo name must diff successfully, not be classified as an unresolved \
         repo filter or fail for any other reason: {}",
        String::from_utf8_lossy(&real.stderr)
    );
    let real_payload: serde_json::Value =
        serde_json::from_slice(&real.stdout).unwrap_or_else(|e| {
            panic!(
                "brain diff repo --json must produce valid JSON on success, got {e}: {:?}",
                String::from_utf8_lossy(&real.stdout)
            )
        });
    assert_eq!(real_payload["repo"], "repo");
}

/// nw-524: `memory related` with a missing/typo'd uid used to exit 0 with an
/// empty `related: []`, the same shape as a present note with zero typed
/// relations -- a script branching on exit 2 could not tell "no relations"
/// from "no such note". Existence is now checked first via `lookup_note`,
/// the same not-found signal `note_get` already uses.
#[test]
fn memory_related_missing_uid_is_a_named_not_found() {
    let dir = tempfile::tempdir().unwrap();
    let vault_dir = dir.path().join("vault");
    let db_path = dir.path().join("mem.lbug");
    std::fs::create_dir_all(&vault_dir).unwrap();
    // Alpha SUPERSEDES Beta: Beta is a REAL note with no OUTGOING typed
    // relation, which is the counterweight case (present, zero neighbours).
    std::fs::write(
        vault_dir.join("Alpha.md"),
        "---\nsupersedes: [Beta]\n---\n# Alpha\n\nSee [[Beta]] for details.\n",
    )
    .unwrap();
    std::fs::write(
        vault_dir.join("Beta.md"),
        "# Beta\n\nSome content about beta.\n",
    )
    .unwrap();
    nestweaver_cmd()
        .args(["brain", "add"])
        .arg(&vault_dir)
        .args(["--db"])
        .arg(&db_path)
        .assert()
        .success();

    let missing = nestweaver_cmd()
        .args(["memory", "related", "note:does-not-exist", "--json", "--db"])
        .arg(&db_path)
        .output()
        .unwrap();
    assert_eq!(
        missing.status.code(),
        Some(2),
        "a uid absent from the graph must be exit 2 (not_found): {}",
        String::from_utf8_lossy(&missing.stderr)
    );
    let payload: serde_json::Value = serde_json::from_slice(&missing.stdout).unwrap_or_else(|e| {
        panic!(
            "memory related <missing uid> --json must write a not-found JSON envelope, \
                 got {e}: {:?}",
            String::from_utf8_lossy(&missing.stdout)
        )
    });
    assert_eq!(payload["error"], "not found");

    // Text mode (no --json): exit 2 with the not-found message on stderr,
    // stdout empty. Only --json was previously asserted.
    let missing_text = nestweaver_cmd()
        .args(["memory", "related", "note:does-not-exist", "--db"])
        .arg(&db_path)
        .output()
        .unwrap();
    assert_eq!(
        missing_text.status.code(),
        Some(2),
        "text mode must also be exit 2 (not_found): {}",
        String::from_utf8_lossy(&missing_text.stderr)
    );
    assert!(
        String::from_utf8_lossy(&missing_text.stdout)
            .trim()
            .is_empty(),
        "memory related's not-found text must not be on stdout: {:?}",
        String::from_utf8_lossy(&missing_text.stdout)
    );
    assert!(
        String::from_utf8_lossy(&missing_text.stderr).contains("not found"),
        "expected a not-found message on stderr: {:?}",
        String::from_utf8_lossy(&missing_text.stderr)
    );

    // Counterweight: a REAL note (Beta) with zero typed relations still
    // exits 0 with an honest empty list -- missing vs. empty stays
    // distinguishable by exit code alone.
    let search = nestweaver_cmd()
        .args(["brain", "search", "Beta", "--json", "--db"])
        .arg(&db_path)
        .output()
        .unwrap();
    let search_json: serde_json::Value = serde_json::from_slice(&search.stdout).unwrap();
    let beta_uid = search_json["results"]
        .as_array()
        .and_then(|rows| rows.iter().find(|r| r["title"] == "Beta"))
        .and_then(|r| r["uid"].as_str())
        .expect("Beta must be indexed")
        .to_string();

    let present = nestweaver_cmd()
        .args(["memory", "related", &beta_uid, "--json", "--db"])
        .arg(&db_path)
        .output()
        .unwrap();
    assert_eq!(
        present.status.code(),
        Some(0),
        "a present note with zero typed relations must still exit 0: {}",
        String::from_utf8_lossy(&present.stderr)
    );
    let present_json: serde_json::Value = serde_json::from_slice(&present.stdout).unwrap();
    assert_eq!(present_json["related"], serde_json::json!([]));
}

/// nw-481: `impact <substring>` used to be a bare `not_found` even when
/// `search` finds many hits for the same string, and the daemon route's text
/// "No symbol found" line printed on stdout instead of stderr. The shared
/// `did_you_mean_candidates` builder (landed with zero call sites) is now
/// wired into `tool_brain_impact`'s not-found response, and the text goes to
/// stderr on both CLI routes.
#[test]
fn impact_substring_not_found_carries_did_you_mean_and_text_goes_to_stderr() {
    let dir = tempfile::tempdir().unwrap();
    let repo_dir = dir.path().join("repo");
    let db_path = dir.path().join("test.lbug");
    std::fs::create_dir_all(&repo_dir).unwrap();
    std::fs::write(
        repo_dir.join("main.js"),
        "export function helperB(n) { return n + 1; }\n\
         export function helperC(n) { return n * 3; }\n",
    )
    .unwrap();
    nestweaver_cmd()
        .args(["index", "--repo"])
        .arg(&repo_dir)
        .arg("--db")
        .arg(&db_path)
        .assert()
        .success();

    // "helper" matches no symbol EXACTLY, but is a substring of both
    // helperB and helperC.
    let output = nestweaver_cmd()
        .args(["impact", "helper", "--json", "--db"])
        .arg(&db_path)
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2));
    let payload: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(payload["status"], "not_found");
    let candidates = payload["did_you_mean"]
        .as_array()
        .unwrap_or_else(|| panic!("expected a did_you_mean array, got: {payload}"));
    assert!(
        candidates.iter().any(|c| c == "helperB") && candidates.iter().any(|c| c == "helperC"),
        "did_you_mean must surface the substring matches search finds: {candidates:?}"
    );

    // Text mode: the not-found line must be on stderr, not stdout.
    let text = nestweaver_cmd()
        .args(["impact", "helper", "--db"])
        .arg(&db_path)
        .output()
        .unwrap();
    assert_eq!(text.status.code(), Some(2));
    assert!(
        String::from_utf8_lossy(&text.stdout).trim().is_empty(),
        "impact's not-found text must not be on stdout: {:?}",
        String::from_utf8_lossy(&text.stdout)
    );
    let text_stderr = String::from_utf8_lossy(&text.stderr);
    // Tightened rather than a bare `.contains("helper")`: pins the exact
    // not-found sentence AND that the did_you_mean suggestions render in
    // text mode too, not just under --json (review follow-up).
    assert!(
        text_stderr.contains("Symbol 'helper' not found."),
        "unexpected not-found text: {text_stderr:?}"
    );
    assert!(
        text_stderr.contains("Did you mean:")
            && text_stderr.contains("helperB")
            && text_stderr.contains("helperC"),
        "text mode must surface the same did_you_mean suggestions --json does: {text_stderr:?}"
    );

    // Counterweight: a UID query (contains ':') carries no did_you_mean key
    // at all -- `did_you_mean_candidates` refuses to substring-search symbol
    // names against a UID.
    let uid_miss = nestweaver_cmd()
        .args(["impact", "sym:repo:bogus:deadbeef:1", "--json", "--db"])
        .arg(&db_path)
        .output()
        .unwrap();
    let uid_payload: serde_json::Value = serde_json::from_slice(&uid_miss.stdout).unwrap();
    assert!(
        uid_payload.get("did_you_mean").is_none(),
        "a UID miss must carry no did_you_mean key: {uid_payload}"
    );
}

/// nw-587. The WAL move-aside recovery loses whatever the log held and the
/// main file did not. Simulated faithfully: snapshot the checkpointed database
/// while it holds only a code repo, publish a vault, then put the snapshot
/// back — the graph has lost the vault publication while every sidecar beside
/// it survives, which is exactly the state the runbook leaves. `brain list`
/// used to answer `No vaults indexed` with exit 0 and nothing else.
#[test]
fn wal_move_aside_that_drops_a_vault_is_disclosed_by_brain_list_and_status() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("brain.lbug");
    let repo_dir = dir.path().join("repo");
    let vault_dir = dir.path().join("lostvault");
    std::fs::create_dir_all(&repo_dir).unwrap();
    std::fs::create_dir_all(&vault_dir).unwrap();
    std::fs::write(repo_dir.join("main.js"), "function keptRepoFn() {}\n").unwrap();
    std::fs::write(vault_dir.join("note.md"), "# Lost note\n\nbody\n").unwrap();

    nestweaver_cmd()
        .args(["index", "--repo"])
        .arg(&repo_dir)
        .arg("--db")
        .arg(&db_path)
        .assert()
        .success();
    let checkpointed = dir.path().join("checkpointed.lbug");
    std::fs::copy(&db_path, &checkpointed).unwrap();
    assert!(
        !sidecar_path(&db_path, ".wal").exists(),
        "fixture assumes the repo index was fully checkpointed"
    );

    nestweaver_cmd()
        .args(["brain", "add"])
        .arg(&vault_dir)
        .arg("--db")
        .arg(&db_path)
        .assert()
        .success();

    let status_json = || {
        let output = nestweaver_cmd()
            .args(["brain", "status", "--json", "--db"])
            .arg(&db_path)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "brain status failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        serde_json::from_slice::<serde_json::Value>(&output.stdout).unwrap()
    };
    let missing_warnings = |status: &serde_json::Value| -> Vec<serde_json::Value> {
        status["warnings"]
            .as_array()
            .cloned()
            .unwrap_or_default()
            .into_iter()
            .filter(|w| w["kind"] == "vault_registration_missing")
            .collect()
    };

    // Counterweight: the healthy database lists its vault and reports nothing
    // missing.
    let healthy = status_json();
    assert_eq!(healthy["vault_count"], 1, "{healthy}");
    assert!(missing_warnings(&healthy).is_empty(), "{healthy}");
    let listed = nestweaver_cmd()
        .args(["brain", "list", "--db"])
        .arg(&db_path)
        .output()
        .unwrap();
    assert!(listed.status.success());
    assert!(String::from_utf8_lossy(&listed.stdout).contains("lostvault"));
    assert!(
        !String::from_utf8_lossy(&listed.stderr).contains("not in the graph"),
        "a healthy list must not warn: {}",
        String::from_utf8_lossy(&listed.stderr)
    );

    // The recovery: the graph falls back to its checkpointed state.
    std::fs::copy(&checkpointed, &db_path).unwrap();
    let _ = std::fs::remove_file(sidecar_path(&db_path, ".wal"));

    let listed = nestweaver_cmd()
        .args(["brain", "list", "--db"])
        .arg(&db_path)
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&listed.stdout);
    let stderr = String::from_utf8_lossy(&listed.stderr);
    assert!(stdout.contains("No vaults indexed"), "{stdout}");
    assert!(
        stderr.contains("vault 'lostvault'") && stderr.contains("not in the graph"),
        "brain list must name the dropped vault: {stderr}"
    );
    assert!(
        stderr.contains("nestweaver brain add") && stderr.contains("lostvault --db"),
        "brain list must print the re-add command: {stderr}"
    );

    let recovered = status_json();
    assert_eq!(recovered["vault_count"], 0, "{recovered}");
    assert_eq!(recovered["repo_count"], 1, "the repo survived: {recovered}");
    let missing = missing_warnings(&recovered);
    assert_eq!(missing.len(), 1, "{recovered}");
    assert_eq!(missing[0]["name"], "lostvault");
    let action = missing[0]["action"].as_str().unwrap();
    assert!(
        action.starts_with("nestweaver brain add ") && action.contains("lostvault"),
        "{action}"
    );

    let status_text = nestweaver_cmd()
        .args(["brain", "status", "--db"])
        .arg(&db_path)
        .output()
        .unwrap();
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&status_text.stdout),
        String::from_utf8_lossy(&status_text.stderr)
    );
    assert!(
        combined.contains("vault 'lostvault'") && combined.contains("nestweaver brain add"),
        "brain status text must name the dropped vault and its remedy: {combined}"
    );

    // Running the remedy clears the disclosure.
    nestweaver_cmd()
        .args(["brain", "add"])
        .arg(&vault_dir)
        .arg("--db")
        .arg(&db_path)
        .assert()
        .success();
    let restored = status_json();
    assert_eq!(restored["vault_count"], 1, "{restored}");
    assert!(missing_warnings(&restored).is_empty(), "{restored}");
}

/// nw-602. `index --with-trigrams` must leave `regex-search` answering from
/// the index — for EVERY shard search would distrust, not only the scopes a
/// writer enqueued. A shard stamped at a later graph generation than the store
/// now reports (the `.generation` sidecar went backwards) is in no outbox; the
/// refresh used to skip it and report success while every search scanned it
/// and told the user to rerun the very command that had skipped it.
#[test]
fn index_with_trigrams_leaves_regex_search_on_the_index() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("brain.lbug");
    let js = dir.path().join("js");
    let py = dir.path().join("py");
    std::fs::create_dir_all(&js).unwrap();
    std::fs::create_dir_all(&py).unwrap();
    std::fs::write(js.join("a.js"), "function bomFn() { return 1; }\n").unwrap();
    std::fs::write(py.join("b.py"), "def py_fn():\n    return 2\n").unwrap();

    let index = |repo: &std::path::Path, trigrams: &str| {
        nestweaver_cmd()
            .args(["index", "--repo"])
            .arg(repo)
            .arg("--db")
            .arg(&db_path)
            .arg(trigrams)
            .assert()
            .success();
    };
    let regex = || {
        let output = nestweaver_cmd()
            .args(["regex-search", "bomFn", "--json", "--db"])
            .arg(&db_path)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "regex-search failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        serde_json::from_slice::<serde_json::Value>(&output.stdout).unwrap()
    };
    let assert_on_index = |value: &serde_json::Value, when: &str| {
        assert_eq!(value["scanned_fallback"], false, "{when}: {value}");
        assert_eq!(value["stale_index"], false, "{when}: {value}");
        assert_eq!(value["dirty_scopes"], 0, "{when}: {value}");
        assert_eq!(value["ready_scopes"], 2, "{when}: {value}");
    };

    index(&js, "--with-trigrams");
    index(&py, "--with-trigrams");
    assert_on_index(&regex(), "after two --with-trigrams indexes");

    // Shards now carry a generation the store no longer reports.
    std::fs::write(sidecar_path(&db_path, ".generation"), "1").unwrap();
    let distrusted = regex();
    assert_eq!(distrusted["dirty_scopes"], 2, "{distrusted}");
    index(&js, "--with-trigrams");
    assert_on_index(&regex(), "after --with-trigrams repaired distrusted shards");

    // Counterweight: `--no-trigrams` leaves a changed scope disclosed.
    std::fs::write(js.join("a.js"), "function bomFn() { return 2; }\n").unwrap();
    index(&js, "--no-trigrams");
    let stale = regex();
    assert_eq!(stale["stale_index"], true, "{stale}");
    assert_eq!(stale["scanned_fallback"], true, "{stale}");
    assert_eq!(stale["dirty_scopes"], 1, "{stale}");
}

/// nw-587 review: with an unreadable registrations sidecar, `brain remove`
/// of a path the graph does not hold must still be the ordinary not-found
/// (exit 2), not an error raised by the registration lookup.
#[test]
fn brain_remove_with_an_unreadable_registration_sidecar_is_plain_not_found() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("brain.lbug");
    let repo_dir = dir.path().join("repo");
    let absent = dir.path().join("absent-vault");
    std::fs::create_dir_all(&repo_dir).unwrap();
    std::fs::create_dir_all(&absent).unwrap();
    std::fs::write(repo_dir.join("main.js"), "function f() {}\n").unwrap();
    nestweaver_cmd()
        .args(["index", "--repo"])
        .arg(&repo_dir)
        .arg("--db")
        .arg(&db_path)
        .assert()
        .success();
    std::fs::write(
        sidecar_path(&db_path, ".vault-registrations.json"),
        b"{not json",
    )
    .unwrap();

    nestweaver_cmd()
        .args(["brain", "remove"])
        .arg(&absent)
        .arg("--db")
        .arg(&db_path)
        .assert()
        .code(2)
        .stdout(contains("No vault found"));
}

/// nw-644: `summary --target X --token-budget <small>` answered
/// `total: 1, returned: 0, summaries: []` at exit 0. The sole hit is now
/// returned and the overrun is disclosed.
#[test]
fn summary_target_over_a_tight_budget_returns_the_hit_and_flags_the_overrun() {
    let dir = tempfile::tempdir().unwrap();
    let repo_dir = dir.path().join("repo");
    let db_path = dir.path().join("test.lbug");
    std::fs::create_dir_all(&repo_dir).unwrap();
    for name in ["alpha", "beta", "gamma"] {
        std::fs::write(
            repo_dir.join(format!("{name}.js")),
            format!("function {name}One(x) {{ return x; }}\nfunction {name}Two(y) {{ return {name}One(y); }}\n"),
        )
        .unwrap();
    }
    nestweaver_cmd()
        .args(["index", "--repo"])
        .arg(&repo_dir)
        .arg("--db")
        .arg(&db_path)
        .assert()
        .success();

    let summary = |extra: &[&str]| -> serde_json::Value {
        let output = nestweaver_cmd()
            .args([
                "summary",
                "--level",
                "file",
                "--json",
                "--token-budget",
                "1",
            ])
            .args(extra)
            .arg("--db")
            .arg(&db_path)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "stderr: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        serde_json::from_slice(&output.stdout).unwrap()
    };

    let targeted = summary(&["--target", "beta.js"]);
    assert_eq!(targeted["total"], 1, "{targeted}");
    assert_eq!(targeted["returned"], 1, "{targeted}");
    assert_eq!(targeted["summaries"].as_array().unwrap().len(), 1);
    assert_eq!(
        targeted["budget_exceeded_by_first_item"]["requested_tokens"], 1,
        "{targeted}"
    );

    // Counterweight: untargeted, the budget still cuts everything after the
    // first item.
    let untargeted = summary(&[]);
    assert_eq!(untargeted["total"], 3, "{untargeted}");
    assert_eq!(untargeted["returned"], 1, "{untargeted}");
    assert_eq!(untargeted["truncated_by_budget"], true, "{untargeted}");
}

/// nw-539: a found symbol with a nonexistent or unreadable `--root` exited 2
/// (TARGET NOT FOUND) with `not_found: []`. It is state, not a missing target:
/// exit 1 with a named `unreadable_root` diagnostic.
#[test]
fn read_symbols_unreadable_root_is_exit_1_not_a_missing_target() {
    let dir = tempfile::tempdir().unwrap();
    let repo_dir = dir.path().join("repo");
    let db_path = dir.path().join("test.lbug");
    std::fs::create_dir_all(&repo_dir).unwrap();
    std::fs::write(
        repo_dir.join("main.js"),
        "function nw539ReadTarget(name) { return name; }\n",
    )
    .unwrap();
    nestweaver_cmd()
        .args(["index", "--repo"])
        .arg(&repo_dir)
        .arg("--db")
        .arg(&db_path)
        .assert()
        .success();
    let read = |target: &str, root: Option<&std::path::Path>| {
        let mut cmd = nestweaver_cmd();
        cmd.args(["read-symbols", target, "--json", "--db"])
            .arg(&db_path)
            .current_dir(dir.path());
        if let Some(root) = root {
            cmd.arg("--root").arg(root);
        }
        let output = cmd.output().unwrap();
        let payload: serde_json::Value =
            serde_json::from_slice(&output.stdout).unwrap_or(serde_json::Value::Null);
        (output.status.code(), payload, output)
    };

    let missing = dir.path().join("does-not-exist");
    let (code, payload, output) = read("nw539ReadTarget", Some(&missing));
    assert_eq!(
        code,
        Some(1),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(payload["error"], "unreadable_root", "{payload}");
    assert_eq!(
        payload["unreadable_root"]["path"],
        missing.display().to_string()
    );
    assert!(
        String::from_utf8_lossy(&output.stderr).contains(&missing.display().to_string()),
        "stderr must name the root"
    );

    // Counterweight: an unresolved target is still exit 2, not_found populated.
    let (code, payload, _) = read("nw539NoSuchSymbolXYZ", Some(&missing));
    assert_eq!(code, Some(2), "{payload}");
    assert_eq!(payload["not_found"][0], "nw539NoSuchSymbolXYZ", "{payload}");

    // A READABLE --root outside every indexed repository and vault is now
    // refused before anything is read from it: the root decides which
    // directory symbol spans are read from, so an arbitrary one would read
    // lines of any host file at an indexed relative path. Still exit 1, and
    // the refusal names the root.
    let wrong_tree = dir.path().join("elsewhere");
    std::fs::create_dir_all(&wrong_tree).unwrap();
    std::fs::write(
        wrong_tree.join("main.js"),
        "function nw539ReadTarget() {}\n",
    )
    .unwrap();
    let (code, payload, output) = read("nw539ReadTarget", Some(&wrong_tree));
    assert_eq!(code, Some(1), "{payload}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("not inside an indexed repository")
            && stderr.contains(&wrong_tree.display().to_string()),
        "{stderr}"
    );
    // nw-706: a readable root INSIDE the indexed repository that holds none
    // of its files (the wrong subtree) keeps its own reason.
    let wrong_subtree = repo_dir.join("empty");
    std::fs::create_dir_all(&wrong_subtree).unwrap();
    let (code, payload, _) = read("nw539ReadTarget", Some(&wrong_subtree));
    assert_eq!(code, Some(1), "{payload}");
    assert_eq!(payload["error"], "unreadable_root", "{payload}");
    assert_eq!(
        payload["unreadable_root"]["reason"], "no indexed file readable under it",
        "{payload}"
    );
    // Counterweight: the right tree passed explicitly still reads.
    let (code, payload, _) = read("nw539ReadTarget", Some(&repo_dir));
    assert_eq!(code, Some(0), "{payload}");

    // Counterweight: an omitted --root still reads from the recorded root.
    let (code, payload, _) = read("nw539ReadTarget", None);
    assert_eq!(code, Some(0), "{payload}");
    assert_eq!(payload["symbols"][0]["body_available"], true, "{payload}");

    // An existing but unreadable directory is the same state.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let locked = dir.path().join("locked");
        std::fs::create_dir(&locked).unwrap();
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
        if std::fs::read_dir(&locked).is_err() {
            let (code, payload, _) = read("nw539ReadTarget", Some(&locked));
            assert_eq!(code, Some(1), "{payload}");
            assert_eq!(payload["error"], "unreadable_root", "{payload}");
        }
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
}

/// nw-656: `mcp --config <invalid>` died before JSON-RPC (exit 1, empty
/// stdout). The client's `initialize` is now answered with a JSON-RPC error
/// naming the file and the parse error, then the process exits.
#[test]
fn mcp_invalid_config_answers_initialize_with_a_jsonrpc_error() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("brain.lbug");
    let bad = dir.path().join("bad.toml");
    std::fs::write(&bad, "x = [[[\n").unwrap();
    let initialize = "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{\"protocolVersion\":\"2024-11-05\",\"capabilities\":{},\"clientInfo\":{\"name\":\"t\",\"version\":\"1\"}}}\n";
    let output = nestweaver_cmd()
        .args(["mcp", "--db"])
        .arg(&db)
        .arg("--config")
        .arg(&bad)
        .write_stdin(initialize)
        .output()
        .unwrap();
    assert!(!output.status.success());
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert_eq!(stdout.lines().count(), 1, "stdout: {stdout}");
    let frame: serde_json::Value = serde_json::from_str(stdout.trim()).unwrap();
    assert_eq!(frame["jsonrpc"], "2.0");
    assert_eq!(frame["id"], 1, "{frame}");
    let message = frame["error"]["message"].as_str().unwrap();
    assert!(
        message.contains("bad.toml"),
        "must name the file: {message}"
    );
    assert!(
        message.contains("TOML parse error"),
        "must name the cause: {message}"
    );

    // Review M2: the cause is on stderr BEFORE the process waits for a
    // request -- read while stdin is still open and silent.
    {
        use std::io::BufRead;
        let mut child = std::process::Command::new(assert_cmd::cargo::cargo_bin("nestweaver"))
            .env("NESTWEAVER_NO_DAEMON", "1")
            .env("NESTWEAVER_ALLOW_NO_DAEMON", "1")
            .args(["mcp", "--db"])
            .arg(&db)
            .arg("--config")
            .arg(&bad)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let started = std::time::Instant::now();
        let mut stderr = std::io::BufReader::new(child.stderr.take().unwrap());
        let mut first = String::new();
        stderr.read_line(&mut first).unwrap();
        assert!(first.contains("bad.toml"), "first stderr line: {first}");
        assert!(
            started.elapsed() < std::time::Duration::from_secs(20),
            "the cause must be printed before the bounded wait"
        );
        drop(child.stdin.take());
        let status = child.wait().unwrap();
        assert_eq!(status.code(), Some(1));
    }

    // Counterweight: a valid config boots and serves tools/list unchanged.
    let good =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("examples/minimal-instance.toml");
    drop(nestweaver_store::GraphStore::open_or_create(&db).unwrap());
    let output = nestweaver_cmd()
        .args(["mcp", "--db"])
        .arg(&db)
        .arg("--config")
        .arg(&good)
        .write_stdin(concat!(
            "{\"jsonrpc\":\"2.0\",\"id\":0,\"method\":\"initialize\",\"params\":{\"protocolVersion\":\"2024-11-05\",\"capabilities\":{},\"clientInfo\":{\"name\":\"t\",\"version\":\"1\"}}}\n",
            "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"tools/list\"}\n"
        ))
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8(output.stdout).unwrap();
    let frame: serde_json::Value = stdout
        .lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .find(|frame| frame["id"] == 1)
        .unwrap_or_else(|| panic!("no tools/list frame in: {stdout}"));
    assert!(
        !frame["result"]["tools"].as_array().unwrap().is_empty(),
        "{frame}"
    );
}

/// nw-1085 counterweight: the stdio MCP arm looks for a verified replica
/// before refusing an anchor with no database file. With no replica and no
/// file it must still answer the client's request with the typed
/// `database not found` error, create no file and start no daemon.
///
/// Route: the daemon route on every build (the no-daemon variables are
/// removed), so the replica probe runs and finds no endpoint.
#[test]
fn mcp_on_a_missing_database_without_a_replica_refuses_and_starts_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("missing.lbug");
    let instance = nestweaver_daemon::lifecycle::instance_id_from_db_path(&db);
    let initialize = "{\"jsonrpc\":\"2.0\",\"id\":7,\"method\":\"initialize\",\"params\":{\"protocolVersion\":\"2024-11-05\",\"capabilities\":{},\"clientInfo\":{\"name\":\"t\",\"version\":\"1\"}}}\n";
    let output = nestweaver_cmd()
        .env_remove("NESTWEAVER_NO_DAEMON")
        .env_remove("NESTWEAVER_ALLOW_NO_DAEMON")
        .args(["mcp", "--db"])
        .arg(&db)
        .write_stdin(initialize)
        .output()
        .unwrap();
    assert!(!output.status.success());
    let stdout = String::from_utf8(output.stdout).unwrap();
    let frame: serde_json::Value = serde_json::from_str(stdout.lines().next().unwrap()).unwrap();
    assert_eq!(frame["id"], 7, "{frame}");
    assert!(
        frame["error"]["message"]
            .as_str()
            .unwrap()
            .contains("database not found"),
        "{frame}"
    );
    assert!(!db.exists(), "no database may be created");
    assert!(
        !nestweaver_daemon::lifecycle::pidfile_path(&instance).exists(),
        "no daemon may be started"
    );
    assert!(
        nestweaver_daemon::lifecycle::daemon_socket_candidates(&instance)
            .iter()
            .all(|path| !path.exists())
    );
}

/// nw-612: a stdio `mcp` session that sends `tools/list` before `initialize`
/// gets JSON-RPC -32600, and the same session still serves `tools/list` once
/// `initialize` has succeeded.
///
/// Route: this local build serves `mcp` through a sandboxed daemon
/// (`run_stdio_server_daemon` in `nestweaver-mcp`); the `ci-direct-tests`
/// build takes the direct stdio server (`run_stdio_server`). Both wrap
/// dispatch in `InitGate::run`, so deleting that wrapper on either route
/// makes the first reply a tool list instead of an error and fails this test
/// (confirmed locally on the daemon route). The hybrid route used when an
/// upstream is configured (`src/cli/daemon_rpc.rs`) needs an upstream and is
/// not covered here.
#[test]
fn mcp_refuses_tools_list_before_initialize_with_a_jsonrpc_error() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("brain.lbug");
    drop(nestweaver_store::GraphStore::open_or_create(&db).unwrap());
    let output = nestweaver_cmd()
        .args(["mcp", "--db"])
        .arg(&db)
        .write_stdin(concat!(
            "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"tools/list\"}\n",
            "{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"initialize\",\"params\":{\"protocolVersion\":\"2024-11-05\",\"capabilities\":{},\"clientInfo\":{\"name\":\"t\",\"version\":\"1\"}}}\n",
            "{\"jsonrpc\":\"2.0\",\"id\":3,\"method\":\"tools/list\"}\n"
        ))
        .timeout(std::time::Duration::from_secs(120))
        .output()
        .unwrap();
    let stdout = String::from_utf8(output.stdout).unwrap();
    let frame = |id: u64| -> serde_json::Value {
        stdout
            .lines()
            .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
            .find(|frame| frame["id"] == id)
            .unwrap_or_else(|| {
                panic!(
                    "no frame with id {id} in: {stdout} / stderr {}",
                    String::from_utf8_lossy(&output.stderr)
                )
            })
    };
    assert_eq!(frame(1)["error"]["code"], -32600, "{stdout}");
    assert!(frame(1)["result"].is_null(), "{stdout}");
    assert!(frame(2)["error"].is_null(), "{stdout}");
    assert!(
        !frame(3)["result"]["tools"].as_array().unwrap().is_empty(),
        "{stdout}"
    );
}

/// nw-196, direct route: the same `--json` rows and `--fail-on-skip` rule as
/// the daemon route, built from the engine's skip rows.
#[test]
fn brain_refresh_json_and_fail_on_skip_on_the_direct_route() {
    let dir = tempfile::tempdir().unwrap();
    let vault = dir.path().join("vault");
    let db_path = dir.path().join("brain.lbug");
    std::fs::create_dir_all(&vault).unwrap();
    std::fs::write(vault.join("note.md"), "# Note\nkept\n").unwrap();
    std::fs::write(vault.join(".brainignore"), "secret.md\n").unwrap();
    std::fs::write(vault.join("secret.md"), "# Secret\nexcluded on purpose\n").unwrap();
    std::fs::write(
        vault.join("big.md"),
        format!("# Big\n{}\n", "x".repeat(1024 * 1024 + 16)),
    )
    .unwrap();
    nestweaver_cmd()
        .args(["brain", "add"])
        .arg(&vault)
        .arg("--db")
        .arg(&db_path)
        .assert()
        .success();
    let refresh = |extra: &[&str]| {
        nestweaver_cmd()
            .args(["brain", "refresh"])
            .arg(&vault)
            .arg("--db")
            .arg(&db_path)
            .args(extra)
            .output()
            .unwrap()
    };

    let output = refresh(&["--json", "--fail-on-skip"]);
    assert_eq!(
        output.status.code(),
        Some(1),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let payload: serde_json::Value = serde_json::from_slice(&output.stdout)
        .unwrap_or_else(|e| panic!("stdout must be one JSON document ({e}): {output:?}"));
    let rows = payload["skipped_files"].as_array().unwrap();
    let flag = |name: &str| {
        rows.iter()
            .find(|row| row["path"].as_str().is_some_and(|p| p.ends_with(name)))
            .map(|row| row["excluded_by_request"].clone())
            .unwrap_or_else(|| panic!("no skip row for {name}: {payload}"))
    };
    assert_eq!(flag("secret.md"), true);
    assert_eq!(flag("big.md"), false);

    std::fs::remove_file(vault.join("big.md")).unwrap();
    let output = refresh(&["--fail-on-skip"]);
    assert_eq!(
        output.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

// ── nw-972: `--json` on brain add / remove / reindex-search and
// detect-implicit-projects ───────────────────────────────────────────────────

/// Parse stdout as exactly one JSON document (no prose before or after it).
fn one_json_document(output: &std::process::Output) -> serde_json::Value {
    let stdout = String::from_utf8_lossy(&output.stdout);
    serde_json::from_str(stdout.trim()).unwrap_or_else(|e| {
        panic!(
            "stdout must be exactly one JSON document ({e}): stdout={stdout} stderr={}",
            String::from_utf8_lossy(&output.stderr)
        )
    })
}

/// Two notes, one `.brainignore`d file.
fn write_json_test_vault(vault: &std::path::Path) {
    std::fs::create_dir_all(vault).unwrap();
    std::fs::write(vault.join("one.md"), "# One\nalpha\n").unwrap();
    std::fs::write(vault.join("two.md"), "# Two\nbeta\n").unwrap();
    std::fs::write(vault.join(".brainignore"), "secret.md\n").unwrap();
    std::fs::write(vault.join("secret.md"), "# Secret\nexcluded\n").unwrap();
}

fn assert_brain_add_json_shape(payload: &serde_json::Value) {
    assert_eq!(payload["mode"], "full", "{payload}");
    assert!(payload["vault"].is_string(), "{payload}");
    assert!(payload["coverage_status"].is_string(), "{payload}");
    assert!(payload["skipped_count"].as_u64().unwrap() >= 1, "{payload}");
    assert!(
        payload["excluded_by_request_count"].as_u64().unwrap() >= 1,
        "{payload}"
    );
    assert!(payload["frontmatter_unparsed"].is_array(), "{payload}");
    assert!(payload["message"].is_string(), "{payload}");
    let rows = payload["skipped_files"].as_array().unwrap();
    let secret = rows
        .iter()
        .find(|row| {
            row["path"]
                .as_str()
                .is_some_and(|p| p.ends_with("secret.md"))
        })
        .unwrap_or_else(|| panic!("no skip row for secret.md: {payload}"));
    assert_eq!(secret["excluded_by_request"], true, "{payload}");
}

#[test]
fn brain_add_json_matches_refresh_json_shape() {
    let dir = tempfile::tempdir().unwrap();
    let vault = dir.path().join("vault");
    let db = dir.path().join("brain.lbug");
    write_json_test_vault(&vault);

    let output = nestweaver_cmd()
        .args(["brain", "add"])
        .arg(&vault)
        .arg("--db")
        .arg(&db)
        .arg("--json")
        .output()
        .unwrap();
    assert_eq!(
        output.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout).to_string();
    assert!(
        !stdout.contains("Indexed vault") && !stdout.contains("Tantivy"),
        "no prose on stdout under --json: {stdout}"
    );
    let payload = one_json_document(&output);
    assert_brain_add_json_shape(&payload);

    // Same keys as `brain refresh --json` for the same vault.
    let refresh = nestweaver_cmd()
        .args(["brain", "refresh"])
        .arg(&vault)
        .arg("--db")
        .arg(&db)
        .arg("--json")
        .output()
        .unwrap();
    let refresh_payload = one_json_document(&refresh);
    let keys = |value: &serde_json::Value| {
        value
            .as_object()
            .unwrap()
            .keys()
            .cloned()
            .collect::<std::collections::BTreeSet<_>>()
    };
    assert_eq!(keys(&payload), keys(&refresh_payload));
}

#[test]
fn brain_add_json_through_the_daemon_matches_the_direct_shape() {
    let fixture = ExistingDbCliFixture::new();
    let vault = fixture.db.parent().unwrap().join("vault");
    write_json_test_vault(&vault);
    let output = fixture
        .command()
        .args(["brain", "add"])
        .arg(&vault)
        .arg("--db")
        .arg(&fixture.db)
        .arg("--json")
        .timeout(std::time::Duration::from_secs(120))
        .output()
        .unwrap();
    assert_eq!(
        output.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_brain_add_json_shape(&one_json_document(&output));
}

/// nw-1063: a vault registered as `two-d` and re-added or refreshed through a
/// symlinked path WITHOUT `--name` keeps its stored name, and `--json` must
/// report that stored name, not the final component of the path given.
fn assert_json_reports_stored_vault_name(
    command: impl Fn() -> Command,
    db: &std::path::Path,
    link: &std::path::Path,
    vault: &std::path::Path,
) {
    let run = |args: &[&str]| {
        command()
            .args(args)
            .arg(link)
            .arg("--db")
            .arg(db)
            .arg("--json")
            .timeout(std::time::Duration::from_secs(120))
            .output()
            .unwrap()
    };
    let register = command()
        .args(["brain", "add"])
        .arg(vault)
        .args(["--name", "two-d", "--db"])
        .arg(db)
        .timeout(std::time::Duration::from_secs(120))
        .output()
        .unwrap();
    assert!(
        register.status.success(),
        "{}",
        String::from_utf8_lossy(&register.stderr)
    );
    for args in [&["brain", "add"][..], &["brain", "refresh"][..]] {
        let output = run(args);
        assert_eq!(
            output.status.code(),
            Some(0),
            "{args:?} stderr: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let payload = one_json_document(&output);
        assert_eq!(payload["vault"], "two-d", "{args:?}: {payload}");
    }
    // The incremental refresh is a separate daemon RPC and a separate engine
    // call; it shares the JSON builder and must agree.
    let output = command()
        .args(["brain", "refresh"])
        .arg(link)
        .args(["--since", "2020-01-02T00:00:00Z", "--db"])
        .arg(db)
        .arg("--json")
        .timeout(std::time::Duration::from_secs(120))
        .output()
        .unwrap();
    assert_eq!(
        output.status.code(),
        Some(0),
        "--since stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let payload = one_json_document(&output);
    assert_eq!(payload["vault"], "two-d", "--since: {payload}");
    // The registered name, as `brain list` shows it.
    let list = command()
        .args(["brain", "list", "--json", "--db"])
        .arg(db)
        .timeout(std::time::Duration::from_secs(120))
        .output()
        .unwrap();
    let vaults: serde_json::Value = serde_json::from_slice(&list.stdout).unwrap();
    let rows = vaults
        .as_array()
        .or_else(|| vaults["vaults"].as_array())
        .unwrap();
    assert_eq!(rows.len(), 1, "{vaults}");
    assert_eq!(rows[0]["name"], payload["vault"], "{vaults}");
    assert_eq!(rows[0]["name"], "two-d", "{vaults}");
}

/// Route: the daemon route locally and the direct route only in
/// `ci-direct-tests` builds; the direct-refresh arm is pinned by the
/// `ci-direct-tests` run alone.
#[cfg(unix)]
#[test]
fn brain_add_and_refresh_json_report_the_stored_vault_name_on_the_direct_route() {
    let dir = tempfile::tempdir().unwrap();
    let vault = dir.path().join("vault2");
    let link = dir.path().join("vault2-link");
    let db = dir.path().join("brain.lbug");
    write_json_test_vault(&vault);
    std::os::unix::fs::symlink(&vault, &link).unwrap();
    assert_json_reports_stored_vault_name(nestweaver_cmd, &db, &link, &vault);
}

#[cfg(unix)]
#[test]
fn brain_add_and_refresh_json_report_the_stored_vault_name_through_the_daemon() {
    let fixture = ExistingDbCliFixture::new();
    let root = fixture.db.parent().unwrap();
    let vault = root.join("vault2");
    let link = root.join("vault2-link");
    write_json_test_vault(&vault);
    std::os::unix::fs::symlink(&vault, &link).unwrap();
    assert_json_reports_stored_vault_name(|| fixture.command(), &fixture.db, &link, &vault);
}

#[test]
fn daemon_route_brain_remove_json_reports_counts_and_not_found() {
    let fixture = ExistingDbCliFixture::new();
    let vault = fixture.db.parent().unwrap().join("vault");
    write_json_test_vault(&vault);
    fixture
        .command()
        .args(["brain", "add"])
        .arg(&vault)
        .arg("--db")
        .arg(&fixture.db)
        .timeout(std::time::Duration::from_secs(120))
        .assert()
        .success();

    let remove = || {
        fixture
            .command()
            .args(["brain", "remove"])
            .arg(&vault)
            .arg("--db")
            .arg(&fixture.db)
            .arg("--json")
            .timeout(std::time::Duration::from_secs(120))
            .output()
            .unwrap()
    };
    let first = remove();
    assert_eq!(
        first.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&first.stderr)
    );
    let payload = one_json_document(&first);
    assert_eq!(payload["status"], "removed", "{payload}");
    assert_eq!(payload["vault"], "vault", "{payload}");
    assert_eq!(payload["rows_cleaned"], 1, "{payload}");
    assert_eq!(payload["notes_dropped"], 2, "{payload}");
    assert_eq!(payload["search_index_rebuilt"], true, "{payload}");
    assert_eq!(payload["reconciliation_failures"], serde_json::json!([]));
    assert_eq!(payload["forgotten_registrations"], 0, "{payload}");
    assert!(payload["path"].is_string(), "{payload}");

    let second = remove();
    assert_eq!(second.status.code(), Some(2));
    let payload = one_json_document(&second);
    assert_eq!(payload["error"], "not found", "{payload}");
    assert_eq!(payload["status"], "not_found", "{payload}");
    assert!(payload["path"].is_string(), "{payload}");
    assert!(payload["message"].is_string(), "{payload}");
}

#[test]
fn brain_remove_json_not_found_on_the_direct_route() {
    let dir = tempfile::tempdir().unwrap();
    let vault = dir.path().join("vault");
    let db = dir.path().join("brain.lbug");
    write_json_test_vault(&vault);
    nestweaver_cmd()
        .args(["brain", "add"])
        .arg(&vault)
        .arg("--db")
        .arg(&db)
        .assert()
        .success();
    let absent = dir.path().join("absent");
    std::fs::create_dir_all(&absent).unwrap();
    let output = nestweaver_cmd()
        .args(["brain", "remove"])
        .arg(&absent)
        .arg("--db")
        .arg(&db)
        .arg("--json")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2));
    let payload = one_json_document(&output);
    assert_eq!(payload["status"], "not_found", "{payload}");
    assert_eq!(payload["error"], "not found", "{payload}");
    // The message lives in the JSON document only, not duplicated on stderr.
    assert!(
        !String::from_utf8_lossy(&output.stderr).contains("No vault found"),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn brain_reindex_search_json_reports_document_count() {
    let dir = tempfile::tempdir().unwrap();
    let vault = dir.path().join("vault");
    let db = dir.path().join("brain.lbug");
    write_json_test_vault(&vault);
    nestweaver_cmd()
        .args(["brain", "add"])
        .arg(&vault)
        .arg("--db")
        .arg(&db)
        .assert()
        .success();
    let output = nestweaver_cmd()
        .args(["brain", "reindex-search", "--json", "--db"])
        .arg(&db)
        .output()
        .unwrap();
    assert_eq!(
        output.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let payload = one_json_document(&output);
    assert!(payload["document_count"].as_u64().unwrap() > 0, "{payload}");
    assert!(payload["sidecar"].is_string(), "{payload}");
    // The route depends on the build (direct under `ci-direct-tests`, a
    // sandboxed daemon otherwise); either is a correct answer here.
    assert!(
        matches!(payload["route"].as_str(), Some("direct" | "daemon")),
        "{payload}"
    );
}

#[test]
fn daemon_route_brain_reindex_search_json() {
    let fixture = ExistingDbCliFixture::new();
    let vault = fixture.db.parent().unwrap().join("vault");
    write_json_test_vault(&vault);
    fixture
        .command()
        .args(["brain", "add"])
        .arg(&vault)
        .arg("--db")
        .arg(&fixture.db)
        .timeout(std::time::Duration::from_secs(120))
        .assert()
        .success();
    let output = fixture
        .command()
        .args(["brain", "reindex-search", "--json", "--db"])
        .arg(&fixture.db)
        .timeout(std::time::Duration::from_secs(120))
        .output()
        .unwrap();
    assert_eq!(
        output.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let payload = one_json_document(&output);
    assert!(payload["document_count"].as_u64().unwrap() > 0, "{payload}");
    assert_eq!(payload["route"], "daemon", "{payload}");
}

fn write_implicit_project_vault(vault: &std::path::Path) {
    std::fs::create_dir_all(vault.join("Workspaces/A")).unwrap();
    std::fs::write(vault.join("Workspaces/A/A.md"), "# A\n").unwrap();
    std::fs::create_dir_all(vault.join("Workspaces/B")).unwrap();
    std::fs::write(vault.join("Workspaces/B/Intro.md"), "# B\n").unwrap();
}

fn assert_detect_json_shape(payload: &serde_json::Value, dry_run: bool) {
    assert_eq!(payload["dry_run"], dry_run, "{payload}");
    assert_eq!(payload["projects"], serde_json::json!(["A"]), "{payload}");
    assert!(
        payload["publication"]["disposition"].is_string(),
        "{payload}"
    );
    assert!(payload["publication"]["warnings"].is_array(), "{payload}");
    assert!(payload["skipped_symlink"].is_array(), "{payload}");
    let skipped = payload["skipped_missing_entry"].as_array().unwrap();
    if dry_run {
        assert_eq!(skipped.len(), 1, "{payload}");
        assert_eq!(skipped[0]["folder"], "Workspaces/B", "{payload}");
        assert_eq!(
            skipped[0]["entry_notes"],
            serde_json::json!(["B.md", "_Overview.md"]),
            "{payload}"
        );
    }
}

#[test]
fn detect_implicit_projects_json_dry_run_and_apply_on_the_direct_route() {
    let dir = tempfile::tempdir().unwrap();
    let vault = dir.path().join("vault");
    let db = dir.path().join("brain.lbug");
    write_implicit_project_vault(&vault);
    nestweaver_store::GraphStore::open_or_create(&db).unwrap();
    for dry_run in [true, false] {
        let mut command = nestweaver_cmd();
        command.arg("detect-implicit-projects");
        if dry_run {
            command.arg("--dry-run");
        }
        let output = command
            .arg("--json")
            .arg("--vault")
            .arg(&vault)
            .arg("--db")
            .arg(&db)
            .output()
            .unwrap();
        assert_eq!(
            output.status.code(),
            Some(0),
            "stderr: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_detect_json_shape(&one_json_document(&output), dry_run);
    }
}

#[test]
fn detect_implicit_projects_json_empty_vault_is_an_object_not_prose() {
    let dir = tempfile::tempdir().unwrap();
    let vault = dir.path().join("vault");
    let db = dir.path().join("brain.lbug");
    std::fs::create_dir_all(&vault).unwrap();
    nestweaver_store::GraphStore::open_or_create(&db).unwrap();
    let output = nestweaver_cmd()
        .args(["detect-implicit-projects", "--dry-run", "--json", "--vault"])
        .arg(&vault)
        .arg("--db")
        .arg(&db)
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(0));
    let payload = one_json_document(&output);
    assert_eq!(payload["projects"], serde_json::json!([]), "{payload}");
    assert_eq!(payload["dry_run"], true, "{payload}");
}

#[test]
fn daemon_route_detect_implicit_projects_json() {
    let fixture = ExistingDbCliFixture::new();
    let vault = fixture.db.parent().unwrap().join("vault");
    write_implicit_project_vault(&vault);
    nestweaver_store::GraphStore::open_or_create(&fixture.db).unwrap();
    fixture
        .command()
        .args(["daemon", "--db"])
        .arg(&fixture.db)
        .arg("start")
        .assert()
        .success();
    for dry_run in [true, false] {
        let mut command = fixture.command();
        command.arg("detect-implicit-projects");
        if dry_run {
            command.arg("--dry-run");
        }
        let output = command
            .arg("--json")
            .arg("--vault")
            .arg(&vault)
            .arg("--db")
            .arg(&fixture.db)
            .timeout(std::time::Duration::from_secs(60))
            .output()
            .unwrap();
        assert_eq!(
            output.status.code(),
            Some(0),
            "stderr: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_detect_json_shape(&one_json_document(&output), dry_run);
    }
}

/// nw-7b1h: a running daemon answers `brain status` even after its persisted
/// config stops validating. The CLI warns with a structured entry in the
/// daemon's own `warnings` array (JSON) or on stderr (text), and keeps every
/// warning the daemon sent. An explicit `--config` stays strict.
#[test]
fn brain_status_with_an_unusable_persisted_config_warns_and_keeps_daemon_warnings() {
    let fixture = ExistingDbCliFixture::new();
    nestweaver_store::GraphStore::open_or_create(&fixture.db).unwrap();
    fixture
        .command()
        .args(["daemon", "--db"])
        .arg(&fixture.db)
        .args(["start", "--config"])
        .arg(&fixture.config)
        .timeout(std::time::Duration::from_secs(60))
        .assert()
        .success();
    let config_name = fixture
        .config
        .file_name()
        .unwrap()
        .to_string_lossy()
        .into_owned();
    std::fs::write(&fixture.config, "this is = [not valid toml\n").unwrap();

    let output = fixture
        .command()
        .args(["brain", "status", "--json", "--db"])
        .arg(&fixture.db)
        .timeout(std::time::Duration::from_secs(60))
        .output()
        .unwrap();
    assert_eq!(
        output.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let payload = one_json_document(&output);
    let warnings = payload["warnings"]
        .as_array()
        .unwrap_or_else(|| panic!("warnings must be an array: {payload}"));
    assert!(
        warnings.iter().all(serde_json::Value::is_object),
        "every warning keeps the daemon's object schema: {payload}"
    );
    let warning = warnings
        .iter()
        .find(|warning| warning["kind"] == "persisted_config_unusable")
        .unwrap_or_else(|| panic!("no persisted_config_unusable warning: {payload}"));
    let text = warning["warning"].as_str().unwrap();
    assert!(text.contains(&config_name), "{warning}");
    assert!(
        warning["action"].as_str().unwrap().contains("--reset"),
        "{warning}"
    );

    let output = fixture
        .command()
        .args(["brain", "status", "--db"])
        .arg(&fixture.db)
        .timeout(std::time::Duration::from_secs(60))
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(0), "stderr: {stderr}");
    assert!(
        stderr.contains(&config_name) && stderr.contains("--reset"),
        "the text-mode warning belongs on stderr: {stderr}"
    );
    assert!(
        !stdout.contains("persisted daemon config"),
        "the warning must not be on stdout: {stdout}"
    );

    // Counterweight: an explicit --config is the caller's intent and fails.
    let output = fixture
        .command()
        .args(["brain", "status", "--json", "--config"])
        .arg(&fixture.config)
        .arg("--db")
        .arg(&fixture.db)
        .timeout(std::time::Duration::from_secs(60))
        .output()
        .unwrap();
    assert_ne!(
        output.status.code(),
        Some(0),
        "stdout: {}",
        String::from_utf8_lossy(&output.stdout)
    );
}

// ── Storage-engine cutover (LadybugDB 0.21) ─────────────────────────────────
//
// LadybugDB 0.21 changed how text keys are hashed and kept the same storage
// version, so the engine opens an older file without complaint and then
// silently misses lookups on non-ASCII keys. NestWeaver refuses such a file
// BEFORE the engine opens it, prints `nestweaver::db_rebuild_required` with one
// rebuild command, exits 1, and changes no byte on disk.

/// Every regular file under `dir`, with its bytes.
fn engine_cutover_tree_bytes(
    dir: &std::path::Path,
) -> std::collections::BTreeMap<std::path::PathBuf, Vec<u8>> {
    let mut out = std::collections::BTreeMap::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in std::fs::read_dir(&dir).unwrap().flatten() {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else {
                out.insert(path.clone(), std::fs::read(&path).unwrap());
            }
        }
    }
    out
}

/// Turn a database this build created into the shape every pre-cutover
/// release left behind: no engine-format `Meta` row and no
/// `<db>.engine-format` sidecar. (This build cannot run the old engine; the
/// refusal never reads anything the old engine would have written differently.)
fn make_pre_cutover(db: &std::path::Path) {
    {
        let store = nestweaver_store::GraphStore::open(db).unwrap();
        let conn = store.begin_transaction().unwrap();
        conn.query(&format!(
            "MATCH (m:Meta) WHERE m.key = '{}' DELETE m",
            nestweaver_store::engine_format::ENGINE_FORMAT_META_KEY
        ))
        .unwrap();
        store.commit_transaction(&conn).unwrap();
        drop(conn);
        store.checkpoint().unwrap();
    }
    std::fs::remove_file(nestweaver_store::engine_format::sidecar_path(db)).unwrap();
    for suffix in [".wal", ".wal.checkpoint", ".shadow"] {
        assert!(
            !std::path::PathBuf::from(format!("{}{suffix}", db.display())).exists(),
            "fixture left {suffix} debris"
        );
    }
}

/// A database LadybugDB 0.20.4 itself wrote (`testdata/lbug-0.20.4/`, built by
/// the generator beside it), with NestWeaver's schema, an identity, and a
/// repository and symbols whose keys are not ASCII: the case the 0.21 hash
/// change breaks. Unpacked as `<dir>/brain.lbug` (plus its log, if any).
fn old_engine_db(dir: &std::path::Path, fixture: &str) -> std::path::PathBuf {
    let source = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("testdata/lbug-0.20.4");
    let db = dir.join("brain.lbug");
    for suffix in ["", ".wal"] {
        let packed = source.join(format!("{fixture}{suffix}.zst"));
        if !packed.exists() {
            continue;
        }
        let mut decoder =
            nestweaver_store::zstd::Decoder::new(std::fs::File::open(&packed).unwrap()).unwrap();
        let mut out = std::fs::File::create(format!("{}{suffix}", db.display())).unwrap();
        std::io::copy(&mut decoder, &mut out).unwrap();
    }
    db
}

fn pre_cutover_db(dir: &std::path::Path) -> std::path::PathBuf {
    old_engine_db(dir, "pre-cutover.lbug")
}

#[test]
fn rebuild_refusal_keeps_reason_phrase_in_database_path() {
    let root = tempfile::tempdir().unwrap();
    let dir = std::fs::canonicalize(root.path())
        .unwrap()
        .join("test has no engine-format marker and has crash debris beside it");
    std::fs::create_dir(&dir).unwrap();
    let db = dir.join("graph.lbug");
    let shadow = dir.join("graph.lbug.shadow");
    std::fs::write(&db, b"LBUGbenign placeholder").unwrap();
    std::fs::write(&shadow, b"benign sidecar").unwrap();
    for args in [
        &["list-repos", "--json"][..],
        &["embed", "--local"][..],
        &["ui", "--no-open", "--port", "0"][..],
    ] {
        let output = qa_isolated_cmd(root.path())
            .env_remove("NESTWEAVER_NO_DAEMON")
            .env_remove("NESTWEAVER_ALLOW_NO_DAEMON")
            .args(args)
            .arg("--db")
            .arg(&db)
            .output()
            .unwrap();
        let combined = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(output.status.code(), Some(1), "{args:?}: {combined}");
        assert!(
            combined.contains("nestweaver::db_rebuild_required"),
            "{args:?}: {combined}"
        );
        assert!(
            combined.contains(&db.display().to_string()),
            "{args:?}: {combined}"
        );
        assert!(
            combined.contains(&format!("'{}'", dir.join("graph-rebuilt.lbug").display())),
            "{args:?}: {combined}"
        );
        if args.contains(&"--json") {
            let diagnostic: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
            assert_eq!(diagnostic["code"], "nestweaver::db_rebuild_required");
            assert!(
                diagnostic["message"]
                    .as_str()
                    .unwrap()
                    .ends_with(db.to_str().unwrap())
            );
        }
    }
    assert_eq!(std::fs::read(&db).unwrap(), b"LBUGbenign placeholder");
    assert_eq!(std::fs::read(&shadow).unwrap(), b"benign sidecar");
}

#[test]
fn a_pre_cutover_database_is_refused_with_the_rebuild_command_and_left_untouched() {
    let dir = tempfile::tempdir().unwrap();
    let db = pre_cutover_db(dir.path());
    let before = engine_cutover_tree_bytes(dir.path());

    let output = nestweaver_cmd()
        .args(["brain", "status", "--db"])
        .arg(&db)
        .output()
        .unwrap();
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        output.status.code(),
        Some(1),
        "a valid invocation the database cannot satisfy exits 1: {combined}"
    );
    assert!(
        combined.contains("nestweaver::db_rebuild_required"),
        "{combined}"
    );
    // No config on this invocation: the remedy indexes into a NEW path and
    // never names the refused file as a write target.
    let fresh = dir.path().join("brain-rebuilt.lbug");
    assert!(
        combined.contains(&format!(
            "nestweaver index --repo <path> --db {}",
            fresh.display()
        )),
        "{combined}"
    );
    assert!(
        !combined.contains(&format!("--db {} ", db.display())),
        "the remedy must not write to the refused database: {combined}"
    );
    assert!(
        !combined.contains("db_corrupt") && !combined.contains("db_wal_corrupt"),
        "an intact file of the wrong format is not corruption: {combined}"
    );
    assert_eq!(
        engine_cutover_tree_bytes(dir.path()),
        before,
        "the refusal changed bytes on disk"
    );
}

/// The direct (CI) write routes refuse a pre-cutover database without
/// leaving anything behind. The index route records cross-repo link debt when
/// it ends early; a refusal is not an early end of a write, so it must not
/// stamp a `.cross_repo_links.json` (or any other sidecar) beside the file.
#[test]
fn direct_write_routes_refuse_a_pre_cutover_database_without_writing_a_sidecar() {
    let sources = tempfile::tempdir().unwrap();
    let repo = sources.path().join("repo");
    std::fs::create_dir_all(repo.join("src")).unwrap();
    std::fs::write(repo.join("src/a.ts"), "export function f() { return 1; }\n").unwrap();
    let vault = sources.path().join("vault");
    std::fs::create_dir_all(&vault).unwrap();
    std::fs::write(vault.join("n.md"), "# N\n").unwrap();
    let repo_arg = repo.display().to_string();
    let vault_arg = vault.display().to_string();
    let cases: Vec<Vec<&str>> = vec![
        vec!["index", "--no-daemon", "--repo", &repo_arg],
        vec!["index", "--no-daemon", "--force", "--repo", &repo_arg],
        vec!["brain", "add", &vault_arg],
        vec!["brain", "refresh", &vault_arg],
        vec!["brain", "remove", &vault_arg],
        vec!["remove-repo", "repo"],
        vec!["repair"],
        vec!["embed"],
        vec!["brain", "reindex-search"],
        vec!["prune-stale"],
    ];
    for args in cases {
        let dir = tempfile::tempdir().unwrap();
        let db = pre_cutover_db(dir.path());
        let before = engine_cutover_tree_bytes(dir.path());
        let output = nestweaver_cmd()
            .args(&args)
            .arg("--db")
            .arg(&db)
            .output()
            .unwrap();
        let combined = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(output.status.code(), Some(1), "{args:?}: {combined}");
        assert!(
            combined.contains("nestweaver::db_rebuild_required"),
            "{args:?}: {combined}"
        );
        let mut after = engine_cutover_tree_bytes(dir.path());
        // The write lease's empty lock file is the one thing a direct write
        // route may create before the refusal; it holds no data.
        if let Some(lock) = after.remove(&std::path::PathBuf::from(format!(
            "{}.write.lock",
            db.display()
        ))) {
            assert!(lock.is_empty(), "{args:?}: the write lock holds data");
        }
        assert_eq!(
            after.keys().collect::<Vec<_>>(),
            before.keys().collect::<Vec<_>>(),
            "{args:?} left files beside the refused database"
        );
        assert!(
            after == before,
            "{args:?} changed bytes of the refused database"
        );
    }
}

#[test]
fn the_rebuild_remedy_names_the_config_the_invocation_used() {
    let dir = tempfile::tempdir().unwrap();
    let db = pre_cutover_db(dir.path());
    let config = dir.path().join("instance.toml");
    let quote = |path: &std::path::Path| serde_json::to_string(&path.to_string_lossy()).unwrap();
    std::fs::write(
        &config,
        format!(
            "instance_id = \"cutover\"\ndb = {}\n[snapshot_storage]\nbackend = \"local\"\npath = {}\n[workspace]\nbackend = \"local\"\npath = {}\n[inference]\nendpoint = \"http://localhost:11434\"\nembedding_model = \"unused\"\nsummary_model = \"unused\"\n[git]\ncredential_method = \"gh\"\n",
            quote(&db),
            quote(&dir.path().join("snapshots")),
            quote(&dir.path().join("workspace")),
        ),
    )
    .unwrap();

    let output = nestweaver_cmd()
        .args(["brain", "status", "--config"])
        .arg(&config)
        .output()
        .unwrap();
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(output.status.code(), Some(1), "{combined}");
    let canonical = std::fs::canonicalize(&config).unwrap();
    assert!(
        combined.contains(&format!(
            "nestweaver publication rebuild --config {}",
            canonical.display()
        )),
        "{combined}"
    );
}

#[test]
fn rebuild_remedy_preserves_config_and_explicit_database_anchor() {
    let root = tempfile::tempdir().unwrap();
    let scratch = tempfile::tempdir().unwrap();
    let dir = std::fs::canonicalize(root.path())
        .unwrap()
        .join("has no engine-format marker and it's here");
    std::fs::create_dir(&dir).unwrap();
    let configured = dir.join("configured.lbug");
    let override_db = dir.join("override's graph.lbug");
    for db in [&configured, &override_db] {
        std::fs::write(db, b"LBUGbenign placeholder").unwrap();
        std::fs::write(format!("{}.shadow", db.display()), b"benign sidecar").unwrap();
    }
    let config = dir.join("instance's config.toml");
    let quote_toml =
        |path: &std::path::Path| serde_json::to_string(&path.to_string_lossy()).unwrap();
    std::fs::write(&config, format!(
        "instance_id = \"cutover\"\ndb = {}\n[snapshot_storage]\nbackend = \"local\"\npath = {}\n[workspace]\nbackend = \"local\"\npath = {}\n[inference]\nendpoint = \"http://localhost:11434\"\nembedding_model = \"unused\"\nsummary_model = \"unused\"\n[git]\ncredential_method = \"gh\"\n",
        quote_toml(&configured), quote_toml(&dir.join("snapshots")), quote_toml(&dir.join("workspace")),
    )).unwrap();
    let before = engine_cutover_tree_bytes(root.path());
    for override_path in [None, Some(&override_db)] {
        for json in [false, true] {
            let mut command = qa_isolated_cmd(scratch.path());
            command
                .env_remove("NESTWEAVER_NO_DAEMON")
                .env_remove("NESTWEAVER_ALLOW_NO_DAEMON")
                .args(["list-repos", "--config"])
                .arg(&config);
            if let Some(db) = override_path {
                command.arg("--db").arg(db);
            }
            if json {
                command.arg("--json");
            }
            let output = command.output().unwrap();
            let combined = format!(
                "{}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            assert_eq!(output.status.code(), Some(1), "{combined}");
            let target = override_path.unwrap_or(&configured);
            let diagnostic = if json {
                let value: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
                assert_eq!(value["code"], "nestweaver::db_rebuild_required");
                assert!(
                    value["message"]
                        .as_str()
                        .unwrap()
                        .ends_with(target.to_str().unwrap())
                );
                format!(
                    "{}\n{}",
                    value["message"].as_str().unwrap(),
                    String::from_utf8_lossy(&output.stderr)
                )
            } else {
                combined
            };
            let expected = format!(
                "nestweaver publication rebuild --config {} --db {}",
                nestweaver_engine::shell_quote(
                    &std::fs::canonicalize(&config)
                        .unwrap()
                        .display()
                        .to_string()
                ),
                nestweaver_engine::shell_quote(&target.display().to_string())
            );
            assert!(
                diagnostic.contains(&expected),
                "expected {expected}: {diagnostic}"
            );
            assert_eq!(engine_cutover_tree_bytes(root.path()), before);
        }
    }
}

/// The daemon guard. A daemon started against a pre-cutover database would
/// refuse it on boot and exit; under a supervisor that is a crash loop that
/// buries the one sentence that matters. Both spawn routes refuse FIRST.
#[test]
fn no_daemon_is_spawned_for_a_pre_cutover_database() {
    let dir = tempfile::tempdir().unwrap();
    let db = pre_cutover_db(dir.path());
    let before = engine_cutover_tree_bytes(dir.path());

    for args in [
        vec!["brain", "status", "--db"],
        vec!["daemon", "start", "--db"],
    ] {
        let state = tempfile::tempdir().unwrap();
        let runtime = tempfile::tempdir().unwrap();
        let sock = tempfile::tempdir().unwrap();
        let output = StdCommand::new(env!("CARGO_BIN_EXE_nestweaver"))
            .args(&args)
            .arg(&db)
            .env_remove("NESTWEAVER_NO_DAEMON")
            .env_remove("NESTWEAVER_ALLOW_NO_DAEMON")
            .env("NESTWEAVER_DIAGNOSTIC_WIDTH", "1000")
            .env("XDG_STATE_HOME", state.path())
            .env("XDG_RUNTIME_DIR", runtime.path())
            .env("NESTWEAVER_SOCK_FALLBACK_DIR", sock.path())
            .env("NESTWEAVER_DAEMON_BOOT_TIMEOUT_SECS", "10")
            .output()
            .unwrap();
        let combined = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(output.status.code(), Some(1), "{args:?}: {combined}");
        assert!(
            combined.contains("nestweaver::db_rebuild_required"),
            "{args:?}: {combined}"
        );
        assert!(
            !combined.contains("did not become healthy")
                && !combined.contains("exited before becoming healthy"),
            "{args:?}: the refusal must come before any spawn: {combined}"
        );
        let pidfiles = engine_cutover_tree_bytes(runtime.path())
            .into_keys()
            .filter(|path| path.ends_with("daemon.pid"))
            .collect::<Vec<_>>();
        assert!(
            pidfiles.is_empty(),
            "{args:?}: a daemon was spawned: {pidfiles:?}"
        );
    }
    assert_eq!(engine_cutover_tree_bytes(dir.path()), before);
}

#[test]
fn the_daemon_rebuild_guard_refuses_only_a_pre_cutover_database() {
    use nestweaver_daemon::lifecycle::db_rebuild_required;
    let dir = tempfile::tempdir().unwrap();
    assert!(db_rebuild_required(&dir.path().join("absent.lbug")).is_none());
    let healthy = dir.path().join("healthy.lbug");
    drop(nestweaver_store::GraphStore::open_or_create(&healthy).unwrap());
    assert!(db_rebuild_required(&healthy).is_none());
    let old = dir.path().join("old");
    std::fs::create_dir_all(&old).unwrap();
    let legacy = pre_cutover_db(&old);
    assert!(
        db_rebuild_required(&legacy)
            .expect("a pre-cutover database must be refused")
            .is_rebuild_required()
    );
}

/// The MCP and web surfaces relay error TEXT, not the CLI diagnostic, so the
/// code and the rebuild command must survive in the text itself: an MCP client
/// gets them in the JSON-RPC error frame, a `ui` operator on stderr.
#[test]
fn mcp_and_ui_surfaces_carry_the_rebuild_code_and_command() {
    let scratch = tempfile::Builder::new()
        .prefix("nw-cutover-")
        .tempdir_in("/tmp")
        .unwrap();
    let db = pre_cutover_db(scratch.path());
    let home = scratch.path().join("home");
    std::fs::create_dir_all(&home).unwrap();
    let isolated = |command: &mut StdCommand| {
        command
            .env_remove("NESTWEAVER_NO_DAEMON")
            .env_remove("NESTWEAVER_ALLOW_NO_DAEMON")
            .env_remove("NESTWEAVER_UPSTREAM")
            .env("HOME", &home)
            .env("XDG_CONFIG_HOME", home.join("config"))
            .env("XDG_CACHE_HOME", home.join("cache"))
            .env("XDG_DATA_HOME", home.join("data"))
            .env("XDG_STATE_HOME", home.join("state"))
            .env("XDG_RUNTIME_DIR", home.join("runtime"))
            .env("NESTWEAVER_SOCK_FALLBACK_DIR", home.join("sock"))
            .env("NESTWEAVER_DIAGNOSTIC_WIDTH", "1000")
            .env("NESTWEAVER_DAEMON_BOOT_TIMEOUT_SECS", "10");
    };

    let init = serde_json::json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": { "protocolVersion": "2024-11-05" }
    });
    let mut mcp = StdCommand::new(env!("CARGO_BIN_EXE_nestweaver"));
    mcp.args(["mcp", "--db"])
        .arg(&db)
        .env_remove("NESTWEAVER_NO_DAEMON");
    isolated(&mut mcp);
    let mut child = mcp
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("spawn nestweaver mcp");
    {
        use std::io::Write;
        let stdin = child.stdin.as_mut().unwrap();
        writeln!(stdin, "{}", serde_json::to_string(&init).unwrap()).unwrap();
    }
    drop(child.stdin.take());
    let output = child.wait_with_output().unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_ne!(output.status.code(), Some(0), "{stderr}");
    let frame: serde_json::Value = stdout
        .lines()
        .find_map(|line| serde_json::from_str(line).ok())
        .unwrap_or_else(|| panic!("no JSON-RPC frame on stdout: {stdout:?}\n{stderr}"));
    let message = frame["error"]["message"].as_str().unwrap_or_default();
    assert!(
        message.contains("nestweaver::db_rebuild_required")
            && message.contains("nestweaver publication rebuild"),
        "the MCP error frame must carry the code and the rebuild command: {frame}"
    );

    let mut ui = StdCommand::new(env!("CARGO_BIN_EXE_nestweaver"));
    ui.args(["ui", "--no-open", "--port", "0", "--db"])
        .arg(&db)
        .env_remove("NESTWEAVER_NO_DAEMON");
    isolated(&mut ui);
    let output = ui.output().unwrap();
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(output.status.code(), Some(1), "{combined}");
    assert!(
        combined.contains("nestweaver::db_rebuild_required"),
        "{combined}"
    );
}

/// A minimal OpenAI-compatible `/v1/embeddings` endpoint on loopback, so a
/// complete `publication rebuild` (which re-embeds by contract) runs without a
/// model download. Deterministic, non-zero 8-dimensional vectors per input.
fn spawn_fake_embedding_endpoint() -> String {
    use std::io::{Read, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { break };
            let mut buffer = Vec::new();
            let mut chunk = [0u8; 16384];
            let header_end = loop {
                let Ok(read) = stream.read(&mut chunk) else {
                    break None;
                };
                if read == 0 {
                    break None;
                }
                buffer.extend_from_slice(&chunk[..read]);
                if let Some(at) = buffer.windows(4).position(|window| window == b"\r\n\r\n") {
                    break Some(at + 4);
                }
            };
            let Some(header_end) = header_end else {
                continue;
            };
            let headers = String::from_utf8_lossy(&buffer[..header_end]).to_lowercase();
            let length = headers
                .lines()
                .find_map(|line| line.strip_prefix("content-length:"))
                .and_then(|value| value.trim().parse::<usize>().ok())
                .unwrap_or(0);
            while buffer.len() < header_end + length {
                let Ok(read) = stream.read(&mut chunk) else {
                    break;
                };
                if read == 0 {
                    break;
                }
                buffer.extend_from_slice(&chunk[..read]);
            }
            let request: serde_json::Value =
                serde_json::from_slice(&buffer[header_end..]).unwrap_or_default();
            let inputs = request["input"].as_array().cloned().unwrap_or_default();
            let data: Vec<_> = inputs
                .iter()
                .map(|input| {
                    let text = input.as_str().unwrap_or_default();
                    let seed = text.bytes().fold(7u32, |acc, byte| {
                        acc.wrapping_mul(31).wrapping_add(u32::from(byte))
                    });
                    let embedding: Vec<f32> = (0..8)
                        .map(|i| 1.0 + ((seed.rotate_left(i * 4) & 0xff) as f32) / 255.0)
                        .collect();
                    serde_json::json!({ "embedding": embedding })
                })
                .collect();
            let body = serde_json::json!({ "data": data }).to_string();
            let _ = write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
        }
    });
    format!("http://{address}")
}

/// A rebuild re-indexes every repository from scratch, so it has to apply the
/// same per-repository directory policy an ordinary `index --config` applies:
/// `exclude` keeps committed vendored code out, and `unskip` re-admits a
/// directory the default skip list would prune. Before this held, the upgrade
/// rebuild silently brought excluded code back and dropped re-admitted code.
#[test]
fn a_rebuild_applies_each_repositorys_exclude_and_unskip_policy() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("repo");
    for (path, body) in [
        ("src/main.js", "export function ownCode() { return 1; }\n"),
        (
            "bundled/lib.js",
            "export function vendoredHelper() { return 2; }\n",
        ),
        (
            "public/widget.js",
            "export function publicWidget() { return 3; }\n",
        ),
    ] {
        let file = repo.join(path);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(file, body).unwrap();
    }
    let db = dir.path().join("brain.lbug");
    let endpoint = spawn_fake_embedding_endpoint();
    let config = dir.path().join("instance.toml");
    let quote = |path: &std::path::Path| serde_json::to_string(&path.to_string_lossy()).unwrap();
    std::fs::write(
        &config,
        format!(
            "instance_id = \"policy\"\ndb = {}\n[snapshot_storage]\nbackend = \"local\"\npath = {}\n[workspace]\nbackend = \"local\"\npath = {}\n[inference]\nendpoint = \"http://localhost:11434\"\nembedding_model = \"unused\"\nsummary_model = \"unused\"\n[embedding]\nexternal_endpoint = \"{endpoint}\"\nexternal_model = \"fake\"\n[git]\ncredential_method = \"gh\"\n[[repos]]\nurl = {}\nexclude = [\"bundled/**\"]\nunskip = [\"public\"]\n",
            quote(&db),
            quote(&dir.path().join("snapshots")),
            quote(&dir.path().join("workspace")),
            quote(&repo.canonicalize().unwrap()),
        ),
    )
    .unwrap();
    let names = |path: &std::path::Path| -> std::collections::BTreeSet<String> {
        nestweaver_store::GraphStore::open_read_only(path)
            .unwrap()
            .list_all_symbols()
            .unwrap()
            .into_iter()
            .map(|symbol| symbol.name)
            .collect()
    };
    let expected: std::collections::BTreeSet<String> = ["ownCode", "publicWidget"]
        .into_iter()
        .map(String::from)
        .collect();

    nestweaver_cmd()
        .args(["index", "--config"])
        .arg(&config)
        .arg("--repo")
        .arg(&repo)
        .assert()
        .success();
    // Counterweight: the incumbent already honours the policy, so a rebuild
    // that ignored it would produce a visibly different symbol set.
    let incumbent = names(&db);
    assert!(incumbent.contains("ownCode"), "{incumbent:?}");
    assert!(!incumbent.contains("vendoredHelper"), "{incumbent:?}");
    assert!(incumbent.contains("publicWidget"), "{incumbent:?}");

    let output = nestweaver_cmd()
        .timeout(std::time::Duration::from_secs(300))
        .args(["publication", "rebuild", "--config"])
        .arg(&config)
        .output()
        .unwrap();
    assert_eq!(
        output.status.code(),
        Some(0),
        "rebuild failed: {}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let selected = nestweaver_engine::publication::resolve_selected_database(&db).unwrap();
    assert_ne!(selected, db, "CURRENT must point at the rebuilt slot");
    let rebuilt: std::collections::BTreeSet<String> = names(&selected)
        .into_iter()
        .filter(|name| ["ownCode", "vendoredHelper", "publicWidget"].contains(&name.as_str()))
        .collect();
    assert_eq!(
        rebuilt, expected,
        "the rebuild must apply exclude and unskip"
    );
}

/// The rebuild path end to end: a pre-cutover database is refused everywhere
/// EXCEPT by `publication rebuild`, which reads it through the store's legacy
/// read-only exemption (no primary-key lookups, no writes), builds a fresh
/// publication beside it, and switches CURRENT. Afterwards the ordinary open
/// path serves the new graph, the daemon guard lets a daemon start, and the old
/// file is byte-for-byte what it was: the rollback copy.
#[test]
fn a_pre_cutover_database_rebuilds_into_a_current_publication() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    std::fs::write(
        repo.join("café.js"),
        "export function grüßen(name) { return `hi ${name}`; }\nexport function main() { return grüßen('x'); }\n",
    )
    .unwrap();
    let db = dir.path().join("brain.lbug");
    nestweaver_cmd()
        .args(["index", "--db"])
        .arg(&db)
        .arg("--repo")
        .arg(&repo)
        .assert()
        .success();
    // Interaction history recorded before the upgrade, against a real node.
    let remembered = {
        let store = nestweaver_store::GraphStore::open_read_only(&db).unwrap();
        store
            .list_all_symbols()
            .unwrap()
            .into_iter()
            .find(|symbol| symbol.name == "grüßen")
            .expect("indexed symbol")
            .uid
    };
    {
        let tracker = nestweaver_engine::interactions::InteractionTracker::new(&db);
        tracker.record_access("test", &remembered);
        tracker.flush().unwrap();
    }
    make_pre_cutover(&db);
    let legacy_bytes = std::fs::read(&db).unwrap();

    let endpoint = spawn_fake_embedding_endpoint();
    let config = dir.path().join("instance.toml");
    let quote = |path: &std::path::Path| serde_json::to_string(&path.to_string_lossy()).unwrap();
    std::fs::write(
        &config,
        format!(
            "instance_id = \"cutover\"\ndb = {}\n[snapshot_storage]\nbackend = \"local\"\npath = {}\n[workspace]\nbackend = \"local\"\npath = {}\n[inference]\nendpoint = \"http://localhost:11434\"\nembedding_model = \"unused\"\nsummary_model = \"unused\"\n[embedding]\nexternal_endpoint = \"{endpoint}\"\nexternal_model = \"fake\"\n[git]\ncredential_method = \"gh\"\n",
            quote(&db),
            quote(&dir.path().join("snapshots")),
            quote(&dir.path().join("workspace")),
        ),
    )
    .unwrap();

    // Before: refused, with this exact command as the remedy.
    let refused = nestweaver_cmd()
        .args(["brain", "status", "--config"])
        .arg(&config)
        .output()
        .unwrap();
    assert_eq!(refused.status.code(), Some(1));

    let output = nestweaver_cmd()
        .timeout(std::time::Duration::from_secs(300))
        .args(["publication", "rebuild", "--config"])
        .arg(&config)
        .output()
        .unwrap();
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(output.status.code(), Some(0), "rebuild failed: {combined}");

    let selected = nestweaver_engine::publication::resolve_selected_database(&db)
        .expect("CURRENT must select the rebuilt publication");
    assert_ne!(selected, db, "CURRENT must point at the new slot");
    let store = nestweaver_store::GraphStore::open_read_only(&selected).unwrap();
    assert!(!store.is_legacy_engine());
    let symbols = store.count_symbols().unwrap();
    assert!(symbols > 0, "the rebuilt graph holds the re-indexed repo");
    drop(store);

    let status = nestweaver_cmd()
        .args(["brain", "status", "--config"])
        .arg(&config)
        .output()
        .unwrap();
    assert_eq!(
        status.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&status.stderr)
    );
    assert!(
        nestweaver_daemon::lifecycle::db_rebuild_required(&db).is_none(),
        "the daemon guard follows CURRENT, not the retained base"
    );
    // The history carried over, and the interactions commands read it
    // through CURRENT: the uid is deterministic, so it still names the node.
    // One more access recorded where the daemon now records (the selected
    // slot) tells a CURRENT read (2) apart from a stale base read (1).
    {
        let tracker = nestweaver_engine::interactions::InteractionTracker::new(&selected);
        tracker.record_access("test", &remembered);
        tracker.flush().unwrap();
    }
    let history = nestweaver_cmd()
        .args(["interactions", "show", "--uid", &remembered, "--db"])
        .arg(&db)
        .output()
        .unwrap();
    let history_text = String::from_utf8_lossy(&history.stdout).to_string();
    assert_eq!(history.status.code(), Some(0), "{history_text}");
    assert!(
        history_text.contains("access_count:           2"),
        "{history_text}"
    );
    let selected_history = nestweaver_engine::interactions::load_node_score(&selected, &remembered);
    assert!(
        selected_history.is_some(),
        "the rebuilt slot must hold the carried-over history"
    );

    // Commands that open the store directly follow CURRENT too, instead of
    // refusing the rollback copy left at the base path.
    for args in [
        vec!["instance", "identity", "--db"],
        vec!["repo-map", "--db"],
        vec!["repair", "--dry-run", "--db"],
    ] {
        let output = nestweaver_cmd().args(&args).arg(&db).output().unwrap();
        assert_eq!(
            output.status.code(),
            Some(0),
            "{args:?}: {}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }
    assert_eq!(
        std::fs::read(&db).unwrap(),
        legacy_bytes,
        "the pre-cutover database is the rollback copy and must be untouched"
    );

    // A crash mid-checkpoint on the selected slot: the engine refuses every
    // READ-ONLY open until a writable one finishes the checkpoint. Resolving
    // CURRENT must not depend on a read-only open, or the daemon could never
    // boot to recover it.
    let frozen = std::path::PathBuf::from(format!("{}.wal.checkpoint", selected.display()));
    std::fs::write(&frozen, b"").unwrap();
    assert!(nestweaver_store::GraphStore::open_read_only(&selected).is_err());
    assert_eq!(
        nestweaver_engine::publication::resolve_selected_database(&db).unwrap(),
        selected,
        "CURRENT resolution must survive checkpoint debris on the slot"
    );
    let state = tempfile::tempdir().unwrap();
    let runtime = tempfile::tempdir().unwrap();
    let sock = tempfile::tempdir().unwrap();
    let daemon_cmd = |args: &[&str]| {
        let mut command = StdCommand::new(env!("CARGO_BIN_EXE_nestweaver"));
        command
            .args(args)
            .env_remove("NESTWEAVER_NO_DAEMON")
            .env_remove("NESTWEAVER_ALLOW_NO_DAEMON")
            .env("NESTWEAVER_DIAGNOSTIC_WIDTH", "1000")
            .env("XDG_STATE_HOME", state.path())
            .env("XDG_RUNTIME_DIR", runtime.path())
            .env("NESTWEAVER_SOCK_FALLBACK_DIR", sock.path())
            .env("NESTWEAVER_DAEMON_BOOT_TIMEOUT_SECS", "60");
        command.output().unwrap()
    };
    let db_arg = db.display().to_string();
    let booted = daemon_cmd(&["brain", "status", "--db", &db_arg]);
    let booted_text = format!(
        "{}{}",
        String::from_utf8_lossy(&booted.stdout),
        String::from_utf8_lossy(&booted.stderr)
    );
    let _ = daemon_cmd(&["daemon", "--db", &db_arg, "stop"]);
    assert_eq!(
        booted.status.code(),
        Some(0),
        "the daemon must boot and recover the slot: {booted_text}"
    );
    assert!(
        !frozen.exists(),
        "the daemon's writable open finished the checkpoint"
    );

    // Rolling back to the pre-upgrade database is not something this
    // version can serve; the refusal names the way back instead.
    let rollback = nestweaver_cmd()
        .args(["publication", "rollback", "--config"])
        .arg(&config)
        .output()
        .unwrap();
    let rollback_text = format!(
        "{}{}",
        String::from_utf8_lossy(&rollback.stdout),
        String::from_utf8_lossy(&rollback.stderr)
    );
    assert_ne!(rollback.status.code(), Some(0), "{rollback_text}");
    assert!(
        rollback_text.contains("reinstall the previous NestWeaver version"),
        "{rollback_text}"
    );
    assert_eq!(
        nestweaver_engine::publication::resolve_selected_database(&db).unwrap(),
        selected,
        "a refused rollback leaves CURRENT where it was"
    );

    // A FOREIGN graph copied into the selected slot, with a leftover log so
    // only a writable open can read it: the daemon refuses it before writing
    // anything, and its identity is not replaced.
    let foreign_dir = tempfile::tempdir().unwrap();
    let foreign = foreign_dir.path().join("graph.lbug");
    let foreign_identity = {
        let store = nestweaver_store::GraphStore::create(&foreign).unwrap();
        store.publication_identity().unwrap().unwrap()
    };
    std::fs::copy(&foreign, &selected).unwrap();
    std::fs::copy(
        nestweaver_store::engine_format::sidecar_path(&foreign),
        nestweaver_store::engine_format::sidecar_path(&selected),
    )
    .unwrap();
    // Copied as a copy path would (the claim re-bound to the copy), so what
    // decides here is the identity check, not the file-identity rule.
    nestweaver_store::engine_format::restamp_after_copy(&selected).unwrap();
    for stale in [".wal", ".shadow"] {
        let _ = std::fs::remove_file(format!("{}{stale}", selected.display()));
    }
    std::fs::write(&frozen, b"").unwrap();
    let refused = daemon_cmd(&["brain", "status", "--db", &db_arg]);
    let refused_text = format!(
        "{}{}",
        String::from_utf8_lossy(&refused.stdout),
        String::from_utf8_lossy(&refused.stderr)
    );
    let _ = daemon_cmd(&["daemon", "--db", &db_arg, "stop"]);
    assert_ne!(refused.status.code(), Some(0), "{refused_text}");
    assert!(
        refused_text.contains("is not the selected publication"),
        "the refusal must name the identity mismatch: {refused_text}"
    );
    let _ = std::fs::remove_file(&frozen);
    let after = nestweaver_store::GraphStore::open_read_only_without_migration(&selected)
        .unwrap()
        .publication_identity()
        .unwrap()
        .unwrap();
    assert_eq!(
        after, foreign_identity,
        "the foreign graph's identity must be untouched: {refused_text}"
    );
    assert!(
        !nestweaver_store::engine_format::sidecar_path(&db).exists(),
        "nothing may stamp the pre-cutover database as current"
    );
}

/// "Back up before upgrading" has to work after installing the upgrade:
/// `backup save` reads a pre-cutover database through the legacy read-only
/// exemption, changes no byte of it, and seals the archive as pre-cutover so
/// the restore warns and the restored database is refused until rebuilt.
#[test]
fn backup_save_works_on_a_pre_cutover_database_and_the_restore_warns() {
    let dir = tempfile::tempdir().unwrap();
    let db = pre_cutover_db(dir.path());
    let before = std::fs::read(&db).unwrap();
    let archive = dir.path().join("before-upgrade.nwsnap.zst");

    let saved = nestweaver_cmd()
        .args(["backup", "save"])
        .arg(&archive)
        .arg("--db")
        .arg(&db)
        .output()
        .unwrap();
    let saved_text = String::from_utf8_lossy(&saved.stderr).to_string();
    assert_eq!(saved.status.code(), Some(0), "{saved_text}");
    assert!(saved_text.contains("LadybugDB 0.21"), "{saved_text}");
    assert_eq!(
        std::fs::read(&db).unwrap(),
        before,
        "backup changed the database"
    );
    assert!(
        !nestweaver_store::engine_format::sidecar_path(&db).exists(),
        "backup must not stamp the pre-cutover database as current"
    );

    let restored_dir = dir.path().join("restored");
    let restored = nestweaver_cmd()
        .args(["backup", "restore"])
        .arg(&archive)
        .arg("--data-dir")
        .arg(&restored_dir)
        .output()
        .unwrap();
    let restored_text = String::from_utf8_lossy(&restored.stderr).to_string();
    assert_eq!(restored.status.code(), Some(0), "{restored_text}");
    assert!(
        restored_text.contains("It was restored unchanged")
            && restored_text.contains("nestweaver publication rebuild"),
        "{restored_text}"
    );
    let restored_db = restored_dir.join("brain.lbug");
    assert_eq!(std::fs::read(&restored_db).unwrap(), before);
    assert!(
        nestweaver_store::GraphStore::open(&restored_db)
            .err()
            .expect("the restored pre-cutover database must be refused")
            .is_rebuild_required()
    );
}

/// nw-egdo: `backup restore --data-dir <bare name>` resolves the name against
/// the working directory. A bare name has an empty parent, which the restore
/// journal's directory sync could not open.
#[test]
fn backup_restore_accepts_a_bare_data_dir_name() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("source.lbug");
    drop(nestweaver_store::GraphStore::open_or_create(&db).unwrap());
    let saved = nestweaver_cmd()
        .current_dir(dir.path())
        .args(["backup", "save", "bare.nwsnap.zst", "--db"])
        .arg(&db)
        .output()
        .unwrap();
    assert_eq!(
        saved.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&saved.stderr)
    );
    assert!(dir.path().join("bare.nwsnap.zst").is_file());

    let restored = nestweaver_cmd()
        .current_dir(dir.path())
        .args([
            "backup",
            "restore",
            "bare.nwsnap.zst",
            "--data-dir",
            "restored",
        ])
        .output()
        .unwrap();
    assert_eq!(
        restored.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&restored.stderr)
    );
    // A restore keeps the backed-up database's file name.
    assert!(
        dir.path().join("restored").join("source.lbug").exists(),
        "the database must land under the working directory's `restored`"
    );
}

/// The frozen-applied preflight probes ONLY the exact file shape, and an
/// ordinary interrupted checkpoint in that shape is recovered by the same
/// writable open the daemon would make, so the preflight lets it start.
/// (The positive verdict is covered where the state is recognised, in the
/// store; a frozen log ending in a CHECKPOINT record cannot be produced
/// deterministically from outside the engine.)
#[test]
fn the_frozen_checkpoint_preflight_declines_everything_but_its_exact_state() {
    use nestweaver_daemon::lifecycle::db_frozen_checkpoint_applied;
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("brain.lbug");
    assert!(db_frozen_checkpoint_applied(&db).is_none());
    drop(nestweaver_store::GraphStore::open_or_create(&db).unwrap());
    assert!(db_frozen_checkpoint_applied(&db).is_none(), "healthy");

    // A non-empty shadow may hold unapplied pages: not this state, untouched.
    let frozen = dir.path().join("brain.lbug.wal.checkpoint");
    let shadow = dir.path().join("brain.lbug.shadow");
    std::fs::write(&frozen, b"").unwrap();
    std::fs::write(&shadow, b"pages").unwrap();
    assert!(db_frozen_checkpoint_applied(&db).is_none());
    assert!(frozen.exists() && shadow.exists());

    // An empty frozen log and no shadow: the engine's own recovery clears it.
    std::fs::remove_file(&shadow).unwrap();
    assert!(db_frozen_checkpoint_applied(&db).is_none());
    assert!(
        !frozen.exists(),
        "the probe's open recovered the empty frozen log"
    );
}

/// The rebuild path on a file the OLD engine wrote: its non-ASCII repository
/// is read by scan (a primary-key lookup would miss it), re-indexed from its
/// working tree, and served from the new CURRENT; the old file is untouched.
#[test]
fn an_old_engine_database_rebuilds_into_a_current_publication() {
    let dir = tempfile::tempdir().unwrap();
    let db = pre_cutover_db(dir.path());
    let before = std::fs::read(&db).unwrap();
    // The fixture records its repository root as `fixture-repo`, relative to
    // where the rebuild runs.
    let repo = dir.path().join("fixture-repo");
    std::fs::create_dir_all(&repo).unwrap();
    std::fs::write(
        repo.join("café.js"),
        "export function grüßen(name) { return `hi ${name}`; }\n",
    )
    .unwrap();
    let endpoint = spawn_fake_embedding_endpoint();
    let config = dir.path().join("instance.toml");
    let quote = |path: &std::path::Path| serde_json::to_string(&path.to_string_lossy()).unwrap();
    std::fs::write(
        &config,
        format!(
            "instance_id = \"default\"\ndb = {}\n[snapshot_storage]\nbackend = \"local\"\npath = {}\n[workspace]\nbackend = \"local\"\npath = {}\n[inference]\nendpoint = \"http://localhost:11434\"\nembedding_model = \"unused\"\nsummary_model = \"unused\"\n[embedding]\nexternal_endpoint = \"{endpoint}\"\nexternal_model = \"fake\"\n[git]\ncredential_method = \"gh\"\n",
            quote(&db),
            quote(&dir.path().join("snapshots")),
            quote(&dir.path().join("workspace")),
        ),
    )
    .unwrap();
    let output = nestweaver_cmd()
        .current_dir(dir.path())
        .timeout(std::time::Duration::from_secs(300))
        .args(["publication", "rebuild", "--config"])
        .arg(&config)
        .output()
        .unwrap();
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(output.status.code(), Some(0), "rebuild failed: {combined}");
    let selected = nestweaver_engine::publication::resolve_selected_database(&db).unwrap();
    assert_ne!(selected, db);
    let store = nestweaver_store::GraphStore::open_read_only(&selected).unwrap();
    let repos = store.list_repos(None).unwrap();
    assert!(
        repos.iter().any(|repo| repo.url == "file:///fixture/café"),
        "the non-ASCII repository carried over: {repos:?}"
    );
    assert!(
        store
            .list_all_symbols()
            .unwrap()
            .iter()
            .any(|symbol| symbol.name == "grüßen"),
        "and was re-indexed from its working tree"
    );
    drop(store);
    assert_eq!(
        std::fs::read(&db).unwrap(),
        before,
        "the old file is untouched"
    );
}

/// "Back up before upgrading" on a file the old engine left with a write
/// still in its log: refused before any replay, naming the way out.
#[test]
fn backup_save_of_an_old_engine_database_with_a_pending_log_names_the_way_out() {
    let dir = tempfile::tempdir().unwrap();
    let db = old_engine_db(dir.path(), "pre-cutover-wal.lbug");
    let wal = std::path::PathBuf::from(format!("{}.wal", db.display()));
    let before = (std::fs::read(&db).unwrap(), std::fs::read(&wal).unwrap());
    let output = nestweaver_cmd()
        .args(["backup", "save"])
        .arg(dir.path().join("out.nwsnap.zst"))
        .arg("--db")
        .arg(&db)
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&output.stderr).to_string();
    assert_ne!(output.status.code(), Some(0), "{text}");
    assert!(text.contains("previous NestWeaver version"), "{text}");
    assert_eq!(
        (std::fs::read(&db).unwrap(), std::fs::read(&wal).unwrap()),
        before,
        "the database and its old-engine log must be untouched"
    );
}

/// Two repositories that both define `SharedWidget`, and a vault whose
/// project note mentions it, so a correct link must be project-scoped. The
/// incumbent is indexed the ordinary way; `rebuild` runs the upgrade.
struct LinkedRebuildFixture {
    _dir: tempfile::TempDir,
    db: std::path::PathBuf,
    config: std::path::PathBuf,
    alpha: std::path::PathBuf,
    vault: std::path::PathBuf,
}

impl LinkedRebuildFixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let write = |path: std::path::PathBuf, body: &str| {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, body).unwrap();
        };
        let alpha = dir.path().join("alpha");
        let beta = dir.path().join("beta");
        let vault = dir.path().join("vault");
        write(
            alpha.join("src/widget.rs"),
            "pub struct SharedWidget;\npub struct AlphaGadget;\n",
        );
        write(alpha.join("src/extra.rs"), "pub fn alpha_extra() {}\n");
        write(alpha.join("package.json"), "{\"name\":\"@org/alpha\"}\n");
        write(
            alpha.join("src/helper.js"),
            "const { betaUtil } = require('@org/beta');\nexport function alphaHelper() { return 1; }\nexport function alphaUses() {\n  return betaUtil();\n}\n",
        );
        // beta calls alpha through @org/alpha. The link must not depend on
        // which repository is indexed first.
        write(
            beta.join("src/widget.rs"),
            "pub struct SharedWidget;\npub struct BetaGadget;\n",
        );
        write(beta.join("package.json"), "{\"name\":\"@org/beta\"}\n");
        write(
            beta.join("src/caller.js"),
            "const { alphaHelper } = require('@org/alpha');\nexport function betaCaller() {\n  return alphaHelper();\n}\nexport function betaUtil() { return 2; }\n",
        );
        write(
            vault.join("Workspaces/Alpha/design.md"),
            "---\ntitle: Widget design\n---\n# Design\n\nThe SharedWidget wraps the AlphaGadget.\n",
        );
        write(
            vault.join("Notes/beta.md"),
            "# Beta\n\nThe BetaGadget ships next.\n",
        );
        let db = dir.path().join("brain.lbug");
        let endpoint = spawn_fake_embedding_endpoint();
        let config = dir.path().join("instance.toml");
        let quote =
            |path: &std::path::Path| serde_json::to_string(&path.to_string_lossy()).unwrap();
        std::fs::write(
            &config,
            format!(
                "instance_id = \"linked\"\ndb = {}\n[snapshot_storage]\nbackend = \"local\"\npath = {}\n[workspace]\nbackend = \"local\"\npath = {}\n[inference]\nendpoint = \"http://localhost:11434\"\nembedding_model = \"unused\"\nsummary_model = \"unused\"\n[embedding]\nexternal_endpoint = \"{endpoint}\"\nexternal_model = \"fake\"\n[git]\ncredential_method = \"gh\"\n[[repos]]\nurl = {}\nname = \"alpha\"\n[[repos]]\nurl = {}\nname = \"beta\"\n[[projects]]\nname = \"alpha-project\"\nvault_folder = \"Workspaces/Alpha\"\nrepos = [\"alpha\"]\n",
                quote(&db),
                quote(&dir.path().join("snapshots")),
                quote(&dir.path().join("workspace")),
                quote(&alpha.canonicalize().unwrap()),
                quote(&beta.canonicalize().unwrap()),
            ),
        )
        .unwrap();
        for repo in [&alpha, &beta] {
            nestweaver_cmd()
                .args(["index", "--config"])
                .arg(&config)
                .arg("--repo")
                .arg(repo)
                .assert()
                .success();
        }
        nestweaver_cmd()
            .args(["brain", "add"])
            .arg(&vault)
            .arg("--config")
            .arg(&config)
            .assert()
            .success();
        Self {
            _dir: dir,
            db,
            config,
            alpha,
            vault,
        }
    }

    fn rebuild(&self, extra: &[&str]) -> std::process::Output {
        nestweaver_cmd()
            .timeout(std::time::Duration::from_secs(300))
            .args(["publication", "rebuild", "--config"])
            .arg(&self.config)
            .args(extra)
            .output()
            .unwrap()
    }

    fn selected(&self) -> std::path::PathBuf {
        nestweaver_engine::publication::resolve_selected_database(&self.db).unwrap()
    }
}

fn assert_exit(output: &std::process::Output, code: i32, what: &str) {
    assert_eq!(
        output.status.code(),
        Some(code),
        "{what}: {}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

/// The first daemon start after an upgrade used to rebuild every note's code
/// links under the write lock: the staged graph was published with links that
/// disagreed with what the reconciler derives (project scoping) and with
/// owed code-link debt. A rebuild must publish links that are already current,
/// so the daemon's first pass has nothing to write.
#[test]
fn a_rebuild_publishes_current_note_code_links_with_no_debt() {
    let fx = LinkedRebuildFixture::new();
    let output = fx.rebuild(&[]);
    assert_exit(&output, 0, "rebuild");
    let selected = fx.selected();
    assert_ne!(selected, fx.db, "CURRENT must point at the rebuilt slot");

    let state = nestweaver_engine::code_links::load_code_links_state(&selected);
    assert_eq!(state.pending, None, "a published slot owes no code links");
    assert_eq!(
        state.rules_version,
        nestweaver_engine::code_links::CROSS_DOMAIN_RULES_VERSION
    );

    // Counterweight: the slot really holds links, including the scoped one.
    let store = nestweaver_store::GraphStore::open(&selected).unwrap();
    let before = store.list_references_code_edges().unwrap();
    assert!(
        before.len() >= 3,
        "the fixture's notes must link to code: {before:?}"
    );

    // What the daemon's first pass would do: the same reconciler, the same
    // cross-domain config and project folders. It must find nothing to write.
    let config = nestweaver_engine::config::InstanceConfig::from_file(&fx.config).unwrap();
    let report = nestweaver_engine::code_links::reconcile_code_links_with_folders(
        &store,
        &config.cross_domain,
        nestweaver_engine::project::project_folders(&config, &config.instance_id),
    )
    .unwrap();
    assert!(
        report.rewritten.is_empty(),
        "the daemon's first pass would rewrite {:?}",
        report.rewritten
    );
    assert_eq!(report.memberships_added, 0);
    assert_eq!(store.list_references_code_edges().unwrap(), before);
    drop(store);
    // beta is indexed before alpha, yet its call into alpha is linked.
    assert!(
        has_cross_repo_call(&selected, "betaCaller", "alphaHelper"),
        "a fresh rebuild must link beta's call into alpha whatever the indexing order"
    );
    assert!(has_cross_repo_call(&selected, "alphaUses", "betaUtil"));
    // Each link once: the whole-graph pass replaces what per-repository
    // indexing inferred instead of adding to it.
    let links: Vec<_> = typed_edges(&selected)
        .into_iter()
        .filter(|edge| edge.2 == "CROSS_REPO_LINK")
        .collect();
    let mut distinct = links.clone();
    distinct.dedup();
    assert_eq!(links, distinct, "duplicated cross-repo links");
    assert_eq!(links.len(), 2, "{links:?}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("linking notes to code"),
        "the rebuild must report its code-link phase: {stderr}"
    );
}

fn operation_uuid_of(output: &std::process::Output) -> String {
    let stderr = String::from_utf8_lossy(&output.stderr);
    stderr
        .lines()
        .find_map(|line| line.strip_prefix("Publication operation: "))
        .unwrap_or_else(|| panic!("no operation uuid in: {stderr}"))
        .trim()
        .to_string()
}

fn staged_graph_of(db: &std::path::Path, operation: &str) -> std::path::PathBuf {
    let root = nestweaver_engine::publication::default_publication_root(db);
    let state = nestweaver_engine::publication_operation::load_operation(&root, operation).unwrap();
    nestweaver_engine::publication::slot_path(&root, &state.plan.target_publication_uuid)
        .unwrap()
        .join(nestweaver_engine::publication::PUBLICATION_GRAPH_FILE)
}

/// The cutover gate refuses a staged graph that owes code links, so a slot
/// can never be published into a daemon's first-pass relink.
#[test]
fn a_rebuild_refuses_to_seal_a_slot_that_owes_code_links() {
    let fx = LinkedRebuildFixture::new();
    let mut stop = nestweaver_cmd();
    let stopped = stop
        .timeout(std::time::Duration::from_secs(300))
        .env("NESTWEAVER_TEST_STOP_BEFORE_PHASE", "validating")
        .args(["publication", "rebuild", "--config"])
        .arg(&fx.config)
        .output()
        .unwrap();
    assert_exit(&stopped, 88, "rebuild stopped before validation");
    let operation = operation_uuid_of(&stopped);
    let staged = staged_graph_of(&fx.db, &operation);
    nestweaver_engine::code_links::mark_code_links_pending(&staged, "injected debt");

    let resumed = fx.rebuild(&["--operation", &operation]);
    assert_exit(&resumed, 1, "resume over owed links");
    let stderr = String::from_utf8_lossy(&resumed.stderr);
    assert!(
        stderr.contains("validate the staged note→code links") && stderr.contains("injected debt"),
        "{stderr}"
    );
    assert_eq!(fx.selected(), fx.db, "the incumbent stays selected");
}

/// Everything a daemon started right after an upgrade would owe the links is
/// already settled: its first status and ranked read carry no code-link debt
/// or open publication, and its unconditional first pass writes nothing (the
/// graph generation it would advance stays put).
#[test]
fn a_daemon_started_on_a_rebuilt_brain_serves_without_a_code_link_pass() {
    let fx = LinkedRebuildFixture::new();
    assert_exit(&fx.rebuild(&[]), 0, "rebuild");
    let selected = fx.selected();
    let generation_path = nestweaver_engine::sidecar_path(&selected, ".generation");
    let generation_before = std::fs::read(&generation_path).unwrap();
    let reconciled_before =
        nestweaver_engine::code_links::load_code_links_state(&selected).last_reconciled_at;
    assert!(reconciled_before.is_some(), "the rebuild settled the links");

    let daemon_cmd = || {
        let mut cmd = Command::cargo_bin("nestweaver").unwrap();
        cmd.env("NESTWEAVER_DIAGNOSTIC_WIDTH", "1000")
            .env_remove("NESTWEAVER_NO_DAEMON")
            .env_remove("NESTWEAVER_ALLOW_NO_DAEMON");
        cmd
    };
    struct StopDaemon<'a>(&'a std::path::Path, Box<dyn Fn() -> Command + 'a>);
    impl Drop for StopDaemon<'_> {
        fn drop(&mut self) {
            let _ = (self.1)()
                .args(["daemon", "--db"])
                .arg(self.0)
                .arg("stop")
                .output();
        }
    }
    let _stop = StopDaemon(&fx.db, Box::new(daemon_cmd));
    daemon_cmd()
        .args(["daemon", "--db"])
        .arg(&fx.db)
        .args(["start", "--config"])
        .arg(&fx.config)
        .assert()
        .success();

    let status = || -> serde_json::Value {
        let output = daemon_cmd()
            .args(["brain", "status", "--json", "--db"])
            .arg(&fx.db)
            .output()
            .unwrap();
        assert_exit(&output, 0, "brain status");
        serde_json::from_slice(&output.stdout).unwrap()
    };
    let first = status();
    assert_eq!(first["code_links"]["pending"], false, "{first}");
    assert_ne!(first["index_publication"]["dirty"], true, "{first}");
    assert_eq!(
        first["vault_derivation"]["pending_or_blocked_vaults"], 0,
        "every rebuilt vault is admitted without a re-derivation: {first}"
    );

    let context = daemon_cmd()
        .args(["brain", "context", "SharedWidget", "--json", "--db"])
        .arg(&fx.db)
        .output()
        .unwrap();
    assert_exit(&context, 0, "brain context");
    let body: serde_json::Value = serde_json::from_slice(&context.stdout).unwrap();
    assert_ne!(body["publication_in_progress"], true, "{body}");
    assert_ne!(body["code_links_incomplete"], true, "{body}");

    // The daemon's first reconcile pass is unconditional; wait for it to
    // complete, then prove it rewrote nothing.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
    loop {
        let now = status();
        if now["code_links"]["last_reconciled_at"].as_str() != reconciled_before.as_deref() {
            assert_eq!(now["code_links"]["pending"], false, "{now}");
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the daemon's first code-link pass never completed: {now}"
        );
        std::thread::sleep(std::time::Duration::from_millis(250));
    }
    assert_eq!(
        std::fs::read(&generation_path).unwrap(),
        generation_before,
        "the daemon's first pass rewrote links (the graph generation moved)"
    );
}

impl LinkedRebuildFixture {
    /// Start a rebuild and stop it right before validation, as an
    /// interruption would; returns the operation uuid.
    fn build_until_validation(&self) -> String {
        let stopped = nestweaver_cmd()
            .timeout(std::time::Duration::from_secs(300))
            .env("NESTWEAVER_TEST_STOP_BEFORE_PHASE", "validating")
            .args(["publication", "rebuild", "--config"])
            .arg(&self.config)
            .output()
            .unwrap();
        assert_exit(&stopped, 88, "rebuild stopped before validation");
        operation_uuid_of(&stopped)
    }
}

fn symbol_content(
    db: &std::path::Path,
) -> std::collections::BTreeMap<String, (String, String, String)> {
    nestweaver_store::GraphStore::open_read_only(db)
        .unwrap()
        .list_all_symbols()
        .unwrap()
        .into_iter()
        .map(|symbol| {
            (
                symbol.uid,
                (symbol.name, symbol.repo_uid, symbol.content_hash),
            )
        })
        .collect()
}

/// Every symbol-to-symbol edge, cross-repo links included, in comparable form.
fn typed_edges(db: &std::path::Path) -> Vec<(String, String, String, i64, String)> {
    let store = nestweaver_store::GraphStore::open_read_only(db).unwrap();
    let scaled = |confidence: f64| (confidence * 10_000.0).round() as i64;
    let mut edges: Vec<_> = store
        .load_typed_edges()
        .unwrap()
        .into_iter()
        .map(|(src, dst, kind, confidence, evidence)| {
            (src, dst, kind, scaled(confidence), evidence)
        })
        .collect();
    // `load_typed_edges` covers the in-repo symbol edges; the cross-repo
    // links are listed separately.
    edges.extend(
        store
            .list_all_cross_repo_links(100_000)
            .unwrap()
            .into_iter()
            .map(|link| {
                (
                    link.source_uid,
                    link.target_uid,
                    "CROSS_REPO_LINK".to_string(),
                    scaled(f64::from(link.confidence)),
                    link.link_type,
                )
            }),
    );
    edges.sort();
    edges
}

fn has_cross_repo_call(db: &std::path::Path, from: &str, to: &str) -> bool {
    let names = symbol_content(db);
    let name = |uid: &str| names.get(uid).map(|(name, _, _)| name.clone());
    typed_edges(db).iter().any(|(src, dst, kind, _, _)| {
        kind == "CROSS_REPO_LINK"
            && name(src).as_deref() == Some(from)
            && name(dst).as_deref() == Some(to)
    })
}

fn embedding_count_line(stderr: &str, kind: &str) -> Option<usize> {
    stderr.lines().find_map(|line| {
        line.strip_prefix("Embedding ")?
            .strip_suffix(&format!(" {kind}(s) via API (batch size 32)…"))?
            .parse()
            .ok()
    })
}

/// Sources changed while a rebuild ran (its validation refuses the cutover).
/// A resume re-indexes only the changed repository into the staged slot,
/// re-embeds only its changed nodes, rebuilds what derives from the graph,
/// validates, and publishes a graph equal to a fresh full rebuild.
#[test]
fn a_resume_after_source_drift_reindexes_only_the_changed_repository() {
    let fx = LinkedRebuildFixture::new();
    let operation = fx.build_until_validation();
    let root = nestweaver_engine::publication::default_publication_root(&fx.db);
    let staged = staged_graph_of(&fx.db, &operation);
    let before = symbol_content(&staged);
    // The validation refusal a drifted source produces, recorded as the
    // rebuild records it.
    let latest =
        nestweaver_engine::publication_operation::load_operation(&root, &operation).unwrap();
    nestweaver_engine::publication_operation::record_failure(
        &root,
        &operation,
        latest.revision,
        "publication_rebuild_failed",
        "publication sources, configuration, or preserved user state changed during rebuild",
        true,
    )
    .unwrap();
    let kept_checkpoints = latest.completed_artifacts.len();

    // Edit one symbol in place (same uid, new content), rename one, delete a
    // file and add one — all in alpha.
    std::fs::write(
        fx.alpha.join("src/widget.rs"),
        "pub struct SharedWidget(u8);\npub struct AlphaGizmo;\n",
    )
    .unwrap();
    std::fs::remove_file(fx.alpha.join("src/extra.rs")).unwrap();
    std::fs::write(fx.alpha.join("src/added.rs"), "pub fn alpha_added() {}\n").unwrap();

    let resumed = fx.rebuild(&["--operation", &operation]);
    assert_exit(&resumed, 0, "scoped resume");
    let stderr = String::from_utf8_lossy(&resumed.stderr).into_owned();
    let alpha_url = format!("file://{}", fx.alpha.canonicalize().unwrap().display());
    assert!(
        stderr.contains("Resume: 1 input(s) changed")
            && stderr.contains(&format!("re-indexing changed repository {alpha_url}")),
        "{stderr}"
    );
    let indexed: Vec<&str> = stderr
        .lines()
        .filter(|line| line.starts_with("[Graph]") && line.contains("indexing"))
        .collect();
    assert_eq!(indexed.len(), 1, "only alpha is re-indexed: {indexed:?}");
    assert!(
        stderr.contains("[Embeddings] embedding changed nodes"),
        "{stderr}"
    );
    assert!(
        !stderr.contains("Publication operation:"),
        "no new operation: {stderr}"
    );

    let selected = fx.selected();
    assert_eq!(selected, staged, "the resumed slot is published");
    let after = symbol_content(&selected);
    let changed = after
        .iter()
        .filter(|(uid, (_, _, hash))| before.get(*uid).is_none_or(|(_, _, old)| old != hash))
        .count();
    assert!(changed >= 3, "the edit changed alpha's symbols: {after:?}");
    assert!(changed < after.len());
    assert_eq!(
        embedding_count_line(&stderr, "symbol"),
        Some(changed),
        "exactly the changed symbols are re-embedded: {stderr}"
    );
    assert_eq!(embedding_count_line(&stderr, "note"), None, "{stderr}");
    let state =
        nestweaver_engine::publication_operation::load_operation(&root, &operation).unwrap();
    assert!(state.completed_artifacts.len() >= kept_checkpoints);

    // Equal to a fresh full rebuild of the changed sources.
    let fresh_output = fx.rebuild(&[]);
    assert_exit(&fresh_output, 0, "fresh rebuild");
    let fresh = fx.selected();
    assert_ne!(fresh, selected);
    let names = |content: &std::collections::BTreeMap<String, (String, String, String)>| {
        content
            .iter()
            .map(|(uid, (name, repo, hash))| {
                (uid.clone(), name.clone(), repo.clone(), hash.clone())
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(names(&after), names(&symbol_content(&fresh)));
    // Cross-repo links: beta's call into alpha survives alpha's re-index,
    // and every edge equals the fresh build's.
    let resumed_edges = typed_edges(&selected);
    assert!(
        has_cross_repo_call(&selected, "betaCaller", "alphaHelper"),
        "{resumed_edges:?}"
    );
    assert_eq!(resumed_edges, typed_edges(&fresh));
    let resumed_store = nestweaver_store::GraphStore::open_read_only(&selected).unwrap();
    let fresh_store = nestweaver_store::GraphStore::open_read_only(&fresh).unwrap();
    assert!(after.values().any(|(name, _, _)| name == "AlphaGizmo"));
    assert!(
        !after
            .values()
            .any(|(name, _, _)| name == "alpha_extra" || name == "AlphaGadget")
    );
    assert_eq!(
        resumed_store.count_notes().unwrap(),
        fresh_store.count_notes().unwrap()
    );
    assert_eq!(
        resumed_store.list_references_code_edges().unwrap(),
        fresh_store.list_references_code_edges().unwrap()
    );
    for uid in after.keys() {
        assert!(resumed_store.has_embedding(uid), "{uid} has no vector");
    }
    assert_eq!(
        resumed_store.embedding_index_dimension(),
        fresh_store.embedding_index_dimension()
    );
}

/// The vault twin: an edited note re-indexes only its vault, re-embeds only
/// the changed note, re-stamps the vault's derivation record, and relinks.
#[test]
fn a_resume_after_a_vault_edit_reindexes_only_that_vault() {
    let fx = LinkedRebuildFixture::new();
    let operation = fx.build_until_validation();
    std::fs::write(
        fx.vault.join("Notes/beta.md"),
        "# Beta\n\nThe BetaGadget ships next, beside the SharedWidget.\n",
    )
    .unwrap();
    let resumed = fx.rebuild(&["--operation", &operation]);
    assert_exit(&resumed, 0, "scoped resume");
    let stderr = String::from_utf8_lossy(&resumed.stderr).into_owned();
    let indexed: Vec<&str> = stderr
        .lines()
        .filter(|line| line.starts_with("[Graph]") && line.contains("indexing"))
        .collect();
    assert_eq!(
        indexed,
        ["[Graph] re-indexing changed vault vault"],
        "{stderr}"
    );
    assert_eq!(embedding_count_line(&stderr, "symbol"), None, "{stderr}");
    assert_eq!(embedding_count_line(&stderr, "note"), Some(1), "{stderr}");

    let selected = fx.selected();
    let fresh_output = fx.rebuild(&[]);
    assert_exit(&fresh_output, 0, "fresh rebuild");
    let fresh = fx.selected();
    let resumed_store = nestweaver_store::GraphStore::open_read_only(&selected).unwrap();
    let fresh_store = nestweaver_store::GraphStore::open_read_only(&fresh).unwrap();
    assert_eq!(
        resumed_store.list_references_code_edges().unwrap(),
        fresh_store.list_references_code_edges().unwrap()
    );
    let hashes = |store: &nestweaver_store::GraphStore| {
        store
            .list_notes(None)
            .unwrap()
            .into_iter()
            .map(|note| (note.uid, note.content_hash))
            .collect::<std::collections::BTreeMap<_, _>>()
    };
    assert_eq!(hashes(&resumed_store), hashes(&fresh_store));
    for note in resumed_store.list_notes(None).unwrap() {
        assert!(
            resumed_store.has_embedding(&note.uid),
            "{} has no vector",
            note.uid
        );
    }
    let identity = resumed_store.publication_identity().unwrap().unwrap();
    let records = nestweaver_engine::markdown_derivation::load_records(
        &selected,
        &nestweaver_engine::markdown_derivation::expectation(&identity, "linked"),
    )
    .unwrap()
    .unwrap();
    let record = records.vaults.values().next().unwrap();
    assert_eq!(
        record.phase,
        nestweaver_engine::markdown_derivation::DerivationPhase::Current
    );
    assert_eq!(
        record.witness.as_ref().unwrap().source_inventory_digest,
        nestweaver_engine::markdown_derivation::inventory_digest(
            &resumed_store.list_notes(None).unwrap()
        )
    );
}

/// A heading is embedded with its note's title. Changing only a note's title
/// leaves the heading's own hash alone, yet its vector is stale: a resume
/// re-embeds the note and its headings.
#[test]
fn a_resume_after_a_note_title_change_re_embeds_its_headings() {
    let fx = LinkedRebuildFixture::new();
    let operation = fx.build_until_validation();
    let note = fx.vault.join("Workspaces/Alpha/design.md");
    // Only the frontmatter title changes: every heading keeps its text, line
    // and uid, so only the note's hash says its headings' vectors are stale.
    let body = std::fs::read_to_string(&note).unwrap();
    assert!(body.contains("title: Widget design"));
    std::fs::write(
        &note,
        body.replace("title: Widget design", "title: Widget architecture"),
    )
    .unwrap();

    let resumed = fx.rebuild(&["--operation", &operation]);
    assert_exit(&resumed, 0, "scoped resume");
    let stderr = String::from_utf8_lossy(&resumed.stderr).into_owned();
    let selected = fx.selected();
    let store = nestweaver_store::GraphStore::open_read_only(&selected).unwrap();
    let design = store
        .list_notes(None)
        .unwrap()
        .into_iter()
        .find(|note| note.file_path.ends_with("design.md"))
        .unwrap();
    assert_eq!(design.title, "Widget architecture");
    let vault_uid = design.vault_uid.clone();
    let headings: Vec<_> = store
        .list_headings_by_vault(&vault_uid)
        .unwrap()
        .into_iter()
        .filter(|heading| heading.note_uid == design.uid)
        .collect();
    assert!(!headings.is_empty());
    assert_eq!(embedding_count_line(&stderr, "note"), Some(1), "{stderr}");
    assert_eq!(
        embedding_count_line(&stderr, "heading"),
        Some(headings.len()),
        "the retitled note's headings are re-embedded: {stderr}"
    );
    assert_eq!(embedding_count_line(&stderr, "symbol"), None, "{stderr}");
    for heading in &headings {
        assert!(store.has_embedding(&heading.uid));
    }
}

/// A change resume cannot scope — the configuration, or which sources exist —
/// falls back to a full rebuild under a new operation, and says why.
#[test]
fn a_resume_restarts_in_full_when_the_change_cannot_be_scoped() {
    let fx = LinkedRebuildFixture::new();
    let root = nestweaver_engine::publication::default_publication_root(&fx.db);

    let operation = fx.build_until_validation();
    let mut config = std::fs::read_to_string(&fx.config).unwrap();
    config.push_str("# edited while the rebuild ran\n");
    std::fs::write(&fx.config, config).unwrap();
    let resumed = fx.rebuild(&["--operation", &operation]);
    assert_exit(&resumed, 0, "resume after a configuration change");
    let stderr = String::from_utf8_lossy(&resumed.stderr);
    assert!(
        stderr.contains(
            "Resume cannot re-index only what changed: the instance configuration changed"
        ) && stderr.contains(&format!("Discarding operation {operation}")),
        "{stderr}"
    );
    let restarted = operation_uuid_of(&resumed);
    assert_ne!(restarted, operation);
    assert!(nestweaver_engine::publication_operation::load_operation(&root, &operation).is_err());
    assert!(!stderr.contains("re-indexing changed"), "{stderr}");
    assert_eq!(fx.selected(), staged_graph_of(&fx.db, &restarted));

    // A repository added to the incumbent while the next rebuild ran.
    let operation = fx.build_until_validation();
    let gamma = fx.alpha.parent().unwrap().join("gamma");
    std::fs::create_dir_all(gamma.join("src")).unwrap();
    std::fs::write(gamma.join("src/lib.rs"), "pub fn gamma_signal() {}\n").unwrap();
    nestweaver_cmd()
        .args(["index", "--config"])
        .arg(&fx.config)
        .arg("--repo")
        .arg(&gamma)
        .assert()
        .success();
    let resumed = fx.rebuild(&["--operation", &operation]);
    assert_exit(&resumed, 0, "resume after a repository was added");
    let stderr = String::from_utf8_lossy(&resumed.stderr);
    assert!(
        stderr.contains("Resume cannot re-index only what changed: repository")
            && stderr.contains("gamma was added"),
        "{stderr}"
    );
    let names: Vec<String> = symbol_content(&fx.selected())
        .into_values()
        .map(|(name, _, _)| name)
        .collect();
    assert!(names.contains(&"gamma_signal".to_string()), "{names:?}");
}

// ─── Repo-filter failures keep their class on every surface ────────────────
//
// Every repo filter resolves through one resolver, and its failure class
// decides the exit code: not found 2, ambiguous 3 (with the candidates),
// malformed 64. Each surface below is checked for all three, with a
// counterweight proving an exact selector still answers.

/// Two indexed repos that share the display name `web-app`, so `web-app` is
/// ambiguous while each repo's root path selects exactly one.
fn two_web_apps(root: &std::path::Path) -> (std::path::PathBuf, std::path::PathBuf) {
    let db_path = root.join("test.lbug");
    let mut first = None;
    for (dir, function) in [("one", "greet_one"), ("two", "greet_two")] {
        let repo = root.join(dir).join("web-app");
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::write(
            repo.join("main.js"),
            format!(
                "function {function}(n) {{ return helper_{dir}(n); }}\n\
                 function helper_{dir}(n) {{ return n; }}\n\
                 function shared_fn(n) {{ return n; }}\n"
            ),
        )
        .unwrap();
        nestweaver_cmd()
            .args(["index", "--repo"])
            .arg(&repo)
            .arg("--db")
            .arg(&db_path)
            .assert()
            .success();
        first.get_or_insert(repo);
    }
    (db_path, first.unwrap().canonicalize().unwrap())
}

/// Run `args(selector)` against `db` and check the three failure classes plus
/// the exact-selector counterweight.
fn assert_repo_filter_classes(
    db: &std::path::Path,
    exact: &str,
    malformed: &str,
    args: impl Fn(&str) -> Vec<String>,
) {
    assert_repo_filter_classes_with(db, exact, malformed, Some(0), args);
}

/// [`assert_repo_filter_classes`] where the exact selector's own exit code
/// differs (a lookup that then misses on its target, not on the repo).
fn assert_repo_filter_classes_with(
    db: &std::path::Path,
    exact: &str,
    malformed: &str,
    exact_code: Option<i32>,
    args: impl Fn(&str) -> Vec<String>,
) {
    let run = |selector: &str| {
        let output = nestweaver_cmd()
            .args(args(selector))
            .arg("--db")
            .arg(db)
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout).to_string();
        let stderr = String::from_utf8_lossy(&output.stderr).to_string();
        (output.status.code(), stdout, stderr)
    };
    let envelope = |stdout: &str| -> serde_json::Value {
        serde_json::from_str(stdout.trim())
            .unwrap_or_else(|e| panic!("expected one JSON envelope ({e}): {stdout:?}"))
    };

    let (code, stdout, stderr) = run("no-such-repo");
    assert_eq!(code, Some(2), "not found must exit 2: {stdout}\n{stderr}");
    assert_eq!(envelope(&stdout)["status"], "not_found", "{stdout}");

    let (code, stdout, stderr) = run("web-app");
    assert_eq!(code, Some(3), "ambiguous must exit 3: {stdout}\n{stderr}");
    let payload = envelope(&stdout);
    assert_eq!(payload["status"], "ambiguous", "{stdout}");
    assert_eq!(
        payload["candidates"].as_array().map(Vec::len),
        Some(2),
        "an ambiguous selector must name both candidates: {stdout}"
    );

    let (code, stdout, stderr) = run(malformed);
    assert_eq!(code, Some(64), "malformed must exit 64: {stdout}\n{stderr}");

    let (code, stdout, stderr) = run(exact);
    assert_eq!(
        code, exact_code,
        "COUNTERWEIGHT: an exact selector still answers: {stdout}\n{stderr}"
    );
    assert!(
        !stdout.contains("repo filter entry") && !stderr.contains("repo filter entry"),
        "an exact selector must resolve: {stdout}\n{stderr}"
    );
}

fn owned(args: &[&str]) -> Vec<String> {
    args.iter().map(|a| a.to_string()).collect()
}

#[test]
fn clusters_repo_filter_keeps_its_failure_class() {
    let dir = tempfile::tempdir().unwrap();
    let (db, exact) = two_web_apps(dir.path());
    let long = "z".repeat(5000);
    assert_repo_filter_classes(&db, exact.to_str().unwrap(), &long, |repo| {
        owned(&["clusters", "--json", "--repo", repo])
    });
}

#[test]
fn dead_code_repo_filter_keeps_its_failure_class() {
    let dir = tempfile::tempdir().unwrap();
    let (db, exact) = two_web_apps(dir.path());
    let long = "z".repeat(5000);
    assert_repo_filter_classes(&db, exact.to_str().unwrap(), &long, |repo| {
        owned(&["dead-code", "--json", "--repo", repo])
    });
}

#[test]
fn brain_context_repo_filter_keeps_its_failure_class() {
    let dir = tempfile::tempdir().unwrap();
    let (db, exact) = two_web_apps(dir.path());
    let long = "z".repeat(5000);
    assert_repo_filter_classes(&db, exact.to_str().unwrap(), &long, |repo| {
        owned(&["brain", "context", "greet_one", "--json", "--repos", repo])
    });
}

#[test]
fn direct_brain_context_rejects_invalid_weights() {
    let dir = tempfile::tempdir().unwrap();
    let (db, _) = two_web_apps(dir.path());
    for flags in [
        vec!["--weight-ppr=-1"],
        vec!["--weight-ppr=NaN"],
        vec!["--weight-ppr=0", "--weight-bm25=0", "--weight-semantic=0"],
        vec!["--weight-ppr=1e308", "--weight-bm25=1e308"],
    ] {
        nestweaver_cmd()
            .args(["brain", "context", "greet_one", "--db"])
            .arg(&db)
            .args(flags)
            .assert()
            .failure()
            .stderr(predicates::str::contains("retrieval weights"));
    }
}

/// nw-969: guards the direct route's contract: an unresolved seed exits 2
/// with the investigate hint (text and `--json`), never `missing field
/// connected`. This test runs with `NESTWEAVER_NO_DAEMON=1`, so it does not
/// exercise the daemon or hybrid route; that path is covered by
/// `hybrid_brain_context_fallback_miss_is_a_not_found_payload_not_a_context_result`
/// in `tests/server_test.rs`.
#[test]
fn brain_context_unresolved_seed_exits_2_with_investigate_hint() {
    let dir = tempfile::tempdir().unwrap();
    let (db, _exact) = two_web_apps(dir.path());

    let text = nestweaver_cmd()
        .args(["brain", "context", "zzzqqqxx", "--db"])
        .arg(&db)
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&text.stderr);
    assert_eq!(text.status.code(), Some(2), "{stderr}");
    assert!(stderr.contains("nestweaver investigate"), "{stderr}");
    assert!(!stderr.contains("missing field"), "{stderr}");

    let json = nestweaver_cmd()
        .args(["brain", "context", "zzzqqqxx", "--json", "--db"])
        .arg(&db)
        .output()
        .unwrap();
    assert_eq!(json.status.code(), Some(2));
    let payload: serde_json::Value = serde_json::from_slice(&json.stdout).unwrap();
    assert_eq!(payload["status"], "not_found", "{payload}");
    assert!(
        payload["message"]
            .as_str()
            .is_some_and(|m| m.contains("nestweaver investigate")),
        "{payload}"
    );

    // COUNTERWEIGHT: a resolvable seed still exits 0.
    let found = nestweaver_cmd()
        .args(["brain", "context", "greet_one", "--json", "--db"])
        .arg(&db)
        .output()
        .unwrap();
    assert_eq!(found.status.code(), Some(0));
}

/// `repo:web-app` used to MERGE both repos (a substring match on the UID)
/// instead of refusing the ambiguous name.
#[test]
fn investigate_repo_scope_keeps_its_failure_class() {
    let dir = tempfile::tempdir().unwrap();
    let (db, exact) = two_web_apps(dir.path());
    // An explicit --root must lie inside an indexed repository (or be a
    // worktree of one); the directory holding both repos is not.
    let root = exact.clone();
    assert_repo_filter_classes(&db, exact.to_str().unwrap(), "", |repo| {
        vec![
            "investigate".to_string(),
            "greet_one".to_string(),
            "--json".to_string(),
            "--root".to_string(),
            root.to_string_lossy().to_string(),
            "--scope".to_string(),
            format!("repo:{repo}"),
        ]
    });
}

#[test]
fn cross_repo_contracts_repo_filter_keeps_its_failure_class() {
    let dir = tempfile::tempdir().unwrap();
    let (db, exact) = two_web_apps(dir.path());
    let long = "z".repeat(5000);
    assert_repo_filter_classes(&db, exact.to_str().unwrap(), &long, |repo| {
        owned(&[
            "cross-repo-contracts",
            "greet_one",
            "--json",
            "--repo",
            repo,
        ])
    });
}

/// `impact --repo` used to fall back to substring matching over file paths
/// and UIDs when the selector did not resolve.
#[test]
fn impact_repo_filter_keeps_its_failure_class() {
    let dir = tempfile::tempdir().unwrap();
    let (db, exact) = two_web_apps(dir.path());
    let long = "z".repeat(5000);
    assert_repo_filter_classes(&db, exact.to_str().unwrap(), &long, |repo| {
        owned(&["impact", "greet_one", "--json", "--repo", repo])
    });
}

#[test]
fn flow_trace_repo_filter_keeps_its_failure_class() {
    let dir = tempfile::tempdir().unwrap();
    let (db, exact) = two_web_apps(dir.path());
    let long = "z".repeat(5000);
    assert_repo_filter_classes(&db, exact.to_str().unwrap(), &long, |repo| {
        owned(&["flow-trace", "greet_one", "--json", "--repo", repo])
    });
}

#[test]
fn contracts_list_repo_filter_keeps_its_failure_class() {
    let dir = tempfile::tempdir().unwrap();
    let (db, exact) = two_web_apps(dir.path());
    let long = "z".repeat(5000);
    assert_repo_filter_classes(&db, exact.to_str().unwrap(), &long, |repo| {
        owned(&["contracts", "list", "--json", "--repo", repo])
    });
}

#[test]
fn contracts_drift_repo_filter_keeps_its_failure_class() {
    let dir = tempfile::tempdir().unwrap();
    let (db, exact) = two_web_apps(dir.path());
    let long = "z".repeat(5000);
    assert_repo_filter_classes(&db, exact.to_str().unwrap(), &long, |repo| {
        owned(&["contracts", "drift", "--json", "--repo", repo])
    });
}

/// The fixture has no services, so an exact repo resolves and the SERVICE
/// then misses: still exit 2, but not a repo-filter failure.
#[test]
fn service_summary_repo_filter_keeps_its_failure_class() {
    let dir = tempfile::tempdir().unwrap();
    let (db, exact) = two_web_apps(dir.path());
    let long = "z".repeat(5000);
    assert_repo_filter_classes_with(&db, exact.to_str().unwrap(), &long, Some(2), |repo| {
        owned(&["service-summary", "web-app", "--json", "--repo", repo])
    });
}

/// A value outside a flag's fixed vocabulary is invalid argv: exit 64 with
/// the valid values named, not exit 1 with "Internal error".
#[test]
fn enum_like_context_flags_reject_unknown_values_as_usage_errors() {
    let dir = tempfile::tempdir().unwrap();
    let (db, _) = two_web_apps(dir.path());
    let run = |args: &[&str]| {
        let output = nestweaver_cmd()
            .args(args)
            .arg("--db")
            .arg(&db)
            .output()
            .unwrap();
        (
            output.status.code(),
            String::from_utf8_lossy(&output.stderr).to_string(),
        )
    };
    for (args, names) in [
        (
            vec!["brain", "context", "greet_one", "--kinds", "bogus"],
            "Symbol, Note, Section, Tag, Heading",
        ),
        (
            vec!["brain", "context", "greet_one", "--kinds", "Symbol,bogus"],
            "Symbol, Note, Section, Tag, Heading",
        ),
        (
            vec!["brain", "context", "greet_one", "--intent", "bogus"],
            "find-definition",
        ),
        (
            vec!["context", "greet_one", "--intent", "bogus"],
            "find-definition",
        ),
    ] {
        let (code, stderr) = run(&args);
        assert_eq!(code, Some(64), "{args:?}: {stderr}");
        assert!(
            stderr.contains("bogus") && stderr.contains(names),
            "{args:?} must name the valid values: {stderr}"
        );
    }
    // Counterweight: valid values are accepted.
    for args in [
        vec![
            "brain",
            "context",
            "greet_one",
            "--kinds",
            "Symbol,Symbol/Function",
        ],
        vec![
            "brain",
            "context",
            "greet_one",
            "--intent",
            "find-definition",
        ],
        vec!["context", "greet_one", "--intent", "find-definition"],
    ] {
        let (code, stderr) = run(&args);
        assert_eq!(code, Some(0), "{args:?}: {stderr}");
    }
}

/// The direct `affected-tests` route reads declared `[[links]]` from the
/// config this database's daemon last started with. It never loaded them, so
/// a stale repository linked to the change only by a declared link was
/// classed unrelated and the selection was trusted.
#[test]
fn direct_affected_tests_honours_a_declared_link_to_a_stale_repo() {
    use nestweaver_engine::resolver_generation::{
        RESOLVER_GENERATION, RESOLVER_GENERATION_SIDECAR, load, record,
    };
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("test.lbug");
    for (name, file) in [("mine-repo", "mine.js"), ("other-repo", "other.js")] {
        let repo = dir.path().join(name);
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::write(repo.join(file), "function f(n) { return n; }\n").unwrap();
        nestweaver_cmd()
            .args(["index", "--repo"])
            .arg(&repo)
            .arg("--db")
            .arg(&db_path)
            .assert()
            .success();
    }
    // `other-repo` claims a resolver generation this binary does not run.
    let other_uid = {
        let store = nestweaver_store::GraphStore::open_or_create(&db_path).unwrap();
        store
            .list_repos(None)
            .unwrap()
            .into_iter()
            .find(|repo| repo.url.ends_with("other-repo"))
            .unwrap()
            .uid
    };
    record(&db_path, &other_uid).unwrap();
    let mut generations = load(&db_path);
    generations
        .repos
        .insert(other_uid.clone(), RESOLVER_GENERATION + 1);
    std::fs::write(
        sidecar_path(&db_path, RESOLVER_GENERATION_SIDECAR),
        serde_json::to_string(&generations).unwrap(),
    )
    .unwrap();

    let run = || {
        let output = nestweaver_cmd()
            .args([
                "affected-tests",
                "--files",
                "mine.js",
                "--repo",
                "mine-repo",
                "--json",
                "--db",
            ])
            .arg(&db_path)
            .output()
            .unwrap();
        let payload: serde_json::Value = serde_json::from_slice(&output.stdout)
            .unwrap_or_else(|e| panic!("{e}: {}", String::from_utf8_lossy(&output.stdout)));
        (output.status.code(), payload)
    };

    // Counterweight: with no declared link the stale repo is unrelated.
    let (code, payload) = run();
    assert_eq!(code, Some(0), "{payload}");
    assert_ne!(payload["refused"], true, "{payload}");

    let config = dir.path().join("instance.toml");
    std::fs::write(
        &config,
        r#"instance_id = "declared-link"

[snapshot_storage]
backend = "local"
path = "/tmp"

[workspace]
backend = "local"
path = "/tmp"

[inference]
endpoint = "http://localhost:8080"
embedding_model = "model"
summary_model = "model"

[git]
credential_method = "ssh"

[[links]]
from = "mine-repo"
to = "other-repo"
type = "http-api"
"#,
    )
    .unwrap();
    nestweaver_daemon::lifecycle::write_last_successful_config(&db_path, &config).unwrap();

    let (code, payload) = run();
    assert_ne!(code, Some(0), "{payload}");
    assert_eq!(payload["refused"], true, "{payload}");
    assert_eq!(
        payload["resolver_stale_repos"],
        serde_json::json!([other_uid]),
        "{payload}"
    );
}

/// `cross-repo-refs --repo` disambiguates an AMBIGUOUS symbol name (it
/// deliberately never scopes a unique one) through the repo resolver, and
/// reports its failure class like every repo filter.
#[test]
fn cross_repo_refs_repo_filter_keeps_its_failure_class() {
    let dir = tempfile::tempdir().unwrap();
    let (db, exact) = two_web_apps(dir.path());
    let long = "z".repeat(5000);
    assert_repo_filter_classes(&db, exact.to_str().unwrap(), &long, |repo| {
        owned(&["cross-repo-refs", "shared_fn", "--json", "--repo", repo])
    });
}

// nw-735: ordinary CLI invocations must reject invalid targets before autostart.
// The private persisted config also prevents a pre-fix embed RPC from downloading.
struct ExistingDbCliFixture {
    dir: Option<tempfile::TempDir>,
    db: std::path::PathBuf,
    config: std::path::PathBuf,
}

impl ExistingDbCliFixture {
    fn new() -> Self {
        let dir = tempfile::Builder::new()
            .prefix("nw-cli-")
            .tempdir_in("/tmp")
            .unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        for name in [
            "home",
            "config",
            "cache",
            "data",
            "state",
            "run",
            "sock",
            "cwd",
            "authority",
        ] {
            std::fs::create_dir(root.join(name)).unwrap();
        }
        // The registry refuses an authority directory that is not private.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(
                root.join("authority"),
                std::fs::Permissions::from_mode(0o700),
            )
            .unwrap();
        }
        let db = root.join("target.lbug");
        let config = root.join("instance.toml");
        std::fs::write(&config, format!(
            "instance_id = \"cli-existing\"\ndb = \"{}\"\nrepos = []\n[snapshot_storage]\nbackend = \"local\"\npath = \"{}\"\n[workspace]\nbackend = \"local\"\npath = \"{}\"\n[inference]\nendpoint = \"http://127.0.0.1:1\"\nembedding_model = \"unused\"\nsummary_model = \"unused\"\n[embedding]\ncache_dir = \"{}\"\nauto_repair_cache = false\nexternal_endpoint = \"http://127.0.0.1:1\"\nexternal_model = \"unused\"\n[limits]\ndefault_result_limit = 1\n[git]\ncredential_method = \"gh\"\n",
            toml_basic_string(&db), toml_basic_string(&root.join("snapshots")),
            toml_basic_string(&root.join("workspace")), toml_basic_string(&root.join("cache"))
        )).unwrap();
        nestweaver_engine::config::InstanceConfig::from_file(&config).unwrap();
        Self {
            dir: Some(dir),
            db,
            config,
        }
    }

    fn command(&self) -> Command {
        let root = self.db.parent().unwrap();
        let mut cmd = Command::cargo_bin("nestweaver").unwrap();
        for (name, _) in std::env::vars_os() {
            let key = name.to_string_lossy();
            if key.starts_with("NESTWEAVER_")
                || key.starts_with("GIT_")
                || key.starts_with("GITHUB_")
                || key.starts_with("RUNNER_")
                || key == "CI"
            {
                cmd.env_remove(name);
            }
        }
        for (key, folder) in [
            ("HOME", "home"),
            ("XDG_CONFIG_HOME", "config"),
            ("XDG_CACHE_HOME", "cache"),
            ("XDG_DATA_HOME", "data"),
            ("XDG_STATE_HOME", "state"),
            ("XDG_RUNTIME_DIR", "run"),
            ("NESTWEAVER_SOCK_FALLBACK_DIR", "sock"),
        ] {
            cmd.env(key, root.join(folder));
        }
        // The scrub above also removed the redirect cargo injects through
        // `.cargo/config.toml`; without it the CLI child and the daemon it
        // autostarts write records into the account registry (nw-1141). Point
        // it inside the fixture so the records vanish with it.
        cmd.env("NESTWEAVER_AUTHORITY_DIR", root.join("authority"));
        cmd.current_dir(root.join("cwd"))
            .env("NESTWEAVER_DIAGNOSTIC_WIDTH", "1000")
            .env("NESTWEAVER_DAEMON_BOOT_TIMEOUT_SECS", "10")
            .timeout(std::time::Duration::from_secs(15));
        cmd
    }

    fn persist_private_config(&self) {
        // Construct the real durable record without changing this parallel test
        // process's global environment or touching the developer's state root.
        let record =
            nestweaver_daemon::lifecycle::LastSuccessfulConfig::new(&self.db, &self.config)
                .unwrap();
        let parent = self
            .db
            .parent()
            .unwrap()
            .join("state/nestweaver/config-intent")
            .join(&record.database_fingerprint);
        std::fs::create_dir_all(&parent).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&parent, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        let path = parent.join("last-successful-config.json");
        std::fs::write(&path, serde_json::to_vec_pretty(&record).unwrap()).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).unwrap();
        }
    }

    fn tree(&self) -> std::collections::BTreeMap<std::path::PathBuf, (String, Vec<u8>)> {
        fn walk(
            root: &std::path::Path,
            path: &std::path::Path,
            result: &mut std::collections::BTreeMap<std::path::PathBuf, (String, Vec<u8>)>,
        ) {
            for entry in std::fs::read_dir(path).unwrap() {
                let path = entry.unwrap().path();
                let kind = std::fs::symlink_metadata(&path).unwrap().file_type();
                let directory = kind.is_dir();
                result.insert(
                    path.strip_prefix(root).unwrap().to_path_buf(),
                    if directory {
                        ("directory".into(), vec![])
                    } else if kind.is_file() {
                        ("file".into(), std::fs::read(&path).unwrap())
                    } else if kind.is_symlink() {
                        (
                            "symlink".into(),
                            std::fs::read_link(&path)
                                .unwrap()
                                .to_string_lossy()
                                .as_bytes()
                                .to_vec(),
                        )
                    } else {
                        ("special".into(), vec![])
                    },
                );
                if directory {
                    walk(root, &path, result);
                }
            }
        }
        let root = self.db.parent().unwrap();
        let mut result = std::collections::BTreeMap::new();
        walk(root, root, &mut result);
        result
    }
}

/// Whether a process command line is a daemon owned by the fixture rooted at
/// `root`. Linux autostart forks in-process and keeps the `daemon --db <db>
/// start --client-autostart` arguments, while macOS spawns `daemon run`, so
/// both verbs count. The unique fixture root is always required.
fn is_fixture_daemon_command(root: &str, command: &str) -> bool {
    command.contains(root)
        && command.contains("nestweaver")
        && command.contains("daemon")
        && command
            .split_whitespace()
            .any(|word| word == "run" || word == "start")
}

impl Drop for ExistingDbCliFixture {
    fn drop(&mut self) {
        // Only reap a process whose command proves ownership of this unique
        // fixture. Never trust an arbitrary PID file or shared daemon instance.
        let Ok(output) = StdCommand::new("ps")
            .args(["-axo", "pid=,command="])
            .output()
        else {
            if let Some(dir) = self.dir.take() {
                eprintln!(
                    "preserved uninspected daemon fixture: {}",
                    dir.keep().display()
                );
            }
            return;
        };
        let root = self.db.parent().unwrap().to_string_lossy();
        for line in String::from_utf8_lossy(&output.stdout).lines() {
            let line = line.trim();
            let Some((pid, command)) = line.split_once(char::is_whitespace) else {
                continue;
            };
            if pid.parse::<u32>().is_ok() && is_fixture_daemon_command(root.as_ref(), command) {
                let _ = StdCommand::new("kill").args(["-TERM", pid]).status();
            }
        }
        // Wait for a graceful owned shutdown before removing its graph.
        // Preserve evidence rather than unlink files from a still-live daemon.
        for _ in 0..100 {
            let output = StdCommand::new("ps").args(["-axo", "command="]).output();
            let alive = output.as_ref().map_or(true, |out| {
                String::from_utf8_lossy(&out.stdout)
                    .lines()
                    .any(|line| is_fixture_daemon_command(root.as_ref(), line))
            });
            if !alive {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        if let Some(dir) = self.dir.take() {
            eprintln!("preserved owned daemon fixture: {}", dir.keep().display());
        }
    }
}

// nw-1141: the fixture scrubs `NESTWEAVER_*` from its children, which used to
// drop the authority redirect cargo injects and let records reach the account
// registry.
#[test]
fn existing_db_fixture_command_keeps_authority_records_inside_the_fixture() {
    let fixture = ExistingDbCliFixture::new();
    let root = fixture.db.parent().unwrap().to_path_buf();
    let command = fixture.command();
    let authority = command
        .get_envs()
        .find(|(key, _)| *key == std::ffi::OsStr::new("NESTWEAVER_AUTHORITY_DIR"))
        .and_then(|(_, value)| value)
        .expect("the fixture command must carry NESTWEAVER_AUTHORITY_DIR");
    let authority = std::path::Path::new(authority);
    assert!(
        authority.starts_with(&root) && authority.is_dir(),
        "authority dir {} must be an existing directory inside the fixture root {}",
        authority.display(),
        root.display()
    );
}

#[test]
fn existing_db_fixture_reaper_matches_start_and_run_daemons_of_its_own_root_only() {
    let root = "/tmp/nw-cli-abc123";
    // Linux autostart keeps the `start --client-autostart` arguments.
    assert!(is_fixture_daemon_command(
        root,
        "nestweaver daemon --db /tmp/nw-cli-abc123/target.lbug start --client-autostart"
    ));
    // macOS spawns `daemon run`.
    assert!(is_fixture_daemon_command(
        root,
        "/x/nestweaver daemon --db /tmp/nw-cli-abc123/target.lbug run"
    ));
    // Another fixture, a non-daemon command and a non-nestweaver process stay alone.
    assert!(!is_fixture_daemon_command(
        root,
        "nestweaver daemon --db /tmp/nw-cli-zzz999/target.lbug start --client-autostart"
    ));
    assert!(!is_fixture_daemon_command(
        root,
        "nestweaver brain add /tmp/nw-cli-abc123/vault --db /tmp/nw-cli-abc123/target.lbug"
    ));
    assert!(!is_fixture_daemon_command(
        root,
        "tail -f /tmp/nw-cli-abc123/nestweaver-daemon.log restart"
    ));
}

#[cfg(target_os = "linux")]
#[test]
fn existing_db_fixture_autostart_writes_only_inside_its_root_and_is_reaped() {
    let fixture = ExistingDbCliFixture::new();
    let root = fixture.db.parent().unwrap().to_path_buf();
    let authority = root.join("authority");
    fixture
        .command()
        .args(["daemon", "--db"])
        .arg(&fixture.db)
        .arg("start")
        .timeout(std::time::Duration::from_secs(60))
        .assert()
        .success();
    let records = std::fs::read_dir(&authority).unwrap().count();
    assert!(
        records > 0,
        "the daemon start must record its authority inside {}",
        authority.display()
    );
    let root_text = root.to_string_lossy().into_owned();
    let alive = |root_text: &str| {
        let ps = StdCommand::new("ps")
            .args(["-axo", "command="])
            .output()
            .unwrap();
        String::from_utf8_lossy(&ps.stdout)
            .lines()
            .any(|line| is_fixture_daemon_command(root_text, line))
    };
    assert!(
        alive(&root_text),
        "the started daemon must be visible to the reaper before the fixture drops"
    );
    drop(fixture);
    assert!(
        !alive(&root_text),
        "dropping the fixture must reap the daemon it started"
    );
}

/// An existing-database fixture whose config carries one warn-only problem.
fn soft_config_warning_fixture() -> ExistingDbCliFixture {
    let fixture = ExistingDbCliFixture::new();
    let text = std::fs::read_to_string(&fixture.config).unwrap();
    let text = text.replacen("repos = []\n", "", 1);
    let text = format!(
        "{text}\n[[repos]]\nurl = \"https://example.invalid/one\"\nname = \"shared\"\n[[repos]]\nurl = \"https://example.invalid/two\"\nname = \"shared\"\n"
    );
    std::fs::write(&fixture.config, text).unwrap();
    nestweaver_engine::config::InstanceConfig::from_file(&fixture.config).unwrap();
    nestweaver_store::GraphStore::open_or_create(&fixture.db).unwrap();
    fixture
}

fn start_fixture_daemon(fixture: &ExistingDbCliFixture) -> std::process::Output {
    fixture
        .command()
        .args(["daemon", "--db"])
        .arg(&fixture.db)
        .args(["start", "--config"])
        .arg(&fixture.config)
        .timeout(std::time::Duration::from_secs(60))
        .output()
        .unwrap()
}

/// nw-hud6: a `daemon start` that finds the daemon already running starts
/// nothing, so it must not print the config's soft warnings as if that config
/// had just come into force.
#[test]
fn daemon_start_against_a_running_daemon_prints_no_soft_config_warning() {
    let fixture = soft_config_warning_fixture();
    let first = start_fixture_daemon(&fixture);
    assert_eq!(
        first.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&first.stderr)
    );
    let again = start_fixture_daemon(&fixture);
    let stderr = String::from_utf8_lossy(&again.stderr);
    assert_eq!(again.status.code(), Some(0), "{stderr}");
    assert!(
        !stderr.contains("duplicate [[repos]] name"),
        "a no-op start printed the soft warning: {stderr}"
    );
}

/// nw-hud6 counterweight: a start that really spawns the daemon still shows
/// the soft config warning.
#[test]
fn a_real_daemon_start_still_prints_the_soft_config_warning() {
    let fixture = soft_config_warning_fixture();
    let output = start_fixture_daemon(&fixture);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(0), "{stderr}");
    assert_eq!(
        stderr.matches("duplicate [[repos]] name").count(),
        1,
        "a real start prints the warning once: {stderr}"
    );
}

#[test]
fn cli_existing_db_routes_refuse_invalid_targets_without_artifacts() {
    let mut failures = Vec::new();
    for shape in ["absent", "directory", "text", "empty"] {
        for args in [
            vec!["embed"],
            vec!["brain", "reindex-search"],
            vec!["watch-stop"],
            vec!["mcp"],
            vec!["interactions", "forget", "note:missing"],
            vec!["repair", "--dry-run"],
            vec!["extensions", "list", "--json"],
        ] {
            let fixture = ExistingDbCliFixture::new();
            match shape {
                "directory" => std::fs::create_dir(&fixture.db).unwrap(),
                "text" => std::fs::write(&fixture.db, b"important user notes\n").unwrap(),
                "empty" => std::fs::write(&fixture.db, b"").unwrap(),
                _ => {}
            }
            fixture.persist_private_config();
            let before = fixture.tree();
            let mut command = fixture.command();
            command.args(&args).arg("--db").arg(&fixture.db);
            if args[0] == "mcp" {
                command.write_stdin("{\"jsonrpc\":\"2.0\",\"id\":\"cli-invalid-target\",\"method\":\"initialize\",\"params\":{\"protocolVersion\":\"2024-11-05\"}}\n");
            }
            let output = command.output();
            let after = fixture.tree();
            if before != after {
                failures.push(format!(
                    "{shape} {args:?}: fixture tree/bytes changed; before={:?}, after={:?}",
                    before.keys().collect::<Vec<_>>(),
                    after.keys().collect::<Vec<_>>()
                ));
            }
            match output {
                Err(error) => failures.push(format!(
                    "{shape} {args:?}: bounded invocation failed: {error}"
                )),
                Ok(output) => {
                    let stderr = String::from_utf8_lossy(&output.stderr);
                    if output.status.code() != Some(1)
                        || !stderr.contains(&fixture.db.display().to_string())
                    {
                        failures.push(format!("{shape} {args:?}: expected exit 1 and target cause; exit={:?}, stderr={stderr}", output.status.code()));
                    }
                    if args[0] == "mcp" {
                        let frame = String::from_utf8_lossy(&output.stdout)
                            .lines()
                            .find_map(|line| serde_json::from_str::<serde_json::Value>(line).ok());
                        if !frame.as_ref().is_some_and(|frame| {
                            frame["jsonrpc"] == "2.0"
                                && frame["id"] == "cli-invalid-target"
                                && frame["error"].is_object()
                        }) {
                            failures.push(format!(
                                "{shape} MCP: missing correlated JSON-RPC boot error: {:?}",
                                output.stdout
                            ));
                        }
                    }
                }
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
fn cli_operator_siblings_honor_pinned_config_and_db_precedence() {
    let fixture = ExistingDbCliFixture::new();
    let root = fixture.db.parent().unwrap();
    let repo = root.join("configured-repo");
    std::fs::create_dir(&repo).unwrap();
    std::fs::write(
        repo.join("main.js"),
        "export function configuredNeedle() {}\n",
    )
    .unwrap();
    for args in [
        vec!["init"],
        vec!["config", "user.email", "fixture@example.test"],
        vec!["config", "user.name", "Fixture"],
        vec!["add", "main.js"],
        vec!["commit", "-m", "Initial fixture"],
    ] {
        let mut git = StdCommand::new("git");
        for (key, _) in std::env::vars_os() {
            if key.to_string_lossy().starts_with("GIT_") {
                git.env_remove(key);
            }
        }
        let output = git
            .args(&args)
            .current_dir(&repo)
            .env("HOME", root.join("home"))
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_SYSTEM", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    fixture
        .command()
        .timeout(std::time::Duration::from_secs(30))
        .args(["index", "--repo"])
        .arg(&repo)
        .arg("--config")
        .arg(&fixture.config)
        .assert()
        .success();
    let env_db = root.join("environment.lbug");
    let explicit_db = root.join("explicit.lbug");
    drop(nestweaver_store::GraphStore::open_or_create(&env_db).unwrap());
    let explicit = nestweaver_store::GraphStore::open_or_create(&explicit_db).unwrap();
    for i in 0..2 {
        explicit
            .insert_repo(&nestweaver_schema::Repo {
                uid: format!("repo:cli:explicit-{i}"),
                url: format!("file://{}/missing-explicit-{i}", root.display()),
                indexed_sha: "old".into(),
                staleness_commits_behind: 0,
                instance_id: "cli-existing".into(),
                name: Some(format!("explicit-{i}")),
                root_path: Some(
                    root.join(format!("missing-explicit-{i}"))
                        .display()
                        .to_string(),
                ),
            })
            .unwrap();
    }
    drop(explicit);
    // Both stale-check spellings must use config.db before the environment,
    // and explicit --db before config.db. Repo counts distinguish all targets.
    for args in [
        vec!["stale-check", "--json"],
        vec!["brain", "stale-check", "--json"],
    ] {
        let output = fixture
            .command()
            .args(&args)
            .arg("--config")
            .arg(&fixture.config)
            .env("NESTWEAVER_DB", &env_db)
            .output()
            .unwrap();
        assert_eq!(
            output.status.code(),
            Some(0),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(json["repo_count"], 1, "{json}");
        let output = fixture
            .command()
            .args(&args)
            .arg("--config")
            .arg(&fixture.config)
            .arg("--db")
            .arg(&explicit_db)
            .env("NESTWEAVER_DB", &env_db)
            .output()
            .unwrap();
        assert_eq!(
            output.status.code(),
            Some(2),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(json["repo_count"], 2, "{json}");
    }
    for args in [
        vec!["dead-code", "--json", "--repo", "configured-repo"],
        vec!["contracts", "drift", "--json", "--repo", "configured-repo"],
    ] {
        let output = fixture
            .command()
            .args(&args)
            .arg("--config")
            .arg(&fixture.config)
            .env("NESTWEAVER_DB", &env_db)
            .output()
            .unwrap();
        assert_eq!(
            output.status.code(),
            Some(0),
            "{args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(
            json["limit"], 1,
            "the pinned config must reach the operator RPC: {json}"
        );
        let output = fixture
            .command()
            .args(&args)
            .arg("--config")
            .arg(&fixture.config)
            .arg("--db")
            .arg(&explicit_db)
            .output()
            .unwrap();
        assert_eq!(
            output.status.code(),
            Some(2),
            "{args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    fixture
        .command()
        .args(["watch-stop", "--config"])
        .arg(&fixture.config)
        .assert()
        .success();
    fixture
        .command()
        .args(["interactions", "forget", "note:absent", "--config"])
        .arg(&fixture.config)
        .assert()
        .code(2);
    for args in [
        vec!["stale-check", "--json"],
        vec!["brain", "stale-check", "--json"],
        vec!["dead-code", "--json"],
        vec!["contracts", "drift", "--json"],
    ] {
        let bad = root.join("malformed.toml");
        std::fs::write(&bad, "not = [valid").unwrap();
        fixture
            .command()
            .args(&args)
            .arg("--config")
            .arg(&bad)
            .assert()
            .code(1)
            .stderr(contains(bad.display().to_string()));
        let wrong = root.join("foreign.toml");
        let config = std::fs::read_to_string(&fixture.config).unwrap();
        std::fs::write(
            &wrong,
            format!("expected_brain_uuid = \"00000000-0000-4000-8000-000000000001\"\n{config}"),
        )
        .unwrap();
        fixture
            .command()
            .args(&args)
            .arg("--config")
            .arg(&wrong)
            .assert()
            .code(1)
            .stderr(contains("identity"));
    }
}

#[test]
fn cli_index_reports_selected_target_and_searches_from_unrelated_cwd() {
    let fixture = ExistingDbCliFixture::new();
    let repo = fixture.db.parent().unwrap().join("quickstart-repo");
    std::fs::create_dir(&repo).unwrap();
    std::fs::write(
        repo.join("main.js"),
        "export function quickstartNeedle() {}\n",
    )
    .unwrap();
    fixture.persist_private_config();
    let output = fixture
        .command()
        .timeout(std::time::Duration::from_secs(30))
        .args(["index", "--repo"])
        .arg(&repo)
        .arg("--db")
        .arg(&fixture.db)
        .output()
        .unwrap();
    assert_eq!(
        output.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        text.contains(&fixture.db.display().to_string()),
        "successful index must name its database target: {text}"
    );
    for cwd in [&repo, &fixture.db.parent().unwrap().join("cwd")] {
        fixture
            .command()
            .current_dir(cwd)
            .args(["search", "quickstartNeedle", "--json", "--db"])
            .arg(&fixture.db)
            .assert()
            .success()
            .stdout(contains("quickstartNeedle"));
    }
}

#[test]
fn cli_publication_status_diagnoses_unopenable_targets_without_artifacts() {
    for shape in ["absent", "directory", "text", "empty"] {
        let fixture = ExistingDbCliFixture::new();
        match shape {
            "directory" => std::fs::create_dir(&fixture.db).unwrap(),
            "text" => std::fs::write(&fixture.db, b"important user notes\n").unwrap(),
            "empty" => std::fs::write(&fixture.db, b"").unwrap(),
            _ => {}
        }
        fixture.persist_private_config();
        let before = fixture.tree();
        let output = fixture
            .command()
            .args(["publication", "status", "--json", "--db"])
            .arg(&fixture.db)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{shape}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let payload: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        assert!(
            payload.is_object(),
            "diagnostic must return JSON: {payload}"
        );
        assert_eq!(fixture.tree(), before, "{shape}: diagnostic changed files");
    }
}

#[test]
fn cli_publication_status_explicit_root_remains_journal_only() {
    let fixture = ExistingDbCliFixture::new();
    let journal = fixture.db.parent().unwrap().join("journal");
    std::fs::create_dir(&journal).unwrap();
    fixture
        .command()
        .args(["publication", "status", "--json", "--root"])
        .arg(&journal)
        .assert()
        .success();
    assert!(!fixture.db.exists());
}

fn cli_sealed_selection_fixture(
    base: &std::path::Path,
    identity: &nestweaver_store::PublicationIdentity,
    name: &str,
) -> std::path::PathBuf {
    use nestweaver_engine::publication::*;
    let root = default_publication_root(base);
    let slot = slot_path(&root, &identity.publication_uuid).unwrap();
    std::fs::create_dir_all(&slot).unwrap();
    let graph = slot.join(PUBLICATION_GRAPH_FILE);
    let store =
        nestweaver_store::GraphStore::create_with_publication_identity(&graph, identity).unwrap();
    let uid = format!("repo:cli:{name}");
    store
        .insert_repo(&nestweaver_schema::Repo {
            uid: uid.clone(),
            url: format!("file://{}/missing-{name}", base.parent().unwrap().display()),
            indexed_sha: "old".into(),
            staleness_commits_behind: 0,
            instance_id: "cli-existing".into(),
            name: Some(name.into()),
            root_path: Some(
                base.parent()
                    .unwrap()
                    .join(format!("missing-{name}"))
                    .display()
                    .to_string(),
            ),
        })
        .unwrap();
    let generation = store.graph_generation();
    drop(store);
    nestweaver_engine::resolver_generation::record_strict(&graph, &uid).unwrap();
    let engine = format!(
        "{PUBLICATION_GRAPH_FILE}{}",
        nestweaver_store::engine_format::ENGINE_FORMAT_SIDECAR_SUFFIX
    );
    let artifacts = [
        (
            PUBLICATION_GRAPH_FILE.to_string(),
            ArtifactKind::Graph,
            "ladybugdb-graph-v1",
        ),
        (
            engine,
            ArtifactKind::CompatibilityStamp,
            "nestweaver-engine-format-v1",
        ),
    ]
    .into_iter()
    .map(|(path, kind, fingerprint)| {
        let bytes = std::fs::read(slot.join(&path)).unwrap();
        ArtifactDescriptor {
            path,
            kind,
            artifact_schema_version: 1,
            byte_size: bytes.len() as u64,
            blake3: nestweaver_engine::hash::blake3_hex_bytes(&bytes),
            brain_uuid: identity.brain_uuid.clone(),
            publication_uuid: identity.publication_uuid.clone(),
            producer_version: env!("CARGO_PKG_VERSION").into(),
            source_graph_generation: generation,
            algorithm_fingerprint: fingerprint.into(),
        }
    })
    .collect();
    let bundle = PublicationBundleV3 {
        format_version: nestweaver_engine::snapshot::SNAPSHOT_FORMAT_VERSION,
        brain_uuid: identity.brain_uuid.clone(),
        publication_uuid: identity.publication_uuid.clone(),
        producer_version: env!("CARGO_PKG_VERSION").into(),
        source_graph_generation: generation,
        artifacts,
    };
    let bytes = serde_json::to_vec_pretty(&bundle).unwrap();
    std::fs::write(slot.join(PUBLICATION_MANIFEST_FILE), &bytes).unwrap();
    let pointer = CurrentPublicationPointer::new(
        identity,
        None,
        nestweaver_engine::hash::blake3_hex_bytes(&bytes),
    )
    .unwrap();
    std::fs::write(
        current_pointer_path(&root),
        serde_json::to_vec_pretty(&pointer).unwrap(),
    )
    .unwrap();
    assert_eq!(resolve_selected_database(base).unwrap(), graph);
    graph
}

#[test]
fn cli_operator_config_follows_current_on_each_invocation() {
    let fixture = ExistingDbCliFixture::new();
    let base = nestweaver_store::GraphStore::open_or_create(&fixture.db).unwrap();
    let identity = base.publication_identity().unwrap().unwrap();
    drop(base);
    let next = identity.next_publication().unwrap();
    for (identity, name) in [(&identity, "first-slot"), (&next, "second-slot")] {
        let selected = cli_sealed_selection_fixture(&fixture.db, identity, name);
        for args in [
            vec!["stale-check", "--json"],
            vec!["brain", "stale-check", "--json"],
        ] {
            let output = fixture
                .command()
                .args(&args)
                .arg("--config")
                .arg(&fixture.config)
                .output()
                .unwrap();
            assert_eq!(
                output.status.code(),
                Some(2),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
            assert_eq!(json["repo_count"], 1);
            assert!(
                json.to_string().contains(name),
                "must follow the new CURRENT: {json}"
            );
        }
        for args in [
            vec!["dead-code", "--json", "--repo", name],
            vec!["contracts", "drift", "--json", "--repo", name],
        ] {
            let output = fixture
                .command()
                .args(&args)
                .arg("--config")
                .arg(&fixture.config)
                .output()
                .unwrap();
            if args[0] == "dead-code" {
                // This selection fixture intentionally contains a Repo but no
                // source coverage. Its honest refusal must follow CURRENT too.
                assert_eq!(
                    output.status.code(),
                    Some(2),
                    "{}",
                    String::from_utf8_lossy(&output.stderr)
                );
                let value: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
                assert_eq!(value["refused"], true);
                assert_eq!(value["reason"], "repo_index_incomplete");
                assert_eq!(value["incomplete_repos"].as_array().unwrap().len(), 1);
                assert_eq!(
                    value["incomplete_repos"][0]["repo_uid"],
                    format!("repo:cli:{name}")
                );
            } else {
                assert!(
                    output.status.success(),
                    "{}",
                    String::from_utf8_lossy(&output.stderr)
                );
            }
        }
        // Status administration derives the logical root, rather than appending
        // .publications to the selected graph. This route intentionally has no --config.
        let output = fixture
            .command()
            .args(["publication", "status"])
            .env("NESTWEAVER_DB", &fixture.db)
            .output()
            .unwrap();
        assert_eq!(
            output.status.code(),
            Some(0),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let text = String::from_utf8_lossy(&output.stdout);
        assert!(
            text.contains(
                &nestweaver_engine::publication::default_publication_root(&fixture.db)
                    .display()
                    .to_string()
            ),
            "{text}"
        );
        let expected_status = format!(
            "No publication operations in {}",
            nestweaver_engine::publication::default_publication_root(&fixture.db).display()
        );
        let mut physical_failures = Vec::new();
        for use_env in [false, true] {
            let mut command = fixture.command();
            command.args(["publication", "status"]);
            if use_env {
                command.env("NESTWEAVER_DB", &selected);
            } else {
                command.arg("--db").arg(&selected);
            }
            let output = command.output().unwrap();
            let actual = String::from_utf8_lossy(&output.stdout);
            if output.status.code() != Some(0) || actual.trim() != expected_status {
                physical_failures.push(format!("physical target via {} must inspect the logical root: exit={:?}, stdout={actual:?}, stderr={:?}",
                    if use_env { "environment" } else { "--db" }, output.status.code(), String::from_utf8_lossy(&output.stderr)));
            }
        }
        assert!(
            physical_failures.is_empty(),
            "{}",
            physical_failures.join("\n")
        );
        if name == "second-slot" {
            let repo = fixture.db.parent().unwrap().join("selected-index-repo");
            std::fs::create_dir(&repo).unwrap();
            std::fs::write(
                repo.join("main.js"),
                "export function selectedIndexNeedle() {}\n",
            )
            .unwrap();
            let output = fixture
                .command()
                .args(["index", "--repo"])
                .arg(&repo)
                .arg("--config")
                .arg(&fixture.config)
                .output()
                .unwrap();
            assert_eq!(
                output.status.code(),
                Some(0),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            let text = String::from_utf8_lossy(&output.stderr);
            assert!(
                text.contains(&format!("Indexed database: {}", fixture.db.display())),
                "stable target: {text}"
            );
            let selected =
                nestweaver_engine::publication::resolve_selected_database(&fixture.db).unwrap();
            assert!(
                text.contains(&format!("Selected graph: {}", selected.display())),
                "actual slot: {text}"
            );
            fixture
                .command()
                .args(["search", "selectedIndexNeedle", "--json", "--db"])
                .arg(&fixture.db)
                .assert()
                .success()
                .stdout(contains("selectedIndexNeedle"));
        }
        // Stop the owned daemon before constructing the next publication fixture.
        fixture
            .command()
            .args(["daemon", "--db"])
            .arg(&fixture.db)
            .arg("stop")
            .assert()
            .success();
    }
}

/// 12.1.1 (B1): `read-symbols` with a qualifier that names no file or
/// container is not found (exit 2) with `path::name` suggestions, the same as
/// `symbol`. It used to drop the qualifier and answer with another file's
/// symbol, and an owner-less `path::<module>` listed every owner (exit 3).
#[test]
fn read_symbols_qualifier_miss_is_not_found_with_suggestions() {
    let dir = tempfile::tempdir().unwrap();
    let repo_dir = dir.path().join("repo");
    let db_path = dir.path().join("test.lbug");
    std::fs::create_dir_all(repo_dir.join("src")).unwrap();
    for (rel, src) in [
        (
            "src/app.js",
            "const { helper } = require('./util');\nhelper(1);\n",
        ),
        (
            "src/other.js",
            "const { helper } = require('./util');\nhelper(2);\n",
        ),
        (
            "src/util.js",
            "function helper(n) { return n; }\nmodule.exports = { helper };\n",
        ),
        (
            "src/cache.js",
            "class Cache {\n  get(k) { return k; }\n}\nmodule.exports = { Cache };\n",
        ),
    ] {
        std::fs::write(repo_dir.join(rel), src).unwrap();
    }
    nestweaver_cmd()
        .args(["index", "--repo"])
        .arg(&repo_dir)
        .arg("--db")
        .arg(&db_path)
        .assert()
        .success();
    let read = |target: &str, json: bool| {
        let mut cmd = nestweaver_cmd();
        cmd.args(["read-symbols", target, "--db"])
            .arg(&db_path)
            .current_dir(dir.path());
        if json {
            cmd.arg("--json");
        }
        let output = cmd.output().unwrap();
        let payload: serde_json::Value =
            serde_json::from_slice(&output.stdout).unwrap_or(serde_json::Value::Null);
        (
            output.status.code(),
            payload,
            String::from_utf8_lossy(&output.stderr).to_string(),
        )
    };

    // A wrong path.
    let (code, payload, _) = read("nope.js::helper", true);
    assert_eq!(code, Some(2), "{payload}");
    assert_eq!(payload["symbols"], serde_json::json!([]), "{payload}");
    assert_eq!(payload["not_found"], serde_json::json!(["nope.js::helper"]));
    assert_eq!(
        payload["did_you_mean"],
        serde_json::json!(["src/util.js::helper"]),
        "{payload}"
    );
    let (code, _, stderr) = read("nope.js::helper", false);
    assert_eq!(code, Some(2), "{stderr}");
    assert!(
        stderr.contains("Did you mean: src/util.js::helper?"),
        "{stderr}"
    );
    assert!(!stderr.contains("warning:"), "{stderr}");

    // An owner-less `path::<module>`: not found, not every owner.
    let (code, payload, stderr) = read("src/util.js::<module>", true);
    assert_eq!(code, Some(2), "{payload} {stderr}");
    assert_eq!(payload["ambiguous"], serde_json::json!([]), "{payload}");
    assert!(
        !payload.to_string().contains("src/app.js::<module>"),
        "{payload}"
    );

    // A wrong class.
    let (code, payload, _) = read("Nope::get", true);
    assert_eq!(code, Some(2), "{payload}");
    assert_eq!(
        payload["did_you_mean"],
        serde_json::json!(["src/cache.js::Cache::get"]),
        "{payload}"
    );

    // Counterweight: a real qualifier still reads.
    let (code, payload, _) = read("src/cache.js::Cache::get", true);
    assert_eq!(code, Some(0), "{payload}");
    assert_eq!(payload["symbols"][0]["path"], "src/cache.js", "{payload}");
}

/// nw-974: `pr-impact` without `--files` outside a git work tree is refused
/// with a typed diagnostic; it used to surface `git diff`'s usage text, which
/// the classifier then misreported as `Database is empty`.
#[test]
fn pr_impact_outside_git_repo_is_not_database_empty() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("test.lbug");
    drop(nestweaver_store::GraphStore::open_or_create(&db_path).unwrap());
    let non_git = tempfile::tempdir_in("/tmp").unwrap();
    let output = nestweaver_cmd()
        .args(["pr-impact", "--db"])
        .arg(&db_path)
        .current_dir(non_git.path())
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(1), "{stderr}");
    assert!(
        stderr.contains("nestweaver::not_a_git_repository"),
        "{stderr}"
    );
    assert!(stderr.contains("--files"), "{stderr}");
    assert!(!stderr.contains("Database is empty"), "{stderr}");
}

/// nw-974: the refusal is only for the auto-detect path; `--files` still works
/// outside a git work tree.
#[test]
fn pr_impact_files_flag_works_outside_git_repo() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("test.lbug");
    drop(nestweaver_store::GraphStore::open_or_create(&db_path).unwrap());
    let non_git = tempfile::tempdir_in("/tmp").unwrap();
    let output = nestweaver_cmd()
        .args(["pr-impact", "--files", "x.js", "--db"])
        .arg(&db_path)
        .current_dir(non_git.path())
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !stderr.contains("not_a_git_repository"),
        "--files must not hit the git-repository refusal: {stderr}"
    );
    assert!(output.status.success(), "{stderr}");
}

/// nw-974: `--base` also needs a git work tree, so outside one it is refused
/// with the same typed diagnostic.
#[test]
fn pr_impact_base_outside_git_repo_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("test.lbug");
    drop(nestweaver_store::GraphStore::open_or_create(&db_path).unwrap());
    let non_git = tempfile::tempdir_in("/tmp").unwrap();
    let output = nestweaver_cmd()
        .args(["pr-impact", "--base", "main", "--db"])
        .arg(&db_path)
        .current_dir(non_git.path())
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success(), "{stderr}");
    assert!(
        stderr.contains("nestweaver::not_a_git_repository"),
        "{stderr}"
    );
    assert!(!stderr.contains("Database is empty"), "{stderr}");
}

/// 12.1.1 (B4): a repo-relative `pr-impact --files` path resolves against the
/// repo of the working directory (or an explicit `--repo`), not against every
/// indexed repo that happens to have a file at the same relative path.
#[test]
fn pr_impact_files_resolve_against_the_working_repo() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("test.lbug");
    let mut roots = Vec::new();
    for (name, function) in [("alpha", "alphaOnly"), ("beta", "betaOnly")] {
        let root = dir.path().join(name);
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(
            root.join("index.js"),
            format!("function {function}() {{ return 1; }}\n{function}();\n"),
        )
        .unwrap();
        let git = |args: &[&str]| {
            std::process::Command::new("git")
                .args(args)
                .current_dir(&root)
                .output()
                .unwrap()
        };
        git(&["init", "-q"]);
        git(&["add", "-A"]);
        git(&[
            "-c",
            "user.email=t@t",
            "-c",
            "user.name=t",
            "commit",
            "-qm",
            "init",
        ]);
        nestweaver_cmd()
            .args(["index", "--repo"])
            .arg(&root)
            .args(["--name", name, "--db"])
            .arg(&db_path)
            .assert()
            .success();
        roots.push(root);
    }
    let pr_impact = |cwd: &std::path::Path, extra: &[&str]| {
        let output = nestweaver_cmd()
            .args(["pr-impact", "--files", "index.js", "--json", "--db"])
            .arg(&db_path)
            .args(extra)
            .current_dir(cwd)
            .output()
            .unwrap();
        let payload: serde_json::Value =
            serde_json::from_slice(&output.stdout).unwrap_or(serde_json::Value::Null);
        assert!(
            payload.is_object(),
            "stderr: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let names: Vec<String> = payload["changed_symbols"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|s| s["name"].as_str().map(str::to_string))
            .collect();
        (payload, names)
    };

    let (payload, names) = pr_impact(&roots[0], &[]);
    assert!(names.iter().any(|n| n == "alphaOnly"), "{payload}");
    assert!(!names.iter().any(|n| n == "betaOnly"), "{payload}");
    assert_eq!(
        payload["coverage"]["repos_in_scope"]
            .as_array()
            .unwrap()
            .len(),
        1,
        "{payload}"
    );

    // A subdirectory of the repo is the same repo.
    std::fs::create_dir_all(roots[1].join("sub")).unwrap();
    let (payload, names) = pr_impact(&roots[1].join("sub"), &[]);
    assert!(names.iter().any(|n| n == "betaOnly"), "{payload}");
    assert!(!names.iter().any(|n| n == "alphaOnly"), "{payload}");

    // An explicit --repo wins over the working directory.
    let (payload, names) = pr_impact(&roots[0], &["--repo", "beta"]);
    assert!(names.iter().any(|n| n == "betaOnly"), "{payload}");
    assert!(!names.iter().any(|n| n == "alphaOnly"), "{payload}");

    // Review M7: a --repo that names nothing is not found (2), and one that
    // names both repos (a root prefix they share) is ambiguous (3) on the
    // daemon route, not folded into not found.
    let exit = |selector: &str| {
        let output = nestweaver_cmd()
            .args(["pr-impact", "--files", "index.js", "--json", "--db"])
            .arg(&db_path)
            .args(["--repo", selector])
            .current_dir(&roots[0])
            .output()
            .unwrap();
        let payload: serde_json::Value =
            serde_json::from_slice(&output.stdout).unwrap_or(serde_json::Value::Null);
        (output.status.code(), payload)
    };
    let (code, payload) = exit("no-such-repo");
    assert_eq!(code, Some(2), "{payload}");
    assert_eq!(payload["status"], "not_found", "{payload}");
    let shared = dir.path().to_string_lossy().into_owned();
    let (code, payload) = exit(&shared);
    assert_eq!(code, Some(3), "{payload}");
    assert_eq!(payload["status"], "ambiguous", "{payload}");
    assert_eq!(
        payload["candidates"].as_array().map(Vec::len),
        Some(2),
        "{payload}"
    );
}

/// 12.1.1 (V4): an `investigate` scope the caller got wrong is their
/// mistake, said once: an unknown project is not found (exit 2), a malformed
/// scope is a usage error (exit 64). Neither is labelled "Internal error".
#[test]
fn investigate_scope_mistakes_are_user_errors_said_once() {
    let dir = tempfile::tempdir().unwrap();
    let repo_dir = dir.path().join("repo");
    let db_path = dir.path().join("test.lbug");
    std::fs::create_dir_all(&repo_dir).unwrap();
    std::fs::write(
        repo_dir.join("main.js"),
        "function greetV4(name) { return name; }\ngreetV4('x');\n",
    )
    .unwrap();
    nestweaver_cmd()
        .args(["index", "--repo"])
        .arg(&repo_dir)
        .arg("--db")
        .arg(&db_path)
        .assert()
        .success();
    let investigate = |scope: &str, json: bool| {
        let mut cmd = nestweaver_cmd();
        cmd.args(["investigate", "greetV4", "--scope", scope, "--db"])
            .arg(&db_path)
            .arg("--root")
            .arg(&repo_dir);
        if json {
            cmd.arg("--json");
        }
        let output = cmd.output().unwrap();
        (
            output.status.code(),
            String::from_utf8_lossy(&output.stdout).to_string(),
            String::from_utf8_lossy(&output.stderr).to_string(),
        )
    };

    let (code, _, stderr) = investigate("project:no-such-project", false);
    assert_eq!(code, Some(2), "{stderr}");
    assert!(!stderr.contains("Internal error"), "{stderr}");
    assert_eq!(
        stderr.matches("no project named 'no-such-project'").count(),
        1,
        "said once: {stderr}"
    );
    let (code, stdout, stderr) = investigate("project:no-such-project", true);
    assert_eq!(code, Some(2), "{stderr}");
    let payload: serde_json::Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(payload["error"], "not found", "{payload}");
    assert_eq!(payload["scope"], "project:no-such-project", "{payload}");

    let (code, _, stderr) = investigate("bogus", false);
    assert_eq!(code, Some(64), "{stderr}");
    assert!(!stderr.contains("Internal error"), "{stderr}");
    assert_eq!(
        stderr.matches("unknown scope 'bogus'").count(),
        1,
        "{stderr}"
    );

    // Counterweight: a valid scope still answers.
    let (code, _, stderr) = investigate("all", false);
    assert_eq!(code, Some(0), "{stderr}");
}

/// 12.1.1 (B9, B6): misses exit 2 and usage errors 64 on the commands that
/// used to exit 0 or 1, and `hubs --repo` names a miss `"error":"not found"`
/// like every other not-found envelope.
#[test]
fn not_found_and_usage_exit_codes_are_consistent() {
    let dir = tempfile::tempdir().unwrap();
    let repo_dir = dir.path().join("repo");
    let db_path = dir.path().join("test.lbug");
    std::fs::create_dir_all(&repo_dir).unwrap();
    std::fs::write(
        repo_dir.join("main.js"),
        "function exitCodeTarget(name) { return name; }\nexitCodeTarget('x');\n",
    )
    .unwrap();
    nestweaver_cmd()
        .args(["index", "--repo"])
        .arg(&repo_dir)
        .arg("--db")
        .arg(&db_path)
        .assert()
        .success();
    let config = dir.path().join("instance.toml");
    std::fs::write(
        &config,
        format!(
            "instance_id = \"exit-codes\"\n\n\
             [snapshot_storage]\nbackend = \"local\"\npath = \"{0}/snapshots\"\n\n\
             [workspace]\nbackend = \"local\"\npath = \"{0}/workspace\"\n\n\
             [inference]\nendpoint = \"http://localhost:11434\"\n\
             embedding_model = \"nomic-embed-text\"\nsummary_model = \"qwen2.5-coder:7b\"\n\n\
             [git]\ncredential_method = \"gh\"\n\n\
             [[features]]\nname = \"checkout\"\nrepos = []\nentry_points = [\"exitCodeTarget\"]\n",
            dir.path().display()
        ),
    )
    .unwrap();
    let run = |args: &[&str]| {
        let output = nestweaver_cmd()
            .args(args)
            .arg("--db")
            .arg(&db_path)
            .current_dir(dir.path())
            .output()
            .unwrap();
        (
            output.status.code(),
            String::from_utf8_lossy(&output.stdout).to_string(),
            String::from_utf8_lossy(&output.stderr).to_string(),
        )
    };
    let config_arg = config.to_string_lossy().to_string();

    let (code, _, stderr) = run(&[
        "context",
        "--feature",
        "nosuchfeature",
        "--config",
        &config_arg,
    ]);
    assert_eq!(code, Some(2), "context --feature miss: {stderr}");
    assert!(stderr.contains("nosuchfeature"), "{stderr}");
    let (code, stdout, stderr) = run(&[
        "context",
        "--feature",
        "nosuchfeature",
        "--config",
        &config_arg,
        "--json",
    ]);
    assert_eq!(code, Some(2), "{stderr}");
    let payload: serde_json::Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(payload["error"], "not found", "{payload}");
    assert_eq!(payload["feature"], "nosuchfeature", "{payload}");

    let (code, _, stderr) = run(&["summary", "--level", "symbol", "--target", "zzzqqqnot"]);
    assert_eq!(code, Some(2), "summary --target miss: {stderr}");
    let (code, _, stderr) = run(&["summary", "--level", "bogus"]);
    assert_eq!(code, Some(64), "summary --level bogus: {stderr}");
    // Counterweight: a target that matches still succeeds.
    let (code, _, stderr) = run(&["summary", "--level", "symbol", "--target", "exitCodeTarget"]);
    assert_eq!(code, Some(0), "{stderr}");

    let (code, stdout, stderr) = run(&["investigate", "exitCodeTarget", "--json"]);
    assert_eq!(code, Some(0), "{stderr}");
    let bundle: serde_json::Value = serde_json::from_str(&stdout).unwrap();
    let bundle_id = bundle["bundle_id"].as_str().unwrap().to_string();
    let (code, _, stderr) = run(&["investigate-expand", &bundle_id, "--targets", "zzzz"]);
    assert_eq!(
        code,
        Some(2),
        "investigate-expand with nothing resolved: {stderr}"
    );

    let (code, stdout, stderr) = run(&["hubs", "--repo", "zzz-no-such-repo", "--json"]);
    assert_eq!(code, Some(2), "{stderr}");
    let payload: serde_json::Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(payload["error"], "not found", "{payload}");
}

/// A source name the graph cannot hold is a usage error, refused before any
/// database or daemon is touched: a stored NUL name used to break every later
/// vault listing, including the one `brain remove` needs.
#[test]
fn brain_add_refuses_a_control_character_name_before_touching_the_database() {
    let dir = tempfile::tempdir().unwrap();
    let vault = dir.path().join("vault");
    std::fs::create_dir_all(&vault).unwrap();
    let db_path = dir.path().join("never-created.lbug");
    for name in ["\u{1b}[31mevil", "a\nb", "   "] {
        let mut cmd = Command::cargo_bin("nestweaver").unwrap();
        let output = cmd
            .env("NESTWEAVER_DIAGNOSTIC_WIDTH", "1000")
            .args(["brain", "add"])
            .arg(&vault)
            .args(["--name", name, "--db"])
            .arg(&db_path)
            .timeout(std::time::Duration::from_secs(20))
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(64), "{name:?}");
        assert!(
            String::from_utf8_lossy(&output.stderr).contains("invalid --name"),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    assert!(
        !db_path.exists(),
        "nothing may be written for a refused name"
    );
}

/// An isolated command for the QA fix-round tests below: every root a daemon
/// lookup could touch points into `scratch`.
fn qa_isolated_cmd(scratch: &std::path::Path) -> Command {
    let mut cmd = nestweaver_cmd();
    cmd.env_remove("NESTWEAVER_DB")
        .env("HOME", scratch.join("home"))
        .env("XDG_STATE_HOME", scratch.join("state"))
        .env("XDG_RUNTIME_DIR", scratch.join("runtime"))
        .env("XDG_CONFIG_HOME", scratch.join("config"))
        .env("XDG_DATA_HOME", scratch.join("data"))
        .env("XDG_CACHE_HOME", scratch.join("cache"))
        .env("NESTWEAVER_SOCK_FALLBACK_DIR", scratch.join("fallback"));
    cmd
}

/// A file that passes the read-path admission (`LBUG` header) without a real
/// graph behind it: enough for commands that must refuse or no-op first.
fn qa_fake_lbug(dir: &std::path::Path) -> std::path::PathBuf {
    let db = dir.join("fake.lbug");
    let mut bytes = b"LBUG".to_vec();
    bytes.resize(4096, 0);
    std::fs::write(&db, bytes).unwrap();
    db
}

/// QA (LOW): `watch-stop` with no daemon running AUTOSTARTED one. Stopping
/// must not start anything: no daemon means no watcher, exit 0.
#[test]
fn watch_stop_without_a_daemon_does_not_start_one() {
    let scratch = tempfile::tempdir().unwrap();
    let db = qa_fake_lbug(scratch.path());
    let output = qa_isolated_cmd(scratch.path())
        .env_remove("NESTWEAVER_NO_DAEMON")
        .env_remove("NESTWEAVER_ALLOW_NO_DAEMON")
        .args(["watch-stop", "--db"])
        .arg(&db)
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    assert!(stderr.contains("No daemon is running"), "{stderr}");
    assert!(
        !scratch.path().join("state").join("nestweaver").exists()
            || std::fs::read_dir(scratch.path().join("state").join("nestweaver"))
                .unwrap()
                .flatten()
                .all(|entry| !entry.path().join("daemon.log").exists()),
        "no daemon may have been started"
    );
}

/// QA (LOW): `interactions clear --db /nonexistent` exited 0.
#[test]
fn interactions_clear_on_a_missing_database_fails() {
    let scratch = tempfile::tempdir().unwrap();
    qa_isolated_cmd(scratch.path())
        .args(["interactions", "clear", "--db"])
        .arg(scratch.path().join("nope.lbug"))
        .assert()
        .failure()
        .stderr(contains("not found"));
}

/// QA (LOW): `--json` failures for an unusable database printed nothing on
/// stdout. They now carry an envelope a script can branch on.
#[test]
fn json_database_problems_write_an_envelope_on_stdout() {
    let scratch = tempfile::tempdir().unwrap();
    let not_a_db = scratch.path().join("text.lbug");
    std::fs::write(&not_a_db, "not a database at all").unwrap();
    for db in [
        scratch.path().join("nope.lbug"),
        not_a_db,
        scratch.path().to_path_buf(),
    ] {
        let output = qa_isolated_cmd(scratch.path())
            .args(["search", "anything", "--json", "--db"])
            .arg(&db)
            .output()
            .unwrap();
        assert!(!output.status.success(), "{}", db.display());
        let stdout = String::from_utf8_lossy(&output.stdout);
        let envelope: serde_json::Value = serde_json::from_str(stdout.trim()).unwrap_or_else(|e| {
            panic!(
                "{}: stdout is not one JSON envelope ({e}): {stdout:?}",
                db.display()
            )
        });
        assert_eq!(envelope["error"], "database unavailable", "{envelope}");
        assert!(envelope["message"].as_str().is_some_and(|m| !m.is_empty()));
    }
}

/// nw-980: a `--db` that yields no bytes and is not a regular file (the
/// reported case is /dev/null) gets the same `--json` envelope as the other
/// database refusals; a zero-byte regular file keeps its `db_no_schema` code.
#[cfg(unix)]
#[test]
fn search_json_dev_null_prints_database_envelope() {
    let scratch = tempfile::tempdir().unwrap();
    let run = |db: &std::path::Path| {
        let output = qa_isolated_cmd(scratch.path())
            .args(["search", "--json", "--db"])
            .arg(db)
            .arg("foo")
            .output()
            .unwrap();
        assert!(!output.status.success(), "{}", db.display());
        let stdout = String::from_utf8_lossy(&output.stdout);
        serde_json::from_str::<serde_json::Value>(stdout.trim()).unwrap_or_else(|e| {
            panic!(
                "{}: stdout is not one JSON envelope ({e}): {stdout:?} / stderr {}",
                db.display(),
                String::from_utf8_lossy(&output.stderr)
            )
        })
    };
    let envelope = run(std::path::Path::new("/dev/null"));
    assert_eq!(envelope["error"], "database unavailable", "{envelope}");
    assert!(
        envelope["code"]
            .as_str()
            .is_some_and(|code| code.starts_with("nestweaver::")),
        "{envelope}"
    );
    // Same code the sibling refusals (directory, non-LBUG header) carry.
    let sibling = run(scratch.path());
    assert_eq!(envelope["code"], sibling["code"], "{envelope} vs {sibling}");
    assert!(envelope["message"].as_str().is_some_and(|m| !m.is_empty()));

    let zero_byte = scratch.path().join("zero.lbug");
    std::fs::write(&zero_byte, b"").unwrap();
    let envelope = run(&zero_byte);
    assert_eq!(envelope["code"], "nestweaver::db_no_schema", "{envelope}");
}

/// QA (LOW): `NESTWEAVER_DB=` (empty) resolved to the path "" instead of
/// counting as unset.
#[test]
fn an_empty_nestweaver_db_counts_as_unset() {
    let scratch = tempfile::tempdir().unwrap();
    let output = qa_isolated_cmd(scratch.path())
        .current_dir(scratch.path())
        .env("NESTWEAVER_DB", "")
        .args(["interactions", "clear"])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("nestweaver.lbug"),
        "an empty NESTWEAVER_DB must fall back to the default database: {stderr}"
    );
}

/// QA (LOW): an invalid tuning variable was ignored without a word, and
/// tracing output carried ANSI colour into a pipe.
#[test]
fn an_invalid_tuning_variable_is_named_in_a_plain_warning() {
    let scratch = tempfile::tempdir().unwrap();
    let db = qa_fake_lbug(scratch.path());
    let output = qa_isolated_cmd(scratch.path())
        .env("NESTWEAVER_LBUG_MAX_DB_SIZE", "lots")
        .args(["instance", "identity", "--db"])
        .arg(&db)
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("NESTWEAVER_LBUG_MAX_DB_SIZE") && stderr.contains("lots"),
        "the ignored value must be named: {stderr}"
    );
    assert!(
        !stderr.contains('\u{1b}'),
        "non-TTY stderr must carry no ANSI: {stderr:?}"
    );
}

/// `hooks --install` from a subdirectory wrote `--db <subdir>/nestweaver.lbug`
/// into the hook, but git runs the hook from the repository root. The default
/// database resolves against the root, and the missing-database hint quotes it.
#[test]
fn hooks_install_from_a_subdirectory_binds_the_root_database() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path().join("my repo");
    let sub = repo.join("src/inner");
    std::fs::create_dir_all(&sub).unwrap();
    let init = StdCommand::new("git")
        .args(["init", "-q"])
        .current_dir(&repo)
        .output();
    if !init.is_ok_and(|out| out.status.success()) {
        eprintln!("skipping: git not available");
        return;
    }
    let root = repo.canonicalize().unwrap();

    let output = nestweaver_cmd()
        .args(["hooks", "--install"])
        .current_dir(&sub)
        .env_remove("NESTWEAVER_DB")
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let stderr = String::from_utf8_lossy(&output.stderr);

    let hook = std::fs::read_to_string(root.join(".git/hooks/pre-push")).unwrap();
    let db = root.join("nestweaver.lbug");
    let quoted = format!("'{}'", db.display());
    assert!(hook.contains(&format!("--db {quoted}")), "{hook}");
    assert!(!hook.contains("inner"), "{hook}");
    assert!(
        stderr.contains(&format!("--repo '{}' --db {quoted}", root.display())),
        "{stderr}"
    );
    assert!(!stderr.contains("core.hooksPath"), "{stderr}");
}

/// nw942: the producer succeeds for Unique, but the CLI used to discard Same
/// while narrowing the response into the engine's ranking result.
#[test]
fn mixed_context_ambiguity_survives_both_daemon_cli_decoders() {
    let fixture = ExistingDbCliFixture::new();
    let root = fixture.db.parent().unwrap();
    let vault = root.join("vault");
    for (path, body) in [
        ("a/Same.md", "# Same\n\nFirst ambiguous note.\n"),
        ("b/Same.md", "# Same\n\nSecond ambiguous note.\n"),
        ("Unique.md", "# Unique\n\nUseful unique context.\n"),
    ] {
        let path = vault.join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, body).unwrap();
    }
    let mut config = std::fs::read_to_string(&fixture.config).unwrap();
    config.push_str(
        "\n[[features]]\nname = 'mixed'\nrepos = []\nentry_points = ['Same', 'Unique']\n",
    );
    std::fs::write(&fixture.config, config).unwrap();
    let indexed = fixture
        .command()
        .env_remove("NESTWEAVER_NO_DAEMON")
        .env_remove("NESTWEAVER_ALLOW_NO_DAEMON")
        .timeout(std::time::Duration::from_secs(90))
        .args(["brain", "add"])
        .arg(&vault)
        .arg("--config")
        .arg(&fixture.config)
        .output()
        .unwrap();
    assert_exit(&indexed, 0, "index owned ambiguity fixture");
    let valid = fixture
        .command()
        .env_remove("NESTWEAVER_NO_DAEMON")
        .env_remove("NESTWEAVER_ALLOW_NO_DAEMON")
        .args([
            "brain",
            "context",
            "Unique",
            "--json",
            "--token-budget",
            "6000",
            "--config",
        ])
        .arg(&fixture.config)
        .output()
        .unwrap();
    assert_exit(&valid, 0, "valid-only control");
    let valid: serde_json::Value = serde_json::from_slice(&valid.stdout).unwrap();
    assert!(
        !valid["connected"].as_array().unwrap().is_empty(),
        "{valid}"
    );
    for command in [
        vec!["brain", "context", "Same", "Unique"],
        vec!["context", "--feature", "mixed"],
    ] {
        for json in [true, false] {
            let mut invocation = fixture.command();
            invocation
                .env_remove("NESTWEAVER_NO_DAEMON")
                .env_remove("NESTWEAVER_ALLOW_NO_DAEMON")
                .args(&command)
                .args(["--token-budget", "6000", "--config"])
                .arg(&fixture.config);
            if json {
                invocation.arg("--json");
            }
            let output = invocation.output().unwrap();
            assert_exit(&output, 0, "mixed context must preserve success");
            if json {
                let value: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
                assert_eq!(value["connected"], valid["connected"], "{value}");
                assert_eq!(value["ambiguous_seeds"][0]["seed"], "Same", "{value}");
                assert_eq!(value["ambiguous_seeds"][0]["candidate_total"], 2);
                assert_eq!(value["ambiguous_seeds"][0]["candidates_returned"], 2);
                assert!(value.get("unresolved_seeds").is_none(), "{value}");
                let candidates = value["ambiguous_seeds"][0]["candidates"]
                    .as_array()
                    .unwrap();
                assert!(
                    candidates
                        .iter()
                        .any(|c| c["file_path"].as_str().unwrap().ends_with("a/Same.md"))
                );
                assert!(
                    candidates
                        .iter()
                        .any(|c| c["file_path"].as_str().unwrap().ends_with("b/Same.md"))
                );
            } else {
                let text = String::from_utf8(output.stdout).unwrap();
                for expected in [
                    "Unique",
                    "Ambiguous seeds",
                    "Same",
                    "2 of 2",
                    "a/Same.md",
                    "b/Same.md",
                ] {
                    assert!(text.contains(expected), "missing {expected}: {text}");
                }
            }
        }
    }
    for (seed, exit) in [("Same", 3), ("absent-never-a-note", 2)] {
        let output = fixture
            .command()
            .env_remove("NESTWEAVER_NO_DAEMON")
            .env_remove("NESTWEAVER_ALLOW_NO_DAEMON")
            .args([
                "brain",
                "context",
                seed,
                "--json",
                "--token-budget",
                "6000",
                "--config",
            ])
            .arg(&fixture.config)
            .output()
            .unwrap();
        assert_exit(&output, exit, "no-success compatibility control");
    }
    let stopped = fixture
        .command()
        .env_remove("NESTWEAVER_NO_DAEMON")
        .env_remove("NESTWEAVER_ALLOW_NO_DAEMON")
        .args(["daemon", "--db"])
        .arg(&fixture.db)
        .arg("stop")
        .output()
        .unwrap();
    assert_exit(&stopped, 0, "stop owned ambiguity fixture");
}
