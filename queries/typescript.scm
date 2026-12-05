; Anonymous default callable values own their deferred bodies (nw-794).
; Named defaults retain their declaration symbol; ordinary callbacks and
; function-valued object properties are deliberately outside this rule.
(export_statement
  "default"
  value: [
    (function_expression !name)
    (generator_function !name)
    (arrow_function)
  ] @definition.default_function)

; Function declarations
(function_declaration
  name: (identifier) @name) @definition.function

; Generator declarations (nw-791): `function* g()`, `async function* g()`,
; `export default function* g()`. Without a symbol their bodies read as
; top-level code and their callers got no edge.
(generator_function_declaration
  name: (identifier) @name) @definition.function

(function_signature
  name: (identifier) @name) @definition.function

; Named function expressions assigned to variables
(lexical_declaration
  (variable_declarator
    name: (identifier) @name
    value: [(arrow_function) (function_expression) (generator_function)])) @definition.function

(variable_declaration
  (variable_declarator
    name: (identifier) @name
    value: [(arrow_function) (function_expression) (generator_function)])) @definition.function

; Export-wrapped arrow functions
(export_statement
  (lexical_declaration
    (variable_declarator
      name: (identifier) @name
      value: (arrow_function)))) @definition.function

; CommonJS exports (nw-687): `module.exports.X = function|arrow` and
; `exports.X = function|arrow` define X, and so does a generator (`function*`).
; Only function values: re-exporting an existing binding
; (`module.exports.x = x`) defines nothing new, and a plain
; `obj.handler = function` stays a non-definition (the object must be exactly
; `module.exports` or `exports`).
(assignment_expression
  left: (member_expression
    object: (member_expression
      object: (identifier) @_module
      property: (property_identifier) @_exports)
    property: (property_identifier) @name)
  right: [(arrow_function) (function_expression) (generator_function)]
  (#eq? @_module "module")
  (#eq? @_exports "exports")) @definition.function

(assignment_expression
  left: (member_expression
    object: (identifier) @_exports
    property: (property_identifier) @name)
  right: [(arrow_function) (function_expression) (generator_function)]
  (#eq? @_exports "exports")) @definition.function

; Class declarations
(class_declaration
  name: (type_identifier) @name) @definition.class

(abstract_class_declaration
  name: (type_identifier) @name) @definition.class

; Method definitions
(method_definition
  name: (property_identifier) @name) @definition.method

(method_definition
  name: (private_property_identifier) @name) @definition.method

(method_signature
  name: (property_identifier) @name) @definition.method

(abstract_method_signature
  name: (property_identifier) @name) @definition.method

; Interface declarations
(interface_declaration
  name: (type_identifier) @name) @definition.interface

; Type alias declarations
(type_alias_declaration
  name: (type_identifier) @name) @definition.type

; Enum declarations
(enum_declaration
  name: (identifier) @name) @definition.enum

; Class properties (public field definitions)
(public_field_definition
  name: (property_identifier) @name) @definition.property

; TS constructor parameter properties: `constructor(private svc: Svc)` declares
; a class field. Only a parameter with an accessibility, `override` or `readonly` modifier
; of a method named `constructor` counts (nw-798).
(method_definition
  name: (property_identifier) @_ctor
  parameters: (formal_parameters
    [
      (required_parameter
        [(accessibility_modifier) (override_modifier) "readonly"]
        pattern: (identifier) @name) @definition.property
      (optional_parameter
        [(accessibility_modifier) (override_modifier) "readonly"]
        pattern: (identifier) @name) @definition.property
    ])
  (#eq? @_ctor "constructor"))

; Interface property signatures
(property_signature
  name: (property_identifier) @name) @definition.property

; Const declarations (non-function values)
(lexical_declaration
  kind: "const"
  (variable_declarator
    name: (identifier) @name
    value: (_) @_val)
  (#not-match? @_val "^(\\(|(async[ \t]+)?function|async[ \t]*\\(|async[ \t]+[A-Za-z_$][A-Za-z0-9_$]*[ \t]*=>|[A-Za-z_$][A-Za-z0-9_$]*[ \t]*=>|class)")) @definition.const

; Test-runner blocks (Jest/Vitest/Mocha): test('name', fn), it('name', fn),
; describe('name', fn). Captured as a definition so the calls inside the
; callback attach to this symbol. nw-688: the parser names it `<runner>
; <title>` (`describe getTier`), so a title can never shadow a real definition.
(call_expression
  function: (identifier) @_runner
  arguments: (arguments
    (string) @name
    [(arrow_function) (function_expression)])
  (#match? @_runner "^(test|it|describe)$")) @definition.function

; Call expressions
(call_expression
  function: (identifier) @name) @reference.call

(call_expression
  function: (member_expression
    property: (property_identifier) @name)) @reference.call

; Bare decorators: `@log` applies (calls) `log` with the decorated member.
; `@log(...)` is already a call_expression above; the bare form produced no
; reference, so `dead-code` reported `log` unused. A member form (`@a.b`) is
; left out: the decorator node has no receiver field, so it would arrive as a
; bare call to `b`.
(decorator
  (identifier) @name) @reference.call

; Import statements
(import_statement
  source: (string) @name) @reference.import

; Re-export source: `export * from './x'` / `export { A } from './x'`.
;
; nw-323 (defect C): `export_statement` was captured only inside
; `@definition.*` patterns for export-wrapped declarations, so the re-export
; SOURCE was never captured as an import. A barrel file therefore had zero
; imports, `ImportGraph::imports_of` returned empty for it, and the re-export
; tier in resolve.rs had nothing to walk. Rust does not have this hole because
; `use_declaration` covers `pub use` and is captured whole.
(export_statement
  source: (string) @name) @reference.import

; Object construction: `new Foo(...)`.
;
; nw-323 (defect D): `new_expression` appeared in NEITHER typescript.scm nor
; javascript.scm -- only in the *_types.scm files, which feed the type
; environment and NOT the edge set (`resolve_references_with_context` takes that
; argument as `_type_envs`). `NotFoundError` and `NotificationService` are
; consumed almost exclusively via `new`, so they had ZERO inbound references
; before resolution even began -- which is why `impact --min-score 0 --depth 10`
; still returned 0 for them. The edges were ABSENT, not pruned.
(new_expression
  constructor: (identifier) @name) @reference.call

; Extends (class heritage)
(class_heritage
  (extends_clause
    value: (identifier) @name)) @reference.extends

; Implements clause
(implements_clause
  (type_identifier) @name) @reference.implements

; Instance property: this.prop = value
(assignment_expression
  left: (member_expression
    object: (this)
    property: (property_identifier) @name)) @definition.property

; ── Type references (USES edges) ────────────────────────────────────
; Parameter type annotation
(required_parameter
  type: (type_annotation
    (type_identifier) @name)) @reference.type_ref

; Optional parameter type annotation
(optional_parameter
  type: (type_annotation
    (type_identifier) @name)) @reference.type_ref

; Return type annotation on function declarations
(function_declaration
  return_type: (type_annotation
    (type_identifier) @name)) @reference.type_ref

; Return type annotation on function signatures
(function_signature
  return_type: (type_annotation
    (type_identifier) @name)) @reference.type_ref

; Return type annotation on method definitions
(method_definition
  return_type: (type_annotation
    (type_identifier) @name)) @reference.type_ref

; Return type annotation on method signatures
(method_signature
  return_type: (type_annotation
    (type_identifier) @name)) @reference.type_ref

; Return type annotation on arrow functions
(arrow_function
  return_type: (type_annotation
    (type_identifier) @name)) @reference.type_ref

; Variable type annotation
(variable_declarator
  type: (type_annotation
    (type_identifier) @name)) @reference.type_ref

; Generic type argument
(generic_type
  (type_identifier) @name) @reference.type_ref

; Property type annotation on public fields
(public_field_definition
  type: (type_annotation
    (type_identifier) @name)) @reference.type_ref

; ── Field access (ACCESSES edges) ───────────────────────────────────
; Property read: obj.field
(member_expression
  property: (property_identifier) @name) @reference.read_access
