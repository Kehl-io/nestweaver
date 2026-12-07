//! Chianti-style atomic change diffing for symbol diffs.
//!
//! Given two sets of parsed symbols (old and new) for a single file, produces
//! a list of typed atomic changes. Adapted from Chianti (Ren et al., OOPSLA
//! 2004) with a language-agnostic subset of 7 change types.

use std::collections::{HashMap, HashSet};
use std::path::Path;

use nestweaver_parser::RawSymbol;
use nestweaver_schema::{SymbolKind, Visibility, canonical_symbol_id};
use serde::{Deserialize, Serialize};

/// A single typed change to a symbol.
///
/// Language-agnostic subset of Chianti's 16 Java-specific types:
///
/// | Type              | Trigger                                     |
/// |-------------------|---------------------------------------------|
/// | SymbolAdded       | New symbol not in old                       |
/// | SymbolRemoved     | Old symbol not in new                       |
/// | SignatureChanged  | Same symbol, different signature             |
/// | SymbolRenamed     | Symbol removed + added with similar sig      |
/// | SymbolMoved       | Same symbol appears in different file        |
/// | ExportAdded       | Symbol gains pub/export visibility           |
/// | ExportRemoved     | Symbol loses pub/export visibility           |
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum AtomicChange {
    SymbolAdded {
        name: String,
        kind: SymbolKind,
        signature: String,
        file_path: String,
    },
    SymbolRemoved {
        canonical_id: String,
        name: String,
        kind: SymbolKind,
        file_path: String,
    },
    SignatureChanged {
        canonical_id: String,
        name: String,
        old_signature: String,
        new_signature: String,
        file_path: String,
    },
    SymbolRenamed {
        old_canonical_id: String,
        old_name: String,
        new_name: String,
        new_canonical_id: String,
        file_path: String,
    },
    SymbolMoved {
        canonical_id: String,
        name: String,
        old_file: String,
        new_file: String,
    },
    ExportAdded {
        canonical_id: String,
        name: String,
        file_path: String,
    },
    ExportRemoved {
        canonical_id: String,
        name: String,
        file_path: String,
    },
}

impl AtomicChange {
    /// The canonical_id of the changed symbol, for server-side lookup.
    pub fn canonical_id(&self) -> Option<&str> {
        match self {
            AtomicChange::SymbolAdded { .. } => None,
            AtomicChange::SymbolRemoved { canonical_id, .. }
            | AtomicChange::SignatureChanged { canonical_id, .. }
            | AtomicChange::SymbolMoved { canonical_id, .. }
            | AtomicChange::ExportAdded { canonical_id, .. }
            | AtomicChange::ExportRemoved { canonical_id, .. } => Some(canonical_id),
            AtomicChange::SymbolRenamed {
                old_canonical_id, ..
            } => Some(old_canonical_id),
        }
    }
}

/// Compute a canonical ID for a `RawSymbol` within a given file and repo.
fn raw_symbol_canonical_id(sym: &RawSymbol, file_path: &str, repo_url: &str) -> String {
    let scope = sym.scope_chain.as_deref().unwrap_or("");
    canonical_symbol_id(repo_url, file_path, &sym.name, scope)
}

/// Match old and new symbols by canonical_id to detect changes.
///
/// Matching strategy:
/// 1. Match by canonical_id (scope-based, stable across line shifts)
/// 2. Unmatched old symbols: look for a rename (same kind + similar signature)
/// 3. Remaining unmatched old: SymbolRemoved
/// 4. Remaining unmatched new: SymbolAdded
/// 5. Matched pairs with different signatures: SignatureChanged
/// 6. Matched pairs with visibility change: ExportAdded / ExportRemoved
pub fn diff_symbols(
    old_symbols: &[RawSymbol],
    new_symbols: &[RawSymbol],
    file_path: &str,
    repo_url: &str,
) -> Vec<AtomicChange> {
    // nw-113: the `<module>` owner exists while a file has top-level calls;
    // it is not an API anything imports, so gaining or losing it (or editing
    // the top-level code it hashes) is not a symbol change. Everything that
    // feeds `classify_change` comes through here or `compute_rename_moves`.
    let old_symbols: Vec<&RawSymbol> = old_symbols
        .iter()
        .filter(|s| !s.is_module_owner())
        .collect();
    let new_symbols: Vec<&RawSymbol> = new_symbols
        .iter()
        .filter(|s| !s.is_module_owner())
        .collect();
    let mut changes = Vec::new();

    // Build canonical_id -> symbol maps
    let old_map: HashMap<String, &RawSymbol> = old_symbols
        .iter()
        .map(|s| (raw_symbol_canonical_id(s, file_path, repo_url), *s))
        .collect();

    let new_map: HashMap<String, &RawSymbol> = new_symbols
        .iter()
        .map(|s| (raw_symbol_canonical_id(s, file_path, repo_url), *s))
        .collect();

    let mut matched_old: HashSet<String> = HashSet::new();
    let mut matched_new: HashSet<String> = HashSet::new();

    // Phase 1: Match by canonical_id
    for (cid, old_sym) in &old_map {
        if let Some(new_sym) = new_map.get(cid) {
            matched_old.insert(cid.clone());
            matched_new.insert(cid.clone());

            // Check signature change
            if old_sym.signature != new_sym.signature {
                changes.push(AtomicChange::SignatureChanged {
                    canonical_id: cid.clone(),
                    name: old_sym.name.clone(),
                    old_signature: old_sym.signature.clone(),
                    new_signature: new_sym.signature.clone(),
                    file_path: file_path.to_string(),
                });
            }

            // Check visibility change (export added/removed)
            let was_public = matches!(old_sym.visibility, Visibility::Public);
            let is_public = matches!(new_sym.visibility, Visibility::Public);
            if !was_public && is_public {
                changes.push(AtomicChange::ExportAdded {
                    canonical_id: cid.clone(),
                    name: new_sym.name.clone(),
                    file_path: file_path.to_string(),
                });
            } else if was_public && !is_public {
                changes.push(AtomicChange::ExportRemoved {
                    canonical_id: cid.clone(),
                    name: old_sym.name.clone(),
                    file_path: file_path.to_string(),
                });
            }
        }
    }

    // Phase 2: Detect renames among unmatched symbols
    let unmatched_old: Vec<(&String, &&RawSymbol)> = old_map
        .iter()
        .filter(|(cid, _)| !matched_old.contains(*cid))
        .collect();
    let mut unmatched_new: Vec<(&String, &&RawSymbol)> = new_map
        .iter()
        .filter(|(cid, _)| !matched_new.contains(*cid))
        .collect();

    for (old_cid, old_sym) in &unmatched_old {
        // Look for a rename: same kind, similar signature, different name
        if let Some(pos) = unmatched_new.iter().position(|(_, new_sym)| {
            new_sym.kind == old_sym.kind
                && new_sym.name != old_sym.name
                && signatures_similar(&old_sym.signature, &new_sym.signature)
        }) {
            let (new_cid, _new_sym) = unmatched_new.remove(pos);
            matched_old.insert((*old_cid).clone());
            matched_new.insert((*new_cid).clone());
            changes.push(AtomicChange::SymbolRenamed {
                old_canonical_id: (*old_cid).clone(),
                old_name: old_sym.name.clone(),
                new_name: _new_sym.name.clone(),
                new_canonical_id: (*new_cid).clone(),
                file_path: file_path.to_string(),
            });
        }
    }

    // Phase 3: Remaining unmatched old = removed, unmatched new = added.
    // Iterate the ORIGINAL slices (not the deduped maps) so that when two
    // symbols collide on canonical_id, a removal/addition is not silently
    // dropped — a missed removal would hide a breaking change.
    for sym in old_symbols {
        let cid = raw_symbol_canonical_id(sym, file_path, repo_url);
        if !matched_old.contains(&cid) {
            changes.push(AtomicChange::SymbolRemoved {
                canonical_id: cid,
                name: sym.name.clone(),
                kind: sym.kind,
                file_path: file_path.to_string(),
            });
        }
    }

    for sym in new_symbols {
        let cid = raw_symbol_canonical_id(sym, file_path, repo_url);
        if !matched_new.contains(&cid) {
            changes.push(AtomicChange::SymbolAdded {
                name: sym.name.clone(),
                kind: sym.kind,
                signature: sym.signature.clone(),
                file_path: file_path.to_string(),
            });
        }
    }

    changes
}

/// Heuristic: two signatures are "similar" if they share the same parameter
/// count. Used for rename detection.
fn signatures_similar(a: &str, b: &str) -> bool {
    count_params(a) == count_params(b)
}

/// True if a trimmed parameter fragment is a receiver (`self`/`cls`), not a
/// real parameter.
fn is_self_param(p: &str) -> bool {
    p.starts_with("self")
        || p.starts_with("&self")
        || p.starts_with("&mut self")
        || p.starts_with("cls")
}

/// Extract the balanced parameter list from a signature: the text between the
/// first `(` and its matching `)`. Depth-tracked so a closure/tuple param such
/// as `cb: Fn(i32) -> bool` does not truncate the list at an inner `)`.
fn extract_param_list(sig: &str) -> Option<&str> {
    let start = sig.find('(')?;
    let mut depth = 0i32;
    for (i, c) in sig[start..].char_indices() {
        match c {
            '(' => depth += 1,
            ')' => {
                depth -= 1;
                if depth == 0 {
                    return Some(&sig[start + 1..start + i]);
                }
            }
            _ => {}
        }
    }
    None
}

/// Split a parameter list on top-level commas, ignoring commas nested inside
/// `<>`, `()`, or `[]` — e.g. generics like `Option<Map<K, V>>` and tuples.
fn split_top_level_params(params: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut depth = 0i32;
    let mut start = 0;
    for (i, c) in params.char_indices() {
        match c {
            '<' | '(' | '[' => depth += 1,
            '>' | ')' | ']' => depth -= 1,
            ',' if depth <= 0 => {
                out.push(&params[start..i]);
                start = i + 1;
            }
            _ => {}
        }
    }
    out.push(&params[start..]);
    out
}

/// Count the number of parameters in a function signature string.
fn count_params(sig: &str) -> usize {
    let Some(params) = extract_param_list(sig) else {
        return 0;
    };
    let trimmed = params.trim();
    if trimmed.is_empty() {
        return 0;
    }
    split_top_level_params(trimmed)
        .into_iter()
        .filter(|p| !is_self_param(p.trim()))
        .count()
}

/// Compute atomic changes for a single file by parsing old and new content.
///
/// `old_content`: the file content at the last indexed commit
/// `new_content`: the current working tree content
/// `file_path`: repo-relative path
/// `repo_url`: the repo URL (for canonical_id computation)
pub fn compute_file_changes(
    old_content: &str,
    new_content: &str,
    file_path: &str,
    repo_url: &str,
) -> Result<Vec<AtomicChange>, anyhow::Error> {
    let path = Path::new(file_path);
    let old_result = nestweaver_parser::parse_source(path, old_content)?;
    let new_result = nestweaver_parser::parse_source(path, new_content)?;
    Ok(diff_symbols(
        &old_result.symbols,
        &new_result.symbols,
        file_path,
        repo_url,
    ))
}

/// Compute all atomic changes in the working tree vs the last indexed state.
///
/// 1. Run `git diff --name-only HEAD` to find changed files
/// 2. For each changed file that's a supported language:
///    a. Read the old content from `git show HEAD:<file>`
///    b. Read the new content from the working tree
///    c. Diff symbols
/// 3. Return the combined list of atomic changes
pub fn compute_local_changes(
    repo_path: &Path,
    repo_url: &str,
) -> Result<Vec<AtomicChange>, anyhow::Error> {
    use anyhow::Context;

    // Unstaged changes
    // A working-tree diff runs the repository's clean filters unless
    // `isolated_git_in` disables them, and a submodule's own filters unless
    // Git stays out of submodule working trees.
    let output = crate::git_cmd::isolated_git_in(repo_path)?
        .args([
            "diff",
            "--name-only",
            crate::git_cmd::IGNORE_SUBMODULE_WORKTREES,
            "HEAD",
        ])
        .current_dir(repo_path)
        .output()
        .context("git diff --name-only HEAD")?;

    let changed_files: Vec<&str> = std::str::from_utf8(&output.stdout)?
        .lines()
        .filter(|l| !l.is_empty())
        .collect();

    // Staged but not yet committed changes
    let staged = crate::git_cmd::isolated_git_in(repo_path)?
        .args([
            "diff",
            "--name-only",
            crate::git_cmd::IGNORE_SUBMODULE_WORKTREES,
            "--cached",
        ])
        .current_dir(repo_path)
        .output()
        .context("git diff --name-only --cached")?;

    let staged_files: Vec<&str> = std::str::from_utf8(&staged.stdout)?
        .lines()
        .filter(|l| !l.is_empty())
        .collect();

    let mut all_files: HashSet<String> = HashSet::new();
    for f in changed_files.iter().chain(staged_files.iter()) {
        all_files.insert(f.to_string());
    }

    let mut all_changes = Vec::new();

    for file in &all_files {
        let path = Path::new(file.as_str());
        // Skip non-code files
        if nestweaver_parser::detect_language(path).is_none() {
            continue;
        }

        // Get old content from HEAD
        let old_output = crate::git_cmd::isolated_git()
            .args(["show", &format!("HEAD:{}", file)])
            .current_dir(repo_path)
            .output();

        let old_content = match old_output {
            Ok(o) if o.status.success() => String::from_utf8_lossy(&o.stdout).to_string(),
            _ => String::new(), // New file -- no old content
        };

        // Get new content from working tree
        let new_content = std::fs::read_to_string(repo_path.join(file)).unwrap_or_default();

        if old_content.is_empty() && new_content.is_empty() {
            continue;
        }

        match compute_file_changes(&old_content, &new_content, file, repo_url) {
            Ok(changes) => all_changes.extend(changes),
            Err(e) => {
                tracing::warn!(file, error = %e, "failed to diff file, skipping");
            }
        }
    }

    Ok(all_changes)
}

// ── Compatibility classification (Task 8) ────────────────────────────

/// Severity classification for impact analysis results.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ImpactSeverity {
    Breaking,
    Warning,
    Info,
}

impl std::fmt::Display for ImpactSeverity {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ImpactSeverity::Breaking => write!(f, "BREAKING"),
            ImpactSeverity::Warning => write!(f, "WARNING"),
            ImpactSeverity::Info => write!(f, "INFO"),
        }
    }
}

/// A single impact result from server-side analysis.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ImpactResult {
    pub change_canonical_id: String,
    pub change_kind: String,
    pub affected_canonical_id: String,
    pub affected_name: String,
    pub affected_repo_url: String,
    pub affected_file: String,
    pub affected_line: u32,
    pub affected_signature: String,
    pub severity: ImpactSeverity,
    pub reason: String,
}

/// Classify the base severity of an atomic change (before considering callers).
pub fn classify_change(change: &AtomicChange) -> ImpactSeverity {
    match change {
        AtomicChange::SymbolRemoved { .. } => ImpactSeverity::Breaking,
        AtomicChange::ExportRemoved { .. } => ImpactSeverity::Breaking,
        AtomicChange::SignatureChanged {
            old_signature,
            new_signature,
            file_path,
            ..
        } => classify_signature_change(old_signature, new_signature, file_path),
        AtomicChange::SymbolRenamed { .. } => ImpactSeverity::Breaking,
        // Moving a symbol to a different file breaks importers of the old path.
        AtomicChange::SymbolMoved { .. } => ImpactSeverity::Breaking,
        AtomicChange::SymbolAdded { .. } => ImpactSeverity::Info,
        AtomicChange::ExportAdded { .. } => ImpactSeverity::Info,
    }
}

/// Language class for breaking-change classification.
///
/// - `Static`: statically-typed, no default arguments (Rust, Go, Java, C/C++,
///   TypeScript at the type level). Positional arity and exact parameter types
///   are load-bearing at compile time, so any arity change or param type change
///   breaks every caller.
/// - `Dynamic`: dynamic / defaulted-args + keyword calls (Python, Ruby, JS/TS
///   runtime, PHP, Lua). A *trailing* defaulted param can be purely additive,
///   but middle insertions, required additions, removals and reorders still
///   break positional callers.
///
/// Governing principle (SemVer 2.0, Rust RFC 1105 "any change in arity is a
/// breaking change", Cargo SemVer reference `fn-change-arity` / `fn-generalize-
/// mismatch` = MAJOR, apidiff, Revapi, japicmp): **default any arity change or
/// param-type change to BREAKING unless there is positive, language-specific
/// evidence it is safe.** An unknown language is therefore treated as `Static`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LangClass {
    Static,
    Dynamic,
}

/// Classify a file path into a language class. Unknown extensions fall back to
/// `Static` so we fail toward BREAKING.
fn lang_class_of(path: &str) -> LangClass {
    if is_dynamic_language_file(path) {
        LangClass::Dynamic
    } else {
        LangClass::Static
    }
}

/// Classify a signature change by comparing old and new signatures.
/// Takes the affected file path to determine static vs dynamic language.
///
/// See the classification table on [`LangClass`]. The rule of thumb is: only a
/// Class D signature that gains a *purely trailing, defaulted* parameter (no
/// positional shift, no required add) is safe (INFO). Everything else that
/// touches arity, order, or a static param type is BREAKING; a same-arity param
/// type change in a dynamic language is WARNING.
pub fn classify_signature_change(
    old_sig: &str,
    new_sig: &str,
    affected_file_path: &str,
) -> ImpactSeverity {
    let class = lang_class_of(affected_file_path);
    let old_params = params_of(old_sig);
    let new_params = params_of(new_sig);

    use std::cmp::Ordering;
    match new_params.len().cmp(&old_params.len()) {
        Ordering::Greater => {
            // Params were added. The ONLY back-compatible case is a Class D
            // signature where the added params are all appended at the END and
            // all carry defaults (no positional shift, no required add). Any
            // middle insertion, any required add, and every Class S add is a
            // breaking arity change (RFC 1105).
            if class == LangClass::Dynamic && is_trailing_defaulted_add(&old_params, &new_params) {
                ImpactSeverity::Info
            } else {
                ImpactSeverity::Breaking
            }
        }
        Ordering::Less => {
            // Removing a param breaks positional callers passing the old arity
            // in every language, static or dynamic.
            ImpactSeverity::Breaking
        }
        Ordering::Equal => {
            // Same arity. Distinguish reorder (breaking everywhere) from a
            // param type/annotation change.
            if is_reorder(&old_params, &new_params) {
                ImpactSeverity::Breaking
            } else if params_differ(&old_params, &new_params) {
                match class {
                    // Static: any positional param difference (name or type) is
                    // load-bearing at compile time => BREAKING.
                    LangClass::Static => ImpactSeverity::Breaking,
                    LangClass::Dynamic => {
                        if positional_names_differ(&old_params, &new_params) {
                            // A param RENAME breaks keyword-argument callers
                            // (`foo(a=1)`) in a dynamic language => BREAKING.
                            ImpactSeverity::Breaking
                        } else {
                            // Names match positionally; only a type annotation
                            // changed, which is not enforced at the call site
                            // in a dynamic language => advisory WARNING.
                            ImpactSeverity::Warning
                        }
                    }
                }
            } else {
                // Params are positionally identical — the change is elsewhere
                // (return type, attributes, body). Advisory.
                ImpactSeverity::Warning
            }
        }
    }
}

fn is_dynamic_language_file(path: &str) -> bool {
    path.ends_with(".py")
        || path.ends_with(".js")
        || path.ends_with(".mjs")
        || path.ends_with(".cjs")
        || path.ends_with(".jsx")
        || path.ends_with(".ts")
        || path.ends_with(".tsx")
        || path.ends_with(".mts")
        || path.ends_with(".cts")
        || path.ends_with(".rb")
        || path.ends_with(".lua")
        || path.ends_with(".php")
}

/// Split a signature into its real parameters (receivers like `self`/`cls`
/// filtered out), each trimmed.
fn params_of(sig: &str) -> Vec<&str> {
    let Some(params) = extract_param_list(sig) else {
        return Vec::new();
    };
    let trimmed = params.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }
    split_top_level_params(trimmed)
        .into_iter()
        .map(|p| p.trim())
        .filter(|p| !is_self_param(p))
        .collect()
}

/// The leading identifier of a parameter fragment (the name), e.g. `a` from
/// `a: i32`, `b` from `b=None`, `mut x` -> `x`. Used to detect positional
/// shifts and reorders.
fn param_name(p: &str) -> &str {
    let p = p.trim();
    // Strip a leading `mut ` binding modifier (Rust).
    let p = p.strip_prefix("mut ").unwrap_or(p);
    let end = p
        .find(|c: char| c == ':' || c == '=' || c.is_whitespace())
        .unwrap_or(p.len());
    p[..end].trim()
}

/// True if a parameter fragment carries an explicit default value (`= …`).
/// Only dynamic languages have call-site defaults; a Rust `Option<T>` param has
/// no `=` and is still required, so it is correctly not treated as a default.
fn param_has_default(p: &str) -> bool {
    p.contains('=')
}

/// True if `new` is `old` with one or more *trailing* defaulted params appended:
/// the first `old.len()` parameter names match positionally, and every added
/// trailing param carries a default. This is the only additive (safe) shape.
fn is_trailing_defaulted_add(old: &[&str], new: &[&str]) -> bool {
    if new.len() <= old.len() {
        return false;
    }
    // The existing params must remain a positional prefix (no middle insertion).
    if old
        .iter()
        .zip(new.iter())
        .any(|(o, n)| param_name(o) != param_name(n))
    {
        return false;
    }
    // Every newly-appended trailing param must have a default.
    new[old.len()..].iter().all(|p| param_has_default(p))
}

/// True if `old` and `new` have the same set of parameter names but in a
/// different positional order (a breaking reorder).
fn is_reorder(old: &[&str], new: &[&str]) -> bool {
    if old.len() != new.len() {
        return false;
    }
    let old_names: Vec<&str> = old.iter().map(|p| param_name(p)).collect();
    let new_names: Vec<&str> = new.iter().map(|p| param_name(p)).collect();
    if old_names == new_names {
        return false; // same order — not a reorder
    }
    let mut a = old_names.clone();
    let mut b = new_names.clone();
    a.sort_unstable();
    b.sort_unstable();
    a == b // same multiset, different order
}

/// True if any positional parameter NAME differs between `old` and `new` of
/// equal length — i.e. a rename (as opposed to a type/annotation-only change).
/// Keys on `param_name` so a Dynamic annotation change (`a: int` -> `a: str`,
/// name unchanged) is NOT flagged as a rename.
fn positional_names_differ(old: &[&str], new: &[&str]) -> bool {
    old.len() == new.len()
        && old
            .iter()
            .zip(new.iter())
            .any(|(o, n)| param_name(o) != param_name(n))
}

/// True if any positional parameter fragment differs (after whitespace
/// normalization) between `old` and `new` of equal length — e.g. a type change.
fn params_differ(old: &[&str], new: &[&str]) -> bool {
    old.len() == new.len()
        && old
            .iter()
            .zip(new.iter())
            .any(|(o, n)| normalize_ws(o) != normalize_ws(n))
}

/// Collapse internal whitespace runs to a single space and trim.
fn normalize_ws(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Format a human-readable reason string for an impact result.
pub fn format_impact_reason(change: &AtomicChange, severity: &ImpactSeverity) -> String {
    match change {
        AtomicChange::SignatureChanged {
            name,
            old_signature,
            new_signature,
            ..
        } => {
            let old_count = count_params(old_signature);
            let new_count = count_params(new_signature);
            match severity {
                ImpactSeverity::Breaking => {
                    if new_count > old_count {
                        format!(
                            "{}(): parameter count changed ({} -> {}) — call site passes {} args",
                            name, old_count, new_count, old_count
                        )
                    } else if new_count < old_count {
                        format!(
                            "{}(): parameter removed — call site passes {} args but function now takes {}",
                            name, old_count, new_count
                        )
                    } else {
                        format!(
                            "{}(): signature changed — {} -> {}",
                            name, old_signature, new_signature
                        )
                    }
                }
                ImpactSeverity::Warning => {
                    format!(
                        "{}(): signature changed (dynamic language) — {} -> {}",
                        name, old_signature, new_signature
                    )
                }
                ImpactSeverity::Info => {
                    format!(
                        "{}(): new parameters have defaults — existing call sites likely unaffected",
                        name
                    )
                }
            }
        }
        AtomicChange::SymbolRemoved { name, .. } => {
            format!("'{}' was removed — reference will break", name)
        }
        AtomicChange::ExportRemoved { name, .. } => {
            format!("'{}' export was removed — import will fail", name)
        }
        AtomicChange::SymbolRenamed {
            old_name, new_name, ..
        } => {
            format!(
                "renamed from '{}' to '{}' — import will fail",
                old_name, new_name
            )
        }
        AtomicChange::SymbolMoved {
            name,
            old_file,
            new_file,
            ..
        } => {
            format!(
                "'{}' moved from {} to {} — import path will break",
                name, old_file, new_file
            )
        }
        _ => String::new(),
    }
}

/// Check if a file path looks like a test file.
pub fn is_test_file(path: &str) -> bool {
    path.contains("/test/")
        || path.contains("/tests/")
        || path.contains("_test.")
        || path.contains(".test.")
        || path.contains(".spec.")
        || path.ends_with("_test.rs")
        || path.ends_with("_test.go")
        || path.ends_with("_test.py")
}

/// Upper bound on transitive impact depth.
///
/// nw-268: the `ImpactAnalysis` gRPC handler accepted any `max_depth` a caller
/// sent, while its sibling traversal clamped at 64 — and the CLI half
/// (`pre-push-impact --max-depth`) had no `value_parser` at all, so a typo like
/// `--max-depth 100000` became an unbounded graph walk rather than a usage
/// error.
///
/// Defined here, once, because the divergence was two independent limits — one
/// of them absent. 64 matches the sibling that already had it; a depth beyond
/// that has traversed the entire graph on any real repository.
pub const MAX_IMPACT_DEPTH: u32 = 64;

// ── Server-side impact analysis (Task 7) ─────────────────────────────

/// Server-side impact analysis: given atomic changes, query the graph store
/// for affected symbols and classify severity.
///
/// For each change:
/// - SignatureChanged -> find all callers via depth-bounded traversal, classify
/// - SymbolRemoved / ExportRemoved -> find all references, mark as BREAKING
/// - SymbolRenamed -> find all importers, mark as BREAKING
/// - SymbolMoved -> find all importers, mark as BREAKING
/// - SymbolAdded / ExportAdded -> no impact (no existing dependents)
pub fn analyze_impact(
    store: &nestweaver_store::GraphStore,
    changes: &[AtomicChange],
    max_depth: u32,
    include_tests: bool,
) -> Result<Vec<ImpactResult>, anyhow::Error> {
    let mut impacts = Vec::new();

    // Cache repo_uid -> repo_url mappings
    let repos = store.list_repos(None)?;
    let repo_url_map: HashMap<String, String> = repos
        .into_iter()
        .map(|r| (r.uid.clone(), r.url.clone()))
        .collect();

    let resolve_repo_url = |repo_uid: &str| -> String {
        repo_url_map
            .get(repo_uid)
            .cloned()
            .unwrap_or_else(|| repo_uid.to_string())
    };

    // Look up a symbol by canonical_id, falling back to name + file_path
    // when canonical_id doesn't match (common when the repo URL used during
    // diff analysis differs from the indexed URL, e.g. git@ vs https://,
    // or local path vs remote URL).
    let resolve_symbol = |canonical_id: &str,
                          change: &AtomicChange|
     -> Result<Option<nestweaver_schema::Symbol>, anyhow::Error> {
        if let Some(sym) = store.symbol_by_canonical_id(canonical_id)? {
            return Ok(Some(sym));
        }
        // Fallback: extract name and file_path from the change to search
        // by those fields instead of the repo-url-dependent canonical_id.
        let (name, file_path) = match change {
            AtomicChange::SignatureChanged {
                name, file_path, ..
            }
            | AtomicChange::SymbolRemoved {
                name, file_path, ..
            }
            | AtomicChange::ExportRemoved {
                name, file_path, ..
            }
            | AtomicChange::SymbolAdded {
                name, file_path, ..
            }
            | AtomicChange::ExportAdded {
                name, file_path, ..
            }
            | AtomicChange::SymbolMoved {
                name,
                old_file: file_path,
                ..
            } => (name.as_str(), file_path.as_str()),
            AtomicChange::SymbolRenamed {
                old_name,
                file_path,
                ..
            } => (old_name.as_str(), file_path.as_str()),
        };
        if let Some(sym) = store.find_symbol_by_name_and_file(name, file_path)? {
            tracing::debug!(
                canonical_id,
                name,
                file_path,
                "canonical_id lookup failed, found symbol by name+file fallback"
            );
            return Ok(Some(sym));
        }
        Ok(None)
    };

    // Depth-bounded traversal: collect direct references (depth 1) then
    // transitively follow callers up to max_depth.  Direct references get
    // the natural severity; each additional hop downgrades to Warning/Info
    // because the call site is indirectly affected.
    let effective_depth = max_depth.max(1);

    for change in changes {
        match change {
            AtomicChange::SignatureChanged {
                canonical_id,
                name: _,
                old_signature,
                new_signature,
                file_path: _,
            } => {
                if let Some(symbol) = resolve_symbol(canonical_id, change)? {
                    let direct_severity =
                        classify_signature_change(old_signature, new_signature, &symbol.file_path);
                    let direct_reason = format_impact_reason(change, &direct_severity);
                    collect_transitive_references(
                        store,
                        &symbol.uid,
                        canonical_id,
                        "SIGNATURE_CHANGED",
                        direct_severity,
                        &direct_reason,
                        effective_depth,
                        include_tests,
                        &resolve_repo_url,
                        &mut impacts,
                    );
                }
            }
            AtomicChange::SymbolRemoved {
                canonical_id, name, ..
            }
            | AtomicChange::ExportRemoved {
                canonical_id, name, ..
            } => {
                let change_kind = if matches!(change, AtomicChange::ExportRemoved { .. }) {
                    "EXPORT_REMOVED"
                } else {
                    "SYMBOL_REMOVED"
                };
                if let Some(symbol) = resolve_symbol(canonical_id, change)? {
                    let reason = format!("'{}' was removed — reference will break", name);
                    collect_transitive_references(
                        store,
                        &symbol.uid,
                        canonical_id,
                        change_kind,
                        ImpactSeverity::Breaking,
                        &reason,
                        effective_depth,
                        include_tests,
                        &resolve_repo_url,
                        &mut impacts,
                    );
                }
            }
            AtomicChange::SymbolRenamed {
                old_canonical_id,
                old_name,
                new_name,
                ..
            } => {
                if let Some(symbol) = resolve_symbol(old_canonical_id, change)? {
                    let importers = store.importers_of(&symbol.uid)?;
                    for importer in importers {
                        if !include_tests && is_test_file(&importer.file_path) {
                            continue;
                        }
                        let repo_url = resolve_repo_url(&importer.repo_uid);
                        impacts.push(ImpactResult {
                            change_canonical_id: old_canonical_id.clone(),
                            change_kind: "SYMBOL_RENAMED".to_string(),
                            affected_canonical_id: importer
                                .canonical_id
                                .clone()
                                .unwrap_or_default(),
                            affected_name: importer.display_name().into_owned(),
                            affected_repo_url: repo_url,
                            affected_file: importer.file_path.clone(),
                            affected_line: importer.start_line,
                            affected_signature: importer.signature.clone(),
                            severity: ImpactSeverity::Breaking,
                            reason: format!(
                                "renamed from '{}' to '{}' — import will fail",
                                old_name, new_name
                            ),
                        });
                    }
                }
            }
            AtomicChange::SymbolAdded { .. } | AtomicChange::ExportAdded { .. } => {
                // No impact — new symbols have no existing dependents
            }
            AtomicChange::SymbolMoved {
                canonical_id,
                name,
                old_file,
                new_file,
            } => {
                if let Some(symbol) = resolve_symbol(canonical_id, change)? {
                    let importers = store.importers_of(&symbol.uid)?;
                    for importer in importers {
                        if !include_tests && is_test_file(&importer.file_path) {
                            continue;
                        }
                        let repo_url = resolve_repo_url(&importer.repo_uid);
                        impacts.push(ImpactResult {
                            change_canonical_id: canonical_id.clone(),
                            change_kind: "SYMBOL_MOVED".to_string(),
                            affected_canonical_id: importer
                                .canonical_id
                                .clone()
                                .unwrap_or_default(),
                            affected_name: importer.display_name().into_owned(),
                            affected_repo_url: repo_url,
                            affected_file: importer.file_path.clone(),
                            affected_line: importer.start_line,
                            affected_signature: String::new(),
                            severity: ImpactSeverity::Breaking,
                            reason: format!(
                                "'{}' moved from {} to {} — import path will break",
                                name, old_file, new_file
                            ),
                        });
                    }
                }
            }
        }
    }

    Ok(impacts)
}

/// Collect direct references to `root_uid` and then transitively follow
/// callers up to `max_depth`. Direct references (depth 1) inherit the
/// provided `direct_severity`; deeper hops are downgraded to at most
/// Warning (depth 2) or Info (depth 3+).
#[allow(clippy::too_many_arguments)]
fn collect_transitive_references(
    store: &nestweaver_store::GraphStore,
    root_uid: &str,
    change_canonical_id: &str,
    change_kind: &str,
    direct_severity: ImpactSeverity,
    direct_reason: &str,
    max_depth: u32,
    include_tests: bool,
    resolve_repo_url: &dyn Fn(&str) -> String,
    impacts: &mut Vec<ImpactResult>,
) {
    let mut visited = HashSet::new();
    visited.insert(root_uid.to_string());

    // BFS frontier: (uid, depth)
    let mut frontier: Vec<(String, u32)> = vec![(root_uid.to_string(), 0)];

    while let Some((uid, depth)) = frontier.pop() {
        if depth >= max_depth {
            continue;
        }

        let refs = match store.references_to(&uid) {
            Ok(r) => r,
            Err(_) => continue,
        };

        for ref_sym in refs {
            if visited.contains(&ref_sym.uid) {
                continue;
            }
            visited.insert(ref_sym.uid.clone());

            if !include_tests && is_test_file(&ref_sym.file_path) {
                continue;
            }

            let hop = depth + 1;
            let severity = if hop == 1 {
                direct_severity
            } else if hop == 2 {
                // Indirect caller — at most Warning.
                match direct_severity {
                    ImpactSeverity::Breaking => ImpactSeverity::Warning,
                    other => other,
                }
            } else {
                ImpactSeverity::Info
            };

            let reason = if hop == 1 {
                direct_reason.to_string()
            } else {
                format!(
                    "{} (indirect caller, {} hop{} away)",
                    direct_reason,
                    hop,
                    if hop > 1 { "s" } else { "" }
                )
            };

            let repo_url = resolve_repo_url(&ref_sym.repo_uid);
            impacts.push(ImpactResult {
                change_canonical_id: change_canonical_id.to_string(),
                change_kind: change_kind.to_string(),
                affected_canonical_id: ref_sym.canonical_id.clone().unwrap_or_default(),
                affected_name: ref_sym.display_name().into_owned(),
                affected_repo_url: repo_url,
                affected_file: ref_sym.file_path.clone(),
                affected_line: ref_sym.start_line,
                affected_signature: ref_sym.signature.clone(),
                severity,
                reason,
            });

            // Enqueue for deeper traversal
            if hop < max_depth {
                frontier.push((ref_sym.uid.clone(), hop));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    /// A repository's clean filters and diff drivers never run.
    #[test]
    fn compute_local_changes_runs_no_repository_attribute_programs() {
        let repo = crate::git_cmd::hostile_repo::hostile_repo();
        let changes = compute_local_changes(repo.path(), REPO_URL).unwrap();
        assert!(!changes.is_empty(), "the edits must still be seen");
        assert_eq!(repo.ran(), Vec::<String>::new());
    }

    /// Comparing the working tree reads the index, which would run the
    /// repository's `core.fsmonitor` program without isolation.
    #[test]
    fn local_changes_do_not_run_the_repository_fsmonitor() {
        use std::os::unix::fs::PermissionsExt;
        use std::process::Command;
        let repo = tempfile::tempdir().unwrap();
        let markers = tempfile::tempdir().unwrap();
        let git = |args: &[&str]| {
            let output = Command::new("git")
                .args(args)
                .current_dir(repo.path())
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .output()
                .unwrap();
            assert!(output.status.success(), "{args:?}: {output:?}");
        };
        git(&["init", "-q"]);
        std::fs::write(repo.path().join("a.ts"), "export function a() {}\n").unwrap();
        git(&["add", "a.ts"]);
        git(&[
            "-c",
            "user.email=t@example.com",
            "-c",
            "user.name=t",
            "commit",
            "-qm",
            "a",
        ]);
        let fsmonitor = markers.path().join("fsmonitor");
        std::fs::write(
            &fsmonitor,
            format!(
                "#!/bin/sh\ntouch '{}'\n",
                markers.path().join("ran").display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&fsmonitor, std::fs::Permissions::from_mode(0o755)).unwrap();
        git(&["config", "core.fsmonitor", fsmonitor.to_str().unwrap()]);
        std::fs::write(
            repo.path().join("a.ts"),
            "export function a(x: number) {}\n",
        )
        .unwrap();

        git(&["diff", "--name-only", "HEAD"]);
        assert!(markers.path().join("ran").exists(), "baseline fsmonitor");
        std::fs::remove_file(markers.path().join("ran")).unwrap();

        let changes = compute_local_changes(repo.path(), "r").unwrap();
        assert!(!changes.is_empty());
        assert!(!markers.path().join("ran").exists(), "fsmonitor ran");
    }

    /// nw-113: the `<module>` owner is an artefact of top-level calls, not an
    /// API. Removing a file's last top-level call must not read as a Breaking
    /// removal, and adding one must not read as a new symbol.
    #[test]
    fn module_owner_changes_are_not_symbol_changes() {
        let with_call = "export function f() { return 1; }\nf();\n";
        let without_call = "export function f() { return 1; }\n";
        for (old, new) in [(with_call, without_call), (without_call, with_call)] {
            let changes =
                compute_file_changes(old, new, "src/a.ts", "https://example.com/r.git").unwrap();
            assert!(
                changes.is_empty(),
                "a top-level call edit is not a symbol change: {changes:?}"
            );
        }
    }
    use super::*;

    const REPO_URL: &str = "https://github.com/acme/api";

    /// analyze_impact (the ImpactAnalysis RPC / pre-push-impact path) must report
    /// consumers in OTHER repos. Regression guard for cross-boundary intelligence:
    /// removing a symbol used by a downstream repo via a cross-repo link must be
    /// flagged, not silently dropped at the repo boundary.
    #[test]
    fn analyze_impact_reports_cross_repo_consumers() {
        use nestweaver_schema::{
            CrossRepoLinkType, EdgeType, Repo, ResolvedEdge, Symbol, SymbolKind, Visibility,
        };
        use nestweaver_store::GraphStore;

        let store = GraphStore::in_memory().unwrap();

        // Two repos: an api repo that owns the changed symbol, and a client repo
        // whose symbol consumes it across the boundary.
        for (uid, url) in [
            ("repo:api", "https://github.com/acme/api"),
            ("repo:client", "https://github.com/acme/client"),
        ] {
            store
                .insert_repo(&Repo {
                    uid: uid.to_string(),
                    url: url.to_string(),
                    indexed_sha: "sha".to_string(),
                    staleness_commits_behind: 0,
                    instance_id: "inst".to_string(),
                    name: None,
                    root_path: None,
                })
                .unwrap();
        }

        let canonical =
            canonical_symbol_id("https://github.com/acme/api", "src/api.rs", "Handler", "");
        let mk = |uid: &str, name: &str, repo: &str, file: &str, cid: Option<String>| Symbol {
            uid: uid.to_string(),
            name: name.to_string(),
            kind: SymbolKind::Function,
            repo_uid: repo.to_string(),
            file_path: file.to_string(),
            start_line: 5,
            end_line: 9,
            signature: format!("fn {name}()"),
            summary: None,
            content_hash: format!("h_{uid}"),
            embedding: None,
            pagerank_score: None,
            is_entry_point: false,
            entry_point_kind: None,
            visibility: Visibility::Inferred,
            type_info: None,
            framework_hint: None,
            canonical_id: cid,
        };
        store
            .insert_symbol(&mk(
                "api",
                "Handler",
                "repo:api",
                "src/api.rs",
                Some(canonical.clone()),
            ))
            .unwrap();
        store
            .insert_symbol(&mk(
                "client",
                "Caller",
                "repo:client",
                "src/client.rs",
                None,
            ))
            .unwrap();
        store
            .insert_edge(&ResolvedEdge {
                source_uid: "client".to_string(),
                target_uid: "api".to_string(),
                edge_type: EdgeType::CrossRepoLink,
                confidence: 0.9,
                link_type: Some(CrossRepoLinkType::SharedImport),
                evidence: vec![],
            })
            .unwrap();

        let changes = vec![AtomicChange::SymbolRemoved {
            canonical_id: canonical,
            name: "Handler".to_string(),
            kind: SymbolKind::Function,
            file_path: "src/api.rs".to_string(),
        }];

        let impacts = analyze_impact(&store, &changes, 5, true).unwrap();
        assert!(
            impacts.iter().any(|i| i.affected_name == "Caller"
                && i.affected_repo_url == "https://github.com/acme/client"),
            "analyze_impact must report the cross-repo consumer; got: {:?}",
            impacts
                .iter()
                .map(|i| (&i.affected_name, &i.affected_repo_url))
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn detects_signature_change() {
        let old = "pub fn process(amount: f64) -> bool { true }";
        let new = "pub fn process(amount: f64, currency: &str) -> bool { true }";
        let changes = compute_file_changes(old, new, "src/lib.rs", REPO_URL).unwrap();
        let sig_change = changes
            .iter()
            .find(|c| matches!(c, AtomicChange::SignatureChanged { .. }));
        assert!(sig_change.is_some(), "should detect signature change");
    }

    #[test]
    fn detects_symbol_removed() {
        let old = "pub fn foo() {}\npub fn bar() {}";
        let new = "pub fn foo() {}";
        let changes = compute_file_changes(old, new, "src/lib.rs", REPO_URL).unwrap();
        let removed = changes
            .iter()
            .find(|c| matches!(c, AtomicChange::SymbolRemoved { name, .. } if name == "bar"));
        assert!(removed.is_some(), "should detect bar was removed");
    }

    #[test]
    fn detects_symbol_added() {
        let old = "pub fn foo() {}";
        let new = "pub fn foo() {}\npub fn bar() {}";
        let changes = compute_file_changes(old, new, "src/lib.rs", REPO_URL).unwrap();
        let added = changes
            .iter()
            .find(|c| matches!(c, AtomicChange::SymbolAdded { name, .. } if name == "bar"));
        assert!(added.is_some(), "should detect bar was added");
    }

    #[test]
    fn detects_export_removed() {
        let old = "pub fn foo() {}";
        let new = "fn foo() {}";
        let changes = compute_file_changes(old, new, "src/lib.rs", REPO_URL).unwrap();
        let export_removed = changes
            .iter()
            .find(|c| matches!(c, AtomicChange::ExportRemoved { .. }));
        assert!(export_removed.is_some(), "should detect export was removed");
    }

    #[test]
    fn detects_export_added() {
        let old = "fn foo() {}";
        let new = "pub fn foo() {}";
        let changes = compute_file_changes(old, new, "src/lib.rs", REPO_URL).unwrap();
        let export_added = changes
            .iter()
            .find(|c| matches!(c, AtomicChange::ExportAdded { .. }));
        assert!(export_added.is_some(), "should detect export was added");
    }

    #[test]
    fn no_changes_for_identical_files() {
        let content = "pub fn foo() {}";
        let changes = compute_file_changes(content, content, "src/lib.rs", REPO_URL).unwrap();
        assert!(
            changes.is_empty(),
            "identical files should produce no changes"
        );
    }

    #[test]
    fn line_shift_does_not_produce_false_positive_for_scoped_symbols() {
        // Adding a comment above should NOT trigger a change for SCOPED symbols
        // (those with a scope chain like Foo::bar). Canonical IDs are line-shift
        // stable, so neither scoped nor top-level symbols change identity here.
        let old = "impl Foo {\n    pub fn bar(&self) {}\n}";
        let new = "// new comment\nimpl Foo {\n    pub fn bar(&self) {}\n}";
        let changes = compute_file_changes(old, new, "src/lib.rs", REPO_URL).unwrap();
        // bar (scoped as Foo::bar) should NOT produce a false positive
        let bar_changes: Vec<_> = changes
            .iter()
            .filter(|c| match c {
                AtomicChange::SymbolAdded { name, .. }
                | AtomicChange::SymbolRemoved { name, .. }
                | AtomicChange::SignatureChanged { name, .. } => name == "bar",
                _ => false,
            })
            .collect();
        assert!(
            bar_changes.is_empty(),
            "scoped symbol 'bar' should not produce false positives on line shift; got: {:?}",
            bar_changes
        );
    }

    #[test]
    fn line_shift_does_not_produce_false_positive_for_top_level_symbols() {
        // Inserting blank lines / a comment above a TOP-LEVEL function (empty
        // scope chain) must not register as a change. Canonical IDs are stable
        // across line shifts, so the symbol keeps its identity. Regression guard
        // for the canonical_id line-shift instability bug.
        let old = "pub fn helper(x: i32) -> i32 { x + 1 }";
        let new = "// added a doc line\n\npub fn helper(x: i32) -> i32 { x + 1 }";
        let changes = compute_file_changes(old, new, "src/lib.rs", REPO_URL).unwrap();
        let helper_changes: Vec<_> = changes
            .iter()
            .filter(|c| match c {
                AtomicChange::SymbolAdded { name, .. }
                | AtomicChange::SymbolRemoved { name, .. }
                | AtomicChange::SignatureChanged { name, .. } => name == "helper",
                _ => false,
            })
            .collect();
        assert!(
            helper_changes.is_empty(),
            "top-level symbol 'helper' should not produce false positives on line shift; got: {:?}",
            helper_changes
        );
    }

    #[test]
    fn detects_renamed_symbol() {
        let old = "pub fn process_payment(amount: f64) -> bool { true }";
        let new = "pub fn handle_payment(amount: f64) -> bool { true }";
        let changes = compute_file_changes(old, new, "src/lib.rs", REPO_URL).unwrap();
        let renamed = changes
            .iter()
            .find(|c| matches!(c, AtomicChange::SymbolRenamed { .. }));
        assert!(
            renamed.is_some(),
            "should detect rename; got: {:?}",
            changes
        );
    }

    #[test]
    fn count_params_works() {
        assert_eq!(count_params("fn foo()"), 0);
        assert_eq!(count_params("fn foo(a: i32)"), 1);
        assert_eq!(count_params("fn foo(a: i32, b: String)"), 2);
        assert_eq!(count_params("fn foo(&self, a: i32)"), 1);
        assert_eq!(count_params("fn foo(self, a: i32)"), 1);
        assert_eq!(count_params("def foo(cls, a)"), 1);
    }

    #[test]
    fn compute_local_changes_detects_working_tree_changes() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        std::fs::create_dir_all(repo.join("src")).unwrap();

        // Initial commit
        std::fs::write(
            repo.join("src/lib.rs"),
            "pub fn process(amount: f64) -> bool { true }",
        )
        .unwrap();
        init_git_repo(&repo);
        git_add_commit(&repo, "initial");

        // Modify file (not committed)
        std::fs::write(
            repo.join("src/lib.rs"),
            "pub fn process(amount: f64, currency: &str) -> bool { true }",
        )
        .unwrap();

        let changes = compute_local_changes(&repo, REPO_URL).unwrap();
        assert!(!changes.is_empty(), "should detect local changes");
        let sig_change = changes
            .iter()
            .find(|c| matches!(c, AtomicChange::SignatureChanged { .. }));
        assert!(
            sig_change.is_some(),
            "should detect signature change; got: {:?}",
            changes
        );
    }

    #[test]
    fn compute_local_changes_new_file() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        std::fs::create_dir_all(repo.join("src")).unwrap();

        // Initial commit with one file
        std::fs::write(repo.join("src/lib.rs"), "pub fn foo() {}").unwrap();
        init_git_repo(&repo);
        git_add_commit(&repo, "initial");

        // Add new file (not committed)
        std::fs::write(repo.join("src/bar.rs"), "pub fn bar() {}").unwrap();
        // Stage it so git diff --cached picks it up
        std::process::Command::new("git")
            .args(["add", "src/bar.rs"])
            .current_dir(&repo)
            .output()
            .unwrap();

        let changes = compute_local_changes(&repo, REPO_URL).unwrap();
        let added = changes
            .iter()
            .find(|c| matches!(c, AtomicChange::SymbolAdded { name, .. } if name == "bar"));
        assert!(
            added.is_some(),
            "should detect new file symbols as added; got: {:?}",
            changes
        );
    }

    #[test]
    fn compute_local_changes_no_changes() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        std::fs::create_dir_all(repo.join("src")).unwrap();

        std::fs::write(repo.join("src/lib.rs"), "pub fn foo() {}").unwrap();
        init_git_repo(&repo);
        git_add_commit(&repo, "initial");

        // No modifications
        let changes = compute_local_changes(&repo, REPO_URL).unwrap();
        assert!(
            changes.is_empty(),
            "should detect no changes; got: {:?}",
            changes
        );
    }

    // ── Compatibility classification tests ──

    #[test]
    fn classify_removed_is_breaking() {
        let change = AtomicChange::SymbolRemoved {
            canonical_id: "test:src/lib.rs#foo:abc".into(),
            name: "foo".into(),
            kind: SymbolKind::Function,
            file_path: "src/lib.rs".into(),
        };
        assert_eq!(classify_change(&change), ImpactSeverity::Breaking);
    }

    #[test]
    fn classify_export_removed_is_breaking() {
        let change = AtomicChange::ExportRemoved {
            canonical_id: "test:src/lib.rs#foo:abc".into(),
            name: "foo".into(),
            file_path: "src/lib.rs".into(),
        };
        assert_eq!(classify_change(&change), ImpactSeverity::Breaking);
    }

    #[test]
    fn classify_added_is_info() {
        let change = AtomicChange::SymbolAdded {
            name: "bar".into(),
            kind: SymbolKind::Function,
            signature: "fn bar()".into(),
            file_path: "src/lib.rs".into(),
        };
        assert_eq!(classify_change(&change), ImpactSeverity::Info);
    }

    #[test]
    fn classify_export_added_is_info() {
        let change = AtomicChange::ExportAdded {
            canonical_id: "test:src/lib.rs#foo:abc".into(),
            name: "foo".into(),
            file_path: "src/lib.rs".into(),
        };
        assert_eq!(classify_change(&change), ImpactSeverity::Info);
    }

    #[test]
    fn classify_renamed_is_breaking() {
        let change = AtomicChange::SymbolRenamed {
            old_canonical_id: "test:src/lib.rs#foo:abc".into(),
            old_name: "foo".into(),
            new_name: "bar".into(),
            new_canonical_id: "test:src/lib.rs#bar:def".into(),
            file_path: "src/lib.rs".into(),
        };
        assert_eq!(classify_change(&change), ImpactSeverity::Breaking);
    }

    #[test]
    fn classify_moved_is_breaking() {
        // PRD rule: moving a symbol to a different file breaks importers of the
        // old path, so it is Breaking (not Warning).
        let change = AtomicChange::SymbolMoved {
            canonical_id: "test:src/old.rs#foo:abc".into(),
            name: "foo".into(),
            old_file: "src/old.rs".into(),
            new_file: "src/new.rs".into(),
        };
        assert_eq!(classify_change(&change), ImpactSeverity::Breaking);
    }

    #[test]
    fn duplicate_canonical_id_reports_all_removals() {
        fn raw(name: &str, sig: &str) -> RawSymbol {
            RawSymbol {
                name: name.to_string(),
                kind: SymbolKind::Function,
                start_line: 1,
                end_line: 2,
                start_byte: None,
                end_byte: None,
                same_line_ordinal: 0,
                signature: sig.to_string(),
                content_hash: String::new(),
                is_entry_point: false,
                entry_point_kind: None,
                visibility: Visibility::Public,
                type_info: None,
                parent_name: None,
                scope_chain: None,
            }
        }
        // Two old symbols with the same name+scope collide on canonical_id, and
        // both are gone in the new set. Both removals must be reported — a
        // dropped removal is a missed breaking change.
        let old = vec![raw("dup", "fn dup(a: i32)"), raw("dup", "fn dup(b: i32)")];
        let new: Vec<RawSymbol> = vec![];
        let changes = diff_symbols(&old, &new, "src/lib.rs", "repo");
        let removed = changes
            .iter()
            .filter(|c| matches!(c, AtomicChange::SymbolRemoved { .. }))
            .count();
        assert_eq!(
            removed, 2,
            "both same-canonical_id removals must be reported, not deduped away"
        );
    }

    #[test]
    fn count_params_ignores_commas_inside_generics_and_tuples() {
        // Commas inside <>, (), [] are not parameter separators.
        assert_eq!(count_params("fn f(a: Option<Map<K, V>>, b: i32)"), 2);
        assert_eq!(count_params("fn f(a: HashMap<String, Vec<u8>>)"), 1);
        assert_eq!(count_params("fn f(a: (i32, i32), b: bool)"), 2);
    }

    #[test]
    fn added_required_option_param_is_breaking_in_rust() {
        // A new `Option<T>` param in Rust is REQUIRED at the call site (there is
        // no language-level default), so it breaks every caller.
        let sev =
            classify_signature_change("fn f(a: i32)", "fn f(a: i32, b: Option<T>)", "src/lib.rs");
        assert_eq!(sev, ImpactSeverity::Breaking);
    }

    #[test]
    fn added_python_keyword_default_param_stays_info() {
        // Regression guard: a Python `=None` default is genuinely back-compatible.
        let sev = classify_signature_change("def f(a)", "def f(a, b=None)", "app.py");
        assert_eq!(sev, ImpactSeverity::Info);
    }

    #[test]
    fn classify_sig_add_required_param_static_is_breaking() {
        let severity = classify_signature_change(
            "fn foo(a: i32) -> bool",
            "fn foo(a: i32, b: String) -> bool",
            "src/caller.rs",
        );
        assert_eq!(severity, ImpactSeverity::Breaking);
    }

    #[test]
    fn classify_sig_add_optional_param_is_info() {
        let severity =
            classify_signature_change("def foo(a)", "def foo(a, b=None)", "src/caller.py");
        assert_eq!(severity, ImpactSeverity::Info);
    }

    #[test]
    fn classify_sig_add_required_param_dynamic_is_breaking() {
        // Adding a REQUIRED (non-defaulted) parameter breaks positional callers
        // even in a dynamic language: `foo(x)` now raises "missing argument".
        // Per the classification table (RFC 1105 / Cargo SemVer `fn-change-arity`),
        // "Add REQUIRED param (any position)" is BREAKING in BOTH classes. The old
        // test asserted WARNING, which under-classified a genuine break.
        let severity = classify_signature_change("def foo(a)", "def foo(a, b)", "src/caller.py");
        assert_eq!(severity, ImpactSeverity::Breaking);
    }

    #[test]
    fn classify_sig_remove_param_static_is_breaking() {
        let severity = classify_signature_change(
            "fn foo(a: i32, b: String) -> bool",
            "fn foo(a: i32) -> bool",
            "src/caller.rs",
        );
        assert_eq!(severity, ImpactSeverity::Breaking);
    }

    #[test]
    fn classify_change_optional_param_addition_is_info() {
        let change = AtomicChange::SignatureChanged {
            canonical_id: "test:src/caller.py#foo:abc".into(),
            name: "foo".into(),
            old_signature: "def foo(a)".into(),
            new_signature: "def foo(a, b=None)".into(),
            file_path: "src/caller.py".into(),
        };
        assert_eq!(classify_change(&change), ImpactSeverity::Info);
    }

    #[test]
    fn classify_change_required_param_addition_static_is_breaking() {
        let change = AtomicChange::SignatureChanged {
            canonical_id: "test:src/lib.rs#foo:abc".into(),
            name: "foo".into(),
            old_signature: "fn foo(a: i32) -> bool".into(),
            new_signature: "fn foo(a: i32, b: String) -> bool".into(),
            file_path: "src/lib.rs".into(),
        };
        assert_eq!(classify_change(&change), ImpactSeverity::Breaking);
    }

    #[test]
    fn classify_sig_same_count_type_change_static_is_breaking() {
        // Same arity, but a parameter's TYPE changed in a statically-typed
        // language. Every caller passing the old type now fails to compile.
        // Per the classification table (Cargo SemVer `fn-generalize-mismatch`
        // = MAJOR, apidiff, Revapi), a param type change is BREAKING in Class S.
        // The old test asserted WARNING, which under-classified the break.
        let severity = classify_signature_change(
            "fn foo(a: i32) -> bool",
            "fn foo(a: String) -> bool",
            "src/caller.rs",
        );
        assert_eq!(severity, ImpactSeverity::Breaking);
    }

    #[test]
    fn classify_sig_same_count_type_change_dynamic_is_warning() {
        // In a dynamic language a param type is not enforced at the call site,
        // so a same-arity "type" (annotation) change is WARNING, not BREAKING.
        let severity =
            classify_signature_change("def foo(a: int)", "def foo(a: str)", "src/caller.py");
        assert_eq!(severity, ImpactSeverity::Warning);
    }

    #[test]
    fn dynamic_param_rename_is_breaking() {
        // In a keyword-argument language, renaming a param breaks callers that
        // pass it by name (`foo(a=1)`). Table row "Rename param -> BREAKING in
        // Class D". Same arity, so this must not fall into the WARNING branch.
        let severity = classify_signature_change("def foo(a)", "def foo(b)", "src/caller.py");
        assert_eq!(severity, ImpactSeverity::Breaking);
    }

    #[test]
    fn mid_list_insert_is_breaking() {
        // A parameter inserted in the MIDDLE of the signature shifts every
        // positional argument, so it breaks all callers — even when the LAST
        // param carries a default. The old classifier inspected only the params
        // AFTER the old arity (which happened to be the defaulted trailing one)
        // and mis-labeled this INFO. Middle insertion is BREAKING (positional
        // shift) in every language, static or dynamic.
        let severity =
            classify_signature_change("def f(a, b=None)", "def f(a, x, b=None)", "src/caller.py");
        assert_eq!(severity, ImpactSeverity::Breaking);
    }

    #[test]
    fn same_arity_type_change_is_breaking_in_static_lang() {
        // Rust: `fn f(x: i32)` -> `fn f(x: String)`. Same arity, incompatible
        // type. Every caller fails to compile => BREAKING (was WARNING).
        let severity = classify_signature_change("fn f(x: i32)", "fn f(x: String)", "src/lib.rs");
        assert_eq!(severity, ImpactSeverity::Breaking);
    }

    #[test]
    fn trailing_optional_add_is_info_in_dynamic() {
        // Class D + a purely trailing, defaulted param is genuinely additive.
        let severity = classify_signature_change("def f(a)", "def f(a, b=None)", "src/caller.py");
        assert_eq!(severity, ImpactSeverity::Info);
    }

    #[test]
    fn trailing_optional_add_is_breaking_in_static() {
        // Class S has no default arguments, so ANY arity increase — even a param
        // that "looks" defaulted — is a breaking arity change (RFC 1105).
        let severity =
            classify_signature_change("fn f(a: i32)", "fn f(a: i32, b: i32)", "src/lib.rs");
        assert_eq!(severity, ImpactSeverity::Breaking);
    }

    #[test]
    fn required_add_is_breaking_in_both_classes() {
        // Dynamic, required (non-defaulted) add.
        assert_eq!(
            classify_signature_change("def f(a)", "def f(a, b)", "src/caller.py"),
            ImpactSeverity::Breaking
        );
        // Static, required add.
        assert_eq!(
            classify_signature_change("fn f(a: i32)", "fn f(a: i32, b: i32)", "src/lib.rs"),
            ImpactSeverity::Breaking
        );
    }

    #[test]
    fn unknown_language_defaults_to_breaking() {
        // Unknown extension => treat as Class S => fail toward BREAKING, even for
        // an add that syntactically carries a default value.
        let severity = classify_signature_change("f(a)", "f(a, b=1)", "src/thing.unknownlang");
        assert_eq!(severity, ImpactSeverity::Breaking);
    }

    #[test]
    fn reorder_params_is_breaking() {
        // Reordering positional params breaks all callers in both classes.
        assert_eq!(
            classify_signature_change(
                "fn f(a: i32, b: bool)",
                "fn f(b: bool, a: i32)",
                "src/lib.rs"
            ),
            ImpactSeverity::Breaking
        );
        assert_eq!(
            classify_signature_change("def f(a, b)", "def f(b, a)", "src/caller.py"),
            ImpactSeverity::Breaking
        );
    }

    #[test]
    fn remove_param_is_breaking_in_dynamic() {
        // Removing a param breaks positional callers passing the old arity, in
        // dynamic languages too (`f(1, 2)` now raises "too many arguments").
        let severity = classify_signature_change("def f(a, b)", "def f(a)", "src/caller.py");
        assert_eq!(severity, ImpactSeverity::Breaking);
    }

    #[test]
    fn test_is_test_file() {
        assert!(is_test_file("src/tests/foo.rs"));
        assert!(is_test_file("src/foo_test.rs"));
        assert!(is_test_file("src/foo.test.ts"));
        assert!(is_test_file("src/foo.spec.js"));
        assert!(!is_test_file("src/foo.rs"));
        assert!(!is_test_file("src/main.ts"));
    }

    // --- Test helpers ---

    fn init_git_repo(path: &Path) {
        use std::process::Command;
        Command::new("git")
            .args(["init"])
            .current_dir(path)
            .output()
            .unwrap();
        Command::new("git")
            .args(["config", "user.email", "test@test.com"])
            .current_dir(path)
            .output()
            .unwrap();
        Command::new("git")
            .args(["config", "user.name", "Test"])
            .current_dir(path)
            .output()
            .unwrap();
    }

    fn git_add_commit(path: &Path, msg: &str) {
        use std::process::Command;
        Command::new("git")
            .args(["add", "-A"])
            .current_dir(path)
            .output()
            .unwrap();
        Command::new("git")
            .args(["commit", "-m", msg])
            .current_dir(path)
            .output()
            .unwrap();
    }
}
