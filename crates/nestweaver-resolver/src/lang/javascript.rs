use std::collections::HashSet;

use crate::util::parent_dir;
use crate::workspace::{
    TsconfigAlias, WorkspaceContext, WorkspacePackage, extract_package_name,
    resolve_emitted_extension, try_resolve_with_extensions,
};

/// Resolve a JavaScript/TypeScript import specifier to a file path.
///
/// For relative imports (starting with `.` or `..`):
///   - Try exact path
///   - Try with .js, .ts, .tsx, .jsx extensions, then .mts, .cts, .mjs, .cjs
///   - Try as directory index: /index.js, /index.ts, /index.tsx, /index.jsx,
///     then /index.mts, /index.cts, /index.mjs, /index.cjs
///
/// For non-relative imports (bare specifiers):
///   - Try tsconfig path aliases (e.g., `@/utils` -> `src/utils`)
///   - Try workspace package resolution (e.g., `@myorg/shared` -> `packages/shared/src/index.ts`)
///   - Otherwise return None (external package)
pub fn resolve_import(
    from_file: &str,
    specifier: &str,
    known_files: &HashSet<&str>,
    workspace_ctx: &WorkspaceContext,
) -> Option<String> {
    if specifier.starts_with('.') {
        return resolve_relative(from_file, specifier, known_files);
    }

    if specifier.starts_with('#') {
        return resolve_package_import(from_file, specifier, known_files, workspace_ctx);
    }

    // Non-relative: try tsconfig path aliases first
    if let Some(resolved) = resolve_tsconfig_alias(specifier, known_files, &workspace_ctx.aliases) {
        return Some(resolved);
    }

    // Try workspace package resolution
    if let Some(resolved) =
        resolve_workspace_package(specifier, known_files, &workspace_ctx.packages)
    {
        return Some(resolved);
    }

    // External package — cannot resolve
    None
}

fn resolve_package_import(
    from_file: &str,
    specifier: &str,
    known_files: &HashSet<&str>,
    workspace_ctx: &WorkspaceContext,
) -> Option<String> {
    let package = workspace_ctx
        .package_imports
        .iter()
        .filter(|package| {
            package.directory.is_empty()
                || from_file.starts_with(&format!("{}/", package.directory))
        })
        .max_by_key(|package| package.directory.len())?;
    let exact = package.entries.iter().find(|(key, _)| key == specifier);
    let target = if let Some((_, value)) = exact {
        package_import_target(value)?
    } else {
        package
            .entries
            .iter()
            .filter_map(|(key, value)| {
                let (prefix, suffix) = key.split_once('*')?;
                if key.matches('*').count() != 1 {
                    return None;
                }
                let rest = specifier.strip_prefix(prefix)?.strip_suffix(suffix)?;
                Some((
                    (prefix.len(), suffix.len()),
                    package_import_target(value)?.replace('*', rest),
                ))
            })
            .max_by_key(|(specificity, _)| *specificity)
            .map(|(_, value)| value)?
    };
    if !target.starts_with("./") || target.split('/').any(|part| part == "..") {
        return None;
    }
    let path = if package.directory.is_empty() {
        target.trim_start_matches("./").to_string()
    } else {
        format!("{}/{}", package.directory, target.trim_start_matches("./"))
    };
    try_resolve_with_extensions(&path, known_files)
}

fn package_import_target(value: &serde_json::Value) -> Option<String> {
    if let Some(target) = value.as_str() {
        return Some(target.to_string());
    }
    let object = value.as_object()?;
    ["node", "import", "default"]
        .iter()
        .find_map(|condition| object.get(*condition).and_then(package_import_target))
}

/// Resolve a relative import specifier.
fn resolve_relative(
    from_file: &str,
    specifier: &str,
    known_files: &HashSet<&str>,
) -> Option<String> {
    let base_dir = parent_dir(from_file);
    let joined = join_path(base_dir, specifier);
    let normalized = normalize_path(&joined);

    // Try exact path
    if known_files.contains(&normalized.as_str()) {
        return Some(normalized);
    }

    // Try with extensions
    for ext in &[".js", ".ts", ".tsx", ".jsx", ".mts", ".cts", ".mjs", ".cjs"] {
        let candidate = format!("{normalized}{ext}");
        if known_files.contains(&candidate.as_str()) {
            return Some(candidate);
        }
    }

    // Try as directory index (nw-113: module-format indexes too)
    for ext in &[
        "/index.js",
        "/index.ts",
        "/index.tsx",
        "/index.jsx",
        "/index.mts",
        "/index.cts",
        "/index.mjs",
        "/index.cjs",
    ] {
        let candidate = format!("{normalized}{ext}");
        if known_files.contains(&candidate.as_str()) {
            return Some(candidate);
        }
    }

    // nw-323 (defect B): the specifier may carry the EMITTED extension while
    // the file on disk is the TypeScript source. Both ladders above only
    // append, so `../money.js` probed `money.js.ts` and never `money.ts`.
    // Tried last, so a repo that genuinely ships `money.js` still wins.
    resolve_emitted_extension(&normalized, known_files)
}

/// Resolve a specifier against tsconfig path aliases.
fn resolve_tsconfig_alias(
    specifier: &str,
    known_files: &HashSet<&str>,
    aliases: &[TsconfigAlias],
) -> Option<String> {
    for alias in aliases {
        if let Some(rest) = specifier.strip_prefix(&alias.prefix) {
            let rewritten = format!("{}{}", alias.target, rest);
            if let Some(resolved) = try_resolve_with_extensions(&rewritten, known_files) {
                return Some(resolved);
            }
        }
    }
    None
}

/// Resolve a bare specifier against workspace packages.
fn resolve_workspace_package(
    specifier: &str,
    known_files: &HashSet<&str>,
    packages: &[WorkspacePackage],
) -> Option<String> {
    let pkg_name = extract_package_name(specifier);
    let pkg = packages.iter().find(|p| p.name == pkg_name)?;

    // If the specifier has a subpath beyond the package name, try to resolve it
    let subpath = if specifier.len() > pkg_name.len() {
        // Strip the leading / from the subpath
        &specifier[pkg_name.len() + 1..]
    } else {
        ""
    };

    if !subpath.is_empty() {
        // Try resolving the subpath within the package directory
        let candidate = format!("{}/{}", pkg.directory, subpath);
        if let Some(resolved) = try_resolve_with_extensions(&candidate, known_files) {
            return Some(resolved);
        }
        // Also try under src/
        let candidate = format!("{}/src/{}", pkg.directory, subpath);
        if let Some(resolved) = try_resolve_with_extensions(&candidate, known_files) {
            return Some(resolved);
        }
    }

    // Try common entry points for the package root
    let entry_suffixes = [
        "src/index.ts",
        "src/index.tsx",
        "src/index.js",
        "src/index.jsx",
        "index.ts",
        "index.tsx",
        "index.js",
        "index.jsx",
        "src/main.ts",
        "src/main.js",
        "lib/index.ts",
        "lib/index.js",
    ];

    for suffix in &entry_suffixes {
        let candidate = format!("{}/{suffix}", pkg.directory);
        if known_files.contains(&candidate.as_str()) {
            return Some(candidate);
        }
    }

    None
}

fn join_path(base: &str, rel: &str) -> String {
    if base.is_empty() {
        rel.to_string()
    } else {
        format!("{base}/{rel}")
    }
}

/// Normalize path components, resolving `.` and `..` segments.
fn normalize_path(path: &str) -> String {
    let mut parts: Vec<&str> = Vec::new();
    for segment in path.split('/') {
        match segment {
            "." | "" => {}
            ".." => {
                parts.pop();
            }
            s => parts.push(s),
        }
    }
    parts.join("/")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn empty_ctx() -> WorkspaceContext {
        WorkspaceContext::default()
    }

    fn set<'a>(files: &[&'a str]) -> HashSet<&'a str> {
        files.iter().copied().collect()
    }

    // ── Relative imports ──────────────────────────────────────────────────

    #[test]
    fn resolves_relative_import_js() {
        let known = set(&["src/helper.js", "src/index.js"]);
        let result = resolve_import("src/main.js", "./helper", &known, &empty_ctx());
        assert_eq!(result, Some("src/helper.js".to_string()));
    }

    #[test]
    fn resolves_relative_import_ts() {
        let known = set(&["src/utils.ts"]);
        let result = resolve_import("src/main.ts", "./utils", &known, &empty_ctx());
        assert_eq!(result, Some("src/utils.ts".to_string()));
    }

    /// nw-113 final review Minor 6: a module-format barrel.
    #[test]
    fn resolves_module_format_barrel_import() {
        for index in ["index.mts", "index.cts", "index.mjs", "index.cjs"] {
            let file = format!("src/utils/{index}");
            let known = set(&[file.as_str()]);
            let result = resolve_import("src/main.mjs", "./utils", &known, &empty_ctx());
            assert_eq!(result, Some(file.clone()), "{index}");
        }
    }

    #[test]
    fn resolves_barrel_import_js() {
        let known = set(&["src/utils/index.js", "src/utils/helper.js"]);
        let result = resolve_import("src/main.js", "./utils", &known, &empty_ctx());
        assert_eq!(result, Some("src/utils/index.js".to_string()));
    }

    #[test]
    fn resolves_parent_dir_import() {
        let known = set(&["src/shared.ts", "src/components/Button.tsx"]);
        let result = resolve_import(
            "src/components/Button.tsx",
            "../shared",
            &known,
            &empty_ctx(),
        );
        assert_eq!(result, Some("src/shared.ts".to_string()));
    }

    #[test]
    fn non_relative_import_returns_none_without_context() {
        let known = set(&["node_modules/lodash/index.js"]);
        let result = resolve_import("src/main.js", "lodash", &known, &empty_ctx());
        assert_eq!(result, None);
    }

    #[test]
    fn resolves_package_json_imports_exact_patterns_and_conditions() {
        let known = set(&[
            "src/index.js",
            "src/utils/text.js",
            "src/node/other.js",
            "src/special/bar.js",
        ]);
        let ctx = WorkspaceContext {
            package_imports: vec![crate::workspace::PackageImports {
                directory: String::new(),
                entries: vec![
                    ("#exact".into(), serde_json::json!("./src/index.js")),
                    (
                        "#utils/*".into(),
                        serde_json::json!({"node": "./src/utils/*.js", "default": "./missing/*.js"}),
                    ),
                    (
                        "#utils/foo*".into(),
                        serde_json::json!("./src/special/*.js"),
                    ),
                    (
                        "#other/*".into(),
                        serde_json::json!({"default": "./src/node/*.js"}),
                    ),
                ],
            }],
            ..Default::default()
        };
        assert_eq!(
            resolve_import("src/index.js", "#exact", &known, &ctx),
            Some("src/index.js".into())
        );
        assert_eq!(
            resolve_import("src/index.js", "#utils/text", &known, &ctx),
            Some("src/utils/text.js".into())
        );
        assert_eq!(
            resolve_import("src/index.js", "#utils/foobar", &known, &ctx),
            Some("src/special/bar.js".into())
        );
        assert_eq!(
            resolve_import("src/index.js", "#other/other", &known, &ctx),
            Some("src/node/other.js".into())
        );
        assert_eq!(
            resolve_import("src/index.js", "#utils/missing", &known, &ctx),
            None
        );
    }

    #[test]
    fn package_import_exact_null_and_nearest_empty_scope_block_fallbacks() {
        let known = set(&["src/utils/foo.js", "packages/inner/src/utils/foo.js"]);
        let ctx = WorkspaceContext {
            aliases: vec![TsconfigAlias {
                prefix: "#utils/".into(),
                target: "src/utils/".into(),
            }],
            package_imports: vec![
                crate::workspace::PackageImports {
                    directory: String::new(),
                    entries: vec![
                        ("#utils/*".into(), serde_json::json!("./src/utils/*.js")),
                        ("#utils/foo".into(), serde_json::Value::Null),
                    ],
                },
                crate::workspace::PackageImports {
                    directory: "packages/inner".into(),
                    entries: vec![],
                },
            ],
            ..Default::default()
        };
        assert_eq!(
            resolve_import("src/index.js", "#utils/foo", &known, &ctx),
            None
        );
        assert_eq!(
            resolve_import("packages/inner/src/index.js", "#utils/foo", &known, &ctx),
            None
        );
    }

    #[test]
    fn unknown_file_returns_none() {
        let known: HashSet<&str> = HashSet::new();
        let result = resolve_import("src/main.js", "./missing", &known, &empty_ctx());
        assert_eq!(result, None);
    }

    // ── tsconfig alias resolution ─────────────────────────────────────────

    #[test]
    fn resolves_tsconfig_alias() {
        let known = set(&["src/utils/helpers.ts"]);
        let ctx = WorkspaceContext {
            packages: vec![],
            aliases: vec![TsconfigAlias {
                prefix: "@/".to_string(),
                target: "src/".to_string(),
            }],
            ..Default::default()
        };
        let result = resolve_import("src/main.ts", "@/utils/helpers", &known, &ctx);
        assert_eq!(result, Some("src/utils/helpers.ts".to_string()));
    }

    #[test]
    fn resolves_tsconfig_alias_to_directory_index() {
        let known = set(&["src/utils/index.ts"]);
        let ctx = WorkspaceContext {
            packages: vec![],
            aliases: vec![TsconfigAlias {
                prefix: "@/".to_string(),
                target: "src/".to_string(),
            }],
            ..Default::default()
        };
        let result = resolve_import("src/main.ts", "@/utils", &known, &ctx);
        assert_eq!(result, Some("src/utils/index.ts".to_string()));
    }

    #[test]
    fn resolves_tilde_alias() {
        let known = set(&["lib/core.ts"]);
        let ctx = WorkspaceContext {
            packages: vec![],
            aliases: vec![TsconfigAlias {
                prefix: "~/".to_string(),
                target: "lib/".to_string(),
            }],
            ..Default::default()
        };
        let result = resolve_import("src/main.ts", "~/core", &known, &ctx);
        assert_eq!(result, Some("lib/core.ts".to_string()));
    }

    #[test]
    fn alias_not_matching_returns_none() {
        let known = set(&["src/utils.ts"]);
        let ctx = WorkspaceContext {
            packages: vec![],
            aliases: vec![TsconfigAlias {
                prefix: "@/".to_string(),
                target: "src/".to_string(),
            }],
            ..Default::default()
        };
        let result = resolve_import("src/main.ts", "lodash", &known, &ctx);
        assert_eq!(result, None);
    }

    // ── Workspace package resolution ──────────────────────────────────────

    #[test]
    fn resolves_workspace_package_to_entry() {
        let known = set(&[
            "packages/shared/src/index.ts",
            "packages/shared/src/utils.ts",
            "apps/web/src/main.ts",
        ]);
        let ctx = WorkspaceContext {
            packages: vec![WorkspacePackage {
                name: "@myorg/shared".to_string(),
                directory: "packages/shared".to_string(),
            }],
            aliases: vec![],
            ..Default::default()
        };
        let result = resolve_import("apps/web/src/main.ts", "@myorg/shared", &known, &ctx);
        assert_eq!(result, Some("packages/shared/src/index.ts".to_string()));
    }

    #[test]
    fn resolves_workspace_package_with_subpath() {
        let known = set(&[
            "packages/shared/src/index.ts",
            "packages/shared/src/utils.ts",
        ]);
        let ctx = WorkspaceContext {
            packages: vec![WorkspacePackage {
                name: "@myorg/shared".to_string(),
                directory: "packages/shared".to_string(),
            }],
            aliases: vec![],
            ..Default::default()
        };
        let result = resolve_import(
            "apps/web/src/main.ts",
            "@myorg/shared/src/utils",
            &known,
            &ctx,
        );
        assert_eq!(result, Some("packages/shared/src/utils.ts".to_string()));
    }

    #[test]
    fn resolves_unscoped_workspace_package() {
        let known = set(&["packages/utils/index.ts"]);
        let ctx = WorkspaceContext {
            packages: vec![WorkspacePackage {
                name: "my-utils".to_string(),
                directory: "packages/utils".to_string(),
            }],
            aliases: vec![],
            ..Default::default()
        };
        let result = resolve_import("apps/web/src/main.ts", "my-utils", &known, &ctx);
        assert_eq!(result, Some("packages/utils/index.ts".to_string()));
    }

    #[test]
    fn workspace_package_not_found_returns_none() {
        let known = set(&["packages/shared/src/index.ts"]);
        let ctx = WorkspaceContext {
            packages: vec![WorkspacePackage {
                name: "@myorg/shared".to_string(),
                directory: "packages/shared".to_string(),
            }],
            aliases: vec![],
            ..Default::default()
        };
        let result = resolve_import("apps/web/src/main.ts", "@myorg/other", &known, &ctx);
        assert_eq!(result, None);
    }

    // ── Combined: alias + workspace ───────────────────────────────────────

    #[test]
    fn alias_takes_priority_over_workspace() {
        // When both alias and workspace could match, alias wins
        let known = set(&["src/shared/index.ts", "packages/shared/src/index.ts"]);
        let ctx = WorkspaceContext {
            packages: vec![WorkspacePackage {
                name: "@/shared".to_string(),
                directory: "packages/shared".to_string(),
            }],
            aliases: vec![TsconfigAlias {
                prefix: "@/".to_string(),
                target: "src/".to_string(),
            }],
            ..Default::default()
        };
        let result = resolve_import("apps/web/main.ts", "@/shared", &known, &ctx);
        // Alias resolves "@/shared" -> "src/shared" -> "src/shared/index.ts"
        assert_eq!(result, Some("src/shared/index.ts".to_string()));
    }
    // ── nw-323 defect B: `.js` specifiers pointing at `.ts` sources ───────

    #[test]
    fn resolves_js_specifier_to_ts_source() {
        // TypeScript ESM (module: node16/nodenext) requires the EMITTED ".js"
        // extension in the specifier while the source on disk is ".ts".
        // 1109 of 1112 relative imports in coyote-measurement/server look like
        // this. `resolve_relative` APPENDS extensions, so `../money.js` probed
        // `money.js.ts` and never found `money.ts`.
        let known = set(&["src/common/money.ts", "src/common/__tests__/money.test.ts"]);
        let result = resolve_import(
            "src/common/__tests__/money.test.ts",
            "../money.js",
            &known,
            &empty_ctx(),
        );
        assert_eq!(result, Some("src/common/money.ts".to_string()));
    }

    #[test]
    fn resolves_js_specifier_to_ts_directory_index() {
        let known = set(&["src/common/errors/index.ts"]);
        let result = resolve_import(
            "src/modules/discrepancies/services/discrepancy-service.ts",
            "../../../common/errors/index.js",
            &known,
            &empty_ctx(),
        );
        assert_eq!(result, Some("src/common/errors/index.ts".to_string()));
    }

    /// nw-113 item 16: an extensionless specifier reaches a `.mts`, `.cts`,
    /// `.mjs` or `.cjs` module, after the classic extensions.
    #[test]
    fn extensionless_specifiers_reach_module_format_files() {
        let known = set(&[
            "src/a.mts",
            "src/b.cts",
            "src/c.mjs",
            "src/d.cjs",
            "src/e.ts",
            "src/e.mts",
        ]);
        for (specifier, expected) in [
            ("./a", "src/a.mts"),
            ("./b", "src/b.cts"),
            ("./c", "src/c.mjs"),
            ("./d", "src/d.cjs"),
            ("./c.mjs", "src/c.mjs"),
            ("./e", "src/e.ts"),
        ] {
            assert_eq!(
                resolve_import("src/main.ts", specifier, &known, &empty_ctx()),
                Some(expected.to_string()),
                "{specifier}"
            );
        }
        assert_eq!(
            crate::workspace::try_resolve_with_extensions("src/a", &known),
            Some("src/a.mts".to_string())
        );
    }

    #[test]
    fn resolves_mjs_and_cjs_specifiers_to_their_typescript_sources() {
        // Where else does this property hold? Every emitted-extension form
        // node16/nodenext accepts, not just `.js`.
        let known = set(&["src/a.mts", "src/b.cts", "src/c.tsx"]);
        assert_eq!(
            resolve_import("src/main.ts", "./a.mjs", &known, &empty_ctx()),
            Some("src/a.mts".to_string())
        );
        assert_eq!(
            resolve_import("src/main.ts", "./b.cjs", &known, &empty_ctx()),
            Some("src/b.cts".to_string())
        );
        assert_eq!(
            resolve_import("src/main.ts", "./c.jsx", &known, &empty_ctx()),
            Some("src/c.tsx".to_string())
        );
    }

    #[test]
    fn a_real_js_file_still_wins_over_its_ts_rewrite() {
        // Regression guard: the rewrite is a FALLBACK. A repo that really does
        // ship `money.js` next to an unrelated `money.ts` must keep resolving
        // the specifier it literally wrote.
        let known = set(&["src/money.js", "src/money.ts"]);
        assert_eq!(
            resolve_import("src/main.js", "./money.js", &known, &empty_ctx()),
            Some("src/money.js".to_string())
        );
    }

    #[test]
    fn resolves_extensionless_specifier_unchanged() {
        // Regression guard: the .js -> .ts rewrite must not disturb the
        // extensionless path that already works.
        let known = set(&["src/utils.ts"]);
        assert_eq!(
            resolve_import("src/main.ts", "./utils", &known, &empty_ctx()),
            Some("src/utils.ts".to_string())
        );
    }

    #[test]
    fn an_aliased_js_specifier_also_reaches_its_ts_source() {
        // Where else does this property hold? The tsconfig-alias path resolves
        // through `try_resolve_with_extensions`, a different ladder, so the
        // rewrite has to reach that one too.
        let known = set(&["src/common/money.ts"]);
        let ctx = WorkspaceContext {
            packages: vec![],
            aliases: vec![TsconfigAlias {
                prefix: "@/".to_string(),
                target: "src/".to_string(),
            }],
            ..Default::default()
        };
        assert_eq!(
            resolve_import("src/main.ts", "@/common/money.js", &known, &ctx),
            Some("src/common/money.ts".to_string())
        );
    }
}
