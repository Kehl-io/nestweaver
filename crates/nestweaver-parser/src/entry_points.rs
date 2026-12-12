use nestweaver_schema::{EntryPointKind, Language};

/// Determine whether a file path looks like a test file, based purely on
/// filename and directory heuristics (no parsing, no symbol context).
///
/// This is the shared heuristic used by both entry-point detection and
/// regression test selection (affected-tests). It recognizes the common
/// per-language conventions:
///
///   - Go:       `*_test.go`
///   - JS/TS:    `*.test.{ts,tsx,js,jsx,mjs,cjs}`, `*.spec.*`, `/__tests__/`
///   - Python:   `test_*.py`, `*_test.py`
///   - Java/C#:  `*Test.{java,cs}`, `*Tests.{java,cs}`
///   - Kotlin:   `*Test.kt`
///   - Scala/Groovy: `*Test.{scala,groovy}`, `*Spec.{scala,groovy}`
///   - Rust:     `*.test.rs` (and any file under a `tests/` dir)
///   - Elixir:   `*_test.exs`
///   - Dart:     `*_test.dart`
///   - Swift:    `*Tests.swift`
///   - PHP/Ruby: `*Test.php`, `*_test.rb`, `*_spec.rb`
///   - Generic:  any path segment that is `tests` or `__tests__`
///
/// The match is intentionally broad: a false positive here only means a
/// non-test file is *considered* as possibly holding tests, which the
/// downstream pipeline filters further by symbol presence.
pub fn is_test_file(path: &str) -> bool {
    // Normalize Windows separators so directory checks are portable.
    let normalized = path.replace('\\', "/");
    let file_name = normalized.rsplit('/').next().unwrap_or(&normalized);

    // ── Directory-based conventions ──
    // Any path component equal to `tests` or `__tests__` (Jest/Rust/etc.).
    if normalized
        .split('/')
        .any(|seg| seg == "tests" || seg == "__tests__")
    {
        return true;
    }

    // ── Filename-based conventions ──

    // JS/TS: `.test.` or `.spec.` infix (foo.test.ts, foo.spec.tsx, ...).
    if file_name.contains(".test.") || file_name.contains(".spec.") {
        return true;
    }

    // Rust: foo.test.rs is covered above; explicit suffix too.
    if file_name.ends_with(".test.rs") {
        return true;
    }

    // Go: `*_test.go`.
    if file_name.ends_with("_test.go") {
        return true;
    }

    // Elixir: `*_test.exs`.
    if file_name.ends_with("_test.exs") {
        return true;
    }

    // Dart: `*_test.dart`.
    if file_name.ends_with("_test.dart") {
        return true;
    }

    // Python: `test_*.py` or `*_test.py`.
    if file_name.ends_with(".py")
        && (file_name.starts_with("test_") || ends_with_test_stem(file_name, ".py"))
    {
        return true;
    }

    // Ruby: `*_test.rb` or `*_spec.rb`.
    if file_name.ends_with("_test.rb") || file_name.ends_with("_spec.rb") {
        return true;
    }

    // Java / C#: `*Test.{java,cs}` or `*Tests.{java,cs}`.
    for ext in [".java", ".cs"] {
        if let Some(stem) = file_name.strip_suffix(ext)
            && (stem.ends_with("Test") || stem.ends_with("Tests"))
        {
            return true;
        }
    }

    // Kotlin: `*Test.kt`.
    if file_name.ends_with("Test.kt") {
        return true;
    }

    // Swift: `*Tests.swift`.
    if file_name.ends_with("Tests.swift") {
        return true;
    }

    // PHP: `*Test.php`.
    if file_name.ends_with("Test.php") {
        return true;
    }

    // Scala / Groovy: `*Test.{scala,groovy}` or `*Spec.{scala,groovy}`.
    for ext in [".scala", ".groovy"] {
        if let Some(stem) = file_name.strip_suffix(ext)
            && (stem.ends_with("Test") || stem.ends_with("Spec"))
        {
            return true;
        }
    }

    false
}

/// Helper: does `file_name` end with `_test<ext>` (e.g. `foo_test.py`)?
fn ends_with_test_stem(file_name: &str, ext: &str) -> bool {
    file_name
        .strip_suffix(ext)
        .is_some_and(|stem| stem.ends_with("_test"))
}

/// The lowercase label `detect_entry_point` expects for a `SymbolKind`.
///
/// nw-441: this used to live as an inline `match` inside `parse.rs`'s
/// tree-sitter loop, which is why the three bespoke component parsers had no
/// cheap way to call `detect_entry_point` and hardcoded `false` instead.
/// One spelling, shared by every caller.
pub fn symbol_kind_label(kind: nestweaver_schema::SymbolKind) -> &'static str {
    use nestweaver_schema::SymbolKind;
    match kind {
        SymbolKind::Function => "function",
        SymbolKind::Class => "class",
        SymbolKind::Method => "method",
        SymbolKind::Interface => "interface",
        SymbolKind::Trait => "trait",
        SymbolKind::Enum => "enum",
        SymbolKind::Module => "module",
        SymbolKind::Extension => "extension",
        SymbolKind::Constant => "constant",
        SymbolKind::Property => "property",
        SymbolKind::TypeAlias => "type_alias",
        SymbolKind::Variable => "variable",
    }
}

/// Whether `language` has an entry-point detection model AT ALL.
///
/// "Zero entry points found" conflates two different facts, and a caller
/// (`dead_code.rs`'s `languages_without_entry_points`, nw-435) that cannot
/// tell them apart cannot report honestly:
///
/// - The language HAS a model and it found nothing -- a real coverage gap.
///   Bash and Python are this case: `detect_bash`/`detect_python` exist and
///   run, and a corpus that defines functions but trips neither rule has a
///   genuinely empty entry-point surface worth flagging.
/// - The language has NO model at all -- not a gap, a known limitation.
///   `detect_entry_point` below returns `"sql" | "hcl" => None`
///   unconditionally (SQL/HCL are declarative; there is no "entry" to
///   detect), and SystemVerilog has no arm and falls through the wildcard.
///   Folding this case into "coverage gap" would degrade
///   `coverage_is_complete` PERMANENTLY for any corpus containing one
///   `.sql`, `.tf` or `.sv` file, with no user action able to clear it --
///   the same failure shape as a check that never fires: a gate that always
///   fires carries the same amount of information as one that never does.
///
/// nw-441 MOVED Vue/Svelte/Astro OUT of that second group. They used to sit
/// there for a reason that was never a decision: their bespoke parsers built
/// every symbol with `is_entry_point: false` hardcoded and never called
/// `detect_entry_point` at all, so a component could not root a reachability
/// walk and component-only code was unreachable by construction. They now
/// have `detect_component_framework`, so a zero from one of them is once
/// again a REAL gap and must stay reportable.
///
/// This match has NO wildcard arm ON PURPOSE. A hand-maintained "languages
/// without a model" list rots the moment someone adds a 33rd language or
/// implements a `detect_*` for one of the six below -- exactly the failure
/// shape the CLI/MCP twin sweep and the `.claude` prune disclosure both hit
/// today. Adding a `Language` variant without extending this match is a
/// compile error instead.
pub fn language_has_entry_point_model(language: Language) -> bool {
    match language {
        Language::JavaScript
        | Language::TypeScript
        | Language::Java
        | Language::Go
        | Language::Python
        | Language::Cpp
        | Language::Rust
        | Language::Kotlin
        | Language::CSharp
        | Language::Php
        | Language::Ruby
        | Language::Swift
        | Language::C
        | Language::Dart
        | Language::Cobol
        | Language::Lua
        | Language::Bash
        | Language::Scala
        | Language::Elixir
        | Language::Zig
        | Language::ObjectiveC
        | Language::Groovy
        | Language::PowerShell
        | Language::Julia
        | Language::Fortran
        | Language::Pascal
        | Language::Vue
        | Language::Svelte
        | Language::Astro => true,
        // No entry-point model. SQL/HCL: declarative, unconditional `None`
        // below. SystemVerilog: no arm below, falls through `_ => None`.
        Language::Sql | Language::Hcl | Language::SystemVerilog => false,
    }
}

/// Detect whether a symbol is an entry point based on its name, file path,
/// kind (function/method/class), signature, and language.
///
/// Returns `Some(EntryPointKind)` if the symbol matches known entry point
/// patterns, `None` otherwise.
pub fn detect_entry_point(
    name: &str,
    file_path: &str,
    kind: &str,
    signature: Option<&str>,
    language: &str,
) -> Option<EntryPointKind> {
    match language {
        "javascript" | "typescript" => detect_js_ts(name, file_path, kind, signature),
        // nw-441. A component framework's script block IS JavaScript/
        // TypeScript, so the JS/TS rules apply to everything in it; what the
        // JS rules cannot know is that the FILE is itself an instantiable
        // component. `detect_component_framework` adds only that.
        "vue" => detect_component_framework(name, file_path, kind, signature, VUE_ROUTE_EXPORTS),
        "svelte" => {
            detect_component_framework(name, file_path, kind, signature, SVELTE_ROUTE_EXPORTS)
        }
        "astro" => {
            detect_component_framework(name, file_path, kind, signature, ASTRO_ROUTE_EXPORTS)
        }
        "python" => detect_python(name, file_path, kind, signature),
        "java" => detect_java(name, file_path, kind, signature),
        "go" => detect_go(name, file_path, kind, signature),
        "c" => detect_c(name, file_path, kind, signature),
        "csharp" => detect_csharp(name, file_path, kind, signature),
        "kotlin" => detect_kotlin(name, file_path, kind, signature),
        "php" => detect_php(name, file_path, kind, signature),
        "ruby" => detect_ruby(name, file_path, kind, signature),
        "dart" => detect_dart(name, file_path, kind, signature),
        "swift" => detect_swift(name, file_path, kind, signature),
        "cobol" => detect_cobol(name, file_path, kind, signature),
        "rust" => detect_rust(name, file_path, kind, signature),
        "cpp" => detect_cpp(name, file_path, kind, signature),
        "lua" => detect_lua(name, file_path, kind, signature),
        "bash" => detect_bash(name, file_path, kind, signature),
        "scala" => detect_scala(name, file_path, kind, signature),
        "elixir" => detect_elixir(name, file_path, kind, signature),
        "zig" => detect_zig(name, file_path, kind, signature),
        "objc" => detect_objc(name, file_path, kind, signature),
        "groovy" => detect_groovy(name, file_path, kind, signature),
        "powershell" => detect_powershell(name, file_path, kind, signature),
        "julia" => detect_julia(name, file_path, kind, signature),
        "sql" => None,
        "hcl" => None,
        "fortran" => detect_fortran(name, file_path, kind, signature),
        "pascal" => detect_pascal(name, file_path, kind, signature),
        _ => None,
    }
}

/// Entry points for the three component frameworks with bespoke parsers
/// (`vue.rs`, `svelte.rs`, `astro.rs`).
///
/// nw-441. These parsers hardcoded `is_entry_point: false` on every symbol
/// and bypassed `detect_entry_point` entirely, so `dead-code` could never
/// root its reachability walk in a component and component-only code was
/// unreachable BY CONSTRUCTION -- the same shape nw-435 found for bash and
/// python, and the same shape nw-351 closed for C++ by widening the seed set.
///
/// The rule is deliberately narrow: the COMPONENT ITSELF is the entry point,
/// identified by a class-kind symbol whose name is the file stem, which is
/// exactly how all three parsers mint it. A Vue/Svelte/Astro component's
/// default export is instantiable in precisely the sense `detect_js_ts`
/// already treats a React component as an entry point.
///
/// Everything else in the file falls through to `detect_js_ts`, because a
/// `<script>` block or an Astro frontmatter fence genuinely IS JS/TS -- so
/// `getStaticPaths`, a `/hooks/` hook and a `/components/` component all
/// keep the meaning those rules already give them, rather than getting a
/// second, divergent spelling here.
///
/// With ONE exception, nw-453 (decision D-2, option 2): the blanket page
/// rule. `detect_js_ts` promotes every exported function/const/class under
/// `/routes/`, `/pages/` or `/app/`, and SvelteKit and Astro put almost ALL
/// route logic there, so plain helpers (`computeTotal`, `summarize`) rooted
/// the reachability walk -- 11 of 14 symbols on the item's fixture -- and
/// `dead-code` went silent on them. That is a false negative, the direction
/// this codebase treats as the more dangerous one. In a component file the
/// page rule is therefore narrowed to `route_exports`, the names the
/// framework itself calls. Plain `.ts`/`.tsx` keeps the blanket rule: D-2
/// rejected narrowing it for every language (option 3).
///
/// `EntryPointKind::EventListener` is the existing overload for UI
/// components (see the React hook/component notes in `detect_js_ts`); this
/// adds no new variant on purpose.
fn detect_component_framework(
    name: &str,
    file_path: &str,
    kind: &str,
    signature: Option<&str>,
    route_exports: &'static [&'static str],
) -> Option<EntryPointKind> {
    if kind == "class" && name == component_file_stem(file_path) {
        return Some(EntryPointKind::EventListener);
    }
    detect_js_ts_with(
        name,
        file_path,
        kind,
        signature,
        PageExports::Only(route_exports),
    )
}

/// nw-453. SvelteKit route-module exports that can sit in a `.svelte` file's
/// module script (`<script context="module">` / `<script module>`): the page
/// options, `load`/`actions`, `snapshot` (the `+page.svelte` export), Sapper's
/// legacy `preload`, and the `+server` verbs plus `fallback`. Most of these
/// normally live in `+page.ts`/`+server.ts`, which are plain TypeScript and
/// never reach this list; carrying them is harmless and keeps a legacy
/// module-script page rooted.
const SVELTE_ROUTE_EXPORTS: &[&str] = &[
    "load",
    "actions",
    "prerender",
    "ssr",
    "csr",
    "trailingSlash",
    "entries",
    "config",
    "snapshot",
    "preload",
    "fallback",
    "GET",
    "POST",
    "PUT",
    "PATCH",
    "DELETE",
    "OPTIONS",
    "HEAD",
];

/// nw-453. Astro page-frontmatter exports: `getStaticPaths`, `prerender`,
/// `partial`, and the endpoint verbs including Astro's catch-all `ALL`.
const ASTRO_ROUTE_EXPORTS: &[&str] = &[
    "getStaticPaths",
    "prerender",
    "partial",
    "ALL",
    "GET",
    "POST",
    "PUT",
    "PATCH",
    "DELETE",
    "OPTIONS",
    "HEAD",
];

/// nw-453. Nuxt has no named route exports in a `.vue` page: page metadata
/// is the `definePageMeta(...)` compiler macro (a call, not an export) and
/// Nuxt 2's `asyncData`/`head`/`middleware` are options on the default
/// export, which is the component itself. So under `pages/` only the
/// component is an entry point.
const VUE_ROUTE_EXPORTS: &[&str] = &[];

/// How `detect_js_ts` treats an export under a `/routes/`, `/pages/` or
/// `/app/` directory.
#[derive(Clone, Copy)]
enum PageExports {
    /// Plain JS/TS: every exported function/const/class not starting with
    /// `_`/`validate`/`parse`/`format` (React/Next/Remix/TanStack).
    AnyExport,
    /// Component frameworks (nw-453): only these names.
    Only(&'static [&'static str]),
}

/// The file stem of `file_path` -- `src/lib/Counter.svelte` -> `Counter`.
///
/// This mirrors the `path.file_stem()` the three parsers use to name the
/// component symbol, so the two agree by construction.
fn component_file_stem(file_path: &str) -> &str {
    let file_name = file_path.rsplit(['/', '\\']).next().unwrap_or(file_path);
    match file_name.rfind('.') {
        Some(0) | None => file_name,
        Some(dot) => &file_name[..dot],
    }
}

fn detect_js_ts(
    name: &str,
    file_path: &str,
    kind: &str,
    signature: Option<&str>,
) -> Option<EntryPointKind> {
    detect_js_ts_with(name, file_path, kind, signature, PageExports::AnyExport)
}

fn detect_js_ts_with(
    name: &str,
    file_path: &str,
    kind: &str,
    signature: Option<&str>,
    page_exports: PageExports,
) -> Option<EntryPointKind> {
    let file_name = file_path.rsplit('/').next().unwrap_or(file_path);

    // Lambda handler: file named lambda.{js,ts} or handler.{js,ts} AND named handler
    if (file_name == "lambda.js"
        || file_name == "lambda.ts"
        || file_name == "handler.js"
        || file_name == "handler.ts")
        && name == "handler"
    {
        return Some(EntryPointKind::LambdaHandler);
    }

    // Test framework functions (exact names only to avoid "iterator", "description", etc.)
    if name == "it" || name == "describe" || name == "test" || name.starts_with("test_") {
        return Some(EntryPointKind::TestEntry);
    }

    // ── Test files ──
    //
    // Any exported symbol in a test file is a test entry point. Covers:
    //   - __tests__/ directories (Jest convention)
    //   - *.test.{ts,js,tsx,jsx} and *.spec.{ts,js,tsx,jsx} files
    if matches!(kind, "function" | "class" | "constant")
        && (file_path.contains("/__tests__/")
            || file_name.contains(".test.")
            || file_name.contains(".spec."))
        && !name.starts_with('_')
    {
        return Some(EntryPointKind::TestEntry);
    }

    // ── Config files ──
    //
    // Config files are entry points for build tools, linters, etc.
    // Covers: *.config.{ts,js,mjs,cjs}, vite.config.ts, next.config.js, etc.
    if matches!(kind, "function" | "class" | "constant") && file_name.contains(".config.") {
        return Some(EntryPointKind::Main);
    }

    // ── Middleware files ──
    //
    // Files named middleware.{ts,js,mjs,cjs} at any depth are framework
    // middleware entry points (Next.js, Express, etc.).
    if matches!(kind, "function" | "class" | "constant")
        && (file_name == "middleware.ts"
            || file_name == "middleware.js"
            || file_name == "middleware.mjs"
            || file_name == "middleware.cjs")
        && !name.starts_with('_')
    {
        return Some(EntryPointKind::HttpHandler);
    }

    // ── Custom hooks ──
    //
    // Functions in /hooks/ directories whose name starts with `use` are React
    // custom hooks and serve as public API for state/side-effect logic.
    //
    // NOTE: EventListener is overloaded here to represent React hooks and
    // components until a dedicated variant (e.g., ReactHook, UiComponent)
    // is added to EntryPointKind.
    if matches!(kind, "function")
        && file_path.contains("/hooks/")
        && name.starts_with("use")
        && name.len() > 3
        && name[3..].starts_with(|c: char| c.is_uppercase())
        && !name.starts_with('_')
    {
        return Some(EntryPointKind::EventListener);
    }

    // ── State management stores ──
    //
    // Exported symbols in /stores/ or /state/ directories are entry points
    // for state management libraries (Zustand, Redux, Pinia, MobX, etc.).
    if matches!(kind, "function" | "constant")
        && (file_path.contains("/stores/") || file_path.contains("/state/"))
        && !name.starts_with('_')
    {
        return Some(EntryPointKind::Main);
    }

    // ── React Context / Provider directories ──
    //
    // Exported functions and classes in /contexts/ or /providers/ directories
    // are React Context providers/consumers and serve as dependency injection
    // entry points.
    //
    // NOTE: EventListener is overloaded here for React contexts/providers
    // (see hooks note above).
    if matches!(kind, "function" | "class" | "constant")
        && (file_path.contains("/contexts/") || file_path.contains("/providers/"))
        && !name.starts_with('_')
    {
        return Some(EntryPointKind::EventListener);
    }

    // ── React / Next.js / TanStack Router / Remix page & layout entry points ──
    //
    // Files under /pages/, /app/, or /routes/ are framework entry points.
    // Exported functions, classes, and constants (e.g. `export const Route = ...`)
    // from these directories are treated as entry points.
    let is_page_path = file_path.contains("/pages/")
        || file_path.contains("/app/")
        || file_path.contains("/routes/");

    let is_page_export = match page_exports {
        PageExports::AnyExport => {
            !name.starts_with('_')
                && !name.starts_with("validate")
                && !name.starts_with("parse")
                && !name.starts_with("format")
        }
        PageExports::Only(names) => names.contains(&name),
    };
    if is_page_path && matches!(kind, "function" | "class" | "constant") && is_page_export {
        return Some(EntryPointKind::HttpHandler);
    }

    // HTTP handlers in explicit handler/controller directories
    if matches!(kind, "function" | "class" | "constant")
        && (file_path.contains("/handlers/") || file_path.contains("/controllers/"))
        && !name.starts_with('_')
        && !name.starts_with("validate")
        && !name.starts_with("parse")
        && !name.starts_with("format")
    {
        return Some(EntryPointKind::HttpHandler);
    }

    // ── API route / tRPC / server handler entry points ──
    //
    // Exported routers (tRPC, Express), API handlers, and middleware are
    // framework entry points regardless of directory structure.
    if let Some(sig) = signature {
        // tRPC router definitions: `const fooRouter = router({`
        if name.ends_with("Router") && sig.contains("router(") {
            return Some(EntryPointKind::HttpHandler);
        }
        // Express / Koa / Hono route registration
        if sig.contains("app.get(")
            || sig.contains("app.post(")
            || sig.contains("app.put(")
            || sig.contains("app.delete(")
            || sig.contains("app.patch(")
            || sig.contains("app.use(")
            || sig.contains("router.get(")
            || sig.contains("router.post(")
            || sig.contains("router.put(")
            || sig.contains("router.delete(")
        {
            return Some(EntryPointKind::HttpHandler);
        }
        // Next.js API route handlers
        // nw-453: a component file's route exports are exactly its
        // framework allowlist, which already names the verbs it supports.
        if (name == "GET" || name == "POST" || name == "PUT" || name == "DELETE" || name == "PATCH")
            && is_page_path
            && matches!(page_exports, PageExports::AnyExport)
        {
            return Some(EntryPointKind::HttpHandler);
        }
        // Next.js special exports: getServerSideProps, getStaticProps, loader, action
        if name == "getServerSideProps"
            || name == "getStaticProps"
            || name == "getStaticPaths"
            || name == "loader"
            || name == "action"
        {
            return Some(EntryPointKind::HttpHandler);
        }
    }

    // ── React component entry points ──
    //
    // Uppercase-starting functions/classes in component directories are React
    // components and serve as UI entry points. This catches default and named
    // component exports.
    //
    // NOTE: EventListener is overloaded here for React components (see hooks
    // note above).
    if matches!(kind, "function" | "class")
        && name.starts_with(|c: char| c.is_uppercase())
        && file_path.contains("/components/")
    {
        return Some(EntryPointKind::EventListener);
    }

    // ── Barrel / index files ──
    //
    // Files named index.{ts,js,tsx,jsx,mjs,cjs,mts,cts} serve as barrel re-export files or
    // package entry points. Exported symbols from these files are entry points
    // because they form the public API surface of their directory.
    let is_index_file = file_name == "index.ts"
        || file_name == "index.js"
        || file_name == "index.tsx"
        || file_name == "index.jsx"
        || file_name == "index.mjs"
        || file_name == "index.cjs"
        || file_name == "index.mts"
        || file_name == "index.cts";
    if is_index_file && matches!(kind, "function" | "class" | "constant") && !name.starts_with('_')
    {
        return Some(EntryPointKind::Main);
    }

    // ── Main / entry files ──
    //
    // Common entry file names (main.ts, app.ts, etc.), in any directory: the
    // parser sees no repository root to anchor them to.
    // nw-113: and their module-format twins (`.mjs`, `.cjs`, `.mts`, `.cts`).
    let is_entry_file = file_name.split_once('.').is_some_and(|(stem, ext)| {
        // nw-809: `main`/`app` match case-insensitively, so Expo and React
        // Native's `App.tsx` roots like `app.tsx` (so does a capitalized
        // `Main.tsx` component anywhere; erring toward live). `server` stays exact.
        if stem.eq_ignore_ascii_case("main") || stem.eq_ignore_ascii_case("app") {
            matches!(
                ext,
                "ts" | "js" | "tsx" | "jsx" | "mjs" | "cjs" | "mts" | "cts"
            )
        } else if stem == "server" {
            matches!(ext, "ts" | "js" | "mjs" | "cjs" | "mts" | "cts")
        } else {
            false
        }
    });
    if is_entry_file && matches!(kind, "function" | "class" | "constant") && !name.starts_with('_')
    {
        return Some(EntryPointKind::Main);
    }

    // HTTP handler by name
    if name == "handler" || name == "middleware" {
        return Some(EntryPointKind::HttpHandler);
    }

    // Main entry points
    if name == "main" || name == "init" || name == "bootstrap" || name == "start" || name == "setup"
    {
        return Some(EntryPointKind::Main);
    }

    None
}

fn detect_python(
    name: &str,
    file_path: &str,
    _kind: &str,
    _signature: Option<&str>,
) -> Option<EntryPointKind> {
    // CLI command in Django management commands
    if file_path.contains("/management/commands/") {
        return Some(EntryPointKind::CliCommand);
    }

    // Lambda handler
    if name == "handler" || name == "lambda_handler" {
        return Some(EntryPointKind::LambdaHandler);
    }

    // Test entries
    if name.starts_with("test_") {
        return Some(EntryPointKind::TestEntry);
    }

    // HTTP handler by file name
    let file_name = file_path.rsplit('/').next().unwrap_or(file_path);
    if file_name == "views.py"
        || file_name == "routes.py"
        || file_name == "endpoints.py"
        || file_name == "handlers.py"
    {
        return Some(EntryPointKind::HttpHandler);
    }

    // Main entry point
    if name == "main" {
        return Some(EntryPointKind::Main);
    }

    None
}

fn detect_java(
    name: &str,
    file_path: &str,
    _kind: &str,
    signature: Option<&str>,
) -> Option<EntryPointKind> {
    // Main method
    if let Some(sig) = signature
        && sig.contains("public static void main(String")
    {
        return Some(EntryPointKind::Main);
    }

    // HTTP handler methods
    if name == "doGet" || name == "doPost" || name == "doPut" || name == "doDelete" {
        return Some(EntryPointKind::HttpHandler);
    }

    // HTTP handler by file name pattern
    if file_path.ends_with("Controller.java") || file_path.ends_with("Handler.java") {
        return Some(EntryPointKind::HttpHandler);
    }

    // Test methods
    let file_name = file_path.rsplit('/').next().unwrap_or(file_path);
    if name.starts_with("test")
        && (file_name.ends_with("Test.java") || file_name.ends_with("Tests.java"))
    {
        return Some(EntryPointKind::TestEntry);
    }

    None
}

fn detect_go(
    name: &str,
    file_path: &str,
    _kind: &str,
    signature: Option<&str>,
) -> Option<EntryPointKind> {
    // Test/Benchmark functions
    if name.starts_with("Test") || name.starts_with("Benchmark") {
        return Some(EntryPointKind::TestEntry);
    }

    // HTTP handler by signature
    if let Some(sig) = signature
        && (sig.contains("http.ResponseWriter") || sig.contains("*http.Request"))
    {
        return Some(EntryPointKind::HttpHandler);
    }

    // HTTP handler by name
    if name == "Handler" || name == "Handle" || name.ends_with("Handler") {
        return Some(EntryPointKind::HttpHandler);
    }

    // Main function.
    //
    // Go's rule is `func main()` in `package main`, and the file may be named
    // anything — `cmd/` and `main.go` are conventions, not the language. A
    // `simple.go` holding `package main; func main()` is a program entry that
    // this gate refused, and `infer_confidence` then scored the unreachable
    // result HIGH on the Go lowercase-name convention: the most confident row
    // in the list was the one symbol in the file that certainly is not dead.
    //
    // The package clause is not in scope here (this sees only name/path/kind/
    // signature), so the test is widened to the name. A `func main` in a
    // non-main package is legal but is a name Go style reserves; treating it
    // as a root over-reports reachability slightly, which is the safe
    // direction for a dead-code claim.
    if name == "main" && file_path.ends_with(".go") {
        return Some(EntryPointKind::Main);
    }

    // Init function
    if name == "init" {
        return Some(EntryPointKind::Main);
    }

    None
}

fn detect_c(
    name: &str,
    _file_path: &str,
    _kind: &str,
    signature: Option<&str>,
) -> Option<EntryPointKind> {
    if let Some(sig) = signature
        && (sig.contains("int main(") || sig.contains("void main("))
    {
        return Some(EntryPointKind::Main);
    }
    if name == "main" {
        return Some(EntryPointKind::Main);
    }
    if name == "setup" {
        return Some(EntryPointKind::Main);
    }
    if name.starts_with("test_") {
        return Some(EntryPointKind::TestEntry);
    }
    None
}

fn detect_csharp(
    name: &str,
    file_path: &str,
    _kind: &str,
    signature: Option<&str>,
) -> Option<EntryPointKind> {
    if let Some(sig) = signature
        && (sig.contains("static void Main(") || sig.contains("static async Task Main("))
    {
        return Some(EntryPointKind::Main);
    }
    if file_path.ends_with("Controller.cs") {
        return Some(EntryPointKind::HttpHandler);
    }
    let file_name = file_path.rsplit('/').next().unwrap_or(file_path);
    if (name.starts_with("Test") || name.starts_with("test"))
        && (file_name.ends_with("Test.cs") || file_name.ends_with("Tests.cs"))
    {
        return Some(EntryPointKind::TestEntry);
    }
    None
}

fn detect_kotlin(
    name: &str,
    file_path: &str,
    _kind: &str,
    signature: Option<&str>,
) -> Option<EntryPointKind> {
    if name == "main" {
        return Some(EntryPointKind::Main);
    }
    let file_name = file_path.rsplit('/').next().unwrap_or(file_path);
    if name.starts_with("test") && file_name.ends_with("Test.kt") {
        return Some(EntryPointKind::TestEntry);
    }
    if let Some(sig) = signature
        && (sig.contains("@Controller") || sig.contains("@RestController"))
    {
        return Some(EntryPointKind::HttpHandler);
    }
    None
}

fn detect_php(
    name: &str,
    file_path: &str,
    _kind: &str,
    _signature: Option<&str>,
) -> Option<EntryPointKind> {
    let file_name = file_path.rsplit('/').next().unwrap_or(file_path);
    if file_name.ends_with("Controller.php") {
        return Some(EntryPointKind::HttpHandler);
    }
    if file_path.contains("/routes/") {
        return Some(EntryPointKind::HttpHandler);
    }
    if name.starts_with("test") && file_name.ends_with("Test.php") {
        return Some(EntryPointKind::TestEntry);
    }
    if name == "handle" {
        return Some(EntryPointKind::CliCommand);
    }
    None
}

fn detect_ruby(
    name: &str,
    file_path: &str,
    _kind: &str,
    _signature: Option<&str>,
) -> Option<EntryPointKind> {
    let file_name = file_path.rsplit('/').next().unwrap_or(file_path);
    if file_name.ends_with("_controller.rb") {
        return Some(EntryPointKind::HttpHandler);
    }
    if name == "describe" || name == "it" || name == "context" {
        return Some(EntryPointKind::TestEntry);
    }
    if name.starts_with("test_") {
        return Some(EntryPointKind::TestEntry);
    }
    if file_name.ends_with(".rake") {
        return Some(EntryPointKind::CliCommand);
    }
    if name == "perform" || name == "call" {
        return Some(EntryPointKind::EventListener);
    }
    None
}

fn detect_dart(
    name: &str,
    file_path: &str,
    _kind: &str,
    _signature: Option<&str>,
) -> Option<EntryPointKind> {
    if name == "main" {
        return Some(EntryPointKind::Main);
    }
    if name == "test" || name == "testWidgets" || name == "group" {
        return Some(EntryPointKind::TestEntry);
    }
    let file_name = file_path.rsplit('/').next().unwrap_or(file_path);
    if file_name.ends_with("_test.dart") {
        return Some(EntryPointKind::TestEntry);
    }
    None
}

fn detect_swift(
    name: &str,
    file_path: &str,
    _kind: &str,
    signature: Option<&str>,
) -> Option<EntryPointKind> {
    if name == "main" {
        return Some(EntryPointKind::Main);
    }
    if let Some(sig) = signature
        && (sig.contains("@main") || sig.contains("didFinishLaunchingWithOptions"))
    {
        return Some(EntryPointKind::Main);
    }
    let file_name = file_path.rsplit('/').next().unwrap_or(file_path);
    if name.starts_with("test") && file_name.ends_with("Tests.swift") {
        return Some(EntryPointKind::TestEntry);
    }
    None
}

fn detect_cobol(
    _name: &str,
    _file_path: &str,
    _kind: &str,
    _signature: Option<&str>,
) -> Option<EntryPointKind> {
    None // COBOL entry points handled in the cobol parser directly
}

fn detect_rust(
    name: &str,
    _file_path: &str,
    _kind: &str,
    signature: Option<&str>,
) -> Option<EntryPointKind> {
    if name == "main" {
        return Some(EntryPointKind::Main);
    }
    if let Some(sig) = signature {
        // Test attributes (the signature has any leading `#[...]` attributes
        // prepended by the parser). `#[test]` / `#[tokio::test]` /
        // `#[tokio::test(...)]` / `#[actix_web::test]` / `#[async_std::test]` /
        // `#[rstest]` / `#[test_case(...)]` are the common runners.
        if sig.contains("#[test]")
            || sig.contains("#[tokio::test")
            || sig.contains("#[actix_web::test")
            || sig.contains("#[async_std::test")
            || sig.contains("#[rstest")
            || sig.contains("#[test_case")
        {
            return Some(EntryPointKind::TestEntry);
        }
        if sig.contains("#[tokio::main]") || sig.contains("#[actix_web::main]") {
            return Some(EntryPointKind::Main);
        }
    }
    None
}

fn detect_julia(
    name: &str,
    _file_path: &str,
    _kind: &str,
    _signature: Option<&str>,
) -> Option<EntryPointKind> {
    if name == "main" {
        return Some(EntryPointKind::Main);
    }
    if name.starts_with("test_") {
        return Some(EntryPointKind::TestEntry);
    }
    None
}

fn detect_fortran(
    name: &str,
    _file_path: &str,
    kind: &str,
    _signature: Option<&str>,
) -> Option<EntryPointKind> {
    // program blocks are entry points
    if name.eq_ignore_ascii_case("main") && kind == "module" {
        return Some(EntryPointKind::Main);
    }
    None
}

fn detect_pascal(
    name: &str,
    _file_path: &str,
    _kind: &str,
    _signature: Option<&str>,
) -> Option<EntryPointKind> {
    // program declarations are entry points
    if name.eq_ignore_ascii_case("main") {
        return Some(EntryPointKind::Main);
    }
    None
}

fn detect_cpp(
    name: &str,
    _file_path: &str,
    _kind: &str,
    signature: Option<&str>,
) -> Option<EntryPointKind> {
    if name == "main" {
        return Some(EntryPointKind::Main);
    }
    if let Some(sig) = signature
        && sig.contains("int main(")
    {
        return Some(EntryPointKind::Main);
    }
    if CPP_TEST_RUNNER_MACROS.contains(&name) {
        return Some(EntryPointKind::TestEntry);
    }
    None
}

/// C++ test runner macros that tree-sitter-cpp reads as a `function_definition`
/// — `MACRO(ident, ident) { body }` is syntactically a function definition, so
/// the MACRO NAME becomes the symbol name, exactly as it already was for
/// `TEST_F`.
///
/// nw-351: `main`, `int main(` and googletest's three macros were the ENTIRE
/// C++ entry-point surface. A library-shaped C++ corpus has none of the five —
/// measured on lbug's 11,730 symbols, zero files contain `int main(` outside
/// `third_party/` and zero contain a line-initial `TEST(`/`TEST_F(`. With an
/// empty seed set the reachability BFS visits nothing and `dead-code` reports
/// 100% dead at `coverage: "complete"`.
///
/// Every entry was VERIFIED to reach this function as a symbol name by parsing
/// the macro's real source form; the following were tried and REMOVED because
/// they never produce a symbol at all and so could only ever be dead entries
/// in this list:
///
///   * Catch2 / doctest `TEST_CASE("name")`, `TEST_CASE_METHOD`, `SCENARIO`,
///     `TEMPLATE_TEST_CASE` — a string-literal argument is not a parameter
///     declaration, so the macro parses as an `expression_statement` holding a
///     `call_expression` with the block as a separate sibling. It is captured
///     as a CALL, never a definition.
///   * Google Benchmark `BENCHMARK_F(Fix, Name)(benchmark::State&)` — the
///     doubled argument list nests one `function_declarator` inside another,
///     and `queries/cpp.scm`'s rule requires the inner declarator to be an
///     `identifier`.
///
/// Both are real extraction gaps in `queries/cpp.scm`, not entry-point gaps,
/// and are recorded rather than guessed at.
///
/// Matched EXACTLY, never as a prefix or substring: a seed set of everything
/// reports nothing dead, which is the same failure as a seed set of nothing
/// reporting everything dead.
const CPP_TEST_RUNNER_MACROS: &[&str] = &[
    // googletest
    "TEST",
    "TEST_F",
    "TEST_P",
    "TYPED_TEST",
    "TYPED_TEST_P",
    // Boost.Test
    "BOOST_AUTO_TEST_CASE",
    "BOOST_FIXTURE_TEST_CASE",
    "BOOST_DATA_TEST_CASE",
];

fn detect_lua(
    name: &str,
    _file_path: &str,
    _kind: &str,
    _signature: Option<&str>,
) -> Option<EntryPointKind> {
    if name == "main" {
        return Some(EntryPointKind::Main);
    }
    None
}

fn detect_bash(
    name: &str,
    _file_path: &str,
    _kind: &str,
    _signature: Option<&str>,
) -> Option<EntryPointKind> {
    if name == "main" {
        return Some(EntryPointKind::Main);
    }
    None
}

fn detect_scala(
    name: &str,
    file_path: &str,
    _kind: &str,
    signature: Option<&str>,
) -> Option<EntryPointKind> {
    if name == "main" {
        return Some(EntryPointKind::Main);
    }
    if let Some(sig) = signature
        && sig.contains("@main")
    {
        return Some(EntryPointKind::Main);
    }
    let file_name = file_path.rsplit('/').next().unwrap_or(file_path);
    if name.starts_with("test")
        && (file_name.ends_with("Test.scala") || file_name.ends_with("Spec.scala"))
    {
        return Some(EntryPointKind::TestEntry);
    }
    None
}

fn detect_elixir(
    name: &str,
    file_path: &str,
    _kind: &str,
    _signature: Option<&str>,
) -> Option<EntryPointKind> {
    if name == "main" {
        return Some(EntryPointKind::Main);
    }
    let file_name = file_path.rsplit('/').next().unwrap_or(file_path);
    if name.starts_with("test") && file_name.ends_with("_test.exs") {
        return Some(EntryPointKind::TestEntry);
    }
    if file_path.contains("/controllers/") {
        return Some(EntryPointKind::HttpHandler);
    }
    None
}

fn detect_zig(
    name: &str,
    _file_path: &str,
    _kind: &str,
    _signature: Option<&str>,
) -> Option<EntryPointKind> {
    if name == "main" {
        return Some(EntryPointKind::Main);
    }
    if name.starts_with("test") || name.starts_with("test_") {
        return Some(EntryPointKind::TestEntry);
    }
    None
}

fn detect_objc(
    name: &str,
    file_path: &str,
    _kind: &str,
    _signature: Option<&str>,
) -> Option<EntryPointKind> {
    if name == "main" {
        return Some(EntryPointKind::Main);
    }
    if name == "applicationDidFinishLaunching"
        || name == "didFinishLaunchingWithOptions"
        || name == "application"
    {
        return Some(EntryPointKind::Main);
    }
    let file_name = file_path.rsplit('/').next().unwrap_or(file_path);
    if name.starts_with("test") && file_name.contains("Test") {
        return Some(EntryPointKind::TestEntry);
    }
    None
}

fn detect_groovy(
    name: &str,
    file_path: &str,
    _kind: &str,
    signature: Option<&str>,
) -> Option<EntryPointKind> {
    if name == "main" {
        return Some(EntryPointKind::Main);
    }
    if let Some(sig) = signature
        && sig.contains("static void main(")
    {
        return Some(EntryPointKind::Main);
    }
    let file_name = file_path.rsplit('/').next().unwrap_or(file_path);
    if name.starts_with("test")
        && (file_name.ends_with("Test.groovy") || file_name.ends_with("Spec.groovy"))
    {
        return Some(EntryPointKind::TestEntry);
    }
    None
}

fn detect_powershell(
    name: &str,
    _file_path: &str,
    _kind: &str,
    _signature: Option<&str>,
) -> Option<EntryPointKind> {
    if name == "Main" || name == "main" {
        return Some(EntryPointKind::Main);
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    // ── nw-435 follow-up: the entry-point-model capability predicate ────

    /// The six languages with NO entry-point model at all -- pinned by name
    /// so a future `detect_*` implementation (or a new `Language` variant)
    /// has to touch this test, not silently inherit a stale exclusion.
    #[test]
    fn languages_with_no_entry_point_model_are_exactly_these_six() {
        let without_model: Vec<Language> = [
            Language::JavaScript,
            Language::TypeScript,
            Language::Java,
            Language::Go,
            Language::Python,
            Language::Cpp,
            Language::Rust,
            Language::Kotlin,
            Language::CSharp,
            Language::Php,
            Language::Ruby,
            Language::Swift,
            Language::C,
            Language::Dart,
            Language::Cobol,
            Language::Lua,
            Language::Bash,
            Language::Scala,
            Language::Elixir,
            Language::Zig,
            Language::ObjectiveC,
            Language::Groovy,
            Language::PowerShell,
            Language::Julia,
            Language::Sql,
            Language::Hcl,
            Language::Fortran,
            Language::Pascal,
            Language::Vue,
            Language::Svelte,
            Language::Astro,
            Language::SystemVerilog,
        ]
        .into_iter()
        .filter(|&lang| !language_has_entry_point_model(lang))
        .collect();

        // nw-441 moved Vue/Svelte/Astro out of this list by giving them
        // `detect_component_framework`. SQL and HCL are declarative and
        // SystemVerilog has no arm; all three stay, deliberately.
        assert_eq!(
            without_model,
            vec![Language::Sql, Language::Hcl, Language::SystemVerilog],
            "exactly these three languages have no entry-point model: {without_model:?}"
        );
    }

    /// Counterweight: bash and python -- the two languages nw-435's honesty
    /// half exists to police -- DO have a model, so a genuine zero from
    /// either is a real gap and must still be reportable.
    #[test]
    fn bash_and_python_have_an_entry_point_model() {
        assert!(language_has_entry_point_model(Language::Bash));
        assert!(language_has_entry_point_model(Language::Python));
    }

    // ── nw-441: the component-framework entry-point surface ─────────────

    /// nw-441: `vue.rs`, `svelte.rs` and `astro.rs` built EVERY symbol with
    /// `is_entry_point: false` hardcoded and never called `detect_entry_point`
    /// at all, so a component could never root a reachability walk and
    /// component-only code was unreachable BY CONSTRUCTION. These pin the
    /// component itself as an entry point on each of the three.
    /// The path deliberately avoids `/components/`: `detect_js_ts`'s React
    /// rule (uppercase name + `/components/`) would otherwise satisfy this
    /// assertion on its own, and the test would pass even with the component
    /// rule removed entirely.
    #[test]
    fn vue_component_is_an_entry_point() {
        assert_eq!(
            detect_entry_point(
                "Counter",
                "src/views/Counter.vue",
                "class",
                Some("export default {"),
                "vue",
            ),
            Some(EntryPointKind::EventListener)
        );
    }

    #[test]
    fn svelte_component_is_an_entry_point() {
        assert_eq!(
            detect_entry_point(
                "Counter",
                "src/lib/Counter.svelte",
                "class",
                Some("<svelte:component name=\"Counter\">"),
                "svelte",
            ),
            Some(EntryPointKind::EventListener)
        );
    }

    #[test]
    fn astro_component_is_an_entry_point() {
        assert_eq!(
            detect_entry_point(
                "Layout",
                "src/layouts/Layout.astro",
                "class",
                Some("<astro:component name=\"Layout\">"),
                "astro",
            ),
            Some(EntryPointKind::EventListener)
        );
    }

    /// COUNTERWEIGHT. If every symbol in a component file were promoted, the
    /// three tests above would pass for the wrong reason and `dead-code` would
    /// report nothing dead in a component-only corpus -- a gate that always
    /// fires. A private helper inside the same file must stay non-entry.
    #[test]
    fn a_private_helper_in_a_component_is_not_an_entry_point() {
        assert_eq!(
            detect_entry_point(
                "formatLabel",
                "src/components/Counter.vue",
                "function",
                None,
                "vue"
            ),
            None
        );
        assert_eq!(
            detect_entry_point("tick", "src/lib/Counter.svelte", "function", None, "svelte"),
            None
        );
    }

    /// COUNTERWEIGHT to the other half of the guard. Every other counterweight
    /// here uses a name that DIFFERS from the file stem, so dropping the
    /// `kind == "class"` check survived the entire suite: a function that
    /// happens to share the file's name is not the component, and promoting it
    /// would seed the reachability walk from an ordinary helper.
    #[test]
    fn a_function_named_after_the_file_is_not_the_component() {
        assert_eq!(
            detect_entry_point(
                "Counter",
                "src/lib/Counter.svelte",
                "function",
                None,
                "svelte"
            ),
            None
        );
        assert_eq!(
            detect_entry_point("Counter", "src/views/Counter.vue", "function", None, "vue"),
            None
        );
    }

    /// COUNTERWEIGHT. The component rule keys on the symbol NAME matching the
    /// file stem. A class with some other name is not the component.
    #[test]
    fn a_differently_named_class_in_a_component_file_is_not_the_component() {
        assert_eq!(
            detect_entry_point(
                "HelperWidget",
                "src/lib/Counter.svelte",
                "class",
                None,
                "svelte"
            ),
            None
        );
    }

    /// nw-441 requires the honesty gate to be re-enrolled: with a model in
    /// place, "zero entry points" for these three is once again a REAL
    /// coverage gap rather than a known limitation.
    #[test]
    fn component_frameworks_have_an_entry_point_model() {
        assert!(language_has_entry_point_model(Language::Vue));
        assert!(language_has_entry_point_model(Language::Svelte));
        assert!(language_has_entry_point_model(Language::Astro));
    }

    // ── nw-453: route directories in component files ────────────────────

    /// nw-453. A component file under `/routes/`, `/pages/` or `/app/` used to
    /// fall through to `detect_js_ts`'s blanket page rule, which promotes
    /// EVERY exported function/const/class there. SvelteKit and Astro put
    /// almost all route logic under those directories, so plain helpers
    /// rooted the reachability walk and `dead-code` went silent on them (11
    /// of 14 symbols promoted on the item's fixture). Only each framework's
    /// real special exports may be promoted now.
    #[test]
    fn a_plain_helper_in_a_component_route_file_is_not_an_entry_point() {
        for (name, path, kind, language) in [
            (
                "computeTotal",
                "src/routes/cart/+page.svelte",
                "function",
                "svelte",
            ),
            (
                "trackPageView",
                "src/routes/+layout.svelte",
                "constant",
                "svelte",
            ),
            (
                "summarize",
                "src/pages/blog/[slug].astro",
                "function",
                "astro",
            ),
            ("PostCard", "src/pages/index.astro", "class", "astro"),
            ("trackPageView", "src/pages/index.vue", "constant", "vue"),
            ("computeTotal", "app/pages/cart.vue", "function", "vue"),
            // Nuxt has no endpoint-verb exports in a `.vue` page; the
            // Next.js verb rule must not reach component files either.
            ("GET", "src/pages/api.vue", "function", "vue"),
        ] {
            let signature = format!("export function {name}() {{");
            assert_eq!(
                detect_entry_point(name, path, kind, Some(&signature), language),
                None,
                "{name} in {path} is a plain helper, not a framework hook"
            );
        }
    }

    /// COUNTERWEIGHT. The allowlist must still root the exports the framework
    /// itself calls, or SvelteKit/Astro route hooks become false positives.
    #[test]
    fn framework_special_exports_in_component_route_files_stay_entry_points() {
        for (name, path, kind, language) in [
            ("load", "src/routes/blog/+page.svelte", "function", "svelte"),
            ("prerender", "src/routes/+page.svelte", "constant", "svelte"),
            ("ssr", "src/routes/+page.svelte", "constant", "svelte"),
            ("csr", "src/routes/+page.svelte", "constant", "svelte"),
            ("snapshot", "src/routes/+page.svelte", "constant", "svelte"),
            (
                "getStaticPaths",
                "src/pages/blog/[slug].astro",
                "function",
                "astro",
            ),
            ("prerender", "src/pages/about.astro", "constant", "astro"),
            ("partial", "src/pages/fragment.astro", "constant", "astro"),
            ("GET", "src/pages/feed.astro", "function", "astro"),
        ] {
            let signature = format!("export const {name} = 1;");
            assert_eq!(
                detect_entry_point(name, path, kind, Some(&signature), language),
                Some(EntryPointKind::HttpHandler),
                "{name} in {path} is a framework hook"
            );
        }
    }

    /// Every allowlisted name, table-driven, so dropping one from
    /// `SVELTE_ROUTE_EXPORTS`/`ASTRO_ROUTE_EXPORTS` fails a test.
    #[test]
    fn every_allowlisted_route_export_is_an_entry_point() {
        for name in SVELTE_ROUTE_EXPORTS {
            assert_eq!(
                detect_entry_point(
                    name,
                    "src/routes/x/+page.svelte",
                    "constant",
                    None,
                    "svelte"
                ),
                Some(EntryPointKind::HttpHandler),
                "svelte {name}"
            );
        }
        for name in ASTRO_ROUTE_EXPORTS {
            assert_eq!(
                detect_entry_point(name, "src/pages/x.astro", "constant", None, "astro"),
                Some(EntryPointKind::HttpHandler),
                "astro {name}"
            );
        }
        for (list, names) in [
            (
                SVELTE_ROUTE_EXPORTS,
                &[
                    "load",
                    "actions",
                    "prerender",
                    "ssr",
                    "csr",
                    "trailingSlash",
                    "entries",
                    "config",
                    "snapshot",
                    "preload",
                    "fallback",
                    "GET",
                    "POST",
                    "PUT",
                    "PATCH",
                    "DELETE",
                    "OPTIONS",
                    "HEAD",
                ][..],
            ),
            (
                ASTRO_ROUTE_EXPORTS,
                &[
                    "getStaticPaths",
                    "prerender",
                    "partial",
                    "ALL",
                    "GET",
                    "POST",
                    "PUT",
                    "PATCH",
                    "DELETE",
                    "OPTIONS",
                    "HEAD",
                ][..],
            ),
        ] {
            for name in names {
                assert!(list.contains(name), "{name} missing from allowlist");
            }
        }
    }

    /// COUNTERWEIGHT. The route component ITSELF (`+page.svelte` mints a class
    /// named `+page`) is still the entry point it was under nw-441.
    #[test]
    fn the_route_component_itself_stays_an_entry_point() {
        assert_eq!(
            detect_entry_point(
                "+page",
                "src/routes/cart/+page.svelte",
                "class",
                None,
                "svelte"
            ),
            Some(EntryPointKind::EventListener)
        );
        assert_eq!(
            detect_entry_point("index", "src/pages/index.astro", "class", None, "astro"),
            Some(EntryPointKind::EventListener)
        );
    }

    /// COUNTERWEIGHT (D-2 scope). The allowlist is gated on the component
    /// frameworks only. Plain `.ts`/`.tsx` under React/Remix/TanStack (and a
    /// SvelteKit `+page.ts`) keeps the blanket page rule unchanged: narrowing
    /// that is option 3, which D-2 rejected.
    #[test]
    fn plain_ts_route_files_keep_the_blanket_page_rule() {
        assert_eq!(
            detect_entry_point(
                "computeTotal",
                "src/routes/cart/+page.ts",
                "function",
                None,
                "typescript"
            ),
            Some(EntryPointKind::HttpHandler)
        );
        assert_eq!(
            detect_entry_point(
                "trackPageView",
                "src/pages/index.tsx",
                "constant",
                None,
                "typescript"
            ),
            Some(EntryPointKind::HttpHandler)
        );
    }

    // ── nw-351: the C++ entry-point surface ─────────────────────────────

    /// nw-351: `detect_cpp` knew `main`, `int main(` and googletest's three
    /// macros — that was the ENTIRE C++ entry-point surface. A real C++ corpus
    /// (lbug, 11,730 symbols) has none of the five, so `entry_point_uids` was
    /// empty, the reachability BFS had no seed, and `dead-code` reported 100%
    /// dead at `coverage: "complete"`. Catch2 / doctest / Boost.Test / Google
    /// Benchmark are the runners such corpora actually use, and every one of
    /// them is written in the `MACRO(args) { body }` shape tree-sitter-cpp
    /// already reads as a `function_definition` — so the macro name IS the
    /// symbol name, exactly as it is for `TEST_F`.
    #[test]
    fn detects_cpp_non_gtest_test_runners() {
        for macro_name in [
            "TYPED_TEST",
            "TYPED_TEST_P",
            "BOOST_AUTO_TEST_CASE",
            "BOOST_FIXTURE_TEST_CASE",
            "BOOST_DATA_TEST_CASE",
        ] {
            assert_eq!(
                detect_entry_point(macro_name, "test/foo.cpp", "function", None, "cpp"),
                Some(EntryPointKind::TestEntry),
                "{macro_name} names a test entry point"
            );
        }
    }

    /// The counterweight: an ordinary internal function must NOT become an
    /// entry point. A seed set of everything reports nothing dead, which is
    /// the same failure as a seed set of nothing reporting everything dead.
    #[test]
    fn plain_cpp_function_is_not_an_entry_point() {
        assert_eq!(
            detect_entry_point(
                "computeHash",
                "src/common/hash.cpp",
                "function",
                Some("static uint64_t computeHash(const std::string& s) {"),
                "cpp",
            ),
            None
        );
        // Near-misses on the runner list must not fire either.
        for name in ["TESTING", "MY_TEST_F", "BOOST_AUTO_TEST_SUITE"] {
            assert_eq!(
                detect_entry_point(name, "src/a.cpp", "function", None, "cpp"),
                None,
                "{name} is not a runner macro"
            );
        }
    }

    #[test]
    fn detects_js_main() {
        let result = detect_entry_point("main", "src/index.js", "function", None, "javascript");
        assert_eq!(result, Some(EntryPointKind::Main));
    }

    #[test]
    fn detects_js_bootstrap() {
        let result = detect_entry_point("bootstrap", "src/app.ts", "function", None, "typescript");
        assert_eq!(result, Some(EntryPointKind::Main));
    }

    #[test]
    fn detects_js_route_handler() {
        let result = detect_entry_point(
            "getUser",
            "src/routes/users.ts",
            "function",
            None,
            "typescript",
        );
        assert_eq!(result, Some(EntryPointKind::HttpHandler));
    }

    #[test]
    fn detects_js_lambda_handler() {
        let result =
            detect_entry_point("handler", "src/handler.ts", "function", None, "typescript");
        assert_eq!(result, Some(EntryPointKind::LambdaHandler));
    }

    #[test]
    fn detects_js_test_exact() {
        let result = detect_entry_point("test", "tests/auth.js", "function", None, "javascript");
        assert_eq!(result, Some(EntryPointKind::TestEntry));
    }

    #[test]
    fn detects_js_test_prefixed() {
        let result = detect_entry_point(
            "test_login",
            "tests/auth.js",
            "function",
            None,
            "javascript",
        );
        assert_eq!(result, Some(EntryPointKind::TestEntry));
    }

    #[test]
    fn js_iterator_is_not_test() {
        let result = detect_entry_point("iterator", "src/utils.js", "function", None, "javascript");
        assert_eq!(result, None);
    }

    #[test]
    fn js_describe_route_is_not_test() {
        let result = detect_entry_point(
            "describeRoute",
            "src/api.js",
            "function",
            None,
            "javascript",
        );
        assert_eq!(result, None);
    }

    #[test]
    fn detects_python_test() {
        let result = detect_entry_point(
            "test_login",
            "tests/test_auth.py",
            "function",
            None,
            "python",
        );
        assert_eq!(result, Some(EntryPointKind::TestEntry));
    }

    #[test]
    fn detects_python_main() {
        let result = detect_entry_point("main", "src/app.py", "function", None, "python");
        assert_eq!(result, Some(EntryPointKind::Main));
    }

    #[test]
    fn detects_python_views() {
        let result = detect_entry_point("user_list", "myapp/views.py", "function", None, "python");
        assert_eq!(result, Some(EntryPointKind::HttpHandler));
    }

    #[test]
    fn detects_python_lambda_handler() {
        let result = detect_entry_point(
            "lambda_handler",
            "src/handler.py",
            "function",
            None,
            "python",
        );
        assert_eq!(result, Some(EntryPointKind::LambdaHandler));
    }

    #[test]
    fn detects_python_cli_command() {
        let result = detect_entry_point(
            "handle",
            "myapp/management/commands/migrate.py",
            "method",
            None,
            "python",
        );
        assert_eq!(result, Some(EntryPointKind::CliCommand));
    }

    #[test]
    fn detects_go_http_handler() {
        let result = detect_entry_point(
            "HandleUsers",
            "pkg/api/users.go",
            "function",
            Some("func HandleUsers(w http.ResponseWriter, r *http.Request)"),
            "go",
        );
        assert_eq!(result, Some(EntryPointKind::HttpHandler));
    }

    #[test]
    fn detects_go_main() {
        let result = detect_entry_point("main", "cmd/server/main.go", "function", None, "go");
        assert_eq!(result, Some(EntryPointKind::Main));
    }

    #[test]
    fn detects_go_test() {
        let result = detect_entry_point(
            "TestCreateUser",
            "pkg/api/users_test.go",
            "function",
            None,
            "go",
        );
        assert_eq!(result, Some(EntryPointKind::TestEntry));
    }

    #[test]
    fn detects_go_benchmark() {
        let result = detect_entry_point(
            "BenchmarkSort",
            "pkg/sort/sort_test.go",
            "function",
            None,
            "go",
        );
        assert_eq!(result, Some(EntryPointKind::TestEntry));
    }

    #[test]
    fn detects_go_init() {
        let result = detect_entry_point("init", "pkg/config/config.go", "function", None, "go");
        assert_eq!(result, Some(EntryPointKind::Main));
    }

    #[test]
    fn detects_java_main() {
        let result = detect_entry_point(
            "main",
            "src/Main.java",
            "method",
            Some("public static void main(String[] args)"),
            "java",
        );
        assert_eq!(result, Some(EntryPointKind::Main));
    }

    #[test]
    fn detects_java_http_handler() {
        let result = detect_entry_point("doGet", "src/UserServlet.java", "method", None, "java");
        assert_eq!(result, Some(EntryPointKind::HttpHandler));
    }

    #[test]
    fn detects_java_controller() {
        let result = detect_entry_point(
            "getUsers",
            "src/UserController.java",
            "method",
            None,
            "java",
        );
        assert_eq!(result, Some(EntryPointKind::HttpHandler));
    }

    #[test]
    fn detects_java_test() {
        let result = detect_entry_point(
            "testGetUser",
            "src/UserServiceTest.java",
            "method",
            None,
            "java",
        );
        assert_eq!(result, Some(EntryPointKind::TestEntry));
    }

    #[test]
    fn js_validate_in_routes_is_not_handler() {
        let result = detect_entry_point(
            "validateInput",
            "src/routes/users.ts",
            "function",
            None,
            "typescript",
        );
        assert_eq!(result, None);
    }

    #[test]
    fn non_entry_point_returns_none() {
        let result = detect_entry_point(
            "calculateTotal",
            "src/utils.js",
            "function",
            None,
            "javascript",
        );
        assert_eq!(result, None);
    }

    #[test]
    fn detects_react_route_constant() {
        let result = detect_entry_point(
            "Route",
            "src/routes/index.tsx",
            "constant",
            Some("const Route = createFileRoute"),
            "typescript",
        );
        assert_eq!(result, Some(EntryPointKind::HttpHandler));
    }

    #[test]
    fn detects_nextjs_page_function() {
        let result = detect_entry_point(
            "HomePage",
            "src/pages/index.tsx",
            "function",
            None,
            "typescript",
        );
        assert_eq!(result, Some(EntryPointKind::HttpHandler));
    }

    #[test]
    fn detects_nextjs_app_constant() {
        let result = detect_entry_point(
            "Dashboard",
            "src/app/dashboard/page.tsx",
            "function",
            None,
            "typescript",
        );
        assert_eq!(result, Some(EntryPointKind::HttpHandler));
    }

    #[test]
    fn detects_trpc_router() {
        let result = detect_entry_point(
            "accountRouter",
            "src/trpc/routers/account.ts",
            "constant",
            Some("const accountRouter = router({"),
            "typescript",
        );
        assert_eq!(result, Some(EntryPointKind::HttpHandler));
    }

    #[test]
    fn detects_react_component_in_components_dir() {
        let result = detect_entry_point(
            "UserProfile",
            "src/components/user/UserProfile.tsx",
            "function",
            None,
            "typescript",
        );
        assert_eq!(result, Some(EntryPointKind::EventListener));
    }

    #[test]
    fn lowercase_helper_in_components_not_entry() {
        let result = detect_entry_point(
            "formatDate",
            "src/components/utils.ts",
            "function",
            None,
            "typescript",
        );
        assert_eq!(result, None);
    }

    #[test]
    fn detects_get_server_side_props() {
        let result = detect_entry_point(
            "getServerSideProps",
            "src/pages/users.tsx",
            "function",
            Some("export async function getServerSideProps("),
            "typescript",
        );
        assert_eq!(result, Some(EntryPointKind::HttpHandler));
    }

    #[test]
    fn detects_cpp_main() {
        let result = detect_entry_point("main", "src/main.cpp", "function", None, "cpp");
        assert_eq!(result, Some(EntryPointKind::Main));
    }

    #[test]
    fn detects_cpp_test_macro() {
        let result = detect_entry_point("TEST_F", "tests/suite.cpp", "function", None, "cpp");
        assert_eq!(result, Some(EntryPointKind::TestEntry));
    }

    #[test]
    fn detects_rust_main() {
        let result = detect_entry_point("main", "src/main.rs", "function", None, "rust");
        assert_eq!(result, Some(EntryPointKind::Main));
    }

    #[test]
    fn detects_rust_test() {
        let result = detect_entry_point(
            "it_parses",
            "src/lib.rs",
            "function",
            Some("#[test] fn it_parses()"),
            "rust",
        );
        assert_eq!(result, Some(EntryPointKind::TestEntry));
    }

    #[test]
    fn detects_rust_tokio_main() {
        let result = detect_entry_point(
            "main",
            "src/main.rs",
            "function",
            Some("#[tokio::main] async fn main()"),
            "rust",
        );
        assert_eq!(result, Some(EntryPointKind::Main));
    }

    #[test]
    fn unsupported_language_returns_none() {
        let result = detect_entry_point("foo", "src/foo.unknown", "function", None, "unknown");
        assert_eq!(result, None);
    }

    #[test]
    fn detects_kotlin_main() {
        let result = detect_entry_point("main", "src/Main.kt", "function", None, "kotlin");
        assert_eq!(result, Some(EntryPointKind::Main));
    }

    #[test]
    fn detects_kotlin_test() {
        let result = detect_entry_point(
            "testGreeting",
            "src/GreeterTest.kt",
            "function",
            None,
            "kotlin",
        );
        assert_eq!(result, Some(EntryPointKind::TestEntry));
    }

    #[test]
    fn kotlin_non_entry_returns_none() {
        let result = detect_entry_point("greet", "src/Greeter.kt", "function", None, "kotlin");
        assert_eq!(result, None);
    }

    // ── New entry point pattern tests ──

    #[test]
    fn detects_test_file_in_tests_dir() {
        let result = detect_entry_point(
            "renderUserProfile",
            "src/__tests__/UserProfile.test.tsx",
            "function",
            None,
            "typescript",
        );
        assert_eq!(result, Some(EntryPointKind::TestEntry));
    }

    #[test]
    fn detects_spec_file() {
        let result = detect_entry_point(
            "LoginForm",
            "src/components/LoginForm.spec.tsx",
            "function",
            None,
            "typescript",
        );
        assert_eq!(result, Some(EntryPointKind::TestEntry));
    }

    #[test]
    fn detects_test_file_constant() {
        let result = detect_entry_point(
            "mockData",
            "src/__tests__/fixtures.ts",
            "constant",
            None,
            "typescript",
        );
        assert_eq!(result, Some(EntryPointKind::TestEntry));
    }

    #[test]
    fn detects_config_file() {
        let result = detect_entry_point(
            "defineConfig",
            "vite.config.ts",
            "function",
            None,
            "typescript",
        );
        assert_eq!(result, Some(EntryPointKind::Main));
    }

    #[test]
    fn detects_next_config() {
        let result = detect_entry_point(
            "nextConfig",
            "next.config.js",
            "constant",
            None,
            "javascript",
        );
        assert_eq!(result, Some(EntryPointKind::Main));
    }

    #[test]
    fn detects_barrel_index_file() {
        let result = detect_entry_point(
            "UserService",
            "src/services/index.ts",
            "class",
            None,
            "typescript",
        );
        assert_eq!(result, Some(EntryPointKind::Main));
    }

    #[test]
    fn detects_barrel_index_constant() {
        let result = detect_entry_point("api", "src/lib/index.ts", "constant", None, "typescript");
        assert_eq!(result, Some(EntryPointKind::Main));
    }

    #[test]
    fn detects_main_ts_entry_file() {
        let result = detect_entry_point("createApp", "src/main.ts", "function", None, "typescript");
        assert_eq!(result, Some(EntryPointKind::Main));
    }

    #[test]
    fn detects_app_tsx_entry_file() {
        let result = detect_entry_point("App", "src/app.tsx", "function", None, "typescript");
        assert_eq!(result, Some(EntryPointKind::Main));
    }

    /// nw-809: Expo / React Native name the root component file `App.tsx`
    /// (capital A). The `main`/`app` entry stem is matched case-insensitively.
    #[test]
    fn expo_capitalized_app_file_is_an_entry_file() {
        let result = detect_entry_point(
            "App",
            "App.tsx",
            "function",
            Some("export default function App()"),
            "typescript",
        );
        assert_eq!(result, Some(EntryPointKind::Main));
        for file in ["App.jsx", "src/App.js", "App.ts", "APP.tsx"] {
            let language = if file.ends_with("ts") || file.ends_with("tsx") {
                "typescript"
            } else {
                "javascript"
            };
            let result = detect_entry_point("App", file, "constant", None, language);
            assert_eq!(result, Some(EntryPointKind::Main), "{file}");
        }
    }

    /// nw-809 counterweights: the case-insensitive stem is still an exact stem.
    #[test]
    fn expo_app_stem_counterweights_are_not_entry_files() {
        for (name, file) in [
            ("Home", "Apple.tsx"),
            ("helper", "src/components/app-utils.ts"),
            ("_private", "App.tsx"),
        ] {
            let result = detect_entry_point(name, file, "function", None, "typescript");
            assert_eq!(result, None, "{name} in {file}");
        }
    }

    /// nw-809 judge items 6 and 7: the case-insensitive stem is JS/TS only,
    /// `server` stays exact and the extension stays case-sensitive.
    #[test]
    fn expo_app_stem_does_not_widen_other_files() {
        for (name, file, language) in [
            ("helper", "App.py", "python"),
            ("helper", "MAIN.rs", "rust"),
            ("helper", "Server.ts", "typescript"),
            ("helper", "SERVER.js", "javascript"),
            ("helper", "App.TSX", "typescript"),
            ("helper", "App.d.ts", "typescript"),
        ] {
            let result = detect_entry_point(name, file, "function", None, language);
            assert_eq!(result, None, "{name} in {file}");
        }
    }

    /// nw-113 final review Minor 6: module-format index and entry files.
    #[test]
    fn detects_module_format_index_and_entry_files() {
        for file in [
            "src/lib/index.mts",
            "src/lib/index.cts",
            "src/main.mjs",
            "src/main.cjs",
            "src/main.mts",
            "src/main.cts",
            "src/app.mjs",
            "src/app.cjs",
            "src/app.mts",
            "src/app.cts",
            "src/server.mjs",
            "src/server.cjs",
            "src/server.mts",
            "src/server.cts",
        ] {
            let language = if file.ends_with("ts") {
                "typescript"
            } else {
                "javascript"
            };
            let result = detect_entry_point("createThing", file, "function", None, language);
            assert_eq!(result, Some(EntryPointKind::Main), "{file}");
        }
    }

    #[test]
    fn detects_server_ts_entry_file() {
        let result = detect_entry_point(
            "startServer",
            "src/server.ts",
            "function",
            None,
            "typescript",
        );
        assert_eq!(result, Some(EntryPointKind::Main));
    }

    #[test]
    fn private_in_test_file_not_entry() {
        let result = detect_entry_point(
            "_helper",
            "src/__tests__/utils.ts",
            "function",
            None,
            "typescript",
        );
        assert_eq!(result, None);
    }

    // ── New entry point patterns: hooks, stores, contexts, providers, middleware ──

    #[test]
    fn detects_custom_hook_in_hooks_dir() {
        let result = detect_entry_point(
            "useAuth",
            "src/hooks/useAuth.ts",
            "function",
            None,
            "typescript",
        );
        assert_eq!(result, Some(EntryPointKind::EventListener));
    }

    #[test]
    fn detects_custom_hook_use_prefix_only() {
        // "use" alone is too short; must have an uppercase char after.
        let result = detect_entry_point("use", "src/hooks/use.ts", "function", None, "typescript");
        assert_eq!(result, None);
    }

    #[test]
    fn non_hook_in_hooks_dir_not_entry() {
        let result = detect_entry_point(
            "helperFn",
            "src/hooks/utils.ts",
            "function",
            None,
            "typescript",
        );
        assert_eq!(result, None);
    }

    #[test]
    fn detects_store_export_in_stores_dir() {
        let result = detect_entry_point(
            "useStore",
            "src/stores/authStore.ts",
            "function",
            None,
            "typescript",
        );
        assert_eq!(result, Some(EntryPointKind::Main));
    }

    #[test]
    fn detects_constant_in_state_dir() {
        let result = detect_entry_point(
            "initialState",
            "src/state/appState.ts",
            "constant",
            None,
            "typescript",
        );
        assert_eq!(result, Some(EntryPointKind::Main));
    }

    #[test]
    fn detects_context_in_contexts_dir() {
        let result = detect_entry_point(
            "AuthContext",
            "src/contexts/AuthContext.tsx",
            "constant",
            None,
            "typescript",
        );
        assert_eq!(result, Some(EntryPointKind::EventListener));
    }

    #[test]
    fn detects_provider_in_providers_dir() {
        let result = detect_entry_point(
            "ThemeProvider",
            "src/providers/ThemeProvider.tsx",
            "function",
            None,
            "typescript",
        );
        assert_eq!(result, Some(EntryPointKind::EventListener));
    }

    #[test]
    fn detects_middleware_ts_file() {
        let result = detect_entry_point(
            "middleware",
            "src/middleware.ts",
            "function",
            None,
            "typescript",
        );
        // Should match the middleware file pattern (HttpHandler), not just
        // the name == "middleware" check further down.
        assert_eq!(result, Some(EntryPointKind::HttpHandler));
    }

    #[test]
    fn detects_exported_fn_in_middleware_file() {
        let result = detect_entry_point(
            "authCheck",
            "app/middleware.ts",
            "function",
            None,
            "typescript",
        );
        assert_eq!(result, Some(EntryPointKind::HttpHandler));
    }

    #[test]
    fn detects_middleware_js_at_any_depth() {
        let result = detect_entry_point(
            "handler",
            "packages/web/middleware.js",
            "function",
            None,
            "javascript",
        );
        assert_eq!(result, Some(EntryPointKind::HttpHandler));
    }

    #[test]
    fn private_in_hooks_dir_not_entry() {
        let result = detect_entry_point(
            "_useInternal",
            "src/hooks/_useInternal.ts",
            "function",
            None,
            "typescript",
        );
        assert_eq!(result, None);
    }

    // ── is_test_file heuristics ──

    #[test]
    fn is_test_file_go() {
        assert!(is_test_file("pkg/api/users_test.go"));
        assert!(!is_test_file("pkg/api/users.go"));
    }

    #[test]
    fn is_test_file_js_ts() {
        assert!(is_test_file("src/auth.test.ts"));
        assert!(is_test_file("src/components/Login.spec.tsx"));
        assert!(is_test_file("src/__tests__/foo.ts"));
        assert!(!is_test_file("src/auth.ts"));
    }

    #[test]
    fn is_test_file_python() {
        assert!(is_test_file("tests/test_auth.py"));
        assert!(is_test_file("app/auth_test.py"));
        assert!(!is_test_file("app/auth.py"));
    }

    #[test]
    fn is_test_file_java_csharp() {
        assert!(is_test_file("src/UserServiceTest.java"));
        assert!(is_test_file("src/UserServiceTests.java"));
        assert!(is_test_file("src/UserServiceTest.cs"));
        assert!(!is_test_file("src/UserService.java"));
    }

    #[test]
    fn is_test_file_scala_groovy() {
        assert!(is_test_file("src/AuthSpec.scala"));
        assert!(is_test_file("src/AuthTest.scala"));
        assert!(is_test_file("src/AuthSpec.groovy"));
        assert!(!is_test_file("src/Auth.scala"));
    }

    #[test]
    fn is_test_file_rust() {
        assert!(is_test_file("src/parser.test.rs"));
        assert!(is_test_file("tests/integration.rs"));
        assert!(!is_test_file("src/parser.rs"));
    }

    #[test]
    fn is_test_file_elixir_dart() {
        assert!(is_test_file("test/auth_test.exs"));
        assert!(is_test_file("test/widget_test.dart"));
        assert!(!is_test_file("lib/auth.ex"));
    }

    #[test]
    fn is_test_file_kotlin_swift_php_ruby() {
        assert!(is_test_file("src/GreeterTest.kt"));
        assert!(is_test_file("Tests/AuthTests.swift"));
        assert!(is_test_file("tests/UserTest.php"));
        assert!(is_test_file("spec/user_spec.rb"));
        assert!(is_test_file("test/user_test.rb"));
        assert!(!is_test_file("src/Greeter.kt"));
    }

    #[test]
    fn is_test_file_tests_dir_segment() {
        assert!(is_test_file("a/tests/b/anything.xyz"));
        assert!(is_test_file("__tests__/anything.xyz"));
        // A directory merely *containing* "test" is not a match.
        assert!(!is_test_file("src/contests/match.go"));
        assert!(!is_test_file("src/latest/match.go"));
    }

    #[test]
    fn is_test_file_windows_separators() {
        assert!(is_test_file("src\\__tests__\\foo.ts"));
        assert!(is_test_file("pkg\\api\\users_test.go"));
    }
}

/// nw-291 follow-up: a program entry that the path gate refused.
#[cfg(test)]
mod go_main_gate_tests {
    use super::*;

    /// Go's rule is `func main()` in `package main`; `cmd/` and `main.go` are
    /// conventions, not the language. `testdata/go/simple.go` holds
    /// `package main; func main()` and was refused by both halves of the old
    /// gate — then scored HIGH-confidence dead code on the Go lowercase-name
    /// convention, making the single most confident row in the list the one
    /// symbol in the file that certainly is not dead.
    #[test]
    fn a_go_main_is_an_entry_point_whatever_the_file_is_called() {
        for path in [
            "testdata/go/simple.go",
            "cmd/server/main.go",
            "internal/app/run.go",
        ] {
            assert_eq!(
                detect_entry_point("main", path, "function", None, "go"),
                Some(EntryPointKind::Main),
                "{path}"
            );
        }
    }

    /// WHERE ELSE: widening the gate must not widen it to another language's
    /// `main`, each of which has its own rule.
    #[test]
    fn the_widened_gate_is_scoped_to_go_files() {
        assert_eq!(
            detect_entry_point("main", "src/helpers.py", "function", None, "go"),
            None,
            "a non-.go path must not be treated as a Go program entry"
        );
    }
}
