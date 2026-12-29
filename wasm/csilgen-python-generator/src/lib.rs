//! Python code generator for csilgen (WASM module).
//!
//! Discovered dynamically as `--target python` from `csilgen_python_generator.wasm`.

use convert_case::{Case, Casing};
use csilgen_common::{
    CsilControlOperator, CsilDependsCompareOp, CsilDependsCondition, CsilFieldMetadata,
    CsilFieldVisibility, CsilGroupEntry, CsilGroupExpression, CsilGroupKey, CsilLiteralValue,
    CsilOccurrence, CsilRuleType, CsilServiceDefinition, CsilServiceDirection,
    CsilServiceOperation, CsilSizeConstraint, CsilSpecSerialized, CsilTypeExpression,
    CsilValidationConstraint, CsilgenError, GeneratedFile, GeneratedFiles, GenerationStats,
    GeneratorCapability, GeneratorConfig, GeneratorMetadata, GeneratorWarning, Result,
    WasmGeneratorInput, WasmGeneratorOutput, all_literal, choice_arm_literal, wasm_interface::*,
};
use std::collections::{BTreeSet, HashMap, HashSet};

// ---------------------------------------------------------------------------
// WASM exports
// ---------------------------------------------------------------------------

#[unsafe(no_mangle)]
pub extern "C" fn get_metadata() -> *const u8 {
    let metadata = GeneratorMetadata {
        name: "python-generator".to_string(),
        version: "1.0.0".to_string(),
        description: "Python code generator".to_string(),
        target: "python".to_string(),
        capabilities: vec![
            GeneratorCapability::BasicTypes,
            GeneratorCapability::ComplexStructures,
            GeneratorCapability::Services,
            GeneratorCapability::FieldMetadata,
        ],
        author: Some("CSIL Team".to_string()),
        homepage: None,
    };
    write_json_to_wasm(&metadata) as *const u8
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
        Ok(output) => write_json_to_wasm(&output),
        Err(_) => std::ptr::null_mut(),
    }
}

fn write_json_to_wasm<T: serde::Serialize>(value: &T) -> *mut u8 {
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
    run_generation(&input)
}

/// Generate the files for one wasm request, with one warning per renamed rule.
pub fn run_generation(input: &WasmGeneratorInput) -> std::result::Result<WasmGeneratorOutput, i32> {
    let files = generate_python_code_from_serialized(&input.csil_spec, &input.config)
        .map_err(|_| error_codes::GENERATION_ERROR)?;
    let prepared =
        prepare_spec(&input.csil_spec, &input.config).map_err(|_| error_codes::GENERATION_ERROR)?;

    let stats = GenerationStats {
        files_generated: files.len(),
        total_size_bytes: files.iter().map(|f| f.content.len()).sum(),
        services_count: input.csil_spec.service_count,
        fields_with_metadata_count: input.csil_spec.fields_with_metadata_count,
        generation_time_ms: 0,
        peak_memory_bytes: None,
    };
    let warnings: Vec<GeneratorWarning> =
        csilgen_common::rename_warnings(&prepared, &input.config.target);
    Ok(WasmGeneratorOutput {
        files,
        warnings,
        stats,
    })
}

// ---------------------------------------------------------------------------
// Generation
// ---------------------------------------------------------------------------

fn csil_literal_to_python_str(value: &CsilLiteralValue) -> String {
    match value {
        CsilLiteralValue::Text(text) => {
            serde_json::to_string(text).expect("serialize text literal")
        }
        CsilLiteralValue::Integer(num) => num.to_string(),
        // Python's bool keywords are capitalized (`True`/`False`); Rust's `bool`
        // `Display` is lowercase and would emit an undefined bare name.
        CsilLiteralValue::Bool(b) => if *b { "True" } else { "False" }.to_string(),
        CsilLiteralValue::Float(f) => f.to_string(),
        CsilLiteralValue::Null => "None".to_string(),
        CsilLiteralValue::Bytes(bytes) => {
            format!("b\"{}\"", String::from_utf8_lossy(bytes))
        }
        CsilLiteralValue::Array(elements) => {
            let formatted: Vec<String> = elements.iter().map(csil_literal_to_python_str).collect();
            format!("[{}]", formatted.join(", "))
        }
    }
}

/// Whether an operation input is the empty `null`/`nil` type. A push-only op
/// (`op: <- Event`) carries no request payload, so its client/handler method
/// must take no `req`/`msg` parameter and its router must not decode a body.
fn is_null_input(type_expr: &CsilTypeExpression) -> bool {
    matches!(type_expr, CsilTypeExpression::Builtin(name) if name == "null" || name == "nil")
}

/// Resolve the base builtin type name of a (possibly `.`-constrained) field type
/// so a comparison bound can be constructed as the matching Python value.
fn base_builtin_name(type_expr: &CsilTypeExpression) -> Option<&str> {
    match type_expr {
        CsilTypeExpression::Builtin(name) => Some(name.as_str()),
        CsilTypeExpression::Constrained { base_type, .. } => base_builtin_name(base_type),
        _ => None,
    }
}

/// The Python expression a comparison/min-max bound must compare against. A
/// `decimal` field's in-memory value is a `Decimal` and a `timestamp` field's is
/// a tz-aware `datetime`, so a raw `str` bound (an exact decimal text or RFC3339
/// text on the wire) would raise `TypeError` at comparison time. The bound is
/// therefore built as `Decimal(...)` or `datetime.fromisoformat(...)` (with a
/// trailing `Z` normalized to `+00:00` so it parses as tz-aware UTC). Numeric and
/// other field types keep their native literal.
fn python_bound_expr(value: &CsilLiteralValue, value_type: &CsilTypeExpression) -> String {
    let literal = csil_literal_to_python_str(value);
    match base_builtin_name(value_type) {
        // An integer bound on a `decimal` field (the core guarantees only an
        // Integer literal or a well-formed decimal Text here) is rendered through
        // its decimal string so it constructs the same exact value a text bound
        // does — `Decimal("0")`, never the lossy/float-prone `Decimal(0)`.
        Some("decimal") => match value {
            CsilLiteralValue::Integer(n) => format!("Decimal(\"{n}\")"),
            _ => format!("Decimal({literal})"),
        },
        Some("date") => format!("csil_date.fromisoformat({literal})"),
        Some("timestamp" | "cddl_time") => {
            format!("datetime.fromisoformat({literal}.replace(\"Z\", \"+00:00\"))")
        }
        _ => literal,
    }
}

/// Walk a type expression marking which stdlib/typing imports the spec needs:
/// `datetime` for `timestamp`, `decimal` for `decimal`, `re` for any `.regex`
/// operator, and `typing.Tuple` for any fixed-shape `Tuple`. Nested forms
/// (arrays/maps/groups/tuples/choices/`.and`/`.within`) are followed so a
/// `decimal` buried inside `[* decimal]` or a `[text, decimal]` tuple still
/// surfaces the import.
fn scan_special_types(
    type_expr: &CsilTypeExpression,
    needs_datetime: &mut bool,
    needs_decimal: &mut bool,
    needs_re: &mut bool,
    needs_tuple: &mut bool,
) {
    match type_expr {
        CsilTypeExpression::Builtin(name) => match name.as_str() {
            "timestamp" | "cddl_time" => *needs_datetime = true,
            "decimal" => *needs_decimal = true,
            _ => {}
        },
        CsilTypeExpression::Array { element_type, .. } => {
            scan_special_types(
                element_type,
                needs_datetime,
                needs_decimal,
                needs_re,
                needs_tuple,
            );
        }
        CsilTypeExpression::Map { key, value, .. } => {
            scan_special_types(key, needs_datetime, needs_decimal, needs_re, needs_tuple);
            scan_special_types(value, needs_datetime, needs_decimal, needs_re, needs_tuple);
        }
        CsilTypeExpression::Group(group) => {
            for entry in &group.entries {
                scan_special_types(
                    &entry.value_type,
                    needs_datetime,
                    needs_decimal,
                    needs_re,
                    needs_tuple,
                );
            }
        }
        // A `Tuple` renders as `typing.Tuple[...]`, so it both pulls the import
        // and may carry nested special types in its positional entries.
        CsilTypeExpression::Tuple(group) => {
            *needs_tuple = true;
            for entry in &group.entries {
                scan_special_types(
                    &entry.value_type,
                    needs_datetime,
                    needs_decimal,
                    needs_re,
                    needs_tuple,
                );
            }
        }
        CsilTypeExpression::Choice(choices) => {
            for c in choices {
                scan_special_types(c, needs_datetime, needs_decimal, needs_re, needs_tuple);
            }
        }
        CsilTypeExpression::Constrained {
            base_type,
            constraints,
        } => {
            scan_special_types(
                base_type,
                needs_datetime,
                needs_decimal,
                needs_re,
                needs_tuple,
            );
            for op in constraints {
                match op {
                    CsilControlOperator::Regex(_) => *needs_re = true,
                    CsilControlOperator::And(t) | CsilControlOperator::Within(t) => {
                        scan_special_types(t, needs_datetime, needs_decimal, needs_re, needs_tuple);
                    }
                    _ => {}
                }
            }
        }
        _ => {}
    }
}

/// The control operators attached to a `.`-constrained field, or an empty slice
/// for any other type. Lets the field/validation emitters honor the `.`-system
/// (Size/Regex/comparisons/Default/…) the same way `@`-annotations are honored.
fn control_operators(type_expr: &CsilTypeExpression) -> &[CsilControlOperator] {
    match type_expr {
        CsilTypeExpression::Constrained { constraints, .. } => constraints,
        _ => &[],
    }
}

/// Whether a dataclass field declaration carries a default value: an optional
/// field defaults to `None` and any field with a `.default` operator pins that
/// value. Python forbids a non-default field after a defaulted one, so the
/// emitter uses this to float defaulted fields to the end (see
/// `generate_group_def`).
fn dataclass_field_has_default(entry: &CsilGroupEntry) -> bool {
    let is_optional = matches!(entry.occurrence, Some(CsilOccurrence::Optional));
    let has_explicit_default = control_operators(&entry.value_type)
        .iter()
        .any(|op| matches!(op, CsilControlOperator::Default(_)));
    is_optional || has_explicit_default || single_literal_default(entry).is_some()
}

/// The Python attribute name for a group entry, or `None` when no stable name
/// can be derived. A keyed entry uses its key. A keyless group-spread entry
/// (`r = { g, b: bool }`) has no key, so the referenced/builtin type's own name
/// is used: this keeps the emitted field constructible and round-trippable.
/// The previous hardcoded `field` fallback produced a *required* `field: G`
/// attribute that `to_dict`/`from_dict` then skipped, so the class could not be
/// rebuilt from its own `from_dict` output (`TypeError: missing argument`). By
/// funnelling every emitter through this single helper, the field declaration,
/// `__init__`, `to_dict`, `from_dict`, and the validators all agree on the same
/// name — or all skip the entry together when no name exists (e.g. a typed key).
fn entry_field_name(entry: &CsilGroupEntry) -> Option<String> {
    match &entry.key {
        Some(CsilGroupKey::Bare(name)) => Some(name.to_case(Case::Snake)),
        Some(CsilGroupKey::Literal(CsilLiteralValue::Text(name))) => {
            Some(name.to_case(Case::Snake))
        }
        Some(_) => None,
        None => match &entry.value_type {
            CsilTypeExpression::Reference(name) | CsilTypeExpression::Builtin(name) => {
                Some(name.to_case(Case::Snake))
            }
            _ => None,
        },
    }
}

/// Human-readable notes for the encoding-only / structural operators that have
/// no runtime check in Python (`.json`/`.cbor`/`.cborseq`/`.bits`/`.and`/
/// `.within`). They document the wire intent without altering the type or
/// emitting a guard, so they never cause a regression or a spurious error.
fn encoding_only_notes(type_expr: &CsilTypeExpression) -> Vec<String> {
    control_operators(type_expr)
        .iter()
        .filter_map(|op| match op {
            CsilControlOperator::Json => Some("json-encoded".to_string()),
            CsilControlOperator::Cbor => Some("cbor-encoded".to_string()),
            CsilControlOperator::Cborseq => Some("cbor-sequence-encoded".to_string()),
            CsilControlOperator::Bits(name) => Some(format!("bit field from {name}")),
            CsilControlOperator::And(_) => {
                Some("intersection (.and) — enforced by the wire type".to_string())
            }
            CsilControlOperator::Within(_) => {
                Some("subset (.within) — enforced by the wire type".to_string())
            }
            _ => None,
        })
        .collect()
}

/// A safely-escaped double-quoted Python string literal for arbitrary text. A
/// bare `r"..."` raw literal breaks when the text contains a `"` or ends in a
/// backslash (e.g. a regex pattern), so escaping the metacharacters into a normal
/// literal is the only form that round-trips every pattern/message. Backslashes
/// are doubled so a regex escape like `\d` survives as a literal backslash-d.
fn python_string_literal(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// Render one validation guard: when `condition` holds the value is invalid, so
/// raise `ValueError(message)`. The message becomes a fully-escaped Python string
/// literal so an embedded quote or trailing backslash can't break the generated
/// source.
fn emit_validation_guard(condition: &str, message: &str) -> String {
    let literal = python_string_literal(message);
    format!("        if {condition}:\n            raise ValueError({literal})\n")
}

/// Generate Python dataclasses from serialized CDDL specification
pub fn generate_python_code_from_serialized(
    spec: &CsilSpecSerialized,
    config: &GeneratorConfig,
) -> Result<GeneratedFiles> {
    let spec = prepare_spec(spec, config)?;
    let mut generator = PythonGenerator::new(config);
    generator.generate(&csilgen_common::hoist_inline_named_numbers(&spec))
}

/// The spec the generator works on. The hoists run first, so the names they
/// synthesize get the same reserved, derived and collision checks as declared rules;
/// the collision pass keeps the earlier rule, and synthesized rules come last, so a
/// clash renames the synthesized rule. Reserved and derived names are renamed before
/// equal class names (`user_id` and `UserId`), because the second class would
/// silently replace the first.
fn prepare_spec(spec: &CsilSpecSerialized, config: &GeneratorConfig) -> Result<CsilSpecSerialized> {
    let surfaces = Surfaces::from_config(config)?;
    let hoisted = csilgen_common::hoist_inline_composites(
        &csilgen_common::hoist_op_union_boundaries(spec),
        csilgen_common::HoistOptions::default(),
    );
    let distinct =
        csilgen_common::rename_ident_collisions(&hoisted, |name| name.to_case(Case::Pascal));
    // A service renamed above changes the classes derived from it, so the derived
    // names are computed on the renamed spec; a second collision pass then covers a
    // `<Name>Type` that the reserved pass made equal to another class.
    let reserved = rename_reserved_python_names(&distinct, surfaces);
    Ok(csilgen_common::rename_ident_collisions(&reserved, |name| {
        name.to_case(Case::Pascal)
    }))
}

/// Which modules a run emits. The emitter and the derived-name reservation both read
/// it, so a class is reserved exactly when some module declares it.
#[derive(Clone, Copy)]
struct Surfaces {
    client: bool,
    server: bool,
    client_style: ClientStyle,
}

impl Surfaces {
    fn from_config(config: &GeneratorConfig) -> Result<Self> {
        let client_style = parse_client_style(config)?;
        let (client, server) = match config.target.as_str() {
            "python" | "python-server" => (false, true),
            "python-client" => (true, false),
            "python-typesonly" => (false, false),
            other => {
                return Err(CsilgenError::GenerationError(format!(
                    "Unknown python sub-target '{other}'. Supported: python, python-server, python-client, python-typesonly"
                )));
            }
        };
        // A package's `genquickstart.md` exercises the calling side (RPC + Datagrams,
        // over the typed client) AND the handling side (Events, over the generated
        // channel router), so a publishable package carries BOTH surfaces for its own
        // quickstart to compile, whichever sub-target was requested. A flat build
        // emits only the requested surface.
        let typesonly = !client && !server;
        let pkg = package_mode(config) && !typesonly;
        Ok(Surfaces {
            client: client || pkg,
            server: server || pkg,
            client_style,
        })
    }

    /// The client shapes emitted, each to its own module.
    fn client_shapes(self) -> Vec<(&'static str, ClientShape)> {
        if !self.client {
            return Vec::new();
        }
        let sync = ClientShape {
            is_async: false,
            marker: "",
        };
        match self.client_style {
            ClientStyle::Sync => vec![("client.py", sync)],
            ClientStyle::Async => vec![(
                "client.py",
                ClientShape {
                    is_async: true,
                    marker: "",
                },
            )],
            ClientStyle::Both => vec![
                ("client.py", sync),
                (
                    "client_async.py",
                    ClientShape {
                        is_async: true,
                        marker: "Async",
                    },
                ),
            ],
        }
    }
}

/// Whether `emit_packages` opts Python in. Parsing is deliberately tolerant: a
/// missing key, a non-array value, or an array without `"python"` all mean "not in
/// package mode", so an unrelated `emit_packages` payload never destabilizes Python
/// output.
fn package_mode(config: &GeneratorConfig) -> bool {
    config
        .options
        .get("emit_packages")
        .and_then(|v| v.as_array())
        .map(|arr| arr.iter().any(|e| e.as_str() == Some("python")))
        .unwrap_or(false)
}

/// The class-name base of each service (`FooService` gives `Foo`), in spec order. A
/// base that an earlier service already took keeps the full class name, so
/// services `Foo` and `FooService`, whose identifiers do not clash, do not both
/// declare `FooClient`.
fn service_bases(spec: &CsilSpecSerialized) -> HashMap<String, String> {
    let mut taken = HashSet::new();
    let mut bases = HashMap::new();
    for rule in &spec.rules {
        if !matches!(rule.rule_type, CsilRuleType::ServiceDef(_)) {
            continue;
        }
        let class = rule.name.to_case(Case::Pascal);
        let stripped = class
            .strip_suffix("Service")
            .filter(|s| !s.is_empty())
            .unwrap_or(&class)
            .to_string();
        let mut base = stripped;
        if taken.contains(&base) {
            base = class.clone();
        }
        while taken.contains(&base) {
            base.push_str("Service");
        }
        taken.insert(base.clone());
        bases.insert(rule.name.clone(), base);
    }
    bases
}

fn service_base(spec: &CsilSpecSerialized, service: &str) -> String {
    service_bases(spec)
        .remove(service)
        .unwrap_or_else(|| service.to_case(Case::Pascal))
}

/// Class names the generated modules declare themselves, import unqualified, or
/// refer to as built-ins. Each module star-imports `types.py`, so a record of one
/// of these names hides the real one there (a `Decimal` record makes the codec
/// build records for every decimal field), or a later definition hides the record
/// (`Transport`, `CborTag`). Python raises nothing at load in either case, and
/// `None`/`True`/`False` are not legal class names at all. `ServiceError` is not
/// here: it is the conventional error record, its codec never refers to the
/// framework exception, and the package root re-exports the record.
const RESERVED_TYPE_NAMES: &[&str] = &[
    "Any",
    "Literal",
    "AsyncTransport",
    "BaseModel",
    "CborTag",
    "CsilDecodeError",
    "Decimal",
    "Dict",
    "Exception",
    "False",
    "Field",
    "List",
    "None",
    "Optional",
    "OverflowError",
    "Protocol",
    "Transport",
    "True",
    "Tuple",
    "Union",
    "ValueError",
];

/// Rename each rule whose class name is reserved, or equals a class the generator
/// declares in a module this run emits (`<Base>Client`, `<Base>AsyncClient`,
/// `<Service>Handlers`, `<Arm>Refusal`). The service and arm classes are defined
/// after the star import of `types.py` and hide the record. A class that no module
/// declares clashes with nothing, so it reserves nothing.
fn rename_reserved_python_names(
    spec: &CsilSpecSerialized,
    surfaces: Surfaces,
) -> CsilSpecSerialized {
    let derived = derived_class_names(spec, surfaces);
    csilgen_common::rename_reserved(spec, |name| {
        let class = name.to_case(Case::Pascal);
        RESERVED_TYPE_NAMES.contains(&class.as_str()) || derived.contains(&class)
    })
}

/// Every class the services, clients and codec of this run declare, from the same
/// predicates the emitters use.
fn derived_class_names(spec: &CsilSpecSerialized, surfaces: Surfaces) -> HashSet<String> {
    let mut derived = HashSet::new();
    let bases = service_bases(spec);
    for rule in &spec.rules {
        if let CsilRuleType::GroupChoice(choices) = &rule.rule_type {
            for i in 1..=choices.len() {
                derived.insert(format!("{}Choice{i}", rule.name).to_case(Case::Pascal));
            }
        }
        if matches!(rule.rule_type, CsilRuleType::ServiceDef(_)) {
            for (_, shape) in surfaces.client_shapes() {
                derived.insert(shape.client_class_name(&bases[&rule.name]));
            }
            if surfaces.server {
                derived.insert(handler_class_name(&rule.name));
            }
        }
    }
    for (_, _, arms) in spec.rpc_operations() {
        for arm in &arms[1..] {
            if let Some(name) = arm.rpc_variant_name() {
                derived.insert(refusal_class_name(name));
            }
        }
    }
    derived
}

fn handler_class_name(service: &str) -> String {
    format!("{}Handlers", service.to_case(Case::Pascal))
}

fn refusal_class_name(arm: &str) -> String {
    format!("{}Refusal", arm.to_case(Case::Pascal))
}

/// Reduce an operation output to its success type by dropping a top-level
/// `ServiceError` member of a `Res / ServiceError` union — the error half is
/// raised by the transport, not part of the returned value.
fn python_success_type(type_expr: &CsilTypeExpression) -> CsilTypeExpression {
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

/// The async/sync surface a client module is emitted as. `client_style` selects it
/// from the CSIL options block; `Both` (the default) ships the blocking client plus
/// a distinct async twin so a consumer gets both in one package.
#[derive(Clone, Copy, PartialEq, Eq)]
enum ClientStyle {
    Sync,
    Async,
    Both,
}

/// Read & validate the `client_style` option. Absent defaults to `Both` — a
/// deliberate, user-requested default so every consumer gets their existing
/// blocking client PLUS an async twin. An unrecognized value is a hard error
/// (mirroring how `decimal_mapping` rejects a typo) so a mistake never silently
/// degrades to a different surface.
fn parse_client_style(config: &GeneratorConfig) -> Result<ClientStyle> {
    match config.options.get("client_style") {
        None => Ok(ClientStyle::Both),
        Some(v) => match v.as_str() {
            Some("sync") => Ok(ClientStyle::Sync),
            Some("async") => Ok(ClientStyle::Async),
            Some("both") => Ok(ClientStyle::Both),
            _ => Err(CsilgenError::GenerationError(format!(
                "client_style must be \"sync\", \"async\", or \"both\", got {v:?}"
            ))),
        },
    }
}

/// Per-file shape that turns an emitted client async and keeps an async twin's
/// public symbols distinct from the sync client's. `marker` is empty for a
/// stand-alone client (sync, or the async drop-in at the canonical filename) and
/// `"Async"` for the twin in `Both` mode, where both clients share one package and
/// would otherwise collide on `Transport`/`<Base>Client`.
#[derive(Clone, Copy)]
struct ClientShape {
    is_async: bool,
    marker: &'static str,
}

impl ClientShape {
    /// `async def` vs `def` for the client method and the transport seam.
    fn def_kw(&self) -> &'static str {
        if self.is_async { "async def" } else { "def" }
    }

    /// `await ` before the transport seam call, empty for the sync client. Only the
    /// seam is awaited; the codec is pure CPU work and stays synchronous.
    fn await_kw(&self) -> &'static str {
        if self.is_async { "await " } else { "" }
    }

    /// The transport Protocol name (`Transport`, or `AsyncTransport` for the twin).
    fn transport_name(&self) -> String {
        format!("{}Transport", self.marker)
    }

    /// A per-service client class name (`FooClient`, or `FooAsyncClient` twin).
    fn client_class_name(&self, base: &str) -> String {
        format!("{base}{}Client", self.marker)
    }
}

/// Python code generator implementation
/// Resolved coordinates for self-contained-package emission. `dist_name` is the PEP
/// 621 distribution name (what `pip install` resolves), while `import_name` is the
/// on-disk package directory the modules live under and the name `import` expects.
struct PythonPackage {
    dist_name: String,
    import_name: String,
    version: String,
}

/// A distribution name may legally contain `-`/`.` (e.g. `csilgen-client`), but an
/// importable package directory must be a valid Python identifier. We map every
/// character that is not ASCII-alphanumeric or `_` to `_`, then guard the leading
/// character so the result is always importable.
fn sanitize_python_import_name(name: &str) -> String {
    let mut out: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    if out.is_empty() {
        out.push_str("csilgen_client");
    }
    if out.chars().next().is_some_and(|c| c.is_ascii_digit()) {
        out.insert(0, '_');
    }
    out
}

/// Escapes a value for a TOML basic string. Only `\` and `"` can break the literals
/// we emit; package names/versions never legitimately contain control characters.
fn toml_escape(s: &str) -> String {
    s.replace('\\', "\\\\").replace('"', "\\\"")
}

/// Renders a setuptools-backed `pyproject.toml`. Package discovery is pinned to the
/// single generated import package so the build needs no auto-discovery heuristics
/// and the artifact stays dependency-free (no third-party runtime requirements).
fn render_pyproject(pkg: &PythonPackage) -> String {
    let dist = toml_escape(&pkg.dist_name);
    let version = toml_escape(&pkg.version);
    let import_name = toml_escape(&pkg.import_name);
    format!(
        "[build-system]\n\
         requires = [\"setuptools>=61.0\"]\n\
         build-backend = \"setuptools.build_meta\"\n\
         \n\
         [project]\n\
         name = \"{dist}\"\n\
         version = \"{version}\"\n\
         requires-python = \">=3.9\"\n\
         description = \"Generated CSIL client package\"\n\
         dependencies = []\n\
         \n\
         [tool.setuptools]\n\
         packages = [\"{import_name}\"]\n"
    )
}

/// Which transport sections a consumer wants in `genquickstart.md`. The
/// `genquickstart_transports` option is a JSON array subset of
/// `["rpc","events","datagrams"]`; unknown entries are ignored, and an absent or
/// empty value means "all three". The three sections always render in a fixed order so
/// the document reads the same regardless of how the subset was written.
fn wanted_transports(options: &HashMap<String, serde_json::Value>) -> (bool, bool, bool) {
    let listed = match options.get("genquickstart_transports") {
        Some(serde_json::Value::Array(items)) => {
            let names: BTreeSet<&str> = items.iter().filter_map(|v| v.as_str()).collect();
            // An array naming none of the known transports (all unknown, or empty)
            // falls back to all three rather than an empty document.
            let any_known = ["rpc", "events", "datagrams"]
                .iter()
                .any(|t| names.contains(t));
            any_known.then(|| {
                (
                    names.contains("rpc"),
                    names.contains("events"),
                    names.contains("datagrams"),
                )
            })
        }
        _ => None,
    };
    listed.unwrap_or((true, true, true))
}

/// The package README: a transport-by-transport Quickstart over the official
/// `csilgen_transport` library. The generated codec owns CBOR (de)serialization and
/// the library owns the envelope/framing/lifecycle; the consumer supplies only a
/// *carrier* that moves bytes, so the same typed surface rides HTTP, TLS, a WebSocket,
/// QUIC, or raw UDP unchanged. Each requested section (CSIL-RPC over HTTP, CSIL-Events
/// over TLS, CSIL-Datagrams over UDP) is a complete, copy-paste example on the library.
fn readme(
    spec: &CsilSpecSerialized,
    records: &HashSet<String>,
    pkg: &PythonPackage,
    options: &HashMap<String, serde_json::Value>,
) -> String {
    let dist = &pkg.dist_name;
    let import = &pkg.import_name;
    let mut out = format!(
        "# {dist}\n\n\
         Generated by csilgen. A typed CSIL client: the generated codec owns CBOR\n\
         (de)serialization and the `csilgen_transport` library owns the envelope,\n\
         framing, and connection lifecycle. You supply only a *carrier* that moves\n\
         bytes, so the same typed surface rides HTTP, TLS, a WebSocket, QUIC, or raw\n\
         UDP unchanged.\n\n\
         ## Install\n\n\
         ```sh\n\
         pip install {dist} csilgen-transport\n\
         ```\n\n\
         <!-- TODO: csilgen-transport is not yet published; vendor it or install from\n\
         the repo until it ships on PyPI. -->\n\n"
    );

    let (rpc, events, datagrams) = wanted_transports(options);
    let unary = first_unary_example(spec, records);
    let channel = first_channel_example(spec, records);
    if rpc {
        out.push_str(&rpc_section(
            import,
            unary.as_ref(),
            spec.rpc_operations().next().is_some(),
        ));
    }
    if events {
        out.push_str(&events_section(import, channel.as_ref()));
    }
    if datagrams {
        out.push_str(&datagrams_section(import, unary.as_ref()));
    }
    out
}

/// CSIL-RPC over HTTP: a carrier implementing the generated byte seam that encodes the
/// request with the library's `RpcRequest` and decodes its `RpcResponse` (never
/// hand-rolled), POSTing to `{base_url}/csil/v1/rpc` with the stdlib `urllib`. A
/// non-zero transport status (via `into_transport_error`) and the typed `ServiceError`
/// arm are surfaced distinctly. Then the typed client calls the first `->` op.
fn rpc_section(import: &str, ex: Option<&UnaryExample>, typed_rpc: bool) -> String {
    let mut out = String::from("## CSIL-RPC (HTTP)\n\n");
    out.push_str(
        "Request/response. The library owns the envelope (`RpcRequest`/`RpcResponse`);\n\
         you bring a carrier that moves bytes. The HTTP carrier below is just one\n\
         example — swap `urllib` for any client (it implements the generated byte seam).\n\n",
    );
    let Some(ex) = ex else {
        out.push_str(
            "This package declares no `->` operations, so there is no RPC call to make.\n\n",
        );
        return out;
    };
    let mut names = vec![ex.client_class.clone()];
    names.extend(ex.used_types.iter().cloned());
    out.push_str("```python\n");
    out.push_str("from csilgen_transport.rpc import RpcRequest, RpcResponse\n");
    out.push_str(&format!("from {import} import {}\n\n", names.join(", ")));
    // An op with several reply arms makes the seam require `call_reply`; the
    // library's `RpcResponse` carries the variant, so the carrier hands it over and
    // the generated client picks the arm.
    if typed_rpc {
        out.push_str(&RPC_CARRIER_PYTHON.replace(
            "    def call(self, service: str, op: str, req: bytes) -> bytes:",
            "    def _exchange(self, service: str, op: str, req: bytes) -> RpcResponse:",
        ));
        out.push_str(
            "        return env\n\n\
             \x20   def call(self, service: str, op: str, req: bytes) -> bytes:\n\
             \x20       return self._exchange(service, op, req).payload\n\n\
             \x20   def call_reply(self, service: str, op: str, req: bytes):\n\
             \x20       env = self._exchange(service, op, req)\n\
             \x20       return env.variant, env.payload\n",
        );
    } else {
        out.push_str(RPC_CARRIER_PYTHON);
        out.push_str("        return env.payload\n");
    }
    out.push_str("\n\ndef main() -> None:\n");
    out.push_str(&format!(
        "    client = {}(HttpRpcCarrier(\"http://localhost:5080\"))\n",
        ex.client_class
    ));
    if ex.has_request {
        out.push_str(&format!("    resp = client.{}({})\n", ex.method, ex.sample));
    } else {
        out.push_str(&format!("    resp = client.{}()\n", ex.method));
    }
    out.push_str("    print(resp)\n\n\n");
    out.push_str("if __name__ == \"__main__\":\n    main()\n");
    out.push_str("```\n\n");
    out
}

/// The HTTP carrier body — spec-independent, so a constant. It builds the request
/// envelope with the library's `RpcRequest`, POSTs it to `{base_url}/csil/v1/rpc` with
/// blocking `urllib`, and returns the success payload bytes the typed client decodes.
/// `RpcResponse.decode(...).into_transport_error()` raises on a non-zero transport
/// status; the typed `ServiceError` arm (a status-0 variant) is surfaced separately.
const RPC_CARRIER_PYTHON: &str = r#"# One example carrier: CSIL-RPC over an HTTP POST. The library owns the envelope;
# the carrier owns only the transport. Swap `urllib` for any HTTP client.
import urllib.error
import urllib.request


class HttpRpcCarrier:
    """The dumb byte carrier the generated client calls: it owns only the CSIL-RPC
    envelope + blocking HTTP, never your types (structurally the generated Transport)."""

    RPC_PATH = "/csil/v1/rpc"

    def __init__(self, base_url: str, timeout: float = 30.0):
        self._url = base_url.rstrip("/") + self.RPC_PATH
        self._timeout = timeout

    def call(self, service: str, op: str, req: bytes) -> bytes:
        # The library owns the envelope; pass the already-encoded request bytes.
        envelope = RpcRequest(service, op, payload=req).encode()
        http = urllib.request.Request(
            self._url,
            data=envelope,
            headers={"content-type": "application/cbor", "accept": "application/cbor"},
            method="POST",
        )
        try:
            with urllib.request.urlopen(http, timeout=self._timeout) as resp:
                raw = resp.read()
        except urllib.error.HTTPError as exc:
            raise RuntimeError(f"csil-rpc {service}/{op}: http {exc.code}") from None

        # into_transport_error() raises StatusError for any non-zero transport status.
        env = RpcResponse.decode(raw).into_transport_error()
"#;

/// CSIL-Events over TLS: a full session example. Opens a TLS byte stream wrapped as the
/// library's `StreamCarrier` (CSIL length-prefix framing), performs the
/// `$hello`/`$hello-ack` handshake, sends one outbound event via the generated
/// `encode_<service>_<op>`, and runs a recv loop that decodes each frame to an `Event`,
/// answers `$ping` with `$pong`, and dispatches typed events to the generated
/// `route_<service>_channel`. When the spec has no channel ops the dispatch wiring is
/// replaced with a note (the handshake + heartbeat still apply to any connection).
fn events_section(import: &str, ch: Option<&ChannelExample>) -> String {
    let mut out = String::from("## CSIL-Events (TLS)\n\n");
    out.push_str(
        "Typed, bidirectional event streams over a long-lived connection. The library\n\
         owns the `$hello`/`$hello-ack` handshake, the `$ping`/`$pong` heartbeat, and\n\
         framing; the generated router dispatches typed events. The TLS carrier below is\n\
         just one example — a WebSocket/WebTransport/QUIC carrier drops in unchanged.\n\n",
    );
    out.push_str("```python\n");
    out.push_str("import socket\nimport ssl\n\n");
    out.push_str("from csilgen_transport import MAX_FRAME_DEFAULT, VERSION\n");
    out.push_str(
        "from csilgen_transport.carrier import StreamCarrier\n\
         from csilgen_transport.events import Event, Hello, HelloAck, Heartbeat, Profile, control\n",
    );
    match ch {
        Some(ch) => {
            out.push_str(&format!(
                "from {import} import {route}, {encode}, {handlers}, {inbound}, {outbound}\n\n",
                route = ch.route_fn,
                encode = ch.encode_fn,
                handlers = ch.handler_class,
                inbound = ch.inbound_type,
                outbound = ch.outbound_type,
            ));
        }
        None => out.push('\n'),
    }
    out.push_str(EVENTS_CARRIER_PYTHON);
    out.push('\n');
    match ch {
        Some(ch) => out.push_str(&events_session(ch)),
        None => out.push_str(EVENTS_NO_CHANNEL_SESSION_PYTHON),
    }
    out.push_str("```\n\n");
    out
}

/// The TLS `StreamCarrier` adapter + the user-supplied `Codec` — spec-independent. The
/// carrier wraps a TLS socket's read/write file object with the library's canonical
/// 4-byte length-prefix framing; the codec bridges the library's byte seam to this
/// package's generated per-type `to_cbor`/`from_cbor`.
const EVENTS_CARRIER_PYTHON: &str = r#"# One example carrier: a TLS byte stream framed with CSIL's 4-byte length prefix.

# The max-frame guard is a carrier setting, not a generated constant: raise it when a
# peer accepts payloads larger than the 16 MiB default (the envelope adds framing and
# request metadata around the payload, so the limit must exceed the largest payload),
# or lower it to harden an exposed listener. Valid limits are 1..=MAX_FRAME_LIMIT and
# are checked at construction.
MAX_FRAME = MAX_FRAME_DEFAULT


def open_tls_carrier(host: str, port: int) -> StreamCarrier:
    raw = socket.create_connection((host, port))
    ctx = ssl.create_default_context()
    tls = ctx.wrap_socket(raw, server_hostname=host)
    # StreamCarrier owns the length-prefix framing over any read/write/flush stream.
    return StreamCarrier(tls.makefile("rwb"), max_frame=MAX_FRAME)


class GenCodec:
    """Bridges the library's byte seam to the generated per-type codec: encode a
    dataclass via its `to_cbor`, decode bytes via the target type's `from_cbor`."""

    def encode(self, value) -> bytes:
        return value.to_cbor()

    def decode(self, data: bytes, target_type: type):
        return target_type.from_cbor(data)
"#;

/// The channel session body for an Events connection that has a `<->` op: the
/// handshake, one outbound event via the generated encoder, and the recv loop that
/// heartbeats and dispatches inbound frames into the generated router.
fn events_session(ch: &ChannelExample) -> String {
    format!(
        r#"
# A duck-typed handler implementing {handlers}' channel methods. route_{service}_...
# dispatches each decoded inbound message here (inbound {inbound}).
class ChannelHandlers:
    def {method}(self, msg: {inbound}, ctx: dict) -> None:
        print("event {method}", msg)


def session() -> None:
    carrier = open_tls_carrier("localhost", 7443)

    # $hello / $hello-ack handshake (control plane). The peer's $hello-ack pins the
    # wire profile for the connection's lifetime.
    carrier.send_frame(Hello([VERSION], ["verbose"], "{service}").encode())
    ack = carrier.recv_frame()
    if ack is None:
        raise RuntimeError("connection closed during handshake")
    profile = Profile(HelloAck.decode(ack).profile)

    codec = GenCodec()
    handlers = ChannelHandlers()

    # Send one outbound event via the generated encoder (outbound {outbound}).
    method, body = {encode}(codec, {outbound_sample})
    carrier.send_frame(Event.verbose("{service}", method, body).encode(profile))

    # Recv loop: decode each frame to an Event, answer $ping with $pong, dispatch the
    # rest to the generated router.
    while True:
        frame = carrier.recv_frame()
        if frame is None:
            break
        ev = Event.decode(frame, profile)
        if ev.event == control.PING_NAME:
            ping = Heartbeat.decode(ev.payload)
            carrier.send_frame(
                Event.verbose("{service}", control.PONG_NAME, Heartbeat(ping.nonce).encode()).encode(profile)
            )
            continue
        {route}(handlers, codec, ev.event, ev.payload, {{}})


if __name__ == "__main__":
    session()
"#,
        service = ch.service_wire,
        inbound = ch.inbound_type,
        outbound = ch.outbound_type,
        outbound_sample = ch.outbound_sample,
        handlers = ch.handler_class,
        encode = ch.encode_fn,
        route = ch.route_fn,
        method = ch.method,
    )
}

/// The Events session body when the spec declares no channel ops: the handshake and
/// heartbeat still apply, so they are shown, with a note where the dispatch would go.
const EVENTS_NO_CHANNEL_SESSION_PYTHON: &str = r#"
def session() -> None:
    carrier = open_tls_carrier("localhost", 7443)

    # $hello / $hello-ack handshake (control plane).
    carrier.send_frame(Hello([VERSION], ["verbose"]).encode())
    ack = carrier.recv_frame()
    if ack is None:
        raise RuntimeError("connection closed during handshake")
    profile = Profile(HelloAck.decode(ack).profile)

    # Recv loop: answer $ping with $pong. This package declares no <->/<- operations,
    # so there is no generated channel router to dispatch typed events into.
    while True:
        frame = carrier.recv_frame()
        if frame is None:
            break
        ev = Event.decode(frame, profile)
        if ev.event == control.PING_NAME:
            ping = Heartbeat.decode(ev.payload)
            carrier.send_frame(
                Event.verbose(None, control.PONG_NAME, Heartbeat(ping.nonce).encode()).encode(profile)
            )


if __name__ == "__main__":
    session()
"#;

/// CSIL-Datagrams over UDP: encode a `->` request with the generated codec, wrap it in
/// the library's `Datagram`, and `send_datagram` it fire-and-forget. The recv path
/// `Datagram.decode`s an inbound datagram and decodes its payload with the generated
/// codec — there is NO synchronous response.
fn datagrams_section(import: &str, ex: Option<&UnaryExample>) -> String {
    let mut out = String::from("## CSIL-Datagrams (UDP)\n\n");
    out.push_str(
        "Unreliable, unordered, message-oriented. The library owns the `Datagram`\n\
         envelope; you bring a datagram carrier. The UDP carrier below is one example —\n\
         a WebRTC unreliable DataChannel or QUIC datagrams drop in unchanged.\n\n",
    );
    let Some(ex) = ex else {
        out.push_str(
            "This package declares no record `->` operations, so there is no datagram payload to encode.\n\n",
        );
        return out;
    };
    let (Some(req_type), Some(res_type)) = (&ex.req_type, &ex.res_type) else {
        out.push_str(
            "This package's `->` operations have non-record payloads; (de)serialize them manually before framing.\n\n",
        );
        return out;
    };
    out.push_str("```python\n");
    out.push_str("import socket\n\n");
    out.push_str(
        "from csilgen_transport.carrier import UdpDatagramCarrier\n\
         from csilgen_transport.datagrams import Datagram\n",
    );
    out.push_str(&format!("from {import} import {req_type}, {res_type}\n\n"));
    out.push_str(&format!(
        "# The operation's datagram ordinal — its @wire-id, or a channel-agreed number.\nOP_ORD = {}\n\n",
        ex.op_ord
    ));
    out.push_str(DATAGRAMS_CARRIER_PYTHON);
    out.push_str(&format!(
        r#"

def main() -> None:
    carrier = open_udp_carrier("localhost", 9000)

    # Fire-and-forget: encode the `->` request via the generated codec and send it.
    # seq 0 marks an unsequenced datagram.
    req = {sample}
    carrier.send_datagram(Datagram(OP_ORD, 0, req.to_cbor()).encode())

    # Recv path: a datagram of the RESPONSE type MAY arrive later — or never. There is
    # NO synchronous response; the caller must tolerate loss and reordering and handle
    # a reply whenever (if ever) it shows up.
    inbound = carrier.recv_datagram()
    if inbound is not None:
        dg = Datagram.decode(inbound)
        resp = {res_type}.from_cbor(dg.payload)
        print("late response", resp)


if __name__ == "__main__":
    main()
```

"#,
        sample = ex.sample,
        res_type = res_type,
    ));
    out
}

/// The UDP `UdpDatagramCarrier` adapter — spec-independent. It connects a UDP socket so
/// `send_datagram` writes one packet and `recv_datagram` reads the next; the carrier
/// never waits for or correlates a reply.
const DATAGRAMS_CARRIER_PYTHON: &str = r#"# One example carrier: UDP via the stdlib socket. Datagrams are unreliable and
# unordered, so the carrier never waits for or correlates a reply.
def open_udp_carrier(host: str, port: int) -> UdpDatagramCarrier:
    sock = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
    sock.connect((host, port))
    return UdpDatagramCarrier(sock)
"#;

/// The pieces the RPC + datagram examples need: which client class + method to call, a
/// constructible sample request literal (empty when the op takes no request), the
/// record type names the literal constructs (so the snippet imports them), the
/// request/response record class names (for the datagram codec), and the op's ordinal.
struct UnaryExample {
    client_class: String,
    method: String,
    has_request: bool,
    sample: String,
    used_types: Vec<String>,
    req_type: Option<String>,
    res_type: Option<String>,
    op_ord: u32,
}

/// The first service (in spec order, matching how the client iterates) whose first
/// emittable unidirectional op the typed client actually exposes — i.e. a record (or
/// null) request and a record success type, the same filter `generate_client_class`
/// applies. `None` for a serviceless / non-record-payload spec.
fn first_unary_example(
    spec: &CsilSpecSerialized,
    records: &HashSet<String>,
) -> Option<UnaryExample> {
    for rule in &spec.rules {
        let CsilRuleType::ServiceDef(service) = &rule.rule_type else {
            continue;
        };
        let base = service_base(spec, &rule.name);
        for op in &service.operations {
            if !matches!(op.direction, CsilServiceDirection::Unidirectional) {
                continue;
            }
            let success = python_success_type(op.success_output());
            let resp_record = is_record_ref(&success, records);
            let req_ok = is_null_input(&op.input_type) || is_record_ref(&op.input_type, records);
            if !resp_record || !req_ok {
                continue;
            }
            let has_request = !is_null_input(&op.input_type);
            let mut used = BTreeSet::new();
            let sample = if has_request {
                python_sample(spec, &op.input_type, &mut used)
            } else {
                String::new()
            };
            return Some(UnaryExample {
                client_class: format!("{base}Client"),
                method: op.name.to_case(Case::Snake),
                has_request,
                sample,
                used_types: used.into_iter().collect(),
                // The datagram payload needs a record request; `None` for a null-input
                // op so the datagram section notes the non-record payload instead.
                req_type: has_request
                    .then(|| ref_class_name(&op.input_type))
                    .flatten(),
                res_type: ref_class_name(&success),
                // The datagram ordinal is the op's @wire-id when present; otherwise a
                // channel-agreed placeholder the user fills in.
                op_ord: op.wire_id.map(|id| id as u32).unwrap_or(1),
            });
        }
    }
    None
}

/// The pieces the Events session needs: the generated channel router + handler class +
/// outbound encoder names, the inbound (router-decoded input) and outbound (encoder
/// output) record class names, the handler method name, the wire service, and a
/// constructible literal for the outbound record.
struct ChannelExample {
    service_wire: String,
    route_fn: String,
    handler_class: String,
    encode_fn: String,
    method: String,
    inbound_type: String,
    outbound_type: String,
    outbound_sample: String,
}

/// The first service (in spec order) with a `<->` op whose input and output are both
/// records, so the generated router, handler ABC, and outbound encoder all exist with
/// codec-backed (de)serialization. `None` when no service has a usable channel op — the
/// Events section then shows the handshake/heartbeat without dispatch wiring.
fn first_channel_example(
    spec: &CsilSpecSerialized,
    records: &HashSet<String>,
) -> Option<ChannelExample> {
    for rule in &spec.rules {
        let CsilRuleType::ServiceDef(service) = &rule.rule_type else {
            continue;
        };
        for op in &service.operations {
            if !matches!(
                op.direction,
                CsilServiceDirection::Bidirectional | CsilServiceDirection::OneWay
            ) {
                continue;
            }
            // The router decodes the input; the encoder encodes the output. Require both
            // to be records so a compiling, codec-backed sample exists.
            if !is_record_ref(&op.input_type, records) || !is_record_ref(&op.output_type, records) {
                continue;
            }
            let (Some(inbound_type), Some(outbound_type)) = (
                ref_class_name(&op.input_type),
                ref_class_name(&op.output_type),
            ) else {
                continue;
            };
            let snake = rule.name.to_case(Case::Snake);
            let mut used = BTreeSet::new();
            let outbound_sample = python_sample(spec, &op.output_type, &mut used);
            return Some(ChannelExample {
                // The $hello / Event service string is the CSIL service rule name
                // verbatim, matching what the generated client and routers use.
                service_wire: spec.declared_name(&rule.name).to_string(),
                route_fn: format!("route_{snake}_channel"),
                handler_class: handler_class_name(&rule.name),
                encode_fn: format!("encode_{snake}_{}", op.name.to_case(Case::Snake)),
                method: op.name.to_case(Case::Snake),
                inbound_type,
                outbound_type,
                outbound_sample,
            });
        }
    }
    None
}

/// The Pascal-case class name a record type reference names, if it is a reference. The
/// datagram codec and channel example name records by their generated dataclass.
fn ref_class_name(ty: &CsilTypeExpression) -> Option<String> {
    match ty {
        CsilTypeExpression::Reference(name) => Some(name.to_case(Case::Pascal)),
        _ => None,
    }
}

/// A constructible Python literal for `ty`: real values for scalars/collections and a
/// nested-record constructor (required fields only), and a `None` escape for shapes a
/// generic sample can't fabricate (timestamp, decimal, choices, tuples) so the user
/// only fills those in. Every constructed record name is recorded in `used` so the
/// Quickstart imports it.
fn python_sample(
    spec: &CsilSpecSerialized,
    ty: &CsilTypeExpression,
    used: &mut BTreeSet<String>,
) -> String {
    match ty {
        CsilTypeExpression::Builtin(name) => match name.as_str() {
            "text" | "tstr" | "string" => "\"example\"".to_string(),
            "bool" | "boolean" => "False".to_string(),
            "bytes" | "bstr" => "b\"\"".to_string(),
            "float" | "float16" | "float32" | "float64" | "double" => "0.0".to_string(),
            "int" | "uint" | "nint" | "integer" | "number" | "int8" | "int16" | "int32"
            | "int64" | "uint8" | "uint16" | "uint32" | "uint64" => "0".to_string(),
            _ => "None".to_string(),
        },
        CsilTypeExpression::Array { .. } => "[]".to_string(),
        CsilTypeExpression::Map { .. } => "{}".to_string(),
        CsilTypeExpression::Constrained { base_type, .. } => python_sample(spec, base_type, used),
        CsilTypeExpression::Reference(name) => match find_record_group(spec, name) {
            Some(group) => record_literal(spec, name, group, used),
            None => "None".to_string(),
        },
        _ => "None".to_string(),
    }
}

/// `Name(field=<sample>, ...)` over a record's required fields, keyed by the snake_case
/// names the generated dataclass uses.
fn record_literal(
    spec: &CsilSpecSerialized,
    name: &str,
    group: &CsilGroupExpression,
    used: &mut BTreeSet<String>,
) -> String {
    let class = name.to_case(Case::Pascal);
    used.insert(class.clone());
    let fields: Vec<String> = group
        .entries
        .iter()
        .filter(|e| !matches!(e.occurrence, Some(CsilOccurrence::Optional)))
        .filter_map(|e| {
            entry_field_name(e)
                .map(|fname| format!("{fname}={}", python_sample(spec, &e.value_type, used)))
        })
        .collect();
    format!("{class}({})", fields.join(", "))
}

/// The record a type reference names, if any. A `Name = { ... }` rule parses as
/// `TypeDef(Group(..))`, while a bare group rule is `GroupDef(..)`; both are records.
fn find_record_group<'a>(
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

struct PythonGenerator {
    #[allow(dead_code)]
    config: GeneratorConfig,
    use_pydantic: bool,
    generated_types: HashSet<String>,
    enum_choices: HashMap<String, Vec<CsilTypeExpression>>,
    // BTreeSet, not HashSet: the import block is emitted by iterating this set directly,
    // and HashSet iteration order varies between wasm builds of the same source rev, which
    // breaks reproducible-codegen checks that regen + `git diff --exit-code`.
    imports: BTreeSet<String>,
    // The record and alias names a field `Reference` may name, keyed by
    // `record_suffix`, so `to_dict`/`from_dict` can convert values by type.
    json_records: HashSet<String>,
    json_aliases: HashMap<String, CsilTypeExpression>,
}

/// What a `Reference` names, for the JSON helpers.
enum JsonTarget<'a> {
    Enum,
    Record,
    Alias(&'a CsilTypeExpression),
    Other,
}

impl PythonGenerator {
    fn new(config: &GeneratorConfig) -> Self {
        let use_pydantic = config
            .options
            .get("use_pydantic")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);

        Self {
            config: config.clone(),
            use_pydantic,
            generated_types: HashSet::new(),
            enum_choices: HashMap::new(),
            imports: BTreeSet::new(),
            json_records: HashSet::new(),
            json_aliases: HashMap::new(),
        }
    }

    fn generate(&mut self, spec: &CsilSpecSerialized) -> Result<GeneratedFiles> {
        // Validate-early (same idiom as `ts_bidirectional_transport`): Python always
        // maps `decimal` to the stdlib `decimal.Decimal`, so "csil" and "library"
        // are both honored as no-ops, but an unrecognized value is a hard error so a
        // typo never silently degrades to the default.
        if let Some(value) = self.config.options.get("decimal_mapping") {
            match value.as_str() {
                Some("csil") | Some("library") => {}
                _ => {
                    return Err(CsilgenError::GenerationError(format!(
                        "Unknown decimal_mapping {value:?}. Supported: \"csil\", \"library\" (Python always uses decimal.Decimal)"
                    )));
                }
            }
        }

        // Validate-early, like `decimal_mapping` above: a bad `client_style` or
        // sub-target fails the whole run before any file is emitted.
        let surfaces = Surfaces::from_config(&self.config)?;
        let want_server = surfaces.server;

        let mut files = Vec::new();

        // The codec covers every record (dataclass); the typed client below calls a
        // record's generated `to_cbor`/`from_cbor`, so compute the record set once.
        let records = python_record_names(spec);
        self.json_records = records.clone();
        self.json_aliases = codec_aliases(spec);

        self.setup_imports();
        self.collect_special_imports(spec);

        for rule in &spec.rules {
            if let CsilRuleType::TypeDef(CsilTypeExpression::Choice(arms))
            | CsilRuleType::TypeChoice(arms) = &rule.rule_type
                && csilgen_common::is_text_enum(arms)
            {
                self.enum_choices.insert(rule.name.clone(), arms.clone());
            }
        }
        let mut types_code = String::new();
        let mut services_code = String::new();

        // Detect channel ops once so the services prelude (Codec) is emitted
        // exactly once at the top of the services file, not per-service.
        let has_channel_ops = spec.rules.iter().any(|r| {
            matches!(&r.rule_type, CsilRuleType::ServiceDef(def)
                if Self::service_has_channel_ops(def))
        });

        let mut prelude_emitted = false;

        let mut ordered = dependency_order(spec);
        ordered.sort_by_key(|r| !self.enum_choices.contains_key(&r.name));
        for rule in ordered {
            match &rule.rule_type {
                CsilRuleType::TypeDef(type_expr) => {
                    types_code.push_str(&self.generate_type_def(&rule.name, type_expr)?);
                }
                CsilRuleType::GroupDef(group_expr) => {
                    types_code.push_str(&self.generate_group_def(&rule.name, group_expr)?);
                }
                CsilRuleType::TypeChoice(choices) => {
                    types_code.push_str(&self.generate_type_choice(&rule.name, choices)?);
                }
                CsilRuleType::GroupChoice(choices) => {
                    types_code.push_str(&self.generate_group_choice(&rule.name, choices)?);
                }
                // The server surface accumulates handler ABCs + routers into one buffer;
                // the client surface (built after this loop from `client_style`) may emit
                // two files, so it is not accumulated here. In package mode both `want_*`
                // are set so the package carries both.
                CsilRuleType::ServiceDef(service) => {
                    if want_server {
                        if !prelude_emitted {
                            services_code
                                .push_str(&Self::generate_services_prelude(has_channel_ops));
                            prelude_emitted = true;
                        }
                        services_code
                            .push_str(&self.generate_service_artifacts(&rule.name, service)?);
                        if let Some(wire_ids) = Self::generate_wire_ids(&rule.name, service) {
                            services_code.push_str(&wire_ids);
                        }
                    }
                }
            }
        }

        if !types_code.is_empty() {
            let types_file = self.generate_types_file(types_code)?;
            files.push(types_file);
        }

        // The codec rides alongside the types for every surface (the records'
        // (de)serializers), so a typesonly consumer still gets usable wire codecs.
        let has_codec = if let Some(codec_file) = generate_codec_file(spec, &records) {
            files.push(codec_file);
            true
        } else {
            false
        };

        // Server-side handlers ride the single accumulated buffer (one file).
        if !services_code.is_empty() {
            let module_file = self.generate_module_file(services_code, false, has_codec)?;
            files.push(module_file);
        }

        // Client surface: `Sync`/`Async` each emit one file at the canonical
        // `client.py` (the async one is a drop-in with identical symbol names);
        // `Both` (default) emits the sync client plus an async twin at
        // `client_async.py` whose public symbols carry an `Async` marker so the two
        // coexist in one package. A spec with no services yields no client file.
        // `Sync`/`Async` each emit one file at the canonical `client.py` (the async
        // one is a drop-in with identical symbol names); `Both` (default) adds an
        // async twin at `client_async.py` whose public symbols carry an `Async`
        // marker so the two coexist in one package. A spec with no services yields
        // no client file.
        for (path, shape) in surfaces.client_shapes() {
            let body = self.generate_client_body(spec, &records, shape)?;
            if !body.is_empty() {
                files.push(self.generate_client_module_file(path, body, has_codec)?);
            }
        }

        if !files.is_empty() {
            let init_file = self.generate_init_file(&files, spec)?;
            files.push(init_file);
        }

        // Self-contained-package mode is purely additive: the per-module files and
        // their relative imports are identical to the default layout, so it is
        // enough to relocate them under one import-package directory and drop a
        // `pyproject.toml` beside it. The non-package layout is left byte-for-byte
        // unchanged when `emit_packages` does not opt Python in.
        if let Some(pkg) = self.resolve_package_layout() {
            // The README sits at the distribution root (next to `pyproject.toml`, which
            // references it), not under the import-package directory, so it is rendered
            // before the modules are relocated and pushed afterward at the root.
            let readme = readme(spec, &records, &pkg, &self.config.options);
            for file in &mut files {
                file.path = format!("{}/{}", pkg.import_name, file.path);
            }
            files.push(GeneratedFile {
                path: "pyproject.toml".to_string(),
                content: render_pyproject(&pkg),
            });
            // The README is opt-out: only an explicit `emit_readme: false` suppresses
            // it, so a missing or non-bool value (and `true`) keeps it default-on.
            if self.wants_readme() {
                files.push(GeneratedFile {
                    path: "genquickstart.md".to_string(),
                    content: readme,
                });
            }
        }

        Ok(files)
    }

    /// Whether to emit the package `genquickstart.md`. Default true; only an explicit
    /// `emit_readme: false` suppresses it, so a missing or non-bool value (and `true`)
    /// leaves the README in place.
    fn wants_readme(&self) -> bool {
        self.config
            .options
            .get("emit_readme")
            .and_then(|v| v.as_bool())
            != Some(false)
    }

    /// Returns the package coordinates only when `emit_packages` opts Python in.
    /// Parsing is deliberately tolerant: a missing key, a non-array value, or an
    /// array without `"python"` all mean "not in package mode" rather than an error,
    /// so an unrelated `emit_packages` payload never destabilizes Python output.
    fn resolve_package_layout(&self) -> Option<PythonPackage> {
        if !package_mode(&self.config) {
            return None;
        }

        let dist_name = self
            .config
            .options
            .get("package_name")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            // A path-style `package_name` is the cross-ecosystem source of truth; the
            // PyPI dist name wants only its tail. See `package_name_last_segment`.
            .map(csilgen_common::package_name_last_segment)
            .unwrap_or("csilgen_client")
            .to_string();

        let version = self
            .config
            .options
            .get("package_version")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("0.1.0")
            .to_string();

        let import_name = sanitize_python_import_name(&dist_name);

        Some(PythonPackage {
            dist_name,
            import_name,
            version,
        })
    }

    fn setup_imports(&mut self) {
        self.imports
            .insert("from typing import Optional, List, Dict, Any, Union".to_string());
        self.imports.insert("import json".to_string());

        if self.use_pydantic {
            self.imports
                .insert("from pydantic import BaseModel, Field, validator".to_string());
        } else {
            self.imports
                .insert("from dataclasses import dataclass, field".to_string());
        }
    }

    /// `timestamp`, `decimal`, and regex constraints each pull a stdlib import
    /// that is only emitted when the spec actually uses the feature, so a spec
    /// of plain scalars never imports `datetime`/`decimal`/`re`. `re` is only
    /// needed by the dataclass path's `re.match` checks, so it is skipped under
    /// pydantic (which encodes patterns in `Field` config, not generated code).
    fn collect_special_imports(&mut self, spec: &CsilSpecSerialized) {
        let mut needs_datetime = false;
        let mut needs_decimal = false;
        let mut needs_re = false;
        let mut needs_tuple = false;
        for rule in &spec.rules {
            match &rule.rule_type {
                CsilRuleType::TypeDef(t) => {
                    scan_special_types(
                        t,
                        &mut needs_datetime,
                        &mut needs_decimal,
                        &mut needs_re,
                        &mut needs_tuple,
                    );
                }
                CsilRuleType::GroupDef(g) => {
                    for entry in &g.entries {
                        scan_special_types(
                            &entry.value_type,
                            &mut needs_datetime,
                            &mut needs_decimal,
                            &mut needs_re,
                            &mut needs_tuple,
                        );
                    }
                }
                CsilRuleType::TypeChoice(cs) => {
                    for c in cs {
                        scan_special_types(
                            c,
                            &mut needs_datetime,
                            &mut needs_decimal,
                            &mut needs_re,
                            &mut needs_tuple,
                        );
                    }
                }
                CsilRuleType::GroupChoice(gs) => {
                    for g in gs {
                        for entry in &g.entries {
                            scan_special_types(
                                &entry.value_type,
                                &mut needs_datetime,
                                &mut needs_decimal,
                                &mut needs_re,
                                &mut needs_tuple,
                            );
                        }
                    }
                }
                CsilRuleType::ServiceDef(def) => {
                    for op in &def.operations {
                        scan_special_types(
                            &op.input_type,
                            &mut needs_datetime,
                            &mut needs_decimal,
                            &mut needs_re,
                            &mut needs_tuple,
                        );
                        scan_special_types(
                            &op.output_type,
                            &mut needs_datetime,
                            &mut needs_decimal,
                            &mut needs_re,
                            &mut needs_tuple,
                        );
                    }
                }
            }
        }

        if needs_datetime {
            self.imports
                .insert("from datetime import datetime".to_string());
        }
        if spec.uses_builtin("date") {
            self.imports
                .insert("from datetime import date as csil_date".to_string());
        }
        if needs_decimal {
            self.imports
                .insert("from decimal import Decimal".to_string());
        }
        if needs_re && !self.use_pydantic {
            self.imports.insert("import re".to_string());
        }
        // `Tuple` is only imported when a fixed-shape tuple is actually present,
        // so a spec without tuples never carries an unused `typing.Tuple` import.
        if needs_tuple {
            self.imports.insert("from typing import Tuple".to_string());
        }
    }

    fn generate_type_def(&mut self, name: &str, type_expr: &CsilTypeExpression) -> Result<String> {
        // `Name = { ... }` parses to a TypeDef carrying a Group expression. Emit a
        // real dataclass for it (as the Rust/Go generators do) instead of a bare
        // `Dict[str, Any]` alias, so records keep field-level typing. Named scalar
        // and map aliases stay aliases via the fallthrough below.
        if let CsilTypeExpression::Group(group) = type_expr {
            return self.generate_group_def(name, group);
        }

        if let CsilTypeExpression::Choice(choices) = type_expr
            && let Some(code) = self.text_enum(name, choices)
        {
            return Ok(code);
        }

        let class_name = name.to_case(Case::Pascal);
        self.generated_types.insert(class_name.clone());

        let python_type = self.map_type_expression(type_expr)?;

        Ok(format!("{class_name} = {python_type}\n\n"))
    }

    fn generate_group_def(&mut self, name: &str, group: &CsilGroupExpression) -> Result<String> {
        let class_name = name.to_case(Case::Pascal);
        self.generated_types.insert(class_name.clone());

        let mut code = String::new();

        if self.use_pydantic {
            code.push_str(&format!("class {class_name}(BaseModel):\n"));
        } else {
            code.push_str("@dataclass\n");
            code.push_str(&format!("class {class_name}:\n"));
        }

        if group.entries.is_empty() {
            code.push_str("    pass\n");
        } else {
            // A dataclass rejects a non-default field declared after a defaulted
            // one (`TypeError` at import), so defaulted fields are floated to the
            // end with a stable partition. The CBOR wire is keyed by field name,
            // not declaration order, so this reordering is invisible on the wire.
            // Pydantic has no such ordering rule, so its fields stay in spec order.
            let ordered: Vec<&CsilGroupEntry> = if self.use_pydantic {
                group.entries.iter().collect()
            } else {
                let (defaulted, required): (Vec<_>, Vec<_>) = group
                    .entries
                    .iter()
                    .partition(|entry| dataclass_field_has_default(entry));
                required.into_iter().chain(defaulted).collect()
            };
            for entry in ordered {
                code.push_str(&self.generate_field(entry)?);
            }

            if !self.use_pydantic {
                code.push_str(&self.generate_serialization_methods(&class_name, &group.entries)?);
                code.push_str(&self.generate_validation_methods(&class_name, &group.entries)?);
            } else {
                code.push_str(&self.generate_pydantic_validators(&class_name, &group.entries)?);
            }
        }

        code.push('\n');
        Ok(code)
    }

    fn generate_field(&self, entry: &CsilGroupEntry) -> Result<String> {
        // An entry with no derivable name (e.g. a typed key) is skipped entirely
        // rather than given a placeholder name, because the serialization and
        // validation emitters likewise skip it — emitting a required field here
        // would leave an attribute that `from_dict` never populates.
        let field_name = match entry_field_name(entry) {
            Some(name) => name,
            None => {
                return Ok(String::from(
                    "    # group-spread entry skipped (no field name)\n",
                ));
            }
        };

        let python_type = self.map_type_expression(&entry.value_type)?;
        let is_optional = matches!(entry.occurrence, Some(CsilOccurrence::Optional));

        let field_type = if is_optional {
            format!("Optional[{python_type}]")
        } else {
            python_type
        };

        let mut field_definition = String::new();

        if let Some(description) = self.get_field_description(&entry.metadata) {
            field_definition.push_str(&format!("    # {description}\n"));
        }

        // Encoding-only operators (`.json`/`.cbor`/`.cborseq`/`.bits`/`.and`/
        // `.within`) describe the wire form, not an in-memory invariant, so they
        // surface as a field comment rather than a type change or a check.
        for note in encoding_only_notes(&entry.value_type) {
            field_definition.push_str(&format!("    # wire constraint: {note}\n"));
        }

        if self.use_pydantic {
            let field_config = self.generate_pydantic_field_config(entry)?;
            if field_config.is_empty() {
                field_definition.push_str(&format!("    {field_name}: {field_type}\n"));
            } else {
                field_definition.push_str(&format!(
                    "    {field_name}: {field_type} = Field({field_config})\n"
                ));
            }
        } else {
            // A `.default` operator pins the dataclass default; otherwise an
            // optional field defaults to `None` and a required one has no default.
            let explicit_default =
                control_operators(&entry.value_type)
                    .iter()
                    .find_map(|op| match op {
                        // A `decimal`/`timestamp` default must be the typed value
                        // (`Decimal(...)`/`datetime(...)`), not the raw str, or the
                        // field defaults to a str of the wrong type.
                        CsilControlOperator::Default(value) => {
                            Some(self.default_expr(&entry.value_type, value))
                        }
                        _ => None,
                    });
            let default_value = match explicit_default {
                Some(rendered) => format!(" = {rendered}"),
                None if is_optional => " = None".to_string(),
                None => match single_literal_default(entry) {
                    Some(literal) => format!(" = {literal}"),
                    None => String::new(),
                },
            };
            field_definition.push_str(&format!("    {field_name}: {field_type}{default_value}\n"));
        }

        Ok(field_definition)
    }

    fn default_expr(&self, ty: &CsilTypeExpression, value: &CsilLiteralValue) -> String {
        if let CsilTypeExpression::Reference(name) = unwrap_constrained(ty)
            && let Some(arms) = self.enum_choices.get(name)
        {
            let label = csilgen_common::enum_number_label(arms, value).or(match value {
                CsilLiteralValue::Text(s) => Some(s.as_str()),
                _ => None,
            });
            if let Some(member) = label.and_then(|s| {
                csilgen_common::text_enum_members(arms)?
                    .into_iter()
                    .find(|(_, v)| *v == s)
            }) {
                return format!("{}.{}", name.to_case(Case::Pascal), member.0);
            }
        }
        python_bound_expr(value, ty)
    }

    /// The record and alias each `Reference` resolves through, so the JSON helpers can
    /// convert a value by its declared type.
    fn json_target<'a>(&'a self, name: &str) -> JsonTarget<'a> {
        let suffix = record_suffix(name);
        if self.enum_choices.contains_key(name) {
            JsonTarget::Enum
        } else if self.json_records.contains(&suffix) {
            JsonTarget::Record
        } else if let Some(alias) = self.json_aliases.get(&suffix) {
            JsonTarget::Alias(alias)
        } else {
            JsonTarget::Other
        }
    }

    /// The expression that turns `expr` (of CSIL type `ty`) into a JSON-native value,
    /// or `None` when it already is one. The shapes match the JSON Schema target:
    /// RFC 3339 text, `YYYY-MM-DD`, exact decimal text, and base64 text.
    fn json_out(&self, ty: &CsilTypeExpression, expr: &str, depth: usize) -> Option<String> {
        match unwrap_constrained(ty) {
            CsilTypeExpression::Builtin(name) => match name.as_str() {
                "timestamp" => Some(format!("_csil_json_timestamp_out({expr})")),
                "cddl_time" => Some(format!("_csil_json_cddl_time_out({expr})")),
                "date" => Some(format!("_csil_json_date_out({expr})")),
                "decimal" => Some(format!("_csil_json_decimal_out({expr})")),
                "bytes" | "bstr" => Some(format!("_csil_json_bytes_out({expr})")),
                "any" => Some(format!("_csil_json_any_out({expr})")),
                _ => None,
            },
            CsilTypeExpression::Reference(name) => match self.json_target(name) {
                JsonTarget::Enum => None,
                JsonTarget::Record => Some(format!("{expr}.to_dict()")),
                JsonTarget::Alias(alias) => self.json_out(alias, expr, depth),
                // A union value carries no static type here, so it is converted by
                // its runtime type instead.
                JsonTarget::Other => Some(format!("_csil_json_any_out({expr})")),
            },
            CsilTypeExpression::Array { element_type, .. } => {
                let item = format!("item{depth}");
                self.json_out(element_type, &item, depth + 1)
                    .map(|inner| format!("[{inner} for {item} in {expr}]"))
            }
            CsilTypeExpression::Map { value, .. } => {
                let (k, v) = (format!("k{depth}"), format!("v{depth}"));
                self.json_out(value, &v, depth + 1)
                    .map(|inner| format!("{{{k}: {inner} for {k}, {v} in {expr}.items()}}"))
            }
            CsilTypeExpression::Literal(_) => None,
            _ => Some(format!("_csil_json_any_out({expr})")),
        }
    }

    /// The inverse of `json_out`: the expression that rebuilds the in-memory value of
    /// CSIL type `ty` from the JSON value `expr`, or `None` when no change is needed.
    fn json_in(&self, ty: &CsilTypeExpression, expr: &str, depth: usize) -> Option<String> {
        match unwrap_constrained(ty) {
            CsilTypeExpression::Builtin(name) => match name.as_str() {
                "timestamp" => Some(format!("_csil_json_timestamp_in({expr})")),
                "cddl_time" => Some(format!("_csil_json_cddl_time_in({expr})")),
                "date" => Some(format!("_csil_json_date_in({expr})")),
                "decimal" => Some(format!("_csil_json_decimal_in({expr})")),
                "bytes" | "bstr" => Some(format!("_csil_json_bytes_in({expr})")),
                _ => None,
            },
            CsilTypeExpression::Reference(name) => match self.json_target(name) {
                JsonTarget::Enum => Some(format!("{}({expr})", name.to_case(Case::Pascal))),
                JsonTarget::Record => {
                    Some(format!("{}.from_dict({expr})", name.to_case(Case::Pascal)))
                }
                JsonTarget::Alias(alias) => self.json_in(alias, expr, depth),
                JsonTarget::Other => None,
            },
            CsilTypeExpression::Array { element_type, .. } => {
                let item = format!("item{depth}");
                self.json_in(element_type, &item, depth + 1)
                    .map(|inner| format!("[{inner} for {item} in {expr}]"))
            }
            CsilTypeExpression::Map { key, value, .. } => {
                let (k, v) = (format!("k{depth}"), format!("v{depth}"));
                // JSON object keys are always text, so an integer key comes back as
                // its decimal text and must be read back as an `int`.
                let key_in = match unwrap_constrained(key) {
                    CsilTypeExpression::Builtin(name)
                        if matches!(name.as_str(), "int" | "uint" | "nint") =>
                    {
                        Some(format!("int({k})"))
                    }
                    other => self.json_in(other, &k, depth + 1),
                };
                let value_in = self.json_in(value, &v, depth + 1);
                if key_in.is_none() && value_in.is_none() {
                    None
                } else {
                    Some(format!(
                        "{{{}: {} for {k}, {v} in {expr}.items()}}",
                        key_in.as_deref().unwrap_or(&k),
                        value_in.as_deref().unwrap_or(&v)
                    ))
                }
            }
            _ => None,
        }
    }

    fn generate_pydantic_field_config(&self, entry: &CsilGroupEntry) -> Result<String> {
        // A duplicated `Field(...)` kwarg is a `SyntaxError`, and the same bound
        // can arrive from both constraint systems (e.g. `@min-value` and `.ge`),
        // so each kwarg name is emitted at most once — first writer wins. The two
        // systems agree on the value (both typed via `python_bound_expr`), so the
        // dropped duplicate is genuinely redundant.
        let mut config_parts: Vec<String> = Vec::new();
        let mut seen: HashSet<String> = HashSet::new();
        let mut push_kwarg = |key: &str, value: String| {
            if seen.insert(key.to_string()) {
                config_parts.push(format!("{key}={value}"));
            }
        };

        if let Some(description) = self.get_field_description(&entry.metadata) {
            push_kwarg("description", python_string_literal(&description));
        }

        for metadata in &entry.metadata {
            match metadata {
                CsilFieldMetadata::Constraint(constraint) => match constraint {
                    CsilValidationConstraint::MinLength(min) => {
                        push_kwarg("min_length", min.to_string());
                    }
                    CsilValidationConstraint::MaxLength(max) => {
                        push_kwarg("max_length", max.to_string());
                    }
                    CsilValidationConstraint::MinItems(min) => {
                        push_kwarg("min_items", min.to_string());
                    }
                    CsilValidationConstraint::MaxItems(max) => {
                        push_kwarg("max_items", max.to_string());
                    }
                    // `MinValue`/`MaxValue` become pydantic's inclusive numeric
                    // bounds, mirroring the dataclass path's `>=`/`<=` guards. The
                    // bound is typed (Decimal/datetime for decimal/timestamp) so
                    // pydantic compares like-with-like instead of against a `str`.
                    CsilValidationConstraint::MinValue(value) => {
                        push_kwarg("ge", python_bound_expr(value, &entry.value_type));
                    }
                    CsilValidationConstraint::MaxValue(value) => {
                        push_kwarg("le", python_bound_expr(value, &entry.value_type));
                    }
                    CsilValidationConstraint::Custom { .. } => {}
                },
                CsilFieldMetadata::Custom { name, parameters } if name == "pydantic" => {
                    for param in parameters {
                        if let Some(param_name) = &param.name {
                            match &param.value {
                                CsilLiteralValue::Text(value) => {
                                    push_kwarg(param_name, python_string_literal(value));
                                }
                                CsilLiteralValue::Bool(value) => {
                                    push_kwarg(param_name, value.to_string());
                                }
                                CsilLiteralValue::Integer(value) => {
                                    push_kwarg(param_name, value.to_string());
                                }
                                _ => {}
                            }
                        }
                    }
                }
                _ => {}
            }
        }

        // Honor the `.`-operator system in pydantic too: numeric bounds become
        // ge/le/gt/lt, `.size` becomes min/max_length, `.default` becomes the
        // field default. Encoding/structural operators have no pydantic kwarg.
        for op in control_operators(&entry.value_type) {
            match op {
                CsilControlOperator::GreaterEqual(value) => {
                    push_kwarg("ge", python_bound_expr(value, &entry.value_type));
                }
                CsilControlOperator::LessEqual(value) => {
                    push_kwarg("le", python_bound_expr(value, &entry.value_type));
                }
                CsilControlOperator::GreaterThan(value) => {
                    push_kwarg("gt", python_bound_expr(value, &entry.value_type));
                }
                CsilControlOperator::LessThan(value) => {
                    push_kwarg("lt", python_bound_expr(value, &entry.value_type));
                }
                CsilControlOperator::Default(value) => {
                    push_kwarg("default", self.default_expr(&entry.value_type, value));
                }
                CsilControlOperator::Size(CsilSizeConstraint::Min(n)) => {
                    push_kwarg("min_length", n.to_string());
                }
                CsilControlOperator::Size(CsilSizeConstraint::Max(n)) => {
                    push_kwarg("max_length", n.to_string());
                }
                CsilControlOperator::Size(CsilSizeConstraint::Exact(n)) => {
                    push_kwarg("min_length", n.to_string());
                    push_kwarg("max_length", n.to_string());
                }
                CsilControlOperator::Size(CsilSizeConstraint::Range { min, max }) => {
                    push_kwarg("min_length", min.to_string());
                    push_kwarg("max_length", max.to_string());
                }
                _ => {}
            }
        }

        Ok(config_parts.join(", "))
    }

    fn get_field_description(&self, metadata: &[CsilFieldMetadata]) -> Option<String> {
        metadata.iter().find_map(|m| match m {
            CsilFieldMetadata::Description(desc) => Some(desc.clone()),
            _ => None,
        })
    }

    fn generate_serialization_methods(
        &self,
        class_name: &str,
        entries: &[CsilGroupEntry],
    ) -> Result<String> {
        let mut code = String::new();

        code.push_str("    def to_dict(self) -> Dict[str, Any]:\n");
        code.push_str("        \"\"\"Convert to dictionary for JSON serialization.\"\"\"\n");
        code.push_str("        result = {}\n");

        for entry in entries {
            let field_name = match entry_field_name(entry) {
                Some(name) => name,
                None => continue,
            };

            let visibility = self.get_field_visibility(&entry.metadata);

            match visibility {
                Some(CsilFieldVisibility::ReceiveOnly) => {
                    continue;
                }
                _ => {
                    code.push_str(&format!("        if hasattr(self, '{field_name}') and self.{field_name} is not None:\n"));
                    let value = format!("self.{field_name}");
                    let value = self.json_out(&entry.value_type, &value, 0).unwrap_or(value);
                    code.push_str(&format!("            result['{field_name}'] = {value}\n"));
                }
            }
        }

        code.push_str("        return result\n\n");

        code.push_str("    @classmethod\n");
        code.push_str(&format!(
            "    def from_dict(cls, data: Dict[str, Any]) -> '{class_name}':\n"
        ));
        code.push_str("        \"\"\"Create instance from dictionary.\"\"\"\n");

        let mut field_assignments = Vec::new();
        for entry in entries {
            let field_name = match entry_field_name(entry) {
                Some(name) => name,
                None => continue,
            };

            let visibility = self.get_field_visibility(&entry.metadata);

            match visibility {
                Some(CsilFieldVisibility::SendOnly) => {
                    continue;
                }
                _ => {
                    let read = format!("data.get('{field_name}')");
                    let converted =
                        self.json_in(&entry.value_type, &format!("data['{field_name}']"), 0);
                    let value = converted
                        .map(|expr| {
                            let default = control_operators(&entry.value_type)
                                .iter()
                                .find_map(|op| match op {
                                    CsilControlOperator::Default(v) => {
                                        Some(self.default_expr(&entry.value_type, v))
                                    }
                                    _ => None,
                                })
                                .unwrap_or_else(|| "None".into());
                            format!("({default} if {read} is None else {expr})")
                        })
                        .unwrap_or(read);
                    field_assignments.push(format!("{field_name}={value}"));
                }
            }
        }

        code.push_str(&format!(
            "        return cls({})\n\n",
            field_assignments.join(", ")
        ));

        code.push_str("    def to_json(self) -> str:\n");
        code.push_str("        \"\"\"Convert to JSON string.\"\"\"\n");
        code.push_str("        return json.dumps(self.to_dict())\n\n");

        code.push_str("    @classmethod\n");
        code.push_str(&format!(
            "    def from_json(cls, json_str: str) -> '{class_name}':\n"
        ));
        code.push_str("        \"\"\"Create instance from JSON string.\"\"\"\n");
        code.push_str("        return cls.from_dict(json.loads(json_str))\n\n");

        Ok(code)
    }

    fn generate_validation_methods(
        &self,
        _class_name: &str,
        entries: &[CsilGroupEntry],
    ) -> Result<String> {
        // The validate() body collects guards from both constraint systems —
        // `@`-annotations (ValidationConstraint) and `.`-operators
        // (ControlOperator) — alongside the existing field-dependency checks.
        // The method (and the `__post_init__` that calls it) is only emitted when
        // there is at least one guard, so unconstrained dataclasses stay bare.
        let mut body = String::new();

        for entry in entries {
            let field_name = match entry_field_name(entry) {
                Some(name) => name,
                None => continue,
            };

            for metadata in &entry.metadata {
                if let CsilFieldMetadata::DependsOn { field, value } = metadata {
                    body.push_str(&self.dependency_guard(&field_name, field, value));
                }
                if let CsilFieldMetadata::DependsOnExpr(condition) = metadata {
                    body.push_str(&Self::depends_expr_guard(&field_name, condition));
                }
                if let CsilFieldMetadata::Constraint(constraint) = metadata {
                    body.push_str(&Self::annotation_guard(
                        &field_name,
                        constraint,
                        &entry.value_type,
                    ));
                }
            }

            for op in control_operators(&entry.value_type) {
                body.push_str(&Self::control_operator_guard(
                    &field_name,
                    op,
                    &entry.value_type,
                ));
            }
        }

        if body.is_empty() {
            return Ok(String::new());
        }

        let mut code = String::new();
        code.push_str("    def validate(self) -> bool:\n");
        code.push_str("        \"\"\"Validate field dependencies and constraints.\"\"\"\n");
        code.push_str(&body);
        code.push_str("        return True\n\n");
        code.push_str("    def __post_init__(self):\n");
        code.push_str("        \"\"\"Validate object after initialization.\"\"\"\n");
        code.push_str("        self.validate()\n\n");

        Ok(code)
    }

    /// One `@depends_on` guard, preserving the original presence/equality shape.
    fn dependency_guard(
        &self,
        field_name: &str,
        depends_on_field: &str,
        depends_on_value: &Option<CsilLiteralValue>,
    ) -> String {
        let dep_field_name = depends_on_field.to_case(Case::Snake);
        let mut out = String::new();
        match depends_on_value {
            Some(value) => {
                let value_str = csil_literal_to_python_str(value);
                // The message embeds `value_str`, which for a text value carries
                // its own quotes; building it as an escaped literal keeps the
                // generated `raise` a syntactically valid statement.
                let message =
                    format!("Field '{field_name}' requires '{dep_field_name}' to be {value_str}");
                let literal = python_string_literal(&message);
                out.push_str(&format!(
                    "        if hasattr(self, '{field_name}') and self.{field_name} is not None:\n"
                ));
                out.push_str(&format!(
                    "            if not (hasattr(self, '{dep_field_name}') and self.{dep_field_name} == {value_str}):\n"
                ));
                out.push_str(&format!("                raise ValueError({literal})\n"));
            }
            None => {
                let message =
                    format!("Field '{field_name}' requires '{dep_field_name}' to be present");
                let literal = python_string_literal(&message);
                out.push_str(&format!(
                    "        if hasattr(self, '{field_name}') and self.{field_name} is not None:\n"
                ));
                out.push_str(&format!(
                    "            if not (hasattr(self, '{dep_field_name}') and self.{dep_field_name} is not None):\n"
                ));
                out.push_str(&format!("                raise ValueError({literal})\n"));
            }
        }
        out
    }

    /// Render a `@depends-on(...)` boolean condition tree to a Python boolean
    /// expression. `All` joins with `and`, `Any` with `or` (each parenthesized so
    /// precedence survives nesting), and a `Compare` becomes either a presence
    /// check (no operator) or `<access> <op> <value>`. `access` maps a referenced
    /// peer field name to the expression that reads it — `self.<field>` in a
    /// dataclass, `values.get('<field>')` inside a pydantic validator.
    fn render_depends_condition(
        condition: &CsilDependsCondition,
        access: &dyn Fn(&str) -> String,
    ) -> String {
        match condition {
            CsilDependsCondition::Compare { field, op, value } => {
                let lhs = access(field);
                match (op, value) {
                    (Some(compare_op), Some(literal)) => {
                        let py_op = match compare_op {
                            CsilDependsCompareOp::Eq => "==",
                            CsilDependsCompareOp::Ne => "!=",
                            CsilDependsCompareOp::Lt => "<",
                            CsilDependsCompareOp::Le => "<=",
                            CsilDependsCompareOp::Gt => ">",
                            CsilDependsCompareOp::Ge => ">=",
                        };
                        let rhs = csil_literal_to_python_str(literal);
                        format!("{lhs} {py_op} {rhs}")
                    }
                    // No operator (presence) — or an operator with no value, which
                    // can only be satisfied by the field being present.
                    _ => format!("{lhs} is not None"),
                }
            }
            // An empty `All` is vacuously true and an empty `Any` vacuously false,
            // so the field is unconditionally allowed / forbidden respectively.
            CsilDependsCondition::All(parts) => {
                if parts.is_empty() {
                    "True".to_string()
                } else {
                    let rendered: Vec<String> = parts
                        .iter()
                        .map(|part| Self::render_depends_condition(part, access))
                        .collect();
                    format!("({})", rendered.join(" and "))
                }
            }
            CsilDependsCondition::Any(parts) => {
                if parts.is_empty() {
                    "False".to_string()
                } else {
                    let rendered: Vec<String> = parts
                        .iter()
                        .map(|part| Self::render_depends_condition(part, access))
                        .collect();
                    format!("({})", rendered.join(" or "))
                }
            }
        }
    }

    /// One boolean `@depends-on` guard for the dataclass path: when this field is
    /// present its condition tree must hold, otherwise the value is invalid. Peer
    /// fields are read via `self.<field>`, mirroring the simple `dependency_guard`.
    fn depends_expr_guard(field_name: &str, condition: &CsilDependsCondition) -> String {
        let expr = Self::render_depends_condition(condition, &|field| {
            format!("self.{}", field.to_case(Case::Snake))
        });
        let message = format!("Field '{field_name}' requires {expr}");
        let literal = python_string_literal(&message);
        let mut out = String::new();
        out.push_str(&format!("        if self.{field_name} is not None:\n"));
        out.push_str(&format!("            if not ({expr}):\n"));
        out.push_str(&format!("                raise ValueError({literal})\n"));
        out
    }

    /// A guard for one `@`-annotation constraint. Length/items checks guard on
    /// `is not None` so they no-op on absent optionals; numeric bounds compare
    /// directly while `decimal`/`timestamp` bounds are reconstructed as the
    /// matching Python value (see `python_bound_expr`) so the comparison is
    /// type-correct. `Custom` is advisory only and surfaces as a comment, never a
    /// hard check.
    fn annotation_guard(
        field_name: &str,
        constraint: &CsilValidationConstraint,
        value_type: &CsilTypeExpression,
    ) -> String {
        match constraint {
            CsilValidationConstraint::MinLength(min) => emit_validation_guard(
                &format!("self.{field_name} is not None and len(self.{field_name}) < {min}"),
                &format!("Field '{field_name}' must have length >= {min}"),
            ),
            CsilValidationConstraint::MaxLength(max) => emit_validation_guard(
                &format!("self.{field_name} is not None and len(self.{field_name}) > {max}"),
                &format!("Field '{field_name}' must have length <= {max}"),
            ),
            CsilValidationConstraint::MinItems(min) => emit_validation_guard(
                &format!("self.{field_name} is not None and len(self.{field_name}) < {min}"),
                &format!("Field '{field_name}' must have at least {min} items"),
            ),
            CsilValidationConstraint::MaxItems(max) => emit_validation_guard(
                &format!("self.{field_name} is not None and len(self.{field_name}) > {max}"),
                &format!("Field '{field_name}' must have at most {max} items"),
            ),
            CsilValidationConstraint::MinValue(value) => {
                let v = csil_literal_to_python_str(value);
                let bound = python_bound_expr(value, value_type);
                emit_validation_guard(
                    &format!("self.{field_name} is not None and self.{field_name} < {bound}"),
                    &format!("Field '{field_name}' must be >= {v}"),
                )
            }
            CsilValidationConstraint::MaxValue(value) => {
                let v = csil_literal_to_python_str(value);
                let bound = python_bound_expr(value, value_type);
                emit_validation_guard(
                    &format!("self.{field_name} is not None and self.{field_name} > {bound}"),
                    &format!("Field '{field_name}' must be <= {v}"),
                )
            }
            CsilValidationConstraint::Custom { name, .. } => {
                format!(
                    "        # custom constraint '{name}' on '{field_name}' is advisory; enforce in application code\n"
                )
            }
        }
    }

    /// A guard for one `.`-control operator. Comparison operators map to their
    /// negation (a value violating `.ge 3` is one that is `< 3`); `.size` reuses
    /// the length checks. `.default` is realized on the field declaration and the
    /// encoding/structural operators are documented on the field, so both are
    /// no-ops here.
    fn control_operator_guard(
        field_name: &str,
        op: &CsilControlOperator,
        value_type: &CsilTypeExpression,
    ) -> String {
        match op {
            CsilControlOperator::EnumNumber(_) => String::new(),
            CsilControlOperator::Size(size) => Self::size_guard(field_name, size),
            CsilControlOperator::Regex(pattern) => {
                // A bare `r"<pattern>"` breaks on an embedded `"` or a trailing
                // backslash; a fully-escaped literal round-trips every pattern.
                let pattern_literal = python_string_literal(pattern);
                emit_validation_guard(
                    &format!(
                        "self.{field_name} is not None and not re.match({pattern_literal}, self.{field_name})"
                    ),
                    &format!("Field '{field_name}' must match pattern {pattern}"),
                )
            }
            CsilControlOperator::GreaterEqual(value) => {
                let v = csil_literal_to_python_str(value);
                let bound = python_bound_expr(value, value_type);
                emit_validation_guard(
                    &format!("self.{field_name} is not None and self.{field_name} < {bound}"),
                    &format!("Field '{field_name}' must be >= {v}"),
                )
            }
            CsilControlOperator::LessEqual(value) => {
                let v = csil_literal_to_python_str(value);
                let bound = python_bound_expr(value, value_type);
                emit_validation_guard(
                    &format!("self.{field_name} is not None and self.{field_name} > {bound}"),
                    &format!("Field '{field_name}' must be <= {v}"),
                )
            }
            CsilControlOperator::GreaterThan(value) => {
                let v = csil_literal_to_python_str(value);
                let bound = python_bound_expr(value, value_type);
                emit_validation_guard(
                    &format!("self.{field_name} is not None and self.{field_name} <= {bound}"),
                    &format!("Field '{field_name}' must be > {v}"),
                )
            }
            CsilControlOperator::LessThan(value) => {
                let v = csil_literal_to_python_str(value);
                let bound = python_bound_expr(value, value_type);
                emit_validation_guard(
                    &format!("self.{field_name} is not None and self.{field_name} >= {bound}"),
                    &format!("Field '{field_name}' must be < {v}"),
                )
            }
            CsilControlOperator::Equal(value) => {
                let v = csil_literal_to_python_str(value);
                let bound = python_bound_expr(value, value_type);
                emit_validation_guard(
                    &format!("self.{field_name} is not None and self.{field_name} != {bound}"),
                    &format!("Field '{field_name}' must equal {v}"),
                )
            }
            CsilControlOperator::NotEqual(value) => {
                let v = csil_literal_to_python_str(value);
                let bound = python_bound_expr(value, value_type);
                emit_validation_guard(
                    &format!("self.{field_name} is not None and self.{field_name} == {bound}"),
                    &format!("Field '{field_name}' must not equal {v}"),
                )
            }
            // `.default` -> field declaration; encoding/structural -> field doc.
            CsilControlOperator::Default(_)
            | CsilControlOperator::Bits(_)
            | CsilControlOperator::And(_)
            | CsilControlOperator::Within(_)
            | CsilControlOperator::Json
            | CsilControlOperator::Cbor
            | CsilControlOperator::Cborseq => String::new(),
        }
    }

    /// The length guard(s) for a `.size` operator: exact, range, min, or max.
    fn size_guard(field_name: &str, size: &CsilSizeConstraint) -> String {
        match size {
            CsilSizeConstraint::Exact(n) => emit_validation_guard(
                &format!("self.{field_name} is not None and len(self.{field_name}) != {n}"),
                &format!("Field '{field_name}' must have length {n}"),
            ),
            CsilSizeConstraint::Min(n) => emit_validation_guard(
                &format!("self.{field_name} is not None and len(self.{field_name}) < {n}"),
                &format!("Field '{field_name}' must have length >= {n}"),
            ),
            CsilSizeConstraint::Max(n) => emit_validation_guard(
                &format!("self.{field_name} is not None and len(self.{field_name}) > {n}"),
                &format!("Field '{field_name}' must have length <= {n}"),
            ),
            CsilSizeConstraint::Range { min, max } => {
                let mut out = emit_validation_guard(
                    &format!("self.{field_name} is not None and len(self.{field_name}) < {min}"),
                    &format!("Field '{field_name}' must have length >= {min}"),
                );
                out.push_str(&emit_validation_guard(
                    &format!("self.{field_name} is not None and len(self.{field_name}) > {max}"),
                    &format!("Field '{field_name}' must have length <= {max}"),
                ));
                out
            }
        }
    }

    fn generate_pydantic_validators(
        &self,
        _class_name: &str,
        entries: &[CsilGroupEntry],
    ) -> Result<String> {
        let mut code = String::new();

        let dependencies: Vec<_> = entries
            .iter()
            .filter_map(|entry| {
                for metadata in &entry.metadata {
                    if let CsilFieldMetadata::DependsOn { field, value } = metadata {
                        let field_name = entry_field_name(entry)?;
                        return Some((field_name, field.clone(), value.clone()));
                    }
                }
                None
            })
            .collect();

        for (field_name, depends_on_field, depends_on_value) in &dependencies {
            let dep_field_name = depends_on_field.to_case(Case::Snake);

            code.push_str(&format!("    @validator('{field_name}')\n"));
            code.push_str(&format!("    def validate_{field_name}(cls, v, values):\n"));
            code.push_str(&format!(
                "        \"\"\"Validate {field_name} field dependencies.\"\"\"\n"
            ));

            match depends_on_value {
                Some(value) => {
                    let value_str = csil_literal_to_python_str(value);
                    // `value_str` carries its own quotes for text values, so the
                    // message is built as an escaped literal to stay valid Python.
                    let message = format!(
                        "Field '{field_name}' requires '{dep_field_name}' to be {value_str}"
                    );
                    let literal = python_string_literal(&message);

                    code.push_str("        if v is not None:\n");
                    code.push_str(&format!(
                        "            if '{dep_field_name}' not in values or values['{dep_field_name}'] != {value_str}:\n"
                    ));
                    code.push_str(&format!("                raise ValueError({literal})\n"));
                }
                None => {
                    let message =
                        format!("Field '{field_name}' requires '{dep_field_name}' to be present");
                    let literal = python_string_literal(&message);
                    code.push_str("        if v is not None:\n");
                    code.push_str(&format!(
                        "            if '{dep_field_name}' not in values or values['{dep_field_name}'] is None:\n"
                    ));
                    code.push_str(&format!("                raise ValueError({literal})\n"));
                }
            }

            code.push_str("        return v\n\n");
        }

        // Boolean `@depends-on(...)` expressions get one validator per field that,
        // when the field is present, asserts its condition tree. Pydantic v1
        // exposes already-validated peers in `values`, so peer fields are read
        // through `values.get(...)` rather than `self`.
        for entry in entries {
            let field_name = match entry_field_name(entry) {
                Some(name) => name,
                None => continue,
            };
            for metadata in &entry.metadata {
                if let CsilFieldMetadata::DependsOnExpr(condition) = metadata {
                    let expr = Self::render_depends_condition(condition, &|field| {
                        format!("values.get('{}')", field.to_case(Case::Snake))
                    });
                    let message = format!("Field '{field_name}' requires {expr}");
                    let literal = python_string_literal(&message);
                    code.push_str(&format!("    @validator('{field_name}')\n"));
                    code.push_str(&format!(
                        "    def validate_{field_name}_depends(cls, v, values):\n"
                    ));
                    code.push_str(&format!(
                        "        \"\"\"Validate {field_name} dependency condition.\"\"\"\n"
                    ));
                    code.push_str("        if v is not None:\n");
                    code.push_str(&format!("            if not ({expr}):\n"));
                    code.push_str(&format!("                raise ValueError({literal})\n"));
                    code.push_str("        return v\n\n");
                }
            }
        }

        Ok(code)
    }

    fn get_field_visibility(&self, metadata: &[CsilFieldMetadata]) -> Option<CsilFieldVisibility> {
        metadata.iter().find_map(|m| match m {
            CsilFieldMetadata::Visibility(vis) => Some(vis.clone()),
            _ => None,
        })
    }

    fn text_enum(&mut self, name: &str, choices: &[CsilTypeExpression]) -> Option<String> {
        let values: Vec<_> = choices
            .iter()
            .map(|arm| match choice_arm_literal(arm)? {
                CsilLiteralValue::Text(value) => Some(value),
                _ => None,
            })
            .collect::<Option<_>>()?;
        if values.is_empty() {
            return None;
        }

        let class = name.to_case(Case::Pascal);
        self.generated_types.insert(class.clone());
        self.imports.insert("from enum import Enum as _Enum".into());
        let mut code = format!("class {class}(str, _Enum):\n    __str__ = str.__str__\n");
        let texts: Vec<&str> = values.iter().map(|value| value.as_str()).collect();
        // UPPER_SNAKE names never equal a Python keyword or the lowercase `name`/
        // `value` an Enum member carries, so only a leading digit is refused.
        let idents = csilgen_common::member_idents(
            &texts,
            |words| words.join("_").to_case(Case::UpperSnake),
            |name| name.starts_with(|c: char| c.is_ascii_alphabetic()),
        );
        for (value, member) in values.iter().zip(&idents) {
            let literal = serde_json::to_string(value).expect("serialize text literal");
            code.push_str(&format!("    {member} = {literal}\n"));
        }
        if let Some(numbers) = csilgen_common::enum_numbers(choices) {
            let table = format!("_{class}_by_number");
            code.push_str(&format!("\n    @property\n    def wire_number(self) -> int:\n        return _{class}_numbers[self]\n\n    @classmethod\n    def from_number(cls, number: int) -> '{class}':\n        if type(number) is not int or number not in {table}:\n            raise ValueError(f'unknown {class} number: {{number!r}}')\n        return {table}[number]\n\n{table} = {{\n"));
            for (label, number) in values.iter().zip(numbers) {
                code.push_str(&format!(
                    "    {number}: {class}({}),\n",
                    serde_json::to_string(label).unwrap()
                ));
            }
            code.push_str(&format!(
                "}}\n_{class}_numbers = {{member: n for n, member in {table}.items()}}\n"
            ));
        }
        code.push('\n');
        Some(code)
    }

    fn generate_type_choice(
        &mut self,
        name: &str,
        choices: &[CsilTypeExpression],
    ) -> Result<String> {
        if let Some(code) = self.text_enum(name, choices) {
            return Ok(code);
        }
        let class_name = name.to_case(Case::Pascal);
        self.generated_types.insert(class_name.clone());

        let choice_types: Result<Vec<String>> = choices
            .iter()
            .map(|choice| self.map_type_expression(choice))
            .collect();
        let choice_types = choice_types?;

        Ok(format!(
            "{} = Union[{}]\n\n",
            class_name,
            choice_types.join(", ")
        ))
    }

    fn generate_group_choice(
        &mut self,
        name: &str,
        choices: &[CsilGroupExpression],
    ) -> Result<String> {
        let mut code = String::new();

        for (i, choice) in choices.iter().enumerate() {
            let choice_name = format!("{name}Choice{}", i + 1);
            code.push_str(&self.generate_group_def(&choice_name, choice)?);
        }

        let choice_names: Vec<String> = (0..choices.len())
            .map(|i| format!("{name}Choice{}", i + 1))
            .collect();

        let class_name = name.to_case(Case::Pascal);
        self.generated_types.insert(class_name.clone());

        code.push_str(&format!(
            "{} = Union[{}]\n\n",
            class_name,
            choice_names.join(", ")
        ));

        Ok(code)
    }

    fn service_has_channel_ops(def: &CsilServiceDefinition) -> bool {
        def.operations
            .iter()
            .any(|op| !matches!(op.direction, CsilServiceDirection::Unidirectional))
    }

    /// Once-per-file preamble for the services module: `ServiceError`
    /// exception, plus a `Codec` Protocol when any service has channel ops.
    /// Imports needed for these definitions live inline so the file's existing
    /// imports block (assembled from `self.imports`) isn't affected.
    fn generate_services_prelude(has_channel_ops: bool) -> String {
        let mut out = String::new();
        out.push_str("from abc import ABC, abstractmethod\n");
        if has_channel_ops {
            out.push_str("from typing import Protocol, Any, Tuple\n");
        }
        out.push('\n');
        out.push_str("class ServiceError(Exception):\n");
        out.push_str(
            "    \"\"\"Transport-level error thrown by service routers and handlers.\"\"\"\n",
        );
        out.push_str("    def __init__(self, code: int, message: str):\n");
        out.push_str("        self.code = code\n");
        out.push_str("        self.message = message\n");
        out.push_str("        super().__init__(f\"service error {code}: {message}\")\n\n");

        if has_channel_ops {
            out.push_str("class Codec(Protocol):\n");
            out.push_str(
                "    \"\"\"User-supplied (de)serialization for channel messages.\n\n\
                 \x20   The generator is codec-agnostic; the implementer wires this to CBOR,\n\
                 \x20   JSON, or anything else its protocol expects.\n\
                 \x20   \"\"\"\n",
            );
            out.push_str("    def encode(self, value: Any) -> bytes: ...\n");
            out.push_str("    def decode(self, data: bytes, target_type: type) -> Any: ...\n\n");
        }
        out
    }

    /// Once-per-file preamble for the client module: the `ServiceError`
    /// exception the transport raises, and the `Transport` Protocol every client
    /// delegates to. The generator never owns the wire (CBOR-over-HTTP etc.).
    fn generate_client_prelude(shape: ClientShape, needs_reply: bool) -> String {
        let transport = shape.transport_name();
        let def_kw = shape.def_kw();
        let mut out = String::new();
        out.push_str("from typing import Protocol\n\n");
        out.push_str("class ServiceError(Exception):\n");
        out.push_str(
            "    \"\"\"Structured error a service returns; raised by the transport.\"\"\"\n",
        );
        out.push_str("    def __init__(self, code: int, message: str):\n");
        out.push_str("        self.code = code\n");
        out.push_str("        self.message = message\n");
        out.push_str("        super().__init__(f\"service error {code}: {message}\")\n\n");
        out.push_str(&format!("class {transport}(Protocol):\n"));
        out.push_str(
            "    \"\"\"Caller-supplied byte carrier. It performs the call named by\n\
             \x20   (service, method) — the verbatim CSIL service and operation names, ready\n\
             \x20   to go on the wire unmodified — with the already-encoded request bytes and\n\
             \x20   returns the response bytes, or raises ServiceError. The generated client\n\
             \x20   owns (de)serialization; the carrier only moves bytes.\n\
             \x20   \"\"\"\n",
        );
        // An `async def` seam annotated `-> bytes` is a coroutine the client
        // `await`s for the bytes; the codec it then feeds them to stays synchronous.
        out.push_str(&format!(
            "    {def_kw} call(self, service: str, method: str, req: bytes) -> bytes: ...\n"
        ));
        // `call_reply` exists only when some op has several reply arms: bytes alone
        // cannot say which arm a payload holds, and the reply variant must not depend
        // on a hand-written carrier remembering to resolve it. Leaving it out
        // otherwise keeps every existing carrier compatible.
        if needs_reply {
            out.push_str(&format!(
                "\n    {def_kw} call_reply(\n        self, service: str, method: str, req: bytes\n    ) -> \"tuple[Optional[str], bytes]\":\n"
            ));
            out.push_str(
                "        \"\"\"Perform an operation that declares more than one reply arm. Return\n\
                 \x20       the CSIL-RPC response variant (the CSIL name of the arm, or None) and\n\
                 \x20       its payload bytes; the client decodes the arm that the variant names.\n\
                 \x20       \"\"\"\n        ...\n",
            );
        }
        out.push('\n');
        out
    }

    /// Emit a `<SERVICE>_WIRE_IDS` dict exposing the `@wire-id(N)` ordinals so a
    /// host can reference them instead of hardcoding. Purely additive: returns
    /// `None` unless the service carries a wire-id, so wire-id-free output is
    /// byte-identical.
    fn generate_wire_ids(name: &str, service: &CsilServiceDefinition) -> Option<String> {
        let service_id = service.wire_id?;
        let const_name = format!("{}_WIRE_IDS", name.to_case(Case::ScreamingSnake));
        let mut out = format!("{const_name}: dict[str, object] = {{\n");
        out.push_str(&format!("    \"service\": {service_id},\n"));
        // Operations nest under `"ops"` so an op named `service` keys into
        // `["ops"]["service"]` and can never overwrite the `"service"` ordinal.
        out.push_str("    \"ops\": {\n");
        for op in &service.operations {
            if let Some(op_id) = op.wire_id {
                out.push_str(&format!("        \"{}\": {op_id},\n", op.name));
            }
        }
        out.push_str("    },\n");
        out.push_str("}\n\n");
        Some(out)
    }

    /// Emit a typed client class for one service: one method per unary operation
    /// that serializes the typed request to CBOR, hands the bytes to the `Transport`,
    /// and deserializes the typed success response. The carrier only moves bytes.
    fn generate_client_class(
        &self,
        spec: &CsilSpecSerialized,
        rule: &csilgen_common::CsilRule,
        records: &HashSet<String>,
        aliases: &HashMap<String, CsilTypeExpression>,
        unions: &HashSet<String>,
        shape: ClientShape,
    ) -> Result<String> {
        let CsilRuleType::ServiceDef(service) = &rule.rule_type else {
            return Ok(String::new());
        };
        let name = rule.name.as_str();
        let base = service_base(spec, name);
        let client_class = shape.client_class_name(&base);
        let transport = shape.transport_name();
        // The wire service is the CSIL service name as declared (no lowercasing, no
        // Service-suffix stripping, no clash rename) so a transport can put it on the
        // CSIL-RPC envelope unmodified (docs/cbor-wire-contract.md "RPC call naming").
        let wire_service = spec.declared_name(name);

        let mut out = String::new();
        out.push_str(&format!("class {client_class}:\n"));
        out.push_str(&format!(
            "    \"\"\"Typed client for the {name} service.\"\"\"\n"
        ));
        out.push_str(&format!(
            "    def __init__(self, transport: {transport}):\n"
        ));
        out.push_str("        self._transport = transport\n");

        for op in &service.operations {
            // Only unary request/response ops belong on the RPC client; channel
            // ops ride the router/encoder surface emitted by the base target.
            if !matches!(op.direction, CsilServiceDirection::Unidirectional) {
                out.push_str(&format!(
                    "\n    # channel operation {} is not part of the RPC client\n",
                    op.name
                ));
                continue;
            }
            // A record request/response rides its dataclass `to_cbor`/`from_cbor`; a
            // null request carries no body. Every other expressible shape (scalar,
            // alias, array, map, tuple, union) rides the op's per-op codec helpers,
            // which live in `codec.py`. A boundary that needs those helpers is only
            // emittable when a codec module exists (i.e. the spec has records); without
            // one, and for a genuinely inexpressible shape, the op is skipped with a
            // note rather than a call that can't (de)serialize itself.
            let success = python_success_type(op.success_output());
            let null_input = is_null_input(&op.input_type);
            let resp_record = is_record_ref(&success, records);
            let req_record_or_null = null_input || is_record_ref(&op.input_type, records);
            let req_ok = req_record_or_null
                || py_op_boundary_expressible(&op.input_type, records, aliases, unions);
            let resp_ok = py_op_boundary_expressible(&success, records, aliases, unions);
            // A non-record/non-null boundary on either side needs the per-op helpers.
            let needs_helpers = !req_record_or_null || !resp_record;
            let has_codec = !records.is_empty() || op.rpc_reply_arms().is_some();
            if !req_ok || !resp_ok || (needs_helpers && !has_codec) {
                out.push_str(&format!(
                    "\n    # operation {} has a payload csilgen can't (de)serialize; handle it manually\n",
                    op.name
                ));
                continue;
            }
            let method_name = op.name.to_case(Case::Snake);
            // The wire op is the CSIL operation name verbatim (kebab-case as
            // written) so every language client reaches the same endpoint and the
            // transport never has to reverse a lossy case transform.
            let wire_method = &op.name;
            // A `null`-input op carries no request body, so the method takes no `req`
            // parameter and sends empty bytes as the payload.
            let has_input = !is_null_input(&op.input_type);
            let output_type = self.map_type_expression(&success)?;
            let def_kw = shape.def_kw();
            out.push('\n');
            if has_input {
                let input_type = self.map_type_expression(&op.input_type)?;
                out.push_str(&format!(
                    "    {def_kw} {method_name}(self, req: {input_type}) -> {output_type}:\n"
                ));
            } else {
                out.push_str(&format!(
                    "    {def_kw} {method_name}(self) -> {output_type}:\n"
                ));
            }
            if op.doc_comments.is_empty() {
                out.push_str(&format!("        \"\"\"{}\"\"\"\n", op.name));
            } else {
                out.push_str("        \"\"\"");
                for (i, line) in op.doc_comments.iter().enumerate() {
                    if i > 0 {
                        out.push_str("\n        ");
                    }
                    out.push_str(line);
                }
                out.push_str("\"\"\"\n");
            }
            let stem = op_codec_stem(spec, name, &op.name);
            // A null input sends empty bytes; a record reuses its `to_cbor`; any other
            // shape uses the op's per-op request encoder.
            let payload = if !has_input {
                "b\"\"".to_string()
            } else if is_record_ref(&op.input_type, records) {
                "req.to_cbor()".to_string()
            } else {
                format!("encode_{stem}_request(req)")
            };
            // Only the transport seam is awaited; the codec decode is synchronous.
            let await_kw = shape.await_kw();
            let call = if op.rpc_reply_arms().is_some() {
                // `resolve_rpc_reply` raises the declared error arm's refusal, and
                // rejects a missing or unknown variant, before the success decode.
                out.push_str(&format!(
                    "        variant, payload = {await_kw}self._transport.call_reply(\"{wire_service}\", \"{wire_method}\", {payload})\n"
                ));
                format!(
                    "resolve_rpc_reply(\"{wire_service}\", \"{wire_method}\", variant, payload)"
                )
            } else {
                format!(
                    "{await_kw}self._transport.call(\"{wire_service}\", \"{wire_method}\", {payload})"
                )
            };
            // A record success reuses its `from_cbor`; any other shape uses the op's
            // per-op response decoder.
            let decoded = if resp_record {
                format!("{output_type}.from_cbor({call})")
            } else {
                format!("decode_{stem}_response({call})")
            };
            out.push_str(&format!("        return {decoded}\n"));
        }
        out.push('\n');
        Ok(out)
    }

    /// Build one client module body for a sync/async `shape`: the prelude
    /// (`ServiceError` + the transport Protocol) followed by every service's typed
    /// client class. The `<SERVICE>_WIRE_IDS` table is data, not a sync/async
    /// symbol, so it is emitted only for the marker-free shape — that keeps the
    /// async twin from redefining a constant the sync sibling already exports into
    /// the shared package barrel.
    fn generate_client_body(
        &self,
        spec: &CsilSpecSerialized,
        records: &HashSet<String>,
        shape: ClientShape,
    ) -> Result<String> {
        // The client composes per-op codecs for non-record boundaries from the same
        // alias/union resolution the record codec uses, so the two agree on the wire.
        let aliases = codec_aliases(spec);
        let unions = coded_choice_names(spec);
        let mut body = String::new();
        let mut prelude_emitted = false;
        for rule in &spec.rules {
            if let CsilRuleType::ServiceDef(service) = &rule.rule_type {
                if !prelude_emitted {
                    let needs_reply = spec.rpc_operations().next().is_some();
                    body.push_str(&Self::generate_client_prelude(shape, needs_reply));
                    prelude_emitted = true;
                }
                body.push_str(
                    &self.generate_client_class(spec, rule, records, &aliases, &unions, shape)?,
                );
                if shape.marker.is_empty()
                    && let Some(wire_ids) = Self::generate_wire_ids(&rule.name, service)
                {
                    body.push_str(&wire_ids);
                }
            }
        }
        Ok(body)
    }

    /// Wrap a client body in the module banner + imports at the given filename. The
    /// sync `client.py` output is byte-identical to the pre-async layout; the async
    /// twin reuses the same wrapper so both files share one import shape.
    fn generate_client_module_file(
        &self,
        path: &str,
        body_code: String,
        has_codec: bool,
    ) -> Result<GeneratedFile> {
        let mut content = String::new();
        content.push_str("# Generated service clients from CSIL specification\n");
        content.push_str("# Do not edit this file manually\n\n");

        for import in &self.imports {
            content.push_str(import);
            content.push('\n');
        }
        // `typing.Literal` is imported only where a literal type is used, so other
        // modules keep their import lines.
        if body_code.contains("Literal[") {
            content.push_str("from typing import Literal\n");
        }
        content.push_str("from .types import *\n");
        // The client calls each record's `to_cbor`/`from_cbor`, which the codec
        // module binds onto the dataclasses on import, so the client imports it.
        if has_codec {
            content.push_str("from .codec import *\n");
        }

        content.push_str("\n\n");
        content.push_str(&body_code);

        Ok(GeneratedFile {
            path: path.to_string(),
            content,
        })
    }

    /// Emit the server-side handler ABC plus, when channel ops exist, a
    /// `route_<service>_channel` dispatcher and per-op outbound encoders.
    /// Reverse ops contribute only the outbound encoder (server pushes only).
    fn generate_service_artifacts(
        &self,
        name: &str,
        service: &CsilServiceDefinition,
    ) -> Result<String> {
        let handler_class = handler_class_name(name);
        let mut out = String::new();

        // Server-side handlers ABC: unidirectional ops return Output; <->
        // inbound is fire-and-forget. Reverse has no server inbound here.
        out.push_str(&format!("class {handler_class}(ABC):\n"));
        out.push_str(&format!(
            "    \"\"\"Server-side handlers for {name} service operations.\"\"\"\n"
        ));
        let server_inbound: Vec<&CsilServiceOperation> = service
            .operations
            .iter()
            .filter(|op| {
                matches!(
                    op.direction,
                    CsilServiceDirection::Unidirectional
                        | CsilServiceDirection::Bidirectional
                        | CsilServiceDirection::OneWay
                )
            })
            .collect();
        if server_inbound.is_empty() {
            // ABC must have a body; reverse-only services have nothing here.
            out.push_str("    pass\n");
        } else {
            for op in &server_inbound {
                let method_name = op.name.to_case(Case::Snake);
                // A `null`-input inbound op has no payload, so the handler takes
                // only `ctx` — no `req`/`msg` parameter to bind a missing body.
                let input_param = if is_null_input(&op.input_type) {
                    String::new()
                } else {
                    let input_type = self.map_type_expression(&op.input_type)?;
                    match op.direction {
                        CsilServiceDirection::Bidirectional | CsilServiceDirection::OneWay => {
                            format!("msg: {input_type}, ")
                        }
                        _ => format!("req: {input_type}, "),
                    }
                };
                out.push('\n');
                out.push_str("    @abstractmethod\n");
                match op.direction {
                    CsilServiceDirection::Unidirectional => {
                        let output_type = self.map_type_expression(op.success_output())?;
                        out.push_str(&format!(
                            "    def {method_name}(self, {input_param}ctx: dict) -> {output_type}:\n"
                        ));
                    }
                    CsilServiceDirection::Bidirectional | CsilServiceDirection::OneWay => {
                        // Fire-and-forget channel inbound: the implementer's
                        // connection plumbing pulls a frame, the router decodes
                        // it, and this method handles it.
                        out.push_str(&format!(
                            "    def {method_name}(self, {input_param}ctx: dict) -> None:\n"
                        ));
                    }
                    CsilServiceDirection::Reverse => unreachable!(),
                }
                if op.doc_comments.is_empty() {
                    out.push_str(&format!("        \"\"\"{}\"\"\"\n", op.name));
                } else {
                    out.push_str("        \"\"\"");
                    for (i, line) in op.doc_comments.iter().enumerate() {
                        if i > 0 {
                            out.push_str("\n        ");
                        }
                        out.push_str(line);
                    }
                    out.push_str("\"\"\"\n");
                }
                out.push_str("        ...\n");
            }
        }
        out.push('\n');

        if Self::service_has_channel_ops(service) {
            // Channel router: only <-> dispatches inbound on the server side.
            let route_fn = format!("route_{}_channel", name.to_case(Case::Snake));
            let bidi_ops: Vec<&CsilServiceOperation> = service
                .operations
                .iter()
                .filter(|op| {
                    matches!(
                        op.direction,
                        CsilServiceDirection::Bidirectional | CsilServiceDirection::OneWay
                    )
                })
                .collect();

            out.push_str(&format!(
                "def {route_fn}(handlers: {handler_class}, codec: Codec, method: str, data: bytes, ctx: dict) -> None:\n"
            ));
            out.push_str(&format!(
                "    \"\"\"Decode one inbound channel frame for {name} and dispatch.\n\n\
                 \x20   The implementer feeds frames pulled off its connection here; this\n\
                 \x20   function never touches the wire.\n\
                 \x20   \"\"\"\n"
            ));
            if bidi_ops.is_empty() {
                // A reverse-only service still gets a router so consumers can
                // always call it, but any incoming method is a protocol error.
                out.push_str("    raise ServiceError(404, f\"unknown channel {method}\")\n\n");
            } else {
                for op in &bidi_ops {
                    // The verbose-profile wire key is the CSIL operation name
                    // verbatim (docs/cbor-wire-contract.md "RPC call naming").
                    let wire = &op.name;
                    let method_name = op.name.to_case(Case::Snake);
                    out.push_str(&format!("    if method == \"{wire}\":\n"));
                    // A `null`-input channel op carries no body to decode, so the
                    // router dispatches with `ctx` alone.
                    if is_null_input(&op.input_type) {
                        out.push_str(&format!("        handlers.{method_name}(ctx)\n"));
                    } else {
                        let input_type = self.map_type_expression(&op.input_type)?;
                        out.push_str(&format!("        msg = codec.decode(data, {input_type})\n"));
                        out.push_str(&format!("        handlers.{method_name}(msg, ctx)\n"));
                    }
                    out.push_str("        return\n");
                }
                out.push_str("    raise ServiceError(404, f\"unknown channel {method}\")\n\n");
            }

            // Compact-profile twin, emitted only for wire-id-bearing services so
            // wire-id-free specs stay byte-identical. It dispatches on the
            // operation ordinal instead of the wire method name; the profile is
            // negotiated on the wire (never declared in CSIL), so a host keeps
            // both routers and calls whichever the peer selected.
            if service.wire_id.is_some() {
                let route_fn = format!("route_{}_channel_compact", name.to_case(Case::Snake));
                out.push_str(&format!(
                    "def {route_fn}(handlers: {handler_class}, codec: Codec, op: int, data: bytes, ctx: dict) -> None:\n"
                ));
                out.push_str(&format!(
                    "    \"\"\"Decode one inbound channel frame for {name} by its @wire-id\n\n\
                     \x20   ordinal (compact transport profile) and dispatch. The verbose-profile\n\
                     \x20   twin is route_{}_channel; the host calls whichever matches the\n\
                     \x20   profile negotiated on the wire.\n\
                     \x20   \"\"\"\n",
                    name.to_case(Case::Snake)
                ));
                for op in &bidi_ops {
                    // The all-or-nothing wire-id rule (enforced by the validator)
                    // means a bidirectional op on a wire-id-bearing service always
                    // has an ordinal.
                    let Some(op_id) = op.wire_id else {
                        continue;
                    };
                    let method_name = op.name.to_case(Case::Snake);
                    out.push_str(&format!("    if op == {op_id}:\n"));
                    if is_null_input(&op.input_type) {
                        out.push_str(&format!("        handlers.{method_name}(ctx)\n"));
                    } else {
                        let input_type = self.map_type_expression(&op.input_type)?;
                        out.push_str(&format!("        msg = codec.decode(data, {input_type})\n"));
                        out.push_str(&format!("        handlers.{method_name}(msg, ctx)\n"));
                    }
                    out.push_str("        return\n");
                }
                out.push_str("    raise ServiceError(404, f\"unknown channel ordinal {op}\")\n\n");
            }

            // Outbound encoders for <-> and <- (server pushes Output to client).
            for op in &service.operations {
                if !matches!(
                    op.direction,
                    CsilServiceDirection::Bidirectional | CsilServiceDirection::Reverse
                ) {
                    continue;
                }
                let method_name = op.name.to_case(Case::Snake);
                let output_type = self.map_type_expression(op.success_output())?;
                // The event name pushed on the verbose wire is the CSIL operation
                // name verbatim, matching what the routers key on.
                let wire = &op.name;
                let fn_name = format!("encode_{}_{}", name.to_case(Case::Snake), method_name);
                out.push_str(&format!(
                    "def {fn_name}(codec: Codec, msg: {output_type}) -> Tuple[str, bytes]:\n"
                ));
                out.push_str(&format!(
                    "    \"\"\"Encode a `{wire}` message the server pushes to a peer.\n\n\
                     \x20   Returns (method, bytes) for the implementer to frame on its connection.\n\
                     \x20   \"\"\"\n"
                ));
                out.push_str(&format!("    return (\"{wire}\", codec.encode(msg))\n\n"));
            }
        }

        Ok(out)
    }

    fn map_type_expression(&self, type_expr: &CsilTypeExpression) -> Result<String> {
        if matches!(type_expr, CsilTypeExpression::Literal(_))
            && let Some(literal) = python_literal_type(std::slice::from_ref(type_expr))
        {
            return Ok(literal);
        }
        match type_expr {
            CsilTypeExpression::Builtin(name) => self.map_builtin_type(name),
            CsilTypeExpression::Reference(name) => Ok(name.to_case(Case::Pascal)),
            CsilTypeExpression::Array {
                element_type,
                occurrence,
            } => {
                let element = self.map_type_expression(element_type)?;
                match occurrence {
                    Some(CsilOccurrence::Optional) => Ok(format!("Optional[List[{element}]]")),
                    _ => Ok(format!("List[{element}]")),
                }
            }
            CsilTypeExpression::Map {
                key,
                value,
                occurrence,
            } => {
                let key_type = self.map_type_expression(key)?;
                let value_type = self.map_type_expression(value)?;
                match occurrence {
                    Some(CsilOccurrence::Optional) => {
                        Ok(format!("Optional[Dict[{key_type}, {value_type}]]"))
                    }
                    _ => Ok(format!("Dict[{key_type}, {value_type}]")),
                }
            }
            CsilTypeExpression::Group(_group) => Ok("Dict[str, Any]".to_string()),
            // A fixed-shape array maps to a positional `Tuple[...]`. Any key on a
            // keyed entry (`[tag: text, value: any]`) is positional metadata on
            // the wire, so only the entry value types matter for the Python type.
            // An optional entry keeps its position but becomes `Optional[...]`.
            CsilTypeExpression::Tuple(group) => {
                if group.entries.is_empty() {
                    return Ok("Tuple".to_string());
                }
                let parts: Result<Vec<String>> = group
                    .entries
                    .iter()
                    .map(|entry| {
                        let mapped = self.map_type_expression(&entry.value_type)?;
                        if matches!(entry.occurrence, Some(CsilOccurrence::Optional)) {
                            Ok(format!("Optional[{mapped}]"))
                        } else {
                            Ok(mapped)
                        }
                    })
                    .collect();
                Ok(format!("Tuple[{}]", parts?.join(", ")))
            }
            CsilTypeExpression::Choice(choices) => {
                if let Some(literal) = python_literal_type(choices) {
                    return Ok(literal);
                }
                let choice_types: Result<Vec<String>> = choices
                    .iter()
                    .map(|choice| self.map_type_expression(choice))
                    .collect();
                let choice_types = choice_types?;
                Ok(format!("Union[{}]", choice_types.join(", ")))
            }
            CsilTypeExpression::Literal(literal) => match literal {
                CsilLiteralValue::Integer(_) => Ok("int".to_string()),
                CsilLiteralValue::Float(_) => Ok("float".to_string()),
                CsilLiteralValue::Text(_) => Ok("str".to_string()),
                CsilLiteralValue::Bytes(_) => Ok("bytes".to_string()),
                CsilLiteralValue::Bool(_) => Ok("bool".to_string()),
                CsilLiteralValue::Null => Ok("None".to_string()),
                CsilLiteralValue::Array(_) => Ok("List[Any]".to_string()),
            },
            CsilTypeExpression::Range { .. } => Ok("int".to_string()),
            CsilTypeExpression::Socket(_) => Ok("Any".to_string()),
            CsilTypeExpression::Plug(_) => Ok("Any".to_string()),
            CsilTypeExpression::Constrained { base_type, .. } => {
                // For constrained types, use the base type
                self.map_type_expression(base_type)
            }
        }
    }

    fn map_builtin_type(&self, builtin: &str) -> Result<String> {
        let python_type = match builtin {
            "int" | "uint" | "nint" => "int",
            "float" | "double" | "float16" | "float32" | "float64" => "float",
            "text" | "tstr" => "str",
            "bytes" | "bstr" => "bytes",
            "bool" | "true" | "false" => "bool",
            "undefined" => "None",
            "date" => "csil_date",
            // tag-0 RFC3339 timestamp: a tz-aware UTC `datetime`. The `datetime`
            // import is added by `collect_special_imports` only when used.
            // tag-1 epoch seconds: the same in-memory type as `timestamp`.
            "timestamp" | "cddl_time" => "datetime",
            // tag-4 exact decimal: Python has an exact base-10 type in the
            // stdlib, so it always maps to `decimal.Decimal` and emits no
            // `CsilDecimal` helper — the `decimal_mapping` option is a no-op here.
            "decimal" => "Decimal",
            "null" | "nil" => "None",
            "any" => "Any",
            _ => {
                return Err(CsilgenError::GenerationError(format!(
                    "Unknown builtin type: {builtin}"
                )));
            }
        };
        Ok(python_type.to_string())
    }

    fn generate_types_file(&self, types_code: String) -> Result<GeneratedFile> {
        let mut content = String::new();

        content.push_str("# Generated types from CSIL specification\n");
        content.push_str("# Do not edit this file manually\n");
        // The wire contract requires `timestamp` to be tag-0 RFC3339 in UTC, so
        // the in-memory `datetime` must be tz-aware UTC before encoding.
        if self.imports.contains("from datetime import datetime") {
            content.push_str(
                "# NOTE: `timestamp` (CBOR tag 0) and `cddl_time` (CBOR tag 1) fields are tz-aware `datetime` values in UTC.\n",
            );
        }
        content.push('\n');

        for import in &self.imports {
            content.push_str(import);
            content.push('\n');
        }
        // `typing.Literal` is imported only where a literal type is used, so other
        // modules keep their import lines.
        if types_code.contains("Literal[") {
            content.push_str("from typing import Literal\n");
        }

        content.push_str("\n\n");
        // Each JSON helper is emitted only when a `to_dict`/`from_dict` calls it, so a
        // spec of plain scalars keeps its types module unchanged.
        for (name, helper) in JSON_HELPERS_PYTHON {
            if types_code.contains(&format!("{name}(")) {
                content.push_str(helper);
                content.push_str("\n\n");
            }
        }
        content.push_str(&types_code);

        Ok(GeneratedFile {
            path: "types.py".to_string(),
            content,
        })
    }

    fn generate_module_file(
        &self,
        body_code: String,
        want_client: bool,
        has_codec: bool,
    ) -> Result<GeneratedFile> {
        let (path, banner) = if want_client {
            (
                "client.py",
                "# Generated service clients from CSIL specification\n",
            )
        } else {
            (
                "services.py",
                "# Generated service handlers from CSIL specification\n",
            )
        };

        let mut content = String::new();
        content.push_str(banner);
        content.push_str("# Do not edit this file manually\n\n");

        for import in &self.imports {
            content.push_str(import);
            content.push('\n');
        }
        // `typing.Literal` is imported only where a literal type is used, so other
        // modules keep their import lines.
        if body_code.contains("Literal[") {
            content.push_str("from typing import Literal\n");
        }
        content.push_str("from .types import *\n");
        // The client calls each record's `to_cbor`/`from_cbor`, which the codec module
        // binds onto the dataclasses on import, so the client must import the codec.
        if want_client && has_codec {
            content.push_str("from .codec import *\n");
        }

        content.push_str("\n\n");
        content.push_str(&body_code);

        Ok(GeneratedFile {
            path: path.to_string(),
            content,
        })
    }

    fn generate_init_file(
        &self,
        files: &[GeneratedFile],
        spec: &CsilSpecSerialized,
    ) -> Result<GeneratedFile> {
        let mut content = String::new();

        content.push_str("# Generated package init from CSIL specification\n");
        content.push_str("# Do not edit this file manually\n\n");

        let mut exports = Vec::new();

        for file in files {
            if file.path == "types.py" {
                content.push_str("from .types import *\n");
                exports.push("types");
            } else if file.path == "codec.py" {
                content.push_str("from .codec import *\n");
                exports.push("codec");
            } else if file.path == "services.py" {
                content.push_str("from .services import *\n");
                exports.push("services");
            } else if file.path == "client.py" {
                content.push_str("from .client import *\n");
                exports.push("client");
            } else if file.path == "client_async.py" {
                // The async twin's symbols carry an `Async` marker (`AsyncTransport`,
                // `<Base>AsyncClient`), so star-importing it beside the sync client
                // adds the async surface without shadowing the blocking one.
                content.push_str("from .client_async import *\n");
                exports.push("client_async");
            }
        }

        // services.py / client.py emit a framework `ServiceError(Exception)`; if the
        // spec ALSO declares a `ServiceError` record, the wildcard imports above bind
        // the exception at the package root and shadow the codec-bearing data type.
        // Re-export the dataclass last so `from <pkg> import ServiceError` resolves to
        // the record (the exception stays reachable via `.services` for internal use).
        if exports.contains(&"types")
            && spec.rules.iter().any(|r| {
                r.name.to_case(Case::Pascal) == "ServiceError"
                    && matches!(
                        r.rule_type,
                        CsilRuleType::GroupDef(_)
                            | CsilRuleType::TypeDef(CsilTypeExpression::Group(_))
                    )
            })
        {
            content.push_str(
                "\n# A spec-defined `ServiceError` record shadows the framework exception.\nfrom .types import ServiceError\n",
            );
        }

        if !exports.is_empty() {
            content.push_str(&format!(
                "\n__all__ = [{}]\n",
                exports
                    .iter()
                    .map(|e| format!("\"{e}\""))
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        }

        Ok(GeneratedFile {
            path: "__init__.py".to_string(),
            content,
        })
    }
}

// ---------------------------------------------------------------------------
// Codec (codec.py)
// ---------------------------------------------------------------------------
//
// C/Zig/OCaml/Dart/Swift have no reflection-driven CBOR ecosystem, so their
// generators emit a per-type codec. Python *could* lean on a third-party CBOR
// library, but a self-contained codec keeps the generated package dependency-free
// and pins the exact wire bytes (canonical map key order, byte strings as major
// type 2, tag-0 timestamps, tag-4 decimals) the cross-language contract requires.

/// The function-name suffix for a record's generated codec helpers. The CSIL rule
/// name snake-cases the same way the dataclass field/attribute names do, so a
/// reference to a record resolves to the same `_encode_<suffix>_value` everywhere.
/// The rules in an order where each rule comes after the rules it refers to, else in
/// spec order. `types.py` evaluates a `Union[...]` alias, a pre-3.14 annotation and a
/// default at import, so a name the hoists append after its user must be defined
/// first. A reference cycle keeps spec order inside the cycle.
fn dependency_order(spec: &CsilSpecSerialized) -> Vec<&csilgen_common::CsilRule> {
    fn refs_ty(ty: &CsilTypeExpression, out: &mut Vec<String>) {
        match ty {
            CsilTypeExpression::Reference(name) => out.push(name.clone()),
            CsilTypeExpression::Array { element_type, .. } => refs_ty(element_type, out),
            CsilTypeExpression::Map { key, value, .. } => {
                refs_ty(key, out);
                refs_ty(value, out);
            }
            CsilTypeExpression::Group(group) | CsilTypeExpression::Tuple(group) => {
                refs_group(group, out)
            }
            CsilTypeExpression::Choice(arms) => arms.iter().for_each(|arm| refs_ty(arm, out)),
            CsilTypeExpression::Constrained { base_type, .. } => refs_ty(base_type, out),
            _ => {}
        }
    }
    fn refs_group(group: &CsilGroupExpression, out: &mut Vec<String>) {
        for entry in &group.entries {
            if let Some(CsilGroupKey::Type(key)) = &entry.key {
                refs_ty(key, out);
            }
            refs_ty(&entry.value_type, out);
        }
    }
    fn visit<'a>(
        index: usize,
        spec: &'a CsilSpecSerialized,
        by_name: &HashMap<&str, usize>,
        seen: &mut [bool],
        out: &mut Vec<&'a csilgen_common::CsilRule>,
    ) {
        if seen[index] {
            return;
        }
        seen[index] = true;
        let rule = &spec.rules[index];
        let mut refs = Vec::new();
        match &rule.rule_type {
            CsilRuleType::TypeDef(ty) => refs_ty(ty, &mut refs),
            CsilRuleType::GroupDef(group) => refs_group(group, &mut refs),
            CsilRuleType::TypeChoice(arms) => arms.iter().for_each(|arm| refs_ty(arm, &mut refs)),
            CsilRuleType::GroupChoice(groups) => {
                groups.iter().for_each(|group| refs_group(group, &mut refs))
            }
            CsilRuleType::ServiceDef(_) => {}
        }
        for name in refs {
            if let Some(&dep) = by_name.get(name.as_str()) {
                visit(dep, spec, by_name, seen, out);
            }
        }
        out.push(rule);
    }
    let by_name: HashMap<&str, usize> = spec
        .rules
        .iter()
        .enumerate()
        .map(|(i, rule)| (rule.name.as_str(), i))
        .collect();
    let mut seen = vec![false; spec.rules.len()];
    let mut out = Vec::with_capacity(spec.rules.len());
    for index in 0..spec.rules.len() {
        visit(index, spec, &by_name, &mut seen, &mut out);
    }
    out
}

/// `Literal[...]` for a choice of text, int or bool literals, so a type
/// checker and a sample builder see the declared values. `None` for any other
/// choice: `typing.Literal` takes no float, and bytes, `None` and array literals
/// keep their plain types.
fn python_literal_type(arms: &[CsilTypeExpression]) -> Option<String> {
    if arms.is_empty() || !all_literal(arms) {
        return None;
    }
    let mut members: Vec<String> = Vec::new();
    for arm in arms {
        let literal = choice_arm_literal(arm)?;
        if !matches!(
            literal,
            CsilLiteralValue::Text(_) | CsilLiteralValue::Integer(_) | CsilLiteralValue::Bool(_)
        ) {
            return None;
        }
        let rendered = csil_literal_to_python_str(literal);
        if !members.contains(&rendered) {
            members.push(rendered);
        }
    }
    Some(format!("Literal[{}]", members.join(", ")))
}

/// The value a field typed as one literal always holds, so the dataclass can
/// default to it and a default-built record encodes.
fn single_literal_default(entry: &CsilGroupEntry) -> Option<String> {
    match unwrap_constrained(&entry.value_type) {
        CsilTypeExpression::Literal(literal) if !matches!(literal, CsilLiteralValue::Array(_)) => {
            Some(csil_literal_to_python_str(literal))
        }
        _ => None,
    }
}

fn record_suffix(name: &str) -> String {
    name.to_case(Case::Snake)
}

/// The set of record rule suffixes — the rules whose CBOR form is a map and which
/// therefore get a generated `to_cbor`/`from_cbor`. A `Name = { ... }` TypeDef is a
/// record just like a bare GroupDef.
fn python_record_names(spec: &CsilSpecSerialized) -> HashSet<String> {
    spec.rules
        .iter()
        .filter_map(|r| match &r.rule_type {
            CsilRuleType::GroupDef(_) => Some(record_suffix(&r.name)),
            CsilRuleType::TypeDef(CsilTypeExpression::Group(_)) => Some(record_suffix(&r.name)),
            _ => None,
        })
        .collect()
}

/// Whether a type expression is a reference to a record the codec covers, so the
/// client can call the record's own `to_cbor`/`from_cbor` rather than the
/// value-tree helpers.
fn is_record_ref(type_expr: &CsilTypeExpression, records: &HashSet<String>) -> bool {
    matches!(type_expr, CsilTypeExpression::Reference(name) if records.contains(&record_suffix(name)))
}

/// Whether `py_enc_value`/`py_dec_value` model an op-boundary type faithfully, so a
/// per-op codec helper is correct rather than silently lossy. Records, scalars,
/// transparent aliases, unions, arrays, maps, and tuples all resolve to real codec
/// building blocks. An inline multi-variant choice carries no wire discriminator and
/// an unmodeled reference has no codec, so those two keep the skip-with-note path.
fn py_op_boundary_expressible(
    ty: &CsilTypeExpression,
    records: &HashSet<String>,
    aliases: &HashMap<String, CsilTypeExpression>,
    unions: &HashSet<String>,
) -> bool {
    match unwrap_constrained(ty) {
        CsilTypeExpression::Builtin(_) => true,
        CsilTypeExpression::Reference(name) => {
            let suffix = record_suffix(name);
            records.contains(&suffix) || aliases.contains_key(&suffix) || unions.contains(&suffix)
        }
        CsilTypeExpression::Array { element_type, .. } => {
            py_op_boundary_expressible(element_type, records, aliases, unions)
        }
        CsilTypeExpression::Map { key, value, .. } => {
            py_op_boundary_expressible(key, records, aliases, unions)
                && py_op_boundary_expressible(value, records, aliases, unions)
        }
        CsilTypeExpression::Tuple(_) => true,
        _ => false,
    }
}

/// The `<base>_<method>` snake stem shared by an op's per-op codec helpers and the
/// client method that calls them, so the two never drift.
fn op_codec_stem(spec: &CsilSpecSerialized, service_name: &str, op_name: &str) -> String {
    let base = service_base(spec, service_name);
    format!(
        "{}_{}",
        base.to_case(Case::Snake),
        op_name.to_case(Case::Snake)
    )
}

/// One `encode_<helper>`/`decode_<helper>` byte-level pair built over the same value
/// builders the record codec uses for fields, so an arbitrary op-boundary shape gets
/// the same wire seam a record type has. The names carry no leading underscore so the
/// client's `from .codec import *` can call them directly.
fn emit_op_codec_pair(
    helper: &str,
    ty: &CsilTypeExpression,
    records: &HashSet<String>,
    aliases: &HashMap<String, CsilTypeExpression>,
    unions: &HashSet<String>,
    enums: &HashSet<String>,
) -> String {
    let enc = py_enc_value(ty, "csil_value", records, aliases, unions);
    let dec = py_dec_value(ty, "csil_tree", records, aliases, unions, enums);
    format!(
        "def encode_{helper}(csil_value) -> bytes:\n    return _csil_encode_tree(lambda: {enc})\n\n\n\
         def decode_{helper}(data: bytes):\n    csil_tree = cbor_decode(data)\n    return {dec}\n\n\n"
    )
}

/// Per-op byte helpers for the non-record op boundaries the record-only client filter
/// used to drop: scalar-id requests and bare-array / map / scalar responses. A record
/// boundary keeps its dataclass `to_cbor`/`from_cbor` and gets no per-op helper, so a
/// record-only spec's codec is byte-identical to before.
fn emit_op_codecs(
    spec: &CsilSpecSerialized,
    records: &HashSet<String>,
    aliases: &HashMap<String, CsilTypeExpression>,
    unions: &HashSet<String>,
    enums: &HashSet<String>,
) -> String {
    let mut out = String::new();
    for rule in &spec.rules {
        let CsilRuleType::ServiceDef(service) = &rule.rule_type else {
            continue;
        };
        for op in &service.operations {
            if !matches!(op.direction, CsilServiceDirection::Unidirectional) {
                continue;
            }
            let success = python_success_type(op.success_output());
            let null_input = is_null_input(&op.input_type);
            let req_ok =
                null_input || py_op_boundary_expressible(&op.input_type, records, aliases, unions);
            if !req_ok || !py_op_boundary_expressible(&success, records, aliases, unions) {
                continue;
            }
            let stem = op_codec_stem(spec, &rule.name, &op.name);
            if !null_input && !is_record_ref(&op.input_type, records) {
                out.push_str(&emit_op_codec_pair(
                    &format!("{stem}_request"),
                    &op.input_type,
                    records,
                    aliases,
                    unions,
                    enums,
                ));
            }
            if !is_record_ref(&success, records) {
                out.push_str(&emit_op_codec_pair(
                    &format!("{stem}_response"),
                    &success,
                    records,
                    aliases,
                    unions,
                    enums,
                ));
            }
        }
    }
    out
}

/// The verbatim CBOR map key for an entry (the raw bare/text-literal name, or the
/// referenced type's name for a keyless spread), or `None` for a typed-key entry —
/// kept in lockstep with `entry_field_name` so the attribute and the wire key agree.
fn entry_wire_key(entry: &CsilGroupEntry) -> Option<String> {
    match &entry.key {
        Some(CsilGroupKey::Bare(name)) => Some(name.clone()),
        Some(CsilGroupKey::Literal(CsilLiteralValue::Text(name))) => Some(name.clone()),
        Some(_) => None,
        None => match &entry.value_type {
            CsilTypeExpression::Reference(name) | CsilTypeExpression::Builtin(name) => {
                Some(name.clone())
            }
            _ => None,
        },
    }
}

/// The CBOR encoding of a text key (major type 3 head + bytes). Comparing these byte
/// vectors lexicographically is RFC 8949 §4.2.1 canonical key ordering, computed once
/// at generation time so the emitted map is canonical without a runtime sort.
fn cbor_text_key_bytes(name: &str) -> Vec<u8> {
    let bytes = name.as_bytes();
    let n = bytes.len() as u64;
    let mt = 3u8 << 5;
    let mut head = Vec::new();
    if n < 24 {
        head.push(mt | n as u8);
    } else if n < 0x100 {
        head.push(mt | 24);
        head.push(n as u8);
    } else {
        head.push(mt | 25);
        head.extend_from_slice(&(n as u16).to_be_bytes());
    }
    head.extend_from_slice(bytes);
    head
}

fn unwrap_constrained(type_expr: &CsilTypeExpression) -> &CsilTypeExpression {
    match type_expr {
        CsilTypeExpression::Constrained { base_type, .. } => base_type,
        other => other,
    }
}

/// Whether a value of this type is its own CBOR value-tree node already (the encode
/// and decode are the identity), so a `[..]`/`{..}` comprehension would be pointless.
/// Scalars are identity; `timestamp`/`decimal` (tagged) and record references are not.
fn is_identity_type(
    type_expr: &CsilTypeExpression,
    records: &HashSet<String>,
    aliases: &HashMap<String, CsilTypeExpression>,
) -> bool {
    match unwrap_constrained(type_expr) {
        CsilTypeExpression::Builtin(name) => matches!(
            name.as_str(),
            "int"
                | "uint"
                | "nint"
                | "float"
                | "double"
                | "float16"
                | "float32"
                | "float64"
                | "text"
                | "tstr"
                | "bytes"
                | "bstr"
                | "bool"
                | "any"
        ),
        // A reference to a generated record always needs a transform. A transparent
        // alias is identity only when its underlying type is — `StringInt64Map =
        // dict[str, int]` stays identity, but `M = {* text => SomeRecord}` does not, so
        // an alias-typed field (or a container of one) still recurses into the record.
        CsilTypeExpression::Reference(name) => {
            let suffix = record_suffix(name);
            if records.contains(&suffix) {
                false
            } else if let Some(underlying) = aliases.get(&suffix) {
                is_identity_type(underlying, records, aliases)
            } else {
                true
            }
        }
        CsilTypeExpression::Array { element_type, .. } => {
            is_identity_type(element_type, records, aliases)
        }
        // A dynamic map is never the identity: the encoder marks it for canonical key
        // order and the decoder checks that order.
        _ => false,
    }
}

/// A Python expression building the CBOR value tree for `expr` (a typed value). The
/// value tree is native Python (int/float/bool/None/str/bytes/list/dict) plus
/// `CborTag`, so a scalar field is the identity and only tagged/record/container
/// shapes carry a transform.
fn py_enc_value(
    type_expr: &CsilTypeExpression,
    expr: &str,
    records: &HashSet<String>,
    aliases: &HashMap<String, CsilTypeExpression>,
    unions: &HashSet<String>,
) -> String {
    match unwrap_constrained(type_expr) {
        CsilTypeExpression::Builtin(name) => match name.as_str() {
            "date" => format!("CborTag(1004, _csil_date_to_text({expr}))"),
            "timestamp" => format!("CborTag(0, _csil_ts_to_text({expr}))"),
            "cddl_time" => format!("_csil_epoch_to_tree({expr})"),
            "decimal" => format!("CborTag(4, _csil_decimal_to_pair({expr}))"),
            "null" | "nil" | "undefined" => "None".to_string(),
            _ => expr.to_string(),
        },
        CsilTypeExpression::Reference(name) => {
            let suffix = record_suffix(name);
            // Records and unions both have a generated `_encode_<suffix>_value` helper
            // (a record map codec, or a union tagged-sum codec).
            if records.contains(&suffix)
                || unions.contains(&suffix)
                || matches!(aliases.get(&suffix), Some(CsilTypeExpression::Choice(arms)) if csilgen_common::is_text_enum(arms))
            {
                format!("_encode_{suffix}_value({expr})")
            } else if let Some(underlying) = aliases.get(&suffix) {
                // A transparent alias has no codec of its own; encode its underlying
                // type. A scalar/structural alias resolves to the identity, but a
                // map/array-of-record alias recurses into the record helper rather
                // than passing the dataclass instances through raw (the regression).
                py_enc_value(underlying, expr, records, aliases, unions)
            } else {
                expr.to_string()
            }
        }
        CsilTypeExpression::Array { element_type, .. } => {
            if is_identity_type(element_type, records, aliases) {
                expr.to_string()
            } else {
                let inner = py_enc_value(element_type, "csil_e", records, aliases, unions);
                format!("[{inner} for csil_e in {expr}]")
            }
        }
        CsilTypeExpression::Map { key, value, .. } => {
            if is_identity_type(key, records, aliases) && is_identity_type(value, records, aliases)
            {
                format!("_CsilDynMap({expr})")
            } else {
                let ek = py_enc_value(key, "csil_k", records, aliases, unions);
                let ev = py_enc_value(value, "csil_v", records, aliases, unions);
                format!("_CsilDynMap({{{ek}: {ev} for csil_k, csil_v in {expr}.items()}})")
            }
        }
        // A fixed-shape tuple encodes positionally into a list; an absent optional
        // element stays None (encoded as null) so the array length is fixed.
        CsilTypeExpression::Tuple(group) => {
            let arity = group.entries.len();
            let checked = format!("_csil_enc_tuple({expr}, {arity})");
            let mut parts = Vec::with_capacity(arity);
            for (i, entry) in group.entries.iter().enumerate() {
                let elem = format!("{checked}[{i}]");
                let enc = py_enc_value(&entry.value_type, &elem, records, aliases, unions);
                if matches!(entry.occurrence, Some(CsilOccurrence::Optional)) {
                    parts.push(format!("(None if {elem} is None else {enc})"));
                } else {
                    parts.push(enc);
                }
            }
            format!("[{}]", parts.join(", "))
        }
        // A literal-typed union variant re-emits its own declared value rather than
        // the passed-in expression, so the wire byte is the canonical literal even
        // if a caller somehow got here with something merely `==`-equal to it.
        CsilTypeExpression::Literal(lit) => {
            format!(
                "_csil_enc_literal({expr}, {})",
                csil_literal_to_python_str(lit)
            )
        }
        // An inline (anonymous) choice — a record field, array element, map value,
        // or tuple element typed directly as `a / b / c` rather than through a
        // named rule — gets exactly the wire shape a reference to an equivalent
        // named choice would: an all-literal choice is an enum (bare identity
        // wire, matching a named enum's encode), and a choice with at least one
        // non-literal arm is a union (tagged sum via the generic
        // `_csil_encode_choice` runtime helper, built from the same
        // classification `emit_union_codec` uses for a named union).
        CsilTypeExpression::Choice(choices) => {
            if all_literal(choices) {
                let members: Vec<String> = choices
                    .iter()
                    .filter_map(choice_arm_literal)
                    .map(csil_literal_to_python_str)
                    .collect();
                let trailing = if members.len() == 1 { "," } else { "" };
                format!("_csil_enc_enum({expr}, ({}{trailing}))", members.join(", "))
            } else {
                py_choice_enc_call(choices, expr, records, aliases, unions)
            }
        }
        // An opaque value is carried as its value tree.
        _ => expr.to_string(),
    }
}

/// A Python expression reconstructing the typed value from `expr` (a CBOR value tree
/// node), validating the tree node's runtime type against the CSIL declaration at
/// every step — the decode inverse of `py_enc_value`, but never trusting. `unions`
/// covers payload-carrying choices (`_decode_<suffix>_value` returns `[idx, value]`
/// reconstructed); `enums` covers all-literal choices (`_decode_<suffix>_value`
/// validates the bare scalar against the literal set). A CBOR value whose major type
/// doesn't match raises `CsilDecodeError` (see `_csil_expect_*` in
/// `CBOR_RUNTIME_PYTHON`) rather than silently handing back a mistyped Python value —
/// this is the fix for the bytes/text confusion described in
/// docs/csilgen-requests/python-codec-decode-skips-type-validation.md.
fn py_dec_value(
    type_expr: &CsilTypeExpression,
    expr: &str,
    records: &HashSet<String>,
    aliases: &HashMap<String, CsilTypeExpression>,
    unions: &HashSet<String>,
    enums: &HashSet<String>,
) -> String {
    match unwrap_constrained(type_expr) {
        CsilTypeExpression::Builtin(name) => match name.as_str() {
            "date" => format!("_csil_date_from_tree({expr})"),
            "timestamp" => format!("_csil_ts_from_tree({expr})"),
            "cddl_time" => format!("_csil_epoch_from_tree({expr})"),
            "decimal" => format!("_csil_decimal_from_tree({expr})"),
            "null" | "nil" | "undefined" => "None".to_string(),
            "int" | "nint" => format!("_csil_expect_int({expr})"),
            "uint" => format!("_csil_expect_uint({expr})"),
            "float" | "float16" | "float32" | "float64" | "double" => {
                format!("_csil_expect_float({expr})")
            }
            "bool" => format!("_csil_expect_bool({expr})"),
            "text" | "tstr" => format!("_csil_expect_text({expr})"),
            "bytes" | "bstr" => format!("_csil_expect_bytes({expr})"),
            // "any" (and any other opaque builtin) carries the value tree through
            // unchecked by design — there is no declared shape to validate against.
            _ => expr.to_string(),
        },
        CsilTypeExpression::Reference(name) => {
            let suffix = record_suffix(name);
            if records.contains(&suffix) || unions.contains(&suffix) || enums.contains(&suffix) {
                format!("_decode_{suffix}_value({expr})")
            } else if let Some(underlying) = aliases.get(&suffix) {
                // The inverse of the encode: resolve a transparent alias to its
                // underlying type so a map/array-of-record alias reconstructs the
                // record rather than leaving raw value-tree dicts in place.
                py_dec_value(underlying, expr, records, aliases, unions, enums)
            } else {
                expr.to_string()
            }
        }
        // Every element is re-validated against `element_type`, so a wrong-typed
        // element (e.g. one text entry in a `[* bytes]` array) is rejected even
        // though the array's own shape (a CBOR array at all) is checked too.
        CsilTypeExpression::Array { element_type, .. } => {
            let inner = py_dec_value(element_type, "csil_e", records, aliases, unions, enums);
            format!("[{inner} for csil_e in _csil_expect_array({expr})]")
        }
        CsilTypeExpression::Map { key, value, .. } => {
            let dk = py_dec_value(key, "csil_k", records, aliases, unions, enums);
            let dv = py_dec_value(value, "csil_v", records, aliases, unions, enums);
            format!("{{{dk}: {dv} for csil_k, csil_v in _csil_expect_dyn_map({expr}).items()}}")
        }
        // Reconstruct a fixed-shape tuple positionally from the decoded array, after
        // confirming it actually is an array of the declared arity.
        CsilTypeExpression::Tuple(group) => {
            let arity = group.entries.len();
            let checked = format!("_csil_expect_tuple_array({expr}, {arity})");
            let mut parts = Vec::with_capacity(group.entries.len());
            for (i, entry) in group.entries.iter().enumerate() {
                let elem = format!("{checked}[{i}]");
                let dec = py_dec_value(&entry.value_type, &elem, records, aliases, unions, enums);
                if matches!(entry.occurrence, Some(CsilOccurrence::Optional)) {
                    parts.push(format!("(None if {elem} is None else {dec})"));
                } else {
                    parts.push(dec);
                }
            }
            // A 1-tuple needs the trailing comma to stay a tuple.
            let trailing = if parts.len() == 1 { "," } else { "" };
            format!("({}{trailing})", parts.join(", "))
        }
        // A literal-typed union variant carries no shape of its own on the wire —
        // the variant index already selects it — so decode only needs to confirm
        // the payload actually equals the declared literal (`_csil_expect_literal`)
        // rather than silently trusting whatever value arrived at this index.
        CsilTypeExpression::Literal(lit) => format!(
            "_csil_expect_literal({expr}, {})",
            csil_literal_to_python_str(lit)
        ),
        // An inline choice decodes exactly like a reference to an equivalent named
        // choice would (see the matching arm in `py_enc_value`): an all-literal
        // choice validates the CBOR major type and declared-member membership
        // (`_csil_decode_enum`, matching a named enum's `_decode_<suffix>_value`),
        // and a mixed choice reads the tagged-sum `[variant_index, value]` and
        // dispatches on the index (`_csil_decode_choice`, matching a named
        // union's `_decode_<suffix>_value`). `all_literal` (not a uniform-kind
        // check) decides the split, per THE contract: a mixed-kind literal
        // vocabulary (`"pending" / "shipped" / 0 / 1`) is still an enum.
        CsilTypeExpression::Choice(choices) => {
            if all_literal(choices) {
                let literals: Vec<&CsilLiteralValue> =
                    choices.iter().filter_map(choice_arm_literal).collect();
                let expect_fn = uniform_enum_expect_fn(&literals);
                let members: Vec<String> = literals
                    .iter()
                    .map(|lit| csil_literal_to_python_str(lit))
                    .collect();
                let trailing = if members.len() == 1 { "," } else { "" };
                format!(
                    "_csil_decode_enum({expr}, ({}{trailing}), {expect_fn})",
                    members.join(", ")
                )
            } else {
                py_choice_dec_call(choices, expr, records, aliases, unions, enums)
            }
        }
        _ => expr.to_string(),
    }
}

/// An encode expression for an inline (mixed, non-enum) choice: a call to the
/// generic `_csil_encode_choice` runtime helper, fed the same literal-first,
/// type-grouped classification `emit_union_codec` builds into a named union's
/// own top-level `_encode_<u>_value` function. An inline choice has no declared
/// name to hang such a function off of, so the grouped arm data is built at the
/// call site as a Python list-of-tuples literal instead.
fn py_choice_enc_call(
    choices: &[CsilTypeExpression],
    expr: &str,
    records: &HashSet<String>,
    aliases: &HashMap<String, CsilTypeExpression>,
    unions: &HashSet<String>,
) -> String {
    let mut type_order: Vec<String> = Vec::new();
    let mut groups: HashMap<String, Vec<usize>> = HashMap::new();
    for (i, variant) in choices.iter().enumerate() {
        let ty = py_isinstance_type(variant, records);
        let entry = groups.entry(ty.clone()).or_default();
        if entry.is_empty() {
            type_order.push(ty.clone());
        }
        entry.push(i);
    }
    // `bool` must be tested before `int` (Python's `bool` is an `int` subclass).
    type_order.sort_by_key(|ty| usize::from(ty != "bool" && ty != "datetime"));

    let mut group_reprs = Vec::with_capacity(type_order.len());
    for ty in &type_order {
        let idxs = &groups[ty];
        // Literal arms are listed first (their own declared index, checked by
        // equality ahead of the general arm — the same literal-first precedence
        // `emit_union_codec` applies), with the general arm — if present —
        // trailing as the fallback for every other value of this shared type.
        let mut arm_reprs = Vec::new();
        let mut general_idx = None;
        for &i in idxs {
            if let Some(lit) = choice_arm_literal(&choices[i]) {
                let lit_value = csil_literal_to_python_str(lit);
                let enc = py_enc_value(&choices[i], "csil_x", records, aliases, unions);
                arm_reprs.push(format!("({lit_value}, {i}, lambda csil_x: {enc})"));
            } else if general_idx.is_none() {
                // Two non-literal arms can share one Python `isinstance` group (e.g.
                // two `Reference` arms that both decode to a `dict`); declaration
                // order is CSIL's tie-break contract, so the FIRST general arm must
                // win. This used to unconditionally overwrite `general_idx` on every
                // non-literal arm, so the LAST one silently won and the first became
                // unreachable dead code.
                general_idx = Some(i);
            }
        }
        if let Some(gi) = general_idx {
            let enc = py_enc_value(&choices[gi], "csil_x", records, aliases, unions);
            arm_reprs.push(format!(
                "(_CSIL_CHOICE_GENERAL, {gi}, lambda csil_x: {enc})"
            ));
        }
        group_reprs.push(format!("({ty}, [{}])", arm_reprs.join(", ")));
    }
    format!("_csil_encode_choice({expr}, [{}])", group_reprs.join(", "))
}

/// A decode expression for an inline (mixed, non-enum) choice: a call to the
/// generic `_csil_decode_choice` runtime helper, fed a `{index: decode_fn}` map
/// built the same way a named union's own `_decode_<u>_value` dispatches on the
/// tagged-sum index.
fn py_choice_dec_call(
    choices: &[CsilTypeExpression],
    expr: &str,
    records: &HashSet<String>,
    aliases: &HashMap<String, CsilTypeExpression>,
    unions: &HashSet<String>,
    enums: &HashSet<String>,
) -> String {
    let entries: Vec<String> = choices
        .iter()
        .enumerate()
        .map(|(i, variant)| {
            let dec = py_dec_value(variant, "csil_x", records, aliases, unions, enums);
            format!("{i}: (lambda csil_x: {dec})")
        })
        .collect();
    format!("_csil_decode_choice({expr}, {{{}}})", entries.join(", "))
}

/// One codec field: its dataclass attribute name, the verbatim wire key, the
/// canonical-order sort key, its value type, and whether it is optional.
struct PyCodecField<'a> {
    attr: String,
    wire: String,
    key_bytes: Vec<u8>,
    value_type: &'a CsilTypeExpression,
    optional: bool,
}

fn py_codec_fields(group: &CsilGroupExpression) -> Vec<PyCodecField<'_>> {
    group
        .entries
        .iter()
        .filter_map(|entry| {
            let attr = entry_field_name(entry)?;
            let wire = entry_wire_key(entry)?;
            Some(PyCodecField {
                key_bytes: cbor_text_key_bytes(&wire),
                attr,
                wire,
                value_type: &entry.value_type,
                optional: matches!(entry.occurrence, Some(CsilOccurrence::Optional)),
            })
        })
        .collect()
}

/// Emit the value-tree encoder/decoder pair for one record plus the `to_cbor` /
/// `from_cbor` methods bound onto its dataclass. The encoder inserts map entries in
/// canonical key order (computed at generation time); the decoder reads each field by
/// its wire key, defaulting an absent optional to `None`.
fn emit_record_codec(
    name: &str,
    group: &CsilGroupExpression,
    records: &HashSet<String>,
    aliases: &HashMap<String, CsilTypeExpression>,
    unions: &HashSet<String>,
    enums: &HashSet<String>,
) -> String {
    let class_name = name.to_case(Case::Pascal);
    let suffix = record_suffix(name);
    let fields = py_codec_fields(group);

    let mut out = String::new();

    // Encoder: build the wire map in canonical key order.
    out.push_str(&format!(
        "def _encode_{suffix}_value(v: \"{class_name}\") -> Dict[Any, Any]:\n"
    ));
    out.push_str("    csil_m: Dict[Any, Any] = {}\n");
    let mut encode_fields: Vec<&PyCodecField> = fields.iter().collect();
    encode_fields.sort_by(|a, b| a.key_bytes.cmp(&b.key_bytes));
    for field in &encode_fields {
        if field.optional {
            let enc = py_enc_value(field.value_type, "csil_x", records, aliases, unions);
            out.push_str(&format!("    csil_x = v.{}\n", field.attr));
            out.push_str("    if csil_x is not None:\n");
            out.push_str(&format!("        csil_m[\"{}\"] = {enc}\n", field.wire));
        } else {
            let enc = py_enc_value(
                field.value_type,
                &format!("v.{}", field.attr),
                records,
                aliases,
                unions,
            );
            out.push_str(&format!("    csil_m[\"{}\"] = {enc}\n", field.wire));
        }
    }
    if group.compact {
        let slots = fields
            .iter()
            .map(|f| format!("csil_m.get({:?})", f.wire))
            .collect::<Vec<_>>()
            .join(", ");
        out = out.replace(" -> Dict[Any, Any]:", " -> list:");
        out.push_str(&format!("    return [{slots}]\n\n"));
    } else {
        out.push_str("    return csil_m\n\n");
    }

    // Decoder: read by wire key in declaration order, then construct the dataclass.
    // The tree must be a CBOR map before any field lookup makes sense — a wrong
    // top-level shape (e.g. a nested record supplied as an int on the wire) fails
    // clearly here rather than as an opaque `TypeError` from a raw `tree["field"]`.
    out.push_str(&format!(
        "def _decode_{suffix}_value(tree: Any) -> \"{class_name}\":\n"
    ));
    if group.compact {
        let keys = fields.iter().map(|f| &f.wire).collect::<Vec<_>>();
        out.push_str(&format!("    if not isinstance(tree, list) or len(tree) != {}:\n        raise CsilDecodeError('invalid compact record')\n    tree = dict(zip({keys:?}, tree))\n",keys.len()));
    } else {
        out.push_str("    tree = _CsilMap(_csil_expect_map(tree))\n");
    }
    if fields.is_empty() {
        out.push_str(&format!("    return {class_name}()\n\n\n"));
    } else {
        out.push_str(&format!("    return {class_name}(\n"));
        // The decode keeps declaration order; only the encode is canonically sorted.
        for field in &fields {
            if field.optional {
                let dec = py_dec_value(
                    field.value_type,
                    &format!("tree[\"{}\"]", field.wire),
                    records,
                    aliases,
                    unions,
                    enums,
                );
                out.push_str(&format!(
                    "        {}=(None if tree.get(\"{}\") is None else {dec}),\n",
                    field.attr, field.wire
                ));
            } else {
                let dec = py_dec_value(
                    field.value_type,
                    &format!("tree[\"{}\"]", field.wire),
                    records,
                    aliases,
                    unions,
                    enums,
                );
                out.push_str(&format!("        {}={dec},\n", field.attr));
            }
        }
        out.push_str("    )\n\n\n");
    }

    // Bind the byte-level entry points onto the dataclass so the typed client can call
    // `req.to_cbor()` / `Type.from_cbor(bytes)` directly.
    out.push_str(&format!("def _{suffix}_to_cbor(self) -> bytes:\n"));
    out.push_str(&format!(
        "    return _csil_encode_tree(lambda: _encode_{suffix}_value(self))\n\n\n"
    ));
    out.push_str(&format!(
        "def _{suffix}_from_cbor(data: bytes) -> \"{class_name}\":\n"
    ));
    out.push_str(&format!(
        "    return _decode_{suffix}_value(cbor_decode(data))\n\n\n"
    ));
    out.push_str(&format!("{class_name}.to_cbor = _{suffix}_to_cbor\n"));
    out.push_str(&format!(
        "{class_name}.from_cbor = staticmethod(_{suffix}_from_cbor)\n\n"
    ));

    out
}

/// The transparent type aliases the codec resolves through: a `TypeDef` whose target
/// is a map / array / scalar / reference / tuple (NOT a record group or a choice, which
/// have their own handling), keyed the same way records are so a `Reference` resolves
/// identically. A field referencing one must encode as the underlying type rather than
/// passing the value through raw — which drops the records inside a map/array alias.
fn codec_aliases(spec: &CsilSpecSerialized) -> HashMap<String, CsilTypeExpression> {
    spec.rules
        .iter()
        .filter_map(|rule| match &rule.rule_type {
            CsilRuleType::TypeDef(t) => match t {
                CsilTypeExpression::Choice(arms)
                    if csilgen_common::enum_numbers(arms).is_some() =>
                {
                    Some((record_suffix(&rule.name), t.clone()))
                }
                CsilTypeExpression::Group(_) | CsilTypeExpression::Choice(_) => None,
                other => Some((record_suffix(&rule.name), other.clone())),
            },
            _ => None,
        })
        .collect()
}

/// The `_csil_expect_*` runtime validator ONE literal's CBOR-scalar kind gates
/// decode through, if that kind has its own dedicated validator. `_csil_expect_
/// enum_scalar` (the generic fallback) covers everything else: a `Bytes`/`Null`/
/// `Array` literal, or — via `uniform_enum_expect_fn` below — a vocabulary that
/// mixes kinds.
fn literal_expect_kind(lit: &CsilLiteralValue) -> &'static str {
    match lit {
        CsilLiteralValue::Text(_) => "_csil_expect_text",
        CsilLiteralValue::Integer(_) => "_csil_expect_int",
        CsilLiteralValue::Float(_) => "_csil_expect_float",
        CsilLiteralValue::Bool(_) => "_csil_expect_bool",
        _ => "_csil_expect_enum_scalar",
    }
}

/// The `_csil_expect_*` runtime validator an all-literal choice's decode routes
/// through before the `_csil_decode_enum` membership check. THE contract
/// (`csilgen_common::classify_choice`) says a choice where every arm is a
/// literal is an `Enum` regardless of whether the arms share one kind —
/// `"pending" / "shipped" / 0 / 1` is as much an enum as a uniform one — so this
/// only picks the *validator*, never the enum/union classification, and it is
/// only ever called once the caller has already confirmed `all_literal(choices)`.
/// When every literal shares one CBOR-scalar kind, that kind's dedicated
/// `_csil_expect_*` gate is used (matching the Go generator's
/// `enum_scalar_builtin`); when the vocabulary mixes kinds, decode falls back to
/// the generic `_csil_expect_enum_scalar` gate, and the membership check right
/// after does the real per-member validation — a single hardcoded scalar gate
/// would otherwise reject every value of a declared kind other than the first,
/// which is the bug this function exists to avoid (previously the whole choice
/// was misclassified as a union whenever its literals were not all one kind).
fn uniform_enum_expect_fn(literals: &[&CsilLiteralValue]) -> &'static str {
    let mut kinds = literals.iter().map(|lit| literal_expect_kind(lit));
    let first = kinds.next().unwrap_or("_csil_expect_enum_scalar");
    if kinds.all(|k| k == first) {
        first
    } else {
        "_csil_expect_enum_scalar"
    }
}

/// Named non-literal type-choices (unions) and their variant types, in declaration
/// order. Literal-only choices are enums (encoded bare); a choice with a `null`
/// variant is an optional. Both are excluded.
fn python_union_defs(spec: &CsilSpecSerialized) -> Vec<(String, Vec<CsilTypeExpression>)> {
    spec.rules
        .iter()
        .filter_map(|rule| {
            let choices = match &rule.rule_type {
                CsilRuleType::TypeChoice(c) => c,
                CsilRuleType::TypeDef(CsilTypeExpression::Choice(c)) => c,
                _ => return None,
            };
            let has_null = choices
                .iter()
                .any(|c| matches!(choice_arm_literal(c), Some(CsilLiteralValue::Null)));
            if all_literal(choices) || has_null {
                return None;
            }
            Some((record_suffix(&rule.name), choices.clone()))
        })
        .collect()
}

/// The named choices with their own `_encode_<rule>_value`/`_decode_<rule>_value`:
/// every union and every enum. An enum encoder checks membership, so a value the
/// decoder would refuse is refused before it goes on the wire.
fn coded_choice_names(spec: &CsilSpecSerialized) -> HashSet<String> {
    python_union_defs(spec)
        .into_iter()
        .map(|(name, _)| name)
        .chain(python_enum_defs(spec).into_iter().map(|(name, _)| name))
        .collect()
}

/// Named type-choice rules that are *enums*: every variant a literal, of any kind
/// or mix of kinds (`all_literal`, THE contract in `csilgen_common::classify_choice`
/// — not gated on kind uniformity the way this used to be). The wire value is the
/// bare literal itself, so decode only needs to confirm CBOR-scalar shape and
/// membership in the declared set (`uniform_enum_expect_fn` picks the validator).
/// A choice with a non-literal variant is a union instead, handled by
/// `python_union_defs`. Previously a mixed-kind literal choice (`"pending" /
/// "shipped" / 0 / 1`) fell into neither list — not a union (it has no non-literal
/// arm) and not an enum (its literals weren't all-text or all-int) — so a
/// `Reference` to it resolved through no codec at all: encode happened to still be
/// correct by accident (identity passthrough), but decode silently skipped
/// membership validation entirely, accepting any out-of-vocabulary value of a
/// declared kind.
fn python_enum_defs(spec: &CsilSpecSerialized) -> Vec<(String, Vec<CsilLiteralValue>)> {
    spec.rules
        .iter()
        .filter_map(|rule| {
            let choices = match &rule.rule_type {
                CsilRuleType::TypeChoice(c) => c,
                CsilRuleType::TypeDef(CsilTypeExpression::Choice(c)) => c,
                _ => return None,
            };
            if choices.is_empty() || !all_literal(choices) {
                return None;
            }
            let lits: Vec<CsilLiteralValue> = choices
                .iter()
                .filter_map(|c| choice_arm_literal(c).cloned())
                .collect();
            Some((record_suffix(&rule.name), lits))
        })
        .collect()
}

/// The Python `isinstance` type a union variant dispatches on when encoding (the
/// runtime value carries no tag, so the variant index is recovered from its type).
fn py_isinstance_type(variant: &CsilTypeExpression, records: &HashSet<String>) -> String {
    match unwrap_constrained(variant) {
        CsilTypeExpression::Builtin(name) => match name.as_str() {
            "bool" => "bool".to_string(),
            "int" | "uint" | "nint" => "int".to_string(),
            "float" | "float16" | "float32" | "float64" | "double" => "float".to_string(),
            "text" | "tstr" => "str".to_string(),
            "bytes" | "bstr" => "(bytes, bytearray)".to_string(),
            "date" => "csil_date".to_string(),
            "timestamp" | "cddl_time" => "datetime".to_string(),
            "decimal" => "Decimal".to_string(),
            _ => "object".to_string(),
        },
        CsilTypeExpression::Reference(name) if records.contains(&record_suffix(name)) => {
            name.to_case(Case::Pascal)
        }
        CsilTypeExpression::Array { .. } => "list".to_string(),
        CsilTypeExpression::Map { .. } => "dict".to_string(),
        // A literal arm (`"pending"`) dispatches on its underlying scalar's Python
        // type, not `object` — otherwise it groups apart from the general arm of
        // the same base type (`text`) instead of sharing its `isinstance` clause,
        // which is what lets the literal-first/general-fallback ordering apply.
        CsilTypeExpression::Literal(lit) => match lit {
            CsilLiteralValue::Bool(_) => "bool".to_string(),
            CsilLiteralValue::Integer(_) => "int".to_string(),
            CsilLiteralValue::Float(_) => "float".to_string(),
            CsilLiteralValue::Text(_) => "str".to_string(),
            CsilLiteralValue::Bytes(_) => "(bytes, bytearray)".to_string(),
            CsilLiteralValue::Null | CsilLiteralValue::Array(_) => "object".to_string(),
        },
        _ => "object".to_string(),
    }
}

/// Emit the tagged-sum codec helpers for a union: `_encode_<u>_value` dispatches on
/// the Python runtime type to find the variant index and emits `[index, value]`;
/// `_decode_<u>_value` reads the index and reconstructs that variant.
fn emit_union_codec(
    name: &str,
    variants: &[CsilTypeExpression],
    records: &HashSet<String>,
    aliases: &HashMap<String, CsilTypeExpression>,
    unions: &HashSet<String>,
    enums: &HashSet<String>,
) -> String {
    let suffix = record_suffix(name);
    let mut out = String::new();

    // A mixed union (`text / "pending" / "confirmed" / ...`) has a general arm and
    // several literal arms that all dispatch on the same Python `isinstance` type
    // (`str`); grouping by that type — mirroring the Go generator's type-switch
    // grouping — lets literal arms be checked by value ahead of the general arm
    // within their shared type, instead of the general arm's `isinstance` shadowing
    // every literal that would otherwise be unreachable.
    let mut type_order: Vec<String> = Vec::new();
    let mut groups: HashMap<String, Vec<usize>> = HashMap::new();
    for (i, variant) in variants.iter().enumerate() {
        let ty = py_isinstance_type(variant, records);
        let entry = groups.entry(ty.clone()).or_default();
        if entry.is_empty() {
            type_order.push(ty.clone());
        }
        entry.push(i);
    }
    // `bool` must be tested before `int` (Python's `bool` is an `int` subclass).
    type_order.sort_by_key(|ty| usize::from(ty != "bool" && ty != "datetime"));

    out.push_str(&format!("def _encode_{suffix}_value(csil_v):\n"));
    for ty in &type_order {
        let idxs = &groups[ty];
        if idxs.len() == 1 {
            let i = idxs[0];
            let enc = py_enc_value(&variants[i], "csil_v", records, aliases, unions);
            out.push_str(&format!(
                "    if isinstance(csil_v, {ty}):\n        return [{i}, {enc}]\n"
            ));
            continue;
        }
        // Within one shared type, a literal arm (e.g. `"pending"`) is more specific
        // than the general arm (e.g. `text`) and wins on value collision: literals
        // are checked first by equality and keep their own declared index, and the
        // general arm — if present — is the fallback for every other value of that
        // type.
        let mut literal_idxs = Vec::new();
        let mut general_idx = None;
        for &i in idxs {
            if choice_arm_literal(&variants[i]).is_some() {
                literal_idxs.push(i);
            } else if general_idx.is_none() {
                // Two non-literal variants can share one `isinstance` type group
                // (e.g. two `Reference` variants both routing through the same
                // record class); declaration order is CSIL's tie-break contract, so
                // the FIRST general variant must win. This used to unconditionally
                // overwrite `general_idx` on every non-literal variant, so the LAST
                // one silently won and the first became unreachable dead code.
                general_idx = Some(i);
            }
        }
        out.push_str(&format!("    if isinstance(csil_v, {ty}):\n"));
        for i in literal_idxs {
            let lit = choice_arm_literal(&variants[i])
                .expect("filtered to literal-carrying variants above");
            let lit_value = csil_literal_to_python_str(lit);
            let enc = py_enc_value(&variants[i], "csil_v", records, aliases, unions);
            out.push_str(&format!(
                "        if csil_v == {lit_value}:\n            return [{i}, {enc}]\n"
            ));
        }
        // No general arm to fall back to (e.g. every literal in this type group is
        // covered but the value matched none of them): fall out of the `isinstance`
        // block to the shared "no variant matched" error below, rather than
        // inventing a new failure mode.
        if let Some(gi) = general_idx {
            let enc = py_enc_value(&variants[gi], "csil_v", records, aliases, unions);
            out.push_str(&format!("        return [{gi}, {enc}]\n"));
        }
    }
    out.push_str(&format!(
        "    raise ValueError(\"csil cbor: value does not match any {name} variant\")\n\n\n"
    ));

    out.push_str(&format!("def _decode_{suffix}_value(csil_tree):\n"));
    out.push_str("    if not isinstance(csil_tree, (list, tuple)) or len(csil_tree) != 2:\n");
    out.push_str(&format!(
        "        raise CsilDecodeError(\"csil cbor: {name} union expects a 2-element array\")\n"
    ));
    out.push_str("    csil_idx = csil_tree[0]\n    csil_val = csil_tree[1]\n");
    for (i, variant) in variants.iter().enumerate() {
        let dec = py_dec_value(variant, "csil_val", records, aliases, unions, enums);
        out.push_str(&format!("    if csil_idx == {i}:\n        return {dec}\n"));
    }
    out.push_str(&format!(
        "    raise CsilDecodeError(\"csil cbor: unknown {name} variant\")\n\n\n"
    ));
    out
}

/// Emit the bare-literal codec helpers for an enum: `_encode_<e>_value` is the
/// identity (a validated literal already is its own CBOR value); `_decode_<e>_value`
/// gates the CBOR-scalar shape (`uniform_enum_expect_fn` — a kind-specific gate when
/// every literal shares one kind, else the generic `_csil_expect_enum_scalar`) and
/// confirms the value is one of the declared members, matching the Rust generator's
/// `csil_dec_<enum>`. `literals` may mix kinds (`"pending" / "shipped" / 0 / 1`) —
/// THE contract treats that the same as a uniform-kind enum, so this must not
/// assume (and previously did assume) every member is text or every member is int.
fn emit_enum_codec(name: &str, literals: &[CsilLiteralValue], numbers: Option<Vec<i64>>) -> String {
    let suffix = record_suffix(name);
    if numbers.is_some() {
        let class = name.to_case(Case::Pascal);
        return format!(
            "def _encode_{suffix}_value(value):\n    return {class}(value).wire_number\n\n\ndef _decode_{suffix}_value(value):\n    try:\n        return {class}.from_number(_csil_expect_int(value))\n    except ValueError as exc:\n        raise CsilDecodeError(str(exc)) from exc\n\n\n"
        );
    }
    let literal_refs: Vec<&CsilLiteralValue> = literals.iter().collect();
    let expect_fn = uniform_enum_expect_fn(&literal_refs);
    let mut out = String::new();
    let members: Vec<String> = literals.iter().map(csil_literal_to_python_str).collect();
    let trailing = if members.len() == 1 { "," } else { "" };

    out.push_str(&format!(
        "def _encode_{suffix}_value(csil_v):\n    return _csil_enc_enum(csil_v, ({}{trailing}))\n\n\n",
        members.join(", ")
    ));
    out.push_str(&format!("def _decode_{suffix}_value(csil_v):\n"));
    out.push_str(&format!("    csil_v = {expect_fn}(csil_v)\n"));
    out.push_str(&format!(
        "    if csil_v not in ({}{}):\n",
        members.join(", "),
        if members.len() == 1 { "," } else { "" }
    ));
    out.push_str(&format!(
        "        raise CsilDecodeError(f\"csil cbor: unknown {name} value {{csil_v!r}}\")\n"
    ));
    if literals
        .iter()
        .all(|lit| matches!(lit, CsilLiteralValue::Text(_)))
    {
        let class = name.to_case(Case::Pascal);
        out.push_str(&format!("    return {class}(csil_v)\n\n\n"));
    } else {
        out.push_str("    return csil_v\n\n\n");
    }
    out
}

/// Convert between handler results and the variant and payload of a status-zero reply.
fn emit_rpc_replies(
    spec: &CsilSpecSerialized,
    records: &HashSet<String>,
    aliases: &HashMap<String, CsilTypeExpression>,
    unions: &HashSet<String>,
    enums: &HashSet<String>,
) -> String {
    let mut out = String::new();
    let mut emitted = HashSet::new();
    let mut resolve = String::from("def resolve_rpc_reply(service, op, variant, payload):\n");
    for (service, op, arms) in spec.rpc_operations() {
        let wire_service = spec.declared_name(service);
        let mut encode = format!(
            "def encode_{}_reply(handler, *args, **kwargs):\n    try:\n        value = handler(*args, **kwargs)\n",
            op_codec_stem(spec, service, &op.name)
        );
        resolve.push_str(&format!(
            "    if (service, op) == ({wire_service:?}, {:?}):\n",
            op.name
        ));
        for (index, arm) in arms.iter().enumerate() {
            let name = arm.rpc_variant_name().unwrap();
            let wire = spec.declared_name(name);
            let exception = refusal_class_name(name);
            resolve.push_str(&format!("        if variant == {wire:?}:\n"));
            if index == 0 {
                resolve.push_str("            return payload\n");
            } else {
                if emitted.insert(exception.clone()) {
                    out.push_str(&format!("class {exception}(Exception):\n    def __init__(self, value):\n        super().__init__(value)\n        self.value = value\n\n\n"));
                }
                let decoded = py_dec_value(arm, "tree", records, aliases, unions, enums);
                resolve.push_str(&format!("            tree = cbor_decode(payload)\n            raise {exception}({decoded})\n"));
                let encoded = py_enc_value(arm, "refusal.value", records, aliases, unions);
                encode.push_str(&format!("    except {exception} as refusal:\n        return {wire:?}, cbor_encode({encoded})\n"));
            }
        }
        let wire = spec.declared_name(arms[0].rpc_variant_name().unwrap());
        let value = py_enc_value(&arms[0], "value", records, aliases, unions);
        encode.push_str(&format!("    return {wire:?}, cbor_encode({value})\n\n\n"));
        out.push_str(&encode);
        resolve
            .push_str("        raise CsilDecodeError(f'invalid RPC reply variant {variant!r}')\n");
    }
    if !out.is_empty() {
        out.push_str(&resolve);
        out.push_str("    return payload\n\n\n");
    }
    out
}

/// Build `codec.py`: the self-contained canonical-CBOR runtime plus per-record
/// value-tree (de)serializers and the `to_cbor`/`from_cbor` methods bound onto each
/// dataclass. `None` when the spec declares no record types.
fn generate_codec_file(
    spec: &CsilSpecSerialized,
    records: &HashSet<String>,
) -> Option<GeneratedFile> {
    if records.is_empty() && spec.rpc_operations().next().is_none() {
        return None;
    }

    let aliases = codec_aliases(spec);

    // Only pull `datetime`/`decimal` when a record field actually uses the tagged
    // core type, so a plain-scalar spec's codec stays import-light.
    let mut needs_datetime = false;
    let mut needs_decimal = false;
    let mut needs_re = false;
    let mut needs_tuple = false;
    let union_defs = python_union_defs(spec);
    let unions = coded_choice_names(spec);
    let enum_defs = python_enum_defs(spec);
    let enums: HashSet<String> = enum_defs.iter().map(|(n, _)| n.clone()).collect();
    let mut body = String::new();
    for rule in &spec.rules {
        let group = match &rule.rule_type {
            CsilRuleType::GroupDef(g) => Some(g),
            CsilRuleType::TypeDef(CsilTypeExpression::Group(g)) => Some(g),
            _ => None,
        };
        if let Some(group) = group {
            for entry in &group.entries {
                scan_special_types(
                    &entry.value_type,
                    &mut needs_datetime,
                    &mut needs_decimal,
                    &mut needs_re,
                    &mut needs_tuple,
                );
            }
            body.push_str(&emit_record_codec(
                &rule.name, group, records, &aliases, &unions, &enums,
            ));
        }
    }
    // Tagged-sum codec helpers for unions referenced by record fields.
    for (name, variants) in &union_defs {
        for variant in variants {
            scan_special_types(
                variant,
                &mut needs_datetime,
                &mut needs_decimal,
                &mut needs_re,
                &mut needs_tuple,
            );
        }
        body.push_str(&emit_union_codec(
            name, variants, records, &aliases, &unions, &enums,
        ));
    }
    // Bare-literal codec helpers for enums (all-literal type-choices) referenced by
    // record fields — validates the CBOR major type and declared-member membership.
    for (name, literals) in &enum_defs {
        let numbers = spec
            .rules
            .iter()
            .find(|r| record_suffix(&r.name) == *name)
            .and_then(csilgen_common::rule_enum_numbers);
        body.push_str(&emit_enum_codec(name, literals, numbers));
    }
    // Per-op byte helpers for non-record op boundaries. Their boundary types may pull
    // tagged core types (timestamp/decimal) or tuples no record field uses, so scan
    // each helper's type before composing it.
    for rule in &spec.rules {
        let CsilRuleType::ServiceDef(service) = &rule.rule_type else {
            continue;
        };
        for op in &service.operations {
            if !matches!(op.direction, CsilServiceDirection::Unidirectional) {
                continue;
            }
            let success = python_success_type(op.success_output());
            if !is_null_input(&op.input_type) && !is_record_ref(&op.input_type, records) {
                scan_special_types(
                    &op.input_type,
                    &mut needs_datetime,
                    &mut needs_decimal,
                    &mut needs_re,
                    &mut needs_tuple,
                );
            }
            if !is_record_ref(&success, records) {
                scan_special_types(
                    &success,
                    &mut needs_datetime,
                    &mut needs_decimal,
                    &mut needs_re,
                    &mut needs_tuple,
                );
            }
        }
    }
    body.push_str(&emit_op_codecs(spec, records, &aliases, &unions, &enums));
    body.push_str(&emit_rpc_replies(spec, records, &aliases, &unions, &enums));

    let mut content = String::new();
    content.push_str("# Generated CBOR codec from CSIL specification\n");
    content.push_str("# Do not edit this file manually\n\n");
    content.push_str("import struct\n");
    content.push_str("from typing import Any, Dict\n");
    if spec.uses_builtin("date") {
        content.push_str("from datetime import date as csil_date\n");
    }
    let needs_epoch = body.contains("_csil_epoch_");
    if needs_epoch {
        content.push_str("import math\n");
    }
    if needs_datetime || needs_epoch {
        content.push_str("from datetime import datetime, timedelta, timezone\n");
    }
    if needs_decimal {
        content.push_str("from decimal import Decimal\n");
    }
    // The records are patched in place, so the type classes must be in scope.
    content.push_str("from .types import *\n\n\n");
    content.push_str(CBOR_RUNTIME_PYTHON);
    if spec.uses_builtin("date") {
        content.push_str(CODEC_DATE_PYTHON);
    }
    if needs_epoch {
        content.push_str(CODEC_EPOCH_PYTHON);
    }
    // The mixed-kind enum gate rides outside the fixed runtime and is emitted only
    // when some generated decode actually calls it (the same emitted-code-driven
    // gating `needs_datetime`/`needs_decimal` apply to imports), so a spec with no
    // mixed-kind literal choice keeps its codec byte-identical to before the
    // mixed-kind fix existed.
    if body.contains("_csil_expect_enum_scalar") {
        content.push_str("\n\n");
        content.push_str(ENUM_SCALAR_GATE_PYTHON);
    }
    content.push_str("\n\n");
    content.push_str(body.trim_end());
    content.push('\n');

    Some(GeneratedFile {
        path: "codec.py".to_string(),
        content,
    })
}

/// The self-contained canonical-CBOR (RFC 8949 subset) value model and codec the
/// generated per-record helpers build on. The value tree is native Python plus
/// `CborTag`, so a record encodes as a map keyed by the verbatim CSIL field names and
/// `bytes` ride as a CBOR byte string (major type 2) rather than an array of ints.
/// The JSON forms of the types JSON has no native form for. They match the JSON
/// Schema target. The timestamp helpers import the codec lazily because the codec
/// itself imports this module, and they reuse its strict tag-0 text rules.
const JSON_HELPERS_PYTHON: &[(&str, &str)] = &[
    (
        "_csil_json_timestamp_out",
        r#"def _csil_json_timestamp_out(value: Any) -> str:
    from .codec import _csil_ts_to_text

    return _csil_ts_to_text(value)
"#,
    ),
    (
        "_csil_json_timestamp_in",
        r#"def _csil_json_timestamp_in(value: Any) -> Any:
    from .codec import _csil_ts_from_text

    return _csil_ts_from_text(value)
"#,
    ),
    (
        "_csil_json_cddl_time_out",
        r#"def _csil_json_cddl_time_out(value: Any) -> Any:
    from .codec import _csil_epoch_to_tree

    # The JSON form is the same epoch-seconds number that CBOR tag 1 holds.
    return _csil_epoch_to_tree(value).value
"#,
    ),
    (
        "_csil_json_cddl_time_in",
        r#"def _csil_json_cddl_time_in(value: Any) -> Any:
    from .codec import CborTag, _csil_epoch_from_tree

    return _csil_epoch_from_tree(CborTag(1, value))
"#,
    ),
    (
        "_csil_json_date_out",
        r#"def _csil_json_date_out(value: Any) -> str:
    from datetime import date

    # `datetime` is a subclass of `date`, but it is not a calendar date.
    if type(value) is not date:
        raise ValueError("expected a calendar date")
    return value.isoformat()
"#,
    ),
    (
        "_csil_json_date_in",
        r#"def _csil_json_date_in(value: Any) -> Any:
    from datetime import date

    # `fromisoformat` also reads forms such as `20000229`; only `YYYY-MM-DD` is valid.
    if isinstance(value, str) and len(value) == 10:
        try:
            day = date.fromisoformat(value)
            if day.isoformat() == value:
                return day
        except ValueError:
            pass
    raise ValueError(f"expected a YYYY-MM-DD calendar date, got {value!r}")
"#,
    ),
    (
        "_csil_json_decimal_out",
        r#"def _csil_json_decimal_out(value: Any) -> str:
    from decimal import Decimal

    # `str` keeps the exponent, so the CBOR tag-4 form survives the round trip.
    if not isinstance(value, Decimal) or not value.is_finite():
        raise ValueError("expected a finite Decimal")
    return str(value)
"#,
    ),
    (
        "_csil_json_decimal_in",
        r#"def _csil_json_decimal_in(value: Any) -> Any:
    import re
    from decimal import Decimal

    # `Decimal` also reads spaces, underscores, `NaN`, and `Infinity`; none is exact text.
    if not isinstance(value, str) or not re.fullmatch(
        r"[+-]?[0-9]+(?:\.[0-9]+)?(?:[eE][+-]?[0-9]+)?", value, re.ASCII
    ):
        raise ValueError(f"expected exact decimal text, got {value!r}")
    return Decimal(value)
"#,
    ),
    (
        "_csil_json_bytes_out",
        r#"def _csil_json_bytes_out(value: Any) -> str:
    import base64

    return base64.b64encode(bytes(value)).decode("ascii")
"#,
    ),
    (
        "_csil_json_bytes_in",
        r#"def _csil_json_bytes_in(value: Any) -> bytes:
    import base64

    if not isinstance(value, str):
        raise ValueError(f"expected base64 text, got {type(value).__name__}")
    return base64.b64decode(value, validate=True)
"#,
    ),
    (
        "_csil_json_any_out",
        r#"def _csil_json_any_out(value: Any) -> Any:
    import base64
    from datetime import date, datetime
    from decimal import Decimal
    from enum import Enum

    # A union or `any` value has no declared type here, so it is converted by its
    # runtime type. An `Enum` is checked first because a text enum is also a `str`,
    # and `datetime` before `date` because it is a subclass.
    if isinstance(value, Enum):
        return value.value
    if value is None or isinstance(value, (bool, int, float, str)):
        return value
    if isinstance(value, datetime):
        from .codec import _csil_ts_to_text

        return _csil_ts_to_text(value)
    if isinstance(value, date):
        return value.isoformat()
    if isinstance(value, Decimal):
        if not value.is_finite():
            raise ValueError("expected a finite Decimal")
        return str(value)
    if isinstance(value, (bytes, bytearray)):
        return base64.b64encode(bytes(value)).decode("ascii")
    if isinstance(value, (list, tuple)):
        return [_csil_json_any_out(item) for item in value]
    if isinstance(value, dict):
        return {key: _csil_json_any_out(item) for key, item in value.items()}
    if hasattr(value, "to_dict"):
        return value.to_dict()
    raise ValueError(f"cannot convert {type(value).__name__} to JSON")
"#,
    ),
];

const CODEC_DATE_PYTHON: &str = r#"

def _csil_date_to_text(value: Any) -> str:
    if type(value) is not csil_date:
        raise ValueError("expected a calendar date")
    return value.isoformat()


def _csil_date_from_tree(node: Any) -> Any:
    text = _csil_expect_tag(node, 1004)
    if isinstance(text, str) and len(text) == 10:
        try:
            day = csil_date.fromisoformat(text)
            if day.isoformat() == text:
                return day
        except ValueError:
            pass
    raise CsilDecodeError("expected a YYYY-MM-DD calendar date")


"#;

/// The tag-1 epoch-seconds codec for `cddl_time`. The rounding rule is fixed by the
/// wire contract, so every target turns the same float into the same instant.
const CODEC_EPOCH_PYTHON: &str = r#"

_CSIL_EPOCH_FIRST = -62135596800
_CSIL_EPOCH_LAST = 253402300799


def _csil_epoch_to_tree(dt: Any) -> CborTag:
    # A naive datetime has no instant, as for `timestamp`.
    if not isinstance(dt, datetime) or dt.utcoffset() is None:
        raise ValueError("csil cbor: a cddl_time must be a tz-aware datetime")
    # Subtraction of aware datetimes is exact, where `timestamp()` goes through a float.
    delta = dt - datetime(1970, 1, 1, tzinfo=timezone.utc)
    seconds = delta.days * 86400 + delta.seconds
    units = delta.microseconds
    if not _CSIL_EPOCH_FIRST <= seconds <= _CSIL_EPOCH_LAST:
        raise ValueError("csil cbor: cddl_time is outside years 0001-9999 in UTC")
    if units == 0:
        return CborTag(1, seconds)
    return CborTag(1, float(seconds) + float(units) / 1000000.0)


def _csil_epoch_from_tree(node: Any) -> Any:
    value = _csil_expect_tag(node, 1)
    # `bool` is a subclass of `int`, but it is not a CBOR number.
    if isinstance(value, bool) or not isinstance(value, (int, float)):
        raise CsilDecodeError(
            f"csil cbor: cddl_time content must be a number, got {type(value).__name__}"
        )
    if isinstance(value, int):
        seconds = value
        units = 0
    else:
        if not math.isfinite(value):
            raise CsilDecodeError("csil cbor: cddl_time must be finite")
        # Refused before `floor` so that a huge float never becomes a huge int.
        if value < _CSIL_EPOCH_FIRST - 1 or value > _CSIL_EPOCH_LAST + 1:
            raise CsilDecodeError(f"csil cbor: cddl_time {value!r} is outside years 0001-9999")
        whole = math.floor(value)
        scaled = (value - whole) * 1000000.0
        units = math.floor(scaled + 0.5)
        seconds = whole
        if units == 1000000:
            seconds += 1
            units = 0
    if not _CSIL_EPOCH_FIRST <= seconds <= _CSIL_EPOCH_LAST:
        raise CsilDecodeError(f"csil cbor: cddl_time {value!r} is outside years 0001-9999")
    epoch = datetime(1970, 1, 1, tzinfo=timezone.utc)
    return epoch + timedelta(seconds=seconds, microseconds=units)

"#;

const CBOR_RUNTIME_PYTHON: &str = r#"class CborTag:
    """A CBOR tagged value (major type 6): a tag number wrapping a value tree."""

    __slots__ = ("tag", "value")

    def __init__(self, tag: int, value: Any) -> None:
        self.tag = tag
        self.value = value

    def __eq__(self, other: Any) -> bool:
        return (
            isinstance(other, CborTag)
            and self.tag == other.tag
            and self.value == other.value
        )

    def __repr__(self) -> str:
        return f"CborTag({self.tag!r}, {self.value!r})"


def _csil_head(major: int, n: int, out: bytearray) -> None:
    mt = major << 5
    if n < 24:
        out.append(mt | n)
    elif n < 0x100:
        out.append(mt | 24)
        out.append(n)
    elif n < 0x10000:
        out.append(mt | 25)
        out += n.to_bytes(2, "big")
    elif n < 0x100000000:
        out.append(mt | 26)
        out += n.to_bytes(4, "big")
    else:
        out.append(mt | 27)
        out += n.to_bytes(8, "big")


def _csil_enc(v: Any, out: bytearray) -> None:
    # bool is a subclass of int, so it is matched before the int branch.
    if v is None:
        out.append(0xF6)
    elif v is True:
        out.append(0xF5)
    elif v is False:
        out.append(0xF4)
    elif isinstance(v, int):
        if v >= 0:
            _csil_head(0, v, out)
        else:
            _csil_head(1, -1 - v, out)
    elif isinstance(v, float):
        out.append(0xFB)
        out += struct.pack(">d", v)
    elif isinstance(v, str):
        data = v.encode("utf-8")
        _csil_head(3, len(data), out)
        out += data
    elif isinstance(v, (bytes, bytearray)):
        _csil_head(2, len(v), out)
        out += bytes(v)
    elif isinstance(v, CborTag):
        _csil_head(6, v.tag, out)
        _csil_enc(v.value, out)
    elif isinstance(v, _CsilDynMap):
        # RFC 8949 section 4.2.1: a dynamic map is written in the bytewise order of
        # its encoded keys, which is not Python's string or number order.
        pairs = []
        for key, val in v.items():
            key_out = bytearray()
            _csil_enc(key, key_out)
            pairs.append((bytes(key_out), val))
        pairs.sort(key=lambda pair: pair[0])
        _csil_head(5, len(pairs), out)
        for key_bytes, val in pairs:
            out += key_bytes
            _csil_enc(val, out)
    elif isinstance(v, dict):
        _csil_head(5, len(v), out)
        for key, val in v.items():
            _csil_enc(key, out)
            _csil_enc(val, out)
    elif isinstance(v, (list, tuple)):
        _csil_head(4, len(v), out)
        for item in v:
            _csil_enc(item, out)
    else:
        raise ValueError(f"csilgen: cannot encode value of type {type(v)!r}")


def cbor_encode(value: Any) -> bytes:
    """Encode a CBOR value tree to canonical CBOR bytes."""
    out = bytearray()
    _csil_enc(value, out)
    return bytes(out)


# Every encode entry point refuses a bad value with ValueError only, so a caller
# needs one `except`. A value of the wrong shape (None for a map, a short tuple)
# otherwise fails as whatever the tree builder happens to touch first.
def _csil_encode_tree(build: Any) -> bytes:
    try:
        return cbor_encode(build())
    except ValueError:
        raise
    except (TypeError, AttributeError, IndexError, KeyError, OverflowError) as exc:
        raise ValueError(f"csil cbor: cannot encode value: {exc!r}") from exc


# `True == 1` in Python, but CSIL bool and int are distinct wire types.
def _csil_same_literal(v: Any, expected: Any) -> bool:
    return isinstance(v, bool) == isinstance(expected, bool) and v == expected


# The decoder refuses a literal field or enum value outside the declared set, so
# the encoder refuses it too instead of writing bytes no peer accepts.
def _csil_enc_literal(v: Any, expected: Any) -> Any:
    if not _csil_same_literal(v, expected):
        raise ValueError(f"csil cbor: expected literal {expected!r}, got {v!r}")
    return expected


def _csil_enc_enum(v: Any, members: Any) -> Any:
    for member in members:
        if _csil_same_literal(v, member):
            return member
    raise ValueError(f"csil cbor: {v!r} is not a member of the declared enum")


def _csil_enc_tuple(v: Any, arity: int) -> Any:
    if not isinstance(v, (list, tuple)) or len(v) != arity:
        raise ValueError(f"csil cbor: expected a {arity}-element tuple, got {v!r}")
    return v


class CsilDecodeError(ValueError):
    """Bytes that do not decode to the CSIL-declared value: malformed CBOR
    (truncated input, a bad head byte, too deep nesting) or a well-formed value
    of the wrong shape.

    Subclasses ValueError so existing `except ValueError` call sites still
    catch it; the distinct type lets a caller narrow on decode failures.
    """


def _csil_read_arg(b: bytes, pos: int, low: int):
    if low < 24:
        return low, pos + 1
    width = {24: 1, 25: 2, 26: 4, 27: 8}.get(low)
    if width is None:
        raise CsilDecodeError("csilgen: bad head")
    if len(b) - pos - 1 < width:
        raise CsilDecodeError("csilgen: truncated argument")
    if low == 24:
        return b[pos + 1], pos + 2
    if low == 25:
        return int.from_bytes(b[pos + 1 : pos + 3], "big"), pos + 3
    if low == 26:
        return int.from_bytes(b[pos + 1 : pos + 5], "big"), pos + 5
    if low == 27:
        return int.from_bytes(b[pos + 1 : pos + 9], "big"), pos + 9
    raise CsilDecodeError("csilgen: bad head")


# The smallest argument each long head form may carry; a smaller one fits a
# shorter head. Only the key heads are checked: a key with two byte forms would
# defeat the canonical-order check.
_CSIL_HEAD_MINIMUM = {24: 24, 25: 0x100, 26: 0x10000, 27: 0x100000000}


def _csil_head_is_shortest(b: bytes, pos: int) -> bool:
    ib = b[pos]
    minimum = _CSIL_HEAD_MINIMUM.get(ib & 0x1F)
    if minimum is None or ib >> 5 == 7:
        return True
    arg, _ = _csil_read_arg(b, pos, ib & 0x1F)
    return arg >= minimum


def _csil_dec(b: bytes, pos: int, depth: int):
    if depth > 64:
        raise CsilDecodeError("csilgen: nesting limit exceeded")
    if pos >= len(b):
        raise CsilDecodeError("csilgen: unexpected end of input")
    ib = b[pos]
    major = ib >> 5
    low = ib & 0x1F
    if major == 7:
        if low == 20:
            return False, pos + 1
        if low == 21:
            return True, pos + 1
        if low in (22, 23):
            return None, pos + 1
        if low in (25, 26, 27) and len(b) - pos - 1 < {25: 2, 26: 4, 27: 8}[low]:
            raise CsilDecodeError("csilgen: truncated float")
        if low == 25:
            return struct.unpack(">e", b[pos + 1 : pos + 3])[0], pos + 3
        if low == 26:
            return struct.unpack(">f", b[pos + 1 : pos + 5])[0], pos + 5
        if low == 27:
            return struct.unpack(">d", b[pos + 1 : pos + 9])[0], pos + 9
        raise CsilDecodeError("csilgen: unsupported simple value")
    arg, pos = _csil_read_arg(b, pos, low)
    if major == 0:
        return arg, pos
    if major == 1:
        return -1 - arg, pos
    if major == 2:
        if arg > len(b) - pos:
            raise CsilDecodeError("csilgen: truncated byte string")
        return bytes(b[pos : pos + arg]), pos + arg
    if major == 3:
        if arg > len(b) - pos:
            raise CsilDecodeError("csilgen: truncated text string")
        try:
            return b[pos : pos + arg].decode("utf-8"), pos + arg
        except UnicodeDecodeError:
            raise CsilDecodeError("csilgen: invalid UTF-8 in text string") from None
    if major == 4:
        if arg > len(b) - pos:
            raise CsilDecodeError("csilgen: array length exceeds remaining input")
        items = []
        for _ in range(arg):
            item, pos = _csil_dec(b, pos, depth + 1)
            items.append(item)
        return items, pos
    if major == 5:
        if arg > len(b) - pos:
            raise CsilDecodeError("csilgen: map length exceeds remaining input")
        result = _CsilWireMap()
        previous = None
        for _ in range(arg):
            start = pos
            key, pos = _csil_dec(b, pos, depth + 1)
            if not _csil_head_is_shortest(b, start):
                raise CsilDecodeError("csil cbor: map key is not in shortest form")
            # Comparing each raw key with the one before keeps the order check O(n);
            # a dynamic-map decoder reads the flag, a record decoder ignores it.
            raw = b[start:pos]
            if previous is not None and raw <= previous:
                result.canonical = False
            previous = raw
            val, pos = _csil_dec(b, pos, depth + 1)
            try:
                repeated = key in result
            except TypeError:
                raise CsilDecodeError("csilgen: map key is not hashable") from None
            if repeated:
                raise CsilDecodeError(f"csil cbor: duplicate key {key!r}")
            result[key] = val
        return result, pos
    if major == 6:
        inner, pos = _csil_dec(b, pos, depth + 1)
        return CborTag(arg, inner), pos
    raise CsilDecodeError("csilgen: bad major type")


def cbor_decode(data: bytes) -> Any:
    """Decode canonical CBOR bytes into a value tree."""
    value, pos = _csil_dec(data, 0, 0)
    if pos != len(data):
        raise CsilDecodeError("csilgen: trailing bytes")
    return value


# The value-tree type-check gate every scalar field decode passes through: the
# tree already parsed the CBOR major type (bytes/str/int/float/bool/None/list/
# dict/CborTag), so these only need to confirm the declared CSIL type matches
# before the value is trusted by the generated dataclass — matching the Rust
# generator's `cbor_as_*` strictness (e.g. `cbor_as_bytes` rejects Text).
def _csil_expect_int(v: Any) -> int:
    # bool is an int subclass in Python, so it is rejected explicitly here —
    # CSIL's bool and int/nint are distinct wire types (CBOR major 7 vs 0/1).
    if isinstance(v, bool) or not isinstance(v, int):
        raise CsilDecodeError(f"csil cbor: expected int, got {type(v).__name__}")
    return v


def _csil_expect_uint(v: Any) -> int:
    if isinstance(v, bool) or not isinstance(v, int) or v < 0:
        raise CsilDecodeError(f"csil cbor: expected uint, got {type(v).__name__}")
    return v


def _csil_expect_float(v: Any) -> float:
    if isinstance(v, bool) or not isinstance(v, (int, float)):
        raise CsilDecodeError(f"csil cbor: expected float, got {type(v).__name__}")
    return float(v)


def _csil_expect_bool(v: Any) -> bool:
    if not isinstance(v, bool):
        raise CsilDecodeError(f"csil cbor: expected bool, got {type(v).__name__}")
    return v


def _csil_expect_text(v: Any) -> str:
    if not isinstance(v, str):
        raise CsilDecodeError(f"csil cbor: expected text, got {type(v).__name__}")
    return v


def _csil_expect_bytes(v: Any) -> bytes:
    if not isinstance(v, (bytes, bytearray)):
        raise CsilDecodeError(f"csil cbor: expected bytes, got {type(v).__name__}")
    return bytes(v)


def _csil_expect_array(v: Any) -> list:
    if not isinstance(v, list):
        raise CsilDecodeError(f"csil cbor: expected array, got {type(v).__name__}")
    return v


class _CsilMap(dict):
    # A record decoder reads required fields as `tree["key"]`; a missing key must
    # fail as a decode error, not as a bare KeyError.
    def __missing__(self, key: Any) -> Any:
        raise CsilDecodeError(f"csil cbor: missing field {key!r}")


class _CsilWireMap(dict):
    # A decoded CBOR map, with whether its keys arrived in canonical order.
    canonical = True


class _CsilDynMap(dict):
    # Marks a dynamic map (`{ * K => V }`) for the encoder, which writes its keys in
    # canonical order; a record keeps the order the codec builds it in.
    pass


def _csil_expect_dyn_map(v: Any) -> dict:
    v = _csil_expect_map(v)
    if not getattr(v, "canonical", True):
        raise CsilDecodeError("csil cbor: map keys are not in canonical order")
    return v


def _csil_expect_map(v: Any) -> dict:
    if not isinstance(v, dict):
        raise CsilDecodeError(f"csil cbor: expected map, got {type(v).__name__}")
    return v


def _csil_expect_tuple_array(v: Any, arity: int) -> list:
    arr = _csil_expect_array(v)
    if len(arr) != arity:
        raise CsilDecodeError(
            f"csil cbor: expected {arity}-element tuple, got {len(arr)} elements"
        )
    return arr


def _csil_expect_tag(v: Any, tag: int) -> Any:
    if not isinstance(v, CborTag) or v.tag != tag:
        raise CsilDecodeError(f"csil cbor: expected CBOR tag {tag}")
    return v.value


# A literal-typed union variant (e.g. `"pending"` in `text / "pending" / ...`) has
# no CBOR shape of its own to check — its wire value is indistinguishable from its
# base type's. The variant index already selects which literal was declared, so
# this only needs to confirm the decoded value actually equals that literal,
# rejecting a payload that claims an index but carries the wrong value.
def _csil_expect_literal(v: Any, expected: Any) -> Any:
    if v != expected:
        raise CsilDecodeError(f"csil cbor: literal mismatch, expected {expected!r}, got {v!r}")
    return expected


# Marks the "general" (non-literal) arm within one isinstance-type group of an
# inline choice — see `_csil_encode_choice`. Any distinct object works, since it
# is only ever compared by identity.
_CSIL_CHOICE_GENERAL = object()


# Encodes an inline (anonymous) choice field — a record field, array element, map
# value, or tuple element typed directly as `a / b / c` rather than through a
# named rule — as a tagged sum `[variant_index, value]`. Mirrors a named union's
# own `_encode_<u>_value`, but built from data supplied at the call site instead
# of a per-name top-level function (an inline choice has no declared name to hang
# one off of). `groups` is an ordered list of `(isinstance_type, arms)` pairs,
# arms grouped by their shared Python runtime type exactly like a named union's
# own grouping (Go forbids/`isinstance` would double-match on a shared type
# otherwise); `arms` is an ordered list of `(literal_or_GENERAL, index,
# encode_fn)` — a literal arm's own declared value is checked first and wins on
# collision with the general arm, matching the named union's literal-first
# precedence.
def _csil_encode_choice(v: Any, groups: Any) -> list:
    for py_type, arms in groups:
        if isinstance(v, py_type):
            general = None
            for literal, idx, enc in arms:
                if literal is _CSIL_CHOICE_GENERAL:
                    general = (idx, enc)
                    continue
                if v == literal:
                    return [idx, enc(v)]
            if general is not None:
                idx, enc = general
                return [idx, enc(v)]
    raise ValueError("csil cbor: value does not match any choice variant")


# Decodes an inline choice's tagged sum `[variant_index, value]`, the decode
# inverse of `_csil_encode_choice` and the inline mirror of a named union's own
# `_decode_<u>_value`. `decoders` maps each declared arm's index to its decode
# function.
def _csil_decode_choice(tree: Any, decoders: Any) -> Any:
    if not isinstance(tree, (list, tuple)) or len(tree) != 2:
        raise CsilDecodeError("csil cbor: choice expects a 2-element array")
    idx, val = tree[0], tree[1]
    dec = decoders.get(idx)
    if dec is None:
        raise CsilDecodeError(f"csil cbor: unknown choice variant {idx!r}")
    return dec(val)


# Decodes an inline all-literal choice (an enum): validates the CBOR major type
# via `expect` (one of the `_csil_expect_*` gates above) then confirms membership
# in the declared literal set, matching a named enum's own `_decode_<e>_value`.
def _csil_decode_enum(v: Any, members: Any, expect: Any) -> Any:
    v = expect(v)
    if v not in members:
        raise CsilDecodeError(f"csil cbor: unknown value {v!r}")
    return v


def _csil_ts_to_text(dt: Any) -> str:
    # A naive datetime has no instant: `astimezone` would guess the host's local
    # zone, so two hosts could write different bytes for the same value.
    if not isinstance(dt, datetime) or dt.utcoffset() is None:
        raise ValueError("csil cbor: a timestamp must be a tz-aware datetime")
    try:
        utc = dt.astimezone(timezone.utc)
    except OverflowError:
        raise ValueError("csil cbor: timestamp is outside years 0001-9999 in UTC") from None
    text = (
        f"{utc.year:04d}-{utc.month:02d}-{utc.day:02d}"
        f"T{utc.hour:02d}:{utc.minute:02d}:{utc.second:02d}"
    )
    if utc.microsecond % 1000 == 0 and utc.microsecond:
        text += f".{utc.microsecond // 1000:03d}"
    elif utc.microsecond:
        text += f".{utc.microsecond:06d}"
    return text + "Z"


_CSIL_ASCII_DIGITS = "0123456789"
_CSIL_MONTH_DAYS = (31, 28, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31)


# `int()` also reads non-ASCII digits (e.g. full-width), which the contract forbids.
def _csil_ts_field(text: str, start: int, width: int) -> int:
    part = text[start:start + width]
    if len(part) != width or any(c not in _CSIL_ASCII_DIGITS for c in part):
        raise CsilDecodeError(f"csil cbor: invalid RFC 3339 timestamp {text!r}")
    return int(part)


# `datetime.fromisoformat` accepts shapes the contract forbids (a space for `T`, no
# offset, week dates), so the grammar is read field by field instead.
def _csil_ts_from_text(text: Any) -> Any:
    if not isinstance(text, str):
        raise CsilDecodeError(
            f"csil cbor: timestamp content must be text, got {type(text).__name__}"
        )
    bad = CsilDecodeError(f"csil cbor: invalid RFC 3339 timestamp {text!r}")
    if len(text) < 20 or text[4] != "-" or text[7] != "-" or text[10] not in "Tt":
        raise bad
    if text[13] != ":" or text[16] != ":":
        raise bad
    year = _csil_ts_field(text, 0, 4)
    month = _csil_ts_field(text, 5, 2)
    day = _csil_ts_field(text, 8, 2)
    hour = _csil_ts_field(text, 11, 2)
    minute = _csil_ts_field(text, 14, 2)
    second = _csil_ts_field(text, 17, 2)
    pos = 19
    micros = 0
    if text[pos] == ".":
        end = pos + 1
        while end < len(text) and text[end] in _CSIL_ASCII_DIGITS:
            end += 1
        fraction = text[pos + 1:end]
        if not 1 <= len(fraction) <= 9:
            raise bad
        # `datetime` holds microseconds; a decoder never rounds or cuts a digit.
        if fraction[6:].strip("0"):
            raise CsilDecodeError(f"csil cbor: timestamp {text!r} is finer than microseconds")
        micros = int(fraction[:6].ljust(6, "0"))
        pos = end
    zone = text[pos:]
    if zone in ("Z", "z"):
        offset = 0
    elif len(zone) == 6 and zone[0] in "+-" and zone[3] == ":":
        offset_hour = _csil_ts_field(zone, 1, 2)
        offset_minute = _csil_ts_field(zone, 4, 2)
        if offset_hour > 23 or offset_minute > 59:
            raise bad
        offset = offset_hour * 60 + offset_minute
        if zone[0] == "-":
            offset = -offset
    else:
        raise bad
    leap = year % 4 == 0 and (year % 100 != 0 or year % 400 == 0)
    if not 1 <= month <= 12:
        raise bad
    month_days = 29 if month == 2 and leap else _CSIL_MONTH_DAYS[month - 1]
    if not 1 <= day <= month_days or hour > 23 or minute > 59 or second > 59:
        raise bad
    # A written year 0000 is refused by `datetime` itself, as the contract requires.
    try:
        local = datetime(year, month, day, hour, minute, second, micros, tzinfo=timezone.utc)
        return local - timedelta(minutes=offset)
    except (ValueError, OverflowError):
        raise CsilDecodeError(
            f"csil cbor: timestamp {text!r} is outside years 0001-9999"
        ) from None


def _csil_ts_from_tree(node: Any) -> Any:
    return _csil_ts_from_text(_csil_expect_tag(node, 0))


def _csil_decimal_to_pair(d: Any) -> list:
    # tag-4 decimal fraction: [exponent, mantissa], value = mantissa * 10**exponent.
    sign, digits, exp = d.as_tuple()
    mant = 0
    for digit in digits:
        mant = mant * 10 + digit
    if sign:
        mant = -mant
    return [exp, mant]


def _csil_decimal_from_tree(node: Any) -> Any:
    pair = _csil_expect_tag(node, 4)
    if not isinstance(pair, list) or len(pair) != 2:
        raise CsilDecodeError("csil cbor: tag 4 content must be [exponent, mantissa]")
    exponent = _csil_expect_int(pair[0])
    mantissa = _csil_expect_int(pair[1])
    return Decimal(mantissa).scaleb(exponent)"#;

/// The `expect` gate `uniform_enum_expect_fn` falls back to for an all-literal
/// choice whose declared vocabulary mixes CBOR-scalar kinds (`"pending" /
/// "shipped" / 0 / 1`). Kept out of `CBOR_RUNTIME_PYTHON` and emitted only when
/// some generated decode references it, so a spec with no mixed-kind enum gets a
/// codec byte-identical to output from before this gate existed.
const ENUM_SCALAR_GATE_PYTHON: &str = r#"# The `expect` gate for an all-literal choice whose declared vocabulary mixes CBOR-
# scalar kinds (e.g. `"pending" / "shipped" / 0 / 1` mixes text and int) — no single
# `_csil_expect_*` gate covers every declared kind, so this only rejects a value
# with no scalar shape any literal could hold (an array/map/CBOR-tag); the actual
# per-member validation happens in the membership check that follows, in
# `_csil_decode_enum` or a named enum's own `_decode_<e>_value`, which naturally
# handles a mixed-type members tuple.
def _csil_expect_enum_scalar(v: Any) -> Any:
    if isinstance(v, (list, dict, CborTag)):
        raise CsilDecodeError(f"csil cbor: expected a scalar enum value, got {type(v).__name__}")
    return v"#;

#[cfg(test)]
mod tests {
    use super::*;
    use csilgen_common::{CsilRule, CsilRuleType, CsilSpecSerialized};
    use std::collections::HashMap;

    #[test]
    fn decoder_rejects_bad_heads_depth_counts_and_invalid_text() {
        assert!(CBOR_RUNTIME_PYTHON.contains("nesting limit exceeded"));
        assert!(CBOR_RUNTIME_PYTHON.contains("truncated argument"));
        assert!(CBOR_RUNTIME_PYTHON.contains("array length exceeds remaining input"));
        assert!(CBOR_RUNTIME_PYTHON.contains(".decode(\"utf-8\")"));
    }

    fn create_test_config(use_pydantic: bool) -> GeneratorConfig {
        let mut options = HashMap::new();
        options.insert(
            "use_pydantic".to_string(),
            serde_json::Value::Bool(use_pydantic),
        );

        GeneratorConfig {
            target: "python".to_string(),
            output_dir: "/tmp/test".to_string(),
            options,
        }
    }

    fn create_test_position() -> csilgen_common::CsilPosition {
        csilgen_common::CsilPosition {
            line: 1,
            column: 1,
            offset: 0,
        }
    }

    #[test]
    fn test_all_cddl_numeric_builtins_map() {
        // nint and the sized floats are valid CDDL builtins; they must map, not error.
        let generator = PythonGenerator::new(&create_test_config(false));
        for (builtin, expected) in [
            ("nint", "int"),
            ("float16", "float"),
            ("float32", "float"),
            ("float64", "float"),
        ] {
            assert_eq!(generator.map_builtin_type(builtin).unwrap(), expected);
        }
    }

    /// An optional `bytes` field carries three distinct states — absent,
    /// present-and-empty, present-and-non-empty — and the codec must decide presence by
    /// whether the value is set, never by whether it is non-empty (cbor-wire-contract.md
    /// "Optional fields"). `if csil_x:` would treat `b""` as absent; the emitted guard
    /// must be `is not None` so a caller's "replace this with nothing" survives.
    #[test]
    fn optional_bytes_encodes_on_presence_not_emptiness() {
        let spec = CsilSpecSerialized {
            rules: vec![CsilRule {
                name: "UpdateRequest".to_string(),
                rule_type: CsilRuleType::GroupDef(CsilGroupExpression {
                    compact: false,
                    entries: vec![
                        CsilGroupEntry {
                            key: Some(CsilGroupKey::Bare("id".to_string())),
                            value_type: CsilTypeExpression::Builtin("text".to_string()),
                            occurrence: None,
                            metadata: vec![],
                            doc_comments: Vec::new(),
                        },
                        CsilGroupEntry {
                            key: Some(CsilGroupKey::Bare("payload".to_string())),
                            value_type: CsilTypeExpression::Builtin("bytes".to_string()),
                            occurrence: Some(CsilOccurrence::Optional),
                            metadata: vec![],
                            doc_comments: Vec::new(),
                        },
                    ],
                }),
                position: create_test_position(),
                doc_comments: Vec::new(),
            }],
            source_content: None,
            service_count: 0,
            fields_with_metadata_count: 0,
            declared_names: Default::default(),
        };

        let result =
            generate_python_code_from_serialized(&spec, &create_test_config(false)).unwrap();
        let types = &result
            .iter()
            .find(|f| f.path == "types.py")
            .unwrap()
            .content;
        let codec = &result
            .iter()
            .find(|f| f.path == "codec.py")
            .unwrap()
            .content;

        // `Optional` distinguishes None (absent) from `b""` (present-and-empty).
        assert!(
            types.contains("payload: Optional[bytes] = None"),
            "optional bytes needs a presence-carrying type:\n{types}"
        );
        // Encode gates on `is not None`, never on truthiness.
        assert!(
            codec.contains("if csil_x is not None:"),
            "encode must gate on presence, not emptiness:\n{codec}"
        );
        assert!(
            !codec.contains("if csil_x:"),
            "encode must not gate on truthiness -- b\"\" is present:\n{codec}"
        );
        // Decode maps a missing key to None but keeps a present zero-length byte string
        // as `b""`, so the three states stay distinct.
        assert!(
            codec.contains(
                "payload=(None if tree.get(\"payload\") is None else _csil_expect_bytes(tree[\"payload\"]))"
            ),
            "decode must gate on key presence:\n{codec}"
        );
    }

    #[test]
    fn test_generate_simple_dataclass() {
        let spec = CsilSpecSerialized {
            rules: vec![CsilRule {
                name: "User".to_string(),
                rule_type: CsilRuleType::GroupDef(CsilGroupExpression {
                    compact: false,
                    entries: vec![
                        CsilGroupEntry {
                            key: Some(CsilGroupKey::Bare("name".to_string())),
                            value_type: CsilTypeExpression::Builtin("text".to_string()),
                            occurrence: None,
                            metadata: vec![],
                            doc_comments: Vec::new(),
                        },
                        CsilGroupEntry {
                            key: Some(CsilGroupKey::Bare("email".to_string())),
                            value_type: CsilTypeExpression::Builtin("text".to_string()),
                            occurrence: Some(CsilOccurrence::Optional),
                            metadata: vec![],
                            doc_comments: Vec::new(),
                        },
                    ],
                }),
                position: create_test_position(),
                doc_comments: Vec::new(),
            }],
            source_content: None,
            service_count: 0,
            fields_with_metadata_count: 0,
            declared_names: Default::default(),
        };

        let config = create_test_config(false);
        let result = generate_python_code_from_serialized(&spec, &config).unwrap();

        assert_eq!(result.len(), 3); // types.py, codec.py, and __init__.py

        let types_file = result.iter().find(|f| f.path == "types.py").unwrap();
        assert!(types_file.content.contains("@dataclass"));
        assert!(types_file.content.contains("class User:"));
        assert!(types_file.content.contains("name: str"));
        assert!(types_file.content.contains("email: Optional[str] = None"));
        assert!(types_file.content.contains("def to_dict"));
        assert!(types_file.content.contains("def from_dict"));
    }

    #[test]
    fn test_generate_pydantic_model() {
        let spec = CsilSpecSerialized {
            rules: vec![CsilRule {
                name: "User".to_string(),
                rule_type: CsilRuleType::GroupDef(CsilGroupExpression {
                    compact: false,
                    entries: vec![CsilGroupEntry {
                        key: Some(CsilGroupKey::Bare("name".to_string())),
                        value_type: CsilTypeExpression::Builtin("text".to_string()),
                        occurrence: None,
                        metadata: vec![
                            CsilFieldMetadata::Description("User's full name".to_string()),
                            CsilFieldMetadata::Constraint(CsilValidationConstraint::MinLength(1)),
                        ],
                        doc_comments: Vec::new(),
                    }],
                }),
                position: create_test_position(),
                doc_comments: Vec::new(),
            }],
            source_content: None,
            service_count: 0,
            fields_with_metadata_count: 1,
            declared_names: Default::default(),
        };

        let config = create_test_config(true);
        let result = generate_python_code_from_serialized(&spec, &config).unwrap();

        let types_file = result.iter().find(|f| f.path == "types.py").unwrap();
        assert!(
            types_file
                .content
                .contains("from pydantic import BaseModel")
        );
        assert!(types_file.content.contains("class User(BaseModel):"));
        assert!(types_file.content.contains("name: str = Field"));
        assert!(
            types_file
                .content
                .contains("description=\"User's full name\"")
        );
        assert!(types_file.content.contains("min_length=1"));
    }

    #[test]
    fn unidirectional_service_emits_handlers_abc_no_router() {
        let spec = CsilSpecSerialized {
            rules: vec![CsilRule {
                name: "UserService".to_string(),
                rule_type: CsilRuleType::ServiceDef(CsilServiceDefinition {
                    operations: vec![CsilServiceOperation {
                        name: "create_user".to_string(),
                        input_type: CsilTypeExpression::Builtin("text".to_string()),
                        output_type: CsilTypeExpression::Builtin("text".to_string()),
                        direction: CsilServiceDirection::Unidirectional,
                        position: create_test_position(),
                        doc_comments: Vec::new(),
                        wire_id: None,
                    }],
                    wire_id: None,
                }),
                position: create_test_position(),
                doc_comments: Vec::new(),
            }],
            source_content: None,
            service_count: 1,
            fields_with_metadata_count: 0,
            declared_names: Default::default(),
        };

        let config = create_test_config(false);
        let result = generate_python_code_from_serialized(&spec, &config).unwrap();
        let services_file = result.iter().find(|f| f.path == "services.py").unwrap();
        let content = &services_file.content;

        // ServiceError exception always emitted alongside any service.
        assert!(content.contains("class ServiceError(Exception):"));
        // No Codec when there are no channel ops.
        assert!(!content.contains("class Codec(Protocol):"));

        // Server-side handlers ABC; reverse/bidi-free service has only the
        // unary ABC method, no channel router, no encoders.
        assert!(content.contains("class UserServiceHandlers(ABC):"));
        assert!(content.contains("def create_user(self, req: str, ctx: dict) -> str:"));
        assert!(!content.contains("route_user_service_channel"));
        assert!(!content.contains("encode_user_service_create_user"));

        // The legacy Client/Server/dispatch shape must NOT reappear.
        assert!(!content.contains("UserServiceClient"));
        assert!(!content.contains("UserServiceServer"));
        assert!(!content.contains("def dispatch(self, operation: str"));
    }

    #[test]
    fn bidirectional_op_emits_channel_inbound_router_and_outbound_encoder() {
        let spec = CsilSpecSerialized {
            rules: vec![CsilRule {
                name: "Match".to_string(),
                rule_type: CsilRuleType::ServiceDef(CsilServiceDefinition {
                    operations: vec![
                        CsilServiceOperation {
                            name: "list_events".to_string(),
                            input_type: CsilTypeExpression::Builtin("text".to_string()),
                            output_type: CsilTypeExpression::Builtin("text".to_string()),
                            direction: CsilServiceDirection::Unidirectional,
                            position: create_test_position(),
                            doc_comments: Vec::new(),
                            wire_id: None,
                        },
                        CsilServiceOperation {
                            name: "play".to_string(),
                            input_type: CsilTypeExpression::Builtin("text".to_string()),
                            output_type: CsilTypeExpression::Builtin("text".to_string()),
                            direction: CsilServiceDirection::Bidirectional,
                            position: create_test_position(),
                            doc_comments: vec!["Open a play channel.".to_string()],
                            wire_id: None,
                        },
                    ],
                    wire_id: None,
                }),
                position: create_test_position(),
                doc_comments: Vec::new(),
            }],
            source_content: None,
            service_count: 1,
            fields_with_metadata_count: 0,
            declared_names: Default::default(),
        };

        let result =
            generate_python_code_from_serialized(&spec, &create_test_config(false)).unwrap();
        let content = &result
            .iter()
            .find(|f| f.path == "services.py")
            .unwrap()
            .content;

        // Codec protocol emitted exactly once at the top of the services file.
        assert!(content.contains("class Codec(Protocol):"));
        assert_eq!(content.matches("class Codec(Protocol):").count(), 1);

        // Handlers ABC contains both unidirectional (returns Output) and
        // bidirectional inbound (fire-and-forget, returns None).
        assert!(content.contains("class MatchHandlers(ABC):"));
        assert!(content.contains("def list_events(self, req: str, ctx: dict) -> str:"));
        assert!(content.contains("def play(self, msg: str, ctx: dict) -> None:"));
        // Doc comment surfaces as the method docstring.
        assert!(content.contains("\"\"\"Open a play channel.\"\"\""));

        // Router routes inbound by the verbatim CSIL operation name (matches
        // TS/Rust/Go so frames are cross-language compatible).
        assert!(content.contains(
            "def route_match_channel(handlers: MatchHandlers, codec: Codec, method: str, data: bytes, ctx: dict) -> None:"
        ));
        assert!(content.contains("if method == \"play\":"));
        assert!(content.contains("msg = codec.decode(data, str)"));
        assert!(content.contains("handlers.play(msg, ctx)"));
        assert!(content.contains("raise ServiceError(404, f\"unknown channel {method}\")"));

        // Outbound encoder for the bidirectional op (server pushes Output).
        assert!(
            content.contains("def encode_match_play(codec: Codec, msg: str) -> Tuple[str, bytes]:")
        );
        assert!(content.contains("return (\"play\", codec.encode(msg))"));
    }

    #[test]
    fn reverse_op_emits_only_outbound_encoder_no_handler_no_router_case() {
        let spec = CsilSpecSerialized {
            rules: vec![CsilRule {
                name: "Callbacks".to_string(),
                rule_type: CsilRuleType::ServiceDef(CsilServiceDefinition {
                    operations: vec![CsilServiceOperation {
                        name: "notify".to_string(),
                        input_type: CsilTypeExpression::Builtin("text".to_string()),
                        output_type: CsilTypeExpression::Builtin("text".to_string()),
                        direction: CsilServiceDirection::Reverse,
                        position: create_test_position(),
                        doc_comments: Vec::new(),
                        wire_id: None,
                    }],
                    wire_id: None,
                }),
                position: create_test_position(),
                doc_comments: Vec::new(),
            }],
            source_content: None,
            service_count: 1,
            fields_with_metadata_count: 0,
            declared_names: Default::default(),
        };

        let result =
            generate_python_code_from_serialized(&spec, &create_test_config(false)).unwrap();
        let content = &result
            .iter()
            .find(|f| f.path == "services.py")
            .unwrap()
            .content;

        // Reverse-only service: ABC body is `pass` (no inbound methods).
        assert!(content.contains("class CallbacksHandlers(ABC):"));
        assert!(content.contains("    pass\n"));
        // No inbound method named `notify` on the server side.
        assert!(!content.contains("def notify(self, "));

        // Router still exists for API consistency but has no `notify` case.
        assert!(content.contains("def route_callbacks_channel("));
        let router_start = content.find("def route_callbacks_channel(").unwrap();
        let router_body = &content[router_start..];
        assert!(!router_body.contains("if method == \"notify\":"));

        // The server-pushed encoder is present.
        assert!(
            content.contains(
                "def encode_callbacks_notify(codec: Codec, msg: str) -> Tuple[str, bytes]:"
            )
        );
        assert!(content.contains("return (\"notify\", codec.encode(msg))"));
    }

    #[test]
    fn test_field_visibility_handling() {
        let spec = CsilSpecSerialized {
            rules: vec![CsilRule {
                name: "Message".to_string(),
                rule_type: CsilRuleType::GroupDef(CsilGroupExpression {
                    compact: false,
                    entries: vec![
                        CsilGroupEntry {
                            key: Some(CsilGroupKey::Bare("content".to_string())),
                            value_type: CsilTypeExpression::Builtin("text".to_string()),
                            occurrence: None,
                            metadata: vec![CsilFieldMetadata::Visibility(
                                CsilFieldVisibility::Bidirectional,
                            )],
                            doc_comments: Vec::new(),
                        },
                        CsilGroupEntry {
                            key: Some(CsilGroupKey::Bare("timestamp".to_string())),
                            value_type: CsilTypeExpression::Builtin("int".to_string()),
                            occurrence: None,
                            metadata: vec![CsilFieldMetadata::Visibility(
                                CsilFieldVisibility::ReceiveOnly,
                            )],
                            doc_comments: Vec::new(),
                        },
                    ],
                }),
                position: create_test_position(),
                doc_comments: Vec::new(),
            }],
            source_content: None,
            service_count: 0,
            fields_with_metadata_count: 2,
            declared_names: Default::default(),
        };

        let config = create_test_config(false);
        let result = generate_python_code_from_serialized(&spec, &config).unwrap();

        let types_file = result.iter().find(|f| f.path == "types.py").unwrap();
        // The to_dict method should exclude receive-only fields
        assert!(types_file.content.contains("def to_dict"));
        // The from_dict method should include receive-only fields
        assert!(types_file.content.contains("def from_dict"));
    }

    #[test]
    fn test_field_dependencies() {
        let spec = CsilSpecSerialized {
            rules: vec![CsilRule {
                name: "ConditionalData".to_string(),
                rule_type: CsilRuleType::GroupDef(CsilGroupExpression {
                    compact: false,
                    entries: vec![
                        CsilGroupEntry {
                            key: Some(CsilGroupKey::Bare("type".to_string())),
                            value_type: CsilTypeExpression::Builtin("text".to_string()),
                            occurrence: None,
                            metadata: vec![],
                            doc_comments: Vec::new(),
                        },
                        CsilGroupEntry {
                            key: Some(CsilGroupKey::Bare("extra_data".to_string())),
                            value_type: CsilTypeExpression::Builtin("text".to_string()),
                            occurrence: Some(CsilOccurrence::Optional),
                            metadata: vec![CsilFieldMetadata::DependsOn {
                                field: "type".to_string(),
                                value: Some(CsilLiteralValue::Text("advanced".to_string())),
                            }],
                            doc_comments: Vec::new(),
                        },
                    ],
                }),
                position: create_test_position(),
                doc_comments: Vec::new(),
            }],
            source_content: None,
            service_count: 0,
            fields_with_metadata_count: 1,
            declared_names: Default::default(),
        };

        let config = create_test_config(false);
        let result = generate_python_code_from_serialized(&spec, &config).unwrap();

        let types_file = result.iter().find(|f| f.path == "types.py").unwrap();
        assert!(types_file.content.contains("def validate(self)"));
        // The embedded text value's quotes are backslash-escaped so the emitted
        // `raise ValueError(...)` is a valid Python statement.
        assert!(
            types_file
                .content
                .contains("Field 'extra_data' requires 'type' to be \\\"advanced\\\"")
        );
        assert!(types_file.content.contains("def __post_init__(self)"));
    }

    #[test]
    fn test_type_mappings() {
        let spec = CsilSpecSerialized {
            rules: vec![CsilRule {
                name: "TypeTest".to_string(),
                rule_type: CsilRuleType::GroupDef(CsilGroupExpression {
                    compact: false,
                    entries: vec![
                        CsilGroupEntry {
                            key: Some(CsilGroupKey::Bare("numbers".to_string())),
                            value_type: CsilTypeExpression::Array {
                                element_type: Box::new(CsilTypeExpression::Builtin(
                                    "int".to_string(),
                                )),
                                occurrence: None,
                            },
                            occurrence: None,
                            metadata: vec![],
                            doc_comments: Vec::new(),
                        },
                        CsilGroupEntry {
                            key: Some(CsilGroupKey::Bare("mapping".to_string())),
                            value_type: CsilTypeExpression::Map {
                                key: Box::new(CsilTypeExpression::Builtin("text".to_string())),
                                value: Box::new(CsilTypeExpression::Builtin("int".to_string())),
                                occurrence: None,
                            },
                            occurrence: None,
                            metadata: vec![],
                            doc_comments: Vec::new(),
                        },
                    ],
                }),
                position: create_test_position(),
                doc_comments: Vec::new(),
            }],
            source_content: None,
            service_count: 0,
            fields_with_metadata_count: 0,
            declared_names: Default::default(),
        };

        let config = create_test_config(false);
        let result = generate_python_code_from_serialized(&spec, &config).unwrap();

        let types_file = result.iter().find(|f| f.path == "types.py").unwrap();
        assert!(types_file.content.contains("numbers: List[int]"));
        assert!(types_file.content.contains("mapping: Dict[str, int]"));
    }

    #[test]
    fn test_union_types() {
        let spec = CsilSpecSerialized {
            rules: vec![CsilRule {
                name: "StringOrNumber".to_string(),
                rule_type: CsilRuleType::TypeChoice(vec![
                    CsilTypeExpression::Builtin("text".to_string()),
                    CsilTypeExpression::Builtin("int".to_string()),
                ]),
                position: create_test_position(),
                doc_comments: Vec::new(),
            }],
            source_content: None,
            service_count: 0,
            fields_with_metadata_count: 0,
            declared_names: Default::default(),
        };

        let config = create_test_config(false);
        let result = generate_python_code_from_serialized(&spec, &config).unwrap();

        let types_file = result.iter().find(|f| f.path == "types.py").unwrap();
        assert!(
            types_file
                .content
                .contains("StringOrNumber = Union[str, int]")
        );
    }

    #[test]
    fn test_python_naming_conventions() {
        let spec = CsilSpecSerialized {
            rules: vec![CsilRule {
                name: "test-class".to_string(),
                rule_type: CsilRuleType::GroupDef(CsilGroupExpression {
                    compact: false,
                    entries: vec![CsilGroupEntry {
                        key: Some(CsilGroupKey::Bare("field-name".to_string())),
                        value_type: CsilTypeExpression::Builtin("text".to_string()),
                        occurrence: None,
                        metadata: vec![],
                        doc_comments: Vec::new(),
                    }],
                }),
                position: create_test_position(),
                doc_comments: Vec::new(),
            }],
            source_content: None,
            service_count: 0,
            fields_with_metadata_count: 0,
            declared_names: Default::default(),
        };

        let config = create_test_config(false);
        let result = generate_python_code_from_serialized(&spec, &config).unwrap();

        let types_file = result.iter().find(|f| f.path == "types.py").unwrap();
        assert!(types_file.content.contains("class TestClass:"));
        assert!(types_file.content.contains("field_name: str"));
    }

    #[test]
    fn test_empty_spec() {
        let spec = CsilSpecSerialized {
            rules: vec![],
            source_content: None,
            service_count: 0,
            fields_with_metadata_count: 0,
            declared_names: Default::default(),
        };

        let config = create_test_config(false);
        let result = generate_python_code_from_serialized(&spec, &config).unwrap();

        assert!(result.is_empty());
    }

    #[test]
    fn test_init_file_generation() {
        let spec = CsilSpecSerialized {
            rules: vec![
                CsilRule {
                    name: "User".to_string(),
                    rule_type: CsilRuleType::GroupDef(CsilGroupExpression {
                        compact: false,
                        entries: vec![],
                    }),
                    position: create_test_position(),
                    doc_comments: Vec::new(),
                },
                CsilRule {
                    name: "UserService".to_string(),
                    rule_type: CsilRuleType::ServiceDef(CsilServiceDefinition {
                        operations: vec![],
                        wire_id: None,
                    }),
                    position: create_test_position(),
                    doc_comments: Vec::new(),
                },
            ],
            source_content: None,
            service_count: 1,
            fields_with_metadata_count: 0,
            declared_names: Default::default(),
        };

        let config = create_test_config(false);
        let result = generate_python_code_from_serialized(&spec, &config).unwrap();

        // Should have types.py, codec.py, services.py, and __init__.py — `User` is an
        // (empty) record, so the codec rides alongside the types.
        assert_eq!(result.len(), 4);

        let init_file = result.iter().find(|f| f.path == "__init__.py").unwrap();
        assert!(init_file.content.contains("from .types import *"));
        assert!(init_file.content.contains("from .codec import *"));
        assert!(init_file.content.contains("from .services import *"));
        assert!(
            init_file
                .content
                .contains("__all__ = [\"types\", \"codec\", \"services\"]")
        );
    }

    #[test]
    fn test_typedef_group_emits_dataclass_not_dict_alias() {
        // `Task = { ... }` parses to a TypeDef carrying a Group; it must become a
        // real dataclass, not a bare `Dict[str, Any]` alias.
        let spec = CsilSpecSerialized {
            rules: vec![CsilRule {
                name: "Task".to_string(),
                rule_type: CsilRuleType::TypeDef(CsilTypeExpression::Group(CsilGroupExpression {
                    compact: false,
                    entries: vec![
                        CsilGroupEntry {
                            key: Some(CsilGroupKey::Bare("uuid".to_string())),
                            value_type: CsilTypeExpression::Builtin("text".to_string()),
                            occurrence: None,
                            metadata: vec![],
                            doc_comments: Vec::new(),
                        },
                        CsilGroupEntry {
                            key: Some(CsilGroupKey::Bare("payload".to_string())),
                            value_type: CsilTypeExpression::Builtin("bytes".to_string()),
                            occurrence: None,
                            metadata: vec![],
                            doc_comments: Vec::new(),
                        },
                    ],
                })),
                position: create_test_position(),
                doc_comments: Vec::new(),
            }],
            source_content: None,
            service_count: 0,
            fields_with_metadata_count: 0,
            declared_names: Default::default(),
        };

        let result =
            generate_python_code_from_serialized(&spec, &create_test_config(false)).unwrap();
        let types_file = result.iter().find(|f| f.path == "types.py").unwrap();
        assert!(types_file.content.contains("@dataclass"));
        assert!(types_file.content.contains("class Task:"));
        assert!(types_file.content.contains("uuid: str"));
        assert!(types_file.content.contains("payload: bytes"));
        assert!(!types_file.content.contains("Task = Dict[str, Any]"));
    }

    fn record_rule(name: &str, fields: Vec<(&str, CsilTypeExpression)>) -> CsilRule {
        CsilRule {
            name: name.to_string(),
            rule_type: CsilRuleType::GroupDef(CsilGroupExpression {
                compact: false,
                entries: fields
                    .into_iter()
                    .map(|(key, value_type)| CsilGroupEntry {
                        key: Some(CsilGroupKey::Bare(key.to_string())),
                        value_type,
                        occurrence: None,
                        metadata: Vec::new(),
                        doc_comments: Vec::new(),
                    })
                    .collect(),
            }),
            position: create_test_position(),
            doc_comments: Vec::new(),
        }
    }

    fn service_spec_with_union_op() -> CsilSpecSerialized {
        CsilSpecSerialized {
            rules: vec![
                // The request/response must be real records so the typed client can
                // call their generated `to_cbor`/`from_cbor`.
                record_rule(
                    "SubmitTaskRequest",
                    vec![("queue", CsilTypeExpression::Builtin("text".to_string()))],
                ),
                record_rule(
                    "SubmitTaskResponse",
                    vec![("uuid", CsilTypeExpression::Builtin("text".to_string()))],
                ),
                CsilRule {
                    name: "CorndogsService".to_string(),
                    rule_type: CsilRuleType::ServiceDef(CsilServiceDefinition {
                        operations: vec![CsilServiceOperation {
                            name: "SubmitTask".to_string(),
                            input_type: CsilTypeExpression::Reference(
                                "SubmitTaskRequest".to_string(),
                            ),
                            output_type: CsilTypeExpression::Choice(vec![
                                CsilTypeExpression::Reference("SubmitTaskResponse".to_string()),
                                CsilTypeExpression::Reference("ServiceError".to_string()),
                            ]),
                            direction: CsilServiceDirection::Unidirectional,
                            position: create_test_position(),
                            doc_comments: Vec::new(),
                            wire_id: None,
                        }],
                        wire_id: None,
                    }),
                    position: create_test_position(),
                    doc_comments: Vec::new(),
                },
            ],
            source_content: None,
            service_count: 1,
            fields_with_metadata_count: 0,
            declared_names: Default::default(),
        }
    }

    #[test]
    fn test_python_client_target_emits_typed_client() {
        let spec = service_spec_with_union_op();
        let mut config = create_test_config(false);
        config.target = "python-client".to_string();

        let result = generate_python_code_from_serialized(&spec, &config).unwrap();
        let client = result
            .iter()
            .find(|f| f.path == "client.py")
            .expect("client.py emitted");
        assert!(client.content.contains("class Transport(Protocol):"));
        // The carrier seam is a dumb byte mover: req bytes in, response bytes out.
        assert!(
            client
                .content
                .contains("def call(self, service: str, method: str, req: bytes) -> bytes: ...")
        );
        assert!(client.content.contains("class CorndogsClient:"));
        // The client imports the codec so the records carry to_cbor/from_cbor.
        assert!(client.content.contains("from .codec import *"));
        // Success type is stripped from the `/ ServiceError` union; the typed client
        // serializes the request and deserializes the response over the byte seam.
        assert!(
            client
                .content
                .contains("def submit_task(self, req: SubmitTaskRequest) -> SubmitTaskResponse:")
        );
        assert!(client.content.contains(
            "variant, payload = self._transport.call_reply(\"CorndogsService\", \"SubmitTask\", req.to_cbor())\n        return SubmitTaskResponse.from_cbor(resolve_rpc_reply(\"CorndogsService\", \"SubmitTask\", variant, payload))"
        ));
        // The old object-passing seam must not reappear.
        assert!(!client.content.contains("\"SubmitTask\", req)"));
        // The server handler surface must not be emitted for the client target.
        assert!(!result.iter().any(|f| f.path == "services.py"));
        // The codec rides alongside the client.
        assert!(result.iter().any(|f| f.path == "codec.py"));
    }

    /// Default `client_style` (`both`) ships the unchanged sync client PLUS an async
    /// twin at `client_async.py` whose every public symbol carries an `Async` marker
    /// so the two coexist in one package barrel without colliding.
    #[test]
    fn async_twin_emitted_by_default_with_marked_symbols() {
        let spec = service_spec_with_union_op();
        let mut config = create_test_config(false);
        config.target = "python-client".to_string();

        let result = generate_python_code_from_serialized(&spec, &config).unwrap();

        // Sync client at the canonical path is unchanged: blocking `def`, plain names.
        let sync = result
            .iter()
            .find(|f| f.path == "client.py")
            .expect("client.py emitted");
        assert!(sync.content.contains("class Transport(Protocol):"));
        assert!(sync.content.contains("class CorndogsClient:"));
        assert!(
            sync.content
                .contains("def submit_task(self, req: SubmitTaskRequest) -> SubmitTaskResponse:")
        );

        // Async twin at a separate path: marked symbols, `async def`, awaited seam.
        let twin = result
            .iter()
            .find(|f| f.path == "client_async.py")
            .expect("client_async.py emitted");
        assert!(twin.content.contains("class AsyncTransport(Protocol):"));
        assert!(
            twin.content.contains(
                "async def call(self, service: str, method: str, req: bytes) -> bytes: ..."
            )
        );
        assert!(twin.content.contains("class CorndogsAsyncClient:"));
        assert!(
            twin.content
                .contains("def __init__(self, transport: AsyncTransport):")
        );
        assert!(twin.content.contains(
            "async def submit_task(self, req: SubmitTaskRequest) -> SubmitTaskResponse:"
        ));
        // Only the seam is awaited; the codec `from_cbor` stays synchronous.
        assert!(twin.content.contains(
            "variant, payload = await self._transport.call_reply(\"CorndogsService\", \"SubmitTask\", req.to_cbor())\n        return SubmitTaskResponse.from_cbor(resolve_rpc_reply(\"CorndogsService\", \"SubmitTask\", variant, payload))"
        ));
        // The twin must not redefine the sync names that would shadow on import.
        assert!(!twin.content.contains("class Transport(Protocol):"));
        assert!(!twin.content.contains("class CorndogsClient:"));

        // The package barrel registers the twin alongside the sync client.
        let init = result
            .iter()
            .find(|f| f.path == "__init__.py")
            .expect("__init__.py emitted");
        assert!(init.content.contains("from .client import *"));
        assert!(init.content.contains("from .client_async import *"));
    }

    /// `client_style = "async"` is a DROP-IN: the async client lives at the canonical
    /// `client.py` with the canonical symbol names (just async), and no twin appears.
    #[test]
    fn client_style_async_is_drop_in_at_canonical_path() {
        let spec = service_spec_with_union_op();
        let mut config = create_test_config(false);
        config.target = "python-client".to_string();
        config
            .options
            .insert("client_style".to_string(), serde_json::json!("async"));

        let result = generate_python_code_from_serialized(&spec, &config).unwrap();

        // No separate twin file in drop-in mode.
        assert!(!result.iter().any(|f| f.path == "client_async.py"));

        let client = result
            .iter()
            .find(|f| f.path == "client.py")
            .expect("client.py emitted");
        // Canonical names, but async.
        assert!(client.content.contains("class Transport(Protocol):"));
        assert!(client.content.contains("class CorndogsClient:"));
        assert!(
            client.content.contains(
                "async def call(self, service: str, method: str, req: bytes) -> bytes: ..."
            )
        );
        assert!(client.content.contains(
            "async def submit_task(self, req: SubmitTaskRequest) -> SubmitTaskResponse:"
        ));
        assert!(client.content.contains(
            "variant, payload = await self._transport.call_reply(\"CorndogsService\", \"SubmitTask\", req.to_cbor())\n        return SubmitTaskResponse.from_cbor(resolve_rpc_reply(\"CorndogsService\", \"SubmitTask\", variant, payload))"
        ));
        // No async-marked symbols in drop-in mode.
        assert!(!client.content.contains("AsyncTransport"));
        assert!(!client.content.contains("CorndogsAsyncClient"));
    }

    /// `client_style = "sync"` suppresses the twin: today's output verbatim.
    #[test]
    fn client_style_sync_suppresses_the_twin() {
        let spec = service_spec_with_union_op();
        let mut config = create_test_config(false);
        config.target = "python-client".to_string();
        config
            .options
            .insert("client_style".to_string(), serde_json::json!("sync"));

        let result = generate_python_code_from_serialized(&spec, &config).unwrap();
        assert!(!result.iter().any(|f| f.path == "client_async.py"));
        let client = result
            .iter()
            .find(|f| f.path == "client.py")
            .expect("client.py emitted");
        assert!(client.content.contains("class CorndogsClient:"));
        // No async surface at all in sync mode.
        assert!(!client.content.contains("async def"));
        assert!(!client.content.contains("await self._transport"));
        assert!(!client.content.contains("Async"));
    }

    /// An unrecognized `client_style` fails the whole run with an error that names
    /// the option — validated early, before any file is emitted.
    #[test]
    fn client_style_invalid_value_is_rejected() {
        let spec = service_spec_with_union_op();
        let mut config = create_test_config(false);
        config.target = "python-client".to_string();
        config
            .options
            .insert("client_style".to_string(), serde_json::json!("blocking"));

        let err = generate_python_code_from_serialized(&spec, &config)
            .expect_err("invalid client_style must fail generation");
        assert!(
            err.to_string().contains("client_style"),
            "error must mention client_style, got: {err}"
        );
    }

    #[test]
    fn test_python_server_alias_and_typesonly() {
        let spec = service_spec_with_union_op();

        let mut config = create_test_config(false);
        config.target = "python-server".to_string();
        let result = generate_python_code_from_serialized(&spec, &config).unwrap();
        assert!(result.iter().any(|f| f.path == "services.py"));
        assert!(!result.iter().any(|f| f.path == "client.py"));

        let mut config = create_test_config(false);
        config.target = "python-typesonly".to_string();
        let result = generate_python_code_from_serialized(&spec, &config).unwrap();
        assert!(!result.iter().any(|f| f.path == "services.py"));
        assert!(!result.iter().any(|f| f.path == "client.py"));
    }

    #[test]
    fn test_unknown_python_subtarget_errors() {
        let spec = service_spec_with_union_op();
        let mut config = create_test_config(false);
        config.target = "python-bogus".to_string();
        assert!(generate_python_code_from_serialized(&spec, &config).is_err());
    }

    /// Build a one-field dataclass spec whose single field carries the given
    /// type and metadata, so constraint/type tests stay terse.
    fn one_field_spec(
        field: &str,
        value_type: CsilTypeExpression,
        metadata: Vec<CsilFieldMetadata>,
    ) -> CsilSpecSerialized {
        CsilSpecSerialized {
            rules: vec![CsilRule {
                name: "Sample".to_string(),
                rule_type: CsilRuleType::GroupDef(CsilGroupExpression {
                    compact: false,
                    entries: vec![CsilGroupEntry {
                        key: Some(CsilGroupKey::Bare(field.to_string())),
                        value_type,
                        occurrence: None,
                        metadata,
                        doc_comments: Vec::new(),
                    }],
                }),
                position: create_test_position(),
                doc_comments: Vec::new(),
            }],
            source_content: None,
            service_count: 0,
            fields_with_metadata_count: 0,
            declared_names: Default::default(),
        }
    }

    fn types_content(spec: &CsilSpecSerialized, config: &GeneratorConfig) -> String {
        let result = generate_python_code_from_serialized(spec, config).unwrap();
        result
            .iter()
            .find(|f| f.path == "types.py")
            .unwrap()
            .content
            .clone()
    }

    #[test]
    fn timestamp_maps_to_tz_aware_datetime_with_import() {
        let spec = one_field_spec(
            "created_at",
            CsilTypeExpression::Builtin("timestamp".to_string()),
            vec![],
        );
        let content = types_content(&spec, &create_test_config(false));
        assert!(content.contains("from datetime import datetime"));
        assert!(content.contains("created_at: datetime"));
        // UTC documentation is emitted whenever timestamps are present.
        assert!(content.contains("tz-aware") && content.contains("UTC"));
    }

    #[test]
    fn decimal_and_timestamp_bounds_are_typed_not_bare_strings() {
        // user = { balance: decimal .ge "0.00",
        //          created_at: timestamp .ge "1970-01-01T00:00:00Z" }
        let spec = CsilSpecSerialized {
            rules: vec![CsilRule {
                name: "User".to_string(),
                rule_type: CsilRuleType::GroupDef(CsilGroupExpression {
                    compact: false,
                    entries: vec![
                        CsilGroupEntry {
                            key: Some(CsilGroupKey::Bare("balance".to_string())),
                            value_type: CsilTypeExpression::Constrained {
                                base_type: Box::new(CsilTypeExpression::Builtin(
                                    "decimal".to_string(),
                                )),
                                constraints: vec![CsilControlOperator::GreaterEqual(
                                    CsilLiteralValue::Text("0.00".to_string()),
                                )],
                            },
                            occurrence: None,
                            metadata: Vec::new(),
                            doc_comments: Vec::new(),
                        },
                        CsilGroupEntry {
                            key: Some(CsilGroupKey::Bare("created_at".to_string())),
                            value_type: CsilTypeExpression::Constrained {
                                base_type: Box::new(CsilTypeExpression::Builtin(
                                    "timestamp".to_string(),
                                )),
                                constraints: vec![CsilControlOperator::GreaterEqual(
                                    CsilLiteralValue::Text("1970-01-01T00:00:00Z".to_string()),
                                )],
                            },
                            occurrence: None,
                            metadata: Vec::new(),
                            doc_comments: Vec::new(),
                        },
                    ],
                }),
                position: create_test_position(),
                doc_comments: Vec::new(),
            }],
            source_content: None,
            service_count: 0,
            fields_with_metadata_count: 0,
            declared_names: Default::default(),
        };

        let content = types_content(&spec, &create_test_config(false));

        // The bounds must be reconstructed as the field's Python type, not
        // compared against a bare `str` (which raises `TypeError` at runtime).
        assert!(
            content.contains("self.balance < Decimal(\"0.00\")"),
            "decimal bound must be a Decimal(...), got:\n{content}"
        );
        assert!(
            content.contains(
                "self.created_at < datetime.fromisoformat(\"1970-01-01T00:00:00Z\".replace(\"Z\", \"+00:00\"))"
            ),
            "timestamp bound must be a datetime.fromisoformat(...), got:\n{content}"
        );
        // A bare string comparison is exactly the bug being fixed.
        assert!(!content.contains("self.balance < \"0.00\""));
        assert!(!content.contains("self.created_at < \"1970-01-01T00:00:00Z\""));
        // The constructors require their imports.
        assert!(content.contains("from decimal import Decimal"));
        assert!(content.contains("from datetime import datetime"));
    }

    #[test]
    fn decimal_always_maps_to_stdlib_decimal_no_helper() {
        let spec = one_field_spec(
            "amount",
            CsilTypeExpression::Builtin("decimal".to_string()),
            vec![],
        );
        let content = types_content(&spec, &create_test_config(false));
        assert!(content.contains("from decimal import Decimal"));
        assert!(content.contains("amount: Decimal"));
        // Python never emits the CsilDecimal helper other targets generate.
        assert!(!content.contains("CsilDecimal"));
    }

    #[test]
    fn decimal_mapping_library_and_csil_both_yield_decimal() {
        for mapping in ["library", "csil"] {
            let spec = one_field_spec(
                "amount",
                CsilTypeExpression::Builtin("decimal".to_string()),
                vec![],
            );
            let mut config = create_test_config(false);
            config
                .options
                .insert("decimal_mapping".to_string(), mapping.into());
            let content = types_content(&spec, &config);
            assert!(content.contains("amount: Decimal"));
            assert!(!content.contains("CsilDecimal"));
        }
    }

    #[test]
    fn decimal_mapping_unknown_value_is_hard_error() {
        let spec = one_field_spec(
            "amount",
            CsilTypeExpression::Builtin("decimal".to_string()),
            vec![],
        );
        let mut config = create_test_config(false);
        config
            .options
            .insert("decimal_mapping".to_string(), "bogus".into());
        assert!(generate_python_code_from_serialized(&spec, &config).is_err());
    }

    #[test]
    fn no_special_imports_when_unused() {
        let spec = one_field_spec(
            "name",
            CsilTypeExpression::Builtin("text".to_string()),
            vec![],
        );
        let content = types_content(&spec, &create_test_config(false));
        assert!(!content.contains("from datetime import datetime"));
        assert!(!content.contains("from decimal import Decimal"));
        assert!(!content.contains("import re"));
    }

    #[test]
    fn annotation_min_max_value_emit_numeric_guards() {
        let spec = one_field_spec(
            "age",
            CsilTypeExpression::Builtin("int".to_string()),
            vec![
                CsilFieldMetadata::Constraint(CsilValidationConstraint::MinValue(
                    CsilLiteralValue::Integer(0),
                )),
                CsilFieldMetadata::Constraint(CsilValidationConstraint::MaxValue(
                    CsilLiteralValue::Integer(120),
                )),
            ],
        );
        let content = types_content(&spec, &create_test_config(false));
        assert!(content.contains("def validate(self)"));
        assert!(content.contains("def __post_init__(self)"));
        assert!(content.contains("self.age is not None and self.age < 0"));
        assert!(content.contains("self.age is not None and self.age > 120"));
    }

    #[test]
    fn control_operator_comparisons_emit_guards() {
        let spec = one_field_spec(
            "qty",
            CsilTypeExpression::Constrained {
                base_type: Box::new(CsilTypeExpression::Builtin("int".to_string())),
                constraints: vec![
                    CsilControlOperator::GreaterEqual(CsilLiteralValue::Integer(1)),
                    CsilControlOperator::LessThan(CsilLiteralValue::Integer(10)),
                    CsilControlOperator::NotEqual(CsilLiteralValue::Integer(5)),
                ],
            },
            vec![],
        );
        let content = types_content(&spec, &create_test_config(false));
        // Base type is unwrapped for the annotation.
        assert!(content.contains("qty: int"));
        assert!(content.contains("self.qty is not None and self.qty < 1"));
        assert!(content.contains("self.qty is not None and self.qty >= 10"));
        assert!(content.contains("self.qty is not None and self.qty == 5"));
    }

    #[test]
    fn control_operator_size_and_regex_emit_guards_and_re_import() {
        let spec = one_field_spec(
            "code",
            CsilTypeExpression::Constrained {
                base_type: Box::new(CsilTypeExpression::Builtin("text".to_string())),
                constraints: vec![
                    CsilControlOperator::Size(CsilSizeConstraint::Range { min: 2, max: 8 }),
                    CsilControlOperator::Regex("^[A-Z]+$".to_string()),
                ],
            },
            vec![],
        );
        let content = types_content(&spec, &create_test_config(false));
        assert!(content.contains("import re"));
        assert!(content.contains("len(self.code) < 2"));
        assert!(content.contains("len(self.code) > 8"));
        assert!(content.contains("not re.match(\"^[A-Z]+$\", self.code)"));
    }

    #[test]
    fn control_operator_default_sets_field_default_not_guard() {
        let spec = one_field_spec(
            "limit",
            CsilTypeExpression::Constrained {
                base_type: Box::new(CsilTypeExpression::Builtin("int".to_string())),
                constraints: vec![CsilControlOperator::Default(CsilLiteralValue::Integer(50))],
            },
            vec![],
        );
        let content = types_content(&spec, &create_test_config(false));
        assert!(content.contains("limit: int = 50"));
        // A lone `.default` is no invariant, so no validate() is emitted.
        assert!(!content.contains("def validate(self)"));
    }

    #[test]
    fn encoding_only_operators_documented_no_guard_no_error() {
        let spec = one_field_spec(
            "blob",
            CsilTypeExpression::Constrained {
                base_type: Box::new(CsilTypeExpression::Builtin("bytes".to_string())),
                constraints: vec![CsilControlOperator::Cbor],
            },
            vec![],
        );
        let content = types_content(&spec, &create_test_config(false));
        assert!(content.contains("# wire constraint: cbor-encoded"));
        assert!(content.contains("blob: bytes"));
        assert!(!content.contains("def validate(self)"));
    }

    #[test]
    fn pydantic_completes_min_max_value() {
        let spec = one_field_spec(
            "age",
            CsilTypeExpression::Builtin("int".to_string()),
            vec![
                CsilFieldMetadata::Constraint(CsilValidationConstraint::MinValue(
                    CsilLiteralValue::Integer(0),
                )),
                CsilFieldMetadata::Constraint(CsilValidationConstraint::MaxValue(
                    CsilLiteralValue::Integer(120),
                )),
            ],
        );
        let content = types_content(&spec, &create_test_config(true));
        assert!(content.contains("age: int = Field("));
        assert!(content.contains("ge=0"));
        assert!(content.contains("le=120"));
    }

    #[test]
    fn required_field_after_optional_is_reordered_before_defaulted() {
        // record = { nickname: text ?, id: text }  — spec order puts the
        // defaulted optional before the required field, which a dataclass rejects
        // at import (`non-default argument follows default argument`). The emitter
        // must float the required field ahead of the defaulted one.
        let spec = CsilSpecSerialized {
            rules: vec![CsilRule {
                name: "Account".to_string(),
                rule_type: CsilRuleType::GroupDef(CsilGroupExpression {
                    compact: false,
                    entries: vec![
                        CsilGroupEntry {
                            key: Some(CsilGroupKey::Bare("nickname".to_string())),
                            value_type: CsilTypeExpression::Builtin("text".to_string()),
                            occurrence: Some(CsilOccurrence::Optional),
                            metadata: Vec::new(),
                            doc_comments: Vec::new(),
                        },
                        CsilGroupEntry {
                            key: Some(CsilGroupKey::Bare("id".to_string())),
                            value_type: CsilTypeExpression::Builtin("text".to_string()),
                            occurrence: None,
                            metadata: Vec::new(),
                            doc_comments: Vec::new(),
                        },
                    ],
                }),
                position: create_test_position(),
                doc_comments: Vec::new(),
            }],
            source_content: None,
            service_count: 0,
            fields_with_metadata_count: 0,
            declared_names: Default::default(),
        };

        let content = types_content(&spec, &create_test_config(false));
        let required_at = content.find("id: str").expect("required field emitted");
        let defaulted_at = content
            .find("nickname: Optional[str] = None")
            .expect("defaulted field emitted");
        assert!(
            required_at < defaulted_at,
            "required field must precede the defaulted one, got:\n{content}"
        );
    }

    #[test]
    fn explicit_default_field_floats_after_required() {
        // A `.default` field is defaulted too, so a later required field must
        // still be reordered ahead of it.
        let spec = CsilSpecSerialized {
            rules: vec![CsilRule {
                name: "Paging".to_string(),
                rule_type: CsilRuleType::GroupDef(CsilGroupExpression {
                    compact: false,
                    entries: vec![
                        CsilGroupEntry {
                            key: Some(CsilGroupKey::Bare("limit".to_string())),
                            value_type: CsilTypeExpression::Constrained {
                                base_type: Box::new(CsilTypeExpression::Builtin("int".to_string())),
                                constraints: vec![CsilControlOperator::Default(
                                    CsilLiteralValue::Integer(50),
                                )],
                            },
                            occurrence: None,
                            metadata: Vec::new(),
                            doc_comments: Vec::new(),
                        },
                        CsilGroupEntry {
                            key: Some(CsilGroupKey::Bare("cursor".to_string())),
                            value_type: CsilTypeExpression::Builtin("text".to_string()),
                            occurrence: None,
                            metadata: Vec::new(),
                            doc_comments: Vec::new(),
                        },
                    ],
                }),
                position: create_test_position(),
                doc_comments: Vec::new(),
            }],
            source_content: None,
            service_count: 0,
            fields_with_metadata_count: 0,
            declared_names: Default::default(),
        };

        let content = types_content(&spec, &create_test_config(false));
        let required_at = content.find("cursor: str").expect("required field emitted");
        let defaulted_at = content.find("limit: int = 50").expect("defaulted emitted");
        assert!(
            required_at < defaulted_at,
            "required field must precede the `.default` field, got:\n{content}"
        );
    }

    #[test]
    fn decimal_default_is_typed_not_bare_string() {
        // `balance: decimal .default "0.00"` must default to `Decimal("0.00")`, not
        // the str "0.00" (which would give the field the wrong type).
        let spec = CsilSpecSerialized {
            rules: vec![CsilRule {
                name: "Wallet".to_string(),
                rule_type: CsilRuleType::GroupDef(CsilGroupExpression {
                    compact: false,
                    entries: vec![CsilGroupEntry {
                        key: Some(CsilGroupKey::Bare("balance".to_string())),
                        value_type: CsilTypeExpression::Constrained {
                            base_type: Box::new(CsilTypeExpression::Builtin("decimal".to_string())),
                            constraints: vec![CsilControlOperator::Default(
                                CsilLiteralValue::Text("0.00".to_string()),
                            )],
                        },
                        occurrence: None,
                        metadata: Vec::new(),
                        doc_comments: Vec::new(),
                    }],
                }),
                position: create_test_position(),
                doc_comments: Vec::new(),
            }],
            source_content: None,
            service_count: 0,
            fields_with_metadata_count: 0,
            declared_names: Default::default(),
        };

        let content = types_content(&spec, &create_test_config(false));
        assert!(
            content.contains("balance: Decimal = Decimal(\"0.00\")"),
            "decimal default must be typed, got:\n{content}"
        );
    }

    #[test]
    fn pydantic_decimal_and_timestamp_bounds_are_typed() {
        // Under pydantic, a decimal/timestamp bound must construct a Decimal /
        // datetime — a bare `str` raises when pydantic compares it to the field.
        let spec = CsilSpecSerialized {
            rules: vec![CsilRule {
                name: "Money".to_string(),
                rule_type: CsilRuleType::GroupDef(CsilGroupExpression {
                    compact: false,
                    entries: vec![
                        CsilGroupEntry {
                            key: Some(CsilGroupKey::Bare("balance".to_string())),
                            value_type: CsilTypeExpression::Constrained {
                                base_type: Box::new(CsilTypeExpression::Builtin(
                                    "decimal".to_string(),
                                )),
                                constraints: vec![CsilControlOperator::GreaterEqual(
                                    CsilLiteralValue::Text("0.00".to_string()),
                                )],
                            },
                            occurrence: None,
                            metadata: Vec::new(),
                            doc_comments: Vec::new(),
                        },
                        CsilGroupEntry {
                            key: Some(CsilGroupKey::Bare("created_at".to_string())),
                            value_type: CsilTypeExpression::Constrained {
                                base_type: Box::new(CsilTypeExpression::Builtin(
                                    "timestamp".to_string(),
                                )),
                                constraints: vec![CsilControlOperator::GreaterEqual(
                                    CsilLiteralValue::Text("1970-01-01T00:00:00Z".to_string()),
                                )],
                            },
                            occurrence: None,
                            metadata: Vec::new(),
                            doc_comments: Vec::new(),
                        },
                    ],
                }),
                position: create_test_position(),
                doc_comments: Vec::new(),
            }],
            source_content: None,
            service_count: 0,
            fields_with_metadata_count: 0,
            declared_names: Default::default(),
        };

        let content = types_content(&spec, &create_test_config(true));
        assert!(
            content.contains("ge=Decimal(\"0.00\")"),
            "decimal pydantic bound must be a Decimal(...), got:\n{content}"
        );
        assert!(
            content.contains(
                "ge=datetime.fromisoformat(\"1970-01-01T00:00:00Z\".replace(\"Z\", \"+00:00\"))"
            ),
            "timestamp pydantic bound must be a datetime(...), got:\n{content}"
        );
        // The string form being replaced is exactly the bug.
        assert!(!content.contains("ge=\"0.00\""));
    }

    #[test]
    fn pydantic_bound_from_both_systems_emits_kwarg_once() {
        // The same lower bound supplied by both `@min-value` and `.ge` must not
        // produce `Field(ge=1, ge=1)` (a `SyntaxError`).
        let spec = one_field_spec(
            "age",
            CsilTypeExpression::Constrained {
                base_type: Box::new(CsilTypeExpression::Builtin("int".to_string())),
                constraints: vec![CsilControlOperator::GreaterEqual(
                    CsilLiteralValue::Integer(1),
                )],
            },
            vec![CsilFieldMetadata::Constraint(
                CsilValidationConstraint::MinValue(CsilLiteralValue::Integer(1)),
            )],
        );
        let content = types_content(&spec, &create_test_config(true));
        assert!(content.contains("ge=1"));
        assert_eq!(
            content.matches("ge=").count(),
            1,
            "ge must be emitted exactly once, got:\n{content}"
        );
    }

    #[test]
    fn regex_pattern_with_double_quote_is_escaped() {
        // A pattern containing a `"` would break a bare `r"..."` literal; the
        // emitter must escape it into a normal Python string literal.
        let spec = one_field_spec(
            "label",
            CsilTypeExpression::Constrained {
                base_type: Box::new(CsilTypeExpression::Builtin("text".to_string())),
                constraints: vec![CsilControlOperator::Regex("^\"[a-z]+\"$".to_string())],
            },
            vec![],
        );
        let content = types_content(&spec, &create_test_config(false));
        assert!(
            content.contains("re.match(\"^\\\"[a-z]+\\\"$\", self.label)"),
            "double-quote pattern must be escaped, got:\n{content}"
        );
        // The fragile raw-string form must not be used.
        assert!(!content.contains("re.match(r\""));
    }

    #[test]
    fn decimal_integer_bound_renders_as_quoted_decimal() {
        // An Integer bound on a `decimal` field must build `Decimal("0")` (its
        // decimal string), matching how a text bound constructs the value.
        let spec = one_field_spec(
            "amount",
            CsilTypeExpression::Constrained {
                base_type: Box::new(CsilTypeExpression::Builtin("decimal".to_string())),
                constraints: vec![CsilControlOperator::GreaterEqual(
                    CsilLiteralValue::Integer(0),
                )],
            },
            vec![],
        );
        let content = types_content(&spec, &create_test_config(false));
        assert!(
            content.contains("self.amount < Decimal(\"0\")"),
            "integer decimal bound must be Decimal(\"0\"), got:\n{content}"
        );
        // Never the bare-int form, which compares against an int, not a Decimal.
        assert!(!content.contains("Decimal(0)"));
    }

    #[test]
    fn timestamp_decimal_imports_surface_from_nested_types() {
        let spec = one_field_spec(
            "stamps",
            CsilTypeExpression::Array {
                element_type: Box::new(CsilTypeExpression::Builtin("timestamp".to_string())),
                occurrence: None,
            },
            vec![],
        );
        let content = types_content(&spec, &create_test_config(false));
        assert!(content.contains("from datetime import datetime"));
        assert!(content.contains("stamps: List[datetime]"));
    }

    /// A keyed/positional tuple group reaching the generator.
    fn tuple_group(
        entries: Vec<(Option<&str>, CsilTypeExpression, Option<CsilOccurrence>)>,
    ) -> CsilGroupExpression {
        CsilGroupExpression {
            compact: false,
            entries: entries
                .into_iter()
                .map(|(key, value_type, occurrence)| CsilGroupEntry {
                    key: key.map(|k| CsilGroupKey::Bare(k.to_string())),
                    value_type,
                    occurrence,
                    metadata: Vec::new(),
                    doc_comments: Vec::new(),
                })
                .collect(),
        }
    }

    #[test]
    fn tuple_type_maps_to_typing_tuple_with_import() {
        // mixed = [text, int, bool]  ->  Tuple[str, int, bool]
        let spec = one_field_spec(
            "mixed",
            CsilTypeExpression::Tuple(tuple_group(vec![
                (None, CsilTypeExpression::Builtin("text".to_string()), None),
                (None, CsilTypeExpression::Builtin("int".to_string()), None),
                (None, CsilTypeExpression::Builtin("bool".to_string()), None),
            ])),
            vec![],
        );
        let content = types_content(&spec, &create_test_config(false));
        assert!(content.contains("from typing import Tuple"));
        assert!(
            content.contains("mixed: Tuple[str, int, bool]"),
            "expected positional Tuple, got:\n{content}"
        );
    }

    #[test]
    fn keyed_tuple_uses_value_types_optional_position_wrapped() {
        // tagged = [tag: text, value: ?any]  ->  Tuple[str, Optional[Any]]
        let spec = one_field_spec(
            "tagged",
            CsilTypeExpression::Tuple(tuple_group(vec![
                (
                    Some("tag"),
                    CsilTypeExpression::Builtin("text".to_string()),
                    None,
                ),
                (
                    Some("value"),
                    CsilTypeExpression::Builtin("any".to_string()),
                    Some(CsilOccurrence::Optional),
                ),
            ])),
            vec![],
        );
        let content = types_content(&spec, &create_test_config(false));
        assert!(
            content.contains("tagged: Tuple[str, Optional[Any]]"),
            "keys are positional metadata; only value types matter, got:\n{content}"
        );
    }

    #[test]
    fn tuple_surfaces_nested_special_imports() {
        // [text, decimal] must still pull in `decimal` and `Tuple`.
        let spec = one_field_spec(
            "row",
            CsilTypeExpression::Tuple(tuple_group(vec![
                (None, CsilTypeExpression::Builtin("text".to_string()), None),
                (
                    None,
                    CsilTypeExpression::Builtin("decimal".to_string()),
                    None,
                ),
            ])),
            vec![],
        );
        let content = types_content(&spec, &create_test_config(false));
        assert!(content.contains("from typing import Tuple"));
        assert!(content.contains("from decimal import Decimal"));
        assert!(content.contains("row: Tuple[str, Decimal]"));
    }

    #[test]
    fn no_tuple_import_when_unused() {
        let spec = one_field_spec(
            "name",
            CsilTypeExpression::Builtin("text".to_string()),
            vec![],
        );
        let content = types_content(&spec, &create_test_config(false));
        assert!(!content.contains("from typing import Tuple"));
    }

    #[test]
    fn boolean_depends_on_renders_condition_tree_guard() {
        // @depends-on(country = "US" | country = "CA") state?: text
        let condition = CsilDependsCondition::Any(vec![
            CsilDependsCondition::Compare {
                field: "country".to_string(),
                op: Some(CsilDependsCompareOp::Eq),
                value: Some(CsilLiteralValue::Text("US".to_string())),
            },
            CsilDependsCondition::Compare {
                field: "country".to_string(),
                op: Some(CsilDependsCompareOp::Eq),
                value: Some(CsilLiteralValue::Text("CA".to_string())),
            },
        ]);
        let spec = CsilSpecSerialized {
            rules: vec![CsilRule {
                name: "ShippingForm".to_string(),
                rule_type: CsilRuleType::GroupDef(CsilGroupExpression {
                    compact: false,
                    entries: vec![
                        CsilGroupEntry {
                            key: Some(CsilGroupKey::Bare("country".to_string())),
                            value_type: CsilTypeExpression::Builtin("text".to_string()),
                            occurrence: None,
                            metadata: Vec::new(),
                            doc_comments: Vec::new(),
                        },
                        CsilGroupEntry {
                            key: Some(CsilGroupKey::Bare("state".to_string())),
                            value_type: CsilTypeExpression::Builtin("text".to_string()),
                            occurrence: Some(CsilOccurrence::Optional),
                            metadata: vec![CsilFieldMetadata::DependsOnExpr(condition)],
                            doc_comments: Vec::new(),
                        },
                    ],
                }),
                position: create_test_position(),
                doc_comments: Vec::new(),
            }],
            source_content: None,
            service_count: 0,
            fields_with_metadata_count: 1,
            declared_names: Default::default(),
        };
        let content = types_content(&spec, &create_test_config(false));
        assert!(content.contains("def validate(self)"));
        assert!(content.contains("if self.state is not None:"));
        // `|` becomes an `or` over parenthesized equality compares.
        assert!(
            content.contains("if not ((self.country == \"US\" or self.country == \"CA\")):"),
            "expected an OR condition tree, got:\n{content}"
        );
    }

    #[test]
    fn boolean_depends_on_presence_and_nested_compare() {
        // @depends-on(registration_type = "group" & group_size > 5)
        let condition = CsilDependsCondition::All(vec![
            CsilDependsCondition::Compare {
                field: "registration_type".to_string(),
                op: Some(CsilDependsCompareOp::Eq),
                value: Some(CsilLiteralValue::Text("group".to_string())),
            },
            CsilDependsCondition::Compare {
                field: "group_size".to_string(),
                op: Some(CsilDependsCompareOp::Gt),
                value: Some(CsilLiteralValue::Integer(5)),
            },
        ]);
        let spec = one_field_spec(
            "group_discount_code",
            CsilTypeExpression::Builtin("text".to_string()),
            vec![CsilFieldMetadata::DependsOnExpr(condition)],
        );
        let content = types_content(&spec, &create_test_config(false));
        assert!(
            content.contains(
                "if not ((self.registration_type == \"group\" and self.group_size > 5)):"
            ),
            "expected an AND tree with comparison, got:\n{content}"
        );

        // A bare presence dependency (no operator) becomes an `is not None` check.
        let presence = CsilDependsCondition::Compare {
            field: "parent".to_string(),
            op: None,
            value: None,
        };
        let spec = one_field_spec(
            "child",
            CsilTypeExpression::Builtin("text".to_string()),
            vec![CsilFieldMetadata::DependsOnExpr(presence)],
        );
        let content = types_content(&spec, &create_test_config(false));
        assert!(content.contains("if not (self.parent is not None):"));
    }

    #[test]
    fn keyless_group_spread_field_is_wired_into_from_dict() {
        // R = { g, b: bool } — `g` is a keyless group-spread referencing type G.
        // The generated class must be constructible from its own from_dict
        // output, so the spread entry has to be a properly-named field that
        // round-trips, not the old hardcoded `field` placeholder that left a
        // required attribute from_dict never populated.
        let spec = CsilSpecSerialized {
            rules: vec![CsilRule {
                name: "R".to_string(),
                rule_type: CsilRuleType::GroupDef(CsilGroupExpression {
                    compact: false,
                    entries: vec![
                        CsilGroupEntry {
                            key: None,
                            value_type: CsilTypeExpression::Reference("g".to_string()),
                            occurrence: None,
                            metadata: Vec::new(),
                            doc_comments: Vec::new(),
                        },
                        CsilGroupEntry {
                            key: Some(CsilGroupKey::Bare("b".to_string())),
                            value_type: CsilTypeExpression::Builtin("bool".to_string()),
                            occurrence: None,
                            metadata: Vec::new(),
                            doc_comments: Vec::new(),
                        },
                    ],
                }),
                position: create_test_position(),
                doc_comments: Vec::new(),
            }],
            source_content: None,
            service_count: 0,
            fields_with_metadata_count: 0,
            declared_names: Default::default(),
        };
        let content = types_content(&spec, &create_test_config(false));

        // The spread field is named after the referenced type, not the old
        // `field` placeholder.
        assert!(
            content.contains("g: G"),
            "expected named spread field, got:\n{content}"
        );
        assert!(
            !content.contains("    field:"),
            "unexpected unconstructible placeholder field, got:\n{content}"
        );
        // Every required attribute the class declares is populated by from_dict,
        // so `R.from_dict(R(...).to_dict())` cannot raise on a missing argument.
        assert!(
            content.contains("g=data.get('g')"),
            "spread field missing from from_dict, got:\n{content}"
        );
        assert!(
            content.contains("b=data.get('b')"),
            "keyed field missing from from_dict, got:\n{content}"
        );
        // to_dict must also serialize the spread field so the round-trip carries
        // its value back into from_dict. `G` is not declared here, so its value is
        // converted by its runtime type.
        assert!(
            content.contains("result['g'] = _csil_json_any_out(self.g)"),
            "spread field missing from to_dict, got:\n{content}"
        );
    }

    #[test]
    fn both_depends_on_variants_render_on_one_spec() {
        // The parser keeps `@depends-on(x = "y")` as the simple DependsOn and
        // only promotes boolean forms (`!=`/`<`/`&`/`|`/...) to DependsOnExpr, so
        // a spec can carry both. Neither must be silently dropped.
        let bool_condition = CsilDependsCondition::Compare {
            field: "tier".to_string(),
            op: Some(CsilDependsCompareOp::Ne),
            value: Some(CsilLiteralValue::Text("free".to_string())),
        };
        let spec = CsilSpecSerialized {
            rules: vec![CsilRule {
                name: "Account".to_string(),
                rule_type: CsilRuleType::GroupDef(CsilGroupExpression {
                    compact: false,
                    entries: vec![
                        CsilGroupEntry {
                            key: Some(CsilGroupKey::Bare("tier".to_string())),
                            value_type: CsilTypeExpression::Builtin("text".to_string()),
                            occurrence: None,
                            metadata: Vec::new(),
                            doc_comments: Vec::new(),
                        },
                        CsilGroupEntry {
                            key: Some(CsilGroupKey::Bare("coupon".to_string())),
                            value_type: CsilTypeExpression::Builtin("text".to_string()),
                            occurrence: Some(CsilOccurrence::Optional),
                            metadata: vec![CsilFieldMetadata::DependsOn {
                                field: "tier".to_string(),
                                value: Some(CsilLiteralValue::Text("paid".to_string())),
                            }],
                            doc_comments: Vec::new(),
                        },
                        CsilGroupEntry {
                            key: Some(CsilGroupKey::Bare("seats".to_string())),
                            value_type: CsilTypeExpression::Builtin("int".to_string()),
                            occurrence: Some(CsilOccurrence::Optional),
                            metadata: vec![CsilFieldMetadata::DependsOnExpr(bool_condition)],
                            doc_comments: Vec::new(),
                        },
                    ],
                }),
                position: create_test_position(),
                doc_comments: Vec::new(),
            }],
            source_content: None,
            service_count: 0,
            fields_with_metadata_count: 2,
            declared_names: Default::default(),
        };

        // Dataclass path: both the simple equality guard and the boolean `!=`
        // guard are present.
        let dataclass = types_content(&spec, &create_test_config(false));
        assert!(
            dataclass.contains("Field 'coupon' requires 'tier' to be"),
            "simple depends-on dropped from dataclass, got:\n{dataclass}"
        );
        assert!(
            dataclass.contains("if not (self.tier != \"free\"):"),
            "boolean depends-on dropped from dataclass, got:\n{dataclass}"
        );

        // Pydantic path: both validators are emitted too.
        let pydantic = types_content(&spec, &create_test_config(true));
        assert!(
            pydantic.contains("def validate_coupon(cls, v, values):"),
            "simple depends-on dropped from pydantic, got:\n{pydantic}"
        );
        assert!(
            pydantic.contains("def validate_seats_depends(cls, v, values):"),
            "boolean depends-on dropped from pydantic, got:\n{pydantic}"
        );
        assert!(
            pydantic.contains("values.get('tier') != \"free\""),
            "boolean condition missing from pydantic, got:\n{pydantic}"
        );
    }

    #[test]
    fn null_input_op_emits_no_request_param() {
        // A push-only reverse op pairs with a unary op that has a null input,
        // exercising the client/server null-input paths without a bogus `req`.
        fn null_input_service() -> CsilSpecSerialized {
            CsilSpecSerialized {
                rules: vec![CsilRule {
                    name: "PingService".to_string(),
                    rule_type: CsilRuleType::ServiceDef(CsilServiceDefinition {
                        operations: vec![CsilServiceOperation {
                            name: "heartbeat".to_string(),
                            input_type: CsilTypeExpression::Builtin("null".to_string()),
                            output_type: CsilTypeExpression::Builtin("bool".to_string()),
                            direction: CsilServiceDirection::Unidirectional,
                            position: create_test_position(),
                            doc_comments: Vec::new(),
                            wire_id: None,
                        }],
                        wire_id: None,
                    }),
                    position: create_test_position(),
                    doc_comments: Vec::new(),
                }],
                source_content: None,
                service_count: 1,
                fields_with_metadata_count: 0,
                declared_names: Default::default(),
            }
        }

        // Server handler ABC: no `req` parameter, only `ctx`.
        let server =
            generate_python_code_from_serialized(&null_input_service(), &create_test_config(false))
                .unwrap();
        let services = server
            .iter()
            .find(|f| f.path == "services.py")
            .unwrap()
            .content
            .clone();
        assert!(
            services.contains("def heartbeat(self, ctx: dict) -> bool:"),
            "null-input handler must take no req, got:\n{services}"
        );
        assert!(!services.contains("req: None"));

        // Client method: heartbeat returns a scalar `bool`, and this spec declares no
        // records, so no codec module is emitted to carry the per-op `decode_*` helper.
        // With nowhere to (de)serialize the scalar, the op is skipped with a note rather
        // than emitting a call to a helper that doesn't exist. A scalar boundary IS
        // emitted when records are present (see `non_record_op_boundaries_*`).
        let mut client_config = create_test_config(false);
        client_config.target = "python-client".to_string();
        let client =
            generate_python_code_from_serialized(&null_input_service(), &client_config).unwrap();
        let client_src = client
            .iter()
            .find(|f| f.path == "client.py")
            .unwrap()
            .content
            .clone();
        assert!(
            client_src.contains("# operation heartbeat has a payload csilgen can't (de)serialize"),
            "codecless non-record op must be skipped with a note, got:\n{client_src}"
        );
        assert!(!client_src.contains("def heartbeat(self)"));
    }

    /// A service whose ops have non-record boundaries — a scalar-id request, a
    /// bare-array response, a scalar response, and a map response — gets a typed client
    /// method for *every* op (not just the record↔record one), riding per-op codec
    /// helpers emitted in `codec.py`. No op is dropped with a manual note. Mirrors the
    /// `nonrecord-ops.csil` fixture and the Go/TypeScript generators.
    fn nonrecord_ops_spec() -> CsilSpecSerialized {
        let text = || CsilTypeExpression::Builtin("text".to_string());
        let alias = |name: &str, ty: CsilTypeExpression| CsilRule {
            name: name.to_string(),
            rule_type: CsilRuleType::TypeDef(ty),
            position: create_test_position(),
            doc_comments: Vec::new(),
        };
        let member = group_rule_entries(
            "Member",
            vec![
                bare("id", CsilTypeExpression::Reference("MemberID".to_string())),
                bare("name", text()),
            ],
        );
        let list_req = group_rule_entries(
            "ListMembersRequest",
            vec![opt_entry(
                "limit",
                CsilTypeExpression::Builtin("uint".to_string()),
            )],
        );
        let op = |name: &str, input: CsilTypeExpression, output: CsilTypeExpression| {
            CsilServiceOperation {
                name: name.to_string(),
                input_type: input,
                output_type: output,
                direction: CsilServiceDirection::Unidirectional,
                position: create_test_position(),
                doc_comments: Vec::new(),
                wire_id: None,
            }
        };
        let r#ref = |n: &str| CsilTypeExpression::Reference(n.to_string());
        let svc = CsilRule {
            name: "MemberService".to_string(),
            rule_type: CsilRuleType::ServiceDef(CsilServiceDefinition {
                operations: vec![
                    op("create-member", r#ref("Member"), r#ref("Member")),
                    op("get-member", r#ref("MemberID"), r#ref("Member")),
                    op(
                        "list-members",
                        r#ref("ListMembersRequest"),
                        CsilTypeExpression::Array {
                            element_type: Box::new(r#ref("Member")),
                            occurrence: Some(CsilOccurrence::ZeroOrMore),
                        },
                    ),
                    op(
                        "delete-task",
                        r#ref("TaskID"),
                        CsilTypeExpression::Builtin("bool".to_string()),
                    ),
                    op(
                        "member-names",
                        r#ref("ListMembersRequest"),
                        CsilTypeExpression::Map {
                            key: Box::new(text()),
                            value: Box::new(text()),
                            occurrence: None,
                        },
                    ),
                ],
                wire_id: None,
            }),
            position: create_test_position(),
            doc_comments: Vec::new(),
        };
        CsilSpecSerialized {
            rules: vec![
                alias("MemberID", text()),
                alias("TaskID", text()),
                member,
                list_req,
                svc,
            ],
            source_content: None,
            service_count: 1,
            fields_with_metadata_count: 0,
            declared_names: Default::default(),
        }
    }

    #[test]
    fn non_record_op_boundaries_get_client_methods_no_drop_note() {
        let mut config = create_test_config(false);
        config.target = "python-client".to_string();
        let files = generate_python_code_from_serialized(&nonrecord_ops_spec(), &config).unwrap();
        let client = files
            .iter()
            .find(|f| f.path == "client.py")
            .expect("client.py emitted")
            .content
            .clone();

        // Every op gets a method — scalar-id request, bare-array and scalar responses,
        // and a map response all included, not just record↔record.
        for sig in [
            "def create_member(self, req: Member) -> Member:",
            "def get_member(self, req: MemberId) -> Member:",
            "def list_members(self, req: ListMembersRequest) -> List[Member]:",
            "def delete_task(self, req: TaskId) -> bool:",
            "def member_names(self, req: ListMembersRequest) -> Dict[str, str]:",
        ] {
            assert!(
                client.contains(sig),
                "missing method `{sig}`, got:\n{client}"
            );
        }
        // No op is dropped with a note anymore.
        assert!(
            !client.contains("handle it manually"),
            "an op was dropped with a note, got:\n{client}"
        );
        // A record boundary keeps its dataclass `to_cbor`/`from_cbor`; a non-record
        // boundary rides the op's per-op codec helper.
        assert!(client.contains("Member.from_cbor("));
        assert!(client.contains("encode_member_get_member_request(req)"));
        assert!(client.contains("decode_member_list_members_response("));
        assert!(client.contains("decode_member_delete_task_response("));
        assert!(client.contains("decode_member_member_names_response("));

        let codec = files
            .iter()
            .find(|f| f.path == "codec.py")
            .expect("codec.py emitted")
            .content
            .clone();
        // Per-op helpers for non-record shapes are emitted as importable module-level
        // functions, so the client (and a consumer-side server) share one wire seam.
        assert!(codec.contains("def encode_member_get_member_request(csil_value) -> bytes:"));
        assert!(codec.contains("def decode_member_list_members_response(data: bytes):"));
        assert!(codec.contains("def encode_member_delete_task_response(csil_value) -> bytes:"));
        // A bare-array of records recurses through the record helper.
        assert!(codec.contains("_encode_member_value(csil_e)"));
        // A record↔record op needs no per-op helper (it uses to_cbor/from_cbor).
        assert!(!codec.contains("member_create_member_request"));
    }

    /// A null-input op with a *record* success type does get a typed client method:
    /// no `req` parameter, empty payload bytes, response deserialized via `from_cbor`.
    #[test]
    fn null_input_record_output_op_emits_typed_method() {
        let spec = CsilSpecSerialized {
            rules: vec![
                record_rule(
                    "Pong",
                    vec![("at", CsilTypeExpression::Builtin("text".to_string()))],
                ),
                CsilRule {
                    name: "PingService".to_string(),
                    rule_type: CsilRuleType::ServiceDef(CsilServiceDefinition {
                        operations: vec![CsilServiceOperation {
                            name: "ping".to_string(),
                            input_type: CsilTypeExpression::Builtin("null".to_string()),
                            output_type: CsilTypeExpression::Reference("Pong".to_string()),
                            direction: CsilServiceDirection::Unidirectional,
                            position: create_test_position(),
                            doc_comments: Vec::new(),
                            wire_id: None,
                        }],
                        wire_id: None,
                    }),
                    position: create_test_position(),
                    doc_comments: Vec::new(),
                },
            ],
            source_content: None,
            service_count: 1,
            fields_with_metadata_count: 0,
            declared_names: Default::default(),
        };
        let mut config = create_test_config(false);
        config.target = "python-client".to_string();
        let result = generate_python_code_from_serialized(&spec, &config).unwrap();
        let client = result.iter().find(|f| f.path == "client.py").unwrap();
        assert!(client.content.contains("def ping(self) -> Pong:"));
        assert!(client.content.contains(
            "return Pong.from_cbor(self._transport.call(\"PingService\", \"ping\", b\"\"))"
        ));
    }

    fn wire_id_service(service_wire: Option<u64>, op_wire: Option<u64>) -> CsilSpecSerialized {
        CsilSpecSerialized {
            rules: vec![CsilRule {
                name: "OrderService".to_string(),
                rule_type: CsilRuleType::ServiceDef(CsilServiceDefinition {
                    operations: vec![
                        CsilServiceOperation {
                            name: "place-order".to_string(),
                            input_type: CsilTypeExpression::Builtin("text".to_string()),
                            output_type: CsilTypeExpression::Builtin("text".to_string()),
                            direction: CsilServiceDirection::Unidirectional,
                            position: create_test_position(),
                            doc_comments: Vec::new(),
                            wire_id: op_wire,
                        },
                        CsilServiceOperation {
                            name: "cancel-order".to_string(),
                            input_type: CsilTypeExpression::Builtin("text".to_string()),
                            output_type: CsilTypeExpression::Builtin("text".to_string()),
                            direction: CsilServiceDirection::Unidirectional,
                            position: create_test_position(),
                            doc_comments: Vec::new(),
                            wire_id: None,
                        },
                    ],
                    wire_id: service_wire,
                }),
                position: create_test_position(),
                doc_comments: Vec::new(),
            }],
            source_content: None,
            service_count: 1,
            fields_with_metadata_count: 0,
            declared_names: Default::default(),
        }
    }

    #[test]
    fn wire_ids_emitted_when_present() {
        let spec = wire_id_service(Some(3), Some(7));
        let result =
            generate_python_code_from_serialized(&spec, &create_test_config(false)).unwrap();
        let content = &result
            .iter()
            .find(|f| f.path == "services.py")
            .unwrap()
            .content;
        assert!(
            content.contains("ORDER_SERVICE_WIRE_IDS: dict[str, object] = {"),
            "expected wire-ids dict, got:\n{content}"
        );
        assert!(
            content.contains("\"service\": 3,"),
            "expected service ordinal, got:\n{content}"
        );
        assert!(
            content.contains("\"ops\": {"),
            "expected nested ops dict, got:\n{content}"
        );
        assert!(
            content.contains("\"place-order\": 7,"),
            "expected operation ordinal, got:\n{content}"
        );
        // Operation without a wire-id contributes no entry.
        assert!(
            !content.contains("\"cancel-order\":"),
            "operation without wire-id must not appear, got:\n{content}"
        );
    }

    #[test]
    fn wire_ids_op_named_service_does_not_collide() {
        let mut spec = wire_id_service(Some(3), Some(7));
        if let CsilRuleType::ServiceDef(service) = &mut spec.rules[0].rule_type {
            service.operations[0].name = "service".to_string();
        }
        let result =
            generate_python_code_from_serialized(&spec, &create_test_config(false)).unwrap();
        let content = &result
            .iter()
            .find(|f| f.path == "services.py")
            .unwrap()
            .content;
        // The op named `service` nests under `"ops"`, so the top-level
        // `"service"` ordinal key is never overwritten.
        assert!(
            content.contains("\"service\": 3,"),
            "expected service ordinal, got:\n{content}"
        );
        assert!(
            content.contains("\"ops\": {"),
            "expected nested ops dict, got:\n{content}"
        );
        assert!(
            content.contains("\"service\": 7,"),
            "expected nested op ordinal, got:\n{content}"
        );
    }

    #[test]
    fn wire_ids_absent_when_unset() {
        let spec = wire_id_service(None, None);
        let result =
            generate_python_code_from_serialized(&spec, &create_test_config(false)).unwrap();
        let content = &result
            .iter()
            .find(|f| f.path == "services.py")
            .unwrap()
            .content;
        assert!(
            !content.contains("WIRE_IDS"),
            "no wire-id output when service has no wire-id, got:\n{content}"
        );
    }

    // Build a channel (bidirectional) service carrying `@wire-id` ordinals so the
    // compact-router twin has something to dispatch on.
    fn wire_id_channel_service(
        service_wire: Option<u64>,
        op_wire: Option<u64>,
    ) -> CsilSpecSerialized {
        CsilSpecSerialized {
            rules: vec![CsilRule {
                name: "Match".to_string(),
                rule_type: CsilRuleType::ServiceDef(CsilServiceDefinition {
                    operations: vec![CsilServiceOperation {
                        name: "play".to_string(),
                        input_type: CsilTypeExpression::Builtin("text".to_string()),
                        output_type: CsilTypeExpression::Builtin("text".to_string()),
                        direction: CsilServiceDirection::Bidirectional,
                        position: create_test_position(),
                        doc_comments: Vec::new(),
                        wire_id: op_wire,
                    }],
                    wire_id: service_wire,
                }),
                position: create_test_position(),
                doc_comments: Vec::new(),
            }],
            source_content: None,
            service_count: 1,
            fields_with_metadata_count: 0,
            declared_names: Default::default(),
        }
    }

    #[test]
    fn compact_router_emitted_for_wire_id_channel_service() {
        let spec = wire_id_channel_service(Some(1), Some(5));
        let result =
            generate_python_code_from_serialized(&spec, &create_test_config(false)).unwrap();
        let content = &result
            .iter()
            .find(|f| f.path == "services.py")
            .unwrap()
            .content;

        // Verbose router stays byte-identical alongside the compact twin.
        assert!(
            content.contains(
                "def route_match_channel(handlers: MatchHandlers, codec: Codec, method: str, data: bytes, ctx: dict) -> None:"
            ),
            "verbose router expected, got:\n{content}"
        );
        // Compact twin dispatches on the operation ordinal, not the wire name.
        assert!(
            content.contains(
                "def route_match_channel_compact(handlers: MatchHandlers, codec: Codec, op: int, data: bytes, ctx: dict) -> None:"
            ),
            "compact router expected, got:\n{content}"
        );
        assert!(
            content.contains("if op == 5:"),
            "compact router matches the op ordinal, got:\n{content}"
        );
        assert!(
            content.contains("handlers.play(msg, ctx)"),
            "compact router dispatches to the handler, got:\n{content}"
        );
        assert!(
            content.contains("raise ServiceError(404, f\"unknown channel ordinal {op}\")"),
            "compact router has an ordinal fallthrough, got:\n{content}"
        );
    }

    #[test]
    fn compact_router_absent_without_wire_id() {
        let spec = wire_id_channel_service(None, None);
        let result =
            generate_python_code_from_serialized(&spec, &create_test_config(false)).unwrap();
        let content = &result
            .iter()
            .find(|f| f.path == "services.py")
            .unwrap()
            .content;
        // The verbose router survives; the compact twin must not appear.
        assert!(
            content.contains("def route_match_channel("),
            "verbose router expected, got:\n{content}"
        );
        assert!(
            !content.contains("_compact"),
            "no compact router without wire-ids, got:\n{content}"
        );
    }

    // --- codec ------------------------------------------------------------------

    fn opt_entry(name: &str, value_type: CsilTypeExpression) -> CsilGroupEntry {
        CsilGroupEntry {
            key: Some(CsilGroupKey::Bare(name.to_string())),
            value_type,
            occurrence: Some(CsilOccurrence::Optional),
            metadata: Vec::new(),
            doc_comments: Vec::new(),
        }
    }

    fn bare(name: &str, value_type: CsilTypeExpression) -> CsilGroupEntry {
        CsilGroupEntry {
            key: Some(CsilGroupKey::Bare(name.to_string())),
            value_type,
            occurrence: None,
            metadata: Vec::new(),
            doc_comments: Vec::new(),
        }
    }

    fn group_rule_entries(name: &str, entries: Vec<CsilGroupEntry>) -> CsilRule {
        CsilRule {
            name: name.to_string(),
            rule_type: CsilRuleType::GroupDef(CsilGroupExpression {
                compact: false,
                entries,
            }),
            position: create_test_position(),
            doc_comments: Vec::new(),
        }
    }

    /// A corndogs-shaped spec: text/bytes/optional-int/map/list fields, a nested
    /// record, and a `submit-task: SubmitTaskRequest -> Task / ServiceError` op.
    fn corndogs_spec() -> CsilSpecSerialized {
        let text = || CsilTypeExpression::Builtin("text".to_string());
        let task = group_rule_entries(
            "Task",
            vec![
                bare("uuid", text()),
                bare("current_state", text()),
                bare("payload", CsilTypeExpression::Builtin("bytes".to_string())),
                opt_entry("priority", CsilTypeExpression::Builtin("int".to_string())),
                bare(
                    "labels",
                    CsilTypeExpression::Map {
                        key: Box::new(text()),
                        value: Box::new(CsilTypeExpression::Builtin("int".to_string())),
                        occurrence: None,
                    },
                ),
                bare(
                    "tags",
                    CsilTypeExpression::Array {
                        element_type: Box::new(text()),
                        occurrence: None,
                    },
                ),
            ],
        );
        // A named map alias (`StringInt64Map = {* text => int}`) and a map-of-record
        // alias (`TaskMap = {* text => Task}`): both are transparent `TypeDef`s the
        // codec must resolve through, or the field's entries are dropped (the
        // regression). `TaskMap` exercises the record-recursion path specifically.
        let string_int_map = CsilRule {
            name: "StringInt64Map".to_string(),
            rule_type: CsilRuleType::TypeDef(CsilTypeExpression::Map {
                key: Box::new(text()),
                value: Box::new(CsilTypeExpression::Builtin("int".to_string())),
                occurrence: None,
            }),
            position: create_test_position(),
            doc_comments: Vec::new(),
        };
        let task_map = CsilRule {
            name: "TaskMap".to_string(),
            rule_type: CsilRuleType::TypeDef(CsilTypeExpression::Map {
                key: Box::new(text()),
                value: Box::new(CsilTypeExpression::Reference("Task".to_string())),
                occurrence: None,
            }),
            position: create_test_position(),
            doc_comments: Vec::new(),
        };
        let req = group_rule_entries(
            "SubmitTaskRequest",
            vec![
                bare("task", CsilTypeExpression::Reference("Task".to_string())),
                bare("queue", text()),
                bare(
                    "counts",
                    CsilTypeExpression::Reference("StringInt64Map".to_string()),
                ),
                bare(
                    "by_id",
                    CsilTypeExpression::Reference("TaskMap".to_string()),
                ),
            ],
        );
        let err = group_rule_entries(
            "ServiceError",
            vec![
                bare("code", CsilTypeExpression::Builtin("int".to_string())),
                bare("message", text()),
            ],
        );
        let svc = CsilRule {
            name: "CorndogsService".to_string(),
            rule_type: CsilRuleType::ServiceDef(CsilServiceDefinition {
                operations: vec![CsilServiceOperation {
                    name: "submit-task".to_string(),
                    input_type: CsilTypeExpression::Reference("SubmitTaskRequest".to_string()),
                    output_type: CsilTypeExpression::Choice(vec![
                        CsilTypeExpression::Reference("Task".to_string()),
                        CsilTypeExpression::Reference("ServiceError".to_string()),
                    ]),
                    direction: CsilServiceDirection::Unidirectional,
                    position: create_test_position(),
                    doc_comments: Vec::new(),
                    wire_id: None,
                }],
                wire_id: None,
            }),
            position: create_test_position(),
            doc_comments: Vec::new(),
        };
        CsilSpecSerialized {
            rules: vec![task, string_int_map, task_map, req, err, svc],
            source_content: None,
            service_count: 1,
            fields_with_metadata_count: 0,
            declared_names: Default::default(),
        }
    }

    fn codec_content(spec: &CsilSpecSerialized) -> String {
        let mut config = create_test_config(false);
        config.target = "python-client".to_string();
        let result = generate_python_code_from_serialized(spec, &config).unwrap();
        result
            .iter()
            .find(|f| f.path == "codec.py")
            .expect("codec.py emitted")
            .content
            .clone()
    }

    #[test]
    fn codec_emits_self_contained_runtime_and_per_record_entry_points() {
        let codec = codec_content(&corndogs_spec());
        // The self-contained value model + codec.
        assert!(codec.contains("class CborTag:"));
        assert!(codec.contains("def cbor_encode(value: Any) -> bytes:"));
        assert!(codec.contains("def cbor_decode(data: bytes) -> Any:"));
        // bytes ride as a CBOR byte string (major type 2), not an int array.
        assert!(codec.contains("_csil_head(2, len(v), out)"));
        // Per-record byte entry points bound onto the dataclasses.
        assert!(codec.contains("Task.to_cbor = _task_to_cbor"));
        assert!(codec.contains("Task.from_cbor = staticmethod(_task_from_cbor)"));
        assert!(codec.contains("def _encode_submit_task_request_value(v: \"SubmitTaskRequest\")"));
        // A nested record recurses through the record helper, not a raw passthrough.
        assert!(codec.contains("csil_m[\"task\"] = _encode_task_value(v.task)"));
        // The codec imports the dataclasses to patch them.
        assert!(codec.contains("from .types import *"));
    }

    #[test]
    fn codec_orders_map_keys_canonically() {
        let codec = codec_content(&corndogs_spec());
        let body = codec.split("def _encode_task_value").nth(1).unwrap();
        // RFC 8949 §4.2.1: shorter keys first, then lexicographic. Among length-4
        // keys `tags` precedes `uuid`; `current_state` (len 13) is last.
        let pos_tags = body.find("\"tags\"").unwrap();
        let pos_uuid = body.find("\"uuid\"").unwrap();
        let pos_state = body.find("\"current_state\"").unwrap();
        assert!(
            pos_tags < pos_uuid && pos_uuid < pos_state,
            "map keys must be canonically ordered, got:\n{body}"
        );
    }

    #[test]
    fn codec_omits_absent_optional_and_keeps_bytes_field() {
        let codec = codec_content(&corndogs_spec());
        // An optional field is conditionally inserted (absent → omitted from the map).
        assert!(codec.contains("if csil_x is not None:"));
        assert!(codec.contains("csil_m[\"priority\"] = csil_x"));
        // A missing optional decodes to None; a present one is still type-checked.
        assert!(codec.contains(
            "priority=(None if tree.get(\"priority\") is None else _csil_expect_int(tree[\"priority\"]))"
        ));
        // `payload` stays a Python `bytes` (scalar identity in the value tree).
        assert!(codec.contains("csil_m[\"payload\"] = v.payload"));
    }

    /// Generate the corndogs `python-client` package, round-trip a Task through both
    /// `to_cbor`/`from_cbor` and the typed client over a loopback transport, and run it
    /// with `python3`. Skips cleanly when python3 is not on PATH so the suite stays
    /// portable.
    #[test]
    fn codec_round_trips_through_python() {
        let have = std::process::Command::new("python3")
            .arg("--version")
            .output()
            .is_ok();
        if !have {
            eprintln!("skipping: no python3 on PATH");
            return;
        }

        let mut config = create_test_config(false);
        config.target = "python-client".to_string();
        let files = generate_python_code_from_serialized(&corndogs_spec(), &config).unwrap();

        let dir = std::env::temp_dir().join(format!("csilgen-python-codec-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let pkg = dir.join("csil_gen_pkg");
        std::fs::create_dir_all(&pkg).unwrap();
        for f in &files {
            std::fs::write(pkg.join(&f.path), &f.content).unwrap();
        }
        std::fs::write(dir.join("driver.py"), CODEC_DRIVER_PYTHON).unwrap();

        let run = std::process::Command::new("python3")
            .arg("driver.py")
            .current_dir(&dir)
            .output()
            .unwrap();
        assert!(
            run.status.success(),
            "python round-trip failed:\n{}{}",
            String::from_utf8_lossy(&run.stdout),
            String::from_utf8_lossy(&run.stderr)
        );
        assert_eq!(String::from_utf8_lossy(&run.stdout).trim(), "ok");
        let _ = std::fs::remove_dir_all(&dir);
    }

    const CODEC_DRIVER_PYTHON: &str = r#"import os
import sys

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))

from csil_gen_pkg.types import Task, SubmitTaskRequest
from csil_gen_pkg.codec import *  # binds to_cbor/from_cbor onto the dataclasses
from csil_gen_pkg.client import CorndogsClient


def make_task(priority):
    return Task(
        uuid="u-123",
        current_state="PENDING",
        payload=b"\xde\xad\xbe",
        priority=priority,
        labels={"a": 1, "b": 2},
        tags=["x", "y"],
    )


def make_req(priority, queue="default"):
    # `counts` is a named scalar-map alias; `by_id` a map-of-record alias. Both must
    # survive the round-trip with their entries intact.
    return SubmitTaskRequest(
        task=make_task(priority),
        queue=queue,
        counts={"pending": 3, "done": 9},
        by_id={"first": make_task(1), "second": make_task(2)},
    )


# Direct codec round-trip through the nested record.
req = make_req(7)
back = SubmitTaskRequest.from_cbor(req.to_cbor())
assert back.task.uuid == "u-123"
assert back.task.current_state == "PENDING"
assert back.task.payload == b"\xde\xad\xbe"
assert back.task.priority == 7
assert back.task.labels == {"a": 1, "b": 2}
assert back.task.tags == ["x", "y"]
assert back.queue == "default"

# The named map alias keeps its entries (the regression dropped these).
assert back.counts == {"pending": 3, "done": 9}

# The map-of-record alias reconstructs each value as a Task, not a raw dict.
assert set(back.by_id.keys()) == {"first", "second"}
assert isinstance(back.by_id["first"], Task)
assert back.by_id["first"].uuid == "u-123"
assert back.by_id["first"].priority == 1
assert back.by_id["second"].priority == 2
assert back.by_id["first"].labels == {"a": 1, "b": 2}

# An absent optional must round-trip to None.
back2 = SubmitTaskRequest.from_cbor(make_req(None, "q").to_cbor())
assert back2.task.priority is None


# Typed client over a loopback carrier: decode the request, encode its task back.
class Loopback:
    def call(self, service, method, req):
        assert service == "CorndogsService"
        assert method == "submit-task"
        decoded = SubmitTaskRequest.from_cbor(req)
        assert decoded.counts == {"pending": 3, "done": 9}
        assert decoded.by_id["second"].priority == 2
        return decoded.task.to_cbor()

    def call_reply(self, service, method, req):
        return "Task", self.call(service, method, req)


result = CorndogsClient(Loopback()).submit_task(make_req(7))
assert result.uuid == "u-123"
assert result.payload == b"\xde\xad\xbe"
assert result.priority == 7
assert result.labels == {"a": 1, "b": 2}
assert result.tags == ["x", "y"]

print("ok")
"#;

    /// Torture spec for inline-choice codec coverage: a record field typed as an
    /// inline MIXED choice whose trailing arm carries a `.default` control
    /// operator (general `text` arm + literal arms, one Constrained-wrapped —
    /// the confirmed degraded-to-untyped-bare-text-passthrough bug), a record
    /// field typed as an inline ALL-LITERAL choice (an enum), a field
    /// referencing a NAMED MIXED choice matching the task's own illustrative
    /// example verbatim (`text / "low" / "high" .default "normal"`), and a
    /// field referencing a NAMED ALL-LITERAL choice with the same
    /// trailing-`.default` shape. The parser attaches `.default` to the
    /// immediately preceding literal (`Constrained { base_type: Literal(..),
    /// .. }`), so classification must strip that wrapper everywhere a choice
    /// arm's literal-ness is inspected, or the wrapped arm is misclassified as
    /// a second "general" (non-literal) arm.
    fn torture_choice_spec() -> CsilSpecSerialized {
        let text = || CsilTypeExpression::Builtin("text".to_string());
        let lit = |s: &str| CsilTypeExpression::Literal(CsilLiteralValue::Text(s.to_string()));
        let default_lit = |s: &str, default: &str| CsilTypeExpression::Constrained {
            base_type: Box::new(lit(s)),
            constraints: vec![CsilControlOperator::Default(CsilLiteralValue::Text(
                default.to_string(),
            ))],
        };
        // `Grade = text / "low" / "high" .default "normal"` — the task's own
        // illustrative example verbatim: a mixed choice (`TypeDef(Choice(..))`,
        // matching real specs like examples/real-world-api/e-commerce-api.csil's
        // `OrderStatus`) whose last arm is Constrained.
        let grade = CsilRule {
            name: "Grade".to_string(),
            rule_type: CsilRuleType::TypeDef(CsilTypeExpression::Choice(vec![
                text(),
                lit("low"),
                default_lit("high", "normal"),
            ])),
            position: create_test_position(),
            doc_comments: Vec::new(),
        };
        // `Priority = "low" / "high" .default "high"` — the all-literal (enum)
        // analog of `Grade`'s trailing-default shape.
        let priority = CsilRule {
            name: "Priority".to_string(),
            rule_type: CsilRuleType::TypeDef(CsilTypeExpression::Choice(vec![
                lit("low"),
                default_lit("high", "high"),
            ])),
            position: create_test_position(),
            doc_comments: Vec::new(),
        };
        let torture = group_rule_entries(
            "Torture",
            vec![
                bare(
                    "mixed_choice",
                    CsilTypeExpression::Choice(vec![
                        text(),
                        lit("not_found"),
                        default_lit("permission_denied", "permission_denied"),
                    ]),
                ),
                bare(
                    "enum_choice",
                    CsilTypeExpression::Choice(vec![lit("red"), lit("green"), lit("blue")]),
                ),
                bare("grade", CsilTypeExpression::Reference("Grade".to_string())),
                bare(
                    "priority",
                    CsilTypeExpression::Reference("Priority".to_string()),
                ),
            ],
        );
        CsilSpecSerialized {
            rules: vec![grade, priority, torture],
            source_content: None,
            service_count: 0,
            fields_with_metadata_count: 0,
            declared_names: Default::default(),
        }
    }

    #[test]
    fn inline_choice_fields_round_trip_through_python() {
        let have = std::process::Command::new("python3")
            .arg("--version")
            .output()
            .is_ok();
        if !have {
            eprintln!("skipping: no python3 on PATH");
            return;
        }

        let config = create_test_config(false);
        let files = generate_python_code_from_serialized(&torture_choice_spec(), &config).unwrap();

        let dir =
            std::env::temp_dir().join(format!("csilgen-python-choice-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let pkg = dir.join("csil_gen_pkg");
        std::fs::create_dir_all(&pkg).unwrap();
        for f in &files {
            std::fs::write(pkg.join(&f.path), &f.content).unwrap();
        }
        std::fs::write(dir.join("driver.py"), CHOICE_DRIVER_PYTHON).unwrap();

        // python3 -m py_compile from OUTSIDE the package dir: a generated
        // `types.py` shadows the stdlib `types` module if run from inside it.
        let compile = std::process::Command::new("python3")
            .arg("-m")
            .arg("py_compile")
            .arg(pkg.join("types.py"))
            .arg(pkg.join("codec.py"))
            .current_dir(&dir)
            .output()
            .unwrap();
        assert!(
            compile.status.success(),
            "py_compile failed:\n{}{}",
            String::from_utf8_lossy(&compile.stdout),
            String::from_utf8_lossy(&compile.stderr)
        );

        let run = std::process::Command::new("python3")
            .arg("driver.py")
            .current_dir(&dir)
            .output()
            .unwrap();
        assert!(
            run.status.success(),
            "python inline-choice round-trip failed:\n{}{}",
            String::from_utf8_lossy(&run.stdout),
            String::from_utf8_lossy(&run.stderr)
        );
        assert_eq!(String::from_utf8_lossy(&run.stdout).trim(), "ok");
        let _ = std::fs::remove_dir_all(&dir);
    }

    const CHOICE_DRIVER_PYTHON: &str = r#"import os
import sys

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))

from csil_gen_pkg.types import Torture
from csil_gen_pkg.codec import *  # binds to_cbor/from_cbor onto the dataclasses
from csil_gen_pkg.codec import CsilDecodeError

# A literal arm ("not_found") wins over the general `text` arm on encode
# (literal-first precedence) and must still round-trip byte-for-byte — the
# confirmed bug degraded this field to an untyped bare-text passthrough with no
# tagged sum and no validation.
t1 = Torture(mixed_choice="not_found", enum_choice="red", grade="low", priority="low")
back1 = Torture.from_cbor(t1.to_cbor())
assert back1.mixed_choice == "not_found"
assert back1.enum_choice == "red"
assert back1.grade == "low"
assert back1.priority == "low"

# A value matching no literal arm falls back to the general `text` arm, for
# both the inline mixed_choice field and the named Grade union.
t2 = Torture(
    mixed_choice="some other reason",
    enum_choice="blue",
    grade="something_else",
    priority="high",
)
back2 = Torture.from_cbor(t2.to_cbor())
assert back2.mixed_choice == "some other reason"
assert back2.enum_choice == "blue"
assert back2.grade == "something_else"
# Priority's trailing `.default "high"` arm is still a plain literal enum
# member on the wire — bare text, not a tagged sum — and must still classify
# (and round-trip) as an enum member despite the `.default` control-operator
# wrapper the parser attaches to it.
assert back2.priority == "high"

# The Constrained-wrapped literal arm itself ("permission_denied" on
# mixed_choice, "high" on Grade) must still classify and encode like a bare
# literal arm: its own declared index, not folded into (or shadowed by) the
# general arm.
t3 = Torture(
    mixed_choice="permission_denied", enum_choice="green", grade="high", priority="low"
)
back3 = Torture.from_cbor(t3.to_cbor())
assert back3.mixed_choice == "permission_denied"
assert back3.enum_choice == "green"
assert back3.grade == "high"

# The tagged sum's wire shape: [variant_index, value], literal-first indices in
# declaration order (0 = the general `text` arm, 1 = "not_found", 2 =
# "permission_denied").
from csil_gen_pkg.codec import _encode_torture_value

assert _encode_torture_value(t1)["mixed_choice"] == [1, "not_found"]
assert _encode_torture_value(t2)["mixed_choice"] == [0, "some other reason"]
assert _encode_torture_value(t3)["mixed_choice"] == [2, "permission_denied"]
assert _encode_torture_value(t1)["grade"] == [1, "low"]
assert _encode_torture_value(t3)["grade"] == [2, "high"]

# Decode strictly validates membership on the enum-shaped field and rejects an
# undeclared value ("purple" is not one of red/green/blue).
bogus = cbor_encode(
    {"mixed_choice": [1, "not_found"], "enum_choice": "purple", "grade": "low"}
)
try:
    Torture.from_cbor(bogus)
    raise AssertionError("expected CsilDecodeError for an undeclared enum member")
except CsilDecodeError:
    pass

print("ok")
"#;

    /// A spec covering every field-type category the strict decode validation must
    /// enforce: scalars (uint/bool/text/bytes/float), tagged core types
    /// (timestamp/decimal), an array of bytes, a nested record, a positional tuple, a
    /// payload-carrying union, and an enum (all-literal type-choice). Used by
    /// `codec_decode_rejects_wrong_cbor_types` to craft CBOR payloads that lie about a
    /// field's declared type and confirm the generated decoder rejects each one.
    fn strict_decode_spec() -> CsilSpecSerialized {
        let text = || CsilTypeExpression::Builtin("text".to_string());
        let int_ = || CsilTypeExpression::Builtin("int".to_string());

        let inner = group_rule_entries("Inner", vec![bare("n", int_())]);

        let color = CsilRule {
            name: "Color".to_string(),
            rule_type: CsilRuleType::TypeChoice(vec![
                CsilTypeExpression::Literal(CsilLiteralValue::Text("red".to_string())),
                CsilTypeExpression::Literal(CsilLiteralValue::Text("green".to_string())),
                CsilTypeExpression::Literal(CsilLiteralValue::Text("blue".to_string())),
            ]),
            position: create_test_position(),
            doc_comments: Vec::new(),
        };
        let int_or_text = CsilRule {
            name: "IntOrText".to_string(),
            rule_type: CsilRuleType::TypeChoice(vec![int_(), text()]),
            position: create_test_position(),
            doc_comments: Vec::new(),
        };

        let widget = group_rule_entries(
            "Widget",
            vec![
                bare("id", CsilTypeExpression::Builtin("uint".to_string())),
                bare("flag", CsilTypeExpression::Builtin("bool".to_string())),
                bare("name", text()),
                bare("blob", CsilTypeExpression::Builtin("bytes".to_string())),
                bare("ratio", CsilTypeExpression::Builtin("float".to_string())),
                bare("due", CsilTypeExpression::Builtin("date".to_string())),
                bare("ts", CsilTypeExpression::Builtin("timestamp".to_string())),
                bare("amount", CsilTypeExpression::Builtin("decimal".to_string())),
                bare(
                    "items",
                    CsilTypeExpression::Array {
                        element_type: Box::new(CsilTypeExpression::Builtin("bytes".to_string())),
                        occurrence: None,
                    },
                ),
                bare("color", CsilTypeExpression::Reference("Color".to_string())),
                bare(
                    "choice",
                    CsilTypeExpression::Reference("IntOrText".to_string()),
                ),
                bare("inner", CsilTypeExpression::Reference("Inner".to_string())),
                bare(
                    "pair",
                    CsilTypeExpression::Tuple(tuple_group(vec![
                        (None, text(), None),
                        (None, int_(), None),
                    ])),
                ),
            ],
        );

        CsilSpecSerialized {
            rules: vec![color, int_or_text, inner, widget],
            source_content: None,
            service_count: 0,
            fields_with_metadata_count: 0,
            declared_names: Default::default(),
        }
    }

    /// Craft CBOR payloads (via the generated codec's own unchecked `cbor_encode` over
    /// a hand-built value tree — encode has no strictness by design) that lie about one
    /// field's declared type, and confirm `Widget.from_cbor` rejects every one of them
    /// with `CsilDecodeError` while the well-typed baseline still round-trips. This is
    /// the regression test for
    /// docs/csilgen-requests/python-codec-decode-skips-type-validation.md: a
    /// `bytes`-declared field fed CBOR text (the linkkeys `claim_value` case) must not
    /// silently decode to a `str`.
    #[test]
    fn codec_decode_rejects_wrong_cbor_types() {
        let have = std::process::Command::new("python3")
            .arg("--version")
            .output()
            .is_ok();
        if !have {
            eprintln!("skipping: no python3 on PATH");
            return;
        }

        let config = create_test_config(false);
        let files = generate_python_code_from_serialized(&strict_decode_spec(), &config).unwrap();

        let dir =
            std::env::temp_dir().join(format!("csilgen-python-strictdec-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let pkg = dir.join("csil_gen_pkg");
        std::fs::create_dir_all(&pkg).unwrap();
        for f in &files {
            std::fs::write(pkg.join(&f.path), &f.content).unwrap();
        }
        std::fs::write(dir.join("driver.py"), STRICT_DECODE_DRIVER_PYTHON).unwrap();

        let run = std::process::Command::new("python3")
            .arg("driver.py")
            .current_dir(&dir)
            .output()
            .unwrap();
        assert!(
            run.status.success(),
            "python strict-decode check failed:\n{}{}",
            String::from_utf8_lossy(&run.stdout),
            String::from_utf8_lossy(&run.stderr)
        );
        assert_eq!(String::from_utf8_lossy(&run.stdout).trim(), "ok");
        let _ = std::fs::remove_dir_all(&dir);
    }

    const STRICT_DECODE_DRIVER_PYTHON: &str = r#"import os
import sys

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))

from csil_gen_pkg.types import Color, Widget
from csil_gen_pkg.codec import cbor_encode, CborTag, CsilDecodeError


def base_tree():
    return {
        "id": 1,
        "flag": True,
        "name": "hello",
        "blob": b"\x01\x02",
        "ratio": 1.5,
        "due": CborTag(1004, "2000-02-29"),
        "ts": CborTag(0, "2020-01-01T00:00:00Z"),
        "amount": CborTag(4, [0, 100]),
        "items": [b"\x01", b"\x02"],
        "color": "red",
        "choice": [0, 5],
        "inner": {"n": 3},
        "pair": ["x", 1],
    }


def expect_raises(tree, msg):
    try:
        Widget.from_cbor(cbor_encode(tree))
    except CsilDecodeError:
        return
    except Exception as e:
        raise AssertionError(
            f"{msg}: expected CsilDecodeError, got {type(e).__name__}: {e}"
        )
    raise AssertionError(f"{msg}: expected decode to raise, but it succeeded")


# The well-typed baseline must still decode cleanly (existing positive round-trips
# are not collateral damage from the added strictness).
w = Widget.from_cbor(cbor_encode(base_tree()))
assert w.id == 1
assert w.flag is True
assert w.name == "hello"
assert w.blob == b"\x01\x02"
assert w.ratio == 1.5
assert w.items == [b"\x01", b"\x02"]
assert w.color is Color.RED
assert str(w.color) == "red"
assert Widget.from_cbor(w.to_cbor()).color is Color.RED
assert w.choice == 5
assert w.inner.n == 3
assert w.pair == ("x", 1)

# bytes-declared/text-supplied: the request's exact case (linkkeys claim_value).
t = base_tree()
t["blob"] = "not-bytes"
expect_raises(t, "text where bytes declared")

# text/int confusion.
t = base_tree()
t["name"] = 123
expect_raises(t, "int where text declared")

# bool/int confusion: an int must not pass where bool is declared.
t = base_tree()
t["flag"] = 1
expect_raises(t, "int where bool declared")

# bool/int confusion, the other direction: bool must not pass where int is declared
# (Python's bool is an int subclass).
t = base_tree()
t["id"] = True
expect_raises(t, "bool where uint declared")

# wrong-type list element.
t = base_tree()
t["items"] = [b"\x01", "not-bytes"]
expect_raises(t, "wrong-type list element")

from datetime import date
assert type(w.due) is date and w.due == date(2000, 2, 29)
assert Widget.from_cbor(w.to_cbor()).due == w.due
assert bytes.fromhex("d903ec6a") + b"2000-02-29" in w.to_cbor()
for invalid in ["2026-02-30", "1900-02-29", "2026-04-31", "2026-1-01", "20260201", "2026-01-01T00:00:00Z"]:
    expect_raises(dict(base_tree(), due=CborTag(1004, invalid)), invalid)
for invalid in ["2000-02-29", CborTag(0, "2000-02-29"), CborTag(1004, b"2000-02-29")]:
    expect_raises(dict(base_tree(), due=invalid), "date tag and payload type")

# wrong tag on timestamp.
t = base_tree()
t["ts"] = CborTag(1, "2020-01-01T00:00:00Z")
expect_raises(t, "wrong tag on timestamp")

# timestamp supplied bare, with no tag at all.
t = base_tree()
t["ts"] = "2020-01-01T00:00:00Z"
expect_raises(t, "untagged timestamp")

# wrong tag on decimal.
t = base_tree()
t["amount"] = CborTag(5, [0, 100])
expect_raises(t, "wrong tag on decimal")

# union with a bad variant index.
t = base_tree()
t["choice"] = [7, 5]
expect_raises(t, "union with unknown variant index")

# union payload mismatched for its declared index.
t = base_tree()
t["choice"] = [0, "not-an-int"]
expect_raises(t, "union payload mismatched for its index")

# enum value outside the declared set.
t = base_tree()
t["color"] = "purple"
expect_raises(t, "enum value outside declared set")

# enum wrong major type (int instead of the declared text kind).
t = base_tree()
t["color"] = 1
expect_raises(t, "enum wrong major type")

# nested record supplied as a non-map.
t = base_tree()
t["inner"] = "not-a-record"
expect_raises(t, "nested record wrong shape")

# tuple wrong arity.
t = base_tree()
t["pair"] = ["only-one"]
expect_raises(t, "tuple wrong arity")

# tuple element wrong type.
t = base_tree()
t["pair"] = [1, "wrong"]
expect_raises(t, "tuple element wrong type")

print("ok")
"#;

    /// A spec with one record field typed as a mixed union (`text / "pending" /
    /// "confirmed" / "cancelled"`), matching `OrderStatus` in
    /// examples/real-world-api/e-commerce-api.csil. Used by
    /// `mixed_union_encode_prefers_literal_over_general_arm` to confirm the emitted
    /// `_encode_<u>_value` checks literal arms (by value) before the shared general
    /// arm, and that `_decode_<u>_value` accepts and correctly reconstructs every
    /// declared index, literal arms included.
    fn mixed_union_spec() -> CsilSpecSerialized {
        let status = CsilRule {
            name: "OrderStatus".to_string(),
            rule_type: CsilRuleType::TypeChoice(vec![
                CsilTypeExpression::Builtin("text".to_string()),
                CsilTypeExpression::Literal(CsilLiteralValue::Text("pending".to_string())),
                CsilTypeExpression::Literal(CsilLiteralValue::Text("confirmed".to_string())),
                CsilTypeExpression::Literal(CsilLiteralValue::Text("cancelled".to_string())),
            ]),
            position: create_test_position(),
            doc_comments: Vec::new(),
        };
        let order = group_rule_entries(
            "Order",
            vec![bare(
                "status",
                CsilTypeExpression::Reference("OrderStatus".to_string()),
            )],
        );

        CsilSpecSerialized {
            rules: vec![status, order],
            source_content: None,
            service_count: 0,
            fields_with_metadata_count: 0,
            declared_names: Default::default(),
        }
    }

    /// Regression test for the general-arm-shadows-literals bug: before the fix, the
    /// generated `_encode_order_status_value` checked `isinstance(csil_v, str)`
    /// (the general `text` arm, index 0) before any literal arm, so every string —
    /// including `"pending"` — took index 0 and indices 1-3 were unreachable dead
    /// code. Confirms literal-first indices, the general-arm fallback for a
    /// non-literal string, and that decode accepts (and validates) every declared
    /// index.
    #[test]
    fn mixed_union_encode_prefers_literal_over_general_arm() {
        let have = std::process::Command::new("python3")
            .arg("--version")
            .output()
            .is_ok();
        if !have {
            eprintln!("skipping: no python3 on PATH");
            return;
        }

        let config = create_test_config(false);
        let files = generate_python_code_from_serialized(&mixed_union_spec(), &config).unwrap();

        let dir =
            std::env::temp_dir().join(format!("csilgen-python-mixedunion-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let pkg = dir.join("csil_gen_pkg");
        std::fs::create_dir_all(&pkg).unwrap();
        for f in &files {
            std::fs::write(pkg.join(&f.path), &f.content).unwrap();
        }
        std::fs::write(dir.join("driver.py"), MIXED_UNION_DRIVER_PYTHON).unwrap();

        let run = std::process::Command::new("python3")
            .arg("driver.py")
            .current_dir(&dir)
            .output()
            .unwrap();
        assert!(
            run.status.success(),
            "python mixed-union check failed:\n{}{}",
            String::from_utf8_lossy(&run.stdout),
            String::from_utf8_lossy(&run.stderr)
        );
        assert_eq!(String::from_utf8_lossy(&run.stdout).trim(), "ok");
        let _ = std::fs::remove_dir_all(&dir);
    }

    const MIXED_UNION_DRIVER_PYTHON: &str = r#"import os
import sys

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))

from csil_gen_pkg.codec import (
    _encode_order_status_value,
    _decode_order_status_value,
    CsilDecodeError,
)

# A declared literal must win its own index over the general `text` arm, even
# though both dispatch on the same Python `str` type.
assert _encode_order_status_value("pending") == [1, "pending"]
assert _encode_order_status_value("confirmed") == [2, "confirmed"]
assert _encode_order_status_value("cancelled") == [3, "cancelled"]

# A string that matches no literal falls back to the general arm, index 0.
assert _encode_order_status_value("on-hold") == [0, "on-hold"]

# Every declared index decodes back to its value, literal arms included.
assert _decode_order_status_value([0, "on-hold"]) == "on-hold"
assert _decode_order_status_value([1, "pending"]) == "pending"
assert _decode_order_status_value([2, "confirmed"]) == "confirmed"
assert _decode_order_status_value([3, "cancelled"]) == "cancelled"

# A literal arm still validates its payload rather than trusting the index: an
# index that claims "pending" but carries a different string must be rejected.
try:
    _decode_order_status_value([1, "confirmed"])
    raise AssertionError("expected CsilDecodeError for literal/value mismatch")
except CsilDecodeError:
    pass

# An out-of-range index is rejected too.
try:
    _decode_order_status_value([99, "pending"])
    raise AssertionError("expected CsilDecodeError for unknown variant index")
except CsilDecodeError:
    pass

print("ok")
"#;

    /// A spec with a named union whose two variants are BOTH general (non-literal)
    /// arms that share the same Python `isinstance` dispatch type — two `Map`
    /// shapes both narrow to `dict`, so encode genuinely cannot tell them apart at
    /// runtime and must fall back to CSIL's declaration-order tie-break: the FIRST
    /// declared general arm wins, not the last. Also carries the same two-general-
    /// arm shape as an INLINE choice field, exercising `py_choice_enc_call`'s
    /// separate (but parallel) grouping logic.
    fn general_arm_shadowing_spec() -> CsilSpecSerialized {
        let map_of = |value_kind: &str| CsilTypeExpression::Map {
            key: Box::new(CsilTypeExpression::Builtin("text".to_string())),
            value: Box::new(CsilTypeExpression::Builtin(value_kind.to_string())),
            occurrence: None,
        };
        let thing = CsilRule {
            name: "Thing".to_string(),
            rule_type: CsilRuleType::TypeChoice(vec![map_of("int"), map_of("text")]),
            position: create_test_position(),
            doc_comments: Vec::new(),
        };
        let holder = group_rule_entries(
            "Holder",
            vec![
                bare("thing", CsilTypeExpression::Reference("Thing".to_string())),
                bare(
                    "inline_thing",
                    CsilTypeExpression::Choice(vec![map_of("int"), map_of("text")]),
                ),
            ],
        );
        CsilSpecSerialized {
            rules: vec![thing, holder],
            source_content: None,
            service_count: 0,
            fields_with_metadata_count: 0,
            declared_names: Default::default(),
        }
    }

    /// Regression test for the last-wins `general_idx` overwrite bug in BOTH
    /// `emit_union_codec` (named unions) and `py_choice_enc_call` (inline choices):
    /// before the fix, the SECOND declared general arm silently overwrote the
    /// first in the `dict`-typed group, so the first-declared variant (index 0)
    /// was unreachable dead code on encode. Confirms the FIRST declared general
    /// arm wins, per CSIL's declaration-order-is-priority contract, for both the
    /// named union and the inline choice, with a live python3 round-trip proof.
    #[test]
    fn general_arm_first_wins_not_last_on_shared_dispatch_type() {
        let have = std::process::Command::new("python3")
            .arg("--version")
            .output()
            .is_ok();
        if !have {
            eprintln!("skipping: no python3 on PATH");
            return;
        }

        let config = create_test_config(false);
        let files =
            generate_python_code_from_serialized(&general_arm_shadowing_spec(), &config).unwrap();

        let dir = std::env::temp_dir().join(format!(
            "csilgen-python-general-shadow-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let pkg = dir.join("csil_gen_pkg");
        std::fs::create_dir_all(&pkg).unwrap();
        for f in &files {
            std::fs::write(pkg.join(&f.path), &f.content).unwrap();
        }
        std::fs::write(dir.join("driver.py"), GENERAL_ARM_DRIVER_PYTHON).unwrap();

        let run = std::process::Command::new("python3")
            .arg("driver.py")
            .current_dir(&dir)
            .output()
            .unwrap();
        assert!(
            run.status.success(),
            "python general-arm-shadowing check failed:\n{}{}",
            String::from_utf8_lossy(&run.stdout),
            String::from_utf8_lossy(&run.stderr)
        );
        assert_eq!(String::from_utf8_lossy(&run.stdout).trim(), "ok");
        let _ = std::fs::remove_dir_all(&dir);
    }

    const GENERAL_ARM_DRIVER_PYTHON: &str = r#"import os
import sys

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))

from csil_gen_pkg.types import Holder
from csil_gen_pkg.codec import *  # binds to_cbor/from_cbor onto the dataclasses
from csil_gen_pkg.codec import _encode_thing_value, _decode_thing_value, _encode_holder_value

# Both variants of the named union are `Map`-shaped, so Python's isinstance sees
# both as `dict` — encode cannot distinguish them structurally and must fall back
# to CSIL's declaration order: the FIRST declared arm (index 0) wins, not the
# last (index 1).
assert _encode_thing_value({"a": 1}) == [0, {"a": 1}]

# Decode still reconstructs each declared index correctly, independent of which
# index encode happens to choose.
assert _decode_thing_value([0, {"a": 1}]) == {"a": 1}
assert _decode_thing_value([1, {"a": "x"}]) == {"a": "x"}

# The same shape declared inline (no named rule) exercises the parallel
# `py_choice_enc_call` grouping logic and must agree: index 0 wins there too.
h = Holder(thing={"a": 1}, inline_thing={"b": 2})
tree = _encode_holder_value(h)
assert tree["thing"] == [0, {"a": 1}], tree["thing"]
assert tree["inline_thing"] == [0, {"b": 2}], tree["inline_thing"]

# Full round-trip through the dataclass confirms the encode choice survives CBOR.
back = Holder.from_cbor(h.to_cbor())
assert back.thing == {"a": 1}
assert back.inline_thing == {"b": 2}

print("ok")
"#;

    /// A spec pinning THE contract (`csilgen_common::classify_choice`): an
    /// all-literal choice is an Enum regardless of whether its literals share one
    /// CBOR-scalar kind. `Status = "pending" / "shipped" / 0 / 1` mixes text and
    /// integer literals — both as a named rule (`python_enum_defs`/
    /// `emit_enum_codec`) and as an inline field choice (`py_dec_value`/
    /// `py_enc_value`'s `Choice` arm) — pinning that BOTH paths classify it as an
    /// enum (bare wire value, membership-checked decode) rather than
    /// misclassifying it as a union (a `[index, value]` tagged sum) or, for the
    /// named case, silently skipping decode validation altogether (the confirmed
    /// defect: a mixed-kind named choice previously matched neither
    /// `python_enum_defs`, which required kind-uniform literals, nor
    /// `python_union_defs`, which excludes all-literal choices — so it fell
    /// through to NO codec at all, with decode performing zero membership check).
    fn mixed_kind_enum_spec() -> CsilSpecSerialized {
        let text_lit = |s: &str| CsilTypeExpression::Literal(CsilLiteralValue::Text(s.to_string()));
        let int_lit = |n: i64| CsilTypeExpression::Literal(CsilLiteralValue::Integer(n));
        let members = || {
            vec![
                text_lit("pending"),
                text_lit("shipped"),
                int_lit(0),
                int_lit(1),
            ]
        };
        let status = CsilRule {
            name: "Status".to_string(),
            rule_type: CsilRuleType::TypeDef(CsilTypeExpression::Choice(members())),
            position: create_test_position(),
            doc_comments: Vec::new(),
        };
        let order = group_rule_entries(
            "Order",
            vec![
                bare(
                    "status",
                    CsilTypeExpression::Reference("Status".to_string()),
                ),
                bare("inline_status", CsilTypeExpression::Choice(members())),
            ],
        );
        CsilSpecSerialized {
            rules: vec![status, order],
            source_content: None,
            service_count: 0,
            fields_with_metadata_count: 0,
            declared_names: Default::default(),
        }
    }

    /// The `_csil_expect_enum_scalar` runtime gate is pay-for-what-you-use: absent
    /// from a codec whose spec has no mixed-kind literal choice (so pre-existing
    /// specs keep byte-identical output), present exactly when some generated
    /// decode calls it.
    #[test]
    fn enum_scalar_gate_emitted_only_for_mixed_kind_specs() {
        let config = create_test_config(false);

        let mixed = generate_python_code_from_serialized(&mixed_kind_enum_spec(), &config).unwrap();
        let mixed_codec = &mixed.iter().find(|f| f.path == "codec.py").unwrap().content;
        assert!(
            mixed_codec.contains("def _csil_expect_enum_scalar"),
            "a mixed-kind enum spec must carry the scalar gate its decode calls"
        );

        // `torture_choice_spec` exercises enums and unions heavily, but every
        // literal vocabulary in it is kind-uniform (all text) — the gate must not
        // appear.
        let uniform =
            generate_python_code_from_serialized(&torture_choice_spec(), &config).unwrap();
        let uniform_codec = &uniform
            .iter()
            .find(|f| f.path == "codec.py")
            .unwrap()
            .content;
        assert!(
            !uniform_codec.contains("_csil_expect_enum_scalar"),
            "a kind-uniform spec must not carry the unused scalar gate"
        );
    }

    /// Live python3 round-trip proof for the mixed-kind-literal-choice defect:
    /// every declared member of a text+int vocabulary encodes/decodes correctly
    /// through both the named `Status` reference and an equivalent inline choice
    /// field, the wire form is confirmed bare (not a tagged sum), and an
    /// out-of-vocabulary value of EACH declared kind is rejected by decode.
    #[test]
    fn mixed_kind_literal_choice_is_enum_round_trips_through_python() {
        let have = std::process::Command::new("python3")
            .arg("--version")
            .output()
            .is_ok();
        if !have {
            eprintln!("skipping: no python3 on PATH");
            return;
        }

        let config = create_test_config(false);
        let files = generate_python_code_from_serialized(&mixed_kind_enum_spec(), &config).unwrap();

        let dir =
            std::env::temp_dir().join(format!("csilgen-python-mixed-enum-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let pkg = dir.join("csil_gen_pkg");
        std::fs::create_dir_all(&pkg).unwrap();
        for f in &files {
            std::fs::write(pkg.join(&f.path), &f.content).unwrap();
        }
        std::fs::write(dir.join("driver.py"), MIXED_KIND_ENUM_DRIVER_PYTHON).unwrap();

        let run = std::process::Command::new("python3")
            .arg("driver.py")
            .current_dir(&dir)
            .output()
            .unwrap();
        assert!(
            run.status.success(),
            "python mixed-kind-enum check failed:\n{}{}",
            String::from_utf8_lossy(&run.stdout),
            String::from_utf8_lossy(&run.stderr)
        );
        assert_eq!(String::from_utf8_lossy(&run.stdout).trim(), "ok");
        let _ = std::fs::remove_dir_all(&dir);
    }

    const MIXED_KIND_ENUM_DRIVER_PYTHON: &str = r#"import os
import sys

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))

from csil_gen_pkg.types import Order
from csil_gen_pkg.codec import *  # binds to_cbor/from_cbor onto the dataclasses
from csil_gen_pkg.codec import CsilDecodeError, _decode_status_value, _encode_order_value

# Every declared member of the mixed text+int vocabulary round-trips, for both
# the named Status reference and the equivalent inline choice field.
for member in ("pending", "shipped", 0, 1):
    o = Order(status=member, inline_status=member)
    back = Order.from_cbor(o.to_cbor())
    assert back.status == member, (member, back.status)
    assert back.inline_status == member, (member, back.inline_status)

# The named enum's own decode function validates membership across both kinds.
assert _decode_status_value("pending") == "pending"
assert _decode_status_value(1) == 1

# The wire form is the bare literal itself (an Enum), not a [index, value] tagged
# sum (a Union) — this is the classification itself, not just the value.
tree = _encode_order_value(Order(status="pending", inline_status=0))
assert tree["status"] == "pending", tree["status"]
assert tree["inline_status"] == 0, tree["inline_status"]

# An out-of-vocabulary value of a DECLARED kind is rejected, for both kinds
# present in the mixed vocabulary.
try:
    _decode_status_value("other")
    raise AssertionError("expected CsilDecodeError for undeclared text member")
except CsilDecodeError:
    pass
try:
    _decode_status_value(2)
    raise AssertionError("expected CsilDecodeError for undeclared int member")
except CsilDecodeError:
    pass

# Same rejection through the full record decode path, for both the named and
# inline fields.
bogus_named = cbor_encode({"status": "other", "inline_status": "pending"})
try:
    Order.from_cbor(bogus_named)
    raise AssertionError("expected CsilDecodeError for undeclared status")
except CsilDecodeError:
    pass

bogus_inline = cbor_encode({"status": "pending", "inline_status": 2})
try:
    Order.from_cbor(bogus_inline)
    raise AssertionError("expected CsilDecodeError for undeclared inline_status")
except CsilDecodeError:
    pass

print("ok")
"#;

    /// Generate the default (`both`) `python-client` package and drive the ASYNC twin
    /// through `asyncio.run(...)` over an async loopback transport: the typed request
    /// is awaited across the seam and the typed response survives the round-trip.
    /// Skips cleanly when python3 is absent, mirroring the sync round-trip test.
    #[test]
    fn async_client_round_trips_through_python() {
        let have = std::process::Command::new("python3")
            .arg("--version")
            .output()
            .is_ok();
        if !have {
            eprintln!("skipping: no python3 on PATH");
            return;
        }

        // No `client_style` option → default `both`, so both client.py and the async
        // twin client_async.py are emitted; the driver exercises the twin.
        let mut config = create_test_config(false);
        config.target = "python-client".to_string();
        let files = generate_python_code_from_serialized(&corndogs_spec(), &config).unwrap();
        assert!(files.iter().any(|f| f.path == "client_async.py"));

        let dir = std::env::temp_dir().join(format!("csilgen-python-async-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let pkg = dir.join("csil_gen_pkg");
        std::fs::create_dir_all(&pkg).unwrap();
        for f in &files {
            std::fs::write(pkg.join(&f.path), &f.content).unwrap();
        }
        std::fs::write(dir.join("driver.py"), ASYNC_CLIENT_DRIVER_PYTHON).unwrap();

        let run = std::process::Command::new("python3")
            .arg("driver.py")
            .current_dir(&dir)
            .output()
            .unwrap();
        assert!(
            run.status.success(),
            "python async round-trip failed:\n{}{}",
            String::from_utf8_lossy(&run.stdout),
            String::from_utf8_lossy(&run.stderr)
        );
        assert_eq!(String::from_utf8_lossy(&run.stdout).trim(), "ok");
        let _ = std::fs::remove_dir_all(&dir);
    }

    const ASYNC_CLIENT_DRIVER_PYTHON: &str = r#"import asyncio
import os
import sys

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))

from csil_gen_pkg.types import Task, SubmitTaskRequest
from csil_gen_pkg.codec import *  # binds to_cbor/from_cbor onto the dataclasses
from csil_gen_pkg.client_async import CorndogsAsyncClient


def make_task(priority):
    return Task(
        uuid="u-123",
        current_state="PENDING",
        payload=b"\xde\xad\xbe",
        priority=priority,
        labels={"a": 1, "b": 2},
        tags=["x", "y"],
    )


def make_req(priority, queue="default"):
    return SubmitTaskRequest(
        task=make_task(priority),
        queue=queue,
        counts={"pending": 3, "done": 9},
        by_id={"first": make_task(1), "second": make_task(2)},
    )


# Async loopback carrier: the seam is a coroutine the generated client awaits. It
# decodes the request and encodes its task back, after yielding to the event loop so
# the await is a real suspension point, not a synchronous shortcut.
class AsyncLoopback:
    async def call(self, service, method, req):
        assert service == "CorndogsService"
        assert method == "submit-task"
        await asyncio.sleep(0)
        decoded = SubmitTaskRequest.from_cbor(req)
        assert decoded.counts == {"pending": 3, "done": 9}
        assert decoded.by_id["second"].priority == 2
        return decoded.task.to_cbor()

    async def call_reply(self, service, method, req):
        return "Task", await self.call(service, method, req)


async def main():
    result = await CorndogsAsyncClient(AsyncLoopback()).submit_task(make_req(7))
    assert result.uuid == "u-123"
    assert result.payload == b"\xde\xad\xbe"
    assert result.priority == 7
    assert result.labels == {"a": 1, "b": 2}
    assert result.tags == ["x", "y"]


asyncio.run(main())
print("ok")
"#;

    /// `emit_packages` must be the sole trigger: absent or not listing Python leaves
    /// the default flat layout untouched; listing Python adds exactly a `pyproject.toml`
    /// carrying the requested distribution name and version.
    #[test]
    fn pyproject_emitted_iff_emit_packages_includes_python() {
        // No emit_packages at all → no pyproject, flat layout preserved.
        let base = create_test_config(false);
        let plain = generate_python_code_from_serialized(&corndogs_spec(), &base).unwrap();
        assert!(plain.iter().all(|f| f.path != "pyproject.toml"));
        assert!(plain.iter().any(|f| f.path == "types.py"));

        // emit_packages present but Python not listed → still no pyproject.
        let mut other = create_test_config(false);
        other.options.insert(
            "emit_packages".to_string(),
            serde_json::json!(["go", "rust"]),
        );
        let other_files = generate_python_code_from_serialized(&corndogs_spec(), &other).unwrap();
        assert!(other_files.iter().all(|f| f.path != "pyproject.toml"));
        assert!(other_files.iter().any(|f| f.path == "types.py"));

        // Python listed → pyproject emitted with the configured coordinates, and the
        // modules relocate under the import-package directory.
        let mut pkg = create_test_config(false);
        pkg.target = "python-client".to_string();
        pkg.options
            .insert("emit_packages".to_string(), serde_json::json!(["python"]));
        pkg.options.insert(
            "package_name".to_string(),
            serde_json::json!("acme-corndogs"),
        );
        pkg.options
            .insert("package_version".to_string(), serde_json::json!("2.3.4"));
        let files = generate_python_code_from_serialized(&corndogs_spec(), &pkg).unwrap();

        let toml = files
            .iter()
            .find(|f| f.path == "pyproject.toml")
            .expect("pyproject.toml emitted in package mode");
        assert!(toml.content.contains("name = \"acme-corndogs\""));
        assert!(toml.content.contains("version = \"2.3.4\""));
        // The `-` is illegal in an import name, so discovery points at the sanitized dir.
        assert!(toml.content.contains("packages = [\"acme_corndogs\"]"));
        assert!(toml.content.contains("requires-python"));

        // Every module now lives under the import package; only the dist-root metadata
        // files (`pyproject.toml`, `genquickstart.md`) are left beside it.
        for f in &files {
            if f.path == "pyproject.toml" || f.path == "genquickstart.md" {
                continue;
            }
            assert!(
                f.path.starts_with("acme_corndogs/"),
                "expected {} under import package dir",
                f.path
            );
        }
        assert!(files.iter().any(|f| f.path == "acme_corndogs/__init__.py"));
        // The README rides at the dist root alongside the pyproject in package mode.
        let readme = files
            .iter()
            .find(|f| f.path == "genquickstart.md")
            .expect("genquickstart.md emitted at dist root in package mode");
        assert!(readme.content.contains("# acme-corndogs"));
        assert!(readme.content.contains("## CSIL-RPC (HTTP)"));
    }

    /// Defaults apply when the coordinate options are omitted entirely.
    #[test]
    fn package_mode_defaults_distribution_and_version() {
        let mut cfg = create_test_config(false);
        cfg.options
            .insert("emit_packages".to_string(), serde_json::json!(["python"]));
        let files = generate_python_code_from_serialized(&corndogs_spec(), &cfg).unwrap();
        let toml = files
            .iter()
            .find(|f| f.path == "pyproject.toml")
            .expect("pyproject emitted");
        assert!(toml.content.contains("name = \"csilgen_client\""));
        assert!(toml.content.contains("version = \"0.1.0\""));
        assert!(files.iter().any(|f| f.path == "csilgen_client/__init__.py"));
    }

    /// In package mode the README is emitted by default, and an explicit
    /// `emit_readme: false` suppresses only the README — `pyproject.toml` and the
    /// relocated modules are unaffected.
    #[test]
    fn emit_readme_false_suppresses_only_readme_in_package_mode() {
        let mut cfg = create_test_config(false);
        cfg.options
            .insert("emit_packages".to_string(), serde_json::json!(["python"]));

        // Default: README present alongside the pyproject.
        let files = generate_python_code_from_serialized(&corndogs_spec(), &cfg).unwrap();
        assert!(
            files.iter().any(|f| f.path == "genquickstart.md"),
            "README must be emitted by default in package mode"
        );

        // Explicit opt-out: README gone, pyproject and modules still present.
        cfg.options
            .insert("emit_readme".to_string(), serde_json::json!(false));
        let files = generate_python_code_from_serialized(&corndogs_spec(), &cfg).unwrap();
        assert!(
            !files.iter().any(|f| f.path == "genquickstart.md"),
            "emit_readme: false must suppress the README"
        );
        assert!(
            files.iter().any(|f| f.path == "pyproject.toml"),
            "emit_readme: false must leave pyproject.toml untouched"
        );
        assert!(
            files.iter().any(|f| f.path == "csilgen_client/__init__.py"),
            "emit_readme: false must leave the relocated modules untouched"
        );
    }

    /// Generate a real `python-client` package into a temp dir, then prove the artifact
    /// is publishable-shaped: its `pyproject.toml` parses as TOML and the package imports
    /// cleanly with the output dir on `sys.path`. Skips when python3 is unavailable.
    #[test]
    fn package_mode_pyproject_parses_and_imports() {
        let have = std::process::Command::new("python3")
            .arg("--version")
            .output()
            .is_ok();
        if !have {
            eprintln!("skipping: no python3 on PATH");
            return;
        }

        let mut cfg = create_test_config(false);
        cfg.target = "python-client".to_string();
        cfg.options
            .insert("emit_packages".to_string(), serde_json::json!(["python"]));
        cfg.options.insert(
            "package_name".to_string(),
            serde_json::json!("corndogs-sdk"),
        );
        cfg.options
            .insert("package_version".to_string(), serde_json::json!("1.2.3"));
        let files = generate_python_code_from_serialized(&corndogs_spec(), &cfg).unwrap();

        let dir = std::env::temp_dir().join(format!("csilgen-python-pkg-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        for f in &files {
            let dest = dir.join(&f.path);
            std::fs::create_dir_all(dest.parent().unwrap()).unwrap();
            std::fs::write(dest, &f.content).unwrap();
        }

        // (a) The pyproject must parse as TOML and (b) the package must import with the
        // output dir on the path. `tomllib` is stdlib from 3.11; fall back to a plain
        // existence check on older interpreters so the test never spuriously fails.
        let checker = r#"import os, sys
root = os.path.dirname(os.path.abspath(__file__))
try:
    import tomllib
    with open(os.path.join(root, "pyproject.toml"), "rb") as fh:
        data = tomllib.load(fh)
    assert data["project"]["name"] == "corndogs-sdk", data
    assert data["project"]["version"] == "1.2.3", data
    assert data["tool"]["setuptools"]["packages"] == ["corndogs_sdk"], data
except ModuleNotFoundError:
    assert os.path.exists(os.path.join(root, "pyproject.toml"))
sys.path.insert(0, root)
import corndogs_sdk
import corndogs_sdk.types
import corndogs_sdk.client
print("ok")
"#;
        std::fs::write(dir.join("check.py"), checker).unwrap();

        let run = std::process::Command::new("python3")
            .arg("check.py")
            .current_dir(&dir)
            .output()
            .unwrap();
        assert!(
            run.status.success(),
            "package validation failed:\n{}{}",
            String::from_utf8_lossy(&run.stdout),
            String::from_utf8_lossy(&run.stderr)
        );
        assert_eq!(String::from_utf8_lossy(&run.stdout).trim(), "ok");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A minimal ping/pong spec whose op echoes its request type as its response, so a
    /// hermetic echo carrier round-trips a typed value end to end.
    fn pingpong_spec() -> CsilSpecSerialized {
        let text = || CsilTypeExpression::Builtin("text".to_string());
        let int = || CsilTypeExpression::Builtin("int".to_string());
        let ping = group_rule_entries("Ping", vec![bare("message", text()), bare("count", int())]);
        let svc = CsilRule {
            name: "PingService".to_string(),
            rule_type: CsilRuleType::ServiceDef(CsilServiceDefinition {
                operations: vec![CsilServiceOperation {
                    name: "ping".to_string(),
                    input_type: CsilTypeExpression::Reference("Ping".to_string()),
                    output_type: CsilTypeExpression::Reference("Ping".to_string()),
                    direction: CsilServiceDirection::Unidirectional,
                    position: create_test_position(),
                    doc_comments: Vec::new(),
                    wire_id: None,
                }],
                wire_id: None,
            }),
            position: create_test_position(),
            doc_comments: Vec::new(),
        };
        CsilSpecSerialized {
            rules: vec![ping, svc],
            source_content: None,
            service_count: 1,
            fields_with_metadata_count: 0,
            declared_names: Default::default(),
        }
    }

    /// The 3-transport verification spec: an `Echo` service with a `->` op (`ping`) and a
    /// record-typed `<->` op (`pulse`), both over `Ping`/`Pong` records, so the codec,
    /// client, and channel router/encoder all render against real ops.
    fn transports_spec() -> CsilSpecSerialized {
        let text = || CsilTypeExpression::Builtin("text".to_string());
        let ping = group_rule_entries("Ping", vec![bare("msg", text())]);
        let pong = group_rule_entries("Pong", vec![bare("msg", text())]);
        let op = |name: &str, dir: CsilServiceDirection| CsilServiceOperation {
            name: name.to_string(),
            input_type: CsilTypeExpression::Reference("Ping".to_string()),
            output_type: CsilTypeExpression::Reference("Pong".to_string()),
            direction: dir,
            position: create_test_position(),
            doc_comments: Vec::new(),
            wire_id: None,
        };
        let svc = CsilRule {
            name: "Echo".to_string(),
            rule_type: CsilRuleType::ServiceDef(CsilServiceDefinition {
                operations: vec![
                    op("ping", CsilServiceDirection::Unidirectional),
                    op("pulse", CsilServiceDirection::Bidirectional),
                ],
                wire_id: None,
            }),
            position: create_test_position(),
            doc_comments: Vec::new(),
        };
        CsilSpecSerialized {
            rules: vec![ping, pong, svc],
            source_content: None,
            service_count: 1,
            fields_with_metadata_count: 0,
            declared_names: Default::default(),
        }
    }

    /// Generate a package for `spec` at `target` with the genquickstart README, returning
    /// its `genquickstart.md` content. RPC + datagram examples come from the `python`
    /// (client) surface; the Events router lives on the `python-server` surface.
    fn transports_readme(spec: &CsilSpecSerialized, target: &str) -> String {
        let mut cfg = create_test_config(false);
        cfg.target = target.to_string();
        cfg.options
            .insert("emit_packages".to_string(), serde_json::json!(["python"]));
        cfg.options
            .insert("package_name".to_string(), serde_json::json!("echo-sdk"));
        let files = generate_python_code_from_serialized(spec, &cfg).unwrap();
        files
            .into_iter()
            .find(|f| f.path == "genquickstart.md")
            .expect("genquickstart.md emitted")
            .content
    }

    /// The slice of `md` from `heading` up to the next `## ` heading (or end).
    fn section<'a>(md: &'a str, heading: &str) -> &'a str {
        let start = md.find(heading).expect("section heading present");
        let rest = &md[start..];
        match rest[heading.len()..].find("\n## ") {
            Some(off) => &rest[..heading.len() + off],
            None => rest,
        }
    }

    /// The `python` code block under `heading` (the section's first fenced block).
    fn section_block(md: &str, heading: &str) -> String {
        let sec = section(md, heading);
        let start =
            sec.find("```python\n").expect("section has a python block") + "```python\n".len();
        let rest = &sec[start..];
        let end = rest.find("\n```").expect("python block is closed");
        rest[..end].to_string()
    }

    /// Absolute path to the in-repo `csilgen_transport` library so the hermetic tests
    /// can import it without installing anything.
    fn transport_lib_path() -> std::path::PathBuf {
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../transports/python")
    }

    fn have_python3() -> bool {
        std::process::Command::new("python3")
            .arg("--version")
            .output()
            .is_ok()
    }

    #[test]
    fn genquickstart_has_all_three_sections_by_default() {
        let readme = transports_readme(&transports_spec(), "python-client");
        for heading in [
            "## CSIL-RPC (HTTP)",
            "## CSIL-Events (TLS)",
            "## CSIL-Datagrams (UDP)",
        ] {
            assert!(
                readme.contains(heading),
                "default genquickstart must contain {heading}:\n{readme}"
            );
        }
        // Install line pulls in the transport library alongside the package.
        assert!(readme.contains("pip install echo-sdk csilgen-transport"));
    }

    #[test]
    fn genquickstart_transports_subset_emits_only_listed_sections() {
        let mut cfg = create_test_config(false);
        cfg.target = "python-client".to_string();
        cfg.options
            .insert("emit_packages".to_string(), serde_json::json!(["python"]));
        cfg.options.insert(
            "genquickstart_transports".to_string(),
            serde_json::json!(["rpc"]),
        );
        let files = generate_python_code_from_serialized(&transports_spec(), &cfg).unwrap();
        let readme = &files
            .iter()
            .find(|f| f.path == "genquickstart.md")
            .unwrap()
            .content;
        assert!(readme.contains("## CSIL-RPC (HTTP)"));
        assert!(
            !readme.contains("## CSIL-Events (TLS)"),
            "events suppressed"
        );
        assert!(
            !readme.contains("## CSIL-Datagrams (UDP)"),
            "datagrams suppressed"
        );
    }

    #[test]
    fn genquickstart_transports_unknown_or_empty_falls_back_to_all() {
        for opt in [serde_json::json!([]), serde_json::json!(["bogus"])] {
            let mut cfg = create_test_config(false);
            cfg.target = "python-client".to_string();
            cfg.options
                .insert("emit_packages".to_string(), serde_json::json!(["python"]));
            cfg.options
                .insert("genquickstart_transports".to_string(), opt.clone());
            let files = generate_python_code_from_serialized(&transports_spec(), &cfg).unwrap();
            let readme = &files
                .iter()
                .find(|f| f.path == "genquickstart.md")
                .unwrap()
                .content;
            assert!(
                readme.contains("## CSIL-RPC (HTTP)")
                    && readme.contains("## CSIL-Events (TLS)")
                    && readme.contains("## CSIL-Datagrams (UDP)"),
                "{opt} must fall back to all three sections"
            );
        }
    }

    /// Each section names its library imports and the lib-owned seam (not a hand-rolled
    /// envelope), plus the generated surface it drives.
    #[test]
    fn each_section_names_its_library_imports_and_seam() {
        let readme = transports_readme(&transports_spec(), "python-client");
        let rpc = section(&readme, "## CSIL-RPC (HTTP)");
        let events = section(&readme, "## CSIL-Events (TLS)");
        let datagrams = section(&readme, "## CSIL-Datagrams (UDP)");

        // RPC: the library envelope types + the canonical HTTP mount, no hand-rolled map.
        assert!(rpc.contains("from csilgen_transport.rpc import RpcRequest, RpcResponse"));
        assert!(rpc.contains("/csil/v1/rpc"));
        assert!(rpc.contains("RpcRequest(service, op, payload=req).encode()"));
        assert!(rpc.contains("RpcResponse.decode(raw).into_transport_error()"));
        assert!(rpc.contains("EchoClient(HttpRpcCarrier(\"http://localhost:5080\"))"));
        assert!(rpc.contains("client.ping(Ping(msg=\"example\"))"));

        // Events: the lib's handshake/framing/heartbeat surface + the generated router.
        assert!(events.contains("from csilgen_transport.carrier import StreamCarrier"));
        assert!(events.contains("Event, Hello, HelloAck, Heartbeat, Profile, control"));
        assert!(events.contains("$hello") || events.contains("Hello("));
        assert!(events.contains("route_echo_channel, encode_echo_pulse, EchoHandlers"));
        assert!(events.contains("encode_echo_pulse(codec, Pong(msg=\"example\"))"));
        assert!(events.contains("route_echo_channel(handlers, codec, ev.event, ev.payload, {})"));
        assert!(events.contains("control.PING_NAME"));

        // Datagrams: the lib's Datagram + UDP carrier seam, and the no-sync-response warning.
        assert!(datagrams.contains("from csilgen_transport.datagrams import Datagram"));
        assert!(datagrams.contains("from csilgen_transport.carrier import UdpDatagramCarrier"));
        assert!(datagrams.contains("Datagram(OP_ORD, 0, req.to_cbor()).encode()"));
        assert!(datagrams.contains("Pong.from_cbor(dg.payload)"));
        assert!(datagrams.contains("NO synchronous response"));
    }

    /// A spec with only a `->` op keeps the Events handshake + heartbeat but replaces the
    /// dispatch wiring with a note (no generated channel router import).
    #[test]
    fn events_section_without_channel_ops_emits_a_note() {
        let readme = transports_readme(&pingpong_spec(), "python-client");
        let events = section(&readme, "## CSIL-Events (TLS)");
        assert!(events.contains("Hello("));
        assert!(
            events.contains("no <->/<- operations"),
            "must note the absence of channel ops:\n{events}"
        );
        assert!(
            !events.contains("route_ping_channel"),
            "no channel router import when there are no channel ops"
        );
    }

    /// CSIL-RPC: run the emitted HTTP-carrier example under python3 with
    /// `urllib.request.urlopen` stubbed by an in-process CSIL-RPC echo built on the
    /// library's `RpcRequest`/`RpcResponse`. A green run proves the carrier builds the
    /// envelope via the lib, drives `urlopen`, and the typed client decodes the reply
    /// round-trip. Hermetic (no sockets). Skips when python3 is unavailable.
    #[test]
    fn genquickstart_rpc_section_round_trips_through_python() {
        run_rpc_quickstart(&transports_spec(), "rpc");
    }

    /// `transports_spec` with `ping` declaring a second, error reply arm.
    fn reply_arms_spec() -> CsilSpecSerialized {
        let mut spec = transports_spec();
        spec.rules.push(group_rule_entries(
            "Refused",
            vec![bare(
                "reason",
                CsilTypeExpression::Builtin("text".to_string()),
            )],
        ));
        for rule in &mut spec.rules {
            if let CsilRuleType::ServiceDef(def) = &mut rule.rule_type {
                def.operations[0].output_type = CsilTypeExpression::Choice(vec![
                    CsilTypeExpression::Reference("Pong".to_string()),
                    CsilTypeExpression::Reference("Refused".to_string()),
                ]);
            }
        }
        spec
    }

    /// With reply arms the quickstart carrier implements `call_reply` over the library
    /// `RpcResponse` and never tells the reader to call `resolve_rpc_reply`.
    #[test]
    fn genquickstart_rpc_section_with_reply_arms_round_trips_through_python() {
        let readme = transports_readme(&reply_arms_spec(), "python-client");
        let rpc = section(&readme, "## CSIL-RPC (HTTP)");
        assert!(rpc.contains("def call_reply(self, service: str, op: str, req: bytes):"));
        assert!(!rpc.contains("resolve_rpc_reply"));
        assert!(!transports_readme(&transports_spec(), "python-client").contains("call_reply"));
        run_rpc_quickstart(&reply_arms_spec(), "rpc-arms");
    }

    fn run_rpc_quickstart(spec: &CsilSpecSerialized, label: &str) {
        if !have_python3() {
            eprintln!("skipping: no python3 on PATH");
            return;
        }
        let mut cfg = create_test_config(false);
        cfg.target = "python-client".to_string();
        cfg.options
            .insert("emit_packages".to_string(), serde_json::json!(["python"]));
        cfg.options
            .insert("package_name".to_string(), serde_json::json!("echo-sdk"));
        let files = generate_python_code_from_serialized(spec, &cfg).unwrap();
        let readme = files
            .iter()
            .find(|f| f.path == "genquickstart.md")
            .unwrap()
            .content
            .clone();
        let block = section_block(&readme, "## CSIL-RPC (HTTP)");

        let dir = std::env::temp_dir().join(format!("csilgen-py-{label}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        for f in &files {
            let dest = dir.join(&f.path);
            std::fs::create_dir_all(dest.parent().unwrap()).unwrap();
            std::fs::write(dest, &f.content).unwrap();
        }
        std::fs::write(dir.join("quickstart.py"), &block).unwrap();
        std::fs::write(dir.join("driver.py"), RPC_ROUND_TRIP_DRIVER_PYTHON).unwrap();

        let run = std::process::Command::new("python3")
            .arg("driver.py")
            .current_dir(&dir)
            .env(
                "PYTHONPATH",
                format!("{}:{}", dir.display(), transport_lib_path().display()),
            )
            .output()
            .unwrap();
        assert!(
            run.status.success(),
            "python RPC round-trip failed:\n{}{}",
            String::from_utf8_lossy(&run.stdout),
            String::from_utf8_lossy(&run.stderr)
        );
        assert_eq!(String::from_utf8_lossy(&run.stdout).trim(), "ok");
        let _ = std::fs::remove_dir_all(&dir);
    }

    const RPC_ROUND_TRIP_DRIVER_PYTHON: &str = r#"from csilgen_transport.rpc import RpcRequest, RpcResponse

from echo_sdk import Ping, EchoClient

import quickstart  # defines the README's HttpRpcCarrier


class _FakeResp:
    def __init__(self, data):
        self._data = data

    def read(self):
        return self._data

    def __enter__(self):
        return self

    def __exit__(self, *exc):
        return False


def _echo_urlopen(req, timeout=None):
    # Hermetic, socket-free stand-in for the server: decode the CSIL-RPC request via the
    # library and echo its payload back as a status-0 `Pong` reply (Ping/Pong share shape).
    rpc_req = RpcRequest.decode(req.data)
    assert rpc_req.service == "Echo", rpc_req
    assert rpc_req.op == "ping", rpc_req
    return _FakeResp(RpcResponse.ok("Pong", rpc_req.payload).encode())


import urllib.request

urllib.request.urlopen = _echo_urlopen

client = EchoClient(quickstart.HttpRpcCarrier("http://unused.invalid"))
resp = client.ping(Ping(msg="hello"))
assert resp.msg == "hello", resp
print("ok")
"#;

    /// CSIL-Datagrams: run the emitted UDP example under python3 with the real carrier
    /// swapped for the library's in-process `LoopbackDatagramCarrier`, seeded with one
    /// response datagram. Proves the example `Datagram`-encodes the request via the
    /// generated codec, sends it, and decodes an inbound response datagram back into the
    /// typed response. Hermetic (no sockets). Skips when python3 is unavailable.
    #[test]
    fn genquickstart_datagrams_section_round_trips_through_python() {
        if !have_python3() {
            eprintln!("skipping: no python3 on PATH");
            return;
        }
        let mut cfg = create_test_config(false);
        cfg.target = "python-client".to_string();
        cfg.options
            .insert("emit_packages".to_string(), serde_json::json!(["python"]));
        cfg.options
            .insert("package_name".to_string(), serde_json::json!("echo-sdk"));
        let files = generate_python_code_from_serialized(&transports_spec(), &cfg).unwrap();
        let readme = files
            .iter()
            .find(|f| f.path == "genquickstart.md")
            .unwrap()
            .content
            .clone();
        // Swap the real UDP carrier for the seeded loopback (sockets are killed in the
        // sandbox; the lib loopback exercises the same send/recv codec path in-process).
        let block = section_block(&readme, "## CSIL-Datagrams (UDP)").replace(
            "carrier = open_udp_carrier(\"localhost\", 9000)",
            "carrier = _seed_loopback()",
        );
        let driver = format!("{DATAGRAM_LOOPBACK_PREAMBLE_PYTHON}\n{block}");

        let dir = std::env::temp_dir().join(format!("csilgen-py-dgram-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        for f in &files {
            let dest = dir.join(&f.path);
            std::fs::create_dir_all(dest.parent().unwrap()).unwrap();
            std::fs::write(dest, &f.content).unwrap();
        }
        std::fs::write(dir.join("driver.py"), driver).unwrap();

        let run = std::process::Command::new("python3")
            .arg("driver.py")
            .current_dir(&dir)
            .env(
                "PYTHONPATH",
                format!("{}:{}", dir.display(), transport_lib_path().display()),
            )
            .output()
            .unwrap();
        assert!(
            run.status.success(),
            "python datagrams round-trip failed:\n{}{}",
            String::from_utf8_lossy(&run.stdout),
            String::from_utf8_lossy(&run.stderr)
        );
        assert!(
            String::from_utf8_lossy(&run.stdout).contains("late response"),
            "datagram recv path did not decode the seeded response: {}",
            String::from_utf8_lossy(&run.stdout)
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Seeds a library `LoopbackDatagramCarrier` with one response datagram so the
    /// datagrams example (carrier line swapped) sends to and receives from it in-process.
    /// `_seed_loopback` is called at runtime, after the example's own module-level imports
    /// have bound `Datagram`, `Pong`, and `OP_ORD`.
    const DATAGRAM_LOOPBACK_PREAMBLE_PYTHON: &str = r#"from csilgen_transport.carrier import LoopbackDatagramCarrier


def _seed_loopback():
    lb = LoopbackDatagramCarrier()
    lb.push_inbound(Datagram(OP_ORD, 0, Pong(msg="example").to_cbor()).encode())
    return lb
"#;

    /// CSIL-Events: the full TLS session is an interactive, socket-driven loop, so it is
    /// verified compile-only (import-resolves) against the generated server package + the
    /// library — proving the handshake, heartbeat, Codec, and `route_echo_channel`
    /// dispatch wiring all bind. The `if __name__` guard keeps the session from running on
    /// import. The RPC + datagrams examples above are additionally *run*. Skips when
    /// python3 is unavailable.
    #[test]
    fn genquickstart_events_section_imports_and_binds() {
        if !have_python3() {
            eprintln!("skipping: no python3 on PATH");
            return;
        }
        // The channel router/handler/encoder live on the server surface, so stage that
        // package for the Events compile-check.
        let mut cfg = create_test_config(false);
        cfg.target = "python-server".to_string();
        cfg.options
            .insert("emit_packages".to_string(), serde_json::json!(["python"]));
        cfg.options
            .insert("package_name".to_string(), serde_json::json!("echo-sdk"));
        let files = generate_python_code_from_serialized(&transports_spec(), &cfg).unwrap();
        let readme = files
            .iter()
            .find(|f| f.path == "genquickstart.md")
            .unwrap()
            .content
            .clone();
        let block = section_block(&readme, "## CSIL-Events (TLS)");

        let dir = std::env::temp_dir().join(format!("csilgen-py-events-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        for f in &files {
            let dest = dir.join(&f.path);
            std::fs::create_dir_all(dest.parent().unwrap()).unwrap();
            std::fs::write(dest, &f.content).unwrap();
        }
        std::fs::write(dir.join("events_session.py"), &block).unwrap();
        // Importing the module resolves every symbol (lib + generated router/encoder) and
        // executes the class/function definitions without opening a socket.
        std::fs::write(
            dir.join("check.py"),
            "import events_session\nprint(\"ok\")\n",
        )
        .unwrap();

        let run = std::process::Command::new("python3")
            .arg("check.py")
            .current_dir(&dir)
            .env(
                "PYTHONPATH",
                format!("{}:{}", dir.display(), transport_lib_path().display()),
            )
            .output()
            .unwrap();
        assert!(
            run.status.success(),
            "events example failed to import/bind:\n{}{}",
            String::from_utf8_lossy(&run.stdout),
            String::from_utf8_lossy(&run.stderr)
        );
        assert_eq!(String::from_utf8_lossy(&run.stdout).trim(), "ok");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The definitive self-containment check: generate the SINGLE package a user publishes
    /// (the default `python` target), then drive ALL THREE genquickstart sections against
    /// that one staged package + the transport lib. The RPC client (RPC section), the
    /// generated channel router (Events section), and the per-type codec (every section)
    /// must all resolve from the one package — proving package mode emits every surface the
    /// quickstart references. RPC + Datagrams are run end-to-end (hermetic, socket-free);
    /// Events is import-resolved (its session is an interactive socket loop). Skips when
    /// python3 is unavailable.
    #[test]
    fn genquickstart_all_sections_resolve_against_single_package() {
        if !have_python3() {
            eprintln!("skipping: no python3 on PATH");
            return;
        }
        // The default `python` target is what a user publishes; package mode must make it
        // carry both the client (RPC/Datagrams) and the router (Events) surfaces.
        let mut cfg = create_test_config(false);
        cfg.target = "python".to_string();
        cfg.options
            .insert("emit_packages".to_string(), serde_json::json!(["python"]));
        cfg.options
            .insert("package_name".to_string(), serde_json::json!("echo-sdk"));
        let files = generate_python_code_from_serialized(&transports_spec(), &cfg).unwrap();

        // The single package must carry BOTH surfaces: the client module (RPC/Datagrams) and
        // the services module (the channel router the Events section dispatches into).
        let staged: std::collections::HashSet<&str> =
            files.iter().map(|f| f.path.as_str()).collect();
        assert!(
            staged.contains("echo_sdk/client.py"),
            "single package must ship the typed client: {staged:?}"
        );
        assert!(
            staged.contains("echo_sdk/services.py"),
            "single package must ship the channel router: {staged:?}"
        );

        let readme = files
            .iter()
            .find(|f| f.path == "genquickstart.md")
            .unwrap()
            .content
            .clone();
        let rpc_block = section_block(&readme, "## CSIL-RPC (HTTP)");
        let events_block = section_block(&readme, "## CSIL-Events (TLS)");
        let dgram_block = section_block(&readme, "## CSIL-Datagrams (UDP)").replace(
            "carrier = open_udp_carrier(\"localhost\", 9000)",
            "carrier = _seed_loopback()",
        );

        let dir = std::env::temp_dir().join(format!("csilgen-py-single-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        for f in &files {
            let dest = dir.join(&f.path);
            std::fs::create_dir_all(dest.parent().unwrap()).unwrap();
            std::fs::write(dest, &f.content).unwrap();
        }
        // RPC: the README block (defines HttpRpcCarrier) + the hermetic driver that stubs
        // urlopen and drives the typed client.
        std::fs::write(dir.join("quickstart.py"), &rpc_block).unwrap();
        std::fs::write(dir.join("rpc_driver.py"), RPC_ROUND_TRIP_DRIVER_PYTHON).unwrap();
        // Datagrams: the README block (carrier line swapped) + the loopback preamble.
        std::fs::write(
            dir.join("dgram_driver.py"),
            format!("{DATAGRAM_LOOPBACK_PREAMBLE_PYTHON}\n{dgram_block}"),
        )
        .unwrap();
        // Events: import-resolve the session module (the router/handler/codec all bind).
        std::fs::write(dir.join("events_session.py"), &events_block).unwrap();
        std::fs::write(
            dir.join("events_check.py"),
            "import events_session\nprint(\"ok\")\n",
        )
        .unwrap();

        let pythonpath = format!("{}:{}", dir.display(), transport_lib_path().display());
        let run = |script: &str| -> std::process::Output {
            std::process::Command::new("python3")
                .arg(script)
                .current_dir(&dir)
                .env("PYTHONPATH", &pythonpath)
                .output()
                .unwrap()
        };

        let rpc = run("rpc_driver.py");
        assert!(
            rpc.status.success() && String::from_utf8_lossy(&rpc.stdout).trim() == "ok",
            "RPC section did not resolve against the single package:\n{}{}",
            String::from_utf8_lossy(&rpc.stdout),
            String::from_utf8_lossy(&rpc.stderr)
        );

        let dgram = run("dgram_driver.py");
        assert!(
            dgram.status.success()
                && String::from_utf8_lossy(&dgram.stdout).contains("late response"),
            "Datagrams section did not resolve against the single package:\n{}{}",
            String::from_utf8_lossy(&dgram.stdout),
            String::from_utf8_lossy(&dgram.stderr)
        );

        let events = run("events_check.py");
        assert!(
            events.status.success() && String::from_utf8_lossy(&events.stdout).trim() == "ok",
            "Events router section did not resolve against the single package:\n{}{}",
            String::from_utf8_lossy(&events.stdout),
            String::from_utf8_lossy(&events.stderr)
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Write a generated flat package to `<tmp>/api`, add `driver.py` beside it, and
    /// run it with python3; the driver must print `ok`. Skips without python3.
    fn run_api_driver(files: &[GeneratedFile], driver: &str, label: &str) {
        if !have_python3() {
            eprintln!("skipping: no python3 on PATH");
            return;
        }
        let dir = std::env::temp_dir().join(format!("csilgen-py-{label}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let pkg = dir.join("api");
        std::fs::create_dir_all(&pkg).unwrap();
        for f in files {
            std::fs::write(pkg.join(&f.path), &f.content).unwrap();
        }
        std::fs::write(dir.join("driver.py"), driver).unwrap();
        let run = std::process::Command::new("python3")
            .arg("driver.py")
            .current_dir(&dir)
            .output()
            .unwrap();
        assert!(
            run.status.success() && String::from_utf8_lossy(&run.stdout).trim() == "ok",
            "python driver failed:\n{}{}",
            String::from_utf8_lossy(&run.stdout),
            String::from_utf8_lossy(&run.stderr)
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn list_of(ty: CsilTypeExpression) -> CsilTypeExpression {
        CsilTypeExpression::Array {
            element_type: Box::new(ty),
            occurrence: None,
        }
    }

    fn builtin(name: &str) -> CsilTypeExpression {
        CsilTypeExpression::Builtin(name.to_string())
    }

    fn reference(name: &str) -> CsilTypeExpression {
        CsilTypeExpression::Reference(name.to_string())
    }

    /// A Longhouse `TaskListRequest`-shaped record with every type that JSON has no
    /// native form for, nested in records, lists, and maps.
    fn json_spec() -> CsilSpecSerialized {
        CsilSpecSerialized {
            rules: vec![
                CsilRule {
                    name: "Status".to_string(),
                    rule_type: CsilRuleType::TypeDef(CsilTypeExpression::Choice(vec![
                        CsilTypeExpression::Literal(CsilLiteralValue::Text("open".to_string())),
                        CsilTypeExpression::Literal(CsilLiteralValue::Text("done".to_string())),
                    ])),
                    position: create_test_position(),
                    doc_comments: Vec::new(),
                },
                CsilRule {
                    name: "Due".to_string(),
                    rule_type: CsilRuleType::TypeDef(builtin("timestamp")),
                    position: create_test_position(),
                    doc_comments: Vec::new(),
                },
                group_rule_entries(
                    "Owner",
                    vec![
                        bare("name", builtin("text")),
                        bare("avatar", builtin("bytes")),
                    ],
                ),
                group_rule_entries(
                    "TaskListRequest",
                    vec![
                        opt_entry("due_from", builtin("timestamp")),
                        bare("due_before", list_of(builtin("timestamp"))),
                        bare("owner", reference("Owner")),
                        opt_entry("owners", list_of(reference("Owner"))),
                        opt_entry(
                            "late",
                            CsilTypeExpression::Map {
                                key: Box::new(builtin("int")),
                                value: Box::new(reference("Due")),
                                occurrence: None,
                            },
                        ),
                        bare("blob", builtin("bytes")),
                        bare("amount", builtin("decimal")),
                        bare("day", builtin("date")),
                        opt_entry("statuses", list_of(reference("Status"))),
                    ],
                ),
            ],
            source_content: None,
            service_count: 0,
            fields_with_metadata_count: 0,
            declared_names: Default::default(),
        }
    }

    /// `to_json` writes the JSON Schema forms and `from_json` reads them back to the
    /// same in-memory values, so the CBOR bytes survive a JSON round trip.
    #[test]
    fn json_round_trip_keeps_cbor_bytes() {
        let files =
            generate_python_code_from_serialized(&json_spec(), &create_test_config(false)).unwrap();
        let types = &files.iter().find(|f| f.path == "types.py").unwrap().content;
        assert!(types.contains(
            "result['due_before'] = [_csil_json_timestamp_out(item0) for item0 in self.due_before]"
        ));
        assert!(types.contains("{int(k0): _csil_json_timestamp_in(v0) for k0, v0 in"));
        assert!(types.contains("Owner.from_dict(data['owner'])"));
        assert!(!types.contains("def _csil_json_any_out"));
        run_api_driver(&files, JSON_ROUND_TRIP_DRIVER_PYTHON, "json");

        let plain = one_field_spec("n", builtin("int"), Vec::new());
        let files =
            generate_python_code_from_serialized(&plain, &create_test_config(false)).unwrap();
        let types = &files.iter().find(|f| f.path == "types.py").unwrap().content;
        assert!(!types.contains("_csil_json_"));
    }

    const JSON_ROUND_TRIP_DRIVER_PYTHON: &str = r#"import json
from datetime import date, datetime, timedelta, timezone
from decimal import Decimal

import api.codec  # noqa: F401  (binds to_cbor/from_cbor)
from api.types import Owner, Status, TaskListRequest

at = datetime(2026, 11, 22, 8, 30, 0, 250000, tzinfo=timezone(timedelta(hours=-5)))
owner = Owner(name="ann", avatar=b"\x00\xff")
full = TaskListRequest(
    due_from=at,
    due_before=[at, at + timedelta(days=1)],
    owner=owner,
    owners=[owner],
    late={3: at},
    blob=b"hi",
    amount=Decimal("12.50"),
    day=date(2000, 2, 29),
    statuses=[Status("done")],
)
bare = TaskListRequest(due_before=[], owner=owner, blob=b"", amount=Decimal("1E+2"), day=date(1, 1, 1))
for req in (full, bare):
    text = req.to_json()
    back = TaskListRequest.from_json(text)
    assert back.to_cbor() == req.to_cbor(), text
doc = json.loads(full.to_json())
assert doc["due_from"] == "2026-11-22T13:30:00.250Z", doc
assert doc["owner"] == {"name": "ann", "avatar": "AP8="}, doc
assert doc["late"] == {"3": "2026-11-22T13:30:00.250Z"}, doc
assert doc["amount"] == "12.50" and doc["day"] == "2000-02-29", doc
assert "due_from" not in json.loads(bare.to_json())
for field, bad in (
    ("due_from", "2026-11-22 13:30:00Z"),
    ("amount", "NaN"),
    ("amount", " 1"),
    ("day", "20000229"),
    ("blob", "not base64!"),
):
    broken = dict(doc)
    broken[field] = bad
    try:
        TaskListRequest.from_dict(broken)
    except ValueError:
        continue
    raise AssertionError(f"{field}={bad!r} must be rejected")
print("ok")
"#;

    /// The tag-0 decoder follows the strict grammar of docs/cbor-wire-contract.md and
    /// the encoder writes the canonical text.
    #[test]
    fn timestamp_codec_is_strict_and_canonical() {
        let spec = one_field_spec("at", builtin("timestamp"), Vec::new());
        let files =
            generate_python_code_from_serialized(&spec, &create_test_config(false)).unwrap();
        let codec = &files.iter().find(|f| f.path == "codec.py").unwrap().content;
        assert!(codec.contains("def _csil_ts_from_text(text: Any) -> Any:"));
        assert!(!codec.contains("datetime.fromisoformat("));
        run_api_driver(&files, TIMESTAMP_DRIVER_PYTHON, "timestamp");
    }

    const TIMESTAMP_DRIVER_PYTHON: &str = r#"from datetime import datetime, timedelta, timezone

from api.codec import CsilDecodeError, _csil_ts_from_text, _csil_ts_to_text


def canonical(text):
    return _csil_ts_to_text(_csil_ts_from_text(text))


for given, want in (
    ("2000-02-29T12:00:00Z", "2000-02-29T12:00:00Z"),
    ("2000-02-29t12:00:00.5z", "2000-02-29T12:00:00.500Z"),
    ("2000-02-29T12:00:00.000500Z", "2000-02-29T12:00:00.000500Z"),
    ("2000-02-29T12:00:00.123000000Z", "2000-02-29T12:00:00.123Z"),
    ("2000-02-29T12:00:00.000Z", "2000-02-29T12:00:00Z"),
    ("2000-02-29T13:30:00+01:30", "2000-02-29T12:00:00Z"),
    ("0001-01-01T00:00:00Z", "0001-01-01T00:00:00Z"),
    ("9999-12-31T23:59:59Z", "9999-12-31T23:59:59Z"),
):
    got = canonical(given)
    assert got == want, (given, got, want)
for bad in (
    "2000-02-29 12:00:00Z", "2000-02-29T12:00:00", "2001-02-29T12:00:00Z",
    "2000-02-29T24:00:00Z", "2000-02-29T23:59:60Z", "2000-02-29T12:00:00.Z",
    "2000-02-29T12:00:00.0000001Z", "2000-02-29T12:00:00.1234567890Z",
    "2000-02-29T12:00:00+0100", "2000-02-29T12:00:00+24:00", "2000-02-29T12:00:00Z ",
    "2000-02-29T12:00:00Z\n", "0001-01-01T00:30:00+01:00", "9999-12-31T23:30:00-01:00",
    "0000-12-31T23:30:00-01:00", "２000-02-29T12:00:00Z", 946728000,
):
    try:
        _csil_ts_from_text(bad)
    except CsilDecodeError:
        continue
    raise AssertionError(f"{bad!r} must be rejected")
for bad in (datetime(2000, 1, 1), "2000-01-01T00:00:00Z",
            datetime(1, 1, 1, tzinfo=timezone(timedelta(hours=1)))):
    try:
        _csil_ts_to_text(bad)
    except ValueError:
        continue
    raise AssertionError(f"encoding {bad!r} must fail")
print("ok")
"#;

    /// `cddl_time` shares `timestamp`'s in-memory `datetime` but rides as tag-1 epoch
    /// seconds, with the contract's rounding, and its JSON form is that number.
    #[test]
    fn cddl_time_codec_is_tag_one_epoch_seconds() {
        let spec = one_field_spec("at", builtin("cddl_time"), Vec::new());
        let files =
            generate_python_code_from_serialized(&spec, &create_test_config(false)).unwrap();
        let codec = &files.iter().find(|f| f.path == "codec.py").unwrap().content;
        let types = &files.iter().find(|f| f.path == "types.py").unwrap().content;
        assert!(types.contains("at: datetime"));
        assert!(types.contains("from datetime import datetime"));
        assert!(types.contains("def _csil_json_cddl_time_out("));
        assert!(!types.contains("_csil_json_timestamp_out("));
        assert!(codec.contains("def _csil_epoch_from_tree(node: Any) -> Any:"));
        assert!(codec.contains("import math\n"));
        assert!(codec.contains("at=_csil_epoch_from_tree(tree[\"at\"])"));
        run_api_driver(&files, CDDL_TIME_DRIVER_PYTHON, "cddl-time");

        let plain = one_field_spec("at", builtin("timestamp"), Vec::new());
        let files =
            generate_python_code_from_serialized(&plain, &create_test_config(false)).unwrap();
        let codec = &files.iter().find(|f| f.path == "codec.py").unwrap().content;
        assert!(!codec.contains("_csil_epoch_"));
    }

    #[test]
    fn cddl_time_bounds_and_defaults_are_datetimes() {
        let spec = one_field_spec(
            "seen",
            CsilTypeExpression::Constrained {
                base_type: Box::new(builtin("cddl_time")),
                constraints: vec![CsilControlOperator::Default(CsilLiteralValue::Text(
                    "1970-01-01T00:00:00Z".to_string(),
                ))],
            },
            vec![CsilFieldMetadata::Constraint(
                CsilValidationConstraint::MinValue(CsilLiteralValue::Text(
                    "1970-01-01T00:00:00Z".to_string(),
                )),
            )],
        );
        let content = types_content(&spec, &create_test_config(false));
        assert!(
            content.contains(
                "datetime.fromisoformat(\"1970-01-01T00:00:00Z\".replace(\"Z\", \"+00:00\"))"
            ),
            "cddl_time bound/default must be a datetime, got:\n{content}"
        );
    }

    const CDDL_TIME_DRIVER_PYTHON: &str = r#"import json
from datetime import datetime, timedelta, timezone

from api.codec import CborTag, CsilDecodeError, cbor_encode
from api.types import Sample

utc = timezone.utc


def hexed(value):
    return Sample(at=value).to_cbor().hex()


# The whole-second form is the shortest integer; a fraction is a binary64 float.
assert hexed(datetime(2000, 2, 29, 12, tzinfo=utc)) == "a1626174c11a38bbb4c0"
assert hexed(datetime(2000, 2, 29, 12, 0, 0, 500000, tzinfo=utc)).startswith("a1626174c1fb")
assert hexed(datetime(1969, 12, 31, 23, 59, 59, tzinfo=utc)).endswith("c120")
assert hexed(datetime(2000, 2, 29, 13, tzinfo=timezone(timedelta(hours=1)))).endswith("c11a38bbb4c0")


def decoded(content):
    return Sample.from_cbor(cbor_encode({"at": content})).at


assert decoded(CborTag(1, 951825600.0)) == datetime(2000, 2, 29, 12, tzinfo=utc)
assert decoded(CborTag(1, -0.5)) == datetime(1969, 12, 31, 23, 59, 59, 500000, tzinfo=utc)
# 0.9999996 rounds up to the next whole second.
assert decoded(CborTag(1, 0.9999996)) == datetime(1970, 1, 1, 0, 0, 1, tzinfo=utc)
assert decoded(CborTag(1, -62135596800)) == datetime(1, 1, 1, tzinfo=utc)
assert decoded(CborTag(1, 253402300799)).year == 9999
# A half-precision float content is accepted (0xf9 3c00 is 1.0).
assert Sample.from_cbor(bytes.fromhex("a1626174c1f93c00")).at == datetime(1970, 1, 1, 0, 0, 1, tzinfo=utc)
for bad in (
    "2000-02-29T12:00:00Z", CborTag(0, "2000-02-29T12:00:00Z"), 951825600,
    CborTag(2, 1), CborTag(1, True), CborTag(1, None), CborTag(1, "1"), CborTag(1, b"1"),
    CborTag(1, [1]), CborTag(1, float("nan")), CborTag(1, float("inf")),
    CborTag(1, -62135596801), CborTag(1, 253402300800), CborTag(1, 2**64 - 1),
    CborTag(1, -(2**64)), CborTag(1, 1e300), CborTag(1, -62135596800.5),
):
    try:
        decoded(bad)
    except CsilDecodeError:
        continue
    raise AssertionError(f"{bad!r} must be rejected")
for bad in (datetime(2000, 1, 1), 951825600):
    try:
        Sample(at=bad).to_cbor()
    except ValueError:
        continue
    raise AssertionError(f"encoding {bad!r} must fail")

# The JSON form is the epoch-seconds number, not RFC 3339 text.
half = Sample(at=datetime(2000, 2, 29, 12, 0, 0, 500000, tzinfo=utc))
assert json.loads(half.to_json()) == {"at": 951825600.5}, half.to_json()
assert json.loads(Sample(at=datetime(1970, 1, 1, 0, 0, 7, tzinfo=utc)).to_json()) == {"at": 7}
assert Sample.from_json(half.to_json()) == half
for bad in ("2000-02-29T12:00:00Z", True, [1]):
    try:
        Sample.from_dict({"at": bad})
    except ValueError:
        continue
    raise AssertionError(f"JSON {bad!r} must be rejected")
print("ok")
"#;

    /// A spec without multi-arm ops keeps today's seam exactly, so existing carriers
    /// still satisfy it; a multi-arm op adds `call_reply` and routes through it.
    #[test]
    fn reply_seam_is_added_only_for_multi_arm_ops() {
        let mut cfg = create_test_config(false);
        cfg.target = "python-client".to_string();
        let client = |spec: &CsilSpecSerialized, path: &str| {
            generate_python_code_from_serialized(spec, &cfg)
                .unwrap()
                .into_iter()
                .find(|f| f.path == path)
                .unwrap()
                .content
        };
        let plain = client(&transports_spec(), "client.py");
        assert!(plain.contains(
            "    def call(self, service: str, method: str, req: bytes) -> bytes: ...\n\nclass EchoClient:"
        ));
        assert!(!plain.contains("call_reply"));
        let sync = client(&reply_arms_spec(), "client.py");
        assert!(sync.contains("    def call_reply(\n        self, service: str, method: str, req: bytes\n    ) -> \"tuple[Optional[str], bytes]\":"));
        assert!(sync.contains(
            "        variant, payload = self._transport.call_reply(\"Echo\", \"ping\", req.to_cbor())\n        return Pong.from_cbor(resolve_rpc_reply(\"Echo\", \"ping\", variant, payload))"
        ));
        let twin = client(&reply_arms_spec(), "client_async.py");
        assert!(twin.contains("    async def call_reply("));
        assert!(twin.contains("variant, payload = await self._transport.call_reply("));
    }

    /// Write `files` as package `pk` beside `driver`, run it with python3, and
    /// require it to print `ok`. Skips when python3 is not on PATH.
    fn run_python_driver(files: &[GeneratedFile], label: &str, driver: &str) {
        if !have_python3() {
            eprintln!("skipping: no python3 on PATH");
            return;
        }
        let dir =
            std::env::temp_dir().join(format!("csilgen-python-{label}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let pkg = dir.join("pk");
        std::fs::create_dir_all(&pkg).unwrap();
        for f in files {
            std::fs::write(pkg.join(&f.path), &f.content).unwrap();
        }
        std::fs::write(dir.join("driver.py"), driver).unwrap();
        let run = std::process::Command::new("python3")
            .arg("driver.py")
            .current_dir(&dir)
            .output()
            .unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        assert!(
            run.status.success() && String::from_utf8_lossy(&run.stdout).trim() == "ok",
            "python driver failed:\n{}{}",
            String::from_utf8_lossy(&run.stdout),
            String::from_utf8_lossy(&run.stderr)
        );
    }

    /// A `Transport` record used as an RPC error arm would be hidden by the client's
    /// `Transport` Protocol; it is renamed, while the wire variant keeps the name
    /// from the CSIL source.
    #[test]
    fn reserved_name_error_arm_is_renamed_but_keeps_its_wire_variant() {
        let mut spec = reply_arms_spec();
        for rule in &mut spec.rules {
            if rule.name == "Refused" {
                rule.name = "Transport".to_string();
            }
            if let CsilRuleType::ServiceDef(def) = &mut rule.rule_type {
                def.operations[0].output_type = CsilTypeExpression::Choice(vec![
                    CsilTypeExpression::Reference("Pong".to_string()),
                    CsilTypeExpression::Reference("Transport".to_string()),
                ]);
            }
        }
        let mut cfg = create_test_config(false);
        cfg.target = "python-client".to_string();
        let files = generate_python_code_from_serialized(&spec, &cfg).unwrap();
        let file = |path: &str| &files.iter().find(|f| f.path == path).unwrap().content;
        assert!(file("types.py").contains("class TransportType:"));
        assert!(!file("types.py").contains("class Transport:"));
        let codec = file("codec.py");
        assert!(codec.contains("class TransportTypeRefusal(Exception):"));
        assert!(codec.contains(
            "    except TransportTypeRefusal as refusal:\n        return \"Transport\", cbor_encode(_encode_transport_type_value(refusal.value))"
        ));
        assert!(codec.contains(
            "        if variant == \"Transport\":\n            tree = cbor_decode(payload)\n            raise TransportTypeRefusal("
        ));
        assert!(file("client.py").contains("class Transport(Protocol):"));
        run_python_driver(
            &files,
            "reserved",
            r#"import pk
from pk.codec import encode_echo_ping_reply, resolve_rpc_reply, TransportTypeRefusal
from pk.types import TransportType

value = TransportType(reason="no")
def refuse():
    raise TransportTypeRefusal(value)
variant, payload = encode_echo_ping_reply(refuse)
assert variant == "Transport", variant
try:
    resolve_rpc_reply("Echo", "ping", variant, payload)
    raise AssertionError("expected a refusal")
except TransportTypeRefusal as refusal:
    assert refusal.value == value
assert pk.TransportType is TransportType
print("ok")
"#,
        );
    }

    /// Malformed CBOR and a well-formed value of the wrong shape both fail with
    /// `CsilDecodeError`, so one `except` clause catches every decode failure.
    #[test]
    fn every_decode_failure_raises_csil_decode_error() {
        assert!(!CBOR_RUNTIME_PYTHON.contains("raise ValueError(\"csilgen:"));
        let mut cfg = create_test_config(false);
        cfg.target = "python-client".to_string();
        let files = generate_python_code_from_serialized(&reply_arms_spec(), &cfg).unwrap();
        run_python_driver(
            &files,
            "decode-errors",
            r#"from pk.codec import CsilDecodeError, cbor_decode
from pk.types import Refused

cases = {
    "truncated": b"\x18",
    "truncated text": b"\x63ab",
    "bad head": b"\x1c",
    "bad simple": b"\xfc",
    "nesting": b"\x81" * 70,
    "bad utf-8": b"\x62\xff\xfe",
    "unhashable key": b"\xa1\x80\x01",
    "trailing": b"\x01\x02",
    "missing field": b"\xa0",
    "wrong shape": b"\x01",
}
for name, data in cases.items():
    try:
        Refused.from_cbor(data)
    except CsilDecodeError:
        pass
    else:
        raise AssertionError(f"{name}: no error")
try:
    cbor_decode(b"\x18")
    raise AssertionError("cbor_decode accepted truncated input")
except CsilDecodeError:
    pass
print("ok")
"#,
        );
    }

    /// `reply_arms_spec` plus a `refused` rule, which is the same class as
    /// `Refused`, used as the error arm in place of `Refused`.
    fn ident_collision_spec() -> CsilSpecSerialized {
        let mut spec = reply_arms_spec();
        spec.rules.push(group_rule_entries(
            "refused",
            vec![bare("code", CsilTypeExpression::Builtin("int".to_string()))],
        ));
        for rule in &mut spec.rules {
            if let CsilRuleType::ServiceDef(def) = &mut rule.rule_type {
                def.operations[0].output_type = CsilTypeExpression::Choice(vec![
                    CsilTypeExpression::Reference("Pong".to_string()),
                    CsilTypeExpression::Reference("refused".to_string()),
                ]);
            }
        }
        spec
    }

    /// `Refused` and `refused` are both the class `Refused`; the second would
    /// silently replace the first, so it is renamed and keeps its wire variant.
    #[test]
    fn rules_with_the_same_class_are_renamed_and_keep_their_wire_variant() {
        let mut cfg = create_test_config(false);
        cfg.target = "python-client".to_string();
        let files = generate_python_code_from_serialized(&ident_collision_spec(), &cfg).unwrap();
        let types = &files.iter().find(|f| f.path == "types.py").unwrap().content;
        assert_eq!(types.matches("class Refused:").count(), 1);
        assert!(types.contains("class RefusedType:"));
        run_python_driver(
            &files,
            "ident-collision",
            r#"from pk.codec import encode_echo_ping_reply, resolve_rpc_reply, RefusedTypeRefusal
from pk.types import Refused, RefusedType

value = RefusedType(code=7)
def refuse():
    raise RefusedTypeRefusal(value)
variant, payload = encode_echo_ping_reply(refuse)
assert variant == "refused", variant
try:
    resolve_rpc_reply("Echo", "ping", variant, payload)
    raise AssertionError("expected a refusal")
except RefusedTypeRefusal as refusal:
    assert refusal.value == value
assert Refused.from_cbor(Refused(reason="r").to_cbor()) == Refused(reason="r")
print("ok")
"#,
        );
    }

    /// A record named after a class the generator derives from another rule
    /// (`<Base>Client`, `<Choice>Choice<N>`) is renamed, so the derived class
    /// does not replace it.
    #[test]
    fn rules_named_like_derived_classes_are_renamed() {
        let mut spec = reply_arms_spec();
        let int = || CsilTypeExpression::Builtin("int".to_string());
        spec.rules
            .insert(0, group_rule_entries("EchoClient", vec![bare("a", int())]));
        spec.rules.insert(
            0,
            group_rule_entries("ShapeChoice1", vec![bare("a", int())]),
        );
        spec.rules.insert(
            0,
            CsilRule {
                name: "Shape".to_string(),
                rule_type: CsilRuleType::GroupChoice(vec![
                    CsilGroupExpression {
                        compact: false,
                        entries: vec![bare("a", int())],
                    },
                    CsilGroupExpression {
                        compact: false,
                        entries: vec![bare("b", int())],
                    },
                ]),
                position: create_test_position(),
                doc_comments: Vec::new(),
            },
        );
        let mut cfg = create_test_config(false);
        cfg.target = "python-client".to_string();
        let files = generate_python_code_from_serialized(&spec, &cfg).unwrap();
        let file = |path: &str| &files.iter().find(|f| f.path == path).unwrap().content;
        assert_eq!(file("types.py").matches("class ShapeChoice1:").count(), 1);
        assert!(file("types.py").contains("class ShapeChoice1Type:"));
        assert!(file("types.py").contains("class EchoClientType:"));
        run_python_driver(
            &files,
            "derived",
            r#"import pk
from pk.client import EchoClient
from pk.types import EchoClientType

assert pk.EchoClientType is EchoClientType
assert EchoClientType.from_cbor(EchoClientType(a=1).to_cbor()) == EchoClientType(a=1)
assert EchoClient is not EchoClientType
print("ok")
"#,
        );
    }

    /// The wasm output carries one warning per renamed rule, naming the
    /// declared rule and its generated class.
    #[test]
    fn renamed_rules_are_reported_as_warnings() {
        let mut config = create_test_config(false);
        config.target = "python-client".to_string();
        let input = WasmGeneratorInput {
            csil_spec: ident_collision_spec(),
            config,
            generator_metadata: GeneratorMetadata {
                name: "python-generator".to_string(),
                version: "0".to_string(),
                description: String::new(),
                target: "python".to_string(),
                capabilities: Vec::new(),
                author: None,
                homepage: None,
            },
        };
        let output = run_generation(&input).unwrap();
        assert_eq!(output.warnings.len(), 1, "{:?}", output.warnings);
        assert!(
            output.warnings[0]
                .message
                .contains("rule `refused` is generated as `refusedType` for python-client")
        );
    }

    // ---- linkkeys cleanup: derived names, op unions, services, hoists, maps ----

    fn text_ty() -> CsilTypeExpression {
        CsilTypeExpression::Builtin("text".to_string())
    }

    fn int_ty() -> CsilTypeExpression {
        CsilTypeExpression::Builtin("int".to_string())
    }

    fn ref_ty(name: &str) -> CsilTypeExpression {
        CsilTypeExpression::Reference(name.to_string())
    }

    fn text_map() -> CsilTypeExpression {
        CsilTypeExpression::Map {
            key: Box::new(text_ty()),
            value: Box::new(int_ty()),
            occurrence: None,
        }
    }

    fn inline_group(fields: Vec<(&str, CsilTypeExpression)>) -> CsilTypeExpression {
        CsilTypeExpression::Group(CsilGroupExpression {
            compact: false,
            entries: fields
                .into_iter()
                .map(|(key, value_type)| bare(key, value_type))
                .collect(),
        })
    }

    fn service_rule(
        name: &str,
        ops: Vec<(&str, CsilTypeExpression, CsilTypeExpression)>,
    ) -> CsilRule {
        CsilRule {
            name: name.to_string(),
            rule_type: CsilRuleType::ServiceDef(CsilServiceDefinition {
                operations: ops
                    .into_iter()
                    .map(|(op, input_type, output_type)| CsilServiceOperation {
                        name: op.to_string(),
                        input_type,
                        output_type,
                        direction: CsilServiceDirection::Unidirectional,
                        position: create_test_position(),
                        doc_comments: Vec::new(),
                        wire_id: None,
                    })
                    .collect(),
                wire_id: None,
            }),
            position: create_test_position(),
            doc_comments: Vec::new(),
        }
    }

    fn spec_of(rules: Vec<CsilRule>) -> CsilSpecSerialized {
        let service_count = rules
            .iter()
            .filter(|r| matches!(r.rule_type, CsilRuleType::ServiceDef(_)))
            .count();
        CsilSpecSerialized {
            rules,
            source_content: None,
            service_count,
            fields_with_metadata_count: 0,
            declared_names: Default::default(),
        }
    }

    fn target_config(target: &str) -> GeneratorConfig {
        let mut config = create_test_config(false);
        config.target = target.to_string();
        config
    }

    fn warnings_for(spec: &CsilSpecSerialized, config: &GeneratorConfig) -> Vec<String> {
        let input = WasmGeneratorInput {
            csil_spec: spec.clone(),
            config: config.clone(),
            generator_metadata: GeneratorMetadata {
                name: "python-generator".to_string(),
                version: "0".to_string(),
                description: String::new(),
                target: "python".to_string(),
                capabilities: Vec::new(),
                author: None,
                homepage: None,
            },
        };
        run_generation(&input)
            .unwrap()
            .warnings
            .into_iter()
            .map(|w| w.message)
            .collect()
    }

    fn file_of<'a>(files: &'a [GeneratedFile], path: &str) -> &'a str {
        &files
            .iter()
            .find(|f| f.path == path || f.path.ends_with(&format!("/{path}")))
            .unwrap_or_else(|| panic!("no {path}"))
            .content
    }

    /// The linkkeys schema: each rule is the record boundary of the op whose
    /// `<Service><Op>Request/Response` name it has, so nothing clashes.
    fn rp_spec() -> CsilSpecSerialized {
        spec_of(vec![
            record_rule(
                "RpIssueAttestationRequest",
                vec![("claim_type", text_ty()), ("claim_value", text_ty())],
            ),
            record_rule("RpIssueAttestationResponse", vec![("deposited", int_ty())]),
            service_rule(
                "Rp",
                vec![(
                    "issue-attestation",
                    ref_ty("RpIssueAttestationRequest"),
                    ref_ty("RpIssueAttestationResponse"),
                )],
            ),
        ])
    }

    #[test]
    fn op_record_boundaries_keep_their_names() {
        let spec = rp_spec();
        for target in [
            "python",
            "python-client",
            "python-server",
            "python-typesonly",
        ] {
            let config = target_config(target);
            assert!(warnings_for(&spec, &config).is_empty(), "{target}");
            let files = generate_python_code_from_serialized(&spec, &config).unwrap();
            let types = file_of(&files, "types.py");
            assert_eq!(types.matches("class RpIssueAttestationRequest:").count(), 1);
            assert_eq!(
                types.matches("class RpIssueAttestationResponse:").count(),
                1
            );
            assert!(!types.contains("RpIssueAttestationRequestType"));
        }
        let files =
            generate_python_code_from_serialized(&spec, &target_config("python-client")).unwrap();
        run_python_driver(
            &files,
            "rp-names",
            r#"from pk.client import RpClient
from pk.types import RpIssueAttestationRequest, RpIssueAttestationResponse

class Fake:
    def call(self, service, op, req):
        assert (service, op) == ("Rp", "issue-attestation")
        got = RpIssueAttestationRequest.from_cbor(req)
        assert got.claim_type == "email"
        return RpIssueAttestationResponse(deposited=1).to_cbor()

out = RpClient(Fake()).issue_attestation(RpIssueAttestationRequest(claim_type="email", claim_value="x"))
assert out == RpIssueAttestationResponse(deposited=1)
print("ok")
"#,
        );
    }

    /// The request's second schema. Python names a record codec
    /// `_encode_<rule>_value` and an op codec `encode_<service>_<op>_request`, so
    /// the record `MemberGetMemberRequest` and the `MemberID` op codec are two
    /// different names: nothing is renamed, and both work.
    #[test]
    fn non_record_boundary_codec_does_not_clash_with_record_codec() {
        let spec = spec_of(vec![
            CsilRule {
                name: "MemberID".to_string(),
                rule_type: CsilRuleType::TypeDef(text_ty()),
                position: create_test_position(),
                doc_comments: Vec::new(),
            },
            record_rule("MemberGetMemberRequest", vec![("id", text_ty())]),
            service_rule(
                "Member",
                vec![("get-member", ref_ty("MemberID"), ref_ty("MemberID"))],
            ),
        ]);
        let config = target_config("python-client");
        assert!(warnings_for(&spec, &config).is_empty());
        let files = generate_python_code_from_serialized(&spec, &config).unwrap();
        let codec = file_of(&files, "codec.py");
        assert_eq!(
            codec
                .matches("def encode_member_get_member_request(")
                .count(),
            1
        );
        assert_eq!(
            codec
                .matches("def _encode_member_get_member_request_value(")
                .count(),
            1
        );
        run_python_driver(
            &files,
            "member-names",
            r#"from pk.codec import encode_member_get_member_request, decode_member_get_member_request
from pk.types import MemberGetMemberRequest

assert decode_member_get_member_request(encode_member_get_member_request("m1")) == "m1"
v = MemberGetMemberRequest(id="m1")
assert MemberGetMemberRequest.from_cbor(v.to_cbor()) == v
print("ok")
"#,
        );
    }

    /// `<Base>Client` exists only in client modules, `<Base>AsyncClient` only in
    /// the async twin, and `<Service>Handlers` only in the server module; a rule
    /// with one of those names is renamed only for a run that emits the class.
    #[test]
    fn derived_classes_are_reserved_only_where_emitted() {
        let mut spec = rp_spec();
        for name in ["RpClient", "RpAsyncClient", "RpHandlers"] {
            spec.rules
                .insert(0, record_rule(name, vec![("a", int_ty())]));
        }
        let renamed = |config: &GeneratorConfig| {
            let types = generate_python_code_from_serialized(&spec, config).unwrap();
            let types = file_of(&types, "types.py").to_string();
            ["RpClient", "RpAsyncClient", "RpHandlers"]
                .into_iter()
                .filter(|name| types.contains(&format!("class {name}Type:")))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            renamed(&target_config("python-client")),
            ["RpClient", "RpAsyncClient"]
        );
        assert_eq!(renamed(&target_config("python-server")), ["RpHandlers"]);
        assert!(renamed(&target_config("python-typesonly")).is_empty());
        let mut sync = target_config("python-client");
        sync.options
            .insert("client_style".to_string(), serde_json::json!("sync"));
        assert_eq!(renamed(&sync), ["RpClient"]);
        let mut pkg = target_config("python-typesonly");
        pkg.options
            .insert("emit_packages".to_string(), serde_json::json!(["python"]));
        assert!(renamed(&pkg).is_empty());
        pkg.target = "python".to_string();
        assert_eq!(renamed(&pkg), ["RpClient", "RpAsyncClient", "RpHandlers"]);
    }

    /// `read-counts: Holder -> { * text => int } / Err` exposes the whole union in
    /// the client and the handler, and its payload is the tagged sum.
    #[test]
    fn mixed_op_output_is_a_named_union() {
        let spec = spec_of(vec![
            record_rule("Holder", vec![("counts", text_map())]),
            record_rule("Err", vec![("message", text_ty())]),
            service_rule(
                "Lookup",
                vec![(
                    "read-counts",
                    ref_ty("Holder"),
                    CsilTypeExpression::Choice(vec![text_map(), ref_ty("Err")]),
                )],
            ),
        ]);
        let server = generate_python_code_from_serialized(&spec, &target_config("python")).unwrap();
        assert!(
            file_of(&server, "types.py")
                .contains("LookupReadCountsOutput = Union[Dict[str, int], Err]")
        );
        assert!(file_of(&server, "services.py").contains("-> LookupReadCountsOutput:"));
        let files =
            generate_python_code_from_serialized(&spec, &target_config("python-client")).unwrap();
        assert!(!file_of(&files, "client.py").contains("handle it manually"));
        run_python_driver(
            &files,
            "op-union",
            r#"from pk.client import LookupClient
from pk.codec import cbor_encode, CsilDecodeError
from pk.types import Holder, Err

class Fake:
    reply = None
    def call(self, service, op, req):
        assert (service, op) == ("Lookup", "read-counts")
        return self.reply

fake = Fake()
client = LookupClient(fake)
fake.reply = cbor_encode([0, {"a": 1}])
assert client.read_counts(Holder(counts={})) == {"a": 1}
fake.reply = cbor_encode([1, {"message": "boom"}])
assert client.read_counts(Holder(counts={})) == Err(message="boom")
fake.reply = cbor_encode({"a": 1})
try:
    client.read_counts(Holder(counts={}))
    raise SystemExit("an untagged payload decoded")
except CsilDecodeError:
    pass
print("ok")
"#,
        );
    }

    /// `UserSvc` and `user-svc` get distinct classes, and each puts its declared
    /// name on the wire.
    #[test]
    fn clashing_service_identifiers_keep_their_wire_names() {
        let spec = spec_of(vec![
            record_rule("Ping", vec![("n", int_ty())]),
            service_rule("UserSvc", vec![("get", ref_ty("Ping"), ref_ty("Ping"))]),
            service_rule("user-svc", vec![("put", ref_ty("Ping"), ref_ty("Ping"))]),
        ]);
        let config = target_config("python-client");
        let warnings = warnings_for(&spec, &config);
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(warnings[0].contains("service `user-svc` is generated as `user-svc2`"));
        let server = generate_python_code_from_serialized(&spec, &target_config("python")).unwrap();
        let services = file_of(&server, "services.py");
        assert!(services.contains("class UserSvcHandlers(ABC):"));
        assert!(services.contains("class UserSvc2Handlers(ABC):"));
        let files = generate_python_code_from_serialized(&spec, &config).unwrap();
        run_python_driver(
            &files,
            "service-clash",
            r#"from pk.client import UserSvcClient, UserSvc2Client
from pk.types import Ping

seen = []
class Fake:
    def call(self, service, op, req):
        seen.append((service, op))
        return req

assert UserSvcClient(Fake()).get(Ping(n=1)) == Ping(n=1)
assert UserSvc2Client(Fake()).put(Ping(n=2)) == Ping(n=2)
assert seen == [("UserSvc", "get"), ("user-svc", "put")], seen
print("ok")
"#,
        );
    }

    /// A hoisted name never takes a user rule's class (the hoister picks a free
    /// name), and one that equals a derived class is renamed with a warning; the
    /// user rule keeps its name.
    #[test]
    fn hoisted_names_that_clash_are_renamed() {
        let spec = spec_of(vec![
            record_rule("Owner", vec![("x", inline_group(vec![("a", int_ty())]))]),
            record_rule("OwnerX", vec![("b", text_ty())]),
            record_rule(
                "Holder",
                vec![("rp_client", inline_group(vec![("c", int_ty())]))],
            ),
            service_rule("HolderRp", vec![]),
        ]);
        let config = target_config("python-client");
        let warnings = warnings_for(&spec, &config);
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(
            warnings
                .iter()
                .any(|w| w.contains("rule `Holder_rp_client` is generated as"))
        );
        let files = generate_python_code_from_serialized(&spec, &config).unwrap();
        let types = file_of(&files, "types.py");
        assert_eq!(types.matches("class OwnerX:").count(), 1);
        assert!(types.contains("class OwnerX2:"));
        assert!(types.contains("class HolderRpClientType:"));
        run_python_driver(
            &files,
            "hoist-clash",
            r#"from pk.types import Owner, OwnerX, OwnerX2, Holder, HolderRpClientType
from pk.client import HolderRpClient

o = Owner(x=OwnerX2(a=1))
assert Owner.from_cbor(o.to_cbor()) == o
assert OwnerX.from_cbor(OwnerX(b="t").to_cbor()) == OwnerX(b="t")
h = Holder(rp_client=HolderRpClientType(c=2))
assert Holder.from_cbor(h.to_cbor()) == h
assert HolderRpClient is not HolderRpClientType
print("ok")
"#,
        );
    }

    /// Dynamic maps encode in the bytewise order of their encoded keys and must
    /// arrive in that order; a key twice, or a key head that is not the shortest
    /// form, fails in a map and in a record.
    #[test]
    fn dynamic_maps_are_canonical_and_keys_are_unique() {
        let labels = CsilTypeExpression::Map {
            key: Box::new(int_ty()),
            value: Box::new(text_ty()),
            occurrence: None,
        };
        let spec = spec_of(vec![record_rule(
            "Holder",
            vec![
                ("counts", text_map()),
                ("labels", labels),
                (
                    "nested",
                    CsilTypeExpression::Array {
                        element_type: Box::new(text_map()),
                        occurrence: None,
                    },
                ),
            ],
        )]);
        let files = generate_python_code_from_serialized(&spec, &target_config("python")).unwrap();
        run_python_driver(
            &files,
            "map-order",
            r#"from pk.codec import CsilDecodeError
from pk.types import Holder

v = Holder(counts={"aa": 2, "b": 1}, labels={-1: "m", 10: "t", 1: "o"}, nested=[{"aa": 1, "b": 2}])
data = v.to_cbor()
want = bytes.fromhex(
    "a3"
    "66636f756e7473" "a2" "616201" "62616102"
    "666c6162656c73" "a3" "01616f" "0a6174" "20616d"
    "666e6573746564" "81" "a2" "616202" "62616101"
)
assert data == want, data.hex()
assert Holder.from_cbor(data) == v

def refused(hex_text, message):
    try:
        Holder.from_cbor(bytes.fromhex(hex_text))
    except CsilDecodeError as exc:
        assert message in str(exc), str(exc)
        return
    raise SystemExit("accepted " + hex_text)

# counts in string order ("aa" before "b"), then a duplicate map key, then a
# duplicate record key.
refused("a366636f756e7473a262616102616201666c6162656c73a0666e657374656480", "not in canonical order")
refused("a366636f756e7473a2616101616102666c6162656c73a0666e657374656480", "duplicate key 'a'")
refused("a466636f756e7473a066636f756e7473a0666c6162656c73a0666e657374656480", "duplicate key 'counts'")
refused("a366636f756e7473a0666c6162656c73a0666e657374656481a2616201616102", "not in canonical order")
# A key head longer than its value needs: text key, int key, record key.
refused("a366636f756e7473a178016101666c6162656c73a0666e657374656480", "not in shortest form")
refused("a366636f756e7473a0666c6162656c73a11801616f666e657374656480", "not in shortest form")
refused("a37806636f756e7473a0666c6162656c73a0666e657374656480", "not in shortest form")
# Record fields may come in any order.
assert Holder.from_cbor(bytes.fromhex("a3666e657374656480666c6162656c73a066636f756e7473a0")) == Holder(counts={}, labels={}, nested=[])
print("ok")
"#,
        );
    }

    /// A record union (what `//=` produces) stays the tagged sum. Each Python arm
    /// is its own class, so the encoder takes the arm of the value's class, and the
    /// first declared arm wins for two arms of one class.
    #[test]
    fn record_unions_are_tagged_by_declaration_order() {
        let spec = spec_of(vec![CsilRule {
            name: "Contact".to_string(),
            rule_type: CsilRuleType::TypeDef(CsilTypeExpression::Choice(vec![
                inline_group(vec![("id", int_ty()), ("name", text_ty())]),
                inline_group(vec![("id", int_ty())]),
                inline_group(vec![("email", text_ty())]),
            ])),
            position: create_test_position(),
            doc_comments: Vec::new(),
        }]);
        let files = generate_python_code_from_serialized(&spec, &target_config("python")).unwrap();
        let types = file_of(&files, "types.py");
        let union = types
            .find("Contact = Union[Contact0, Contact1, Contact2]")
            .unwrap();
        assert!(types.find("class Contact2:").unwrap() < union);
        run_python_driver(
            &files,
            "record-union",
            r#"from pk.codec import _encode_contact_value, _decode_contact_value, CsilDecodeError
from pk.types import Contact0, Contact1, Contact2

assert _encode_contact_value(Contact0(id=1, name="x")) == [0, {"id": 1, "name": "x"}]
assert _encode_contact_value(Contact1(id=1)) == [1, {"id": 1}]
assert _decode_contact_value([1, {"id": 1, "name": "x"}]) == Contact1(id=1)
assert _decode_contact_value([2, {"email": "e"}]) == Contact2(email="e")
for tree in ([3, {"id": 1}], [0, {"id": 1}], {"id": 1, "name": "x"}):
    try:
        _decode_contact_value(tree)
        raise SystemExit(f"accepted {tree!r}")
    except CsilDecodeError:
        pass
print("ok")
"#,
        );
    }

    /// The encoder refuses, with ValueError only, every value its own decoder
    /// would refuse: a literal field that does not hold its literal, a value
    /// outside an enum, a tuple of the wrong arity, and a wrong shape. A literal
    /// field defaults to its literal, so a default-built record encodes.
    #[test]
    fn encoders_refuse_what_decoders_refuse_with_value_error() {
        let text_lit = |v: &str| CsilTypeExpression::Literal(CsilLiteralValue::Text(v.to_string()));
        let int_lit = |v: i64| CsilTypeExpression::Literal(CsilLiteralValue::Integer(v));
        let spec = spec_of(vec![
            CsilRule {
                name: "Priority".to_string(),
                rule_type: CsilRuleType::TypeDef(CsilTypeExpression::Choice(vec![
                    int_lit(1),
                    int_lit(2),
                ])),
                position: create_test_position(),
                doc_comments: Vec::new(),
            },
            CsilRule {
                name: "Color".to_string(),
                rule_type: CsilRuleType::TypeChoice(vec![text_lit("red"), text_lit("blue")]),
                position: create_test_position(),
                doc_comments: Vec::new(),
            },
            record_rule(
                "Shape",
                vec![
                    ("type", text_lit("circle")),
                    (
                        "size",
                        CsilTypeExpression::Choice(vec![text_lit("s"), text_lit("l")]),
                    ),
                    ("prio", ref_ty("Priority")),
                    ("color", ref_ty("Color")),
                    (
                        "pair",
                        CsilTypeExpression::Tuple(CsilGroupExpression {
                            compact: false,
                            entries: vec![bare("a", int_ty()), bare("b", text_ty())],
                        }),
                    ),
                    ("counts", text_map()),
                ],
            ),
        ]);
        let files = generate_python_code_from_serialized(&spec, &target_config("python")).unwrap();
        let types = file_of(&files, "types.py");
        assert!(types.contains("from typing import Literal\n"));
        assert!(types.contains("Priority = Literal[1, 2]"));
        assert!(types.contains("    size: Literal[\"s\", \"l\"]\n"));
        assert!(types.contains("    type: Literal[\"circle\"] = \"circle\"\n"));
        run_python_driver(
            &files,
            "encode-refusals",
            r#"from pk.types import Shape, Color

good = Shape(size="s", prio=2, color=Color("blue"), pair=(1, "x"), counts={"a": 1})
assert good.type == "circle"
assert Shape.from_cbor(good.to_cbor()) == good

def refused(**change):
    fields = dict(size="s", prio=2, color="blue", pair=(1, "x"), counts={"a": 1})
    fields.update(change)
    try:
        Shape(**fields).to_cbor()
    except ValueError:
        return
    except Exception as exc:
        raise SystemExit(f"{change}: raised {exc!r}, not ValueError")
    raise SystemExit(f"{change}: encoded")

refused(type="square")
refused(size="")
refused(size=True)
refused(prio=0)
refused(prio=True)
refused(color="")
refused(pair=(1,))
refused(pair=None)
refused(counts=None)
print("ok")
"#,
        );
    }

    /// `Foo` and `FooService` are different identifiers, so neither is renamed,
    /// but both have the base `Foo`: the later one keeps its full name for its
    /// client and op codecs.
    #[test]
    fn services_with_one_base_get_distinct_clients() {
        let spec = spec_of(vec![
            record_rule("Ping", vec![("n", int_ty())]),
            service_rule("Foo", vec![("get", int_ty(), int_ty())]),
            service_rule("FooService", vec![("get", int_ty(), int_ty())]),
        ]);
        let config = target_config("python-client");
        assert!(warnings_for(&spec, &config).is_empty());
        let files = generate_python_code_from_serialized(&spec, &config).unwrap();
        let codec = file_of(&files, "codec.py");
        assert!(codec.contains("def encode_foo_get_request("));
        assert!(codec.contains("def encode_foo_service_get_request("));
        run_python_driver(
            &files,
            "service-base",
            r#"from pk.client import FooClient, FooServiceClient

seen = []
class Fake:
    def call(self, service, op, req):
        seen.append(service)
        return req

assert FooClient(Fake()).get(1) == 1
assert FooServiceClient(Fake()).get(2) == 2
assert seen == ["Foo", "FooService"], seen
print("ok")
"#,
        );
    }

    /// Text enum values that are not identifiers get legal member names from the
    /// shared `member_idents`, and each value round-trips through the codec.
    #[test]
    fn text_enum_members_are_legal_identifiers() {
        let text_lit = |v: &str| CsilTypeExpression::Literal(CsilLiteralValue::Text(v.to_string()));
        let values = [
            "calendars.read",
            "events.write",
            "a-b c",
            "2fa",
            "class",
            "pending",
            "a.b",
            "a_b",
        ];
        let spec = spec_of(vec![
            CsilRule {
                name: "Scope".to_string(),
                rule_type: CsilRuleType::TypeChoice(values.iter().map(|v| text_lit(v)).collect()),
                position: create_test_position(),
                doc_comments: Vec::new(),
            },
            record_rule("Grant", vec![("scope", ref_ty("Scope"))]),
        ]);
        let files = generate_python_code_from_serialized(&spec, &target_config("python")).unwrap();
        let types = file_of(&files, "types.py");
        for member in [
            "    CALENDARS_READ = \"calendars.read\"\n",
            "    EVENTS_WRITE = \"events.write\"\n",
            "    A_B_C = \"a-b c\"\n",
            "    CLASS = \"class\"\n",
            "    PENDING = \"pending\"\n",
            "    A_B = \"a.b\"\n",
            "    A_B_2 = \"a_b\"\n",
        ] {
            assert!(types.contains(member), "{member}\n{types}");
        }
        assert!(types.contains("= \"2fa\"\n"));
        run_python_driver(
            &files,
            "enum-members",
            r#"from pk.types import Grant, Scope

values = ["calendars.read", "events.write", "a-b c", "2fa", "class", "pending", "a.b", "a_b"]
assert [m.value for m in Scope] == values
assert Scope.V_2_FA.value == "2fa"
for value in values:
    g = Grant(scope=Scope(value))
    assert Grant.from_cbor(g.to_cbor()) == g
    assert Grant.from_cbor(g.to_cbor()).scope.value == value
print("ok")
"#,
        );
    }
}
