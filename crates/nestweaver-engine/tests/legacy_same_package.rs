use std::path::Path;
use std::process::Command;

use nestweaver_engine::index::{incremental_index, index_directory};
use nestweaver_store::GraphStore;

fn git(repo: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .args([
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            "commit.gpgSign=false",
            "-c",
            "user.name=Legacy index fixture",
            "-c",
            "user.email=fixture@example.invalid",
        ])
        .args(args)
        .current_dir(repo)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap().trim().to_owned()
}

#[test]
fn legacy_incremental_refreshes_same_package_evidence_when_non_winner_changes() {
    let temp = tempfile::tempdir().unwrap();
    let repo = temp.path().join("repo");
    std::fs::create_dir(&repo).unwrap();
    git(&repo, &["init", "-q"]);
    std::fs::write(repo.join("a.py"), "def helper():\n    return 1\n").unwrap();
    std::fs::write(
        repo.join("caller.py"),
        "def fallback():\n    return helper()\n",
    )
    .unwrap();
    std::fs::write(
        repo.join("explicit.py"),
        "from a import helper as explicit_helper\n\ndef exact():\n    return explicit_helper()\n",
    )
    .unwrap();

    let commit = || {
        git(&repo, &["add", "-A"]);
        git(&repo, &["commit", "-qm", "candidate change"]);
        git(&repo, &["rev-parse", "HEAD"])
    };
    let url = "https://example.invalid/legacy-same-package";
    let db = temp.path().join("incremental.lbug");
    index_directory(&repo, &db, "test", url, &commit()).unwrap();
    let calls = |db: &Path| {
        let store = GraphStore::open(db).unwrap();
        let mut calls: Vec<_> = store
            .load_typed_edges()
            .unwrap()
            .into_iter()
            .filter(|(_, _, kind, _, _)| kind == "CALLS")
            .collect();
        calls.sort_by(|left, right| (&left.0, &left.1).cmp(&(&right.0, &right.1)));
        calls
    };
    let initial = calls(&db);
    assert_eq!(initial.len(), 2, "{initial:?}");
    assert!(initial.iter().any(|edge| edge.4.contains("same_package")));
    assert!(initial.iter().any(|edge| edge.3 > 0.5));

    let runner_up = repo.join("b.py");
    for (step, ambiguous) in [("add", true), ("remove", false)] {
        if ambiguous {
            std::fs::write(&runner_up, "def helper():\n    return 2\n").unwrap();
        } else {
            std::fs::remove_file(&runner_up).unwrap();
        }
        let head = commit();
        let result = incremental_index(&repo, &db, "test", url).unwrap();
        assert!(!result.fell_back_to_full, "{step}");

        let rebuilt = temp.path().join(format!("rebuilt-{step}.lbug"));
        index_directory(&repo, &rebuilt, "test", url, &head).unwrap();
        let actual = calls(&db);
        assert_eq!(actual, calls(&rebuilt), "{step}");
        assert_eq!(
            actual
                .iter()
                .any(|edge| edge.4.contains("2 equally ranked candidate files")),
            ambiguous,
            "{step}: {actual:?}"
        );
    }
}
