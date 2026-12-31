use std::path::Path;

use nestweaver_parser::{SkipReasonCode, parse_batch, parse_source};
use nestweaver_schema::{SymbolKind, Visibility};

fn parse_fixture(relative: &str) -> nestweaver_parser::ParsedFile {
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../testdata")
        .join(relative);
    let source = std::fs::read_to_string(&fixture)
        .unwrap_or_else(|error| panic!("read {}: {error}", fixture.display()));
    parse_source(Path::new(relative), &source)
        .unwrap_or_else(|error| panic!("parse {relative}: {error}"))
}

#[test]
fn exported_class_clause_members_and_explicit_generic_calls_are_parsed() {
    let ts = parse_source(
        Path::new("src/repo.ts"),
        "class Repo { save() {} #hidden() {} private secret() {} }\nexport { Repo as Renamed };\nfunction build() { class Repo { nested() {} } return Repo; }",
    ).unwrap();
    for (name, visibility) in [
        ("save", Visibility::Public),
        ("#hidden", Visibility::Private),
        ("secret", Visibility::Private),
        ("nested", Visibility::Private),
    ] {
        assert!(
            ts.symbols
                .iter()
                .any(|symbol| symbol.name == name && symbol.visibility == visibility),
            "{name}: {:?}",
            ts.symbols
        );
    }

    let go = parse_source(Path::new("main.go"), "package main\nfunc Apply[T any](x T) T { return x }\nfunc main() { Apply[int](1); pkg.Apply[int](1); callbacks[i]() }\n").unwrap();
    assert_eq!(
        go.references
            .iter()
            .filter(|reference| reference.name == "Apply"
                && reference.kind == nestweaver_parser::ReferenceKind::Call)
            .count(),
        2,
        "{:?}",
        go.references
    );
    assert!(
        go.references
            .iter()
            .any(|reference| reference.name == "Apply"
                && reference.receiver.as_deref() == Some("pkg")),
        "{:?}",
        go.references
    );

    let cs = parse_source(Path::new("main.cs"), "class D { static T Ident<T>(T x) => x; int Use() { return Ident<int>(1); } int Use2() { return obj.Get<int>(); } }\n").unwrap();
    assert!(
        cs.references
            .iter()
            .any(|reference| reference.name == "Ident"
                && reference.kind == nestweaver_parser::ReferenceKind::Call)
    );
    assert!(cs.references.iter().any(|reference| reference.name == "Get"
        && reference.kind == nestweaver_parser::ReferenceKind::Call
        && reference.receiver.as_deref() == Some("obj")));
}

#[test]
fn c_cpp_and_go_package_values_emit_bare_read_references() {
    for path in ["main.c", "main.cpp"] {
        let parsed = parse_source(
            Path::new(path),
            "#define MAXN 9\nenum { E_ONE = 1 };\nint main(void) { return MAXN + E_ONE; }\n",
        )
        .unwrap();
        for name in ["MAXN", "E_ONE"] {
            let reads: Vec<_> = parsed
                .references
                .iter()
                .filter(|reference| {
                    reference.name == name
                        && reference.kind == nestweaver_parser::ReferenceKind::ReadAccess
                })
                .collect();
            assert_eq!(reads.len(), 1, "{path} {name}: {:?}", parsed.references);
            assert_eq!(
                reads[0].start_line, 3,
                "definition should not count as a read"
            );
        }
    }

    let go = parse_source(
        Path::new("values.go"),
        "package values\nconst Limit = 3\nvar counter = 0\nfunc use() { counter += Limit }\n",
    )
    .unwrap();
    for name in ["Limit", "counter"] {
        assert!(
            go.references.iter().any(|reference| {
                reference.name == name
                    && reference.kind == nestweaver_parser::ReferenceKind::ReadAccess
                    && reference.start_line == 4
            }),
            "missing Go read of {name}: {:?}",
            go.references
        );
        assert!(
            !go.references.iter().any(|reference| {
                reference.name == name
                    && reference.kind == nestweaver_parser::ReferenceKind::ReadAccess
                    && reference.start_line < 4
            }),
            "definition counted as read for {name}"
        );
    }
}

#[test]
fn c_and_cpp_single_identifier_alias_macros_add_target_call_references() {
    for path in ["main.c", "main.cpp"] {
        let parsed = parse_source(
            Path::new(path),
            "#define run (do_run)\n#define MAX_ITEMS 100\n#define SQUARE(x) ((x) * (x))\nint do_run(void) { return 1; }\nint main(void) { return run() + MAX_ITEMS + SQUARE(2); }\n",
        ).unwrap();
        assert!(
            parsed.references.iter().any(|reference| {
                reference.name == "do_run"
                    && reference.kind == nestweaver_parser::ReferenceKind::Call
                    && reference.start_line == 5
            }),
            "{path}: {:?}",
            parsed.references
        );
        assert!(!parsed.references.iter().any(|reference| {
            reference.kind == nestweaver_parser::ReferenceKind::Call
                && reference.name == "MAX_ITEMS"
        }));
        assert!(
            parsed.references.iter().any(|reference| {
                reference.kind == nestweaver_parser::ReferenceKind::Call
                    && reference.name == "SQUARE"
            }),
            "ordinary function-like macro invocation should keep its original reference"
        );
    }
}

#[test]
fn abstract_class_export_and_class_expression_ownership_are_preserved() {
    let abstract_class = parse_source(
        Path::new("shapes.ts"),
        "abstract class Shape { static create() {} }\nexport { Shape };\n",
    )
    .unwrap();
    assert!(
        abstract_class
            .symbols
            .iter()
            .any(|symbol| { symbol.name == "Shape" && symbol.visibility == Visibility::Public })
    );
    let create = abstract_class
        .symbols
        .iter()
        .find(|symbol| symbol.name == "create")
        .unwrap();
    assert!(
        create
            .scope_chain
            .as_deref()
            .is_some_and(|scope| scope.contains("Shape"))
    );

    let expressions = parse_source(
        Path::new("outer.ts"),
        "class Outer { make() { return class { run() {} }; } run() {} go() { this.run(); } }\nconst Expr = class { work() {} };",
    ).unwrap();
    let runs: Vec<_> = expressions
        .symbols
        .iter()
        .filter(|symbol| symbol.name == "run")
        .collect();
    assert!(
        runs.iter()
            .any(|symbol| symbol.parent_name.as_deref() == Some("Outer"))
    );
    assert!(runs.iter().any(|symbol| symbol.parent_name.is_none()));
    assert!(
        expressions.symbols.iter().any(|symbol| {
            symbol.name == "work" && symbol.parent_name.as_deref() == Some("Expr")
        })
    );
}

#[test]
fn go_generic_function_and_receiver_type_parameters_are_scoped_bindings() {
    let parsed = parse_source(
        Path::new("generic.go"),
        "package p\ntype Box[T any] struct { value T }\nfunc Apply[T any](values []T) { var first T; _ = first }\nfunc (b Box[T]) Show(x T) { _ = b.value; _ = x }\n",
    ).unwrap();
    let bindings: Vec<_> = parsed
        .references
        .iter()
        .filter(|reference| {
            reference.kind == nestweaver_parser::ReferenceKind::LocalBinding
                && reference.context == "go_type_parameter"
                && reference.name == "T"
        })
        .collect();
    assert!(
        bindings.len() >= 3,
        "type declaration, function and receiver bindings: {:?}",
        parsed.references
    );
    assert!(bindings.iter().all(|binding| binding.scope.is_some()));
}

#[test]
fn pascal_interface_declarations_have_own_spans_and_signatures() {
    let parsed = parse_fixture("pascal/declarations.pas");
    for (name, declaration_line, signature) in [
        ("First", 5, "procedure First;"),
        ("Second", 6, "function Second: Integer;"),
    ] {
        let occurrences: Vec<_> = parsed
            .symbols
            .iter()
            .filter(|symbol| symbol.name == name)
            .collect();
        assert_eq!(
            occurrences.len(),
            2,
            "declaration and implementation for {name}: {occurrences:?}"
        );
        assert!(occurrences.iter().any(|symbol| {
            symbol.kind == SymbolKind::Function
                && symbol.start_line == declaration_line
                && symbol.end_line == declaration_line
                && symbol.signature == signature
        }));
        assert!(
            occurrences
                .iter()
                .any(|symbol| symbol.start_line > declaration_line)
        );
    }
}

#[test]
fn elixir_declaration_heads_include_zero_arity_guards_keywords_and_delegates() {
    let parsed = parse_fixture("elixir/forms.ex");
    for name in [
        "zero",
        "keyword",
        "guarded",
        "private_guarded",
        "macro_zero",
        "guarded_macro",
        "private_macro",
        "positive",
        "nonzero",
        "delegated",
        "multi",
    ] {
        assert!(
            parsed.symbols.iter().any(|symbol| symbol.name == name),
            "missing Elixir definition {name}; found {:?}",
            parsed
                .symbols
                .iter()
                .map(|symbol| &symbol.name)
                .collect::<Vec<_>>()
        );
    }
    assert_eq!(
        parsed
            .symbols
            .iter()
            .filter(|symbol| symbol.name == "multi")
            .count(),
        2,
        "multi-clause definitions remain distinct"
    );
    for name in ["private_guarded", "private_macro", "nonzero"] {
        assert!(
            parsed
                .symbols
                .iter()
                .any(|symbol| { symbol.name == name && symbol.visibility == Visibility::Private }),
            "private Elixir definition {name} must remain private"
        );
    }
}

#[test]
fn systemverilog_module_functions_and_tasks_capture_their_own_bodies() {
    let parsed = parse_fixture("systemverilog/module_funcs.sv");
    for (name, start, end) in [("addone", 2, 4), ("dowork", 6, 8)] {
        let symbol = parsed
            .symbols
            .iter()
            .find(|symbol| symbol.name == name)
            .unwrap_or_else(|| panic!("missing SystemVerilog {name}"));
        assert_eq!((symbol.start_line, symbol.end_line), (start, end));
        assert_ne!(
            symbol.signature,
            "module top(input logic a, output logic b);"
        );
    }
}

#[test]
fn postgres_trigger_captures_only_the_trigger_name() {
    let parsed = parse_fixture("sql/trigger_pg.sql");
    assert!(
        parsed
            .symbols
            .iter()
            .any(|symbol| { symbol.name == "users_audit" && symbol.kind == SymbolKind::Function })
    );
    assert!(!parsed.symbols.iter().any(|symbol| {
        symbol.kind == SymbolKind::Function
            && symbol.start_line == 3
            && matches!(symbol.name.as_str(), "users" | "audit_fn")
    }));
}

#[test]
fn sqlite_trigger_recovers_surrounding_statements_and_discloses_partial_parse() {
    let fixture =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../testdata/sql/trigger_sqlite.sql");
    let mut source = std::fs::read_to_string(&fixture).unwrap();
    source.push_str("SELECT sum(id) FROM a2;\n");
    let parsed = parse_source(Path::new("sql/trigger_sqlite.sql"), &source).unwrap();
    assert!(
        parsed.has_syntax_errors,
        "fixture must exercise the grammar boundary"
    );
    for (name, line) in [
        ("a1", 1),
        ("a2", 3),
        ("v1", 4),
        ("b1", 5),
        ("b2", 6),
        ("v2", 7),
    ] {
        let symbol = parsed
            .symbols
            .iter()
            .find(|symbol| symbol.name == name)
            .unwrap_or_else(|| panic!("missing {name}; symbols: {:?}", parsed.symbols));
        assert_eq!(symbol.start_line, line);
        assert!(source[symbol.start_byte.unwrap()..symbol.end_byte.unwrap()].contains(name));
    }
    assert!(
        parsed
            .references
            .iter()
            .any(|reference| reference.name == "sum" && reference.start_line == 8)
    );
    assert!(parsed.unparsable_skip("sql/trigger_sqlite.sql").is_none());
    let partial = parsed
        .partial_parse_skip("sql/trigger_sqlite.sql")
        .expect("the unsupported trigger body remains disclosed");
    assert_eq!(partial.reason_code, SkipReasonCode::ParseError);
    assert!(partial.reason.starts_with("partial_parse:"));

    let batch = parse_batch(&[(Path::new("sql/trigger_sqlite.sql"), &source)]);
    assert_eq!(batch.files.len(), 1, "partial parse prefix remains usable");
    assert_eq!(
        batch.skipped.len(),
        1,
        "coverage warning travels beside the file"
    );
    assert!(batch.skipped[0].reason.starts_with("partial_parse:"));
}

#[test]
fn sqlite_trigger_recovery_ignores_quoted_and_comment_delimiters() {
    let source = r#"CREATE TABLE a1 (id INTEGER);
CREATE TEMP TRIGGER trg AFTER INSERT ON a1
BEGIN
  UPDATE a1 SET id = CASE WHEN id = 0 THEN 2 ELSE 1 END;
  SELECT 'x''; END; y' /* ; END; */; -- ; END;
END; CREATE TABLE "tail" (id INTEGER);
"#;
    let path = Path::new("fixture.sql");
    let parsed = parse_source(path, source).unwrap();
    assert!(
        parsed
            .symbols
            .iter()
            .any(|symbol| { symbol.name.trim_matches('"') == "tail" && symbol.start_line == 6 })
    );
    assert!(parsed.has_syntax_errors);
    assert!(
        parsed
            .partial_parse_reason
            .as_deref()
            .unwrap()
            .contains("surrounding")
    );

    let missing_end = source.replace("END; CREATE TABLE", "CREATE TABLE");
    let malformed = parse_source(path, &missing_end).unwrap();
    assert!(malformed.has_syntax_errors);
    assert!(
        malformed
            .partial_parse_reason
            .as_deref()
            .is_none_or(|reason| !reason.contains("surrounding"))
    );
}

#[test]
fn sqlite_recovery_retains_declarations_between_multiple_triggers() {
    let source = "CREATE TABLE a (id integer);\n\
        CREATE TRIGGER tr1 AFTER INSERT ON a BEGIN UPDATE a SET id = 2; END;\n\
        CREATE TABLE middle (id integer);\n\
        CREATE TRIGGER tr2 AFTER INSERT ON middle BEGIN UPDATE middle SET id = 2; END;\n\
        CREATE TABLE tail (id integer);";
    let parsed = parse_source(Path::new("multiple.sql"), source).unwrap();
    let declarations: Vec<_> = parsed
        .symbols
        .iter()
        .map(|symbol| (symbol.name.as_str(), symbol.start_line))
        .collect();
    assert_eq!(declarations, [("a", 1), ("middle", 3), ("tail", 5)]);
    assert!(parsed.has_syntax_errors);
    assert!(
        parsed
            .partial_parse_reason
            .as_deref()
            .unwrap()
            .contains("surrounding")
    );
}

#[test]
fn sqlite_recovery_refuses_ddl_after_a_missing_trigger_statement_separator() {
    let source = "CREATE TABLE a (id integer);\n\
        CREATE TRIGGER tr1 AFTER INSERT ON a BEGIN\n\
        UPDATE a SET id = 2\n\
        CREATE TABLE between_stmts (id integer);\n\
        END;\n\
        CREATE TABLE tail (id integer);";
    let parsed = parse_source(Path::new("malformed.sql"), source).unwrap();
    assert!(parsed.has_syntax_errors);
    assert!(parsed.symbols.iter().any(|symbol| symbol.name == "a"));
    assert!(
        parsed
            .partial_parse_reason
            .as_deref()
            .unwrap()
            .contains("may omit later")
    );
}

#[test]
fn objective_c_superclasses_and_categories_do_not_become_classes() {
    let parsed = parse_fixture("objc/inherit_category.m");
    assert!(
        !parsed
            .symbols
            .iter()
            .any(|symbol| symbol.name == "NSObject")
    );
    assert!(!parsed.symbols.iter().any(|symbol| symbol.name == "Extra"));
    assert_eq!(
        parsed
            .symbols
            .iter()
            .filter(|symbol| symbol.name == "Base")
            .count(),
        4,
        "interface, category, implementation and implementation category belong to Base"
    );
}
