//! Reading and replacing configuration files that belong to the USER.
//!
//! ## Why this module exists
//!
//! Every command that "adds NestWeaver to your editor" edits a file it did not
//! author: `.claude/settings.local.json`, `.claude/settings.json`, `.mcp.json`,
//! `.cursor/mcp.json`, `~/.codex/config.toml`. Those files hold the user's API
//! keys, permission grants and model configuration. NestWeaver owns exactly one
//! entry in each of them; everything else is somebody else's, and a command
//! that cannot read a file has learned nothing about what is in it.
//!
//! `nestweaver admin install-hook` proved what happens without that rule. It
//! read `.claude/settings.local.json`, folded ANY parse failure into
//! `Value::Null`, merged its hook into that, and wrote the result. A single
//! `//` comment — which Claude Code itself accepts in these files — was enough:
//!
//! ```text
//! $ cat .claude/settings.local.json
//! {
//!   // project-local overrides
//!   "env": { "MY_API_KEY": "sk-live-do-not-lose-me" },
//!   "permissions": { "allow": ["Bash(git status:*)"] }
//! }
//! $ nestweaver admin install-hook
//! Hook installed (idempotent) to .claude/settings.local.json    # exit 0
//! $ cat .claude/settings.local.json
//! { "hooks": { "PreToolUse": [ ... ] } }                        # key gone
//! ```
//!
//! Three separate mechanisms, each fixed here:
//!
//! 1. **`Null` on parse failure.** "I cannot read this" is not "there is
//!    nothing here". [`read_json_config`] returns an error.
//! 2. **`fs::write` is not atomic.** It opens the target and truncates it, so
//!    the user's settings are destroyed BEFORE the replacement is written and a
//!    crash in between leaves nothing. [`replace_file_atomically`] writes a
//!    temp file in the same directory, fsyncs it, and renames.
//! 3. **`Path::exists` follows symlinks.** A symlinked settings file was
//!    written through to whatever it pointed at, and a DANGLING one read as
//!    "absent" and got created out there. [`probe`] uses `symlink_metadata`
//!    and reports the link as a link.
//!
//! ## Symlinks are RESOLVED, not refused
//!
//! Symlinking `.mcp.json` or `.claude/settings.local.json` into a dotfiles
//! repository is a deliberate, ordinary workflow. The file at the end of the
//! link is still the user's config, so [`resolve_for_write`] follows the link
//! and the write lands on the file it names.
//!
//! That is more than deleting a check. [`replace_file_atomically`] renames a
//! temp file over its destination, so aimed at the LINK it would replace the
//! link with a regular file — the target would keep its old contents and the
//! dotfiles link would be gone. Canonicalizing FIRST puts the temp file in the
//! resolved target's directory, which is also what keeps the rename inside one
//! filesystem: a link may cross a mount point and `rename(2)` across one fails
//! with `EXDEV`.
//!
//! ## The JSONC decision, stated honestly
//!
//! Claude Code and VS Code both accept `//` and `/* */` comments in these
//! files, so a strict JSON parser refuses documents that are legitimately valid
//! for the tool being configured. This module therefore READS JSONC — comments
//! are blanked for parsing — but REFUSES TO REWRITE a file that has them.
//!
//! That asymmetry is the point. `serde_json` cannot round-trip a comment; the
//! only way to "support" JSONC in a serialize-and-replace writer is to drop the
//! user's comments on the floor, which is the same defect wearing a different
//! hat. Reading is safe and makes `--dry-run` work on a commented file, so the
//! refusal can hand the caller something it can actually do. Writing is not, so
//! it does not happen.
//!
//! The comment blanker preserves byte offsets — every comment byte becomes a
//! space, every newline is kept — so a parse position reported against the
//! stripped text names the same line and column in the file on disk.

use std::path::{Path, PathBuf};

use anyhow::Context;
use serde_json::Value;

/// What [`probe`] found at a path, WITHOUT following symlinks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileProbe {
    /// The path resolves to something. A dangling symlink counts as existing:
    /// it is not "nothing here", and treating it as absent is how a "create the
    /// file" branch ends up creating a file somewhere else entirely.
    pub existed: bool,
    /// The path itself is a symbolic link.
    pub is_symlink: bool,
}

/// Classify `path` without following symlinks.
///
/// `Path::exists` answers "is there a readable file at the other end of however
/// many links", which is the wrong question for a writer: the answer is about
/// the target and the write lands on the link.
pub fn probe(path: &Path) -> Result<FileProbe, anyhow::Error> {
    match std::fs::symlink_metadata(path) {
        Ok(metadata) => Ok(FileProbe {
            existed: true,
            is_symlink: metadata.file_type().is_symlink(),
        }),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(FileProbe {
            existed: false,
            is_symlink: false,
        }),
        Err(error) => Err(anyhow::anyhow!(
            "cannot inspect {}: {error}. NestWeaver changed nothing.",
            path.display()
        )),
    }
}

/// Blank out JSONC comments, preserving every other byte and every newline.
///
/// Comment bytes become spaces rather than being deleted, so the result has the
/// same length and the same line structure as the input. A `serde_json` parse
/// error against the result therefore names a line and column that are correct
/// for the file the user will open.
///
/// Comparing the result to the input is also how comments are DETECTED: they
/// are present exactly when the two differ. That equivalence is deliberate —
/// it means any conservative mistake in this scanner (blanking something it
/// should not have) can only ever cause a refusal to write, never a write.
pub fn strip_jsonc_comments(source: &str) -> String {
    let bytes = source.as_bytes();
    let mut out = String::with_capacity(source.len());
    // Start of the run of bytes to copy through untouched. Always an ASCII
    // boundary — 0, a newline, or the byte after `*/` — so slicing is safe.
    let mut verbatim_from = 0usize;
    let mut i = 0usize;
    let mut in_string = false;

    while i < bytes.len() {
        let byte = bytes[i];
        if in_string {
            // A backslash escapes the next byte, including a quote. Skipping
            // two is what keeps `"a\"// not a comment"` intact.
            if byte == b'\\' {
                i += 2;
                continue;
            }
            if byte == b'"' {
                in_string = false;
            }
            i += 1;
            continue;
        }
        match byte {
            b'"' => {
                in_string = true;
                i += 1;
            }
            b'/' if bytes.get(i + 1) == Some(&b'/') => {
                out.push_str(&source[verbatim_from..i]);
                while i < bytes.len() && bytes[i] != b'\n' {
                    out.push(' ');
                    i += 1;
                }
                verbatim_from = i;
            }
            b'/' if bytes.get(i + 1) == Some(&b'*') => {
                out.push_str(&source[verbatim_from..i]);
                out.push(' ');
                out.push(' ');
                i += 2;
                while let Some(&byte) = bytes.get(i) {
                    if byte == b'*' && bytes.get(i + 1) == Some(&b'/') {
                        out.push(' ');
                        out.push(' ');
                        i += 2;
                        break;
                    }
                    // Newlines survive so the line numbering does not shift.
                    out.push(if byte == b'\n' { '\n' } else { ' ' });
                    i += 1;
                }
                verbatim_from = i;
            }
            _ => i += 1,
        }
    }

    out.push_str(&source[verbatim_from.min(source.len())..]);
    out
}

/// Compare decimal values independently of their JSON spelling. Ignore zero
/// padding, and express the remaining digits at a common decimal exponent.
fn decimal_value(number: &str) -> Option<(bool, String, i64)> {
    let (negative, number) = number
        .strip_prefix('-')
        .map_or((false, number), |n| (true, n));
    let (mantissa, exponent) = match number.split_once(['e', 'E']) {
        Some((mantissa, exponent)) => (mantissa, Some(exponent)),
        None => (number, None),
    };
    let (whole, fraction) = mantissa.split_once('.').unwrap_or((mantissa, ""));
    let digits = format!("{whole}{fraction}");
    let significant = digits.trim_start_matches('0');
    if significant.is_empty() {
        return Some((false, String::new(), 0));
    }
    let significant_without_padding = significant.trim_end_matches('0');
    let exponent = exponent
        .map_or(Some(0), |value| value.parse::<i64>().ok())?
        .checked_sub(fraction.len().try_into().ok()?)?
        .checked_add(
            (significant.len() - significant_without_padding.len())
                .try_into()
                .ok()?,
        )?;
    Some((negative, significant_without_padding.to_owned(), exponent))
}

/// The input has already passed serde_json's grammar and recursion checks.
/// Inspect its original tokens before any rewrite can discard information.
fn ensure_json_rewrite_preserves_values(source: &str) -> Result<(), &'static str> {
    let bytes = source.as_bytes();
    let mut objects = Vec::<std::collections::HashSet<String>>::new();
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'{' => {
                objects.push(Default::default());
                i += 1;
            }
            b'}' => {
                objects.pop();
                i += 1;
            }
            b'"' => {
                let start = i;
                i += 1;
                while bytes[i] != b'"' {
                    i += if bytes[i] == b'\\' { 2 } else { 1 };
                }
                i += 1;
                let is_key = bytes[i..].iter().find(|b| !b.is_ascii_whitespace()) == Some(&b':');
                if is_key {
                    let key: String = serde_json::from_str(&source[start..i])
                        .map_err(|_| "invalid object key")?;
                    if !objects
                        .last_mut()
                        .expect("validated JSON object")
                        .insert(key)
                    {
                        return Err("duplicate JSON object key");
                    }
                }
            }
            b'-' | b'0'..=b'9' => {
                let start = i;
                i += 1;
                while i < bytes.len()
                    && matches!(bytes[i], b'0'..=b'9' | b'.' | b'e' | b'E' | b'+' | b'-')
                {
                    i += 1;
                }
                let original = &source[start..i];
                let represented: serde_json::Number =
                    serde_json::from_str(original).map_err(|_| "unsupported JSON numeric value")?;
                let original_value = decimal_value(original);
                if original_value.is_none()
                    || original_value != decimal_value(&represented.to_string())
                {
                    return Err("JSON numeric value would change on rewrite");
                }
            }
            _ => i += 1,
        }
    }
    Ok(())
}

/// A user-owned JSON (or JSONC) configuration document, read but not yet
/// modified.
#[derive(Debug, Clone)]
pub struct JsonConfig {
    /// The path existed, judged with `symlink_metadata`.
    pub existed: bool,
    /// The path is a symbolic link. Informational: writers RESOLVE it (see
    /// [`resolve_for_write`]) rather than refusing it.
    pub is_symlink: bool,
    /// The bytes on disk contain JSONC comments, so a serialize-and-replace
    /// write would delete them.
    pub has_comments: bool,
    /// The parsed document. An empty object when the file does not exist.
    pub value: Value,
}

/// Read a user-owned JSON/JSONC config, refusing rather than guessing.
///
/// A missing file is not an error — there is genuinely nothing there, and the
/// caller may create it. Anything else that cannot be turned into a JSON object
/// IS an error, and the error names the file, the parse position, and `remedy`.
///
/// `remedy` is the backtick-quoted command the caller wants the user to re-run
/// once the file is fixed; it is a parameter rather than a constant because the
/// message has to name the command the user actually typed.
pub fn read_json_config(path: &Path, remedy: &str) -> Result<JsonConfig, anyhow::Error> {
    let probe = probe(path)?;
    if !probe.existed {
        return Ok(JsonConfig {
            existed: false,
            is_symlink: false,
            has_comments: false,
            value: serde_json::json!({}),
        });
    }

    // Resolve a link here rather than letting `read_to_string` follow it, so a
    // dangling link or a cycle is reported by the one function that knows what
    // those mean — instead of arriving as a bare `NotFound` on a path that
    // plainly exists.
    let source = resolve_for_write(path, remedy)?;
    let raw = std::fs::read_to_string(&source)
        .with_context(|| format!("read {}. NestWeaver changed nothing.", source.display()))?;
    let raw = raw.strip_prefix('\u{feff}').unwrap_or(&raw);
    if raw
        .bytes()
        .all(|byte| matches!(byte, b' ' | b'\t' | b'\r' | b'\n'))
    {
        return Ok(JsonConfig {
            existed: true,
            is_symlink: probe.is_symlink,
            has_comments: false,
            value: serde_json::json!({}),
        });
    }
    let stripped = strip_jsonc_comments(raw);
    let has_comments = stripped != raw;

    // `serde_json::Error`'s Display already ends in "at line L column C", and
    // the blanker above preserved byte offsets precisely so that position names
    // the same spot in the file the user will open. Restating it here produced
    // "trailing comma at line 3 column 1, at line 3 column 1".
    let value: Value = serde_json::from_str(&stripped).map_err(|error| {
        anyhow::anyhow!(
            "{} is not valid JSON: {error}. NestWeaver changed nothing — \
             overwriting a file it cannot read would discard every setting in \
             it, including any credentials. Fix the syntax at that position, or \
             move the file aside, then run {remedy} again.",
            path.display(),
        )
    })?;

    if !value.is_object() {
        let kind = match &value {
            Value::Array(_) => "an array",
            Value::String(_) => "a string",
            Value::Number(_) => "a number",
            Value::Bool(_) => "a boolean",
            Value::Null => "null",
            Value::Object(_) => "an object",
        };
        anyhow::bail!(
            "{} is valid JSON but not an object (found {kind}). NestWeaver \
             changed nothing: whatever this file is, it is the user's, and \
             replacing it is not this command's call to make. Fix it or move it \
             aside, then run {remedy} again.",
            path.display(),
        );
    }

    ensure_json_rewrite_preserves_values(&stripped).map_err(|reason| {
        anyhow::anyhow!(
            "{} cannot be safely rewritten: {reason}. NestWeaver changed nothing. Fix the file or move it aside, then run {remedy} again.",
            path.display(),
        )
    })?;

    Ok(JsonConfig {
        existed: true,
        is_symlink: probe.is_symlink,
        has_comments,
        value,
    })
}

/// What a symbolic link names, as text, for a message.
fn link_target(path: &Path) -> String {
    std::fs::read_link(path)
        .map(|target| target.display().to_string())
        .unwrap_or_else(|_| "somewhere outside this directory".to_string())
}

/// Resolve `path` to the file a write should actually land on.
///
/// A symbolic link is FOLLOWED. Symlinking a user config into a dotfiles
/// repository is a deliberate workflow, and the file at the end of the link is
/// still the user's config. What must NOT happen is a rename over the link
/// itself, which replaces it with a regular file and leaves the target stale —
/// so the canonical path is what every write is aimed at, and the temp file is
/// created beside the target rather than beside the link.
///
/// The four shapes a link can take, decided:
///
/// * **a link to a path that does not exist** — REFUSED. There is nothing there
///   to merge into, and creating it would put a config file at a path the
///   command was never pointed at. That is exactly how `server init-tls` came
///   to write a CA private key outside its `--output-dir`.
/// * **a chain of links** — followed to the end; every hop survives.
/// * **a link pointing outside the repository** — ALLOWED, and unremarkable.
///   That is the dotfiles case, and it is the reason this resolves at all.
/// * **a loop** — REFUSED. `canonicalize` returns `ELOOP` rather than spinning,
///   and the message names the path so the cycle can be found.
///
/// `remedy` is the backtick-quoted command the caller wants re-run afterwards.
pub fn resolve_for_write(path: &Path, remedy: &str) -> Result<PathBuf, anyhow::Error> {
    resolve_for_write_inner(path, remedy, false)
}

/// Resolve Markdown guide targets with a Markdown-specific recovery instruction.
pub fn resolve_guide_for_write(path: &Path, remedy: &str) -> Result<PathBuf, anyhow::Error> {
    resolve_for_write_inner(path, remedy, true)
}

fn resolve_for_write_inner(
    path: &Path,
    remedy: &str,
    guide: bool,
) -> Result<PathBuf, anyhow::Error> {
    if !probe(path)?.is_symlink {
        return Ok(path.to_path_buf());
    }
    match std::fs::canonicalize(path) {
        Ok(resolved) => Ok(resolved),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            let target = link_target(path);
            if guide {
                anyhow::bail!(
                    "{} is a symbolic link to {target}, which is not there. NestWeaver changed nothing. \
                     Repoint the link to a real Markdown guide with a NestWeaver marked section, \
                     or remove the dangling link before running {remedy} again.",
                    path.display()
                );
            }
            // Deliberately NOT phrased "path ... does not exist": the CLI's
            // error classifier rewrites any message containing both into
            // `repo_not_found`, retitling this as "Repository path does not
            // exist" and dropping the sentence that names the link. Measured
            // on the first draft of this message.
            Err(anyhow::anyhow!(
                "{} is a symbolic link to {target}, which is not there. \
                 NestWeaver changed nothing: there is nothing to merge into, \
                 and creating {target} would write a config file where this \
                 command was never pointed. Create {target} (an empty `{{}}` is \
                 enough for a JSON config), or repoint the link, then run \
                 {remedy} again.",
                path.display(),
            ))
        }
        Err(error) => Err(anyhow::anyhow!(
            "{} is a symbolic link that cannot be resolved: {error}. NestWeaver \
             changed nothing. It names {}, and a link that will not resolve is \
             usually a cycle. Repoint it at a real file, then run {remedy} \
             again.",
            path.display(),
            link_target(path),
        )),
    }
}

/// Refuse to rewrite a file whose comments the writer cannot carry.
///
/// `remedy` completes the message with what the caller should do instead.
pub fn refuse_comments(path: &Path, remedy: &str) -> anyhow::Error {
    anyhow::anyhow!(
        "{} contains JSON comments. NestWeaver changed nothing: it rewrites \
         this file with a JSON serializer, which cannot carry comments, so \
         saving it would silently delete every comment in it. {remedy}",
        path.display(),
    )
}

/// Replace `path` with `contents`, atomically and durably.
///
/// Delegates to [`nestweaver_store::durable_sidecar::atomic_replace_file`], the
/// primitive this repository already uses for every sidecar it cannot afford to
/// half-write: temp file in the same directory, existing permissions carried
/// over, fsync, rename, parent fsync. The user's settings file earns the same
/// treatment for the same reason — a crash must not be able to leave it
/// truncated.
///
/// A symlinked `path` is RESOLVED first, by [`resolve_for_write`], and the
/// replacement is staged and renamed in the RESOLVED target's directory. That
/// is load-bearing twice over: a rename onto the link would replace the link
/// with a regular file and leave the target stale, and a temp file beside the
/// link cannot be renamed onto a target on another filesystem.
pub fn replace_file_atomically(
    path: &Path,
    contents: &str,
    remedy: &str,
) -> Result<(), anyhow::Error> {
    use std::io::Write;

    let destination = resolve_for_write(path, remedy)?;
    if let Some(parent) = destination
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("create directory {}", parent.display()))?;
    }
    nestweaver_store::durable_sidecar::atomic_replace_file(&destination, |file| {
        file.write_all(contents.as_bytes())
    })
    .with_context(|| format!("write {}", destination.display()))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn line_comment_is_blanked_and_offsets_are_preserved() {
        let source = "{\n  // project-local overrides\n  \"a\": 1\n}\n";
        let stripped = strip_jsonc_comments(source);
        assert_eq!(
            stripped.len(),
            source.len(),
            "byte offsets must survive so parse positions stay honest"
        );
        assert_eq!(stripped.lines().count(), source.lines().count());
        assert!(!stripped.contains("project-local"));
        let value: Value = serde_json::from_str(&stripped).unwrap();
        assert_eq!(value["a"], 1);
    }

    #[test]
    fn block_comment_keeps_its_newlines() {
        let source = "{\n/* one\n   two */\n  \"a\": 1\n}";
        let stripped = strip_jsonc_comments(source);
        assert_eq!(stripped.len(), source.len());
        assert_eq!(stripped.matches('\n').count(), source.matches('\n').count());
        let value: Value = serde_json::from_str(&stripped).unwrap();
        assert_eq!(value["a"], 1);
    }

    #[test]
    fn slashes_inside_strings_are_not_comments() {
        // The whole file is a legal JSON document that merely LOOKS commented.
        // Blanking any of this would corrupt a value NestWeaver does not own.
        let source = r#"{"url": "https://example.com/a//b", "glob": "/* not a comment */"}"#;
        let stripped = strip_jsonc_comments(source);
        assert_eq!(stripped, source, "no comments here, so nothing to blank");
        let value: Value = serde_json::from_str(&stripped).unwrap();
        assert_eq!(value["url"], "https://example.com/a//b");
    }

    #[test]
    fn escaped_quote_does_not_end_the_string() {
        let source = r#"{"a": "x\"// still a string", "b": 2}"#;
        assert_eq!(strip_jsonc_comments(source), source);
    }

    #[test]
    fn multibyte_comment_text_leaves_valid_utf8() {
        let source = "{\n  // \u{e9}t\u{e9} \u{1f600}\n  \"a\": 1\n}";
        let stripped = strip_jsonc_comments(source);
        assert_eq!(stripped.len(), source.len());
        let value: Value = serde_json::from_str(&stripped).unwrap();
        assert_eq!(value["a"], 1);
    }

    #[test]
    fn absent_file_is_not_an_error_and_is_not_a_symlink() {
        let dir = tempfile::tempdir().unwrap();
        let config = read_json_config(&dir.path().join("nope.json"), "`x`").unwrap();
        assert!(!config.existed);
        assert!(!config.is_symlink);
        assert_eq!(config.value, serde_json::json!({}));
    }

    #[test]
    fn blank_config_and_initial_bom_preserve_config_semantics() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        for source in ["", " \t\n\r", "\u{feff} \t\n"] {
            std::fs::write(&path, source).unwrap();
            let config = read_json_config(&path, "setup").unwrap();
            assert!(config.existed);
            assert_eq!(config.value, serde_json::json!({}));
        }
        std::fs::write(
            &path,
            "\u{feff}{\"mcpServers\":{\"keep\":{\"command\":\"x\"}}}",
        )
        .unwrap();
        let config = read_json_config(&path, "setup").unwrap();
        assert_eq!(config.value["mcpServers"]["keep"]["command"], "x");
        assert!(!config.has_comments);

        std::fs::write(&path, "// existing user comment\n").unwrap();
        assert!(read_json_config(&path, "setup").is_err());
    }

    #[test]
    fn unparseable_file_is_refused_and_names_the_position() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        std::fs::write(&path, "{ \"a\": 1,, }").unwrap();
        let error = read_json_config(&path, "`nestweaver setup`").unwrap_err();
        let message = format!("{error:#}");
        assert!(message.contains("settings.json"), "{message}");
        assert!(message.contains("line 1 column"), "{message}");
        assert!(message.contains("changed nothing"), "{message}");
        assert!(message.contains("`nestweaver setup`"), "{message}");
    }

    #[test]
    fn refuses_duplicate_keys_and_lossy_numbers_without_changing_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        for (source, reason) in [
            (
                r#"{"nested":[{"a":1,"\u0061":2}]}"#,
                "duplicate JSON object key",
            ),
            (r#"{"n":123456789012345678901234567890}"#, "numeric value"),
            (r#"{"n":-9223372036854775809}"#, "numeric value"),
            (r#"{"n":1.000000000000000001}"#, "numeric value"),
            (r#"{"n":1e-999}"#, "numeric value"),
        ] {
            std::fs::write(&path, source).unwrap();
            let message = read_json_config(&path, "`nestweaver setup`")
                .unwrap_err()
                .to_string();
            assert!(message.contains(reason), "{message}");
            assert_eq!(std::fs::read_to_string(&path).unwrap(), source);
        }
        std::fs::write(&path, r#"{"n":[1e2, 0.00100, 18446744073709551615, 1e20], "a": [{"x":1},{"x":2}], "s":"12:34"}"#).unwrap();
        assert!(read_json_config(&path, "`nestweaver setup`").is_ok());
    }

    #[test]
    fn commented_file_parses_and_is_flagged() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        std::fs::write(&path, "{\n  // hi\n  \"env\": {\"K\": \"v\"}\n}\n").unwrap();
        let config = read_json_config(&path, "`x`").unwrap();
        assert!(config.has_comments);
        assert_eq!(config.value["env"]["K"], "v");
    }

    #[test]
    fn a_json_array_is_refused_rather_than_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        std::fs::write(&path, "[1, 2]").unwrap();
        let error = read_json_config(&path, "`x`").unwrap_err();
        assert!(format!("{error:#}").contains("an array"));
    }

    #[cfg(unix)]
    #[test]
    fn a_symlink_is_reported_as_a_symlink_not_as_its_target() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("real.json");
        let link = dir.path().join("link.json");
        std::fs::write(&target, "{\"a\": 1}").unwrap();
        std::os::unix::fs::symlink(&target, &link).unwrap();

        let config = read_json_config(&link, "`x`").unwrap();
        assert!(config.is_symlink, "symlink_metadata must see the link");
        assert_eq!(config.value["a"], 1, "reading through it is still fine");
    }

    #[cfg(unix)]
    #[test]
    fn a_dangling_symlink_counts_as_existing() {
        // `Path::exists` says false here, which would send a caller down its
        // "create the file" branch — and `fs::write` on a dangling link creates
        // the TARGET, outside the directory the command was pointed at.
        let dir = tempfile::tempdir().unwrap();
        let link = dir.path().join("link.json");
        std::os::unix::fs::symlink(dir.path().join("gone.json"), &link).unwrap();
        assert!(!link.exists(), "the premise: exists() follows the link");
        let probe = probe(&link).unwrap();
        assert!(probe.existed);
        assert!(probe.is_symlink);
    }

    #[test]
    fn atomic_replace_does_not_modify_the_original_in_place() {
        // A hard link is a second name for the SAME inode. `fs::write` opens
        // and truncates that inode, so the witness would change too — and a
        // crash between the truncate and the write would leave the user with
        // nothing. A temp-file-plus-rename leaves the old inode untouched.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        let witness = dir.path().join("witness.json");
        std::fs::write(&path, "{\"secret\": \"keep-me\"}").unwrap();
        std::fs::hard_link(&path, &witness).unwrap();

        replace_file_atomically(&path, "{\"replaced\": true}", "`x`").unwrap();

        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "{\"replaced\": true}"
        );
        assert_eq!(
            std::fs::read_to_string(&witness).unwrap(),
            "{\"secret\": \"keep-me\"}",
            "the original inode must be intact — that is what makes a crash \
             mid-write survivable"
        );
    }

    #[test]
    fn atomic_replace_leaves_no_temp_files_behind() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        replace_file_atomically(&path, "{}", "`x`").unwrap();
        let entries: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(
            entries.len(),
            1,
            "only the target should remain: {entries:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn atomic_replace_carries_the_existing_permissions_over() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        std::fs::write(&path, "{}").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();

        replace_file_atomically(&path, "{\"a\": 1}", "`x`").unwrap();

        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(
            mode, 0o600,
            "a settings file the user locked down must not be widened by a rewrite"
        );
    }

    /// THE DOTFILES CASE. `.mcp.json` in the project is a symbolic link into a
    /// checked-out dotfiles repository somewhere else entirely, which is a
    /// deliberate, ordinary workflow. The write must land on the file the link
    /// names AND the link must still be a link afterwards.
    ///
    /// A plain `atomic_replace_file` on the LINK path does neither: the rename
    /// replaces the link with a regular file, so the target keeps its old
    /// content and the dotfiles link is silently gone.
    #[cfg(unix)]
    #[test]
    fn a_symlinked_config_is_resolved_and_the_link_survives_the_write() {
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("project");
        let dotfiles = dir.path().join("dotfiles");
        std::fs::create_dir_all(&project).unwrap();
        std::fs::create_dir_all(&dotfiles).unwrap();
        let target = dotfiles.join("mcp.json");
        let link = project.join(".mcp.json");
        std::fs::write(&target, "{\"before\": true}").unwrap();
        std::os::unix::fs::symlink(&target, &link).unwrap();

        replace_file_atomically(&link, "{\"after\": true}", "`x`").unwrap();

        assert_eq!(
            std::fs::read_to_string(&target).unwrap(),
            "{\"after\": true}",
            "the resolved target is the file the user actually edits"
        );
        assert!(
            std::fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink(),
            "the rename must not have replaced the link with a regular file — \
             that breaks the dotfiles checkout the link belongs to"
        );
        assert_eq!(
            std::fs::read_link(&link).unwrap(),
            target,
            "and it must still point where it pointed"
        );
        let beside_the_link: Vec<_> = std::fs::read_dir(&project)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(
            beside_the_link.len(),
            1,
            "the temp file belongs in the RESOLVED target's directory, not \
             beside the link: a rename across a filesystem boundary fails with \
             EXDEV, and this link may cross one: {beside_the_link:?}"
        );
    }

    /// A RELATIVE link, and a CHAIN of them. `read_link` returns the relative
    /// text, so anything that resolves by hand rather than by `canonicalize`
    /// gets this wrong; every link in the chain has to survive.
    #[cfg(unix)]
    #[test]
    fn a_relative_symlink_chain_resolves_to_its_final_target() {
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("project");
        let dotfiles = dir.path().join("dotfiles");
        std::fs::create_dir_all(&project).unwrap();
        std::fs::create_dir_all(&dotfiles).unwrap();
        let final_target = dotfiles.join("mcp.json");
        std::fs::write(&final_target, "{\"before\": true}").unwrap();
        // middle -> ../dotfiles/mcp.json, link -> middle.json
        let middle = project.join("middle.json");
        std::os::unix::fs::symlink("../dotfiles/mcp.json", &middle).unwrap();
        let link = project.join(".mcp.json");
        std::os::unix::fs::symlink("middle.json", &link).unwrap();

        replace_file_atomically(&link, "{\"after\": true}", "`x`").unwrap();

        assert_eq!(
            std::fs::read_to_string(&final_target).unwrap(),
            "{\"after\": true}",
            "a chain resolves to its end, not to its first hop"
        );
        for hop in [&link, &middle] {
            assert!(
                std::fs::symlink_metadata(hop)
                    .unwrap()
                    .file_type()
                    .is_symlink(),
                "{} stopped being a link",
                hop.display()
            );
        }
    }

    /// A DANGLING link names a file that is not there. There is nothing to
    /// merge into, and creating the target would put a file at a path the
    /// command was never pointed at — which is exactly how `server init-tls`
    /// wrote a CA private key outside its `--output-dir`. Refuse, and say what
    /// to run.
    #[cfg(unix)]
    #[test]
    fn a_dangling_symlink_is_refused_and_nothing_is_created() {
        let dir = tempfile::tempdir().unwrap();
        let link = dir.path().join(".mcp.json");
        let missing = dir.path().join("elsewhere/gone.json");
        std::os::unix::fs::symlink(&missing, &link).unwrap();

        let error = replace_file_atomically(&link, "{}", "`nestweaver setup`").unwrap_err();
        let message = format!("{error:#}");

        assert!(message.contains("gone.json"), "name the target: {message}");
        assert!(message.contains("changed nothing"), "{message}");
        assert!(!missing.exists(), "the target must not be created");
        assert!(
            std::fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink()
        );
    }

    /// A LOOP resolves to nothing at all. `canonicalize` returns ELOOP rather
    /// than spinning, and the refusal has to name the path so the operator can
    /// find the cycle.
    #[cfg(unix)]
    #[test]
    fn a_symlink_loop_is_refused_rather_than_followed() {
        let dir = tempfile::tempdir().unwrap();
        let first = dir.path().join("a.json");
        let second = dir.path().join("b.json");
        std::os::unix::fs::symlink(&second, &first).unwrap();
        std::os::unix::fs::symlink(&first, &second).unwrap();

        let error = replace_file_atomically(&first, "{}", "`nestweaver setup`").unwrap_err();
        let message = format!("{error:#}");

        assert!(message.contains("a.json"), "name the path: {message}");
        assert!(message.contains("changed nothing"), "{message}");
    }

    /// The resolved target's permissions are what a rewrite must carry — the
    /// link's own mode is meaningless on most platforms and irrelevant here.
    #[cfg(unix)]
    #[test]
    fn a_symlinked_write_keeps_the_targets_permissions() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("real.json");
        let link = dir.path().join("link.json");
        std::fs::write(&target, "{}").unwrap();
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o600)).unwrap();
        std::os::unix::fs::symlink(&target, &link).unwrap();

        replace_file_atomically(&link, "{\"a\": 1}", "`x`").unwrap();

        // The content assertion is what makes this test the DEFECT's: without
        // it the test passes on the unfixed tree, where the rename replaced the
        // link with a fresh regular file and left the target — with its 0600 —
        // entirely alone.
        assert_eq!(
            std::fs::read_to_string(&target).unwrap(),
            "{\"a\": 1}",
            "the write must have landed on the target at all"
        );
        let mode = std::fs::metadata(&target).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "a file the user locked down must stay locked");
    }
}
