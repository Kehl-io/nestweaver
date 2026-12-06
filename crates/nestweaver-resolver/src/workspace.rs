//! Monorepo workspace package detection and tsconfig path alias resolution.
//!
//! Discovers workspace packages from:
//! - npm/yarn: `"workspaces"` field in root `package.json`
//! - pnpm: `packages` field in `pnpm-workspace.yaml`
//!
//! Parses tsconfig path aliases from:
//! - `tsconfig.json`, `tsconfig.app.json`, `tsconfig.base.json`

use std::collections::{HashMap, HashSet};
use std::path::Path;

/// A workspace package discovered from package.json workspaces or pnpm-workspace.yaml.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkspacePackage {
    /// The npm package name (e.g., `@myorg/shared`).
    pub name: String,
    /// Repo-relative directory (e.g., `packages/shared`).
    pub directory: String,
}

/// A tsconfig path alias mapping (e.g., `@/*` -> `src/*`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TsconfigAlias {
    /// The import prefix to match (e.g., `@/`).
    pub prefix: String,
    /// The target path prefix to substitute (e.g., `src/`).
    pub target: String,
}

/// A package.json private-import map, scoped to its package directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PackageImports {
    pub directory: String,
    pub entries: Vec<(String, serde_json::Value)>,
}

/// A Go module rooted inside the repository.
///
/// Go import paths name a module path followed by a package directory
/// relative to that module's root, so `example.com/app/internal/calc` under
/// `module example.com/app` is the directory `internal/calc`. Without the
/// module path an import cannot be mapped onto the repository at all.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GoModule {
    /// The module path from `go.mod` (`example.com/app`), or the path a local
    /// `replace` directive maps onto a directory in the repository.
    pub path: String,
    /// Repo-relative module root directory (`""` for the repository root).
    pub directory: String,
}

/// Context for resolving monorepo imports, loaded once per indexing run.
#[derive(Debug, Clone, Default)]
pub struct WorkspaceContext {
    pub packages: Vec<WorkspacePackage>,
    pub aliases: Vec<TsconfigAlias>,
    pub package_imports: Vec<PackageImports>,
    /// Go modules declared by the root `go.mod`, the `go.work` `use` list and
    /// local `replace` directives.
    pub go_modules: Vec<GoModule>,
    /// Root Cargo library crate name, when its manifest proves a conventional library.
    pub rust_root_library: Option<String>,
}

impl WorkspaceContext {
    /// Returns true when no supported workspace resolution context is present.
    pub fn is_empty(&self) -> bool {
        self.packages.is_empty()
            && self.aliases.is_empty()
            && self.package_imports.is_empty()
            && self.go_modules.is_empty()
            && self.rust_root_library.is_none()
    }
}

/// Discover workspace packages and tsconfig aliases from a repo root.
///
/// This is the main entry point. It reads the filesystem to discover
/// monorepo layout and path alias configuration.
pub fn discover_workspace_context(repo_path: &Path) -> WorkspaceContext {
    let packages = discover_workspace_packages(repo_path);
    let aliases = load_tsconfig_aliases(repo_path);
    let mut manifests = Vec::new();
    collect_package_json_paths(repo_path, repo_path, &mut manifests, 0);
    let go_modules = discover_go_modules_with(
        &|rel: &Path| std::fs::read_to_string(repo_path.join(rel)),
        &[],
    );
    let package_imports = load_package_imports(&manifests, &|rel| {
        std::fs::read_to_string(repo_path.join(rel))
    });
    WorkspaceContext {
        packages,
        aliases,
        package_imports,
        go_modules,
        rust_root_library: std::fs::read_to_string(repo_path.join("Cargo.toml"))
            .ok()
            .and_then(|s| root_cargo_library_name(&s)),
    }
}

fn collect_package_json_paths(
    repo_path: &Path,
    directory: &Path,
    manifests: &mut Vec<std::path::PathBuf>,
    depth: usize,
) {
    if depth > MAX_PACKAGE_RECURSION_DEPTH {
        return;
    }
    let manifest = directory.join("package.json");
    if manifest.is_file()
        && let Ok(relative) = manifest.strip_prefix(repo_path)
    {
        manifests.push(relative.to_path_buf());
    }
    if let Ok(entries) = std::fs::read_dir(directory) {
        for entry in entries.flatten() {
            if entry.file_type().is_ok_and(|kind| kind.is_dir())
                && !entry
                    .file_name()
                    .to_str()
                    .is_some_and(|name| SKIP_DIRS.contains(&name))
            {
                collect_package_json_paths(repo_path, &entry.path(), manifests, depth + 1);
            }
        }
    }
}

/// Discover workspace context using a content reader function.
///
/// Unlike [`discover_workspace_context`], this works with bare git repos
/// by reading files through the provided `read_file` callback instead of
/// direct filesystem access. The callback takes a repo-relative path and
/// returns `Ok(contents)` or an error.
///
/// Note: workspace *glob expansion* (e.g. `packages/*`) requires directory
/// listing which is not available through the reader; only the root-level
/// package.json workspaces/tsconfig aliases are discovered. This is
/// sufficient for the common case where the root package.json explicitly
/// names workspace directories.
pub fn discover_workspace_context_with<F>(read_file: F) -> WorkspaceContext
where
    F: Fn(&Path) -> Result<String, std::io::Error>,
{
    discover_workspace_context_with_files(&[], read_file)
}

/// Discover manifests from the reader's policy-filtered repository inventory.
/// This works for working trees and bare Git readers without filesystem access.
pub fn discover_workspace_context_with_files<F>(
    files: &[std::path::PathBuf],
    read_file: F,
) -> WorkspaceContext
where
    F: Fn(&Path) -> Result<String, std::io::Error>,
{
    discover_workspace_context_with_files_for_languages(files, read_file, true, false)
}

/// Read only the configuration families needed by the indexed languages.
pub fn discover_workspace_context_with_files_for_languages<F>(
    files: &[std::path::PathBuf],
    read_file: F,
    include_standard: bool,
    include_rust: bool,
) -> WorkspaceContext
where
    F: Fn(&Path) -> Result<String, std::io::Error>,
{
    let packages = if include_standard {
        discover_workspace_packages_with(&read_file)
    } else {
        Vec::new()
    };
    let aliases = if include_standard {
        load_tsconfig_aliases_with(&read_file)
    } else {
        Vec::new()
    };
    let package_imports = if include_standard {
        let mut manifests: Vec<_> = files
            .iter()
            .filter(|path| path.file_name().is_some_and(|name| name == "package.json"))
            .cloned()
            .collect();
        if !manifests
            .iter()
            .any(|path| path == Path::new("package.json"))
        {
            manifests.push(Path::new("package.json").to_path_buf());
        }
        load_package_imports(&manifests, &read_file)
    } else {
        Vec::new()
    };
    let go_modules = if include_standard {
        discover_go_modules_with(&read_file, files)
    } else {
        Vec::new()
    };
    WorkspaceContext {
        packages,
        aliases,
        package_imports,
        go_modules,
        rust_root_library: include_rust
            .then(|| read_file(Path::new("Cargo.toml")).ok())
            .flatten()
            .and_then(|s| root_cargo_library_name(&s)),
    }
}

fn load_package_imports<F>(paths: &[std::path::PathBuf], read_file: &F) -> Vec<PackageImports>
where
    F: Fn(&Path) -> Result<String, std::io::Error>,
{
    paths
        .iter()
        .filter_map(|path| {
            let contents = read_file(path).ok()?;
            let json: serde_json::Value = serde_json::from_str(&contents).ok()?;
            let entries = json
                .get("imports")
                .and_then(serde_json::Value::as_object)
                .map(|object| {
                    object
                        .iter()
                        .map(|(key, value)| (key.clone(), value.clone()))
                        .collect()
                })
                .unwrap_or_default();
            let directory = path
                .parent()
                .unwrap_or(Path::new(""))
                .to_string_lossy()
                .trim_matches('/')
                .to_string();
            Some(PackageImports { directory, entries })
        })
        .collect()
}

fn root_cargo_library_name(source: &str) -> Option<String> {
    let manifest: toml::Value = toml::from_str(source).ok()?;
    let package = manifest.get("package")?.as_table()?;
    let lib = match manifest.get("lib") {
        Some(lib) => Some(lib.as_table()?),
        None => None,
    };
    if lib.is_none() && package.get("autolib").and_then(toml::Value::as_bool) == Some(false) {
        return None;
    }
    if let Some(path) = lib.and_then(|lib| lib.get("path"))
        && path.as_str()? != "src/lib.rs"
    {
        return None;
    }
    let name = match lib.and_then(|lib| lib.get("name")) {
        Some(name) => name.as_str()?,
        None => package.get("name")?.as_str()?,
    };
    Some(name.replace('-', "_"))
}

/// Discover the Go modules rooted in the repository.
///
/// Reads the root `go.mod`, every directory a root `go.work` names in `use`
/// (each with its own `go.mod`), and every `replace` directive in those files
/// whose target is a path inside the repository, plus nested `go.mod` files
/// in the reader-provided inventory.
///
/// The result is sorted longest module path first, so a nested module wins
/// over the module that encloses it.
fn discover_go_modules_with<F>(read_file: &F, files: &[std::path::PathBuf]) -> Vec<GoModule>
where
    F: Fn(&Path) -> Result<String, std::io::Error>,
{
    let mut modules: Vec<GoModule> = Vec::new();
    let mut module_dirs = vec![String::new()];
    for path in files {
        if path.file_name().is_some_and(|name| name == "go.mod")
            && let Some(parent) = path.parent()
            && let Some(dir) = normalize_repo_dir("", &parent.to_string_lossy())
            && !module_dirs.contains(&dir)
        {
            module_dirs.push(dir);
        }
    }
    if let Ok(work) = read_file(Path::new("go.work")) {
        for (directive, args) in go_mod_directives(&work) {
            if directive == "use"
                && let Some(dir) = args.first().and_then(|dir| normalize_repo_dir("", dir))
                && !module_dirs.contains(&dir)
            {
                module_dirs.push(dir);
            }
        }
        collect_go_replaces("", &work, &mut modules);
    }
    for dir in &module_dirs {
        let go_mod = if dir.is_empty() {
            "go.mod".to_string()
        } else {
            format!("{dir}/go.mod")
        };
        let Ok(contents) = read_file(Path::new(&go_mod)) else {
            continue;
        };
        for (directive, args) in go_mod_directives(&contents) {
            if directive == "module"
                && let Some(path) = args.first()
            {
                modules.push(GoModule {
                    path: path.clone(),
                    directory: dir.clone(),
                });
            }
        }
        collect_go_replaces(dir, &contents, &mut modules);
    }
    modules.sort_by(|a, b| {
        b.path
            .len()
            .cmp(&a.path.len())
            .then_with(|| a.path.cmp(&b.path))
            .then_with(|| a.directory.cmp(&b.directory))
    });
    modules.dedup_by(|a, b| a.path == b.path);
    modules
}

/// `replace old => ./local` directives whose target is inside the repository.
fn collect_go_replaces(base_dir: &str, contents: &str, modules: &mut Vec<GoModule>) {
    for (directive, args) in go_mod_directives(contents) {
        if directive != "replace" {
            continue;
        }
        let Some(arrow) = args.iter().position(|arg| arg == "=>") else {
            continue;
        };
        let (Some(old), Some(target)) = (args.first(), args.get(arrow + 1)) else {
            continue;
        };
        // Only a filesystem path (`./x`, `../x`) names a local directory; a
        // module path target is another module, not a repository directory.
        if !(target.starts_with("./") || target.starts_with("../") || target == ".") {
            continue;
        }
        if let Some(directory) = normalize_repo_dir(base_dir, target) {
            modules.push(GoModule {
                path: old.clone(),
                directory,
            });
        }
    }
}

/// Repo-relative form of `rel` joined onto `base_dir`, or `None` when it
/// escapes the repository root.
fn normalize_repo_dir(base_dir: &str, rel: &str) -> Option<String> {
    let mut parts: Vec<&str> = base_dir.split('/').filter(|p| !p.is_empty()).collect();
    for part in rel.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop()?;
            }
            other => parts.push(other),
        }
    }
    Some(parts.join("/"))
}

/// The `(directive, arguments)` lines of a `go.mod` / `go.work` file, with
/// parenthesised blocks expanded and `//` comments and quotes removed.
fn go_mod_directives(contents: &str) -> Vec<(String, Vec<String>)> {
    let mut out = Vec::new();
    let mut block: Option<String> = None;
    for line in contents.lines() {
        let line = line.split("//").next().unwrap_or("").trim();
        if line.is_empty() {
            continue;
        }
        let words: Vec<String> = line
            .split_whitespace()
            .map(|word| word.trim_matches(|c| c == '"' || c == '`').to_string())
            .collect();
        if block.is_some() && line == ")" {
            block = None;
            continue;
        }
        if let Some(directive) = &block {
            out.push((directive.clone(), words));
            continue;
        }
        let Some((directive, rest)) = words.split_first() else {
            continue;
        };
        if rest.first().map(String::as_str) == Some("(") {
            block = Some(directive.clone());
            continue;
        }
        out.push((directive.clone(), rest.to_vec()));
    }
    out
}

/// Discover workspace packages using a content reader function.
///
/// Reads `package.json` via the callback. Cannot expand glob patterns
/// (that requires directory listing), so only explicit workspace paths
/// are resolved.
fn discover_workspace_packages_with<F>(read_file: &F) -> Vec<WorkspacePackage>
where
    F: Fn(&Path) -> Result<String, std::io::Error>,
{
    let mut packages = Vec::new();

    // Try npm/yarn workspaces from root package.json
    if let Ok(contents) = read_file(Path::new("package.json"))
        && let Ok(root) = serde_json::from_str::<serde_json::Value>(&contents)
        && let Some(globs) = extract_workspace_globs(&root)
    {
        // For bare repos we can't list directories, but we can try
        // reading package.json from explicitly named (non-glob) paths.
        for glob in &globs {
            let clean = glob.trim_end_matches('/');
            if clean.contains('*') {
                // Skip glob patterns — can't enumerate without directory listing.
                continue;
            }
            let pkg_json_rel = format!("{clean}/package.json");
            if let Ok(pkg_contents) = read_file(Path::new(&pkg_json_rel))
                && let Ok(parsed) = serde_json::from_str::<serde_json::Value>(&pkg_contents)
                && let Some(name) = parsed.get("name").and_then(|v| v.as_str())
            {
                packages.push(WorkspacePackage {
                    name: name.to_string(),
                    directory: clean.to_string(),
                });
            }
        }
    }

    // Try pnpm-workspace.yaml
    if packages.is_empty()
        && let Ok(contents) = read_file(Path::new("pnpm-workspace.yaml"))
        && let Ok(yaml) = serde_yaml::from_str::<serde_json::Value>(&contents)
        && let Some(pkgs) = yaml.get("packages").and_then(|v| v.as_array())
    {
        for v in pkgs {
            if let Some(path) = v.as_str() {
                let clean = path.trim_end_matches('/');
                if clean.contains('*') {
                    continue;
                }
                let pkg_json_rel = format!("{clean}/package.json");
                if let Ok(pkg_contents) = read_file(Path::new(&pkg_json_rel))
                    && let Ok(parsed) = serde_json::from_str::<serde_json::Value>(&pkg_contents)
                    && let Some(name) = parsed.get("name").and_then(|v| v.as_str())
                {
                    packages.push(WorkspacePackage {
                        name: name.to_string(),
                        directory: clean.to_string(),
                    });
                }
            }
        }
    }

    packages
}

/// Load tsconfig aliases using a content reader function.
fn load_tsconfig_aliases_with<F>(read_file: &F) -> Vec<TsconfigAlias>
where
    F: Fn(&Path) -> Result<String, std::io::Error>,
{
    let candidates = ["tsconfig.json", "tsconfig.app.json", "tsconfig.base.json"];

    for candidate in &candidates {
        if let Ok(contents) = read_file(Path::new(candidate)) {
            let stripped = strip_json_comments(&contents);
            if let Ok(parsed) = serde_json::from_str::<serde_json::Value>(&stripped) {
                let mut aliases = extract_tsconfig_aliases(&parsed, "");

                // Follow `extends` chain (one level deep for safety)
                if aliases.is_empty()
                    && let Some(extends) = parsed.get("extends").and_then(|v| v.as_str())
                {
                    // Resolve relative to the tsconfig's directory (which is
                    // the repo root for top-level configs).
                    let base_rel = Path::new(candidate)
                        .parent()
                        .unwrap_or(Path::new(""))
                        .join(extends);
                    if let Ok(base_contents) = read_file(&base_rel) {
                        let base_stripped = strip_json_comments(&base_contents);
                        if let Ok(base_parsed) =
                            serde_json::from_str::<serde_json::Value>(&base_stripped)
                        {
                            let base_url = parsed
                                .get("compilerOptions")
                                .and_then(|co| co.get("baseUrl"))
                                .and_then(|v| v.as_str())
                                .unwrap_or("");
                            aliases = extract_tsconfig_aliases(&base_parsed, base_url);
                        }
                    }
                }

                if !aliases.is_empty() {
                    return aliases;
                }
            }
        }
    }

    Vec::new()
}

/// Discover workspace packages from the repo root.
///
/// Checks npm/yarn workspaces in `package.json` and pnpm `pnpm-workspace.yaml`.
pub fn discover_workspace_packages(repo_path: &Path) -> Vec<WorkspacePackage> {
    let mut packages = Vec::new();

    // Try npm/yarn workspaces from root package.json
    let pkg_json_path = repo_path.join("package.json");
    if let Ok(contents) = std::fs::read_to_string(&pkg_json_path)
        && let Ok(root) = serde_json::from_str::<serde_json::Value>(&contents)
        && let Some(globs) = extract_workspace_globs(&root)
    {
        expand_workspace_globs(repo_path, &globs, &mut packages);
    }

    // Try pnpm-workspace.yaml
    if packages.is_empty() {
        let pnpm_path = repo_path.join("pnpm-workspace.yaml");
        if let Ok(contents) = std::fs::read_to_string(&pnpm_path)
            && let Ok(yaml) = serde_yaml::from_str::<serde_json::Value>(&contents)
            && let Some(pkgs) = yaml.get("packages").and_then(|v| v.as_array())
        {
            let globs: Vec<String> = pkgs
                .iter()
                .filter_map(|v| v.as_str().map(|s| s.to_string()))
                .collect();
            expand_workspace_globs(repo_path, &globs, &mut packages);
        }
    }

    packages
}

/// Extract workspace glob patterns from a root package.json value.
fn extract_workspace_globs(root: &serde_json::Value) -> Option<Vec<String>> {
    let workspaces = root.get("workspaces")?;

    // npm/yarn format: "workspaces": ["packages/*"]
    if let Some(arr) = workspaces.as_array() {
        let globs: Vec<String> = arr
            .iter()
            .filter_map(|v| v.as_str().map(|s| s.to_string()))
            .collect();
        if !globs.is_empty() {
            return Some(globs);
        }
    }

    // yarn v2+ format: "workspaces": { "packages": ["packages/*"] }
    if let Some(obj) = workspaces.as_object()
        && let Some(pkgs) = obj.get("packages").and_then(|v| v.as_array())
    {
        let globs: Vec<String> = pkgs
            .iter()
            .filter_map(|v| v.as_str().map(|s| s.to_string()))
            .collect();
        if !globs.is_empty() {
            return Some(globs);
        }
    }

    None
}

/// Expand workspace glob patterns (e.g., `packages/*`) to concrete packages.
///
/// For each glob pattern, finds directories containing a `package.json` and
/// reads the package name from it.
fn expand_workspace_globs(
    repo_path: &Path,
    globs: &[String],
    packages: &mut Vec<WorkspacePackage>,
) {
    for glob in globs {
        // Handle simple glob patterns like "packages/*" or "apps/*"
        // by finding the parent directory and listing its children.
        let clean = glob.trim_end_matches('/');

        if let Some(parent) = clean.strip_suffix("/*") {
            // e.g., "packages/*" -> list all dirs under "packages/"
            let search_dir = repo_path.join(parent);
            if let Ok(entries) = std::fs::read_dir(&search_dir) {
                for entry in entries.flatten() {
                    if entry.file_type().is_ok_and(|ft| ft.is_dir()) {
                        let dir_path = entry.path();
                        let pkg_json = dir_path.join("package.json");
                        if let Some(pkg) = read_package_name(&pkg_json) {
                            let rel_dir = dir_path
                                .strip_prefix(repo_path)
                                .unwrap_or(&dir_path)
                                .to_string_lossy()
                                .replace('\\', "/");
                            packages.push(WorkspacePackage {
                                name: pkg,
                                directory: rel_dir,
                            });
                        }
                    }
                }
            }
        } else if let Some(parent) = clean.strip_suffix("/**") {
            // e.g., "packages/**" -> recurse into subdirectories
            let search_dir = repo_path.join(parent);
            collect_packages_recursive(repo_path, &search_dir, packages, 0);
        } else {
            // Exact path, e.g., "tools/cli"
            let dir_path = repo_path.join(clean);
            let pkg_json = dir_path.join("package.json");
            if let Some(pkg) = read_package_name(&pkg_json) {
                let rel_dir = dir_path
                    .strip_prefix(repo_path)
                    .unwrap_or(&dir_path)
                    .to_string_lossy()
                    .replace('\\', "/");
                packages.push(WorkspacePackage {
                    name: pkg,
                    directory: rel_dir,
                });
            }
        }
    }
}

/// Maximum recursion depth for workspace package discovery. Prevents
/// runaway traversal in deeply nested or symlinked directory trees.
const MAX_PACKAGE_RECURSION_DEPTH: usize = 10;

/// Directories that are never useful for workspace PACKAGE DISCOVERY.
///
/// nw-325 asked whether this should be unified with `index::SKIP_DIRS`. It
/// should NOT, and it is not the same kind of thing. This list bounds a search
/// for `package.json` manifests, not the set of files that enter the graph:
/// missing a manifest degrades alias resolution, it does not silently remove
/// source from the index. Widening it to the 33-entry code list would slow
/// discovery for no benefit; narrowing the code list to these five would
/// re-admit the bundle noise that list exists to keep out.
const SKIP_DIRS: &[&str] = &["node_modules", ".git", "target", "build", "dist"];

/// Recursively collect packages from a directory tree.
fn collect_packages_recursive(
    repo_path: &Path,
    dir: &Path,
    packages: &mut Vec<WorkspacePackage>,
    depth: usize,
) {
    if depth >= MAX_PACKAGE_RECURSION_DEPTH {
        return;
    }
    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.flatten() {
            if entry.file_type().is_ok_and(|ft| ft.is_dir()) {
                let dir_path = entry.path();
                // Skip well-known non-source directories
                if dir_path
                    .file_name()
                    .is_some_and(|n| SKIP_DIRS.iter().any(|&s| n == s))
                {
                    continue;
                }
                let pkg_json = dir_path.join("package.json");
                if let Some(pkg) = read_package_name(&pkg_json) {
                    let rel_dir = dir_path
                        .strip_prefix(repo_path)
                        .unwrap_or(&dir_path)
                        .to_string_lossy()
                        .replace('\\', "/");
                    packages.push(WorkspacePackage {
                        name: pkg,
                        directory: rel_dir,
                    });
                }
                // Continue recursing even if this dir has a package.json
                // (nested workspaces)
                collect_packages_recursive(repo_path, &dir_path, packages, depth + 1);
            }
        }
    }
}

/// Read the "name" field from a package.json file.
fn read_package_name(pkg_json_path: &Path) -> Option<String> {
    let contents = std::fs::read_to_string(pkg_json_path).ok()?;
    let parsed: serde_json::Value = serde_json::from_str(&contents).ok()?;
    parsed
        .get("name")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
}

/// Load tsconfig path aliases from the repo root.
///
/// Tries the following tsconfig files in order:
/// - `tsconfig.json`
/// - `tsconfig.app.json`
/// - `tsconfig.base.json`
///
/// Handles JSON with comments (strips `//` line comments and `/* */` block comments).
pub fn load_tsconfig_aliases(repo_path: &Path) -> Vec<TsconfigAlias> {
    let candidates = ["tsconfig.json", "tsconfig.app.json", "tsconfig.base.json"];

    for candidate in &candidates {
        let tsconfig_path = repo_path.join(candidate);
        if let Ok(contents) = std::fs::read_to_string(&tsconfig_path) {
            let stripped = strip_json_comments(&contents);
            if let Ok(parsed) = serde_json::from_str::<serde_json::Value>(&stripped) {
                let mut aliases = extract_tsconfig_aliases(&parsed, "");

                // Follow `extends` chain (one level deep for safety)
                if aliases.is_empty()
                    && let Some(extends) = parsed.get("extends").and_then(|v| v.as_str())
                {
                    let base_path = tsconfig_path.parent().unwrap_or(repo_path).join(extends);
                    if let Ok(base_contents) = std::fs::read_to_string(&base_path) {
                        let base_stripped = strip_json_comments(&base_contents);
                        if let Ok(base_parsed) =
                            serde_json::from_str::<serde_json::Value>(&base_stripped)
                        {
                            let base_url = parsed
                                .get("compilerOptions")
                                .and_then(|co| co.get("baseUrl"))
                                .and_then(|v| v.as_str())
                                .unwrap_or("");
                            aliases = extract_tsconfig_aliases(&base_parsed, base_url);
                        }
                    }
                }

                if !aliases.is_empty() {
                    return aliases;
                }
            }
        }
    }

    Vec::new()
}

/// Extract path aliases from a parsed tsconfig JSON value.
fn extract_tsconfig_aliases(
    parsed: &serde_json::Value,
    override_base_url: &str,
) -> Vec<TsconfigAlias> {
    let compiler_options = match parsed.get("compilerOptions") {
        Some(co) => co,
        None => return Vec::new(),
    };

    let base_url = if override_base_url.is_empty() {
        compiler_options
            .get("baseUrl")
            .and_then(|v| v.as_str())
            .unwrap_or(".")
    } else {
        override_base_url
    };

    let paths = match compiler_options.get("paths").and_then(|v| v.as_object()) {
        Some(p) => p,
        None => return Vec::new(),
    };

    let mut aliases = Vec::new();

    for (pattern, targets) in paths {
        let targets = match targets.as_array() {
            Some(arr) => arr,
            None => continue,
        };

        // Only handle wildcard patterns: "@/*" -> ["src/*"]
        if let Some(prefix) = pattern.strip_suffix('*') {
            for target in targets {
                if let Some(target_str) = target.as_str()
                    && let Some(target_prefix) = target_str.strip_suffix('*')
                {
                    // nw-323 (defect A): the `./` strip used to live in the
                    // `else` branch only, so the DEFAULT `npm create vite` +
                    // shadcn shape -- `"baseUrl": "."` with
                    // `"paths": {"@/*": ["./src/*"]}` -- kept its `./` prefix
                    // and produced the target `"./src/"`. `known_files` holds
                    // repo-relative paths with no `./`, so a pure string
                    // lookup could never match and all 2207 `@/…` imports in
                    // coyote-measurement/client resolved to nothing.
                    //
                    // Every existing alias test wrote `["src/*"]` without the
                    // `./`, and the one test that used `["./*"]` set
                    // `"baseUrl": "src"` -- which takes the branch that
                    // already trimmed. The production combination was untested.
                    let target_prefix = target_prefix.trim_start_matches("./");
                    // Resolve the target relative to baseUrl
                    let resolved_target = if base_url == "." || base_url.is_empty() {
                        target_prefix.to_string()
                    } else {
                        let base = base_url.trim_end_matches('/');
                        if target_prefix.is_empty() {
                            format!("{base}/")
                        } else {
                            format!("{base}/{target_prefix}")
                        }
                    };

                    aliases.push(TsconfigAlias {
                        prefix: prefix.to_string(),
                        target: resolved_target,
                    });
                    // Only use the first target for each pattern
                    break;
                }
            }
        }
    }

    aliases
}

/// Strip JSON comments from a string.
///
/// Handles both `//` line comments and `/* */` block comments.
/// Preserves string contents (doesn't strip inside quoted strings).
fn strip_json_comments(input: &str) -> String {
    let mut output = String::with_capacity(input.len());
    let chars: Vec<char> = input.chars().collect();
    let len = chars.len();
    let mut i = 0;

    while i < len {
        // Check for strings — preserve them as-is
        if chars[i] == '"' {
            output.push(chars[i]);
            i += 1;
            while i < len && chars[i] != '"' {
                if chars[i] == '\\' && i + 1 < len {
                    output.push(chars[i]);
                    output.push(chars[i + 1]);
                    i += 2;
                } else {
                    output.push(chars[i]);
                    i += 1;
                }
            }
            if i < len {
                output.push(chars[i]); // closing quote
                i += 1;
            }
            continue;
        }

        // Check for line comments
        if chars[i] == '/' && i + 1 < len && chars[i + 1] == '/' {
            // Skip until end of line
            i += 2;
            while i < len && chars[i] != '\n' {
                i += 1;
            }
            continue;
        }

        // Check for block comments
        if chars[i] == '/' && i + 1 < len && chars[i + 1] == '*' {
            i += 2;
            while i + 1 < len && !(chars[i] == '*' && chars[i + 1] == '/') {
                i += 1;
            }
            if i + 1 < len {
                i += 2; // skip */
            }
            continue;
        }

        output.push(chars[i]);
        i += 1;
    }

    output
}

/// Extract the package name from a bare import specifier.
///
/// - `@scope/name/path` -> `@scope/name`
/// - `@scope/name` -> `@scope/name`
/// - `lodash/fp` -> `lodash`
/// - `lodash` -> `lodash`
pub fn extract_package_name(specifier: &str) -> &str {
    if let Some(rest) = specifier.strip_prefix('@') {
        // Scoped package: @scope/name[/path]
        if let Some(slash_pos) = rest.find('/') {
            let after_scope = &rest[slash_pos + 1..];
            if let Some(second_slash) = after_scope.find('/') {
                // @scope/name/subpath -> @scope/name
                &specifier[..1 + slash_pos + 1 + second_slash]
            } else {
                // @scope/name (no subpath)
                specifier
            }
        } else {
            // Just @scope with no name — unusual but return as-is
            specifier
        }
    } else {
        // Unscoped package: name[/path]
        match specifier.find('/') {
            Some(pos) => &specifier[..pos],
            None => specifier,
        }
    }
}

/// Try to resolve a path against known files, attempting various extensions.
///
/// This is similar to Node.js module resolution: tries exact, then with
/// `.ts`, `.tsx`, `.js`, `.jsx` extensions (then the module-format
/// `.mts`, `.cts`, `.mjs`, `.cjs`), then as a directory index in the same
/// extensions.
pub fn try_resolve_with_extensions(path: &str, known_files: &HashSet<&str>) -> Option<String> {
    // nw-323 (defect A, belt and braces): `known_files` never carries a
    // leading `./`, so the lookup must not depend on every caller having
    // stripped it. A mangled alias target reached here as `./src/…` and
    // silently missed.
    let path = path.trim_start_matches("./");

    // Try exact
    if known_files.contains(path) {
        return Some(path.to_string());
    }

    // Try with extensions
    for ext in &[".ts", ".tsx", ".js", ".jsx", ".mts", ".cts", ".mjs", ".cjs"] {
        let candidate = format!("{path}{ext}");
        if known_files.contains(&candidate.as_str()) {
            return Some(candidate);
        }
    }

    // Try as directory index (nw-113: module-format indexes too)
    for suffix in &[
        "/index.ts",
        "/index.tsx",
        "/index.js",
        "/index.jsx",
        "/index.mts",
        "/index.cts",
        "/index.mjs",
        "/index.cjs",
    ] {
        let candidate = format!("{path}{suffix}");
        if known_files.contains(&candidate.as_str()) {
            return Some(candidate);
        }
    }

    // nw-323 (defect B): the aliased form of the emitted-extension rewrite.
    // `@/common/money.js` must reach `src/common/money.ts` exactly as
    // `../money.js` must -- same defect, second ladder.
    resolve_emitted_extension(path, known_files)
}

/// Source extensions TypeScript emits each JS extension from, in preference
/// order. The literal extension is kept last so a repo that really does ship
/// the `.js` file still resolves to it.
const EMITTED_EXTENSION_SOURCES: &[(&str, &[&str])] = &[
    (".js", &[".ts", ".tsx", ".js", ".jsx"]),
    (".jsx", &[".tsx", ".jsx"]),
    (".mjs", &[".mts", ".mjs"]),
    (".cjs", &[".cts", ".cjs"]),
];

/// Resolve a specifier written with the EMITTED extension against the SOURCE
/// file on disk.
///
/// nw-323 (defect B). TypeScript's `node16`/`nodenext` resolution REQUIRES
/// authors to write the emitted `.js` extension while the file on disk is
/// `.ts`. Both resolution ladders in this crate only ever APPENDED extensions,
/// so `./money.js` probed `money.js.ts` and `money.js/index.ts` and never
/// `money.ts` -- killing 1109 of 1112 relative imports in one real server repo.
///
/// Returns `None` for a specifier that does not end in an emitted extension,
/// so this is purely a fallback after the literal ladders have missed.
pub fn resolve_emitted_extension(path: &str, known_files: &HashSet<&str>) -> Option<String> {
    for (emitted, sources) in EMITTED_EXTENSION_SOURCES {
        let Some(stem) = path.strip_suffix(emitted) else {
            continue;
        };
        for source_ext in *sources {
            let candidate = format!("{stem}{source_ext}");
            if known_files.contains(candidate.as_str()) {
                return Some(candidate);
            }
        }
        // `./errors/index.js` where the directory itself is the module.
        for source_ext in *sources {
            let candidate = format!("{stem}/index{source_ext}");
            if known_files.contains(candidate.as_str()) {
                return Some(candidate);
            }
        }
        return None;
    }
    None
}

/// Build a lookup from package name to workspace package for efficient resolution.
pub fn build_package_lookup(packages: &[WorkspacePackage]) -> HashMap<&str, &WorkspacePackage> {
    packages.iter().map(|p| (p.name.as_str(), p)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    // ── Go modules ────────────────────────────────────────────────────────

    fn go_reader(
        files: &'static [(&'static str, &'static str)],
    ) -> impl Fn(&Path) -> Result<String, std::io::Error> {
        move |path: &Path| {
            files
                .iter()
                .find(|(name, _)| Path::new(name) == path)
                .map(|(_, contents)| contents.to_string())
                .ok_or_else(|| std::io::Error::from(std::io::ErrorKind::NotFound))
        }
    }

    #[test]
    fn go_mod_module_path_is_discovered() {
        let ctx = discover_workspace_context_with(go_reader(&[(
            "go.mod",
            "// comment\nmodule example.com/go1 // trailing\n\ngo 1.21\n",
        )]));
        assert_eq!(
            ctx.go_modules,
            vec![GoModule {
                path: "example.com/go1".into(),
                directory: String::new(),
            }]
        );
    }

    #[test]
    fn go_work_and_local_replaces_add_modules_longest_first() {
        let ctx = discover_workspace_context_with(go_reader(&[
            ("go.work", "go 1.22\n\nuse (\n\t.\n\t./tools/gen\n)\n"),
            (
                "go.mod",
                "module \"example.com/app\"\n\nreplace (\n\texample.com/lib => ./third_party/lib\n\texample.com/remote => example.com/fork v1.0.0\n\texample.com/escape => ../outside\n)\n",
            ),
            ("tools/gen/go.mod", "module example.com/app/tools/gen\n"),
        ]));
        assert_eq!(
            ctx.go_modules,
            vec![
                GoModule {
                    path: "example.com/app/tools/gen".into(),
                    directory: "tools/gen".into(),
                },
                GoModule {
                    path: "example.com/app".into(),
                    directory: String::new(),
                },
                GoModule {
                    path: "example.com/lib".into(),
                    directory: "third_party/lib".into(),
                },
            ]
        );
    }

    #[test]
    fn inventory_discovers_unlisted_nested_go_module_without_root_manifest() {
        let files = vec![std::path::PathBuf::from("tools/worker/go.mod")];
        let ctx = discover_workspace_context_with_files(
            &files,
            go_reader(&[("tools/worker/go.mod", "module example.test/worker\n")]),
        );
        assert_eq!(
            ctx.go_modules,
            vec![GoModule {
                path: "example.test/worker".into(),
                directory: "tools/worker".into()
            }]
        );
        let excluded = discover_workspace_context_with_files(
            &[],
            go_reader(&[("tools/worker/go.mod", "module example.test/worker\n")]),
        );
        assert!(
            excluded.go_modules.is_empty(),
            "unlisted manifests must not bypass reader exclusions"
        );
    }

    #[test]
    fn no_go_mod_means_no_go_modules() {
        let ctx = discover_workspace_context_with(go_reader(&[]));
        assert!(ctx.go_modules.is_empty());
    }

    // ── extract_package_name ──────────────────────────────────────────────

    #[test]
    fn extract_scoped_package() {
        assert_eq!(extract_package_name("@myorg/shared"), "@myorg/shared");
    }

    #[test]
    fn extract_scoped_package_with_subpath() {
        assert_eq!(extract_package_name("@myorg/shared/utils"), "@myorg/shared");
    }

    #[test]
    fn extract_unscoped_package() {
        assert_eq!(extract_package_name("lodash"), "lodash");
    }

    #[test]
    fn extract_unscoped_package_with_subpath() {
        assert_eq!(extract_package_name("lodash/fp"), "lodash");
    }

    // ── strip_json_comments ───────────────────────────────────────────────

    #[test]
    fn strip_line_comments() {
        let input = r#"{
  // This is a comment
  "key": "value"
}"#;
        let stripped = strip_json_comments(input);
        assert!(!stripped.contains("// This"));
        assert!(stripped.contains("\"key\""));
    }

    #[test]
    fn strip_block_comments() {
        let input = r#"{
  /* block comment */
  "key": "value"
}"#;
        let stripped = strip_json_comments(input);
        assert!(!stripped.contains("block comment"));
        assert!(stripped.contains("\"key\""));
    }

    #[test]
    fn preserves_strings_with_slashes() {
        let input = r#"{"url": "https://example.com"}"#;
        let stripped = strip_json_comments(input);
        assert_eq!(stripped, input);
    }

    // ── extract_tsconfig_aliases ──────────────────────────────────────────

    #[test]
    fn extracts_path_alias() {
        let tsconfig: serde_json::Value = serde_json::from_str(
            r#"{
                "compilerOptions": {
                    "baseUrl": ".",
                    "paths": {
                        "@/*": ["src/*"]
                    }
                }
            }"#,
        )
        .unwrap();

        let aliases = extract_tsconfig_aliases(&tsconfig, "");
        assert_eq!(aliases.len(), 1);
        assert_eq!(aliases[0].prefix, "@/");
        assert_eq!(aliases[0].target, "src/");
    }

    #[test]
    fn extracts_multiple_aliases() {
        let tsconfig: serde_json::Value = serde_json::from_str(
            r#"{
                "compilerOptions": {
                    "baseUrl": ".",
                    "paths": {
                        "@/*": ["src/*"],
                        "~/*": ["lib/*"]
                    }
                }
            }"#,
        )
        .unwrap();

        let aliases = extract_tsconfig_aliases(&tsconfig, "");
        assert_eq!(aliases.len(), 2);
    }

    #[test]
    fn handles_base_url_in_alias() {
        let tsconfig: serde_json::Value = serde_json::from_str(
            r#"{
                "compilerOptions": {
                    "baseUrl": "src",
                    "paths": {
                        "@/*": ["./*"]
                    }
                }
            }"#,
        )
        .unwrap();

        let aliases = extract_tsconfig_aliases(&tsconfig, "");
        assert_eq!(aliases.len(), 1);
        assert_eq!(aliases[0].prefix, "@/");
        assert_eq!(aliases[0].target, "src/");
    }

    // ── extract_workspace_globs ───────────────────────────────────────────

    #[test]
    fn extracts_npm_workspace_globs() {
        let pkg: serde_json::Value =
            serde_json::from_str(r#"{"workspaces": ["packages/*", "apps/*"]}"#).unwrap();
        let globs = extract_workspace_globs(&pkg).unwrap();
        assert_eq!(globs, vec!["packages/*", "apps/*"]);
    }

    #[test]
    fn extracts_yarn_v2_workspace_globs() {
        let pkg: serde_json::Value =
            serde_json::from_str(r#"{"workspaces": {"packages": ["packages/*"]}}"#).unwrap();
        let globs = extract_workspace_globs(&pkg).unwrap();
        assert_eq!(globs, vec!["packages/*"]);
    }

    #[test]
    fn no_workspace_field_returns_none() {
        let pkg: serde_json::Value = serde_json::from_str(r#"{"name": "foo"}"#).unwrap();
        assert!(extract_workspace_globs(&pkg).is_none());
    }

    // ── try_resolve_with_extensions ───────────────────────────────────────

    fn set<'a>(files: &[&'a str]) -> HashSet<&'a str> {
        files.iter().copied().collect()
    }

    #[test]
    fn resolves_exact() {
        let known = set(&["src/utils.ts"]);
        assert_eq!(
            try_resolve_with_extensions("src/utils.ts", &known),
            Some("src/utils.ts".to_string())
        );
    }

    #[test]
    fn resolves_with_ts_extension() {
        let known = set(&["src/utils.ts"]);
        assert_eq!(
            try_resolve_with_extensions("src/utils", &known),
            Some("src/utils.ts".to_string())
        );
    }

    /// nw-113 final review Minor 6: a module-format directory index.
    #[test]
    fn resolves_module_format_directory_index() {
        for index in ["index.mts", "index.cts", "index.mjs", "index.cjs"] {
            let file = format!("src/utils/{index}");
            let known = set(&[file.as_str()]);
            assert_eq!(
                try_resolve_with_extensions("src/utils", &known),
                Some(file.clone()),
                "{index}"
            );
        }
    }

    #[test]
    fn resolves_directory_index() {
        let known = set(&["src/utils/index.ts"]);
        assert_eq!(
            try_resolve_with_extensions("src/utils", &known),
            Some("src/utils/index.ts".to_string())
        );
    }

    // ── filesystem-based tests ────────────────────────────────────────────

    #[test]
    fn discover_packages_from_npm_workspaces() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();

        // Write root package.json with workspaces
        std::fs::write(
            root.join("package.json"),
            r#"{"workspaces": ["packages/*"]}"#,
        )
        .unwrap();

        // Create packages/shared with package.json
        let pkg_dir = root.join("packages").join("shared");
        std::fs::create_dir_all(&pkg_dir).unwrap();
        std::fs::write(pkg_dir.join("package.json"), r#"{"name": "@myorg/shared"}"#).unwrap();

        // Create packages/ui with package.json
        let ui_dir = root.join("packages").join("ui");
        std::fs::create_dir_all(&ui_dir).unwrap();
        std::fs::write(ui_dir.join("package.json"), r#"{"name": "@myorg/ui"}"#).unwrap();

        let packages = discover_workspace_packages(root);
        assert_eq!(packages.len(), 2);

        let names: Vec<&str> = packages.iter().map(|p| p.name.as_str()).collect();
        assert!(names.contains(&"@myorg/shared"));
        assert!(names.contains(&"@myorg/ui"));
    }

    #[test]
    fn discover_packages_from_pnpm() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();

        // Write pnpm-workspace.yaml
        std::fs::write(
            root.join("pnpm-workspace.yaml"),
            "packages:\n  - 'packages/*'\n",
        )
        .unwrap();

        // Create packages/lib with package.json
        let lib_dir = root.join("packages").join("lib");
        std::fs::create_dir_all(&lib_dir).unwrap();
        std::fs::write(lib_dir.join("package.json"), r#"{"name": "my-lib"}"#).unwrap();

        let packages = discover_workspace_packages(root);
        assert_eq!(packages.len(), 1);
        assert_eq!(packages[0].name, "my-lib");
    }

    #[test]
    fn load_tsconfig_from_file() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();

        std::fs::write(
            root.join("tsconfig.json"),
            r#"{
                // This is a comment
                "compilerOptions": {
                    "baseUrl": ".",
                    "paths": {
                        "@/*": ["src/*"]
                    }
                }
            }"#,
        )
        .unwrap();

        let aliases = load_tsconfig_aliases(root);
        assert_eq!(aliases.len(), 1);
        assert_eq!(aliases[0].prefix, "@/");
        assert_eq!(aliases[0].target, "src/");
    }

    #[test]
    fn load_tsconfig_follows_extends() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();

        // tsconfig.json extends tsconfig.base.json but has no paths itself
        std::fs::write(
            root.join("tsconfig.json"),
            r#"{"extends": "./tsconfig.base.json", "compilerOptions": {}}"#,
        )
        .unwrap();

        std::fs::write(
            root.join("tsconfig.base.json"),
            r#"{
                "compilerOptions": {
                    "baseUrl": ".",
                    "paths": {
                        "~/*": ["lib/*"]
                    }
                }
            }"#,
        )
        .unwrap();

        let aliases = load_tsconfig_aliases(root);
        assert_eq!(aliases.len(), 1);
        assert_eq!(aliases[0].prefix, "~/");
        assert_eq!(aliases[0].target, "lib/");
    }

    #[test]
    fn discover_full_workspace_context() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();

        // package.json with workspaces
        std::fs::write(
            root.join("package.json"),
            r#"{"workspaces": ["packages/*"]}"#,
        )
        .unwrap();

        let pkg_dir = root.join("packages").join("core");
        std::fs::create_dir_all(&pkg_dir).unwrap();
        std::fs::write(pkg_dir.join("package.json"), r#"{"name": "@app/core"}"#).unwrap();

        // tsconfig with path alias
        std::fs::write(
            root.join("tsconfig.json"),
            r#"{"compilerOptions": {"paths": {"@/*": ["src/*"]}}}"#,
        )
        .unwrap();

        let ctx = discover_workspace_context(root);
        assert_eq!(ctx.packages.len(), 1);
        assert_eq!(ctx.packages[0].name, "@app/core");
        assert_eq!(ctx.aliases.len(), 1);
        assert_eq!(ctx.aliases[0].prefix, "@/");
    }
    // ── nw-323 defect A: a "./src/*" path target under baseUrl "." ────────

    #[test]
    fn dot_slash_path_target_is_normalised_to_repo_relative() {
        // The default `npm create vite` + shadcn layout: a solution-style root
        // tsconfig that only holds `references`, and the real `paths` in
        // tsconfig.app.json written with a leading "./". 2207 client imports in
        // coyote-measurement depend on this shape.
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();

        std::fs::write(
            root.join("tsconfig.json"),
            r#"{"files": [], "references": [{"path": "./tsconfig.app.json"},
                                            {"path": "./tsconfig.node.json"}]}"#,
        )
        .unwrap();
        std::fs::write(
            root.join("tsconfig.app.json"),
            r#"{
                "compilerOptions": {
                    "baseUrl": ".",
                    "paths": { "@/*": ["./src/*"] }
                },
                "include": ["src"]
            }"#,
        )
        .unwrap();

        let aliases = load_tsconfig_aliases(root);
        assert_eq!(
            aliases,
            vec![TsconfigAlias {
                prefix: "@/".to_string(),
                target: "src/".to_string()
            }],
            "a \"./src/*\" target must normalise to the repo-relative \"src/\"; \
             known_files are stored without a leading \"./\""
        );

        // End-to-end: the alias must actually reach the file.
        let known: HashSet<&str> = ["src/stores/auth-store.ts"].into_iter().collect();
        let ctx = WorkspaceContext {
            packages: vec![],
            aliases,
            ..Default::default()
        };
        assert_eq!(
            crate::lang::javascript::resolve_import(
                "src/providers/query-provider.tsx",
                "@/stores/auth-store",
                &known,
                &ctx,
            ),
            Some("src/stores/auth-store.ts".to_string()),
            "nw-323: `@/stores/auth-store` must resolve"
        );
    }

    #[test]
    fn a_bare_dot_slash_target_normalises_to_the_repo_root() {
        // Where else does this property hold? The same `./`-prefixed target
        // with no directory, and a target under a non-"." baseUrl (which
        // already trimmed) must both stay repo-relative.
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(
            root.join("tsconfig.json"),
            r#"{"compilerOptions": {"baseUrl": ".", "paths": {"~/*": ["./*"]}}}"#,
        )
        .unwrap();
        let aliases = load_tsconfig_aliases(root);
        assert_eq!(
            aliases,
            vec![TsconfigAlias {
                prefix: "~/".to_string(),
                target: String::new()
            }]
        );
    }

    #[test]
    fn try_resolve_with_extensions_normalises_a_dot_slash_path() {
        // Belt and braces: known_files never carry a leading "./", so the
        // lookup itself must not depend on the caller having stripped it.
        let known: HashSet<&str> = ["src/stores/auth-store.ts"].into_iter().collect();
        assert_eq!(
            try_resolve_with_extensions("./src/stores/auth-store", &known),
            Some("src/stores/auth-store.ts".to_string())
        );
    }
}

#[cfg(test)]
mod rust_manifest_tests {
    use super::*;
    #[test]
    fn cargo_manifest_is_read_only_when_rust_is_requested() {
        let calls = std::cell::RefCell::new(Vec::new());
        let read = |path: &Path| {
            calls.borrow_mut().push(path.to_path_buf());
            if path == Path::new("Cargo.toml") {
                Ok("[package]\nname='package'\n[lib]\nname='actual_library'\n".to_string())
            } else {
                Err(std::io::ErrorKind::NotFound.into())
            }
        };
        let absent = discover_workspace_context_with_files_for_languages(&[], read, true, false);
        assert_eq!(absent.rust_root_library, None);
        assert!(
            !calls
                .borrow()
                .iter()
                .any(|path| path == Path::new("Cargo.toml"))
        );
        calls.borrow_mut().clear();
        let present = discover_workspace_context_with_files_for_languages(&[], read, false, true);
        assert_eq!(present.rust_root_library.as_deref(), Some("actual_library"));
        assert_eq!(&*calls.borrow(), &[std::path::PathBuf::from("Cargo.toml")]);
    }

    #[test]
    fn library_name_requires_valid_conventional_manifest() {
        assert_eq!(
            root_cargo_library_name("[package]\nname='my-package'\n"),
            Some("my_package".into())
        );
        assert_eq!(
            root_cargo_library_name("[package]\nname='my-package'\n[lib]\nname='actual_library'\n"),
            Some("actual_library".into())
        );
        assert_eq!(
            root_cargo_library_name("[package]\nname='my-package'\n[lib]\npath='custom.rs'\n"),
            None
        );
        assert_eq!(
            root_cargo_library_name("[package]\nname='my-package'\nautolib=false\n"),
            None
        );
        assert_eq!(root_cargo_library_name("[workspace]\nmembers=[]\n"), None);
    }
}
