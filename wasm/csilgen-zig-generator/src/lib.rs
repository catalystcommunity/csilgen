//! Zig code generator for csilgen (WASM module).
//!
//! Discovered dynamically as `--target zig` from `csilgen_zig_generator.wasm`.
//! Emits idiomatic Zig 0.14: `struct` records, `union(enum)` variants, `enum`
//! closed sets, snake_case fields/functions with `@"..."`-quoted reserved words,
//! a conditional `CsilDecimal`/`CsilTimestamp` helper, a typed client struct over
//! a transport seam, and server handler structs with verbose + compact router
//! twins. The WASM-boundary exports mirror the other generators exactly; only
//! `process_generation` and its helpers are Zig-specific.

use csilgen_common::{
    ChoiceClass, CsilControlOperator, CsilFieldMetadata, CsilGroupEntry, CsilGroupExpression,
    CsilGroupKey, CsilLiteralValue, CsilOccurrence, CsilRuleType, CsilServiceDefinition,
    CsilServiceDirection, CsilSizeConstraint, CsilSpecSerialized, CsilTypeExpression,
    CsilValidationConstraint, GeneratedFile, GenerationStats, GeneratorCapability,
    GeneratorMetadata, GeneratorWarning, WarningLevel, WasmGeneratorInput, WasmGeneratorOutput,
    wasm_interface::*,
};
use std::collections::HashMap;

#[unsafe(no_mangle)]
pub extern "C" fn get_metadata() -> *const u8 {
    let metadata = GeneratorMetadata {
        name: "zig-generator".to_string(),
        version: "0.1.0".to_string(),
        description: "Zig code generator with service support".to_string(),
        target: "zig".to_string(),
        capabilities: vec![
            GeneratorCapability::BasicTypes,
            GeneratorCapability::ComplexStructures,
            GeneratorCapability::Services,
            GeneratorCapability::FieldMetadata,
            GeneratorCapability::FieldVisibility,
            GeneratorCapability::ValidationConstraints,
        ],
        author: Some("CSIL Team".to_string()),
        homepage: Some("https://github.com/catalystcommunity/csilgen".to_string()),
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
    let input = match deserialize_input(input_ptr, input_len) {
        Ok(input) => input,
        Err(_) => return std::ptr::null_mut(),
    };
    match process_generation(input) {
        Ok(output) => write_json(&output),
        Err(_) => std::ptr::null_mut(),
    }
}

fn deserialize_input(input_ptr: *const u8, input_len: usize) -> Result<WasmGeneratorInput, i32> {
    if input_ptr.is_null() || input_len == 0 || input_len > MAX_INPUT_SIZE {
        return Err(error_codes::INVALID_INPUT);
    }
    let input_slice = unsafe { std::slice::from_raw_parts(input_ptr, input_len) };
    let input_str = std::str::from_utf8(input_slice).map_err(|_| error_codes::INVALID_INPUT)?;
    serde_json::from_str::<WasmGeneratorInput>(input_str)
        .map_err(|_| error_codes::SERIALIZATION_ERROR)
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

/// In-memory Zig type selected for the CSIL `decimal` core type. The wire form is
/// CBOR tag 4 either way; this only changes whether the self-contained helper file
/// is emitted (the in-memory spelling is `CsilDecimal` for both).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DecimalMapping {
    /// Emit a self-contained `CsilDecimal` helper (no third-party dependency).
    Csil,
    /// The host supplies the decimal type; no helper is emitted.
    Library,
}

#[derive(Debug)]
struct ZigConfig {
    output_subdir: String,
    decimal_mapping: DecimalMapping,
    generate_validation: bool,
}

impl ZigConfig {
    /// Parse options. An unknown `decimal_mapping` is a hard error so a typo
    /// surfaces at generation time rather than silently degrading (the
    /// validate-early idiom the Go and C generators use).
    fn from_options(options: &HashMap<String, serde_json::Value>) -> Result<Self, i32> {
        let decimal_mapping = match options.get("decimal_mapping") {
            None => DecimalMapping::Csil,
            Some(v) => match v.as_str() {
                Some("csil") => DecimalMapping::Csil,
                Some("library") => DecimalMapping::Library,
                _ => return Err(error_codes::GENERATION_ERROR),
            },
        };
        Ok(Self {
            output_subdir: options
                .get("output_subdir")
                .and_then(|v| v.as_str())
                .unwrap_or_default()
                .to_string(),
            decimal_mapping,
            generate_validation: options
                .get("generate_validation")
                .and_then(|v| v.as_bool())
                .unwrap_or(true),
        })
    }
}

/// Which generated surface the sub-target selects. An unrecognized sub-target is
/// a hard error, never a silent fall-through.
enum Surface {
    Server,
    Client,
    TypesOnly,
}

/// Names `types.gen.zig` declares itself. Zig emits a rule name as written as a
/// bare `pub const` in that file, so a schema type with one of these names (or a
/// keyword or primitive name, see `zig_reserved_type_name`) does not compile.
const RESERVED_TYPE_NAMES: &[&str] = &[
    "CsilDecimal",
    "CsilTimestamp",
    "CsilValue",
    "CsilKeyContext",
    "std",
];

/// Whether a rule named `name` cannot be declared as a bare Zig type name.
fn zig_reserved_type_name(name: &str) -> bool {
    const PRIMITIVES: &[&str] = &[
        "isize",
        "usize",
        "f16",
        "f32",
        "f64",
        "f80",
        "f128",
        "c_char",
        "c_short",
        "c_ushort",
        "c_int",
        "c_uint",
        "c_long",
        "c_ulong",
        "c_longlong",
        "c_ulonglong",
        "c_longdouble",
    ];
    // Zig treats every `i<N>`/`u<N>` as a primitive integer type.
    let int_primitive = name.len() > 1
        && (name.starts_with('i') || name.starts_with('u'))
        && name[1..].bytes().all(|b| b.is_ascii_digit());
    int_primitive
        || PRIMITIVES.contains(&name)
        || ZIG_KEYWORDS.contains(&name)
        || ZIG_PRIMITIVE_NAMES.contains(&name)
        || RESERVED_TYPE_NAMES.contains(&name)
}

/// The spec every emitter reads. Mixed op boundaries and inline composites become
/// named rules first, so the reserved, derived and collision renames below check
/// the synthesized names too. A synthesized rule comes after the user rules, so
/// a collision renames it and not the user rule.
fn prepare_spec(spec: &CsilSpecSerialized) -> CsilSpecSerialized {
    let spec = &hoist_op_group_boundaries(&csilgen_common::hoist_op_union_boundaries(spec));
    // A type is a bare `pub const <Name>`, so a name that is no bare Zig
    // identifier (`open-group`) takes `_` for each illegal character first.
    let renames = csilgen_common::rule_renames(spec, zig_valid_bare, |name| {
        let fixed: String = name
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
            .collect();
        if fixed.is_empty() || fixed.starts_with(|c: char| c.is_ascii_digit()) {
            format!("_{fixed}")
        } else {
            fixed
        }
    });
    let legal = csilgen_common::rename_rules(spec, &renames);
    let hoisted = csilgen_common::hoist_inline_composites(
        &legal,
        csilgen_common::HoistOptions {
            hoist_all_literal_choices: true,
        },
    );
    let derived = derived_names(&hoisted);
    let reserved = csilgen_common::rename_reserved(&hoisted, |name| {
        zig_reserved_type_name(name) || derived.contains(name)
    });
    // A type name is the rule name as written, but a union arm becomes a
    // snake_case tag and a checked record a `validate_<snake>` function, so two
    // such rules with one snake_case name (`Value` and `value`) would clash there.
    let snake_clashes = snake_clashing_rules(&reserved);
    // A service's Zig names (`<Base>Client`, `<Base>Handlers`, `route_<base>_...`)
    // come from `service_base`, which drops a `Service` suffix, so two services
    // clash exactly when their bases are equal. A renamed candidate (`user-svc2`)
    // must be compared the same way. Those names never share a
    // file scope with a type name, so the marker keeps services apart from types.
    let services: std::collections::HashSet<&str> = reserved
        .rules
        .iter()
        .filter(|rule| matches!(rule.rule_type, CsilRuleType::ServiceDef(_)))
        .map(|rule| rule.name.as_str())
        .collect();
    let is_service = |name: &str| {
        let mut stem = name;
        loop {
            if services.contains(stem) {
                return true;
            }
            let shorter = stem.trim_end_matches(|c: char| c.is_ascii_digit());
            match shorter.strip_suffix("Service") {
                Some(shorter) => stem = shorter,
                None if shorter.len() < stem.len() => stem = shorter,
                None => return false,
            }
        }
    };
    csilgen_common::rename_ident_collisions(&reserved, |name| {
        if is_service(name) {
            format!("service:{}", service_base(name))
        } else if snake_clashes.contains(name) {
            to_snake(name)
        } else {
            name.to_string()
        }
    })
}

/// Return `spec` with each op input or output that is an inline record
/// (`login: {email: text} -> {token: text}`) replaced by a reference to a new record
/// rule `<Service><Op>Input`/`<Service><Op>Output`, the names that
/// `hoist_op_union_boundaries` gives a mixed union. Zig has no anonymous struct type
/// that the codec, the client and the handler signature could share, so without a
/// name the boundary had no codec at all. The wire is unchanged: a record encodes
/// the same with or without a name.
fn hoist_op_group_boundaries(spec: &CsilSpecSerialized) -> CsilSpecSerialized {
    let canonical = |name: &str| -> String {
        name.chars()
            .filter(char::is_ascii_alphanumeric)
            .map(|c| c.to_ascii_lowercase())
            .collect()
    };
    let mut used: std::collections::HashSet<String> =
        spec.rules.iter().map(|r| canonical(&r.name)).collect();
    let mut synth = Vec::new();
    let mut rules = Vec::with_capacity(spec.rules.len());
    for rule in &spec.rules {
        let CsilRuleType::ServiceDef(service) = &rule.rule_type else {
            rules.push(rule.clone());
            continue;
        };
        let mut service = service.clone();
        for op in &mut service.operations {
            for (boundary, suffix) in [
                (&mut op.input_type, "Input"),
                (&mut op.output_type, "Output"),
            ] {
                if !matches!(boundary, CsilTypeExpression::Group(_)) {
                    continue;
                }
                let base = format!(
                    "{}{}{suffix}",
                    simple_pascal(&rule.name),
                    simple_pascal(&op.name)
                );
                let mut name = base.clone();
                let mut n = 2;
                while used.contains(&canonical(&name)) {
                    name = format!("{base}{n}");
                    n += 1;
                }
                used.insert(canonical(&name));
                synth.push(csilgen_common::CsilRule {
                    name: name.clone(),
                    rule_type: CsilRuleType::TypeDef(boundary.clone()),
                    position: op.position.clone(),
                    doc_comments: Vec::new(),
                });
                *boundary = CsilTypeExpression::Reference(name);
            }
        }
        rules.push(csilgen_common::CsilRule {
            rule_type: CsilRuleType::ServiceDef(service),
            ..rule.clone()
        });
    }
    if synth.is_empty() {
        return spec.clone();
    }
    rules.extend(synth);
    CsilSpecSerialized {
        rules,
        ..spec.clone()
    }
}

/// The names `types.gen.zig` and `codec.gen.zig` build from services and
/// operations, each only where the emitter writes it: the reply union
/// `<Service><Op>Reply` of an op with reply variants, and the per-op boundary
/// codecs `encode_<Reply>Request`/`encode_<Reply>Response`, whose
/// `<Reply>Request`/`<Reply>Response` part a rule's own `encode_<Rule>` would
/// repeat. The same predicates decide emission, so a rule that is itself the
/// op's boundary (and so has the only codec of that name) keeps its name.
fn derived_names(spec: &CsilSpecSerialized) -> std::collections::HashSet<String> {
    let mut out = std::collections::HashSet::new();
    for (service, op) in spec_unary_operations(spec) {
        let reply = rpc_reply_type(service, &op.name);
        if op_emits_request_codec(spec, op) {
            out.insert(format!("{reply}Request"));
        }
        if op_emits_response_codec(spec, op) {
            out.insert(format!("{reply}Response"));
        }
        if op.rpc_reply_arms().is_some() {
            out.insert(reply);
        }
    }
    out
}

/// Whether `codec.gen.zig` emits `encode_<Reply>Request` for `op`: a boundary
/// that is not a codec'd named type has no `encode_<T>` of its own.
fn op_emits_request_codec(
    spec: &CsilSpecSerialized,
    op: &csilgen_common::CsilServiceOperation,
) -> bool {
    !op_input_is_null(&op.input_type) && !boundary_has_named_codec(spec, &op.input_type)
}

/// Whether `codec.gen.zig` emits `encode_<Reply>Response` for `op`. An op with
/// reply variants decodes through its `<Reply>` codec instead.
fn op_emits_response_codec(
    spec: &CsilSpecSerialized,
    op: &csilgen_common::CsilServiceOperation,
) -> bool {
    op.rpc_reply_arms().is_none()
        && !boundary_has_named_codec(spec, &success_type(op.success_output()))
}

fn spec_unary_operations(
    spec: &CsilSpecSerialized,
) -> impl Iterator<Item = (&str, &csilgen_common::CsilServiceOperation)> {
    spec.rules
        .iter()
        .filter_map(|rule| match &rule.rule_type {
            CsilRuleType::ServiceDef(service) => Some((rule.name.as_str(), service)),
            _ => None,
        })
        .flat_map(|(name, service)| {
            service
                .operations
                .iter()
                .filter(|op| matches!(op.direction, CsilServiceDirection::Unidirectional))
                .map(move |op| (name, op))
        })
}

/// The rule names whose snake_case form is an identifier shared with another
/// rule: two arms of one union (a type choice or an RPC reply), or two records
/// that both get a `validate_<snake>` function.
fn snake_clashing_rules(spec: &CsilSpecSerialized) -> std::collections::HashSet<String> {
    let references = |arms: &[CsilTypeExpression]| -> Vec<String> {
        arms.iter()
            .filter_map(|arm| match arm {
                CsilTypeExpression::Reference(name) => Some(name.clone()),
                _ => None,
            })
            .collect()
    };
    let mut groups: Vec<Vec<String>> = Vec::new();
    let mut validated = Vec::new();
    for rule in &spec.rules {
        match &rule.rule_type {
            CsilRuleType::TypeChoice(arms) => groups.push(references(arms)),
            CsilRuleType::ServiceDef(service) => {
                for op in &service.operations {
                    if let Some(arms) = op.rpc_reply_arms() {
                        groups.push(references(arms));
                    }
                }
            }
            CsilRuleType::GroupDef(group)
            | CsilRuleType::TypeDef(CsilTypeExpression::Group(group))
                if group.entries.iter().any(entry_has_check) =>
            {
                validated.push(rule.name.clone());
            }
            _ => {}
        }
    }
    groups.push(validated);
    let mut out = std::collections::HashSet::new();
    for names in groups {
        let mut seen: HashMap<String, String> = HashMap::new();
        for name in names {
            if let Some(first) = seen.insert(to_snake(&name), name.clone())
                && first != name
            {
                out.insert(first);
                out.insert(name);
            }
        }
    }
    out
}

fn process_generation(mut input: WasmGeneratorInput) -> Result<WasmGeneratorOutput, i32> {
    let config = ZigConfig::from_options(&input.config.options)?;
    let _ = &config;
    // A record field (or array element / map value / tuple element) whose type is
    // an inline, unnamed choice or group has no codec route of its own — rewrite it
    // to reference a synthesized named rule before any other generation phase runs,
    // so every downstream emitter (types/validation/codec/client/server) only ever
    // sees named types in field position, exactly as if the CSIL source had spelled
    // out `FieldType = ...` and referenced it. `hoist_all_literal_choices: true`
    // (OCaml's setting, not TypeScript's): unlike TypeScript's native string-
    // literal union type, Zig has no inline representation for a closed literal
    // vocabulary that keeps its wire_name/closed-set-validation semantics —
    // `map_zig_type`'s only inline fallback for an all-text choice collapses it to
    // a bare `[]const u8`, which is *weaker* than the field's declared type (it
    // silently accepts any string, not just the declared set). So even a
    // pure-literal inline choice needs a synthesized name to become the real
    // `enum`/`enum(i64)`/mixed-enum type `generate_types` can otherwise only
    // build for a *named* rule. Matches this generator's pre-existing behavior
    // (its own former hand-rolled hoister hoisted every inline `Choice`
    // unconditionally, with no all-literal exemption).
    input.csil_spec = prepare_spec(&input.csil_spec);
    let surface = match input.config.target.as_str() {
        "zig" | "zig-server" => Surface::Server,
        "zig-client" => Surface::Client,
        "zig-typesonly" => Surface::TypesOnly,
        _ => return Err(error_codes::GENERATION_ERROR),
    };

    let mut warnings: Vec<GeneratorWarning> = Vec::new();
    let mut files = Vec::new();
    let make_path = |name: &str| -> String {
        if config.output_subdir.is_empty() {
            name.to_string()
        } else {
            format!("{}/{name}", config.output_subdir)
        }
    };

    // The exact-decimal helper is self-contained and only worth emitting when the
    // spec uses `decimal` under the default mapping; the library mapping expects
    // the host to provide the type.
    if config.decimal_mapping == DecimalMapping::Csil && spec_uses_builtin(&input, "decimal") {
        files.push(GeneratedFile {
            path: make_path("csil_decimal.gen.zig"),
            content: CSIL_DECIMAL_ZIG.to_string(),
        });
    }
    // The timestamp helper (CBOR tag-0 RFC3339 UTC) is emitted only when used.
    if spec_uses_builtin(&input, "timestamp") {
        files.push(GeneratedFile {
            path: make_path("csil_timestamp.gen.zig"),
            content: CSIL_TIMESTAMP_ZIG.to_string(),
        });
    }

    if let Some(types) = generate_types(&input, &config) {
        files.push(GeneratedFile {
            path: make_path("types.gen.zig"),
            content: types,
        });
    }

    if config.generate_validation
        && let Some(validation) = generate_validation(&input)
    {
        files.push(GeneratedFile {
            path: make_path("validation.gen.zig"),
            content: validation,
        });
    }

    // Per-type CBOR (de)serializers make the generated structs usable over the wire
    // without a hand-written codec; the typed client below is built on them.
    if let Some(codec) = generate_codec(&input, &config, &mut warnings) {
        files.push(GeneratedFile {
            path: make_path("codec.gen.zig"),
            content: codec,
        });
    }

    // A package's `genquickstart.md` demonstrates both the calling side (the RPC and
    // Datagrams sections, over `client.gen.zig`) and the handling side (the Events
    // section, over the `server.gen.zig` channel router), so a package must carry both
    // surfaces for its own quickstart to compile against the single emitted package —
    // regardless of which surface the sub-target requested. A flat (non-package) build
    // stays byte-identical: it emits only the requested surface.
    let pkg_mode = emit_packages_includes_zig(&input.config.options);
    let want_client =
        matches!(surface, Surface::Client) || (pkg_mode && !matches!(surface, Surface::TypesOnly));
    let want_server =
        matches!(surface, Surface::Server) || (pkg_mode && !matches!(surface, Surface::TypesOnly));
    if input.csil_spec.service_count > 0 {
        if want_client && let Some(client) = generate_client(&input) {
            files.push(GeneratedFile {
                path: make_path("client.gen.zig"),
                content: client,
            });
        }
        if want_server && let Some(server) = generate_server(&input, &mut warnings) {
            files.push(GeneratedFile {
                path: make_path("server.gen.zig"),
                content: server,
            });
        }
    }

    // Self-contained publishable-package mode: when `emit_packages` includes "zig",
    // emit a README with a copy-paste CSIL-RPC Quickstart alongside the source, so the
    // OUTPUT directory documents how to drive the generated client end to end.
    // `emit_readme` defaults to true; only an explicit `false` suppresses the
    // README, so a typo or missing value never silently drops the docs.
    if pkg_mode
        && input
            .config
            .options
            .get("emit_readme")
            .and_then(|v| v.as_bool())
            != Some(false)
    {
        files.push(GeneratedFile {
            path: "genquickstart.md".to_string(),
            content: package_readme(&input),
        });
    }

    // `zig fmt` keeps exactly one trailing newline; emit that so the output is
    // already formatter-clean and a `zig fmt --check` in CI stays quiet.
    for file in &mut files {
        let trimmed = file.content.trim_end_matches('\n');
        file.content = format!("{trimmed}\n");
    }

    warnings.extend(csilgen_common::rename_warnings(
        &input.csil_spec,
        &input.config.target,
    ));
    let total_size: usize = files.iter().map(|f| f.content.len()).sum();
    Ok(WasmGeneratorOutput {
        stats: GenerationStats {
            files_generated: files.len(),
            total_size_bytes: total_size,
            services_count: input.csil_spec.service_count,
            fields_with_metadata_count: input.csil_spec.fields_with_metadata_count,
            generation_time_ms: 0,
            peak_memory_bytes: None,
        },
        files,
        warnings,
    })
}

// ---- file headers ---------------------------------------------------------

fn file_header(content: &mut String, summary: &str) {
    content.push_str(&format!("// {summary}\n"));
    content.push_str("// Code generated by csilgen; DO NOT EDIT.\n\n");
}

// ---- types ----------------------------------------------------------------

/// How a named type rule is realized in Zig, used to drive emission phases.
/// Enums and aliases need no dependency ordering; aggregates (structs / unions)
/// are emitted in by-value dependency order so a reader sees a member's type
/// before the type that embeds it (Zig itself resolves container-level decls
/// lazily, but ordered output keeps the file readable and self-documenting).
enum TypeKind<'a> {
    Struct(&'a CsilGroupExpression),
    Alias(&'a CsilTypeExpression),
    Enum(Vec<String>),
    /// An all-int-literal choice (`Priority = 1 / 2 / 3`): a closed `enum(i64)`
    /// whose wire form is the bare integer (its own discriminant), not a tagged sum.
    IntEnum(Vec<i64>),
    /// An all-literal choice whose kinds are NOT uniform (`"a" / 1`) — per the
    /// shared classifier's normative contract (`csilgen_common::choice`) this is
    /// STILL an `Enum`, just one with no single Zig type able to back a uniform
    /// `wire_name`/`wire_value` accessor. Represented as a plain nullary `enum`,
    /// the same shape as `Enum`/`IntEnum` (not a `union(enum)` — no arm carries
    /// any payload beyond its own compile-time-known literal, so there's nothing
    /// for a union payload to hold); see `emit_mixed_enum`/`emit_mixed_enum_codec`.
    MixedEnum(Vec<CsilLiteralValue>),
    Union(&'a [CsilTypeExpression]),
    GroupUnion(&'a [CsilGroupExpression]),
}

fn classify_rule(rule_type: &CsilRuleType) -> Option<TypeKind<'_>> {
    match rule_type {
        CsilRuleType::GroupDef(g) => Some(TypeKind::Struct(g)),
        CsilRuleType::TypeDef(CsilTypeExpression::Group(g)) => Some(TypeKind::Struct(g)),
        // The parser routes a named choice (`X = A / B`) to a `TypeDef(Choice)`, so
        // this is where real specs land; classify it into the same closed-enum /
        // tagged-union shapes a hand-built `TypeChoice` would.
        CsilRuleType::TypeDef(CsilTypeExpression::Choice(arms)) => Some(classify_choice(arms)),
        CsilRuleType::TypeDef(t) => Some(TypeKind::Alias(t)),
        // `TypeChoice` never reaches a generator from real CSIL source once imports
        // are resolved (every `=`/`/=` choice rule collapses to `TypeDef(Choice(...))`
        // before the WASM boundary — see csilgen-core's `ast.rs` doc comment on the
        // variant). Kept only so a hand-built synthetic AST (a unit test) still
        // classifies correctly, routed through the same shared classifier rather
        // than duplicating its text/int/mixed logic a second time.
        CsilRuleType::TypeChoice(arms) => Some(classify_choice(arms)),
        CsilRuleType::GroupChoice(arms) => Some(TypeKind::GroupUnion(arms)),
        CsilRuleType::ServiceDef(_) => None,
    }
}

/// Classify the arms of a choice rule per the shared, normative contract
/// (`csilgen_common::classify_choice`): every arm a literal (any kind, possibly
/// mixed) is an `Enum`; at least one non-literal arm is a tagged `union(enum)`
/// (`[variant_index, value]` on the wire). This only layers Zig's own enum
/// sub-shapes on top — uniform text (`Enum`), uniform int (`IntEnum`), or any
/// other kind mix (`MixedEnum`) — via `classify_enum`.
fn classify_choice(arms: &[CsilTypeExpression]) -> TypeKind<'_> {
    match csilgen_common::classify_choice(arms) {
        ChoiceClass::Enum(literals) => classify_enum(literals),
        ChoiceClass::Union(_) => TypeKind::Union(arms),
    }
}

/// Sub-classify an ALL-literal choice (`ChoiceClass::Enum`) into the shape Zig
/// renders: a uniform text vocabulary keeps the historical `Enum` (bare string on
/// the wire), a uniform int vocabulary keeps `IntEnum` (bare integer), and any
/// other kind mix — including one mixing text/int/float/bool/bytes — becomes
/// `MixedEnum`. Previously a mixed-kind literal choice fell through to `Union`
/// (a `[index, value]` tagged sum) because Zig's classifier required a uniform
/// text-only or int-only vocabulary before recognizing an enum at all — the same
/// bug this module's shared classifier documents as a real regression in the
/// TypeScript and OCaml generators before their own fixes.
fn classify_enum<'a>(literals: Vec<&CsilLiteralValue>) -> TypeKind<'a> {
    if let Some(names) = literals
        .iter()
        .map(|l| match l {
            CsilLiteralValue::Text(t) => Some(t.clone()),
            _ => None,
        })
        .collect::<Option<Vec<String>>>()
    {
        return TypeKind::Enum(names);
    }
    if let Some(ints) = literals
        .iter()
        .map(|l| match l {
            CsilLiteralValue::Integer(n) => Some(*n),
            _ => None,
        })
        .collect::<Option<Vec<i64>>>()
    {
        return TypeKind::IntEnum(ints);
    }
    TypeKind::MixedEnum(literals.into_iter().cloned().collect())
}

/// The names this entry embeds *by value* (so its definition is ordered after
/// that type's). An optional `?T`, a slice `[]T`, or a map member does not impose
/// an ordering edge — matching the cross-language canary rule — keeping the topo
/// sort identical to the C generator's even though Zig's `?T` is inline.
fn entry_value_dep(entry: &CsilGroupEntry) -> Option<String> {
    if matches!(entry.occurrence, Some(CsilOccurrence::Optional)) {
        return None;
    }
    match unwrap_constrained(&entry.value_type) {
        CsilTypeExpression::Reference(n) => Some(n.clone()),
        _ => None,
    }
}

fn generate_types(input: &WasmGeneratorInput, config: &ZigConfig) -> Option<String> {
    let typed: Vec<(&str, TypeKind)> = input
        .csil_spec
        .rules
        .iter()
        .filter_map(|r| classify_rule(&r.rule_type).map(|k| (r.name.as_str(), k)))
        .collect();
    if typed.is_empty() && input.csil_spec.rpc_operations().next().is_none() {
        return None;
    }
    let names: std::collections::HashSet<&str> = typed.iter().map(|(n, _)| *n).collect();

    let mut enums = String::new();
    let mut aliases = String::new();
    // Definitions keyed by name so they can be emitted in topological order.
    let mut defs: HashMap<String, String> = HashMap::new();
    let mut deps: HashMap<String, Vec<String>> = HashMap::new();
    let mut order: Vec<String> = Vec::new();

    for (name, kind) in &typed {
        match kind {
            TypeKind::Enum(variants) => {
                let numbers = input
                    .csil_spec
                    .rules
                    .iter()
                    .find(|r| r.name == *name)
                    .and_then(csilgen_common::rule_enum_numbers);
                emit_enum(&mut enums, name, variants, numbers.as_deref());
            }
            TypeKind::IntEnum(values) => emit_int_enum(&mut enums, name, values),
            TypeKind::MixedEnum(literals) => emit_mixed_enum(&mut enums, name, literals),
            TypeKind::Alias(t) => {
                aliases.push_str(&format!("/// {name} is a type alias.\n"));
                aliases.push_str(&format!("pub const {name} = {};\n\n", map_zig_type(t, "")));
            }
            TypeKind::Struct(group) => {
                let mut s = String::new();
                emit_struct(&mut s, name, group, "");
                defs.insert(name.to_string(), s);
                order.push(name.to_string());
                deps.insert(
                    name.to_string(),
                    group
                        .entries
                        .iter()
                        .filter_map(entry_value_dep)
                        .filter(|d| names.contains(d.as_str()))
                        .collect(),
                );
            }
            TypeKind::Union(arms) => {
                let mut s = String::new();
                emit_choice(&mut s, name, arms, "");
                defs.insert(name.to_string(), s);
                order.push(name.to_string());
                // Union arms are embedded by value, so every Reference arm is a dep.
                deps.insert(
                    name.to_string(),
                    arms.iter()
                        .filter_map(|a| match a {
                            CsilTypeExpression::Reference(n) if names.contains(n.as_str()) => {
                                Some(n.clone())
                            }
                            _ => None,
                        })
                        .collect(),
                );
            }
            TypeKind::GroupUnion(arms) => {
                let mut s = String::new();
                emit_group_choice(&mut s, name, arms, "");
                defs.insert(name.to_string(), s);
                order.push(name.to_string());
                deps.insert(
                    name.to_string(),
                    arms.iter()
                        .flat_map(|g| g.entries.iter().filter_map(entry_value_dep))
                        .filter(|d| names.contains(d.as_str()))
                        .collect(),
                );
            }
        }
    }

    let definitions = topo_emit(&order, &deps, &defs);

    let mut content = String::new();
    file_header(&mut content, "Generated CSIL value types.");
    // A map field maps onto a std HashMap, which lives in std; import it only when
    // a map is present so a map-free spec needs no std import.
    let maps = spec_maps(&input.csil_spec);
    if !maps.is_empty() {
        content.push_str("const std = @import(\"std\");\n\n");
    }
    if maps
        .iter()
        .any(|map| matches!(map, CsilTypeExpression::Map { key, .. } if map_key_needs_context(key)))
    {
        content.push_str(CSIL_KEY_CONTEXT_ZIG);
    }
    if config.decimal_mapping == DecimalMapping::Csil && spec_uses_builtin(input, "decimal") {
        content
            .push_str("pub const CsilDecimal = @import(\"csil_decimal.gen.zig\").CsilDecimal;\n");
    }
    if spec_uses_builtin(input, "timestamp") {
        content.push_str(
            "pub const CsilTimestamp = @import(\"csil_timestamp.gen.zig\").CsilTimestamp;\n",
        );
    }
    if (config.decimal_mapping == DecimalMapping::Csil && spec_uses_builtin(input, "decimal"))
        || spec_uses_builtin(input, "timestamp")
    {
        content.push('\n');
    }
    // An `any`-typed field holds the codec's CBOR value tree; re-export it from the
    // codec so a type's public surface names the in-memory representation.
    if spec_uses_builtin(input, "any") {
        content.push_str("pub const CsilValue = @import(\"codec.gen.zig\").CsilValue;\n\n");
    }
    // Zig resolves container-level declarations lazily, so types may reference each
    // other regardless of source order — no C-style forward declarations exist or
    // are needed. The definitions below are still emitted in by-value dependency
    // order so a by-value member's type is always seen first.
    content.push_str(&enums);
    content.push_str(&aliases);
    content.push_str(&definitions);
    for (service, op, arms) in input.csil_spec.rpc_operations() {
        let reply = rpc_reply_type(service, &op.name);
        content.push_str(&format!("pub const {reply} = union(enum) {{\n"));
        for arm in arms {
            let tag = zig_field_ident(&to_snake(arm.rpc_variant_name().unwrap()));
            let ty = map_zig_type(arm, "");
            content.push_str(&format!("    {tag}: {ty},\n"));
        }
        content.push_str("};\n");
    }
    Some(content)
}

/// Emit the struct/union definitions in value-dependency order (Kahn's
/// algorithm). A by-value member is ordered after its type's definition. A
/// dependency cycle through by-value members would be an ill-formed (infinitely
/// sized) spec, so any leftover nodes are appended in their original order.
fn topo_emit(
    order: &[String],
    deps: &HashMap<String, Vec<String>>,
    defs: &HashMap<String, String>,
) -> String {
    let mut emitted: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut out = String::new();
    let mut progress = true;
    while progress {
        progress = false;
        for name in order {
            if emitted.contains(name) {
                continue;
            }
            let ready = deps
                .get(name)
                .map(|d| d.iter().all(|dep| dep == name || emitted.contains(dep)))
                .unwrap_or(true);
            if ready {
                out.push_str(&defs[name]);
                emitted.insert(name.clone());
                progress = true;
            }
        }
    }
    // Append any cycle remnants so output is still complete (best effort).
    for name in order {
        if !emitted.contains(name) {
            out.push_str(&defs[name]);
        }
    }
    out
}

fn emit_enum(content: &mut String, name: &str, variants: &[String], numbers: Option<&[i64]>) {
    content.push_str(&format!("/// {name} is an enumeration.\n"));
    let repr = if numbers.is_some() { "(i64)" } else { "" };
    content.push_str(&format!("pub const {name} = enum{repr} {{\n"));
    let members = text_enum_members(variants);
    for (i, member) in members.iter().enumerate() {
        let tag = numbers.map(|n| format!(" = {}", n[i])).unwrap_or_default();
        content.push_str(&format!("    {member}{tag},\n"));
    }
    if numbers.is_some() {
        content.push_str(&format!("\n    pub fn to_number(self: {name}) i64 {{\n        return @intFromEnum(self);\n    }}\n\n    pub fn from_number(number: i64) ?{name} {{\n        return @import(\"std\").meta.intToEnum({name}, number) catch null;\n    }}\n"));
    }
    // The wire form of a closed CSIL enum is the original literal text, which may
    // differ from the snake_case Zig tag; wire_name maps each tag back verbatim.
    content.push_str(&format!(
        "\n    pub fn wire_name(self: {name}) []const u8 {{\n"
    ));
    content.push_str("        return switch (self) {\n");
    for (variant, member) in variants.iter().zip(&members) {
        content.push_str(&format!(
            "            .{member} => \"{}\",\n",
            zig_escape(variant)
        ));
    }
    content.push_str("        };\n");
    content.push_str("    }\n");
    content.push_str("};\n\n");
}

/// An all-int-literal choice maps to a Zig `enum(i64)` with explicit values. The
/// wire form is the bare integer (its own discriminant), so `wire_value` exposes
/// the backing integer and the codec encodes/decodes it directly.
fn emit_int_enum(content: &mut String, name: &str, values: &[i64]) {
    content.push_str(&format!("/// {name} is an integer enumeration.\n"));
    content.push_str(&format!("pub const {name} = enum(i64) {{\n"));
    for v in values {
        content.push_str(&format!("    {} = {v},\n", int_enum_member(*v)));
    }
    content.push_str(&format!(
        "\n    pub fn wire_value(self: {name}) i64 {{\n        return @intFromEnum(self);\n    }}\n"
    ));
    content.push_str("};\n\n");
}

/// The Zig member identifiers of a text enum, one per value, in order. The shared
/// `member_idents` splits each value into words, so `calendars.read` becomes
/// `calendars_read` instead of a quoted `@"calendars.read"`; joining the words
/// with `_` and snake-casing them keeps today's name for a plain value
/// (`inProgress` stays `in_progress`). A name that starts with a digit, or that
/// is a method the generated enum declares, gets a leading `v` word. A Zig
/// keyword stays a quoted `@"..."` member, which is legal Zig and today's name.
/// The wire value is unchanged.
fn text_enum_members(values: &[String]) -> Vec<String> {
    let values: Vec<&str> = values.iter().map(String::as_str).collect();
    csilgen_common::member_idents(
        &values,
        |words| to_snake(&words.join("_")),
        |name| {
            !name.starts_with(|c: char| c.is_ascii_digit())
                && !["wire_name", "to_number", "from_number"].contains(&name)
        },
    )
    .into_iter()
    .map(|name| zig_field_ident(&name))
    .collect()
}

/// A stable Zig identifier for an int-enum member. Negative values get a `neg`
/// prefix so the result is always a valid bare identifier.
fn int_enum_member(v: i64) -> String {
    if v < 0 {
        format!("v_neg{}", v.unsigned_abs())
    } else {
        format!("v{v}")
    }
}

/// A stable Zig identifier for one member of a MIXED-kind literal enum
/// (`TypeKind::MixedEnum`). A text literal keeps the readable wire-verbatim
/// snake_case name `emit_enum` uses for a pure-text enum; an integer reuses
/// `int_enum_member`'s naming so `1` names the same identifier in a `MixedEnum`
/// as it would in a pure `IntEnum`; bool/float get their own derived-from-the-
/// literal spelling; bytes/null/array literals have no compact textual form
/// worth naming after, so they fall back to the positional form every other
/// kind also uses as its last resort (see `mixed_enum_member_names`'s de-dup).
fn mixed_enum_member_name(lit: &CsilLiteralValue, index: usize) -> String {
    match lit {
        CsilLiteralValue::Text(s) => text_enum_members(std::slice::from_ref(s)).remove(0),
        CsilLiteralValue::Integer(n) => int_enum_member(*n),
        CsilLiteralValue::Bool(b) => format!("v_{}", if *b { "true" } else { "false" }),
        CsilLiteralValue::Float(f) => {
            let text = f.to_string();
            match text.strip_prefix('-') {
                Some(rest) => format!("v_neg{}", rest.replace('.', "_")),
                None => format!("v{}", text.replace('.', "_")),
            }
        }
        _ => format!("v{index}"),
    }
}

/// The unique member identifiers for a `MixedEnum`'s literals, de-duplicating a
/// name collision (e.g. two text literals that snake_case to the same spelling)
/// by falling back to the positional form, which is always unique since it's the
/// loop index.
fn mixed_enum_member_names(literals: &[CsilLiteralValue]) -> Vec<String> {
    let mut seen = std::collections::HashSet::new();
    literals
        .iter()
        .enumerate()
        .map(|(index, lit)| {
            let name = mixed_enum_member_name(lit, index);
            if seen.insert(name.clone()) {
                name
            } else {
                format!("v{index}")
            }
        })
        .collect()
}

/// A closed set of literals whose kinds are NOT uniform (`"a" / 1`) — the third
/// bare-literal enum shape alongside `emit_enum` (uniform text) and
/// `emit_int_enum` (uniform int). Same plain nullary `enum` shape as those two,
/// not a `union(enum)`: no member carries any payload beyond its own
/// compile-time-known literal, and a mixed vocabulary has no single Zig type a
/// uniform `wire_name`/`wire_value` accessor could return across every member,
/// so the literal is instead recovered directly in the codec's switch
/// (`emit_mixed_enum_codec`) rather than through an accessor method here.
fn emit_mixed_enum(content: &mut String, name: &str, literals: &[CsilLiteralValue]) {
    content.push_str(&format!(
        "/// {name} is an enumeration of mixed-kind literal wire values.\n"
    ));
    content.push_str(&format!("pub const {name} = enum {{\n"));
    for member in mixed_enum_member_names(literals) {
        content.push_str(&format!("    {member},\n"));
    }
    content.push_str("};\n\n");
}

fn emit_struct(content: &mut String, name: &str, group: &CsilGroupExpression, type_prefix: &str) {
    content.push_str(&format!("/// {name} is a structured data type.\n"));
    let mut body = String::new();
    for entry in &group.entries {
        if let Some(field) = entry_field_name(&entry.key) {
            if let Some(description) = field_description(entry) {
                body.push_str(&format!("    /// {description}\n"));
            }
            emit_field(
                &mut body,
                &field,
                &entry.value_type,
                &entry.occurrence,
                type_prefix,
            );
        }
    }
    // zig fmt collapses a fieldless struct onto one line, so emit that form
    // directly instead of an empty braced block it would rewrite.
    if body.is_empty() {
        content.push_str(&format!("pub const {name} = struct {{}};\n\n"));
    } else {
        content.push_str(&format!("pub const {name} = struct {{\n{body}}};\n\n"));
    }
}

/// Emit one struct field. Snake_case CSIL field names map verbatim to Zig field
/// names (the wire key is already idiomatic Zig); a name colliding with a Zig
/// keyword is `@"..."`-quoted. An optional field becomes `?T = null`.
fn emit_field(
    content: &mut String,
    field: &str,
    value_type: &CsilTypeExpression,
    occurrence: &Option<CsilOccurrence>,
    type_prefix: &str,
) {
    let ident = zig_field_ident(field);
    let zt = map_zig_type(value_type, type_prefix);
    if matches!(occurrence, Some(CsilOccurrence::Optional)) {
        // A type that is already nullable (the `?*anyopaque` dynamic fallback) is not
        // wrapped a second time; `??T` is never what an optional field wants.
        if zt.starts_with('?') {
            content.push_str(&format!("    {ident}: {zt} = null,\n"));
        } else {
            content.push_str(&format!("    {ident}: ?{zt} = null,\n"));
        }
    } else {
        content.push_str(&format!("    {ident}: {zt},\n"));
    }
}

/// A non-enum `TypeChoice` is a `union(enum)` (the idiomatic Zig sum type): one
/// tag per arm plus a `variant_name` mapping each tag to its CSIL type name (the
/// `variant` string on the RPC response wire).
fn emit_choice(content: &mut String, name: &str, arms: &[CsilTypeExpression], type_prefix: &str) {
    content.push_str(&format!("/// {name} is a tagged union.\n"));
    content.push_str(&format!("pub const {name} = union(enum) {{\n"));
    for (i, arm) in arms.iter().enumerate() {
        let tag = zig_field_ident(&to_snake(&arm_name(arm, i)));
        content.push_str(&format!("    {tag}: {},\n", map_zig_type(arm, type_prefix)));
    }
    content.push_str(&format!(
        "\n    pub fn variant_name(self: {name}) []const u8 {{\n"
    ));
    content.push_str("        return switch (self) {\n");
    for (i, arm) in arms.iter().enumerate() {
        let tag = zig_field_ident(&to_snake(&arm_name(arm, i)));
        content.push_str(&format!(
            "            .{tag} => \"{}\",\n",
            zig_escape(&arm_name(arm, i))
        ));
    }
    content.push_str("        };\n");
    content.push_str("    }\n");
    content.push_str("};\n\n");
}

/// A `GroupChoice` is a union over record shapes: each arm becomes its own struct
/// `<Name>Arm<N>`, tied together by a `union(enum)`.
fn emit_group_choice(
    content: &mut String,
    name: &str,
    arms: &[CsilGroupExpression],
    type_prefix: &str,
) {
    for (i, arm) in arms.iter().enumerate() {
        emit_struct(content, &format!("{name}Arm{i}"), arm, type_prefix);
    }
    content.push_str(&format!("/// {name} is a union over record shapes.\n"));
    content.push_str(&format!("pub const {name} = union(enum) {{\n"));
    for i in 0..arms.len() {
        content.push_str(&format!("    arm{i}: {name}Arm{i},\n"));
    }
    content.push_str("};\n\n");
}

// ---- validation -----------------------------------------------------------

fn generate_validation(input: &WasmGeneratorInput) -> Option<String> {
    let aliases = codec_aliases(input);
    let mut body = String::new();
    for rule in &input.csil_spec.rules {
        let group = match &rule.rule_type {
            CsilRuleType::GroupDef(group) => Some(group),
            CsilRuleType::TypeDef(CsilTypeExpression::Group(group)) => Some(group),
            _ => None,
        };
        if let Some(group) = group
            && group.entries.iter().any(entry_has_check)
        {
            emit_validate_fn(&mut body, &rule.name, group, &aliases);
        }
    }
    if body.is_empty() {
        return None;
    }
    let mut content = String::new();
    file_header(&mut content, "Generated validation predicates.");
    content.push_str("const types = @import(\"types.gen.zig\");\n\n");
    content.push_str(&body);
    Some(content)
}

/// A `pub fn validate_<type>(v: *const types.<Type>) bool` returning false on the
/// first failed check. Emitted only when at least one check line is produced.
fn emit_validate_fn(
    content: &mut String,
    name: &str,
    group: &CsilGroupExpression,
    aliases: &HashMap<String, CsilTypeExpression>,
) {
    let mut checks = String::new();
    for entry in &group.entries {
        if let Some(field) = entry_field_name(&entry.key) {
            let optional = matches!(entry.occurrence, Some(CsilOccurrence::Optional));
            let ident = zig_field_ident(&field);
            let len = match resolve_alias(&entry.value_type, aliases) {
                CsilTypeExpression::Map { .. } => "count()",
                _ => "len",
            };
            for metadata in &entry.metadata {
                if let CsilFieldMetadata::Constraint(constraint) = metadata {
                    emit_metadata_check(&mut checks, &ident, len, optional, constraint);
                }
            }
            if let CsilTypeExpression::Constrained { constraints, .. } = &entry.value_type {
                for op in constraints {
                    if matches!(unwrap_constrained(&entry.value_type), CsilTypeExpression::Builtin(n) if n == "date")
                        && let Some((cmp, bound)) = op.text_comparison()
                    {
                        let failure = match cmp {
                            ">=" => "== .lt",
                            "<=" => "== .gt",
                            ">" => "!= .gt",
                            _ => "!= .lt",
                        };
                        let value = if optional {
                            "day".into()
                        } else {
                            format!("v.{ident}")
                        };
                        let test =
                            format!("@import(\"std\").mem.order(u8, {value}, {bound:?}) {failure}");
                        if optional {
                            checks.push_str(&format!(
                                "    if (v.{ident}) |day| {{\n        if ({test}) return false;\n    }}\n"
                            ));
                        } else {
                            checks.push_str(&format!("    if ({test}) return false;\n"));
                        }
                        continue;
                    }
                    emit_control_check(&mut checks, &ident, len, optional, op);
                }
            }
        }
    }
    if checks.is_empty() {
        return;
    }
    content.push_str(&format!(
        "/// validate_{0} returns false on the first failed constraint.\n",
        to_snake(name)
    ));
    content.push_str(&format!(
        "pub fn validate_{0}(v: *const types.{name}) bool {{\n",
        to_snake(name)
    ));
    content.push_str(&checks);
    content.push_str("    return true;\n}\n\n");
}

/// A length check against a text/byte slice or list field. An optional field is a
/// `?T`, captured behind an `if (...) |x|` guard so an absent value is skipped.
/// `len` is the size accessor of the field's Zig type: `len` for a slice,
/// `count()` for a hash map.
fn len_check(out: &mut String, field: &str, len: &str, optional: bool, op: &str, n: u64) {
    if optional {
        out.push_str(&format!(
            "    if (v.{field}) |x| {{\n        if (x.{len} {op} {n}) return false;\n    }}\n"
        ));
    } else {
        out.push_str(&format!(
            "    if (v.{field}.{len} {op} {n}) return false;\n"
        ));
    }
}

/// A numeric comparison. The read widens to `i128`, which holds every `u64` and
/// `i64`, so a negative bound against an unsigned field never trips Zig's
/// signedness mismatch. An `@intCast` to `i64` would panic on a `uint` above
/// `maxInt(i64)` that came from a payload. An optional field is captured behind a
/// guard.
fn numeric_check(out: &mut String, field: &str, optional: bool, op: &str, n: i64) {
    if optional {
        out.push_str(&format!(
            "    if (v.{field}) |x| {{\n        if (@as(i128, x) {op} {n}) return false;\n    }}\n"
        ));
    } else {
        out.push_str(&format!(
            "    if (@as(i128, v.{field}) {op} {n}) return false;\n"
        ));
    }
}

fn emit_metadata_check(
    out: &mut String,
    field: &str,
    len: &str,
    optional: bool,
    constraint: &CsilValidationConstraint,
) {
    match constraint {
        CsilValidationConstraint::MinLength(n) => len_check(out, field, len, optional, "<", *n),
        CsilValidationConstraint::MaxLength(n) => len_check(out, field, len, optional, ">", *n),
        CsilValidationConstraint::MinItems(n) => len_check(out, field, len, optional, "<", *n),
        CsilValidationConstraint::MaxItems(n) => len_check(out, field, len, optional, ">", *n),
        CsilValidationConstraint::MinValue(CsilLiteralValue::Integer(n)) => {
            numeric_check(out, field, optional, "<", *n)
        }
        CsilValidationConstraint::MaxValue(CsilLiteralValue::Integer(n)) => {
            numeric_check(out, field, optional, ">", *n)
        }
        _ => {}
    }
}

fn emit_control_check(
    out: &mut String,
    field: &str,
    len: &str,
    optional: bool,
    op: &CsilControlOperator,
) {
    match op {
        CsilControlOperator::Size(CsilSizeConstraint::Min(n)) => {
            len_check(out, field, len, optional, "<", *n)
        }
        CsilControlOperator::Size(CsilSizeConstraint::Max(n)) => {
            len_check(out, field, len, optional, ">", *n)
        }
        CsilControlOperator::Size(CsilSizeConstraint::Exact(n)) => {
            len_check(out, field, len, optional, "!=", *n)
        }
        CsilControlOperator::GreaterEqual(CsilLiteralValue::Integer(n)) => {
            numeric_check(out, field, optional, "<", *n)
        }
        CsilControlOperator::LessEqual(CsilLiteralValue::Integer(n)) => {
            numeric_check(out, field, optional, ">", *n)
        }
        CsilControlOperator::GreaterThan(CsilLiteralValue::Integer(n)) => {
            numeric_check(out, field, optional, "<=", *n)
        }
        CsilControlOperator::LessThan(CsilLiteralValue::Integer(n)) => {
            numeric_check(out, field, optional, ">=", *n)
        }
        // Encoding-only and structural operators carry no runtime predicate.
        _ => {}
    }
}

// ---- codec ----------------------------------------------------------------

/// A record field the codec emits, paired with the byte form of its CBOR text key
/// so fields are ordered canonically (by the bytewise order of their encoded keys)
/// at generation time rather than at runtime.
struct CodecField<'a> {
    name: String,
    key_bytes: Vec<u8>,
    value_type: &'a CsilTypeExpression,
    optional: bool,
}

/// The CBOR encoding of a text key (major type 3 head + UTF-8 bytes). Comparing
/// these byte vectors lexicographically is exactly RFC 8949 §4.2.1 key ordering.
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
    } else if n < 0x10000 {
        head.push(mt | 25);
        head.extend_from_slice(&(n as u16).to_be_bytes());
    } else {
        head.push(mt | 26);
        head.extend_from_slice(&(n as u32).to_be_bytes());
    }
    head.extend_from_slice(bytes);
    head
}

/// The record fields a codec emits, in canonical key order. Entries with a
/// non-name key (a typed map key) are skipped, exactly as the struct emitter does.
fn codec_fields(group: &CsilGroupExpression) -> Vec<CodecField<'_>> {
    let mut fields: Vec<CodecField> = group
        .entries
        .iter()
        .filter_map(|entry| {
            entry_field_name(&entry.key).map(|name| CodecField {
                key_bytes: cbor_text_key_bytes(&name),
                name,
                value_type: &entry.value_type,
                optional: matches!(entry.occurrence, Some(CsilOccurrence::Optional)),
            })
        })
        .collect();
    if !group.compact {
        fields.sort_by(|a, b| a.key_bytes.cmp(&b.key_bytes));
    }
    fields
}

/// The name part of the codec pair for one dynamic map type. Two map types can
/// share a Zig type (`{* text => text}` and `{* text => bytes}`) and still differ
/// on the wire, so the name comes from the CSIL type, hashed (FNV-1a) to keep it
/// short and the same in every run.
fn map_codec_stem(map: &CsilTypeExpression) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in format!("{map:?}").bytes() {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("map_{hash:016x}")
}

/// Every dynamic map type the spec spells out anywhere (rule bodies, nested
/// positions, op boundaries), once each, in a stable order. Each one gets its own
/// codec pair, because a map must sort its keys on encode and check their order
/// on decode wherever it appears.
fn spec_maps(spec: &CsilSpecSerialized) -> Vec<CsilTypeExpression> {
    fn walk(
        ty: &CsilTypeExpression,
        out: &mut std::collections::BTreeMap<String, CsilTypeExpression>,
    ) {
        match ty {
            CsilTypeExpression::Map { key, value, .. } => {
                out.entry(map_codec_stem(ty)).or_insert_with(|| ty.clone());
                walk(key, out);
                walk(value, out);
            }
            CsilTypeExpression::Array { element_type, .. } => walk(element_type, out),
            CsilTypeExpression::Constrained { base_type, .. } => walk(base_type, out),
            CsilTypeExpression::Choice(arms) => arms.iter().for_each(|arm| walk(arm, out)),
            CsilTypeExpression::Group(group) | CsilTypeExpression::Tuple(group) => {
                walk_group(group, out)
            }
            _ => {}
        }
    }
    fn walk_group(
        group: &CsilGroupExpression,
        out: &mut std::collections::BTreeMap<String, CsilTypeExpression>,
    ) {
        for entry in &group.entries {
            walk(&entry.value_type, out);
        }
    }
    let mut out = std::collections::BTreeMap::new();
    for rule in &spec.rules {
        match &rule.rule_type {
            CsilRuleType::TypeDef(ty) => walk(ty, &mut out),
            CsilRuleType::GroupDef(group) => walk_group(group, &mut out),
            CsilRuleType::TypeChoice(arms) => arms.iter().for_each(|arm| walk(arm, &mut out)),
            CsilRuleType::GroupChoice(groups) => {
                groups.iter().for_each(|group| walk_group(group, &mut out))
            }
            CsilRuleType::ServiceDef(service) => {
                for op in &service.operations {
                    walk(&op.input_type, &mut out);
                    walk(&op.output_type, &mut out);
                }
            }
        }
    }
    out.into_values().collect()
}

/// Emit `csil_enc_<stem>`/`csil_dec_<stem>` for one dynamic map type. The encoder
/// writes the entries sorted by their encoded key bytes; the decoder refuses keys
/// that are not strictly ascending in that order, which also refuses a repeated key.
fn emit_map_codec(
    out: &mut String,
    map: &CsilTypeExpression,
    codec_names: &std::collections::HashSet<String>,
    aliases: &HashMap<String, CsilTypeExpression>,
    warnings: &mut Vec<GeneratorWarning>,
) {
    let CsilTypeExpression::Map { key, value, .. } = map else {
        return;
    };
    let stem = map_codec_stem(map);
    let zig_ty = map_zig_type(map, "types.");
    // The entry encoders write to `out`, so the scratch buffer takes that name and
    // the real sink gets another one.
    out.push_str(&format!(
        "fn csil_enc_{stem}(csil_dst: *std.ArrayList(u8), csil_m: *const {zig_ty}) CodecError!void {{\n\
         \x20   var csil_buf = std.ArrayList(u8).init(csil_dst.allocator);\n\
         \x20   defer csil_buf.deinit();\n\
         \x20   const out = &csil_buf;\n\
         \x20   var csil_spans = try std.ArrayList(CsilSpan).initCapacity(csil_dst.allocator, csil_m.count());\n\
         \x20   defer csil_spans.deinit();\n\
         \x20   var csil_mi = csil_m.iterator();\n\
         \x20   while (csil_mi.next()) |csil_e| {{\n\
         \x20       const csil_start = out.items.len;\n"
    ));
    emit_enc_value(
        out,
        "        ",
        key,
        "csil_e.key_ptr.*",
        codec_names,
        aliases,
        warnings,
    );
    out.push_str("        const csil_key_end = out.items.len;\n");
    emit_enc_value(
        out,
        "        ",
        value,
        "csil_e.value_ptr.*",
        codec_names,
        aliases,
        warnings,
    );
    out.push_str(
        "        csil_spans.appendAssumeCapacity(.{ .start = csil_start, .key_end = csil_key_end, .end = out.items.len });\n\
         \x20   }\n\
         \x20   try csil_w_sorted_map(csil_dst, out.items, csil_spans.items);\n}\n\n",
    );

    out.push_str(&format!(
        "fn csil_dec_{stem}(alloc: std.mem.Allocator, csil_src: Value, csil_out: *{zig_ty}) CodecError!void {{\n\
         \x20   if (csil_src != .map) return error.WrongType;\n\
         \x20   try csil_check_canonical(csil_src.map);\n\
         \x20   csil_out.* = .{{}};\n\
         \x20   try csil_out.ensureTotalCapacity(alloc, @intCast(@min(csil_src.map.len, prealloc_limit)));\n\
         \x20   for (csil_src.map) |csil_kv| {{\n\
         \x20       var csil_k: {} = undefined;\n",
        map_zig_type(key, "types.")
    ));
    emit_dec_value(
        out,
        "        ",
        key,
        "csil_kv.key",
        "csil_k",
        codec_names,
        aliases,
        warnings,
    );
    out.push_str(&format!(
        "        var csil_val: {} = undefined;\n",
        map_zig_type(value, "types.")
    ));
    emit_dec_value(
        out,
        "        ",
        value,
        "csil_kv.val",
        "csil_val",
        codec_names,
        aliases,
        warnings,
    );
    out.push_str("        try csil_out.put(alloc, csil_k, csil_val);\n    }\n}\n\n");
}

/// Whether a referenced name has a generated codec (records and enums do).
fn has_codec(name: &str, codec_names: &std::collections::HashSet<String>) -> bool {
    codec_names.contains(name)
}

/// The transparent type aliases the codec resolves through: a `TypeDef` whose target
/// is a map / array / scalar / reference (NOT a group or a choice, which are realized
/// as records, enums, or unions with their own handling). A field referencing one of
/// these has no codec of its own and would otherwise fall through to the null stub;
/// resolving it to its target lets the map/array/scalar branches code it correctly.
fn codec_aliases(input: &WasmGeneratorInput) -> HashMap<String, CsilTypeExpression> {
    input
        .csil_spec
        .rules
        .iter()
        .filter_map(|rule| match &rule.rule_type {
            CsilRuleType::TypeDef(t) => match t {
                CsilTypeExpression::Group(_) | CsilTypeExpression::Choice(_) => None,
                other => Some((rule.name.clone(), other.clone())),
            },
            _ => None,
        })
        .collect()
}

/// Follow transparent-alias references to the underlying type expression so a field or
/// value typed as a named alias (`StringInt64Map = {* text => int}`) is coded as its
/// target. Records/enums have a codec and are absent from `aliases`, so a reference to
/// one is returned unchanged for the `has_codec` arms to pick up.
fn resolve_alias<'a>(
    ty: &'a CsilTypeExpression,
    aliases: &'a HashMap<String, CsilTypeExpression>,
) -> &'a CsilTypeExpression {
    let mut cur = unwrap_constrained(ty);
    while let CsilTypeExpression::Reference(name) = cur {
        match aliases.get(name) {
            Some(next) => cur = unwrap_constrained(next),
            None => break,
        }
    }
    cur
}

/// Whether a union arm's encoder actually reads its captured switch value. A literal
/// arm encodes its own declared constant unconditionally (`emit_enc_literal` never
/// looks at the payload), and a `null` arm always writes CBOR null, so
/// `emit_union_codec` must not bind an unread capture for either — Zig's compiler
/// rejects an unused switch-capture as a hard error.
fn enc_arm_uses_capture(
    ty: &CsilTypeExpression,
    aliases: &HashMap<String, CsilTypeExpression>,
) -> bool {
    match resolve_alias(ty, aliases) {
        CsilTypeExpression::Literal(_) => false,
        CsilTypeExpression::Builtin(name) => !matches!(name.as_str(), "null" | "nil" | "undefined"),
        _ => true,
    }
}

/// Emit a statement that encodes the scalar/reference value `expr` of type `ty`.
fn emit_enc_value(
    out: &mut String,
    indent: &str,
    ty: &CsilTypeExpression,
    expr: &str,
    codec_names: &std::collections::HashSet<String>,
    aliases: &HashMap<String, CsilTypeExpression>,
    warnings: &mut Vec<GeneratorWarning>,
) {
    match unwrap_constrained(ty) {
        CsilTypeExpression::Builtin(name) => match name.as_str() {
            "int" | "nint" => out.push_str(&format!("{indent}try w_int(out, {expr});\n")),
            "uint" => out.push_str(&format!("{indent}try w_uint(out, {expr});\n")),
            "bool" | "true" | "false" => {
                out.push_str(&format!("{indent}try w_bool(out, {expr});\n"))
            }
            "float" | "float64" | "double" => {
                out.push_str(&format!("{indent}try w_f64(out, {expr});\n"))
            }
            "float16" | "float32" => out.push_str(&format!("{indent}try w_f32(out, {expr});\n")),
            "text" | "tstr" => out.push_str(&format!("{indent}try w_text(out, {expr});\n")),
            "bytes" | "bstr" => out.push_str(&format!("{indent}try w_bytes(out, {expr});\n")),
            "date" => out.push_str(&format!(
                "{indent}try w_tag(out, 1004);\n{indent}try w_text(out, try calendar_date({expr}));\n"
            )),
            "timestamp" => out.push_str(&format!(
                "{indent}try csil_w_timestamp(out, ({expr}).rfc3339);\n"
            )),
            "cddl_time" => out.push_str(&format!(
                "{indent}try csil_w_epoch(out, ({expr}).rfc3339);\n"
            )),
            "decimal" => out.push_str(&format!(
                "{indent}try w_tag(out, 4);\n{indent}try w_array_head(out, 2);\n\
                 {indent}try w_int(out, ({expr}).exponent);\n{indent}try w_int(out, ({expr}).mantissa);\n"
            )),
            // `any` passes its decoded CBOR value through unchanged.
            "any" => out.push_str(&format!("{indent}try w_value(out, {expr});\n")),
            "null" | "nil" | "undefined" => {
                out.push_str(&format!("{indent}try w_null(out);\n"))
            }
            other => {
                warnings.push(codec_warning(format!(
                    "zig codec: unsupported builtin `{other}` encoded as null"
                )));
                out.push_str(&format!("{indent}try w_null(out);\n"));
            }
        },
        // A fixed-shape tuple is a positional CBOR array; an absent optional element
        // is `null` held in place (the array keeps its fixed length).
        CsilTypeExpression::Tuple(group) => {
            out.push_str(&format!(
                "{indent}try w_array_head(out, {});\n",
                group.entries.len()
            ));
            for (i, entry) in group.entries.iter().enumerate() {
                let elem = format!("({expr})[{i}]");
                if matches!(entry.occurrence, Some(CsilOccurrence::Optional)) {
                    out.push_str(&format!("{indent}if ({elem}) |csil_e{i}| {{\n"));
                    emit_enc_value(
                        out,
                        &format!("{indent}    "),
                        &entry.value_type,
                        &format!("csil_e{i}"),
                        codec_names,
                        aliases,
                        warnings,
                    );
                    out.push_str(&format!(
                        "{indent}}} else {{\n{indent}    try w_null(out);\n{indent}}}\n"
                    ));
                } else {
                    emit_enc_value(
                        out,
                        indent,
                        &entry.value_type,
                        &elem,
                        codec_names,
                        aliases,
                        warnings,
                    );
                }
            }
        }
        CsilTypeExpression::Reference(name) if has_codec(name, codec_names) => {
            out.push_str(&format!("{indent}try enc_{name}(out, &({expr}));\n"))
        }
        // A reference to a transparent alias (`Uuid = text`) has no codec of its own;
        // encode it as its target. The named Zig type aliases the same underlying type
        // the scalar encoder expects, so the same `expr` flows through.
        CsilTypeExpression::Reference(name) if aliases.contains_key(name) => emit_enc_value(
            out,
            indent,
            resolve_alias(ty, aliases),
            expr,
            codec_names,
            aliases,
            warnings,
        ),
        CsilTypeExpression::Literal(value) => emit_enc_literal(out, indent, value, warnings),
        CsilTypeExpression::Reference(name) => {
            warnings.push(codec_warning(format!(
                "zig codec: `{name}` has no generated codec; encoded as null"
            )));
            out.push_str(&format!("{indent}try w_null(out);\n"));
        }
        // A `text / "a" / "b"` choice is just a text string on the wire.
        CsilTypeExpression::Choice(arms) if arms.iter().all(is_text_like) => {
            out.push_str(&format!("{indent}try w_text(out, {expr});\n"))
        }
        map @ CsilTypeExpression::Map { .. } => out.push_str(&format!(
            "{indent}try csil_enc_{}(out, &({expr}));\n",
            map_codec_stem(map)
        )),
        CsilTypeExpression::Array { element_type, .. } => {
            // Zig rejects a capture that shadows an outer one; the indent grows
            // with each nested loop, so it keeps the names apart.
            let item = format!("csil_it{}", indent.len());
            out.push_str(&format!(
                "{indent}try w_array_head(out, ({expr}).len);\n{indent}for ({expr}) |{item}| {{\n"
            ));
            emit_enc_value(
                out,
                &format!("{indent}    "),
                element_type,
                &item,
                codec_names,
                aliases,
                warnings,
            );
            out.push_str(&format!("{indent}}}\n"));
        }
        _ => {
            warnings.push(codec_warning(
                "zig codec: unrepresentable nested value encoded as null".to_string(),
            ));
            out.push_str(&format!("{indent}try w_null(out);\n"));
        }
    }
}

/// Emit a statement that decodes the scalar/reference value `src` (a `Value`) into
/// the lvalue `dst` of type `ty`.
// A buffer-writing emitter inherently carries positional context (sink, indent, the
// source/destination expressions) on top of the type and the two codec name sets, so
// it sits one over the lint's argument ceiling; bundling them would only obscure call
// sites that already pass each piece explicitly.
#[allow(clippy::too_many_arguments)]
fn emit_dec_value(
    out: &mut String,
    indent: &str,
    ty: &CsilTypeExpression,
    src: &str,
    dst: &str,
    codec_names: &std::collections::HashSet<String>,
    aliases: &HashMap<String, CsilTypeExpression>,
    warnings: &mut Vec<GeneratorWarning>,
) {
    match unwrap_constrained(ty) {
        CsilTypeExpression::Builtin(name) => match name.as_str() {
            "int" | "nint" => out.push_str(&format!("{indent}{dst} = try as_i64({src});\n")),
            "uint" => out.push_str(&format!("{indent}{dst} = try as_u64({src});\n")),
            "bool" | "true" | "false" => {
                out.push_str(&format!("{indent}{dst} = try as_bool({src});\n"))
            }
            "float" | "float64" | "double" => {
                out.push_str(&format!("{indent}{dst} = try as_f64({src});\n"))
            }
            "float16" | "float32" => {
                out.push_str(&format!("{indent}{dst} = @floatCast(try as_f64({src}));\n"))
            }
            "text" | "tstr" => out.push_str(&format!("{indent}{dst} = try as_text({src});\n")),
            "bytes" | "bstr" => out.push_str(&format!("{indent}{dst} = try as_bytes({src});\n")),
            "date" => out.push_str(&format!(
                "{indent}{dst} = try calendar_date(try as_tagged_text({src}, 1004));\n"
            )),
            "timestamp" | "cddl_time" => {
                let reader = if name == "timestamp" { "timestamp" } else { "epoch" };
                out.push_str(&format!(
                    "{indent}{{\n{indent}    const csil_ts = try csil_as_{reader}(alloc, {src});\n\
                     {indent}    {dst} = .{{ .rfc3339 = csil_ts.rfc3339, .epoch_seconds = csil_ts.epoch_seconds }};\n{indent}}}\n"
                ))
            }
            "decimal" => out.push_str(&format!(
                "{indent}{{\n{indent}    const csil_d = try as_decimal({src});\n\
                 {indent}    {dst} = .{{ .exponent = csil_d.exp, .mantissa = csil_d.mant }};\n{indent}}}\n"
            )),
            // `any` keeps the decoded CBOR value verbatim (it aliases the decode arena).
            "any" => out.push_str(&format!("{indent}{dst} = {src};\n")),
            // Checking the value also reads `src`, which Zig requires.
            "null" | "nil" | "undefined" => out.push_str(&format!(
                "{indent}if ({src} != .null) return error.WrongType;\n{indent}{dst} = null;\n"
            )),
            other => {
                warnings.push(codec_warning(format!(
                    "zig codec: unsupported builtin `{other}` left default on decode"
                )));
                out.push_str(&format!("{indent}_ = {src};\n"));
            }
        },
        // A fixed-shape tuple decodes positionally from a fixed-length CBOR array; an
        // optional slot reads `null` in place as the absent value.
        CsilTypeExpression::Tuple(group) => {
            let len = group.entries.len();
            out.push_str(&format!(
                "{indent}if ({src} != .array or {src}.array.len != {len}) return error.WrongType;\n"
            ));
            for (i, entry) in group.entries.iter().enumerate() {
                let elem_src = format!("{src}.array[{i}]");
                let elem_dst = format!("{dst}[{i}]");
                if matches!(entry.occurrence, Some(CsilOccurrence::Optional)) {
                    out.push_str(&format!("{indent}if ({elem_src} == .null) {{\n"));
                    out.push_str(&format!("{indent}    {elem_dst} = null;\n"));
                    out.push_str(&format!("{indent}}} else {{\n"));
                    emit_dec_value(
                        out,
                        &format!("{indent}    "),
                        &entry.value_type,
                        &elem_src,
                        &elem_dst,
                        codec_names,
                        aliases,
                        warnings,
                    );
                    out.push_str(&format!("{indent}}}\n"));
                } else {
                    emit_dec_value(
                        out,
                        indent,
                        &entry.value_type,
                        &elem_src,
                        &elem_dst,
                        codec_names,
                        aliases,
                        warnings,
                    );
                }
            }
        }
        CsilTypeExpression::Reference(name) if has_codec(name, codec_names) => {
            out.push_str(&format!("{indent}try dec_{name}(alloc, {src}, &({dst}));\n"))
        }
        // A reference to a transparent alias decodes as its target; the unnamed value
        // the scalar decoder yields is assignable to the named alias-typed lvalue.
        CsilTypeExpression::Reference(name) if aliases.contains_key(name) => emit_dec_value(
            out,
            indent,
            resolve_alias(ty, aliases),
            src,
            dst,
            codec_names,
            aliases,
            warnings,
        ),
        CsilTypeExpression::Literal(value) => {
            emit_dec_literal(out, indent, value, src, dst, warnings);
        }
        CsilTypeExpression::Reference(name) => {
            warnings.push(codec_warning(format!(
                "zig codec: `{name}` has no generated codec; left default on decode"
            )));
            out.push_str(&format!("{indent}_ = {src};\n"));
        }
        CsilTypeExpression::Choice(arms) if arms.iter().all(is_text_like) => {
            out.push_str(&format!("{indent}{dst} = try as_text({src});\n"))
        }
        map @ CsilTypeExpression::Map { .. } => out.push_str(&format!(
            "{indent}try csil_dec_{}(alloc, {src}, &({dst}));\n",
            map_codec_stem(map)
        )),
        CsilTypeExpression::Array { element_type, .. } => {
            let elem = map_zig_type(element_type, "types.");
            let (item, index) = (
                format!("csil_it{}", indent.len()),
                format!("csil_i{}", indent.len()),
            );
            out.push_str(&format!(
                "{indent}if ({src} != .array) return error.WrongType;\n\
                 {indent}{dst} = try alloc.alloc({elem}, {src}.array.len);\n\
                 {indent}for ({src}.array, 0..) |{item}, {index}| {{\n"
            ));
            emit_dec_value(
                out,
                &format!("{indent}    "),
                element_type,
                &item,
                &format!("{dst}[{index}]"),
                codec_names,
                aliases,
                warnings,
            );
            out.push_str(&format!("{indent}}}\n"));
        }
        _ => {
            warnings.push(codec_warning(
                "zig codec: unrepresentable nested value left default on decode".to_string(),
            ));
            out.push_str(&format!("{indent}_ = {src};\n"));
        }
    }
}

fn emit_enc_literal(
    out: &mut String,
    indent: &str,
    value: &CsilLiteralValue,
    warnings: &mut Vec<GeneratorWarning>,
) {
    match value {
        CsilLiteralValue::Integer(i) if *i >= 0 => {
            out.push_str(&format!("{indent}try w_uint(out, @as(u64, {i}));\n"));
        }
        CsilLiteralValue::Integer(i) => {
            out.push_str(&format!("{indent}try w_int(out, @as(i64, {i}));\n"));
        }
        CsilLiteralValue::Float(f) => {
            out.push_str(&format!("{indent}try w_f64(out, @as(f64, {f}));\n"));
        }
        CsilLiteralValue::Text(s) => {
            out.push_str(&format!(
                "{indent}try w_text(out, \"{}\");\n",
                zig_escape(s)
            ));
        }
        CsilLiteralValue::Bytes(bytes) => {
            let values = bytes
                .iter()
                .map(|b| format!("0x{b:02x}"))
                .collect::<Vec<_>>()
                .join(", ");
            out.push_str(&format!(
                "{indent}try w_bytes(out, &[_]u8{{ {values} }});\n"
            ));
        }
        CsilLiteralValue::Bool(b) => {
            out.push_str(&format!("{indent}try w_bool(out, {b});\n"));
        }
        CsilLiteralValue::Null => {
            out.push_str(&format!("{indent}try w_null(out);\n"));
        }
        CsilLiteralValue::Array(_) => {
            warnings.push(codec_warning(
                "zig codec: array literal encoded as null".to_string(),
            ));
            out.push_str(&format!("{indent}try w_null(out);\n"));
        }
    }
}

fn emit_dec_literal(
    out: &mut String,
    indent: &str,
    value: &CsilLiteralValue,
    src: &str,
    dst: &str,
    warnings: &mut Vec<GeneratorWarning>,
) {
    // Each arm below is >1 statement; zig fmt always expands a multi-statement block
    // onto its own lines (regardless of how short it is), so the emitter builds that
    // shape directly rather than emitting a packed one-liner zig fmt would rewrite.
    match value {
        CsilLiteralValue::Integer(i) if *i >= 0 => out.push_str(&format!(
            "{indent}{{\n\
             {indent}    const csil_lit = try as_u64({src});\n\
             {indent}    if (csil_lit != @as(u64, {i})) return error.WrongType;\n\
             {indent}    {dst} = @as(i64, {i});\n\
             {indent}}}\n"
        )),
        CsilLiteralValue::Integer(i) => out.push_str(&format!(
            "{indent}{{\n\
             {indent}    const csil_lit = try as_i64({src});\n\
             {indent}    if (csil_lit != @as(i64, {i})) return error.WrongType;\n\
             {indent}    {dst} = @as(i64, {i});\n\
             {indent}}}\n"
        )),
        CsilLiteralValue::Float(f) => out.push_str(&format!(
            "{indent}{{\n\
             {indent}    const csil_lit = try as_f64({src});\n\
             {indent}    if (csil_lit != @as(f64, {f})) return error.WrongType;\n\
             {indent}    {dst} = @as(f64, {f});\n\
             {indent}}}\n"
        )),
        CsilLiteralValue::Text(s) => out.push_str(&format!(
            "{indent}{{\n\
             {indent}    const csil_lit = try as_text({src});\n\
             {indent}    if (!std.mem.eql(u8, csil_lit, \"{}\")) return error.WrongType;\n\
             {indent}    {dst} = csil_lit;\n\
             {indent}}}\n",
            zig_escape(s)
        )),
        CsilLiteralValue::Bytes(bytes) => {
            let values = bytes
                .iter()
                .map(|b| format!("0x{b:02x}"))
                .collect::<Vec<_>>()
                .join(", ");
            out.push_str(&format!(
                "{indent}{{\n\
                 {indent}    const csil_lit = try as_bytes({src});\n\
                 {indent}    if (!std.mem.eql(u8, csil_lit, &[_]u8{{ {values} }})) return error.WrongType;\n\
                 {indent}    {dst} = csil_lit;\n\
                 {indent}}}\n"
            ));
        }
        CsilLiteralValue::Bool(b) => out.push_str(&format!(
            "{indent}{{\n\
             {indent}    const csil_lit = try as_bool({src});\n\
             {indent}    if (csil_lit != {b}) return error.WrongType;\n\
             {indent}    {dst} = {b};\n\
             {indent}}}\n"
        )),
        CsilLiteralValue::Null => {
            out.push_str(&format!(
                "{indent}if ({src} != .null) return error.WrongType;\n{indent}{dst} = null;\n"
            ));
        }
        CsilLiteralValue::Array(_) => {
            warnings.push(codec_warning(
                "zig codec: array literal left default on decode".to_string(),
            ));
            out.push_str(&format!("{indent}_ = {src};\n"));
        }
    }
}

/// A generation-time codec warning (an unsupported field shape degraded to a null).
fn codec_warning(message: String) -> GeneratorWarning {
    GeneratorWarning {
        level: WarningLevel::Warning,
        message,
        location: None,
        suggestion: None,
    }
}

/// Emit the encode of one record field (key + value), honoring optionality and the
/// slice/map expansion. `member` is the (possibly quoted) Zig field identifier.
fn emit_enc_field(
    out: &mut String,
    field: &CodecField,
    codec_names: &std::collections::HashSet<String>,
    aliases: &HashMap<String, CsilTypeExpression>,
    warnings: &mut Vec<GeneratorWarning>,
) {
    let member = zig_field_ident(&field.name);
    let key = zig_escape(&field.name);
    // Resolve transparent aliases so a field typed as a named map/array/scalar alias
    // is encoded through the same branch its inline form would take, not the stub.
    let base = resolve_alias(field.value_type, aliases);
    match base {
        CsilTypeExpression::Array { element_type, .. } => {
            if field.optional {
                out.push_str(&format!("    if (v.{member}) |csil_arr| {{\n"));
                out.push_str(&format!("        try w_text(out, \"{key}\");\n"));
                out.push_str("        try w_array_head(out, csil_arr.len);\n");
                out.push_str("        for (csil_arr) |csil_it| {\n");
                emit_enc_value(
                    out,
                    "            ",
                    element_type,
                    "csil_it",
                    codec_names,
                    aliases,
                    warnings,
                );
                out.push_str("        }\n    }\n");
            } else {
                out.push_str(&format!("    try w_text(out, \"{key}\");\n"));
                out.push_str(&format!("    try w_array_head(out, v.{member}.len);\n"));
                out.push_str(&format!("    for (v.{member}) |csil_it| {{\n"));
                emit_enc_value(
                    out,
                    "        ",
                    element_type,
                    "csil_it",
                    codec_names,
                    aliases,
                    warnings,
                );
                out.push_str("    }\n");
            }
        }
        _ => {
            if field.optional {
                out.push_str(&format!("    if (v.{member}) |csil_x| {{\n"));
                out.push_str(&format!("        try w_text(out, \"{key}\");\n"));
                emit_enc_value(
                    out,
                    "        ",
                    base,
                    "csil_x",
                    codec_names,
                    aliases,
                    warnings,
                );
                out.push_str("    }\n");
            } else {
                out.push_str(&format!("    try w_text(out, \"{key}\");\n"));
                emit_enc_value(
                    out,
                    "    ",
                    base,
                    &format!("v.{member}"),
                    codec_names,
                    aliases,
                    warnings,
                );
            }
        }
    }
}

/// Emit the decode of one record field into `out.<member>`, each wrapped in a block
/// so its locals (`csil_fv`, `csil_it`, `csil_kv`, …) never collide across fields.
fn emit_dec_field(
    out: &mut String,
    field: &CodecField,
    codec_names: &std::collections::HashSet<String>,
    aliases: &HashMap<String, CsilTypeExpression>,
    warnings: &mut Vec<GeneratorWarning>,
) {
    let member = zig_field_ident(&field.name);
    let key = zig_escape(&field.name);
    // Resolve transparent aliases so a field typed as a named map/array/scalar alias
    // is decoded through the same branch its inline form would take, not the stub.
    let base = resolve_alias(field.value_type, aliases);
    match base {
        CsilTypeExpression::Array { element_type, .. } => {
            let elem = map_zig_type(element_type, "types.");
            out.push_str("    {\n");
            if field.optional {
                out.push_str(&format!("        if (mget(m, \"{key}\")) |csil_fv| {{\n"));
                out.push_str("            if (csil_fv != .array) return error.WrongType;\n");
                out.push_str(&format!(
                    "            const csil_tmp = try alloc.alloc({elem}, csil_fv.array.len);\n"
                ));
                out.push_str("            for (csil_fv.array, 0..) |csil_it, csil_i| {\n");
                emit_dec_value(
                    out,
                    "                ",
                    element_type,
                    "csil_it",
                    "csil_tmp[csil_i]",
                    codec_names,
                    aliases,
                    warnings,
                );
                out.push_str("            }\n");
                out.push_str(&format!("            out.{member} = csil_tmp;\n"));
                out.push_str(&format!(
                    "        }} else {{\n            out.{member} = null;\n        }}\n    }}\n"
                ));
            } else {
                out.push_str(&format!(
                    "        const csil_fv = try csil_required_field(m, \"{key}\");\n"
                ));
                out.push_str("        if (csil_fv != .array) return error.WrongType;\n");
                out.push_str(&format!(
                    "        out.{member} = try alloc.alloc({elem}, csil_fv.array.len);\n"
                ));
                out.push_str("        for (csil_fv.array, 0..) |csil_it, csil_i| {\n");
                emit_dec_value(
                    out,
                    "            ",
                    element_type,
                    "csil_it",
                    &format!("out.{member}[csil_i]"),
                    codec_names,
                    aliases,
                    warnings,
                );
                out.push_str("        }\n    }\n");
            }
        }
        // A decoder that writes through a pointer needs the unwrapped type, so an
        // optional value decodes into a temporary first.
        CsilTypeExpression::Reference(_) | CsilTypeExpression::Map { .. }
            if field.optional
                && (matches!(base, CsilTypeExpression::Map { .. })
                    || matches!(base, CsilTypeExpression::Reference(name) if has_codec(name, codec_names))) =>
        {
            out.push_str("    {\n");
            out.push_str(&format!("        if (mget(m, \"{key}\")) |csil_fv| {{\n"));
            out.push_str(&format!(
                "            var csil_tmp: {} = undefined;\n",
                map_zig_type(base, "types.")
            ));
            emit_dec_value(
                out,
                "            ",
                base,
                "csil_fv",
                "csil_tmp",
                codec_names,
                aliases,
                warnings,
            );
            out.push_str(&format!("            out.{member} = csil_tmp;\n"));
            out.push_str(&format!(
                "        }} else {{\n            out.{member} = null;\n        }}\n    }}\n"
            ));
        }
        _ => {
            out.push_str("    {\n");
            if field.optional {
                out.push_str(&format!("        if (mget(m, \"{key}\")) |csil_fv| {{\n"));
                emit_dec_value(
                    out,
                    "            ",
                    base,
                    "csil_fv",
                    &format!("out.{member}"),
                    codec_names,
                    aliases,
                    warnings,
                );
                out.push_str(&format!(
                    "        }} else {{\n            out.{member} = null;\n        }}\n    }}\n"
                ));
            } else {
                out.push_str(&format!(
                    "        const csil_fv = try csil_required_field(m, \"{key}\");\n"
                ));
                emit_dec_value(
                    out,
                    "        ",
                    base,
                    "csil_fv",
                    &format!("out.{member}"),
                    codec_names,
                    aliases,
                    warnings,
                );
                out.push_str("    }\n");
            }
        }
    }
}

/// Emit the encode + decode functions for one record type.
fn emit_record_codec(
    out: &mut String,
    name: &str,
    group: &CsilGroupExpression,
    validate: bool,
    codec_names: &std::collections::HashSet<String>,
    aliases: &HashMap<String, CsilTypeExpression>,
    warnings: &mut Vec<GeneratorWarning>,
) {
    let fields = codec_fields(group);
    let required = fields.iter().filter(|f| !f.optional).count();
    let optionals: Vec<&CodecField> = fields.iter().filter(|f| f.optional).collect();
    // Zig rejects an unused parameter: `v` is unused only for a field-less record,
    // and `alloc` only when no field needs heap (an all-scalar record). Aliases are
    // resolved first so a named map/array alias field is recognized as heap-using.
    let dec_uses_alloc = fields.iter().any(|f| {
        let resolved = resolve_alias(f.value_type, aliases);
        matches!(
            resolved,
            CsilTypeExpression::Array { .. } | CsilTypeExpression::Map { .. }
        ) || matches!(resolved, CsilTypeExpression::Reference(n) if has_codec(n, codec_names))
            || dec_value_uses_alloc(f.value_type, codec_names, aliases)
    });

    out.push_str(&format!(
        "fn enc_{name}(out: *std.ArrayList(u8), v: *const types.{name}) CodecError!void {{\n"
    ));
    if fields.is_empty() {
        out.push_str("    _ = v;\n");
    }
    if group.compact {
        out.push_str(&format!("    try w_array_head(out, {});\n", fields.len()));
        for field in &fields {
            let member = zig_field_ident(&field.name);
            let place = format!("v.{member}");
            let ty = resolve_alias(field.value_type, aliases);
            if field.optional {
                out.push_str(&format!("    if ({place}) |csil_x| {{\n"));
            }
            emit_enc_value(
                out,
                if field.optional { "        " } else { "    " },
                ty,
                if field.optional { "csil_x" } else { &place },
                codec_names,
                aliases,
                warnings,
            );
            if field.optional {
                out.push_str("    } else {\n        try w_null(out);\n    }\n");
            }
        }
    } else {
        if optionals.is_empty() {
            out.push_str(&format!("    try w_map_head(out, {required});\n"));
        } else {
            out.push_str(&format!("    var csil_n: usize = {required};\n"));
            for field in &optionals {
                out.push_str(&format!(
                    "    if (v.{} != null) csil_n += 1;\n",
                    zig_field_ident(&field.name)
                ));
            }
            out.push_str("    try w_map_head(out, csil_n);\n");
        }
        for field in &fields {
            emit_enc_field(out, field, codec_names, aliases, warnings);
        }
    }
    out.push_str("}\n\n");

    out.push_str(&format!(
        "fn dec_{name}(alloc: std.mem.Allocator, m: Value, out: *types.{name}) CodecError!void {{\n"
    ));
    if !dec_uses_alloc {
        out.push_str("    _ = alloc;\n");
    }
    // A field-less record never populates `out`, and Zig rejects the unused
    // parameter; discard it the same way `alloc` is handled above.
    if fields.is_empty() {
        out.push_str("    _ = out;\n");
    }
    if group.compact {
        out.push_str(&format!(
            "    if (m != .array or m.array.len != {}) return error.WrongType;\n",
            fields.len()
        ));
        for (index, field) in fields.iter().enumerate() {
            let place = format!("out.{}", zig_field_ident(&field.name));
            let slot = format!("m.array[{index}]");
            let ty = resolve_alias(field.value_type, aliases);
            if field.optional {
                out.push_str(&format!("    if ({slot} == .null) {{\n        {place} = null;\n    }} else {{\n        var csil_tmp: {} = undefined;\n",map_zig_type(field.value_type,"types.")));
            } else {
                out.push_str("    {\n");
            }
            emit_dec_value(
                out,
                "        ",
                ty,
                &slot,
                if field.optional { "csil_tmp" } else { &place },
                codec_names,
                aliases,
                warnings,
            );
            if field.optional {
                out.push_str(&format!("        {place} = csil_tmp;\n"));
            }
            out.push_str("    }\n");
        }
    } else {
        out.push_str("    if (m != .map) return error.WrongType;\n");
        for field in &fields {
            emit_dec_field(out, field, codec_names, aliases, warnings);
        }
    }
    if validate && group.entries.iter().any(entry_has_check) {
        let mut predicate = String::new();
        emit_validate_fn(&mut predicate, name, group, aliases);
        if !predicate.is_empty() {
            out.push_str(&format!("    if (!@import(\"validation.gen.zig\").validate_{}(out)) return error.Validation;\n",to_snake(name)));
        }
    }
    out.push_str("}\n\n");
}

/// Emit the encode + decode for an enum type. The wire form is the variant's
/// original literal text, mapped through the generated `wire_name` on encode and an
/// explicit table on decode.
fn emit_enum_codec(out: &mut String, name: &str, variants: &[String]) {
    out.push_str(&format!(
        "fn enc_{name}(out: *std.ArrayList(u8), v: *const types.{name}) CodecError!void {{\n"
    ));
    out.push_str("    try w_text(out, v.wire_name());\n}\n\n");
    out.push_str(&format!(
        "fn dec_{name}(alloc: std.mem.Allocator, src: Value, out: *types.{name}) CodecError!void {{\n"
    ));
    out.push_str("    _ = alloc;\n");
    out.push_str("    const csil_s = try as_text(src);\n");
    for (variant, member) in variants.iter().zip(text_enum_members(variants)) {
        out.push_str(&format!(
            "    if (std.mem.eql(u8, csil_s, \"{}\")) {{\n        out.* = .{member};\n        return;\n    }}\n",
            zig_escape(variant),
        ));
    }
    out.push_str("    return error.WrongType;\n}\n\n");
}

/// Emit the encode + decode for an int-enum type. The wire form is the bare backing
/// integer (the enum's own discriminant); `intToEnum` rejects an unknown value.
fn emit_int_enum_codec(out: &mut String, name: &str) {
    out.push_str(&format!(
        "fn enc_{name}(out: *std.ArrayList(u8), v: *const types.{name}) CodecError!void {{\n"
    ));
    out.push_str("    try w_int(out, @intFromEnum(v.*));\n}\n\n");
    out.push_str(&format!(
        "fn dec_{name}(alloc: std.mem.Allocator, src: Value, out: *types.{name}) CodecError!void {{\n"
    ));
    out.push_str("    _ = alloc;\n");
    out.push_str(&format!(
        "    out.* = std.meta.intToEnum(types.{name}, try as_i64(src)) catch return error.WrongType;\n}}\n\n"
    ));
}

/// A boolean expression (referencing a local `src: Value`), true when the decoded
/// wire value equals `lit`'s own canonical CBOR form — matched directly against
/// the `Value` union's tag and payload rather than through the fallible `as_*`
/// accessors (`as_text`/`as_i64`/...), which hard-error on a type mismatch
/// instead of reporting "not this arm" so the next literal in the vocabulary can
/// still be tried. `None` for a literal kind this codec cannot represent (an
/// array literal never reaches a real CSIL choice arm, but `CsilLiteralValue` is
/// exhaustively matched here for compiler-enforced completeness); the caller
/// warns and treats it as never-matching.
fn mixed_literal_match_expr(lit: &CsilLiteralValue) -> Option<String> {
    Some(match lit {
        CsilLiteralValue::Integer(i) if *i >= 0 => {
            format!("src == .uint and src.uint == @as(u64, {i})")
        }
        CsilLiteralValue::Integer(i) => format!("src == .int and src.int == @as(i64, {i})"),
        CsilLiteralValue::Float(f) => format!("src == .float and src.float == @as(f64, {f})"),
        CsilLiteralValue::Text(s) => format!(
            "src == .text and std.mem.eql(u8, src.text, \"{}\")",
            zig_escape(s)
        ),
        CsilLiteralValue::Bool(b) => format!("src == .boolean and src.boolean == {b}"),
        CsilLiteralValue::Bytes(bytes) => {
            let values = bytes
                .iter()
                .map(|b| format!("0x{b:02x}"))
                .collect::<Vec<_>>()
                .join(", ");
            format!("src == .bytes and std.mem.eql(u8, src.bytes, &[_]u8{{ {values} }})")
        }
        CsilLiteralValue::Null => "src == .null".to_string(),
        CsilLiteralValue::Array(_) => return None,
    })
}

/// Emit the encode + decode for a `MixedEnum`: no `[index, value]` wrapper — every
/// member IS a literal, so the bare literal is already self-discriminating on the
/// wire, exactly like `emit_enum_codec`/`emit_int_enum_codec` — but unlike those
/// two, no single uniform accessor spans every member's kind. Encode switches on
/// the enum tag straight to `emit_enc_literal` for that member's own literal (the
/// same per-arm literal dispatch `emit_union_codec` uses for a literal arm, just
/// with no discriminant prefix or captured payload — a `MixedEnum` member carries
/// neither). Decode reads the wire value once and membership-matches it, in
/// declaration order, against every literal via `mixed_literal_match_expr`,
/// rejecting anything outside the declared vocabulary on the way out — the "not
/// merely a same-kind runtime check" half of the shared Enum contract
/// (`csilgen_common::choice`) that a naive uniform-type decoder would miss.
fn emit_mixed_enum_codec(
    out: &mut String,
    name: &str,
    literals: &[CsilLiteralValue],
    warnings: &mut Vec<GeneratorWarning>,
) {
    let names = mixed_enum_member_names(literals);
    out.push_str(&format!(
        "fn enc_{name}(out: *std.ArrayList(u8), v: *const types.{name}) CodecError!void {{\n"
    ));
    out.push_str("    switch (v.*) {\n");
    for (member, lit) in names.iter().zip(literals) {
        out.push_str(&format!("        .{member} => {{\n"));
        emit_enc_literal(out, "            ", lit, warnings);
        out.push_str("        },\n");
    }
    out.push_str("    }\n}\n\n");

    out.push_str(&format!(
        "fn dec_{name}(alloc: std.mem.Allocator, src: Value, out: *types.{name}) CodecError!void {{\n"
    ));
    out.push_str("    _ = alloc;\n");
    for (member, lit) in names.iter().zip(literals) {
        match mixed_literal_match_expr(lit) {
            Some(cond) => out.push_str(&format!(
                "    if ({cond}) {{\n        out.* = .{member};\n        return;\n    }}\n"
            )),
            None => warnings.push(codec_warning(
                "zig codec: array literal in mixed enum never matches on decode".to_string(),
            )),
        }
    }
    out.push_str("    return error.WrongType;\n}\n\n");
}

/// Emit the encode + decode for a tagged-sum union. The wire form is a 2-element CBOR
/// array `[variant_index, value]`: the 0-based declaration ordinal then that arm's own
/// CBOR. Decode reads the index and dispatches to that arm's decoder.
fn emit_union_codec(
    out: &mut String,
    name: &str,
    arms: &[CsilTypeExpression],
    codec_names: &std::collections::HashSet<String>,
    aliases: &HashMap<String, CsilTypeExpression>,
    warnings: &mut Vec<GeneratorWarning>,
) {
    out.push_str(&format!(
        "fn enc_{name}(out: *std.ArrayList(u8), v: *const types.{name}) CodecError!void {{\n"
    ));
    out.push_str("    try w_array_head(out, 2);\n");
    out.push_str("    switch (v.*) {\n");
    for (i, arm) in arms.iter().enumerate() {
        let tag = zig_field_ident(&to_snake(&arm_name(arm, i)));
        // A literal arm's encoder writes its declared constant regardless of the
        // captured payload (see `emit_enc_literal`), so the capture would go unread;
        // Zig rejects an unused switch-capture, so discard it (`|_|`) for that arm.
        if enc_arm_uses_capture(arm, aliases) {
            out.push_str(&format!("        .{tag} => |csil_x| {{\n"));
        } else {
            out.push_str(&format!("        .{tag} => {{\n"));
        }
        out.push_str(&format!("            try w_uint(out, {i});\n"));
        emit_enc_value(
            out,
            "            ",
            arm,
            "csil_x",
            codec_names,
            aliases,
            warnings,
        );
        out.push_str("        },\n");
    }
    out.push_str("    }\n}\n\n");

    out.push_str(&format!(
        "fn dec_{name}(alloc: std.mem.Allocator, src: Value, out: *types.{name}) CodecError!void {{\n"
    ));
    if !arms
        .iter()
        .any(|a| dec_value_uses_alloc(a, codec_names, aliases))
    {
        out.push_str("    _ = alloc;\n");
    }
    out.push_str("    if (src != .array or src.array.len != 2) return error.WrongType;\n");
    out.push_str("    const csil_idx = try as_u64(src.array[0]);\n");
    out.push_str("    switch (csil_idx) {\n");
    for (i, arm) in arms.iter().enumerate() {
        let tag = zig_field_ident(&to_snake(&arm_name(arm, i)));
        out.push_str(&format!("        {i} => {{\n"));
        out.push_str(&format!(
            "            var csil_tmp: {} = undefined;\n",
            map_zig_type(arm, "types.")
        ));
        emit_dec_value(
            out,
            "            ",
            arm,
            "src.array[1]",
            "csil_tmp",
            codec_names,
            aliases,
            warnings,
        );
        out.push_str(&format!("            out.* = .{{ .{tag} = csil_tmp }};\n"));
        out.push_str("        },\n");
    }
    out.push_str("        else => return error.WrongType,\n");
    out.push_str("    }\n}\n\n");
}

/// Whether decoding a value of this type needs the allocator (a referenced codec, an
/// array, or a map allocates; scalars do not). Used to decide whether a generated
/// decoder must `_ = alloc` to satisfy Zig's unused-parameter check.
fn dec_value_uses_alloc(
    ty: &CsilTypeExpression,
    codec_names: &std::collections::HashSet<String>,
    aliases: &HashMap<String, CsilTypeExpression>,
) -> bool {
    match resolve_alias(ty, aliases) {
        CsilTypeExpression::Reference(n) => has_codec(n, codec_names),
        CsilTypeExpression::Array { .. } | CsilTypeExpression::Map { .. } => true,
        // Normalizing a non-canonical timestamp copies its text into the allocator,
        // and an epoch value always needs its text written there.
        CsilTypeExpression::Builtin(n) => n == "timestamp" || n == "cddl_time",
        CsilTypeExpression::Tuple(g) => g
            .entries
            .iter()
            .any(|e| dec_value_uses_alloc(&e.value_type, codec_names, aliases)),
        _ => false,
    }
}

fn generate_codec(
    input: &WasmGeneratorInput,
    config: &ZigConfig,
    warnings: &mut Vec<GeneratorWarning>,
) -> Option<String> {
    let typed: Vec<(&str, TypeKind)> = input
        .csil_spec
        .rules
        .iter()
        .filter_map(|r| classify_rule(&r.rule_type).map(|k| (r.name.as_str(), k)))
        .collect();
    let codec_names: std::collections::HashSet<String> = typed
        .iter()
        .filter(|(_, k)| {
            matches!(
                k,
                TypeKind::Struct(_)
                    | TypeKind::Enum(_)
                    | TypeKind::IntEnum(_)
                    | TypeKind::MixedEnum(_)
                    | TypeKind::Union(_)
            )
        })
        .map(|(n, _)| n.to_string())
        .collect();
    // `types.gen.zig` takes `CsilValue` from the codec file, so `any` needs it too.
    if codec_names.is_empty()
        && unary_operations(input).next().is_none()
        && !spec_uses_builtin(input, "any")
    {
        return None;
    }
    let aliases = codec_aliases(input);

    let mut bodies = String::new();
    let mut public = String::new();
    for (name, kind) in &typed {
        match kind {
            TypeKind::Struct(group) => emit_record_codec(
                &mut bodies,
                name,
                group,
                config.generate_validation,
                &codec_names,
                &aliases,
                warnings,
            ),
            TypeKind::Enum(labels) => {
                if input
                    .csil_spec
                    .rules
                    .iter()
                    .find(|r| r.name == *name)
                    .and_then(csilgen_common::rule_enum_numbers)
                    .is_some()
                {
                    emit_int_enum_codec(&mut bodies, name);
                } else {
                    emit_enum_codec(&mut bodies, name, labels);
                }
            }
            TypeKind::IntEnum(_) => emit_int_enum_codec(&mut bodies, name),
            TypeKind::MixedEnum(literals) => {
                emit_mixed_enum_codec(&mut bodies, name, literals, warnings)
            }
            TypeKind::Union(arms) => {
                emit_union_codec(&mut bodies, name, arms, &codec_names, &aliases, warnings)
            }
            _ => continue,
        }
        // Public, ergonomic per-type wrappers: encode to a caller-freed slice; decode
        // into a typed value whose strings/slices live in the caller's allocator (use
        // an arena and free everything in one shot).
        public.push_str(&format!(
            "/// Encode a {name} to CBOR. The returned slice is owned by the caller\n\
             /// (free it with alloc.free).\n"
        ));
        public.push_str(&format!(
            "pub fn encode_{name}(alloc: std.mem.Allocator, v: *const types.{name}) CodecError![]u8 {{\n\
             \x20   var out = std.ArrayList(u8).init(alloc);\n\
             \x20   errdefer out.deinit();\n\
             \x20   try enc_{name}(&out, v);\n\
             \x20   return out.toOwnedSlice();\n}}\n\n"
        ));
        public.push_str(&format!(
            "/// Decode CBOR into a {name}. Every string/slice/map inside `out` is\n\
             /// allocated from `alloc`; pass an arena and free it all at once.\n"
        ));
        public.push_str(&format!(
            "pub fn decode_{name}(alloc: std.mem.Allocator, bytes: []const u8, out: *types.{name}) CodecError!void {{\n\
             \x20   const root = try decode(alloc, bytes);\n\
             \x20   try dec_{name}(alloc, root, out);\n}}\n\n"
        ));
    }

    for map in spec_maps(&input.csil_spec) {
        emit_map_codec(&mut bodies, &map, &codec_names, &aliases, warnings);
    }

    let mut content = String::new();
    file_header(
        &mut content,
        "Generated CBOR (de)serializers for the CSIL value types.",
    );
    content.push_str("const std = @import(\"std\");\n");
    content.push_str("const types = @import(\"types.gen.zig\");\n\n");
    let _ = config;
    content.push_str(CSIL_CODEC_RUNTIME_ZIG);
    content.push('\n');
    content.push_str(&bodies);
    content.push_str(&public);
    if input.csil_spec.rpc_operations().next().is_some() {
        content.push_str("pub const RpcReply = struct { variant: []const u8, payload: []u8 };\n\n");
    }
    // An op boundary that is not a codec'd named type (a bare scalar, a scalar
    // alias, a `null` reply) has no `encode_<T>`/`decode_<T>` of its own, so each op
    // gets a per-op pair the client calls instead.
    for (service, op) in unary_operations(input) {
        let reply = rpc_reply_type(service, &op.name);
        if op_emits_request_codec(&input.csil_spec, op) {
            emit_boundary_encoder(
                &mut content,
                &format!("{reply}Request"),
                &op.input_type,
                &codec_names,
                &aliases,
                warnings,
            );
        }
        let success = success_type(op.success_output());
        if op_emits_response_codec(&input.csil_spec, op) {
            emit_boundary_encoder(
                &mut content,
                &format!("{reply}Response"),
                &success,
                &codec_names,
                &aliases,
                warnings,
            );
            emit_boundary_decoder(
                &mut content,
                &format!("{reply}Response"),
                &success,
                &codec_names,
                &aliases,
                warnings,
            );
        }
    }
    for (service, op, arms) in input.csil_spec.rpc_operations() {
        let reply = rpc_reply_type(service, &op.name);
        content.push_str(&format!("pub fn encode_{reply}(alloc: std.mem.Allocator, value: types.{reply}) CodecError!RpcReply {{\n    var buf = std.ArrayList(u8).init(alloc);\n    errdefer buf.deinit();\n    const out = &buf;\n    switch (value) {{\n"));
        for arm in arms {
            let ident = arm.rpc_variant_name().unwrap();
            let wire = input.csil_spec.declared_name(ident);
            let tag = zig_field_ident(&to_snake(ident));
            let capture = if enc_arm_uses_capture(arm, &aliases) {
                "|v| "
            } else {
                ""
            };
            content.push_str(&format!("        .{tag} => {capture}{{\n"));
            emit_enc_value(
                &mut content,
                "            ",
                arm,
                "v",
                &codec_names,
                &aliases,
                warnings,
            );
            content.push_str(&format!("            return .{{ .variant = \"{wire}\", .payload = try buf.toOwnedSlice() }};\n        }},\n"));
        }
        content.push_str("    }\n}\n\n");
        content.push_str(&format!("pub fn decode_{reply}(alloc: std.mem.Allocator, variant: ?[]const u8, payload: []const u8, out: *types.{reply}) CodecError!void {{\n    const name = variant orelse return error.WrongType;\n    const src = try decode(alloc, payload);\n"));
        for arm in arms {
            let ident = arm.rpc_variant_name().unwrap();
            let wire = input.csil_spec.declared_name(ident);
            let tag = zig_field_ident(&to_snake(ident));
            let ty = map_zig_type(arm, "types.");
            content.push_str(&format!(
                "    if (std.mem.eql(u8, name, \"{wire}\")) {{\n        var v: {ty} = undefined;\n"
            ));
            emit_dec_value(
                &mut content,
                "        ",
                arm,
                "src",
                "v",
                &codec_names,
                &aliases,
                warnings,
            );
            content.push_str(&format!(
                "        out.* = .{{ .{tag} = v }};\n        return;\n    }}\n"
            ));
        }
        content.push_str("    return error.WrongType;\n}\n\n");
    }
    Some(content)
}

/// Whether an op boundary type has its own `encode_<T>`/`decode_<T>`: a reference
/// to a record, enum or union. A reference that resolves to no rule is assumed to
/// be one, so a client generated from a partial spec still names the type's codec.
fn boundary_has_named_codec(spec: &CsilSpecSerialized, ty: &CsilTypeExpression) -> bool {
    let CsilTypeExpression::Reference(name) = unwrap_constrained(ty) else {
        return false;
    };
    match spec.rules.iter().find(|rule| &rule.name == name) {
        None => true,
        Some(rule) => matches!(
            classify_rule(&rule.rule_type),
            Some(
                TypeKind::Struct(_)
                    | TypeKind::Enum(_)
                    | TypeKind::IntEnum(_)
                    | TypeKind::MixedEnum(_)
                    | TypeKind::Union(_)
            )
        ),
    }
}

/// Every unidirectional (request/response) operation, with its service name.
fn unary_operations(
    input: &WasmGeneratorInput,
) -> impl Iterator<Item = (&str, &csilgen_common::CsilServiceOperation)> {
    spec_unary_operations(&input.csil_spec)
}

/// Emit `pub fn encode_<name>` for an op boundary value of type `ty`.
fn emit_boundary_encoder(
    content: &mut String,
    name: &str,
    ty: &CsilTypeExpression,
    codec_names: &std::collections::HashSet<String>,
    aliases: &HashMap<String, CsilTypeExpression>,
    warnings: &mut Vec<GeneratorWarning>,
) {
    let zig_ty = map_zig_type(ty, "types.");
    // A `null` boundary writes a constant, so its value parameter goes unread.
    let param = if op_input_is_null(ty) { "_" } else { "req" };
    content.push_str(&format!("pub fn encode_{name}(alloc: std.mem.Allocator, {param}: *const {zig_ty}) CodecError![]u8 {{\n    var buf = std.ArrayList(u8).init(alloc);\n    errdefer buf.deinit();\n    const out = &buf;\n"));
    emit_enc_value(content, "    ", ty, "req.*", codec_names, aliases, warnings);
    content.push_str("    return buf.toOwnedSlice();\n}\n\n");
}

/// Emit `pub fn decode_<name>` for an op boundary value of type `ty`.
fn emit_boundary_decoder(
    content: &mut String,
    name: &str,
    ty: &CsilTypeExpression,
    codec_names: &std::collections::HashSet<String>,
    aliases: &HashMap<String, CsilTypeExpression>,
    warnings: &mut Vec<GeneratorWarning>,
) {
    let zig_ty = map_zig_type(ty, "types.");
    content.push_str(&format!("pub fn decode_{name}(alloc: std.mem.Allocator, bytes: []const u8, out: *{zig_ty}) CodecError!void {{\n    const src = try decode(alloc, bytes);\n"));
    // The `null` value decoder never reads `src`, and only a CBOR null is valid.
    if op_input_is_null(ty) {
        content.push_str("    if (src != .null) return error.WrongType;\n");
    }
    emit_dec_value(
        content,
        "    ",
        ty,
        "src",
        "out.*",
        codec_names,
        aliases,
        warnings,
    );
    content.push_str("}\n\n");
}

// ---- client ---------------------------------------------------------------

/// The carrier seam every generated call delegates to: the host implements `call`,
/// performing the raw byte round-trip for `(service, op)`. The generated client
/// owns serialization (it encodes the typed request and decodes the typed
/// response); the carrier only moves bytes, exactly as in the other languages. The
/// carrier allocates the response with the passed allocator so the client frees it.
const CLIENT_PRELUDE_ZIG: &str = "\
/// CsilgenTransport is the caller-supplied byte carrier: it performs the call named
/// by (service, op) with the already-encoded req bytes (CBOR over HTTP, say) and
/// returns the response bytes, allocated with `alloc` so the generated client frees
/// them. The generator owns serialization; the carrier only moves bytes.
pub const WireReply = struct { variant: ?[]u8, payload: []u8 };

pub const CsilgenTransport = struct {
    call_reply: ?*const fn (*anyopaque, std.mem.Allocator, []const u8, []const u8, []const u8) anyerror!WireReply = null,
    ptr: *anyopaque,
    call: *const fn (ptr: *anyopaque, alloc: std.mem.Allocator, service: []const u8, op: []const u8, req: []const u8) anyerror![]u8,
};
";

fn generate_client(input: &WasmGeneratorInput) -> Option<String> {
    let mut body = String::new();
    let mut emitted = false;
    for rule in &input.csil_spec.rules {
        if let CsilRuleType::ServiceDef(service) = &rule.rule_type {
            emit_client_struct(&mut body, &rule.name, service, input);
            emitted = true;
        }
    }
    if !emitted {
        return None;
    }
    let mut content = String::new();
    file_header(&mut content, "Generated typed RPC client call-sites.");
    content.push_str("const std = @import(\"std\");\n");
    content.push_str("const types = @import(\"types.gen.zig\");\n");
    content.push_str("const codec = @import(\"codec.gen.zig\");\n\n");
    content.push_str(CLIENT_PRELUDE_ZIG);
    content.push('\n');
    content.push_str(&body);
    Some(content)
}

fn emit_client_struct(
    content: &mut String,
    name: &str,
    service: &CsilServiceDefinition,
    input: &WasmGeneratorInput,
) {
    let base = service_base(name);
    let client = format!("{base}Client");
    let wire_service = input.csil_spec.declared_name(name);
    content.push_str(&format!(
        "/// {client} is a typed client for the {name} service over a CsilgenTransport.\n"
    ));
    content.push_str(&format!("pub const {client} = struct {{\n"));
    content.push_str("    transport: CsilgenTransport,\n\n");
    content.push_str(&format!(
        "    pub fn init(transport: CsilgenTransport) {client} {{\n"
    ));
    content.push_str("        return .{ .transport = transport };\n");
    content.push_str("    }\n");
    for op in &service.operations {
        // Only unary request/response ops belong on the RPC client; channel ops
        // ride the router surface the server target emits.
        if !matches!(op.direction, CsilServiceDirection::Unidirectional) {
            content.push_str(&format!(
                "\n    // channel operation {} is not part of the RPC client\n",
                op.name
            ));
            continue;
        }
        let method = zig_ident(&to_snake(&op.name));
        let wire_op = &op.name;
        let resp_type = if op.rpc_reply_arms().is_some() {
            format!("types.{}", rpc_reply_type(name, &op.name))
        } else {
            map_zig_type(op.success_output(), "types.")
        };
        let has_input = !op_input_is_null(&op.input_type);
        let req_type = map_zig_type(&op.input_type, "types.");
        let is_codec_type =
            |ty: &CsilTypeExpression| boundary_has_named_codec(&input.csil_spec, ty);
        // A boundary that is not a codec'd named type uses the per-op pair that
        // `generate_codec` emits for it.
        let req_codec = if is_codec_type(&op.input_type) {
            type_codec_name(&op.input_type)
        } else {
            format!("{}Request", rpc_reply_type(name, wire_op))
        };
        let success = success_type(op.success_output());
        let resp_codec = if is_codec_type(&success) {
            type_codec_name(&success)
        } else {
            format!("{}Response", rpc_reply_type(name, wire_op))
        };

        content.push_str(&format!(
            "\n    /// Invoke {wire_service}/{wire_op} with a typed request, returning the decoded\n\
             \x20   /// typed response. Everything in `out` is allocated from `alloc`; pass an arena\n\
             \x20   /// and free it once when done.\n"
        ));
        if has_input {
            content.push_str(&format!(
                "    pub fn {method}(self: {client}, alloc: std.mem.Allocator, req: *const {req_type}, out: *{resp_type}) anyerror!void {{\n"
            ));
            content.push_str(&format!(
                "        const csil_reqb = try codec.encode_{req_codec}(alloc, req);\n"
            ));
            content.push_str("        defer alloc.free(csil_reqb);\n");
        } else {
            content.push_str(&format!(
                "    pub fn {method}(self: {client}, alloc: std.mem.Allocator, out: *{resp_type}) anyerror!void {{\n"
            ));
            content.push_str("        const csil_reqb: []const u8 = &.{};\n");
        }
        if op.rpc_reply_arms().is_some() {
            let reply = rpc_reply_type(name, wire_op);
            content.push_str(&format!("        const call = self.transport.call_reply orelse return error.MissingRpcReplyCarrier;\n        const reply = try call(self.transport.ptr, alloc, \"{wire_service}\", \"{wire_op}\", csil_reqb);\n        defer if (reply.variant) |variant| alloc.free(variant);\n        defer alloc.free(reply.payload);\n        try codec.decode_{reply}(alloc, reply.variant, reply.payload, out);\n    }}\n"));
            continue;
        }
        content.push_str(&format!(
            "        const csil_respb = try self.transport.call(self.transport.ptr, alloc, \"{wire_service}\", \"{wire_op}\", csil_reqb);\n"
        ));
        content.push_str("        defer alloc.free(csil_respb);\n");
        content.push_str(&format!(
            "        try codec.decode_{resp_codec}(alloc, csil_respb, out);\n"
        ));
        content.push_str("    }\n");
    }
    content.push_str("};\n\n");
}

/// The codec base name for an operation input/output type reference.
fn type_codec_name(type_expr: &CsilTypeExpression) -> String {
    match unwrap_constrained(type_expr) {
        CsilTypeExpression::Reference(name) => name.clone(),
        CsilTypeExpression::Builtin(name) => name.clone(),
        _ => "void".to_string(),
    }
}

// ---- server ---------------------------------------------------------------

fn generate_server(
    input: &WasmGeneratorInput,
    _warnings: &mut [GeneratorWarning],
) -> Option<String> {
    let mut body = String::new();
    let mut emitted = false;
    for rule in &input.csil_spec.rules {
        if let CsilRuleType::ServiceDef(service) = &rule.rule_type {
            emit_handlers_struct(&mut body, &rule.name, service);
            emit_wire_ids(&mut body, &rule.name, service);
            if service_has_channel_ops(service) {
                emit_channel_router(&mut body, &rule.name, service);
                emit_channel_router_compact(&mut body, &rule.name, service);
                emit_push_encoders(&mut body, &rule.name, service);
            }
            emitted = true;
        }
    }
    if !emitted {
        return None;
    }
    let mut content = String::new();
    file_header(
        &mut content,
        "Generated service handler structs and routers.",
    );
    content.push_str("const std = @import(\"std\");\n");
    content.push_str("const types = @import(\"types.gen.zig\");\n\n");
    // The codec is consumer-supplied so the runtime never owns serialization.
    content.push_str(
        "/// CsilgenCodec is the consumer-supplied (de)serialization layer for channel\n\
         /// messages. The generator is codec-agnostic; the implementer wires this to\n\
         /// CBOR, JSON, or whatever its protocol expects. decode writes into out.\n\
         pub const CsilgenCodec = struct {\n\
         \x20   ptr: *anyopaque,\n\
         \x20   decode: *const fn (ptr: *anyopaque, data: []const u8, out: *anyopaque) anyerror!void,\n\
         \x20   encode: *const fn (ptr: *anyopaque, value: *const anyopaque) anyerror![]u8,\n\
         };\n\n",
    );
    content.push_str(&body);
    Some(content)
}

fn rpc_reply_type(service: &str, method: &str) -> String {
    format!("{}{}Reply", simple_pascal(service), simple_pascal(method))
}

fn emit_handlers_struct(content: &mut String, name: &str, service: &CsilServiceDefinition) {
    let base = service_base(name);
    content.push_str(&format!(
        "/// {base}Handlers is the host's implementation of the {name} service.\n"
    ));
    content.push_str(&format!("pub const {base}Handlers = struct {{\n"));
    for op in &service.operations {
        let method = zig_field_ident(&to_snake(&op.name));
        match op.direction {
            CsilServiceDirection::Unidirectional => {
                let out_type = if op.rpc_reply_arms().is_some() {
                    format!("types.{}", rpc_reply_type(name, &op.name))
                } else {
                    map_zig_type(op.success_output(), "types.")
                };
                if op_input_is_null(&op.input_type) {
                    content.push_str(&format!(
                        "    {method}: *const fn (ctx: *anyopaque, resp: *{out_type}) anyerror!void,\n"
                    ));
                } else {
                    let in_type = map_zig_type(&op.input_type, "types.");
                    content.push_str(&format!(
                        "    {method}: *const fn (ctx: *anyopaque, req: *const {in_type}, resp: *{out_type}) anyerror!void,\n"
                    ));
                }
            }
            CsilServiceDirection::Bidirectional | CsilServiceDirection::OneWay => {
                let in_type = map_zig_type(&op.input_type, "types.");
                // Fire-and-forget inbound: the router decodes and dispatches here.
                content.push_str(&format!(
                    "    {method}: *const fn (ctx: *anyopaque, msg: *const {in_type}) anyerror!void,\n"
                ));
            }
            CsilServiceDirection::Reverse => {
                // Server pushes only; no inbound method on the server side.
            }
        }
    }
    content.push_str("};\n\n");
}

/// Emit `pub const` wire-id ordinals exposing the `@wire-id(N)` values. Purely
/// additive: emits nothing unless the service carries a wire-id, keeping
/// wire-id-free output byte-identical.
fn emit_wire_ids(content: &mut String, name: &str, service: &CsilServiceDefinition) {
    let Some(service_id) = service.wire_id else {
        return;
    };
    let prefix = to_snake(&service_base(name));
    content.push_str(&format!(
        "/// Wire-id ordinals for the {name} service (transport compact profiles).\n"
    ));
    content.push_str(&format!(
        "pub const {prefix}_service_wire_id: u64 = {service_id};\n"
    ));
    for op in &service.operations {
        if let Some(op_id) = op.wire_id {
            // The op_ infix keeps op ordinals distinct from the service ordinal.
            content.push_str(&format!(
                "pub const {prefix}_op_{}_wire_id: u64 = {op_id};\n",
                to_snake(&op.name)
            ));
        }
    }
    content.push('\n');
}

fn emit_channel_router(content: &mut String, name: &str, service: &CsilServiceDefinition) {
    let base = service_base(name);
    let prefix = to_snake(&base);
    content.push_str(&format!(
        "/// route_{prefix}_channel decodes one inbound channel frame and dispatches to\n\
         /// the matching {name} method by wire op name.\n"
    ));
    content.push_str(&format!(
        "pub fn route_{prefix}_channel(h: *const {base}Handlers, ctx: *anyopaque, codec: CsilgenCodec, method: []const u8, data: []const u8) anyerror!void {{\n"
    ));
    for op in &service.operations {
        if !matches!(
            op.direction,
            CsilServiceDirection::Bidirectional | CsilServiceDirection::OneWay
        ) {
            continue;
        }
        let method = zig_field_ident(&to_snake(&op.name));
        let wire_op = &op.name;
        let in_type = map_zig_type(&op.input_type, "types.");
        content.push_str(&format!(
            "    if (std.mem.eql(u8, method, \"{wire_op}\")) {{\n"
        ));
        content.push_str(&format!("        var msg: {in_type} = undefined;\n"));
        content.push_str("        try codec.decode(codec.ptr, data, @ptrCast(&msg));\n");
        content.push_str(&format!("        return h.{method}(ctx, &msg);\n"));
        content.push_str("    }\n");
    }
    content.push_str("    return error.UnknownChannelMethod;\n");
    content.push_str("}\n\n");
}

/// The compact-profile twin: dispatch on the `@wire-id` operation ordinal rather
/// than the wire op name. Emitted only for wire-id-bearing services, so
/// wire-id-free output stays byte-identical.
fn emit_channel_router_compact(content: &mut String, name: &str, service: &CsilServiceDefinition) {
    if service.wire_id.is_none() {
        return;
    }
    let base = service_base(name);
    let prefix = to_snake(&base);
    content.push_str(&format!(
        "/// route_{prefix}_channel_compact dispatches by @wire-id ordinal (compact\n\
         /// profile). The host calls whichever twin matches the negotiated wire profile.\n"
    ));
    content.push_str(&format!(
        "pub fn route_{prefix}_channel_compact(h: *const {base}Handlers, ctx: *anyopaque, codec: CsilgenCodec, op: u64, data: []const u8) anyerror!void {{\n"
    ));
    content.push_str("    switch (op) {\n");
    for operation in &service.operations {
        if !matches!(
            operation.direction,
            CsilServiceDirection::Bidirectional | CsilServiceDirection::OneWay
        ) {
            continue;
        }
        let Some(op_id) = operation.wire_id else {
            continue;
        };
        let method = zig_field_ident(&to_snake(&operation.name));
        let in_type = map_zig_type(&operation.input_type, "types.");
        content.push_str(&format!("        {op_id} => {{\n"));
        content.push_str(&format!("            var msg: {in_type} = undefined;\n"));
        content.push_str("            try codec.decode(codec.ptr, data, @ptrCast(&msg));\n");
        content.push_str(&format!("            return h.{method}(ctx, &msg);\n"));
        content.push_str("        },\n");
    }
    content.push_str("        else => return error.UnknownChannelOrdinal,\n");
    content.push_str("    }\n");
    content.push_str("}\n\n");
}

fn emit_push_encoders(content: &mut String, name: &str, service: &CsilServiceDefinition) {
    let prefix = to_snake(&service_base(name));
    for op in &service.operations {
        if !matches!(
            op.direction,
            CsilServiceDirection::Bidirectional | CsilServiceDirection::Reverse
        ) {
            continue;
        }
        let method = to_snake(&op.name);
        let wire_op = &op.name;
        content.push_str(&format!(
            "/// encode_{prefix}_{method} encodes a {wire_op} message the server pushes to a\n\
             /// peer; the implementer frames (\"{wire_op}\", bytes) onto its connection.\n"
        ));
        content.push_str(&format!(
            "pub fn encode_{prefix}_{method}(codec: CsilgenCodec, msg: *const anyopaque) anyerror![]u8 {{\n"
        ));
        content.push_str("    return codec.encode(codec.ptr, msg);\n");
        content.push_str("}\n\n");
    }
}

// ---- type mapping ---------------------------------------------------------

/// The Zig type a CSIL type maps to. References are prefixed with `type_prefix`
/// (`""` inside types.gen.zig, `"types."` for the server/validation files that
/// `@import` it).
fn map_zig_type(type_expr: &CsilTypeExpression, type_prefix: &str) -> String {
    match unwrap_constrained(type_expr) {
        CsilTypeExpression::Builtin(name) => match name.as_str() {
            "int" | "nint" => "i64".to_string(),
            "uint" => "u64".to_string(),
            "float" | "float64" | "double" => "f64".to_string(),
            "float16" | "float32" => "f32".to_string(),
            "text" | "tstr" => "[]const u8".to_string(),
            "bytes" | "bstr" => "[]const u8".to_string(),
            "bool" | "true" | "false" => "bool".to_string(),
            "date" => "[]const u8".to_string(),
            "timestamp" | "cddl_time" => format!("{type_prefix}CsilTimestamp"),
            "decimal" => format!("{type_prefix}CsilDecimal"),
            // `any` holds an arbitrary decoded CBOR value (the codec's value tree),
            // passed through unchanged on the wire.
            "any" => format!("{type_prefix}CsilValue"),
            "null" | "nil" | "undefined" => "?*anyopaque".to_string(),
            other => format!("{type_prefix}{other}"),
        },
        CsilTypeExpression::Literal(value) => match value {
            CsilLiteralValue::Integer(_) => "i64".to_string(),
            CsilLiteralValue::Float(_) => "f64".to_string(),
            CsilLiteralValue::Text(_) | CsilLiteralValue::Bytes(_) => "[]const u8".to_string(),
            CsilLiteralValue::Bool(_) => "bool".to_string(),
            CsilLiteralValue::Null => "?*anyopaque".to_string(),
            CsilLiteralValue::Array(_) => format!("{type_prefix}CsilValue"),
        },
        CsilTypeExpression::Reference(name) => format!("{type_prefix}{name}"),
        // A fixed-shape tuple is a Zig tuple struct, one positional field per element;
        // an optional element is a `?T` slot (held as `null` in place on the wire).
        CsilTypeExpression::Tuple(group) => {
            let parts: Vec<String> = group
                .entries
                .iter()
                .map(|e| {
                    let t = map_zig_type(&e.value_type, type_prefix);
                    if matches!(e.occurrence, Some(CsilOccurrence::Optional)) && !t.starts_with('?')
                    {
                        format!("?{t}")
                    } else {
                        t
                    }
                })
                .collect();
            format!("struct {{ {} }}", parts.join(", "))
        }
        CsilTypeExpression::Array { element_type, .. } => {
            format!("[]{}", map_zig_type(element_type, type_prefix))
        }
        CsilTypeExpression::Map { key, value, .. } => {
            let v = map_zig_type(value, type_prefix);
            // A text-keyed map uses StringHashMap; any other key uses AutoHashMap.
            // The unmanaged forms keep the field plain-old-data (no embedded
            // allocator), matching the explicit-allocator house style.
            let k = map_zig_type(key, type_prefix);
            if matches!(unwrap_constrained(key), CsilTypeExpression::Builtin(n) if n == "text" || n == "tstr")
            {
                format!("std.StringHashMapUnmanaged({v})")
            } else if map_key_needs_context(key) {
                format!(
                    "std.HashMapUnmanaged({k}, {v}, {type_prefix}CsilKeyContext({k}), std.hash_map.default_max_load_percentage)"
                )
            } else {
                format!("std.AutoHashMapUnmanaged({k}, {v})")
            }
        }
        // A `text / "a" / "b"` choice is a string with a suggested value set; on the
        // wire it is just a text string, so `[]const u8` is both idiomatic and the
        // only type that can actually hold the value (an opaque pointer cannot).
        CsilTypeExpression::Choice(arms) if arms.iter().all(is_text_like) => {
            "[]const u8".to_string()
        }
        _ => "?*anyopaque".to_string(),
    }
}

/// Whether a map key type needs `CsilKeyContext`: `std.AutoHashMap` refuses a
/// key that holds a slice (bytes, a tuple or union with text) or a float, so
/// only a scalar integer or bool key keeps it.
fn map_key_needs_context(key: &CsilTypeExpression) -> bool {
    !matches!(
        unwrap_constrained(key),
        CsilTypeExpression::Builtin(n) if matches!(n.as_str(), "text" | "tstr" | "int" | "uint" | "nint" | "bool")
    )
}

/// Hash and compare a map key by its value, through slices, structs, unions and
/// optionals, for the keys `std.AutoHashMap` refuses.
const CSIL_KEY_CONTEXT_ZIG: &str = r#"/// CsilKeyContext hashes and compares a map key by value, also through slices,
/// structs, unions and optionals, which std.AutoHashMap refuses.
pub fn CsilKeyContext(comptime K: type) type {
    return struct {
        pub fn hash(_: @This(), key: K) u64 {
            var hasher = std.hash.Wyhash.init(0);
            std.hash.autoHashStrat(&hasher, key, .DeepRecursive);
            return hasher.final();
        }
        pub fn eql(_: @This(), a: K, b: K) bool {
            return csilKeyEql(K, a, b);
        }
    };
}

fn csilKeyEql(comptime T: type, a: T, b: T) bool {
    switch (@typeInfo(T)) {
        .pointer => |info| {
            if (info.size != .slice) return csilKeyEql(info.child, a.*, b.*);
            if (a.len != b.len) return false;
            for (a, b) |x, y| {
                if (!csilKeyEql(info.child, x, y)) return false;
            }
            return true;
        },
        .@"struct" => |info| {
            inline for (info.fields) |field| {
                if (!csilKeyEql(field.type, @field(a, field.name), @field(b, field.name))) return false;
            }
            return true;
        },
        .@"union" => |info| {
            if (std.meta.activeTag(a) != std.meta.activeTag(b)) return false;
            inline for (info.fields) |field| {
                if (std.meta.activeTag(a) == @field(std.meta.Tag(T), field.name)) {
                    return csilKeyEql(field.type, @field(a, field.name), @field(b, field.name));
                }
            }
            return false;
        },
        .optional => |info| {
            if (a == null or b == null) return a == null and b == null;
            return csilKeyEql(info.child, a.?, b.?);
        },
        else => return std.meta.eql(a, b),
    }
}

"#;

/// Whether a choice arm is text-like (the `text` builtin or a text literal), used to
/// recognize the `text / "lit" / "lit"` string-enum pattern.
fn is_text_like(arm: &CsilTypeExpression) -> bool {
    match unwrap_constrained(arm) {
        CsilTypeExpression::Builtin(n) => n == "text" || n == "tstr",
        CsilTypeExpression::Literal(CsilLiteralValue::Text(_)) => true,
        _ => false,
    }
}

fn op_input_is_null(input_type: &CsilTypeExpression) -> bool {
    matches!(unwrap_constrained(input_type), CsilTypeExpression::Builtin(n) if n == "null" || n == "nil")
}

/// The success arm of a `Res / ServiceError` output choice: a typed client/server
/// returns the success type, not the whole choice.
fn success_type(output_type: &CsilTypeExpression) -> CsilTypeExpression {
    if let CsilTypeExpression::Choice(arms) = output_type {
        for arm in arms {
            let is_error = matches!(arm, CsilTypeExpression::Reference(n) if n.ends_with("Error"));
            if !is_error {
                return arm.clone();
            }
        }
    }
    output_type.clone()
}

fn unwrap_constrained(type_expr: &CsilTypeExpression) -> &CsilTypeExpression {
    match type_expr {
        CsilTypeExpression::Constrained { base_type, .. } => base_type.as_ref(),
        other => other,
    }
}

// ---- self-contained package (README + Quickstart) -------------------------

/// True only when the `emit_packages` generation option is an array containing the
/// `"zig"` token. Parsed defensively against an arbitrary `serde_json::Value`: a
/// missing option, a non-array value, or an array without `"zig"` all leave the
/// output as source-only. The match is case-insensitive to be forgiving.
fn emit_packages_includes_zig(options: &HashMap<String, serde_json::Value>) -> bool {
    options
        .get("emit_packages")
        .and_then(|v| v.as_array())
        .is_some_and(|tokens| {
            tokens
                .iter()
                .filter_map(|v| v.as_str())
                .any(|token| token.eq_ignore_ascii_case("zig"))
        })
}

/// The package display name: an explicit `package_name` option wins; otherwise it
/// is derived from the first service's wire base (`AuthService` -> `auth-client`),
/// falling back to a generic client name for a service-less spec.
fn package_name(input: &WasmGeneratorInput) -> String {
    if let Some(name) = input
        .config
        .options
        .get("package_name")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        // A path-style `package_name` is the cross-ecosystem source of truth; Zig
        // wants only its tail. See `package_name_last_segment`.
        return csilgen_common::package_name_last_segment(name).to_string();
    }
    for rule in &input.csil_spec.rules {
        if let CsilRuleType::ServiceDef(_) = &rule.rule_type {
            let base = service_base(&rule.name).to_lowercase();
            if !base.is_empty() {
                return format!("{base}-client");
            }
        }
    }
    "csilgen-client".to_string()
}

/// Which transport sections to render in `genquickstart.md`. The
/// `genquickstart_transports` option is a JSON array subset of
/// `["rpc","events","datagrams"]`; unknown entries are ignored, and an absent or
/// empty value (or one naming none of the three) means "all three". Sections always
/// render in a fixed order so the document reads the same regardless of the subset.
fn wanted_transports(input: &WasmGeneratorInput) -> (bool, bool, bool) {
    let listed = match input.config.options.get("genquickstart_transports") {
        Some(serde_json::Value::Array(items)) => {
            let names: std::collections::BTreeSet<&str> =
                items.iter().filter_map(|v| v.as_str()).collect();
            let any_known = ["rpc", "events", "datagrams"]
                .iter()
                .any(|t| names.contains(t));
            if any_known {
                Some((
                    names.contains("rpc"),
                    names.contains("events"),
                    names.contains("datagrams"),
                ))
            } else {
                None
            }
        }
        _ => None,
    };
    listed.unwrap_or((true, true, true))
}

/// The pieces a unary (`->`) example call needs: the typed client + method, a
/// compiling request literal, the response type, and — for the datagram section —
/// the request/response codec names and the op's datagram ordinal.
struct ZigUnaryExample {
    rpc_reply: Option<String>,
    client_type: String,
    method: String,
    wire_service: String,
    wire_op: String,
    resp_type: String,
    has_request: bool,
    req_literal: String,
    resp_print_field: Option<String>,
    /// The input record's codec name (`encode_<X>`), or `None` for a null/non-record
    /// input — the datagram section needs a record request to encode.
    req_codec: Option<String>,
    /// The success output record's codec name (`decode_<X>`).
    res_codec: String,
    /// The op's datagram ordinal: its `@wire-id`, or `1` as a channel-agreed default.
    op_ord: u64,
}

/// The first service (declaration order) with a unidirectional op whose success
/// output is a record and whose input is null-or-record (matching the typed client's
/// own gating). `None` for a serviceless / non-record-op package.
fn first_unary_example(input: &WasmGeneratorInput) -> Option<ZigUnaryExample> {
    for rule in &input.csil_spec.rules {
        let CsilRuleType::ServiceDef(service) = &rule.rule_type else {
            continue;
        };
        for op in &service.operations {
            if !matches!(op.direction, CsilServiceDirection::Unidirectional) {
                continue;
            }
            let success = success_type(op.success_output());
            let null_input = op_input_is_null(&op.input_type);
            let res_codec = match record_ref_name(input, &success) {
                Some(name) => name,
                None => continue,
            };
            if !null_input && record_ref_name(input, &op.input_type).is_none() {
                continue;
            }
            let base = service_base(&rule.name);
            let has_request = !null_input;
            return Some(ZigUnaryExample {
                rpc_reply: op
                    .rpc_reply_arms()
                    .map(|_| format!("types.{}", rpc_reply_type(&rule.name, &op.name))),
                client_type: format!("{base}Client"),
                method: zig_field_ident(&to_snake(&op.name)),
                wire_service: input.csil_spec.declared_name(&rule.name).to_string(),
                wire_op: op.name.clone(),
                resp_type: map_zig_type(&success, "types."),
                has_request,
                req_literal: if has_request {
                    zig_request_literal(input, &op.input_type)
                } else {
                    String::new()
                },
                resp_print_field: first_text_field(input, &success),
                req_codec: record_ref_name(input, &op.input_type),
                res_codec,
                op_ord: op.wire_id.unwrap_or(1),
            });
        }
    }
    None
}

/// The pieces the Events session needs: the generated channel router, handler struct,
/// and push-encoder names, the inbound/outbound record types and their codec names,
/// the wire service/op, a sample outbound literal, and the inbound print field.
struct ZigChannelExample {
    service_wire: String,
    handlers_type: String,
    route_fn: String,
    encode_fn: String,
    method: String,
    wire_op: String,
    in_type: String,
    in_codec: String,
    out_type: String,
    out_codec: String,
    out_literal: String,
    in_print_field: Option<String>,
}

/// The first service (declaration order) with a `<->` op whose input and success
/// output are both records (so the generated router + push encoder + per-type codec
/// helpers exist). `None` when no service has a usable channel op — the Events section
/// then shows the handshake/heartbeat without dispatch wiring.
fn first_channel_example(input: &WasmGeneratorInput) -> Option<ZigChannelExample> {
    for rule in &input.csil_spec.rules {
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
            let success = success_type(op.success_output());
            let (Some(in_codec), Some(out_codec)) = (
                record_ref_name(input, &op.input_type),
                record_ref_name(input, &success),
            ) else {
                continue;
            };
            let base = service_base(&rule.name);
            let prefix = to_snake(&base);
            let method = to_snake(&op.name);
            return Some(ZigChannelExample {
                service_wire: input.csil_spec.declared_name(&rule.name).to_string(),
                handlers_type: format!("{base}Handlers"),
                route_fn: format!("route_{prefix}_channel"),
                encode_fn: format!("encode_{prefix}_{method}"),
                method: zig_field_ident(&method),
                wire_op: op.name.clone(),
                in_type: map_zig_type(&op.input_type, "types."),
                in_codec,
                out_type: map_zig_type(&success, "types."),
                out_codec,
                out_literal: zig_request_literal(input, &success),
                in_print_field: first_text_field(input, &op.input_type),
            });
        }
    }
    None
}

/// The CSIL rule name a type reference names *if it resolves to a record*, else
/// `None` (a builtin, collection, or unknown reference has no per-type codec).
fn record_ref_name(input: &WasmGeneratorInput, ty: &CsilTypeExpression) -> Option<String> {
    let CsilTypeExpression::Reference(name) = unwrap_constrained(ty) else {
        return None;
    };
    find_record(input, name).map(|_| name.clone())
}

/// A compiling Zig struct literal for the request record's required fields: real
/// values for scalars, `"example"` for text, and `undefined` for shapes a generic
/// sample can't fabricate, so the snippet always compiles even where a user must
/// fill a value in.
fn zig_request_literal(input: &WasmGeneratorInput, ty: &CsilTypeExpression) -> String {
    let CsilTypeExpression::Reference(name) = unwrap_constrained(ty) else {
        return format!("{} = undefined", map_zig_type(ty, "types."));
    };
    let type_name = map_zig_type(ty, "types.");
    let Some(group) = find_record(input, name) else {
        return format!("{type_name}{{}}");
    };
    let fields: Vec<String> = group
        .entries
        .iter()
        .filter(|e| !matches!(e.occurrence, Some(CsilOccurrence::Optional)))
        .filter_map(|e| {
            entry_field_name(&e.key).map(|field| {
                format!(
                    ".{} = {}",
                    zig_field_ident(&field),
                    zig_sample_value(&e.value_type)
                )
            })
        })
        .collect();
    if fields.is_empty() {
        format!("{type_name}{{}}")
    } else {
        format!("{type_name}{{ {} }}", fields.join(", "))
    }
}

/// A single Zig value literal for `ty`, used inside a request struct literal.
fn zig_sample_value(ty: &CsilTypeExpression) -> String {
    match unwrap_constrained(ty) {
        CsilTypeExpression::Builtin(name) => match name.as_str() {
            "date" => "\"1970-01-01\"".to_string(),
            "text" | "tstr" => "\"example\"".to_string(),
            "bool" | "true" | "false" => "false".to_string(),
            "int" | "nint" | "uint" => "0".to_string(),
            "float" | "float16" | "float32" | "float64" | "double" => "0.0".to_string(),
            _ => "undefined".to_string(),
        },
        _ => "undefined".to_string(),
    }
}

/// The first required text field of a record type reference, so an example can print
/// a typed value rather than just announcing success.
fn first_text_field(input: &WasmGeneratorInput, ty: &CsilTypeExpression) -> Option<String> {
    let CsilTypeExpression::Reference(name) = unwrap_constrained(ty) else {
        return None;
    };
    let group = find_record(input, name)?;
    group.entries.iter().find_map(|e| {
        let is_text = matches!(unwrap_constrained(&e.value_type), CsilTypeExpression::Builtin(n) if n == "text" || n == "tstr");
        if is_text && !matches!(e.occurrence, Some(CsilOccurrence::Optional)) {
            entry_field_name(&e.key).map(|f| zig_field_ident(&f))
        } else {
            None
        }
    })
}

/// The record a type reference names, if any. A `Name = { ... }` rule parses as
/// `TypeDef(Group(..))`, while a bare group rule is `GroupDef(..)`; both are records.
fn find_record<'a>(input: &'a WasmGeneratorInput, name: &str) -> Option<&'a CsilGroupExpression> {
    input
        .csil_spec
        .rules
        .iter()
        .filter(|r| r.name == name)
        .find_map(|r| match &r.rule_type {
            CsilRuleType::GroupDef(g) => Some(g),
            CsilRuleType::TypeDef(CsilTypeExpression::Group(g)) => Some(g),
            _ => None,
        })
}

/// The package README: a transport-by-transport Quickstart over the official
/// `csilgen_transport` Zig library. The generated codec owns CBOR (de)serialization
/// and the library owns the envelope/framing/lifecycle; the example supplies only a
/// *carrier* that moves bytes. Each requested section (CSIL-RPC over HTTP, CSIL-Events
/// over TLS, CSIL-Datagrams over UDP) is a complete example built on the library.
fn package_readme(input: &WasmGeneratorInput) -> String {
    let name = package_name(input);
    let mut out = format!(
        "# {name}\n\n\
         Generated by csilgen. A typed CSIL client in Zig: the generated codec owns CBOR\n\
         (de)serialization and the official `csilgen_transport` library owns the envelope,\n\
         framing, and connection lifecycle. You supply only a *carrier* that moves bytes, so\n\
         the same typed surface rides HTTP, TLS, a WebSocket, QUIC, or raw UDP unchanged.\n\n\
         ## Install\n\n\
         Expose the transport library as the `csilgen_transport` module in your\n\
         `build.zig.zon` (not yet published — vendor `transports/zig/` or add it as a git\n\
         dependency for now), then vendor the generated `.zig` files alongside your code.\n\
         This package ships both surfaces: `client.gen.zig` (the RPC section) and\n\
         `server.gen.zig` (the Events channel router); both pull in `codec.gen.zig` +\n\
         `types.gen.zig` — so all three sections below build against this one directory.\n\n\
         ```sh\n\
         zig build\n\
         ```\n\n"
    );

    let (rpc, events, datagrams) = wanted_transports(input);
    let unary = first_unary_example(input);
    let channel = first_channel_example(input);
    if rpc {
        out.push_str(&rpc_section(unary.as_ref()));
    }
    if events {
        out.push_str(&events_section(channel.as_ref()));
    }
    if datagrams {
        out.push_str(&datagrams_section(unary.as_ref()));
    }
    out
}

/// CSIL-RPC over HTTP: a carrier implementing the generated `CsilgenTransport` byte
/// seam that builds the request with the library's `RpcRequest` and decodes its
/// `RpcResponse` (never hand-rolled), POSTing to `{base_url}/csil/v1/rpc` over
/// `std.http`. A non-zero transport status and the typed `ServiceError` arm are
/// surfaced distinctly; the typed client decodes success only.
fn rpc_section(ex: Option<&ZigUnaryExample>) -> String {
    let mut out = String::from("## CSIL-RPC (HTTP)\n\n");
    out.push_str(
        "Request/response. The library owns the envelope (`RpcRequest`/`RpcResponse`); you\n\
         bring a carrier that moves bytes. The HTTP carrier below is just one example — swap\n\
         `std.http` for any client (it implements the generated `CsilgenTransport` seam).\n\n",
    );
    let Some(ex) = ex else {
        out.push_str(
            "This package declares no record `->` operations, so there is no RPC call to make.\n\n",
        );
        return out;
    };
    out.push_str("```zig\n");
    out.push_str(RPC_CARRIER_ZIG);
    out.push('\n');
    out.push_str(
        "pub fn main() !void {\n\
         \x20   var gpa = std.heap.GeneralPurposeAllocator(.{}){};\n\
         \x20   defer _ = gpa.deinit();\n\
         \x20   const alloc = gpa.allocator();\n\n\
         \x20   var carrier = HttpRpcCarrier{ .base_url = \"http://127.0.0.1:5080\" };\n",
    );
    out.push_str(&format!(
        "    const svc = client.{}.init(carrier.transport());\n\n",
        ex.client_type
    ));
    out.push_str(
        "    // Everything in `resp` is allocated from the arena; free it all at once.\n\
         \x20   var arena = std.heap.ArenaAllocator.init(alloc);\n\
         \x20   defer arena.deinit();\n\n",
    );
    out.push_str(&format!(
        "    var resp: {} = undefined;\n",
        ex.rpc_reply.as_ref().unwrap_or(&ex.resp_type)
    ));
    if ex.has_request {
        out.push_str(&format!("    const req = {};\n", ex.req_literal));
        out.push_str(&format!(
            "    try svc.{}(arena.allocator(), &req, &resp);\n",
            ex.method
        ));
    } else {
        out.push_str(&format!(
            "    try svc.{}(arena.allocator(), &resp);\n",
            ex.method
        ));
    }
    match ex
        .resp_print_field
        .as_ref()
        .filter(|_| ex.rpc_reply.is_none())
    {
        Some(field) => out.push_str(&format!(
            "    std.debug.print(\"{}/{} -> {{s}}\\n\", .{{resp.{field}}});\n",
            ex.wire_service, ex.wire_op
        )),
        None => out.push_str(&format!(
            "    std.debug.print(\"{}/{} ok\\n\", .{{}});\n",
            ex.wire_service, ex.wire_op
        )),
    }
    out.push_str("}\n```\n\n");
    out
}

/// The HTTP carrier preamble — spec-independent, so a constant. It builds the request
/// envelope with the library's `RpcRequest`, POSTs it to `{base_url}/csil/v1/rpc` with
/// `std.http.Client`, decodes the `RpcResponse` with the library, and hands the typed
/// payload bytes back to the generated client. A non-zero transport status and the
/// typed `ServiceError` arm become distinct errors.
const RPC_CARRIER_ZIG: &str = r#"const std = @import("std");
const csil = @import("csilgen_transport");
const client = @import("client.gen.zig");
const types = @import("types.gen.zig");

const rpc = csil.rpc;

// One example carrier: CSIL-RPC over an HTTP POST. The library owns the envelope
// (RpcRequest/RpcResponse); the carrier owns only the transport. Swap std.http for
// any HTTP client.
const HttpRpcCarrier = struct {
    base_url: []const u8, // e.g. "http://127.0.0.1:5080"

    fn transport(self: *HttpRpcCarrier) client.CsilgenTransport {
        return .{ .ptr = self, .call = call, .call_reply = callReply };
    }

    fn call(ptr: *anyopaque, alloc: std.mem.Allocator, service: []const u8, op: []const u8, req: []const u8) anyerror![]u8 {
        const reply = try callReply(ptr, alloc, service, op, req);
        if (reply.variant) |variant| alloc.free(variant);
        return reply.payload;
    }

    fn callReply(ptr: *anyopaque, alloc: std.mem.Allocator, service: []const u8, op: []const u8, req: []const u8) anyerror!client.WireReply {
        const self: *HttpRpcCarrier = @ptrCast(@alignCast(ptr));

        // Build the request envelope with the library (NOT hand-rolled).
        const body = try rpc.RpcRequest.init(service, op, req).encode(alloc);
        defer alloc.free(body);

        // POST it to {base_url}/csil/v1/rpc with the stdlib HTTP client.
        var http = std.http.Client{ .allocator = alloc };
        defer http.deinit();
        var url_buf: [512]u8 = undefined;
        const url = try std.fmt.bufPrint(&url_buf, "{s}/csil/v1/rpc", .{self.base_url});
        var resp_body = std.ArrayList(u8).init(alloc);
        defer resp_body.deinit();
        const result = try http.fetch(.{
            .location = .{ .url = url },
            .method = .POST,
            .payload = body,
            .extra_headers = &.{.{ .name = "content-type", .value = "application/cbor" }},
            .response_storage = .{ .dynamic = &resp_body },
        });
        if (result.status != .ok) return error.CsilRpcHttpStatus;

        // Decode the response envelope with the library; surface a non-zero transport
        // status and the typed ServiceError arm distinctly.
        var arena = std.heap.ArenaAllocator.init(alloc);
        defer arena.deinit();
        const resp = try rpc.decode_rpc_response(arena.allocator(), resp_body.items);
        resp.as_transport_error() catch return error.CsilRpcTransportStatus;
        const payload = try alloc.dupe(u8, resp.payload);
        errdefer alloc.free(payload);
        return .{ .variant = if (resp.variant) |v| try alloc.dupe(u8, v) else null, .payload = payload };
    }
};
"#;

/// CSIL-Events over TLS: a full session. A TLS byte stream is wrapped as the library's
/// `FrameCarrier` (CSIL length-prefix framing); the session does the `$hello`/
/// `$hello-ack` handshake, sends one outbound event via the generated push encoder,
/// and runs a recv loop that decodes each frame to an `Event`, answers `$ping` with
/// `$pong`, and dispatches typed events into the generated channel router. With no
/// channel op the dispatch wiring is replaced by a note (handshake + heartbeat stay).
fn events_section(ch: Option<&ZigChannelExample>) -> String {
    let mut out = String::from("## CSIL-Events (TLS)\n\n");
    out.push_str(
        "Typed, bidirectional event streams over a long-lived connection. The library owns\n\
         the `$hello`/`$hello-ack` handshake, the `$ping`/`$pong` heartbeat, and framing; the\n\
         generated router dispatches typed events. The TLS carrier below is just one example —\n\
         a WebSocket/WebTransport/QUIC carrier drops in unchanged. (The Zig TLS setup is a\n\
         little longer than other languages because the cert bundle and handshake are\n\
         explicit.)\n\n",
    );
    out.push_str("```zig\n");
    match ch {
        Some(ch) => {
            out.push_str(EVENTS_PRELUDE_CHANNEL);
            out.push('\n');
            out.push_str(EVENTS_TLS_CARRIER_ZIG);
            out.push('\n');
            out.push_str(&events_channel_session(ch));
        }
        None => {
            out.push_str(EVENTS_PRELUDE_NOCHANNEL);
            out.push('\n');
            out.push_str(EVENTS_TLS_CARRIER_ZIG);
            out.push('\n');
            out.push_str(EVENTS_NOCHANNEL_SESSION_ZIG);
        }
    }
    out.push_str("```\n\n");
    out
}

/// The channel session body: a `CsilgenCodec` backed by the op's generated per-type
/// helpers, the typed handler, one outbound event via the generated push encoder, and
/// the recv loop that heartbeats and dispatches into the generated router.
fn events_channel_session(ch: &ZigChannelExample) -> String {
    let print = match &ch.in_print_field {
        Some(field) => format!(
            "    std.debug.print(\"event {} {{s}}\\n\", .{{msg.{field}}});\n",
            ch.method
        ),
        None => format!("    std.debug.print(\"event {}\\n\", .{{}});\n", ch.method),
    };
    format!(
        r#"// Back the generated router's CsilgenCodec with the per-type helpers: decode the
// inbound {in_type}, encode the outbound {out_type}.
const ChannelCodec = struct {{
    alloc: std.mem.Allocator,

    fn codec(self: *ChannelCodec) server.CsilgenCodec {{
        return .{{ .ptr = self, .decode = decode, .encode = encode }};
    }}
    fn decode(ptr: *anyopaque, data: []const u8, out: *anyopaque) anyerror!void {{
        const self: *ChannelCodec = @ptrCast(@alignCast(ptr));
        const typed: *{in_type} = @ptrCast(@alignCast(out));
        return codec_gen.decode_{in_codec}(self.alloc, data, typed);
    }}
    fn encode(ptr: *anyopaque, value: *const anyopaque) anyerror![]u8 {{
        const self: *ChannelCodec = @ptrCast(@alignCast(ptr));
        const typed: *const {out_type} = @ptrCast(@alignCast(value));
        return codec_gen.encode_{out_codec}(self.alloc, typed);
    }}
}};

fn onEvent(ctx: *anyopaque, msg: *const {in_type}) anyerror!void {{
    _ = ctx;
{print}}}

pub fn main() !void {{
    var gpa = std.heap.GeneralPurposeAllocator(.{{}}){{}};
    defer _ = gpa.deinit();
    const alloc = gpa.allocator();

    var tls_carrier = try openTlsCarrier(alloc, "localhost", 7443, csil.conventions.MAX_FRAME_DEFAULT);
    const carrier = tls_carrier.carrier();
    defer carrier.close();

    // $hello / $hello-ack handshake (control plane). The peer's $hello-ack pins the
    // wire profile for the connection's lifetime.
    const versions = [_]u64{{csil.VERSION}};
    const profiles = [_][]const u8{{"verbose"}};
    const hello_frame = try (events.Hello{{ .versions = &versions, .profiles = &profiles, .service = "{service}" }}).encode(alloc);
    defer alloc.free(hello_frame);
    try carrier.send(hello_frame);

    const ack_frame = (try carrier.recv(alloc)) orelse return error.ClosedDuringHandshake;
    defer alloc.free(ack_frame);
    var ack_arena = std.heap.ArenaAllocator.init(alloc);
    defer ack_arena.deinit();
    const ack = try events.decode_hello_ack(ack_arena.allocator(), ack_frame);
    const profile = events.Profile.parse(ack.profile) orelse return error.UnknownProfile;

    // The router needs a CsilgenCodec for this channel's types; back it with the
    // generated per-type helpers.
    var channel_codec = ChannelCodec{{ .alloc = alloc }};
    const codec = channel_codec.codec();
    const handlers = server.{handlers_type}{{ .{method} = onEvent }};
    var ctx: u8 = 0;

    // Send one outbound event via the generated encoder, framed as a verbose Event.
    const out_msg = {out_literal};
    const out_bytes = try server.{encode_fn}(codec, &out_msg);
    defer alloc.free(out_bytes);
    const out_frame = try (events.Event.verbose("{service}", "{wire_op}", out_bytes)).encode(alloc, profile);
    defer alloc.free(out_frame);
    try carrier.send(out_frame);

    // Recv loop: decode each frame to an Event, answer $ping with $pong, dispatch the
    // rest to the generated router.
    while (try carrier.recv(alloc)) |frame| {{
        defer alloc.free(frame);
        var frame_arena = std.heap.ArenaAllocator.init(alloc);
        defer frame_arena.deinit();
        const ev = try events.decode_event(frame_arena.allocator(), frame, profile);
        const name = ev.event orelse continue;
        if (std.mem.eql(u8, name, events.PING_NAME)) {{
            const ping = try events.decode_heartbeat(frame_arena.allocator(), ev.payload);
            const pong_payload = try (events.Heartbeat{{ .nonce = ping.nonce }}).encode(alloc);
            defer alloc.free(pong_payload);
            const pong_frame = try (events.Event.verbose("{service}", events.PONG_NAME, pong_payload)).encode(alloc, profile);
            defer alloc.free(pong_frame);
            try carrier.send(pong_frame);
            continue;
        }}
        try server.{route_fn}(&handlers, &ctx, codec, name, ev.payload);
    }}
}}
"#,
        in_type = ch.in_type,
        out_type = ch.out_type,
        in_codec = ch.in_codec,
        out_codec = ch.out_codec,
        print = print,
        service = ch.service_wire,
        handlers_type = ch.handlers_type,
        method = ch.method,
        out_literal = ch.out_literal,
        encode_fn = ch.encode_fn,
        wire_op = ch.wire_op,
        route_fn = ch.route_fn,
    )
}

/// The Events imports when the spec has a channel op (the router + push encoder live
/// in `server.gen.zig`; the per-type helpers in `codec.gen.zig`).
const EVENTS_PRELUDE_CHANNEL: &str = r#"const std = @import("std");
const csil = @import("csilgen_transport");
const server = @import("server.gen.zig");
const codec_gen = @import("codec.gen.zig");
const types = @import("types.gen.zig");

const events = csil.events;
const carrier_seam = csil.carrier;
"#;

/// The Events imports when the spec has no channel op (no router/codec needed — the
/// session shows only handshake + heartbeat).
const EVENTS_PRELUDE_NOCHANNEL: &str = r#"const std = @import("std");
const csil = @import("csilgen_transport");

const events = csil.events;
const carrier_seam = csil.carrier;
"#;

/// The TLS `FrameCarrier` adapter — spec-independent. It length-prefixes each outbound
/// frame and reads one length-prefixed frame per `recvFrame`, exposing the library's
/// `FrameCarrier` seam over a `std.crypto.tls.Client` so the session logic is
/// transport-agnostic. The lib's stream-carrier helpers take a plain `std.net.Stream`,
/// so the TLS variant re-implements the same 4-byte framing over `tls.Client`.
const EVENTS_TLS_CARRIER_ZIG: &str = r#"// One example carrier: a TLS byte stream framed with CSIL's 4-byte length prefix.
const TlsFrameCarrier = struct {
    stream: std.net.Stream,
    tls_client: std.crypto.tls.Client,
    ca: std.crypto.Certificate.Bundle,
    // The max-frame guard is a carrier setting, not a generated constant: raise it when a
    // peer accepts payloads larger than the 16 MiB default (the envelope adds framing and
    // request metadata around the payload, so the limit must exceed the largest payload),
    // or lower it to harden an exposed listener. Valid limits are
    // 1..=csil.conventions.MAX_FRAME_LIMIT; openTlsCarrier validates the one it is given.
    max_frame: usize = csil.conventions.MAX_FRAME_DEFAULT,

    fn carrier(self: *TlsFrameCarrier) carrier_seam.FrameCarrier {
        return .{ .ptr = self, .vtable = &vtable };
    }

    const vtable = carrier_seam.FrameCarrier.VTable{ .send_frame = sendFrame, .recv_frame = recvFrame, .close = closeFn };

    fn sendFrame(ptr: *anyopaque, frame: []const u8) carrier_seam.CarrierError!void {
        const self: *TlsFrameCarrier = @ptrCast(@alignCast(ptr));
        if (frame.len > self.max_frame) return error.FrameTooLarge;
        var prefix: [4]u8 = undefined;
        std.mem.writeInt(u32, &prefix, @intCast(frame.len), .big);
        self.tls_client.writeAll(self.stream, &prefix) catch return error.Carrier;
        self.tls_client.writeAll(self.stream, frame) catch return error.Carrier;
    }
    fn recvFrame(ptr: *anyopaque, alloc: std.mem.Allocator) carrier_seam.CarrierError!?[]u8 {
        const self: *TlsFrameCarrier = @ptrCast(@alignCast(ptr));
        var prefix: [4]u8 = undefined;
        var got: usize = 0;
        while (got < prefix.len) {
            const n = self.tls_client.read(self.stream, prefix[got..]) catch return error.Carrier;
            if (n == 0) break;
            got += n;
        }
        if (got == 0) return null;
        if (got < prefix.len) return error.Carrier;
        const length: usize = @intCast(std.mem.readInt(u32, &prefix, .big));
        if (length > self.max_frame) return error.FrameTooLarge;
        const buf = try alloc.alloc(u8, length);
        errdefer alloc.free(buf);
        var off: usize = 0;
        while (off < buf.len) {
            const n = self.tls_client.read(self.stream, buf[off..]) catch return error.Carrier;
            if (n == 0) break;
            off += n;
        }
        if (off < buf.len) return error.Carrier;
        return buf;
    }
    fn closeFn(ptr: *anyopaque) void {
        const self: *TlsFrameCarrier = @ptrCast(@alignCast(ptr));
        self.stream.close();
    }
};

fn openTlsCarrier(alloc: std.mem.Allocator, host: []const u8, port: u16, max_frame: usize) !TlsFrameCarrier {
    // Validated up front so a misconfigured guard fails at connect rather than mid-session.
    const limit = try csil.conventions.validate_max_frame(max_frame);
    const stream = try std.net.tcpConnectToHost(alloc, host, port);
    var ca = std.crypto.Certificate.Bundle{};
    try ca.rescan(alloc);
    const tls_client = try std.crypto.tls.Client.init(stream, .{
        .host = .{ .explicit = host },
        .ca = .{ .bundle = ca },
    });
    return .{ .stream = stream, .tls_client = tls_client, .ca = ca, .max_frame = limit };
}
"#;

/// The Events session body when the spec declares no channel op: the handshake and
/// heartbeat still apply, so they are shown, with a note where the dispatch would go.
const EVENTS_NOCHANNEL_SESSION_ZIG: &str = r#"pub fn main() !void {
    var gpa = std.heap.GeneralPurposeAllocator(.{}){};
    defer _ = gpa.deinit();
    const alloc = gpa.allocator();

    var tls_carrier = try openTlsCarrier(alloc, "localhost", 7443, csil.conventions.MAX_FRAME_DEFAULT);
    const carrier = tls_carrier.carrier();
    defer carrier.close();

    // $hello / $hello-ack handshake (control plane).
    const versions = [_]u64{csil.VERSION};
    const profiles = [_][]const u8{"verbose"};
    const hello_frame = try (events.Hello{ .versions = &versions, .profiles = &profiles }).encode(alloc);
    defer alloc.free(hello_frame);
    try carrier.send(hello_frame);

    const ack_frame = (try carrier.recv(alloc)) orelse return error.ClosedDuringHandshake;
    defer alloc.free(ack_frame);
    var ack_arena = std.heap.ArenaAllocator.init(alloc);
    defer ack_arena.deinit();
    const ack = try events.decode_hello_ack(ack_arena.allocator(), ack_frame);
    const profile = events.Profile.parse(ack.profile) orelse return error.UnknownProfile;

    // Recv loop: answer $ping with $pong. This package declares no <->/<- operations,
    // so there is no generated channel router to dispatch typed events into.
    while (try carrier.recv(alloc)) |frame| {
        defer alloc.free(frame);
        var frame_arena = std.heap.ArenaAllocator.init(alloc);
        defer frame_arena.deinit();
        const ev = try events.decode_event(frame_arena.allocator(), frame, profile);
        const name = ev.event orelse continue;
        if (std.mem.eql(u8, name, events.PING_NAME)) {
            const ping = try events.decode_heartbeat(frame_arena.allocator(), ev.payload);
            const pong_payload = try (events.Heartbeat{ .nonce = ping.nonce }).encode(alloc);
            defer alloc.free(pong_payload);
            const pong_frame = try (events.Event.verbose(null, events.PONG_NAME, pong_payload)).encode(alloc, profile);
            defer alloc.free(pong_frame);
            try carrier.send(pong_frame);
        }
    }
}
"#;

/// CSIL-Datagrams over UDP: encode a `->` request with the generated codec, wrap it in
/// the library's `Datagram`, and send it fire-and-forget over UDP. The recv path
/// decodes an inbound `Datagram` and decodes its payload into the RESPONSE type — with
/// an explicit note that there is NO synchronous response.
fn datagrams_section(ex: Option<&ZigUnaryExample>) -> String {
    let mut out = String::from("## CSIL-Datagrams (UDP)\n\n");
    out.push_str(
        "Unreliable, unordered, message-oriented. The library owns the `Datagram` envelope;\n\
         you bring a datagram carrier. The UDP carrier below is one example — a WebRTC\n\
         unreliable DataChannel or QUIC datagrams drop in unchanged.\n\n",
    );
    let needs_record = ex.and_then(|e| e.req_codec.as_ref().map(|c| (e, c)));
    let Some((ex, req_codec)) = needs_record else {
        out.push_str(
            "This package declares no record `->` operations, so there is no datagram payload to encode.\n\n",
        );
        return out;
    };
    out.push_str("```zig\n");
    out.push_str(DATAGRAMS_UDP_CARRIER_ZIG);
    out.push('\n');
    let print = match &ex.resp_print_field {
        Some(field) => {
            format!("        std.debug.print(\"late response {{s}}\\n\", .{{resp.{field}}});\n")
        }
        None => "        std.debug.print(\"late response\\n\", .{});\n".to_string(),
    };
    out.push_str(&format!(
        r#"// The operation's datagram ordinal — its @wire-id, or a channel-agreed number.
const OP_ORD: u64 = {op_ord};

pub fn main() !void {{
    var gpa = std.heap.GeneralPurposeAllocator(.{{}}){{}};
    defer _ = gpa.deinit();
    const alloc = gpa.allocator();

    var udp = try UdpDatagramCarrier.open("127.0.0.1", 9000);
    const carrier = udp.carrier();
    defer carrier.close();

    // Fire-and-forget: encode the `->` request and send it. seq 0 marks an
    // unsequenced datagram.
    const req = {req_literal};
    const payload = try codec_gen.encode_{req_codec}(alloc, &req);
    defer alloc.free(payload);
    const datagram = try datagrams.Datagram.init(OP_ORD, 0, payload).encode(alloc);
    defer alloc.free(datagram);
    try carrier.send(datagram);

    // Recv path: a datagram of the RESPONSE type MAY arrive later — or never. There is
    // NO synchronous response; the caller must tolerate loss and reordering and handle
    // a reply whenever (if ever) it shows up.
    var arena = std.heap.ArenaAllocator.init(alloc);
    defer arena.deinit();
    if (try carrier.recv(arena.allocator())) |inbound| {{
        const dg = try datagrams.decode_datagram(arena.allocator(), inbound);
        var resp: {resp_type} = undefined;
        try codec_gen.decode_{res_codec}(arena.allocator(), dg.payload, &resp);
{print}    }}
}}
"#,
        op_ord = ex.op_ord,
        req_literal = ex.req_literal,
        req_codec = req_codec,
        resp_type = ex.resp_type,
        res_codec = ex.res_codec,
        print = print,
    ));
    out.push_str("```\n\n");
    out
}

/// The UDP `DatagramCarrier` preamble — spec-independent. `send` writes one UDP packet;
/// `recv` reads the next inbound packet (or null). Datagrams are unreliable and
/// unordered, so the carrier never waits for or correlates a reply.
const DATAGRAMS_UDP_CARRIER_ZIG: &str = r#"const std = @import("std");
const csil = @import("csilgen_transport");
const codec_gen = @import("codec.gen.zig");
const types = @import("types.gen.zig");

const datagrams = csil.datagrams;
const carrier_seam = csil.carrier;

// One example carrier: CSIL-Datagrams over UDP (std.posix). Datagrams are unreliable
// and unordered, so the carrier never waits for or correlates a reply.
const UdpDatagramCarrier = struct {
    sock: std.posix.socket_t,
    peer: std.net.Address,

    fn open(host: []const u8, port: u16) !UdpDatagramCarrier {
        const addr = try std.net.Address.parseIp(host, port);
        const sock = try std.posix.socket(addr.any.family, std.posix.SOCK.DGRAM, std.posix.IPPROTO.UDP);
        return .{ .sock = sock, .peer = addr };
    }

    fn carrier(self: *UdpDatagramCarrier) carrier_seam.DatagramCarrier {
        return .{ .ptr = self, .vtable = &vtable };
    }

    const vtable = carrier_seam.DatagramCarrier.VTable{ .send_datagram = send, .recv_datagram = recv, .close = closeFn };

    fn send(ptr: *anyopaque, datagram: []const u8) carrier_seam.CarrierError!void {
        const self: *UdpDatagramCarrier = @ptrCast(@alignCast(ptr));
        _ = std.posix.sendto(self.sock, datagram, 0, &self.peer.any, self.peer.getOsSockLen()) catch return error.Carrier;
    }
    fn recv(ptr: *anyopaque, alloc: std.mem.Allocator) carrier_seam.CarrierError!?[]u8 {
        const self: *UdpDatagramCarrier = @ptrCast(@alignCast(ptr));
        var buf: [datagrams.MAX_DATAGRAM_DEFAULT]u8 = undefined;
        const n = std.posix.recv(self.sock, &buf, 0) catch return error.Carrier;
        if (n == 0) return null;
        const out = try alloc.alloc(u8, n);
        @memcpy(out, buf[0..n]);
        return out;
    }
    fn closeFn(ptr: *anyopaque) void {
        const self: *UdpDatagramCarrier = @ptrCast(@alignCast(ptr));
        std.posix.close(self.sock);
    }
};
"#;

// ---- spec scans -----------------------------------------------------------

fn spec_uses_builtin(input: &WasmGeneratorInput, builtin: &str) -> bool {
    input
        .csil_spec
        .rules
        .iter()
        .any(|rule| match &rule.rule_type {
            CsilRuleType::GroupDef(group)
            | CsilRuleType::TypeDef(CsilTypeExpression::Group(group)) => group
                .entries
                .iter()
                .any(|e| type_uses_builtin(&e.value_type, builtin)),
            CsilRuleType::TypeDef(t) => type_uses_builtin(t, builtin),
            CsilRuleType::TypeChoice(arms) => arms.iter().any(|t| type_uses_builtin(t, builtin)),
            CsilRuleType::GroupChoice(arms) => arms.iter().any(|g| {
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

fn type_uses_builtin(type_expr: &CsilTypeExpression, builtin: &str) -> bool {
    match type_expr {
        // `cddl_time` shares the `timestamp` in-memory type, so a spec that uses
        // only `cddl_time` still needs the `CsilTimestamp` helper file.
        CsilTypeExpression::Builtin(n) => {
            n == builtin || (builtin == "timestamp" && n == "cddl_time")
        }
        CsilTypeExpression::Reference(_) => false,
        CsilTypeExpression::Array { element_type, .. } => type_uses_builtin(element_type, builtin),
        CsilTypeExpression::Map { key, value, .. } => {
            type_uses_builtin(key, builtin) || type_uses_builtin(value, builtin)
        }
        CsilTypeExpression::Group(g) | CsilTypeExpression::Tuple(g) => g
            .entries
            .iter()
            .any(|e| type_uses_builtin(&e.value_type, builtin)),
        CsilTypeExpression::Choice(arms) => arms.iter().any(|t| type_uses_builtin(t, builtin)),
        CsilTypeExpression::Constrained { base_type, .. } => type_uses_builtin(base_type, builtin),
        _ => false,
    }
}

fn service_has_channel_ops(service: &CsilServiceDefinition) -> bool {
    service
        .operations
        .iter()
        .any(|op| !matches!(op.direction, CsilServiceDirection::Unidirectional))
}

// ---- field helpers --------------------------------------------------------

fn entry_field_name(key: &Option<CsilGroupKey>) -> Option<String> {
    match key {
        Some(CsilGroupKey::Bare(name)) => Some(name.clone()),
        Some(CsilGroupKey::Literal(CsilLiteralValue::Text(name))) => Some(name.clone()),
        _ => None,
    }
}

fn field_description(entry: &CsilGroupEntry) -> Option<String> {
    entry.metadata.iter().find_map(|m| match m {
        CsilFieldMetadata::Description(d) => Some(d.clone()),
        _ => None,
    })
}

fn entry_has_check(entry: &CsilGroupEntry) -> bool {
    let metadata_check = entry.metadata.iter().any(|m| {
        matches!(
            m,
            CsilFieldMetadata::Constraint(
                CsilValidationConstraint::MinLength(_)
                    | CsilValidationConstraint::MaxLength(_)
                    | CsilValidationConstraint::MinItems(_)
                    | CsilValidationConstraint::MaxItems(_)
                    | CsilValidationConstraint::MinValue(_)
                    | CsilValidationConstraint::MaxValue(_)
            )
        )
    });
    let control_check = matches!(
        &entry.value_type,
        CsilTypeExpression::Constrained { constraints, .. }
            if constraints.iter().any(|c| matches!(
                c,
                CsilControlOperator::Size(_)
                    | CsilControlOperator::GreaterEqual(_)
                    | CsilControlOperator::LessEqual(_)
                    | CsilControlOperator::GreaterThan(_)
                    | CsilControlOperator::LessThan(_)
            ))
    );
    metadata_check || control_check
}

/// The arm name for a choice arm: a referenced/builtin type's name, else a
/// positional `Choice<N>`.
fn arm_name(arm: &CsilTypeExpression, index: usize) -> String {
    match arm {
        CsilTypeExpression::Reference(n) | CsilTypeExpression::Builtin(n) => n.clone(),
        _ => format!("Choice{index}"),
    }
}

// ---- naming (wire names verbatim; Zig symbols cased) ----------------------

/// PascalCase by a simple rule — break on `_`/`-`, uppercase the letter after
/// each break, keep the rest — used only to shape Zig identifiers (via
/// `service_base`). Wire strings carry the verbatim CSIL names instead.
fn simple_pascal(s: &str) -> String {
    let mut out = String::new();
    for word in s.split(['_', '-']) {
        let mut chars = word.chars();
        if let Some(first) = chars.next() {
            out.extend(first.to_uppercase());
            out.push_str(chars.as_str());
        }
    }
    out
}

/// snake_case for Zig symbol names (PascalCase services, kebab-case operations).
/// Only Zig identifiers are reshaped this way; wire strings stay verbatim. A run of
/// capitals is treated as a single acronym word so `APIError` becomes `api_error`
/// and `ECommerceAPI` becomes `e_commerce_api` rather than `a_p_i_error` — the form
/// a Zig reader expects.
fn to_snake(s: &str) -> String {
    let chars: Vec<char> = s.chars().collect();
    let mut out = String::new();
    for (i, &c) in chars.iter().enumerate() {
        if c == '-' || c == '_' {
            if !out.is_empty() && !out.ends_with('_') {
                out.push('_');
            }
            continue;
        }
        if c.is_uppercase() {
            // A word boundary precedes this capital when the previous char was
            // lower/digit (camel hump) or when it ends an acronym run that is
            // immediately followed by a lowercase letter (e.g. the `E` in `APIError`).
            let prev = if i > 0 { Some(chars[i - 1]) } else { None };
            let next = chars.get(i + 1).copied();
            let boundary = match prev {
                None => false,
                Some(p) if p == '-' || p == '_' => false,
                Some(p) if p.is_lowercase() || p.is_ascii_digit() => true,
                Some(p) if p.is_uppercase() => next.is_some_and(char::is_lowercase),
                _ => false,
            };
            if boundary && !out.is_empty() && !out.ends_with('_') {
                out.push('_');
            }
            out.extend(c.to_lowercase());
        } else {
            out.push(c);
        }
    }
    out
}

/// Strip a trailing `Service` suffix and PascalCase the remainder, used only for
/// Zig identifiers (client/handlers type names, function prefixes, wire-id
/// constants). Wire strings carry the verbatim CSIL service name instead
/// (csil-rpc-transport.md §1.1).
fn service_base(name: &str) -> String {
    let pascal = simple_pascal(name);
    pascal
        .strip_suffix("Service")
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or(pascal)
}

/// Zig reserved words that cannot be a bare identifier. A field or tag colliding
/// with one is emitted in the `@"..."` quoted-identifier form so the generated
/// source still compiles.
const ZIG_KEYWORDS: &[&str] = &[
    "addrspace",
    "align",
    "allowzero",
    "and",
    "anyframe",
    "anytype",
    "asm",
    "async",
    "await",
    "break",
    "callconv",
    "catch",
    "comptime",
    "const",
    "continue",
    "defer",
    "else",
    "enum",
    "errdefer",
    "error",
    "export",
    "extern",
    "fn",
    "for",
    "if",
    "inline",
    "linksection",
    "noalias",
    "noinline",
    "nosuspend",
    "opaque",
    "or",
    "orelse",
    "packed",
    "pub",
    "resume",
    "return",
    "struct",
    "suspend",
    "switch",
    "test",
    "threadlocal",
    "try",
    "union",
    "unreachable",
    "usingnamespace",
    "var",
    "volatile",
    "while",
];

/// Primitive type/value names are not reserved keywords — they only shadow a
/// built-in when used as a bare *declaration* or *expression* identifier (a local,
/// param, const, or `pub fn` name). Empirically (zig 0.14, `zig fmt`/`zig ast-check`)
/// a name like `type` is REQUIRED to be `@"type"` in those positions (`zig ast-check`
/// rejects a bare `pub fn type(...)` with "name shadows primitive 'type'"), but in a
/// *field-name* position — struct field declaration, struct-literal init field,
/// dotted field access, enum/union member declaration, or a switch arm tag — it is
/// unambiguous, so `zig fmt` canonicalizes an `@"type"` written there down to bare
/// `type` and `zig fmt --check` fails against the still-quoted form. `zig_ident`
/// quotes both lists (declaration/expression positions); `zig_field_ident` quotes
/// only `ZIG_KEYWORDS` (field-name positions), matching what `zig fmt` emits.
const ZIG_PRIMITIVE_NAMES: &[&str] = &[
    "type",
    "void",
    "bool",
    "anyerror",
    "anyopaque",
    "noreturn",
    "comptime_int",
    "comptime_float",
    "null",
    "undefined",
    "true",
    "false",
];

fn zig_valid_bare(name: &str) -> bool {
    !name.is_empty()
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
        && !name.chars().next().unwrap().is_ascii_digit()
}

/// Render an identifier safe for Zig in a declaration/expression position (a local,
/// parameter, const, or `pub fn` name): a reserved word, a primitive type/value name,
/// or a name that is not a valid bare identifier is wrapped in the `@"..."` quoted
/// form. See `ZIG_PRIMITIVE_NAMES` for why this differs from `zig_field_ident`.
fn zig_ident(name: &str) -> String {
    if ZIG_KEYWORDS.contains(&name) || ZIG_PRIMITIVE_NAMES.contains(&name) || !zig_valid_bare(name)
    {
        format!("@\"{}\"", zig_escape(name))
    } else {
        name.to_string()
    }
}

/// Render an identifier safe for Zig in a field-name position: a struct field
/// declaration, a struct-literal init field, a dotted field access, an enum/union
/// member declaration, or a switch arm tag. Only a true reserved word needs quoting
/// here — `zig fmt` strips `@"..."` off a primitive type/value name like `type` in
/// this position, so quoting it would fail `zig fmt --check`. See `ZIG_PRIMITIVE_NAMES`.
fn zig_field_ident(name: &str) -> String {
    if ZIG_KEYWORDS.contains(&name) || !zig_valid_bare(name) {
        format!("@\"{}\"", zig_escape(name))
    } else {
        name.to_string()
    }
}

/// Escape a string for inclusion inside a Zig double-quoted literal.
fn zig_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            _ => out.push(c),
        }
    }
    out
}

// ---- embedded codec runtime -----------------------------------------------

/// The self-contained canonical-CBOR runtime the per-type codecs build on. Modeled
/// on the conformance-tested transport codec (`transports/zig/src/cbor.zig`), it
/// adds the float/bool/null items a payload may carry and the typed accessors the
/// generated decoders call. Unused private decls are legal in Zig, so emitting every
/// primitive regardless of which a spec uses costs nothing.
const CSIL_CODEC_RUNTIME_ZIG: &str = r#"// ===== self-contained canonical CBOR codec (RFC 8949 subset) =====

/// `DuplicateKey`: csil cbor: a map holds one key twice. `NonCanonicalMapOrder`:
/// csil cbor: map keys are not in canonical order (RFC 8949 section 4.2.1).
/// `NonShortestMapKey`: csil cbor: map key is not in shortest form.
const CodecError = error{ Validation, Malformed, UnexpectedEof, TrailingBytes, WrongType, MissingField, DuplicateKey, NonCanonicalMapOrder, NonShortestMapKey } || std.mem.Allocator.Error;

/// `raw_key` holds the key's encoded bytes as decoded, so a dynamic map can check
/// the canonical key order without encoding its keys again. It stays empty for a
/// pair built in memory; the encoder never reads it.
pub const Pair = struct { key: Value, val: Value, raw_key: []const u8 = &.{} };
pub const Tag = struct { num: u64, content: *Value };

pub const Value = union(enum) {
    uint: u64,
    int: i64,
    float: f64,
    boolean: bool,
    null: void,
    bytes: []const u8,
    text: []const u8,
    array: []Value,
    map: []Pair,
    tag: Tag,
};

/// The in-memory representation of an `any`-typed field: a decoded CBOR value tree
/// passed through unchanged on the wire.
pub const CsilValue = Value;

fn write_head(out: *std.ArrayList(u8), major: u8, n: u64) std.mem.Allocator.Error!void {
    const mt: u8 = major << 5;
    if (n < 24) {
        try out.append(mt | @as(u8, @intCast(n)));
    } else if (n < (1 << 8)) {
        try out.append(mt | 24);
        try out.append(@intCast(n));
    } else if (n < (1 << 16)) {
        try out.append(mt | 25);
        var b: [2]u8 = undefined;
        std.mem.writeInt(u16, &b, @intCast(n), .big);
        try out.appendSlice(&b);
    } else if (n < (1 << 32)) {
        try out.append(mt | 26);
        var b: [4]u8 = undefined;
        std.mem.writeInt(u32, &b, @intCast(n), .big);
        try out.appendSlice(&b);
    } else {
        try out.append(mt | 27);
        var b: [8]u8 = undefined;
        std.mem.writeInt(u64, &b, n, .big);
        try out.appendSlice(&b);
    }
}

fn w_uint(out: *std.ArrayList(u8), n: u64) std.mem.Allocator.Error!void {
    try write_head(out, 0, n);
}

fn w_int(out: *std.ArrayList(u8), x: i64) std.mem.Allocator.Error!void {
    if (x >= 0) {
        try write_head(out, 0, @intCast(x));
    } else {
        const mag: u64 = @intCast(-(x + 1));
        try write_head(out, 1, mag);
    }
}

fn w_text(out: *std.ArrayList(u8), s: []const u8) std.mem.Allocator.Error!void {
    try write_head(out, 3, s.len);
    try out.appendSlice(s);
}

fn w_bytes(out: *std.ArrayList(u8), s: []const u8) std.mem.Allocator.Error!void {
    try write_head(out, 2, s.len);
    try out.appendSlice(s);
}

fn w_bool(out: *std.ArrayList(u8), v: bool) std.mem.Allocator.Error!void {
    try out.append(if (v) 0xf5 else 0xf4);
}

fn w_null(out: *std.ArrayList(u8)) std.mem.Allocator.Error!void {
    try out.append(0xf6);
}

fn w_array_head(out: *std.ArrayList(u8), n: usize) std.mem.Allocator.Error!void {
    try write_head(out, 4, @as(u64, @intCast(n)));
}

fn w_map_head(out: *std.ArrayList(u8), n: usize) std.mem.Allocator.Error!void {
    try write_head(out, 5, @as(u64, @intCast(n)));
}

fn w_tag(out: *std.ArrayList(u8), n: u64) std.mem.Allocator.Error!void {
    try write_head(out, 6, n);
}

fn w_f64(out: *std.ArrayList(u8), x: f64) std.mem.Allocator.Error!void {
    try out.append(0xfb);
    var b: [8]u8 = undefined;
    std.mem.writeInt(u64, &b, @bitCast(x), .big);
    try out.appendSlice(&b);
}

fn w_f32(out: *std.ArrayList(u8), x: f32) std.mem.Allocator.Error!void {
    try out.append(0xfa);
    var b: [4]u8 = undefined;
    std.mem.writeInt(u32, &b, @bitCast(x), .big);
    try out.appendSlice(&b);
}

/// Encodes a decoded CBOR value tree verbatim — the passthrough an `any`-typed field
/// needs. The bytes reproduce what was decoded (including nested arrays/maps/tags).
fn w_value(out: *std.ArrayList(u8), v: Value) std.mem.Allocator.Error!void {
    switch (v) {
        .uint => |x| try w_uint(out, x),
        .int => |x| try w_int(out, x),
        .float => |x| try w_f64(out, x),
        .boolean => |x| try w_bool(out, x),
        .null => try w_null(out),
        .bytes => |s| try w_bytes(out, s),
        .text => |s| try w_text(out, s),
        .array => |arr| {
            try w_array_head(out, arr.len);
            for (arr) |csil_e| try w_value(out, csil_e);
        },
        .map => |m| {
            try w_map_head(out, m.len);
            for (m) |csil_e| {
                try w_value(out, csil_e.key);
                try w_value(out, csil_e.val);
            }
        },
        .tag => |t| {
            try w_tag(out, t.num);
            try w_value(out, t.content.*);
        },
    }
}

const Decoded = struct { value: Value, consumed: usize };
const Arg = struct { arg: u64, head: usize };

fn read_arg(b: []const u8, low: u8) CodecError!Arg {
    if (low < 24) return .{ .arg = low, .head = 1 };
    switch (low) {
        24 => {
            if (b.len < 2) return error.UnexpectedEof;
            return .{ .arg = b[1], .head = 2 };
        },
        25 => {
            if (b.len < 3) return error.UnexpectedEof;
            return .{ .arg = std.mem.readInt(u16, b[1..][0..2], .big), .head = 3 };
        },
        26 => {
            if (b.len < 5) return error.UnexpectedEof;
            return .{ .arg = std.mem.readInt(u32, b[1..][0..4], .big), .head = 5 };
        },
        27 => {
            if (b.len < 9) return error.UnexpectedEof;
            return .{ .arg = std.mem.readInt(u64, b[1..][0..8], .big), .head = 9 };
        },
        else => return error.Malformed,
    }
}

fn half_to_f64(h: u16) f64 {
    const sign: u32 = @as(u32, h & 0x8000) << 16;
    var exp: u32 = (h >> 10) & 0x1f;
    var mant: u32 = h & 0x3ff;
    var bits: u32 = undefined;
    if (exp == 0) {
        if (mant == 0) {
            bits = sign;
        } else {
            exp = 127 - 15 + 1;
            while ((mant & 0x400) == 0) {
                mant <<= 1;
                exp -= 1;
            }
            mant &= 0x3ff;
            bits = sign | (exp << 23) | (mant << 13);
        }
    } else if (exp == 0x1f) {
        bits = sign | 0x7f800000 | (mant << 13);
    } else {
        bits = sign | ((exp + (127 - 15)) << 23) | (mant << 13);
    }
    return @as(f64, @as(f32, @bitCast(bits)));
}

// The most elements a decoded array or map reserves before it reads them. The
// declared length is checked against the remaining input, but one input byte can
// become a much larger value, so reserving the full declared length lets a small
// frame reserve a large multiple of its size at every nesting level.
const prealloc_limit: usize = 1;

fn csil_decode_value(alloc: std.mem.Allocator, b: []const u8, depth: usize) CodecError!Decoded {
    if (depth > 64) return error.Malformed;
    if (b.len == 0) return error.UnexpectedEof;
    const ib = b[0];
    const major: u8 = ib >> 5;
    const low: u8 = ib & 0x1f;
    const h = try read_arg(b, low);
    const arg = h.arg;
    const n = h.head;
    switch (major) {
        0 => return .{ .value = .{ .uint = arg }, .consumed = n },
        1 => {
            if (arg > std.math.maxInt(i64)) return error.Malformed;
            return .{ .value = .{ .int = -1 - @as(i64, @intCast(arg)) }, .consumed = n };
        },
        2, 3 => {
            if (arg > b.len - n) return error.UnexpectedEof;
            const end = n + @as(usize, @intCast(arg));
            if (major == 3 and !std.unicode.utf8ValidateSlice(b[n..end])) return error.Malformed;
            const slice = try alloc.dupe(u8, b[n..end]);
            const value: Value = if (major == 2) .{ .bytes = slice } else .{ .text = slice };
            return .{ .value = value, .consumed = end };
        },
        4 => {
            if (arg > b.len - n) return error.UnexpectedEof;
            const count: usize = @intCast(arg);
            var items = try std.ArrayListUnmanaged(Value).initCapacity(alloc, @min(count, prealloc_limit));
            var off = n;
            var i: usize = 0;
            while (i < count) : (i += 1) {
                const d = try csil_decode_value(alloc, b[off..], depth + 1);
                try items.append(alloc, d.value);
                off += d.consumed;
            }
            return .{ .value = .{ .array = try items.toOwnedSlice(alloc) }, .consumed = off };
        },
        5 => {
            if (arg > b.len - n) return error.UnexpectedEof;
            const count: usize = @intCast(arg);
            var pairs = try std.ArrayListUnmanaged(Pair).initCapacity(alloc, @min(count, prealloc_limit));
            var off = n;
            var i: usize = 0;
            // Keys in canonical order cannot repeat, so only a map out of that order
            // pays for the hash set that finds a repeated key.
            var ascending = true;
            while (i < count) : (i += 1) {
                const k = try csil_decode_value(alloc, b[off..], depth + 1);
                if (!csil_shortest_head(b[off..])) return error.NonShortestMapKey;
                const raw_key = try alloc.dupe(u8, b[off .. off + k.consumed]);
                off += k.consumed;
                const v = try csil_decode_value(alloc, b[off..], depth + 1);
                off += v.consumed;
                if (pairs.items.len > 0 and std.mem.order(u8, pairs.items[pairs.items.len - 1].raw_key, raw_key) != .lt) {
                    ascending = false;
                }
                try pairs.append(alloc, .{ .key = k.value, .val = v.value, .raw_key = raw_key });
            }
            if (!ascending) {
                var seen: std.StringHashMapUnmanaged(void) = .{};
                defer seen.deinit(alloc);
                try seen.ensureTotalCapacity(alloc, @intCast(pairs.items.len));
                for (pairs.items) |p| {
                    if ((try seen.getOrPut(alloc, p.raw_key)).found_existing) return error.DuplicateKey;
                }
            }
            return .{ .value = .{ .map = try pairs.toOwnedSlice(alloc) }, .consumed = off };
        },
        6 => {
            const inner = try csil_decode_value(alloc, b[n..], depth + 1);
            const content = try alloc.create(Value);
            content.* = inner.value;
            return .{ .value = .{ .tag = .{ .num = arg, .content = content } }, .consumed = n + inner.consumed };
        },
        7 => switch (low) {
            20 => return .{ .value = .{ .boolean = false }, .consumed = n },
            21 => return .{ .value = .{ .boolean = true }, .consumed = n },
            22, 23 => return .{ .value = .{ .null = {} }, .consumed = n },
            25 => return .{ .value = .{ .float = half_to_f64(@intCast(arg)) }, .consumed = n },
            26 => return .{ .value = .{ .float = @as(f64, @as(f32, @bitCast(@as(u32, @intCast(arg))))) }, .consumed = n },
            27 => return .{ .value = .{ .float = @bitCast(arg) }, .consumed = n },
            else => return error.Malformed,
        },
        else => return error.Malformed,
    }
}

fn decode(alloc: std.mem.Allocator, b: []const u8) CodecError!Value {
    const d = try csil_decode_value(alloc, b, 0);
    if (d.consumed != b.len) return error.TrailingBytes;
    return d.value;
}

/// Whether the head at the start of `b` (already read once, so it is complete)
/// uses the shortest argument for its value. A key with a longer head has a
/// second byte form, so the key order check alone could accept it. A float head
/// (major 7) has no shorter form to compare with.
fn csil_shortest_head(b: []const u8) bool {
    const major = b[0] >> 5;
    if (major == 7) return true;
    const arg = read_arg(b, b[0] & 0x1f) catch return false;
    return switch (b[0] & 0x1f) {
        24 => arg.arg >= 24,
        25 => arg.arg > 0xff,
        26 => arg.arg > 0xffff,
        27 => arg.arg > 0xffff_ffff,
        else => true,
    };
}

/// A dynamic map must arrive with its encoded keys strictly ascending in bytewise
/// order. Each key is compared with the one before it, so the check is O(n).
fn csil_check_canonical(pairs: []const Pair) CodecError!void {
    var i: usize = 1;
    while (i < pairs.len) : (i += 1) {
        if (std.mem.order(u8, pairs[i - 1].raw_key, pairs[i].raw_key) != .lt) return error.NonCanonicalMapOrder;
    }
}

/// One encoded entry of a dynamic map inside a scratch buffer: the key is
/// `buf[start..key_end]`, the value runs on to `end`.
const CsilSpan = struct { start: usize, key_end: usize, end: usize };

fn csil_span_less(buf: []const u8, a: CsilSpan, b: CsilSpan) bool {
    return std.mem.order(u8, buf[a.start..a.key_end], buf[b.start..b.key_end]) == .lt;
}

/// Writes the entries of a dynamic map in canonical order: sorted by the bytes of
/// each encoded key (RFC 8949 section 4.2.1). A hash map iterates in no fixed
/// order, so the entries are encoded first and sorted by their key bytes.
fn csil_w_sorted_map(out: *std.ArrayList(u8), buf: []const u8, spans: []CsilSpan) std.mem.Allocator.Error!void {
    std.mem.sort(CsilSpan, spans, buf, csil_span_less);
    try w_map_head(out, spans.len);
    for (spans) |span| try out.appendSlice(buf[span.start..span.end]);
}

fn mget(m: Value, key: []const u8) ?Value {
    if (m != .map) return null;
    for (m.map) |p| {
        if (p.key == .text and std.mem.eql(u8, p.key.text, key)) return p.val;
    }
    return null;
}

fn csil_required_field(m: Value, key: []const u8) CodecError!Value {
    return mget(m, key) orelse error.MissingField;
}

fn as_i64(v: Value) CodecError!i64 {
    return switch (v) {
        .int => |x| x,
        .uint => |x| if (x > std.math.maxInt(i64)) error.WrongType else @intCast(x),
        else => error.WrongType,
    };
}

fn as_u64(v: Value) CodecError!u64 {
    return switch (v) {
        .uint => |x| x,
        .int => |x| if (x < 0) error.WrongType else @intCast(x),
        else => error.WrongType,
    };
}

fn as_f64(v: Value) CodecError!f64 {
    return switch (v) {
        .float => |x| x,
        .int => |x| @floatFromInt(x),
        .uint => |x| @floatFromInt(x),
        else => error.WrongType,
    };
}

fn as_bool(v: Value) CodecError!bool {
    return switch (v) {
        .boolean => |x| x,
        else => error.WrongType,
    };
}

fn as_text(v: Value) CodecError![]const u8 {
    return switch (v) {
        .text => |s| s,
        else => error.WrongType,
    };
}

fn as_bytes(v: Value) CodecError![]const u8 {
    return switch (v) {
        .bytes => |s| s,
        else => error.WrongType,
    };
}

fn calendar_date(s: []const u8) CodecError![]const u8 {
    if (s.len != 10 or s[4] != '-' or s[7] != '-') return error.WrongType;
    for (s, 0..) |c, i| {
        if (i != 4 and i != 7 and (c < '0' or c > '9')) return error.WrongType;
    }
    const year = std.fmt.parseInt(u16, s[0..4], 10) catch return error.WrongType;
    const month = std.fmt.parseInt(u8, s[5..7], 10) catch return error.WrongType;
    const day = std.fmt.parseInt(u8, s[8..10], 10) catch return error.WrongType;
    const leap = year % 4 == 0 and (year % 100 != 0 or year % 400 == 0);
    const days = [_]u8{ 31, if (leap) 29 else 28, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31 };
    if (month < 1 or month > 12 or day < 1 or day > days[month - 1]) return error.WrongType;
    return s;
}

fn as_tagged_text(v: Value, num: u64) CodecError![]const u8 {
    if (v != .tag or v.tag.num != num or v.tag.content.* != .text) return error.WrongType;
    return v.tag.content.text;
}

/// The longest canonical timestamp: `YYYY-MM-DDThh:mm:ss.fffffffffZ`.
const csil_timestamp_max_len = 30;

const CsilTimestampParts = struct { rfc3339: []const u8, epoch_seconds: i64 };

fn csil_timestamp_digits(s: []const u8, at: usize, width: usize) CodecError!i64 {
    if (at + width > s.len) return error.WrongType;
    var v: i64 = 0;
    for (s[at .. at + width]) |c| {
        if (c < '0' or c > '9') return error.WrongType;
        v = v * 10 + (c - '0');
    }
    return v;
}

fn csil_days_from_civil(year: i64, month: i64, day: i64) i64 {
    const y = if (month <= 2) year - 1 else year;
    const era = @divFloor(y, 400);
    const yoe = y - era * 400;
    const doy = @divFloor(153 * @mod(month + 9, 12) + 2, 5) + day - 1;
    const doe = yoe * 365 + @divFloor(yoe, 4) - @divFloor(yoe, 100) + doy;
    return era * 146097 + doe - 719468;
}

fn csil_timestamp_put(buf: []u8, at: usize, value: i64, width: usize) void {
    var v: u64 = @intCast(value);
    var k = width;
    while (k > 0) {
        k -= 1;
        buf[at + k] = '0' + @as(u8, @intCast(v % 10));
        v /= 10;
    }
}

/// `0001-01-01T00:00:00Z` and `9999-12-31T23:59:59Z` as epoch seconds.
const csil_epoch_first: i64 = -62135596800;
const csil_epoch_last: i64 = 253402300799;

const CsilInstant = struct { seconds: i64, nanos: i64 };

/// Reads the strict RFC 3339 form of the wire contract into UTC epoch seconds and
/// nanoseconds. The year must be 0001 to 9999 after conversion to UTC.
fn csil_timestamp_parse(s: []const u8) CodecError!CsilInstant {
    if (s.len < 20 or s[4] != '-' or s[7] != '-' or (s[10] != 'T' and s[10] != 't') or
        s[13] != ':' or s[16] != ':') return error.WrongType;
    const year = try csil_timestamp_digits(s, 0, 4);
    const month = try csil_timestamp_digits(s, 5, 2);
    const day = try csil_timestamp_digits(s, 8, 2);
    const hour = try csil_timestamp_digits(s, 11, 2);
    const minute = try csil_timestamp_digits(s, 14, 2);
    const second = try csil_timestamp_digits(s, 17, 2);
    const leap = @mod(year, 4) == 0 and (@mod(year, 100) != 0 or @mod(year, 400) == 0);
    const days = [_]i64{ 31, if (leap) 29 else 28, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31 };
    if (year < 1 or month < 1 or month > 12 or day < 1 or day > days[@intCast(month - 1)]) return error.WrongType;
    if (hour > 23 or minute > 59 or second > 59) return error.WrongType;
    var i: usize = 19;
    var nanos: i64 = 0;
    if (s[i] == '.') {
        i += 1;
        const start = i;
        while (i < s.len and s[i] >= '0' and s[i] <= '9') : (i += 1) {}
        var width = i - start;
        if (width < 1 or width > 9) return error.WrongType;
        nanos = try csil_timestamp_digits(s, start, width);
        while (width < 9) : (width += 1) nanos *= 10;
    }
    if (i >= s.len) return error.WrongType;
    var offset: i64 = 0;
    if ((s[i] == '+' or s[i] == '-') and i + 6 == s.len and s[i + 3] == ':') {
        const oh = try csil_timestamp_digits(s, i + 1, 2);
        const om = try csil_timestamp_digits(s, i + 4, 2);
        if (oh > 23 or om > 59) return error.WrongType;
        offset = oh * 3600 + om * 60;
        if (s[i] == '-') offset = -offset;
    } else if ((s[i] != 'Z' and s[i] != 'z') or i + 1 != s.len) {
        return error.WrongType;
    }
    const utc = csil_days_from_civil(year, month, day) * 86400 + hour * 3600 + minute * 60 + second - offset;
    if (utc < csil_epoch_first or utc > csil_epoch_last) return error.WrongType;
    return .{ .seconds = utc, .nanos = nanos };
}

/// Writes the canonical UTC text for an instant already known to lie in years
/// 0001 to 9999, so that both wire forms produce the same text.
fn csil_timestamp_write(utc: i64, nanos: i64, buf: *[csil_timestamp_max_len]u8) []const u8 {
    const z = @divFloor(utc, 86400) + 719468;
    const sod = @mod(utc, 86400);
    const era = @divFloor(z, 146097);
    const doe = z - era * 146097;
    const yoe = @divFloor(doe - @divFloor(doe, 1460) + @divFloor(doe, 36524) - @divFloor(doe, 146096), 365);
    const doy = doe - (365 * yoe + @divFloor(yoe, 4) - @divFloor(yoe, 100));
    const mp = @divFloor(5 * doy + 2, 153);
    const d = doy - @divFloor(153 * mp + 2, 5) + 1;
    const m = if (mp < 10) mp + 3 else mp - 9;
    const y = yoe + era * 400 + @as(i64, if (m <= 2) 1 else 0);
    csil_timestamp_put(buf, 0, y, 4);
    buf[4] = '-';
    csil_timestamp_put(buf, 5, m, 2);
    buf[7] = '-';
    csil_timestamp_put(buf, 8, d, 2);
    buf[10] = 'T';
    csil_timestamp_put(buf, 11, @divFloor(sod, 3600), 2);
    buf[13] = ':';
    csil_timestamp_put(buf, 14, @mod(@divFloor(sod, 60), 60), 2);
    buf[16] = ':';
    csil_timestamp_put(buf, 17, @mod(sod, 60), 2);
    var len: usize = 19;
    if (nanos != 0) {
        // The fewest of 3, 6, or 9 digits that hold the value exactly, so every
        // peer writes the same bytes for the same instant.
        const width: usize = if (@mod(nanos, 1_000_000) == 0) 3 else if (@mod(nanos, 1000) == 0) 6 else 9;
        const scaled = if (width == 3) @divFloor(nanos, 1_000_000) else if (width == 6) @divFloor(nanos, 1000) else nanos;
        buf[len] = '.';
        csil_timestamp_put(buf, len + 1, scaled, width);
        len += 1 + width;
    }
    buf[len] = 'Z';
    return buf[0 .. len + 1];
}

/// Validates the strict RFC 3339 form of the wire contract and writes the canonical
/// UTC spelling into `buf`, so equal instants compare equal as text.
fn csil_timestamp_text(s: []const u8, buf: *[csil_timestamp_max_len]u8, epoch: *i64) CodecError![]const u8 {
    const instant = try csil_timestamp_parse(s);
    epoch.* = instant.seconds;
    return csil_timestamp_write(instant.seconds, instant.nanos, buf);
}

/// Decoded text that is already canonical is borrowed as is; only a value that
/// needs normalizing costs an allocation.
fn csil_as_timestamp(alloc: std.mem.Allocator, v: Value) CodecError!CsilTimestampParts {
    const raw = try as_tagged_text(v, 0);
    var buf: [csil_timestamp_max_len]u8 = undefined;
    var epoch: i64 = 0;
    const canonical = try csil_timestamp_text(raw, &buf, &epoch);
    const text = if (std.mem.eql(u8, canonical, raw)) raw else try alloc.dupe(u8, canonical);
    return .{ .rfc3339 = text, .epoch_seconds = epoch };
}

/// A caller-built value is normalized too, so the wire never carries an offset,
/// lowercase separators, or a non-minimal fraction.
fn csil_w_timestamp(out: *std.ArrayList(u8), text: []const u8) CodecError!void {
    var buf: [csil_timestamp_max_len]u8 = undefined;
    var epoch: i64 = 0;
    const canonical = try csil_timestamp_text(text, &buf, &epoch);
    try w_tag(out, 0);
    try w_text(out, canonical);
}

/// `cddl_time`: tag 1 around epoch seconds, kept as the same canonical text as a
/// `timestamp` so both wire forms compare equal for one instant.
fn csil_as_epoch(alloc: std.mem.Allocator, v: Value) CodecError!CsilTimestampParts {
    if (v != .tag or v.tag.num != 1) return error.WrongType;
    var seconds: i64 = 0;
    var units: i64 = 0;
    switch (v.tag.content.*) {
        .uint => |n| {
            if (n > @as(u64, @intCast(csil_epoch_last))) return error.WrongType;
            seconds = @intCast(n);
        },
        .int => |n| seconds = n,
        .float => |value| {
            // The range test also refuses NaN and infinity, and it comes before
            // the conversion to an integer, which panics out of range.
            const low: f64 = @floatFromInt(csil_epoch_first - 1);
            const high: f64 = @floatFromInt(csil_epoch_last + 1);
            if (!(value >= low and value <= high)) return error.WrongType;
            const whole = @floor(value);
            seconds = @intFromFloat(whole);
            // Two operations, not a fused multiply-add, which can round differently.
            const scaled = (value - whole) * 1e9;
            units = @intFromFloat(@floor(scaled + 0.5));
            if (units == 1_000_000_000) {
                seconds += 1;
                units = 0;
            }
        },
        else => return error.WrongType,
    }
    if (seconds < csil_epoch_first or seconds > csil_epoch_last) return error.WrongType;
    var buf: [csil_timestamp_max_len]u8 = undefined;
    const text = try alloc.dupe(u8, csil_timestamp_write(seconds, units, &buf));
    return .{ .rfc3339 = text, .epoch_seconds = seconds };
}

fn csil_w_epoch(out: *std.ArrayList(u8), text: []const u8) CodecError!void {
    const instant = try csil_timestamp_parse(text);
    try w_tag(out, 1);
    if (instant.nanos == 0) return w_int(out, instant.seconds);
    const seconds: f64 = @floatFromInt(instant.seconds);
    const fraction = @as(f64, @floatFromInt(instant.nanos)) / 1e9;
    try w_f64(out, seconds + fraction);
}

const Decimal = struct { exp: i64, mant: i64 };

fn as_decimal(v: Value) CodecError!Decimal {
    if (v != .tag or v.tag.num != 4 or v.tag.content.* != .array or v.tag.content.array.len != 2) {
        return error.WrongType;
    }
    return .{
        .exp = try as_i64(v.tag.content.array[0]),
        .mant = try as_i64(v.tag.content.array[1]),
    };
}
"#;

// ---- embedded helper files ------------------------------------------------

/// CsilDecimal: the exact base-10 `decimal` core type (CBOR tag 4, a two-element
/// `[exponent, mantissa]` array). Self-contained; the host needs no decimal lib.
const CSIL_DECIMAL_ZIG: &str = "\
// Generated CSIL exact-decimal helper.
// Code generated by csilgen; DO NOT EDIT.

/// CsilDecimal is the exact, base-10 `decimal` core type. On the wire it is CBOR
/// tag 4 (decimal fraction): a two-element array [exponent, mantissa] whose value
/// is mantissa * 10^exponent. The value is kept as exact integers, never a float,
/// so no precision is lost. A host needing arbitrary precision can widen mantissa
/// to a bignum; the 64-bit form covers the common case without a dependency.
pub const CsilDecimal = struct {
    exponent: i64,
    mantissa: i64,
};
";

/// CsilTimestamp: the `timestamp` (CBOR tag 0) and `cddl_time` (CBOR tag 1) core
/// type, held as RFC3339 UTC text. Kept
/// as the canonical RFC3339 string plus its epoch-seconds value for comparison.
const CSIL_TIMESTAMP_ZIG: &str = "\
// Generated CSIL timestamp helper.
// Code generated by csilgen; DO NOT EDIT.

/// CsilTimestamp is the `timestamp` core type (CBOR tag 0, an RFC3339 UTC string
/// on the wire) and the `cddl_time` core type (CBOR tag 1, epoch seconds on the
/// wire). Decode keeps the canonical UTC text (offset applied, uppercase
/// `T`/`Z`, fraction of 0, 3, 6, or 9 digits) so that equal instants compare equal
/// with `std.mem.eql`, and keeps text rather than a struct of fields so that all
/// nine fraction digits survive. Encode normalizes caller text the same way and
/// fails on text that is not a strict RFC3339 timestamp. `epoch_seconds` is set
/// on decode for ordering; encode reads only `rfc3339`.
pub const CsilTimestamp = struct {
    rfc3339: []const u8,
    epoch_seconds: i64,
};
";

#[cfg(test)]
mod tests;
