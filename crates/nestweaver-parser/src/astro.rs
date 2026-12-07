use crate::parse::{ParsedFile, RawReference, RawSymbol, ReferenceKind, sha256_hex};
use nestweaver_schema::{SymbolKind, Visibility};
use regex::Regex;
use std::path::Path;
use std::sync::LazyLock;

// ── compiled patterns ──────────────────────────────────────────────────────

/// Matches `import ... from '...'`.
static RE_IMPORT: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"import\s+.*?from\s+['"]([^'"]+)['"]"#).unwrap());

/// Matches `import '...'` (side-effect imports).
static RE_IMPORT_SIDE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"import\s+['"]([^'"]+)['"]"#).unwrap());

/// Matches function/method calls: `name(`.
static RE_CALL: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\b([a-zA-Z_$][a-zA-Z0-9_$]*)\s*\(").unwrap());

/// Common JS/TS keywords and builtins to exclude from call detection.
const CALL_EXCLUDE: &[&str] = &[
    "if",
    "for",
    "while",
    "switch",
    "catch",
    "return",
    "import",
    "export",
    "from",
    "const",
    "let",
    "var",
    "function",
    "class",
    "new",
    "typeof",
    "instanceof",
    "void",
    "delete",
    "throw",
    "async",
    "await",
    "yield",
    "true",
    "false",
    "null",
    "undefined",
    "this",
    "super",
    "console",
    "require",
];

// ── public entry point ─────────────────────────────────────────────────────

/// Parse an Astro component (`.astro`) using regex-based extraction.
///
/// Astro files have a frontmatter section delimited by `---` markers that
/// contains JavaScript/TypeScript. This parser extracts the frontmatter
/// and scans it for:
/// - Exported functions/constants → [`SymbolKind::Function`]
/// - Component name (from filename) → [`SymbolKind::Class`]
/// - `import` statements → [`ReferenceKind::Import`]
/// - Function calls → [`ReferenceKind::Call`]
pub fn parse_astro(path: &Path, source: &str) -> ParsedFile {
    let path_str = path.to_string_lossy().into_owned();
    // nw-441: one spelling of the entry-point question for every symbol
    // this file mints. These parsers used to hardcode
    // `is_entry_point: false` at each construction site instead.
    let entry_point_of = |name: &str, kind: &str, signature: Option<&str>| {
        crate::entry_points::detect_entry_point(name, &path_str, kind, signature, "astro")
    };

    let mut symbols: Vec<RawSymbol> = Vec::new();
    let mut references: Vec<RawReference> = Vec::new();

    // Extract the component name from filename (e.g., "Layout.astro" → "Layout")
    let component_name = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("Component")
        .to_string();

    // The Astro file itself is a component — record it
    let entry_point = entry_point_of(&component_name, "class", None);
    symbols.push(RawSymbol {
        name: component_name.clone(),
        kind: SymbolKind::Class,
        start_line: 1,
        // The component IS the file, so its span is the file. It used to be
        // 1-1, which made every module-scope reference in the file belong to no
        // symbol at all — the resolver then either dropped it or handed it to
        // whatever one-line symbol happened to precede it. A file-spanning
        // component is not a widened guess: it is the true containment, and
        // because `find_enclosing_symbol` returns the INNERMOST containing
        // span, a call inside a function still attributes to that function.
        end_line: source.lines().count().max(1) as u32,
        start_byte: None,
        end_byte: None,
        same_line_ordinal: 0,
        canonical_ordinal: 0,
        signature: format!("<astro:component name=\"{component_name}\">"),
        content_hash: sha256_hex(&component_name),
        is_entry_point: entry_point.is_some(),
        entry_point_kind: entry_point,
        visibility: Visibility::Public,
        type_info: None,
        parent_name: None,
        scope_chain: None,
    });

    // Extract frontmatter block (between --- markers)
    if let Some((frontmatter, frontmatter_start)) = extract_frontmatter(source) {
        let block_lines: Vec<&str> = frontmatter.lines().collect();
        let offset = frontmatter_start;

        for (idx, line) in block_lines.iter().enumerate() {
            let line_no = crate::block_span::file_line(offset, idx);
            // nw-349 span family: a declaration's span must cover its BODY.
            // This scanner used to record `end_line: line_no`, so every
            // function it extracted was ZERO-HEIGHT — `read-symbols` returned
            // the signature alone, and the resolver could not place any call in
            // the body inside its own function. `brace_block_end` returns None
            // for a declaration that opens no block (a genuine one-liner) and
            // for one it cannot match, so an unhandled shape degrades to the
            // old span rather than to a confident wrong one.
            let end_line = crate::block_span::brace_block_end(&block_lines, idx)
                .map_or(line_no, |e| crate::block_span::file_line(offset, e));
            let trimmed = line.trim();

            // Skip empty lines and comments
            if trimmed.is_empty() || trimmed.starts_with("//") || trimmed.starts_with('*') {
                continue;
            }

            // ── symbol detection ───────────────────────────────────────

            // Named exports
            if let Some(cap) = crate::parse::RE_SFC_EXPORT_NAMED.captures(trimmed) {
                // nw-364(3): the keyword decides the kind -- see
                // `parse::export_declaration_kind`.
                let kind = crate::parse::export_declaration_kind(&cap[1]);
                let name = cap[2].to_string();
                let entry_point = entry_point_of(
                    &name,
                    crate::entry_points::symbol_kind_label(kind),
                    Some(trimmed),
                );
                symbols.push(RawSymbol {
                    name,
                    kind,
                    start_line: line_no,
                    end_line,
                    start_byte: None,
                    end_byte: None,
                    same_line_ordinal: 0,
                    canonical_ordinal: 0,
                    signature: trimmed.to_string(),
                    content_hash: sha256_hex(trimmed),
                    is_entry_point: entry_point.is_some(),
                    entry_point_kind: entry_point,
                    visibility: Visibility::Public,
                    type_info: None,
                    parent_name: None,
                    scope_chain: None,
                });
            }

            // Named function declarations (non-exported)
            if !trimmed.starts_with("export")
                && let Some(cap) = crate::parse::RE_SFC_FUNCTION.captures(trimmed)
            {
                let name = cap[1].to_string();
                let entry_point = entry_point_of(&name, "function", Some(trimmed));
                symbols.push(RawSymbol {
                    name,
                    kind: SymbolKind::Function,
                    start_line: line_no,
                    end_line,
                    start_byte: None,
                    end_byte: None,
                    same_line_ordinal: 0,
                    canonical_ordinal: 0,
                    signature: trimmed.to_string(),
                    content_hash: sha256_hex(trimmed),
                    is_entry_point: entry_point.is_some(),
                    entry_point_kind: entry_point,
                    visibility: Visibility::Private,
                    type_info: None,
                    parent_name: None,
                    scope_chain: None,
                });
            }

            // ── reference detection ────────────────────────────────────

            // Import statements
            if let Some(cap) = RE_IMPORT.captures(trimmed) {
                references.push(RawReference {
                    scope: None,
                    name: cap[1].to_string(),
                    kind: ReferenceKind::Import,
                    start_line: line_no,
                    start_byte: None,
                    context: trimmed.to_string(),
                    receiver: None,
                });
            } else if let Some(cap) = RE_IMPORT_SIDE.captures(trimmed) {
                references.push(RawReference {
                    scope: None,
                    name: cap[1].to_string(),
                    kind: ReferenceKind::Import,
                    start_line: line_no,
                    start_byte: None,
                    context: trimmed.to_string(),
                    receiver: None,
                });
            }

            // Function calls (skip imports and keywords)
            if !trimmed.starts_with("import") {
                for cap in RE_CALL.captures_iter(trimmed) {
                    let name = cap[1].to_string();
                    if !CALL_EXCLUDE.contains(&name.as_str()) && name != component_name {
                        references.push(RawReference {
                            scope: None,
                            name,
                            kind: ReferenceKind::Call,
                            start_line: line_no,
                            start_byte: None,
                            context: trimmed.to_string(),
                            receiver: None,
                        });
                    }
                }
            }
        }
    }

    // nw-453: the template calls what it binds; root it (see `markup.rs`).
    let used_by_markup = crate::markup::markup_identifiers(
        markup_after_frontmatter(source),
        crate::markup::Dialect::Braces,
    );
    crate::markup::root_markup_used_symbols(&mut symbols, &used_by_markup);

    ParsedFile {
        path: path_str,
        symbols,
        references,
        type_bindings: Vec::new(),
        // Regex-based parser: no syntax tree, so no error signal (nw-601).
        has_syntax_errors: false,
        partial_parse_reason: None,
    }
}

/// The template: everything after the closing frontmatter fence, or the
/// whole file when there is no frontmatter.
fn markup_after_frontmatter(source: &str) -> &str {
    let mut fences = 0;
    let mut offset = 0;
    for line in source.split_inclusive('\n') {
        offset += line.len();
        if line.trim() == "---" {
            fences += 1;
            if fences == 2 {
                return &source[offset..];
            }
        }
    }
    source
}

/// Extract the frontmatter content (between `---` markers) and its starting
/// line number (0-based index of the first `---`).
fn extract_frontmatter(source: &str) -> Option<(String, u32)> {
    let lines: Vec<&str> = source.lines().collect();
    let mut first_fence = None;

    for (i, line) in lines.iter().enumerate() {
        if line.trim() == "---" {
            if let Some(start_idx) = first_fence {
                // Found the closing fence
                let start = start_idx + 1;
                let content: String = lines[start..i].join("\n");
                return Some((content, start as u32));
            } else {
                first_fence = Some(i);
            }
        }
    }

    None
}
