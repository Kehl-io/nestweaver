//! Rebuild legacy link derivation without expanding the indexed source scope.

use super::*;
use std::collections::BTreeMap;
use std::path::Component;
use std::time::Duration;

/// Bump whenever the wikilink resolver would store a different edge or
/// confidence for the same notes: the daemon then re-derives every vault
/// recorded at an older version, so no brain keeps links scored by the old
/// rules until someone happens to refresh it.
///
/// 2: an exact, unique name match resolves at 1.0 instead of a 0.90-0.95
/// filename tier.
/// 3: URL-path decoding and registered-root absolute Markdown note identity.
/// 4: CRLF frontmatter and CommonMark code/comment/math link and tag masking.
/// 5: nw-957/nw-976: heading-path wikilink anchors, collision-free duplicate
/// heading slugs, no tags from wikilink text, and block ids inside code are not
/// block references.
/// 7: Comrak 1.4 fixes nested Markdown links and heading text; refresh notes
/// to remove invalid outer links and replace old heading identities.
/// 8: Comrak 1.5 preserves inline code after an unmatched backtick run.
/// Re-derive notes whose heading text and link masking came from older parses.
pub const MARKDOWN_LINK_DERIVATION_VERSION: u32 = 8;
const MAX_CAPTURE_BYTES: usize = 256 * 1024 * 1024;
const MAX_CAPTURE_NOTES: usize = 100_000;
const PREPARATION_BUDGET: Duration = Duration::from_secs(60);

fn migration_ignore(root: &Path) -> anyhow::Result<GlobSet> {
    use std::io::Read;
    let path = root.join(".brainignore");
    let mut file = match std::fs::File::open(&path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return crate::brainignore::load_brain_ignore(root, &[]);
        }
        Err(error) => {
            return Err(error).with_context(|| {
                format!("read vault derivation ignore policy {}", path.display())
            });
        }
    };
    let mut content = String::new();
    (&mut file)
        .take(64 * 1024 + 1)
        .read_to_string(&mut content)
        .with_context(|| format!("read vault derivation ignore policy {}", path.display()))?;
    anyhow::ensure!(
        content.len() <= 64 * 1024,
        "vault ignore policy {} exceeds migration budget",
        path.display()
    );
    // nw-684 review: the indexer's parser and error contexts (file + line),
    // so the migration and the index can never read one file two ways.
    crate::brainignore::build_ignore_set(&path, Some(&content), &[])
}

struct CapturedNotes {
    root: PathBuf,
    sources: BTreeMap<PathBuf, String>,
    limit: u64,
}

impl ContentReader for CapturedNotes {
    fn read_file(&self, path: &Path) -> anyhow::Result<String> {
        self.sources
            .get(path)
            .cloned()
            .context("note outside captured indexed inventory")
    }
    fn list_files(&self) -> anyhow::Result<Vec<PathBuf>> {
        Ok(self.sources.keys().cloned().collect())
    }
    fn file_meta_nanos(&self, path: &Path) -> anyhow::Result<Option<(u64, u64)>> {
        Ok(Some((
            0,
            self.sources
                .get(path)
                .context("unknown captured note")?
                .len() as u64,
        )))
    }
    fn root(&self) -> &Path {
        &self.root
    }
    fn version_id(&self) -> &str {
        "captured-markdown-derivation-v1"
    }
    fn max_source_file_bytes(&self) -> u64 {
        self.limit
    }
}

fn checked_relative(path: &str, has_file: &dyn Fn(&Path) -> bool) -> anyhow::Result<PathBuf> {
    let path = PathBuf::from(path);
    anyhow::ensure!(
        !path.as_os_str().is_empty()
            && path
                .components()
                .all(|component| matches!(component, Component::Normal(_))),
        "legacy note path is not a canonical relative path"
    );
    anyhow::ensure!(
        is_markdown(&path) && !path_has_vault_skip_dir(&path, has_file),
        "indexed note is excluded by the current vault policy"
    );
    Ok(path)
}

fn capture_notes(
    reader: &dyn ContentReader,
    paths: &[String],
    ignore_set: &GlobSet,
    check: &impl Fn() -> anyhow::Result<()>,
) -> anyhow::Result<CapturedNotes> {
    anyhow::ensure!(
        paths.len() <= MAX_CAPTURE_NOTES,
        "vault derivation note budget exceeded"
    );
    // Enumeration applies the provider's current eligibility without reading
    // unindexed source bodies. Any previously indexed exclusion blocks this
    // migration instead of becoming a deletion or a scope expansion.
    let eligible: HashSet<_> = reader.list_files()?.into_iter().collect();
    let mut sources = BTreeMap::new();
    let mut total = 0usize;
    for path in paths {
        check()?;
        let relative = checked_relative(path, &|probe| reader.has_file(probe))?;
        anyhow::ensure!(
            eligible.contains(&relative)
                && reader.accepts_path(&relative)
                && !crate::brainignore::is_ignored(path, ignore_set),
            "indexed note is unavailable or excluded: {path}"
        );
        let source = reader
            .read_file(&relative)
            .with_context(|| format!("read indexed note {path}"))?;
        anyhow::ensure!(
            source.len() as u64 <= reader.max_source_file_bytes(),
            "indexed note exceeds current size limit: {path}"
        );
        total = total
            .checked_add(source.len())
            .context("vault derivation size overflow")?;
        anyhow::ensure!(
            total <= MAX_CAPTURE_BYTES,
            "vault derivation byte budget exceeded"
        );
        // The ordinary full indexer tolerates parse failures. A migration may
        // not convert one into missing rows, so reject before entering it.
        parse_markdown(path, &source).with_context(|| format!("parse indexed note {path}"))?;
        anyhow::ensure!(
            sources.insert(relative, source).is_none(),
            "duplicate indexed note path: {path}"
        );
    }
    check()?;
    Ok(CapturedNotes {
        root: reader.root().to_path_buf(),
        sources,
        limit: reader.max_source_file_bytes(),
    })
}

/// Refresh every already-indexed note using the current link algorithm.
///
/// The caller must hold the daemon's writer and shutdown ownership throughout
/// this call and establish search debt first. This function returns the full
/// publication outcome; it never certifies a durable migration record. The
/// caller must finish search/publication reconciliation before doing so.
pub fn refresh_indexed_markdown_derivation(
    reader: &dyn ContentReader,
    store: &GraphStore,
    vault: &Vault,
    cancelled: impl Fn() -> bool,
) -> anyhow::Result<MarkdownRefreshResult> {
    let started = Instant::now();
    let check = || {
        anyhow::ensure!(!cancelled(), "vault derivation preparation cancelled");
        anyhow::ensure!(
            started.elapsed() < PREPARATION_BUDGET,
            "vault derivation preparation budget exceeded"
        );
        Ok(())
    };
    check()?;
    anyhow::ensure!(
        vault_uid(&vault.instance_id, &reader.root().to_string_lossy()) == vault.uid,
        "vault derivation source identity mismatch"
    );
    let (notes, integrity) = store.with_read_deadline(started + PREPARATION_BUDGET, || {
        store.list_notes_with_integrity(Some(&vault.uid))
    })?;
    anyhow::ensure!(
        integrity.is_complete(),
        "vault derivation inventory is incomplete"
    );
    let mut paths = Vec::with_capacity(notes.len());
    for note in notes {
        anyhow::ensure!(
            note.vault_uid == vault.uid && note.uid == note_uid(&vault.uid, &note.file_path),
            "vault derivation note identity mismatch"
        );
        paths.push(note.file_path);
    }
    let ignore_set = migration_ignore(reader.root())?;
    let captured = capture_notes(reader, &paths, &ignore_set, &check)?;
    index_into_store_with_write_gate(
        &captured,
        store,
        &vault.instance_id,
        &vault.name,
        &ignore_set,
        None,
        || {
            // Capture again before the transaction: source changes must not
            // let an older snapshot certify the current indexed inventory.
            let current_ignore = migration_ignore(reader.root())?;
            let current = capture_notes(reader, &paths, &current_ignore, &check)?;
            anyhow::ensure!(
                current.sources == captured.sources,
                "vault source changed during derivation preparation"
            );
            check()
        },
    )
}

/// Reconcile an explicitly changed registered vault policy against the whole
/// filesystem inventory. Unlike a legacy algorithm migration, changing the
/// policy authorizes removing newly excluded notes and discovering newly
/// eligible ones. Keep the normal full-refresh publication and yielding rules.
pub fn refresh_registered_markdown_policy<G, F>(
    reader: &dyn ContentReader,
    store: &GraphStore,
    vault: &Vault,
    extra_ignore_patterns: &[String],
    mut acquire_write_guard: F,
) -> anyhow::Result<MarkdownRefreshResult>
where
    F: FnMut() -> anyhow::Result<G>,
{
    use crate::markdown_derivation::{CoverageScope, coverage_identity};
    let expected = coverage_identity(
        reader.root(),
        extra_ignore_patterns,
        reader.max_source_file_bytes(),
        CoverageScope::FullRegisteredPolicy,
    )?;
    let ignore_set = crate::brainignore::load_brain_ignore(reader.root(), extra_ignore_patterns)?;
    index_into_store_with_write_gate(
        reader,
        store,
        &vault.instance_id,
        &vault.name,
        &ignore_set,
        None,
        || {
            let guard = acquire_write_guard()?;
            let current = coverage_identity(
                reader.root(),
                extra_ignore_patterns,
                reader.max_source_file_bytes(),
                CoverageScope::FullRegisteredPolicy,
            )?;
            anyhow::ensure!(
                current == expected,
                "vault ignore policy changed during inventory reconciliation; retrying"
            );
            Ok(guard)
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registered_policy_refresh_reconciles_exclusions_and_inclusions() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        std::fs::create_dir(root.join("backups")).unwrap();
        std::fs::write(root.join("keep.md"), "# Keep\n\n[[Old]]\n").unwrap();
        std::fs::write(root.join("backups/old.md"), "# Old\n\nbackup\n").unwrap();
        let (_, store) = index_markdown_directory_in_memory(&root, "test", "vault").unwrap();
        let vault = store.list_vaults(None).unwrap().remove(0);
        let reader = filesystem_vault_reader(&root, crate::index_limits::NoteLimits::default())
            .strict_enumeration();
        std::fs::write(root.join(".brainignore"), "backups/**\n").unwrap();
        let legacy = refresh_indexed_markdown_derivation(&reader, &store, &vault, || false);
        assert!(
            format!(
                "{:#}",
                legacy
                    .err()
                    .expect("legacy migration must refuse excluded inventory")
            )
            .contains("excluded")
        );
        let result =
            refresh_registered_markdown_policy(&reader, &store, &vault, &[], || Ok(())).unwrap();
        assert_eq!(result.index.notes_count, 1);
        let notes = store.list_notes(Some(&vault.uid)).unwrap();
        assert_eq!(notes.len(), 1);
        assert_eq!(notes[0].file_path, "keep.md");

        std::fs::remove_file(root.join(".brainignore")).unwrap();
        std::fs::write(root.join("new.md"), "# New\n\nnewly eligible\n").unwrap();
        let result =
            refresh_registered_markdown_policy(&reader, &store, &vault, &[], || Ok(())).unwrap();
        assert_eq!(result.index.notes_count, 3);
        assert_eq!(store.list_notes(Some(&vault.uid)).unwrap().len(), 3);

        std::fs::write(root.join(".brainignore"), "**/*.md\n*.md\n").unwrap();
        let result =
            refresh_registered_markdown_policy(&reader, &store, &vault, &[], || Ok(())).unwrap();
        assert_eq!(result.index.notes_count, 0);
        assert!(store.list_notes(Some(&vault.uid)).unwrap().is_empty());
    }

    #[test]
    fn registered_policy_refresh_rejects_policy_changes_at_write_admission() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        std::fs::write(root.join("keep.md"), "# Keep\n").unwrap();
        let (_, store) = index_markdown_directory_in_memory(&root, "test", "vault").unwrap();
        let vault = store.list_vaults(None).unwrap().remove(0);
        let generation = store.graph_generation();
        let reader = filesystem_vault_reader(&root, crate::index_limits::NoteLimits::default())
            .strict_enumeration();
        let error = refresh_registered_markdown_policy(&reader, &store, &vault, &[], || {
            std::fs::write(root.join(".brainignore"), "keep.md\n")?;
            Ok(())
        })
        .err()
        .expect("policy change at admission must refuse the refresh");
        assert!(format!("{error:#}").contains("policy changed"));
        assert_eq!(store.graph_generation(), generation);
        assert_eq!(store.list_notes(Some(&vault.uid)).unwrap().len(), 1);
    }

    /// nw-957: re-deriving a vault recorded under an older algorithm replaces
    /// every heading row, so a heading uid minted by the old slug rules does
    /// not survive and no link points at it.
    #[test]
    fn rederivation_drops_stale_heading_rows() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let notes_source = "# Notes\n\n# Notes\n\n# Notes 1\n\n# Notes\n";
        std::fs::write(root.join("N.md"), notes_source).unwrap();
        std::fs::write(root.join("L.md"), "# L\n\n[[N#Notes 1]]\n").unwrap();
        let (_, store) = index_markdown_directory_in_memory(&root, "test", "vault").unwrap();
        let vault = store.list_vaults(None).unwrap().remove(0);
        let note_n = store
            .list_notes(Some(&vault.uid))
            .unwrap()
            .into_iter()
            .find(|note| note.file_path == "N.md")
            .unwrap();

        // Simulate a store written by the previous algorithm, where the fourth
        // heading carried the slug `notes-1`.
        let stale_uid = heading_uid(&note_n.uid, "notes-1", 7);
        let stale = Heading {
            uid: stale_uid.clone(),
            note_uid: note_n.uid.clone(),
            level: 1,
            text: "Notes".into(),
            slug: "notes-1".into(),
            start_line: 7,
            end_line: 7,
            content_hash: "stale".into(),
            embedding: None,
        };
        store.batch_insert_headings(&[stale]).unwrap();
        store
            .batch_insert_note_heading_edges(&[(note_n.uid.as_str(), stale_uid.as_str())])
            .unwrap();
        let before: HashSet<String> = store
            .list_headings_by_vault(&vault.uid)
            .unwrap()
            .into_iter()
            .map(|heading| heading.uid)
            .collect();
        assert!(before.contains(&stale_uid));

        let reader = filesystem_vault_reader(&root, crate::index_limits::NoteLimits::default())
            .strict_enumeration();
        refresh_indexed_markdown_derivation(&reader, &store, &vault, || false).unwrap();

        let mut expected = HashSet::new();
        for note in store.list_notes(Some(&vault.uid)).unwrap() {
            let source = std::fs::read_to_string(root.join(&note.file_path)).unwrap();
            let parsed =
                nestweaver_parser::markdown::parse_markdown(&note.file_path, &source).unwrap();
            for heading in &parsed.headings {
                expected.insert(heading_uid(&note.uid, &heading.slug, heading.start_line));
            }
        }
        let after: HashSet<String> = store
            .list_headings_by_vault(&vault.uid)
            .unwrap()
            .into_iter()
            .map(|heading| heading.uid)
            .collect();
        assert_eq!(after, expected);
        assert!(!after.contains(&stale_uid));
        let edges = store
            .wikilink_edges_for_vault(&vault.uid, "WIKILINK_TO_HEADING", "dst:Heading")
            .unwrap();
        assert_eq!(edges.len(), 1);
        for edge in edges {
            assert!(after.contains(&edge.1), "{edge:?}");
        }
    }

    /// nw-684 review: the derivation migration's `.brainignore` parse used
    /// its own loop and an anonymous "invalid vault ignore policy"; it now
    /// shares the indexer's parser and names the file and line.
    #[test]
    fn migration_ignore_names_the_file_and_line_of_an_invalid_glob() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join(".brainignore");
        std::fs::write(&file, "# private\nok/**\nfoo{a,b\n").unwrap();
        let message = format!(
            "{:#}",
            migration_ignore(dir.path()).expect_err("invalid glob")
        );
        assert!(
            message.contains("line 3")
                && message.contains("foo{a,b")
                && message.contains(&file.display().to_string()),
            "{message}"
        );

        // Counterweight: a valid file still excludes what it names, and only that.
        std::fs::write(&file, "# private\nok/**\n").unwrap();
        let set = migration_ignore(dir.path()).unwrap();
        assert!(set.is_match("ok/a.md"));
        assert!(!set.is_match(".obsidian/a.md"));
    }

    #[test]
    fn legacy_capture_rejects_noncanonical_and_excluded_paths() {
        for path in [
            "",
            "/a.md",
            "../a.md",
            "a/../b.md",
            "./a.md",
            ".obsidian/a.md",
            "code.rs",
        ] {
            assert!(checked_relative(path, &|_| false).is_err(), "{path}");
        }
        assert_eq!(
            checked_relative("notes/a.md", &|_| false).unwrap(),
            Path::new("notes/a.md")
        );
    }

    #[test]
    fn legacy_capture_never_discovers_unindexed_notes_and_refuses_missing_source() {
        let reader = CapturedNotes {
            root: PathBuf::from("/fixture"),
            limit: 1024,
            sources: [
                (PathBuf::from("a.md"), "[[B#Missing]]".into()),
                (PathBuf::from("excluded.md"), "canary".into()),
            ]
            .into(),
        };
        let captured =
            capture_notes(&reader, &["a.md".into()], &GlobSet::empty(), &|| Ok(())).unwrap();
        assert_eq!(captured.sources.len(), 1);
        assert!(!captured.sources.contains_key(Path::new("excluded.md")));
        assert!(
            capture_notes(&reader, &["missing.md".into()], &GlobSet::empty(), &|| Ok(
                ()
            ))
            .is_err()
        );
        assert!(
            capture_notes(
                &reader,
                &["a.md".into(), "a.md".into()],
                &GlobSet::empty(),
                &|| Ok(())
            )
            .is_err()
        );
        assert!(
            capture_notes(
                &reader,
                &["a.md".into()],
                &GlobSet::empty(),
                &|| anyhow::bail!("cancelled")
            )
            .is_err()
        );
    }
}
