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
[
  (class_declaration
    name: (identifier) @name)
  (class
    name: (identifier) @name)
] @definition.class

; Method definitions
(method_definition
  name: (property_identifier) @name) @definition.method

(method_definition
  name: (private_property_identifier) @name) @definition.method

; Class properties (field definitions)
(field_definition
  property: (property_identifier) @name) @definition.property

; Const declarations (non-function values), MODULE SCOPE ONLY.
;
; nw-150: this previously matched at any nesting depth, so a block-local
; `const where = { class_id: ... }` inside an else-branch became a
; first-class graph symbol -- and, once call resolution bound `.where(..)`
; method calls to it, the single most-depended-on symbol in a 193k-symbol
; graph. Anchoring to `program`/`export_statement` keeps exported and
; module-level constants (which are genuine API surface) while excluding
; function- and block-locals, which are not addressable from outside.
(program
  (lexical_declaration
    kind: "const"
    (variable_declarator
      name: (identifier) @name
      value: (_) @_val)
    (#not-match? @_val "^(\\(|(async[ \t]+)?function|async[ \t]*\\(|async[ \t]+[A-Za-z_$][A-Za-z0-9_$]*[ \t]*=>|[A-Za-z_$][A-Za-z0-9_$]*[ \t]*=>|class)")) @definition.const)

(export_statement
  (lexical_declaration
    kind: "const"
    (variable_declarator
      name: (identifier) @name
      value: (_) @_val)
    (#not-match? @_val "^(\\(|(async[ \t]+)?function|async[ \t]*\\(|async[ \t]+[A-Za-z_$][A-Za-z0-9_$]*[ \t]*=>|[A-Za-z_$][A-Za-z0-9_$]*[ \t]*=>|class)")) @definition.const)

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

; Call expressions (function calls)
(call_expression
  function: (identifier) @name) @reference.call

(call_expression
  function: (member_expression
    property: (property_identifier) @name)) @reference.call

; Import statements (ES modules)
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

; require() calls. nw-688: only `require` itself -- without the #eq? this
; matched ANY identifier call whose first argument is a string, so
; `describe('getTier', ..)` and `loadFixture('./x')` were imports.
(call_expression
  function: (identifier) @_require
  arguments: (arguments (string) @name)
  (#eq? @_require "require")) @reference.import

; JSX opening element — component reference
(jsx_opening_element
  name: (identifier) @name) @reference.call

; JSX self-closing element — component reference
(jsx_self_closing_element
  name: (identifier) @name) @reference.call

; Instance property: this.prop = value
(assignment_expression
  left: (member_expression
    object: (this)
    property: (property_identifier) @name)) @definition.property

; ── Field access (ACCESSES edges) ───────────────────────────────────
; Property read: obj.field
(member_expression
  property: (property_identifier) @name) @reference.read_access

; Bare decorators: `@log` applies (calls) `log` with the decorated member.
; `@log(...)` is already a call_expression; the bare form produced no
; reference, so `dead-code` reported `log` unused. A member form (`@a.b`) is
; left out: the decorator node has no receiver field, so it would arrive as a
; bare call to `b`.
(decorator
  (identifier) @name) @reference.call

