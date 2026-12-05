; Function declarations
(function_declaration
  name: (identifier) @name) @definition.function

; Method declarations
(method_declaration
  name: (field_identifier) @name) @definition.method

; Struct type specs (mapped to class)
(type_declaration
  (type_spec
    name: (type_identifier) @name
    type: (struct_type))) @definition.class

; Interface type specs
(type_declaration
  (type_spec
    name: (type_identifier) @name
    type: (interface_type))) @definition.interface

; Type aliases (simple identifier types)
(type_declaration
  (type_spec
    name: (type_identifier) @name
    type: (type_identifier))) @definition.type

; Type aliases (slice, map, channel, etc.)
(type_declaration
  (type_spec
    name: (type_identifier) @name
    type: (slice_type))) @definition.type

(type_declaration
  (type_spec
    name: (type_identifier) @name
    type: (map_type))) @definition.type

(type_declaration
  (type_spec
    name: (type_identifier) @name
    type: (function_type))) @definition.type

(type_declaration
  (type_spec
    name: (type_identifier) @name
    type: (array_type))) @definition.type

(type_declaration
  (type_spec
    name: (type_identifier) @name
    type: (channel_type))) @definition.type

; Interface method declarations
(method_elem
  name: (field_identifier) @name) @definition.method

; Const declarations
(const_declaration
  (const_spec
    name: (identifier) @name)) @definition.const

; Package-level var declarations
(var_declaration
  (var_spec
    name: (identifier) @name)) @definition.variable

; Struct field declarations
(field_declaration
  name: (field_identifier) @name) @definition.field

; Call expressions
(call_expression
  function: (identifier) @name) @reference.call

; Generic calls parse the instantiated callee as a type_instantiation_expression.
(call_expression
  function: (type_instantiation_expression
    type: (type_identifier) @name)) @reference.call

(call_expression
  function: (type_instantiation_expression
    type: (qualified_type name: (type_identifier) @name))) @reference.call

; A one-type-argument generic call with multiple value arguments is parsed by
; this grammar as an index_expression callee (`pkg.Apply[T](x, y)`). Requiring
; a selector operand avoids treating ordinary `callbacks[i]()` as a call to
; `callbacks`.
(call_expression
  function: (index_expression
    operand: (selector_expression
      field: (field_identifier) @name)
    index: (identifier))) @reference.call

; A one-value-argument `pkg.Apply[T](x)` is ambiguous in Go syntax: this
; grammar emits type_conversion_expression for both generic calls and generic
; type conversions. The resolver admits it only for an exact imported generic
; function target; non-callable type conversions are dropped there.
(type_conversion_expression
  type: (generic_type
    type: (qualified_type
      name: (type_identifier) @name))) @reference.call

(type_conversion_expression
  type: (generic_type
    type: (type_identifier) @name)) @reference.call

(call_expression
  function: (selector_expression
    field: (field_identifier) @name)) @reference.call

; Import specs
(import_spec
  path: (interpreted_string_literal) @name) @reference.import

; ── Type references (USES edges) ────────────────────────────────────
; Parameter type: func foo(x MyType)
(parameter_declaration
  type: (type_identifier) @name) @reference.type_ref

; Return type: func foo() MyType
(function_declaration
  result: (type_identifier) @name) @reference.type_ref

; Method return type
(method_declaration
  result: (type_identifier) @name) @reference.type_ref

; Struct field type: FieldName MyType
(field_declaration
  type: (type_identifier) @name) @reference.type_ref

; Var/const type: var x MyType
(var_spec
  type: (type_identifier) @name) @reference.type_ref

; Pointer type: *MyType
(pointer_type
  (type_identifier) @name) @reference.type_ref

; Slice type: []MyType
(slice_type
  element: (type_identifier) @name) @reference.type_ref

; ── Field access (ACCESSES edges) ───────────────────────────────────
; Selector expression: obj.Field
(selector_expression
  field: (field_identifier) @name) @reference.read_access

; Package identity keeps external package tests outside private sibling access.
(package_clause
  (package_identifier) @name) @reference.package
