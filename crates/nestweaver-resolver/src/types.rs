use std::collections::HashMap;
use std::collections::HashSet;

use nestweaver_parser::RawSymbol;
use nestweaver_schema::{Language, ResolvedType, SymbolKind};

use crate::type_extractors::{
    BindingSource, TypeBinding, TypeNameParts, extract_bindings, extract_self_bindings,
};

/// A variable binding key: (variable_name, line_number).
type BindingKey = (String, u32);
type ScopedBindingKey = (String, usize, usize, usize);

/// An assignment pair: (target_key, source_key).
type Assignment = (BindingKey, BindingKey);

/// Tier 1: Infer types from constructor calls.
/// When a Call reference resolves to a Class symbol, the call site's variable
/// has the type of that class.
pub fn infer_constructor_types(
    files: &[(String, Vec<RawSymbol>)],
    resolved_calls: &[(String, String)], // (call_name, target_symbol_name)
) -> HashMap<String, ResolvedType> {
    let mut type_map = HashMap::new();

    let class_names: HashSet<&str> = files
        .iter()
        .flat_map(|(_, syms)| syms.iter())
        .filter(|s| matches!(s.kind, SymbolKind::Class | SymbolKind::Enum))
        .map(|s| s.name.as_str())
        .collect();

    for (call_site_id, target_name) in resolved_calls {
        if class_names.contains(target_name.as_str()) {
            type_map.insert(
                call_site_id.clone(),
                ResolvedType {
                    type_name: target_name.clone(),
                    resolution_tier: 1,
                    confidence: 0.85,
                },
            );
        }
    }

    type_map
}

/// Tier 2: Propagate types through assignment chains using fixpoint iteration.
/// Each iteration propagates known types to untyped targets.
/// Confidence decays by 0.05 per iteration.
/// Capped at `max_iterations` to prevent pathological cases.
pub fn propagate_types(
    initial_types: &mut HashMap<String, ResolvedType>,
    assignments: &[(String, String)], // (target_var_id, source_var_id)
    max_iterations: usize,
) -> usize {
    let mut iterations = 0;
    loop {
        let mut changed = false;
        for (target, source) in assignments {
            if !initial_types.contains_key(target)
                && let Some(source_type) = initial_types.get(source).cloned()
            {
                let confidence = source_type.confidence * 0.95;
                initial_types.insert(
                    target.clone(),
                    ResolvedType {
                        type_name: source_type.type_name,
                        resolution_tier: 2,
                        confidence,
                    },
                );
                changed = true;
            }
        }
        iterations += 1;
        if !changed || iterations >= max_iterations {
            break;
        }
    }
    iterations
}

/// Only a concrete slice of a named (optionally pointer) type is inferred.
/// Arrays, nested slices, maps, generic and interface elements remain unknown.
pub(crate) fn go_slice_element(type_name: &str) -> Option<String> {
    let rest = type_name
        .trim()
        .strip_prefix('[')?
        .trim_start()
        .strip_prefix(']')?
        .trim();
    let element = rest.strip_prefix('*').unwrap_or(rest).trim();
    let mut parts = element.split('.');
    let valid_name = |name: &str| {
        let mut chars = name.chars();
        chars
            .next()
            .is_some_and(|ch| ch.is_alphabetic() || ch == '_')
            && chars.all(|ch| ch.is_alphanumeric() || ch == '_')
    };
    if !parts.next().is_some_and(valid_name) {
        return None;
    }
    if let Some(name) = parts.next()
        && !valid_name(name)
    {
        return None;
    }
    parts.next().is_none().then(|| element.to_string())
}

/// Per-file type environment: maps (variable_name, scope_line) → type_name.
/// Built by running all four inference tiers, then the fixpoint loop.
#[derive(Clone)]
pub struct TypeEnvironment {
    bindings: HashMap<(String, u32), TypeBinding>,
    pub(crate) call_assignments: Vec<nestweaver_parser::parse::ScopedCallAssignment>,
    pub(crate) go_ranges: Vec<nestweaver_parser::parse::ScopedGoRangeBinding>,
    alias_assignments: Vec<nestweaver_parser::parse::ScopedAliasAssignment>,
    local_declarations: Vec<nestweaver_parser::RawReference>,
    scoped_bindings: HashMap<ScopedBindingKey, (usize, TypeBinding)>,
    pub(crate) rust_module_types:
        HashMap<(String, Vec<String>), Vec<nestweaver_parser::parse::ScopedRustTypeDeclaration>>,
    pub(crate) rust_public_root_uses: std::collections::HashSet<usize>,
    pub(crate) rust_inline_type_imports: Vec<nestweaver_parser::parse::ScopedRustInlineTypeImport>,
    pub(crate) rust_path_imports: HashMap<usize, Vec<usize>>,
    pub(crate) rust_method_owners: HashMap<(String, u32), Vec<usize>>,
    pub(crate) rust_type_origins: HashMap<usize, nestweaver_parser::parse::ScopedRustTypeOrigin>,
}

impl TypeEnvironment {
    /// Build a type environment for a single file.
    ///
    /// When `ast_bindings` is non-empty, those AST-extracted annotations are
    /// used as the primary (Tier 0) source, and regex extraction is skipped.
    /// Regex remains as a fallback for languages without AST queries.
    pub fn build(
        source: &str,
        language: Language,
        symbols: &[RawSymbol],
        ast_bindings: &[nestweaver_parser::AstTypeBinding],
    ) -> Self {
        let mut bindings = HashMap::new();
        let mut scoped_bindings = HashMap::new();

        // Tier 0: AST-extracted annotations (highest quality — from tree-sitter walk)
        for ab in ast_bindings {
            let source_kind = match ab.kind {
                nestweaver_parser::AstBindingKind::Annotation => BindingSource::Annotation,
                nestweaver_parser::AstBindingKind::Constructor => BindingSource::Constructor,
                nestweaver_parser::AstBindingKind::ReturnType => BindingSource::ReturnType,
                nestweaver_parser::AstBindingKind::Parameter => BindingSource::Annotation,
            };
            if let Some(scope) = ab.scope {
                scoped_bindings
                    .entry((ab.var_name.clone(), scope.position, scope.start, scope.end))
                    .or_insert((
                        scope.initialized_at,
                        TypeBinding {
                            type_name: if language == Language::Rust {
                                format!("{}@{}", ab.type_name, scope.position)
                            } else {
                                ab.type_name.clone()
                            },
                            line: ab.line,
                            confidence: 0.95,
                            source: source_kind,
                        },
                    ));
            }
            bindings.entry((ab.var_name.clone(), ab.line)).or_insert(
                crate::type_extractors::TypeBinding {
                    type_name: ab.type_name.clone(),
                    line: ab.line,
                    confidence: 0.95,
                    source: source_kind,
                },
            );
        }

        // Tier 0b: Regex fallback for languages without AST queries
        if ast_bindings.is_empty() {
            extract_bindings(source, language, symbols)
                .into_iter()
                .for_each(|(k, v)| {
                    bindings.entry(k).or_insert(v);
                });
        }

        // Tier 2: Self/this (from symbols with parent_name — still needed)
        if language != Language::Go {
            // Go receiver identifiers are ordinary scoped parameters. Their
            // spelling cannot donate a type to unrelated functions.
            extract_self_bindings(language, symbols, &mut bindings);
        }

        // Tier 3: Assignment chain fixpoint
        let assignments = extract_assignments(source);
        propagate_assignments(&mut bindings, &assignments, 10);

        let nestweaver_parser::parse::ScopedRustEvidence {
            go_ranges,
            go_slice_literals,
            call_assignments,
            alias_assignments,
            local_declarations,
            type_origins: rust_type_origins,
            method_owners: rust_method_owners,
            path_imports: rust_path_imports,
            public_root_uses,
            module_types,
            inline_type_imports,
            go_value_literals,
        } = if language == Language::Rust {
            nestweaver_parser::parse::scoped_rust_assignment_evidence(source, ast_bindings)
        } else if language == Language::Go {
            nestweaver_parser::parse::scoped_go_assignment_evidence(source)
        } else {
            Default::default()
        };
        for literal in go_slice_literals.into_iter().chain(go_value_literals) {
            if let Some(scope) = literal.scope {
                scoped_bindings
                    .entry((literal.var_name, scope.position, scope.start, scope.end))
                    .or_insert((
                        scope.initialized_at,
                        TypeBinding {
                            type_name: literal.type_name,
                            line: literal.line,
                            confidence: 0.95,
                            source: BindingSource::Constructor,
                        },
                    ));
            }
        }
        let rust_type_origins = rust_type_origins
            .into_iter()
            .map(|origin| (origin.position, origin))
            .collect();
        let mut owners: HashMap<(String, u32), Vec<usize>> = HashMap::new();
        for owner in rust_method_owners {
            owners
                .entry((owner.name, owner.line))
                .or_default()
                .push(owner.class_position);
        }
        let mut rust_module_types: HashMap<_, Vec<_>> = HashMap::new();
        for declaration in module_types {
            rust_module_types
                .entry((declaration.name.clone(), declaration.module_path.clone()))
                .or_default()
                .push(declaration);
        }
        let mut env = Self {
            bindings,
            scoped_bindings,
            call_assignments,
            go_ranges,
            alias_assignments,
            local_declarations,
            rust_type_origins,
            rust_method_owners: owners,
            rust_public_root_uses: public_root_uses.into_iter().collect(),
            rust_inline_type_imports: inline_type_imports,
            rust_module_types,
            rust_path_imports: rust_path_imports
                .into_iter()
                .map(|imports| (imports.position, imports.import_positions))
                .collect(),
        };
        env.propagate_scoped_aliases();
        env.propagate_go_ranges();
        env
    }

    /// Look up the type of a variable at a given scope.
    /// Searches backwards from `at_line` for the nearest binding.
    pub fn lookup(&self, variable: &str, at_line: u32) -> Option<&TypeBinding> {
        // Exact match first
        if let Some(binding) = self.bindings.get(&(variable.to_string(), at_line)) {
            return Some(binding);
        }
        // Search backwards for nearest binding
        self.bindings
            .iter()
            .filter(|((name, line), _)| name == variable && *line <= at_line)
            .max_by_key(|((_, line), _)| *line)
            .map(|(_, binding)| binding)
    }

    /// A selected lexical declaration must supply its own initialized type;
    /// another same-named binding in the file cannot donate one.
    pub fn lookup_declaration(
        &self,
        variable: &str,
        declaration: nestweaver_parser::LexicalScope,
        at: usize,
    ) -> Option<&TypeBinding> {
        self.scoped_bindings
            .get(&(
                variable.to_string(),
                declaration.position,
                declaration.start,
                declaration.end,
            ))
            .filter(|(initialized_at, _)| *initialized_at <= at)
            .map(|(_, binding)| binding)
    }

    /// Only AST item annotations at a real constant/static declaration can
    /// supply a type without a local binding. Scope bounds remain mandatory.
    pub(crate) fn lookup_scoped_item(
        &self,
        variable: &str,
        lines: &[u32],
        at: usize,
    ) -> Option<&TypeBinding> {
        self.scoped_bindings
            .iter()
            .filter(|((name, _, start, end), (_, binding))| {
                name == variable
                    && *start <= at
                    && at < *end
                    && lines.contains(&binding.line)
                    && binding.source == BindingSource::Annotation
            })
            .min_by_key(|((_, position, start, end), _)| {
                (*end - *start, std::cmp::Reverse(*position))
            })
            .map(|(_, (_, binding))| binding)
    }

    /// Keep environments with ephemeral range evidence even when ordinary
    /// annotation bindings are empty (for example an inline slice factory).
    pub fn has_scoped_call_assignments(&self) -> bool {
        !self.call_assignments.is_empty() || !self.go_ranges.is_empty()
    }

    pub(crate) fn ast_return_type(&self, name: &str, line: u32) -> Option<&TypeBinding> {
        let mut candidates =
            self.scoped_bindings
                .iter()
                .filter(|((variable, _, _, _), (_, binding))| {
                    variable == name
                        && binding.line == line
                        && binding.source == BindingSource::ReturnType
                });
        let (_, (_, binding)) = candidates.next()?;
        candidates.next().is_none().then_some(binding)
    }

    pub(crate) fn seed_scoped_return(
        &mut self,
        assignment: &nestweaver_parser::parse::ScopedCallAssignment,
        target_file: &str,
        binding: &TypeBinding,
        allow_go_slice: bool,
    ) {
        if !(allow_go_slice && go_slice_element(&binding.type_name).is_some())
            && !binding
                .type_name
                .split_once('@')
                .map_or(binding.type_name.as_str(), |(name, _)| name)
                .chars()
                .all(|ch| ch.is_alphanumeric() || ch == '_' || ch == '.')
        {
            return;
        }
        let scope = assignment.scope;
        self.scoped_bindings
            .entry((
                assignment.variable.clone(),
                scope.position,
                scope.start,
                scope.end,
            ))
            .or_insert((
                scope.initialized_at,
                binding.scoped_return(target_file, assignment.line),
            ));
    }

    /// Infer only the value side of a declared slice range. Unknown inner
    /// declarations block outer evidence exactly as ordinary receiver lookup does.
    pub(crate) fn propagate_go_ranges(&mut self) {
        let mut seeds = Vec::new();
        for range in &self.go_ranges {
            use nestweaver_parser::parse::GoRangeSource;
            let binding = match &range.source {
                GoRangeSource::Identifier { name, position } => self
                    .local_declarations
                    .iter()
                    .filter_map(|declaration| {
                        let scope = declaration.scope?;
                        (declaration.name == *name
                            && scope.start <= *position
                            && *position < scope.end
                            && scope.initialized_at <= *position)
                            .then_some(scope)
                    })
                    .min_by_key(|scope| {
                        (scope.end - scope.start, std::cmp::Reverse(scope.position))
                    })
                    .and_then(|scope| self.lookup_declaration(name, scope, *position))
                    .cloned(),
                GoRangeSource::SliceLiteral { type_name } => Some(TypeBinding {
                    type_name: type_name.clone(),
                    line: range.line,
                    confidence: 0.95,
                    source: BindingSource::Constructor,
                }),
                // Exact factory return origins are seeded by the resolver.
                GoRangeSource::Call(_) => None,
            };
            let Some(mut binding) = binding else {
                continue;
            };
            let parts = binding.type_name_parts();
            let Some(element) = go_slice_element(parts.raw_type) else {
                continue;
            };
            // Preserve the declaration line, not the range variable's line.
            // Line-less legacy ranges retain their existing unscoped policy.
            binding.type_name = if parts.origin_line.is_some() {
                TypeNameParts {
                    raw_type: &element,
                    ..parts
                }
                .encode()
            } else {
                element
            };
            binding.line = range.line;
            let scope = range.scope;
            seeds.push((
                (
                    range.variable.clone(),
                    scope.position,
                    scope.start,
                    scope.end,
                ),
                (scope.initialized_at, binding),
            ));
        }
        for (key, binding) in seeds {
            self.scoped_bindings.entry(key).or_insert(binding);
        }
    }

    pub(crate) fn propagate_scoped_aliases(&mut self) {
        // Select the actual initialized source declaration, including unknown
        // inner shadows, before looking up its type. No line-global donation.
        for _ in 0..10 {
            let mut seeds = Vec::new();
            for alias in &self.alias_assignments {
                let at = alias.source_position;
                let source = self
                    .local_declarations
                    .iter()
                    .filter(|declaration| {
                        declaration.name == alias.source
                            && declaration.scope.is_some_and(|scope| {
                                scope.start <= at && at < scope.end && scope.initialized_at <= at
                            })
                    })
                    .min_by_key(|declaration| {
                        let scope = declaration.scope.expect("filtered scope");
                        (scope.end - scope.start, std::cmp::Reverse(scope.position))
                    });
                let Some(scope) = source.and_then(|declaration| declaration.scope) else {
                    continue;
                };
                let Some(binding) = self.lookup_declaration(&alias.source, scope, at).cloned()
                else {
                    continue;
                };
                let target = alias.scope;
                let key = (
                    alias.variable.clone(),
                    target.position,
                    target.start,
                    target.end,
                );
                if !self.scoped_bindings.contains_key(&key) {
                    seeds.push((
                        key,
                        target.initialized_at,
                        TypeBinding {
                            type_name: binding.type_name,
                            line: alias.line,
                            confidence: binding.confidence * 0.95,
                            source: BindingSource::Assignment,
                        },
                    ));
                }
            }
            if seeds.is_empty() {
                break;
            }
            for (key, initialized_at, binding) in seeds {
                self.scoped_bindings
                    .entry(key)
                    .or_insert((initialized_at, binding));
            }
        }
    }

    /// Look up self/this type at a given line.
    pub fn lookup_self(&self, at_line: u32) -> Option<&TypeBinding> {
        for keyword in &["self", "this", "$this"] {
            if let Some(b) = self.lookup(keyword, at_line) {
                return Some(b);
            }
        }
        None
    }

    pub fn binding_count(&self) -> usize {
        self.bindings.len()
    }

    /// Seed bindings from cross-file return type information.
    /// For each call `let x = foo()` where foo's return type is known,
    /// bind x to that return type.
    pub fn seed_return_types(
        &mut self,
        source: &str,
        symbols_by_name: &std::collections::HashMap<&str, &RawSymbol>,
    ) {
        for (line_num, line) in source.lines().enumerate() {
            let line_num = (line_num + 1) as u32;
            let trimmed = line.trim();

            if let Some((var_name, callee)) = extract_call_assignment(trimmed) {
                let key = (var_name.to_string(), line_num);
                if self.bindings.contains_key(&key) {
                    continue;
                }

                if let Some(sym) = symbols_by_name.get(callee.as_str())
                    && let Some(ref ti) = sym.type_info
                    && let Some(ref ret) = ti.return_type
                {
                    self.bindings.insert(
                        key,
                        TypeBinding {
                            type_name: ret.clone(),
                            line: line_num,
                            confidence: 0.85,
                            source: BindingSource::ReturnType,
                        },
                    );
                }
            }
        }
    }

    /// Construct a `TypeEnvironment` from pre-built bindings (for testing).
    pub fn from_bindings(entries: Vec<(String, u32, TypeBinding)>) -> Self {
        let mut bindings = HashMap::new();
        for (name, line, binding) in entries {
            bindings.insert((name, line), binding);
        }
        Self {
            bindings,
            scoped_bindings: HashMap::new(),
            call_assignments: Vec::new(),
            go_ranges: Vec::new(),
            alias_assignments: Vec::new(),
            local_declarations: Vec::new(),
            rust_type_origins: Default::default(),
            rust_method_owners: Default::default(),
            rust_path_imports: Default::default(),
            rust_public_root_uses: Default::default(),
            rust_inline_type_imports: Default::default(),
            rust_module_types: Default::default(),
        }
    }
}

/// Extract simple assignment patterns from source.
fn extract_assignments(source: &str) -> Vec<Assignment> {
    let mut assignments = Vec::new();
    for (line_num, line) in source.lines().enumerate() {
        let line_num = (line_num + 1) as u32;
        let trimmed = line.trim();
        if let Some(eq_pos) = trimmed.find('=') {
            // Skip ==, !=, <=, >=, =>
            if eq_pos > 0 {
                let prev = trimmed.as_bytes()[eq_pos - 1];
                if matches!(prev, b'!' | b'<' | b'>' | b'=') {
                    continue;
                }
            }
            if trimmed.as_bytes().get(eq_pos + 1) == Some(&b'=')
                || trimmed.as_bytes().get(eq_pos + 1) == Some(&b'>')
            {
                continue;
            }
            let lhs = trimmed[..eq_pos]
                .trim()
                .trim_start_matches("let ")
                .trim_start_matches("mut ")
                .trim_start_matches("const ")
                .trim_start_matches("var ")
                .trim();
            let rhs = trimmed[eq_pos + 1..].trim().trim_end_matches(';');
            // Accept dotted identifiers (field access like `a.b`, `self.store`)
            // but reject range operators (`..`) and type annotations (`:` in LHS).
            if !lhs.is_empty()
                && !rhs.is_empty()
                && rhs
                    .chars()
                    .all(|c| c.is_alphanumeric() || c == '_' || c == '.')
                && lhs
                    .chars()
                    .all(|c| c.is_alphanumeric() || c == '_' || c == '.')
                && !lhs.contains(':')
                && !rhs.contains("..")
            {
                // Strip `self.` / `this.` prefix from LHS so we bind the field name.
                let lhs_key = lhs
                    .strip_prefix("self.")
                    .or_else(|| lhs.strip_prefix("this."))
                    .unwrap_or(lhs);
                // For dotted RHS (`config.store`), look up just the last segment.
                let rhs_key = rhs.rsplit('.').next().unwrap_or(rhs);
                // Skip self-referential assignments (e.g., `store = config.store`
                // produces lhs=store, rhs=store after last-segment extraction).
                if lhs_key != rhs_key {
                    assignments.push((
                        (lhs_key.to_string(), line_num),
                        (rhs_key.to_string(), line_num),
                    ));
                }
            }
            // Also handle function-call RHS: `let x = foo()` or `let x = obj.method()`
            if !lhs.is_empty()
                && lhs.chars().all(|c| c.is_alphanumeric() || c == '_')
                && !lhs.contains(':')
            {
                let rhs_trimmed = rhs.trim_end_matches(';').trim();
                if let Some(paren_pos) = rhs_trimmed.find('(') {
                    let callee = rhs_trimmed[..paren_pos].trim();
                    // Extract last segment for dotted calls: `obj.method(` → `method`
                    let callee_name = callee.rsplit('.').next().unwrap_or(callee);
                    if !callee_name.is_empty()
                        && callee_name.chars().all(|c| c.is_alphanumeric() || c == '_')
                    {
                        assignments.push((
                            (lhs.to_string(), line_num),
                            (callee_name.to_string(), line_num),
                        ));
                    }
                }
            }
        }
    }
    assignments
}

/// Propagate type bindings through assignment chains (fixpoint).
fn propagate_assignments(
    bindings: &mut HashMap<(String, u32), TypeBinding>,
    assignments: &[Assignment],
    max_iterations: usize,
) {
    for _ in 0..max_iterations {
        let mut changed = false;
        for ((target_name, target_line), (source_name, _)) in assignments {
            let target_key = (target_name.clone(), *target_line);
            if bindings.contains_key(&target_key) {
                continue;
            }
            let source_type = bindings
                .iter()
                .filter(|((name, line), _)| name == source_name && *line <= *target_line)
                .max_by_key(|((_, line), _)| *line)
                .map(|(_, b)| b.clone());
            if let Some(src) = source_type {
                bindings.insert(
                    target_key,
                    TypeBinding {
                        type_name: src.type_name,
                        line: *target_line,
                        confidence: src.confidence * 0.95,
                        source: BindingSource::Assignment,
                    },
                );
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }
}

/// Extract a `(variable_name, callee_name)` pair from a line like
/// `let result = someFunction(args)` or `const x = obj.method()`.
fn extract_call_assignment(line: &str) -> Option<(&str, String)> {
    let eq_pos = line.find('=')?;
    // Skip ==, !=, <=, >=, =>
    if eq_pos > 0 && matches!(line.as_bytes()[eq_pos - 1], b'!' | b'<' | b'>' | b'=') {
        return None;
    }
    if line.as_bytes().get(eq_pos + 1) == Some(&b'=')
        || line.as_bytes().get(eq_pos + 1) == Some(&b'>')
    {
        return None;
    }

    let lhs = line[..eq_pos]
        .trim()
        .trim_start_matches("let ")
        .trim_start_matches("mut ")
        .trim_start_matches("const ")
        .trim_start_matches("var ")
        .trim();
    if lhs.contains(':') || lhs.is_empty() {
        return None;
    }
    if !lhs.chars().all(|c| c.is_alphanumeric() || c == '_') {
        return None;
    }

    let rhs = line[eq_pos + 1..].trim();
    let paren = rhs.find('(')?;
    // Extract the last identifier before the paren (handles obj.method() → method)
    let before_paren = &rhs[..paren];
    let callee = before_paren
        .rsplit(|c: char| !c.is_alphanumeric() && c != '_')
        .next()?
        .trim();
    if callee.is_empty() {
        return None;
    }

    Some((lhs, callee.to_string()))
}

#[cfg(test)]
mod tests {
    #[test]
    fn go_range_element_rewrite_preserves_hash_path_and_declared_return_line() {
        let source = "package app\nfunc use() { items := All(); for _, item := range items { item.Named() } }\n";
        let parsed =
            nestweaver_parser::parse_source(std::path::Path::new("app.go"), source).unwrap();
        for legacy in [false, true] {
            let mut env = super::TypeEnvironment::build(
                source,
                nestweaver_schema::Language::Go,
                &parsed.symbols,
                &parsed.type_bindings,
            );
            let assignment = env
                .call_assignments
                .iter()
                .find(|call| call.variable == "items")
                .unwrap()
                .clone();
            let declared = crate::type_extractors::TypeBinding {
                type_name: "[]*alias.Store".into(),
                line: 77,
                confidence: 0.95,
                source: crate::type_extractors::BindingSource::ReturnType,
            };
            env.seed_scoped_return(&assignment, "factory/has#type.go", &declared, true);
            if legacy {
                let (_, binding) = env
                    .scoped_bindings
                    .iter_mut()
                    .find(|((name, _, _, _), _)| name == "items")
                    .unwrap()
                    .1;
                binding.type_name = "factory.go#[]*alias.Store".into();
            }
            env.propagate_go_ranges();
            let (_, binding) = env
                .scoped_bindings
                .iter()
                .find(|((name, _, _, _), _)| name == "item")
                .unwrap()
                .1;
            let parts = binding.type_name_parts();
            assert_eq!(parts.raw_type, "alias.Store");
            assert_eq!(
                parts.origin_file,
                if legacy {
                    None
                } else {
                    Some("factory/has#type.go")
                }
            );
            assert_eq!(parts.origin_line, if legacy { None } else { Some(77) });
            assert_eq!(binding.line, env.go_ranges[0].line);
        }
    }

    #[test]
    fn go_slice_elements_require_one_concrete_named_element_type() {
        for (slice, element) in [
            ("[]Local", "Local"),
            ("[]*pkg.Local", "pkg.Local"),
            (" [ ] * Local ", "Local"),
        ] {
            assert_eq!(super::go_slice_element(slice).as_deref(), Some(element));
        }
        for other in [
            "Local",
            "[2]Local",
            "[][]Local",
            "[]**Local",
            "map[string]Local",
            "[]interface{}",
            "[]Local[int]",
            "[]pkg.sub.Local",
            "[]",
            "[]123",
        ] {
            assert_eq!(super::go_slice_element(other), None, "{other}");
        }
    }

    #[test]
    fn go_inline_literal_ranges_retain_environments_without_persisted_bindings() {
        let source =
            "package app\nfunc use() { for _, element := range []pkg.Store{} { element.Get() } }\n";
        let parsed =
            nestweaver_parser::parse_source(std::path::Path::new("app.go"), source).unwrap();
        let env = super::TypeEnvironment::build(
            source,
            nestweaver_schema::Language::Go,
            &parsed.symbols,
            &parsed.type_bindings,
        );
        assert_eq!(env.binding_count(), 0);
        assert!(
            env.has_scoped_call_assignments(),
            "engine must retain ephemeral range evidence"
        );
    }
    use super::*;
    use nestweaver_schema::Visibility;

    fn make_class(name: &str) -> RawSymbol {
        RawSymbol {
            name: name.to_string(),
            kind: SymbolKind::Class,
            start_line: 1,
            end_line: 1,
            start_byte: None,
            end_byte: None,
            same_line_ordinal: 0,
            canonical_ordinal: 0,
            signature: format!("class {name}"),
            content_hash: String::new(),
            is_entry_point: false,
            entry_point_kind: None,
            visibility: Visibility::Public,
            type_info: None,
            parent_name: None,
            scope_chain: None,
        }
    }

    fn make_function(name: &str) -> RawSymbol {
        RawSymbol {
            name: name.to_string(),
            kind: SymbolKind::Function,
            start_line: 1,
            end_line: 1,
            start_byte: None,
            end_byte: None,
            same_line_ordinal: 0,
            canonical_ordinal: 0,
            signature: format!("function {name}()"),
            content_hash: String::new(),
            is_entry_point: false,
            entry_point_kind: None,
            visibility: Visibility::Public,
            type_info: None,
            parent_name: None,
            scope_chain: None,
        }
    }

    #[test]
    fn constructor_inference_detects_class_call() {
        let files = vec![(
            "src/main.js".to_string(),
            vec![make_function("main"), make_class("Foo")],
        )];
        let calls = vec![("var_x".to_string(), "Foo".to_string())];
        let types = infer_constructor_types(&files, &calls);
        assert_eq!(types.len(), 1);
        let t = &types["var_x"];
        assert_eq!(t.type_name, "Foo");
        assert_eq!(t.resolution_tier, 1);
        assert!((t.confidence - 0.85).abs() < f32::EPSILON);
    }

    #[test]
    fn constructor_inference_ignores_function_call() {
        let files = vec![("src/main.js".to_string(), vec![make_function("helper")])];
        let calls = vec![("var_x".to_string(), "helper".to_string())];
        let types = infer_constructor_types(&files, &calls);
        assert!(types.is_empty());
    }

    #[test]
    fn fixpoint_propagates_type() {
        let mut types = HashMap::new();
        types.insert(
            "a".to_string(),
            ResolvedType {
                type_name: "Foo".to_string(),
                resolution_tier: 1,
                confidence: 0.85,
            },
        );
        let assignments = vec![
            ("b".to_string(), "a".to_string()),
            ("c".to_string(), "b".to_string()),
        ];
        let iterations = propagate_types(&mut types, &assignments, 10);
        assert!(iterations <= 3, "should converge quickly");
        assert_eq!(types.len(), 3);
        assert_eq!(types["b"].type_name, "Foo");
        assert_eq!(types["b"].resolution_tier, 2);
        // Multiplicative decay: 0.85 * 0.95 = 0.8075
        assert!((types["b"].confidence - 0.8075).abs() < 0.01);
        assert_eq!(types["c"].type_name, "Foo");
        // Two hops: 0.85 * 0.95 * 0.95 = 0.767
        assert!((types["c"].confidence - 0.767).abs() < 0.01);
    }

    #[test]
    fn fixpoint_caps_iterations() {
        let mut types = HashMap::new();
        // No initial types, assignments form a cycle that can never resolve
        let assignments = vec![
            ("a".to_string(), "b".to_string()),
            ("b".to_string(), "a".to_string()),
        ];
        let iterations = propagate_types(&mut types, &assignments, 10);
        assert_eq!(
            iterations, 1,
            "should stop after 1 iteration with no changes"
        );
        assert!(types.is_empty());
    }

    // ── TypeEnvironment tests ──────────────────────────────────────────

    #[test]
    fn type_env_rust_annotation_lookup() {
        let source = "fn main() {\n    let store: GraphStore = GraphStore::new();\n    store.compute_pagerank();\n}\n";
        let symbols = vec![make_function("main")];
        let env = TypeEnvironment::build(source, Language::Rust, &symbols, &[]);
        let binding = env.lookup("store", 3);
        assert!(binding.is_some(), "should find 'store' binding");
        assert_eq!(binding.unwrap().type_name, "GraphStore");
    }

    #[test]
    fn type_env_self_lookup() {
        let mut method = make_function("compute_pagerank");
        method.kind = SymbolKind::Method;
        method.parent_name = Some("GraphStore".to_string());
        method.start_line = 5;
        let env = TypeEnvironment::build("", Language::Rust, &[method], &[]);
        let binding = env.lookup_self(6);
        assert!(binding.is_some());
        assert_eq!(binding.unwrap().type_name, "GraphStore");
        assert_eq!(binding.unwrap().confidence, 1.0);
    }

    #[test]
    fn type_env_assignment_propagation() {
        let source = "let store = GraphStore::new();\nlet alias = store;\n";
        let env = TypeEnvironment::build(source, Language::Rust, &[], &[]);
        let binding = env.lookup("alias", 2);
        assert!(binding.is_some(), "alias should get store's type");
        assert_eq!(binding.unwrap().type_name, "GraphStore");
        assert!(binding.unwrap().confidence < 0.90);
    }

    #[test]
    fn seed_return_types_binds_call_result() {
        let source = "let store = open_store();\nstore.query();\n";
        let mut sym = make_function("open_store");
        sym.type_info = Some(nestweaver_schema::TypeInfo {
            declared_type: None,
            parameter_types: vec![],
            return_type: Some("GraphStore".to_string()),
        });
        let symbols: HashMap<&str, &RawSymbol> = HashMap::from([("open_store", &sym)]);

        let mut env = TypeEnvironment::build(source, Language::Rust, &[], &[]);
        env.seed_return_types(source, &symbols);

        let binding = env.lookup("store", 2);
        assert!(
            binding.is_some(),
            "should find 'store' binding via return type"
        );
        assert_eq!(binding.unwrap().type_name, "GraphStore");
        assert_eq!(binding.unwrap().source, BindingSource::ReturnType);
    }

    #[test]
    fn type_env_binding_count() {
        let source = "let x: Foo = Foo::new();\nlet y: Bar = Bar::new();\n";
        let env = TypeEnvironment::build(source, Language::Rust, &[], &[]);
        assert!(env.binding_count() >= 2);
    }

    #[test]
    fn type_env_prefers_ast_bindings_over_regex() {
        use nestweaver_parser::{AstBindingKind, AstTypeBinding};

        let source = "let store: GraphStore = GraphStore::new();\n";
        let ast_bindings = vec![AstTypeBinding {
            scope: None,
            var_name: "store".to_string(),
            type_name: "GraphStore".to_string(),
            line: 1,
            kind: AstBindingKind::Annotation,
        }];
        let env = TypeEnvironment::build(source, Language::Rust, &[], &ast_bindings);
        let binding = env.lookup("store", 1);
        assert!(binding.is_some());
        assert_eq!(binding.unwrap().type_name, "GraphStore");
    }

    #[test]
    fn extract_assignments_handles_dotted_rhs() {
        let source = "let db = config.database;\n";
        let assignments = extract_assignments(source);
        assert!(
            assignments
                .iter()
                .any(|((lhs, _), (rhs, _))| lhs == "db" && rhs == "database"),
            "should extract dotted assignment: {:?}",
            assignments
        );
    }

    #[test]
    fn extract_assignments_handles_function_call() {
        let source = "let result = compute();\n";
        let assignments = extract_assignments(source);
        assert!(
            assignments
                .iter()
                .any(|((lhs, _), (rhs, _))| lhs == "result" && rhs == "compute"),
            "should extract function call assignment: {:?}",
            assignments
        );
    }

    #[test]
    fn extract_assignments_handles_method_call() {
        let source = "let conn = db.connect();\n";
        let assignments = extract_assignments(source);
        assert!(
            assignments
                .iter()
                .any(|((lhs, _), (rhs, _))| lhs == "conn" && rhs == "connect"),
            "should extract method call assignment: {:?}",
            assignments
        );
    }

    #[test]
    fn propagation_chains_through_assignments() {
        use crate::type_extractors::{BindingSource, TypeBinding};
        let mut bindings = HashMap::new();
        // Seed: config has type Config
        bindings.insert(
            ("config".to_string(), 1u32),
            TypeBinding {
                type_name: "Config".to_string(),
                line: 1,
                confidence: 0.95,
                source: BindingSource::Constructor,
            },
        );
        // Assignments: store = config, alias = store
        let assignments = vec![
            (("store".to_string(), 5u32), ("config".to_string(), 5u32)),
            (("alias".to_string(), 8u32), ("store".to_string(), 8u32)),
        ];
        propagate_assignments(&mut bindings, &assignments, 10);

        let store_type = bindings.get(&("store".to_string(), 5));
        assert!(
            store_type.is_some(),
            "store should have type after propagation"
        );
        assert_eq!(store_type.unwrap().type_name, "Config");

        let alias_type = bindings.get(&("alias".to_string(), 8));
        assert!(
            alias_type.is_some(),
            "alias should have type after chain propagation"
        );
        assert_eq!(alias_type.unwrap().type_name, "Config");
    }
}
