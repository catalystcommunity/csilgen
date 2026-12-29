//! OCaml code generator for csilgen (WASM module).
//!
//! Discovered dynamically as `--target ocaml` from `csilgen_ocaml_generator.wasm`.
//! Emits idiomatic OCaml *source* — records and Capitalized-constructor variants
//! behind a `types.mli` interface, services as modules with verbose + compact
//! routers, and a transport seam — but never the wire bytes (those live in
//! `transports/ocaml/`).

use convert_case::{Case, Casing};
use csilgen_common::{
    ChoiceClass, CsilGroupEntry, CsilGroupExpression, CsilGroupKey, CsilLiteralValue,
    CsilOccurrence, CsilRuleType, CsilServiceDefinition, CsilServiceDirection,
    CsilServiceOperation, CsilSpecSerialized, CsilTypeExpression, GeneratedFile, GenerationStats,
    GeneratorCapability, GeneratorConfig, GeneratorMetadata, WasmGeneratorInput,
    WasmGeneratorOutput, wasm_interface::*,
};

// ---------------------------------------------------------------------------
// WASM exports
// ---------------------------------------------------------------------------

#[unsafe(no_mangle)]
pub extern "C" fn get_metadata() -> *const u8 {
    let metadata = GeneratorMetadata {
        name: "ocaml-generator".to_string(),
        version: "1.0.0".to_string(),
        description: "OCaml code generator".to_string(),
        target: "ocaml".to_string(),
        capabilities: vec![
            GeneratorCapability::BasicTypes,
            GeneratorCapability::ComplexStructures,
            GeneratorCapability::Services,
            GeneratorCapability::FieldMetadata,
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

fn process_generation(input_ptr: *const u8, input_len: usize) -> Result<WasmGeneratorOutput, i32> {
    if input_ptr.is_null() || input_len == 0 || input_len > MAX_INPUT_SIZE {
        return Err(error_codes::INVALID_INPUT);
    }
    let input_slice = unsafe { std::slice::from_raw_parts(input_ptr, input_len) };
    let input_str = std::str::from_utf8(input_slice).map_err(|_| error_codes::INVALID_INPUT)?;
    let input: WasmGeneratorInput =
        serde_json::from_str(input_str).map_err(|_| error_codes::SERIALIZATION_ERROR)?;

    generate_output(&input)
}

fn generate_output(input: &WasmGeneratorInput) -> Result<WasmGeneratorOutput, i32> {
    let renamed = prepare_spec(&input.csil_spec);
    let files =
        generate_renamed(&renamed, &input.config).map_err(|_| error_codes::GENERATION_ERROR)?;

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
        warnings: csilgen_common::rename_warnings(&renamed, &input.config.target),
        stats,
    })
}

// ---------------------------------------------------------------------------
// Sub-target surface
// ---------------------------------------------------------------------------

/// Which surface a sub-target emits. `ocaml`/`ocaml-server` emit handler records
/// and routers; `ocaml-client` emits transport-agnostic call functions;
/// `ocaml-typesonly` emits only the type declarations.
enum Surface {
    Server,
    Client,
    TypesOnly,
}

fn resolve_surface(target: &str) -> Result<Surface, i32> {
    match target {
        "ocaml" | "ocaml-server" => Ok(Surface::Server),
        "ocaml-client" => Ok(Surface::Client),
        "ocaml-typesonly" => Ok(Surface::TypesOnly),
        _ => Err(error_codes::GENERATION_ERROR),
    }
}

/// Snake-case names a rule must never take: a rule named after one of these hides
/// the Stdlib type the generated code names unqualified. [is_reserved_type_name]
/// adds the names the package declares only for some specs.
const RESERVED_TYPE_NAMES: &[&str] = &[
    "result", "option", "list", "string", "bytes", "bool", "float", "unit",
];

/// Whether `codec.ml` gives the rule its own `encode_<t>`/`decode_<t>` pair and the
/// `encode_<t>_bytes`/`decode_<t>_bytes` wrappers. The codec emitter and the name
/// reservation both ask this, so a name is reserved exactly when its item exists.
fn has_own_codec(rule_type: &CsilRuleType) -> bool {
    matches!(
        rule_type,
        CsilRuleType::GroupDef(_)
            | CsilRuleType::TypeChoice(_)
            | CsilRuleType::TypeDef(CsilTypeExpression::Group(_) | CsilTypeExpression::Choice(_))
    )
}

/// The OCaml type names of the rules for which [has_own_codec] holds.
fn own_codec_names(spec: &CsilSpecSerialized) -> std::collections::HashSet<String> {
    spec.rules
        .iter()
        .filter(|rule| has_own_codec(&rule.rule_type))
        .map(|rule| ocaml_type_name(&rule.name))
        .collect()
}

/// The `Codec` function suffix that (de)serializes one reply-variant operation
/// boundary as bytes, and whether that is a per-operation `<stem>_<role>` helper
/// the codec must emit. When the boundary is the rule whose own codec already has
/// the helper's name (`RpIssueAttestationRequest` for `Rp.issue-attestation`), the
/// operation uses that rule's `_bytes` wrapper and emits no helper, so the rule
/// keeps its name. Every other boundary keeps its helper.
fn op_boundary_codec(
    stem: &str,
    role: &str,
    boundary: &CsilTypeExpression,
    own_codecs: &std::collections::HashSet<String>,
) -> (String, bool) {
    let helper = format!("{stem}_{role}");
    if let CsilTypeExpression::Reference(name) = boundary {
        let tn = ocaml_type_name(name);
        if tn == helper && own_codecs.contains(&tn) {
            return (format!("{tn}_bytes"), false);
        }
    }
    (helper, true)
}

/// The per-operation stem of the codec helpers for `service`'s `op`.
fn op_stem(service: &str, op: &CsilServiceOperation) -> String {
    ocaml_ident(&format!("{service}_{}", op.name))
}

/// Value names the codec defines beside the rules' own codecs: the `_bytes`
/// wrappers and the per-operation helpers that [op_boundary_codec] says are
/// emitted. A rule whose own `encode_`/`decode_` functions take one of these names
/// breaks the build (`_bytes` wrappers) or is silently shadowed in `Codec` by the
/// operation helper defined after it. `<Arm>_refusal` is not here: exceptions live
/// in `Codec` and choice constructors in `Types`, so the two never meet.
fn derived_value_names(spec: &CsilSpecSerialized) -> std::collections::HashSet<String> {
    let own_codecs = own_codec_names(spec);
    let mut derived: std::collections::HashSet<String> =
        own_codecs.iter().map(|tn| format!("{tn}_bytes")).collect();
    for (service, op, arms) in spec.rpc_operations() {
        let stem = op_stem(service, op);
        let mut helpers = vec![op_boundary_codec(&stem, "success", &arms[0], &own_codecs)];
        if !op_input_is_null(&op.input_type) {
            helpers.push(op_boundary_codec(
                &stem,
                "request",
                &op.input_type,
                &own_codecs,
            ));
        }
        derived.extend(
            helpers
                .into_iter()
                .filter_map(|(name, emitted)| emitted.then_some(name)),
        );
        // The reply encoder takes a `result`, so it never is a rule's own codec.
        derived.insert(format!("{stem}_reply"));
    }
    derived
}

/// Snake-case names of the rules that are an error arm of a reply-variant
/// operation. Such an arm becomes a polymorphic-variant tag of the typed client,
/// which already uses `` `Transport `` and `` `Decode `` for its own errors.
fn error_arm_names(spec: &CsilSpecSerialized) -> std::collections::HashSet<String> {
    spec.rpc_operations()
        .flat_map(|(_, _, arms)| arms[1..].iter())
        .filter_map(|arm| arm.rpc_variant_name())
        .map(ocaml_type_name)
        .collect()
}

/// The rule names a rule must not take in this spec: the Stdlib types always, the
/// package's own `client`/`handler`/`outcome` types only when a service emits them,
/// and the client's error tags only for an error arm.
fn is_reserved_type_name(spec: &CsilSpecSerialized, ident: &str) -> bool {
    match ident {
        "client" | "handler" | "outcome" => spec
            .rules
            .iter()
            .any(|rule| matches!(rule.rule_type, CsilRuleType::ServiceDef(_))),
        "transport" | "decode" => error_arm_names(spec).contains(ident),
        _ => RESERVED_TYPE_NAMES.contains(&ident),
    }
}

/// The spec every emitter reads: operation unions and inline composites hoisted to
/// named rules first, so the renames below also check every synthesized name. A
/// synthesized rule comes after the user's rules, so a clash renames it, not them.
fn prepare_spec(spec: &CsilSpecSerialized) -> CsilSpecSerialized {
    let mut spec = hoist_op_record_boundaries(&csilgen_common::hoist_op_union_boundaries(spec));
    spec.supply_implicit_service_error();
    // `hoist_all_literal_choices: true` because OCaml has no anonymous sum-type field
    // syntax: even a closed all-literal choice must be a named `type`.
    let hoisted = csilgen_common::hoist_inline_composites(
        &spec,
        csilgen_common::HoistOptions {
            hoist_all_literal_choices: true,
        },
    );
    rename_for_ocaml(&hoisted)
}

/// Gives a name to each operation input or output that is an inline record
/// (`get: { id: int } -> Product`). OCaml has no anonymous record type, so such a
/// boundary would have no type and no codec. The new rule is a `TypeDef` named
/// `<Service><Op>Input`/`Output`, the same names `hoist_op_union_boundaries` gives
/// a union, with a digit suffix when that name is taken. The wire is unchanged: the
/// named record encodes as the inline one did.
fn hoist_op_record_boundaries(spec: &CsilSpecSerialized) -> CsilSpecSerialized {
    let key = |name: &str| -> String {
        name.chars()
            .filter(char::is_ascii_alphanumeric)
            .map(|c| c.to_ascii_lowercase())
            .collect()
    };
    let mut used: std::collections::HashSet<String> =
        spec.rules.iter().map(|rule| key(&rule.name)).collect();
    let mut out = spec.clone();
    let mut synth = Vec::new();
    for rule in &mut out.rules {
        let service_name = rule.name.clone();
        let CsilRuleType::ServiceDef(service) = &mut rule.rule_type else {
            continue;
        };
        for op in &mut service.operations {
            let position = op.position.clone();
            let op_name = op.name.clone();
            for (boundary, suffix) in [
                (&mut op.input_type, "Input"),
                (&mut op.output_type, "Output"),
            ] {
                if !matches!(boundary, CsilTypeExpression::Group(_)) {
                    continue;
                }
                let base = format!(
                    "{}{}{suffix}",
                    service_name.to_case(Case::Pascal),
                    op_name.to_case(Case::Pascal)
                );
                let mut name = base.clone();
                let mut n = 2;
                while used.contains(&key(&name)) {
                    name = format!("{base}{n}");
                    n += 1;
                }
                used.insert(key(&name));
                synth.push(csilgen_common::CsilRule {
                    name: name.clone(),
                    rule_type: CsilRuleType::TypeDef(boundary.clone()),
                    position: position.clone(),
                    doc_comments: Vec::new(),
                });
                *boundary = CsilTypeExpression::Reference(name);
            }
        }
    }
    out.rules.extend(synth);
    out
}

/// Renames every rule whose OCaml name is reserved, derived from another rule, or
/// equal to another rule's (`Value` and `value` are both type `value`; error arms
/// `Foo_bar` and `FooBar` would both be module/tag `Foo_bar`, which is the
/// capitalized type name, so one comparison covers both). Services are modules, a
/// namespace apart from types, so a service only clashes with another service.
fn rename_for_ocaml(spec: &CsilSpecSerialized) -> CsilSpecSerialized {
    let derived = derived_value_names(spec);
    let reserved = csilgen_common::rename_reserved(spec, |name| {
        let ident = ocaml_type_name(name);
        is_reserved_type_name(spec, &ident) || derived.contains(&ident)
    });
    let services: std::collections::HashSet<String> = reserved
        .rules
        .iter()
        .filter(|rule| matches!(rule.rule_type, CsilRuleType::ServiceDef(_)))
        .map(|rule| rule.name.clone())
        .collect();
    csilgen_common::rename_ident_collisions(&reserved, |name| {
        if services.contains(name) {
            format!("module {}", ocaml_module_name(name))
        } else {
            ocaml_type_name(name)
        }
    })
}

#[cfg(test)]
fn generate_ocaml(
    spec: &CsilSpecSerialized,
    config: &GeneratorConfig,
) -> Result<Vec<GeneratedFile>, i32> {
    generate_renamed(&prepare_spec(spec), config)
}

/// `spec` must already be through `prepare_spec`.
fn generate_renamed(
    spec: &CsilSpecSerialized,
    config: &GeneratorConfig,
) -> Result<Vec<GeneratedFile>, i32> {
    let surface = resolve_surface(config.target.as_str())?;
    let mut files = Vec::new();

    // `prepare_spec` already hoisted every inline composite, so every emitter below
    // agrees on the same synthesized names.

    // Types are shared by every surface (the client/server reference them), so the
    // typesonly surface is simply "stop after types".
    let (types_ml, types_mli) = generate_types(spec);
    if !types_ml.trim().is_empty() {
        files.push(GeneratedFile {
            path: "types.ml".to_string(),
            content: types_ml,
        });
        files.push(GeneratedFile {
            path: "types.mli".to_string(),
            content: types_mli,
        });
    }

    // Per-type CBOR (de)serializers make the generated records usable over the wire
    // without a hand-written codec; the typed client below calls them. The codec's
    // canonical-CBOR value model lives in its own `csil_cbor.ml` so the `any` core
    // type (a `Csil_cbor.t` field in `types.ml`) shares the codec's value type.
    let codec = generate_codec(spec);
    // `types.ml` names `Csil_cbor.t` for an `any` value even when no codec is emitted.
    if codec.is_some() || files.iter().any(|f| f.content.contains("Csil_cbor.")) {
        files.push(GeneratedFile {
            path: "csil_cbor.ml".to_string(),
            content: CSIL_CBOR_OCAML.to_string(),
        });
    }
    if let Some(codec) = codec {
        files.push(GeneratedFile {
            path: "codec.ml".to_string(),
            content: codec,
        });
    }

    let has_services = spec
        .rules
        .iter()
        .any(|r| matches!(r.rule_type, CsilRuleType::ServiceDef(_)));

    // A package's `genquickstart.md` demonstrates both the calling side (the RPC and
    // Datagrams sections, over `Client`) and the handling side (the Events section,
    // over `Services`), so a package must carry both surfaces for its own quickstart
    // to compile — regardless of which surface was requested. A flat (non-package)
    // build stays byte-identical: it emits only the requested surface.
    let pkg_mode = package_requested(config);
    let want_client =
        matches!(surface, Surface::Client) || (pkg_mode && !matches!(surface, Surface::TypesOnly));
    let want_server =
        matches!(surface, Surface::Server) || (pkg_mode && !matches!(surface, Surface::TypesOnly));
    if has_services {
        if want_client {
            files.push(GeneratedFile {
                path: "client.ml".to_string(),
                content: generate_client(spec),
            });
        }
        if want_server {
            files.push(GeneratedFile {
                path: "services.ml".to_string(),
                content: generate_services(spec),
            });
        }
    }

    // Package mode is orthogonal to the surface: it relocates whatever the surface
    // produced into a `lib/` directory and adds the dune/opam scaffolding so the
    // output directory is itself a buildable, publishable package. The default
    // (flat) output is left byte-identical when the option is absent.
    if package_requested(config) {
        let pkg = package_name(spec, config);
        let version = package_version(config);
        return Ok(wrap_as_package(
            spec,
            files,
            &pkg,
            &version,
            emit_readme_enabled(config),
            wanted_transports(config),
        ));
    }

    Ok(files)
}

// ---------------------------------------------------------------------------
// Self-contained package mode
// ---------------------------------------------------------------------------

/// Whether `config.options["emit_packages"]` requests an OCaml package. The option
/// is a JSON array shared across generators, so it is parsed defensively: a missing
/// key, a non-array value, or non-string elements all mean "not requested" rather
/// than an error, and a list that names other languages but not `"ocaml"` leaves
/// the OCaml output untouched.
fn package_requested(config: &GeneratorConfig) -> bool {
    config
        .options
        .get("emit_packages")
        .and_then(|v| v.as_array())
        .is_some_and(|arr| arr.iter().filter_map(|e| e.as_str()).any(|s| s == "ocaml"))
}

/// The opam/dune package and library name. Taken from `package_name` when the
/// option is a non-empty string, else derived from the first service's name, else
/// the `"csilgen_client"` default. Always sanitized to a valid OCaml library name
/// because dune rejects a `name`/`public_name` that is not a lowercase,
/// underscore-joined identifier beginning with a letter.
fn package_name(spec: &CsilSpecSerialized, config: &GeneratorConfig) -> String {
    let configured = config
        .options
        .get("package_name")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let base = match configured {
        // A path-style `package_name` (e.g. a Go module path) is the cross-ecosystem
        // source of truth; opam wants only its tail. See `package_name_last_segment`.
        Some(name) => csilgen_common::package_name_last_segment(name).to_string(),
        None => derive_package_name(spec),
    };
    sanitize_lib_name(&base)
}

/// A package name derived from the spec when none is configured: the first declared
/// service's name (so a single-service spec yields a recognizable package), falling
/// back to the conventional default for a service-less spec.
fn derive_package_name(spec: &CsilSpecSerialized) -> String {
    spec.rules
        .iter()
        .find_map(|r| match &r.rule_type {
            CsilRuleType::ServiceDef(_) => Some(r.name.clone()),
            _ => None,
        })
        .unwrap_or_else(|| "csilgen_client".to_string())
}

/// Coerce an arbitrary name into a valid OCaml library / opam package name:
/// snake_case (lowercase, underscore-joined), stripped of any non-alphanumeric
/// character, and forced to begin with a letter (a leading digit or empty result is
/// prefixed) so dune accepts it as both a `public_name` and an `.opam` basename.
fn sanitize_lib_name(name: &str) -> String {
    let snake = name.to_case(Case::Snake);
    let cleaned: String = snake
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '_')
        .collect();
    let needs_prefix = cleaned
        .chars()
        .next()
        .is_none_or(|c| !c.is_ascii_alphabetic());
    if needs_prefix {
        format!("csil_{cleaned}")
    } else {
        cleaned
    }
}

/// The package version: the `package_version` option when a non-empty string, else
/// the conventional initial `0.1.0`.
fn package_version(config: &GeneratorConfig) -> String {
    config
        .options
        .get("package_version")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("0.1.0")
        .to_string()
}

/// Whether the package README should be emitted. Only an explicit `emit_readme: false`
/// opts out; any other value (absent, non-bool, or `true`) keeps the README.
fn emit_readme_enabled(config: &GeneratorConfig) -> bool {
    config.options.get("emit_readme").and_then(|v| v.as_bool()) != Some(false)
}

/// Relocate the generated modules into `lib/` and prepend the dune/opam scaffolding
/// that turns the output directory into a standalone package, plus a copy-paste
/// `genquickstart.md` Quickstart. The generated codec is self-contained, so the emitted
/// library declares no third-party dependencies.
fn wrap_as_package(
    spec: &CsilSpecSerialized,
    files: Vec<GeneratedFile>,
    pkg: &str,
    version: &str,
    emit_readme: bool,
    transports: (bool, bool, bool),
) -> Vec<GeneratedFile> {
    let mut out = Vec::with_capacity(files.len() + 4);
    out.push(GeneratedFile {
        path: "dune-project".to_string(),
        content: dune_project_file(pkg),
    });
    out.push(GeneratedFile {
        path: format!("{pkg}.opam"),
        content: opam_file(pkg, version),
    });
    // The README is opt-out: an explicit `emit_readme: false` suppresses it, while an
    // absent, non-bool, or `true` value keeps the default emission.
    if emit_readme {
        out.push(GeneratedFile {
            path: "genquickstart.md".to_string(),
            content: readme(spec, pkg, transports),
        });
    }
    out.push(GeneratedFile {
        path: "lib/dune".to_string(),
        content: lib_dune_file(pkg),
    });
    for file in files {
        out.push(GeneratedFile {
            path: format!("lib/{}", file.path),
            content: file.content,
        });
    }
    out
}

fn dune_project_file(pkg: &str) -> String {
    // The `.opam` file is emitted directly (not generated by dune), so the project
    // only declares the lang and name; the package surface comes from the opam file.
    format!("(lang dune 3.0)\n(name {pkg})\n")
}

/// A minimal but valid opam 2.0 package file. Its basename is the package name, which
/// is the package dune resolves the library's `public_name` against; the consumer
/// edits the placeholder metadata before publishing.
fn opam_file(pkg: &str, version: &str) -> String {
    format!(
        "opam-version: \"2.0\"\n\
         version: \"{version}\"\n\
         synopsis: \"Generated CSIL bindings ({pkg})\"\n\
         description: \"OCaml types and CBOR codec generated by csilgen.\"\n\
         maintainer: \"csilgen\"\n\
         authors: \"csilgen\"\n\
         license: \"Apache-2.0\"\n\
         homepage: \"https://github.com/catalystcommunity/csilgen\"\n\
         bug-reports: \"https://github.com/catalystcommunity/csilgen/issues\"\n\
         depends: [\n  \"ocaml\"\n  \"dune\" {{>= \"3.0\"}}\n]\n\
         build: [\n  [\"dune\" \"build\" \"-p\" name \"-j\" jobs]\n]\n"
    )
}

/// The library `dune` stanza. The generated modules are the only sources in `lib/`,
/// so dune's default module discovery covers them; the `public_name` makes the
/// library installable under the package name.
fn lib_dune_file(pkg: &str) -> String {
    format!("(library\n (name {pkg})\n (public_name {pkg}))\n")
}

// ---------------------------------------------------------------------------
// Package README + CSIL-RPC Quickstart
// ---------------------------------------------------------------------------

/// Which transport sections the consumer wants in `genquickstart.md`. The
/// `genquickstart_transports` option is a JSON array subset of
/// `["rpc","events","datagrams"]`; unknown entries are ignored, and an absent or empty
/// value means "all three". Sections always render in a fixed order.
fn wanted_transports(config: &GeneratorConfig) -> (bool, bool, bool) {
    let listed = match config.options.get("genquickstart_transports") {
        Some(serde_json::Value::Array(items)) => {
            let names: Vec<&str> = items.iter().filter_map(|v| v.as_str()).collect();
            let has = |t: &str| names.contains(&t);
            // An array that names none of the known transports (all unknown, or empty)
            // falls back to all three rather than an empty doc.
            if has("rpc") || has("events") || has("datagrams") {
                Some((has("rpc"), has("events"), has("datagrams")))
            } else {
                None
            }
        }
        _ => None,
    };
    listed.unwrap_or((true, true, true))
}

/// The package genquickstart: a transport-by-transport Quickstart over the official
/// `csilgen-transport` library. The generated codec owns CBOR (de)serialization and the
/// library owns the envelope/framing/lifecycle; you supply only a *carrier* that moves
/// bytes. Each requested section (CSIL-RPC over HTTP, CSIL-Events over TLS,
/// CSIL-Datagrams over UDP) is a complete, copy-paste example built on the library.
fn readme(spec: &CsilSpecSerialized, pkg: &str, transports: (bool, bool, bool)) -> String {
    // dune wraps the library under a single Capitalized module of the library name, so
    // the generated `Types`/`Codec`/`Client`/`Services` are reached as `<Root>.Types`,
    // etc.; the transport library is `Csilgen_transport`.
    let root = capitalize(pkg);
    let mut out = format!(
        "# {pkg}\n\n\
         Generated by csilgen. A typed CSIL client: the generated codec owns CBOR\n\
         (de)serialization and the official `csilgen-transport` library owns the\n\
         envelope, framing, and connection lifecycle. You supply only a *carrier* that\n\
         moves bytes, so the same typed surface rides HTTP, TLS, a WebSocket, QUIC, or\n\
         raw UDP unchanged.\n\n\
         ## Consume\n\n\
         This is a dune/opam package. Depend on it, the transport library, and the\n\
         stdlib `unix` library (the example carriers' socket I/O) from your\n\
         executable's `dune`:\n\n\
         ```\n\
         (executable\n \
         (name main)\n \
         (libraries {pkg} csilgen-transport unix))\n\
         ```\n\n\
         <!-- TODO: `csilgen-transport` is not yet published — vendor it or pin a git\n\
              source until it lands in an opam repository, then `opam install {pkg}`. -->\n\n"
    );
    let (rpc, events, datagrams) = transports;
    let unary = first_unary_example(spec);
    let channel = first_channel_example(spec);
    if rpc {
        out.push_str(&rpc_section(
            &root,
            unary.as_ref(),
            spec.rpc_operations().next().is_some(),
        ));
    }
    if events {
        out.push_str(&events_section(&root, channel.as_ref()));
    }
    if datagrams {
        out.push_str(&datagrams_section(&root, unary.as_ref()));
    }
    out
}

/// The pieces a unary (`->`) example needs: the service module (under `Client`), the
/// call function, a compiling sample request `(literal, type-name)` (None for a
/// request-less op), the request/response codec type names (so the datagram section can
/// name `encode_<t>_bytes`/`decode_<t>_bytes`), and the op's datagram ordinal.
struct UnaryExample {
    typed_reply: bool,
    service_module: String,
    fn_name: String,
    sample: Option<(String, String)>,
    req_codec: Option<String>,
    res_codec: Option<String>,
    op_ord: i64,
}

/// The first service (in declared order) with a unary op whose success type — and, when
/// present, request type — is a record the generated codec covers, so the example can
/// call the clean typed client form. `None` for a serviceless / non-record-op spec.
fn first_unary_example(spec: &CsilSpecSerialized) -> Option<UnaryExample> {
    let records = codec_record_names(spec);
    for rule in &spec.rules {
        let CsilRuleType::ServiceDef(service) = &rule.rule_type else {
            continue;
        };
        for op in &service.operations {
            if !matches!(op.direction, CsilServiceDirection::Unidirectional) {
                continue;
            }
            let res_codec = op_codec_type(&success_type(op.success_output()), &records);
            if res_codec.is_none() {
                continue;
            }
            let null_in = op_input_is_null(&op.input_type);
            let (sample, req_codec) = if null_in {
                (None, None)
            } else {
                // The request must be a record the codec covers, so the typed client
                // method takes the value directly (no consumer-supplied closures).
                let CsilTypeExpression::Reference(name) = &op.input_type else {
                    continue;
                };
                let group = ocaml_find_record(spec, name)?;
                (
                    Some((ocaml_record_literal(spec, group), ocaml_type_name(name))),
                    op_codec_type(&op.input_type, &records),
                )
            };
            return Some(UnaryExample {
                typed_reply: op.rpc_reply_arms().is_some(),
                service_module: ocaml_module_name(&rule.name),
                fn_name: ocaml_ident(&op.name),
                sample,
                req_codec,
                res_codec,
                // The datagram ordinal is the op's @wire-id when present; otherwise a
                // channel-agreed placeholder the user fills in.
                op_ord: op.wire_id.map(|id| id as i64).unwrap_or(1),
            });
        }
    }
    None
}

/// CSIL-RPC over HTTP: a carrier implementing the generated `Client` transport seam that
/// builds/parses the envelope with the library's `Rpc.encode_request`/`Rpc.decode_response`
/// (never hand-rolled) and POSTs it to `{base}/csil/v1/rpc` over the stdlib `unix`
/// library. The typed client decodes the success payload; a non-zero transport status
/// (`Rpc.as_transport_error`) and the `ServiceError` application arm are surfaced
/// distinctly.
fn rpc_section(root: &str, ex: Option<&UnaryExample>, multi_arm: bool) -> String {
    let mut out = String::from("## CSIL-RPC (HTTP)\n\n");
    out.push_str(
        "Request/response. The library owns the envelope (`Rpc.encode_request`/\n\
         `Rpc.decode_response`); you bring a carrier that moves bytes. The `unix`-socket\n\
         HTTP carrier below is just one example — swap it for any HTTP client (it\n\
         implements the generated `Client` byte seam).\n\n",
    );
    if multi_arm {
        out.push_str(
            "Some operations here have more than one reply arm, so the carrier also supplies\n\
             `call_reply`, which returns the envelope `variant` with the payload. The generated\n\
             client uses it to return the success value or the typed error arm.\n\n",
        );
    }
    let Some(ex) = ex else {
        out.push_str(
            "This package declares no `->` operations, so there is no RPC call to make.\n\n",
        );
        return out;
    };
    out.push_str("```ocaml\n");
    out.push_str(&format!("open {root}\nopen Csilgen_transport\n\n"));
    out.push_str(RPC_CARRIER_OCAML);
    out.push_str(if multi_arm {
        RPC_CARRIER_MAKE_REPLY_OCAML
    } else {
        RPC_CARRIER_MAKE_OCAML
    });
    out.push('\n');
    out.push_str("let () =\n");
    out.push_str("  let client = make_rpc_client \"http://localhost:5080\" in\n");
    match &ex.sample {
        Some((literal, type_name)) => {
            // The binding's type annotation lets OCaml resolve the record's labels by
            // type-directed disambiguation without the consumer opening `Types`.
            out.push_str(&format!("  let req : Types.{type_name} = {literal} in\n"));
            out.push_str(&format!(
                "  match Client.{}.{} client req with\n",
                ex.service_module, ex.fn_name
            ));
        }
        None => {
            out.push_str(&format!(
                "  match Client.{}.{} client with\n",
                ex.service_module, ex.fn_name
            ));
        }
    }
    out.push_str("  | Ok _resp -> print_endline \"ok: received typed response\"\n");
    if ex.typed_reply {
        out.push_str("  | Error (`Transport e | `Decode e) -> prerr_endline e\n  | Error _ -> prerr_endline \"application refusal\"\n");
    } else {
        out.push_str("  | Error e -> prerr_endline e\n");
    }
    out.push_str("```\n\n");
    out
}

/// The record a type reference names, if any — both `Name = { .. }` (`TypeDef(Group)`)
/// and a bare group rule (`GroupDef`) are records.
fn ocaml_find_record<'a>(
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

/// `{ field = <sample>; ... }` over a record's required (non-optional) named fields,
/// keyed by the OCaml labels the generated types use.
fn ocaml_record_literal(spec: &CsilSpecSerialized, group: &CsilGroupExpression) -> String {
    let fields: Vec<String> = group
        .entries
        .iter()
        .filter(|e| !matches!(e.occurrence, Some(CsilOccurrence::Optional)))
        .filter_map(|e| match &e.key {
            Some(CsilGroupKey::Bare(k))
            | Some(CsilGroupKey::Literal(CsilLiteralValue::Text(k))) => Some(format!(
                "{} = {}",
                ocaml_ident(k),
                ocaml_sample(spec, &e.value_type)
            )),
            _ => None,
        })
        .collect();
    if fields.is_empty() {
        // An empty record maps to `unit`, whose literal is `()`.
        "()".to_string()
    } else {
        format!("{{ {} }}", fields.join("; "))
    }
}

/// A compiling OCaml literal for `ty`: real values for scalars/collections and nested
/// records (required fields only), and a `failwith` escape (typed `'a`, so it fits any
/// field) for shapes a generic sample cannot fabricate.
fn ocaml_sample(spec: &CsilSpecSerialized, ty: &CsilTypeExpression) -> String {
    match ty {
        CsilTypeExpression::Builtin(name) => match name.as_str() {
            "text" | "tstr" => "\"example\"".to_string(),
            "bool" => "false".to_string(),
            "float" => "0.0".to_string(),
            "bytes" | "bstr" => "(Bytes.of_string \"\")".to_string(),
            "date" => "\"1970-01-01\"".to_string(),
            "timestamp" | "cddl_time" => "\"1970-01-01T00:00:00Z\"".to_string(),
            "decimal" => "\"0\"".to_string(),
            "int" | "uint" => "0L".to_string(),
            "nil" | "null" => "()".to_string(),
            _ => "(failwith \"TODO: provide a value\")".to_string(),
        },
        CsilTypeExpression::Array { .. } | CsilTypeExpression::Map { .. } => "[]".to_string(),
        CsilTypeExpression::Reference(name) => match ocaml_find_record(spec, name) {
            Some(group) => ocaml_record_literal(spec, group),
            None => "(failwith \"TODO: provide a value\")".to_string(),
        },
        _ => "(failwith \"TODO: provide a value\")".to_string(),
    }
}

/// The HTTP carrier body — spec-independent, so a constant. It encodes the request with
/// the library's `Rpc.encode_request` (never hand-rolled), POSTs it to
/// `{base}/csil/v1/rpc` over the stdlib `unix` library, and decodes the reply with
/// `Rpc.decode_response`. `Rpc.as_transport_error` surfaces a non-zero transport status;
/// the typed `ServiceError` arm (a status-0 `variant`) is surfaced separately so the
/// generated client decodes success only.
const RPC_CARRIER_OCAML: &str = r#"(* The library owns the CSIL-RPC envelope ([Rpc]); this carrier owns only the HTTP
   transport. HTTP is a minimal blocking POST over the stdlib [unix] library (bundled
   with the OCaml compiler) — one example carrier; swap it for any HTTP client. *)

(* Minimal blocking HTTP/1.1 POST; returns (status_code, body_bytes). *)
let http_post ~(base_url : string) ~(path : string) ~(body : bytes) :
    (int * bytes, string) result =
  let stripped =
    if String.length base_url >= 7 && String.sub base_url 0 7 = "http://" then
      String.sub base_url 7 (String.length base_url - 7)
    else base_url
  in
  let host, port =
    match String.index_opt stripped ':' with
    | Some i ->
      ( String.sub stripped 0 i,
        int_of_string (String.sub stripped (i + 1) (String.length stripped - i - 1)) )
    | None -> (stripped, 80)
  in
  match Unix.gethostbyname host with
  | exception Not_found -> Error ("csil-rpc: cannot resolve host " ^ host)
  | he ->
    let sock = Unix.socket Unix.PF_INET Unix.SOCK_STREAM 0 in
    Fun.protect
      ~finally:(fun () -> try Unix.close sock with _ -> ())
      (fun () ->
        Unix.connect sock (Unix.ADDR_INET (he.Unix.h_addr_list.(0), port));
        let oc = Unix.out_channel_of_descr sock in
        let ic = Unix.in_channel_of_descr sock in
        Printf.fprintf oc
          "POST %s HTTP/1.1\r\nHost: %s\r\nContent-Type: application/cbor\r\n\
           Content-Length: %d\r\nConnection: close\r\n\r\n"
          path host (Bytes.length body);
        output_bytes oc body;
        flush oc;
        let status =
          match String.split_on_char ' ' (input_line ic) with
          | _ :: code :: _ -> ( try int_of_string code with _ -> 0)
          | _ -> 0
        in
        (* Skip headers (input_line strips '\n', leaving a lone '\r' on the blank line),
           then read the body to EOF since we asked for Connection: close. *)
        let rec skip () =
          match input_line ic with "" | "\r" -> () | _ -> skip ()
        in
        skip ();
        let buf = Buffer.create 256 in
        (try
           while true do
             Buffer.add_channel buf ic 1
           done
         with End_of_file -> ());
        Ok (status, Buffer.to_bytes buf))

(* One CSIL-RPC exchange; a non-zero transport status is an [Error]. *)
let csil_rpc_exchange base_url ~service ~op ~(payload : bytes) : (Rpc.response, string) result =
  (* Encode the request with the library's RPC envelope (never hand-rolled). *)
  let req = Rpc.new_request service op payload in
  match http_post ~base_url ~path:"/csil/v1/rpc" ~body:(Rpc.encode_request req) with
  | Error _ as e -> e
  | Ok (http_status, _) when http_status <> 200 ->
    Error (Printf.sprintf "csil-rpc: http %d" http_status)
  | Ok (_, resp_bytes) -> (
    match Rpc.decode_response resp_bytes with
    | Error _ -> Error "csil-rpc: bad response envelope"
    | Ok resp -> (
      (* A non-zero transport status is a transport failure: no typed payload. *)
      match Rpc.as_transport_error resp with
      | Some err -> Error (Conventions.error_message err)
      | None -> Ok resp))

(* The generated client's transport seam. *)
let csil_rpc_call base_url ~service ~op ~(payload : bytes) : (bytes, string) result =
  Result.map (fun (resp : Rpc.response) -> resp.payload) (csil_rpc_exchange base_url ~service ~op ~payload)
"#;

/// The rest of the RPC carrier for a spec with no multi-arm reply.
const RPC_CARRIER_MAKE_OCAML: &str = r#"
(* Build the typed client over the carrier; change the base URL to your server. *)
let make_rpc_client base_url =
  Client.make_client ~call:(fun ~service ~op ~payload ->
      csil_rpc_call base_url ~service ~op ~payload)
"#;

/// The rest of the RPC carrier for a spec with a multi-arm reply: the generated
/// client needs the envelope variant to pick the reply arm.
const RPC_CARRIER_MAKE_REPLY_OCAML: &str = r#"
(* Multi-arm operations use this seam: the client needs the reply variant to pick
   the success value or the typed error arm. *)
let csil_rpc_call_reply base_url ~service ~op ~(payload : bytes) :
    (string option * bytes, string) result =
  Result.map
    (fun (resp : Rpc.response) -> (resp.variant, resp.payload))
    (csil_rpc_exchange base_url ~service ~op ~payload)

(* Build the typed client over the carrier; change the base URL to your server. *)
let make_rpc_client base_url =
  Client.make_client
    ~call:(fun ~service ~op ~payload -> csil_rpc_call base_url ~service ~op ~payload)
    ~call_reply:(fun ~service ~op ~payload ->
      csil_rpc_call_reply base_url ~service ~op ~payload)
"#;

/// CSIL-Events over TLS: a full session example. Opens a TLS byte stream wrapped as the
/// library's `Carrier.stream_carrier` (CSIL length-prefix framing), performs the
/// `$hello`/`$hello-ack` handshake, sends one outbound event via the generated codec,
/// and runs a recv loop that decodes each frame to an `Events.event`, answers `$ping`
/// with `$pong`, and dispatches typed events to the generated `Services.<S>.route`. When
/// the spec has no record channel op the dispatch wiring is replaced with a note (the
/// handshake + heartbeat still apply to any connection).
fn events_section(root: &str, ch: Option<&ChannelExample>) -> String {
    let mut out = String::from("## CSIL-Events (TLS)\n\n");
    out.push_str(
        "Typed, bidirectional event streams over a long-lived connection. The library\n\
         owns the `$hello`/`$hello-ack` handshake, the `$ping`/`$pong` heartbeat, and\n\
         length-prefix framing; the generated router dispatches typed events. The TLS\n\
         carrier below is just one example — a WebSocket/QUIC carrier drops in unchanged.\n\n",
    );
    out.push_str("```ocaml\n");
    out.push_str(&format!("open {root}\nopen Csilgen_transport\n\n"));
    out.push_str(EVENTS_CARRIER_OCAML);
    out.push('\n');
    match ch {
        Some(ch) => out.push_str(&events_session(ch)),
        None => out.push_str(EVENTS_NO_CHANNEL_SESSION_OCAML),
    }
    out.push_str("```\n\n");
    out
}

/// The TLS frame-carrier adapter — spec-independent, so a constant. It opens a TCP
/// stream and hands the channels to the library's `Carrier.stream_carrier`, which owns
/// the length-prefix framing. Wrapping the channels in TLS (via the `tls`/`ssl` opam
/// lib) is a one-line swap the comment marks; the session logic is unchanged.
const EVENTS_CARRIER_OCAML: &str = r#"(* One example carrier: a byte stream framed with CSIL's 4-byte length prefix. The
   library's [stream_carrier] owns framing; this only opens the socket. For real TLS,
   wrap [ic]/[oc] with the [tls] (or [ssl]) opam library at the marked point — the
   carrier and the session logic below ride any channel pair unchanged. *)
(* The max-frame guard is a carrier setting, not a generated constant: raise it when a
   peer accepts payloads larger than the 16 MiB default (the envelope adds framing and
   request metadata around the payload, so the limit must exceed the largest payload), or
   lower it to harden an exposed listener. Valid limits are 1..[max_frame_limit] and are
   checked at construction, so a misconfigured guard fails here rather than mid-session. *)
let max_frame = Conventions.max_frame_default

let connect_frame_carrier host port : Carrier.frame_carrier =
  let he = Unix.gethostbyname host in
  let addr = Unix.ADDR_INET (he.Unix.h_addr_list.(0), port) in
  let ic, oc = Unix.open_connection addr in
  (* TLS swap point: [let ic, oc = Tls_unix.wrap ic oc in] (or the [ssl] equivalent). *)
  match Carrier.stream_carrier_with_max_frame ~max_frame ic oc with
  | Ok carrier -> carrier
  | Error e -> failwith (Conventions.error_message e)
"#;

/// The channel session body for an Events connection that has a record `<->` op: the
/// handshake, one outbound event via the generated codec, the generated handler record,
/// and the recv loop that heartbeats and dispatches into the generated router.
fn events_session(ch: &ChannelExample) -> String {
    format!(
        r#"let () =
  let carrier = connect_frame_carrier "localhost" 7443 in

  (* $hello / $hello-ack handshake. The peer's $hello-ack pins the wire profile. *)
  let hello : Events.hello =
    {{ versions = [ 1L ]; profiles = [ "verbose" ]; hello_service = Some "{wire_service}"; hello_auth = None }}
  in
  ignore (carrier.Carrier.send_frame (Events.encode_hello hello));
  let profile =
    match carrier.Carrier.recv_frame () with
    | Ok (Some frame) -> (
      match Events.decode_hello_ack frame with
      | Ok (ack : Events.hello_ack) -> (
        match Events.parse_profile ack.ack_profile with Some p -> p | None -> Events.Verbose)
      | Error _ -> failwith "csil-events: bad hello-ack")
    | _ -> failwith "csil-events: no hello-ack"
  in

  (* Send one outbound event via the generated codec, framed as a typed Event. *)
  let value : Types.{out_type} = {out_sample} in
  let outbound = Events.new_verbose_event (Some "{wire_service}") "{wire_op}" (Codec.encode_{out_codec}_bytes value) in
  (match Events.encode_event outbound profile with
   | Ok frame -> ignore (carrier.Carrier.send_frame frame)
   | Error _ -> ());

  (* The generated handler record: the router dispatches inbound events to it. *)
  let handler : Services.{service_module}.handler = {handler_record} in

  (* Recv loop: decode each frame to an Event, answer $ping with $pong (heartbeat), and
     dispatch the rest into the generated router. *)
  let rec loop () =
    match carrier.Carrier.recv_frame () with
    | Ok (Some frame) -> (
      match Events.decode_event frame profile with
      | Ok (ev : Events.event) ->
        (match ev.event with
         | Some name when name = Events.ping_name -> (
           match Events.decode_heartbeat ev.payload with
           | Ok hb ->
             let pong = Events.new_verbose_event None Events.pong_name (Events.encode_heartbeat hb) in
             (match Events.encode_event pong profile with
              | Ok b -> ignore (carrier.Carrier.send_frame b)
              | Error _ -> ())
           | Error _ -> ())
         | Some name -> ignore (Services.{service_module}.route handler ~op:name ~payload:ev.payload)
         | None -> ());
        loop ()
      | Error _ -> ())
    | _ -> ()
  in
  loop ()
"#,
        wire_service = ch.wire_service,
        out_type = ch.out_type,
        out_sample = ch.out_sample,
        out_codec = ch.out_codec,
        wire_op = ch.wire_op,
        service_module = ch.service_module,
        handler_record = ch.handler_record,
    )
}

/// The Events session body when the spec declares no record channel op: the handshake
/// and heartbeat still apply, so they are shown, with a note where the dispatch would go.
const EVENTS_NO_CHANNEL_SESSION_OCAML: &str = r#"let () =
  let carrier = connect_frame_carrier "localhost" 7443 in

  (* $hello / $hello-ack handshake. The peer's $hello-ack pins the wire profile. *)
  let hello : Events.hello =
    { versions = [ 1L ]; profiles = [ "verbose" ]; hello_service = None; hello_auth = None }
  in
  ignore (carrier.Carrier.send_frame (Events.encode_hello hello));
  let profile =
    match carrier.Carrier.recv_frame () with
    | Ok (Some frame) -> (
      match Events.decode_hello_ack frame with
      | Ok (ack : Events.hello_ack) -> (
        match Events.parse_profile ack.ack_profile with Some p -> p | None -> Events.Verbose)
      | Error _ -> failwith "csil-events: bad hello-ack")
    | _ -> failwith "csil-events: no hello-ack"
  in

  (* Recv loop: answer $ping with $pong. This build exposes no generated channel router
     (it is emitted by the `ocaml`/`ocaml-server` target for record `<->`/`<-` ops), so
     there is no typed dispatch to wire here. *)
  let rec loop () =
    match carrier.Carrier.recv_frame () with
    | Ok (Some frame) -> (
      match Events.decode_event frame profile with
      | Ok (ev : Events.event) ->
        (match ev.event with
         | Some name when name = Events.ping_name -> (
           match Events.decode_heartbeat ev.payload with
           | Ok hb ->
             let pong = Events.new_verbose_event None Events.pong_name (Events.encode_heartbeat hb) in
             (match Events.encode_event pong profile with
              | Ok b -> ignore (carrier.Carrier.send_frame b)
              | Error _ -> ())
           | Error _ -> ())
         | _ -> ());
        loop ()
      | Error _ -> ())
    | _ -> ()
  in
  loop ()
"#;

/// CSIL-Datagrams over UDP: encode a `->` request with the generated codec, wrap it in
/// the library's `Datagram`, and send it fire-and-forget over the library's UDP carrier.
/// The recv path `Datagrams.decode_datagram`s an inbound datagram and decodes its payload
/// with the generated codec into the RESPONSE type — there is NO synchronous response.
fn datagrams_section(root: &str, ex: Option<&UnaryExample>) -> String {
    let mut out = String::from("## CSIL-Datagrams (UDP)\n\n");
    out.push_str(
        "Unreliable, unordered, message-oriented. The library owns the `Datagram`\n\
         envelope (and a UDP carrier); you bring a datagram carrier. The UDP carrier\n\
         below is one example — a WebRTC unreliable channel or QUIC datagrams drop in\n\
         unchanged.\n\n",
    );
    let Some(ex) = ex else {
        out.push_str(
            "This package declares no `->` operations, so there is no datagram payload to encode.\n\n",
        );
        return out;
    };
    let (Some((sample, req_type)), Some(req_codec), Some(res_codec)) =
        (&ex.sample, &ex.req_codec, &ex.res_codec)
    else {
        out.push_str(
            "This package's `->` operations have non-record payloads; (de)serialize them manually before framing.\n\n",
        );
        return out;
    };
    out.push_str("```ocaml\n");
    out.push_str(&format!("open {root}\nopen Csilgen_transport\n\n"));
    out.push_str(DATAGRAMS_CARRIER_OCAML);
    out.push('\n');
    out.push_str(&format!(
        r#"let () =
  let carrier = connect_datagram_carrier "localhost" 9000 in

  (* The operation's datagram ordinal — its @wire-id, or a channel-agreed number. *)
  let op_ord = {op_ord}L in

  (* Fire-and-forget: encode the [->] request via the generated codec, wrap it in the
     library's Datagram, and send it. seq 0 marks an unsequenced datagram. *)
  let req : Types.{req_type} = {sample} in
  let dg = Datagrams.new_datagram op_ord 0L (Codec.encode_{req_codec}_bytes req) in
  ignore (carrier.Carrier.send_datagram (Datagrams.encode_datagram dg));

  (* Recv path: a datagram of the RESPONSE type MAY arrive later — or never. There is NO
     synchronous response; the caller must tolerate loss and reordering and handle a
     reply whenever (if ever) it shows up. *)
  match carrier.Carrier.recv_datagram () with
  | Ok (Some bytes) -> (
    match Datagrams.decode_datagram bytes with
    | Ok (dg : Datagrams.datagram) ->
      let resp = Codec.decode_{res_codec}_bytes dg.payload in
      ignore resp;
      print_endline "late response"
    | Error _ -> ())
  | _ -> ()
```

"#,
        op_ord = ex.op_ord,
        req_type = req_type,
        sample = sample,
        req_codec = req_codec,
        res_codec = res_codec,
    ));
    out
}

/// The UDP datagram-carrier adapter — spec-independent, so a constant. It opens a
/// connected UDP socket and wraps it with the library's `Udp.udp_datagram_carrier`; the
/// carrier never waits for or correlates a reply.
const DATAGRAMS_CARRIER_OCAML: &str = r#"(* One example carrier: UDP via the library's [Udp.udp_datagram_carrier] over a
   connected [unix] socket. Datagrams are unreliable and unordered, so the carrier never
   waits for or correlates a reply. The library owns the Datagram envelope. *)
let connect_datagram_carrier host port : Carrier.datagram_carrier =
  let he = Unix.gethostbyname host in
  let addr = Unix.ADDR_INET (he.Unix.h_addr_list.(0), port) in
  let sock = Unix.socket Unix.PF_INET Unix.SOCK_DGRAM 0 in
  Unix.connect sock addr;
  Udp.udp_datagram_carrier sock
"#;

/// The pieces the Events session needs: the generated service module (under `Services`),
/// the wire service/op strings, the channel op's input/output codec type names, the
/// outbound sample literal + type, and the full handler-record literal (every non-reverse
/// op field, with the channel op's field wired to decode + dispatch).
struct ChannelExample {
    service_module: String,
    wire_service: String,
    wire_op: String,
    out_codec: String,
    out_type: String,
    out_sample: String,
    handler_record: String,
}

/// The first service (in declared order) with a `<->` op whose input and success output
/// are both records (so the generated router + handler + per-type codec helpers exist).
/// `None` when no service has a usable channel op — the Events section then shows the
/// handshake/heartbeat without dispatch wiring.
fn first_channel_example(spec: &CsilSpecSerialized) -> Option<ChannelExample> {
    let records = codec_record_names(spec);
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
            let success = success_type(op.success_output());
            let (Some(in_codec), Some(out_codec)) = (
                op_codec_type(&op.input_type, &records),
                op_codec_type(&success, &records),
            ) else {
                continue;
            };
            let CsilTypeExpression::Reference(out_name) = &success else {
                continue;
            };
            let out_group = ocaml_find_record(spec, out_name)?;
            return Some(ChannelExample {
                service_module: ocaml_module_name(&rule.name),
                wire_service: spec.declared_name(&rule.name).to_string(),
                wire_op: op.name.clone(),
                out_codec,
                out_type: ocaml_type_name(out_name),
                out_sample: ocaml_record_literal(spec, out_group),
                handler_record: ocaml_handler_record(spec, service, &op.name, &in_codec),
            });
        }
    }
    None
}

/// The full `{ field = fn; ... }` handler-record literal the generated `route` takes:
/// one field per non-reverse op. The chosen channel op's field decodes its payload with
/// the generated codec and logs; the other inbound ops get inert stubs so the record is
/// complete (a unary stub returns a transport error, a fire-and-forget channel stub
/// returns unit).
fn ocaml_handler_record(
    spec: &CsilSpecSerialized,
    service: &CsilServiceDefinition,
    channel_op: &str,
    in_codec: &str,
) -> String {
    let mut fields: Vec<String> = Vec::new();
    for op in &service.operations {
        if matches!(op.direction, CsilServiceDirection::Reverse) {
            continue;
        }
        let field = ocaml_ident(&op.name);
        if op.name == channel_op {
            fields.push(format!(
                "{field} = (fun payload -> let msg = Codec.decode_{in_codec}_bytes payload in ignore msg; print_endline \"event {wire}\")",
                wire = op.name
            ));
        } else {
            match op.direction {
                CsilServiceDirection::Unidirectional if op.rpc_reply_arms().is_some() => fields.push(format!("{field} = (fun _ -> failwith \"unused RPC handler\")")),
                CsilServiceDirection::Unidirectional => fields.push(format!(
                    "{field} = (fun _payload -> Services.transport_error ~status:0L ~message:\"unhandled in this events demo\")"
                )),
                CsilServiceDirection::Bidirectional | CsilServiceDirection::OneWay => {
                    fields.push(format!("{field} = (fun _payload -> ())"))
                }
                CsilServiceDirection::Reverse => {}
            }
        }
    }
    let _ = spec;
    format!("{{ {} }}", fields.join("; "))
}

// ---------------------------------------------------------------------------
// Identifier mapping
// ---------------------------------------------------------------------------

/// OCaml keywords that cannot be used as a value/type identifier; a clashing CSIL
/// name gets a trailing `_` so the emitted source stays valid.
const OCAML_KEYWORDS: &[&str] = &[
    "and",
    "as",
    "assert",
    "asr",
    "begin",
    "class",
    "constraint",
    "do",
    "done",
    "downto",
    "else",
    "end",
    "exception",
    "external",
    "false",
    "for",
    "fun",
    "function",
    "functor",
    "if",
    "in",
    "include",
    "inherit",
    "initializer",
    "land",
    "lazy",
    "let",
    "lor",
    "lsl",
    "lsr",
    "lxor",
    "match",
    "method",
    "mod",
    "module",
    "mutable",
    "new",
    "nonrec",
    "object",
    "of",
    "open",
    "or",
    "private",
    "rec",
    "sig",
    "struct",
    "then",
    "to",
    "true",
    "try",
    "type",
    "val",
    "virtual",
    "when",
    "while",
    "with",
];

fn is_keyword(s: &str) -> bool {
    OCAML_KEYWORDS.contains(&s)
}

/// A lowercase OCaml value / record-label / type identifier. CSIL field names are
/// snake_case already, kebab operation names become snake_case, and a name that
/// collides with a keyword or starts with a digit is made legal.
fn ocaml_ident(name: &str) -> String {
    let snake = name.to_case(Case::Snake);
    let snake = if snake.is_empty() {
        "field".to_string()
    } else {
        snake
    };
    let first = snake.chars().next().unwrap();
    let snake = if first.is_ascii_digit() {
        format!("v_{snake}")
    } else {
        snake
    };
    if is_keyword(&snake) {
        format!("{snake}_")
    } else {
        snake
    }
}

/// A type name (lowercase snake_case): OCaml type names are lowercase, so a
/// PascalCase CSIL type maps to snake_case, e.g. `DepositClaimRequest` →
/// `deposit_claim_request`.
fn ocaml_type_name(name: &str) -> String {
    ocaml_ident(name)
}

/// A Capitalized OCaml variant constructor, e.g. `not-found` → `Not_found`,
/// `DepositClaimResponse` → `Deposit_claim_response`. A leading digit (a literal
/// like `"404"` used as an enum member) is prefixed so the constructor is legal.
fn ocaml_ctor_name(name: &str) -> String {
    let snake = name.to_case(Case::Snake);
    let snake = if snake.is_empty() {
        "arm".to_string()
    } else {
        snake
    };
    let snake = if snake.chars().next().unwrap().is_ascii_digit() {
        format!("v_{snake}")
    } else {
        snake
    };
    capitalize(&snake)
}

/// The variant constructors of a literal enum's members, one per value in order,
/// through the shared `csilgen_common::member_idents` so every generator splits a
/// value such as `calendars.read` into the same words. The words are joined with
/// `_` and capitalized as [ocaml_ctor_name] does, so a plain value keeps its name
/// (`in-progress` is `In_progress`). A constructor must start with an uppercase
/// letter, so a value with a leading digit gets the word `v` first (`V_2fa`).
/// OCaml keywords are lowercase and never clash with a constructor.
fn enum_member_ctors(values: &[&str]) -> Vec<String> {
    csilgen_common::member_idents(
        values,
        |words| capitalize(&words.join("_").to_case(Case::Snake)),
        |name| {
            name.starts_with(|c: char| c.is_ascii_uppercase())
                && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
        },
    )
}

/// A Capitalized OCaml module name for a service, e.g. `attestation-service` →
/// `Attestation_service`.
fn ocaml_module_name(name: &str) -> String {
    capitalize(&name.to_case(Case::Snake))
}

fn capitalize(s: &str) -> String {
    let mut chars = s.chars();
    match chars.next() {
        None => String::new(),
        Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
    }
}

// ---------------------------------------------------------------------------
// Type mapping
// ---------------------------------------------------------------------------

/// The OCaml type for a CSIL type expression. CSIL integers map to `int64` to
/// dodge OCaml's 63-bit native `int` (a `u64`/large wire-id would silently lose
/// its high bit as a native `int`).
fn map_type(type_expr: &CsilTypeExpression) -> String {
    match type_expr {
        CsilTypeExpression::Builtin(name) => match name.as_str() {
            // CSIL signed/unsigned integers and `nint` all map to `int64`: OCaml's
            // native `int` is only 63-bit, so a `uint`/large wire value would lose its
            // high bit. `nint` is a logically-negative integer, still an `int64`.
            "int" | "uint" | "nint" => "int64".to_string(),
            // CSIL spells the float core type `float64` (and `float16`/`float32`);
            // all carry as OCaml's native double-precision `float`.
            "float" | "float16" | "float32" | "float64" => "float".to_string(),
            // `tstr`/`bstr` are the CDDL spellings of `text`/`bytes`.
            "text" | "tstr" => "string".to_string(),
            "bytes" | "bstr" => "bytes".to_string(),
            "bool" => "bool".to_string(),
            "date" => "string".to_string(),
            // CBOR tag 0 RFC3339 text and CBOR tag 4 exact decimal: OCaml's stdlib
            // has neither a datetime nor a decimal type, so both are carried as
            // their exact wire text and documented at the field. `cddl_time` (CBOR
            // tag 1) is the same instant with another wire form, so it shares the text.
            "timestamp" | "cddl_time" => "string".to_string(),
            "decimal" => "string".to_string(),
            // A `true`/`false`/`undefined` value has one possible value, so it
            // carries no data; the codec writes and checks the constant.
            "nil" | "null" | "true" | "false" | "undefined" => "unit".to_string(),
            // `any` is an arbitrary CBOR value, carried through the codec's own
            // standalone value model so it survives a round-trip unchanged.
            "any" => "Csil_cbor.t".to_string(),
            other => ocaml_type_name(other),
        },
        CsilTypeExpression::Reference(name) => ocaml_type_name(name),
        CsilTypeExpression::Array { element_type, .. } => {
            format!("{} list", map_type(element_type))
        }
        // OCaml maps are association lists in the generated surface so the codec
        // can preserve canonical key order without a comparator functor.
        CsilTypeExpression::Map { key, value, .. } => {
            format!("({} * {}) list", map_type(key), map_type(value))
        }
        CsilTypeExpression::Tuple(group) => {
            if group.entries.is_empty() {
                "unit".to_string()
            } else {
                // A tuple's optional element (`?int`) is held as an `option` so an
                // absent position (encoded as null-in-place) round-trips as `None`.
                let parts: Vec<String> = group
                    .entries
                    .iter()
                    .map(|e| {
                        let base = map_type(&e.value_type);
                        if matches!(e.occurrence, Some(CsilOccurrence::Optional)) {
                            format!("{base} option")
                        } else {
                            base
                        }
                    })
                    .collect();
                format!("({})", parts.join(" * "))
            }
        }
        CsilTypeExpression::Constrained { base_type, .. } => map_type(base_type),
        // A literal type has one possible value, so it carries no data.
        CsilTypeExpression::Literal(_) => "unit".to_string(),
        // A choice that is not a named rule collapses to the opaque CBOR value; a
        // named choice gets its own variant type via `generate_type_choice`.
        CsilTypeExpression::Choice(_) => "Csil_cbor.t".to_string(),
        _ => "Csil_cbor.t".to_string(),
    }
}

/// The OCaml type for a field, wrapping optionals as `t option`. No extra parens
/// are needed: the postfix `list`/`option`/`t` constructors are left-associative
/// (`string list option` already means `(string list) option`), and the only
/// compound bases `map_type` can produce — tuples and map assoc-lists — are
/// already parenthesized at their source.
fn map_field_type(entry: &CsilGroupEntry) -> String {
    let base = map_type(&entry.value_type);
    if matches!(entry.occurrence, Some(CsilOccurrence::Optional)) {
        format!("{base} option")
    } else {
        base
    }
}

/// The OCaml record label for a group entry, or `None` for a keyless / typed-key
/// entry that has no stable field name.
fn entry_field_name(entry: &CsilGroupEntry) -> Option<String> {
    match &entry.key {
        Some(CsilGroupKey::Bare(name)) => Some(ocaml_ident(name)),
        Some(CsilGroupKey::Literal(CsilLiteralValue::Text(name))) => Some(ocaml_ident(name)),
        Some(_) => None,
        None => match &entry.value_type {
            CsilTypeExpression::Reference(name) | CsilTypeExpression::Builtin(name) => {
                Some(ocaml_ident(name))
            }
            _ => None,
        },
    }
}

// `choice_arm_literal` is shared machinery now (see `csilgen_common::choice`, THE
// normative classification contract) — re-exported here so every existing
// `choice_arm_literal(...)` call site in this file keeps working unchanged.
use csilgen_common::choice_arm_literal;

/// A constructor name and optional payload type for one arm of a (named) type
/// choice. A text literal becomes a nullary constructor named after the literal
/// (the string-enum case); a reference/builtin carries its mapped type.
fn choice_ctor(type_expr: &CsilTypeExpression) -> (String, Option<String>) {
    if let Some(CsilLiteralValue::Text(text)) = choice_arm_literal(type_expr) {
        return (enum_member_ctors(&[text.as_str()]).remove(0), None);
    }
    match type_expr {
        CsilTypeExpression::Reference(name) => (ocaml_ctor_name(name), Some(ocaml_type_name(name))),
        CsilTypeExpression::Builtin(name) => match name.as_str() {
            "nil" | "null" => (capitalize(&ocaml_ident(name)), None),
            _ => (ocaml_ctor_name(name), Some(map_type(type_expr))),
        },
        _ => ("Other".to_string(), Some(map_type(type_expr))),
    }
}

/// Disambiguate a constructor name against the ones already emitted in this
/// variant (two literals can snake to the same identifier, and the opaque
/// fallback is always `Other`). The first use keeps the bare name; later ones get
/// a numeric suffix so the variant stays a set of distinct constructors.
fn unique_ctor(seen: &mut Vec<String>, base: &str) -> String {
    let mut candidate = base.to_string();
    let mut n = 2;
    while seen.contains(&candidate) {
        candidate = format!("{base}_{n}");
        n += 1;
    }
    seen.push(candidate.clone());
    candidate
}

// ---------------------------------------------------------------------------
// Types file
// ---------------------------------------------------------------------------

/// Build `types.ml` and `types.mli` together so the implementation and its
/// interface always agree on the same declarations (the `.mli` is the
/// abstraction boundary the research mandates). `spec` has already been through
/// `csilgen_common::hoist_inline_composites` (see `generate_ocaml`), so every inline
/// group/choice — field, array element, map key/value, or tuple slot, at any
/// nesting depth — already arrives here as its own named `GroupDef`/`TypeDef`
/// rule; this function needs no special-casing to reach it.
fn generate_types(spec: &CsilSpecSerialized) -> (String, String) {
    let header = "(* Code generated by csilgen; DO NOT EDIT. *)\n\n";
    let mut decls: Vec<String> = Vec::new();

    for rule in &spec.rules {
        match &rule.rule_type {
            CsilRuleType::TypeDef(type_expr) => match type_expr {
                CsilTypeExpression::Group(group) => {
                    decls.push(generate_record(&rule.name, group));
                }
                CsilTypeExpression::Choice(choices) => {
                    decls.push(generate_type_choice(&rule.name, choices));
                }
                _ => {
                    decls.push(format!(
                        "type {} = {}",
                        ocaml_type_name(&rule.name),
                        map_type(type_expr)
                    ));
                }
            },
            CsilRuleType::GroupDef(group) => {
                decls.push(generate_record(&rule.name, group));
            }
            CsilRuleType::TypeChoice(choices) => {
                decls.push(generate_type_choice(&rule.name, choices));
            }
            CsilRuleType::GroupChoice(groups) => {
                decls.push(generate_group_choice(&rule.name, groups));
            }
            CsilRuleType::ServiceDef(_) => {}
        }
    }

    if decls.is_empty() {
        return (String::new(), String::new());
    }

    // OCaml record labels share one module-level namespace, so distinct request /
    // response records that each legitimately carry e.g. a `username` field would
    // trip warning 30 (and fail under dune's warnings-as-errors). Field uses are
    // type-directed-disambiguated, so the collision is harmless here; silence the
    // warning for the generated type surface rather than mangling field names.
    let preamble = format!("{header}[@@@warning \"-30\"]\n\n");

    // Successive type declarations after the first are joined with `and` so they
    // form one mutually-recursive `type` group — generated records reference each
    // other regardless of source order, so a non-recursive `type` would fail to
    // resolve a forward reference.
    let joined = join_type_decls(&decls);
    let mut ml = format!("{preamble}{joined}\n");
    // The interface re-exposes exactly the same declarations; with no functions to
    // hide, the `.mli` simply publishes the type surface.
    let mut mli = format!("{preamble}{joined}\n");
    for rule in &spec.rules {
        let Some(numbers) = csilgen_common::rule_enum_numbers(rule) else {
            continue;
        };
        let CsilRuleType::TypeDef(CsilTypeExpression::Choice(choices)) = &rule.rule_type else {
            continue;
        };
        let ChoiceShape::StringEnum { arms, .. } = classify_choice(choices) else {
            continue;
        };
        let tn = ocaml_type_name(&rule.name);
        ml.push_str(&format!("\nlet {tn}_label (v : {tn}) =\n  match v with\n"));
        for (ctor, label) in &arms {
            ml.push_str(&format!("  | {ctor} -> \"{label}\"\n"));
        }
        ml.push_str(&format!(
            "\nlet {tn}_to_number (v : {tn}) =\n  match v with\n"
        ));
        for ((ctor, _), n) in arms.iter().zip(&numbers) {
            ml.push_str(&format!("  | {ctor} -> {n}L\n"));
        }
        ml.push_str(&format!(
            "\nlet {tn}_of_number (n : int64) : {tn} option =\n  match n with\n"
        ));
        for ((ctor, _), n) in arms.iter().zip(numbers) {
            ml.push_str(&format!("  | {n}L -> Some {ctor}\n"));
        }
        ml.push_str("  | _ -> None\n");
        mli.push_str(&format!("\nval {tn}_label : {tn} -> string\nval {tn}_to_number : {tn} -> int64\nval {tn}_of_number : int64 -> {tn} option\n"));
    }
    (ml, mli)
}

/// Join `type ...` declarations into a single `type ... and ... and ...` group.
/// The formatter packs adjacent single-line clauses with no blank between them and
/// surrounds a multi-line (record) clause with a blank line; matching that keeps
/// the generated `types.ml` stable under `ocamlformat`.
fn join_type_decls(decls: &[String]) -> String {
    let mut out = String::new();
    for (i, decl) in decls.iter().enumerate() {
        if i > 0 {
            let either_multiline = decls[i - 1].contains('\n') || decl.contains('\n');
            out.push_str(if either_multiline { "\n\n" } else { "\n" });
            // Each subsequent decl already begins with `type `; swap it for `and `.
            let body = decl.strip_prefix("type ").unwrap_or(decl);
            out.push_str("and ");
            out.push_str(body);
        } else {
            out.push_str(decl);
        }
    }
    out
}

fn generate_record(name: &str, group: &CsilGroupExpression) -> String {
    let type_name = ocaml_type_name(name);
    if group.entries.is_empty() {
        // An empty group has no fields; OCaml has no empty record, so it is a unit
        // alias which still round-trips as an empty CBOR map.
        return format!("type {type_name} = unit");
    }

    // `spec` has already been through `csilgen_common::hoist_inline_composites` (see
    // `generate_ocaml`), so an entry whose source type was an inline group/choice
    // already carries a `Reference` to the synthesized rule here — plain
    // `map_field_type` is enough, with no separate hoisted-type lookup.

    // Single-line fast path: the formatter collapses a comment-free record that
    // fits the 80-column margin onto one line, so emit that shape directly to keep
    // the generated source format-stable. `collect()` yields `None` if any entry
    // is skipped (no field name) or carries a doc comment — either forces the
    // multi-line form below.
    let simple: Option<Vec<String>> = group
        .entries
        .iter()
        .map(|entry| match entry_field_name(entry) {
            Some(field) if field_doc(entry).is_empty() => {
                Some(format!("{field} : {}", map_field_type(entry)))
            }
            _ => None,
        })
        .collect();
    if let Some(parts) = simple {
        let single = format!("type {type_name} = {{ {} }}", parts.join("; "));
        if single.len() <= MARGIN {
            return single;
        }
    }

    let mut lines = vec![format!("type {type_name} = {{")];
    for entry in &group.entries {
        let Some(field) = entry_field_name(entry) else {
            lines.push("  (* group-spread entry skipped (no field name) *)".to_string());
            continue;
        };
        for doc in field_doc(entry) {
            lines.push(format!("  (* {doc} *)"));
        }
        lines.push(format!("  {field} : {};", map_field_type(entry)));
    }
    lines.push("}".to_string());
    lines.join("\n")
}

/// The formatter's line-width margin; a declaration whose one-line form fits is
/// emitted on a single line so `ocamlformat` leaves the generated source untouched.
const MARGIN: usize = 80;

/// Render a variant type as a single line when its arms fit the margin (the
/// formatter's choice for a short sum), else one `| Arm` per line.
fn render_variant(type_name: &str, arms: &[String]) -> String {
    let single = format!("type {type_name} = {}", arms.join(" | "));
    if single.len() <= MARGIN {
        return single;
    }
    let mut lines = vec![format!("type {type_name} =")];
    for arm in arms {
        lines.push(format!("  | {arm}"));
    }
    lines.join("\n")
}

/// The kind of OCaml variant a CSIL type-choice maps to, with the constructor names
/// already disambiguated so the type declaration and its codec agree exactly.
enum ChoiceShape {
    /// All-text-literal enum (idiomatic OCaml nullary constructors), with an
    /// `Other of string` arm when a leading `text`/`tstr` base keeps it open.
    StringEnum {
        arms: Vec<(String, String)>,
        open_other: Option<String>,
    },
    /// All-integer-literal enum: nullary constructors, the bare integer on the wire.
    IntEnum { arms: Vec<(String, i64)> },
    /// An all-literal enum whose members are NOT a uniform text-only or int-only
    /// vocabulary (`"a" / 1`, or any other kind mix, per the shared classifier's
    /// contract — see `csilgen_common::choice`): nullary constructors, one per
    /// literal, discriminated on the wire by comparing the decoded `Cbor.t`
    /// against each literal's own rendering (`literal_cbor_expr`) rather than a
    /// single `Cbor.to_text`/`Cbor.to_i64` extractor. Previously a choice like
    /// this required a uniform kind to be recognized as an enum at all and fell
    /// through to `Union` — a real bug this shape fixes.
    MixedEnum {
        arms: Vec<(String, CsilLiteralValue)>,
    },
    /// A tagged-sum union: one constructor per arm carrying its mapped payload (or
    /// nullary for a `nil`/`null` arm). On the wire it is `[variant_index, value]`.
    Union {
        arms: Vec<(String, CsilTypeExpression)>,
    },
}

/// Classify a type-choice into the OCaml variant shape it maps to, performing all
/// constructor-name disambiguation once so `generate_type_choice` (the declaration)
/// and `emit_choice_codec` (the wire) stay in lockstep. Routes the ENUM-vs-UNION
/// split through the shared `csilgen_common::classify_choice` (THE normative
/// contract: ALL-literal, any kind mix, is an enum) and only layers OCaml's own
/// sub-shapes (uniform string/int/mixed enum; the open-string-enum optimization
/// within `Union`) on top.
fn classify_choice(choices: &[CsilTypeExpression]) -> ChoiceShape {
    match csilgen_common::classify_choice(choices) {
        ChoiceClass::Enum(literals) => classify_enum(&literals),
        ChoiceClass::Union(_) => classify_union(choices),
    }
}

/// Sub-classify an ALL-literal choice into the enum shape OCaml renders: a pure
/// string or pure integer vocabulary keeps its historical bare-wire discriminant
/// (the literal itself IS the CBOR item); any other kind mix is a `MixedEnum`.
fn classify_enum(literals: &[&CsilLiteralValue]) -> ChoiceShape {
    if literals
        .iter()
        .all(|l| matches!(l, CsilLiteralValue::Text(_)))
    {
        let texts: Vec<&str> = literals
            .iter()
            .filter_map(|l| match l {
                CsilLiteralValue::Text(t) => Some(t.as_str()),
                _ => None,
            })
            .collect();
        let arms: Vec<(String, String)> = enum_member_ctors(&texts)
            .into_iter()
            .zip(texts.iter().map(|t| t.to_string()))
            .collect();
        ChoiceShape::StringEnum {
            arms,
            open_other: None,
        }
    } else if literals
        .iter()
        .all(|l| matches!(l, CsilLiteralValue::Integer(_)))
    {
        let mut seen: Vec<String> = Vec::new();
        let arms: Vec<(String, i64)> = literals
            .iter()
            .map(|l| {
                let CsilLiteralValue::Integer(n) = l else {
                    unreachable!("filtered to Integer above")
                };
                (unique_ctor(&mut seen, &ocaml_ctor_name(&n.to_string())), *n)
            })
            .collect();
        ChoiceShape::IntEnum { arms }
    } else {
        let bases: Vec<String> = literals.iter().map(|l| literal_ctor_base(l)).collect();
        let bases: Vec<&str> = bases.iter().map(String::as_str).collect();
        let arms: Vec<(String, CsilLiteralValue)> = enum_member_ctors(&bases)
            .into_iter()
            .zip(literals.iter().map(|l| (*l).clone()))
            .collect();
        ChoiceShape::MixedEnum { arms }
    }
}

/// Sub-classify a choice with at least one non-literal arm (`ChoiceClass::Union`)
/// into either the OPEN string-enum optimization (`text / "a" / "b"`:
/// text-derived constructor names plus one `Other of string` catch-all) or the
/// generic tagged-sum `Union`. This is the SAME condition the pre-shared-classifier
/// code used, just now only reachable once the top-level Enum/Union split is
/// already known to be Union (so `non_literals` here is never empty).
fn classify_union(choices: &[CsilTypeExpression]) -> ChoiceShape {
    let text_literals: Vec<&str> = choices
        .iter()
        .filter_map(|c| match choice_arm_literal(c) {
            Some(CsilLiteralValue::Text(t)) => Some(t.as_str()),
            _ => None,
        })
        .collect();
    let has_int_literal = choices
        .iter()
        .any(|c| matches!(choice_arm_literal(c), Some(CsilLiteralValue::Integer(_))));
    let non_literals: Vec<&CsilTypeExpression> = choices
        .iter()
        .filter(|c| choice_arm_literal(c).is_none())
        .collect();
    let open_base = matches!(
        non_literals.as_slice(),
        [CsilTypeExpression::Builtin(n)] if n == "text" || n == "tstr"
    );

    if !text_literals.is_empty() && !has_int_literal && open_base {
        let mut seen = enum_member_ctors(&text_literals);
        let arms: Vec<(String, String)> = seen
            .iter()
            .cloned()
            .zip(text_literals.iter().map(|lit| lit.to_string()))
            .collect();
        let open_other = Some(unique_ctor(&mut seen, "Other"));
        return ChoiceShape::StringEnum { arms, open_other };
    }

    // Otherwise a tagged-sum union over the alternatives in declaration order.
    let mut seen: Vec<String> = Vec::new();
    let arms: Vec<(String, CsilTypeExpression)> = choices
        .iter()
        .map(|choice| {
            let (base, _) = choice_ctor(choice);
            (unique_ctor(&mut seen, &base), choice.clone())
        })
        .collect();
    ChoiceShape::Union { arms }
}

/// A name basis for a literal's synthesized nullary constructor in a `MixedEnum`
/// (fed through `ocaml_ctor_name`, which capitalizes/sanitizes it into a legal
/// identifier and disambiguates a leading digit).
fn literal_ctor_base(lit: &CsilLiteralValue) -> String {
    match lit {
        CsilLiteralValue::Text(s) => s.clone(),
        CsilLiteralValue::Integer(n) => n.to_string(),
        CsilLiteralValue::Float(f) => f.to_string(),
        CsilLiteralValue::Bool(b) => b.to_string(),
        CsilLiteralValue::Null => "null".to_string(),
        CsilLiteralValue::Bytes(_) => "bytes".to_string(),
        CsilLiteralValue::Array(_) => "arr".to_string(),
    }
}

/// The literal rendered as the `Cbor.t` OCaml expression that IS its wire form —
/// a `MixedEnum`'s bare-literal discriminant, compared by structural equality
/// (`=`) on decode since there is no single-kind extractor (`Cbor.to_text`/
/// `Cbor.to_i64`) that fits every member.
fn literal_cbor_expr(lit: &CsilLiteralValue) -> String {
    match lit {
        CsilLiteralValue::Text(s) => format!("Cbor.Text \"{s}\""),
        CsilLiteralValue::Integer(n) => format!("Cbor.int64 {n}L"),
        CsilLiteralValue::Float(f) => format!("Cbor.Float {}", ocaml_float_literal(*f)),
        CsilLiteralValue::Bool(b) => format!("Cbor.Bool {b}"),
        CsilLiteralValue::Null => "Cbor.Null".to_string(),
        CsilLiteralValue::Bytes(b) => format!(
            "Cbor.Bytes (Bytes.of_string \"{}\")",
            b.iter()
                .map(|byte| format!("\\x{byte:02x}"))
                .collect::<String>()
        ),
        CsilLiteralValue::Array(items) => format!(
            "Cbor.Array [{}]",
            items
                .iter()
                .map(literal_cbor_expr)
                .collect::<Vec<_>>()
                .join("; ")
        ),
    }
}

/// An OCaml float literal for `f`: OCaml requires a decimal point or exponent in
/// a float literal, so a whole-number value (`1.0`, not the bare `1` Rust's
/// `Display` would produce) needs an explicit `.0`.
fn ocaml_float_literal(f: f64) -> String {
    if f.is_finite() && f.fract() == 0.0 {
        format!("{f:.1}")
    } else {
        f.to_string()
    }
}

fn generate_type_choice(name: &str, choices: &[CsilTypeExpression]) -> String {
    let type_name = ocaml_type_name(name);
    match classify_choice(choices) {
        ChoiceShape::StringEnum { arms, open_other } => {
            let mut rendered: Vec<String> = arms.into_iter().map(|(ctor, _)| ctor).collect();
            if let Some(other) = open_other {
                rendered.push(format!("{other} of string"));
            }
            render_variant(&type_name, &rendered)
        }
        ChoiceShape::IntEnum { arms } => {
            let rendered: Vec<String> = arms.into_iter().map(|(ctor, _)| ctor).collect();
            render_variant(&type_name, &rendered)
        }
        ChoiceShape::MixedEnum { arms } => {
            let rendered: Vec<String> = arms.into_iter().map(|(ctor, _)| ctor).collect();
            render_variant(&type_name, &rendered)
        }
        ChoiceShape::Union { arms } => {
            let rendered: Vec<String> = arms
                .iter()
                .map(|(ctor, choice)| match choice_ctor(choice).1 {
                    Some(ty) => format!("{ctor} of {ty}"),
                    None => ctor.clone(),
                })
                .collect();
            render_variant(&type_name, &rendered)
        }
    }
}

/// A group choice (`A // B`) becomes a variant whose arms each carry an inline
/// record-shaped tuple; here each alternative is exposed as a constructor wrapping
/// a reference to its own generated record is not possible (the groups are
/// anonymous), so each arm carries the opaque CBOR value with a documented index.
fn generate_group_choice(name: &str, groups: &[CsilGroupExpression]) -> String {
    let type_name = ocaml_type_name(name);
    let arms: Vec<String> = (1..=groups.len())
        .map(|n| format!("Variant_{n} of Csil_cbor.t"))
        .collect();
    render_variant(&type_name, &arms)
}

/// Field documentation: the `@description` text and a wire-form note for the
/// core types whose OCaml mapping is lossy text (`timestamp`/`cddl_time`/`decimal`).
fn field_doc(entry: &CsilGroupEntry) -> Vec<String> {
    let mut out = Vec::new();
    for meta in &entry.metadata {
        if let csilgen_common::CsilFieldMetadata::Description(desc) = meta {
            out.push(desc.clone());
        }
    }
    if type_uses_builtin(&entry.value_type, "timestamp") {
        out.push("wire: CBOR tag 0 RFC3339 UTC timestamp text".to_string());
    }
    if type_uses_builtin(&entry.value_type, "cddl_time") {
        out.push("wire: CBOR tag 1 epoch seconds, held as RFC3339 UTC timestamp text".to_string());
    }
    if type_uses_builtin(&entry.value_type, "decimal") {
        out.push("wire: CBOR tag 4 exact decimal text".to_string());
    }
    out
}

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

// ---------------------------------------------------------------------------
// Codec (codec.ml)
// ---------------------------------------------------------------------------

/// The CBOR encoding of a text key (major type 3 head + bytes); comparing these
/// byte vectors lexicographically is RFC 8949 §4.2.1 key ordering, computed once at
/// generation time so the emitted map is canonical without a runtime sort.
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

/// One codec field: its OCaml record label, the verbatim CBOR wire key, its value
/// type, and whether it is optional.
struct CodecField {
    label: String,
    wire: String,
    key_bytes: Vec<u8>,
    value_type: CsilTypeExpression,
    optional: bool,
}

/// The verbatim wire key for an entry (the raw bare/text-literal name), or `None`
/// for a keyless/typed-key entry — kept in lockstep with `entry_field_name`.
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

/// `spec` has already been through `csilgen_common::hoist_inline_composites` (see
/// `generate_ocaml`), so `entry.value_type` already carries a `Reference` to the
/// synthesized rule for any field that was originally an inline group/choice —
/// no separate hoisted-type lookup is needed here.
fn codec_fields(group: &CsilGroupExpression) -> Vec<CodecField> {
    let mut fields: Vec<CodecField> = group
        .entries
        .iter()
        .filter_map(|entry| {
            let label = entry_field_name(entry)?;
            let wire = entry_wire_key(entry)?;
            Some(CodecField {
                key_bytes: cbor_text_key_bytes(&wire),
                label,
                wire,
                value_type: entry.value_type.clone(),
                optional: matches!(entry.occurrence, Some(CsilOccurrence::Optional)),
            })
        })
        .collect();
    if !group.compact {
        fields.sort_by(|a, b| a.key_bytes.cmp(&b.key_bytes));
    }
    fields
}

/// The record rules that get a generated codec, keyed by OCaml type name. Only
/// records (a CBOR map) are covered; a field referencing a non-record type emits a
/// `failwith` placeholder so the codec still type-checks.
fn codec_record_names(spec: &CsilSpecSerialized) -> std::collections::HashSet<String> {
    spec.rules
        .iter()
        .filter_map(|r| match &r.rule_type {
            CsilRuleType::GroupDef(_) => Some(ocaml_type_name(&r.name)),
            CsilRuleType::TypeDef(CsilTypeExpression::Group(_)) => Some(ocaml_type_name(&r.name)),
            _ => None,
        })
        .collect()
}

/// The named type-choice rules that get a generated codec, as `(OCaml type name,
/// choices)`. A `Reference` to one encodes/decodes through `encode_<t>`/`decode_<t>`
/// just like a record, rather than the opaque `failwith` stub.
fn codec_choice_rules(spec: &CsilSpecSerialized) -> Vec<(String, Vec<CsilTypeExpression>)> {
    spec.rules
        .iter()
        .filter_map(|r| match &r.rule_type {
            CsilRuleType::TypeChoice(choices)
            | CsilRuleType::TypeDef(CsilTypeExpression::Choice(choices)) => {
                Some((ocaml_type_name(&r.name), choices.clone()))
            }
            _ => None,
        })
        .collect()
}

/// The set of OCaml type names that are choices (for the codec dispatchers to route a
/// `Reference` to a choice through its generated `encode_<t>`/`decode_<t>`).
fn codec_choice_names(spec: &CsilSpecSerialized) -> std::collections::HashSet<String> {
    codec_choice_rules(spec)
        .into_iter()
        .map(|(name, _)| name)
        .collect()
}

/// Emit `encode_<tn>` / `decode_<tn>` clause bodies for one named type-choice. A
/// closed string/integer enum codes as the bare literal (its own discriminant,
/// unchanged by the union fix below); every other shape — including an *open*
/// string enum (`text / "a" / "b"`, the `StringEnum { open_other: Some(_), .. }`
/// case) and a genuine multi-type union — codes as the locked tagged sum
/// `[variant_index, value]` (0-based declaration order), with a literal arm's
/// payload validated by equality on decode rather than trusted from the index
/// alone. Mirrors the Go/Python generators' `emit_union_codec`.
fn emit_choice_codec(
    name: &str,
    choices: &[CsilTypeExpression],
    records: &std::collections::HashSet<String>,
    choice_set: &std::collections::HashSet<String>,
    aliases: &std::collections::HashMap<String, CsilTypeExpression>,
) -> (String, String) {
    let tn = ocaml_type_name(name);
    match classify_choice(choices) {
        ChoiceShape::StringEnum {
            arms,
            open_other: None,
        } => {
            if csilgen_common::enum_numbers(choices).is_some() {
                return (
                    format!("encode_{tn} (v : {tn}) : Cbor.t = Cbor.int64 ({tn}_to_number v)"),
                    format!(
                        "decode_{tn} (csil_c : Cbor.t) : {tn} =\n  match {tn}_of_number (Cbor.to_i64 csil_c) with Some v -> v | None -> failwith \"csilgen: unknown enum number\""
                    ),
                );
            }
            // A closed string enum (every arm a text literal): the bare CBOR text is
            // its own discriminant, matching the locked ALL-literal wire contract.
            let enc_arms: Vec<String> = arms
                .iter()
                .map(|(ctor, lit)| format!("{ctor} -> Cbor.Text \"{lit}\""))
                .collect();
            let mut dec_arms: Vec<String> = arms
                .iter()
                .map(|(ctor, lit)| format!("\"{lit}\" -> {ctor}"))
                .collect();
            dec_arms.push(
                "csil_s -> failwith (\"csilgen: unknown enum literal \" ^ csil_s)".to_string(),
            );
            let enc = format!(
                "encode_{tn} (v : {tn}) : Cbor.t =\n  match v with {}",
                enc_arms.join(" | ")
            );
            let dec = format!(
                "decode_{tn} (csil_c : Cbor.t) : {tn} =\n  match Cbor.to_text csil_c with {}",
                dec_arms.join(" | ")
            );
            (enc, dec)
        }
        ChoiceShape::StringEnum {
            arms,
            open_other: Some(other_ctor),
        } => {
            // An *open* string enum (`text / "pending" / ...`, e.g. `OrderStatus` in
            // examples/real-world-api/e-commerce-api.csil): a closed set of literal
            // arms plus one general `text` fallback arm. This has a non-literal arm,
            // so the wire contract requires the tagged sum here too, not the bare
            // text this shape used to emit — literal arms keep their own declared
            // index and validate their payload on decode; the general arm carries the
            // index `choices` gave it (its declaration position).
            let mut lit_arms = arms.iter();
            let mut enc_arms: Vec<String> = Vec::new();
            let mut dec_arms: Vec<String> = Vec::new();
            for (idx, choice) in choices.iter().enumerate() {
                if let Some(CsilLiteralValue::Text(lit)) = choice_arm_literal(choice) {
                    // `arms` holds exactly the choice's literal-Text entries, in the
                    // same relative order as `choices` — walking both in lockstep
                    // recovers each literal's absolute declaration index.
                    let (ctor, _) = lit_arms
                        .next()
                        .expect("StringEnum arms and choices' literal arms are in lockstep");
                    enc_arms.push(format!(
                        "{ctor} -> Cbor.Array [Cbor.int64 {idx}L; Cbor.Text \"{lit}\"]"
                    ));
                    dec_arms.push(format!(
                        "{idx}L -> if Cbor.to_text csil_v = \"{lit}\" then {ctor} else failwith (Printf.sprintf \"csilgen: {tn} literal mismatch at variant {idx}\")"
                    ));
                } else {
                    enc_arms.push(format!(
                        "{other_ctor} csil_s -> Cbor.Array [Cbor.int64 {idx}L; Cbor.Text csil_s]"
                    ));
                    dec_arms.push(format!("{idx}L -> {other_ctor} (Cbor.to_text csil_v)"));
                }
            }
            dec_arms.push(format!(
                "csil_n -> failwith (Printf.sprintf \"csilgen: unknown {tn} variant %Ld\" csil_n)"
            ));
            let enc = format!(
                "encode_{tn} (v : {tn}) : Cbor.t =\n  match v with {}",
                enc_arms.join(" | ")
            );
            let dec = format!(
                "decode_{tn} (csil_c : Cbor.t) : {tn} =\n  match csil_c with\n  | Cbor.Array [ csil_idx; csil_v ] -> (match Cbor.to_i64 csil_idx with {})\n  | _ -> failwith \"csilgen: expected union array for {tn}\"",
                dec_arms.join(" | ")
            );
            (enc, dec)
        }
        ChoiceShape::IntEnum { arms } => {
            let enc_arms: Vec<String> = arms
                .iter()
                .map(|(ctor, n)| format!("{ctor} -> Cbor.int64 {n}L"))
                .collect();
            let mut dec_arms: Vec<String> = arms
                .iter()
                .map(|(ctor, n)| format!("{n}L -> {ctor}"))
                .collect();
            dec_arms.push(
                "csil_n -> failwith (Printf.sprintf \"csilgen: unknown enum value %Ld\" csil_n)"
                    .to_string(),
            );
            let enc = format!(
                "encode_{tn} (v : {tn}) : Cbor.t =\n  match v with {}",
                enc_arms.join(" | ")
            );
            let dec = format!(
                "decode_{tn} (csil_c : Cbor.t) : {tn} =\n  match Cbor.to_i64 csil_c with {}",
                dec_arms.join(" | ")
            );
            (enc, dec)
        }
        // A mixed-kind all-literal enum (`"a" / 1`): still a bare-literal wire value
        // (no tagged-sum wrapper — it is an Enum per the shared classifier's
        // contract, not a Union), but no single `Cbor.to_text`/`Cbor.to_i64`
        // extractor fits every member's kind, so decode compares the whole decoded
        // `Cbor.t` against each literal's own rendering by structural equality.
        ChoiceShape::MixedEnum { arms } => {
            let enc_arms: Vec<String> = arms
                .iter()
                .map(|(ctor, lit)| format!("{ctor} -> {}", literal_cbor_expr(lit)))
                .collect();
            let mut dec_arms: Vec<String> = arms
                .iter()
                .map(|(ctor, lit)| {
                    format!("csil_c when csil_c = {} -> {ctor}", literal_cbor_expr(lit))
                })
                .collect();
            dec_arms.push(format!(
                "_ -> failwith \"csilgen: unknown {tn} enum literal\""
            ));
            let enc = format!(
                "encode_{tn} (v : {tn}) : Cbor.t =\n  match v with {}",
                enc_arms.join(" | ")
            );
            let dec = format!(
                "decode_{tn} (csil_c : Cbor.t) : {tn} =\n  match csil_c with {}",
                dec_arms.join(" | ")
            );
            (enc, dec)
        }
        ChoiceShape::Union { arms } => {
            let enc_arms: Vec<String> = arms
                .iter()
                .enumerate()
                .map(|(idx, (ctor, choice))| {
                    // A literal arm carries no payload of its own choosing — decode
                    // dispatches by index alone, so the wire byte must be the
                    // literal's own canonical value (mirroring the Go/Python
                    // generators' `emit_union_codec`), not the placeholder `Cbor.Null`
                    // this used to emit. `choice_arm_literal` sees through a
                    // `.default`-style control-operator wrapper on the arm.
                    if let Some(CsilLiteralValue::Text(text)) = choice_arm_literal(choice) {
                        format!("{ctor} -> Cbor.Array [Cbor.int64 {idx}L; Cbor.Text \"{text}\"]")
                    } else {
                        match choice_ctor(choice).1 {
                            Some(_) => {
                                let inner =
                                    enc_value(choice, "csil_x", records, choice_set, aliases);
                                format!("{ctor} csil_x -> Cbor.Array [Cbor.int64 {idx}L; {inner}]")
                            }
                            None => format!("{ctor} -> Cbor.Array [Cbor.int64 {idx}L; Cbor.Null]"),
                        }
                    }
                })
                .collect();
            let mut dec_arms: Vec<String> = arms
                .iter()
                .enumerate()
                .map(|(idx, (ctor, choice))| {
                    // A literal arm's payload is validated against the declared value
                    // rather than trusted from the index alone (mirrors the Go/Python
                    // generators' decode).
                    if let Some(CsilLiteralValue::Text(text)) = choice_arm_literal(choice) {
                        format!(
                            "{idx}L -> if Cbor.to_text csil_v = \"{text}\" then {ctor} else failwith (Printf.sprintf \"csilgen: {tn} literal mismatch at variant {idx}\")"
                        )
                    } else {
                        match choice_ctor(choice).1 {
                            Some(_) => {
                                let inner =
                                    dec_value(choice, "csil_v", records, choice_set, aliases);
                                format!("{idx}L -> {ctor} {inner}")
                            }
                            None => format!("{idx}L -> {ctor}"),
                        }
                    }
                })
                .collect();
            dec_arms.push(
                "csil_n -> failwith (Printf.sprintf \"csilgen: unknown union variant %Ld\" csil_n)"
                    .to_string(),
            );
            let enc = format!(
                "encode_{tn} (v : {tn}) : Cbor.t =\n  match v with {}",
                enc_arms.join(" | ")
            );
            let dec = format!(
                "decode_{tn} (csil_c : Cbor.t) : {tn} =\n  match csil_c with\n  | Cbor.Array [ csil_idx; csil_v ] -> (match Cbor.to_i64 csil_idx with {})\n  | _ -> failwith \"csilgen: expected union array for {tn}\"",
                dec_arms.join(" | ")
            );
            (enc, dec)
        }
    }
}

/// The transparent type aliases the codec resolves through, keyed by OCaml type
/// name: a `TypeDef` whose target is a map / array / scalar / reference / tuple
/// (NOT a record group or a choice, which have their own handling). A field
/// referencing one has no codec of its own, so it must encode/decode as the
/// underlying type rather than the `failwith` stub a bare non-record reference
/// yields — otherwise a `StringInt64Map = {* text => int}` field silently drops its
/// data. The named alias is a transparent abbreviation (`type string_int64_map =
/// (string * int64) list`), so the underlying map/array/scalar encoder operates on
/// the very same value the field already holds.
fn codec_aliases(
    spec: &CsilSpecSerialized,
) -> std::collections::HashMap<String, CsilTypeExpression> {
    spec.rules
        .iter()
        .filter_map(|r| match &r.rule_type {
            CsilRuleType::TypeDef(t) => match t {
                CsilTypeExpression::Group(_) | CsilTypeExpression::Choice(_) => None,
                other => Some((ocaml_type_name(&r.name), other.clone())),
            },
            _ => None,
        })
        .collect()
}

fn bounded_date(expr: &str, controls: &[csilgen_common::CsilControlOperator]) -> String {
    let checks: Vec<_> = controls
        .iter()
        .filter_map(|op| op.text_comparison())
        .map(|(op, bound)| format!("day {op} {bound:?}"))
        .collect();
    if checks.is_empty() {
        return expr.into();
    }
    format!(
        "(let day = {expr} in if {} then day else invalid_arg \"date outside bounds\")",
        checks.join(" && ")
    )
}

/// An OCaml expression encoding `expr` (a value of OCaml type for `ty`) to a
/// `Cbor.t`. Unsupported shapes raise at runtime via `failwith` (and never on the
/// corndogs/round-trip path), keeping the generated module well-typed.
fn enc_value(
    ty: &CsilTypeExpression,
    expr: &str,
    records: &std::collections::HashSet<String>,
    choices: &std::collections::HashSet<String>,
    aliases: &std::collections::HashMap<String, CsilTypeExpression>,
) -> String {
    match ty {
        CsilTypeExpression::Constrained {
            base_type,
            constraints,
        } if matches!(base_type.as_ref(), CsilTypeExpression::Builtin(n) if n == "date") => {
            let checked = bounded_date(expr, constraints);
            enc_value(base_type, &checked, records, choices, aliases)
        }
        CsilTypeExpression::Constrained { base_type, .. } => {
            enc_value(base_type, expr, records, choices, aliases)
        }
        CsilTypeExpression::Builtin(name) => match name.as_str() {
            "int" | "uint" | "nint" => format!("(Cbor.int64 {expr})"),
            "float" | "float16" | "float32" | "float64" => format!("(Cbor.Float {expr})"),
            "text" | "tstr" => format!("(Cbor.Text {expr})"),
            "bytes" | "bstr" => format!("(Cbor.Bytes {expr})"),
            "bool" => format!("(Cbor.Bool {expr})"),
            "date" => format!("(Cbor.Tag (1004, Cbor.Text (Cbor.calendar_date {expr})))"),
            "timestamp" => format!("(Cbor.Tag (0, Cbor.Text (Cbor.canonical_timestamp {expr})))"),
            "cddl_time" => format!("(Cbor.epoch_to_cbor {expr})"),
            "decimal" => format!("(Cbor.decimal_to_cbor {expr})"),
            // `any` is already a `Csil_cbor.t` value, so it passes straight through.
            "any" => expr.to_string(),
            "nil" | "null" => format!("(ignore {expr}; Cbor.Null)"),
            "true" | "false" => format!("(ignore {expr}; Cbor.Bool {name})"),
            // The value model has one "no value" item, and the decoder reads both
            // CBOR null and undefined as it.
            "undefined" => format!("(ignore {expr}; Cbor.Null)"),
            other => format!("(ignore {expr}; failwith \"csilgen: no codec for builtin {other}\")"),
        },
        CsilTypeExpression::Reference(name) => {
            let tn = ocaml_type_name(name);
            if records.contains(&tn) || choices.contains(&tn) {
                format!("(encode_{tn} {expr})")
            } else if let Some(underlying) = aliases.get(&tn) {
                // A transparent alias has no codec of its own; encode it as its
                // underlying type. The named OCaml abbreviation is structurally the
                // underlying type, so the field's value flows through unchanged.
                enc_value(underlying, expr, records, choices, aliases)
            } else {
                format!("(ignore {expr}; failwith \"csilgen: no codec for type {tn}\")")
            }
        }
        CsilTypeExpression::Array { element_type, .. } => {
            let inner = enc_value(element_type, "csil_e", records, choices, aliases);
            format!("(Cbor.Array (List.map (fun csil_e -> {inner}) {expr}))")
        }
        CsilTypeExpression::Map { key, value, .. } => {
            let ek = enc_value(key, "csil_k", records, choices, aliases);
            let ev = enc_value(value, "csil_v", records, choices, aliases);
            format!("(Cbor.Map (List.map (fun (csil_k, csil_v) -> ({ek}, {ev})) {expr}))")
        }
        // A tuple is a positional CBOR array; an absent optional element is encoded
        // as null-in-place so the array keeps its fixed length.
        CsilTypeExpression::Tuple(group) if !group.entries.is_empty() => {
            let vars: Vec<String> = (0..group.entries.len())
                .map(|i| format!("csil_t{i}"))
                .collect();
            let elems: Vec<String> = group
                .entries
                .iter()
                .zip(&vars)
                .map(|(e, var)| {
                    if matches!(e.occurrence, Some(CsilOccurrence::Optional)) {
                        let inner = enc_value(&e.value_type, "csil_x", records, choices, aliases);
                        format!("(match {var} with Some csil_x -> {inner} | None -> Cbor.Null)")
                    } else {
                        enc_value(&e.value_type, var, records, choices, aliases)
                    }
                })
                .collect();
            format!(
                "(let ({}) = {expr} in Cbor.Array [{}])",
                vars.join(", "),
                elems.join("; ")
            )
        }
        CsilTypeExpression::Literal(lit) => {
            format!("(ignore {expr}; {})", literal_cbor_expr(lit))
        }
        // The stub still names `expr`, so the generated binding is used.
        _ => format!("(ignore {expr}; failwith \"csilgen: no codec for this field shape\")"),
    }
}

/// An OCaml expression decoding `expr` (a `Cbor.t`) into a value of the OCaml type
/// for `ty`.
fn dec_value(
    ty: &CsilTypeExpression,
    expr: &str,
    records: &std::collections::HashSet<String>,
    choices: &std::collections::HashSet<String>,
    aliases: &std::collections::HashMap<String, CsilTypeExpression>,
) -> String {
    match ty {
        CsilTypeExpression::Constrained {
            base_type,
            constraints,
        } if matches!(base_type.as_ref(), CsilTypeExpression::Builtin(n) if n == "date") => {
            bounded_date(
                &dec_value(base_type, expr, records, choices, aliases),
                constraints,
            )
        }
        CsilTypeExpression::Constrained { base_type, .. } => {
            dec_value(base_type, expr, records, choices, aliases)
        }
        CsilTypeExpression::Builtin(name) => match name.as_str() {
            "int" | "uint" | "nint" => format!("(Cbor.to_i64 {expr})"),
            "float" | "float16" | "float32" | "float64" => format!("(Cbor.to_float {expr})"),
            "text" | "tstr" => format!("(Cbor.to_text {expr})"),
            "bytes" | "bstr" => format!("(Cbor.to_bytes {expr})"),
            "bool" => format!("(Cbor.to_bool {expr})"),
            "date" => format!(
                "(match {expr} with Cbor.Tag (1004, Cbor.Text s) -> Cbor.calendar_date s | _ -> failwith \"expected calendar date tag 1004\")"
            ),
            "timestamp" => format!(
                "(match {expr} with Cbor.Tag (0, Cbor.Text csil_s) -> Cbor.canonical_timestamp csil_s | _ -> failwith \"csilgen: bad timestamp\")"
            ),
            "cddl_time" => format!("(Cbor.epoch_of_cbor {expr})"),
            "decimal" => format!("(Cbor.decimal_of_cbor {expr})"),
            // `any` is carried as the codec's own value model: hand it back as-is.
            "any" => expr.to_string(),
            "nil" | "null" | "undefined" => format!(
                "(match {expr} with Cbor.Null -> () | _ -> failwith \"csilgen: expected null\")"
            ),
            "true" | "false" => format!(
                "(match {expr} with Cbor.Bool {name} -> () | _ -> failwith \"csilgen: expected {name}\")"
            ),
            other => format!("(ignore {expr}; failwith \"csilgen: no codec for builtin {other}\")"),
        },
        CsilTypeExpression::Reference(name) => {
            let tn = ocaml_type_name(name);
            if records.contains(&tn) || choices.contains(&tn) {
                format!("(decode_{tn} {expr})")
            } else if let Some(underlying) = aliases.get(&tn) {
                // A transparent alias decodes as its underlying type; the value the
                // map/array/scalar decoder returns is the named abbreviation's value.
                dec_value(underlying, expr, records, choices, aliases)
            } else {
                format!("(ignore {expr}; failwith \"csilgen: no codec for type {tn}\")")
            }
        }
        CsilTypeExpression::Array { element_type, .. } => {
            let inner = dec_value(element_type, "csil_e", records, choices, aliases);
            format!(
                "(match {expr} with Cbor.Array csil_xs -> List.map (fun csil_e -> {inner}) csil_xs | _ -> failwith \"csilgen: expected array\")"
            )
        }
        CsilTypeExpression::Map { key, value, .. } => {
            let dk = dec_value(key, "csil_k", records, choices, aliases);
            let dv = dec_value(value, "csil_v", records, choices, aliases);
            format!(
                "(match {expr} with Cbor.Map csil_kvs -> List.map (fun (csil_k, csil_v) -> ({dk}, {dv})) (Cbor.canonical_map csil_kvs) | _ -> failwith \"csilgen: expected map\")"
            )
        }
        // A tuple decodes positionally from a fixed-length CBOR array; an optional
        // element reads `None` from a null-in-place and `Some` otherwise.
        CsilTypeExpression::Tuple(group) if !group.entries.is_empty() => {
            let vars: Vec<String> = (0..group.entries.len())
                .map(|i| format!("csil_a{i}"))
                .collect();
            let elems: Vec<String> = group
                .entries
                .iter()
                .zip(&vars)
                .map(|(e, var)| {
                    if matches!(e.occurrence, Some(CsilOccurrence::Optional)) {
                        let inner = dec_value(&e.value_type, var, records, choices, aliases);
                        format!("(match {var} with Cbor.Null -> None | _ -> Some {inner})")
                    } else {
                        dec_value(&e.value_type, var, records, choices, aliases)
                    }
                })
                .collect();
            format!(
                "(match {expr} with Cbor.Array [{}] -> ({}) | _ -> failwith \"csilgen: expected tuple array\")",
                vars.join("; "),
                elems.join(", ")
            )
        }
        CsilTypeExpression::Literal(lit) => format!(
            "(if {expr} = ({}) then () else failwith \"csilgen: unexpected literal\")",
            literal_cbor_expr(lit)
        ),
        // The stub still names `expr`, so the generated binding is used.
        _ => format!("(ignore {expr}; failwith \"csilgen: no codec for this field shape\")"),
    }
}

/// Emit `encode_<tn>` / `decode_<tn>` clause bodies for one record (joined into the
/// mutually-recursive `let rec … and …` groups by the caller). `group`'s entries
/// have already been through `csilgen_common::hoist_inline_composites`, so a field's inline
/// group/choice already carries a `Reference` to its synthesized rule, matching the
/// type its `types.ml` declaration actually carries.
fn emit_record_codec(
    name: &str,
    group: &CsilGroupExpression,
    records: &std::collections::HashSet<String>,
    choices: &std::collections::HashSet<String>,
    aliases: &std::collections::HashMap<String, CsilTypeExpression>,
) -> (String, String) {
    let tn = ocaml_type_name(name);
    if group.compact {
        let fields = codec_fields(group);
        let mut slots = Vec::new();
        let mut names = Vec::new();
        let mut members = Vec::new();
        for (index, field) in fields.iter().enumerate() {
            let label = &field.label;
            let slot = format!("csil_slot{index}");
            let read = format!("v.{label}");
            let value = enc_value(
                &field.value_type,
                if field.optional { "csil_x" } else { &read },
                records,
                choices,
                aliases,
            );
            let dec = dec_value(&field.value_type, &slot, records, choices, aliases);
            if field.optional {
                slots.push(format!(
                    "(match {read} with Some csil_x -> {value} | None -> Cbor.Null)"
                ));
                members.push(format!(
                    "{label} = (match {slot} with Cbor.Null -> None | _ -> Some ({dec}))"
                ));
            } else {
                slots.push(value);
                members.push(format!("{label} = {dec}"));
            }
            names.push(slot);
        }
        let enc = format!(
            "encode_{tn} (v : {tn}) : Cbor.t = Cbor.Array [{}]",
            slots.join("; ")
        );
        let dec = format!(
            "decode_{tn} (csil_c : Cbor.t) : {tn} =\n  match csil_c with\n  | Cbor.Array [{}] -> {{ {} }}\n  | _ -> failwith \"invalid compact record\"",
            names.join("; "),
            members.join("; ")
        );
        return (enc, dec);
    }
    if group.entries.is_empty() {
        // The empty group is a `unit` alias; it round-trips as an empty CBOR map.
        let enc = format!("encode_{tn} (_v : {tn}) : Cbor.t = Cbor.Map []");
        let dec = format!(
            "decode_{tn} (csil_c : Cbor.t) : {tn} =\n  match csil_c with Cbor.Map _ -> () | _ -> failwith \"csilgen: expected map for {tn}\""
        );
        return (enc, dec);
    }
    let fields = codec_fields(group);

    let mut enc = String::new();
    enc.push_str(&format!("encode_{tn} (v : {tn}) : Cbor.t =\n"));
    enc.push_str("  Cbor.Map\n    (List.filter_map\n       (fun x -> x)\n       [\n");
    for f in &fields {
        if f.optional {
            let inner = enc_value(&f.value_type, "csil_x", records, choices, aliases);
            enc.push_str(&format!(
                "         (match v.{} with Some csil_x -> Some (Cbor.Text \"{}\", {inner}) | None -> None);\n",
                f.label, f.wire
            ));
        } else {
            let inner = enc_value(
                &f.value_type,
                &format!("v.{}", f.label),
                records,
                choices,
                aliases,
            );
            enc.push_str(&format!(
                "         Some (Cbor.Text \"{}\", {inner});\n",
                f.wire
            ));
        }
    }
    enc.push_str("       ])");

    let mut dec = String::new();
    dec.push_str(&format!("decode_{tn} (csil_c : Cbor.t) : {tn} =\n"));
    dec.push_str("  match csil_c with\n  | Cbor.Map csil_kvs ->\n");
    dec.push_str("      let csil_field k = List.assoc_opt (Cbor.Text k) csil_kvs in\n");
    dec.push_str("      let csil_req k =\n        match csil_field k with Some v -> v | None -> failwith (\"csilgen: missing field \" ^ k)\n      in\n");
    dec.push_str("      ignore csil_req;\n");
    dec.push_str("      {\n");
    for f in &fields {
        if f.optional {
            let inner = dec_value(&f.value_type, "csil_v", records, choices, aliases);
            dec.push_str(&format!(
                "        {} = (match csil_field \"{}\" with Some csil_v -> Some {inner} | None -> None);\n",
                f.label, f.wire
            ));
        } else {
            let inner = dec_value(
                &f.value_type,
                &format!("(csil_req \"{}\")", f.wire),
                records,
                choices,
                aliases,
            );
            dec.push_str(&format!("        {} = {inner};\n", f.label));
        }
    }
    dec.push_str("      }\n");
    dec.push_str(&format!(
        "  | _ -> failwith \"csilgen: expected map for {tn}\""
    ));

    (enc, dec)
}

/// Build `codec.ml`: a self-contained canonical-CBOR module plus per-record
/// `encode_<t>`/`decode_<t>` and the `encode_<t>_bytes`/`decode_<t>_bytes` wrappers
/// the typed client calls. `None` when the spec declares no record types. `spec` has
/// already been through `csilgen_common::hoist_inline_composites` (see `generate_ocaml`), so
/// every inline group/choice — field, array element, map key/value, or tuple slot,
/// at any nesting depth — already arrives here as its own `GroupDef`/`TypeDef`
/// rule and is covered by the same loop as a hand-written named rule, with no
/// separate hoisted-type pass.
fn generate_codec(spec: &CsilSpecSerialized) -> Option<String> {
    let records = codec_record_names(spec);
    if records.is_empty() && spec.rpc_operations().next().is_none() {
        return None;
    }
    let choice_set = codec_choice_names(spec);
    let aliases = codec_aliases(spec);
    let mut enc_clauses: Vec<String> = Vec::new();
    let mut dec_clauses: Vec<String> = Vec::new();
    let mut wrappers = String::new();
    let mut wrapper = |tn: &str| {
        wrappers.push_str(&format!(
            "let encode_{tn}_bytes (v : {tn}) : bytes = Cbor.encode (encode_{tn} v)\n"
        ));
        wrappers.push_str(&format!(
            "let decode_{tn}_bytes (b : bytes) : {tn} =\n  match Cbor.decode b with Ok c -> decode_{tn} c | Error e -> failwith e\n\n"
        ));
    };
    for rule in spec.rules.iter().filter(|r| has_own_codec(&r.rule_type)) {
        match &rule.rule_type {
            CsilRuleType::GroupDef(group)
            | CsilRuleType::TypeDef(CsilTypeExpression::Group(group)) => {
                let (enc, dec) =
                    emit_record_codec(&rule.name, group, &records, &choice_set, &aliases);
                enc_clauses.push(enc);
                dec_clauses.push(dec);
                wrapper(&ocaml_type_name(&rule.name));
            }
            CsilRuleType::TypeChoice(choices)
            | CsilRuleType::TypeDef(CsilTypeExpression::Choice(choices)) => {
                let (enc, dec) =
                    emit_choice_codec(&rule.name, choices, &records, &choice_set, &aliases);
                enc_clauses.push(enc);
                dec_clauses.push(dec);
                wrapper(&ocaml_type_name(&rule.name));
            }
            _ => {}
        }
    }

    let mut out = String::new();
    out.push_str("(* Generated CBOR (de)serializers for the CSIL value types. *)\n");
    out.push_str("(* Code generated by csilgen; DO NOT EDIT. *)\n\n");
    // Distinct request/response records may share a label (e.g. `queue`); the uses
    // here are type-directed-disambiguated, so silence warning 30 as `types.ml` does.
    out.push_str("[@@@warning \"-30\"]\n\n");
    out.push_str("open Types\n\n");
    // The canonical-CBOR value model + (de)serializer live in their own `Csil_cbor`
    // module so the `any` core type (a `Csil_cbor.t` field) and the codec share one
    // value type without a cycle between `types.ml` and `codec.ml`.
    out.push_str("module Cbor = Csil_cbor\n\n");
    if !enc_clauses.is_empty() {
        out.push_str(&binding_group(&enc_clauses));
        out.push_str(&binding_group(&dec_clauses));
    }
    out.push_str(&wrappers);
    let mut exceptions = std::collections::BTreeSet::new();
    let mut resolve = String::from(
        "let resolve_rpc_reply ~service ~op ~variant payload =\n  match service, op, variant with\n",
    );
    let own_codecs = own_codec_names(spec);
    for (service_rule, op, arms) in spec.rpc_operations() {
        let method = &op.name;
        let service = spec.declared_name(service_rule);
        let stem = op_stem(service_rule, op);
        let req = &op.input_type;
        let success = spec.declared_name(arms[0].rpc_variant_name().unwrap());
        let root = "root";
        if !op_input_is_null(req) && op_boundary_codec(&stem, "request", req, &own_codecs).1 {
            let enc = enc_value(req, "value", &records, &choice_set, &aliases);
            let dec = dec_value(req, root, &records, &choice_set, &aliases);
            out.push_str(&format!("let encode_{stem}_request value = Cbor.encode {enc}\nlet decode_{stem}_request bytes =\n  match Cbor.decode bytes with Ok root -> {dec} | Error e -> failwith e\n\n"));
        }
        let enc = enc_value(&arms[0], "value", &records, &choice_set, &aliases);
        if op_boundary_codec(&stem, "success", &arms[0], &own_codecs).1 {
            let dec = dec_value(&arms[0], root, &records, &choice_set, &aliases);
            out.push_str(&format!("let decode_{stem}_success bytes =\n  match Cbor.decode bytes with Ok root -> {dec} | Error e -> failwith e\n\n"));
        }
        let mut encoder = format!(
            "let encode_{stem}_reply = function\n  | Ok value -> ({success:?}, Cbor.encode {enc})\n"
        );
        resolve.push_str(&format!(
            "  | {service:?}, {method:?}, Some {success:?} -> payload\n"
        ));
        for arm in &arms[1..] {
            let variant = arm.rpc_variant_name().unwrap();
            let wire = spec.declared_name(variant);
            let tag = ocaml_module_name(variant);
            if exceptions.insert(tag.clone()) {
                let ty = map_type(arm);
                out.push_str(&format!("exception {tag}_refusal of {ty}\n\n"));
            }
            let enc = enc_value(arm, "value", &records, &choice_set, &aliases);
            let dec = dec_value(arm, root, &records, &choice_set, &aliases);
            encoder.push_str(&format!(
                "  | Error (`{tag} value) -> ({wire:?}, Cbor.encode {enc})\n"
            ));
            resolve.push_str(&format!("  | {service:?}, {method:?}, Some {wire:?} ->\n      (match Cbor.decode payload with Ok root -> raise ({tag}_refusal ({dec})) | Error e -> failwith e)\n"));
        }
        out.push_str(&encoder);
        out.push('\n');
        resolve.push_str(&format!(
            "  | {service:?}, {method:?}, _ -> failwith \"invalid RPC reply variant\"\n"
        ));
    }
    out.push_str(&resolve);
    out.push_str("  | _ -> payload\n");
    Some(format!("{}\n", out.trim_end()))
}

/// One `let ... and ...` group of codec clauses (`<name> <params> = <body>`). The group
/// lets rules refer to each other in any order. It is `rec` only when a body calls a
/// function of the group, because an unused `rec` is warning 39, an error in dune's
/// default profile.
fn binding_group(clauses: &[String]) -> String {
    let names: Vec<&str> = clauses
        .iter()
        .filter_map(|clause| clause.split_whitespace().next())
        .collect();
    let recursive = clauses.iter().any(|clause| {
        let body = clause.split_once('=').map_or("", |(_, body)| body);
        names.iter().any(|name| {
            body.match_indices(name).any(|(at, _)| {
                let before = body[..at].chars().next_back();
                let after = body[at + name.len()..].chars().next();
                !before.is_some_and(|c| c.is_alphanumeric() || c == '_')
                    && !after.is_some_and(|c| c.is_alphanumeric() || c == '_')
            })
        })
    });
    let keyword = if recursive { "let rec " } else { "let " };
    format!("{keyword}{}\n\n", clauses.join("\n\nand "))
}

// ---------------------------------------------------------------------------
// Operation helpers
// ---------------------------------------------------------------------------

/// A push op (`-> Event`) carries a `null` input type: there is no request to
/// send, so the generated call/handler takes no request value.
fn op_input_is_null(type_expr: &CsilTypeExpression) -> bool {
    matches!(type_expr, CsilTypeExpression::Builtin(name) if name == "null" || name == "nil")
}

/// Whether a choice arm is the conventional error half of a `Response / …Error`
/// union — the canonical `ServiceError` or any reference whose name ends in
/// `Error`/`_error`. The success type drops it so the client's typed reply is the
/// response record, not an opaque union; the error is surfaced via the transport.
fn is_error_arm(type_expr: &CsilTypeExpression) -> bool {
    matches!(
        type_expr,
        CsilTypeExpression::Reference(name)
            if name == "ServiceError" || name.ends_with("Error") || name.ends_with("_error")
    )
}

/// Reduce an operation output to its success type by dropping a top-level error
/// arm — the error half is surfaced as the `result`'s `Error`.
fn success_type(type_expr: &CsilTypeExpression) -> CsilTypeExpression {
    if let CsilTypeExpression::Choice(choices) = type_expr {
        let kept: Vec<CsilTypeExpression> = choices
            .iter()
            .filter(|c| !is_error_arm(c))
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

/// The builtins that map to an OCaml primitive (or the opaque CBOR value), i.e.
/// everything that does NOT resolve to a generated `Types` declaration.
fn is_primitive_builtin(name: &str) -> bool {
    matches!(
        name,
        "int"
            | "uint"
            | "float"
            | "text"
            | "tstr"
            | "bytes"
            | "bstr"
            | "bool"
            | "date"
            | "timestamp"
            | "cddl_time"
            | "decimal"
            | "nil"
            | "null"
            | "any"
    )
}

/// Whether a type expression resolves (anywhere within it) to a name declared in
/// the generated `Types` module — a reference, or a non-primitive builtin.
fn expr_uses_named_type(type_expr: &CsilTypeExpression) -> bool {
    match type_expr {
        CsilTypeExpression::Reference(_) => true,
        CsilTypeExpression::Builtin(name) => !is_primitive_builtin(name),
        CsilTypeExpression::Array { element_type, .. } => expr_uses_named_type(element_type),
        CsilTypeExpression::Map { key, value, .. } => {
            expr_uses_named_type(key) || expr_uses_named_type(value)
        }
        CsilTypeExpression::Tuple(group) => group
            .entries
            .iter()
            .any(|e| expr_uses_named_type(&e.value_type)),
        CsilTypeExpression::Constrained { base_type, .. } => expr_uses_named_type(base_type),
        CsilTypeExpression::Choice(choices) => choices.iter().any(expr_uses_named_type),
        _ => false,
    }
}

/// Whether the emitted client will reference any `Types` declaration, so the
/// `open Types` is actually used (a unary op's request or its success reply).
fn client_uses_types(spec: &CsilSpecSerialized) -> bool {
    spec.rules.iter().any(|rule| match &rule.rule_type {
        CsilRuleType::ServiceDef(service) => service.operations.iter().any(|op| {
            matches!(op.direction, CsilServiceDirection::Unidirectional)
                && ((!op_input_is_null(&op.input_type) && expr_uses_named_type(&op.input_type))
                    || expr_uses_named_type(&success_type(op.success_output())))
        }),
        _ => false,
    })
}

// ---------------------------------------------------------------------------
// Client surface
// ---------------------------------------------------------------------------

/// `client.ml`: one module per service exposing typed call functions. A call
/// takes the transport client plus per-operation `encode`/`decode` closures (the
/// codec is the consumer's — the generator never owns serialization) and returns a
/// `result`.
fn generate_client(spec: &CsilSpecSerialized) -> String {
    let records = codec_record_names(spec);
    let own_codecs = own_codec_names(spec);
    let mut out = String::new();
    out.push_str("(* Code generated by csilgen; DO NOT EDIT. *)\n\n");
    // `open Types` only when a typed call actually names a generated type — an
    // unused `open` is a hard error under dune's default warnings-as-errors.
    if client_uses_types(spec) {
        out.push_str("open Types\n\n");
    }
    if spec.rpc_operations().next().is_some() {
        out.push_str(CLIENT_PRELUDE_REPLY);
    } else {
        out.push_str(CLIENT_PRELUDE);
    }

    for rule in &spec.rules {
        if let CsilRuleType::ServiceDef(service) = &rule.rule_type {
            // Wire strings carry the declared CSIL service name verbatim
            // (docs/csil-rpc-transport.md §1.1), even when the module is renamed.
            out.push_str(&emit_client_module(
                &rule.name,
                spec.declared_name(&rule.name),
                service,
                &records,
                &own_codecs,
            ));
        }
    }
    // A single trailing newline (the formatter's end-of-file convention).
    format!("{}\n", out.trim_end())
}

const CLIENT_PRELUDE: &str = "\
(* The transport seam is supplied by the consumer: [call] performs the RPC named
   by (service, op) over its carrier and returns the raw reply payload, or an
   error string. The generated client owns serialization (it encodes the typed
   request and decodes the typed reply via [Codec]); the carrier only moves bytes. *)
type client = {
  call : service:string -> op:string -> payload:bytes -> (bytes, string) result;
}

let make_client ~call = { call }

";

/// The seam for a spec with a multi-arm (`A / B`) reply: the client needs the
/// envelope variant to pick the arm, which the bytes-only [call] cannot carry. The
/// field is required whenever emitted and only emitted then, so a spec without such
/// an op keeps [CLIENT_PRELUDE] unchanged.
const CLIENT_PRELUDE_REPLY: &str = "\
(* The transport seam is supplied by the consumer: [call] performs the RPC named
   by (service, op) over its carrier and returns the raw reply payload, or an
   error string. The generated client owns serialization (it encodes the typed
   request and decodes the typed reply via [Codec]); the carrier only moves bytes.

   This spec has operations with more than one reply arm, so the seam also needs
   [call_reply]: it performs the same RPC and returns the CSIL-RPC response
   envelope's [variant] (None when absent) with the reply payload. The client
   picks the arm from the variant: the success arm returns [Ok], a declared error
   arm returns its [Error] tag, and a missing or unknown variant returns
   [Error (`Decode _)]. *)
type client = {
  call : service:string -> op:string -> payload:bytes -> (bytes, string) result;
  call_reply :
    service:string -> op:string -> payload:bytes -> (string option * bytes, string) result;
}

let make_client ~call ~call_reply = { call; call_reply }

";

/// The `Codec.<fn>_<type>_bytes` base name for an operation input/output type, when
/// it is a reference to a record the codec covers. `None` for a non-record type, for
/// which the client falls back to the consumer-supplied codec closures.
fn op_codec_type(
    type_expr: &CsilTypeExpression,
    records: &std::collections::HashSet<String>,
) -> Option<String> {
    if let CsilTypeExpression::Reference(name) = type_expr {
        let tn = ocaml_type_name(name);
        if records.contains(&tn) {
            return Some(tn);
        }
    }
    None
}

fn emit_client_module(
    name: &str,
    wire_service: &str,
    service: &CsilServiceDefinition,
    records: &std::collections::HashSet<String>,
    own_codecs: &std::collections::HashSet<String>,
) -> String {
    let module = ocaml_module_name(name);
    let mut out = String::new();
    out.push_str(&format!("module {module} = struct\n"));
    out.push_str(&emit_wire_ids(service));

    for op in &service.operations {
        // Only unary request/response ops belong on the RPC client; channel ops
        // ride the server router surface.
        if !matches!(op.direction, CsilServiceDirection::Unidirectional) {
            out.push_str(&format!(
                "  (* channel operation {} is not part of the RPC client *)\n",
                op.name
            ));
            continue;
        }
        let fn_name = ocaml_ident(&op.name);
        let out_type = map_type(&success_type(op.success_output()));
        let null_input = op_input_is_null(&op.input_type);
        let resp_codec = op_codec_type(&success_type(op.success_output()), records);
        let req_codec = op_codec_type(&op.input_type, records);

        if let Some(arms) = op.rpc_reply_arms() {
            let stem = op_stem(name, op);
            let (param, payload) = if null_input {
                (String::new(), "Bytes.empty".into())
            } else {
                let ty = map_type(&op.input_type);
                let (codec, _) = op_boundary_codec(&stem, "request", &op.input_type, own_codecs);
                (
                    format!(" (req : {ty})"),
                    format!("(Codec.encode_{codec} req)"),
                )
            };
            let (success, _) = op_boundary_codec(&stem, "success", &arms[0], own_codecs);
            let wire_op = &op.name;
            out.push_str(&format!("  let {fn_name} (c : client){param} =\n    try\n      match c.call_reply ~service:{wire_service:?} ~op:{wire_op:?} ~payload:{payload} with\n      | Ok (variant, bytes) ->\n        Ok (Codec.decode_{success} (Codec.resolve_rpc_reply ~service:{wire_service:?} ~op:{wire_op:?} ~variant bytes))\n      | Error e -> Error (`Transport e)\n    with\n"));
            for arm in &arms[1..] {
                let tag = ocaml_module_name(arm.rpc_variant_name().unwrap());
                out.push_str(&format!(
                    "    | Codec.{tag}_refusal value -> Error (`{tag} value)\n"
                ));
            }
            out.push_str("    | Failure e | Invalid_argument e -> Error (`Decode e)\n\n");
            continue;
        }
        // The typed seam: when both ends are records the codec covers, the generated
        // method serializes/deserializes itself. Otherwise it keeps the explicit
        // encode/decode closures so an exotic payload stays callable.
        let decode_call = match &resp_codec {
            Some(tn) => format!("Codec.decode_{tn}_bytes payload"),
            None => "decode_response payload".to_string(),
        };
        match (null_input, &req_codec, &resp_codec) {
            (true, _, _) => {
                if resp_codec.is_some() {
                    out.push_str(&format!(
                        "  let {fn_name} (c : client) : ({out_type}, string) result =\n"
                    ));
                } else {
                    out.push_str(&format!(
                        "  let {fn_name} (c : client)\n      ~(decode_response : bytes -> {out_type}) :\n      ({out_type}, string) result =\n"
                    ));
                }
                out.push_str(&format!(
                    "    match c.call ~service:\"{wire_service}\" ~op:\"{}\" ~payload:Bytes.empty with\n",
                    op.name
                ));
            }
            (false, Some(req_tn), _) => {
                let in_type = map_type(&op.input_type);
                if resp_codec.is_some() {
                    out.push_str(&format!(
                        "  let {fn_name} (c : client) (req : {in_type}) : ({out_type}, string) result =\n"
                    ));
                } else {
                    out.push_str(&format!(
                        "  let {fn_name} (c : client)\n      ~(decode_response : bytes -> {out_type})\n      (req : {in_type}) : ({out_type}, string) result =\n"
                    ));
                }
                out.push_str(&format!(
                    "    match c.call ~service:\"{wire_service}\" ~op:\"{}\" ~payload:(Codec.encode_{req_tn}_bytes req) with\n",
                    op.name
                ));
            }
            (false, None, _) => {
                let in_type = map_type(&op.input_type);
                let decode_param = if resp_codec.is_some() {
                    String::new()
                } else {
                    format!("\n      ~(decode_response : bytes -> {out_type})")
                };
                out.push_str(&format!(
                    "  let {fn_name} (c : client)\n      ~(encode_request : {in_type} -> bytes){decode_param}\n      (req : {in_type}) : ({out_type}, string) result =\n"
                ));
                out.push_str(&format!(
                    "    match c.call ~service:\"{wire_service}\" ~op:\"{}\" ~payload:(encode_request req) with\n",
                    op.name
                ));
            }
        }
        out.push_str(&format!("    | Ok payload -> Ok ({decode_call})\n"));
        out.push_str("    | Error _ as e -> e\n\n");
    }

    // No blank line directly before `end` (the formatter's struct convention).
    format!("{}\nend\n\n", out.trim_end())
}

// ---------------------------------------------------------------------------
// Server surface
// ---------------------------------------------------------------------------

/// `services.ml`: one module per service with a handler record (one function per
/// operation), a verbose router (dispatch by op name) and — for wire-id-bearing
/// services — a compact router (dispatch by `@wire-id` ordinal).
fn generate_services(spec: &CsilSpecSerialized) -> String {
    let mut out = String::new();
    out.push_str("(* Code generated by csilgen; DO NOT EDIT. *)\n\n");
    // The server surface is codec-agnostic: handlers receive opaque payload bytes
    // and decode them with the consumer's codec, so it never names a [Types]
    // declaration (an `open Types` here would be an unused-open warning).
    if spec.rpc_operations().next().is_some() {
        out.push_str("open Types\n\n");
    }
    out.push_str(SERVER_PRELUDE);

    let own_codecs = own_codec_names(spec);
    for rule in &spec.rules {
        if let CsilRuleType::ServiceDef(service) = &rule.rule_type {
            out.push_str(&emit_service_module(&rule.name, service, &own_codecs));
        }
    }
    // A single trailing newline (the formatter's end-of-file convention).
    format!("{}\n", out.trim_end())
}

const SERVER_PRELUDE: &str = "\
(* A handler returns either a typed reply (the [variant] names the chosen output
   arm and [payload] is its encoded bytes) or a transport-level failure. *)
type outcome =
  | Reply of { variant : string; payload : bytes }
  | Transport_error of { status : int64; message : string }

let reply ~variant ~payload = Reply { variant; payload }
let transport_error ~status ~message = Transport_error { status; message }

";

fn emit_service_module(
    name: &str,
    service: &CsilServiceDefinition,
    own_codecs: &std::collections::HashSet<String>,
) -> String {
    let module = ocaml_module_name(name);
    let mut out = String::new();
    out.push_str(&format!("module {module} = struct\n"));
    out.push_str(&emit_wire_ids(service));

    // Handler record: one field per inbound operation. The field receives the
    // opaque request payload bytes; the handler decodes them with the generated
    // [Types] (the codec is the consumer's, never the generator's). A unary op
    // returns an [outcome]; a fire-and-forget channel op returns [unit]; a
    // push-only (reverse) op has no inbound handler. The typed request shape for
    // each op is documented alongside its field.
    out.push_str("  type handler = {\n");
    for op in &service.operations {
        if matches!(op.direction, CsilServiceDirection::Reverse) {
            continue;
        }
        let field = ocaml_ident(&op.name);
        let in_ty = if op_input_is_null(&op.input_type) {
            "unit".to_string()
        } else {
            map_type(&op.input_type)
        };
        if let Some(arms) = op.rpc_reply_arms() {
            let success = map_type(&arms[0]);
            let errors = arms[1..]
                .iter()
                .map(|arm| {
                    format!(
                        "`{} of {}",
                        ocaml_module_name(arm.rpc_variant_name().unwrap()),
                        map_type(arm)
                    )
                })
                .collect::<Vec<_>>()
                .join(" | ");
            out.push_str(&format!(
                "    {field} : {in_ty} -> ({success}, [ {errors} ]) result;\n"
            ));
            continue;
        }
        match op.direction {
            CsilServiceDirection::Unidirectional => {
                out.push_str(&format!(
                    "    (* request payload decodes to: {in_ty} *)\n    {field} : bytes -> outcome;\n"
                ));
            }
            CsilServiceDirection::Bidirectional | CsilServiceDirection::OneWay => {
                out.push_str(&format!(
                    "    (* channel message decodes to: {in_ty} *)\n    {field} : bytes -> unit;\n"
                ));
            }
            CsilServiceDirection::Reverse => {}
        }
    }
    out.push_str("  }\n\n");

    for op in &service.operations {
        if op.rpc_reply_arms().is_some() {
            let field = ocaml_ident(&op.name);
            let stem = op_stem(name, op);
            let request = if op_input_is_null(&op.input_type) {
                "ignore payload; ()".into()
            } else {
                let (codec, _) = op_boundary_codec(&stem, "request", &op.input_type, own_codecs);
                format!("Codec.decode_{codec} payload")
            };
            out.push_str(&format!("  let dispatch_{field} h payload =\n    let request = {request} in\n    let variant, payload = Codec.encode_{stem}_reply (h.{field} request) in\n    reply ~variant ~payload\n\n"));
        }
    }
    out.push_str(&emit_router_verbose(service));
    if service.wire_id.is_some() {
        out.push_str(&emit_router_compact(service));
    }

    // No blank line directly before `end` (the formatter's struct convention).
    format!("{}\nend\n\n", out.trim_end())
}

/// Emit `@wire-id` ordinal bindings (as `int64`, the safe width for a possibly
/// large ordinal). Emits nothing for a wire-id-free service so its output stays
/// byte-identical.
fn emit_wire_ids(service: &CsilServiceDefinition) -> String {
    let Some(service_id) = service.wire_id else {
        return String::new();
    };
    let mut out = String::new();
    out.push_str("  (* Wire-id ordinals (transport compact profiles). *)\n");
    out.push_str(&format!("  let service_wire_id = {service_id}L\n"));
    for op in &service.operations {
        if let Some(op_id) = op.wire_id {
            out.push_str(&format!(
                "  let op_{}_wire_id = {op_id}L\n",
                ocaml_ident(&op.name)
            ));
        }
    }
    out.push('\n');
    out
}

/// The verbose router dispatches one decoded request by its operation name to the
/// matching handler field. Request/reply decoding is the consumer's codec, passed
/// as `decode_<op>` closures so the router stays codec-agnostic.
fn emit_router_verbose(service: &CsilServiceDefinition) -> String {
    let mut out = String::new();
    out.push_str(
        "  (* Verbose router: dispatch one request by operation name to its handler\n     field, which decodes the opaque payload with the generated [Types]. *)\n",
    );
    // The return type is inferred as [outcome]; an explicit annotation would
    // overflow the formatter margin and read as Rust/Go ceremony, not OCaml.
    out.push_str("  let route (h : handler) ~(op : string) ~(payload : bytes) =\n");
    out.push_str("    match op with\n");
    for op in &service.operations {
        if !matches!(op.direction, CsilServiceDirection::Unidirectional) {
            continue;
        }
        let field = ocaml_ident(&op.name);
        if op.rpc_reply_arms().is_some() {
            let pattern = format!("{:?}", op.name);
            out.push_str(&format!("    | {pattern} -> dispatch_{field} h payload\n"));
            continue;
        }
        if op_input_is_null(&op.input_type) {
            out.push_str(&format!(
                "    | \"{}\" -> ignore payload; h.{field} Bytes.empty\n",
                op.name
            ));
        } else {
            out.push_str(&format!("    | \"{}\" -> h.{field} payload\n", op.name));
        }
    }
    out.push_str("    | other -> transport_error ~status:2L ~message:(\"unknown op: \" ^ other)\n");
    out.push('\n');
    out
}

/// The compact-profile router: dispatch by the operation's `@wire-id` ordinal
/// (`int64`) rather than its name. Emitted only for wire-id-bearing services.
fn emit_router_compact(service: &CsilServiceDefinition) -> String {
    let mut out = String::new();
    out.push_str(
        "  (* Compact router: dispatch one request by its @wire-id ordinal. The\n     verbose twin is [route]; the host calls whichever the negotiated profile\n     selected. *)\n",
    );
    out.push_str("  let route_compact (h : handler) ~(op_ord : int64) ~(payload : bytes) =\n");
    out.push_str("    match op_ord with\n");
    for op in &service.operations {
        if !matches!(op.direction, CsilServiceDirection::Unidirectional) {
            continue;
        }
        let Some(op_id) = op.wire_id else {
            continue;
        };
        let field = ocaml_ident(&op.name);
        if op.rpc_reply_arms().is_some() {
            let pattern = format!("{op_id}L");
            out.push_str(&format!("    | {pattern} -> dispatch_{field} h payload\n"));
            continue;
        }
        if op_input_is_null(&op.input_type) {
            out.push_str(&format!(
                "    | {op_id}L -> ignore payload; h.{field} Bytes.empty\n"
            ));
        } else {
            out.push_str(&format!("    | {op_id}L -> h.{field} payload\n"));
        }
    }
    // Pre-wrapped to the formatter's layout (the one-line form exceeds the margin).
    out.push_str(
        "    | other ->\n        transport_error ~status:2L\n          ~message:(Printf.sprintf \"unknown op ordinal: %Ld\" other)\n",
    );
    out.push('\n');
    out
}

/// The self-contained canonical-CBOR value model + (de)serializer, emitted as its own
/// `csil_cbor.ml` so the `any` core type (a `Csil_cbor.t` record field in `types.ml`)
/// and the codec (`codec.ml`) can share one value type without a module cycle. It
/// carries the bool/float/null items a payload may hold (the transport's envelope
/// codec does not), and owns the `decimal` core type's CBOR tag-4 wire form, so the
/// generated package stays standalone with no third-party dependency.
const CSIL_CBOR_OCAML: &str = r#"(* Code generated by csilgen; DO NOT EDIT. *)

type t =
  | Uint of int64
  | Nint of int64 (* the logical (negative) value; encodes as CBOR major type 1 *)
  | Bool of bool
  | Float of float
  | Null
  | Text of string
  | Bytes of bytes
  | Array of t list
  | Map of (t * t) list
  | Tag of int * t

let int64 (n : int64) : t = if Int64.compare n 0L >= 0 then Uint n else Nint n

let add_head buf major (u : int64) =
  let mt = major lsl 5 in
  let byte shift = Char.chr (Int64.to_int (Int64.logand (Int64.shift_right_logical u shift) 0xffL)) in
  if Int64.unsigned_compare u 24L < 0 then
    Buffer.add_char buf (Char.chr (mt lor Int64.to_int u))
  else if Int64.unsigned_compare u 0x100L < 0 then begin
    Buffer.add_char buf (Char.chr (mt lor 24));
    Buffer.add_char buf (byte 0)
  end
  else if Int64.unsigned_compare u 0x10000L < 0 then begin
    Buffer.add_char buf (Char.chr (mt lor 25));
    Buffer.add_char buf (byte 8);
    Buffer.add_char buf (byte 0)
  end
  else if Int64.unsigned_compare u 0x100000000L < 0 then begin
    Buffer.add_char buf (Char.chr (mt lor 26));
    for i = 3 downto 0 do Buffer.add_char buf (byte (i * 8)) done
  end
  else begin
    Buffer.add_char buf (Char.chr (mt lor 27));
    for i = 7 downto 0 do Buffer.add_char buf (byte (i * 8)) done
  end

let rec enc buf = function
  | Uint n -> add_head buf 0 n
  | Nint n -> add_head buf 1 (Int64.sub (Int64.neg n) 1L)
  | Bool b -> Buffer.add_char buf (if b then '\xf5' else '\xf4')
  | Null -> Buffer.add_char buf '\xf6'
  | Float f ->
    Buffer.add_char buf '\xfb';
    let bits = Int64.bits_of_float f in
    for i = 7 downto 0 do
      Buffer.add_char buf (Char.chr (Int64.to_int (Int64.logand (Int64.shift_right_logical bits (i * 8)) 0xffL)))
    done
  | Text s -> add_head buf 3 (Int64.of_int (String.length s)); Buffer.add_string buf s
  | Bytes b -> add_head buf 2 (Int64.of_int (Bytes.length b)); Buffer.add_bytes buf b
  | Array xs -> add_head buf 4 (Int64.of_int (List.length xs)); List.iter (enc buf) xs
  | Map kvs ->
    (* Canonical map ordering (RFC 8949 §4.2.1): entries are sorted by the bytewise
       lexicographic order of their *encoded* keys, so the same logical map always
       yields the same bytes regardless of insertion order (records are already in
       canonical order at generation time, so this is idempotent for them). *)
    let enc_key k = let b = Buffer.create 16 in enc b k; Buffer.to_bytes b in
    let sorted =
      List.stable_sort (fun (k1, _) (k2, _) -> compare (enc_key k1) (enc_key k2)) kvs
    in
    add_head buf 5 (Int64.of_int (List.length sorted));
    List.iter (fun (k, v) -> enc buf k; enc buf v) sorted
  | Tag (t, v) -> add_head buf 6 (Int64.of_int t); enc buf v

let encode (v : t) : bytes =
  let buf = Buffer.create 64 in
  enc buf v;
  Buffer.to_bytes buf

(* An integer, text, byte-string, bool or null key re-encodes to its raw bytes
   once its head is in shortest form, which [decode] checks. Any other key (a float,
   an array, a map, a tag) can arrive in a form [enc] does not write. No record has
   such a key, so [decode] checks the canonical order of a map that has one on its
   raw bytes itself. *)
let exact_key = function
  | Uint _ | Nint _ | Text _ | Bytes _ | Bool _ | Null -> true
  | Float _ | Array _ | Map _ | Tag _ -> false

(* A dynamic map must arrive with its keys strictly ascending, bytewise (RFC 8949
   section 4.2.1). Each key is compared with the previous one only, so the check is
   linear; a repeated key also fails it. For exact keys the bytes [enc] writes are
   the raw bytes; a map with another key was already checked on its raw bytes. *)
let canonical_map (kvs : (t * t) list) : (t * t) list =
  if List.for_all (fun (k, _) -> exact_key k) kvs then
    ignore
      (List.fold_left
         (fun prev (k, _) ->
           let cur = let buf = Buffer.create 16 in enc buf k; Buffer.contents buf in
           (match prev with
            | Some p when String.compare p cur >= 0 ->
              failwith "csil cbor: map keys are not in canonical order"
            | _ -> ());
           Some cur)
         None kvs);
  kvs

(* A record may list its fields in any order, but no map may repeat a key. The
   raw key bytes are compared, so the usual ascending input costs one linear pass
   and only out-of-order input is sorted. *)
let unique_keys (raw : (string * t) list) =
  let rec ascending = function
    | (a, _) :: ((b, _) :: _ as rest) -> String.compare a b < 0 && ascending rest
    | _ -> true
  in
  if not (ascending raw) then begin
    let rec adjacent = function
      | (a, k) :: ((b, _) :: _ as rest) ->
        if String.equal a b then
          failwith
            (match k with
             | Text s -> Printf.sprintf "csil cbor: duplicate key %S" s
             | _ -> "csil cbor: duplicate key")
        else adjacent rest
      | _ -> ()
    in
    adjacent (List.sort (fun (a, _) (b, _) -> String.compare a b) raw)
  end

let decode (b : bytes) : (t, string) result =
  let len = Bytes.length b in
  let byte i = Char.code (Bytes.get b i) in
  let need pos count =
    if pos < 0 || count < 0 || pos > len || len - pos < count then
      failwith "csilgen: truncated input"
  in
  let valid_utf8 s =
    let n = String.length s in
    let code i = Char.code s.[i] in
    let cont i = i < n && let c = code i in c >= 0x80 && c <= 0xbf in
    let rec loop i =
      if i = n then true else
      let c = code i in
      if c < 0x80 then loop (i + 1)
      else if c >= 0xc2 && c <= 0xdf && cont (i + 1) then loop (i + 2)
      else if c >= 0xe0 && c <= 0xef && i + 2 < n then
        let d = code (i + 1) in
        let second =
          if c = 0xe0 then d >= 0xa0 && d <= 0xbf
          else if c = 0xed then d >= 0x80 && d <= 0x9f
          else d >= 0x80 && d <= 0xbf
        in
        second && cont (i + 2) && loop (i + 3)
      else if c >= 0xf0 && c <= 0xf4 && i + 3 < n then
        let d = code (i + 1) in
        let second =
          if c = 0xf0 then d >= 0x90 && d <= 0xbf
          else if c = 0xf4 then d >= 0x80 && d <= 0x8f
          else d >= 0x80 && d <= 0xbf
        in
        second && cont (i + 2) && cont (i + 3) && loop (i + 4)
      else false
    in
    loop 0
  in
  let read_arg pos low =
    if low < 24 then (Int64.of_int low, pos + 1)
    else if low = 24 then (need pos 2; Int64.of_int (byte (pos + 1)), pos + 2)
    else if low = 25 then (need pos 3; Int64.of_int ((byte (pos + 1) lsl 8) lor byte (pos + 2)), pos + 3)
    else if low = 26 then begin
      need pos 5;
      let v = ref 0L in
      for i = 1 to 4 do v := Int64.logor (Int64.shift_left !v 8) (Int64.of_int (byte (pos + i))) done;
      (!v, pos + 5)
    end
    else if low = 27 then begin
      need pos 9;
      let v = ref 0L in
      for i = 1 to 8 do v := Int64.logor (Int64.shift_left !v 8) (Int64.of_int (byte (pos + i))) done;
      (!v, pos + 9)
    end
    else failwith "csilgen: bad head"
  in
  (* A map key must not spend more bytes on its head than its argument needs, so
     one key has one encoding and the raw-byte comparisons above are sound. A
     float's head says its width, not a length, so it is left alone. *)
  let shortest_head pos =
    need pos 1;
    let ib = byte pos in
    let major = ib lsr 5 and low = ib land 0x1f in
    if major <> 7 && low >= 24 && low <= 27 then begin
      let arg, _ = read_arg pos low in
      let floor = match low with 24 -> 24L | 25 -> 0x100L | 26 -> 0x10000L | _ -> 0x100000000L in
      if Int64.unsigned_compare arg floor < 0 then
        failwith "csil cbor: map key is not in shortest form"
    end
  in
  let rec dec depth pos =
    if depth > 64 then failwith "csilgen: nesting limit exceeded";
    need pos 1;
    let ib = byte pos in
    let major = ib lsr 5 and low = ib land 0x1f in
    if major = 7 then
      match low with
      | 20 -> (Bool false, pos + 1)
      | 21 -> (Bool true, pos + 1)
      | 22 | 23 -> (Null, pos + 1)
      | 25 ->
        let arg, p = read_arg pos low in
        let half = Int64.to_int arg in
        let exponent = (half lsr 10) land 0x1f and mantissa = float_of_int (half land 0x3ff) in
        let magnitude =
          if exponent = 0 then ldexp mantissa (-24)
          else if exponent = 31 then (if mantissa = 0.0 then infinity else nan)
          else ldexp (mantissa +. 1024.0) (exponent - 25)
        in
        (Float (if half land 0x8000 <> 0 then -. magnitude else magnitude), p)
      | 26 ->
        let arg, p = read_arg pos low in
        (Float (Int32.float_of_bits (Int64.to_int32 arg)), p)
      | 27 ->
        let arg, p = read_arg pos low in
        (Float (Int64.float_of_bits arg), p)
      | _ -> failwith "csilgen: unsupported simple value"
    else begin
      let arg, p = read_arg pos low in
      match major with
      | 0 -> (Uint arg, p)
      | 1 ->
        (* An argument of 2^63 or more reads as negative here, and -1 - arg would
           wrap to a wrong value, so it is out of range for int64. *)
        if Int64.compare arg 0L < 0 then failwith "csilgen: negative integer out of range";
        (Nint (Int64.sub (Int64.neg arg) 1L), p)
      | 2 ->
        if arg < 0L || arg > Int64.of_int (len - p) then failwith "csilgen: truncated byte string";
        let n = Int64.to_int arg in (Bytes (Bytes.sub b p n), p + n)
      | 3 ->
        if arg < 0L || arg > Int64.of_int (len - p) then failwith "csilgen: truncated text string";
        let n = Int64.to_int arg in
        let s = Bytes.sub_string b p n in
        if not (valid_utf8 s) then failwith "csilgen: invalid utf-8";
        (Text s, p + n)
      | 4 ->
        if arg < 0L || arg > Int64.of_int (len - p) then failwith "csilgen: array length exceeds remaining input";
        let n = Int64.to_int arg in
        let rec loop i pos acc =
          if i = 0 then (List.rev acc, pos)
          else let v, np = dec (depth + 1) pos in loop (i - 1) np (v :: acc)
        in
        let items, np = loop n p [] in
        (Array items, np)
      | 5 ->
        if arg < 0L || arg > Int64.of_int (len - p) then failwith "csilgen: map length exceeds remaining input";
        let n = Int64.to_int arg in
        let rec loop i pos acc raw =
          if i = 0 then (List.rev acc, List.rev raw, pos)
          else begin
            shortest_head pos;
            let k, p1 = dec (depth + 1) pos in
            let v, p2 = dec (depth + 1) p1 in
            loop (i - 1) p2 ((k, v) :: acc) ((Bytes.sub_string b pos (p1 - pos), k) :: raw)
          end
        in
        let kvs, raw, np = loop n p [] [] in
        unique_keys raw;
        if not (List.for_all (fun (_, k) -> exact_key k) raw) then
          ignore
            (List.fold_left
               (fun prev (cur, _) ->
                 (match prev with
                  | Some p when String.compare p cur >= 0 ->
                    failwith "csil cbor: map keys are not in canonical order"
                  | _ -> ());
                 Some cur)
               None raw);
        (Map kvs, np)
      | 6 -> let inner, np = dec (depth + 1) p in (Tag (Int64.to_int arg, inner), np)
      | _ -> failwith "csilgen: bad major"
    end
  in
  try
    let v, np = dec 0 0 in
    if np <> len then Error "csilgen: trailing bytes" else Ok v
  with
  | Failure m -> Error m
  | _ -> Error "csilgen: malformed cbor"

let to_i64 = function Uint n | Nint n -> n | _ -> failwith "csilgen: expected int"
let calendar_date s =
  let bad () = invalid_arg "expected YYYY-MM-DD" in
  if String.length s <> 10 || s.[4] <> '-' || s.[7] <> '-' then bad ();
  String.iteri (fun i c ->
    if i <> 4 && i <> 7 && (c < '0' || c > '9') then bad ()) s;
  let number pos len = int_of_string (String.sub s pos len) in
  let y = number 0 4 and m = number 5 2 and d = number 8 2 in
  let leap = y mod 4 = 0 && (y mod 100 <> 0 || y mod 400 = 0) in
  let days = [|31; (if leap then 29 else 28); 31;30;31;30;31;31;30;31;30;31|] in
  if m < 1 || m > 12 || d < 1 || d > days.(m-1) then bad ();
  s

(* [timestamp] stays RFC 3339 text so the package needs no Unix or time library.
   Encode and decode both pass it through here so a held value is always the one
   canonical UTC spelling every other target writes; the shape is matched by hand
   because the contract refuses forms a lenient parser would accept. *)
let epoch_first = -62135596800 (* 0001-01-01T00:00:00Z *)
let epoch_last = 253402300799 (* 9999-12-31T23:59:59Z *)

let fdiv a b = if a >= 0 then a / b else - ((- a + b - 1) / b)

(* Reads the strict RFC 3339 form into UTC epoch seconds and nanoseconds. The year
   must be 0001 to 9999 after conversion to UTC. *)
let parse_timestamp s =
  let bad () = failwith "csilgen: bad timestamp" in
  let n = String.length s in
  let digit i =
    if i >= n then bad ()
    else match s.[i] with '0' .. '9' as c -> Char.code c - 48 | _ -> bad ()
  in
  let number pos len =
    let r = ref 0 in
    for i = pos to pos + len - 1 do r := (!r * 10) + digit i done;
    !r
  in
  let expect i c = if i >= n || s.[i] <> c then bad () in
  let y = number 0 4 in
  expect 4 '-';
  let mo = number 5 2 in
  expect 7 '-';
  let d = number 8 2 in
  if n <= 10 || (s.[10] <> 'T' && s.[10] <> 't') then bad ();
  let h = number 11 2 in
  expect 13 ':';
  let mi = number 14 2 in
  expect 16 ':';
  let se = number 17 2 in
  let pos = ref 19 in
  let nanos = ref 0 in
  if !pos < n && s.[!pos] = '.' then begin
    incr pos;
    let start = !pos in
    while !pos < n && s.[!pos] >= '0' && s.[!pos] <= '9' do incr pos done;
    let len = !pos - start in
    if len < 1 || len > 9 then bad ();
    nanos := number start len;
    for _ = len to 8 do nanos := !nanos * 10 done
  end;
  if !pos >= n then bad ();
  let offset =
    match s.[!pos] with
    | 'Z' | 'z' -> if !pos + 1 <> n then bad () else 0
    | ('+' | '-') as sign ->
      if !pos + 6 <> n then bad ();
      let oh = number (!pos + 1) 2 in
      expect (!pos + 3) ':';
      let om = number (!pos + 4) 2 in
      if oh > 23 || om > 59 then bad ();
      (if sign = '-' then -1 else 1) * ((oh * 60) + om)
    | _ -> bad ()
  in
  let leap yr = yr mod 4 = 0 && (yr mod 100 <> 0 || yr mod 400 = 0) in
  let days = [|31; (if leap y then 29 else 28); 31;30;31;30;31;31;30;31;30;31|] in
  if y < 1 || mo < 1 || mo > 12 || d < 1 || d > days.(mo-1) || h > 23 || mi > 59 || se > 59 then bad ();
  (* Days-from-civil arithmetic (proleptic Gregorian) so the offset can move the
     instant across a day, month, or year boundary without a date library. *)
  let days_from_civil yr m dd =
    let yr = if m <= 2 then yr - 1 else yr in
    let era = fdiv yr 400 in
    let yoe = yr - (era * 400) in
    let mp = (m + 9) mod 12 in
    let doy = (((153 * mp) + 2) / 5) + dd - 1 in
    let doe = (yoe * 365) + (yoe / 4) - (yoe / 100) + doy in
    (era * 146097) + doe - 719468
  in
  let seconds = (((days_from_civil y mo d * 1440) + (h * 60) + mi - offset) * 60) + se in
  if seconds < epoch_first || seconds > epoch_last then bad ();
  (seconds, !nanos)

(* The canonical UTC text for an instant already known to lie in years 0001 to
   9999, so that both wire forms produce the same text. *)
let format_timestamp seconds nanos =
  let day = fdiv seconds 86400 in
  let second_of_day = seconds - (day * 86400) in
  let z = day + 719468 in
  let era = fdiv z 146097 in
  let doe = z - (era * 146097) in
  let yoe = (doe - (doe / 1460) + (doe / 36524) - (doe / 146096)) / 365 in
  let doy = doe - ((365 * yoe) + (yoe / 4) - (yoe / 100)) in
  let mp = ((5 * doy) + 2) / 153 in
  let ud = doy - (((153 * mp) + 2) / 5) + 1 in
  let um = if mp < 10 then mp + 3 else mp - 9 in
  let uy = yoe + (era * 400) + (if um <= 2 then 1 else 0) in
  let fraction =
    if nanos = 0 then ""
    else if nanos mod 1_000_000 = 0 then Printf.sprintf ".%03d" (nanos / 1_000_000)
    else if nanos mod 1000 = 0 then Printf.sprintf ".%06d" (nanos / 1000)
    else Printf.sprintf ".%09d" nanos
  in
  Printf.sprintf "%04d-%02d-%02dT%02d:%02d:%02d%sZ" uy um ud (second_of_day / 3600)
    (second_of_day / 60 mod 60) (second_of_day mod 60) fraction

let canonical_timestamp s =
  let seconds, nanos = parse_timestamp s in
  format_timestamp seconds nanos

(* [cddl_time] is CBOR tag 1 around epoch seconds. It is held as the same
   canonical text as a [timestamp], so both wire forms compare equal for one
   instant. *)
let epoch_to_cbor s =
  let seconds, nanos = parse_timestamp s in
  if nanos = 0 then Tag (1, int64 (Int64.of_int seconds))
  else Tag (1, Float (float_of_int seconds +. (float_of_int nanos /. 1e9)))

let epoch_of_cbor v =
  let bad () = failwith "csilgen: bad cddl_time" in
  let seconds, units =
    match v with
    | Tag (1, Uint n) ->
      if Int64.unsigned_compare n (Int64.of_int epoch_last) > 0 then bad ();
      (Int64.to_int n, 0)
    | Tag (1, Nint n) ->
      if Int64.compare n (Int64.of_int epoch_first) < 0 then bad ();
      (Int64.to_int n, 0)
    | Tag (1, Float value) ->
      (* The range test also refuses NaN and infinity, and it comes before the
         conversion to an integer, which is unspecified out of range. *)
      if not (value >= float_of_int (epoch_first - 1) && value <= float_of_int (epoch_last + 1))
      then bad ();
      let whole = Float.floor value in
      (* Two operations, not a fused multiply-add, which can round differently. *)
      let scaled = (value -. whole) *. 1e9 in
      let units = int_of_float (Float.floor (scaled +. 0.5)) in
      if units = 1_000_000_000 then (int_of_float whole + 1, 0) else (int_of_float whole, units)
    | _ -> bad ()
  in
  if seconds < epoch_first || seconds > epoch_last then bad ();
  format_timestamp seconds units

let to_text = function Text s -> s | _ -> failwith "csilgen: expected text"
let to_bytes = function Bytes b -> b | _ -> failwith "csilgen: expected bytes"
let to_bool = function Bool b -> b | _ -> failwith "csilgen: expected bool"
let to_float = function
  | Float f -> f
  | Uint n | Nint n -> Int64.to_float n
  | _ -> failwith "csilgen: expected float"

(* The `decimal` core type rides as a CBOR tag-4 decimal fraction `[exponent,
   mantissa]` (value = mantissa * 10^exponent), byte-identical with the other
   generators. OCaml has no decimal type, so it is carried as the exact decimal text
   and parsed/formatted here. *)
let decimal_to_cbor (s : string) : t =
  let s = String.trim s in
  let neg, rest =
    if String.length s > 0 && s.[0] = '-' then (true, String.sub s 1 (String.length s - 1))
    else if String.length s > 0 && s.[0] = '+' then (false, String.sub s 1 (String.length s - 1))
    else (false, s)
  in
  let int_part, frac_part =
    match String.index_opt rest '.' with
    | Some i -> (String.sub rest 0 i, String.sub rest (i + 1) (String.length rest - i - 1))
    | None -> (rest, "")
  in
  let digits = int_part ^ frac_part in
  let magnitude = if digits = "" then 0L else Int64.of_string digits in
  let mantissa = if neg then Int64.neg magnitude else magnitude in
  let exponent = Int64.of_int (-String.length frac_part) in
  Tag (4, Array [ int64 exponent; int64 mantissa ])

let decimal_of_cbor (v : t) : string =
  match v with
  | Tag (4, Array [ e; m ]) ->
    let exponent = Int64.to_int (to_i64 e) in
    let mantissa = to_i64 m in
    let digits = Int64.to_string (Int64.abs mantissa) in
    let body =
      if exponent >= 0 then digits ^ String.make exponent '0'
      else
        let scale = -exponent in
        let dl = String.length digits in
        if dl > scale then
          String.sub digits 0 (dl - scale) ^ "." ^ String.sub digits (dl - scale) scale
        else "0." ^ String.make (scale - dl) '0' ^ digits
    in
    if Int64.compare mantissa 0L < 0 then "-" ^ body else body
  | _ -> failwith "csilgen: expected CBOR tag 4 decimal"
"#;

#[cfg(test)]
mod tests;
