//! Marked-section writes for generated agent guides.
//!
//! `generate-guide --output` and `nestweaver setup` (Codex `AGENTS.md`) must
//! never replace a file a person has edited. Generated text lives between a
//! single pair of markers. An update rewrites only that span.

use anyhow::Context as _;
use std::path::Path;

pub const BEGIN_MARKER: &str = "<!-- nestweaver:begin -->";
pub const END_MARKER: &str = "<!-- nestweaver:end -->";

#[derive(Debug, thiserror::Error)]
#[error(
    "no NestWeaver section markers ({BEGIN_MARKER} … {END_MARKER}). \
     Refusing to overwrite. Add the two marker lines where the guide should go, \
     or remove the file to have it created."
)]
pub struct NoSectionMarkers;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GuideSectionWrite {
    Created,
    Updated,
    Unchanged,
}

pub fn write_status(path: &Path, wrote: GuideSectionWrite) -> String {
    match wrote {
        GuideSectionWrite::Created => format!("Guide written to {}", path.display()),
        GuideSectionWrite::Updated => {
            format!("Updated NestWeaver section in {}", path.display())
        }
        GuideSectionWrite::Unchanged => {
            format!("NestWeaver section already current in {}", path.display())
        }
    }
}

/// Create `path` with the generated body inside the markers, or replace only
/// the existing marked span. A file with no single well-formed pair is left
/// unchanged and this returns an error.
///
/// A symbolic link (a `CLAUDE.md` linked to `AGENTS.md`, or into a dotfiles
/// checkout) is written THROUGH: the link's target is updated and the link
/// stays a link. The atomic rename used to land on the link path itself,
/// replacing the link with a regular file and leaving its target stale. A
/// dangling link is refused, because creating its target would write a file
/// where this command was never pointed.
pub fn write_marked_section(
    path: &Path,
    generated: &str,
) -> Result<GuideSectionWrite, anyhow::Error> {
    if !nestweaver_engine::user_config::probe(path)?.existed {
        let text = render_marked(generated)?;
        atomic_write(path, &text)?;
        return Ok(GuideSectionWrite::Created);
    }
    let target = nestweaver_engine::user_config::resolve_guide_for_write(path, "the same command")?;
    let existing = std::fs::read_to_string(&target).with_context(|| {
        format!(
            "read {} before updating the NestWeaver section",
            path.display()
        )
    })?;
    let updated = splice_marked(&existing, generated)
        .with_context(|| format!("{} was left unchanged", path.display()))?;
    if updated == existing {
        return Ok(GuideSectionWrite::Unchanged);
    }
    atomic_write(&target, &updated)?;
    Ok(GuideSectionWrite::Updated)
}

pub fn render_marked(generated: &str) -> Result<String, anyhow::Error> {
    let body = section_body(generated)?;
    Ok(format!("{BEGIN_MARKER}\n{body}{END_MARKER}\n"))
}

pub fn splice_marked(existing: &str, generated: &str) -> Result<String, anyhow::Error> {
    let body = section_body(generated)?;
    let begins: Vec<usize> = existing
        .match_indices(BEGIN_MARKER)
        .map(|(index, _)| index)
        .collect();
    let ends: Vec<usize> = existing
        .match_indices(END_MARKER)
        .map(|(index, _)| index)
        .collect();
    if begins.is_empty() && ends.is_empty() {
        return Err(NoSectionMarkers.into());
    }
    if begins.len() != 1 || ends.len() != 1 {
        anyhow::bail!(
            "expected exactly one {BEGIN_MARKER} and one {END_MARKER}. \
             Refusing to overwrite."
        );
    }
    let begin = begins[0];
    let end = ends[0];
    if end < begin.saturating_add(BEGIN_MARKER.len()) {
        anyhow::bail!("{END_MARKER} appears before {BEGIN_MARKER}. Refusing to overwrite.");
    }
    let after = end + END_MARKER.len();
    let mut out = String::with_capacity(existing.len() + body.len());
    out.push_str(&existing[..begin]);
    out.push_str(BEGIN_MARKER);
    out.push('\n');
    out.push_str(&body);
    out.push_str(END_MARKER);
    out.push_str(&existing[after..]);
    Ok(out)
}

fn section_body(generated: &str) -> Result<String, anyhow::Error> {
    if generated.contains(BEGIN_MARKER) || generated.contains(END_MARKER) {
        anyhow::bail!("generated guide contains a NestWeaver section marker. Refusing to write.");
    }
    let mut body = generated.to_string();
    if !body.ends_with('\n') {
        body.push('\n');
    }
    Ok(body)
}

fn atomic_write(path: &Path, contents: &str) -> Result<(), anyhow::Error> {
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty());
    let parent = parent.unwrap_or_else(|| Path::new("."));
    let mut tmp_name = path
        .file_name()
        .unwrap_or(std::ffi::OsStr::new("guide"))
        .to_os_string();
    tmp_name.push(".nestweaver-tmp");
    let tmp_path = parent.join(&tmp_name);
    std::fs::write(&tmp_path, contents).with_context(|| format!("write {}", tmp_path.display()))?;
    if let Err(error) = std::fs::rename(&tmp_path, path) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(error).with_context(|| format!("replace {}", path.display()));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn path_in(dir: &tempfile::TempDir, name: &str) -> PathBuf {
        dir.path().join(name)
    }

    #[test]
    fn creates_a_missing_file_inside_markers() {
        let dir = tempfile::tempdir().unwrap();
        let path = path_in(&dir, "AGENTS.md");
        let wrote = write_marked_section(&path, "generated body").unwrap();
        assert_eq!(wrote, GuideSectionWrite::Created);
        let text = std::fs::read_to_string(&path).unwrap();
        assert_eq!(
            text,
            "<!-- nestweaver:begin -->\ngenerated body\n<!-- nestweaver:end -->\n"
        );
    }

    #[test]
    fn updates_only_the_marked_span() {
        let dir = tempfile::tempdir().unwrap();
        let path = path_in(&dir, "AGENTS.md");
        std::fs::write(
            &path,
            "KEEP-ABOVE\n<!-- nestweaver:begin -->\nOLD\n<!-- nestweaver:end -->\nKEEP-BELOW\n",
        )
        .unwrap();
        let wrote = write_marked_section(&path, "NEW").unwrap();
        assert_eq!(wrote, GuideSectionWrite::Updated);
        let text = std::fs::read_to_string(&path).unwrap();
        assert_eq!(
            text,
            "KEEP-ABOVE\n<!-- nestweaver:begin -->\nNEW\n<!-- nestweaver:end -->\nKEEP-BELOW\n"
        );
    }

    #[test]
    fn refuses_a_file_with_no_markers_and_leaves_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = path_in(&dir, "AGENTS.md");
        let original = "# Hand written\n\nDo not replace me.\n";
        std::fs::write(&path, original).unwrap();
        let error = write_marked_section(&path, "generated").unwrap_err();
        let message = format!("{error:#}");
        assert!(
            message.contains("no NestWeaver section markers"),
            "{message}"
        );
        assert!(message.contains("left unchanged"), "{message}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
    }

    #[test]
    fn refuses_a_broken_or_duplicated_pair() {
        let dir = tempfile::tempdir().unwrap();
        for original in [
            "<!-- nestweaver:begin -->\nonly begin\n",
            "<!-- nestweaver:end -->\nthen\n<!-- nestweaver:begin -->\n",
            "<!-- nestweaver:begin -->\na\n<!-- nestweaver:end -->\n<!-- nestweaver:begin -->\nb\n<!-- nestweaver:end -->\n",
        ] {
            let path = path_in(&dir, "AGENTS.md");
            std::fs::write(&path, original).unwrap();
            assert!(write_marked_section(&path, "generated").is_err());
            assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
        }
    }

    /// `generate-guide` replaced a symlinked `CLAUDE.md` with a regular file:
    /// the link was gone and its target (often `AGENTS.md`) kept stale text.
    #[cfg(unix)]
    #[test]
    fn a_symlinked_guide_is_written_through_and_stays_a_link() {
        let dir = tempfile::tempdir().unwrap();
        let target = path_in(&dir, "AGENTS.md");
        let link = path_in(&dir, "CLAUDE.md");
        std::fs::write(
            &target,
            "KEEP\n<!-- nestweaver:begin -->\nOLD\n<!-- nestweaver:end -->\n",
        )
        .unwrap();
        std::os::unix::fs::symlink("AGENTS.md", &link).unwrap();

        assert_eq!(
            write_marked_section(&link, "NEW").unwrap(),
            GuideSectionWrite::Updated
        );
        assert!(
            std::fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink(),
            "the link must survive"
        );
        assert_eq!(
            std::fs::read_to_string(&target).unwrap(),
            "KEEP\n<!-- nestweaver:begin -->\nNEW\n<!-- nestweaver:end -->\n"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_dangling_symlinked_guide_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let link = path_in(&dir, "CLAUDE.md");
        let missing = path_in(&dir, "gone.md");
        std::os::unix::fs::symlink(&missing, &link).unwrap();
        let error = write_marked_section(&link, "NEW").unwrap_err().to_string();
        assert!(error.contains("Markdown guide"), "{error}");
        assert!(!error.contains("JSON"), "{error}");
        assert!(!missing.exists());
    }

    #[test]
    fn identical_marked_guide_is_not_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let path = path_in(&dir, "AGENTS.md");
        assert_eq!(
            write_marked_section(&path, "body").unwrap(),
            GuideSectionWrite::Created
        );
        let before = std::fs::metadata(&path).unwrap();
        assert_eq!(
            write_marked_section(&path, "body").unwrap(),
            GuideSectionWrite::Unchanged
        );
        let after = std::fs::metadata(&path).unwrap();
        assert_eq!(before.modified().unwrap(), after.modified().unwrap());
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            assert_eq!(before.ino(), after.ino());
        }
        assert!(write_status(&path, GuideSectionWrite::Unchanged).contains("already current"));
    }
}
