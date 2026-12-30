//! Dart code generator for csilgen (WASM module).
//!
//! Discovered dynamically as `--target dart` from `csilgen_dart_generator.wasm`.
//! Emits idiomatic Dart 3 source: `final class` records with const constructors
//! and `required` named params, `sealed class` hierarchies for output choices
//! (exhaustive `switch`), transport-agnostic clients, server handler interfaces,
//! and verbose/compact routers. The generator emits *shapes and routing only*,
//! never wire bytes — the `csilgen_transport` package owns the CBOR wire.

use convert_case::{Case, Casing};
use csilgen_common::{
    CsilControlOperator, CsilFieldMetadata, CsilFieldVisibility, CsilGroupEntry,
    CsilGroupExpression, CsilGroupKey, CsilLiteralValue, CsilOccurrence, CsilRuleType,
    CsilServiceDefinition, CsilServiceDirection, CsilSizeConstraint, CsilSpecSerialized,
    CsilTypeExpression, CsilValidationConstraint, CsilgenError, GeneratedFile, GeneratedFiles,
    GenerationStats, GeneratorCapability, GeneratorConfig, GeneratorMetadata, GeneratorWarning,
    Result, WasmGeneratorInput, WasmGeneratorOutput, wasm_interface::*,
};
use std::collections::HashSet;

// ---------------------------------------------------------------------------
// WASM exports
// ---------------------------------------------------------------------------

#[unsafe(no_mangle)]
pub extern "C" fn get_metadata() -> *const u8 {
    let metadata = GeneratorMetadata {
        name: "dart-generator".to_string(),
        version: "1.0.0".to_string(),
        description: "Dart code generator (Dart 3, pure-Dart, Flutter-compatible)".to_string(),
        target: "dart".to_string(),
        capabilities: vec![
            GeneratorCapability::BasicTypes,
            GeneratorCapability::ComplexStructures,
            GeneratorCapability::Services,
            GeneratorCapability::FieldMetadata,
            GeneratorCapability::FieldVisibility,
            GeneratorCapability::ValidationConstraints,
        ],
        author: Some("CSIL Team".to_string()),
        homepage: None,
    };
    write_json(&metadata) as *const u8
}

#[unsafe(no_mangle)]
pub extern "C" fn allocate(size: usize) -> *mut u8 {
    let mut buf = Vec::with_capacity(size);
    let ptr = buf.as_mut_ptr();
    std::mem::forget(buf);
    ptr
}

#[unsafe(no_mangle)]
#[allow(clippy::not_unsafe_ptr_arg_deref)]
pub extern "C" fn deallocate(ptr: *mut u8, size: usize) {
    if !ptr.is_null() && size > 0 {
        unsafe {
            let _ = Vec::from_raw_parts(ptr, 0, size);
        }
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn generate(input_ptr: *const u8, input_len: usize) -> *mut u8 {
    match process_generation(input_ptr, input_len) {
        Ok(output) => write_json(&output),
        Err(_) => std::ptr::null_mut(),
    }
}

fn write_json<T: serde::Serialize>(value: &T) -> *mut u8 {
    let json = match serde_json::to_string(value) {
        Ok(j) => j,
        Err(_) => return std::ptr::null_mut(),
    };
    let bytes = json.as_bytes();
    let ptr = allocate(bytes.len() + 4);
    if ptr.is_null() {
        return std::ptr::null_mut();
    }
    unsafe {
        std::ptr::write(ptr as *mut u32, bytes.len() as u32);
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), ptr.add(4), bytes.len());
    }
    ptr
}

fn process_generation(
    input_ptr: *const u8,
    input_len: usize,
) -> std::result::Result<WasmGeneratorOutput, i32> {
    if input_ptr.is_null() || input_len == 0 || input_len > MAX_INPUT_SIZE {
        return Err(error_codes::INVALID_INPUT);
    }
    let bytes = unsafe { std::slice::from_raw_parts(input_ptr, input_len) };
    let s = std::str::from_utf8(bytes).map_err(|_| error_codes::INVALID_INPUT)?;
    let input: WasmGeneratorInput =
        serde_json::from_str(s).map_err(|_| error_codes::SERIALIZATION_ERROR)?;

    let (files, warnings) = generate_dart_output(&input.csil_spec, &input.config)
        .map_err(|_| error_codes::GENERATION_ERROR)?;

    let stats = GenerationStats {
        files_generated: files.len(),
        total_size_bytes: files.iter().map(|f| f.content.len()).sum(),
        services_count: input.csil_spec.service_count,
        fields_with_metadata_count: input.csil_spec.fields_with_metadata_count,
        generation_time_ms: 0,
        peak_memory_bytes: None,
    };
    Ok(WasmGeneratorOutput {
        files,
        warnings,
        stats,
    })
}

// ---------------------------------------------------------------------------
// Identifier mapping
// ---------------------------------------------------------------------------

// Dart reserved words / built-in identifiers that cannot be a plain member or
// type name. A CSIL name colliding with one is suffixed with `_` (a valid and
// idiomatic Dart escape) so the generated source still compiles. The wire key is
// never touched by this — only the Dart identifier is.
const DART_RESERVED: &[&str] = &[
    "abstract",
    "as",
    "assert",
    "async",
    "await",
    "base",
    "break",
    "case",
    "catch",
    "class",
    "const",
    "continue",
    "covariant",
    "default",
    "deferred",
    "do",
    "dynamic",
    "else",
    "enum",
    "export",
    "extends",
    "extension",
    "external",
    "factory",
    "false",
    "final",
    "finally",
    "for",
    "Function",
    "get",
    "hide",
    "if",
    "implements",
    "import",
    "in",
    "interface",
    "is",
    "late",
    "library",
    "mixin",
    "new",
    "null",
    "on",
    "operator",
    "part",
    "required",
    "rethrow",
    "return",
    "sealed",
    "set",
    "show",
    "static",
    "super",
    "switch",
    "sync",
    "this",
    "throw",
    "true",
    "try",
    "typedef",
    "var",
    "void",
    "when",
    "while",
    "with",
    "yield",
];

fn escape_reserved(name: &str) -> String {
    if DART_RESERVED.contains(&name) {
        format!("{name}_")
    } else {
        name.to_string()
    }
}

/// A Dart type name: `UpperCamelCase`. CSIL types are already PascalCase, so this
/// is effectively identity, but normalizing guards against snake/kebab spellings.
fn dart_type_name(name: &str) -> String {
    escape_reserved(&name.to_case(Case::Pascal))
}

/// The members a generated Dart enum already has: the `Enum` built-ins and the
/// members the generator declares on it.
const DART_ENUM_TAKEN: &[&str] = &[
    "values",
    "index",
    "name",
    "hashCode",
    "runtimeType",
    "toString",
    "noSuchMethod",
    "wireValue",
    "wireNumber",
    "fromWire",
    "fromNumber",
    "toJson",
    "_byNumber",
];

/// One `lowerCamelCase` member identifier for each text enum value. The words are
/// joined the way earlier output named them (`calendars.read` is
/// `calendarsRead`), so a plain value keeps its name. A keyword, a leading digit
/// or a member the enum already has gets the word `v` first (`vClass`, `v2fa`).
fn dart_enum_members(values: &[&str]) -> Vec<String> {
    csilgen_common::member_idents(
        values,
        |words| words.join("_").to_ascii_uppercase().to_case(Case::Camel),
        |ident| {
            ident.starts_with(|c: char| c.is_ascii_alphabetic())
                && !DART_RESERVED.contains(&ident)
                && !DART_ENUM_TAKEN.contains(&ident)
        },
    )
}

fn dart_text_enum<'a>(
    ty: &'a CsilTypeExpression,
    aliases: &std::collections::HashMap<String, CsilTypeExpression>,
) -> Option<&'a str> {
    if let CsilTypeExpression::Constrained { base_type, .. } = ty {
        return dart_text_enum(base_type, aliases);
    }
    if let CsilTypeExpression::Reference(name) = ty
        && let Some(CsilTypeExpression::Choice(arms)) = aliases.get(name)
        && csilgen_common::text_enum_members(arms).is_some()
    {
        Some(name)
    } else {
        None
    }
}

fn dart_member_name(name: &str) -> String {
    escape_reserved(&name.to_case(Case::Camel))
}

/// The verbatim wire key for a group entry's key — never case-transformed, so a
/// Dart client and a Go/Python/TS peer agree on the CBOR map keys.
fn wire_key(key: &CsilGroupKey) -> Option<String> {
    match key {
        CsilGroupKey::Bare(name) => Some(name.clone()),
        CsilGroupKey::Literal(CsilLiteralValue::Text(name)) => Some(name.clone()),
        _ => None,
    }
}

/// The Dart member name plus verbatim wire key for an entry, or `None` for a
/// keyless/typed-key entry that has no stable name (skipped consistently across
/// every emitter so a field is never half-declared).
fn entry_names(entry: &CsilGroupEntry) -> Option<(String, String)> {
    let wire = match &entry.key {
        Some(key) => wire_key(key)?,
        None => match &entry.value_type {
            CsilTypeExpression::Reference(name) | CsilTypeExpression::Builtin(name) => name.clone(),
            _ => return None,
        },
    };
    Some((dart_member_name(&wire), wire))
}

// ---------------------------------------------------------------------------
// Type mapping
// ---------------------------------------------------------------------------

/// In-memory Dart type chosen for the CSIL `decimal` core type. The wire form is
/// CBOR tag 4 either way; this only changes the generated field's static type.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DecimalMapping {
    /// Emit a self-contained `CsilDecimal` helper (no third-party dependency).
    Csil,
    /// Use `package:decimal`'s `Decimal`.
    Library,
}

/// Which client surface(s) to emit. Only the transport seam (the byte carrier that
/// performs the round-trip) and the per-method return types turn async; the codec
/// stays synchronous because it does no I/O. `Both` is the default so every consumer
/// keeps the blocking client they had plus an async twin, and can opt down to one
/// shape explicitly.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ClientStyle {
    /// Blocking-only client at `services.gen.dart` (today's output, unchanged).
    Sync,
    /// `Future`-returning client, a drop-in replacement at `services.gen.dart` with
    /// the same symbol names. For hosts whose carrier is async.
    Async,
    /// Emit both — the sync client at `services.gen.dart` plus an async twin at
    /// `services.async.gen.dart` whose symbols carry an `Async` marker so the two
    /// coexist in one package (and one barrel) without name collisions. Default.
    Both,
}

/// The shape of one emitted client file: whether its methods are async and the
/// symbol marker that keeps an async twin distinct from the sync client when both
/// are emitted into the same package. `marker` is empty for a stand-alone client
/// (sync, or async-as-drop-in) and `"Async"` for the twin in `Both` mode.
#[derive(Debug, Clone, Copy)]
struct ClientShape {
    is_async: bool,
    marker: &'static str,
}

impl ClientShape {
    /// `async ` keyword (trailing space) for the method body opener, else empty.
    fn async_kw(&self) -> &'static str {
        if self.is_async { "async " } else { "" }
    }

    /// `await ` keyword (trailing space) before the transport call, else empty.
    fn await_kw(&self) -> &'static str {
        if self.is_async { "await " } else { "" }
    }

    /// Wrap a method's return type in `Future<...>` when async.
    fn ret(&self, ty: &str) -> String {
        if self.is_async {
            format!("Future<{ty}>")
        } else {
            ty.to_string()
        }
    }

    /// The transport seam type name (`CsilTransport`, or `AsyncCsilTransport` for
    /// the twin).
    fn transport_name(&self) -> String {
        format!("{}CsilTransport", self.marker)
    }

    /// A per-service client class name (`FooClient`, or `FooAsyncClient` for the twin).
    fn client_name(&self, base: &str) -> String {
        format!("{base}{}Client", self.marker)
    }
}

/// The client files `style` emits, in file order. The emitter and the derived-name
/// reservation both read this, so a class name is reserved only when it is emitted.
fn client_shapes(style: ClientStyle) -> Vec<ClientShape> {
    match style {
        ClientStyle::Sync => vec![ClientShape {
            is_async: false,
            marker: "",
        }],
        ClientStyle::Async => vec![ClientShape {
            is_async: true,
            marker: "",
        }],
        ClientStyle::Both => vec![
            ClientShape {
                is_async: false,
                marker: "",
            },
            ClientShape {
                is_async: true,
                marker: "Async",
            },
        ],
    }
}

/// Whether the client and the server surface are emitted. A package carries both,
/// because its genquickstart uses both. The emitter and the derived-name reservation
/// share this, so a handler or client name is reserved only when it is emitted.
fn emitted_surfaces(surface: &Surface, pkg_mode: bool) -> (bool, bool) {
    let both = pkg_mode && !matches!(surface, Surface::TypesOnly);
    (
        matches!(surface, Surface::Client) || both,
        matches!(surface, Surface::Server) || both,
    )
}

struct DartConfig {
    decimal_mapping: DecimalMapping,
    library_name: String,
    client_style: ClientStyle,
}

impl DartConfig {
    fn decimal_dart_type(&self) -> &'static str {
        match self.decimal_mapping {
            DecimalMapping::Csil => "CsilDecimal",
            DecimalMapping::Library => "Decimal",
        }
    }
}

/// Map a CSIL type expression to its idiomatic Dart type. Optional occurrence
/// becomes a nullable `T?`. A fixed-shape tuple becomes a Dart 3 record type
/// (positional, or named when its entries are keyed) — the one place Dart 3's
/// records beat the older generators' anonymous-struct fallbacks.
fn map_type(
    type_expr: &CsilTypeExpression,
    occurrence: &Option<CsilOccurrence>,
    decimal: &str,
) -> String {
    let base = match type_expr {
        CsilTypeExpression::Builtin(name) => match name.as_str() {
            // `nint` is a signed integer on the wire (negative-only domain), so it
            // shares Dart's `int`; the CBOR codec already handles negative majors.
            "int" | "uint" | "nint" => "int".to_string(),
            "float" | "float16" | "float32" | "float64" => "double".to_string(),
            // `tstr`/`bstr` are the CDDL spellings; map identically to text/bytes.
            "text" | "tstr" => "String".to_string(),
            "bytes" | "bstr" => "Uint8List".to_string(),
            "bool" => "bool".to_string(),
            "date" => "String".to_string(),
            // CBOR tag 0, RFC3339, UTC; Dart's DateTime carries it (kept UTC). A
            // `cddl_time` is the same instant; only its wire form (tag 1) differs.
            "timestamp" | "cddl_time" => "DateTime".to_string(),
            "decimal" => decimal.to_string(),
            // `any`/`null`/`nil` carry no single static type — `Object?` is Dart's
            // top type and is already nullable, so the occurrence guard below won't
            // double the `?`.
            "any" | "nil" | "null" | "undefined" => "Object?".to_string(),
            "true" | "false" => "bool".to_string(),
            other => dart_type_name(other),
        },
        CsilTypeExpression::Reference(name) => dart_type_name(name),
        CsilTypeExpression::Array { element_type, .. } => {
            format!("List<{}>", map_type(element_type, &None, decimal))
        }
        CsilTypeExpression::Map { key, value, .. } => {
            format!(
                "Map<{}, {}>",
                map_type(key, &None, decimal),
                map_type(value, &None, decimal)
            )
        }
        CsilTypeExpression::Tuple(group) => dart_record_type(group, decimal),
        CsilTypeExpression::Constrained { base_type, .. } => {
            // `.size`/`.regex`/comparison constraints are validation, not a type;
            // map the base and re-apply occurrence at the outer call.
            return map_type(base_type, occurrence, decimal);
        }
        CsilTypeExpression::Literal(value) => match value {
            CsilLiteralValue::Integer(_) => "int".to_string(),
            CsilLiteralValue::Float(_) => "double".to_string(),
            CsilLiteralValue::Text(_) => "String".to_string(),
            CsilLiteralValue::Bool(_) => "bool".to_string(),
            CsilLiteralValue::Bytes(_) => "Uint8List".to_string(),
            CsilLiteralValue::Null | CsilLiteralValue::Array(_) => "Object?".to_string(),
        },
        // A choice of text plus string literals (`text / "a" / "b"`) is a closed
        // string set — its wire form is just the string, so `String` is both
        // idiomatic and what the (de)serialization cast expects.
        CsilTypeExpression::Choice(choices) if is_string_choice(choices) => "String".to_string(),
        // A closed set of integer literals (`1 / 2 / 3`) is an int enum — its wire
        // form is the bare integer, so `int` is both idiomatic and what the codec casts.
        CsilTypeExpression::Choice(choices) if is_int_choice(choices) => "int".to_string(),
        // Other inline choices/compound forms have no single static Dart type;
        // `Object?` keeps the field usable while a top-level choice rule gets a
        // proper sealed hierarchy.
        _ => "Object?".to_string(),
    };

    // `Object?` (and any other already-nullable mapping) must not gain a second
    // `?` — `Object??` is a syntax error.
    match occurrence {
        Some(CsilOccurrence::Optional) if !base.ends_with('?') => format!("{base}?"),
        _ => base,
    }
}

/// A choice whose members are all integer literals (`1 / 2 / 3`) — a closed int
/// set (an int enum). Mapped to `int` (see `map_type`) rather than a sealed class,
/// because the wire carries the bare integer, which is its own discriminant.
///
/// This is a SUB-classifier, used only to pick the precise Dart static type once
/// `csilgen_common::all_literal` has already confirmed the choice is an enum at
/// all (any-kind-mix) — never as an enum-vs-union proxy on its own, since it
/// returns `false` for a mixed-kind all-literal choice like `"a" / 1` (that is
/// still an `Enum` per the shared contract, just not a uniform-int one).
fn is_int_choice(choices: &[CsilTypeExpression]) -> bool {
    !choices.is_empty()
        && choices.iter().all(|c| {
            matches!(
                csilgen_common::choice_arm_literal(c),
                Some(CsilLiteralValue::Integer(_))
            )
        })
}

/// The declaration-order arm class name for one union variant: a reference member
/// keeps its type name (`ResultOk`) so the host pattern-matches by meaning, while a
/// builtin/literal member is named positionally (`IdOrNameVariant0`). The variant
/// index (declaration order) is the tagged-sum discriminant on the wire.
fn union_arm_name(base: &str, index: usize, choice: &CsilTypeExpression) -> String {
    match choice {
        CsilTypeExpression::Reference(ref_name) => format!("{base}{}", dart_type_name(ref_name)),
        _ => format!("{base}Variant{index}"),
    }
}

/// The unions (real tagged-sum choices — at least one non-literal arm, per
/// `csilgen_common::all_literal`, NOT merely "not a uniform string/int enum")
/// keyed by the raw rule name a `Reference` carries, with their declaration-
/// ordered variant types. The codec encodes/decodes a union as
/// `[variant_index, value]`. A mixed-kind all-literal choice (`"a" / 1`) is
/// excluded here — it is an `Enum` per the shared classifier, not a `Union`,
/// even though neither `is_string_choice` nor `is_int_choice` holds for it.
fn union_choices(
    spec: &CsilSpecSerialized,
) -> std::collections::HashMap<String, Vec<CsilTypeExpression>> {
    spec.rules
        .iter()
        .filter_map(|rule| {
            let choices = match &rule.rule_type {
                CsilRuleType::TypeChoice(cs) => cs.clone(),
                CsilRuleType::TypeDef(CsilTypeExpression::Choice(cs)) => cs.clone(),
                _ => return None,
            };
            if csilgen_common::all_literal(&choices) {
                None
            } else {
                Some((rule.name.clone(), choices))
            }
        })
        .collect()
}

/// A choice whose members are ALL string literals (`"a" / "b" / "c"`) — a closed
/// string set (a string enum). Mapped to `String` (see `map_type`) rather than a
/// sealed class, because the wire form is the literal string itself, which is its
/// own discriminant.
///
/// A choice that ALSO has a general `text`/`tstr` arm (`text / "a" / "b"`) is a
/// MIXED union, not a closed set: the general arm accepts any string, so the wire
/// form must be a tagged sum `[variant_index, value]` to disambiguate "the literal
/// `a`" from "some other string that merely equals `a`". Collapsing that case to a
/// bare `String` (as this function used to, by only requiring at least one text
/// literal rather than requiring every arm to be one) silently dropped the tag and
/// broke the wire contract for the mixed shape.
///
/// This is a SUB-classifier (see `is_int_choice`'s doc comment) — it returns
/// `false` for a mixed-kind all-literal choice (`"a" / 1`), which is still an
/// `Enum`, just not a uniform-string one; callers deciding enum-vs-union must use
/// `csilgen_common::all_literal` instead.
fn is_string_choice(choices: &[CsilTypeExpression]) -> bool {
    !choices.is_empty()
        && choices.iter().all(|c| {
            matches!(
                csilgen_common::choice_arm_literal(c),
                Some(CsilLiteralValue::Text(_))
            )
        })
}

/// A Dart 3 record type for a CSIL tuple: `(int, String)` positional, or
/// `({int tag, String value})` when every slot is keyed.
fn dart_record_type(group: &CsilGroupExpression, decimal: &str) -> String {
    let all_keyed =
        !group.entries.is_empty() && group.entries.iter().all(|e| wire_key_of_entry(e).is_some());
    if all_keyed {
        let fields: Vec<String> = group
            .entries
            .iter()
            .map(|e| {
                let name = dart_member_name(&wire_key_of_entry(e).unwrap());
                format!("{} {name}", map_type(&e.value_type, &e.occurrence, decimal))
            })
            .collect();
        format!("({{{}}})", fields.join(", "))
    } else {
        let fields: Vec<String> = group
            .entries
            .iter()
            .map(|e| map_type(&e.value_type, &e.occurrence, decimal))
            .collect();
        format!("({})", fields.join(", "))
    }
}

fn wire_key_of_entry(entry: &CsilGroupEntry) -> Option<String> {
    entry.key.as_ref().and_then(wire_key)
}

// ---------------------------------------------------------------------------
// Hoisting inline (anonymous) choices/groups to synthesized named types
// ---------------------------------------------------------------------------
//
// A record field (or array element / map value / tuple element) whose type is
// an inline `Choice` with at least one non-literal arm has no nameable Dart
// type: `map_type` can emit `String`/`int` for an all-literal choice (the wire
// is the bare literal, its own discriminant), but a *mixed* choice needs a
// `sealed class` hierarchy, and Dart's sealed classes must be nominal — there
// is no such thing as an anonymous sealed class inline in a field position.
// Likewise an inline `Group` (`{ ... }` with no rule behind it) has no record
// class to route through. `csilgen_common::hoist_inline_composites` (called
// from `DartGenerator::generate`) synthesizes a named type for each such
// position (`<OwnerRuleName>_<field>[_item|_key|_value|_<slot>]`), appends it
// to the spec as an ordinary rule, and rewrites the field's type to a
// `Reference` to it — so every existing code path that already knows how to
// emit/codec a *named* choice or record (generate_sealed_choice/generate_record,
// the `records`/`unions`/`aliases` maps, dart_to_cbor_expr/dart_from_cbor_expr's
// Reference branches) picks it up with zero further changes. An all-literal
// choice (uniform-kind OR mixed-kind — any arm mix, per the shared classifier's
// contract) is deliberately left un-hoisted (`hoist_all_literal_choices:
// false`, matching TypeScript/Java): `map_type`/`dart_to_cbor_expr`/
// `dart_from_cbor_expr` already special-case a direct all-literal `Choice` in
// that shape — hoisting would only detour through a pointless `typedef` alias.

// ---------------------------------------------------------------------------
// Spec walking helpers
// ---------------------------------------------------------------------------

fn type_uses_builtin(type_expr: &CsilTypeExpression, builtin: &str) -> bool {
    match type_expr {
        CsilTypeExpression::Builtin(name) => name == builtin,
        CsilTypeExpression::Array { element_type, .. } => type_uses_builtin(element_type, builtin),
        CsilTypeExpression::Map { key, value, .. } => {
            type_uses_builtin(key, builtin) || type_uses_builtin(value, builtin)
        }
        CsilTypeExpression::Choice(choices) => {
            choices.iter().any(|c| type_uses_builtin(c, builtin))
        }
        CsilTypeExpression::Constrained { base_type, .. } => type_uses_builtin(base_type, builtin),
        CsilTypeExpression::Group(group) | CsilTypeExpression::Tuple(group) => group
            .entries
            .iter()
            .any(|e| type_uses_builtin(&e.value_type, builtin)),
        _ => false,
    }
}

fn spec_uses_builtin(spec: &CsilSpecSerialized, builtin: &str) -> bool {
    spec.rules.iter().any(|rule| match &rule.rule_type {
        CsilRuleType::GroupDef(group) => group
            .entries
            .iter()
            .any(|e| type_uses_builtin(&e.value_type, builtin)),
        CsilRuleType::TypeDef(t) => type_uses_builtin(t, builtin),
        CsilRuleType::TypeChoice(cs) => cs.iter().any(|c| type_uses_builtin(c, builtin)),
        CsilRuleType::GroupChoice(gs) => gs.iter().any(|g| {
            g.entries
                .iter()
                .any(|e| type_uses_builtin(&e.value_type, builtin))
        }),
        CsilRuleType::ServiceDef(svc) => svc.operations.iter().any(|op| {
            type_uses_builtin(&op.input_type, builtin)
                || type_uses_builtin(&op.output_type, builtin)
        }),
    })
}

/// A push op (`-> Event`) carries a `null` input type: the unary client method
/// then takes no request parameter and the router decodes no body.
fn is_null_input(type_expr: &CsilTypeExpression) -> bool {
    matches!(type_expr, CsilTypeExpression::Builtin(name) if name == "null" || name == "nil")
}

/// Reduce an output choice to its success type by dropping a top-level
/// `ServiceError` arm — the error half is surfaced by the transport, not returned.
fn success_type(type_expr: &CsilTypeExpression) -> CsilTypeExpression {
    if let CsilTypeExpression::Choice(choices) = type_expr {
        let kept: Vec<CsilTypeExpression> = choices
            .iter()
            .filter(|c| !matches!(c, CsilTypeExpression::Reference(name) if name == "ServiceError"))
            .cloned()
            .collect();
        match kept.len() {
            1 => kept.into_iter().next().unwrap(),
            0 => type_expr.clone(),
            _ => CsilTypeExpression::Choice(kept),
        }
    } else {
        type_expr.clone()
    }
}

fn control_operators(type_expr: &CsilTypeExpression) -> &[CsilControlOperator] {
    match type_expr {
        CsilTypeExpression::Constrained { constraints, .. } => constraints,
        _ => &[],
    }
}

fn service_has_channel_ops(def: &CsilServiceDefinition) -> bool {
    def.operations
        .iter()
        .any(|op| !matches!(op.direction, CsilServiceDirection::Unidirectional))
}

fn field_description(metadata: &[CsilFieldMetadata]) -> Option<&str> {
    metadata.iter().find_map(|m| match m {
        CsilFieldMetadata::Description(d) => Some(d.as_str()),
        _ => None,
    })
}

fn field_visibility(metadata: &[CsilFieldMetadata]) -> CsilFieldVisibility {
    metadata
        .iter()
        .find_map(|m| match m {
            CsilFieldMetadata::Visibility(v) => Some(v.clone()),
            _ => None,
        })
        .unwrap_or(CsilFieldVisibility::Bidirectional)
}

// ---------------------------------------------------------------------------
// Literals & strings
// ---------------------------------------------------------------------------

/// A safely-escaped single-quoted Dart string literal. Dart strings interpolate
/// `$` and `${...}`, so both the quote and the dollar must be escaped to keep an
/// arbitrary message/pattern a literal.
fn dart_string_lit(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('\'');
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '\'' => out.push_str("\\'"),
            '$' => out.push_str("\\$"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c => out.push(c),
        }
    }
    out.push('\'');
    out
}

/// `dart format`'s default page width (verified empirically against Dart 3.x's
/// "tall style" formatter: a rendered line at or under 80 columns is kept on one
/// line; over 80 it splits, with a single-argument call's sole argument moved to
/// its own indented line with a trailing comma — see `dart_wrap_call`).
const DART_PAGE_WIDTH: usize = 80;

/// Render `prefix + literal + suffix` on one line if that fits `DART_PAGE_WIDTH`,
/// otherwise the multi-line form `dart format` itself produces once a call's sole
/// string-literal argument doesn't fit inline: the literal alone on the next line,
/// two spaces deeper, with a trailing comma; `suffix` follows the closing paren at
/// `prefix`'s own indent. `prefix` must already include the line's leading
/// indentation and end at the open paren (e.g. `"    if (!RegExp("`).
fn dart_wrap_call(prefix: &str, literal: &str, suffix: &str) -> String {
    let one_line = format!("{prefix}{literal}{suffix}");
    if one_line.chars().count() <= DART_PAGE_WIDTH {
        format!("{one_line}\n")
    } else {
        let indent: String = prefix.chars().take_while(|c| *c == ' ').collect();
        format!("{prefix}\n  {indent}{literal},\n{indent}{suffix}\n")
    }
}

/// A `throw ArgumentError(message);` statement at the guard body's fixed 6-space
/// indent, wrapped the same way `dart format` would if `message` makes the line
/// overflow the page width (see `dart_wrap_call`).
fn dart_throw_argument_error(message: &str) -> String {
    dart_wrap_call(
        "      throw ArgumentError(",
        &dart_string_lit(message),
        ");",
    )
}

fn literal_to_dart(value: &CsilLiteralValue) -> String {
    match value {
        CsilLiteralValue::Text(t) => dart_string_lit(t),
        CsilLiteralValue::Integer(n) => n.to_string(),
        CsilLiteralValue::Float(f) => f.to_string(),
        CsilLiteralValue::Bool(b) => b.to_string(),
        CsilLiteralValue::Null => "null".to_string(),
        CsilLiteralValue::Bytes(b) => {
            let nums: Vec<String> = b.iter().map(|x| x.to_string()).collect();
            format!("Uint8List.fromList([{}])", nums.join(", "))
        }
        CsilLiteralValue::Array(items) => {
            let elems: Vec<String> = items.iter().map(literal_to_dart).collect();
            format!("[{}]", elems.join(", "))
        }
    }
}

// ---------------------------------------------------------------------------
// Generation entry point
// ---------------------------------------------------------------------------

enum Surface {
    Server,
    Client,
    TypesOnly,
}

/// Generate Dart source from a serialized CSIL spec. Public so the crate's
/// integration tests can assert on the emitted Dart without going through the
/// WASM boundary.
// A rule whose Dart class name equals one of these would shadow a `dart:core` /
// `dart:typed_data` type the generated code uses unqualified (`Map<K, V>`,
// `Future<T>`, ...) or clash with a class the generated runtime declares itself,
// and break the package. Such a rule is renamed to `<Name>Type`; its wire name
// stays the declared name.
const RESERVED_TYPE_NAMES: &[&str] = &[
    "AsyncCsilTransport",
    "CsilCbor",
    "CsilCodec",
    "CsilDecimal",
    "CsilTransport",
    "DateTime",
    "Exception",
    "FormatException",
    "Future",
    "List",
    "Map",
    "MapEntry",
    "Object",
    "String",
    "Uint8List",
];

/// Whether `body` uses the identifier `ident` as a whole word. A plain substring
/// test would also match a longer name such as `Uint8ListType` (a renamed rule)
/// and pull in an import the file never uses, which `dart analyze` rejects.
fn mentions(body: &str, ident: &str) -> bool {
    let is_ident = |c: char| c.is_ascii_alphanumeric() || c == '_' || c == '$';
    body.match_indices(ident).any(|(at, _)| {
        !body[..at].chars().next_back().is_some_and(is_ident)
            && !body[at + ident.len()..]
                .chars()
                .next()
                .is_some_and(is_ident)
    })
}

/// Which generated surfaces declare classes named after services.
#[derive(Clone, Copy)]
struct Emitted {
    client: bool,
    server: bool,
    client_style: ClientStyle,
}

/// The class names the generator builds from other rules: the per-service
/// client and handler names, `<ErrorArm>Refusal`, and each union arm class. A
/// rule that takes one of them would collide with the class made for its owner.
/// A name is in the set only when the emitter declares it for this target, so a
/// rule never moves for a class the output does not have.
fn derived_type_names(spec: &CsilSpecSerialized, emitted: Emitted) -> HashSet<String> {
    let mut names = HashSet::new();
    for rule in &spec.rules {
        match &rule.rule_type {
            CsilRuleType::ServiceDef(_) => {
                if emitted.client {
                    let base = service_base_name(spec, &rule.name);
                    for shape in client_shapes(emitted.client_style) {
                        names.insert(shape.client_name(&base));
                    }
                }
                if emitted.server {
                    names.insert(format!("{}Handler", dart_type_name(&rule.name)));
                }
            }
            CsilRuleType::GroupChoice(groups) => {
                let base = dart_type_name(&rule.name);
                names.extend((0..groups.len()).map(|i| format!("{base}Variant{i}")));
            }
            _ => {}
        }
    }
    for (name, choices) in union_choices(spec) {
        let base = dart_type_name(&name);
        names.extend(
            choices
                .iter()
                .enumerate()
                .map(|(i, choice)| union_arm_name(&base, i, choice)),
        );
    }
    for (_, _, arms) in spec.rpc_operations() {
        for arm in &arms[1..] {
            if let Some(name) = arm.rpc_variant_name() {
                names.insert(format!("{}Refusal", dart_type_name(name)));
            }
        }
    }
    names
}

/// The spec the emitter walks: mixed op boundaries and inline composites hoisted to
/// named rules first, so the rename passes below check the synthesized names too.
/// A synthesized rule comes after the user rules, so a clash renames it, not the
/// user rule.
fn prepare_spec(
    spec: &CsilSpecSerialized,
    decimal_type: &str,
    emitted: Emitted,
) -> CsilSpecSerialized {
    let spec = csilgen_common::hoist_op_union_boundaries(spec);
    let spec = csilgen_common::hoist_inline_composites(
        &spec,
        csilgen_common::HoistOptions {
            hoist_all_literal_choices: false,
        },
    );
    rename_spec(&spec, decimal_type, emitted)
}

/// Rename every rule whose Dart class name is reserved, derived from another
/// rule, or equal to an earlier rule's class name. A rename changes the names
/// derived from the renamed rule (its `Refusal` class, the union arm classes
/// named after it), so it repeats until no rule moves.
fn rename_spec(
    spec: &CsilSpecSerialized,
    decimal_type: &str,
    emitted: Emitted,
) -> CsilSpecSerialized {
    let mut spec = spec.clone();
    loop {
        let before = spec.declared_names.len();
        let derived = derived_type_names(&spec, emitted);
        spec = csilgen_common::rename_reserved(&spec, |name| {
            let ident = dart_type_name(name);
            ident == decimal_type
                || RESERVED_TYPE_NAMES.contains(&ident.as_str())
                || derived.contains(&ident)
        });
        spec = csilgen_common::rename_ident_collisions(&spec, dart_type_name);
        if spec.declared_names.len() == before {
            return spec;
        }
    }
}

pub fn generate_dart_code(
    spec: &CsilSpecSerialized,
    config: &GeneratorConfig,
) -> Result<GeneratedFiles> {
    generate_dart_output(spec, config).map(|(files, _)| files)
}

/// `generate_dart_code`, plus one warning for each rule renamed on the way.
pub fn generate_dart_output(
    spec: &CsilSpecSerialized,
    config: &GeneratorConfig,
) -> Result<(GeneratedFiles, Vec<GeneratorWarning>)> {
    let decimal_mapping = match config.options.get("decimal_mapping") {
        None => DecimalMapping::Csil,
        Some(v) => match v.as_str() {
            Some("csil") => DecimalMapping::Csil,
            Some("library") => DecimalMapping::Library,
            other => {
                return Err(CsilgenError::GenerationError(format!(
                    "Unknown decimal_mapping {other:?}. Supported: \"csil\", \"library\""
                )));
            }
        },
    };
    // The library mapping's `Decimal` comes from `package:decimal`, so a rule of
    // that name would clash with it the same way `CsilDecimal` does.
    let decimal_type = match decimal_mapping {
        DecimalMapping::Csil => "CsilDecimal",
        DecimalMapping::Library => "Decimal",
    };
    // Validated early (before any file is emitted) so a misconfigured value fails
    // loudly rather than silently degrading. Absent -> Both: the blocking client is
    // preserved and the async twin comes for free.
    let client_style = match config.options.get("client_style") {
        None => ClientStyle::Both,
        Some(v) => match v.as_str() {
            Some("sync") => ClientStyle::Sync,
            Some("async") => ClientStyle::Async,
            Some("both") => ClientStyle::Both,
            other => {
                return Err(CsilgenError::GenerationError(format!(
                    "Unknown client_style {other:?}. Supported: \"sync\", \"async\", \"both\""
                )));
            }
        },
    };

    let library_name = config
        .options
        .get("library_name")
        .and_then(|v| v.as_str())
        .unwrap_or("models")
        .to_string();

    // Package mode (a self-contained, publishable pub package) is opt-in per target
    // via the shared `emit_packages` array; pub scaffolding is emitted only when that
    // array names "dart". Parsed defensively so a missing/malformed option is "off".
    let emit_dart_package = config
        .options
        .get("emit_packages")
        .and_then(|v| v.as_array())
        .is_some_and(|arr| arr.iter().any(|e| e.as_str() == Some("dart")));

    let package_version = config
        .options
        .get("package_version")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("0.1.0")
        .to_string();

    // The pub package name must be a valid `lowercase_with_underscores` identifier:
    // prefer an explicit `package_name`, fall back to the library name, and normalize
    // either so an upstream PascalCase/kebab spelling still yields a publishable name.
    let package_name = sanitize_pub_name(
        config
            .options
            .get("package_name")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            // A path-style `package_name` is the cross-ecosystem source of truth; pub
            // wants only its tail. See `package_name_last_segment`.
            .map(csilgen_common::package_name_last_segment)
            .unwrap_or(&library_name),
    );

    // In package mode the barrel doubles as the package's public library entrypoint
    // (`package:<name>/<name>.dart`), so the library name follows the package name.
    let library_name = if emit_dart_package {
        package_name.clone()
    } else {
        library_name
    };

    let surface = match config.target.as_str() {
        "dart" | "dart-server" => Surface::Server,
        "dart-client" => Surface::Client,
        "dart-typesonly" => Surface::TypesOnly,
        other => {
            return Err(CsilgenError::GenerationError(format!(
                "Unknown dart sub-target '{other}'. Supported: dart, dart-server, dart-client, dart-typesonly"
            )));
        }
    };
    let (client, server) = emitted_surfaces(&surface, emit_dart_package);
    let emitted = Emitted {
        client,
        server,
        client_style,
    };
    let renamed = prepare_spec(spec, decimal_type, emitted);
    let warnings = csilgen_common::rename_warnings(&renamed, &config.target);
    let spec = &renamed;

    let cfg = DartConfig {
        decimal_mapping,
        library_name,
        client_style,
    };
    // Captured before `surface` is consumed: the RPC section emits a live carrier +
    // typed client only for a client surface, and the Events section emits router
    // dispatch only for a server surface (where the generated router lives).
    // In package mode the genquickstart demonstrates both the calling side (RPC +
    // Datagrams, over the client) and the handling side (Events, over the router), so a
    // package carries BOTH surfaces and the README shows both as live examples regardless
    // of which surface the requested target named. A flat build keeps the per-surface
    // gating. TypesOnly carries no services either way.
    let both_surfaces = emit_dart_package && !matches!(surface, Surface::TypesOnly);
    let client_surface = matches!(surface, Surface::Client) || both_surfaces;
    let server_surface = matches!(surface, Surface::Server) || both_surfaces;
    let wanted_transports = dart_wanted_transports(config);
    let dart = DartGenerator { cfg };
    let files = dart.generate(spec, surface, emit_dart_package)?;
    if emit_dart_package {
        let readme = dart_readme(
            spec,
            &package_name,
            client_surface,
            server_surface,
            dart.cfg.client_style,
            dart.cfg.decimal_mapping,
            wanted_transports,
        );
        let mut pkg = into_dart_package(files, &package_name, &package_version);
        // The README is opt-out: only an explicit `emit_readme: false` suppresses it.
        // Absent / non-bool / `true` all keep the prior behavior so existing consumers
        // see no change.
        let emit_readme =
            config.options.get("emit_readme").and_then(|v| v.as_bool()) != Some(false);
        if emit_readme {
            // The Quickstart carrier rides at the package root beside pubspec.yaml, not
            // under lib/. It is named `genquickstart.md` rather than `README.md` so it
            // never collides with a consumer's own hand-written `README.md`.
            pkg.push(GeneratedFile {
                path: "genquickstart.md".to_string(),
                content: readme,
            });
        }
        Ok((pkg, warnings))
    } else {
        Ok((files, warnings))
    }
}

/// Normalize an arbitrary name into a valid pub package name
/// (`lowercase_with_underscores`, leading letter). Snake-casing handles
/// PascalCase/kebab inputs; the remaining map guards against any stray character a
/// rule name might carry so the emitted `pubspec.yaml` always names a publishable
/// package.
fn sanitize_pub_name(raw: &str) -> String {
    let mut name: String = raw
        .to_case(Case::Snake)
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' {
                c.to_ascii_lowercase()
            } else {
                '_'
            }
        })
        .collect();
    // A pub name must begin with a letter; fall back rather than emit an invalid one.
    if !name.chars().next().is_some_and(|c| c.is_ascii_alphabetic()) {
        name = format!("pkg_{name}");
    }
    name
}

/// Rewrite the default flat output into a publishable pub package: the generated
/// Dart moves under `lib/` (so imports resolve as `package:<name>/...`), the barrel
/// becomes the package's `lib/<name>.dart` entrypoint, and a `pubspec.yaml` is added
/// at the package root.
fn into_dart_package(files: GeneratedFiles, package_name: &str, version: &str) -> GeneratedFiles {
    let barrel_src = format!("{package_name}.gen.dart");
    let mut out: GeneratedFiles = Vec::with_capacity(files.len() + 1);
    out.push(GeneratedFile {
        path: "pubspec.yaml".to_string(),
        content: pubspec_yaml(package_name, version),
    });
    for f in files {
        let path = if f.path == barrel_src {
            format!("lib/{package_name}.dart")
        } else {
            format!("lib/{}", f.path)
        };
        out.push(GeneratedFile {
            path,
            content: f.content,
        });
    }
    out
}

/// The package manifest. No `dependencies` block: the generated code uses only
/// `dart:` libraries (`dart:typed_data`, `dart:convert`), so the package resolves
/// against an empty dependency set and stays self-contained.
fn pubspec_yaml(name: &str, version: &str) -> String {
    format!("name: {name}\nversion: {version}\nenvironment:\n  sdk: '>=3.0.0 <4.0.0'\n")
}

// ---------------------------------------------------------------------------
// Package README with a copy-paste CSIL-RPC Quickstart
// ---------------------------------------------------------------------------

/// The service base name the client classes are named after: PascalCased, with a
/// trailing `Service` stripped. The suffix stays when stripping it would give the
/// base of another service (`Foo` and `FooService` would both be `FooClient`),
/// because two services must not share one client class.
fn service_base_name(spec: &CsilSpecSerialized, name: &str) -> String {
    let strip = |n: &str| {
        let pascal = n.to_case(Case::Pascal);
        pascal
            .strip_suffix("Service")
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or(pascal)
    };
    let pascal = name.to_case(Case::Pascal);
    let base = strip(name);
    if base == pascal {
        return base;
    }
    let taken = spec.rules.iter().any(|rule| {
        rule.name != name
            && matches!(rule.rule_type, CsilRuleType::ServiceDef(_))
            && (rule.name.to_case(Case::Pascal) == base || strip(&rule.name) == base)
    });
    if taken { pascal } else { base }
}

/// Which transport sections the consumer wants in `genquickstart.md`. The
/// `genquickstart_transports` option is a JSON array subset of
/// `["rpc","events","datagrams"]`; unknown entries are ignored, and an absent or
/// empty value means "all three" so the document never renders empty.
fn dart_wanted_transports(config: &GeneratorConfig) -> (bool, bool, bool) {
    match config.options.get("genquickstart_transports") {
        Some(serde_json::Value::Array(items)) => {
            let names: std::collections::BTreeSet<&str> =
                items.iter().filter_map(|v| v.as_str()).collect();
            let any_known = ["rpc", "events", "datagrams"]
                .iter()
                .any(|t| names.contains(t));
            if any_known {
                (
                    names.contains("rpc"),
                    names.contains("events"),
                    names.contains("datagrams"),
                )
            } else {
                (true, true, true)
            }
        }
        _ => (true, true, true),
    }
}

/// The record (Dart class) name a type reference resolves to, or `None` when the
/// type is not a reference to a generated record — so the datagram/channel sections
/// only name `Type.toCbor`/`Type.fromCbor` for shapes that actually expose them.
fn dart_record_ref(spec: &CsilSpecSerialized, ty: &CsilTypeExpression) -> Option<String> {
    match ty {
        CsilTypeExpression::Reference(name) if dart_find_record(spec, name).is_some() => {
            Some(dart_type_name(name))
        }
        _ => None,
    }
}

/// Services sorted by name, so every "first example" helper picks deterministically.
fn dart_sorted_services(spec: &CsilSpecSerialized) -> Vec<(&str, &CsilServiceDefinition)> {
    let mut services: Vec<(&str, &CsilServiceDefinition)> = spec
        .rules
        .iter()
        .filter_map(|r| match &r.rule_type {
            CsilRuleType::ServiceDef(s) => Some((r.name.as_str(), s)),
            _ => None,
        })
        .collect();
    services.sort_by_key(|(n, _)| *n);
    services
}

/// The pieces the RPC + Datagram examples need: the client class to construct, the
/// method to call, a compiling sample request literal (empty when the op takes no
/// request), the request/response record type names (so the datagram section can name
/// `Type.toCbor`/`Type.fromCbor`), and the op's datagram ordinal.
struct DartUnaryExample {
    has_refusals: bool,
    client_class: String,
    method: String,
    has_request: bool,
    sample: String,
    req_type: Option<String>,
    res_type: Option<String>,
    op_ord: u32,
}

/// The first service (sorted) that has a `->` operation, reduced to an example call.
/// `None` for a serviceless package. `marker` is the client-name marker (`Async` for
/// the default `both` twin, empty for the async drop-in) so the example names the
/// client that actually exists in the emitted package.
fn dart_first_unary_example(
    spec: &CsilSpecSerialized,
    marker: &str,
    decimal: DecimalMapping,
) -> Option<DartUnaryExample> {
    for (name, def) in dart_sorted_services(spec) {
        if let Some(op) = def
            .operations
            .iter()
            .find(|op| matches!(op.direction, CsilServiceDirection::Unidirectional))
        {
            let base = service_base_name(spec, name);
            let has_request = !is_null_input(&op.input_type);
            let success = success_type(op.success_output());
            return Some(DartUnaryExample {
                has_refusals: spec.rpc_operations().next().is_some(),
                client_class: format!("{base}{marker}Client"),
                method: dart_member_name(&op.name),
                has_request,
                sample: if has_request {
                    dart_sample(spec, &op.input_type, decimal)
                } else {
                    String::new()
                },
                req_type: dart_record_ref(spec, &op.input_type),
                res_type: dart_record_ref(spec, &success),
                // The datagram ordinal is the op's @wire-id when present; otherwise a
                // channel-agreed placeholder the user fills in.
                op_ord: op.wire_id.map(|id| id as u32).unwrap_or(1),
            });
        }
    }
    None
}

/// The in-memory Dart type name for the chosen `decimal` mapping — the free-fn twin of
/// `DartConfig::decimal_dart_type` for the README helpers, which have no `DartConfig`.
fn dart_decimal_str(decimal: DecimalMapping) -> &'static str {
    match decimal {
        DecimalMapping::Csil => "CsilDecimal",
        DecimalMapping::Library => "Decimal",
    }
}

/// The `@override` method bodies a `_Handlers` class needs to satisfy the *whole*
/// generated service handler interface (the router dispatches into one handler that
/// must implement every op): a unary op is a one-line `throw UnimplementedError()`
/// stub (so any return type type-checks), a `<->` op prints, and a `<-` op contributes
/// no inbound method.
fn dart_handler_stub_methods(def: &CsilServiceDefinition, decimal: DecimalMapping) -> String {
    let dec = dart_decimal_str(decimal);
    let mut out = String::new();
    for op in &def.operations {
        let method = dart_member_name(&op.name);
        match op.direction {
            CsilServiceDirection::Unidirectional => {
                let out_type = map_type(&success_type(op.success_output()), &None, dec);
                if is_null_input(&op.input_type) {
                    out.push_str(&format!(
                        "  @override\n  {out_type} {method}() => throw UnimplementedError();\n"
                    ));
                } else {
                    let in_type = map_type(&op.input_type, &None, dec);
                    out.push_str(&format!(
                        "  @override\n  {out_type} {method}({in_type} request) => throw UnimplementedError();\n"
                    ));
                }
            }
            CsilServiceDirection::Bidirectional | CsilServiceDirection::OneWay => {
                let in_type = map_type(&op.input_type, &None, dec);
                out.push_str(&format!(
                    "  @override\n  void {method}({in_type} message) {{\n    print('event {method} $message');\n  }}\n"
                ));
            }
            CsilServiceDirection::Reverse => {}
        }
    }
    out
}

/// The pieces the Events session needs: the generated handler interface + verbose
/// router names, the channel message record type, the full handler stub bodies, a
/// sample message literal, and the wire service/op strings.
struct DartChannelExample {
    service_wire: String,
    op_wire: String,
    handler_iface: String,
    route_fn: String,
    message_type: String,
    handler_methods: String,
    sample: String,
}

/// The first service (sorted) with a `<->` op whose input and output are both records
/// (so the generated router + per-type codec helpers exist). `None` when no service
/// has a usable channel op — the Events section then shows the handshake/heartbeat
/// without dispatch wiring. The router dispatches the op's input type (matching the
/// generated `route<Service>Channel`), so that is the message record.
fn dart_first_channel_example(
    spec: &CsilSpecSerialized,
    decimal: DecimalMapping,
) -> Option<DartChannelExample> {
    for (name, def) in dart_sorted_services(spec) {
        for op in &def.operations {
            if !matches!(
                op.direction,
                CsilServiceDirection::Bidirectional | CsilServiceDirection::OneWay
            ) {
                continue;
            }
            let success = success_type(op.success_output());
            let Some(message_type) = dart_record_ref(spec, &op.input_type) else {
                continue;
            };
            if dart_record_ref(spec, &success).is_none() {
                continue;
            }
            return Some(DartChannelExample {
                service_wire: spec.declared_name(name).to_string(),
                op_wire: op.name.clone(),
                handler_iface: format!("{}Handler", dart_type_name(name)),
                route_fn: format!("route{}Channel", dart_type_name(name)),
                message_type,
                handler_methods: dart_handler_stub_methods(def, decimal),
                sample: dart_sample(spec, &op.input_type, decimal),
            });
        }
    }
    None
}

/// The record a type reference names, if any (a `Name = { ... }` TypeDef-group or a
/// bare GroupDef — both are records).
fn dart_find_record<'a>(
    spec: &'a CsilSpecSerialized,
    name: &str,
) -> Option<&'a CsilGroupExpression> {
    spec.rules
        .iter()
        .filter(|r| r.name == name)
        .find_map(|r| match &r.rule_type {
            CsilRuleType::GroupDef(g) => Some(g),
            CsilRuleType::TypeDef(CsilTypeExpression::Group(g)) => Some(g),
            _ => None,
        })
}

/// The transparent alias (`Name = <map/list/scalar/reference>`) a reference resolves
/// through — the same shape `codec_aliases` collects, so the sample recurses into the
/// underlying shape rather than stubbing a named map/list to null.
fn dart_find_alias<'a>(spec: &'a CsilSpecSerialized, name: &str) -> Option<&'a CsilTypeExpression> {
    spec.rules
        .iter()
        .filter(|r| r.name == name)
        .find_map(|r| match &r.rule_type {
            CsilRuleType::TypeDef(t) => match t {
                CsilTypeExpression::Group(_) | CsilTypeExpression::Choice(_) => None,
                other => Some(other),
            },
            _ => None,
        })
}

/// A compiling Dart literal for `ty`: real values for scalars/collections and nested
/// records (required fields only). Empty `[]`/`{}` infer their element types from the
/// constructor parameter, so a named map/list field stays valid Dart. Shapes a generic
/// sample can't fabricate (choices, tuples) fall back to `null`.
fn dart_sample(
    spec: &CsilSpecSerialized,
    ty: &CsilTypeExpression,
    decimal: DecimalMapping,
) -> String {
    match ty {
        CsilTypeExpression::Builtin(name) => match name.as_str() {
            "text" | "tstr" => "'example'".to_string(),
            "bool" => "false".to_string(),
            "bytes" | "bstr" => "Uint8List(0)".to_string(),
            "date" => "'1970-01-01'".to_string(),
            "timestamp" | "cddl_time" => "DateTime.now()".to_string(),
            "int" | "uint" => "0".to_string(),
            "float" => "0".to_string(),
            "decimal" => match decimal {
                DecimalMapping::Csil => "CsilDecimal(0, BigInt.zero)".to_string(),
                DecimalMapping::Library => "Decimal.zero".to_string(),
            },
            _ => "null".to_string(),
        },
        CsilTypeExpression::Array { .. } => "[]".to_string(),
        CsilTypeExpression::Map { .. } => "{}".to_string(),
        CsilTypeExpression::Constrained { base_type, .. } => dart_sample(spec, base_type, decimal),
        CsilTypeExpression::Reference(name) => {
            if let Some(group) = dart_find_record(spec, name) {
                dart_record_sample(spec, name, group, decimal)
            } else if let Some(alias) = dart_find_alias(spec, name) {
                dart_sample(spec, alias, decimal)
            } else {
                "null".to_string()
            }
        }
        CsilTypeExpression::Choice(choices) if is_string_choice(choices) => "'example'".to_string(),
        _ => "null".to_string(),
    }
}

/// `Name(field: <sample>, ...)` over a record's required fields, keyed by the
/// lowerCamelCase member names the generated record constructor expects.
fn dart_record_sample(
    spec: &CsilSpecSerialized,
    name: &str,
    group: &CsilGroupExpression,
    decimal: DecimalMapping,
) -> String {
    let class_name = dart_type_name(name);
    let fields: Vec<String> = group
        .entries
        .iter()
        .filter(|e| !matches!(e.occurrence, Some(CsilOccurrence::Optional)))
        .filter_map(|e| {
            entry_names(e).map(|(member, _wire)| {
                format!("{member}: {}", dart_sample(spec, &e.value_type, decimal))
            })
        })
        .collect();
    format!("{class_name}({})", fields.join(", "))
}

/// The package README: a transport-by-transport Quickstart over the official
/// `csilgen_transport` package. The generated codec owns CBOR (de)serialization and
/// the library owns the envelope/framing/lifecycle; you supply only a *carrier* that
/// moves bytes. Each requested section (CSIL-RPC over HTTP, CSIL-Events over TLS,
/// CSIL-Datagrams over UDP) is a complete, copy-paste example built on the library.
/// Sections adapt to the emitted surface: RPC needs the typed client (`dart-client`),
/// Events' router needs the server surface (`dart`); Datagrams ride any surface.
fn dart_readme(
    spec: &CsilSpecSerialized,
    package_name: &str,
    client_surface: bool,
    server_surface: bool,
    client_style: ClientStyle,
    decimal: DecimalMapping,
    wanted: (bool, bool, bool),
) -> String {
    let mut out = format!(
        "# {package_name}\n\n\
         Generated by csilgen. A typed CSIL client: the generated codec owns CBOR\n\
         (de)serialization and the `csilgen_transport` package owns the envelope, framing,\n\
         and connection lifecycle. You supply only a *carrier* that moves bytes, so the\n\
         same typed surface rides HTTP, TLS, a WebSocket, WebTransport, QUIC, or raw UDP\n\
         unchanged.\n\n\
         ## Install\n\n\
         Add this package and the transport library. `csilgen_transport` is not yet\n\
         published to pub.dev, so consume it (and this package) straight from git:\n\n\
         ```yaml\n\
         dependencies:\n  \
         {package_name}:\n    \
         git:\n      url: https://github.com/your-org/your-repo.git\n      \
         path: path/to/{package_name}\n      ref: main\n  \
         csilgen_transport:\n    \
         git:\n      url: https://github.com/catalystcommunity/csilgen.git\n      \
         path: transports/dart\n      ref: main\n\
         ```\n\n"
    );

    // Only an async client surface can host a real Dart HTTP carrier (Dart has no
    // blocking HTTP). `both` (default) exposes the marked `Async` twin; `async` makes
    // the canonical client a drop-in async one; `sync` has no async seam.
    let async_seam = match client_style {
        ClientStyle::Both => Some(("AsyncCsilTransport", "Async")),
        ClientStyle::Async => Some(("CsilTransport", "")),
        ClientStyle::Sync => None,
    };
    let marker = async_seam.map(|(_, m)| m).unwrap_or("");
    let unary = dart_first_unary_example(spec, marker, decimal);
    let channel = dart_first_channel_example(spec, decimal);

    let (rpc, events, datagrams) = wanted;
    if rpc {
        out.push_str(&dart_rpc_section(
            package_name,
            client_surface,
            async_seam.map(|(seam, _)| seam),
            unary.as_ref(),
        ));
    }
    if events {
        out.push_str(&dart_events_section(
            package_name,
            server_surface,
            channel.as_ref(),
        ));
    }
    if datagrams {
        out.push_str(&dart_datagrams_section(package_name, unary.as_ref()));
    }
    out
}

/// CSIL-RPC over HTTP: a carrier implementing the generated async byte seam that
/// builds/parses the envelope with the library's `RpcRequest`/`RpcResponse` (never
/// hand-rolled) and POSTs it to `{baseUrl}/csil/v1/rpc`. Live only for a client
/// surface with an async seam; otherwise a note.
fn dart_rpc_section(
    package_name: &str,
    client_surface: bool,
    async_seam: Option<&str>,
    ex: Option<&DartUnaryExample>,
) -> String {
    let mut out = String::from("## CSIL-RPC (HTTP)\n\n");
    out.push_str(
        "Request/response. The library owns the envelope (`RpcRequest`/`RpcResponse`); you\n\
         bring a carrier that moves bytes. The HTTP carrier below is just one example —\n\
         swap `HttpClient` for any client (it implements the generated byte seam).\n\n",
    );
    let Some(seam) = async_seam else {
        out.push_str(
            "> Generated with `client_style: sync`. Dart has no blocking HTTP, so the\n\
             > CSIL-RPC carrier needs the async client — regenerate with `client_style: both`\n\
             > (the default) or `async`.\n\n",
        );
        return out;
    };
    if !client_surface {
        out.push_str(
            "This package was generated as a server/types-only surface, so it ships no typed\n\
             client to call. Regenerate with `--target dart-client` for the RPC carrier and\n\
             client.\n\n",
        );
        return out;
    }
    let Some(ex) = ex else {
        out.push_str(
            "This package declares no `->` operations, so there is no RPC call to make.\n\n",
        );
        return out;
    };
    out.push_str("```dart\n");
    out.push_str("import 'dart:io' as io;\n");
    out.push_str("import 'dart:typed_data';\n\n");
    out.push_str("import 'package:csilgen_transport/csilgen_transport.dart';\n");
    out.push_str(&format!(
        "import 'package:{package_name}/{package_name}.dart';\n\n"
    ));
    // The seam declares `callReply` only for a spec with a multi-arm operation;
    // the generated client then passes the reply variant to its own resolver.
    out.push_str(&DART_RPC_CARRIER.replace("__SEAM__", seam).replace(
        "__CALL_REPLY__",
        if ex.has_refusals {
            "\n  @override\n  Future<(String?, Uint8List)> callReply(String service, String op, List<int> request) async {\n    final resp = await _roundTrip(service, op, request);\n    return (resp.variant, resp.payload);\n  }\n"
        } else {
            ""
        },
    ));
    out.push('\n');
    out.push_str("Future<void> main() async {\n");
    out.push_str(&format!(
        "  // Point this at your CSIL-RPC server. The HTTP carrier is one example.\n  \
         final client = {}(HttpRpcCarrier('http://localhost:5080'));\n",
        ex.client_class
    ));
    if ex.has_request {
        out.push_str(&format!(
            "  final resp = await client.{}({});\n",
            ex.method, ex.sample
        ));
    } else {
        out.push_str(&format!("  final resp = await client.{}();\n", ex.method));
    }
    out.push_str("  print(resp);\n}\n```\n\n");
    out
}

/// CSIL-Events over TLS: a full session over the library's `FrameCarrier` (length-
/// prefix framing), the `$hello`/`$hello-ack` handshake, the `$ping`/`$pong`
/// heartbeat, and — on a server surface with a record `<->` op — dispatch into the
/// generated `route<Service>Channel`. Without a router the handshake + heartbeat are
/// still shown, with a note where the dispatch wiring would go.
fn dart_events_section(
    package_name: &str,
    server_surface: bool,
    ch: Option<&DartChannelExample>,
) -> String {
    let mut out = String::from("## CSIL-Events (TLS)\n\n");
    out.push_str(
        "Typed, bidirectional event streams over a long-lived connection. The library owns\n\
         the `$hello`/`$hello-ack` handshake, the `$ping`/`$pong` heartbeat, and length-\n\
         prefix framing; the generated router dispatches typed events. The TLS carrier\n\
         below is just one example — a WebSocket/WebTransport/QUIC carrier drops in\n\
         unchanged.\n\n",
    );
    // The router is a server-surface symbol, so dispatch wiring is only shown when a
    // server package actually emits a usable channel router.
    let dispatch = if server_surface { ch } else { None };
    out.push_str("```dart\n");
    out.push_str("import 'dart:io' as io;\n");
    out.push_str("import 'dart:typed_data';\n\n");
    out.push_str("import 'package:csilgen_transport/csilgen_transport.dart';\n");
    if dispatch.is_some() {
        out.push_str(&format!(
            "import 'package:{package_name}/{package_name}.dart';\n"
        ));
    }
    out.push('\n');
    out.push_str(DART_EVENTS_CARRIER);
    out.push('\n');
    match dispatch {
        Some(ch) => out.push_str(&dart_events_session(ch)),
        None => {
            if server_surface {
                out.push_str(
                    "// This package declares no record `<->`/`<-` channel operations, so there is\n\
                     // no generated router to dispatch typed events into; the handshake + heartbeat\n\
                     // below still apply to any connection.\n",
                );
            } else {
                out.push_str(
                    "// This package ships no generated channel router (it is not a server surface).\n\
                     // Regenerate with `--target dart` for route<Service>Channel + a handler\n\
                     // interface; the handshake + heartbeat below apply to any connection.\n",
                );
            }
            out.push_str(DART_EVENTS_NO_CHANNEL_SESSION);
        }
    }
    out.push_str("```\n\n");
    out
}

/// The channel session body for an Events connection with a record `<->` op: a
/// handler + a `CsilCodec` backed by the message record's per-type helpers, the
/// handshake, one outbound event via the generated codec, and the recv loop that
/// heartbeats and dispatches into the generated router.
fn dart_events_session(ch: &DartChannelExample) -> String {
    format!(
        r#"/// A handler for the {service} channel; the generated router dispatches decoded
/// events to it. The interface bundles every service op, so the unary ops are stubbed.
class _Handlers implements {handler} {{
{handler_methods}}}

/// Back the generated router's codec seam with this package's per-type helpers.
class _Codec implements CsilCodec {{
  @override
  List<int> encode(Object? value) => (value as {message}).toCbor();
  @override
  Object? decode(List<int> data) => {message}.fromCbor(data);
}}

Future<void> session() async {{
  final carrier = await TlsFrameCarrier.connect('localhost', 7443);
  final handlers = _Handlers();
  final codec = _Codec();

  // $hello / $hello-ack handshake (control plane). The peer's $hello-ack pins the
  // wire profile for the connection's lifetime.
  carrier.sendFrame(Hello([version], ['verbose'], service: '{service}').encode());
  final ackFrame = carrier.recvFrame();
  if (ackFrame == null) throw StateError('connection closed during handshake');
  final profile = parseProfile(HelloAck.decode(ackFrame).profile) ?? Profile.verbose;

  // Send one outbound event via the generated codec, framed as a verbose Event.
  final outbound = {sample};
  carrier
      .sendFrame(Event.verbose('{service}', '{op}', outbound.toCbor()).encode(profile));

  // Recv loop: decode each frame to an Event, answer $ping with $pong, and dispatch
  // the rest to the generated router. A production host drives this drain from the
  // socket's event loop as frames arrive.
  for (var frame = carrier.recvFrame(); frame != null; frame = carrier.recvFrame()) {{
    final ev = Event.decode(frame, profile);
    if (ev.event == Control.pingName) {{
      final ping = Heartbeat.decode(ev.payload);
      carrier.sendFrame(
          Event.verbose('{service}', Control.pongName, Heartbeat(ping.nonce).encode())
              .encode(profile));
      continue;
    }}
    {route}(handlers, codec, ev.event!, ev.payload);
  }}
}}

Future<void> main() => session();
"#,
        service = ch.service_wire,
        op = ch.op_wire,
        handler = ch.handler_iface,
        handler_methods = ch.handler_methods,
        route = ch.route_fn,
        message = ch.message_type,
        sample = ch.sample,
    )
}

/// CSIL-Datagrams over UDP: encode a `->` request with the generated codec, wrap it in
/// the library's `Datagram`, and send it fire-and-forget; a recv path decodes an
/// inbound datagram's payload into the RESPONSE type. Live when the first `->` op has
/// record request and response types; otherwise a note.
fn dart_datagrams_section(package_name: &str, ex: Option<&DartUnaryExample>) -> String {
    let mut out = String::from("## CSIL-Datagrams (UDP)\n\n");
    out.push_str(
        "Unreliable, unordered, message-oriented. The library owns the `Datagram` envelope;\n\
         you bring a datagram carrier. The UDP carrier below is one example — a WebRTC\n\
         unreliable DataChannel or QUIC datagrams drop in unchanged.\n\n",
    );
    let Some(ex) = ex else {
        out.push_str(
            "This package declares no `->` operations, so there is no datagram payload to encode.\n\n",
        );
        return out;
    };
    let (Some(req), Some(res)) = (&ex.req_type, &ex.res_type) else {
        out.push_str(
            "This package's `->` operations have non-record payloads; (de)serialize them manually before framing.\n\n",
        );
        return out;
    };
    out.push_str("```dart\n");
    out.push_str("import 'dart:io' as io;\n");
    out.push_str("import 'dart:typed_data';\n\n");
    out.push_str("import 'package:csilgen_transport/csilgen_transport.dart';\n");
    out.push_str(&format!(
        "import 'package:{package_name}/{package_name}.dart';\n\n"
    ));
    out.push_str(&format!(
        "// The operation's datagram ordinal — its @wire-id, or a channel-agreed number.\n\
         const int opOrd = {};\n\n",
        ex.op_ord
    ));
    out.push_str(&format!(
        r#"// Fire-and-forget: encode the `->` request via the generated codec, wrap it in the
// library's Datagram, and send. seq 0 marks an unsequenced datagram.
void sendRequest(DatagramCarrier carrier, {req} request) {{
  carrier.sendDatagram(Datagram(opOrd, 0, request.toCbor()).encode());
}}

// Recv path: a datagram of the RESPONSE type MAY arrive later — or never. There is
// NO synchronous response; the caller must tolerate loss and reordering and handle a
// reply whenever (if ever) it shows up.
{res}? recvResponse(DatagramCarrier carrier) {{
  final inbound = carrier.recvDatagram();
  if (inbound == null) return null;
  final dg = Datagram.decode(inbound);
  return {res}.fromCbor(dg.payload);
}}
"#
    ));
    out.push('\n');
    out.push_str(DART_DATAGRAMS_CARRIER);
    out.push('\n');
    out.push_str(&format!(
        r#"Future<void> main() async {{
  final carrier = await UdpDatagramCarrier.bind('localhost', 9000);
  sendRequest(carrier, {sample});
  // No synchronous reply: a response datagram may arrive later, or never.
  final resp = recvResponse(carrier);
  print(resp);
}}
"#,
        sample = ex.sample
    ));
    out.push_str("```\n\n");
    out
}

/// The HTTP carrier body — spec-independent (the op seam name is the only variable),
/// so a constant with a `__SEAM__` placeholder. It encodes the request with the
/// library's `RpcRequest`, POSTs it to `{baseUrl}/csil/v1/rpc`, and returns the
/// success payload bytes the typed client decodes. The default sender is dart:io's
/// `HttpClient`; an injected one lets a test echo in-process with no socket.
const DART_RPC_CARRIER: &str = r#"/// Maps `(uri, body) -> response bytes`. Defaults to dart:io's HttpClient; a test
/// injects an in-process echo so verification needs no live socket.
typedef CsilRpcSender = Future<Uint8List> Function(Uri uri, Uint8List body);

/// One example carrier: CSIL-RPC over an HTTP POST. The library owns the envelope
/// (RpcRequest/RpcResponse); the carrier owns only the transport. Dart has no blocking
/// HTTP, so the carrier is async and pairs with the generated async client.
class HttpRpcCarrier implements __SEAM__ {
  HttpRpcCarrier(this.baseUrl, {CsilRpcSender? sender}) : _send = sender ?? _httpSend;

  final String baseUrl;
  final CsilRpcSender _send;

  @override
  Future<Uint8List> call(String service, String op, List<int> request) async =>
      (await _roundTrip(service, op, request)).payload;
__CALL_REPLY__
  Future<RpcResponse> _roundTrip(String service, String op, List<int> request) async {
    final uri = Uri.parse('${baseUrl.replaceAll(RegExp(r'/+$'), '')}/csil/v1/rpc');
    // The library builds the request envelope; the carrier never hand-rolls CBOR.
    final envelope = RpcRequest(service, op, Uint8List.fromList(request)).encode();
    final bytes = await _send(uri, envelope);
    // RpcResponse.decode + intoTransportError throws a StatusException for any non-zero
    // transport status, distinct from an application error.
    return RpcResponse.decode(bytes).intoTransportError();
  }

  static Future<Uint8List> _httpSend(Uri uri, Uint8List body) async {
    final http = io.HttpClient();
    try {
      final req = await http.postUrl(uri);
      req.headers.set(io.HttpHeaders.contentTypeHeader, 'application/cbor');
      req.headers.set(io.HttpHeaders.acceptHeader, 'application/cbor');
      req.add(body);
      final httpResp = await req.close();
      if (httpResp.statusCode != io.HttpStatus.ok) {
        throw StateError('csil-rpc: http ${httpResp.statusCode}');
      }
      final out = BytesBuilder();
      await for (final chunk in httpResp) {
        out.add(chunk);
      }
      return out.toBytes();
    } finally {
      http.close(force: true);
    }
  }
}
"#;

/// The TLS `FrameCarrier` adapter — spec-independent. It length-prefixes each outbound
/// frame and feeds inbound socket chunks through a `LengthPrefixedDeframer`, exposing
/// the library's `sendFrame`/`recvFrame` seam so the session logic is transport-
/// agnostic. The async socket is bridged to the synchronous seam by buffering inbound
/// frames in an inbox the recv loop drains.
const DART_EVENTS_CARRIER: &str = r#"// One example carrier: a TLS byte stream framed with CSIL's 4-byte length prefix.
class TlsFrameCarrier implements FrameCarrier {
  TlsFrameCarrier(this._socket) {
    _socket.listen((chunk) {
      _deframer.push(Uint8List.fromList(chunk));
      for (var f = _deframer.next(); f != null; f = _deframer.next()) {
        _inbox.add(f);
      }
    });
  }

  // The max-frame guard is a carrier setting, not a generated constant: raise it when a
  // peer accepts payloads larger than the 16 MiB default (the envelope adds framing and
  // request metadata around the payload, so the limit must exceed the largest payload), or
  // lower it to harden an exposed listener. Valid limits are 1..maxFrameLimit and are
  // checked where the deframer is built.
  static const int maxFrame = maxFrameDefault;

  final io.Socket _socket;
  final LengthPrefixedDeframer _deframer = LengthPrefixedDeframer(max: maxFrame);
  final List<Uint8List> _inbox = [];

  static Future<TlsFrameCarrier> connect(String host, int port) async {
    final socket = await io.SecureSocket.connect(host, port);
    return TlsFrameCarrier(socket);
  }

  @override
  void sendFrame(Uint8List frame) => _socket.add(frameLengthPrefixed(frame, max: maxFrame));

  @override
  Uint8List? recvFrame() => _inbox.isEmpty ? null : _inbox.removeAt(0);
}
"#;

/// The Events session body when the spec declares no record channel op (or the surface
/// has no router): the handshake and heartbeat still apply, so they are shown, with a
/// note where the dispatch would go. Imports only the transport library.
const DART_EVENTS_NO_CHANNEL_SESSION: &str = r#"Future<void> session() async {
  final carrier = await TlsFrameCarrier.connect('localhost', 7443);

  // $hello / $hello-ack handshake (control plane).
  carrier.sendFrame(Hello([version], ['verbose']).encode());
  final ackFrame = carrier.recvFrame();
  if (ackFrame == null) throw StateError('connection closed during handshake');
  final profile = parseProfile(HelloAck.decode(ackFrame).profile) ?? Profile.verbose;

  // Recv loop: answer $ping with $pong. A production host drives this drain from the
  // socket's event loop as frames arrive.
  for (var frame = carrier.recvFrame(); frame != null; frame = carrier.recvFrame()) {
    final ev = Event.decode(frame, profile);
    if (ev.event == Control.pingName) {
      final ping = Heartbeat.decode(ev.payload);
      carrier.sendFrame(
          Event.verbose(null, Control.pongName, Heartbeat(ping.nonce).encode())
              .encode(profile));
    }
  }
}

Future<void> main() => session();
"#;

/// The UDP `DatagramCarrier` adapter — spec-independent. `sendDatagram` writes one UDP
/// packet; `recvDatagram` drains the next buffered inbound packet (or `null`). Inbound
/// packets are buffered in an inbox because the library's seam is synchronous.
const DART_DATAGRAMS_CARRIER: &str = r#"// One example carrier: UDP via dart:io's RawDatagramSocket. Datagrams are unreliable
// and unordered, so the carrier never waits for or correlates a reply.
class UdpDatagramCarrier implements DatagramCarrier {
  UdpDatagramCarrier(this._socket, this._host, this._port) {
    _socket.listen((event) {
      if (event == io.RawSocketEvent.read) {
        final dg = _socket.receive();
        if (dg != null) _inbox.add(dg.data);
      }
    });
  }

  final io.RawDatagramSocket _socket;
  final io.InternetAddress _host;
  final int _port;
  final List<Uint8List> _inbox = [];

  static Future<UdpDatagramCarrier> bind(String host, int port) async {
    final socket = await io.RawDatagramSocket.bind(io.InternetAddress.anyIPv4, 0);
    final addr = (await io.InternetAddress.lookup(host)).first;
    return UdpDatagramCarrier(socket, addr, port);
  }

  @override
  void sendDatagram(Uint8List datagram) => _socket.send(datagram, _host, _port);

  @override
  Uint8List? recvDatagram() => _inbox.isEmpty ? null : _inbox.removeAt(0);
}
"#;

struct DartGenerator {
    cfg: DartConfig,
}

impl DartGenerator {
    fn generate(
        &self,
        spec: &CsilSpecSerialized,
        surface: Surface,
        pkg_mode: bool,
    ) -> Result<GeneratedFiles> {
        // Every downstream pass (record/type declaration, the records/aliases/
        // unions maps, the codec) walks `spec.rules` — hoisting inline mixed-
        // choice/group fields to synthesized named rules FIRST means none of
        // those passes need to know about "inline" as a concept at all; a
        // hoisted field is, from here on, just a Reference to an ordinary rule.
        // An all-literal choice (uniform or mixed-kind) stays inline
        // (`hoist_all_literal_choices: false`) — `map_type`/`dart_to_cbor_expr`/
        // `dart_from_cbor_expr` already render a correct bare-literal enum for it
        // in the field position itself.
        let mut spec = csilgen_common::hoist_inline_composites(
            spec,
            csilgen_common::HoistOptions {
                hoist_all_literal_choices: false,
            },
        );
        spec.supply_implicit_service_error();
        let spec = &spec;
        let mut files = Vec::new();

        let records = record_names(spec);
        let aliases = codec_aliases(spec);
        let unions = union_choices(spec);
        let mut types_code = String::new();
        for rule in &spec.rules {
            match &rule.rule_type {
                CsilRuleType::TypeDef(type_expr) => {
                    types_code.push_str(
                        &self.generate_type_def(&rule.name, type_expr, &records, &aliases, &unions),
                    );
                }
                CsilRuleType::GroupDef(group) => {
                    types_code.push_str(
                        &self.generate_record(&rule.name, group, &records, &aliases, &unions),
                    );
                }
                CsilRuleType::TypeChoice(choices) => {
                    types_code.push_str(
                        &self.generate_sealed_choice(
                            &rule.name, choices, &records, &aliases, &unions,
                        ),
                    );
                }
                CsilRuleType::GroupChoice(groups) => {
                    types_code.push_str(&self.generate_group_choice(&rule.name, groups));
                }
                CsilRuleType::ServiceDef(_) => {}
            }
        }

        let decimal = self.cfg.decimal_dart_type();
        let mut refusals = std::collections::BTreeSet::new();
        let mut resolve = String::from(
            "Uint8List resolveRpcReply(\n  String service,\n  String op,\n  String? variant,\n  Uint8List payload,\n) {\n",
        );
        for (service, op, arms) in spec.rpc_operations() {
            let method = &op.name;
            let stem = format!("{}{}", dart_type_name(service), dart_type_name(method));
            let success = spec.declared_name(arms[0].rpc_variant_name().unwrap());
            let ty = map_type(&arms[0], &None, decimal);
            let enc = dart_to_cbor_expr(&arms[0], "value", &records, &aliases, &unions);
            let mut handler = dart_signature(
                0,
                &format!("(String, Uint8List) encode{stem}Reply"),
                &[format!("{ty} Function() handler")],
                " {",
            );
            handler.push_str("  try {\n    final value = handler();\n");
            handler.push_str(&dart_reply_return(success, enc));
            let wire_service = spec.declared_name(service);
            let cond = format!("  if (service == '{wire_service}' && op == '{method}') {{");
            if cond.len() <= DART_WIDTH {
                resolve.push_str(&format!("{cond}\n"));
            } else {
                resolve.push_str(&format!(
                    "  if (service == '{wire_service}' &&\n      op == '{method}') {{\n"
                ));
            }
            resolve.push_str(&format!(
                "    switch (variant) {{\n      case '{success}':\n        return payload;\n"
            ));
            for arm in &arms[1..] {
                let name = arm.rpc_variant_name().unwrap();
                let wire = spec.declared_name(name);
                let ty = map_type(arm, &None, decimal);
                let class = format!("{}Refusal", dart_type_name(name));
                if refusals.insert(class.clone()) {
                    types_code.push_str(&dart_class_header(
                        0,
                        "final class",
                        &class,
                        "implements",
                        "Exception",
                    ));
                    types_code.push_str(&dart_field(2, &ty, "value"));
                    types_code.push_str(&dart_ctor_signature(
                        2,
                        &format!("const {class}"),
                        &["this.value".to_string()],
                        ";",
                    ));
                    types_code.push_str("}\n\n");
                }
                let enc = dart_to_cbor_expr(arm, "refusal.value", &records, &aliases, &unions);
                let dec = dart_from_cbor_expr(
                    arm,
                    "CsilCbor.decode(payload)",
                    &records,
                    decimal,
                    &aliases,
                    &unions,
                );
                handler.push_str(&format!("  }} on {class} catch (refusal) {{\n"));
                handler.push_str(&dart_reply_return(wire, enc));
                resolve.push_str(&format!("      case '{wire}':\n"));
                resolve.push_str(&dart_stmt(
                    8,
                    "throw ",
                    &DExpr::Call {
                        callee: class.clone(),
                        args: vec![dec],
                    },
                    ";",
                ));
            }
            types_code.push_str(&handler);
            types_code.push_str("  }\n}\n\n");
            resolve.push_str("      default:\n        throw FormatException('invalid RPC reply variant: $variant');\n    }\n  }\n");
        }
        if !refusals.is_empty() {
            types_code.push_str(&resolve);
            types_code.push_str("  return payload;\n}\n");
        }
        let type_symbols = declared_symbols(&types_code);
        if !types_code.is_empty() {
            files.push(GeneratedFile {
                path: "types.gen.dart".to_string(),
                content: self.file_header("Generated CSIL types.", &[], &types_code),
            });
        }

        // The exact-decimal helper rides alongside the types under the default
        // (csil) mapping when the spec actually uses `decimal`; the library
        // mapping pulls `Decimal` from package:decimal instead.
        let csil_decimal =
            self.cfg.decimal_mapping == DecimalMapping::Csil && spec_uses_builtin(spec, "decimal");
        if csil_decimal {
            files.push(GeneratedFile {
                path: "csil_decimal.gen.dart".to_string(),
                content: CSIL_DECIMAL_DART.to_string(),
            });
        }

        // The self-contained CBOR codec the records' toCbor/fromCbor build on; emitted
        // whenever there are records to (de)serialize, so the output stays standalone.
        // It learns `CsilDecimal` (CBOR tag 4) only when that helper is emitted, so a
        // spec without `decimal` keeps a dependency-free codec.
        let has_services = spec
            .rules
            .iter()
            .any(|r| matches!(r.rule_type, CsilRuleType::ServiceDef(_)));
        if types_code.contains("CsilCbor.") || has_services {
            files.push(GeneratedFile {
                path: "csil_cbor.gen.dart".to_string(),
                content: csil_cbor_dart(csil_decimal),
            });
        }

        if spec.service_count > 0 {
            // A package's `genquickstart.md` exercises both the calling side (the RPC and
            // Datagrams sections, over the client) and the handling side (the Events section,
            // over the generated `route<Service>Channel` router), so a package must carry BOTH
            // surfaces for its own quickstart to compile — regardless of which surface the
            // requested target names. A flat (non-package) build stays byte-identical: it emits
            // only the requested surface. This mirrors the OCaml generator's
            // all-surfaces-in-package-mode rule.
            let (want_client, want_server) = emitted_surfaces(&surface, pkg_mode);

            if want_server {
                let mut services_code = String::new();
                for rule in &spec.rules {
                    if let CsilRuleType::ServiceDef(service) = &rule.rule_type {
                        services_code.push_str(&self.generate_server(&rule.name, service));
                        services_code.push_str(&self.generate_wire_ids(&rule.name, service));
                    }
                }
                if !services_code.is_empty() {
                    let mut body = String::new();
                    body.push_str(SERVER_PRELUDE_DART);
                    body.push('\n');
                    body.push_str(&services_code);
                    // The routers/handlers name the generated request/response
                    // types; an import they do not use fails `dart analyze`.
                    let extra = if type_symbols.iter().any(|t| mentions(&body, t)) {
                        vec!["types.gen.dart".to_string()]
                    } else {
                        Vec::new()
                    };
                    files.push(GeneratedFile {
                        path: "services.gen.dart".to_string(),
                        content: self.file_header(
                            "Generated service handlers and routers.",
                            &extra,
                            &body,
                        ),
                    });
                }
            }

            if want_client {
                // The transport seam owns the I/O round-trip, so it is the only surface that
                // turns async; `client_style` selects which shape(s) to emit. When the server
                // surface is also emitted (package mode), the client lands on its own filenames
                // so it never collides with `services.gen.dart`, and it omits the wire-id consts
                // (the server file owns the single copy, so the two coexist in one barrel
                // without const clashes). A flat client surface keeps the canonical
                // `services.gen.dart` names + the wire-ids, so its byte output is unchanged.
                let (sync_path, async_path, client_wire_ids) = if want_server {
                    ("client.gen.dart", "client.async.gen.dart", false)
                } else {
                    ("services.gen.dart", "services.async.gen.dart", true)
                };
                let shapes = client_shapes(self.cfg.client_style);
                for (index, shape) in shapes.into_iter().enumerate() {
                    // Only the first file carries the wire-id consts, so a twin never
                    // declares them a second time.
                    let (path, wire_ids) = if index == 0 {
                        (sync_path, client_wire_ids)
                    } else {
                        (async_path, false)
                    };
                    if let Some(f) = self.build_client_file(
                        spec,
                        shape,
                        path,
                        wire_ids,
                        &records,
                        &aliases,
                        &unions,
                        &type_symbols,
                    ) {
                        files.push(f);
                    }
                }
            }
        }

        // A barrel that re-exports the generated parts, mirroring Python's
        // `__init__.py` and the Go package — one import for the consumer.
        if !files.is_empty() {
            let mut barrel = String::from("// Code generated by csilgen; DO NOT EDIT.\n\n");
            for f in &files {
                barrel.push_str(&format!("export '{}';\n", f.path));
            }
            files.push(GeneratedFile {
                path: format!("{}.gen.dart", self.cfg.library_name),
                content: barrel,
            });
        }

        Ok(files)
    }

    /// Render a generated file: the banner, the imports `body` actually needs
    /// (each emitted only when referenced, so no `unused_import` slips through),
    /// then the body. `extra` carries cross-file dependencies the caller knows
    /// about (e.g. the services file depending on the types file).
    fn file_header(&self, title: &str, extra: &[String], body: &str) -> String {
        let mut imports: Vec<String> = Vec::new();
        // Bytes come in as Uint8List; pull the import only when something needs it.
        if mentions(body, "Uint8List") {
            imports.push("dart:typed_data".to_string());
        }
        if let Some(dec) = self.decimal_import(body) {
            imports.push(dec.to_string());
        }
        // The records' toCbor/fromCbor reference the generated CsilCbor codec.
        if body.contains("CsilCbor.") {
            imports.push("csil_cbor.gen.dart".to_string());
        }
        imports.extend(extra.iter().cloned());

        let mut out = String::new();
        out.push_str(&format!("// {title}\n//\n"));
        out.push_str("// Code generated by csilgen; DO NOT EDIT.\n\n");
        for (i, imp) in imports.iter().enumerate() {
            out.push_str(&format!("import '{imp}';\n"));
            // dart format 3.13 puts a blank line after the `dart:` imports; older
            // versions keep one that is there, so both accept this form.
            let next_is_dart = imports.get(i + 1).is_some_and(|n| n.starts_with("dart:"));
            if imp.starts_with("dart:") && i + 1 < imports.len() && !next_is_dart {
                out.push('\n');
            }
        }
        if !imports.is_empty() {
            out.push('\n');
        }
        out.push_str(body);
        // The formatter ends every file with exactly one newline — no trailing
        // blank line survives, so trim what the section joiners left behind.
        while out.ends_with("\n\n") {
            out.pop();
        }
        out
    }

    /// The import a body needs for the chosen `decimal` mapping, or `None` when it
    /// references no decimal value. The two mappings live in different places: the
    /// generated helper file vs. the third-party `package:decimal`.
    fn decimal_import(&self, body: &str) -> Option<&'static str> {
        if !mentions(body, self.cfg.decimal_dart_type()) {
            return None;
        }
        Some(match self.cfg.decimal_mapping {
            DecimalMapping::Csil => "csil_decimal.gen.dart",
            DecimalMapping::Library => "package:decimal/decimal.dart",
        })
    }

    // -- Records ------------------------------------------------------------

    fn generate_type_def(
        &self,
        name: &str,
        type_expr: &CsilTypeExpression,
        records: &std::collections::HashSet<String>,
        aliases: &std::collections::HashMap<String, CsilTypeExpression>,
        unions: &std::collections::HashMap<String, Vec<CsilTypeExpression>>,
    ) -> String {
        // `Name = { ... }` parses to a TypeDef carrying a Group: emit a real
        // record class so it keeps field-level typing, as the other generators do.
        if let CsilTypeExpression::Group(group) = type_expr {
            return self.generate_record(name, group, records, aliases, unions);
        }
        if let CsilTypeExpression::Choice(choices) = type_expr {
            return self.generate_sealed_choice(name, choices, records, aliases, unions);
        }
        let class_name = dart_type_name(name);
        let dart_type = map_type(type_expr, &None, self.cfg.decimal_dart_type());
        format!("typedef {class_name} = {dart_type};\n\n")
    }

    fn generate_record(
        &self,
        name: &str,
        group: &CsilGroupExpression,
        records: &std::collections::HashSet<String>,
        aliases: &std::collections::HashMap<String, CsilTypeExpression>,
        unions: &std::collections::HashMap<String, Vec<CsilTypeExpression>>,
    ) -> String {
        let class_name = dart_type_name(name);
        let decimal = self.cfg.decimal_dart_type();
        let mut out = String::new();
        out.push_str(&format!("final class {class_name} {{\n"));

        let named: Vec<(String, String, &CsilGroupEntry)> = group
            .entries
            .iter()
            .filter_map(|e| entry_names(e).map(|(m, w)| (m, w, e)))
            .collect();

        // Fields. dart format demands a blank line before a doc-commented member
        // that follows another member (never after the opening brace), so emitting
        // it here keeps the output `dart format --set-exit-if-changed`-clean.
        for (index, (member, _wire, entry)) in named.iter().enumerate() {
            if let Some(desc) = field_description(&entry.metadata) {
                if index > 0 {
                    out.push('\n');
                }
                out.push_str(&dart_comment(2, "///", desc));
            }
            let ty = map_type(&entry.value_type, &entry.occurrence, decimal);
            out.push_str(&dart_field(2, &ty, member));
        }
        if named.is_empty() {
            out.push_str("  // (no named fields)\n");
        }
        out.push('\n');

        // Const constructor with required named params (optional fields are not
        // required so a caller can omit them).
        let params: Vec<String> = named
            .iter()
            .map(|(member, _wire, entry)| {
                if matches!(entry.occurrence, Some(CsilOccurrence::Optional)) {
                    format!("this.{member}")
                } else {
                    format!("required this.{member}")
                }
            })
            .collect();
        out.push_str(&dart_ctor_decl(2, &class_name, &params));
        out.push('\n');

        out.push_str(&self.generate_to_map(&named, aliases));
        out.push_str(&self.generate_from_map(&class_name, &named, aliases));
        out.push_str(&self.generate_validate(&named));
        out.push_str(&self.generate_equality(&class_name, &named));
        out.push_str(&self.generate_cbor(
            &class_name,
            &named,
            group.compact,
            records,
            aliases,
            unions,
        ));

        out.push_str("}\n\n");
        out
    }

    /// The wire codec: `toCborValue`/`fromCborValue` map a record to/from the dynamic
    /// tree the self-contained `CsilCbor` encoder/decoder consumes (deep — nested
    /// records recurse), and `toCbor`/`fromCbor` are the byte-level entry points the
    /// typed client calls. A send-only field is omitted from `toCborValue` and an
    /// absent optional is dropped, exactly as `toMap` does.
    fn generate_cbor(
        &self,
        class_name: &str,
        named: &[(String, String, &CsilGroupEntry)],
        compact: bool,
        records: &std::collections::HashSet<String>,
        aliases: &std::collections::HashMap<String, CsilTypeExpression>,
        unions: &std::collections::HashMap<String, Vec<CsilTypeExpression>>,
    ) -> String {
        let decimal = self.cfg.decimal_dart_type();
        let mut out = String::new();

        out.push('\n');
        out.push_str("  /// The CBOR-encodable dynamic tree for this record (deep).\n");
        if compact {
            out.push_str("  List<Object?> toCborValue() {\n");
        } else {
            out.push_str("  Map<String, Object?> toCborValue() {\n");
        }
        out.push_str("    final map = <String, Object?>{};\n");
        for (member, wire, entry) in named {
            if matches!(
                field_visibility(&entry.metadata),
                CsilFieldVisibility::ReceiveOnly
            ) {
                continue;
            }
            let wire_lit = dart_string_lit(wire);
            let member = &field_read(member);
            let optional = matches!(entry.occurrence, Some(CsilOccurrence::Optional));
            let access = if optional {
                format!("{member}!")
            } else {
                member.clone()
            };
            let value = dart_to_cbor_expr(&entry.value_type, &access, records, aliases, unions);
            if optional {
                out.push_str(&dart_if_stmt(
                    4,
                    &format!("{member} != null"),
                    &format!("map[{wire_lit}] = "),
                    &value,
                    ";",
                ));
            } else {
                out.push_str(&dart_stmt(4, &format!("map[{wire_lit}] = "), &value, ";"));
            }
        }
        if compact {
            let slots = named
                .iter()
                .map(|(_, w, _)| format!("map[{}]", dart_string_lit(w)))
                .collect::<Vec<_>>()
                .join(", ");
            out.push_str(&format!("    return <Object?>[{slots}];\n  }}\n\n"));
        } else {
            out.push_str("    return map;\n  }\n\n");
        }

        out.push_str("  /// Reconstruct this record from a decoded CBOR dynamic tree.\n");
        out.push_str(&dart_ctor_signature(
            2,
            &format!("factory {class_name}.fromCborValue"),
            &["Object? cbor".to_string()],
            " {",
        ));
        // A fieldless record reads nothing, so binding `map` would land as an
        // unused local that `dart analyze` rejects; only bind it when a field uses it.
        if compact {
            out.push_str(&format!("    if (cbor is! List || cbor.length != {}) {{\n      throw FormatException('invalid compact record');\n    }}\n",named.len()));
            let fields = named
                .iter()
                .enumerate()
                .map(|(i, (_, w, _))| format!("{}: cbor[{i}]", dart_string_lit(w)))
                .collect::<Vec<_>>()
                .join(", ");
            let flat = format!("    final map = <String, Object?>{{{fields}}};");
            if flat.len() <= 80 {
                out.push_str(&format!("{flat}\n"));
            } else {
                out.push_str("    final map = <String, Object?>{\n");
                for (index, (_, wire, _)) in named.iter().enumerate() {
                    out.push_str(&format!(
                        "      {}: cbor[{index}],\n",
                        dart_string_lit(wire)
                    ));
                }
                out.push_str("    };\n");
            }
        } else if !named.is_empty() {
            out.push_str("    final map = cbor as Map;\n");
        }
        let args: Vec<DExpr> = named
            .iter()
            .map(|(member, wire, entry)| {
                let wire_lit = dart_string_lit(wire);
                let optional = matches!(entry.occurrence, Some(CsilOccurrence::Optional));
                let read = dart_from_cbor_expr(
                    &entry.value_type,
                    &format!("map[{wire_lit}]"),
                    records,
                    decimal,
                    aliases,
                    unions,
                );
                let value = if optional {
                    DExpr::CondNull {
                        cond: format!("map[{wire_lit}] == null"),
                        else_: Box::new(read),
                    }
                } else {
                    read
                };
                DExpr::Named {
                    name: member.clone(),
                    value: Box::new(value),
                }
            })
            .collect();
        let checked = !self.generate_validate(named).is_empty();
        out.push_str(&dart_stmt(
            4,
            if checked {
                "final decoded = "
            } else {
                "return "
            },
            &DExpr::Call {
                callee: class_name.to_string(),
                args,
            },
            ";",
        ));
        if checked {
            out.push_str("    decoded.validate();\n    return decoded;\n");
        }
        out.push_str("  }\n\n");

        out.push_str("  /// Encode this record to canonical CSIL CBOR bytes.\n");
        out.push_str("  Uint8List toCbor() => CsilCbor.encodeValue(toCborValue());\n\n");
        out.push_str("  /// Decode a CSIL CBOR byte payload into this record.\n");
        out.push_str(&dart_from_cbor_factory(class_name));
        out
    }

    /// `toMap` maps each Dart member onto its verbatim wire key. A send-only field
    /// is omitted (`@receive-only` excludes it from the inverse), and an absent
    /// optional is dropped so it stays off the wire rather than encoding a null.
    fn generate_to_map(
        &self,
        named: &[(String, String, &CsilGroupEntry)],
        aliases: &std::collections::HashMap<String, CsilTypeExpression>,
    ) -> String {
        let mut out = String::new();
        out.push_str("  Map<String, Object?> toMap() {\n");
        out.push_str("    final map = <String, Object?>{};\n");
        for (member, wire, entry) in named {
            if matches!(
                field_visibility(&entry.metadata),
                CsilFieldVisibility::ReceiveOnly
            ) {
                continue;
            }
            let wire_lit = dart_string_lit(wire);
            let member = &field_read(member);
            if dart_text_enum(&entry.value_type, aliases).is_some() {
                if matches!(entry.occurrence, Some(CsilOccurrence::Optional)) {
                    out.push_str(&dart_if_stmt(
                        4,
                        &format!("{member} != null"),
                        &format!("map[{wire_lit}] = "),
                        &DExpr::Atom(format!("{member}!.wireValue")),
                        ";",
                    ));
                } else {
                    out.push_str(&dart_stmt(
                        4,
                        &format!("map[{wire_lit}] = "),
                        &DExpr::Atom(format!("{member}.wireValue")),
                        ";",
                    ));
                }
                continue;
            }
            if matches!(entry.occurrence, Some(CsilOccurrence::Optional)) {
                out.push_str(&dart_if_stmt(
                    4,
                    &format!("{member} != null"),
                    &format!("map[{wire_lit}] = "),
                    &DExpr::Atom(member.clone()),
                    ";",
                ));
            } else {
                out.push_str(&dart_stmt(
                    4,
                    &format!("map[{wire_lit}] = "),
                    &DExpr::Atom(member.clone()),
                    ";",
                ));
            }
        }
        out.push_str("    return map;\n  }\n\n");
        out
    }

    fn generate_from_map(
        &self,
        class_name: &str,
        named: &[(String, String, &CsilGroupEntry)],
        aliases: &std::collections::HashMap<String, CsilTypeExpression>,
    ) -> String {
        let decimal = self.cfg.decimal_dart_type();
        let mut out = String::new();
        out.push_str(&dart_ctor_signature(
            2,
            &format!("factory {class_name}.fromMap"),
            &["Map<String, Object?> map".to_string()],
            " {",
        ));
        // Every declared field is read back: the const constructor's `required`
        // named params must all be supplied, so visibility can't drop a field here
        // the way `toMap` drops a receive-only one (a map has no such obligation).
        let args: Vec<DExpr> = named
            .iter()
            .map(|(member, wire, entry)| {
                let wire_lit = dart_string_lit(wire);
                let ty = map_type(&entry.value_type, &entry.occurrence, decimal);
                // A cast keeps the typed field honest; `as T?` tolerates an absent key.
                // A field already typed `Object?` matches the map's own value type, so
                // casting it would be a redundant (lint-flagged) no-op. `Cast` (not a
                // bare `Atom`) so a long hoisted/synthesized `ty` still splits the way
                // `dart format` would rather than overflowing the page width.
                let value = if let Some(name) = dart_text_enum(&entry.value_type, aliases) {
                    let decode = DExpr::Call {
                        callee: format!("{}.fromWire", dart_type_name(name)),
                        args: vec![DExpr::Atom(format!("map[{wire_lit}]"))],
                    };
                    if matches!(entry.occurrence, Some(CsilOccurrence::Optional)) {
                        DExpr::CondNull {
                            cond: format!("map[{wire_lit}] == null"),
                            else_: Box::new(decode),
                        }
                    } else {
                        decode
                    }
                } else if is_object_type(&entry.value_type, aliases, decimal) {
                    DExpr::Atom(format!("map[{wire_lit}]"))
                } else {
                    DExpr::Cast {
                        expr: Box::new(DExpr::Atom(format!("map[{wire_lit}]"))),
                        ty,
                    }
                };
                DExpr::Named {
                    name: member.clone(),
                    value: Box::new(value),
                }
            })
            .collect();
        out.push_str(&dart_stmt(
            4,
            "return ",
            &DExpr::Call {
                callee: class_name.to_string(),
                args,
            },
            ";",
        ));
        out.push_str("  }\n\n");
        out
    }

    /// Emit `validate()` collecting guards from both constraint systems. Only
    /// emitted when at least one guard exists, so an unconstrained record stays bare.
    fn generate_validate(&self, named: &[(String, String, &CsilGroupEntry)]) -> String {
        let mut body = String::new();
        for (member, _wire, entry) in named {
            let optional = matches!(entry.occurrence, Some(CsilOccurrence::Optional));
            for meta in &entry.metadata {
                if let CsilFieldMetadata::Constraint(c) = meta {
                    body.push_str(&self.annotation_guard(member, c, &entry.value_type, optional));
                }
            }
            for op in control_operators(&entry.value_type) {
                body.push_str(&self.control_guard(member, op, &entry.value_type, optional));
            }
        }
        if body.is_empty() {
            return String::new();
        }
        let mut out = String::new();
        out.push_str("  /// Throws [ArgumentError] when a field constraint is violated.\n");
        out.push_str("  void validate() {\n");
        out.push_str(&body);
        out.push_str("  }\n\n");
        out
    }

    fn guard(&self, condition: &str, message: &str) -> String {
        // Braces (not a bare `if (..) throw`) so the body never reads as an
        // awkwardly-wrapped line and the output honors `curly_braces_in_flow_control`.
        format!(
            "    if ({condition}) {{\n{}    }}\n",
            dart_throw_argument_error(message)
        )
    }

    /// The regex-constraint guard, split out from `guard` because `RegExp(pattern)`
    /// is the one condition whose sole argument (an arbitrary CSIL `.match()`
    /// pattern) is long enough in practice to cross Dart's page width — `guard`'s
    /// generic `condition: &str` can't itself decide to wrap only that inner call.
    fn regex_guard(&self, member: &str, bang: &str, optional: bool, pattern: &str) -> String {
        // A block with a short local, not `RegExp(..).hasMatch(..)` on one statement:
        // dart format 3.12 and 3.13 break that chain differently once it is long,
        // and these short statements format the same in every version.
        let prefix = if optional {
            format!("      if ({member} != null && !re.hasMatch(")
        } else {
            "      if (!re.hasMatch(".to_string()
        };
        let mut out = String::from("    {\n");
        out.push_str(&dart_wrap_call(
            "      final re = RegExp(",
            &dart_string_lit(pattern),
            ");",
        ));
        out.push_str(&dart_wrap_call(&prefix, &format!("{member}{bang}"), ")) {"));
        out.push_str(&dart_wrap_call(
            "        throw ArgumentError(",
            &dart_string_lit(&format!("'{member}' must match pattern {pattern}")),
            ");",
        ));
        out.push_str("      }\n    }\n");
        out
    }

    /// A length/count guard that prefers `isEmpty`/`isNotEmpty` at the
    /// empty-boundary (what `dart analyze`'s `prefer_is_empty`/`prefer_is_not_empty`
    /// expect) and drops a vacuous `length < 0`. `cmp` is the *failure* comparison.
    fn len_guard(
        &self,
        member: &str,
        bang: &str,
        optional: bool,
        cmp: &str,
        n: u64,
        message: &str,
    ) -> String {
        let access = format!("{member}{bang}");
        let cond = match (cmp, n) {
            // `length < 0` can never hold — the guard would be dead code.
            ("<", 0) => return String::new(),
            ("<", 1) => format!("{access}.isEmpty"),
            (">", 0) | ("!=", 0) => format!("{access}.isNotEmpty"),
            ("==", 0) => format!("{access}.isEmpty"),
            _ => format!("{access}.length {cmp} {n}"),
        };
        let cond = if optional {
            format!("{member} != null && {cond}")
        } else {
            cond
        };
        self.guard(&cond, message)
    }

    /// Read expression for a (possibly nullable) member inside a guard. The guard
    /// itself short-circuits on null via `member != null && ...`.
    fn annotation_guard(
        &self,
        member: &str,
        constraint: &CsilValidationConstraint,
        value_type: &CsilTypeExpression,
        optional: bool,
    ) -> String {
        let g = |inner: &str| -> String {
            if optional {
                format!("{member} != null && {inner}")
            } else {
                inner.to_string()
            }
        };
        let bang = if optional { "!" } else { "" };
        match constraint {
            CsilValidationConstraint::MinLength(n) => self.len_guard(
                member,
                bang,
                optional,
                "<",
                *n,
                &format!("'{member}' must have length >= {n}"),
            ),
            CsilValidationConstraint::MaxLength(n) => self.len_guard(
                member,
                bang,
                optional,
                ">",
                *n,
                &format!("'{member}' must have length <= {n}"),
            ),
            CsilValidationConstraint::MinItems(n) => self.len_guard(
                member,
                bang,
                optional,
                "<",
                *n,
                &format!("'{member}' must have at least {n} items"),
            ),
            CsilValidationConstraint::MaxItems(n) => self.len_guard(
                member,
                bang,
                optional,
                ">",
                *n,
                &format!("'{member}' must have at most {n} items"),
            ),
            CsilValidationConstraint::MinValue(v) => {
                let bound = self.bound_expr(v, value_type);
                self.guard(
                    &g(&format!("{member}{bang} < {bound}")),
                    &format!("'{member}' must be >= {}", literal_to_dart(v)),
                )
            }
            CsilValidationConstraint::MaxValue(v) => {
                let bound = self.bound_expr(v, value_type);
                self.guard(
                    &g(&format!("{member}{bang} > {bound}")),
                    &format!("'{member}' must be <= {}", literal_to_dart(v)),
                )
            }
            // Advisory only — surfaces as a comment, never a hard check.
            CsilValidationConstraint::Custom { name, .. } => {
                format!("    // custom constraint '{name}' on '{member}' is advisory\n")
            }
        }
    }

    fn control_guard(
        &self,
        member: &str,
        op: &CsilControlOperator,
        value_type: &CsilTypeExpression,
        optional: bool,
    ) -> String {
        let g = |inner: &str| -> String {
            if optional {
                format!("{member} != null && {inner}")
            } else {
                inner.to_string()
            }
        };
        let bang = if optional { "!" } else { "" };
        if type_uses_builtin(value_type, "date")
            && let Some((cmp, bound)) = op.text_comparison()
        {
            let compare = format!(
                "{member}{bang}.compareTo({}) {cmp} 0",
                dart_string_lit(bound)
            );
            return self.guard(
                &g(&format!("!({compare})")),
                &format!("'{member}' must be {cmp} {bound}"),
            );
        }
        // A `decimal`/`timestamp` bound is reconstructed as the matching Dart value so
        // the comparison is type-correct (`rate < CsilDecimal.parse('0.0')`); numeric
        // and text bounds stay literal.
        match op {
            CsilControlOperator::Size(size) => self.size_guard(member, size, optional),
            CsilControlOperator::Regex(pattern) => {
                self.regex_guard(member, bang, optional, pattern)
            }
            CsilControlOperator::GreaterEqual(v) => self.guard(
                &g(&format!(
                    "{member}{bang} < {}",
                    self.bound_expr(v, value_type)
                )),
                &format!("'{member}' must be >= {}", literal_to_dart(v)),
            ),
            CsilControlOperator::LessEqual(v) => self.guard(
                &g(&format!(
                    "{member}{bang} > {}",
                    self.bound_expr(v, value_type)
                )),
                &format!("'{member}' must be <= {}", literal_to_dart(v)),
            ),
            CsilControlOperator::GreaterThan(v) => self.guard(
                &g(&format!(
                    "{member}{bang} <= {}",
                    self.bound_expr(v, value_type)
                )),
                &format!("'{member}' must be > {}", literal_to_dart(v)),
            ),
            CsilControlOperator::LessThan(v) => self.guard(
                &g(&format!(
                    "{member}{bang} >= {}",
                    self.bound_expr(v, value_type)
                )),
                &format!("'{member}' must be < {}", literal_to_dart(v)),
            ),
            CsilControlOperator::Equal(v) => self.guard(
                &g(&format!(
                    "{member}{bang} != {}",
                    self.bound_expr(v, value_type)
                )),
                &format!("'{member}' must equal {}", literal_to_dart(v)),
            ),
            CsilControlOperator::NotEqual(v) => self.guard(
                &g(&format!(
                    "{member}{bang} == {}",
                    self.bound_expr(v, value_type)
                )),
                &format!("'{member}' must not equal {}", literal_to_dart(v)),
            ),
            // Default lives on the field; encoding/structural ops are wire-only.
            _ => String::new(),
        }
    }

    fn size_guard(&self, member: &str, size: &CsilSizeConstraint, optional: bool) -> String {
        let bang = if optional { "!" } else { "" };
        match size {
            CsilSizeConstraint::Exact(n) => self.len_guard(
                member,
                bang,
                optional,
                "!=",
                *n,
                &format!("'{member}' must have length {n}"),
            ),
            CsilSizeConstraint::Min(n) => self.len_guard(
                member,
                bang,
                optional,
                "<",
                *n,
                &format!("'{member}' must have length >= {n}"),
            ),
            CsilSizeConstraint::Max(n) => self.len_guard(
                member,
                bang,
                optional,
                ">",
                *n,
                &format!("'{member}' must have length <= {n}"),
            ),
            CsilSizeConstraint::Range { min, max } => {
                let mut out = self.len_guard(
                    member,
                    bang,
                    optional,
                    "<",
                    *min,
                    &format!("'{member}' must have length >= {min}"),
                );
                out.push_str(&self.len_guard(
                    member,
                    bang,
                    optional,
                    ">",
                    *max,
                    &format!("'{member}' must have length <= {max}"),
                ));
                out
            }
        }
    }

    /// A `decimal`/`timestamp` bound must be reconstructed as the matching Dart
    /// value so the comparison is type-correct; numeric/text bounds stay literal.
    fn bound_expr(&self, value: &CsilLiteralValue, value_type: &CsilTypeExpression) -> String {
        let base = match value_type {
            CsilTypeExpression::Constrained { base_type, .. } => base_type.as_ref(),
            other => other,
        };
        if let CsilTypeExpression::Builtin(name) = base {
            match name.as_str() {
                "timestamp" | "cddl_time" => {
                    if let CsilLiteralValue::Text(t) = value {
                        return format!("DateTime.parse({})", dart_string_lit(t));
                    }
                }
                "decimal" => {
                    let s = match value {
                        CsilLiteralValue::Integer(n) => n.to_string(),
                        CsilLiteralValue::Text(t) => t.clone(),
                        _ => return literal_to_dart(value),
                    };
                    return match self.cfg.decimal_mapping {
                        DecimalMapping::Csil => {
                            format!("CsilDecimal.parse({})", dart_string_lit(&s))
                        }
                        DecimalMapping::Library => {
                            format!("Decimal.parse({})", dart_string_lit(&s))
                        }
                    };
                }
                _ => {}
            }
        }
        literal_to_dart(value)
    }

    /// Value equality over fields (Dart's default is identity). Byte fields are
    /// compared by content so a decoded record equals its source — the conformance
    /// gotcha for reference-equality languages, applied to generated records too.
    fn generate_equality(
        &self,
        class_name: &str,
        named: &[(String, String, &CsilGroupEntry)],
    ) -> String {
        let has_bytes = named.iter().any(|(_, _, e)| is_bytes_type(&e.value_type));
        let mut out = String::new();
        out.push_str("  @override\n  bool operator ==(Object other) {\n");
        out.push_str(&dart_type_guard(class_name));
        out.push_str("    return ");
        if named.is_empty() {
            out.push_str("true");
        } else {
            let parts: Vec<String> = named
                .iter()
                .map(|(member, _wire, entry)| {
                    if is_bytes_type(&entry.value_type) {
                        format!("_bytesEqual({member}, other.{member})")
                    } else {
                        format!("{member} == other.{member}")
                    }
                })
                .collect();
            // The `&&` chain collapses onto one line when it fits; otherwise every
            // operand lands on its own line, exactly as the formatter splits infix
            // chains (all-or-nothing).
            // Measured as `    return {joined};` — indent, keyword, semicolon.
            let joined = parts.join(" && ");
            if 4 + "return ".len() + joined.len() + ";".len() <= DART_WIDTH {
                out.push_str(&joined);
            } else {
                let last = parts.len() - 1;
                let lines: Vec<String> = parts
                    .iter()
                    .enumerate()
                    .map(|(i, part)| {
                        let col = if i == 0 { 4 + "return ".len() } else { 8 };
                        let tail = if i == last { 1 } else { 3 };
                        // An operand too wide for its line breaks after `==`, the
                        // right side four columns past the operand lines.
                        match part.split_once(" == ") {
                            Some((left, right)) if col + part.len() + tail > DART_WIDTH => {
                                format!("{left} ==\n{}{right}", pad(12))
                            }
                            _ => part.clone(),
                        }
                    })
                    .collect();
                out.push_str(&lines.join(" &&\n        "));
            }
        }
        out.push_str(";\n  }\n\n");

        let hash_parts: Vec<String> = named
            .iter()
            .map(|(member, _wire, entry)| {
                // Byte content (not list identity) drives the hash so it agrees with
                // `==`. A non-optional byte field can't be null, so the null branch is
                // only emitted when the field actually is optional.
                if is_bytes_type(&entry.value_type) {
                    if matches!(entry.occurrence, Some(CsilOccurrence::Optional)) {
                        format!("{member} == null ? null : Object.hashAll({member}!)")
                    } else {
                        format!("Object.hashAll({member})")
                    }
                } else {
                    member.clone()
                }
            })
            .collect();
        out.push_str("  @override\n");
        // Three tiers, matching the formatter's preferences for an `=>` member:
        // one line; split at the arrow with the body flat on the next line; keep
        // the arrow and block-split the list, one element per line.
        let joined = hash_parts.join(", ");
        let flat = format!("  int get hashCode => Object.hashAll([{joined}]);");
        let arrow_body = format!("      Object.hashAll([{joined}]);");
        if flat.len() <= DART_WIDTH {
            out.push_str(&flat);
            out.push('\n');
        } else if arrow_body.len() <= DART_WIDTH {
            out.push_str(&format!("  int get hashCode =>\n{arrow_body}\n"));
        } else {
            out.push_str("  int get hashCode => Object.hashAll([\n");
            for part in &hash_parts {
                out.push_str(&format!("    {part},\n"));
            }
            out.push_str("  ]);\n");
        }

        // A small content-equality helper, emitted only for records that actually
        // carry a byte field so it never lands as an unused declaration. It stays
        // private to the record so there is no cross-file dependency.
        if has_bytes {
            out.push('\n');
            out.push_str("  static bool _bytesEqual(Uint8List? a, Uint8List? b) {\n");
            out.push_str("    if (a == null || b == null) return a == b;\n");
            out.push_str("    if (a.length != b.length) return false;\n");
            out.push_str("    for (var i = 0; i < a.length; i++) {\n");
            out.push_str("      if (a[i] != b[i]) return false;\n    }\n    return true;\n  }\n");
        }
        out
    }

    // -- Sealed choices -----------------------------------------------------

    /// A CSIL output/type choice → a `sealed class` base with one `final class`
    /// arm per reference member, so the host pattern-matches exhaustively. Inline
    /// (non-reference) arms are collapsed to a single `Other` arm carrying the raw
    /// value, since they have no nameable Dart type.
    fn generate_sealed_choice(
        &self,
        name: &str,
        choices: &[CsilTypeExpression],
        records: &std::collections::HashSet<String>,
        aliases: &std::collections::HashMap<String, CsilTypeExpression>,
        unions: &std::collections::HashMap<String, Vec<CsilTypeExpression>>,
    ) -> String {
        let base = dart_type_name(name);
        if let Some(members) = csilgen_common::text_enum_members(choices) {
            let numbers = csilgen_common::enum_numbers(choices);
            let count = members.len();
            let labels: Vec<&str> = members.iter().map(|(_, label)| *label).collect();
            let idents = dart_enum_members(&labels);
            let mut out = format!("enum {base} {{\n");
            for (i, ((_, label), ident)) in members.iter().zip(&idents).enumerate() {
                let mut args = vec![DExpr::Atom(dart_string_lit(label))];
                if let Some(ns) = &numbers {
                    args.push(DExpr::Atom(ns[i].to_string()));
                }
                let end = if i + 1 == count { ";" } else { "," };
                out.push_str(&dart_stmt(
                    2,
                    "",
                    &DExpr::Call {
                        callee: ident.clone(),
                        args,
                    },
                    end,
                ));
            }
            out.push('\n');
            let mut params = vec!["this.wireValue".to_string()];
            if numbers.is_some() {
                params.push("this.wireNumber".to_string());
            }
            out.push_str(&dart_ctor_signature(
                2,
                &format!("const {base}"),
                &params,
                ";",
            ));
            out.push_str("  final String wireValue;\n");
            if numbers.is_some() {
                out.push_str("  final int wireNumber;\n");
                out.push_str(&dart_by_number(&base));
                out.push('\n');
                out.push_str(&dart_signature(
                    2,
                    &format!("static {base} fromNumber"),
                    &["Object? value".to_string()],
                    " {",
                ));
                out.push_str("    final member = value is int ? _byNumber[value] : null;\n");
                out.push_str("    if (member != null) return member;\n");
                out.push_str(&dart_throw_format(4, &format!("unknown {base} number")));
                out.push_str("  }\n");
            }
            out.push_str("\n  String toJson() => wireValue;\n\n");
            out.push_str(&dart_signature(
                2,
                &format!("static {base} fromWire"),
                &["Object? value".to_string()],
                " {",
            ));
            out.push_str("    for (final member in values) {\n");
            out.push_str("      if (member.wireValue == value) return member;\n    }\n");
            out.push_str(&dart_throw_format(4, &format!("unknown {base} value")));
            out.push_str("  }\n}\n\n");
            return out;
        }
        // A closed int set is likewise a bare-integer alias (an int enum): the wire
        // carries the integer itself, which is its own discriminant.
        if is_int_choice(choices) {
            return format!("typedef {base} = int;\n\n");
        }
        // An all-literal choice that is neither a uniform string set nor a uniform
        // int set is a MIXED-kind enum (`"a" / 1`, per `csilgen_common::all_literal`
        // — still an `Enum`, just not a uniform-kind one). The runtime value can be
        // any Dart type depending on which literal was decoded, so `Object?` is the
        // only static type that fits every member; the wire is still the bare
        // literal (its own discriminant), never a tagged sum.
        if csilgen_common::all_literal(choices) {
            return format!("typedef {base} = Object?;\n\n");
        }
        // A real union: a `sealed class` base with one `final class` arm per variant
        // in declaration order, so the host pattern-matches exhaustively and the
        // arm's position is the tagged-sum discriminant the codec writes.
        let mut out = String::new();
        out.push_str(&format!("sealed class {base} {{\n  const {base}();\n"));
        out.push_str(&self.union_codec(&base, choices, records, aliases, unions));
        out.push_str("}\n\n");
        for (index, choice) in choices.iter().enumerate() {
            let arm = union_arm_name(&base, index, choice);
            let inner = map_type(choice, &None, self.cfg.decimal_dart_type());
            out.push_str(&dart_class_header(0, "final class", &arm, "extends", &base));
            out.push_str(&dart_field(2, &inner, "value"));
            out.push_str(&dart_ctor_signature(
                2,
                &format!("const {arm}"),
                &["this.value".to_string()],
                ";",
            ));
            // Each arm writes its own index, so the encoder never chooses an arm.
            let val = dart_to_cbor_expr(choice, "value", records, aliases, unions);
            out.push_str("\n  @override\n  List<Object?> toCborValue() {\n");
            out.push_str(&dart_stmt(
                4,
                "return ",
                &DExpr::ListLit {
                    prefix: "<Object?>".to_string(),
                    elems: vec![DExpr::Atom(index.to_string()), val],
                },
                ";",
            ));
            out.push_str("  }\n}\n\n");
        }
        out
    }

    /// The tagged-sum codec of a union, on its sealed base class: the value is the
    /// pair `[variant_index, value]`, the index the arm's place in declaration
    /// order. The arm class carries the index, so the encoder never guesses an arm,
    /// and the decoder dispatches on the index and decodes the value as that arm.
    fn union_codec(
        &self,
        base: &str,
        choices: &[CsilTypeExpression],
        records: &std::collections::HashSet<String>,
        aliases: &std::collections::HashMap<String, CsilTypeExpression>,
        unions: &std::collections::HashMap<String, Vec<CsilTypeExpression>>,
    ) -> String {
        let decimal = self.cfg.decimal_dart_type();
        let mut out = String::new();
        out.push_str("\n  /// The CBOR-encodable dynamic tree: `[variant_index, value]`.\n");
        out.push_str("  List<Object?> toCborValue();\n\n");
        out.push_str("  /// Reconstruct this union from a decoded CBOR dynamic tree.\n");
        out.push_str(&dart_ctor_signature(
            2,
            &format!("factory {base}.fromCborValue"),
            &["Object? cbor".to_string()],
            " {",
        ));
        // A switch statement, not a switch expression: an arm class name can be
        // wider than the page, and a statement wraps the same way at any width.
        out.push_str("    final csilU = CsilCbor.unionPair(cbor);\n    switch (csilU[0]) {\n");
        for (i, choice) in choices.iter().enumerate() {
            let arm = union_arm_name(base, i, choice);
            let val = dart_from_cbor_expr(choice, "csilU[1]", records, decimal, aliases, unions);
            out.push_str(&format!("      case {i}:\n"));
            out.push_str(&dart_stmt(
                8,
                "return ",
                &DExpr::Call {
                    callee: arm,
                    args: vec![val],
                },
                ";",
            ));
        }
        out.push_str("      default:\n");
        out.push_str(&dart_stmt(
            8,
            "throw ",
            &DExpr::Call {
                callee: "FormatException".to_string(),
                args: vec![DExpr::Atom(dart_string_lit(&format!(
                    "csil cbor: unknown {base} variant"
                )))],
            },
            ";",
        ));
        out.push_str("    }\n  }\n\n");
        out.push_str("  /// Encode this union to canonical CSIL CBOR bytes.\n");
        out.push_str("  Uint8List toCbor() => CsilCbor.encodeValue(toCborValue());\n\n");
        out.push_str("  /// Decode a CSIL CBOR byte payload into this union.\n");
        out.push_str(&dart_from_cbor_factory(base));
        out
    }

    fn generate_group_choice(&self, name: &str, groups: &[CsilGroupExpression]) -> String {
        let base = dart_type_name(name);
        let mut out = String::new();
        out.push_str(&format!(
            "sealed class {base} {{\n  const {base}();\n}}\n\n"
        ));
        for (i, group) in groups.iter().enumerate() {
            let arm = format!("{base}Variant{i}");
            // Each variant is its own record-shaped final class extending the base.
            out.push_str(&dart_class_header(0, "final class", &arm, "extends", &base));
            let named: Vec<(String, String, &CsilGroupEntry)> = group
                .entries
                .iter()
                .filter_map(|e| entry_names(e).map(|(m, w)| (m, w, e)))
                .collect();
            for (member, _wire, entry) in &named {
                let ty = map_type(
                    &entry.value_type,
                    &entry.occurrence,
                    self.cfg.decimal_dart_type(),
                );
                out.push_str(&dart_field(2, &ty, member));
            }
            let params: Vec<String> = named
                .iter()
                .map(|(member, _wire, entry)| {
                    if matches!(entry.occurrence, Some(CsilOccurrence::Optional)) {
                        format!("this.{member}")
                    } else {
                        format!("required this.{member}")
                    }
                })
                .collect();
            out.push_str(&dart_ctor_decl(2, &arm, &params));
            out.push_str("}\n\n");
        }
        out
    }

    // -- Clients ------------------------------------------------------------

    /// Build one client file for the given `shape` at `filename`. `include_wire_ids`
    /// is true only for the canonical (sync) file so the async twin never re-declares
    /// the top-level `const` ordinals the sync file already owns. Returns `None` when
    /// the spec has no services to emit a client for.
    #[allow(clippy::too_many_arguments)]
    fn build_client_file(
        &self,
        spec: &CsilSpecSerialized,
        shape: ClientShape,
        filename: &str,
        include_wire_ids: bool,
        records: &std::collections::HashSet<String>,
        aliases: &std::collections::HashMap<String, CsilTypeExpression>,
        unions: &std::collections::HashMap<String, Vec<CsilTypeExpression>>,
        type_symbols: &[String],
    ) -> Option<GeneratedFile> {
        let mut services_code = String::new();
        for rule in &spec.rules {
            if let CsilRuleType::ServiceDef(service) = &rule.rule_type {
                services_code.push_str(
                    &self.generate_client(
                        spec, &rule.name, service, records, aliases, unions, shape,
                    ),
                );
                if include_wire_ids {
                    services_code.push_str(&self.generate_wire_ids(&rule.name, service));
                }
            }
        }
        if services_code.is_empty() {
            return None;
        }
        let mut body = String::new();
        body.push_str(&client_prelude(
            shape,
            spec.rpc_operations().next().is_some(),
        ));
        body.push('\n');
        body.push_str(&services_code);
        // The clients name the generated request/response types; an import they
        // do not use fails `dart analyze`.
        let extra = if type_symbols.iter().any(|t| mentions(&body, t)) {
            vec!["types.gen.dart".to_string()]
        } else {
            Vec::new()
        };
        Some(GeneratedFile {
            path: filename.to_string(),
            content: self.file_header("Generated service clients.", &extra, &body),
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn generate_client(
        &self,
        spec: &CsilSpecSerialized,
        name: &str,
        service: &CsilServiceDefinition,
        records: &std::collections::HashSet<String>,
        aliases: &std::collections::HashMap<String, CsilTypeExpression>,
        unions: &std::collections::HashMap<String, Vec<CsilTypeExpression>>,
        shape: ClientShape,
    ) -> String {
        let base = service_base_name(spec, name);
        let client = shape.client_name(&base);
        let transport = shape.transport_name();
        let decimal = self.cfg.decimal_dart_type();
        let aw = shape.await_kw();
        let asy = shape.async_kw();
        // Wire strings carry the verbatim CSIL service and op names
        // (csil-rpc-transport.md §1.1), so a Dart client reaches the same
        // endpoint as a Go/Python/TS peer.
        let wire_service = dart_string_lit(spec.declared_name(name));
        let mut out = String::new();
        out.push_str(&dart_comment(
            0,
            "///",
            &format!(
                "A typed, transport-agnostic client for the {name} service. The client owns (de)serialization; the carrier only moves bytes."
            ),
        ));
        out.push_str(&format!("final class {client} {{\n"));
        out.push_str(&dart_field(2, &transport, "transport"));
        out.push_str(&dart_ctor_signature(
            2,
            &format!("const {client}"),
            &["this.transport".to_string()],
            ";",
        ));
        out.push('\n');

        for op in &service.operations {
            if !matches!(op.direction, CsilServiceDirection::Unidirectional) {
                out.push_str(&format!(
                    "  // channel operation '{}' rides the router surface\n",
                    op.name
                ));
                continue;
            }
            let method = dart_member_name(&op.name);
            let wire_op = dart_string_lit(&op.name);
            let out_type = map_type(&success_type(op.success_output()), &None, decimal);
            let ret = shape.ret(&out_type);
            let out_decode = dart_from_cbor_expr(
                &success_type(op.success_output()),
                "CsilCbor.decode(csilResp)",
                records,
                decimal,
                aliases,
                unions,
            );
            let req_bytes = if is_null_input(&op.input_type) {
                DExpr::Atom("const <int>[]".to_string())
            } else if matches!(&op.input_type, CsilTypeExpression::Reference(n) if records.contains(&dart_type_name(n)))
            {
                // A record request serializes itself; a scalar/list request goes
                // through the encoder directly.
                DExpr::Atom("request.toCbor()".to_string())
            } else {
                DExpr::Call {
                    callee: "CsilCbor.encodeValue".to_string(),
                    args: vec![dart_to_cbor_expr(
                        &op.input_type,
                        "request",
                        records,
                        aliases,
                        unions,
                    )],
                }
            };
            let sig_params = if is_null_input(&op.input_type) {
                Vec::new()
            } else {
                let in_type = map_type(&op.input_type, &None, decimal);
                vec![format!("{in_type} request")]
            };
            out.push_str(&dart_signature(
                2,
                &format!("{ret} {method}"),
                &sig_params,
                &format!(" {asy}{{"),
            ));
            if op.rpc_reply_arms().is_some() {
                out.push_str(&dart_stmt(
                    4,
                    &format!("final (csilVariant, csilPayload) = {aw}"),
                    &DExpr::Call {
                        callee: "transport.callReply".to_string(),
                        args: vec![
                            DExpr::Atom(wire_service.clone()),
                            DExpr::Atom(wire_op.clone()),
                            req_bytes,
                        ],
                    },
                    ";",
                ));
                out.push_str(&dart_stmt(
                    4,
                    "final csilResp = ",
                    &DExpr::Call {
                        callee: "resolveRpcReply".to_string(),
                        args: vec![
                            DExpr::Atom(wire_service.clone()),
                            DExpr::Atom(wire_op),
                            DExpr::Atom("csilVariant".to_string()),
                            DExpr::Atom("csilPayload".to_string()),
                        ],
                    },
                    ";",
                ));
            } else {
                out.push_str(&dart_stmt(
                    4,
                    &format!("final csilResp = {aw}"),
                    &DExpr::Call {
                        callee: "transport.call".to_string(),
                        args: vec![
                            DExpr::Atom(wire_service.clone()),
                            DExpr::Atom(wire_op),
                            req_bytes,
                        ],
                    },
                    ";",
                ));
            }
            out.push_str(&dart_stmt(4, "return ", &out_decode, ";"));
            out.push_str("  }\n\n");
        }
        // The formatter allows no blank line before a closing class brace.
        if out.ends_with("\n\n") {
            out.pop();
        }
        out.push_str("}\n\n");
        out
    }

    // -- Servers ------------------------------------------------------------

    fn generate_server(&self, name: &str, service: &CsilServiceDefinition) -> String {
        let decimal = self.cfg.decimal_dart_type();
        let handler = format!("{}Handler", dart_type_name(name));
        let mut out = String::new();

        // Handler interface — host implements one method per operation.
        out.push_str(&dart_comment(
            0,
            "///",
            &format!(
                "The {name} service contract. A host `implements` this; the router dispatches decoded requests/messages to it."
            ),
        ));
        out.push_str(&format!("abstract interface class {handler} {{\n"));
        for op in &service.operations {
            let method = dart_member_name(&op.name);
            match op.direction {
                CsilServiceDirection::Unidirectional => {
                    let out_type = map_type(&success_type(op.success_output()), &None, decimal);
                    if is_null_input(&op.input_type) {
                        out.push_str(&dart_signature(
                            2,
                            &format!("{out_type} {method}"),
                            &[],
                            ";",
                        ));
                    } else {
                        let in_type = map_type(&op.input_type, &None, decimal);
                        out.push_str(&dart_signature(
                            2,
                            &format!("{out_type} {method}"),
                            &[format!("{in_type} request")],
                            ";",
                        ));
                    }
                }
                CsilServiceDirection::Bidirectional | CsilServiceDirection::OneWay => {
                    let in_type = map_type(&op.input_type, &None, decimal);
                    out.push_str(&dart_signature(
                        2,
                        &format!("void {method}"),
                        &[format!("{in_type} message")],
                        ";",
                    ));
                }
                CsilServiceDirection::Reverse => {
                    // Server pushes only; no inbound handler method.
                }
            }
        }
        out.push_str("}\n\n");

        // Verbose router: dispatch on the verbatim wire op name.
        if service_has_channel_ops(service) {
            out.push_str(&self.generate_router_verbose(name, service, &handler));
            if service.wire_id.is_some() {
                out.push_str(&self.generate_router_compact(name, service, &handler));
            }
        }
        out
    }

    fn generate_router_verbose(
        &self,
        name: &str,
        service: &CsilServiceDefinition,
        handler: &str,
    ) -> String {
        let decimal = self.cfg.decimal_dart_type();
        let fn_name = format!("route{}Channel", dart_type_name(name));
        let mut out = String::new();
        out.push_str(&dart_comment(
            0,
            "///",
            &format!(
                "Decode one inbound channel frame and dispatch to the matching {name} method by its verbatim wire op name (verbose profile)."
            ),
        ));
        out.push_str(&dart_signature(
            0,
            &format!("void {fn_name}"),
            &[
                format!("{handler} handler"),
                "CsilCodec codec".to_string(),
                "String op".to_string(),
                "List<int> data".to_string(),
            ],
            " {",
        ));
        out.push_str("  switch (op) {\n");
        for op in &service.operations {
            if !matches!(
                op.direction,
                CsilServiceDirection::Bidirectional | CsilServiceDirection::OneWay
            ) {
                continue;
            }
            let method = dart_member_name(&op.name);
            let in_type = map_type(&op.input_type, &None, decimal);
            out.push_str(&format!("    case {}:\n", dart_string_lit(&op.name)));
            out.push_str(&dart_stmt(
                6,
                "",
                &DExpr::Call {
                    callee: format!("handler.{method}"),
                    args: vec![DExpr::Atom(decode_cast("codec.decode(data)", &in_type))],
                },
                ";",
            ));
            out.push_str("      return;\n");
        }
        out.push_str(
            "    default:\n      throw ArgumentError('unknown channel op: $op');\n  }\n}\n\n",
        );
        out
    }

    fn generate_router_compact(
        &self,
        name: &str,
        service: &CsilServiceDefinition,
        handler: &str,
    ) -> String {
        let decimal = self.cfg.decimal_dart_type();
        let fn_name = format!("route{}ChannelCompact", dart_type_name(name));
        let mut out = String::new();
        out.push_str(&dart_comment(
            0,
            "///",
            &format!(
                "Compact-profile twin of route{}Channel: dispatch by @wire-id ordinal. The profile is negotiated on the wire, so a host keeps both routers.",
                dart_type_name(name)
            ),
        ));
        out.push_str(&dart_signature(
            0,
            &format!("void {fn_name}"),
            &[
                format!("{handler} handler"),
                "CsilCodec codec".to_string(),
                "int op".to_string(),
                "List<int> data".to_string(),
            ],
            " {",
        ));
        out.push_str("  switch (op) {\n");
        for op in &service.operations {
            if !matches!(
                op.direction,
                CsilServiceDirection::Bidirectional | CsilServiceDirection::OneWay
            ) {
                continue;
            }
            let Some(op_id) = op.wire_id else { continue };
            let method = dart_member_name(&op.name);
            let in_type = map_type(&op.input_type, &None, decimal);
            out.push_str(&format!("    case {op_id}:\n"));
            out.push_str(&dart_stmt(
                6,
                "",
                &DExpr::Call {
                    callee: format!("handler.{method}"),
                    args: vec![DExpr::Atom(decode_cast("codec.decode(data)", &in_type))],
                },
                ";",
            ));
            out.push_str("      return;\n");
        }
        out.push_str(
            "    default:\n      throw ArgumentError('unknown channel ordinal: $op');\n  }\n}\n\n",
        );
        out
    }

    /// `const` wire-id ordinals exposing `@wire-id(N)` so a host references them
    /// instead of hardcoding. Additive: nothing is emitted absent a wire-id.
    fn generate_wire_ids(&self, name: &str, service: &CsilServiceDefinition) -> String {
        let Some(service_id) = service.wire_id else {
            return String::new();
        };
        let prefix = dart_member_name(name);
        let mut out = String::new();
        out.push_str(&dart_comment(
            0,
            "//",
            &format!("Wire-id ordinals for the {name} service (compact profiles)."),
        ));
        out.push_str(&format!(
            "const int {prefix}ServiceWireId = {service_id};\n"
        ));
        for op in &service.operations {
            if let Some(op_id) = op.wire_id {
                let op_name = dart_member_name(&op.name).to_case(Case::Pascal);
                out.push_str(&format!("const int {prefix}Op{op_name}WireId = {op_id};\n"));
            }
        }
        out.push('\n');
        out
    }
}

/// `static final _byNumber = <int, Base>{...};`, wrapped as the formatter wraps a
/// map literal: the entries split first, and when the opening line is still too
/// wide the literal moves below the `=`.
fn dart_by_number(base: &str) -> String {
    let entry = "for (final member in values) member.wireNumber: member";
    let open = format!("  static final _byNumber = <int, {base}>{{");
    let flat = format!("{open}{entry}}};");
    if flat.len() <= DART_WIDTH {
        return format!("{flat}\n");
    }
    if open.len() <= DART_WIDTH {
        return format!("{open}\n    {entry},\n  }};\n");
    }
    format!("  static final _byNumber =\n      <int, {base}>{{\n        {entry},\n      }};\n")
}

/// `throw FormatException('<message>', value);` at `indent`.
fn dart_throw_format(indent: usize, message: &str) -> String {
    dart_stmt(
        indent,
        "throw ",
        &DExpr::Call {
            callee: "FormatException".to_string(),
            args: vec![
                DExpr::Atom(dart_string_lit(message)),
                DExpr::Atom("value".to_string()),
            ],
        },
        ";",
    )
}

/// `return ('<variant>', CsilCbor.encodeValue(<value>));` inside a reply encoder.
fn dart_reply_return(variant: &str, value: DExpr) -> String {
    dart_stmt(
        4,
        "return ",
        &DExpr::RecordLit {
            elems: vec![
                DExpr::Atom(dart_string_lit(variant)),
                DExpr::Call {
                    callee: "CsilCbor.encodeValue".to_string(),
                    args: vec![value],
                },
            ],
            trailing: false,
        },
        ";",
    )
}

/// `if (other is! Class) return false;`, wrapped as the formatter wraps it.
fn dart_type_guard(class_name: &str) -> String {
    let cond = format!("    if (other is! {class_name})");
    if cond.len() + " return false;".len() <= DART_WIDTH {
        format!("{cond} return false;\n")
    } else if cond.len() <= DART_WIDTH {
        format!("{cond}\n      return false;\n")
    } else {
        format!("    if (other\n        is! {class_name})\n      return false;\n")
    }
}

/// `factory <Class>.fromCbor(...)`, wrapped the way `dart format` wraps it.
fn dart_from_cbor_factory(class_name: &str) -> String {
    let head = format!("factory {class_name}.fromCbor");
    let params = ["List<int> bytes".to_string()];
    let body = DExpr::Call {
        callee: format!("{class_name}.fromCborValue"),
        args: vec![DExpr::Atom("CsilCbor.decode(bytes)".to_string())],
    };
    let flat = format!("  {head}(List<int> bytes) => {};", body.flat());
    if flat.len() <= DART_WIDTH {
        return format!("{flat}\n");
    }
    let mut out = dart_ctor_signature(2, &head, &params, " =>");
    // After a split parameter list the formatter keeps the arrow body on the
    // `) =>` line when its first line fits there.
    if out.ends_with("\n  ) =>\n") {
        let inline = body.render(2, 7, 1, 6);
        if first_line_fits(&inline, 7, 1) {
            out.truncate(out.len() - 1);
            out.push_str(&format!(" {inline};\n"));
            return out;
        }
    }
    out.push_str(&dart_stmt(6, "", &body, ";"));
    out
}

fn is_bytes_type(type_expr: &CsilTypeExpression) -> bool {
    matches!(type_expr, CsilTypeExpression::Builtin(name) if name == "bytes" || name == "bstr")
}

// ---------------------------------------------------------------------------
// Width-aware Dart rendering (dart format "tall style" parity)
// ---------------------------------------------------------------------------
//
// Consumers gate generated code on `dart format --set-exit-if-changed`, and the
// generator cannot shell out to the formatter (it runs sandboxed in WASM), so
// the emitters measure each would-be line against the formatter's 80-column
// page width and produce the same split shape the Dart 3.7+ "tall" formatter
// would choose: fully-split argument lists with a trailing comma, method
// chains one call per line at +4, conditional operands on their own lines at
// +4 (a chain nested in a branch lands at +6 from the operand, matching the
// formatter's extra expression indent), block-formatted trailing
// collection arguments, and always-split statement blocks (an IIFE body never
// stays on one line even when it would fit).

const DART_WIDTH: usize = 80;

fn pad(n: usize) -> String {
    " ".repeat(n)
}

/// A class declaration header (`{kw} {name} extends {base} {`) at `indent`:
/// flat when it fits, otherwise `extends` moves to its own continuation line
/// at `indent + 4` — mirrors how `dart format` wraps a long `extends` clause.
/// A synthesized (hoisted) union arm's name is `<Owner>_<field>Variant<N>`-
/// shaped and routinely overflows the page width, so this can't just be a
/// bare `format!`.
fn dart_class_header(indent: usize, kw: &str, name: &str, clause: &str, base: &str) -> String {
    let flat = format!("{kw} {name} {clause} {base} {{");
    if indent + flat.len() <= DART_WIDTH {
        format!("{}{flat}\n", pad(indent))
    } else if indent + 4 + clause.len() + base.len() + 3 <= DART_WIDTH {
        format!(
            "{}{kw} {name}\n{}{clause} {base} {{\n",
            pad(indent),
            pad(indent + 4)
        )
    } else {
        format!(
            "{}{kw} {name}\n{}{clause}\n{}{base} {{\n",
            pad(indent),
            pad(indent + 4),
            pad(indent + 8)
        )
    }
}

/// The Dart expressions the codec/client emitters produce, shaped so each node
/// can render itself flat or in the exact split form `dart format` would pick.
#[derive(Debug, Clone)]
enum DExpr {
    /// Never splits, whatever its width (member reads, literals, short casts —
    /// a long cast that needs to *split* is `Cast`, not this).
    Atom(String),
    /// `(inner)` — the tuple decoder's parenthesized optional element.
    Paren(Box<DExpr>),
    /// `expr as ty` — a cast, splittable (unlike `Atom`) for a long `ty`: a
    /// hoisted/synthesized type name (`<Owner>_<field>`-shaped) routinely
    /// overflows the page width where a short named-rule type never did.
    Cast { expr: Box<DExpr>, ty: String },
    /// `name: value` — a named argument.
    Named { name: String, value: Box<DExpr> },
    /// `recv.member` — a property read or a call without arguments. Unlike a
    /// `Call`, it has no argument list to split, so the formatter splits it
    /// before the dot instead.
    Member { recv: String, member: String },
    /// `callee(args...)`.
    Call { callee: String, args: Vec<DExpr> },
    /// `recv.m1(args).m2(args)...` — a method chain (splits every call at once).
    Chain {
        recv: Box<DExpr>,
        calls: Vec<(String, Vec<DExpr>)>,
    },
    /// `params => body`.
    Lambda { params: String, body: Box<DExpr> },
    /// `cond ? null : else` — the optional-field guard.
    CondNull { cond: String, else_: Box<DExpr> },
    /// `(() { bind return ret; })()` — statement blocks always split.
    Iife { bind: String, ret: Box<DExpr> },
    /// `prefix[elems...]`.
    ListLit { prefix: String, elems: Vec<DExpr> },
    /// `(elems...)` — a Dart 3 record literal; `trailing` keeps the mandatory
    /// comma of a one-element positional record.
    RecordLit { elems: Vec<DExpr>, trailing: bool },
}

impl DExpr {
    fn flat(&self) -> String {
        match self {
            DExpr::Atom(s) => s.clone(),
            DExpr::Paren(e) => format!("({})", e.flat()),
            DExpr::Cast { expr, ty } => format!("{} as {ty}", expr.flat()),
            DExpr::Named { name, value } => format!("{name}: {}", value.flat()),
            DExpr::Member { recv, member } => format!("{recv}.{member}"),
            DExpr::Call { callee, args } => format!("{callee}({})", join_flat(args)),
            DExpr::Chain { recv, calls } => {
                let mut out = recv.flat();
                for (name, args) in calls {
                    out.push_str(&format!(".{name}({})", join_flat(args)));
                }
                out
            }
            DExpr::Lambda { params, body } => format!("{params} => {}", body.flat()),
            DExpr::CondNull { cond, else_ } => format!("{cond} ? null : {}", else_.flat()),
            DExpr::Iife { bind, ret } => {
                format!("(() {{ {bind} return {}; }})()", ret.flat())
            }
            DExpr::ListLit { prefix, elems } => format!("{prefix}[{}]", join_flat(elems)),
            DExpr::RecordLit { elems, trailing } => {
                if *trailing {
                    format!("({},)", join_flat(elems))
                } else {
                    format!("({})", join_flat(elems))
                }
            }
        }
    }

    /// The formatter never keeps a statement block on one line, so anything
    /// containing an IIFE must render split even when its flat form would fit.
    fn force_split(&self) -> bool {
        match self {
            DExpr::Atom(_) | DExpr::Member { .. } => false,
            DExpr::Paren(e) => e.force_split(),
            DExpr::Cast { expr, .. } => expr.force_split(),
            DExpr::Named { value, .. } => value.force_split(),
            DExpr::Call { args, .. } => args.iter().any(DExpr::force_split),
            DExpr::Chain { recv, calls } => {
                recv.force_split()
                    || calls
                        .iter()
                        .any(|(_, args)| args.iter().any(DExpr::force_split))
            }
            DExpr::Lambda { body, .. } => body.force_split(),
            DExpr::CondNull { else_, .. } => else_.force_split(),
            DExpr::Iife { .. } => true,
            // The formatter always splits a collection that holds a non-empty
            // collection literal.
            DExpr::ListLit { elems, .. } => elems.iter().any(|e| {
                e.force_split() || matches!(e, DExpr::ListLit { elems, .. } if !elems.is_empty())
            }),
            DExpr::RecordLit { elems, .. } => elems.iter().any(DExpr::force_split),
        }
    }

    /// The opening line a "block argument" contributes when the formatter keeps
    /// a call's leading arguments in place and splits only its trailing
    /// collection / lambda-over-block argument. `None` for shapes the formatter
    /// refuses to block-format (an IIFE is an invocation, not a block).
    fn block_head(&self) -> Option<String> {
        match self {
            DExpr::ListLit { prefix, .. } => Some(format!("{prefix}[")),
            // A lambda argument is never block-head-merged into the
            // enclosing call: `dart format` always fully splits a call whose
            // argument is an arrow function with a multi-line body (e.g.
            // `.map((x) => [...])` becomes `.map(\n  (x) => [...],\n)`, never
            // `.map((x) => [`), even though the very same collection/switch
            // WOULD merge as a plain (non-lambda-wrapped) trailing argument
            // of an ordinary call — e.g. `MapEntry(k, [...])` does merge.
            // Confirmed empirically against `dart format` rather than
            // theorized: a lambda's body block-formats on its own via the
            // fully-split argument path (`render`), not via this merge path.
            DExpr::Lambda { .. } => None,
            DExpr::Call { callee, args } => {
                let (last, leading) = args.split_last()?;
                if leading.iter().any(DExpr::force_split) {
                    return None;
                }
                let head = last.block_head()?;
                let mut lead = join_flat(leading);
                if !lead.is_empty() {
                    lead.push_str(", ");
                }
                Some(format!("{callee}({lead}{head}"))
            }
            _ => None,
        }
    }

    /// Render starting at `col` on a line indented `li`, with `tail` trailing
    /// characters (comma/semicolon) still to come on the final line. `cont` is
    /// the continuation indent split chains and conditionals hang at.
    fn render(&self, li: usize, col: usize, tail: usize, cont: usize) -> String {
        let flat = self.flat();
        if !self.force_split() && col + flat.len() + tail <= DART_WIDTH {
            return flat;
        }
        match self {
            DExpr::Atom(s) => s.clone(),
            DExpr::Paren(e) => format!("({})", e.render(li, col + 1, tail + 1, cont)),
            // Reached only when `expr as ty` doesn't already fit at `col` — a
            // generic fallback (`Cast` is a Named-argument value in practice;
            // see the special case below, which is what actually fires for
            // that shape).
            // The `as` hangs four columns past the line the operand starts on.
            DExpr::Cast { expr, ty } => {
                format!("{}\n{}as {ty}", expr.render(li, col, 0, cont), pad(li + 4))
            }
            DExpr::Named { name, value } => {
                // A cast breaks after the colon (never continues inline) once
                // it stops fitting: `dart format` puts the receiver alone on
                // its own line rather than trailing a long `name: ` prefix.
                if let DExpr::Cast { expr, ty } = value.as_ref() {
                    let inline = format!("{} as {ty}", expr.flat());
                    if !expr.force_split() && cont + inline.len() + tail <= DART_WIDTH {
                        return format!("{name}:\n{}{inline}", pad(cont));
                    }
                    return format!(
                        "{name}:\n{}{}\n{}as {ty}",
                        pad(cont),
                        expr.render(cont, cont, 0, cont + 4),
                        pad(cont + 4)
                    );
                }
                // A conditional stays after the name only while its condition
                // does not split there.
                let conditional = matches!(value.as_ref(), DExpr::CondNull { .. });
                let inline = value.render(li, col + name.len() + 2, tail, li + 4);
                let split_cond =
                    conditional && inline.lines().next().is_some_and(|l| l.ends_with(" =="));
                if !split_cond && first_line_fits(&inline, col + name.len() + 2, tail) {
                    return format!("{name}: {inline}");
                }
                // The formatter moves a value whose first line overflows to its own
                // line; a conditional keeps `?`/`:` at the value's column there.
                let cont = if matches!(value.as_ref(), DExpr::CondNull { .. }) {
                    li + 4
                } else {
                    li + 8
                };
                let own_line = format!(
                    "{name}:\n{}{}",
                    pad(li + 4),
                    value.render(li + 4, li + 4, tail, cont)
                );
                // When the value overflows on its own line too, the formatter
                // keeps the layout that overflows less, and on a tie the layout
                // with fewer splits.
                let inline = format!("{name}: {inline}");
                if !conditional && overflow(&inline, col, tail) <= overflow(&own_line, col, tail) {
                    return inline;
                }
                own_line
            }
            DExpr::Member { recv, member } => format!("{recv}\n{}.{member}", pad(cont)),
            DExpr::Call { callee, args } => render_call(li, col, tail, callee, args),
            DExpr::Chain { recv, calls } => {
                if calls.len() == 1 && matches!(recv.as_ref(), DExpr::Atom(_)) {
                    let (name, args) = &calls[0];
                    return render_call(li, col, tail, &format!("{}.{name}", recv.flat()), args);
                }
                // A receiver too wide for its line splits its own arguments one
                // level deeper than the chain's continuation indent.
                let mut out = recv.render(cont, col, 0, cont + 4);
                for (i, (name, args)) in calls.iter().enumerate() {
                    let seg_tail = if i + 1 == calls.len() { tail } else { 0 };
                    out.push_str(&format!("\n{}.", pad(cont)));
                    out.push_str(&render_call(cont, cont + 1, seg_tail, name, args));
                }
                out
            }
            // The formatter prefers the whole body on the next line over a split
            // body after the arrow.
            DExpr::Lambda { params, body } => {
                let body_flat = body.flat();
                if !body.force_split() && li + 4 + body_flat.len() + tail <= DART_WIDTH {
                    return format!("{params} =>\n{}{body_flat}", pad(li + 4));
                }
                format!(
                    "{params} => {}",
                    body.render(li, col + params.len() + 4, tail, li + 4)
                )
            }
            DExpr::CondNull { cond, else_ } => format!(
                "{}\n{}? null\n{}: {}",
                dart_split_equality(cond, col),
                pad(cont),
                pad(cont),
                // `else_` starts right after `": "` (column `cont + 2`), so a
                // block-rendered value (e.g. the `Iife` a union/tuple decode
                // wraps itself in) must use `cont + 2` as ITS OWN indent base
                // too, or its closing delimiter lands two columns short of
                // the column its opening line actually started at.
                else_.render(cont + 2, cont + 2, tail, cont + 6)
            ),
            DExpr::Iife { bind, ret } => format!(
                "(() {{\n{}{bind}\n{}return {};\n{}}})()",
                pad(li + 2),
                pad(li + 2),
                ret.render(li + 2, li + 9, 1, li + 6),
                pad(li)
            ),
            DExpr::ListLit { .. } | DExpr::RecordLit { .. } => self.render_block(li),
        }
    }

    /// The split form of a block-formattable node: contents at `li + 2`, the
    /// closing delimiter back at `li`.
    fn render_block(&self, li: usize) -> String {
        match self {
            DExpr::ListLit { prefix, elems } => {
                let mut out = format!("{prefix}[\n");
                for e in elems {
                    out.push_str(&format!(
                        "{}{},\n",
                        pad(li + 2),
                        e.render(li + 2, li + 2, 1, li + 6)
                    ));
                }
                out.push_str(&format!("{}]", pad(li)));
                out
            }
            DExpr::RecordLit { elems, .. } => {
                let mut out = String::from("(\n");
                for e in elems {
                    out.push_str(&format!(
                        "{}{},\n",
                        pad(li + 2),
                        e.render(li + 2, li + 2, 1, li + 6)
                    ));
                }
                out.push_str(&format!("{})", pad(li)));
                out
            }
            DExpr::Lambda { params, body } => {
                format!("{params} => {}", body.render_block(li))
            }
            DExpr::Call { callee, args } => match args.split_last() {
                Some((last, leading)) => {
                    let mut lead = join_flat(leading);
                    if !lead.is_empty() {
                        lead.push_str(", ");
                    }
                    format!("{callee}({lead}{})", last.render_block(li))
                }
                None => self.flat(),
            },
            other => other.flat(),
        }
    }
}

/// A `lhs == rhs` condition at column `col`. Too wide for the page, it splits
/// after the operator with the right operand four columns in.
fn dart_split_equality(cond: &str, col: usize) -> String {
    match cond.split_once(" == ") {
        Some((lhs, rhs)) if col + cond.len() > DART_WIDTH => {
            format!("{lhs} ==\n{}{rhs}", pad(col + 4))
        }
        _ => cond.to_string(),
    }
}

/// Whether the first line of `rendered`, starting at column `col`, fits the page.
/// `tail` counts only when the rendering is a single line.
fn first_line_fits(rendered: &str, col: usize, tail: usize) -> bool {
    match rendered.split_once('\n') {
        Some((first, _)) => col + first.len() <= DART_WIDTH,
        None => col + rendered.len() + tail <= DART_WIDTH,
    }
}

/// The characters of `rendered` past the page width, with its first line starting
/// at column `col` and `tail` characters after its last line. When no layout fits,
/// the formatter picks the one with the fewest such characters.
fn overflow(rendered: &str, col: usize, tail: usize) -> usize {
    let lines: Vec<&str> = rendered.split('\n').collect();
    let last = lines.len() - 1;
    lines
        .iter()
        .enumerate()
        .map(|(i, line)| {
            let start = if i == 0 { col } else { 0 };
            let end = if i == last { tail } else { 0 };
            (start + line.len() + end).saturating_sub(DART_WIDTH)
        })
        .sum()
}

fn join_flat(args: &[DExpr]) -> String {
    let parts: Vec<String> = args.iter().map(DExpr::flat).collect();
    parts.join(", ")
}

/// `callee(args)` starting at `col` on a line indented `li`: flat when it fits;
/// block-formatted when only a trailing collection argument overflows;
/// otherwise fully split, one argument per line with a trailing comma.
fn render_call(li: usize, col: usize, tail: usize, callee: &str, args: &[DExpr]) -> String {
    let flat_args = join_flat(args);
    let forced = args.iter().any(DExpr::force_split);
    if !forced && col + callee.len() + 2 + flat_args.len() + tail <= DART_WIDTH {
        return format!("{callee}({flat_args})");
    }
    if let Some((last, leading)) = args.split_last()
        && !leading.iter().any(DExpr::force_split)
        && let Some(head) = last.block_head()
    {
        let mut lead = join_flat(leading);
        if !lead.is_empty() {
            lead.push_str(", ");
        }
        if col + callee.len() + 1 + lead.len() + head.len() <= DART_WIDTH {
            return format!("{callee}({lead}{})", last.render_block(li));
        }
    }
    if args.is_empty() {
        return format!("{callee}()");
    }
    let mut out = format!("{callee}(\n");
    for arg in args {
        out.push_str(&format!(
            "{}{},\n",
            pad(li + 2),
            arg.render(li + 2, li + 2, 1, li + 6)
        ));
    }
    out.push_str(&format!("{})", pad(li)));
    out
}

/// One statement line `prefix expr suffix` at `indent`, split per the tall
/// style when it exceeds the page width. Returns the line(s) with trailing `\n`.
fn dart_stmt(indent: usize, prefix: &str, expr: &DExpr, suffix: &str) -> String {
    let flat = expr.flat();
    if !expr.force_split() && indent + prefix.len() + flat.len() + suffix.len() <= DART_WIDTH {
        return format!("{}{prefix}{flat}{suffix}\n", pad(indent));
    }
    // The formatter splits a property read after the `=` before it splits the
    // read itself (a call without arguments splits at the dot first).
    if prefix.ends_with("= ")
        && matches!(expr, DExpr::Member { member, .. } if !member.ends_with(')'))
        && indent + 4 + flat.len() + suffix.len() <= DART_WIDTH
    {
        return format!(
            "{}{}\n{}{flat}{suffix}\n",
            pad(indent),
            prefix.trim_end(),
            pad(indent + 4)
        );
    }
    let inline = expr.render(indent, indent + prefix.len(), suffix.len(), indent + 4);
    // An assignment whose right side cannot start on the `=` line moves the whole
    // right side to the next line, four columns in.
    // Keep the constructor on the assignment line if its name alone
    // exceeds the available width on a continuation line.
    let long_call =
        matches!(expr, DExpr::Call { callee, .. } if indent + 4 + callee.len() + 1 > DART_WIDTH);
    if prefix.ends_with("= ")
        && !long_call
        && !first_line_fits(&inline, indent + prefix.len(), suffix.len())
    {
        return format!(
            "{}{}\n{}{}{suffix}\n",
            pad(indent),
            prefix.trim_end(),
            pad(indent + 4),
            expr.render(indent + 4, indent + 4, suffix.len(), indent + 8)
        );
    }
    format!("{}{prefix}{inline}{suffix}\n", pad(indent))
}

/// A braceless `if (cond) prefix expr suffix;` guard: one line when it fits,
/// otherwise the condition alone with the body statement at +2 (the formatter
/// preserves the braceless form and only wraps it).
fn dart_if_stmt(indent: usize, cond: &str, prefix: &str, expr: &DExpr, suffix: &str) -> String {
    let flat = expr.flat();
    let head_len = indent + 4 + cond.len() + 2;
    if !expr.force_split() && head_len + prefix.len() + flat.len() + suffix.len() <= DART_WIDTH {
        return format!("{}if ({cond}) {prefix}{flat}{suffix}\n", pad(indent));
    }
    format!(
        "{}if ({cond})\n{}",
        pad(indent),
        dart_stmt(indent + 2, prefix, expr, suffix)
    )
}

/// The byte offsets of the spaces in `text` that are outside `<>`, `()`, `[]`
/// and `{}`: the places where the formatter may break a type or a declaration.
fn top_level_spaces(text: &str) -> Vec<usize> {
    let mut depth = 0usize;
    let mut out = Vec::new();
    for (at, c) in text.char_indices() {
        match c {
            '<' | '(' | '[' | '{' => depth += 1,
            '>' | ')' | ']' | '}' => depth = depth.saturating_sub(1),
            ' ' if depth == 0 => out.push(at),
            _ => {}
        }
    }
    out
}

/// One parameter (or field type plus name) at `indent`. When it is too wide, the
/// formatter puts each top-level word on its own line at the same indent.
fn dart_split_words(indent: usize, text: &str, tail: &str) -> String {
    if indent + text.len() + tail.len() <= DART_WIDTH {
        return format!("{}{text}{tail}\n", pad(indent));
    }
    let mut out = String::new();
    let mut from = 0;
    for at in top_level_spaces(text) {
        out.push_str(&format!("{}{}\n", pad(indent), &text[from..at]));
        from = at + 1;
    }
    out.push_str(&format!("{}{}{tail}\n", pad(indent), &text[from..]));
    out
}

/// `name(params)tail` at `indent`, with the parameters one per line when the
/// flat form is too wide.
fn dart_params(indent: usize, name: &str, params: &[String], tail: &str) -> String {
    let flat = format!("{}{name}({}){tail}", pad(indent), params.join(", "));
    if params.is_empty() || flat.len() <= DART_WIDTH {
        return format!("{flat}\n");
    }
    let mut out = format!("{}{name}(\n", pad(indent));
    for p in params {
        out.push_str(&dart_split_words(indent + 2, p, ","));
    }
    out.push_str(&format!("{}){tail}\n", pad(indent)));
    out
}

/// A declaration signature `head(params)tail` at `indent`, where `head` ends with
/// the declared name and may start with modifiers and a return type. Wrapped as
/// the formatter wraps it: the parameters split first; when `head(` alone is too
/// wide, the return type goes on its own line, and a too-wide generic return type
/// splits inside its angle brackets.
fn dart_signature(indent: usize, head: &str, params: &[String], tail: &str) -> String {
    let flat = format!("{}{head}({}){tail}", pad(indent), params.join(", "));
    if flat.len() <= DART_WIDTH {
        return format!("{flat}\n");
    }
    let Some(&at) = top_level_spaces(head).last() else {
        return dart_params(indent, head, params, tail);
    };
    if indent + head.len() < DART_WIDTH && !params.is_empty() {
        return dart_params(indent, head, params, tail);
    }
    let (ret, name) = (&head[..at], &head[at + 1..]);
    let mut out = dart_return_type(indent, ret);
    out.push_str(&dart_params(indent, name, params, tail));
    out
}

/// A return type (with its modifiers) on its own line.
fn dart_return_type(indent: usize, ret: &str) -> String {
    if indent + ret.len() <= DART_WIDTH {
        return format!("{}{ret}\n", pad(indent));
    }
    let word = top_level_spaces(ret).last().map_or(0, |at| at + 1);
    let (mods, ty) = ret.split_at(word);
    match (ty.find('<'), ty.strip_suffix('>')) {
        (Some(open), Some(body)) => format!(
            "{}{mods}{}\n{}{}\n{}>\n",
            pad(indent),
            &ty[..=open],
            pad(indent + 2),
            &body[open + 1..],
            pad(indent)
        ),
        _ => format!("{}{ret}\n", pad(indent)),
    }
}

/// A constructor or factory signature: the head never splits, only the
/// parameters do.
fn dart_ctor_signature(indent: usize, head: &str, params: &[String], tail: &str) -> String {
    dart_params(indent, head, params, tail)
}

/// `text` as comment lines at `indent`, wrapped at word breaks to the page width.
/// The formatter never wraps a comment, so the generator must.
fn dart_comment(indent: usize, marker: &str, text: &str) -> String {
    let lead = format!("{}{marker} ", pad(indent));
    let mut out = String::new();
    let mut line = lead.clone();
    for word in text.split_whitespace() {
        if line.len() > lead.len() && line.chars().count() + 1 + word.chars().count() > DART_WIDTH {
            out.push_str(line.trim_end());
            out.push('\n');
            line = lead.clone();
        }
        if line.len() > lead.len() {
            line.push(' ');
        }
        line.push_str(word);
    }
    out.push_str(line.trim_end());
    out.push('\n');
    out
}

/// The top-level names `types.gen.dart` declares, so another file imports it only
/// when it uses one of them.
fn declared_symbols(types_code: &str) -> Vec<String> {
    let ident = |text: &str| -> String {
        text.chars()
            .take_while(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '$')
            .collect()
    };
    let mut out = Vec::new();
    for line in types_code.lines() {
        if line.starts_with([' ', '/', '}']) {
            continue;
        }
        for kw in ["class ", "enum ", "typedef "] {
            if let Some(at) = line.find(kw) {
                out.push(ident(&line[at + kw.len()..]));
            }
        }
        for word in line.split([' ', '(']) {
            if word == "resolveRpcReply" || (word.starts_with("encode") && word.ends_with("Reply"))
            {
                out.push(word.to_string());
            }
        }
    }
    out.retain(|name| !name.is_empty());
    out
}

/// `expr as ty`, without the cast when `ty` is `Object?`: the analyzer flags a
/// cast that changes nothing.
fn decode_cast(expr: &str, ty: &str) -> String {
    if ty == "Object?" {
        expr.to_string()
    } else {
        format!("{expr} as {ty}")
    }
}

/// Whether `ty` is `Object?` in Dart, also through a typedef chain such as
/// `typedef Mixed = Object?;`.
fn is_object_type(
    ty: &CsilTypeExpression,
    aliases: &std::collections::HashMap<String, CsilTypeExpression>,
    decimal: &str,
) -> bool {
    let mut ty = ty;
    for _ in 0..32 {
        match ty {
            CsilTypeExpression::Reference(name) => match aliases.get(name) {
                Some(target) => ty = target,
                None => return false,
            },
            CsilTypeExpression::Constrained { base_type, .. } => ty = base_type,
            other => return map_type(other, &None, decimal) == "Object?",
        }
    }
    false
}

/// How `toMap`/`toCborValue` read a field: a field named `map` would otherwise
/// read the local map those methods build.
fn field_read(member: &str) -> String {
    if member == "map" {
        "this.map".to_string()
    } else {
        member.to_string()
    }
}

/// `final Type name;` at `indent`, with the name on the next line when too wide.
fn dart_field(indent: usize, ty: &str, name: &str) -> String {
    let flat = format!("{}final {ty} {name};", pad(indent));
    if flat.len() <= DART_WIDTH {
        return format!("{flat}\n");
    }
    format!("{}final {ty}\n{}{name};\n", pad(indent), pad(indent))
}

/// A const constructor with named parameters: flat when it fits, otherwise one
/// parameter per line. A fieldless record uses the unnamed form — Dart rejects
/// an empty named-parameter list (`const X({});` is a syntax error).
fn dart_ctor_decl(indent: usize, class_name: &str, params: &[String]) -> String {
    if params.is_empty() {
        return format!("{}const {class_name}();\n", pad(indent));
    }
    let flat = format!(
        "{}const {class_name}({{{}}});\n",
        pad(indent),
        params.join(", ")
    );
    if flat.len() - 1 <= DART_WIDTH {
        return flat;
    }
    let mut out = format!("{}const {class_name}({{\n", pad(indent));
    for p in params {
        out.push_str(&dart_split_words(indent + 2, p, ","));
    }
    out.push_str(&format!("{}}});\n", pad(indent)));
    out
}

// ---------------------------------------------------------------------------
// Codec value transforms (deep toCbor/fromCbor)
// ---------------------------------------------------------------------------

/// The record type names (Dart class names) the codec covers — those whose CBOR
/// form is a map and which therefore expose `toCborValue`/`fromCborValue`.
fn record_names(spec: &CsilSpecSerialized) -> std::collections::HashSet<String> {
    spec.rules
        .iter()
        .filter_map(|r| match &r.rule_type {
            CsilRuleType::GroupDef(_) => Some(dart_type_name(&r.name)),
            CsilRuleType::TypeDef(CsilTypeExpression::Group(_)) => Some(dart_type_name(&r.name)),
            _ => None,
        })
        .collect()
}

/// The transparent type aliases the codec resolves through, keyed by the raw rule
/// name a `Reference` carries: a `TypeDef` whose target is a map / array / scalar /
/// reference (NOT a record group), plus an all-literal choice — uniform (a closed
/// string/int enum) OR mixed-kind (`"a" / 1`), per `csilgen_common::all_literal`
/// — `union_choices` deliberately excludes these, since their wire form is the
/// bare literal rather than a tagged sum. A field referencing a scalar/collection
/// alias is typed as the alias (`typedef StringInt64Map = Map<...>`), so its value
/// IS the underlying shape — the codec must recurse into that shape rather than pass
/// the bare reference straight through (which, for a record-carrying collection,
/// would drop the nested records; for a closed enum, would skip `dart_from_cbor_expr`'s
/// `expectOneOf` membership check entirely and silently accept an out-of-set value).
fn codec_aliases(
    spec: &CsilSpecSerialized,
) -> std::collections::HashMap<String, CsilTypeExpression> {
    spec.rules
        .iter()
        .filter_map(|rule| match &rule.rule_type {
            CsilRuleType::TypeDef(t) => match t {
                CsilTypeExpression::Group(_) => None,
                CsilTypeExpression::Choice(cs) if !csilgen_common::all_literal(cs) => None,
                other => Some((rule.name.clone(), other.clone())),
            },
            CsilRuleType::TypeChoice(cs) if csilgen_common::all_literal(cs) => {
                Some((rule.name.clone(), CsilTypeExpression::Choice(cs.clone())))
            }
            _ => None,
        })
        .collect()
}

/// Whether a type contains (anywhere) a reference to a codec'd record, so a value
/// of it must be recursively mapped rather than passed straight to the CBOR encoder.
fn contains_record(
    ty: &CsilTypeExpression,
    records: &std::collections::HashSet<String>,
    aliases: &std::collections::HashMap<String, CsilTypeExpression>,
    unions: &std::collections::HashMap<String, Vec<CsilTypeExpression>>,
) -> bool {
    match ty {
        // A `cddl_time` is a DateTime like a `timestamp`, so the encoder cannot tell
        // them apart by runtime type; it needs the explicit tag-1 wrapper.
        CsilTypeExpression::Builtin(name) if name == "date" || name == "cddl_time" => true,
        // A reference is either a record directly, or a transparent alias whose
        // underlying shape (e.g. `M = {* text => SomeRecord}`) may itself carry one.
        CsilTypeExpression::Reference(_) if dart_text_enum(ty, aliases).is_some() => true,
        CsilTypeExpression::Reference(name) if records.contains(&dart_type_name(name)) => true,
        // A union value is never a shape the CBOR encoder handles by runtime type —
        // it is lowered to a tagged sum — so a list/map of unions must recurse.
        CsilTypeExpression::Reference(name) if unions.contains_key(name) => true,
        CsilTypeExpression::Reference(name) => aliases
            .get(name)
            .is_some_and(|underlying| contains_record(underlying, records, aliases, unions)),
        // A tuple is lowered to a positional array, so it always needs the transform.
        CsilTypeExpression::Tuple(_) => true,
        CsilTypeExpression::Array { element_type, .. } => {
            contains_record(element_type, records, aliases, unions)
        }
        // A dynamic map is written with its keys sorted, so it always needs the
        // transform.
        CsilTypeExpression::Map { .. } => true,
        CsilTypeExpression::Constrained { base_type, .. } => {
            contains_record(base_type, records, aliases, unions)
        }
        _ => false,
    }
}

/// The CDDL prelude names constants as types (`true = #7.21`). They go through the
/// literal codec, so `literal_true: true` writes 0xf5. `undefined` reads and
/// writes as null, as in every other target.
fn prelude_literal(ty: &CsilTypeExpression) -> Option<CsilTypeExpression> {
    let CsilTypeExpression::Builtin(name) = ty else {
        return None;
    };
    let literal = match name.as_str() {
        "true" => CsilLiteralValue::Bool(true),
        "false" => CsilLiteralValue::Bool(false),
        "undefined" => CsilLiteralValue::Null,
        _ => return None,
    };
    Some(CsilTypeExpression::Literal(literal))
}

/// A Dart expression turning `expr` (a typed value) into the dynamic tree the CBOR
/// encoder consumes: scalars/bytes/DateTime pass straight through (the encoder keys
/// on runtime type); a nested record becomes its `toCborValue()` map; lists and maps
/// recurse only when they carry records.
fn dart_to_cbor_expr(
    ty: &CsilTypeExpression,
    expr: &str,
    records: &std::collections::HashSet<String>,
    aliases: &std::collections::HashMap<String, CsilTypeExpression>,
    unions: &std::collections::HashMap<String, Vec<CsilTypeExpression>>,
) -> DExpr {
    if let Some(literal) = prelude_literal(ty) {
        return dart_to_cbor_expr(&literal, expr, records, aliases, unions);
    }
    match ty {
        CsilTypeExpression::Builtin(name) if name == "date" => DExpr::Call {
            callee: "CsilCbor.dateValue".to_string(),
            args: vec![DExpr::Atom(expr.to_string())],
        },
        CsilTypeExpression::Builtin(name) if name == "cddl_time" => DExpr::Call {
            callee: "CsilCbor.cddlTimeValue".to_string(),
            args: vec![DExpr::Atom(expr.to_string())],
        },
        CsilTypeExpression::Constrained { base_type, .. } => {
            dart_to_cbor_expr(base_type, expr, records, aliases, unions)
        }
        CsilTypeExpression::Reference(_) if dart_text_enum(ty, aliases).is_some() => {
            let numeric = dart_text_enum(ty, aliases).and_then(|name| aliases.get(name)).is_some_and(|t| matches!(t, CsilTypeExpression::Choice(arms) if csilgen_common::enum_numbers(arms).is_some()));
            DExpr::Member {
                recv: expr.to_string(),
                member: if numeric { "wireNumber" } else { "wireValue" }.to_string(),
            }
        }
        CsilTypeExpression::Reference(name) if records.contains(&dart_type_name(name)) => {
            DExpr::Member {
                recv: expr.to_string(),
                member: "toCborValue()".to_string(),
            }
        }
        // A union lowers itself to its tagged sum (see `union_codec`).
        CsilTypeExpression::Reference(name) if unions.contains_key(name) => DExpr::Member {
            recv: expr.to_string(),
            member: "toCborValue()".to_string(),
        },
        // A transparent alias is typed as its underlying shape, so the value flowing
        // here IS that shape: recurse into it (a map-of-record alias then maps each
        // value through `toCborValue` instead of passing the bare map straight on,
        // which would drop the nested records).
        CsilTypeExpression::Reference(name) if aliases.contains_key(name) => {
            dart_to_cbor_expr(&aliases[name], expr, records, aliases, unions)
        }
        CsilTypeExpression::Literal(value) => DExpr::Atom(literal_to_dart(value)),
        // A tuple is a positional CBOR array; an absent optional element is `null` in
        // place (the array keeps its fixed length).
        CsilTypeExpression::Tuple(group) => {
            let all_keyed = !group.entries.is_empty()
                && group.entries.iter().all(|e| wire_key_of_entry(e).is_some());
            let elems: Vec<DExpr> = group
                .entries
                .iter()
                .enumerate()
                .map(|(i, e)| {
                    let access = if all_keyed {
                        format!(
                            "{expr}.{}",
                            dart_member_name(&wire_key_of_entry(e).unwrap())
                        )
                    } else {
                        format!("{expr}.${}", i + 1)
                    };
                    let conv = dart_to_cbor_expr(&e.value_type, &access, records, aliases, unions);
                    if matches!(e.occurrence, Some(CsilOccurrence::Optional))
                        && conv.flat() != access
                    {
                        DExpr::CondNull {
                            cond: format!("{access} == null"),
                            else_: Box::new(conv),
                        }
                    } else {
                        conv
                    }
                })
                .collect();
            DExpr::ListLit {
                prefix: "<Object?>".to_string(),
                elems,
            }
        }
        CsilTypeExpression::Array { element_type, .. }
            if contains_record(element_type, records, aliases, unions) =>
        {
            let inner = dart_to_cbor_expr(element_type, "csilE", records, aliases, unions);
            DExpr::Chain {
                recv: Box::new(DExpr::Atom(expr.to_string())),
                calls: vec![
                    (
                        "map".to_string(),
                        vec![DExpr::Lambda {
                            params: "(csilE)".to_string(),
                            body: Box::new(inner),
                        }],
                    ),
                    ("toList".to_string(), vec![]),
                ],
            }
        }
        // A dynamic map is written in canonical key order (RFC 8949 section 4.2.1).
        CsilTypeExpression::Map { key, value, .. } => {
            let k = dart_to_cbor_expr(key, "csilK", records, aliases, unions);
            let v = dart_to_cbor_expr(value, "csilV", records, aliases, unions);
            let entries = if k.flat() == "csilK" && v.flat() == "csilV" {
                DExpr::Atom(expr.to_string())
            } else {
                DExpr::Chain {
                    recv: Box::new(DExpr::Atom(expr.to_string())),
                    calls: vec![(
                        "map".to_string(),
                        vec![DExpr::Lambda {
                            params: "(csilK, csilV)".to_string(),
                            body: Box::new(DExpr::Call {
                                callee: "MapEntry".to_string(),
                                args: vec![k, v],
                            }),
                        }],
                    )],
                }
            };
            DExpr::Call {
                callee: "CsilCbor.sortedMap".to_string(),
                args: vec![entries],
            }
        }
        // Scalars, bytes, DateTime, decimal, string-choices, and record-free
        // lists/maps are already a shape the encoder handles by runtime type.
        _ => DExpr::Atom(expr.to_string()),
    }
}

/// A Dart expression reconstructing a typed value from `expr` (the decoded dynamic
/// tree node).
fn dart_from_cbor_expr(
    ty: &CsilTypeExpression,
    expr: &str,
    records: &std::collections::HashSet<String>,
    decimal: &str,
    aliases: &std::collections::HashMap<String, CsilTypeExpression>,
    unions: &std::collections::HashMap<String, Vec<CsilTypeExpression>>,
) -> DExpr {
    if let Some(literal) = prelude_literal(ty) {
        return dart_from_cbor_expr(&literal, expr, records, decimal, aliases, unions);
    }
    match ty {
        CsilTypeExpression::Constrained { base_type, .. } => {
            dart_from_cbor_expr(base_type, expr, records, decimal, aliases, unions)
        }
        CsilTypeExpression::Builtin(name) => {
            let cast = |ty: &str| DExpr::Cast {
                expr: Box::new(DExpr::Atom(expr.to_string())),
                ty: ty.to_string(),
            };
            let call = |callee: &str| DExpr::Call {
                callee: callee.to_string(),
                args: vec![DExpr::Atom(expr.to_string())],
            };
            match name.as_str() {
                // `nint` is signed; the codec decodes the negative major to a Dart int.
                "int" | "uint" | "nint" => cast("int"),
                "float" | "float16" | "float32" | "float64" => {
                    DExpr::Atom(format!("({expr} as num).toDouble()"))
                }
                "text" | "tstr" => cast("String"),
                "bytes" | "bstr" => cast("Uint8List"),
                "bool" => cast("bool"),
                "date" => call("CsilCbor.asDate"),
                "timestamp" => cast("DateTime"),
                "cddl_time" => call("CsilCbor.asCddlTime"),
                "decimal" => cast(decimal),
                _ => DExpr::Atom(expr.to_string()),
            }
        }
        CsilTypeExpression::Reference(name) if dart_text_enum(ty, aliases).is_some() => {
            DExpr::Call {
                callee: format!(
                    "{}.{}",
                    dart_type_name(name),
                    if matches!(aliases.get(name), Some(CsilTypeExpression::Choice(arms)) if csilgen_common::enum_numbers(arms).is_some())
                    {
                        "fromNumber"
                    } else {
                        "fromWire"
                    }
                ),
                args: vec![DExpr::Atom(expr.into())],
            }
        }
        CsilTypeExpression::Reference(name) if records.contains(&dart_type_name(name)) => {
            DExpr::Call {
                callee: format!("{}.fromCborValue", dart_type_name(name)),
                args: vec![DExpr::Atom(expr.to_string())],
            }
        }
        // A union decodes itself from its tagged sum (see `union_codec`).
        CsilTypeExpression::Reference(name) if unions.contains_key(name) => DExpr::Call {
            callee: format!("{}.fromCborValue", dart_type_name(name)),
            args: vec![DExpr::Atom(expr.to_string())],
        },
        // A transparent alias decodes as its underlying shape (the field is typed as
        // that shape), so a map-of-record alias reconstructs each value through
        // `fromCborValue` and casts to the named-typed map rather than yielding the
        // raw decoded dynamic map, which mistypes the entries and drops the records.
        CsilTypeExpression::Reference(name) if aliases.contains_key(name) => {
            dart_from_cbor_expr(&aliases[name], expr, records, decimal, aliases, unions)
        }
        CsilTypeExpression::Literal(value) => DExpr::Call {
            callee: "CsilCbor.expectLiteral".to_string(),
            args: vec![
                DExpr::Atom(expr.to_string()),
                DExpr::Atom(literal_to_dart(value)),
                DExpr::Atom(literal_to_dart(value)),
            ],
        },
        // A tuple reconstructs the Dart 3 record from the positional array; an absent
        // optional element stays `null` in place.
        CsilTypeExpression::Tuple(group) => {
            let all_keyed = !group.entries.is_empty()
                && group.entries.iter().all(|e| wire_key_of_entry(e).is_some());
            let elems: Vec<DExpr> = group
                .entries
                .iter()
                .enumerate()
                .map(|(i, e)| {
                    let elem_expr = format!("csilT[{i}]");
                    let dec = dart_from_cbor_expr(
                        &e.value_type,
                        &elem_expr,
                        records,
                        decimal,
                        aliases,
                        unions,
                    );
                    let val = if matches!(e.occurrence, Some(CsilOccurrence::Optional)) {
                        DExpr::CondNull {
                            cond: format!("{elem_expr} == null"),
                            else_: Box::new(DExpr::Paren(Box::new(dec))),
                        }
                    } else {
                        dec
                    };
                    if all_keyed {
                        DExpr::Named {
                            name: dart_member_name(&wire_key_of_entry(e).unwrap()),
                            value: Box::new(val),
                        }
                    } else {
                        val
                    }
                })
                .collect();
            // A single-element positional record needs the trailing-comma form.
            let trailing = !all_keyed && elems.len() == 1;
            DExpr::Iife {
                bind: format!("final csilT = {expr} as List;"),
                ret: Box::new(DExpr::RecordLit { elems, trailing }),
            }
        }
        // Helper calls instead of `.map(...).cast<T>()` chains: the element type is
        // inferred from the lambdas, and a call wraps the same way at every width.
        CsilTypeExpression::Array { element_type, .. } => {
            let inner =
                dart_from_cbor_expr(element_type, "csilE", records, decimal, aliases, unions);
            DExpr::Call {
                callee: "CsilCbor.listOf".to_string(),
                args: vec![
                    DExpr::Atom(expr.to_string()),
                    DExpr::Lambda {
                        params: "(csilE)".to_string(),
                        body: Box::new(inner),
                    },
                ],
            }
        }
        CsilTypeExpression::Map { key, value, .. } => {
            let k = dart_from_cbor_expr(key, "csilK", records, decimal, aliases, unions);
            let v = dart_from_cbor_expr(value, "csilV", records, decimal, aliases, unions);
            DExpr::Call {
                callee: "CsilCbor.mapOf".to_string(),
                args: vec![
                    DExpr::Atom(expr.to_string()),
                    DExpr::Lambda {
                        params: "(csilK)".to_string(),
                        body: Box::new(k),
                    },
                    DExpr::Lambda {
                        params: "(csilV)".to_string(),
                        body: Box::new(v),
                    },
                ],
            }
        }
        // An all-literal choice's wire form is the bare literal (its own
        // discriminant) — decode has no index to dispatch on the way a tagged-
        // sum union does, so membership in the closed set is the only check
        // available. `choice_arm_literal` sees through a `.default`-style
        // control-operator wrapper on the last arm.
        CsilTypeExpression::Choice(choices) if is_string_choice(choices) => DExpr::Call {
            callee: "CsilCbor.expectOneOf<String>".to_string(),
            args: vec![DExpr::Atom(expr.to_string()), choice_literal_list(choices)],
        },
        CsilTypeExpression::Choice(choices) if is_int_choice(choices) => DExpr::Call {
            callee: "CsilCbor.expectOneOf<int>".to_string(),
            args: vec![DExpr::Atom(expr.to_string()), choice_literal_list(choices)],
        },
        // A mixed-kind all-literal choice (`"a" / 1`) — still an `Enum` per
        // `csilgen_common::all_literal`, just not a uniform string/int one. Its
        // runtime value can be any Dart type, so the membership check is generic
        // over `Object?`; `CsilCbor.expectOneOf` (and `_valueEquals` underneath
        // it) already handle a heterogeneous `List<Object?>` with no changes.
        CsilTypeExpression::Choice(choices) if csilgen_common::all_literal(choices) => {
            DExpr::Call {
                callee: "CsilCbor.expectOneOf<Object?>".to_string(),
                args: vec![DExpr::Atom(expr.to_string()), choice_literal_list(choices)],
            }
        }
        _ => DExpr::Atom(expr.to_string()),
    }
}

/// `const [<lit1>, <lit2>, ...]` — the closed set of literal values for an
/// all-literal choice, in declaration order, for `CsilCbor.expectOneOf`'s
/// membership check. `literal_to_dart` renders every `CsilLiteralValue` kind
/// (not just `Text`), so this already produces a valid Dart literal expression
/// for a mixed-kind enum's members (e.g. `const ['pending', 42]`).
fn choice_literal_list(choices: &[CsilTypeExpression]) -> DExpr {
    let elems = choices
        .iter()
        .filter_map(csilgen_common::choice_arm_literal)
        .map(|lit| DExpr::Atom(literal_to_dart(lit)))
        .collect();
    DExpr::ListLit {
        prefix: "const ".to_string(),
        elems,
    }
}

// ---------------------------------------------------------------------------
// Static preludes
// ---------------------------------------------------------------------------

/// Client scaffolding: the transport seam every generated client delegates to.
/// The generator never owns the wire — the host injects a transport that encodes the
/// request, performs the (service, op) call, and decodes the reply. An async shape
/// returns a `Future<Uint8List>` (the carrier owns the I/O round-trip); the codec the
/// client builds on stays synchronous either way. The sync text is byte-for-byte the
/// pre-async output so a `sync`/pre-existing consumer sees no change.
///
/// `has_reply` adds `callReply` only when an operation has more than one reply
/// arm: `call` returns bytes alone, so it cannot carry the reply variant that
/// selects the arm. A spec without such an operation keeps the one-method seam.
fn client_prelude(shape: ClientShape, has_reply: bool) -> String {
    let name = shape.transport_name();
    let ret = if shape.is_async {
        "Future<Uint8List>"
    } else {
        "List<int>"
    };
    let seam_params = [
        "String service".to_string(),
        "String op".to_string(),
        "List<int> request".to_string(),
    ];
    let reply = if !has_reply {
        String::new()
    } else {
        let reply_ret = if shape.is_async {
            "Future<(String?, Uint8List)>"
        } else {
            "(String?, Uint8List)"
        };
        format!(
            "\n  /// Perform the (service, op) call for an operation with more than one
  /// reply arm and return the reply variant (null when absent) with the
  /// payload bytes.
{}",
            dart_signature(2, &format!("{reply_ret} callReply"), &seam_params, ";")
        )
    };
    format!(
        "\
/// The carrier seam a generated client delegates to. The generated client
/// owns (de)serialization — it encodes the typed request to CBOR and decodes
/// the typed response — so the carrier only moves bytes for the named
/// (service, op).
abstract interface class {name} {{
  /// Perform the (service, op) call with the already-encoded request bytes and
  /// return the response bytes.
{call}{reply}}}
",
        call = dart_signature(2, &format!("{ret} call"), &seam_params, ";")
    )
}

/// Server scaffolding: the codec seam the routers use to decode inbound frames.
const SERVER_PRELUDE_DART: &str = "\
/// The (de)serialization seam the generated routers use. The host wires this to
/// `csilgen_transport`'s CBOR codec or anything else its protocol expects; the
/// router itself is codec-agnostic.
abstract interface class CsilCodec {
  List<int> encode(Object? value);
  Object? decode(List<int> data);
}
";

/// The self-contained exact-decimal helper, emitted only when the spec uses
/// `decimal` under the default (csil) mapping. CBOR tag 4 `[exponent, mantissa]`;
/// the value is kept as exact `BigInt`s so no precision is lost. Interop with
/// `package:decimal` is via the canonical string form, so this takes no dep on it.
const CSIL_DECIMAL_DART: &str = r#"// The exact, base-10 `decimal` core type (CBOR tag 4: [exponent, mantissa]).
//
// Code generated by csilgen; DO NOT EDIT.

/// An exact base-10 decimal. The value is `mantissa * 10^exponent`, kept as
/// exact integers so no float rounding can occur. Interop with package:decimal
/// is via [toString]/[parse] (the canonical decimal-text form both agree on).
final class CsilDecimal implements Comparable<CsilDecimal> {
  final int exponent;
  final BigInt mantissa;
  const CsilDecimal(this.exponent, this.mantissa);

  /// Parse canonical decimal text (what [toString] produces) into an exact
  /// value.
  static CsilDecimal parse(String s) {
    var text = s.trim();
    var negative = false;
    if (text.startsWith('-')) {
      negative = true;
      text = text.substring(1);
    } else if (text.startsWith('+')) {
      text = text.substring(1);
    }
    var intPart = text;
    var fracPart = '';
    final dot = text.indexOf('.');
    if (dot >= 0) {
      intPart = text.substring(0, dot);
      fracPart = text.substring(dot + 1);
    }
    var digits = intPart + fracPart;
    if (digits.isEmpty) digits = '0';
    var m = BigInt.parse(digits);
    if (negative) m = -m;
    return CsilDecimal(-fracPart.length, m);
  }

  @override
  String toString() {
    if (exponent == 0) return mantissa.toString();
    if (exponent > 0) {
      final scale = BigInt.from(10).pow(exponent);
      return (mantissa * scale).toString();
    }
    final negative = mantissa.isNegative;
    final digits = mantissa.abs().toString();
    final scale = -exponent;
    final sign = negative ? '-' : '';
    if (digits.length <= scale) {
      return '${sign}0.${'0' * (scale - digits.length)}$digits';
    }
    final cut = digits.length - scale;
    return '$sign${digits.substring(0, cut)}.${digits.substring(cut)}';
  }

  @override
  int compareTo(CsilDecimal other) {
    var dm = mantissa;
    var om = other.mantissa;
    if (exponent > other.exponent) {
      dm = dm * BigInt.from(10).pow(exponent - other.exponent);
    } else if (other.exponent > exponent) {
      om = om * BigInt.from(10).pow(other.exponent - exponent);
    }
    return dm.compareTo(om);
  }

  bool operator <(CsilDecimal other) => compareTo(other) < 0;
  bool operator <=(CsilDecimal other) => compareTo(other) <= 0;
  bool operator >(CsilDecimal other) => compareTo(other) > 0;
  bool operator >=(CsilDecimal other) => compareTo(other) >= 0;

  @override
  bool operator ==(Object other) =>
      other is CsilDecimal && compareTo(other) == 0;

  @override
  int get hashCode => toString().hashCode;
}
"#;

/// The self-contained canonical CSIL CBOR codec the generated records' toCbor/
/// fromCbor build on, so the output stays standalone (no third-party CBOR dep).
/// The self-contained CBOR codec. When `emit_decimal` it also (de)serializes the
/// generated `CsilDecimal` as CBOR tag 4 `[exponent, mantissa]` (with a CBOR bignum
/// for a mantissa that overflows a 64-bit machine integer), matching the reference
/// codecs byte-for-byte; otherwise the codec stays dependency-free.
fn csil_cbor_dart(emit_decimal: bool) -> String {
    let mut code = CSIL_CBOR_DART.to_string();
    if !emit_decimal {
        return code;
    }
    code = code.replace(
        "import 'dart:convert';\nimport 'dart:typed_data';\n",
        "import 'dart:convert';\nimport 'dart:typed_data';\n\nimport 'csil_decimal.gen.dart';\n",
    );
    code = code.replace(
        "    } else {\n      throw ArgumentError('CsilCbor: cannot encode ${v.runtimeType}');\n    }",
        "    } else if (v is CsilDecimal) {\n\
\x20     b.addByte(0xc4);\n\
\x20     _head(b, 4, 2);\n\
\x20     _enc(b, v.exponent);\n\
\x20     _encBigInt(b, v.mantissa);\n\
\x20   } else {\n      throw ArgumentError('CsilCbor: cannot encode ${v.runtimeType}');\n    }",
    );
    code = code.replace(
        "        return _CsilDecoded(inner.value, inner.next);\n      default:",
        "        if (arg == 4 && inner.value is List) {\n\
\x20         final parts = inner.value as List;\n\
\x20         return _CsilDecoded(\n\
\x20           CsilDecimal(parts[0] as int, _bigIntFrom(parts[1])),\n\
\x20           inner.next,\n\
\x20         );\n\
\x20       }\n\
\x20       if (arg == 2 || arg == 3) {\n\
\x20         final mag = _bytesToBigInt(inner.value as Uint8List);\n\
\x20         return _CsilDecoded(arg == 3 ? (-mag) - BigInt.one : mag, inner.next);\n\
\x20       }\n\
\x20       return _CsilDecoded(inner.value, inner.next);\n      default:",
    );
    code = code.replace(
        "  }\n}\n\nclass _CsilRead {",
        &format!("  }}\n\n{CSIL_CBOR_DECIMAL_HELPERS}}}\n\nclass _CsilRead {{"),
    );
    code
}

/// The bignum/decimal helpers spliced into the codec class when `decimal` is used.
const CSIL_CBOR_DECIMAL_HELPERS: &str = r#"  static final BigInt _minI64 = BigInt.parse('-9223372036854775808');
  static final BigInt _maxI64 = BigInt.parse('9223372036854775807');

  // A mantissa that fits a 64-bit machine integer rides as a plain CBOR
  // integer (what the reference codecs emit); a larger magnitude uses a CBOR
  // bignum (tag 2 non-negative, tag 3 negative) per RFC 8949 section 3.4.3.
  static void _encBigInt(BytesBuilder b, BigInt m) {
    if (m >= _minI64 && m <= _maxI64) {
      _enc(b, m.toInt());
      return;
    }
    final negative = m.isNegative;
    final magnitude = negative ? (-m) - BigInt.one : m;
    b.addByte(negative ? 0xc3 : 0xc2);
    final bytes = _bigIntToBytes(magnitude);
    _head(b, 2, bytes.length);
    b.add(bytes);
  }

  static Uint8List _bigIntToBytes(BigInt v) {
    if (v == BigInt.zero) return Uint8List.fromList(<int>[0]);
    final out = <int>[];
    var n = v;
    final mask = BigInt.from(0xff);
    while (n > BigInt.zero) {
      out.add((n & mask).toInt());
      n = n >> 8;
    }
    return Uint8List.fromList(out.reversed.toList());
  }

  static BigInt _bigIntFrom(Object? v) {
    if (v is BigInt) return v;
    if (v is int) return BigInt.from(v);
    if (v is Uint8List) return _bytesToBigInt(v);
    throw ArgumentError('CsilCbor: bad decimal mantissa ${v.runtimeType}');
  }

  static BigInt _bytesToBigInt(Uint8List bytes) {
    var n = BigInt.zero;
    for (final byte in bytes) {
      n = (n << 8) | BigInt.from(byte);
    }
    return n;
  }
"#;

const CSIL_CBOR_DART: &str = r#"// The self-contained canonical CSIL CBOR codec.
//
// Code generated by csilgen; DO NOT EDIT.

import 'dart:convert';
import 'dart:typed_data';

class _CsilDate {
  final String text;
  const _CsilDate(this.text);

  @override
  bool operator ==(Object other) => other is _CsilDate && other.text == text;

  @override
  int get hashCode => text.hashCode;
}

// Tag 1 decodes to this wrapper, not to a bare DateTime, so that a `timestamp`
// field still refuses tag 1 and a `cddl_time` field still refuses tag 0. It
// keeps the raw content unchecked so that tag 1 inside an `any` value
// round-trips; only a declared `cddl_time` field applies the wire rule, in
// asCddlTime.
class _CsilEpoch {
  final Object? content;
  const _CsilEpoch(this.content);

  @override
  bool operator ==(Object other) =>
      other is _CsilEpoch && CsilCbor._valueEquals(other.content, content);

  @override
  int get hashCode => content is num ? content.hashCode : 0;
}

/// A minimal canonical-CBOR (RFC 8949 subset) encoder/decoder over the dynamic
/// value tree the generated records map to. Scalars, bytes (major type 2),
/// timestamps (DateTime -> tag 0), lists, and maps are supported; the generated
/// records call this behind their toCbor/fromCbor.
class CsilCbor {
  static Object dateValue(Object? text) {
    if (text is String &&
        text.length == 10 &&
        RegExp(r'^\d{4}-\d{2}-\d{2}$').hasMatch(text)) {
      final y = int.parse(text.substring(0, 4));
      final m = int.parse(text.substring(5, 7));
      final d = int.parse(text.substring(8));
      final leap = y % 4 == 0 && (y % 100 != 0 || y % 400 == 0);
      final days = [31, leap ? 29 : 28, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31];
      if (m >= 1 && m <= 12 && d >= 1 && d <= days[m - 1])
        return _CsilDate(text);
    }
    throw FormatException('expected YYYY-MM-DD');
  }

  static DateTime timestampValue(Object? text) {
    final t = text is String ? _parseTimestamp(text) : null;
    if (t == null) throw FormatException('expected RFC 3339 timestamp');
    return t;
  }

  // DateTime.parse accepts a space separator, a missing offset and second 60,
  // which the wire contract refuses, so the shape is checked by hand.
  static DateTime? _parseTimestamp(String s) {
    final c = s.codeUnits;
    bool digits(int from, int to) {
      if (to > c.length) return false;
      for (var i = from; i < to; i++) {
        if (c[i] < 48 || c[i] > 57) return false;
      }
      return true;
    }

    int value(int from, int to) {
      var n = 0;
      for (var i = from; i < to; i++) {
        n = n * 10 + c[i] - 48;
      }
      return n;
    }

    if (!digits(0, 4) ||
        c.length < 20 ||
        c[4] != 45 ||
        !digits(5, 7) ||
        c[7] != 45 ||
        !digits(8, 10) ||
        (c[10] != 84 && c[10] != 116) ||
        !digits(11, 13) ||
        c[13] != 58 ||
        !digits(14, 16) ||
        c[16] != 58 ||
        !digits(17, 19)) {
      return null;
    }
    final y = value(0, 4), mo = value(5, 7), d = value(8, 10);
    final h = value(11, 13), mi = value(14, 16), sec = value(17, 19);
    final leap = y % 4 == 0 && (y % 100 != 0 || y % 400 == 0);
    final days = [31, leap ? 29 : 28, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31];
    if (y < 1 ||
        mo < 1 ||
        mo > 12 ||
        d < 1 ||
        d > days[mo - 1] ||
        h > 23 ||
        mi > 59 ||
        sec > 59) {
      return null;
    }
    var i = 19;
    var nanos = 0;
    if (c[i] == 46) {
      final start = ++i;
      while (i < c.length && c[i] >= 48 && c[i] <= 57) {
        i++;
      }
      if (i - start < 1 || i - start > 9) return null;
      nanos = value(start, i);
      for (var k = i - start; k < 9; k++) {
        nanos *= 10;
      }
    }
    var offset = 0;
    if (i == c.length - 1 && (c[i] == 90 || c[i] == 122)) {
      offset = 0;
    } else if (i == c.length - 6 &&
        (c[i] == 43 || c[i] == 45) &&
        digits(i + 1, i + 3) &&
        c[i + 3] == 58 &&
        digits(i + 4, i + 6)) {
      final oh = value(i + 1, i + 3), om = value(i + 4, i + 6);
      if (oh > 23 || om > 59) return null;
      offset = (oh * 60 + om) * (c[i] == 43 ? 1 : -1);
    } else {
      return null;
    }
    // A fraction finer than DateTime holds must fail, never round.
    if (nanos % 1000 != 0) return null;
    final micros = nanos ~/ 1000;
    final t = DateTime.utc(
      y,
      mo,
      d,
      h,
      mi,
      sec,
      0,
      micros,
    ).subtract(Duration(minutes: offset));
    // Web DateTime keeps only milliseconds, so a lost microsecond shows here.
    if (t.year < 1 ||
        t.year > 9999 ||
        t.millisecond * 1000 + t.microsecond != micros) {
      return null;
    }
    return t;
  }

  static String timestampText(DateTime v) {
    final u = v.toUtc();
    if (u.year < 1 || u.year > 9999) {
      throw ArgumentError('timestamp year out of range');
    }
    String p(int n, int w) => n.toString().padLeft(w, '0');
    final micros = u.millisecond * 1000 + u.microsecond;
    final frac = micros == 0
        ? ''
        : micros % 1000 == 0
        ? '.${p(u.millisecond, 3)}'
        : '.${p(micros, 6)}';
    return '${p(u.year, 4)}-${p(u.month, 2)}-${p(u.day, 2)}T'
        '${p(u.hour, 2)}:${p(u.minute, 2)}:${p(u.second, 2)}${frac}Z';
  }

  static String asDate(Object? value) {
    if (value is _CsilDate) return value.text;
    throw FormatException('expected calendar date tag 1004');
  }

  static const _cddlTimeFirst = -62135596800;
  static const _cddlTimeLast = 253402300799;

  static Object cddlTimeValue(DateTime v) => _CsilEpoch(_cddlTimeNumber(v));

  static DateTime asCddlTime(Object? value) {
    if (value is _CsilEpoch) return _cddlTimeDecode(value.content);
    throw FormatException('expected CBOR tag 1 cddl_time');
  }

  // The float split is spelled out step by step because the wire contract fixes
  // each binary64 operation, so every target lands on the same instant.
  static DateTime _cddlTimeDecode(Object? content) {
    int seconds;
    var units = 0;
    if (content is int) {
      seconds = content;
    } else if (content is double) {
      if (!content.isFinite) throw FormatException('cddl_time is not finite');
      // Refused before the integer conversion so that the cast cannot saturate.
      if (content < (_cddlTimeFirst - 1).toDouble() ||
          content > (_cddlTimeLast + 1).toDouble()) {
        throw FormatException('cddl_time year outside 0001-9999');
      }
      final whole = content.floorToDouble();
      final scaled = (content - whole) * 1e6;
      final rounded = (scaled + 0.5).floorToDouble();
      seconds = whole.toInt();
      units = rounded.toInt();
      if (units == 1000000) {
        seconds += 1;
        units = 0;
      }
    } else {
      throw FormatException('cddl_time tag 1 requires a number');
    }
    if (seconds < _cddlTimeFirst || seconds > _cddlTimeLast) {
      throw FormatException('cddl_time year outside 0001-9999');
    }
    return DateTime.fromMicrosecondsSinceEpoch(
      seconds * 1000000 + units,
      isUtc: true,
    );
  }

  static num _cddlTimeNumber(DateTime v) {
    final micros = v.microsecondsSinceEpoch;
    // `~/` truncates toward zero; the contract splits at the floor.
    var seconds = micros ~/ 1000000;
    var units = micros - seconds * 1000000;
    if (units < 0) {
      seconds -= 1;
      units += 1000000;
    }
    if (seconds < _cddlTimeFirst || seconds > _cddlTimeLast) {
      throw ArgumentError('cddl_time year out of range');
    }
    if (units == 0) return seconds;
    return seconds.toDouble() + units.toDouble() / 1e6;
  }

  static double _halfToDouble(int h) {
    final exp = (h >> 10) & 0x1f;
    final mant = h & 0x3ff;
    final double magnitude;
    if (exp == 0) {
      magnitude = mant / 16777216.0;
    } else if (exp == 31) {
      magnitude = mant == 0 ? double.infinity : double.nan;
    } else {
      // Rebias the exponent into binary64 bits, which is exact for every half.
      final bits = ByteData(8)
        ..setUint32(0, ((exp - 15 + 1023) << 20) | (mant << 10), Endian.big);
      magnitude = bits.getFloat64(0, Endian.big);
    }
    return (h & 0x8000) != 0 ? -magnitude : magnitude;
  }

  static Uint8List encodeValue(Object? value) {
    final b = BytesBuilder();
    _enc(b, value);
    return b.toBytes();
  }

  static void _head(BytesBuilder b, int major, int n) {
    final mt = major << 5;
    if (n < 24) {
      b.addByte(mt | n);
    } else if (n < 0x100) {
      b.addByte(mt | 24);
      b.addByte(n);
    } else if (n < 0x10000) {
      b.addByte(mt | 25);
      b.addByte((n >> 8) & 0xff);
      b.addByte(n & 0xff);
    } else if (n < 0x100000000) {
      b.addByte(mt | 26);
      for (var i = 3; i >= 0; i--) {
        b.addByte((n >> (i * 8)) & 0xff);
      }
    } else {
      b.addByte(mt | 27);
      for (var i = 7; i >= 0; i--) {
        b.addByte((n >> (i * 8)) & 0xff);
      }
    }
  }

  static void _enc(BytesBuilder b, Object? v) {
    if (v == null) {
      b.addByte(0xf6);
    } else if (v is bool) {
      b.addByte(v ? 0xf5 : 0xf4);
    } else if (v is int) {
      if (v >= 0) {
        _head(b, 0, v);
      } else {
        _head(b, 1, -1 - v);
      }
    } else if (v is double) {
      b.addByte(0xfb);
      final bd = ByteData(8)..setFloat64(0, v, Endian.big);
      b.add(bd.buffer.asUint8List());
    } else if (v is String) {
      final u = utf8.encode(v);
      _head(b, 3, u.length);
      b.add(u);
    } else if (v is Uint8List) {
      _head(b, 2, v.length);
      b.add(v);
    } else if (v is _CsilDate) {
      _head(b, 6, 1004);
      _enc(b, v.text);
    } else if (v is _CsilEpoch) {
      b.addByte(0xc1);
      _enc(b, v.content);
    } else if (v is DateTime) {
      b.addByte(0xc0);
      final u = utf8.encode(timestampText(v));
      _head(b, 3, u.length);
      b.add(u);
    } else if (v is List) {
      _head(b, 4, v.length);
      for (final e in v) {
        _enc(b, e);
      }
    } else if (v is Map) {
      _head(b, 5, v.length);
      v.forEach((k, val) {
        _enc(b, k);
        _enc(b, val);
      });
    } else {
      throw ArgumentError('CsilCbor: cannot encode ${v.runtimeType}');
    }
  }

  // Marks each decoded map whose keys are out of canonical order, so the
  // reader of a dynamic map can refuse it without sorting.
  static final _nonCanonical = Expando<bool>('csil-non-canonical-map');

  /// A decoded dynamic map (`{ * K => V }`). Its keys must be in the canonical
  /// order of RFC 8949 section 4.2.1: bytewise order of the encoded keys.
  static Map canonicalMap(Object? value) {
    final map = value as Map;
    if (_nonCanonical[map] == true) {
      throw FormatException('csil cbor: map keys are not in canonical order');
    }
    return map;
  }

  /// [map] with its entries in the canonical order a dynamic map is written in:
  /// bytewise order of the encoded keys, so `"b"` comes before `"aa"`.
  static Map<Object?, Object?> sortedMap(Map map) {
    final keyed = [for (final e in map.entries) (encodeValue(e.key), e)];
    keyed.sort(
      (x, y) => _compareBytes(x.$1, 0, x.$1.length, y.$1, 0, y.$1.length),
    );
    return {for (final (_, e) in keyed) e.key: e.value};
  }

  /// A decoded array as a typed list, each element converted by [element].
  static List<T> listOf<T>(Object? value, T Function(Object?) element) => [
    for (final e in value as List) element(e),
  ];

  /// A decoded dynamic map as a typed map. The keys must be in canonical order.
  static Map<K, V> mapOf<K, V>(
    Object? value,
    K Function(Object?) key,
    V Function(Object?) item,
  ) => {for (final e in canonicalMap(value).entries) key(e.key): item(e.value)};

  /// A decoded union: the pair `[variant_index, value]`.
  static List unionPair(Object? value) {
    if (value is List && value.length == 2 && value[0] is int) return value;
    throw FormatException('csil cbor: a union must be [variant_index, value]');
  }

  // A key in a longer head than its value needs would sort apart from the same
  // key in its shortest head, so the canonical order check needs shortest keys.
  static bool _shortestHead(Uint8List b, int pos) {
    if (b[pos] >> 5 == 7) return true;
    final low = b[pos] & 0x1f;
    if (low < 24) return true;
    final a = _readArg(b, pos, low).value;
    return switch (low) {
      24 => a >= 24,
      25 => a >= 0x100,
      26 => a >= 0x10000,
      _ => a >= 0x100000000,
    };
  }

  static int _compareBytes(
    Uint8List a,
    int i,
    int aEnd,
    Uint8List b,
    int j,
    int bEnd,
  ) {
    for (; i < aEnd && j < bEnd; i++, j++) {
      if (a[i] != b[j]) return a[i] - b[j];
    }
    return (aEnd - i) - (bEnd - j);
  }

  static Object? decode(List<int> bytes) {
    final b = Uint8List.fromList(bytes);
    final r = _dec(b, 0, 0);
    if (r.next != b.length) {
      throw ArgumentError('CsilCbor: trailing bytes');
    }
    return r.value;
  }

  static T expectLiteral<T>(Object? actual, Object? expected, T value) {
    if (!_valueEquals(actual, expected)) {
      throw ArgumentError('CsilCbor: literal mismatch');
    }
    return value;
  }

  /// Validate that a decoded closed-set (all-literal choice) value is one of
  /// its declared members, returning it cast to `T`. The wire carries the bare
  /// literal for this shape (it is its own discriminant), so decode has no
  /// index to dispatch on the way a tagged-sum union does — membership is the
  /// only check available.
  static T expectOneOf<T>(Object? actual, List<T> allowed) {
    for (final a in allowed) {
      if (_valueEquals(actual, a)) return a;
    }
    throw ArgumentError('CsilCbor: value not a member of the closed set');
  }

  static bool _valueEquals(Object? a, Object? b) {
    if (a is Uint8List && b is Uint8List) {
      if (a.length != b.length) return false;
      for (var i = 0; i < a.length; i++) {
        if (a[i] != b[i]) return false;
      }
      return true;
    }
    if (a is List && b is List) {
      if (a.length != b.length) return false;
      for (var i = 0; i < a.length; i++) {
        if (!_valueEquals(a[i], b[i])) return false;
      }
      return true;
    }
    return a == b;
  }

  static _CsilRead _readArg(Uint8List b, int pos, int low) {
    if (low < 24) return _CsilRead(low, pos + 1);
    final width = low == 24
        ? 1
        : low == 25
        ? 2
        : low == 26
        ? 4
        : low == 27
        ? 8
        : 0;
    if (width == 0 || pos >= b.length || b.length - pos - 1 < width) {
      throw ArgumentError('CsilCbor: truncated argument');
    }
    if (low == 24) return _CsilRead(b[pos + 1], pos + 2);
    if (low == 25) return _CsilRead((b[pos + 1] << 8) | b[pos + 2], pos + 3);
    if (low == 26) {
      var v = 0;
      for (var i = 1; i <= 4; i++) {
        v = (v << 8) | b[pos + i];
      }
      return _CsilRead(v, pos + 5);
    }
    if (low == 27) {
      // A Dart int holds 64 signed bits, so an argument of 2^63 or more would
      // wrap to a wrong value; refusing it is the only exact answer.
      if (b[pos + 1] >= 0x80) {
        throw FormatException('CsilCbor: argument exceeds 2^63 - 1');
      }
      var v = 0;
      for (var i = 1; i <= 8; i++) {
        v = (v << 8) | b[pos + i];
      }
      return _CsilRead(v, pos + 9);
    }
    throw ArgumentError('CsilCbor: bad head');
  }

  static _CsilDecoded _dec(Uint8List b, int pos, int depth) {
    if (depth > 64) throw ArgumentError('CsilCbor: nesting limit exceeded');
    if (pos >= b.length)
      throw ArgumentError('CsilCbor: unexpected end of input');
    final ib = b[pos];
    final major = ib >> 5;
    final low = ib & 0x1f;
    if (major == 7) {
      if (low == 20) return _CsilDecoded(false, pos + 1);
      if (low == 21) return _CsilDecoded(true, pos + 1);
      if (low == 22 || low == 23) return _CsilDecoded(null, pos + 1);
      if (low == 25) {
        if (b.length - pos < 3)
          throw ArgumentError('CsilCbor: truncated float');
        return _CsilDecoded(
          _halfToDouble((b[pos + 1] << 8) | b[pos + 2]),
          pos + 3,
        );
      }
      if (low == 26) {
        if (b.length - pos < 5)
          throw ArgumentError('CsilCbor: truncated float');
        final bd = ByteData.sublistView(b, pos + 1, pos + 5);
        return _CsilDecoded(bd.getFloat32(0, Endian.big), pos + 5);
      }
      if (low == 27) {
        if (b.length - pos < 9)
          throw ArgumentError('CsilCbor: truncated float');
        final bd = ByteData.sublistView(b, pos + 1, pos + 9);
        return _CsilDecoded(bd.getFloat64(0, Endian.big), pos + 9);
      }
      throw ArgumentError('CsilCbor: unsupported simple value');
    }
    final a = _readArg(b, pos, low);
    final arg = a.value;
    final p = a.next;
    switch (major) {
      case 0:
        return _CsilDecoded(arg, p);
      case 1:
        return _CsilDecoded(-1 - arg, p);
      case 2:
        if (arg > b.length - p)
          throw ArgumentError('CsilCbor: truncated byte string');
        return _CsilDecoded(Uint8List.sublistView(b, p, p + arg), p + arg);
      case 3:
        if (arg > b.length - p)
          throw ArgumentError('CsilCbor: truncated text string');
        return _CsilDecoded(utf8.decode(b.sublist(p, p + arg)), p + arg);
      case 4:
        if (arg > b.length - p)
          throw ArgumentError('CsilCbor: array length exceeds remaining input');
        final list = <Object?>[];
        var off4 = p;
        for (var i = 0; i < arg; i++) {
          final d = _dec(b, off4, depth + 1);
          list.add(d.value);
          off4 = d.next;
        }
        return _CsilDecoded(list, off4);
      case 5:
        if (arg > b.length - p)
          throw ArgumentError('CsilCbor: map length exceeds remaining input');
        final map = <Object?, Object?>{};
        var off5 = p;
        var prevKey = -1;
        var prevKeyEnd = -1;
        var canonical = true;
        for (var i = 0; i < arg; i++) {
          final k = _dec(b, off5, depth + 1);
          if (!_shortestHead(b, off5)) {
            throw FormatException('csil cbor: map key is not in shortest form');
          }
          // Comparing each key's encoded bytes with the previous key's keeps
          // the check O(n); a record accepts any field order, so the order is
          // only recorded here and enforced where a dynamic map is read.
          final order = prevKey < 0
              ? -1
              : _compareBytes(b, prevKey, prevKeyEnd, b, off5, k.next);
          if (order == 0 || map.containsKey(k.value)) {
            throw FormatException('csil cbor: duplicate key "${k.value}"');
          }
          if (order > 0) canonical = false;
          final v = _dec(b, k.next, depth + 1);
          map[k.value] = v.value;
          prevKey = off5;
          prevKeyEnd = k.next;
          off5 = v.next;
        }
        if (!canonical) _nonCanonical[map] = true;
        return _CsilDecoded(map, off5);
      case 6:
        if (arg == 1004 && (p >= b.length || b[p] >> 5 != 3)) {
          throw FormatException('calendar date tag 1004 requires text');
        }
        if (arg == 0 && (p >= b.length || b[p] >> 5 != 3)) {
          throw FormatException('timestamp tag 0 requires text');
        }
        final inner = _dec(b, p, depth + 1);
        if (arg == 1004)
          return _CsilDecoded(dateValue(inner.value), inner.next);
        if (inner.value is _CsilDate)
          throw FormatException('unexpected nested date tag');
        if (arg == 0)
          return _CsilDecoded(timestampValue(inner.value), inner.next);
        if (arg == 1) return _CsilDecoded(_CsilEpoch(inner.value), inner.next);
        return _CsilDecoded(inner.value, inner.next);
      default:
        throw ArgumentError('CsilCbor: unsupported major $major');
    }
  }
}

class _CsilRead {
  final int value;
  final int next;
  const _CsilRead(this.value, this.next);
}

class _CsilDecoded {
  final Object? value;
  final int next;
  const _CsilDecoded(this.value, this.next);
}
"#;

#[cfg(test)]
mod codec_security_tests {
    use super::*;

    #[test]
    fn decoder_rejects_bad_heads_depth_and_collection_counts() {
        assert!(CSIL_CBOR_DART.contains("depth > 64"));
        assert!(CSIL_CBOR_DART.contains("truncated argument"));
        assert!(CSIL_CBOR_DART.contains("array length exceeds remaining input"));
        assert!(CSIL_CBOR_DART.contains("utf8.decode"));
    }
}
