use crate::parse::{ParsedFile, RawReference, RawSymbol, ReferenceKind, sha256_hex};
use nestweaver_schema::{SymbolKind, Visibility};
use regex::Regex;
use std::path::Path;
use std::sync::LazyLock;

// ── compiled patterns ──────────────────────────────────────────────────────

/// Matches the `<script ...>` opening tag (with optional attributes like `lang="ts"` or `setup`).
static RE_SCRIPT_OPEN: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)<script[^>]*>").unwrap());

/// Matches the `</script>` closing tag.
static RE_SCRIPT_CLOSE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)</script\s*>").unwrap());

/// Matches `export default` declarations (component definition).
static RE_EXPORT_DEFAULT: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"export\s+default\s+").unwrap());

/// Matches `defineComponent(...)` calls.
static RE_DEFINE_COMPONENT: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\bdefineComponent\s*\(").unwrap());

/// Matches `import ... from '...'` or `import '...'`.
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

/// Parse a Vue Single-File Component (`.vue`) using regex-based extraction.
///
/// Extracts the `<script>` block content and scans it for:
/// - Exported functions/constants → [`SymbolKind::Function`]
/// - `defineComponent` / `export default` → [`SymbolKind::Class`] (component)
/// - `import` statements → [`ReferenceKind::Import`]
/// - Function calls → [`ReferenceKind::Call`]
pub fn parse_vue(path: &Path, source: &str) -> ParsedFile {
    let path_str = path.to_string_lossy().into_owned();
    // nw-441: one spelling of the entry-point question for every symbol
    // this file mints. These parsers used to hardcode
    // `is_entry_point: false` at each construction site instead.
    let entry_point_of = |name: &str, kind: &str, signature: Option<&str>| {
        crate::entry_points::detect_entry_point(name, &path_str, kind, signature, "vue")
    };

    let mut symbols: Vec<RawSymbol> = Vec::new();
    let mut references: Vec<RawReference> = Vec::new();

    // Extract the component name from filename (e.g., "MyComponent.vue" → "MyComponent")
    let component_name = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("Component")
        .to_string();

    // Find <script> block(s)
    let script_blocks = extract_script_blocks(source);

    for (script_content, script_start_line) in &script_blocks {
        let offset = *script_start_line;

        let block_lines: Vec<&str> = script_content.lines().collect();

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

            // defineComponent call
            if RE_DEFINE_COMPONENT.is_match(trimmed) {
                let entry_point = entry_point_of(&component_name, "class", Some(trimmed));
                symbols.push(RawSymbol {
                    name: component_name.clone(),
                    kind: SymbolKind::Class,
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

            // export default (without defineComponent on same line)
            if RE_EXPORT_DEFAULT.is_match(trimmed) && !RE_DEFINE_COMPONENT.is_match(trimmed) {
                let entry_point = entry_point_of(&component_name, "class", Some(trimmed));
                symbols.push(RawSymbol {
                    name: component_name.clone(),
                    kind: SymbolKind::Class,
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
                    if !CALL_EXCLUDE.contains(&name.as_str())
                        && name != "defineComponent"
                        && name != component_name
                    {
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

    // nw-441 follow-up. The two sites above mint the component only when the
    // script contains `defineComponent(` or `export default`. Vue 3's
    // `<script setup>` -- the syntax the Vue docs recommend for new SFCs --
    // has NEITHER: its default export is synthesised by the compiler, never
    // written by hand. Such a file therefore produced no component symbol at
    // all, so the entry-point model could not reach it and, now that Vue is
    // enrolled in `language_has_entry_point_model`, a corpus containing one
    // flipped from `coverage: complete` to `degraded`.
    //
    // `svelte.rs` and `astro.rs` never had this problem because they push the
    // component unconditionally. This is that same unconditional mint, applied
    // only when the scan found no component, so a classic SFC keeps exactly
    // one component symbol with its original span and signature.
    if !symbols
        .iter()
        .any(|s| s.kind == SymbolKind::Class && s.name == component_name)
    {
        let entry_point = entry_point_of(&component_name, "class", None);
        symbols.push(RawSymbol {
            name: component_name.clone(),
            kind: SymbolKind::Class,
            start_line: 1,
            // The component IS the file, matching svelte.rs/astro.rs: a
            // file-spanning span is the true containment, and because
            // `find_enclosing_symbol` returns the INNERMOST match, a call
            // inside a function still attributes to that function.
            end_line: source.lines().count().max(1) as u32,
            start_byte: None,
            end_byte: None,
            same_line_ordinal: 0,
            canonical_ordinal: 0,
            signature: format!("<script setup> {component_name}"),
            content_hash: sha256_hex(&component_name),
            is_entry_point: entry_point.is_some(),
            entry_point_kind: entry_point,
            visibility: Visibility::Public,
            type_info: None,
            parent_name: None,
            scope_chain: None,
        });
    }

    // nw-453: the template calls what it binds; root it (see `markup.rs`).
    let used_by_markup = crate::markup::markup_identifiers(source, crate::markup::Dialect::Vue);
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

/// Extract script block content and the starting line number (0-based) of each block.
fn extract_script_blocks(source: &str) -> Vec<(String, u32)> {
    let mut blocks = Vec::new();
    let lines: Vec<&str> = source.lines().collect();
    let mut i = 0;

    while i < lines.len() {
        if RE_SCRIPT_OPEN.is_match(lines[i]) {
            let start = i;
            i += 1;
            let mut content = String::new();
            while i < lines.len() && !RE_SCRIPT_CLOSE.is_match(lines[i]) {
                content.push_str(lines[i]);
                content.push('\n');
                i += 1;
            }
            blocks.push((content, start as u32 + 1)); // +1 because line after <script> is content start
            // Skip the </script> line
            i += 1;
        } else {
            i += 1;
        }
    }

    blocks
}
