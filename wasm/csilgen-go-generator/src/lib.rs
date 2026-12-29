//! Go Code Generator for CSIL
//!
//! This example generator demonstrates how to create a fully functional
//! CSIL generator that produces Go code with struct definitions and service interfaces.

use csilgen_common::{
    ChoiceClass, CsilControlOperator, CsilDependsCompareOp, CsilDependsCondition,
    CsilFieldMetadata, CsilFieldVisibility, CsilGroupEntry, CsilGroupExpression, CsilGroupKey,
    CsilLiteralValue, CsilOccurrence, CsilRule, CsilRuleType, CsilServiceDefinition,
    CsilServiceDirection, CsilServiceOperation, CsilSizeConstraint, CsilSpecSerialized,
    CsilTypeExpression, CsilValidationConstraint, GeneratedFile, GenerationStats,
    GeneratorCapability, GeneratorMetadata, GeneratorWarning, HoistOptions, WarningLevel,
    WasmGeneratorInput, WasmGeneratorOutput, choice_arm_literal, classify_choice,
    hoist_inline_composites, wasm_interface::*,
};
use std::collections::HashMap;

/// Generate Go code from CSIL specifications
#[unsafe(no_mangle)]
pub extern "C" fn get_metadata() -> *const u8 {
    let metadata = GeneratorMetadata {
        name: "go-generator".to_string(),
        version: "1.0.0".to_string(),
        description: "Go code generator with service support".to_string(),
        target: "go".to_string(),
        capabilities: vec![
            GeneratorCapability::BasicTypes,
            GeneratorCapability::ComplexStructures,
            GeneratorCapability::Services,
            GeneratorCapability::FieldMetadata,
            GeneratorCapability::FieldVisibility,
            GeneratorCapability::ValidationConstraints,
        ],
        author: Some("CSIL Team".to_string()),
        homepage: Some("https://github.com/catalystcommunity/csilgen/go-generator".to_string()),
    };

    serialize_and_return_ptr(&metadata)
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
    let result = match deserialize_input(input_ptr, input_len) {
        Ok(input) => process_generation(input),
        Err(error_code) => return create_error_result(error_code),
    };

    match result {
        Ok(output) => serialize_and_return_ptr(&output),
        Err(_) => std::ptr::null_mut(),
    }
}

fn deserialize_input(input_ptr: *const u8, input_len: usize) -> Result<WasmGeneratorInput, i32> {
    if input_ptr.is_null() || input_len == 0 {
        return Err(error_codes::INVALID_INPUT);
    }

    if input_len > MAX_INPUT_SIZE {
        return Err(error_codes::INVALID_INPUT);
    }

    let input_slice = unsafe { std::slice::from_raw_parts(input_ptr, input_len) };
    let input_str = std::str::from_utf8(input_slice).map_err(|_| error_codes::INVALID_INPUT)?;

    serde_json::from_str::<WasmGeneratorInput>(input_str)
        .map_err(|_| error_codes::SERIALIZATION_ERROR)
}

fn process_generation(input: WasmGeneratorInput) -> Result<WasmGeneratorOutput, i32> {
    // Rewrite an inline (anonymous) record group — a field, array element, map
    // value/key, or tuple element typed directly as `{ ... }` rather than through a
    // named rule — to a `Reference` to a synthesized named rule, so it flows through
    // the same `record_names`/`emit_record_codec` machinery a named record gets.
    // Before this pass, `go_enc_value`/`go_dec_func` had no `Group` arm at all: an
    // inline group silently encoded as `cborNull{}` and decoded to its zero value,
    // a confirmed data-loss bug (`examples/multi-file/mixed/standalone.csil`'s
    // `metadata: { created: int, version: text }` field hits it in a pinned example).
    // A spec with no inline group is reproduced unchanged. See `hoist_inline_groups`
    // for why this generator does NOT also hoist inline CHOICES the way TypeScript/
    // OCaml/Kotlin do.
    let input = {
        let mut input = input;
        // An op boundary such as `Holder -> { * text => int } / Err` becomes a named
        // union first, so its inline arms hoist like any union's and the new name
        // goes through the reserved and collision renames below.
        input.csil_spec = csilgen_common::hoist_op_union_boundaries(&input.csil_spec);
        input.csil_spec = hoist_inline_groups(&input.csil_spec);
        // Hoisting first means the derived names below see the records the codec
        // will see, and synthesized names are checked like declared ones.
        // The generator writes a rule name as its Go identifier, so a CDDL name such
        // as `open-group` must become a legal identifier first.
        let legal = csilgen_common::rule_renames(&input.csil_spec, is_go_ident, pascal_case);
        input.csil_spec = csilgen_common::rename_rules(&input.csil_spec, &legal);
        let derived = derived_go_names(&input)?;
        let spec = input.csil_spec.clone();
        input.csil_spec = csilgen_common::rename_reserved(&spec, |name| {
            RESERVED_GO_NAMES.contains(&pascal_case(name).as_str())
                || GO_PREDECLARED.contains(&name)
                || rule_go_idents(&spec, name).iter().any(|ident| {
                    derived.get(ident).is_some_and(|owners| {
                        owners.iter().any(|owner| owner.as_deref() != Some(name))
                    })
                })
        });
        input.csil_spec = csilgen_common::rename_ident_collisions(&input.csil_spec, pascal_case);
        input
    };
    let mut config = GoConfig::from_options(&input.config.options)?;
    // A named type-choice with a non-literal variant is a union (a tagged sum); record
    // its name so the codec emits/calls its dedicated `csilEnc`/`csilDec` helper rather
    // than the null/zero stub. Literal-only choices are enums (handled via aliasing).
    config.union_names = union_defs(&input).into_iter().map(|(n, _)| n).collect();
    let mut warnings = Vec::new();
    let mut files = Vec::new();

    // Helper to build output path with optional subdirectory
    let make_path = |filename: &str| -> String {
        if config.output_subdir.is_empty() {
            filename.to_string()
        } else {
            format!("{}/{}", config.output_subdir, filename)
        }
    };

    // Generate types file
    if let Some(types_content) = generate_types(&input, &config, &mut warnings)? {
        files.push(GeneratedFile {
            path: make_path("types.gen.go"),
            content: types_content,
        });
    }

    // The exact-decimal helper is self-contained and only worth emitting when the
    // spec actually uses `decimal` under the default (`csil`) mapping; the library
    // mapping pulls the type from shopspring instead, so no helper is generated.
    if config.decimal_mapping == DecimalMapping::Csil && spec_uses_builtin(&input, "decimal") {
        files.push(GeneratedFile {
            path: make_path("csil_decimal.gen.go"),
            content: csil_decimal_file(&config),
        });
    }

    // The self-contained per-type CBOR codec: emitted whenever the spec has record
    // types, since that codec is what every payload (de)serializes through now (the
    // typed client owns the wire; no reflection/derive path remains).
    if let Some(codec_content) = generate_codec(&input, &config) {
        files.push(GeneratedFile {
            path: make_path("codec.gen.go"),
            content: codec_content,
        });
    }

    // Dispatch on target: the base `go` (and explicit `go-server`) target emits
    // the server interface; `go-client` emits a transport-agnostic client;
    // `go-typesonly` emits the types (and their validation/constructors) alone.
    // An unrecognized sub-target is an error, not a silent fall-through.
    // In self-contained package mode the genquickstart demonstrates both the calling
    // side (CSIL-RPC/Datagrams over the typed client) and the handling side (CSIL-Events
    // over the channel router), so the package must carry both surfaces for its own
    // quickstart to compile — regardless of which surface the target requested. Flat
    // (non-package) output stays byte-identical: it emits only the requested surface.
    // Mirrors the OCaml generator.
    let (want_client, want_server) = go_surfaces(&input)?;
    if input.csil_spec.service_count > 0 {
        if want_client
            && let Some(client_content) = generate_client(&input, &config, &mut warnings)?
        {
            files.push(GeneratedFile {
                path: make_path("client.gen.go"),
                content: client_content,
            });
        }
        if want_server
            && let Some(services_content) = generate_services(&input, &config, &mut warnings)?
        {
            files.push(GeneratedFile {
                path: make_path("services.gen.go"),
                content: services_content,
            });
        }
    }

    // Generate validation file if there are constraints. Constraints arrive via
    // two parallel systems — `@`-annotations (counted in fields_with_metadata_count)
    // and `.`-control-operators carried inline on the field's type — so the gate
    // alone is not authoritative; generate_validation returns None when neither
    // surface actually yields a check.
    let validation_content = generate_validation(&input, &config, &mut warnings)?;
    // The timestamp must-parser is defined in the validation file when a timestamp
    // comparison lands there; the constructor file then references it rather than
    // re-declaring it (one definition per package).
    let timestamp_helper_defined = validation_content
        .as_deref()
        .is_some_and(|c| c.contains("func mustParseTimestamp"));
    if let Some(validation_content) = validation_content {
        files.push(GeneratedFile {
            path: make_path("validation.gen.go"),
            content: validation_content,
        });
    }

    // Generate constructors file if there are types with defaults
    if config.generate_constructors
        && let Some(constructors_content) =
            generate_constructors(&input, &config, &mut warnings, timestamp_helper_defined)?
    {
        files.push(GeneratedFile {
            path: make_path("constructors.gen.go"),
            content: constructors_content,
        });
    }

    // Self-contained publishable-package mode: when `emit_packages` includes "go",
    // emit the module manifest (and a README) alongside the source so the OUTPUT
    // directory is itself a valid, `go build`-able module. A consumer points a
    // require at the published repo path and imports it — no extra scaffolding, and
    // no go.sum because the generated code is stdlib-only and dependency-free.
    if emit_packages_includes_go(&input.config.options) {
        let module_path = resolve_module_path(&input);
        files.push(GeneratedFile {
            // The manifest lives at the module root regardless of any output subdir;
            // packages nested under a subdir are still part of this one module.
            path: "go.mod".to_string(),
            content: format!("module {module_path}\n\ngo 1.21\n"),
        });
        // The README is opt-out: only an explicit `emit_readme: false` suppresses it,
        // so a missing or non-bool value (and `true`) keeps the default-on behavior.
        if wants_readme(&input.config.options) {
            files.push(GeneratedFile {
                path: "genquickstart.md".to_string(),
                content: package_readme(&input, &module_path, &config),
            });
        }
    }

    // Settle every Go source file on the gofmt fixpoint details no single
    // emitter owns (import ordering, exactly one trailing newline).
    for file in &mut files {
        if file.path.ends_with(".go") {
            file.content = gofmt_finish(std::mem::take(&mut file.content));
        }
    }

    let total_size: usize = files.iter().map(|f| f.content.len()).sum();

    let stats = GenerationStats {
        files_generated: files.len(),
        total_size_bytes: total_size,
        services_count: input.csil_spec.service_count,
        fields_with_metadata_count: input.csil_spec.fields_with_metadata_count,
        generation_time_ms: 100, // Mock generation time for WASM
        peak_memory_bytes: Some(estimate_memory_usage()),
    };

    warnings.extend(csilgen_common::rename_warnings(
        &input.csil_spec,
        &input.config.target,
    ));
    Ok(WasmGeneratorOutput {
        files,
        warnings,
        stats,
    })
}

/// Whether the output carries the client and the server surface. The base `go` (and
/// explicit `go-server`) target emits the server interface; `go-client` emits a
/// transport-agnostic client; `go-typesonly` emits the types alone. An unrecognized
/// sub-target is an error, not a silent fall-through.
fn go_surfaces(input: &WasmGeneratorInput) -> Result<(bool, bool), i32> {
    enum Surface {
        Server,
        Client,
        TypesOnly,
    }
    let surface = match input.config.target.as_str() {
        "go" | "go-server" => Surface::Server,
        "go-client" => Surface::Client,
        "go-typesonly" => Surface::TypesOnly,
        _ => return Err(error_codes::GENERATION_ERROR),
    };
    let pkg_mode = emit_packages_includes_go(&input.config.options);
    let want_client =
        matches!(surface, Surface::Client) || (pkg_mode && !matches!(surface, Surface::TypesOnly));
    let want_server =
        matches!(surface, Surface::Server) || (pkg_mode && !matches!(surface, Surface::TypesOnly));
    Ok((want_client, want_server))
}

/// Run the full Go generation for a prepared input and return the emitted files.
/// This is the exact path the wasm `generate` export drives; it is exposed so the
/// crate's own tests can run generation — and compile the emitted module — without
/// going through the pointer-based wasm boundary.
pub fn generate_go_files(input: WasmGeneratorInput) -> Result<Vec<GeneratedFile>, i32> {
    process_generation(input).map(|output| output.files)
}

/// Generate and return the files with the warnings, such as renamed rules.
pub fn generate_go_output(input: WasmGeneratorInput) -> Result<WasmGeneratorOutput, i32> {
    process_generation(input)
}

/// True only when the `emit_packages` generation option is an array containing the
/// `"go"` token. Parsed defensively against an arbitrary `serde_json::Value`: a
/// missing option, a non-array value, or an array without `"go"` all leave the
/// output as source-only. The token match is case-insensitive to be forgiving of
/// callers that pass `"Go"`.
fn emit_packages_includes_go(options: &HashMap<String, serde_json::Value>) -> bool {
    options
        .get("emit_packages")
        .and_then(|v| v.as_array())
        .is_some_and(|tokens| {
            tokens
                .iter()
                .filter_map(|v| v.as_str())
                .any(|token| token.eq_ignore_ascii_case("go"))
        })
}

/// Whether to emit the package `genquickstart.md`. Default true; only an explicit
/// `emit_readme: false` suppresses it, so a missing or non-bool value (and `true`)
/// leaves the README in place.
fn wants_readme(options: &HashMap<String, serde_json::Value>) -> bool {
    options.get("emit_readme").and_then(|v| v.as_bool()) != Some(false)
}

/// The module path written into `go.mod`. Precedence: an explicit `go_module`
/// option wins; otherwise an explicit `package_name`; otherwise an `example.com/`
/// path derived from the first service's wire base (falling back to a generic
/// client name). A bare token is a legal Go module path, so a lone `package_name`
/// is acceptable here even though it has no domain.
fn resolve_module_path(input: &WasmGeneratorInput) -> String {
    let options = &input.config.options;
    if let Some(module) = options
        .get("go_module")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
    {
        return module.to_string();
    }
    if let Some(package) = options
        .get("package_name")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
    {
        return package.to_string();
    }
    format!("example.com/{}", default_package_token(input))
}

/// Fallback identifier used when neither a module path nor a package name was
/// configured: the first service's lowercased identifier base, else a generic
/// client name. Purely a package-naming concern — wire strings stay verbatim.
fn default_package_token(input: &WasmGeneratorInput) -> String {
    input
        .csil_spec
        .rules
        .iter()
        .find_map(|rule| match &rule.rule_type {
            CsilRuleType::ServiceDef(_) => {
                Some(go_service_base(&input.csil_spec, &rule.name).to_lowercase())
            }
            _ => None,
        })
        .filter(|token| !token.is_empty())
        .unwrap_or_else(|| "csilgenclient".to_string())
}

/// Reduce a module path (or any slash/dot-bearing coordinate) to a legal Go package
/// identifier: the last path segment, lowercased, with every character outside
/// `[a-z0-9_]` dropped. Go's `package` clause must be a bare identifier even though
/// the module path naming that same package is a full slash path, so
/// `github.com/org/corndogsapi` collapses to `corndogsapi`. A leading digit (illegal
/// to start a Go identifier) is prefixed with `_`, and a segment that sanitizes to
/// nothing falls back to `api`, so the emitted clause always compiles.
fn go_package_ident(source: &str) -> String {
    let segment = source.rsplit('/').next().unwrap_or(source);
    let ident: String = segment
        .to_lowercase()
        .chars()
        .filter(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == '_')
        .collect();
    match ident.chars().next() {
        None => "api".to_string(),
        Some(first) if first.is_ascii_digit() => format!("_{ident}"),
        Some(_) => ident,
    }
}

/// The package version. Go modules carry their version in VCS tags rather than in
/// `go.mod`, so this feeds only the README; the accessor is kept so it matches the
/// `package_version` option the sibling language generators read.
fn resolve_package_version(options: &HashMap<String, serde_json::Value>) -> String {
    options
        .get("package_version")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("0.1.0")
        .to_string()
}

/// The Go import path and package name of the official transport library. It is not
/// yet published, so a consumer vendors it or adds a `replace` directive; the
/// genquickstart spells that out in its Install section.
const GO_TRANSPORT_MODULE: &str = "github.com/catalystcommunity/csilgen/transports/go";

/// Which transport sections a consumer wants in `genquickstart.md`. The
/// `genquickstart_transports` option is a JSON array subset of
/// `["rpc","events","datagrams"]`; unknown entries are ignored, and an absent or empty
/// value (or one that names none of the three) means "all three". Mirrors the
/// TypeScript reference so the CLI's `--readme-csil-*` flags drive every generator the
/// same way.
fn wanted_transports(options: &HashMap<String, serde_json::Value>) -> (bool, bool, bool) {
    let listed = match options.get("genquickstart_transports") {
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

/// README for the emitted module: a transport-by-transport **Quickstart** built on the
/// official `transports/go` library. The generated codec owns CBOR (de)serialization
/// of your types and the library owns the envelope, framing, and connection lifecycle;
/// you supply only a *carrier* that moves bytes, so the same typed surface rides HTTP,
/// TLS, a WebSocket, QUIC, or raw UDP unchanged. Each requested section (CSIL-RPC over
/// HTTP, CSIL-Events over TLS, CSIL-Datagrams over UDP) is a complete, copy-paste
/// program built on the library.
fn package_readme(input: &WasmGeneratorInput, module_path: &str, config: &GoConfig) -> String {
    let version = resolve_package_version(&input.config.options);
    let import_path = if config.output_subdir.is_empty() {
        module_path.to_string()
    } else {
        format!("{module_path}/{}", config.output_subdir)
    };
    let mut out = format!(
        "# {module_path}\n\n\
         Version {version}\n\n\
         Code generated by csilgen; DO NOT EDIT.\n\n\
         A typed CSIL client: the generated codec owns CBOR (de)serialization and the\n\
         [`transports/go`]({GO_TRANSPORT_MODULE}) library owns the envelope, framing,\n\
         and connection lifecycle. You supply only a *carrier* that moves bytes, so the\n\
         same typed surface rides HTTP, TLS, a WebSocket, QUIC, or raw UDP unchanged.\n\n\
         ## Install\n\n\
         ```sh\n\
         go get {import_path}\n\
         go get {GO_TRANSPORT_MODULE}\n\
         ```\n\n\
         The CSIL transport library is not yet published; until it is, vendor it or add\n\
         a `replace` directive in your `go.mod` pointing at a local checkout.\n\n"
    );

    let (rpc, events, datagrams) = wanted_transports(&input.config.options);
    // `package_readme` only renders in package mode, where the client surface is always
    // emitted (every target carries both surfaces, mirroring OCaml), so the typed RPC
    // example is meaningful regardless of which target was requested.
    let unary = first_unary_go_example(input, config);
    let channel = first_channel_go_example(input, config);
    if rpc {
        out.push_str(&go_rpc_section(
            &import_path,
            unary.as_ref(),
            input.csil_spec.rpc_operations().next().is_some(),
        ));
    }
    if events {
        out.push_str(&go_events_section(&import_path, channel.as_ref()));
    }
    if datagrams {
        out.push_str(&go_datagrams_section(&import_path, unary.as_ref()));
    }
    out
}

/// The pieces a unary (`->`) example call needs: the typed client constructor suffix
/// (`EchoClient` -> `api.NewEchoClient`), the method, a compiling sample request
/// literal (empty when the op takes no request), the request/response record type names
/// (so the datagram section can name `api.Encode<Req>`/`api.Decode<Res>`), and the op's
/// datagram ordinal.
struct GoExample {
    ctor: String,
    method: String,
    has_request: bool,
    sample: String,
    req_type: Option<String>,
    res_type: Option<String>,
    op_ord: u64,
}

/// The pieces the Events session needs to dispatch through the generated channel
/// router (`Route<Service>Channel`) and outbound encoder (`Encode<Service><Op>`):
/// the service interface name (which also prefixes the router/encoder), the wire
/// service name, the channel method name, the inbound record the router decodes and
/// hands to a handler (the op's input), the outbound record the encoder serializes
/// (the op's success output), and a compiling sample literal for the outbound record.
struct GoChannelExample {
    service_iface: String,
    wire_service: String,
    method: String,
    inbound_type: String,
    outbound_type: String,
    outbound_sample: String,
}

/// The first service (in declaration order) with a unidirectional op the typed client
/// actually emits (record success, and a null or record request), reduced to one
/// example call. `None` for a serviceless spec. The gating mirrors `emit_client_struct`
/// so the example always names a method that exists on the generated client.
fn first_unary_go_example(input: &WasmGeneratorInput, config: &GoConfig) -> Option<GoExample> {
    let records = record_names(input);
    for rule in &input.csil_spec.rules {
        let CsilRuleType::ServiceDef(service) = &rule.rule_type else {
            continue;
        };
        let base = go_service_base(&input.csil_spec, &rule.name);
        for op in &service.operations {
            if !matches!(op.direction, CsilServiceDirection::Unidirectional) {
                continue;
            }
            let success = go_success_type(op.success_output());
            let null_input = op_input_is_null(&op.input_type);
            if !is_record_ref(&success, &records)
                || !(null_input || is_record_ref(&op.input_type, &records))
            {
                continue;
            }
            return Some(GoExample {
                ctor: format!("{base}Client"),
                method: go_method_name(&op.name),
                has_request: !null_input,
                sample: if null_input {
                    String::new()
                } else {
                    go_request_sample(input, &op.input_type, &records, config)
                },
                req_type: (!null_input).then(|| type_ref_name(&op.input_type)),
                res_type: Some(type_ref_name(&success)),
                // The datagram ordinal is the op's @wire-id when present; otherwise a
                // channel-agreed placeholder the user fills in.
                op_ord: op.wire_id.unwrap_or(1),
            });
        }
    }
    None
}

/// The first service (in declaration order) with a `<->` op whose inbound and outbound
/// are both records, so the generated per-type codec helpers exist for a compiling
/// Events session. `None` when no service has a usable channel op — the Events section
/// then shows the handshake/heartbeat without typed dispatch.
fn first_channel_go_example(
    input: &WasmGeneratorInput,
    config: &GoConfig,
) -> Option<GoChannelExample> {
    let records = record_names(input);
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
            let success = go_success_type(op.success_output());
            if !is_record_ref(&success, &records) || !is_record_ref(&op.input_type, &records) {
                continue;
            }
            // The Events session dispatches through the generated server-side channel
            // router + encoder: the router decodes the op's input (inbound, handed to a
            // handler) and the encoder serializes the op's success output (outbound).
            return Some(GoChannelExample {
                service_iface: go_service_ident(&rule.name),
                // The wire carries the CSIL service name verbatim
                // (docs/cbor-wire-contract.md "RPC call naming").
                wire_service: input.csil_spec.declared_name(&rule.name).to_string(),
                method: go_method_name(&op.name),
                inbound_type: type_ref_name(&op.input_type),
                outbound_type: type_ref_name(&success),
                outbound_sample: go_request_sample(input, &success, &records, config),
            });
        }
    }
    None
}

/// CSIL-RPC over HTTP: a carrier implementing the generated `Transport` seam that
/// builds the request with the library's `RpcRequest` and parses the reply with
/// `RpcResponse` (never hand-rolled), POSTing to `{baseURL}/csil/v1/rpc`. The typed
/// client decodes the success payload; a non-zero transport status and the
/// `ServiceError` arm are surfaced distinctly. Rendered only when the package emits a
/// typed client (the `go-client` target); otherwise a short note points there.
fn go_rpc_section(import_path: &str, ex: Option<&GoExample>, typed_rpc: bool) -> String {
    let mut out = String::from("## CSIL-RPC (HTTP)\n\n");
    out.push_str(
        "Request/response. The library owns the envelope (`RpcRequest`/`RpcResponse`);\n\
         you bring a carrier that moves bytes. The HTTP carrier below is just one\n\
         example — swap `net/http` for any client (it satisfies the generated `Transport`\n\
         seam structurally).\n\n",
    );
    let Some(ex) = ex else {
        out.push_str(
            "This package emits no typed RPC client (generate the `go-client` target for\n\
             one), so there is no CSIL-RPC call to make here.\n\n",
        );
        return out;
    };
    out.push_str("```go\n");
    out.push_str("package main\n\n");
    out.push_str("import (\n");
    out.push_str(
        "\t\"bytes\"\n\t\"context\"\n\t\"fmt\"\n\t\"io\"\n\t\"net/http\"\n\t\"strings\"\n\n",
    );
    out.push_str(&format!(
        "\ttransport \"{GO_TRANSPORT_MODULE}\"\n\tapi \"{import_path}\"\n)\n\n"
    ));
    out.push_str(RPC_CARRIER_GO);
    if typed_rpc {
        out.push_str(RPC_CARRIER_REPLY_GO);
    }
    out.push('\n');
    out.push_str("func main() {\n");
    out.push_str(&format!(
        "\tclient := api.New{}(&HTTPRpcCarrier{{BaseURL: \"http://localhost:5080\"}})\n",
        ex.ctor
    ));
    if ex.has_request {
        out.push_str(&format!(
            "\tresp, err := client.{}(context.Background(), {})\n",
            ex.method, ex.sample
        ));
    } else {
        out.push_str(&format!(
            "\tresp, err := client.{}(context.Background())\n",
            ex.method
        ));
    }
    out.push_str("\tif err != nil {\n\t\tpanic(err)\n\t}\n");
    out.push_str("\tfmt.Printf(\"%+v\\n\", resp)\n");
    out.push_str("}\n```\n\n");
    out
}

/// CSIL-Events over TLS: a full session example. Opens a TLS byte stream wrapped as the
/// library's `StreamCarrier` (CSIL length-prefix framing), performs the
/// `$hello`/`$hello-ack` handshake, sends one outbound event whose payload the generated
/// codec encodes, and runs a recv loop that decodes each frame to an `Event`, answers
/// `$ping` with `$pong`, and decodes typed channel events with the generated codec. When
/// the spec has no usable channel op the typed dispatch is replaced with a note (the
/// handshake + heartbeat still apply to any connection).
fn go_events_section(import_path: &str, ch: Option<&GoChannelExample>) -> String {
    let mut out = String::from("## CSIL-Events (TLS)\n\n");
    out.push_str(
        "Typed, bidirectional event streams over a long-lived connection. The library\n\
         owns the `$hello`/`$hello-ack` handshake, the `$ping`/`$pong` heartbeat, and\n\
         framing; the generated channel router dispatches typed events. The TLS carrier\n\
         below is just one example — a WebSocket/WebTransport/QUIC carrier drops in\n\
         unchanged.\n\n",
    );
    out.push_str("```go\n");
    out.push_str("package main\n\n");
    out.push_str("import (\n");
    match ch {
        // The router dispatch needs a context, the codec adapter and handler need fmt.
        Some(_) => out.push_str("\t\"context\"\n\t\"crypto/tls\"\n\t\"fmt\"\n\n"),
        None => out.push_str("\t\"crypto/tls\"\n\t\"fmt\"\n\n"),
    }
    match ch {
        Some(_) => out.push_str(&format!(
            "\ttransport \"{GO_TRANSPORT_MODULE}\"\n\tapi \"{import_path}\"\n)\n\n"
        )),
        None => out.push_str(&format!("\ttransport \"{GO_TRANSPORT_MODULE}\"\n)\n\n")),
    }
    out.push_str(EVENTS_CARRIER_GO);
    out.push('\n');
    match ch {
        Some(ch) => {
            out.push_str(&go_channel_codec_and_handler(ch));
            out.push('\n');
            out.push_str(&go_events_session(ch));
        }
        None => out.push_str(EVENTS_NO_CHANNEL_SESSION_GO),
    }
    out.push_str("```\n\n");
    out
}

/// The codec adapter and handler the Events session feeds to the generated router.
/// The adapter bridges the router's byte-oriented `Codec` seam to the generated
/// per-type codec (decoding the inbound record, encoding the outbound record); the
/// handler implements the generated service interface — only the channel method is
/// exercised here, so the request/response methods ride the embedded interface.
fn go_channel_codec_and_handler(ch: &GoChannelExample) -> String {
    format!(
        r#"// channelCodec adapts the generated per-type codec to the router's Codec seam:
// Decode produces the inbound {inbound} the router hands to a handler; Encode
// serializes the outbound {outbound} the generated encoder pushes.
type channelCodec struct{{}}

func (channelCodec) Encode(value any) ([]byte, error) {{
	switch v := value.(type) {{
	case api.{outbound}:
		return api.Encode{outbound}(v)
	default:
		return nil, fmt.Errorf("unsupported channel type %T", value)
	}}
}}

func (channelCodec) Decode(data []byte, out any) error {{
	switch o := out.(type) {{
	case *api.{inbound}:
		decoded, err := api.Decode{inbound}(data)
		if err != nil {{
			return err
		}}
		*o = decoded
		return nil
	default:
		return fmt.Errorf("unsupported channel type %T", out)
	}}
}}

// eventHandlers implements the generated {service} interface. Only the channel method
// {method} is exercised on the events path; the request/response methods ride the
// embedded interface and are never called here.
type eventHandlers struct {{
	api.{service}
}}

func (eventHandlers) {method}(ctx context.Context, msg api.{inbound}) error {{
	fmt.Printf("channel event {method}: %+v\n", msg)
	return nil
}}
"#,
        inbound = ch.inbound_type,
        outbound = ch.outbound_type,
        service = ch.service_iface,
        method = ch.method,
    )
}

/// The channel session body for an Events connection that has a `<->` op: handshake,
/// one outbound event built by the generated encoder, and the recv loop that heartbeats
/// and dispatches inbound typed events into the generated channel router.
fn go_events_session(ch: &GoChannelExample) -> String {
    format!(
        r#"func session(carrier transport.FrameCarrier) error {{
	service := "{wire_service}"
	ctx := context.Background()
	codec := channelCodec{{}}
	handlers := eventHandlers{{}}

	// $hello / $hello-ack handshake (control plane). The peer's $hello-ack pins the
	// wire profile for the connection's lifetime.
	helloMsg := transport.Hello{{
		Versions: []uint64{{transport.VERSION}},
		Profiles: []string{{transport.ProfileVerbose.String()}},
		Service:  &service,
	}}
	hello, err := helloMsg.Encode()
	if err != nil {{
		return err
	}}
	if err := carrier.SendFrame(hello); err != nil {{
		return err
	}}
	ackFrame, err := carrier.RecvFrame()
	if err != nil {{
		return err
	}}
	if ackFrame == nil {{
		return fmt.Errorf("connection closed during handshake")
	}}
	ack, err := transport.DecodeHelloAck(ackFrame)
	if err != nil {{
		return err
	}}
	profile, ok := transport.ParseProfile(ack.Profile)
	if !ok {{
		return fmt.Errorf("unsupported profile %q", ack.Profile)
	}}

	// Send one outbound event: the generated encoder serializes the typed payload, the
	// library frames it as a verbose Event.
	method, payload, err := api.Encode{service}{method}(codec, {outbound_sample})
	if err != nil {{
		return err
	}}
	out, err := transport.NewVerboseEvent(&service, method, payload).Encode(profile)
	if err != nil {{
		return err
	}}
	if err := carrier.SendFrame(out); err != nil {{
		return err
	}}

	// Recv loop: decode each frame to an Event, answer $ping with $pong (the library
	// heartbeat), and dispatch typed channel events into the generated router.
	for {{
		frame, err := carrier.RecvFrame()
		if err != nil {{
			return err
		}}
		if frame == nil {{
			return nil // clean end of stream
		}}
		ev, err := transport.DecodeEvent(frame, profile)
		if err != nil {{
			return err
		}}
		if ev.Event != nil && *ev.Event == transport.PingName {{
			ping, err := transport.DecodeHeartbeat(ev.Payload)
			if err != nil {{
				return err
			}}
			pongMsg := transport.Heartbeat{{Nonce: ping.Nonce}}
			pongPayload, err := pongMsg.Encode()
			if err != nil {{
				return err
			}}
			pong, err := transport.NewVerboseEvent(&service, transport.PongName, pongPayload).Encode(profile)
			if err != nil {{
				return err
			}}
			if err := carrier.SendFrame(pong); err != nil {{
				return err
			}}
			continue
		}}
		if ev.Event != nil {{
			if err := api.Route{service}Channel(handlers, ctx, codec, *ev.Event, ev.Payload); err != nil {{
				return err
			}}
		}}
	}}
}}

func main() {{
	carrier, err := openTLSCarrier("localhost:7443")
	if err != nil {{
		panic(err)
	}}
	if err := session(carrier); err != nil {{
		panic(err)
	}}
}}
"#,
        wire_service = ch.wire_service,
        service = ch.service_iface,
        method = ch.method,
        outbound_sample = ch.outbound_sample,
    )
}

/// CSIL-Datagrams over UDP: encode a `->` request with the generated codec, wrap it in
/// the library's `Datagram`, and `SendDatagram` it fire-and-forget. The recv path
/// `DecodeDatagram`s an inbound datagram and decodes its payload with the generated
/// codec into the response type — there is NO synchronous response. The body lives in a
/// `runDatagrams(carrier)` helper so a test can drive it over a loopback carrier.
fn go_datagrams_section(import_path: &str, ex: Option<&GoExample>) -> String {
    let mut out = String::from("## CSIL-Datagrams (UDP)\n\n");
    out.push_str(
        "Unreliable, unordered, message-oriented. The library owns the `Datagram`\n\
         envelope; you bring a datagram carrier. The UDP carrier below is one example —\n\
         a WebRTC unreliable channel or QUIC datagrams drop in unchanged.\n\n",
    );
    let Some(ex) = ex else {
        out.push_str(
            "This package declares no record `->` operations, so there is no datagram\n\
             payload to encode.\n\n",
        );
        return out;
    };
    let (Some(req_type), Some(res_type)) = (&ex.req_type, &ex.res_type) else {
        out.push_str(
            "This package's `->` operations have null or non-record payloads;\n\
             (de)serialize them manually before framing.\n\n",
        );
        return out;
    };
    out.push_str("```go\n");
    out.push_str("package main\n\n");
    out.push_str("import (\n\t\"fmt\"\n\t\"net\"\n\n");
    out.push_str(&format!(
        "\ttransport \"{GO_TRANSPORT_MODULE}\"\n\tapi \"{import_path}\"\n)\n\n"
    ));
    out.push_str(&format!(
        r#"// opOrd is the operation's datagram ordinal — its @wire-id, or a channel-agreed number.
const opOrd = {op_ord}

// openUDPCarrier dials a UDP socket and wraps it as the library's DatagramCarrier.
func openUDPCarrier(addr string) (transport.DatagramCarrier, error) {{
	udpAddr, err := net.ResolveUDPAddr("udp", addr)
	if err != nil {{
		return nil, err
	}}
	conn, err := net.DialUDP("udp", nil, udpAddr)
	if err != nil {{
		return nil, err
	}}
	return transport.NewUDPDatagramCarrier(conn), nil
}}

// runDatagrams sends one `->` request as a Datagram fire-and-forget, then tries to
// decode a late inbound response. There is NO synchronous response: a datagram of the
// response type MAY arrive later — or never — so the caller must tolerate loss and
// reordering.
func runDatagrams(carrier transport.DatagramCarrier) error {{
	req := {req_sample}
	payload, err := api.Encode{req_type}(req)
	if err != nil {{
		return err
	}}
	// seq 0 marks an unsequenced datagram.
	datagram, err := transport.NewDatagram(opOrd, 0, payload).Encode()
	if err != nil {{
		return err
	}}
	if err := carrier.SendDatagram(datagram); err != nil {{
		return err
	}}

	inbound, err := carrier.RecvDatagram()
	if err != nil {{
		return err
	}}
	if inbound != nil {{
		dg, err := transport.DecodeDatagram(inbound)
		if err != nil {{
			return err
		}}
		resp, err := api.Decode{res_type}(dg.Payload)
		if err != nil {{
			return err
		}}
		fmt.Printf("late response: %+v\n", resp)
	}}
	return nil
}}

func main() {{
	carrier, err := openUDPCarrier("localhost:9000")
	if err != nil {{
		panic(err)
	}}
	if err := runDatagrams(carrier); err != nil {{
		panic(err)
	}}
}}
"#,
        op_ord = ex.op_ord,
        req_sample = ex.sample,
        req_type = req_type,
        res_type = res_type,
    ));
    out.push_str("```\n\n");
    out
}

/// A compiling Go literal for a unary op's request: `api.<Record>{ <required scalar
/// fields> }`. Only fields whose sample value needs no extra import are filled in;
/// the rest are left at their Go zero value, which keeps the snippet's import block
/// fixed and the literal valid (keyed struct literals do not require every field).
fn go_request_sample(
    input: &WasmGeneratorInput,
    ty: &CsilTypeExpression,
    records: &std::collections::HashSet<String>,
    config: &GoConfig,
) -> String {
    match ty {
        CsilTypeExpression::Reference(name) if records.contains(name) => {
            match find_record(input, name) {
                Some(group) => go_record_literal(input, name, group, records, config),
                None => format!("api.{name}{{}}"),
            }
        }
        _ => "nil".to_string(),
    }
}

/// `api.<Record>{ Field: <sample>, ... }` over the record's required fields, keyed by
/// the PascalCase names the generated Go struct uses. Fields whose type has no
/// import-free sample (timestamp, decimal, collections, choices) are omitted.
fn go_record_literal(
    input: &WasmGeneratorInput,
    name: &str,
    group: &CsilGroupExpression,
    records: &std::collections::HashSet<String>,
    config: &GoConfig,
) -> String {
    let fields: Vec<String> = group
        .entries
        .iter()
        .filter(|e| !matches!(e.occurrence, Some(CsilOccurrence::Optional)))
        .filter_map(|e| {
            let key = e.key.as_ref()?;
            let sample = go_scalar_sample(input, &e.value_type, records, config)?;
            let field = go_field_name_from_key_with_metadata(key, &e.metadata);
            Some(format!("{field}: {sample}"))
        })
        .collect();
    if fields.is_empty() {
        format!("api.{name}{{}}")
    } else {
        format!("api.{name}{{{}}}", fields.join(", "))
    }
}

/// An import-free Go sample value for a field type, or `None` when no value can be
/// fabricated without pulling in another import (timestamp, decimal) or modelling a
/// composite. A nested record recurses into its own literal.
fn go_scalar_sample(
    input: &WasmGeneratorInput,
    ty: &CsilTypeExpression,
    records: &std::collections::HashSet<String>,
    config: &GoConfig,
) -> Option<String> {
    match codec_unwrap_constrained(ty) {
        CsilTypeExpression::Builtin(name) => match name.as_str() {
            "date" => Some("\"1970-01-01\"".to_string()),
            "text" | "tstr" => Some("\"example\"".to_string()),
            "bool" => Some("false".to_string()),
            "int" | "nint" | "uint" | "float" | "float64" | "double" => Some("0".to_string()),
            "bytes" | "bstr" => Some("nil".to_string()),
            _ => None,
        },
        CsilTypeExpression::Reference(rname) if records.contains(rname) => {
            find_record(input, rname).map(|g| go_record_literal(input, rname, g, records, config))
        }
        // An enum field needs a declared member: its zero value is not one, and the
        // encoder refuses a value outside the declared set.
        CsilTypeExpression::Reference(rname) => match codec_aliases(input).get(rname) {
            Some(CsilTypeExpression::Choice(arms))
                if csilgen_common::enum_numbers(arms).is_some() =>
            {
                csilgen_common::enum_numbers(arms)?
                    .first()
                    .map(i64::to_string)
            }
            Some(target @ CsilTypeExpression::Choice(_)) => {
                go_scalar_sample(input, target, records, config)
            }
            _ => None,
        },
        CsilTypeExpression::Choice(choices) if choice_all_literal(choices) => {
            let uniform = enum_scalar_builtin(choices).is_some();
            match choices.iter().find_map(choice_arm_literal)? {
                CsilLiteralValue::Text(text) => Some(go_string_lit(text)),
                CsilLiteralValue::Integer(i) if uniform => Some(i.to_string()),
                CsilLiteralValue::Bool(b) if uniform => Some(b.to_string()),
                _ => None,
            }
        }
        _ => None,
    }
}

/// The record a type reference names, if any. A `Name = { ... }` rule parses as
/// `TypeDef(Group(..))`, a bare group rule as `GroupDef(..)`; both are records.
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

/// The CSIL-RPC HTTP carrier the Quickstart embeds — spec-independent, so a constant.
/// It builds the request envelope with the library's `RpcRequest`, POSTs it to
/// `{baseURL}/csil/v1/rpc`, and parses the reply with `RpcResponse`. `AsTransportError`
/// surfaces a non-zero transport status; the typed `ServiceError` arm (a status-0
/// variant) is surfaced separately so the typed client decodes success only. It
/// satisfies the generated `Transport` interface structurally.
const RPC_CARRIER_GO: &str = r#"// One example carrier: CSIL-RPC over an HTTP POST. The library owns the envelope
// (RpcRequest/RpcResponse); the carrier owns only the transport. It satisfies the
// generated Transport interface structurally — swap net/http for any HTTP client.
type HTTPRpcCarrier struct {
	BaseURL string
	HTTP    *http.Client // optional; defaults to http.DefaultClient
}

func (t *HTTPRpcCarrier) exchange(ctx context.Context, service, op string, req []byte) (transport.RpcResponse, error) {
	var none transport.RpcResponse
	envelope, err := transport.NewRpcRequest(service, op, req).Encode()
	if err != nil {
		return none, err
	}
	url := strings.TrimRight(t.BaseURL, "/") + "/csil/v1/rpc"
	httpReq, err := http.NewRequestWithContext(ctx, http.MethodPost, url, bytes.NewReader(envelope))
	if err != nil {
		return none, err
	}
	httpReq.Header.Set("Content-Type", "application/cbor")
	httpReq.Header.Set("Accept", "application/cbor")
	client := t.HTTP
	if client == nil {
		client = http.DefaultClient
	}
	httpResp, err := client.Do(httpReq)
	if err != nil {
		return none, err
	}
	defer httpResp.Body.Close()
	if httpResp.StatusCode < 200 || httpResp.StatusCode >= 300 {
		return none, fmt.Errorf("csil-rpc %s/%s: http %d", service, op, httpResp.StatusCode)
	}
	body, err := io.ReadAll(httpResp.Body)
	if err != nil {
		return none, err
	}
	resp, err := transport.DecodeRpcResponse(body)
	if err != nil {
		return none, err
	}
	// AsTransportError returns a StatusError for any non-zero transport status.
	if err := resp.AsTransportError(); err != nil {
		return none, err
	}
	return resp, nil
}

func (t *HTTPRpcCarrier) Call(ctx context.Context, service, op string, req []byte) ([]byte, error) {
	resp, err := t.exchange(ctx, service, op, req)
	return resp.Payload, err
}
"#;

/// Appended to the carrier only when the spec has a multi-arm operation: the client
/// needs the reply variant to tell the success arm from a declared error arm.
const RPC_CARRIER_REPLY_GO: &str = r#"
func (t *HTTPRpcCarrier) CallReply(ctx context.Context, service, op string, req []byte) (api.WireReply, error) {
	resp, err := t.exchange(ctx, service, op, req)
	return api.WireReply{Variant: resp.Variant, Payload: resp.Payload}, err
}
"#;

/// The TLS `StreamCarrier` opener — spec-independent. It dials a TLS byte stream and
/// wraps it in the library's `StreamCarrier`, whose 4-byte length-prefix framing keeps
/// the session logic transport-agnostic.
const EVENTS_CARRIER_GO: &str = r#"// One example carrier: a TLS byte stream framed with CSIL's 4-byte length prefix
// via the library's StreamCarrier. Swap tls.Dial for a WebSocket/QUIC stream.

// The max-frame guard is a carrier setting, not a generated constant: raise it when a
// peer accepts payloads larger than the 16 MiB default (the envelope adds framing and
// request metadata around the payload, so the limit must exceed the largest payload),
// or lower it to harden an exposed listener. Valid limits are 1..=transport.MaxFrameLimit
// and are checked at construction.
const maxFrame = transport.MaxFrameDefault

func openTLSCarrier(addr string) (transport.FrameCarrier, error) {
	conn, err := tls.Dial("tcp", addr, &tls.Config{})
	if err != nil {
		return nil, err
	}
	return transport.NewStreamCarrierWithMaxFrame(conn, maxFrame)
}
"#;

/// The Events session body when the spec declares no usable channel op: the handshake
/// and heartbeat still apply, so they are shown, with a note where typed dispatch would
/// go. Spec-independent, so a constant.
const EVENTS_NO_CHANNEL_SESSION_GO: &str = r#"func session(carrier transport.FrameCarrier) error {
	// $hello / $hello-ack handshake (control plane).
	helloMsg := transport.Hello{
		Versions: []uint64{transport.VERSION},
		Profiles: []string{transport.ProfileVerbose.String()},
	}
	hello, err := helloMsg.Encode()
	if err != nil {
		return err
	}
	if err := carrier.SendFrame(hello); err != nil {
		return err
	}
	ackFrame, err := carrier.RecvFrame()
	if err != nil {
		return err
	}
	if ackFrame == nil {
		return fmt.Errorf("connection closed during handshake")
	}
	ack, err := transport.DecodeHelloAck(ackFrame)
	if err != nil {
		return err
	}
	profile, ok := transport.ParseProfile(ack.Profile)
	if !ok {
		return fmt.Errorf("unsupported profile %q", ack.Profile)
	}

	// Recv loop: answer $ping with $pong. This package declares no <->/<- operations,
	// so there is no typed channel event to decode with the generated codec.
	for {
		frame, err := carrier.RecvFrame()
		if err != nil {
			return err
		}
		if frame == nil {
			return nil // clean end of stream
		}
		ev, err := transport.DecodeEvent(frame, profile)
		if err != nil {
			return err
		}
		if ev.Event != nil && *ev.Event == transport.PingName {
			ping, err := transport.DecodeHeartbeat(ev.Payload)
			if err != nil {
				return err
			}
			pongMsg := transport.Heartbeat{Nonce: ping.Nonce}
			pongPayload, err := pongMsg.Encode()
			if err != nil {
				return err
			}
			pong, err := transport.NewVerboseEvent(nil, transport.PongName, pongPayload).Encode(profile)
			if err != nil {
				return err
			}
			if err := carrier.SendFrame(pong); err != nil {
				return err
			}
		}
	}
}

func main() {
	carrier, err := openTLSCarrier("localhost:7443")
	if err != nil {
		panic(err)
	}
	if err := session(carrier); err != nil {
		panic(err)
	}
}
"#;

/// In-memory Go type selected for the CSIL `decimal` core type. The wire form is
/// CBOR tag 4 either way; this only changes what the generated struct field is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DecimalMapping {
    /// Emit a self-contained `CsilDecimal` helper (no third-party dependency).
    Csil,
    /// Use `github.com/shopspring/decimal.Decimal`.
    Library,
}

#[derive(Debug)]
struct GoConfig {
    package_name: String,
    output_subdir: String,
    use_json_tags: bool,
    use_yaml_tags: bool,
    generate_validation: bool,
    generate_constructors: bool,
    decimal_mapping: DecimalMapping,
    indent_style: String,
    go_imports: Vec<String>,
    /// Names of union types (non-literal type-choices) in the spec; populated after
    /// construction since it derives from the spec rules, not the options.
    union_names: std::collections::HashSet<String>,
}

impl GoConfig {
    /// The Go type a `decimal` field maps to under the active mapping. Both forms
    /// carry the identical CBOR tag-4 wire value; only the in-memory type differs.
    fn decimal_go_type(&self) -> &'static str {
        match self.decimal_mapping {
            DecimalMapping::Csil => "CsilDecimal",
            DecimalMapping::Library => "decimal.Decimal",
        }
    }

    /// Parse options into a config. A `decimal_mapping` other than `"csil"`
    /// (default) or `"library"` is a hard error so misconfiguration surfaces at
    /// generation time rather than silently degrading, matching the validate-early
    /// idiom used for `ts_bidirectional_transport`.
    fn from_options(options: &HashMap<String, serde_json::Value>) -> Result<Self, i32> {
        let go_package = options.get("go_package").and_then(|v| v.as_str());

        // The Go *package clause* must be a bare identifier, yet the same coordinate
        // doubles as the `go.mod` module path / import path, which is a slash path.
        // Derive the clause from the last path segment of whichever coordinate was
        // supplied (`go_package` taking precedence over `package_name`) so a single
        // path-style value — e.g. `github.com/org/corndogsapi` — yields both a valid
        // `module github.com/org/corndogsapi` line and a valid `package corndogsapi`.
        let ident_source = go_package
            .or_else(|| options.get("package_name").and_then(|v| v.as_str()))
            .unwrap_or("api");
        let package_name = go_package_ident(ident_source);

        // Optionally derive output subdirectory from go_module and go_package.
        // If go_module is provided, strip it from go_package to get the relative path.
        // e.g., go_module="github.com/foo/bar", go_package="github.com/foo/bar/v1/internal/config"
        // -> output_subdir="v1/internal/config"
        // If go_module is NOT provided, output_subdir remains empty (files go to --output dir).
        let output_subdir = options
            .get("go_module")
            .and_then(|v| v.as_str())
            .and_then(|module| {
                go_package.and_then(|pkg| {
                    pkg.strip_prefix(module)
                        .map(|s| s.trim_start_matches('/').to_string())
                })
            })
            .unwrap_or_default();

        // Parse go_imports as array of strings
        let go_imports = options
            .get("go_imports")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str().map(String::from))
                    .collect()
            })
            .unwrap_or_default();

        let decimal_mapping = match options.get("decimal_mapping") {
            None => DecimalMapping::Csil,
            Some(v) => match v.as_str() {
                Some("csil") => DecimalMapping::Csil,
                Some("library") => DecimalMapping::Library,
                _ => return Err(error_codes::GENERATION_ERROR),
            },
        };

        Ok(Self {
            package_name,
            output_subdir,
            use_json_tags: options
                .get("use_json_tags")
                .and_then(|v| v.as_bool())
                .unwrap_or(true),
            use_yaml_tags: options
                .get("use_yaml_tags")
                .and_then(|v| v.as_bool())
                .unwrap_or(true),
            generate_validation: options
                .get("generate_validation")
                .and_then(|v| v.as_bool())
                .unwrap_or(true),
            generate_constructors: options
                .get("generate_constructors")
                .and_then(|v| v.as_bool())
                .unwrap_or(true),
            decimal_mapping,
            indent_style: "\t".to_string(), // Go convention is tabs
            go_imports,
            union_names: std::collections::HashSet::new(),
        })
    }
}

fn generate_types(
    input: &WasmGeneratorInput,
    config: &GoConfig,
    warnings: &mut Vec<GeneratorWarning>,
) -> Result<Option<String>, i32> {
    let mut content = String::new();
    let records = record_names(input);

    // Package-level documentation
    let package_description = input
        .config
        .options
        .get("package_description")
        .and_then(|v| v.as_str())
        .unwrap_or("");

    if !package_description.is_empty() {
        // Add custom package description
        for line in package_description.lines() {
            content.push_str(&format!("// {line}\n"));
        }
        content.push_str("//\n");
    } else {
        // Default package comment
        content.push_str(&format!(
            "// Package {} contains generated types.\n",
            config.package_name
        ));
        content.push_str("//\n");
    }

    // Generated code warning
    content.push_str("// Code generated by csilgen; DO NOT EDIT.\n");

    // Package declaration
    content.push_str(&format!("package {}\n\n", config.package_name));

    // Imports are the caller-configured set plus whatever the mapped types force:
    // `timestamp` needs `time`, and a `decimal` under the library mapping needs
    // shopspring. The default decimal mapping pulls no third-party package here —
    // its CsilDecimal lives in the same package, in its own generated file.
    let mut imports = config.go_imports.clone();
    if input
        .csil_spec
        .rules
        .iter()
        .any(|r| csilgen_common::rule_enum_numbers(r).is_some())
        && !imports.iter().any(|i| i == "fmt")
    {
        imports.push("fmt".to_string());
    }
    if spec_uses_builtin(input, "timestamp") || spec_uses_builtin(input, "cddl_time") {
        imports.push("time".to_string());
    }
    if config.decimal_mapping == DecimalMapping::Library && spec_uses_builtin(input, "decimal") {
        imports.push("github.com/shopspring/decimal".to_string());
    }
    if !imports.is_empty() {
        content.push_str("import (\n");
        for import_path in &imports {
            content.push_str(&format!("{}\"{}\"", config.indent_style, import_path));
            content.push('\n');
        }
        content.push_str(")\n\n");
    }

    // Generate type definitions
    let mut has_types = false;
    for rule in &input.csil_spec.rules {
        match &rule.rule_type {
            CsilRuleType::GroupDef(group) => {
                has_types = true;
                content.push_str(&format!(
                    "// {} represents a structured data type\n",
                    rule.name
                ));
                content.push_str(&format!("type {} struct {{\n", rule.name));

                let mut rows = Vec::new();
                for entry in &group.entries {
                    if let Some(key) = &entry.key {
                        let field_name = go_field_name_from_key_with_metadata(key, &entry.metadata);
                        // Check for @go_type override first, otherwise map CSIL type
                        let go_type = get_go_type_override(&entry.metadata).unwrap_or_else(|| {
                            map_csil_type_to_go(
                                &entry.value_type,
                                &entry.occurrence,
                                config.decimal_go_type(),
                            )
                        });

                        // Add field documentation
                        let mut comments = Vec::new();
                        if let Some(description) = get_field_description(&entry.metadata) {
                            comments.push(format!("// {description}"));
                        }

                        if let Some(depends) = get_depends_comment(&entry.metadata) {
                            comments.push(format!("// depends-on: {depends}"));
                        }

                        // The direction goes in a comment: text after the pairs of a
                        // struct tag breaks `reflect.StructTag.Get` and `go vet`.
                        comments.extend(visibility_comment(&entry.metadata));

                        // Add struct tags
                        let mut tag_parts = Vec::new();

                        // Add JSON tags if enabled
                        if config.use_json_tags {
                            let json_name = go_json_name_from_key(key);

                            // Add omitempty for optional fields
                            if matches!(entry.occurrence, Some(CsilOccurrence::Optional)) {
                                tag_parts.push(format!("json:\"{},omitempty\"", json_name));
                            } else {
                                tag_parts.push(format!("json:\"{}\"", json_name));
                            }

                            if matches!(
                                get_field_visibility(&entry.metadata),
                                CsilFieldVisibility::SendOnly
                            ) {
                                warnings.push(GeneratorWarning {
                                        level: WarningLevel::Info,
                                        message: format!("Field '{field_name}' marked as send-only, consider separate request/response types"),
                                        location: None,
                                        suggestion: Some("Create separate request and response structs for better type safety".to_string()),
                                    });
                            }
                        }

                        // Add YAML tags if enabled
                        if config.use_yaml_tags {
                            let yaml_name = go_json_name_from_key(key);

                            // Check if this is a map type that should be inlined
                            // Map types with occurrence indicator should use inline
                            let is_inline_map =
                                matches!(&entry.value_type, CsilTypeExpression::Map { .. });

                            if is_inline_map {
                                tag_parts.push("yaml:\",inline\"".to_string());
                            } else if matches!(entry.occurrence, Some(CsilOccurrence::Optional)) {
                                tag_parts.push(format!("yaml:\"{},omitempty\"", yaml_name));
                            } else {
                                tag_parts.push(format!("yaml:\"{}\"", yaml_name));
                            }
                        }

                        rows.push(GoFieldRow {
                            comments,
                            name: field_name,
                            ty: reflow_go_type(&go_type, 1),
                            tag: (!tag_parts.is_empty())
                                .then(|| format!("`{}`", tag_parts.join(" "))),
                        });
                    }
                }
                content.push_str(&render_go_field_runs(&rows, 1));

                content.push_str("}\n\n");
            }
            CsilRuleType::TypeDef(CsilTypeExpression::Choice(arms))
            | CsilRuleType::TypeChoice(arms)
                if csilgen_common::is_text_enum(arms) =>
            {
                has_types = true;
                content.push_str(&go_text_enum(&rule.name, arms));
            }
            CsilRuleType::TypeDef(type_expr) => {
                has_types = true;

                // Special case: if TypeDef contains a Group expression, expand it as a struct
                if let CsilTypeExpression::Group(group) = type_expr {
                    content.push_str(&format!(
                        "// {} represents a structured data type\n",
                        rule.name
                    ));
                    content.push_str(&format!("type {} struct {{\n", rule.name));

                    let mut rows = Vec::new();
                    for entry in &group.entries {
                        if let Some(key) = &entry.key {
                            let field_name =
                                go_field_name_from_key_with_metadata(key, &entry.metadata);
                            // Check for @go_type override first, otherwise map CSIL type
                            let go_type =
                                get_go_type_override(&entry.metadata).unwrap_or_else(|| {
                                    map_csil_type_to_go(
                                        &entry.value_type,
                                        &entry.occurrence,
                                        config.decimal_go_type(),
                                    )
                                });

                            let mut comments = Vec::new();
                            if let Some(description) = get_field_description(&entry.metadata) {
                                comments.push(format!("// {description}"));
                            }

                            if let Some(depends) = get_depends_comment(&entry.metadata) {
                                comments.push(format!("// depends-on: {depends}"));
                            }
                            comments.extend(visibility_comment(&entry.metadata));

                            let mut tag_parts = Vec::new();

                            if config.use_json_tags {
                                let json_name = go_json_name_from_key(key);
                                if matches!(entry.occurrence, Some(CsilOccurrence::Optional)) {
                                    tag_parts.push(format!("json:\"{},omitempty\"", json_name));
                                } else {
                                    tag_parts.push(format!("json:\"{}\"", json_name));
                                }
                            }

                            if config.use_yaml_tags {
                                let yaml_name = go_json_name_from_key(key);
                                let is_inline_map =
                                    matches!(&entry.value_type, CsilTypeExpression::Map { .. });

                                if is_inline_map {
                                    tag_parts.push("yaml:\",inline\"".to_string());
                                } else if matches!(entry.occurrence, Some(CsilOccurrence::Optional))
                                {
                                    tag_parts.push(format!("yaml:\"{},omitempty\"", yaml_name));
                                } else {
                                    tag_parts.push(format!("yaml:\"{}\"", yaml_name));
                                }
                            }

                            rows.push(GoFieldRow {
                                comments,
                                name: field_name,
                                ty: reflow_go_type(&go_type, 1),
                                tag: (!tag_parts.is_empty())
                                    .then(|| format!("`{}`", tag_parts.join(" "))),
                            });
                        }
                    }
                    content.push_str(&render_go_field_runs(&rows, 1));

                    content.push_str("}\n\n");
                } else {
                    // Regular type alias
                    let go_type = reflow_go_type(
                        &map_csil_type_to_go(type_expr, &None, config.decimal_go_type()),
                        0,
                    );
                    content.push_str(&format!("// {} is a type alias\n", rule.name));
                    // A record alias is a Go alias (`=`): the codec passes the value
                    // straight to the record's encoder, and a defined type would need
                    // a conversion at every use.
                    let eq = if is_record_ref(codec_unwrap_constrained(type_expr), &records) {
                        "= "
                    } else {
                        ""
                    };
                    content.push_str(&format!("type {} {eq}{}\n\n", rule.name, go_type));
                }
            }
            _ => {} // Services handled separately
        }
    }

    if has_types {
        Ok(Some(content))
    } else {
        Ok(None)
    }
}

/// Client scaffolding emitted once at the top of `client.gen.go`: the
/// caller-supplied `Transport` every per-service client delegates to. Client errors
/// use the `RPC*Error` types in `codec.gen.go`, which the server also uses, so one
/// `errors.As` check works for every operation.
const CLIENT_PRELUDE_GO: &str = "\
// Transport is the caller-supplied byte carrier: it performs the call named by
// (service, op) with the already-encoded request bytes and returns the response
// bytes, or an error. Both names are the verbatim CSIL names (service as written,
// op in kebab-case as written), ready to go on the wire unmodified. The generated
// client owns (de)serialization via the codec; the carrier only moves bytes, so
// it can be HTTP, a queue, or an in-process loop.
type Transport interface {
\tCall(ctx context.Context, service string, op string, req []byte) ([]byte, error)
}
";

/// The `CallReply` seam, emitted in place of the plain `Transport` interface only
/// when the spec has a multi-arm operation, so other specs keep their earlier seam.
const CLIENT_REPLY_SEAM_GO: &str = "\
// WireReply is a status-zero CSIL-RPC reply: Variant names the declared output arm
// that Payload encodes. A transport returns it from CallReply.
type WireReply struct {
\tVariant *string
\tPayload []byte
}

// Transport is the caller-supplied byte carrier: it performs the call named by
// (service, op) with the already-encoded request bytes and returns the response
// bytes, or an error. Both names are the verbatim CSIL names (service as written,
// op in kebab-case as written), ready to go on the wire unmodified. The generated
// client owns (de)serialization via the codec; the carrier only moves bytes, so
// it can be HTTP, a queue, or an in-process loop. CallReply serves operations
// that declare several reply arms: it also returns the reply variant, so the
// client can return the success arm or the declared error arm.
type Transport interface {
\tCall(ctx context.Context, service string, op string, req []byte) ([]byte, error)
\tCallReply(ctx context.Context, service string, op string, req []byte) (WireReply, error)
}
";

/// The body of the self-contained `CsilDecimal` helper, injected as its own file
/// only when the spec uses `decimal` under the default mapping. It holds the exact
/// value (int exponent + big.Int mantissa); the generated `codec.gen.go` owns its
/// CBOR tag-4 wire form directly (no third-party CBOR library). Conversion to/from
/// shopspring is via String() and ParseCsilDecimal, so the helper itself takes no
/// dependency on shopspring either.
const CSIL_DECIMAL_GO: &str = r#"// CsilDecimal is the exact, base-10 `decimal` core type. On the wire it is CBOR
// tag 4 (decimal fraction): a two-element array [exponent, mantissa] whose value
// is Mantissa * 10^Exponent. The value is kept as exact integers, never a float,
// so no precision is lost. The wire (de)serialization lives in codec.gen.go, which
// reads/writes Exponent and mantissa() directly, so this type depends on no CBOR
// library. Interop with github.com/shopspring/decimal is via String()/ParseCsilDecimal.
type CsilDecimal struct {
	Exponent int64
	Mantissa *big.Int
}

// mantissa treats the zero value as 0 so a never-assigned CsilDecimal is usable.
func (d CsilDecimal) mantissa() *big.Int {
	if d.Mantissa == nil {
		return big.NewInt(0)
	}
	return d.Mantissa
}

// csilDecimalPlainLimit bounds the zeros String writes. A decoded exponent can be
// any int64, and plain text for a large one needs memory in proportion to it.
const csilDecimalPlainLimit = 1000

// String renders the exact value as canonical decimal text. This is the lossless
// bridge to other decimal libraries, e.g. shopspring.NewFromString(d.String()).
// An exponent beyond csilDecimalPlainLimit renders as <mantissa>e<exponent>.
func (d CsilDecimal) String() string {
	m := d.mantissa()
	if d.Exponent == 0 {
		return m.String()
	}
	if d.Exponent > csilDecimalPlainLimit || d.Exponent < -csilDecimalPlainLimit {
		return m.String() + "e" + strconv.FormatInt(d.Exponent, 10)
	}
	if d.Exponent > 0 {
		scale := new(big.Int).Exp(big.NewInt(10), big.NewInt(d.Exponent), nil)
		return new(big.Int).Mul(m, scale).String()
	}
	neg := m.Sign() < 0
	digits := new(big.Int).Abs(m).String()
	scale := int(-d.Exponent)
	sign := ""
	if neg {
		sign = "-"
	}
	if len(digits) <= scale {
		return sign + "0." + strings.Repeat("0", scale-len(digits)) + digits
	}
	return sign + digits[:len(digits)-scale] + "." + digits[len(digits)-scale:]
}

// ParseCsilDecimal parses canonical decimal text (what String produces, and what
// shopspring.Decimal.String emits) into an exact CsilDecimal.
func ParseCsilDecimal(s string) (CsilDecimal, error) {
	bad := fmt.Errorf("CsilDecimal: invalid decimal string %q", s)
	s = strings.TrimSpace(s)
	var exp int64
	if i := strings.IndexAny(s, "eE"); i >= 0 {
		e, err := strconv.ParseInt(s[i+1:], 10, 64)
		if err != nil {
			return CsilDecimal{}, bad
		}
		s, exp = s[:i], e
	}
	neg := false
	switch {
	case strings.HasPrefix(s, "-"):
		neg = true
		s = s[1:]
	case strings.HasPrefix(s, "+"):
		s = s[1:]
	}
	intPart, fracPart := s, ""
	if i := strings.IndexByte(s, '.'); i >= 0 {
		intPart, fracPart = s[:i], s[i+1:]
	}
	digits := intPart + fracPart
	if digits == "" {
		digits = "0"
	}
	// big.Int.SetString also accepts a sign, which would allow a second sign here.
	for _, c := range digits {
		if c < '0' || c > '9' {
			return CsilDecimal{}, bad
		}
	}
	m, ok := new(big.Int).SetString(digits, 10)
	if !ok {
		return CsilDecimal{}, bad
	}
	if neg {
		m.Neg(m)
	}
	frac := int64(len(fracPart))
	if exp < math.MinInt64+frac {
		return CsilDecimal{}, bad
	}
	return CsilDecimal{Exponent: exp - frac, Mantissa: m}, nil
}

// mustParseCsilDecimal parses a bound literal embedded at generation time. The text
// is fixed by the spec, so a parse failure signals a generator bug, not bad input.
func mustParseCsilDecimal(s string) CsilDecimal {
	d, err := ParseCsilDecimal(s)
	if err != nil {
		panic(err)
	}
	return d
}

// Cmp returns -1, 0, or +1 as d is less than, equal to, or greater than other.
// The comparison is exact: no float rounding can flip the result.
func (d CsilDecimal) Cmp(other CsilDecimal) int {
	dm, om := d.mantissa(), other.mantissa()
	dSign, oSign := dm.Sign(), om.Sign()
	switch {
	case dSign < oSign:
		return -1
	case dSign > oSign:
		return 1
	case dSign == 0:
		return 0
	}
	c := csilDecimalCmpAbs(dm, d.Exponent, om, other.Exponent)
	if dSign < 0 {
		return -c
	}
	return c
}

// csilDecimalCmpAbs compares |a|*10^ea with |b|*10^eb. It compares the decimal
// orders first, so it scales a mantissa only by a digit-count difference and
// never by an exponent difference, which a payload chooses.
func csilDecimalCmpAbs(a *big.Int, ea int64, b *big.Int, eb int64) int {
	aa, ab := new(big.Int).Abs(a), new(big.Int).Abs(b)
	da, db := int64(len(aa.String())), int64(len(ab.String()))
	// The sums are big.Int values because an int64 exponent plus a digit count can
	// overflow.
	oa := new(big.Int).Add(big.NewInt(da), big.NewInt(ea))
	ob := new(big.Int).Add(big.NewInt(db), big.NewInt(eb))
	if c := oa.Cmp(ob); c != 0 {
		return c
	}
	shift := db - da
	switch {
	case shift > 0:
		aa.Mul(aa, new(big.Int).Exp(big.NewInt(10), big.NewInt(shift), nil))
	case shift < 0:
		ab.Mul(ab, new(big.Int).Exp(big.NewInt(10), big.NewInt(-shift), nil))
	}
	return aa.Cmp(ab)
}
"#;

/// Assemble the standalone `csil_decimal.gen.go` file: package header, the imports
/// the helper needs (`math/big`, `strings`, the cbor codec), and the helper body.
fn csil_decimal_file(config: &GoConfig) -> String {
    let mut content = String::new();
    content.push_str(&format!(
        "// Package {} contains the exact-decimal helper.\n",
        config.package_name
    ));
    content.push_str("//\n");
    content.push_str("// Code generated by csilgen; DO NOT EDIT.\n");
    content.push_str(&format!("package {}\n\n", config.package_name));
    content.push_str("import (\n");
    content.push_str(&format!("{}\"fmt\"\n", config.indent_style));
    content.push_str(&format!("{}\"math\"\n", config.indent_style));
    content.push_str(&format!("{}\"math/big\"\n", config.indent_style));
    content.push_str(&format!("{}\"strconv\"\n", config.indent_style));
    content.push_str(&format!("{}\"strings\"\n", config.indent_style));
    content.push_str(")\n\n");
    content.push_str(CSIL_DECIMAL_GO);
    content
}

// ---------------------------------------------------------------------------
// Per-type CBOR codec (codec.gen.go)
//
// CSIL is the CBOR Service Interface Language; the canonical wire is a CBOR map
// keyed by the CSIL field name verbatim. Go could lean on a reflection codec
// (fxamacker), but that drags in a third-party dependency and keys by reflection
// at runtime; the references for this batch (C/Zig/OCaml/Dart/Swift) instead emit
// a self-contained per-type codec so the bytes are owned by generated code. Go
// follows the same shape here so every target agrees byte-for-byte.
// ---------------------------------------------------------------------------

/// The names of every record type in the spec (a `GroupDef`, or a `TypeDef` that
/// wraps a `Group`). Only records get a codec, so a `Reference` to one of these is
/// what a field/operation payload (de)serializes through.
fn record_names(input: &WasmGeneratorInput) -> std::collections::HashSet<String> {
    input
        .csil_spec
        .rules
        .iter()
        .filter_map(|rule| match &rule.rule_type {
            CsilRuleType::GroupDef(_) => Some(rule.name.clone()),
            CsilRuleType::TypeDef(CsilTypeExpression::Group(_)) => Some(rule.name.clone()),
            _ => None,
        })
        .collect()
}

/// Whether the spec declares any record type (and so wants a `codec.gen.go`).
fn spec_has_records(input: &WasmGeneratorInput) -> bool {
    input.csil_spec.rules.iter().any(|rule| {
        matches!(
            &rule.rule_type,
            CsilRuleType::GroupDef(_) | CsilRuleType::TypeDef(CsilTypeExpression::Group(_))
        )
    })
}

/// The CBOR encoding of a text key. Comparing these byte slices lexicographically
/// is exactly RFC 8949 §4.2.1 canonical key ordering, computed here at generation
/// time so the emitted encoder lays a record's map keys down in canonical order.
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

fn codec_unwrap_constrained(ty: &CsilTypeExpression) -> &CsilTypeExpression {
    match ty {
        CsilTypeExpression::Constrained { base_type, .. } => base_type,
        other => other,
    }
}

// ---------------------------------------------------------------------------
// Inline composite hoisting
//
// `csilgen_common::hoist_inline_composites` (see `crates/csilgen-common/src/
// hoist.rs`) hoists BOTH inline groups and inline non-literal choices, matching
// what TypeScript/OCaml/Kotlin want. Go wants only the first half: an inline
// GROUP has no codec of its own here (`go_enc_value`/`go_dec_func` have no
// `Group` arm — a confirmed data-loss bug, see `process_generation`), but an
// inline non-literal CHOICE already has a correct, tested codec rendered in
// place (`go_choice_enc_iife`/`go_choice_dec_closure`, a type-switch IIFE) —
// exercised by every pinned interop/example spec with a `text / "a" / "b"`-
// shaped field (`tests/interop/interop.csil`'s `note`/`size` fields,
// `examples/*/*.csil`'s `priority`/`type`/`error_type`/... fields). Hoisting
// those too would replace the inline type-switch with a named-reference
// indirection to a separate top-level union codec — semantically equivalent but
// NOT byte-identical output for shapes that already round-trip correctly today,
// which the pinned-spec byte-identical bar forbids.
//
// So: run the shared hoister (to get its naming/collision-reservation machinery
// — see `crates/csilgen-common/src/hoist.rs`'s `reserve`/`canonical_key` — for
// free on the group side), then splice every synthesized CHOICE rule back
// inline at its reference site(s) and drop the rule, leaving only the
// synthesized GROUP rules the pass exists to add — renamed through this
// generator's own `pascal_case` (this generator, unlike Kotlin, otherwise uses
// every rule name verbatim as its Go identifier — `generate_types`, `map_csil_
// type_to_go`'s `Reference` arm — trusting CSIL's own PascalCase-rule-name
// convention; the hoister's synthesized `<Owner>_<field>` name needs the same
// treatment applied explicitly, since nothing else in this generator's pipeline
// ever runs `pascal_case` on a rule name). `canonical_key` (the hoister's
// collision key) is alphanumeric-only and case-insensitive, so pascal-casing an
// already-reserved name cannot introduce a NEW collision with anything else.
fn hoist_inline_groups(spec: &CsilSpecSerialized) -> CsilSpecSerialized {
    let hoisted = hoist_inline_composites(spec, HoistOptions::default());
    let original_names: std::collections::HashSet<&str> =
        spec.rules.iter().map(|r| r.name.as_str()).collect();
    let mut drop_choices: HashMap<String, CsilTypeExpression> = HashMap::new();
    let mut rename_groups: HashMap<String, String> = HashMap::new();
    for rule in &hoisted.rules {
        if original_names.contains(rule.name.as_str()) {
            continue;
        }
        match &rule.rule_type {
            CsilRuleType::TypeDef(CsilTypeExpression::Choice(arms))
                if csilgen_common::is_text_enum(arms) =>
            {
                rename_groups.insert(rule.name.clone(), pascal_case(&rule.name));
            }
            CsilRuleType::TypeDef(choice @ CsilTypeExpression::Choice(_)) => {
                drop_choices.insert(rule.name.clone(), choice.clone());
            }
            CsilRuleType::GroupDef(_) => {
                rename_groups.insert(rule.name.clone(), pascal_case(&rule.name));
            }
            // The hoister only ever synthesizes the two shapes above (see
            // `hoist.rs`'s `push_rule` call sites).
            _ => {}
        }
    }
    let rewrite = HoistRewrite {
        drop_choices,
        rename_groups,
    };
    let rules: Vec<CsilRule> = hoisted
        .rules
        .into_iter()
        .filter(|r| !rewrite.drop_choices.contains_key(&r.name))
        .map(|r| rewrite.rule(&r))
        .collect();
    CsilSpecSerialized {
        rules,
        source_content: hoisted.source_content,
        service_count: hoisted.service_count,
        fields_with_metadata_count: hoisted.fields_with_metadata_count,
        declared_names: hoisted.declared_names.clone(),
    }
}

/// The two adjustments `hoist_inline_groups` makes to what the shared hoister
/// produced: drop a synthesized CHOICE rule and splice its body back inline
/// (`drop_choices`), and rename a KEPT synthesized GROUP rule's raw `<Owner>_
/// <field>` name to its Go identifier (`rename_groups`).
struct HoistRewrite {
    drop_choices: HashMap<String, CsilTypeExpression>,
    rename_groups: HashMap<String, String>,
}

impl HoistRewrite {
    /// Rewrite one rule: its own name (if it is a kept synthesized group) and
    /// every `Reference` reachable through its body.
    fn rule(&self, rule: &CsilRule) -> CsilRule {
        let rule_type = match &rule.rule_type {
            CsilRuleType::GroupDef(g) => CsilRuleType::GroupDef(self.group(g)),
            CsilRuleType::TypeDef(CsilTypeExpression::Group(g)) => {
                CsilRuleType::TypeDef(CsilTypeExpression::Group(self.group(g)))
            }
            CsilRuleType::TypeDef(t) => CsilRuleType::TypeDef(self.ty(t)),
            CsilRuleType::TypeChoice(arms) => {
                CsilRuleType::TypeChoice(arms.iter().map(|a| self.ty(a)).collect())
            }
            CsilRuleType::GroupChoice(groups) => {
                CsilRuleType::GroupChoice(groups.iter().map(|g| self.group(g)).collect())
            }
            CsilRuleType::ServiceDef(def) => {
                let mut service = def.clone();
                for op in &mut service.operations {
                    op.input_type = self.ty(&op.input_type);
                    op.output_type = self.ty(&op.output_type);
                }
                CsilRuleType::ServiceDef(service)
            }
        };
        CsilRule {
            name: self
                .rename_groups
                .get(&rule.name)
                .cloned()
                .unwrap_or_else(|| rule.name.clone()),
            rule_type,
            position: rule.position.clone(),
            doc_comments: rule.doc_comments.clone(),
        }
    }

    fn group(&self, group: &CsilGroupExpression) -> CsilGroupExpression {
        CsilGroupExpression {
            compact: group.compact,
            entries: group
                .entries
                .iter()
                .map(|entry| CsilGroupEntry {
                    value_type: self.ty(&entry.value_type),
                    ..entry.clone()
                })
                .collect(),
        }
    }

    fn ty(&self, ty: &CsilTypeExpression) -> CsilTypeExpression {
        match ty {
            CsilTypeExpression::Reference(name) => {
                if let Some(body) = self.drop_choices.get(name) {
                    // Recurse into the spliced-back body too, in case it itself
                    // referenced another synthesized choice (an arm that was
                    // itself hoisted).
                    return self.ty(body);
                }
                if let Some(renamed) = self.rename_groups.get(name) {
                    return CsilTypeExpression::Reference(renamed.clone());
                }
                ty.clone()
            }
            CsilTypeExpression::Array {
                element_type,
                occurrence,
            } => CsilTypeExpression::Array {
                element_type: Box::new(self.ty(element_type)),
                occurrence: occurrence.clone(),
            },
            CsilTypeExpression::Map {
                key,
                value,
                occurrence,
            } => CsilTypeExpression::Map {
                key: Box::new(self.ty(key)),
                value: Box::new(self.ty(value)),
                occurrence: occurrence.clone(),
            },
            CsilTypeExpression::Tuple(g) => CsilTypeExpression::Tuple(self.group(g)),
            CsilTypeExpression::Group(g) => CsilTypeExpression::Group(self.group(g)),
            CsilTypeExpression::Choice(arms) => {
                CsilTypeExpression::Choice(arms.iter().map(|a| self.ty(a)).collect())
            }
            CsilTypeExpression::Constrained {
                base_type,
                constraints,
            } => CsilTypeExpression::Constrained {
                base_type: Box::new(self.ty(base_type)),
                constraints: constraints.clone(),
            },
            // CDDL builtins Go has no type for. Every float width decodes through
            // the float64 path, the boolean literal types are literals, and
            // `undefined` is carried like `null`.
            CsilTypeExpression::Builtin(name) => match name.as_str() {
                "float16" | "float32" => CsilTypeExpression::Builtin("float".to_string()),
                "true" => CsilTypeExpression::Literal(CsilLiteralValue::Bool(true)),
                "false" => CsilTypeExpression::Literal(CsilLiteralValue::Bool(false)),
                "undefined" => CsilTypeExpression::Builtin("null".to_string()),
                _ => ty.clone(),
            },
            other => other.clone(),
        }
    }
}

// ---------------------------------------------------------------------------
// gofmt-fixpoint rendering
//
// Consumers check generated Go in and require a fresh regen to produce a zero
// diff against `gofmt -w`-settled files, so emission must land on gofmt's
// fixpoint rather than "close enough". The helpers below reproduce the two
// go/printer decisions that shape this generator's output: the one-line
// function-literal budget (`funcBody`, maxSize 100) and elastic-tab column
// alignment (`text/tabwriter`, padding 1), including `exprList`'s
// geometric-mean outlier break for composite-literal keys.
// ---------------------------------------------------------------------------

/// Renders a Go func literal on one line only when gofmt's `funcBody` would keep
/// it there: at most 5 statements, none spanning lines, and
/// `len(signature) + Σ len(stmt) + 2·(n−1) <= 100`. Anything else gets the block
/// form, which gofmt preserves verbatim (a body whose braces sit on different
/// lines is never re-joined). `indent` is the tab depth of the line the literal
/// starts on; multi-line statements passed in must already be rendered at
/// `indent + 1` (first line bare, continuation lines fully indented).
fn go_closure(sig: &str, stmts: &[String], indent: usize) -> String {
    const GOFMT_ONE_LINE_BUDGET: usize = 100;
    let one_line = !sig.contains('\n')
        && stmts.len() <= 5
        && stmts.iter().all(|s| !s.contains('\n'))
        && sig.len()
            + stmts.iter().map(String::len).sum::<usize>()
            + 2 * stmts.len().saturating_sub(1)
            <= GOFMT_ONE_LINE_BUDGET;
    if one_line {
        return format!("{sig} {{ {} }}", stmts.join("; "));
    }
    let tabs = "\t".repeat(indent);
    let mut out = format!("{sig} {{\n");
    for stmt in stmts {
        out.push_str(&format!("{tabs}\t{stmt}\n"));
    }
    out.push_str(&format!("{tabs}}}"));
    out
}

/// Renders an `if` statement in block form. gofmt never fits a non-empty block
/// statement on one line, so any closure carrying one of these is forced
/// multi-line by construction — exactly the `nodeSize` newline rule.
fn go_if(cond: &str, stmts: &[String], indent: usize) -> String {
    let tabs = "\t".repeat(indent);
    let mut out = format!("if {cond} {{\n");
    for stmt in stmts {
        out.push_str(&format!("{tabs}\t{stmt}\n"));
    }
    out.push_str(&format!("{tabs}}}"));
    out
}

/// Re-renders anonymous `struct { … }` types (the one-line spelling
/// `go_tuple_struct` builds) the way gofmt's `fieldList` would: a single field
/// stays inline as `struct{ F T }` while it fits the 30-char one-line field-list
/// budget; anything larger breaks one field per line with names column-aligned.
/// Nested anonymous structs re-flow recursively at one more tab.
fn reflow_go_type(ty: &str, indent: usize) -> String {
    let Some(start) = ty.find("struct { ") else {
        return ty.to_string();
    };
    let brace = start + "struct ".len();
    let mut depth = 0usize;
    let mut close = None;
    for (i, ch) in ty[brace..].char_indices() {
        match ch {
            '{' => depth += 1,
            '}' => {
                depth -= 1;
                if depth == 0 {
                    close = Some(brace + i);
                    break;
                }
            }
            _ => {}
        }
    }
    let Some(close) = close else {
        return ty.to_string();
    };
    let inner = &ty[brace + 2..close - 1];
    let mut fields = Vec::new();
    let mut field_depth = 0usize;
    let mut field_start = 0usize;
    let bytes = inner.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'{' | b'[' | b'(' => field_depth += 1,
            b'}' | b']' | b')' => field_depth -= 1,
            b';' if field_depth == 0 && bytes.get(i + 1) == Some(&b' ') => {
                fields.push(&inner[field_start..i]);
                field_start = i + 2;
                i += 1;
            }
            _ => {}
        }
        i += 1;
    }
    fields.push(&inner[field_start..]);

    // The suffix after this struct may hold further anonymous structs (a map
    // value, another tuple parameter); re-flow it at the same depth.
    let suffix = reflow_go_type(&ty[close + 1..], indent);

    let reflowed: Vec<(String, String)> = fields
        .iter()
        .map(|f| {
            let (name, field_ty) = f.split_once(' ').unwrap_or((f, ""));
            (name.to_string(), reflow_go_type(field_ty, indent + 1))
        })
        .collect();

    // gofmt's one-line field-list budget counts one blank plus the type size
    // against 30, and only ever inlines a single untagged field.
    if let [(name, field_ty)] = reflowed.as_slice()
        && !field_ty.contains('\n')
        && field_ty.len() < 30
    {
        return format!("{}struct{{ {name} {field_ty} }}{suffix}", &ty[..start]);
    }

    let tabs = "\t".repeat(indent);
    let name_w = reflowed.iter().map(|(n, _)| n.len()).max().unwrap_or(0) + 1;
    let mut out = format!("{}struct {{\n", &ty[..start]);
    for (name, field_ty) in &reflowed {
        out.push_str(&format!("{tabs}\t{name:<name_w$}{field_ty}\n"));
    }
    out.push_str(&format!("{tabs}}}{suffix}"));
    out
}

/// One struct field for `render_go_field_runs`: any leading comment lines (which
/// start a fresh alignment run, as gofmt aligns comment-separated runs
/// independently), the field name, its (possibly multi-line) Go type, and the
/// backtick tag if any.
struct GoFieldRow {
    comments: Vec<String>,
    name: String,
    ty: String,
    tag: Option<String>,
}

/// Emits struct fields with gofmt's tabwriter alignment: within a run, the name
/// column is padded to the widest name + 1 and the type column to the widest
/// tagged single-line type + 1 (a line's last cell is never padded). A comment
/// breaks the run before its field; a multi-line type ends the run after its own
/// name has been aligned with it — both observed gofmt behaviors.
fn render_go_field_runs(rows: &[GoFieldRow], indent: usize) -> String {
    let tabs = "\t".repeat(indent);
    let mut out = String::new();

    fn flush(run: &mut Vec<&GoFieldRow>, out: &mut String, tabs: &str) {
        if run.is_empty() {
            return;
        }
        let name_w = run.iter().map(|r| r.name.len()).max().unwrap_or(0) + 1;
        let type_w = run
            .iter()
            .filter(|r| r.tag.is_some() && !r.ty.contains('\n'))
            .map(|r| r.ty.len())
            .max()
            .map(|w| w + 1);
        for row in run.iter() {
            out.push_str(tabs);
            if row.ty.contains('\n') {
                out.push_str(&format!("{:<name_w$}{}", row.name, row.ty));
                if let Some(tag) = &row.tag {
                    out.push_str(&format!(" {tag}"));
                }
            } else if let Some(tag) = &row.tag {
                let type_w = type_w.unwrap_or(row.ty.len() + 1);
                out.push_str(&format!("{:<name_w$}{:<type_w$}{tag}", row.name, row.ty));
            } else {
                out.push_str(&format!("{:<name_w$}{}", row.name, row.ty));
            }
            out.push('\n');
        }
        run.clear();
    }

    let mut run: Vec<&GoFieldRow> = Vec::new();
    for row in rows {
        if !row.comments.is_empty() {
            flush(&mut run, &mut out, &tabs);
            for comment in &row.comments {
                out.push_str(&format!("{tabs}{comment}\n"));
            }
        }
        run.push(row);
        if row.ty.contains('\n') {
            flush(&mut run, &mut out, &tabs);
        }
    }
    flush(&mut run, &mut out, &tabs);
    out
}

/// Emits the `Key: value,` lines of a composite literal with gofmt's alignment:
/// go/printer's `exprList` aligns consecutive pairs unless a key is an outlier
/// (over 40 chars and off the running geometric mean of key sizes by a factor of
/// 2.5) or a pair spans lines — either starts a new alignment section. Within a
/// section the value column sits at the widest `Key:` + 1.
fn render_go_composite_pairs(pairs: &[(String, String)], indent: usize) -> String {
    let tabs = "\t".repeat(indent);
    let mut sections: Vec<Vec<&(String, String)>> = Vec::new();
    let mut lnsum = 0.0f64;
    let mut count = 0usize;
    let mut prev_size = 0usize;
    for (i, pair) in pairs.iter().enumerate() {
        let (key, value) = pair;
        let size = if key.contains('\n') || value.contains('\n') {
            0
        } else {
            key.len()
        };
        let mut use_ff = true;
        if prev_size > 0 && size > 0 {
            const SMALL_SIZE: usize = 40;
            if count == 0 || (prev_size <= SMALL_SIZE && size <= SMALL_SIZE) {
                use_ff = false;
            } else {
                const RATIO_LIMIT: f64 = 2.5;
                let geomean = (lnsum / count as f64).exp();
                let ratio = size as f64 / geomean;
                use_ff = RATIO_LIMIT * ratio <= 1.0 || RATIO_LIMIT <= ratio;
            }
        }
        if i == 0 || use_ff {
            sections.push(Vec::new());
        }
        sections.last_mut().expect("section exists").push(pair);
        if size > 0 {
            lnsum += (size as f64).ln();
            count += 1;
        }
        prev_size = size;
    }

    let mut out = String::new();
    for section in &sections {
        let key_w = section.iter().map(|(k, _)| k.len() + 1).max().unwrap_or(0) + 1;
        for (key, value) in section {
            let cell = format!("{key}:");
            out.push_str(&format!("{tabs}{cell:<key_w$}{value},\n"));
        }
    }
    out
}

/// Settles a finished `.go` file on gofmt's fixpoint for the file-level details
/// emission sites don't see: import paths sorted within their blank-line groups,
/// and exactly one trailing newline.
fn gofmt_finish(content: String) -> String {
    let mut content = content;
    if let Some(start) = content.find("import (\n") {
        let block_start = start + "import (\n".len();
        if let Some(end) = content[block_start..].find("\n)") {
            let block = &content[block_start..block_start + end];
            let mut groups: Vec<Vec<&str>> = vec![Vec::new()];
            for line in block.lines() {
                if line.trim().is_empty() {
                    groups.push(Vec::new());
                } else {
                    groups.last_mut().expect("group exists").push(line);
                }
            }
            for group in &mut groups {
                group.sort_unstable();
            }
            let sorted = groups
                .iter()
                .map(|g| g.join("\n"))
                .collect::<Vec<_>>()
                .join("\n\n");
            content.replace_range(block_start..block_start + end, &sorted);
        }
    }
    let trimmed = content.trim_end_matches('\n');
    format!("{trimmed}\n")
}

/// One rendered encode expression. `Value` is one `cborValue` expression; a failure
/// inside it goes to the `csilE` latch of the enclosing function. `Pair` is a call
/// that returns `(cborValue, error)`.
enum GoEnc {
    Value(String),
    Pair(String),
}

impl GoEnc {
    /// The expression as one `cborValue`. Go accepts a two-result call only as the
    /// sole argument of another call, so a pair goes through the latch. That keeps
    /// the value tree one nested expression instead of one statement per field.
    fn value(self) -> String {
        match self {
            GoEnc::Value(v) => v,
            GoEnc::Pair(p) => format!("csilE.val({p})"),
        }
    }

    /// The operands of a `return` in a function that returns `(cborValue, error)`.
    fn ret(self) -> String {
        match self {
            GoEnc::Value(v) if go_uses_enc_latch(&v) => format!("csilE.result({v})"),
            GoEnc::Value(v) => format!("{v}, nil"),
            GoEnc::Pair(p) => p,
        }
    }
}

/// Whether rendered Go reads the `csilE` latch, so its function must declare it.
fn go_uses_enc_latch(code: &str) -> bool {
    code.contains("csilE.")
}

/// The latch declaration a top-level encode function needs, or nothing: Go rejects
/// a declared local that is never used.
fn go_enc_latch_decl(body: &str, indent: &str) -> String {
    if go_uses_enc_latch(body) {
        format!("{indent}var csilE csilRtEncErr\n")
    } else {
        String::new()
    }
}

/// The locals an entry-point encoder (one with no `csilDepth` parameter) needs.
fn go_enc_entry_decls(body: &str, indent: &str) -> String {
    let mut out = go_enc_latch_decl(body, indent);
    if body.contains("csilDepth") {
        out.push_str(&format!("{indent}csilDepth := 0\n"));
    }
    out
}

/// The guard at the top of a record or union encoder. A value can refer to itself
/// through a pointer, and without the guard its encoder recurses until the stack
/// overflows, which Go cannot recover from.
fn go_enc_depth_guard(indent: &str) -> String {
    format!(
        "{indent}if csilDepth > csilRtEncDepthLimit {{\n{indent}{indent}return nil, fmt.Errorf(\"csil cbor: nesting limit exceeded\")\n{indent}}}\n"
    )
}

/// The declared members of an all-literal choice, as Go constants for `csilRtEncMember`.
fn go_enum_member_list(choices: &[CsilTypeExpression]) -> String {
    choices
        .iter()
        .filter_map(choice_arm_literal)
        .map(literal_value_to_go_string)
        .collect::<Vec<_>>()
        .join(", ")
}

/// A Go encode expression building a `cborValue` from `expr` (a typed Go value of
/// the field's mapped type). Composite types map via the generic `cborEncArray`/
/// `cborEncMap` runtime helpers so nesting composes cleanly. `indent` is the tab
/// depth of the line the expression is embedded on, so any func literal it opens
/// can land on gofmt's fixpoint.
fn go_enc_value(
    ty: &CsilTypeExpression,
    expr: &str,
    records: &std::collections::HashSet<String>,
    aliases: &std::collections::HashMap<String, CsilTypeExpression>,
    config: &GoConfig,
    indent: usize,
) -> GoEnc {
    match codec_unwrap_constrained(ty) {
        CsilTypeExpression::Builtin(name) => match name.as_str() {
            "int" | "nint" => GoEnc::Value(format!("cborInt({expr})")),
            "uint" => GoEnc::Value(format!("cborUint({expr})")),
            "float" | "float64" | "double" => GoEnc::Value(format!("cborFloat({expr})")),
            "text" | "tstr" => GoEnc::Value(format!("cborText({expr})")),
            "bytes" | "bstr" => GoEnc::Value(format!("cborBytes({expr})")),
            "bool" => GoEnc::Value(format!("cborBool({expr})")),
            "date" => GoEnc::Pair(format!("csilRtEncDate(string({expr}))")),
            "timestamp" => GoEnc::Pair(format!("csilRtEncTimestamp({expr})")),
            "cddl_time" => GoEnc::Pair(format!("csilRtEncCddlTime({expr})")),
            // Every CsilDecimal and shopspring value has a tag 4 form, so this
            // encoder has no failure to report.
            "decimal" => GoEnc::Value(format!("csilRtEncDecimal({expr})")),
            "nil" | "null" => GoEnc::Value("cborNull{}".to_string()),
            "any" => GoEnc::Pair(format!("cborEncAny({expr})")),
            _ => GoEnc::Value("cborNull{}".to_string()),
        },
        CsilTypeExpression::Reference(name) if records.contains(name) => {
            GoEnc::Pair(format!("csilEnc{name}({expr}, csilDepth+1)"))
        }
        // A reference to a transparent alias (`StringInt64Map = {* text => int}`,
        // `Tags = [* text]`, `Uuid = text`) has no codec of its own; encode it as its
        // underlying type. Most scalar encoders (`cborText`/`cborUint`/...) are
        // themselves Go type conversions, so a same-underlying-type alias flows
        // through unchanged. `decimal`/`timestamp` encode via a genuine function
        // (`csilRtEncDecimal`/`csilRtEncTimestamp`) that requires its exact declared
        // parameter type (`CsilDecimal`/`time.Time`), which a distinct named alias
        // (`type unit_price CsilDecimal`) is NOT implicitly assignable to — so the
        // conversion must be made explicit at the alias boundary before recursing.
        CsilTypeExpression::Reference(name) if matches!(aliases.get(name), Some(CsilTypeExpression::Choice(arms)) if csilgen_common::enum_numbers(arms).is_some()) =>
        {
            let numbers = match aliases.get(name) {
                Some(CsilTypeExpression::Choice(arms)) => {
                    csilgen_common::enum_numbers(arms).unwrap_or_default()
                }
                _ => Vec::new(),
            };
            let members = numbers
                .iter()
                .map(i64::to_string)
                .collect::<Vec<_>>()
                .join(", ");
            GoEnc::Pair(format!(
                "csilRtEncMember({expr}, cborInt({expr}), {members})"
            ))
        }
        CsilTypeExpression::Reference(name) if aliases.contains_key(name) => {
            let target = &aliases[name];
            let unwrapped = codec_unwrap_constrained(target);
            let owned_expr;
            let expr = if matches!(unwrapped, CsilTypeExpression::Builtin(b) if b == "decimal" || b == "timestamp" || b == "cddl_time")
            {
                let go_type = map_csil_type_to_go(unwrapped, &None, config.decimal_go_type());
                owned_expr = format!("{go_type}({expr})");
                owned_expr.as_str()
            } else {
                expr
            };
            go_enc_value(target, expr, records, aliases, config, indent)
        }
        // A union (non-literal type-choice) has its own tagged-sum codec helper.
        CsilTypeExpression::Reference(name) if config.union_names.contains(name) => {
            GoEnc::Pair(format!("csilEnc{name}({expr}, csilDepth+1)"))
        }
        CsilTypeExpression::Array { element_type, .. } => {
            let elem_ty = reflow_go_type(
                &map_csil_type_to_go(element_type, &None, config.decimal_go_type()),
                indent,
            );
            let inner = go_enc_value(
                element_type,
                "csilElem",
                records,
                aliases,
                config,
                indent + 1,
            )
            .ret();
            let f = go_closure(
                &format!("func(csilElem {elem_ty}) (cborValue, error)"),
                &[format!("return {inner}")],
                indent,
            );
            GoEnc::Pair(format!("cborEncArray({expr}, {f})"))
        }
        CsilTypeExpression::Map { key, value, .. } => {
            let key_ty = reflow_go_type(
                &map_csil_type_to_go(key, &None, config.decimal_go_type()),
                indent,
            );
            let val_ty = reflow_go_type(
                &map_csil_type_to_go(value, &None, config.decimal_go_type()),
                indent,
            );
            let kenc = go_enc_value(key, "csilK", records, aliases, config, indent + 1).ret();
            let venc = go_enc_value(value, "csilV", records, aliases, config, indent + 1).ret();
            let kf = go_closure(
                &format!("func(csilK {key_ty}) (cborValue, error)"),
                &[format!("return {kenc}")],
                indent,
            );
            let vf = go_closure(
                &format!("func(csilV {val_ty}) (cborValue, error)"),
                &[format!("return {venc}")],
                indent,
            );
            GoEnc::Pair(format!("cborEncMap({expr}, {kf}, {vf})"))
        }
        CsilTypeExpression::Tuple(group) => {
            GoEnc::Value(go_tuple_enc(group, expr, records, aliases, config, indent))
        }
        CsilTypeExpression::Literal(lit) => GoEnc::Value(go_literal_cbor_expr(lit)),
        // An inline (anonymous) choice — a record field, array element, map value,
        // or tuple element typed directly as `a / b / c` rather than through a
        // named rule — gets exactly the wire shape a reference to an equivalent
        // named choice would: a UNIFORM-kind all-literal choice is a scalar-backed
        // enum (bare scalar wire via `enum_scalar_builtin`, matching
        // `codec_aliases`' treatment of a named enum); a MIXED-kind all-literal
        // choice (`"a" / 1`, `choice_all_literal`) rides bare too — same CSIL wire
        // contract, just boxed in `interface{}` since Go has no single scalar type
        // spanning the mix (`go_mixed_enum_enc_expr`); a choice with at least one
        // non-literal arm is a union (tagged sum, matching `emit_union_codec`).
        // Named and inline choices share this classification so the two stay
        // identical for the same arms. An enum value outside the declared set is an
        // encode error, because every decoder refuses it.
        CsilTypeExpression::Choice(choices) => match enum_scalar_builtin(choices) {
            Some(builtin) => {
                let scalar = go_enc_value(
                    &CsilTypeExpression::Builtin(builtin),
                    expr,
                    records,
                    aliases,
                    config,
                    indent,
                )
                .value();
                let members = go_enum_member_list(choices);
                GoEnc::Pair(format!("csilRtEncMember({expr}, {scalar}, {members})"))
            }
            None if choice_all_literal(choices) => {
                GoEnc::Pair(go_mixed_enum_enc_expr(choices, expr, indent))
            }
            None => GoEnc::Pair(go_choice_enc_iife(
                choices, expr, records, aliases, config, indent,
            )),
        },
        // A type the codec cannot model precisely (`any`, an unmodeled reference) is
        // carried as null rather than emitting uncompilable code.
        _ => GoEnc::Value("cborNull{}".to_string()),
    }
}

/// A Go expression of function type `func(cborValue) (<GoType>, error)` decoding a
/// typed value from a `cborValue`. Builtins resolve to a bare runtime accessor
/// name; composites wrap the generic `cborDecArray`/`cborDecMap` helpers. `indent`
/// is the tab depth of the line the expression is embedded on.
fn go_dec_func(
    ty: &CsilTypeExpression,
    records: &std::collections::HashSet<String>,
    aliases: &std::collections::HashMap<String, CsilTypeExpression>,
    config: &GoConfig,
    indent: usize,
) -> String {
    match codec_unwrap_constrained(ty) {
        CsilTypeExpression::Builtin(name) => match name.as_str() {
            "int" | "nint" => "cborAsI64".to_string(),
            "uint" => "cborAsU64".to_string(),
            "float" | "float64" | "double" => "cborAsF64".to_string(),
            "text" | "tstr" => "cborAsText".to_string(),
            "bytes" | "bstr" => "cborAsBytes".to_string(),
            "bool" => "cborAsBool".to_string(),
            "date" => "csilAsDate".to_string(),
            "timestamp" => "csilAsTimestamp".to_string(),
            "cddl_time" => "csilAsCddlTime".to_string(),
            "decimal" => "csilAsDecimal".to_string(),
            "any" => "cborDecAny".to_string(),
            other => codec_zero_decoder(&map_csil_type_to_go(
                &CsilTypeExpression::Builtin(other.to_string()),
                &None,
                config.decimal_go_type(),
            )),
        },
        CsilTypeExpression::Reference(name) if records.contains(name) => format!("csilDec{name}"),
        // A union (non-literal type-choice) decodes via its tagged-sum codec helper.
        CsilTypeExpression::Reference(name) if config.union_names.contains(name) => {
            format!("csilDec{name}")
        }
        // A reference to a transparent alias (or enum) decodes via its underlying type,
        // then converts the bare underlying the runtime returns to the named field type.
        // Go does NOT implicitly assign a `string` to a named `HouseID`, nor a `[]string`
        // to a named `Tags`, so the wrapper makes the decoder yield the field's exact
        // type — which also lets `cborDecArray`/`cborDecMap` infer the right element type
        // (`[]MemberID`, not `[]string`).
        CsilTypeExpression::Reference(name) if matches!(aliases.get(name), Some(CsilTypeExpression::Choice(arms)) if csilgen_common::enum_numbers(arms).is_some()) => {
            go_closure(
                &format!("func(csilV cborValue) ({name}, error)"),
                &[
                    "n, err := cborAsI64(csilV)".into(),
                    go_if("err != nil", &["return 0, err".into()], indent + 1),
                    format!("return {}FromNumber(n)", pascal_case(name)),
                ],
                indent,
            )
        }
        CsilTypeExpression::Reference(name) if aliases.contains_key(name) => {
            let inner = go_dec_func(&aliases[name], records, aliases, config, indent + 1);
            let go_type = map_csil_type_to_go(ty, &None, config.decimal_go_type());
            go_closure(
                &format!("func(csilV cborValue) ({go_type}, error)"),
                &[
                    format!("csilInner, csilErr := ({inner})(csilV)"),
                    format!("return {go_type}(csilInner), csilErr"),
                ],
                indent,
            )
        }
        CsilTypeExpression::Array { element_type, .. } => {
            let elem_ty = reflow_go_type(
                &map_csil_type_to_go(element_type, &None, config.decimal_go_type()),
                indent,
            );
            let inner = go_dec_func(element_type, records, aliases, config, indent + 1);
            go_closure(
                &format!("func(csilV cborValue) ([]{elem_ty}, error)"),
                &[format!("return cborDecArray(csilV, {inner})")],
                indent,
            )
        }
        CsilTypeExpression::Map { key, value, .. } => {
            let key_ty = reflow_go_type(
                &map_csil_type_to_go(key, &None, config.decimal_go_type()),
                indent,
            );
            let val_ty = reflow_go_type(
                &map_csil_type_to_go(value, &None, config.decimal_go_type()),
                indent,
            );
            let mut kf = go_dec_func(key, records, aliases, config, indent + 1);
            // A key held in an interface can carry a slice or a map at run time, and
            // Go panics when it inserts an unhashable key, so such a key is checked.
            if go_key_is_interface(key, aliases, config) {
                kf = format!("cborHashableKey({kf})");
            }
            let vf = go_dec_func(value, records, aliases, config, indent + 1);
            go_closure(
                &format!("func(csilV cborValue) (map[{key_ty}]{val_ty}, error)"),
                &[format!("return cborDecMap(csilV, {kf}, {vf})")],
                indent,
            )
        }
        CsilTypeExpression::Tuple(group) => go_tuple_dec(group, records, aliases, config, indent),
        CsilTypeExpression::Literal(lit) => {
            let go_type = map_csil_type_to_go(ty, &None, config.decimal_go_type());
            let expected = go_literal_cbor_expr(lit);
            let value = literal_value_to_go_string(lit);
            go_closure(
                &format!("func(csilV cborValue) ({go_type}, error)"),
                &[
                    go_if(
                        &format!("!cborEqual(csilV, {expected})"),
                        &[
                            format!("var csilZero {go_type}"),
                            "return csilZero, fmt.Errorf(\"csil cbor: literal mismatch\")"
                                .to_string(),
                        ],
                        indent + 1,
                    ),
                    format!("return {value}, nil"),
                ],
                indent,
            )
        }
        // An inline choice decodes exactly like a reference to an equivalent named
        // choice would (see the matching arm in `go_enc_value`): a UNIFORM-kind
        // all-literal choice (an enum) reads as its bare backing scalar but MUST
        // also reject a well-typed wire value outside the declared literal set
        // (parity with the python/ocaml/php/ruby/elixir codecs' membership check on
        // enum decode) — otherwise any string/int/float/bool decodes successfully
        // regardless of which enum members were actually declared. A MIXED-kind
        // all-literal choice gets the same bare-plus-membership-check treatment,
        // just probing each present literal kind's CBOR accessor in turn since no
        // single one covers every arm (`go_mixed_enum_dec_func`). A choice with at
        // least one non-literal arm reads the tagged-sum `[variant_index, value]`
        // and dispatches on the index.
        CsilTypeExpression::Choice(choices) => match enum_scalar_builtin(choices) {
            Some(builtin) => go_enum_dec_func(choices, &builtin, records, aliases, config, indent),
            None if choice_all_literal(choices) => go_mixed_enum_dec_func(choices, indent),
            None => go_choice_dec_closure(choices, records, aliases, config, indent),
        },
        // The codec cannot reconstruct this shape; yield its zero value so the
        // generated decoder still compiles against the field's Go type.
        other => codec_zero_decoder(&map_csil_type_to_go(other, &None, config.decimal_go_type())),
    }
}

/// Whether a map key decodes into a Go interface (`any`, a union, or a mixed
/// choice), whose dynamic value a payload chooses.
fn go_key_is_interface(
    key: &CsilTypeExpression,
    aliases: &std::collections::HashMap<String, CsilTypeExpression>,
    config: &GoConfig,
) -> bool {
    match codec_unwrap_constrained(key) {
        CsilTypeExpression::Builtin(name) => name == "any",
        CsilTypeExpression::Reference(name) if config.union_names.contains(name) => true,
        CsilTypeExpression::Reference(name) => aliases
            .get(name)
            .is_some_and(|target| go_key_is_interface(target, aliases, config)),
        CsilTypeExpression::Choice(choices) => enum_scalar_builtin(choices).is_none(),
        _ => false,
    }
}

/// A `func(cborValue) (<scalar>, error)` decoding a literal-only choice (an enum):
/// reads the bare backing scalar, then rejects any well-typed value that isn't one
/// of the declared literal members. Without this check a field typed `"red" /
/// "green" / "blue"` would accept ANY string on the wire (`"purple"` decodes
/// silently) because the enum has no codec of its own and otherwise decodes
/// exactly like an untyped scalar alias — this is the parity gap with the python/
/// ocaml/php/ruby/elixir codecs, which all raise their standard decode error on an
/// out-of-set value. Shared by both a named enum (via `codec_aliases` routing a
/// `Reference` here) and an inline enum (a field/element typed as the choice
/// directly), so the fix applies uniformly to both spellings.
fn go_enum_dec_func(
    choices: &[CsilTypeExpression],
    builtin: &str,
    records: &std::collections::HashSet<String>,
    aliases: &std::collections::HashMap<String, CsilTypeExpression>,
    config: &GoConfig,
    indent: usize,
) -> String {
    let go_type = literal_choice_scalar_go(choices).unwrap_or("interface{}");
    let inner = go_dec_func(
        &CsilTypeExpression::Builtin(builtin.to_string()),
        records,
        aliases,
        config,
        indent + 1,
    );
    let members: Vec<String> = choices
        .iter()
        .filter_map(choice_arm_literal)
        .map(literal_value_to_go_string)
        .collect();
    let membership_cond = members
        .iter()
        .map(|m| format!("csilInner == {m}"))
        .collect::<Vec<_>>()
        .join(" || ");
    go_closure(
        &format!("func(csilV cborValue) ({go_type}, error)"),
        &[
            format!("csilInner, csilErr := ({inner})(csilV)"),
            go_if(
                "csilErr != nil",
                &[
                    format!("var csilZero {go_type}"),
                    "return csilZero, csilErr".to_string(),
                ],
                indent + 1,
            ),
            go_if(
                &format!("!({membership_cond})"),
                &[
                    format!("var csilZero {go_type}"),
                    "return csilZero, fmt.Errorf(\"csil cbor: value %v is not a member of the declared enum\", csilInner)".to_string(),
                ],
                indent + 1,
            ),
            "return csilInner, nil".to_string(),
        ],
        indent,
    )
}

/// The `return` operands of one tagged-sum arm `[index, value]`.
fn go_tagged_arm(index: usize, enc: GoEnc) -> String {
    GoEnc::Value(format!("cborArray{{cborUint({index}), {}}}", enc.value())).ret()
}

/// The `return` operands for a Go value that matches no arm of a choice. A value
/// of the wrong Go type is an encode error: null would be bytes every peer refuses.
fn go_not_a_member(expr: &str) -> String {
    format!("nil, fmt.Errorf(\"csil cbor: %T matches no arm of the declared choice\", {expr})")
}

/// The encoded value of an inline (mixed, non-enum) choice, as an immediately-
/// invoked function literal (`func() (cborValue, error) { ... }()`). An inline choice has
/// no declared name to hang a package-level `csilEnc<Name>` helper off of the way
/// a named union does (`emit_union_codec`), so the same type-switch/literal-first
/// shape is built as a closure over `expr` at the call site instead. `indent` is
/// the tab depth of the line the call (`...()`) is embedded on.
fn go_choice_enc_iife(
    choices: &[CsilTypeExpression],
    expr: &str,
    records: &std::collections::HashSet<String>,
    aliases: &std::collections::HashMap<String, CsilTypeExpression>,
    config: &GoConfig,
    indent: usize,
) -> String {
    let dec = config.decimal_go_type();
    // Arms sharing a Go type (several literals plus a general arm, e.g. `text /
    // "pending" / "confirmed"`) can't each get their own `case` in one type
    // switch — Go forbids duplicate case types — so they are grouped and
    // disambiguated by value within one shared `case`, mirroring
    // `emit_union_codec`.
    let mut type_order: Vec<String> = Vec::new();
    let mut groups: std::collections::HashMap<String, Vec<usize>> =
        std::collections::HashMap::new();
    for (i, variant) in choices.iter().enumerate() {
        let go_type = reflow_go_type(&map_csil_type_to_go(variant, &None, dec), indent + 1);
        let entry = groups.entry(go_type.clone()).or_default();
        if entry.is_empty() {
            type_order.push(go_type.clone());
        }
        entry.push(i);
    }

    // `base` is the tab depth the `switch` keyword itself lands at once
    // `go_closure` wraps this body in a func literal one level deeper than
    // `indent` — matching `go_closure`'s "first line bare, continuation lines
    // fully indented" convention for a multi-line statement.
    let base = indent + 1;
    let tb = "\t".repeat(base);
    let tb1 = "\t".repeat(base + 1);
    let tb2 = "\t".repeat(base + 2);
    // Whether any case body actually references the type switch's bound variable —
    // see the matching comment in `emit_union_codec`, which this mirrors exactly:
    // an all-single-arm choice where every arm's own encode ignores its value (a
    // bare `Literal`, or a `null`/`nil` builtin) never touches `csilX`, and Go
    // rejects the type switch as "declared and not used" if so.
    let mut uses_csil_x = false;
    let mut body = String::new();
    for go_type in &type_order {
        let idxs = &groups[go_type];
        if idxs.len() == 1 {
            let i = idxs[0];
            let enc = go_enc_value(&choices[i], "csilX", records, aliases, config, base + 1);
            let ret = go_tagged_arm(i, enc);
            uses_csil_x = uses_csil_x || ret.contains("csilX");
            body.push_str(&format!("{tb}case {go_type}:\n{tb1}return {ret}\n"));
            continue;
        }
        uses_csil_x = true; // the grouped case's own `switch csilX { ... }` uses it.
        let mut literal_idxs = Vec::new();
        let mut general_idx = None;
        for &i in idxs {
            if choice_arm_literal(&choices[i]).is_some() {
                literal_idxs.push(i);
            } else if general_idx.is_none() {
                // Reaching this `case` clause at all means every arm in `idxs`
                // rendered to the SAME Go type (that's what put them in one group
                // — Go's type switch forbids two `case SameType:` clauses), so two
                // non-literal arms here are genuinely indistinguishable at runtime.
                // The FIRST declared arm wins (lowest index) rather than the last:
                // previously this unconditionally overwrote `general_idx` on every
                // non-literal arm, so the LAST arm silently won instead, matching
                // the analogous bug in `emit_union_codec` below.
                general_idx = Some(i);
            }
        }
        body.push_str(&format!("{tb}case {go_type}:\n{tb1}switch csilX {{\n"));
        for i in literal_idxs {
            let lit = choice_arm_literal(&choices[i])
                .expect("filtered to literal-carrying variants above");
            let lit_value = literal_value_to_go_string(lit);
            let enc = go_enc_value(&choices[i], "csilX", records, aliases, config, base + 2);
            let ret = go_tagged_arm(i, enc);
            body.push_str(&format!("{tb1}case {lit_value}:\n{tb2}return {ret}\n"));
        }
        body.push_str(&format!("{tb1}default:\n"));
        match general_idx {
            Some(gi) => {
                let enc = go_enc_value(&choices[gi], "csilX", records, aliases, config, base + 2);
                let ret = go_tagged_arm(gi, enc);
                body.push_str(&format!("{tb2}return {ret}\n"));
            }
            None => body.push_str(&format!("{tb2}return {}\n", go_not_a_member(expr))),
        }
        body.push_str(&format!("{tb1}}}\n"));
    }
    body.push_str(&format!(
        "{tb}default:\n{tb1}return {}\n{tb}}}",
        go_not_a_member(expr)
    ));
    let header = if uses_csil_x {
        format!("switch csilX := {expr}.(type) {{\n")
    } else {
        format!("switch {expr}.(type) {{\n")
    };
    format!(
        "{}()",
        go_closure("func() (cborValue, error)", &[header + &body], indent)
    )
}

/// A Go expression of function type `func(cborValue) (interface{}, error)`
/// decoding an inline (mixed, non-enum) choice from a tagged-sum
/// `[variant_index, value]`, the decode inverse of `go_choice_enc_iife`. A mixed
/// choice's Go type is always `interface{}` (`map_csil_type_to_go`'s `Choice`
/// case), matching a named union's own `interface{}` marker type.
fn go_choice_dec_closure(
    choices: &[CsilTypeExpression],
    records: &std::collections::HashSet<String>,
    aliases: &std::collections::HashMap<String, CsilTypeExpression>,
    config: &GoConfig,
    indent: usize,
) -> String {
    let base = indent + 1;
    let tb = "\t".repeat(base);
    let tb1 = "\t".repeat(base + 1);
    let mut switch_stmt = "switch csilIdx {\n".to_string();
    for (i, variant) in choices.iter().enumerate() {
        let decf = go_dec_func(variant, records, aliases, config, base + 1);
        switch_stmt.push_str(&format!(
            "{tb}case {i}:\n{tb1}csilVal, csilErr := ({decf})(csilArr[1])\n{tb1}return csilVal, csilErr\n"
        ));
    }
    switch_stmt.push_str(&format!(
        "{tb}default:\n{tb1}return nil, fmt.Errorf(\"csil cbor: unknown choice variant %d\", csilIdx)\n{tb}}}"
    ));
    go_closure(
        "func(csilV cborValue) (interface{}, error)",
        &[
            "csilArr, csilOk := csilV.(cborArray)".to_string(),
            go_if(
                "!csilOk || len(csilArr) != 2",
                &[
                    "return nil, fmt.Errorf(\"csil cbor: choice expects a 2-element array\")"
                        .to_string(),
                ],
                indent + 1,
            ),
            "csilIdx, csilIdxErr := cborAsU64(csilArr[0])".to_string(),
            go_if(
                "csilIdxErr != nil",
                &["return nil, csilIdxErr".to_string()],
                indent + 1,
            ),
            switch_stmt,
        ],
        indent,
    )
}

/// The transparent type aliases the codec resolves through: a `TypeDef` whose target
/// is a map / array / scalar / reference (NOT a record group or a choice, which have
/// their own handling). A field referencing one must encode as the underlying type
/// rather than the `null` stub a bare non-record reference would yield.
fn codec_aliases(
    input: &WasmGeneratorInput,
) -> std::collections::HashMap<String, CsilTypeExpression> {
    input
        .csil_spec
        .rules
        .iter()
        .filter_map(|rule| match &rule.rule_type {
            CsilRuleType::TypeDef(t) => match t {
                CsilTypeExpression::Group(_) => None,
                // An enum (an ALL-literal choice — `choice_all_literal`, uniform OR
                // mixed kind) has no codec of its own, but it round-trips as its
                // bare wire value: alias it to the *choice itself* (not just a bare
                // builtin, since a mixed-kind enum has no single builtin to alias
                // to) so `go_dec_func`'s `Choice` arm — which decodes the backing
                // scalar/`interface{}` AND validates wire-value membership in the
                // declared literal set — runs for a named enum exactly as it does
                // for an inline one. A true (non-literal) union, or a choice with a
                // literal `null` arm (`choice_all_literal` excludes both — see its
                // doc), stays unaliased and falls back to the null stub.
                CsilTypeExpression::Choice(choices) => choice_all_literal(choices).then(|| {
                    (
                        rule.name.clone(),
                        CsilTypeExpression::Choice(choices.clone()),
                    )
                }),
                other => Some((rule.name.clone(), other.clone())),
            },
            _ => None,
        })
        .collect()
}

/// Whether an optional field maps to a Go pointer. `map_csil_type_to_go` wraps a
/// scalar/record in `*T` for an optional, but a slice (`array`), map, or tuple is
/// already nil-able in place and is returned unwrapped — so those are not pointers.
fn optional_field_is_pointer(ty: &CsilTypeExpression) -> bool {
    match ty {
        CsilTypeExpression::Constrained { base_type, .. } => optional_field_is_pointer(base_type),
        CsilTypeExpression::Array { .. }
        | CsilTypeExpression::Map { .. }
        | CsilTypeExpression::Tuple(_) => false,
        _ => true,
    }
}

/// A `func(cborValue) (<go_type>, error)` that ignores the value and returns the
/// zero value — the decode fallback for a payload shape the codec cannot model.
fn codec_zero_decoder(go_type: &str) -> String {
    format!("func(cborValue) ({go_type}, error) {{ var csilZero {go_type}; return csilZero, nil }}")
}

/// Emit the `csilEnc<T>`/`csilDec<T>` pair plus the public `Encode<T>`/`Decode<T>`
/// byte wrappers for one record. The encoder lays keys in canonical order; the
/// decoder reads by key in declaration order (order is irrelevant on decode).
fn emit_record_codec(
    name: &str,
    group: &CsilGroupExpression,
    records: &std::collections::HashSet<String>,
    aliases: &std::collections::HashMap<String, CsilTypeExpression>,
    config: &GoConfig,
) -> String {
    // (member, wire, entry) in declaration order, plus a canonical-key-order copy
    // for the encoder so the emitted map is deterministic across languages.
    let named: Vec<(String, String, &CsilGroupEntry)> = group
        .entries
        .iter()
        .filter_map(|e| {
            let key = e.key.as_ref()?;
            let member = go_field_name_from_key_with_metadata(key, &e.metadata);
            let wire = go_json_name_from_key(key);
            Some((member, wire, e))
        })
        .collect();
    let mut canonical: Vec<&(String, String, &CsilGroupEntry)> = named.iter().collect();
    if !group.compact {
        canonical.sort_by_key(|f| cbor_text_key_bytes(&f.1));
    }

    let i = &config.indent_style;
    let mut out = String::new();

    out.push_str(&format!(
        "// csilEnc{name} builds the canonical CBOR value tree for a {name}.\n"
    ));
    out.push_str(&format!(
        "func csilEnc{name}(csilV {name}, csilDepth int) (cborValue, error) {{\n"
    ));
    out.push_str(&go_enc_depth_guard(i));
    let mut body = format!("{i}csilEntries := make(cborMap, 0, {})\n", named.len());
    for (member, wire, entry) in &canonical {
        let wire_lit = go_string_lit(wire);
        if matches!(entry.occurrence, Some(CsilOccurrence::Optional)) {
            // An absent optional is omitted from the map entirely (wire contract). A
            // scalar/record optional is a Go pointer (deref to read); an optional
            // slice/map is nil-able in place, so it is read without a deref.
            let read = if optional_field_is_pointer(&entry.value_type) {
                format!("(*csilV.{member})")
            } else {
                format!("csilV.{member}")
            };
            let enc = go_enc_value(&entry.value_type, &read, records, aliases, config, 2).value();
            body.push_str(&format!(
                "{i}if csilV.{member} != nil {{\n{i}{i}csilEntries = append(csilEntries, cborEntry{{cborText({wire_lit}), {enc}}})\n{i}}}\n"
            ));
        } else {
            let enc = go_enc_value(
                &entry.value_type,
                &format!("csilV.{member}"),
                records,
                aliases,
                config,
                1,
            )
            .value();
            body.push_str(&format!(
                "{i}csilEntries = append(csilEntries, cborEntry{{cborText({wire_lit}), {enc}}})\n"
            ));
        }
    }
    out.push_str(&go_enc_latch_decl(&body, i));
    out.push_str(&body);
    if group.compact {
        out.push_str(&format!(
            "{i}csilSlots := make(cborArray, {})\n",
            named.len()
        ));
        for (index, (_, wire, _)) in named.iter().enumerate() {
            let key = go_string_lit(wire);
            out.push_str(&format!("{i}if v, ok := cborMapGet(csilEntries, {key}); ok {{\n{i}{i}csilSlots[{index}] = v\n{i}}} else {{\n{i}{i}csilSlots[{index}] = cborNull{{}}\n{i}}}\n"));
        }
    }
    let result = if group.compact {
        if go_uses_enc_latch(&body) {
            "csilE.result(csilSlots)"
        } else {
            "csilSlots, nil"
        }
    } else if go_uses_enc_latch(&body) {
        "csilE.result(csilEntries)"
    } else {
        "csilEntries, nil"
    };
    out.push_str(&format!("{i}return {result}\n}}\n\n"));

    out.push_str(&format!(
        "// csilDec{name} reconstructs a {name} from a decoded CBOR value tree.\n"
    ));
    out.push_str(&format!(
        "func csilDec{name}(csilRoot cborValue) ({name}, error) {{\n"
    ));
    out.push_str(&format!("{i}var csilOut {name}\n"));
    if group.compact {
        out.push_str(&format!("{i}slots, ok := csilRoot.(cborArray)\n{i}if !ok || len(slots) != {} {{\n{i}{i}return csilOut, fmt.Errorf(\"invalid compact record\")\n{i}}}\n{i}fields := cborMap{{}}\n",named.len()));
        for (index, (_, wire, entry)) in named.iter().enumerate() {
            let key = go_string_lit(wire);
            let add =
                format!("fields = append(fields, cborEntry{{cborText({key}), slots[{index}]}})");
            if matches!(entry.occurrence, Some(CsilOccurrence::Optional)) {
                out.push_str(&format!(
                    "{i}if _, absent := slots[{index}].(cborNull); !absent {{\n{i}{i}{add}\n{i}}}\n"
                ));
            } else {
                out.push_str(&format!("{i}{add}\n"));
            }
        }
        out.push_str(&format!("{i}csilRoot = fields\n"));
    }
    for (member, wire, entry) in &named {
        let wire_lit = go_string_lit(wire);
        // `go_dec_func` returns a decoder whose result is the field's exact Go type
        // (it converts a named scalar alias / enum to its named type), so the assignment
        // is a plain copy — no conversion needed here.
        let dec = go_dec_func(&entry.value_type, records, aliases, config, 2);
        if matches!(entry.occurrence, Some(CsilOccurrence::Optional)) {
            // A missing optional key leaves the field at its zero value (nil); a
            // present one decodes into a fresh local. A pointer field stores its
            // address; a nil-able slice/map field stores the value directly.
            let assign = if optional_field_is_pointer(&entry.value_type) {
                format!("csilOut.{member} = &csilVal")
            } else {
                format!("csilOut.{member} = csilVal")
            };
            out.push_str(&format!(
                "{i}if csilField, csilOk := cborMapGet(csilRoot, {wire_lit}); csilOk {{\n\
                 {i}{i}csilVal, csilErr := ({dec})(csilField)\n\
                 {i}{i}if csilErr != nil {{\n{i}{i}{i}return csilOut, csilErr\n{i}{i}}}\n\
                 {i}{i}{assign}\n{i}}}\n"
            ));
        } else {
            out.push_str(&format!(
                "{i}{{\n\
                 {i}{i}csilField, csilErr := cborRequire(csilRoot, {wire_lit})\n\
                 {i}{i}if csilErr != nil {{\n{i}{i}{i}return csilOut, csilErr\n{i}{i}}}\n\
                 {i}{i}csilVal, csilErr := ({dec})(csilField)\n\
                 {i}{i}if csilErr != nil {{\n{i}{i}{i}return csilOut, csilErr\n{i}{i}}}\n\
                 {i}{i}csilOut.{member} = csilVal\n{i}}}\n"
            ));
        }
    }
    if config.generate_validation && group.entries.iter().any(entry_has_check) {
        out.push_str(&format!(
            "{i}if err := csilOut.Validate(); err != nil {{\n{i}{i}return csilOut, fmt.Errorf(\"csil validation: %w\", err)\n{i}}}\n"
        ));
    }
    out.push_str(&format!("{i}return csilOut, nil\n}}\n\n"));

    out.push_str(&format!(
        "// Encode{name} encodes a {name} to canonical CSIL CBOR bytes.\n"
    ));
    out.push_str(&format!(
        "func Encode{name}(csilV {name}) ([]byte, error) {{\n{i}return cborEncodeE(csilEnc{name}(csilV, 0))\n}}\n\n"
    ));
    out.push_str(&format!(
        "// Decode{name} decodes canonical CSIL CBOR bytes into a {name}.\n"
    ));
    out.push_str(&format!(
        "func Decode{name}(csilData []byte) ({name}, error) {{\n\
         {i}csilRoot, csilErr := cborDecode(csilData)\n\
         {i}if csilErr != nil {{\n{i}{i}var csilZero {name}\n{i}{i}return csilZero, csilErr\n{i}}}\n\
         {i}return csilDec{name}(csilRoot)\n}}\n\n"
    ));
    out
}

/// Build `codec.gen.go`: the self-contained canonical-CBOR runtime plus an
/// `Encode`/`Decode` pair per record. `None` when the spec declares no records.
/// Named non-literal type-choices (unions) and their variant types, in declaration
/// order. An ALL-literal choice is an enum — `enum_scalar_builtin`'s UNIFORM-kind
/// case is aliased to a single Go scalar elsewhere, and `choice_all_literal`'s
/// broader MIXED-kind case (`"a" / 1`) is excluded here too since it rides bare in
/// `interface{}` (`go_mixed_enum_enc_expr`/`go_mixed_enum_dec_func`), same CSIL wire
/// contract either way — a choice carrying a literal `null` variant is excluded as
/// well (see `has_null` below). Both are excluded from union classification.
fn union_defs(input: &WasmGeneratorInput) -> Vec<(String, Vec<CsilTypeExpression>)> {
    input
        .csil_spec
        .rules
        .iter()
        .filter_map(|rule| {
            let choices = match &rule.rule_type {
                CsilRuleType::TypeChoice(c) => c,
                CsilRuleType::TypeDef(CsilTypeExpression::Choice(c)) => c,
                _ => return None,
            };
            if choice_all_literal(choices) {
                return None;
            }
            // A bare `null` choice arm written in real CSIL source parses as
            // `TypeExpression::Builtin("null")`, never `Literal(LiteralValue::Null)`
            // (see `choice_all_literal`'s doc), so this guard is unreachable from
            // any choice arm the parser itself produces — a choice like
            // `"a" / 1 / null` from real source has a genuine non-literal `null`
            // general arm and correctly becomes a 3-variant union below, matching
            // the Python/TypeScript generators' empirically-observed behavior for
            // the same source. `CsilLiteralValue::Null` remains constructible
            // directly against this generator's `WasmGeneratorInput` API though
            // (bypassing the parser), so this stays as a defensive guard — mirrors
            // the Python generator's own `python_union_defs`, which excludes a
            // literal `null` arm from union classification the same way.
            let has_null = choices
                .iter()
                .any(|c| matches!(choice_arm_literal(c), Some(CsilLiteralValue::Null)));
            if has_null {
                return None;
            }
            Some((rule.name.clone(), choices.clone()))
        })
        .collect()
}

/// Emit the `csilEnc<T>`/`csilDec<T>` pair for a union: a tagged sum
/// `[variant_index, value]`. Encode type-switches on the Go variant type to find the
/// index; decode reads the index and dispatches to that variant's decoder.
fn emit_union_codec(
    name: &str,
    variants: &[CsilTypeExpression],
    records: &std::collections::HashSet<String>,
    aliases: &std::collections::HashMap<String, CsilTypeExpression>,
    config: &GoConfig,
) -> String {
    let dec = config.decimal_go_type();
    let mut out = String::new();

    out.push_str(&format!(
        "// csilEnc{name} encodes a {name} union as a tagged sum [variant_index, value].\n"
    ));
    out.push_str(&format!(
        "func csilEnc{name}(csilV {name}, csilDepth int) (cborValue, error) {{\n"
    ));
    out.push_str(&go_enc_depth_guard("\t"));
    // A mixed union (`text / "pending" / "confirmed" / ...`) has a general arm and
    // several literal arms that all share one Go type (`string`); Go's type switch
    // forbids two `case string:` clauses, so arms are grouped by Go type first and
    // a shared clause is emitted once per type, in first-occurrence order.
    let mut type_order: Vec<String> = Vec::new();
    let mut groups: std::collections::HashMap<String, Vec<usize>> =
        std::collections::HashMap::new();
    for (i, variant) in variants.iter().enumerate() {
        // A nil interface has its own case in a Go type switch. Do not dispatch a
        // null arm through `interface{}`: that case also matches every non-nil
        // concrete value and makes all later union arms unreachable.
        let go_type = if matches!(
            codec_unwrap_constrained(variant),
            CsilTypeExpression::Builtin(name) if name == "null" || name == "nil"
        ) {
            "nil".to_string()
        } else {
            reflow_go_type(&map_csil_type_to_go(variant, &None, dec), 1)
        };
        let entry = groups.entry(go_type.clone()).or_default();
        if entry.is_empty() {
            type_order.push(go_type.clone());
        }
        entry.push(i);
    }
    // Whether any case body actually references the type switch's bound variable —
    // a union whose every arm is either a bare `Literal` (`go_enc_value` re-emits
    // the literal's own hardcoded CBOR expression, ignoring the passed-in value
    // entirely) or a `null`/`nil` builtin (same — always `cborNull{}`, unconditionally)
    // never touches it, and Go's compiler rejects `switch csilX := csilV.(type)` as
    // "declared and not used" if `csilX` is dead in EVERY case (a multi-arm group's
    // own `switch csilX { ... }` value-switch always counts as a use, since it
    // switches ON `csilX` directly — this only trips for an all-single-arm union
    // where every arm's own encode ignores its value, e.g. `"a" / 1 / null`).
    let mut uses_csil_x = false;
    let mut switch_body = String::new();
    for go_type in &type_order {
        let idxs = &groups[go_type];
        if idxs.len() == 1 {
            let i = idxs[0];
            let enc = go_enc_value(&variants[i], "csilX", records, aliases, config, 2);
            let ret = go_tagged_arm(i, enc);
            uses_csil_x = uses_csil_x || ret.contains("csilX");
            switch_body.push_str(&format!("\tcase {go_type}:\n\t\treturn {ret}\n"));
            continue;
        }
        uses_csil_x = true; // the grouped case's own `switch csilX { ... }` uses it.
        // Within one shared Go-type clause, a literal arm (e.g. `"pending"`) is more
        // specific than the general arm (e.g. `text`) and wins on value collision:
        // the literal is checked first and returns its own variant index, and the
        // general arm — if present — becomes the fallback for every other value.
        let mut literal_idxs = Vec::new();
        let mut general_idx = None;
        for &i in idxs {
            if choice_arm_literal(&variants[i]).is_some() {
                literal_idxs.push(i);
            } else if general_idx.is_none() {
                // Reaching this `case` clause at all means every arm in `idxs`
                // rendered to the SAME Go type (Go's type switch forbids two
                // `case SameType:` clauses), so two non-literal arms here are
                // genuinely indistinguishable at runtime. The FIRST declared arm
                // wins (lowest index) rather than the last: previously this
                // unconditionally overwrote `general_idx` on every non-literal arm,
                // so the LAST arm silently won instead — matching the analogous bug
                // in `go_choice_enc_iife` above, which used the same pattern for
                // inline choices.
                general_idx = Some(i);
            }
        }
        switch_body.push_str(&format!("\tcase {go_type}:\n\t\tswitch csilX {{\n"));
        for i in literal_idxs {
            let lit = choice_arm_literal(&variants[i])
                .expect("filtered to literal-carrying variants above");
            let lit_value = literal_value_to_go_string(lit);
            let enc = go_enc_value(&variants[i], "csilX", records, aliases, config, 3);
            let ret = go_tagged_arm(i, enc);
            switch_body.push_str(&format!("\t\tcase {lit_value}:\n\t\t\treturn {ret}\n"));
        }
        switch_body.push_str("\t\tdefault:\n");
        match general_idx {
            Some(gi) => {
                let enc = go_enc_value(&variants[gi], "csilX", records, aliases, config, 3);
                let ret = go_tagged_arm(gi, enc);
                switch_body.push_str(&format!("\t\t\treturn {ret}\n"));
            }
            None => switch_body.push_str(&format!("\t\t\treturn {}\n", go_not_a_member("csilV"))),
        }
        switch_body.push_str("\t\t}\n");
    }
    out.push_str(&go_enc_latch_decl(&switch_body, "\t"));
    out.push_str(if uses_csil_x {
        "\tswitch csilX := csilV.(type) {\n"
    } else {
        "\tswitch csilV.(type) {\n"
    });
    out.push_str(&switch_body);
    out.push_str(&format!(
        "\tdefault:\n\t\treturn {}\n\t}}\n}}\n\n",
        go_not_a_member("csilV")
    ));

    out.push_str(&format!(
        "// csilDec{name} decodes a tagged sum [variant_index, value] into a {name} union.\n"
    ));
    out.push_str(&format!(
        "func csilDec{name}(csilV cborValue) ({name}, error) {{\n"
    ));
    out.push_str(&format!(
        "\tcsilArr, csilOk := csilV.(cborArray)\n\tif !csilOk || len(csilArr) != 2 {{\n\t\tvar csilZero {name}\n\t\treturn csilZero, fmt.Errorf(\"csil cbor: {name} union expects a 2-element array\")\n\t}}\n"
    ));
    out.push_str(&format!(
        "\tcsilIdx, csilIdxErr := cborAsU64(csilArr[0])\n\tif csilIdxErr != nil {{\n\t\tvar csilZero {name}\n\t\treturn csilZero, csilIdxErr\n\t}}\n"
    ));
    out.push_str("\tswitch csilIdx {\n");
    for (i, variant) in variants.iter().enumerate() {
        let decf = go_dec_func(variant, records, aliases, config, 2);
        out.push_str(&format!(
            "\tcase {i}:\n\t\tcsilVal, csilErr := ({decf})(csilArr[1])\n\t\treturn csilVal, csilErr\n"
        ));
    }
    out.push_str(&format!(
        "\tdefault:\n\t\tvar csilZero {name}\n\t\treturn csilZero, fmt.Errorf(\"csil cbor: unknown {name} variant %d\", csilIdx)\n\t}}\n}}\n\n"
    ));
    // Exported like a record's pair, so a union is a payload a caller can put on
    // the wire without an op around it.
    out.push_str(&format!(
        "// Encode{name} encodes a {name} to canonical CSIL CBOR bytes.\n\
         func Encode{name}(csilV {name}) ([]byte, error) {{\n\treturn cborEncodeE(csilEnc{name}(csilV, 0))\n}}\n\n\
         // Decode{name} decodes canonical CSIL CBOR bytes into a {name}.\n\
         func Decode{name}(csilData []byte) ({name}, error) {{\n\
         \tcsilRoot, csilErr := cborDecode(csilData)\n\
         \tif csilErr != nil {{\n\t\tvar csilZero {name}\n\t\treturn csilZero, csilErr\n\t}}\n\
         \treturn csilDec{name}(csilRoot)\n}}\n\n"
    ));
    out
}

/// Whether `go_enc_value`/`go_dec_func` model an op-boundary type faithfully (so a
/// per-op codec helper is correct rather than silently lossy). Records, scalars,
/// transparent aliases, enums (aliased to their backing scalar), unions, arrays,
/// maps, and tuples all resolve to real codec helpers. An inline multi-variant choice
/// has no wire discriminator, and an unmodeled reference has no codec, so those two
/// keep the skip-with-note path the client falls back to.
fn go_op_boundary_expressible(
    ty: &CsilTypeExpression,
    records: &std::collections::HashSet<String>,
    aliases: &std::collections::HashMap<String, CsilTypeExpression>,
    unions: &std::collections::HashSet<String>,
) -> bool {
    match codec_unwrap_constrained(ty) {
        CsilTypeExpression::Builtin(_) => true,
        CsilTypeExpression::Reference(name) => {
            records.contains(name) || aliases.contains_key(name) || unions.contains(name)
        }
        CsilTypeExpression::Array { element_type, .. } => {
            go_op_boundary_expressible(element_type, records, aliases, unions)
        }
        CsilTypeExpression::Map { key, value, .. } => {
            go_op_boundary_expressible(key, records, aliases, unions)
                && go_op_boundary_expressible(value, records, aliases, unions)
        }
        CsilTypeExpression::Tuple(_) => true,
        _ => false,
    }
}

/// The `<Base><Method>` stem shared by an op's per-op codec helpers and the client
/// method that calls them, so the two never drift.
fn op_codec_stem(
    spec: &CsilSpecSerialized,
    service_name: &str,
    op: &CsilServiceOperation,
) -> String {
    format!(
        "{}{}",
        go_service_base(spec, service_name),
        go_method_name(&op.name)
    )
}

/// Which per-op `Encode`/`Decode` pairs `emit_op_codecs` writes for one unary op.
/// The derived-name reservation reads the same plan, so a name is reserved exactly
/// where the codec declares it.
struct OpCodecPlan {
    request: bool,
    response: bool,
}

/// `None` when the op has a boundary the codec cannot express, so it has no per-op
/// helpers at all. A null request has no payload, and a boundary that is a bare
/// record reference reuses the record's own `Encode<T>`/`Decode<T>` pair: a second,
/// op-keyed pair would be redundant, and when the record is named exactly
/// `<Base><Method>Request` it would redeclare the record's functions.
fn op_codec_plan(
    op: &CsilServiceOperation,
    records: &std::collections::HashSet<String>,
    aliases: &std::collections::HashMap<String, CsilTypeExpression>,
    unions: &std::collections::HashSet<String>,
) -> Option<OpCodecPlan> {
    if !matches!(op.direction, CsilServiceDirection::Unidirectional) {
        return None;
    }
    let success = go_success_type(op.success_output());
    let null_input = op_input_is_null(&op.input_type);
    let req_is_record = !null_input && is_record_ref(&op.input_type, records);
    let resp_is_record = is_record_ref(&success, records);
    let req_ok = null_input
        || req_is_record
        || go_op_boundary_expressible(&op.input_type, records, aliases, unions);
    let resp_ok = resp_is_record || go_op_boundary_expressible(&success, records, aliases, unions);
    (req_ok && resp_ok).then_some(OpCodecPlan {
        request: !null_input && !req_is_record,
        response: !resp_is_record,
    })
}

/// Exported per-op CBOR helpers so a server in another package can compose a
/// `decode(request)/encode(response)` pair for every op — scalar-id requests and
/// `[]T`/map responses included, not just record↔record. The client calls the same
/// helpers, so a single surface owns the wire for both directions. Records keep their
/// `Encode<T>`/`Decode<T>` wrappers too; these add the op-keyed names a generic
/// `rpcRoute[Req,Resp]` adapter dispatches on.
fn emit_op_codecs(
    input: &WasmGeneratorInput,
    records: &std::collections::HashSet<String>,
    aliases: &std::collections::HashMap<String, CsilTypeExpression>,
    config: &GoConfig,
) -> String {
    let mut out = String::new();
    for rule in &input.csil_spec.rules {
        let CsilRuleType::ServiceDef(service) = &rule.rule_type else {
            continue;
        };
        for op in &service.operations {
            let Some(plan) = op_codec_plan(op, records, aliases, &config.union_names) else {
                continue;
            };
            let success = go_success_type(op.success_output());
            let stem = op_codec_stem(&input.csil_spec, &rule.name, op);
            if plan.request {
                out.push_str(&emit_op_codec_pair(
                    &format!("{stem}Request"),
                    &op.input_type,
                    records,
                    aliases,
                    config,
                ));
            }
            if plan.response {
                out.push_str(&emit_op_codec_pair(
                    &format!("{stem}Response"),
                    &success,
                    records,
                    aliases,
                    config,
                ));
            }
        }
    }
    out
}

/// One `Encode<Name>`/`Decode<Name>` pair over the value builders the record codec
/// already uses, so an arbitrary op-boundary shape gets the same byte seam a record
/// type has.
fn emit_op_codec_pair(
    helper: &str,
    ty: &CsilTypeExpression,
    records: &std::collections::HashSet<String>,
    aliases: &std::collections::HashMap<String, CsilTypeExpression>,
    config: &GoConfig,
) -> String {
    let one_line = map_csil_type_to_go(ty, &None, config.decimal_go_type());
    // The boundary type is spelled at two depths: in the func signatures (fields
    // one tab in) and in the `var csilZero` statement (fields two tabs in).
    let go_type = reflow_go_type(&one_line, 0);
    let go_type_stmt = reflow_go_type(&one_line, 1);
    let enc = go_enc_value(ty, "csilV", records, aliases, config, 1).ret();
    let dec = go_dec_func(ty, records, aliases, config, 1);
    let i = config.indent_style.as_str();
    let latch = go_enc_entry_decls(&enc, i);
    format!(
        "// Encode{helper} encodes the {helper} payload to canonical CSIL CBOR bytes.\n\
         func Encode{helper}(csilV {go_type}) ([]byte, error) {{\n{latch}{i}return cborEncodeE({enc})\n}}\n\n\
         // Decode{helper} decodes canonical CSIL CBOR bytes into the {helper} payload.\n\
         func Decode{helper}(csilData []byte) ({go_type}, error) {{\n\
         {i}var csilZero {go_type_stmt}\n\
         {i}csilRoot, csilErr := cborDecode(csilData)\n\
         {i}if csilErr != nil {{\n{i}{i}return csilZero, csilErr\n{i}}}\n\
         {i}return ({dec})(csilRoot)\n}}\n\n"
    )
}

/// The typed RPC error set. Every client and server uses it, with or without
/// declared error arms, so a caller sorts every failure with one `errors.As` rule.
const RPC_ERRORS_GO: &str = r#"// RPCDecodeError reports a malformed typed RPC reply.
type RPCDecodeError struct{ Err error }

func (e *RPCDecodeError) Error() string { return e.Err.Error() }
func (e *RPCDecodeError) Unwrap() error { return e.Err }

// RPCEncodeError reports a value that has no valid wire form. A client returns it
// for a request and does not call the transport. A server answers it for a handler
// result with a transport failure, because no reply payload exists.
type RPCEncodeError struct{ Err error }

func (e *RPCEncodeError) Error() string { return e.Err.Error() }
func (e *RPCEncodeError) Unwrap() error { return e.Err }

// RPCApplicationError carries the declared value of an application refusal.
type RPCApplicationError[T any] struct{ Value T }

func (e *RPCApplicationError[T]) Error() string { return fmt.Sprintf("application error: %v", e.Value) }

"#;

/// Encode a handler result and resolve a carrier reply at the typed RPC boundary.
fn emit_rpc_replies(
    input: &WasmGeneratorInput,
    records: &std::collections::HashSet<String>,
    aliases: &std::collections::HashMap<String, CsilTypeExpression>,
    config: &GoConfig,
) -> String {
    let mut out = String::new();
    let mut dispatch = String::from(
        "// ResolveRPCReply turns a status-zero reply into its success payload or the declared\n// error arm. Generated clients call it with the reply from Transport.CallReply.\nfunc ResolveRPCReply(service, op string, variant *string, payload []byte) ([]byte, error) {\n\tswitch {\n",
    );
    for (service, op, arms) in input.csil_spec.rpc_operations() {
        let stem = op_codec_stem(&input.csil_spec, service, op);
        let success = map_csil_type_to_go(&arms[0], &None, config.decimal_go_type());
        let mut encoder = format!(
            "func Encode{stem}Reply(value {success}, err error) (string, []byte, error) {{\n"
        );
        let wire_service = input.csil_spec.declared_name(service);
        dispatch.push_str(&format!("\tcase service == {wire_service:?} && op == {:?}:\n\t\tif variant == nil {{\n\t\t\treturn nil, &RPCDecodeError{{fmt.Errorf(\"missing RPC reply variant\")}}\n\t\t}}\n\t\tswitch *variant {{\n", op.name));
        for (i, arm) in arms.iter().enumerate() {
            let ident = arm.rpc_variant_name().unwrap();
            let wire = input.csil_spec.declared_name(ident);
            let helper = if is_record_ref(arm, records) {
                ident.to_string()
            } else if i == 0 {
                format!("{stem}Response")
            } else {
                let name = format!("{stem}Error{i}");
                out.push_str(&emit_op_codec_pair(&name, arm, records, aliases, config));
                name
            };
            dispatch.push_str(&format!("\t\tcase {wire:?}:\n"));
            if i == 0 {
                encoder.push_str(&format!(
"\tif err == nil {{\n\t\tpayload, encErr := Encode{helper}(value)\n\t\tif encErr != nil {{\n\t\t\treturn \"\", nil, &RPCEncodeError{{encErr}}\n\t\t}}\n\t\treturn {wire:?}, payload, nil\n\t}}\n"
                ));
                dispatch.push_str("\t\t\treturn payload, nil\n");
            } else {
                let ty = map_csil_type_to_go(arm, &None, config.decimal_go_type());
                encoder.push_str(&format!("\tvar refusal{i} *RPCApplicationError[{ty}]\n\tif errors.As(err, &refusal{i}) && refusal{i} != nil {{\n\t\tpayload, encErr := Encode{helper}(refusal{i}.Value)\n\t\tif encErr != nil {{\n\t\t\treturn \"\", nil, &RPCEncodeError{{encErr}}\n\t\t}}\n\t\treturn {wire:?}, payload, nil\n\t}}\n"));
                dispatch.push_str(&format!("\t\t\tvalue, err := Decode{helper}(payload)\n\t\t\tif err != nil {{\n\t\t\t\treturn nil, &RPCDecodeError{{err}}\n\t\t\t}}\n\t\t\treturn nil, &RPCApplicationError[{ty}]{{Value: value}}\n"));
            }
        }
        encoder.push_str("\treturn \"\", nil, err\n}\n\n");
        out.push_str(&encoder);
        dispatch.push_str("\t\tdefault:\n\t\t\treturn nil, &RPCDecodeError{fmt.Errorf(\"unknown RPC reply variant %q\", *variant)}\n\t\t}\n");
    }
    dispatch.push_str("\t}\n\treturn payload, nil\n}\n");
    out.push_str(&dispatch);
    out
}

/// Whether any service declares a unary operation, which the typed client and the
/// server router serve.
fn spec_has_rpc_ops(input: &WasmGeneratorInput) -> bool {
    input
        .csil_spec
        .rules
        .iter()
        .any(|rule| match &rule.rule_type {
            CsilRuleType::ServiceDef(service) => service
                .operations
                .iter()
                .any(|op| matches!(op.direction, CsilServiceDirection::Unidirectional)),
            _ => false,
        })
}

fn generate_codec(input: &WasmGeneratorInput, config: &GoConfig) -> Option<String> {
    let typed_rpc = input.csil_spec.rpc_operations().next().is_some();
    let rpc_errors = typed_rpc || spec_has_rpc_ops(input);
    if !spec_has_records(input) && !rpc_errors {
        return None;
    }
    let records = record_names(input);
    let aliases = codec_aliases(input);
    let uses_date = input.csil_spec.uses_builtin("date");
    let uses_timestamp = spec_uses_builtin(input, "timestamp");
    let uses_cddl_time = spec_uses_builtin(input, "cddl_time");
    let uses_decimal = spec_uses_builtin(input, "decimal");

    let mut content = String::new();
    content.push_str(&format!(
        "// Package {} contains the self-contained canonical-CBOR codec.\n",
        config.package_name
    ));
    content.push_str("//\n");
    content.push_str("// Code generated by csilgen; DO NOT EDIT.\n");
    content.push_str(&format!("package {}\n\n", config.package_name));

    content.push_str("import (\n");
    if typed_rpc {
        content.push_str("\t\"errors\"\n");
    }
    content.push_str(&format!("{}\"fmt\"\n", config.indent_style));
    content.push_str(&format!("{}\"math\"\n", config.indent_style));
    content.push_str(&format!("{}\"sort\"\n", config.indent_style));
    content.push_str(&format!("{}\"unicode/utf8\"\n", config.indent_style));
    if uses_timestamp || uses_cddl_time || uses_date {
        content.push_str(&format!("{}\"time\"\n", config.indent_style));
    }
    if uses_decimal {
        // The bignum mantissa fallback (a tag-2/3 byte string) keeps the exact
        // value when it exceeds 64 bits.
        content.push_str(&format!("{}\"math/big\"\n", config.indent_style));
        if config.decimal_mapping == DecimalMapping::Library {
            content.push('\n');
            content.push_str(&format!(
                "{}\"github.com/shopspring/decimal\"\n",
                config.indent_style
            ));
        }
    }
    content.push_str(")\n\n");

    content.push_str(CODEC_RUNTIME_GO);
    if spec_uses_builtin(input, "any") {
        content.push('\n');
        content.push_str(CODEC_ANY_GO);
    }
    if uses_date {
        content.push_str(CODEC_DATE_GO);
    }
    if uses_timestamp {
        content.push('\n');
        content.push_str(CODEC_TIMESTAMP_GO);
    }
    if uses_cddl_time {
        content.push('\n');
        content.push_str(CODEC_CDDL_TIME_GO);
    }
    if uses_decimal {
        content.push('\n');
        content.push_str(CODEC_BIGINT_GO);
        content.push('\n');
        content.push_str(match config.decimal_mapping {
            DecimalMapping::Csil => CODEC_DECIMAL_CSIL_GO,
            DecimalMapping::Library => CODEC_DECIMAL_LIBRARY_GO,
        });
    }
    content.push('\n');

    for rule in &input.csil_spec.rules {
        let group = match &rule.rule_type {
            CsilRuleType::GroupDef(g) => Some(g),
            CsilRuleType::TypeDef(CsilTypeExpression::Group(g)) => Some(g),
            _ => None,
        };
        if let Some(group) = group {
            content.push_str(&emit_record_codec(
                &rule.name, group, &records, &aliases, config,
            ));
        }
    }
    // Tagged-sum codec helpers for unions referenced by record fields.
    for (name, variants) in union_defs(input) {
        content.push_str(&emit_union_codec(
            &name, &variants, &records, &aliases, config,
        ));
    }
    // Per-op byte helpers for non-record (and record) op boundaries, so client and a
    // consumer-side server share one codec surface for every op.
    content.push_str(&emit_op_codecs(input, &records, &aliases, config));
    if rpc_errors {
        content.push_str(RPC_ERRORS_GO);
    }
    if typed_rpc {
        content.push_str(&emit_rpc_replies(input, &records, &aliases, config));
    }
    if content.contains("cborHashableKey(") {
        let math = format!("{}\"math\"\n", config.indent_style);
        content = content.replacen(
            &math,
            &format!("{math}{}\"reflect\"\n", config.indent_style),
            1,
        );
        content.push_str(CODEC_HASHABLE_KEY_GO);
    }
    Some(content)
}

/// Map-key guard, emitted only when a map key decodes into an interface.
const CODEC_HASHABLE_KEY_GO: &str = r#"// cborHashableKey refuses a decoded map key that Go cannot hash, because a map
// insert of such a key panics.
func cborHashableKey[K any](f func(cborValue) (K, error)) func(cborValue) (K, error) {
	return func(v cborValue) (K, error) {
		k, err := f(v)
		if err != nil {
			return k, err
		}
		if !reflect.ValueOf(&k).Elem().Comparable() {
			var zero K
			return zero, fmt.Errorf("csil cbor: a map key of type %T cannot be hashed", k)
		}
		return k, nil
	}
}
"#;

/// The self-contained canonical-CBOR (RFC 8949 subset) value model, encoder,
/// decoder, generic composite helpers, and accessors every generated codec builds
/// on. `bytes` is a Go `[]byte` carried as a CBOR byte string (major type 2) by
/// construction, never an array of integers.
/// Dynamic codec for `any`: map a Go native value to/from the CBOR value tree.
/// Emitted only when the spec uses `any`. Round-trips the scalar shapes the value
/// tree models; an already-`cborValue` passes through on encode.
const CODEC_ANY_GO: &str = r#"// cborEncAny encodes an untyped Go value (`any`) into the CBOR value tree. A Go
// type the tree does not model is an error, so no value turns into null silently.
func cborEncAny(v interface{}) (cborValue, error) {
	switch x := v.(type) {
	case nil:
		return cborNull{}, nil
	case cborValue:
		return x, nil
	case bool:
		return cborBool(x), nil
	case string:
		return cborText(x), nil
	case []byte:
		return cborBytes(x), nil
	case int:
		return cborInt(int64(x)), nil
	case int64:
		return cborInt(x), nil
	case uint64:
		return cborUint(x), nil
	case float64:
		return cborFloat(x), nil
	default:
		return nil, fmt.Errorf("csil cbor: cannot encode %T as any", v)
	}
}

// cborDecAny reconstructs an untyped Go value (`any`) from the CBOR value tree.
func cborDecAny(v cborValue) (interface{}, error) {
	switch x := v.(type) {
	case cborNull:
		return nil, nil
	case cborBool:
		return bool(x), nil
	case cborText:
		return string(x), nil
	case cborBytes:
		return []byte(x), nil
	case cborInt:
		return int64(x), nil
	case cborUint:
		return uint64(x), nil
	case cborFloat:
		return float64(x), nil
	default:
		return nil, fmt.Errorf("csil cbor: cannot decode value as any")
	}
}
"#;

const CODEC_RUNTIME_GO: &str = r#"// cborValue is a minimal canonical-CBOR value tree: a closed set of variants the
// generated codec builds and walks. The marker method keeps the set closed.
type cborValue interface{ isCbor() }

type cborUint uint64
type cborInt int64
type cborBool bool
type cborFloat float64
type cborNull struct{}
type cborText string
type cborBytes []byte
type cborArray []cborValue

// cborEntry is one map key/value pair; cborMap keeps entries ordered (a CBOR map is
// an ordered list of pairs), so the encoder controls the wire order explicitly.
type cborEntry struct {
	key cborValue
	val cborValue
}
type cborMap []cborEntry

// cborUnorderedMap is a decoded map whose keys are not in canonical order. A record
// accepts its fields in any order, but a dynamic map refuses it, so the decoder keeps
// the order fact in the type and never sorts or compares again.
type cborUnorderedMap []cborEntry
type cborTag struct {
	num   uint64
	inner cborValue
}

func cborEqual(a, b cborValue) bool {
	switch x := a.(type) {
	case cborUint:
		y, ok := b.(cborUint)
		return ok && x == y
	case cborInt:
		y, ok := b.(cborInt)
		return ok && x == y
	case cborBool:
		y, ok := b.(cborBool)
		return ok && x == y
	case cborFloat:
		y, ok := b.(cborFloat)
		return ok && x == y
	case cborNull:
		_, ok := b.(cborNull)
		return ok
	case cborText:
		y, ok := b.(cborText)
		return ok && x == y
	case cborBytes:
		y, ok := b.(cborBytes)
		if !ok || len(x) != len(y) {
			return false
		}
		for i := range x {
			if x[i] != y[i] {
				return false
			}
		}
		return true
	case cborArray:
		y, ok := b.(cborArray)
		if !ok || len(x) != len(y) {
			return false
		}
		for i := range x {
			if !cborEqual(x[i], y[i]) {
				return false
			}
		}
		return true
	default:
		return false
	}
}

func (cborUint) isCbor()  {}
func (cborInt) isCbor()   {}
func (cborBool) isCbor()  {}
func (cborFloat) isCbor() {}
func (cborNull) isCbor()  {}
func (cborText) isCbor()  {}
func (cborBytes) isCbor() {}
func (cborArray) isCbor() {}
func (cborMap) isCbor()   {}
func (cborTag) isCbor()   {}

func (cborUnorderedMap) isCbor() {}

// cborEncode serializes a value tree to canonical CBOR bytes.
func cborEncode(v cborValue) []byte {
	var out []byte
	cborEnc(v, &out)
	return out
}

// cborEncodeE serializes the tree an encoder returned, or passes its error on.
func cborEncodeE(v cborValue, err error) ([]byte, error) {
	if err != nil {
		return nil, err
	}
	return cborEncode(v), nil
}

// csilRtEncDepthLimit is the nesting limit every decoder enforces.
const csilRtEncDepthLimit = 64

// csilRtEncErr keeps the first failure of one encode call. Go accepts a two-result
// call only as the sole argument of another call, so the latch lets a fallible
// encoder sit inside a composite literal of the value tree.
type csilRtEncErr struct{ err error }

func (e *csilRtEncErr) val(v cborValue, err error) cborValue {
	if err != nil {
		if e.err == nil {
			e.err = err
		}
		return cborNull{}
	}
	return v
}

func (e *csilRtEncErr) result(v cborValue) (cborValue, error) {
	if e.err != nil {
		return nil, e.err
	}
	return v, nil
}

// csilRtEncMember refuses an enum value outside the declared set, because every
// decoder refuses it.
func csilRtEncMember[T comparable](v T, enc cborValue, members ...T) (cborValue, error) {
	for _, m := range members {
		if v == m {
			return enc, nil
		}
	}
	return nil, fmt.Errorf("csil cbor: value %v is not a member of the declared enum", v)
}

func cborHead(major byte, n uint64, out *[]byte) {
	mt := major << 5
	switch {
	case n < 24:
		*out = append(*out, mt|byte(n))
	case n < 0x100:
		*out = append(*out, mt|24, byte(n))
	case n < 0x10000:
		*out = append(*out, mt|25, byte(n>>8), byte(n))
	case n < 0x100000000:
		*out = append(*out, mt|26, byte(n>>24), byte(n>>16), byte(n>>8), byte(n))
	default:
		*out = append(*out, mt|27,
			byte(n>>56), byte(n>>48), byte(n>>40), byte(n>>32),
			byte(n>>24), byte(n>>16), byte(n>>8), byte(n))
	}
}

func cborEnc(v cborValue, out *[]byte) {
	switch x := v.(type) {
	case cborUint:
		cborHead(0, uint64(x), out)
	case cborInt:
		if x >= 0 {
			cborHead(0, uint64(x), out)
		} else {
			cborHead(1, uint64(-(int64(x) + 1)), out)
		}
	case cborBool:
		if bool(x) {
			*out = append(*out, 0xf5)
		} else {
			*out = append(*out, 0xf4)
		}
	case cborNull:
		*out = append(*out, 0xf6)
	case cborFloat:
		bits := math.Float64bits(float64(x))
		*out = append(*out, 0xfb,
			byte(bits>>56), byte(bits>>48), byte(bits>>40), byte(bits>>32),
			byte(bits>>24), byte(bits>>16), byte(bits>>8), byte(bits))
	case cborText:
		s := []byte(x)
		cborHead(3, uint64(len(s)), out)
		*out = append(*out, s...)
	case cborBytes:
		cborHead(2, uint64(len(x)), out)
		*out = append(*out, x...)
	case cborArray:
		cborHead(4, uint64(len(x)), out)
		for _, e := range x {
			cborEnc(e, out)
		}
	case cborMap:
		cborHead(5, uint64(len(x)), out)
		for _, e := range x {
			cborEnc(e.key, out)
			cborEnc(e.val, out)
		}
	case cborUnorderedMap:
		cborEnc(cborMap(x), out)
	case cborTag:
		cborHead(6, x.num, out)
		cborEnc(x.inner, out)
	}
}

// cborDecode parses a full CBOR item and rejects trailing bytes, so a payload that
// is not exactly one value is an error rather than a silently-truncated read.
func cborDecode(b []byte) (cborValue, error) {
	pos := 0
	v, err := cborDec(b, &pos, 0)
	if err != nil {
		return nil, err
	}
	if pos != len(b) {
		return nil, fmt.Errorf("csil cbor: %d trailing bytes", len(b)-pos)
	}
	return v, nil
}

func cborReadArg(b []byte, pos *int, low byte) (uint64, error) {
	if low < 24 {
		*pos++
		return uint64(low), nil
	}
	switch low {
	case 24:
		if len(b)-*pos < 2 {
			return 0, fmt.Errorf("csil cbor: truncated argument")
		}
		v := uint64(b[*pos+1])
		*pos += 2
		return v, nil
	case 25:
		if len(b)-*pos < 3 {
			return 0, fmt.Errorf("csil cbor: truncated argument")
		}
		v := uint64(b[*pos+1])<<8 | uint64(b[*pos+2])
		*pos += 3
		return v, nil
	case 26:
		if len(b)-*pos < 5 {
			return 0, fmt.Errorf("csil cbor: truncated argument")
		}
		var v uint64
		for i := 1; i <= 4; i++ {
			v = v<<8 | uint64(b[*pos+i])
		}
		*pos += 5
		return v, nil
	case 27:
		if len(b)-*pos < 9 {
			return 0, fmt.Errorf("csil cbor: truncated argument")
		}
		var v uint64
		for i := 1; i <= 8; i++ {
			v = v<<8 | uint64(b[*pos+i])
		}
		*pos += 9
		return v, nil
	default:
		return 0, fmt.Errorf("csil cbor: reserved additional info %d", low)
	}
}

// csilCborPreallocLimit bounds the elements a decoded array or map reserves before
// it reads them. The declared length is checked against the remaining input, but one
// input byte can become a much larger value, so reserving the full declared length
// lets a small frame reserve a large multiple of its size at every nesting level.
const csilCborPreallocLimit = 1

// cborHalfToFloat64 widens an IEEE 754 half-precision value (RFC 8949 Appendix D)
// exactly to binary64.
func cborHalfToFloat64(half uint16) float64 {
	exp := int(half>>10) & 0x1f
	mant := float64(half & 0x3ff)
	var magnitude float64
	switch {
	case exp == 0:
		magnitude = math.Ldexp(mant, -24)
	case exp == 31 && mant == 0:
		magnitude = math.Inf(1)
	case exp == 31:
		magnitude = math.NaN()
	default:
		magnitude = math.Ldexp(mant+1024, exp-25)
	}
	if half&0x8000 != 0 {
		return -magnitude
	}
	return magnitude
}

func cborDec(b []byte, pos *int, depth int) (cborValue, error) {
	if depth > 64 {
		return nil, fmt.Errorf("csil cbor: nesting limit exceeded")
	}
	if *pos >= len(b) {
		return nil, fmt.Errorf("csil cbor: unexpected end of input")
	}
	ib := b[*pos]
	major := ib >> 5
	low := ib & 0x1f
	if major == 7 {
		switch low {
		case 20:
			*pos++
			return cborBool(false), nil
		case 21:
			*pos++
			return cborBool(true), nil
		case 22, 23:
			*pos++
			return cborNull{}, nil
		case 25:
			bits, err := cborReadArg(b, pos, low)
			if err != nil {
				return nil, err
			}
			return cborFloat(cborHalfToFloat64(uint16(bits))), nil
		case 26:
			bits, err := cborReadArg(b, pos, low)
			if err != nil {
				return nil, err
			}
			return cborFloat(float64(math.Float32frombits(uint32(bits)))), nil
		case 27:
			bits, err := cborReadArg(b, pos, low)
			if err != nil {
				return nil, err
			}
			return cborFloat(math.Float64frombits(bits)), nil
		default:
			return nil, fmt.Errorf("csil cbor: unsupported simple value %d", low)
		}
	}
	arg, err := cborReadArg(b, pos, low)
	if err != nil {
		return nil, err
	}
	switch major {
	case 0:
		return cborUint(arg), nil
	case 1:
		if arg > uint64(math.MaxInt64) {
			return nil, fmt.Errorf("csil cbor: negative integer out of range")
		}
		return cborInt(-1 - int64(arg)), nil
	case 2:
		if arg > uint64(len(b)-*pos) {
			return nil, fmt.Errorf("csil cbor: truncated byte string")
		}
		n := int(arg)
		slice := make([]byte, n)
		copy(slice, b[*pos:*pos+n])
		*pos += n
		return cborBytes(slice), nil
	case 3:
		if arg > uint64(len(b)-*pos) {
			return nil, fmt.Errorf("csil cbor: truncated text string")
		}
		n := int(arg)
		if !utf8.Valid(b[*pos : *pos+n]) {
			return nil, fmt.Errorf("csil cbor: invalid utf-8")
		}
		s := string(b[*pos : *pos+n])
		*pos += n
		return cborText(s), nil
	case 4:
		if arg > uint64(len(b)-*pos) {
			return nil, fmt.Errorf("csil cbor: array length exceeds remaining input")
		}
		n := int(arg)
		reserve := n
		if reserve > csilCborPreallocLimit {
			reserve = csilCborPreallocLimit
		}
		items := make(cborArray, 0, reserve)
		for i := 0; i < n; i++ {
			item, err := cborDec(b, pos, depth+1)
			if err != nil {
				return nil, err
			}
			items = append(items, item)
		}
		return items, nil
	case 5:
		if arg > uint64(len(b)-*pos) {
			return nil, fmt.Errorf("csil cbor: map length exceeds remaining input")
		}
		n := int(arg)
		reserve := n
		if reserve > csilCborPreallocLimit {
			reserve = csilCborPreallocLimit
		}
		entries := make(cborMap, 0, reserve)
		// Compare each key's raw bytes with the previous key's: strictly ascending
		// raw keys are the canonical order of RFC 8949 section 4.2.1 and cannot
		// repeat, so only an out-of-order map pays for the duplicate check.
		raws := make([][]byte, 0, reserve)
		ordered := true
		for i := 0; i < n; i++ {
			start := *pos
			k, err := cborDec(b, pos, depth+1)
			if err != nil {
				return nil, err
			}
			raw := b[start:*pos]
			if !cborRtShortestHead(raw) {
				return nil, fmt.Errorf("csil cbor: map key is not in shortest form")
			}
			if len(raws) > 0 && cborRtKeyCompare(raws[len(raws)-1], raw) >= 0 {
				ordered = false
			}
			raws = append(raws, raw)
			val, err := cborDec(b, pos, depth+1)
			if err != nil {
				return nil, err
			}
			entries = append(entries, cborEntry{k, val})
		}
		if ordered {
			return entries, nil
		}
		seen := make(map[string]struct{}, len(raws))
		for i, raw := range raws {
			if _, dup := seen[string(raw)]; dup {
				if text, ok := entries[i].key.(cborText); ok {
					return nil, fmt.Errorf("csil cbor: duplicate key %q", string(text))
				}
				return nil, fmt.Errorf("csil cbor: duplicate key 0x%x", raw)
			}
			seen[string(raw)] = struct{}{}
		}
		return cborUnorderedMap(entries), nil
	case 6:
		inner, err := cborDec(b, pos, depth+1)
		if err != nil {
			return nil, err
		}
		return cborTag{num: arg, inner: inner}, nil
	default:
		return nil, fmt.Errorf("csil cbor: unexpected major type %d", major)
	}
}

// cborEncArray maps a typed slice to a CBOR array via the per-element encoder.
func cborEncArray[E any](xs []E, f func(E) (cborValue, error)) (cborValue, error) {
	items := make(cborArray, 0, len(xs))
	for _, x := range xs {
		item, err := f(x)
		if err != nil {
			return nil, err
		}
		items = append(items, item)
	}
	return items, nil
}

// cborEncMap maps a typed map to a CBOR map with its entries in canonical order: the
// bytewise order of each encoded key (RFC 8949 section 4.2.1). Go map iteration is
// random, and an ordered key type would still sort by value, not by encoding.
func cborEncMap[K comparable, V any](m map[K]V, kf func(K) (cborValue, error), vf func(V) (cborValue, error)) (cborValue, error) {
	entries := make(cborMap, 0, len(m))
	raws := make([][]byte, 0, len(m))
	for k, v := range m {
		key, err := kf(k)
		if err != nil {
			return nil, err
		}
		val, err := vf(v)
		if err != nil {
			return nil, err
		}
		entries = append(entries, cborEntry{key, val})
		raws = append(raws, cborEncode(key))
	}
	order := make([]int, len(entries))
	for i := range order {
		order[i] = i
	}
	sort.Slice(order, func(a, b int) bool { return cborRtKeyCompare(raws[order[a]], raws[order[b]]) < 0 })
	sorted := make(cborMap, len(entries))
	for i, j := range order {
		sorted[i] = entries[j]
	}
	return sorted, nil
}

// cborRtShortestHead reports whether an encoded item starts with the shortest head
// for its value or length. A longer head gives one key a second byte form, and the
// order check would then accept a map that no canonical encoder writes. A float
// (major type 7) has no shorter integer head, so it is not checked here. The caller
// has decoded the item, so every argument byte the head names is present.
func cborRtShortestHead(raw []byte) bool {
	if len(raw) == 0 || raw[0]>>5 == 7 {
		return true
	}
	var arg uint64
	var least uint64
	switch low := raw[0] & 0x1f; low {
	case 24:
		arg, least = uint64(raw[1]), 24
	case 25:
		arg, least = uint64(raw[1])<<8|uint64(raw[2]), 0x100
	case 26:
		for _, c := range raw[1:5] {
			arg = arg<<8 | uint64(c)
		}
		least = 0x10000
	case 27:
		for _, c := range raw[1:9] {
			arg = arg<<8 | uint64(c)
		}
		least = 0x100000000
	default:
		return true
	}
	return arg >= least
}

// cborRtKeyCompare orders two encoded keys bytewise; a key that is a prefix of
// another sorts first.
func cborRtKeyCompare(a, b []byte) int {
	for i := 0; i < len(a) && i < len(b); i++ {
		if a[i] != b[i] {
			if a[i] < b[i] {
				return -1
			}
			return 1
		}
	}
	return len(a) - len(b)
}

func cborDecArray[E any](v cborValue, f func(cborValue) (E, error)) ([]E, error) {
	arr, err := cborAsArray(v)
	if err != nil {
		return nil, err
	}
	out := make([]E, 0, len(arr))
	for _, e := range arr {
		x, err := f(e)
		if err != nil {
			return nil, err
		}
		out = append(out, x)
	}
	return out, nil
}

func cborDecMap[K comparable, V any](v cborValue, kf func(cborValue) (K, error), vf func(cborValue) (V, error)) (map[K]V, error) {
	if _, unordered := v.(cborUnorderedMap); unordered {
		return nil, fmt.Errorf("csil cbor: map keys are not in canonical order")
	}
	entries, err := cborAsMap(v)
	if err != nil {
		return nil, err
	}
	out := make(map[K]V, len(entries))
	for _, e := range entries {
		k, err := kf(e.key)
		if err != nil {
			return nil, err
		}
		val, err := vf(e.val)
		if err != nil {
			return nil, err
		}
		// Two distinct encodings can still decode to one Go key.
		if _, dup := out[k]; dup {
			return nil, fmt.Errorf("csil cbor: duplicate key %v", k)
		}
		out[k] = val
	}
	return out, nil
}

func cborMapGet(v cborValue, key string) (cborValue, bool) {
	if u, ok := v.(cborUnorderedMap); ok {
		v = cborMap(u)
	}
	if m, ok := v.(cborMap); ok {
		for _, e := range m {
			if k, ok := e.key.(cborText); ok && string(k) == key {
				return e.val, true
			}
		}
	}
	return nil, false
}

func cborRequire(v cborValue, key string) (cborValue, error) {
	if x, ok := cborMapGet(v, key); ok {
		return x, nil
	}
	return nil, fmt.Errorf("csil cbor: missing field %q", key)
}

func cborAsI64(v cborValue) (int64, error) {
	switch x := v.(type) {
	case cborUint:
		if uint64(x) > uint64(math.MaxInt64) {
			return 0, fmt.Errorf("csil cbor: integer overflows int64")
		}
		return int64(x), nil
	case cborInt:
		return int64(x), nil
	default:
		return 0, fmt.Errorf("csil cbor: expected integer, got %T", v)
	}
}

func cborAsU64(v cborValue) (uint64, error) {
	switch x := v.(type) {
	case cborUint:
		return uint64(x), nil
	case cborInt:
		if x < 0 {
			return 0, fmt.Errorf("csil cbor: negative integer where unsigned expected")
		}
		return uint64(x), nil
	default:
		return 0, fmt.Errorf("csil cbor: expected unsigned integer, got %T", v)
	}
}

func cborAsF64(v cborValue) (float64, error) {
	switch x := v.(type) {
	case cborFloat:
		return float64(x), nil
	case cborUint:
		return float64(x), nil
	case cborInt:
		return float64(x), nil
	default:
		return 0, fmt.Errorf("csil cbor: expected float, got %T", v)
	}
}

func cborAsBool(v cborValue) (bool, error) {
	if b, ok := v.(cborBool); ok {
		return bool(b), nil
	}
	return false, fmt.Errorf("csil cbor: expected bool, got %T", v)
}

func cborAsText(v cborValue) (string, error) {
	if s, ok := v.(cborText); ok {
		return string(s), nil
	}
	return "", fmt.Errorf("csil cbor: expected text, got %T", v)
}

func cborAsBytes(v cborValue) ([]byte, error) {
	if b, ok := v.(cborBytes); ok {
		return []byte(b), nil
	}
	return nil, fmt.Errorf("csil cbor: expected byte string, got %T", v)
}

func cborAsArray(v cborValue) ([]cborValue, error) {
	if a, ok := v.(cborArray); ok {
		return []cborValue(a), nil
	}
	return nil, fmt.Errorf("csil cbor: expected array, got %T", v)
}

func cborAsMap(v cborValue) (cborMap, error) {
	switch m := v.(type) {
	case cborMap:
		return m, nil
	case cborUnorderedMap:
		return cborMap(m), nil
	}
	return nil, fmt.Errorf("csil cbor: expected map, got %T", v)
}
"#;

const CODEC_DATE_GO: &str = r#"
// csilCheckDate accepts only YYYY-MM-DD text for a real day in years 0001-9999.
// time.Parse also accepts year 0000, which the native date types of other targets
// cannot hold.
func csilCheckDate(s string) error {
	d, err := time.Parse("2006-01-02", s)
	if err != nil {
		return fmt.Errorf("csil cbor: invalid date %q: %w", s, err)
	}
	if d.Year() < 1 {
		return fmt.Errorf("csil cbor: date %q is outside years 0001-9999", s)
	}
	return nil
}

// csilRtEncDate encodes YYYY-MM-DD text as CBOR tag 1004.
func csilRtEncDate(s string) (cborValue, error) {
	if err := csilCheckDate(s); err != nil {
		return nil, err
	}
	return cborTag{num: 1004, inner: cborText(s)}, nil
}

func csilAsDate(v cborValue) (string, error) {
	tag, ok := v.(cborTag)
	if !ok || tag.num != 1004 {
		return "", fmt.Errorf("expected calendar date tag 1004")
	}
	s, err := cborAsText(tag.inner)
	if err != nil {
		return "", err
	}
	if err := csilCheckDate(s); err != nil {
		return "", err
	}
	return s, nil
}
"#;

/// `cddl_time` (CBOR tag 1, epoch seconds) codec. It shares `time.Time` with
/// `timestamp`; only the wire form differs.
const CODEC_CDDL_TIME_GO: &str = r#"const (
	csilEpochFirst int64 = -62135596800
	csilEpochLast  int64 = 253402300799
	csilEpochUnits int64 = 1000000000
)

// csilRtEncCddlTime encodes a time.Time as CBOR tag 1 epoch seconds: an integer
// when the instant has no fraction, else a binary64 float.
func csilRtEncCddlTime(t time.Time) (cborValue, error) {
	seconds, units := t.Unix(), int64(t.Nanosecond())
	// An instant with no valid wire form is an error, not bytes every peer refuses.
	if seconds < csilEpochFirst || seconds > csilEpochLast {
		return nil, fmt.Errorf("csil cbor: cddl_time requires a UTC year from 0001 to 9999")
	}
	if units == 0 {
		return cborTag{num: 1, inner: cborInt(seconds)}, nil
	}
	return cborTag{num: 1, inner: cborFloat(float64(seconds) + float64(units)/float64(csilEpochUnits))}, nil
}

// csilAsCddlTime decodes CBOR tag 1 epoch seconds back to a UTC time.Time.
func csilAsCddlTime(v cborValue) (time.Time, error) {
	outOfRange := fmt.Errorf("csil cbor: cddl_time outside years 0001-9999")
	t, ok := v.(cborTag)
	if !ok || t.num != 1 {
		return time.Time{}, fmt.Errorf("csil cbor: expected CBOR tag 1 epoch time")
	}
	var seconds, units int64
	switch x := t.inner.(type) {
	case cborUint:
		if uint64(x) > uint64(csilEpochLast) {
			return time.Time{}, outOfRange
		}
		seconds = int64(x)
	case cborInt:
		seconds = int64(x)
	case cborFloat:
		f := float64(x)
		if math.IsNaN(f) || math.IsInf(f, 0) {
			return time.Time{}, fmt.Errorf("csil cbor: cddl_time must be finite")
		}
		// The range check comes before the int64 conversion, whose result is
		// implementation-defined for an out-of-range float.
		if f < float64(csilEpochFirst-1) || f > float64(csilEpochLast+1) {
			return time.Time{}, outOfRange
		}
		whole := math.Floor(f)
		// The explicit float64 conversion forbids fusing the product into the
		// addition, so the two roundings the wire contract requires both happen.
		scaled := float64((f - whole) * float64(csilEpochUnits))
		seconds, units = int64(whole), int64(math.Floor(scaled+0.5))
		if units == csilEpochUnits {
			seconds, units = seconds+1, 0
		}
	default:
		return time.Time{}, fmt.Errorf("csil cbor: cddl_time content must be a number")
	}
	if seconds < csilEpochFirst || seconds > csilEpochLast {
		return time.Time{}, outOfRange
	}
	return time.Unix(seconds, units).UTC(), nil
}
"#;

/// Timestamp (CBOR tag 0, RFC3339, always UTC) codec, emitted only when the spec
/// uses `timestamp` so `time` is never an unused import.
const CODEC_TIMESTAMP_GO: &str = r#"// csilRtEncTimestamp encodes a time.Time as CBOR tag 0 RFC3339 text in UTC. The
// fraction uses 3, 6, or 9 digits (never RFC3339Nano's shortest form) so every
// target writes the same bytes for one instant.
func csilRtEncTimestamp(t time.Time) (cborValue, error) {
	u := t.UTC()
	// An instant with no valid wire form is an error, not bytes every peer refuses.
	if u.Year() < 1 || u.Year() > 9999 {
		return nil, fmt.Errorf("csil cbor: timestamp requires a UTC year from 0001 to 9999")
	}
	text := u.Format("2006-01-02T15:04:05")
	switch ns := u.Nanosecond(); {
	case ns == 0:
	case ns%1000000 == 0:
		text += fmt.Sprintf(".%03d", ns/1000000)
	case ns%1000 == 0:
		text += fmt.Sprintf(".%06d", ns/1000)
	default:
		text += fmt.Sprintf(".%09d", ns)
	}
	return cborTag{num: 0, inner: cborText(text + "Z")}, nil
}

// csilParseTimestamp reads the strict CSIL timestamp form by position. time.Parse
// is not used because its RFC3339 handling accepts forms other targets refuse.
func csilParseTimestamp(s string) (time.Time, error) {
	bad := fmt.Errorf("csil cbor: invalid timestamp %q", s)
	num := func(from, n int) (int, bool) {
		if from+n > len(s) {
			return 0, false
		}
		v := 0
		for i := from; i < from+n; i++ {
			if s[i] < '0' || s[i] > '9' {
				return 0, false
			}
			v = v*10 + int(s[i]-'0')
		}
		return v, true
	}
	if len(s) < 20 || s[4] != '-' || s[7] != '-' || (s[10] != 'T' && s[10] != 't') || s[13] != ':' || s[16] != ':' {
		return time.Time{}, bad
	}
	year, okYear := num(0, 4)
	month, okMonth := num(5, 2)
	day, okDay := num(8, 2)
	hour, okHour := num(11, 2)
	minute, okMinute := num(14, 2)
	second, okSecond := num(17, 2)
	if !okYear || !okMonth || !okDay || !okHour || !okMinute || !okSecond ||
		year < 1 || month < 1 || month > 12 || day < 1 || hour > 23 || minute > 59 || second > 59 {
		return time.Time{}, bad
	}
	pos, nanos := 19, 0
	if s[pos] == '.' {
		n := 0
		for pos+1+n < len(s) && s[pos+1+n] >= '0' && s[pos+1+n] <= '9' {
			n++
		}
		if n < 1 || n > 9 {
			return time.Time{}, bad
		}
		nanos, _ = num(pos+1, n)
		for i := n; i < 9; i++ {
			nanos *= 10
		}
		pos += 1 + n
	}
	offset := 0
	switch rest := s[pos:]; {
	case rest == "Z" || rest == "z":
	case len(rest) == 6 && (rest[0] == '+' || rest[0] == '-') && rest[3] == ':':
		offsetHour, okH := num(pos+1, 2)
		offsetMinute, okM := num(pos+4, 2)
		if !okH || !okM || offsetHour > 23 || offsetMinute > 59 {
			return time.Time{}, bad
		}
		offset = offsetHour*3600 + offsetMinute*60
		if rest[0] == '-' {
			offset = -offset
		}
	default:
		return time.Time{}, bad
	}
	local := time.Date(year, time.Month(month), day, hour, minute, second, nanos, time.UTC)
	// time.Date normalizes a day past the month end, so a changed day means it was invalid.
	if local.Day() != day {
		return time.Time{}, bad
	}
	utc := local.Add(-time.Duration(offset) * time.Second)
	if utc.Year() < 1 || utc.Year() > 9999 {
		return time.Time{}, fmt.Errorf("csil cbor: timestamp %q is outside UTC years 0001-9999", s)
	}
	return utc, nil
}

// csilAsTimestamp decodes a CBOR tag 0 RFC3339 timestamp back to a UTC time.Time.
func csilAsTimestamp(v cborValue) (time.Time, error) {
	t, ok := v.(cborTag)
	if !ok || t.num != 0 {
		return time.Time{}, fmt.Errorf("csil cbor: expected CBOR tag 0 timestamp")
	}
	s, ok := t.inner.(cborText)
	if !ok {
		return time.Time{}, fmt.Errorf("csil cbor: timestamp content must be text")
	}
	return csilParseTimestamp(string(s))
}
"#;

/// Exact-integer (de)serialization for a decimal mantissa: a 64-bit integer when it
/// fits, otherwise a CBOR bignum (tag 2 non-negative / tag 3 negative). Emitted only
/// alongside the decimal codec so `math/big` is never an unused import.
const CODEC_BIGINT_GO: &str = r#"// csilRtEncBigInt encodes an exact integer mantissa: a CBOR integer when it fits in
// 64 bits, otherwise a bignum (RFC 8949 §3.4.3) so the value stays exact.
func csilRtEncBigInt(m *big.Int) cborValue {
	if m.IsInt64() {
		return cborInt(m.Int64())
	}
	if m.IsUint64() {
		return cborUint(m.Uint64())
	}
	if m.Sign() >= 0 {
		return cborTag{num: 2, inner: cborBytes(m.Bytes())}
	}
	// A negative bignum encodes the magnitude of -1 - value.
	n := new(big.Int).Sub(new(big.Int).Neg(m), big.NewInt(1))
	return cborTag{num: 3, inner: cborBytes(n.Bytes())}
}

func csilRtDecBigInt(v cborValue) (*big.Int, error) {
	switch x := v.(type) {
	case cborUint:
		return new(big.Int).SetUint64(uint64(x)), nil
	case cborInt:
		return big.NewInt(int64(x)), nil
	case cborTag:
		bs, ok := x.inner.(cborBytes)
		if !ok {
			return nil, fmt.Errorf("csil cbor: bignum content must be a byte string")
		}
		mag := new(big.Int).SetBytes(bs)
		switch x.num {
		case 2:
			return mag, nil
		case 3:
			return new(big.Int).Sub(new(big.Int).Neg(mag), big.NewInt(1)), nil
		default:
			return nil, fmt.Errorf("csil cbor: unexpected bignum tag %d", x.num)
		}
	default:
		return nil, fmt.Errorf("csil cbor: expected integer mantissa, got %T", v)
	}
}
"#;

/// Decimal codec under the default `csil` mapping: the generated `CsilDecimal`
/// (exponent + big.Int mantissa) maps straight onto CBOR tag 4 `[exponent, mantissa]`.
const CODEC_DECIMAL_CSIL_GO: &str = r#"// csilRtEncDecimal encodes a CsilDecimal as CBOR tag 4: [exponent, mantissa].
func csilRtEncDecimal(d CsilDecimal) cborValue {
	return cborTag{num: 4, inner: cborArray{cborInt(d.Exponent), csilRtEncBigInt(d.mantissa())}}
}

// csilAsDecimal decodes a CBOR tag 4 decimal fraction into an exact CsilDecimal.
func csilAsDecimal(v cborValue) (CsilDecimal, error) {
	t, ok := v.(cborTag)
	if !ok || t.num != 4 {
		return CsilDecimal{}, fmt.Errorf("csil cbor: expected CBOR tag 4 decimal")
	}
	arr, ok := t.inner.(cborArray)
	if !ok || len(arr) != 2 {
		return CsilDecimal{}, fmt.Errorf("csil cbor: tag 4 content must be [exponent, mantissa]")
	}
	exp, err := cborAsI64(arr[0])
	if err != nil {
		return CsilDecimal{}, err
	}
	mant, err := csilRtDecBigInt(arr[1])
	if err != nil {
		return CsilDecimal{}, err
	}
	return CsilDecimal{Exponent: exp, Mantissa: mant}, nil
}
"#;

/// Decimal codec under the `library` mapping: shopspring's Decimal carries the same
/// exact value (coefficient * 10^exponent), so it maps onto CBOR tag 4 directly.
const CODEC_DECIMAL_LIBRARY_GO: &str = r#"// csilRtEncDecimal encodes a shopspring Decimal as CBOR tag 4: [exponent, mantissa].
func csilRtEncDecimal(d decimal.Decimal) cborValue {
	return cborTag{num: 4, inner: cborArray{cborInt(int64(d.Exponent())), csilRtEncBigInt(d.Coefficient())}}
}

// csilAsDecimal decodes a CBOR tag 4 decimal fraction into a shopspring Decimal.
func csilAsDecimal(v cborValue) (decimal.Decimal, error) {
	t, ok := v.(cborTag)
	if !ok || t.num != 4 {
		return decimal.Decimal{}, fmt.Errorf("csil cbor: expected CBOR tag 4 decimal")
	}
	arr, ok := t.inner.(cborArray)
	if !ok || len(arr) != 2 {
		return decimal.Decimal{}, fmt.Errorf("csil cbor: tag 4 content must be [exponent, mantissa]")
	}
	exp, err := cborAsI64(arr[0])
	if err != nil {
		return decimal.Decimal{}, err
	}
	mant, err := csilRtDecBigInt(arr[1])
	if err != nil {
		return decimal.Decimal{}, err
	}
	// shopspring keeps an int32 exponent; a wider one would wrap to another value.
	if exp < math.MinInt32 || exp > math.MaxInt32 {
		return decimal.Decimal{}, fmt.Errorf("csil cbor: decimal exponent %d is outside the int32 range", exp)
	}
	return decimal.NewFromBigInt(mant, int32(exp)), nil
}
"#;

/// The constant names of a text enum, one per member in declaration order: the type
/// name and the PascalCase words of the value (`calendars.read` gives
/// `ScopeCalendarsRead`). The type-name prefix makes every member a legal, unique
/// package identifier, so only a leading digit needs a word in front; it is `Value`,
/// not the helper's `v`, to keep the names earlier releases emitted (`ScopeValue2fa`).
fn go_text_enum_constants(name: &str, arms: &[CsilTypeExpression]) -> Vec<String> {
    let values: Vec<&str> = csilgen_common::text_enum_members(arms)
        .unwrap_or_default()
        .into_iter()
        .map(|(_, value)| value)
        .collect();
    let render = |words: &[String]| {
        let lead = words
            .first()
            .is_some_and(|w| w.starts_with(|c: char| c.is_ascii_digit()));
        let member: String = words
            .iter()
            .map(|word| pascal_case(&word.to_ascii_lowercase()))
            .collect();
        format!("{name}{}{member}", if lead { "Value" } else { "" })
    };
    csilgen_common::member_idents(&values, render, |_| true)
}

fn go_text_enum(name: &str, arms: &[CsilTypeExpression]) -> String {
    let members = csilgen_common::text_enum_members(arms).expect("text enum");
    let mut out = String::new();
    let constants = go_text_enum_constants(name, arms);
    let width = constants.iter().map(String::len).max().unwrap_or_default();
    if let Some(numbers) = csilgen_common::enum_numbers(arms) {
        out.push_str(&format!("type {name} int64\n\nconst (\n"));
        for (constant, n) in constants.iter().zip(&numbers) {
            out.push_str(&format!("\t{constant:width$} {name} = {n}\n"));
        }
        out.push_str(&format!(
            ")\n\nfunc (v {name}) ToNumber() int64 {{\n\treturn int64(v)\n}}\n\n"
        ));
        let public_name = pascal_case(name);
        let cases = constants.join(", ");
        out.push_str(&format!("func {public_name}FromNumber(number int64) ({name}, error) {{\n\tv := {name}(number)\n\tswitch v {{\n\tcase {cases}:\n\t\treturn v, nil\n\t}}\n\treturn 0, fmt.Errorf(\"unknown {name} value %d\", number)\n}}\n\n"));
        out.push_str(&format!(
            "func (v {name}) MarshalText() ([]byte, error) {{\n\tswitch v {{\n"
        ));
        for ((_, label), constant) in members.iter().zip(&constants) {
            let label = serde_json::to_string(label).unwrap();
            out.push_str(&format!(
                "\tcase {constant}:\n\t\treturn []byte({label}), nil\n"
            ));
        }
        out.push_str(&format!("\t}}\n\treturn nil, fmt.Errorf(\"unknown {name} value %d\", v)\n}}\n\nfunc (v *{name}) UnmarshalText(text []byte) error {{\n\tswitch string(text) {{\n"));
        for ((_, label), constant) in members.iter().zip(&constants) {
            let label = serde_json::to_string(label).unwrap();
            out.push_str(&format!("\tcase {label}:\n\t\t*v = {constant}\n"));
        }
        out.push_str(&format!("\tdefault:\n\t\treturn fmt.Errorf(\"unknown {name} label %q\", text)\n\t}}\n\treturn nil\n}}\n\n"));
    } else {
        out.push_str(&format!("type {name} string\n\nconst (\n"));
        for ((_, label), constant) in members.iter().zip(&constants) {
            let label = serde_json::to_string(label).unwrap();
            out.push_str(&format!("\t{constant:width$} {name} = {label}\n"));
        }
        out.push_str(")\n\n");
    }
    out
}

/// The prefix of a service's client and per-op names: its identifier without a
/// `Service` suffix. The suffix stays when dropping it gives another service's
/// identifier or base: services `Foo` and `FooService` have distinct identifiers, so
/// the collision rename keeps both, but both would make `FooClient`.
fn go_service_base(spec: &CsilSpecSerialized, name: &str) -> String {
    let services: Vec<&str> = spec
        .rules
        .iter()
        .filter(|rule| matches!(rule.rule_type, CsilRuleType::ServiceDef(_)))
        .map(|rule| rule.name.as_str())
        .collect();
    let idents: std::collections::HashSet<String> =
        services.iter().map(|name| pascal_case(name)).collect();
    let mut taken = std::collections::HashSet::new();
    for service in services.iter().copied().chain(std::iter::once(name)) {
        let pascal = pascal_case(service);
        let base = match pascal.strip_suffix("Service") {
            Some(stripped)
                if !stripped.is_empty()
                    && !idents.contains(stripped)
                    && !taken.contains(stripped) =>
            {
                stripped.to_string()
            }
            _ => pascal,
        };
        if service == name {
            return base;
        }
        taken.insert(base);
    }
    unreachable!("the chain ends with `name`")
}

/// The Go identifier of a service's interface, router and channel encoders.
fn go_service_ident(name: &str) -> String {
    pascal_case(name)
}

fn generate_client(
    input: &WasmGeneratorInput,
    config: &GoConfig,
    _warnings: &mut Vec<GeneratorWarning>,
) -> Result<Option<String>, i32> {
    let mut content = String::new();

    content.push_str(&format!(
        "// Package {} contains generated service clients.\n",
        config.package_name
    ));
    content.push_str("//\n");
    content.push_str("// Code generated by csilgen; DO NOT EDIT.\n");
    content.push_str(&format!("package {}\n\n", config.package_name));

    content.push_str("import (\n");
    content.push_str(&format!("{}\"context\"\n", config.indent_style));
    content.push_str(")\n\n");

    if input.csil_spec.rpc_operations().next().is_some() {
        content.push_str(CLIENT_REPLY_SEAM_GO);
    } else {
        content.push_str(CLIENT_PRELUDE_GO);
    }
    content.push('\n');

    let records = record_names(input);
    let aliases = codec_aliases(input);
    let mut emitted_any = false;
    for rule in &input.csil_spec.rules {
        if let CsilRuleType::ServiceDef(service) = &rule.rule_type {
            emit_client_struct(
                &mut content,
                &input.csil_spec,
                &rule.name,
                service,
                config,
                &records,
                &aliases,
            );
            emitted_any = true;
        }
    }

    if emitted_any {
        Ok(Some(content))
    } else {
        Ok(None)
    }
}

/// Whether a type is a reference to a record the codec can (de)serialize, so a typed
/// client method can call the generated `Encode<T>`/`Decode<T>` directly.
fn is_record_ref(ty: &CsilTypeExpression, records: &std::collections::HashSet<String>) -> bool {
    matches!(ty, CsilTypeExpression::Reference(name) if records.contains(name))
}

fn emit_client_struct(
    content: &mut String,
    spec: &CsilSpecSerialized,
    name: &str,
    service: &CsilServiceDefinition,
    config: &GoConfig,
    records: &std::collections::HashSet<String>,
    aliases: &std::collections::HashMap<String, CsilTypeExpression>,
) {
    let base = go_service_base(spec, name);
    let client = format!("{base}Client");
    // Canonical wire strings (docs/cbor-wire-contract.md "RPC call naming"): the CSIL
    // service and operation names verbatim, so a transport places them on the wire
    // unmodified — no casing transform a receiver would have to undo.
    let wire_service = spec.declared_name(name);

    content.push_str(&format!(
        "// {client} is a typed client for the {name} service. The client owns\n\
         // (de)serialization via the generated codec; the transport only moves bytes.\n"
    ));
    content.push_str(&format!("type {client} struct {{\n"));
    content.push_str(&format!("{}transport Transport\n", config.indent_style));
    content.push_str("}\n\n");

    content.push_str(&format!(
        "func New{client}(transport Transport) *{client} {{\n"
    ));
    content.push_str(&format!(
        "{}return &{client}{{transport: transport}}\n",
        config.indent_style
    ));
    content.push_str("}\n\n");

    for operation in &service.operations {
        // Only unary request/response ops belong on the RPC client; channel ops
        // ride the router/encoder surface emitted by the base `go` target.
        if !matches!(operation.direction, CsilServiceDirection::Unidirectional) {
            content.push_str(&format!(
                "// channel operation {} is not part of the RPC client\n\n",
                operation.name
            ));
            continue;
        }
        let success = go_success_type(operation.success_output());
        let null_input = op_input_is_null(&operation.input_type);
        let req_ok = null_input
            || go_op_boundary_expressible(
                &operation.input_type,
                records,
                aliases,
                &config.union_names,
            );
        // Only a genuinely inexpressible boundary (an inline multi-variant choice with no
        // wire discriminator, or an unmodeled reference) is skipped now; scalar/array/map
        // shapes ride the per-op codec helpers, so every other op gets a method.
        if !req_ok || !go_op_boundary_expressible(&success, records, aliases, &config.union_names) {
            content.push_str(&format!(
                "// operation {} has a payload csilgen can't (de)serialize; handle it manually\n\n",
                operation.name
            ));
            continue;
        }
        let method_name = go_method_name(&operation.name);
        let wire_op = &operation.name;
        let stem = op_codec_stem(spec, name, operation);
        let output_type = map_csil_type_to_go(&success, &None, config.decimal_go_type());
        let params = if null_input {
            "ctx context.Context".to_string()
        } else {
            let input_type = reflow_go_type(
                &map_csil_type_to_go(&operation.input_type, &None, config.decimal_go_type()),
                0,
            );
            format!("ctx context.Context, req {input_type}")
        };
        content.push_str(&format!(
            "func (c *{client}) {method_name}({params}) ({}, error) {{\n",
            reflow_go_type(&output_type, 0)
        ));
        content.push_str(&format!(
            "{}var csilZero {}\n",
            config.indent_style,
            reflow_go_type(&output_type, 1)
        ));
        // A null input carries no request body (nil payload); a record reuses its
        // `Encode<T>` wrapper; any other shape uses the op's per-op request encoder.
        // A request that cannot be encoded never reaches the transport.
        let req_bytes = if null_input {
            "nil".to_string()
        } else {
            let encoder = if is_record_ref(&operation.input_type, records) {
                format!("Encode{}(req)", type_ref_name(&operation.input_type))
            } else {
                format!("Encode{stem}Request(req)")
            };
            content.push_str(&format!(
                "{i}csilReq, csilErr := {encoder}\n{i}if csilErr != nil {{\n{i}{i}return csilZero, &RPCEncodeError{{csilErr}}\n{i}}}\n",
                i = config.indent_style
            ));
            "csilReq".to_string()
        };
        if operation.rpc_reply_arms().is_some() {
            content.push_str(&format!(
                "{i}csilReply, csilErr := c.transport.CallReply(ctx, \"{wire_service}\", \"{wire_op}\", {req_bytes})\n\
                 {i}if csilErr != nil {{\n{i}{i}return csilZero, csilErr\n{i}}}\n\
                 {i}csilResp, csilErr := ResolveRPCReply(\"{wire_service}\", \"{wire_op}\", csilReply.Variant, csilReply.Payload)\n",
                i = config.indent_style
            ));
        } else {
            content.push_str(&format!(
                "{}csilResp, csilErr := c.transport.Call(ctx, \"{wire_service}\", \"{wire_op}\", {req_bytes})\n",
                config.indent_style
            ));
        }
        content.push_str(&format!(
            "{i}if csilErr != nil {{\n{i}{i}return csilZero, csilErr\n{i}}}\n",
            i = config.indent_style
        ));
        // A record success reuses its `Decode<T>` wrapper; any other shape uses the op's
        // per-op response decoder.
        let decode_resp = if is_record_ref(&success, records) {
            format!("Decode{}(csilResp)", type_ref_name(&success))
        } else {
            format!("Decode{stem}Response(csilResp)")
        };
        content.push_str(&format!(
            "{i}value, err := {decode_resp}\n{i}if err != nil {{\n{i}{i}return csilZero, &RPCDecodeError{{err}}\n{i}}}\n{i}return value, nil\n",
            i = config.indent_style
        ));
        content.push_str("}\n\n");
    }
}

/// The bare type name of a record `Reference`. Only called after `is_record_ref`
/// has confirmed the type is a record reference, so the fallback is never reached.
fn type_ref_name(ty: &CsilTypeExpression) -> String {
    match ty {
        CsilTypeExpression::Reference(name) => name.clone(),
        _ => String::new(),
    }
}

fn generate_services(
    input: &WasmGeneratorInput,
    config: &GoConfig,
    _warnings: &mut Vec<GeneratorWarning>,
) -> Result<Option<String>, i32> {
    let mut content = String::new();

    content.push_str(&format!(
        "// Package {} contains generated service interfaces.\n",
        config.package_name
    ));
    content.push_str("//\n");
    content.push_str("// Code generated by csilgen; DO NOT EDIT.\n");
    content.push_str(&format!("package {}\n\n", config.package_name));

    let needs_channel = spec_has_channel_ops(input);

    content.push_str("import (\n");
    content.push_str(&format!("{}\"context\"\n", config.indent_style));
    if needs_channel {
        // fmt.Errorf for the router's unknown-method case.
        content.push_str(&format!("{}\"fmt\"\n", config.indent_style));
    }
    content.push_str(")\n\n");

    if needs_channel {
        // Same shape across all generators: the codec is consumer-supplied so
        // the runtime never owns serialization.
        content.push_str(
            "// Codec is the consumer-supplied (de)serialization layer for channel\n\
             // messages. The generator is codec-agnostic; the implementer wires this\n\
             // to CBOR, JSON, or anything else its protocol expects.\n\
             type Codec interface {\n",
        );
        content.push_str(&format!(
            "{}Encode(value any) ([]byte, error)\n",
            config.indent_style
        ));
        content.push_str(&format!(
            "{}Decode(data []byte, out any) error\n",
            config.indent_style
        ));
        content.push_str("}\n\n");
    }

    for rule in &input.csil_spec.rules {
        if let CsilRuleType::ServiceDef(service) = &rule.rule_type {
            let ident = go_service_ident(&rule.name);
            emit_service_interface(&mut content, &ident, service, config);
            emit_wire_ids(&mut content, &ident, service);

            if service_has_channel_ops(service) {
                emit_channel_router(&mut content, &ident, service, config);
                // Compact-profile twin, emitted only for wire-id-bearing services
                // so wire-id-free specs stay byte-identical.
                emit_channel_router_compact(&mut content, &ident, service, config);
                emit_channel_encoders(&mut content, &ident, service, config);
            }
        }
    }

    Ok(Some(content))
}

fn spec_has_channel_ops(input: &WasmGeneratorInput) -> bool {
    input.csil_spec.rules.iter().any(|r| match &r.rule_type {
        CsilRuleType::ServiceDef(def) => service_has_channel_ops(def),
        _ => false,
    })
}

fn service_has_channel_ops(def: &CsilServiceDefinition) -> bool {
    def.operations
        .iter()
        .any(|op| !matches!(op.direction, CsilServiceDirection::Unidirectional))
}

fn emit_service_interface(
    content: &mut String,
    name: &str,
    service: &CsilServiceDefinition,
    config: &GoConfig,
) {
    content.push_str(&format!("// {name} defines the service interface\n"));
    content.push_str(&format!("type {name} interface {{\n"));

    for operation in &service.operations {
        let method_name = go_method_name(&operation.name);
        match operation.direction {
            CsilServiceDirection::Unidirectional => {
                let output_type = reflow_go_type(
                    &map_csil_type_to_go(
                        &go_success_type(operation.success_output()),
                        &None,
                        config.decimal_go_type(),
                    ),
                    1,
                );
                let params = if op_input_is_null(&operation.input_type) {
                    "ctx context.Context".to_string()
                } else {
                    let input_type = reflow_go_type(
                        &map_csil_type_to_go(
                            &operation.input_type,
                            &None,
                            config.decimal_go_type(),
                        ),
                        1,
                    );
                    format!("ctx context.Context, req {input_type}")
                };
                content.push_str(&format!(
                    "{}{method_name}({params}) ({output_type}, error)\n",
                    config.indent_style
                ));
            }
            CsilServiceDirection::Bidirectional | CsilServiceDirection::OneWay => {
                // Fire-and-forget inbound: the implementer's plumbing pulls a
                // frame off the wire, hands it to Route<Service>Channel, which
                // decodes and dispatches here.
                let input_type = reflow_go_type(
                    &map_csil_type_to_go(&operation.input_type, &None, config.decimal_go_type()),
                    1,
                );
                content.push_str(&format!(
                    "{}{}(ctx context.Context, msg {}) error\n",
                    config.indent_style, method_name, input_type
                ));
            }
            CsilServiceDirection::Reverse => {
                // Server pushes only; no inbound method on the server side.
            }
        }
    }

    content.push_str("}\n\n");
}

/// Emit `const` wire-id ordinals exposing the `@wire-id(N)` values so a host can
/// reference them instead of hardcoding. Purely additive: emits nothing unless
/// the service carries a wire-id, keeping wire-id-free output byte-identical.
fn emit_wire_ids(content: &mut String, name: &str, service: &CsilServiceDefinition) {
    let Some(service_id) = service.wire_id else {
        return;
    };
    let prefix = pascal_case(name);
    content.push_str(&format!(
        "// Wire-id ordinals for the {name} service (transport compact profiles).\n"
    ));
    content.push_str(&format!(
        "const {prefix}ServiceWireID uint64 = {service_id}\n"
    ));
    for operation in &service.operations {
        if let Some(op_id) = operation.wire_id {
            // The `Op` infix keeps operation ordinals distinct from the service
            // ordinal: an op named `service` emits `<Service>OpServiceWireID`,
            // never `<Service>ServiceWireID`, so the two can't redeclare a name.
            let op_exported = go_method_name(&operation.name);
            content.push_str(&format!(
                "const {prefix}Op{op_exported}WireID uint64 = {op_id}\n"
            ));
        }
    }
    content.push('\n');
}

fn emit_channel_router(
    content: &mut String,
    service_name: &str,
    service: &CsilServiceDefinition,
    config: &GoConfig,
) {
    let route_fn = format!("Route{service_name}Channel");
    content.push_str(&format!(
        "// {route_fn} decodes one inbound channel frame and dispatches to the\n\
         // matching {service_name} method. The implementer feeds bytes from its\n\
         // connection here; the generator never owns the wire.\n"
    ));
    content.push_str(&format!(
        "func {route_fn}(handlers {service_name}, ctx context.Context, codec Codec, method string, data []byte) error {{\n"
    ));
    content.push_str(&format!("{}switch method {{\n", config.indent_style));
    for operation in &service.operations {
        if !matches!(
            operation.direction,
            CsilServiceDirection::Bidirectional | CsilServiceDirection::OneWay
        ) {
            continue;
        }
        let method_name = go_method_name(&operation.name);
        // The verbose wire carries the CSIL operation name verbatim
        // (docs/cbor-wire-contract.md "RPC call naming"), not the Go method name.
        let wire_op = &operation.name;
        let input_type = reflow_go_type(
            &map_csil_type_to_go(&operation.input_type, &None, config.decimal_go_type()),
            2,
        );
        content.push_str(&format!("{}case \"{wire_op}\":\n", config.indent_style));
        content.push_str(&format!(
            "{}{}var msg {input_type}\n",
            config.indent_style, config.indent_style
        ));
        content.push_str(&format!(
            "{}{}if err := codec.Decode(data, &msg); err != nil {{\n",
            config.indent_style, config.indent_style
        ));
        content.push_str(&format!(
            "{}{}{}return err\n",
            config.indent_style, config.indent_style, config.indent_style
        ));
        content.push_str(&format!(
            "{}{}}}\n",
            config.indent_style, config.indent_style
        ));
        content.push_str(&format!(
            "{}{}return handlers.{method_name}(ctx, msg)\n",
            config.indent_style, config.indent_style
        ));
    }
    content.push_str(&format!("{}default:\n", config.indent_style));
    content.push_str(&format!(
        "{}{}return fmt.Errorf(\"unknown channel method %q\", method)\n",
        config.indent_style, config.indent_style
    ));
    content.push_str(&format!("{}}}\n", config.indent_style));
    content.push_str("}\n\n");
}

/// The compact-profile twin of `emit_channel_router`: when the service carries
/// `@wire-id` ordinals, emit `Route<Service>ChannelCompact` that dispatches on
/// the operation ordinal (`uint64`) instead of the wire method name. The profile
/// is negotiated on the wire (never declared in CSIL), so a host keeps both
/// routers and calls whichever the peer selected. Emits nothing for wire-id-free
/// services, keeping their output byte-identical.
fn emit_channel_router_compact(
    content: &mut String,
    service_name: &str,
    service: &CsilServiceDefinition,
    config: &GoConfig,
) {
    if service.wire_id.is_none() {
        return;
    }
    let route_fn = format!("Route{service_name}ChannelCompact");
    content.push_str(&format!(
        "// {route_fn} decodes one inbound channel frame by its @wire-id ordinal\n\
         // (compact transport profile) and dispatches to the matching\n\
         // {service_name} method. The verbose-profile twin is Route{service_name}Channel;\n\
         // the host calls whichever matches the profile negotiated on the wire.\n"
    ));
    content.push_str(&format!(
        "func {route_fn}(handlers {service_name}, ctx context.Context, codec Codec, op uint64, data []byte) error {{\n"
    ));
    content.push_str(&format!("{}switch op {{\n", config.indent_style));
    for operation in &service.operations {
        if !matches!(
            operation.direction,
            CsilServiceDirection::Bidirectional | CsilServiceDirection::OneWay
        ) {
            continue;
        }
        // The all-or-nothing wire-id rule (enforced by the validator) means a
        // bidirectional op on a wire-id-bearing service always has an ordinal.
        let Some(op_id) = operation.wire_id else {
            continue;
        };
        let method_name = go_method_name(&operation.name);
        let input_type = reflow_go_type(
            &map_csil_type_to_go(&operation.input_type, &None, config.decimal_go_type()),
            2,
        );
        content.push_str(&format!("{}case {op_id}:\n", config.indent_style));
        content.push_str(&format!(
            "{}{}var msg {input_type}\n",
            config.indent_style, config.indent_style
        ));
        content.push_str(&format!(
            "{}{}if err := codec.Decode(data, &msg); err != nil {{\n",
            config.indent_style, config.indent_style
        ));
        content.push_str(&format!(
            "{}{}{}return err\n",
            config.indent_style, config.indent_style, config.indent_style
        ));
        content.push_str(&format!(
            "{}{}}}\n",
            config.indent_style, config.indent_style
        ));
        content.push_str(&format!(
            "{}{}return handlers.{method_name}(ctx, msg)\n",
            config.indent_style, config.indent_style
        ));
    }
    content.push_str(&format!("{}default:\n", config.indent_style));
    content.push_str(&format!(
        "{}{}return fmt.Errorf(\"unknown channel ordinal %d\", op)\n",
        config.indent_style, config.indent_style
    ));
    content.push_str(&format!("{}}}\n", config.indent_style));
    content.push_str("}\n\n");
}

fn emit_channel_encoders(
    content: &mut String,
    service_name: &str,
    service: &CsilServiceDefinition,
    config: &GoConfig,
) {
    for operation in &service.operations {
        if !matches!(
            operation.direction,
            CsilServiceDirection::Bidirectional | CsilServiceDirection::Reverse
        ) {
            continue;
        }
        let method_name = go_method_name(&operation.name);
        // The returned wire method is the CSIL operation name verbatim
        // (docs/cbor-wire-contract.md "RPC call naming"); only the Go function
        // name uses the PascalCase identifier.
        let wire_op = &operation.name;
        let output_type = reflow_go_type(
            &map_csil_type_to_go(&operation.output_type, &None, config.decimal_go_type()),
            0,
        );
        let fn_name = format!("Encode{service_name}{method_name}");
        content.push_str(&format!(
            "// {fn_name} encodes a `{wire_op}` message the server pushes to a peer;\n\
             // the implementer frames (method, bytes) onto its connection.\n"
        ));
        content.push_str(&format!(
            "func {fn_name}(codec Codec, msg {output_type}) (string, []byte, error) {{\n"
        ));
        content.push_str("\tdata, err := codec.Encode(msg)\n");
        content.push_str("\tif err != nil {\n");
        content.push_str("\t\treturn \"\", nil, err\n");
        content.push_str("\t}\n");
        content.push_str(&format!("\treturn \"{wire_op}\", data, nil\n"));
        content.push_str("}\n\n");
    }
}

fn generate_validation(
    input: &WasmGeneratorInput,
    config: &GoConfig,
    _warnings: &mut Vec<GeneratorWarning>,
) -> Result<Option<String>, i32> {
    if !config.generate_validation {
        return Ok(None);
    }

    // Both constraint systems share one Validate() per type: `@`-annotation
    // ValidationConstraints (in metadata) and `.`-control-operators (carried
    // inline on the field's type). The body is built first so the import block can
    // pull in a package only when a check that needs it actually lands.
    let mut body = String::new();
    let mut imports = ValidationImports::default();

    for rule in &input.csil_spec.rules {
        // A record rule reaches us as either `GroupDef` or a `TypeDef` wrapping a
        // `Group`; both produce a struct, so both must produce a Validate().
        let group = match &rule.rule_type {
            CsilRuleType::GroupDef(group) => Some(group),
            CsilRuleType::TypeDef(CsilTypeExpression::Group(group)) => Some(group),
            _ => None,
        };
        if let Some(group) = group {
            if !group.entries.iter().any(entry_has_check) {
                continue;
            }

            body.push_str(&format!(
                "// Validate{0} validates the {0} struct\n",
                rule.name
            ));
            body.push_str(&format!("func (v *{}) Validate() error {{\n", rule.name));
            // A nil receiver is a valid method call in Go; reading a field of it panics.
            body.push_str(&format!(
                "\tif v == nil {{\n\t\treturn fmt.Errorf(\"{} is nil\")\n\t}}\n",
                rule.name
            ));

            for entry in &group.entries {
                if let Some(key) = &entry.key {
                    let field_name = go_field_name_from_key_with_metadata(key, &entry.metadata);
                    // An optional field is always nil-guarded; whether it is also a Go
                    // pointer (and thus needs a deref) depends on its representation —
                    // a slice/map stays bare (see `optional_field_is_pointer`), so only
                    // guard+deref when the type emitter actually emitted a pointer.
                    let optional = matches!(entry.occurrence, Some(CsilOccurrence::Optional));
                    let field = FieldRef {
                        name: &field_name,
                        optional,
                        pointer: optional && optional_field_is_pointer(&entry.value_type),
                    };

                    for metadata in &entry.metadata {
                        if let CsilFieldMetadata::Constraint(constraint) = metadata {
                            emit_metadata_constraint(
                                &mut body,
                                config,
                                field,
                                &entry.value_type,
                                constraint,
                                &mut imports,
                            );
                        }
                    }

                    if let CsilTypeExpression::Constrained { constraints, .. } = &entry.value_type {
                        for op in constraints {
                            emit_control_op_check(
                                &mut body,
                                config,
                                field,
                                &entry.value_type,
                                op,
                                &mut imports,
                            );
                        }
                    }
                }
            }

            body.push_str(&format!("{}return nil\n", config.indent_style));
            body.push_str("}\n\n");
        }
    }

    if body.is_empty() {
        return Ok(None);
    }

    // A `timestamp` bound is parsed at runtime via a package-local must-parser; emit
    // it once, only when a timestamp comparison actually landed.
    if imports.time {
        body.push_str(TIMESTAMP_HELPER_GO);
    }

    let mut content = String::new();
    content.push_str(&format!(
        "// Package {} contains generated validation functions.\n",
        config.package_name
    ));
    content.push_str("//\n");
    content.push_str("// Code generated by csilgen; DO NOT EDIT.\n");
    content.push_str(&format!("package {}\n\n", config.package_name));

    content.push_str("import (\n");
    content.push_str(&format!("{}\"fmt\"\n", config.indent_style));
    if imports.regexp {
        // regexp.MatchString backs both the `@regex` annotation and the `.regex`
        // control operator; it is imported only when a pattern check is emitted so
        // the file never carries an unused import (a Go compile error).
        content.push_str(&format!("{}\"regexp\"\n", config.indent_style));
    }
    if imports.time {
        // `time.Parse(time.RFC3339, ...)` parses a `timestamp` bound for comparison.
        content.push_str(&format!("{}\"time\"\n", config.indent_style));
    }
    if imports.decimal_lib {
        // Only the library decimal mapping references shopspring here; the default
        // CsilDecimal mapping compares via the in-package helper instead.
        content.push('\n');
        content.push_str(&format!(
            "{}\"github.com/shopspring/decimal\"\n",
            config.indent_style
        ));
    }
    content.push_str(")\n\n");

    content.push_str(&body);

    Ok(Some(content))
}

/// Which generated-import packages a Validate() body forces. Each is set only when
/// a check that needs it is emitted, so the import block never carries an unused
/// package (a Go compile error).
#[derive(Default)]
struct ValidationImports {
    regexp: bool,
    time: bool,
    decimal_lib: bool,
}

/// Runtime parser for an RFC3339 `timestamp` bound. The bound text is fixed at
/// generation time, so a parse failure is a generator bug, not bad runtime input —
/// hence the panic rather than a returned error.
const TIMESTAMP_HELPER_GO: &str = "\
// mustParseTimestamp parses an RFC3339 bound embedded at generation time. The text
// is fixed by the spec, so a parse failure signals a generator bug, not bad input.
func mustParseTimestamp(s string) time.Time {
\tt, err := time.Parse(time.RFC3339, s)
\tif err != nil {
\t\tpanic(err)
\t}
\treturn t
}
";

/// Whether a field's (possibly constrained) base type is an ordered core type that
/// needs a typed comparison rather than a plain `<`/`>` on a Go scalar: `decimal`
/// compares through its decimal library's `Cmp`, `timestamp` through `time.Time`'s
/// `Before`/`After`/`Equal`. Everything else is a numeric scalar.
enum OrderedKind {
    Numeric,
    Decimal,
    Timestamp,
}

fn ordered_field_kind(value_type: &CsilTypeExpression) -> OrderedKind {
    let base = match value_type {
        CsilTypeExpression::Constrained { base_type, .. } => base_type.as_ref(),
        other => other,
    };
    if let CsilTypeExpression::Builtin(name) = base {
        match name.as_str() {
            "decimal" => OrderedKind::Decimal,
            "timestamp" | "cddl_time" => OrderedKind::Timestamp,
            _ => OrderedKind::Numeric,
        }
    } else {
        OrderedKind::Numeric
    }
}

/// Escape a string for safe inclusion inside a Go double-quoted literal so an
/// embedded quote/backslash/newline can never break the surrounding literal.
fn go_escape(s: &str) -> String {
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

/// A complete, always-valid Go double-quoted string literal for `s`.
fn go_string_lit(s: &str) -> String {
    format!("\"{}\"", go_escape(s))
}

/// A field's Go name, whether it is optional (nil-guarded), and whether that
/// optionality is represented as a Go pointer. Threaded through the check emitters
/// so each can consistently guard and, only when actually a pointer, dereference.
/// A slice/map field stays a nil-able bare `[]T`/`map[K]V` even when optional (this
/// mirrors `optional_field_is_pointer`, the same rule the type emitter uses), so
/// `pointer` can be false while `optional` is true.
#[derive(Clone, Copy)]
struct FieldRef<'a> {
    name: &'a str,
    optional: bool,
    pointer: bool,
}

impl FieldRef<'_> {
    /// The expression that reads the field's value inside a check. Only a field
    /// actually represented as a Go pointer is dereferenced; the surrounding check
    /// is guarded so the deref is never reached on a nil pointer. A nil-able bare
    /// slice/map reads directly — `len(nil-slice)` is valid Go, so no deref needed.
    fn read_expr(&self) -> String {
        if self.pointer {
            format!("(*v.{})", self.name)
        } else {
            format!("v.{}", self.name)
        }
    }
}

/// Emit a runtime check, guarding it behind a nil test when the field is optional.
/// An optional `decimal`/`timestamp`/`text` field is a pointer; reaching its value
/// (a `Cmp`, a `Before`/`After`, or a `len`/deref) on a nil pointer would panic, so
/// the check only runs when the pointer is set. A required field emits `check`
/// verbatim. `check` is authored at one indent level and re-indented under the guard.
fn push_optional_guard(content: &mut String, config: &GoConfig, field: FieldRef, check: &str) {
    if !field.optional {
        content.push_str(check);
        return;
    }
    let i = &config.indent_style;
    let name = field.name;
    content.push_str(&format!("{i}if v.{name} != nil {{\n"));
    for line in check.lines() {
        if line.is_empty() {
            content.push('\n');
        } else {
            content.push_str(i);
            content.push_str(line);
            content.push('\n');
        }
    }
    content.push_str(&format!("{i}}}\n"));
}

/// Emit a `len()`-based check (`@min-length`/`.size`/etc.) honoring optionality.
/// `message_tail` completes the phrasing after `field '<f>' must have `.
fn push_len_check(
    content: &mut String,
    config: &GoConfig,
    field: FieldRef,
    op: &str,
    n: u64,
    message_tail: &str,
) {
    let i = &config.indent_style;
    let access = field.read_expr();
    let name = field.name;
    let mut chk = String::new();
    chk.push_str(&format!("{i}if len({access}) {op} {n} {{\n"));
    chk.push_str(&format!(
        "{i}{i}return fmt.Errorf(\"field '{name}' must have {message_tail}\")\n"
    ));
    chk.push_str(&format!("{i}}}\n"));
    push_optional_guard(content, config, field, &chk);
}

/// The textual decimal bound for a `decimal` comparison. A `decimal` bound is
/// normally written as text (`.ge "0.00"`), but a bare numeric literal is accepted
/// and rendered as its canonical decimal text.
fn literal_as_decimal_text(value: &CsilLiteralValue) -> Option<String> {
    match value {
        CsilLiteralValue::Text(s) => Some(s.clone()),
        CsilLiteralValue::Integer(i) => Some(i.to_string()),
        CsilLiteralValue::Float(f) => Some(f.to_string()),
        _ => None,
    }
}

/// The RFC3339 bound text for a `timestamp` comparison. Only a text literal is a
/// well-formed instant; anything else is skipped rather than emitting bad Go.
fn literal_as_timestamp_text(value: &CsilLiteralValue) -> Option<String> {
    match value {
        CsilLiteralValue::Text(s) => Some(s.clone()),
        _ => None,
    }
}

/// Emit one ordered comparison honoring the field's type. `go_op` is the Go
/// operator whose truth means the constraint is violated (e.g. `.ge` is violated
/// when the value is `<` the bound), and `desc` is the human phrasing the value
/// must satisfy. Numeric fields compare directly; `decimal`/`timestamp` fields
/// parse the bound and compare through the type's own ordering so the emitted Go
/// always compiles (never a scalar-vs-string compare).
fn emit_ordered_check(
    content: &mut String,
    config: &GoConfig,
    field: FieldRef,
    value_type: &CsilTypeExpression,
    op: (&str, &str),
    value: &CsilLiteralValue,
    imports: &mut ValidationImports,
) {
    let (go_op, desc) = op;
    let i = &config.indent_style;
    let access = field.read_expr();
    let name = field.name;
    match ordered_field_kind(value_type) {
        OrderedKind::Numeric => {
            let value_str = literal_value_to_go_string(value);
            let mut chk = String::new();
            chk.push_str(&format!("{i}if {access} {go_op} {value_str} {{\n"));
            chk.push_str(&format!(
                "{i}{i}return fmt.Errorf(\"field '{name}' must be {desc} {}\")\n",
                go_escape(&value_str)
            ));
            chk.push_str(&format!("{i}}}\n"));
            push_optional_guard(content, config, field, &chk);
        }
        OrderedKind::Decimal => {
            let Some(text) = literal_as_decimal_text(value) else {
                return;
            };
            let lit = go_string_lit(&text);
            // Both decimal libraries expose a sign-returning Cmp, so the same
            // `Cmp(bound) <go_op> 0` shape works for either mapping.
            let bound_expr = match config.decimal_mapping {
                DecimalMapping::Csil => format!("mustParseCsilDecimal({lit})"),
                DecimalMapping::Library => {
                    imports.decimal_lib = true;
                    format!("decimal.RequireFromString({lit})")
                }
            };
            let shown = go_escape(&text);
            let mut chk = String::new();
            chk.push_str(&format!("{i}if {access}.Cmp({bound_expr}) {go_op} 0 {{\n"));
            chk.push_str(&format!(
                "{i}{i}return fmt.Errorf(\"field '{name}' must be {desc} {shown}\")\n"
            ));
            chk.push_str(&format!("{i}}}\n"));
            push_optional_guard(content, config, field, &chk);
        }
        OrderedKind::Timestamp => {
            let Some(text) = literal_as_timestamp_text(value) else {
                return;
            };
            imports.time = true;
            let bound_expr = format!("mustParseTimestamp({})", go_string_lit(&text));
            // time.Time has no operators; translate the violation operator into the
            // matching Before/After/Equal expression.
            let cond = match go_op {
                "<" => format!("{access}.Before({bound_expr})"),
                ">" => format!("{access}.After({bound_expr})"),
                "<=" => format!("!{access}.After({bound_expr})"),
                ">=" => format!("!{access}.Before({bound_expr})"),
                "!=" => format!("!{access}.Equal({bound_expr})"),
                "==" => format!("{access}.Equal({bound_expr})"),
                _ => return,
            };
            let shown = go_escape(&text);
            let mut chk = String::new();
            chk.push_str(&format!("{i}if {cond} {{\n"));
            chk.push_str(&format!(
                "{i}{i}return fmt.Errorf(\"field '{name}' must be {desc} {shown}\")\n"
            ));
            chk.push_str(&format!("{i}}}\n"));
            push_optional_guard(content, config, field, &chk);
        }
    }
}

/// Whether an entry yields at least one runtime check. Encoding-only operators
/// (.bits/.and/.within/.json/.cbor/.cborseq) and `.default`/`@default` don't, so a
/// field carrying only those does not, by itself, warrant a Validate() function.
fn entry_has_check(entry: &CsilGroupEntry) -> bool {
    let meta_check = entry.metadata.iter().any(|m| match m {
        CsilFieldMetadata::Constraint(c) => constraint_is_check(c),
        _ => false,
    });
    let op_check = match &entry.value_type {
        CsilTypeExpression::Constrained { constraints, .. } => {
            constraints.iter().any(control_op_is_check)
        }
        _ => false,
    };
    meta_check || op_check
}

fn constraint_is_check(constraint: &CsilValidationConstraint) -> bool {
    // `@default` is a constructor concern, not a Validate() check; every other
    // annotation (including a `regex` Custom) produces one.
    match constraint {
        CsilValidationConstraint::Custom { name, .. } => name == "regex",
        _ => true,
    }
}

fn control_op_is_check(op: &CsilControlOperator) -> bool {
    matches!(
        op,
        CsilControlOperator::Size(_)
            | CsilControlOperator::Regex(_)
            | CsilControlOperator::GreaterEqual(_)
            | CsilControlOperator::LessEqual(_)
            | CsilControlOperator::GreaterThan(_)
            | CsilControlOperator::LessThan(_)
            | CsilControlOperator::Equal(_)
            | CsilControlOperator::NotEqual(_)
    )
}

/// Emit a single `@`-annotation ValidationConstraint as Go inside a Validate().
fn emit_metadata_constraint(
    content: &mut String,
    config: &GoConfig,
    field: FieldRef,
    value_type: &CsilTypeExpression,
    constraint: &CsilValidationConstraint,
    imports: &mut ValidationImports,
) {
    match constraint {
        CsilValidationConstraint::MinLength(min_len) => {
            let unit = if *min_len == 1 {
                "character"
            } else {
                "characters"
            };
            let tail = format!("at least {min_len} {unit}");
            push_len_check(content, config, field, "<", *min_len, &tail);
        }
        CsilValidationConstraint::MaxLength(max_len) => {
            let unit = if *max_len == 1 {
                "character"
            } else {
                "characters"
            };
            let tail = format!("at most {max_len} {unit}");
            push_len_check(content, config, field, ">", *max_len, &tail);
        }
        CsilValidationConstraint::MinItems(min_items) => {
            let unit = if *min_items == 1 { "item" } else { "items" };
            let tail = format!("at least {min_items} {unit}");
            push_len_check(content, config, field, "<", *min_items, &tail);
        }
        CsilValidationConstraint::MaxItems(max_items) => {
            let unit = if *max_items == 1 { "item" } else { "items" };
            let tail = format!("at most {max_items} {unit}");
            push_len_check(content, config, field, ">", *max_items, &tail);
        }
        // `@min-value`/`@max-value` are the annotation form of `.ge`/`.le`; route
        // them through the shared ordered emitter so a bound on a `decimal` or
        // `timestamp` field is parsed and typed-compared rather than compared as a
        // bare scalar (which would not compile).
        CsilValidationConstraint::MinValue(min_val) => {
            emit_ordered_check(
                content,
                config,
                field,
                value_type,
                ("<", "at least"),
                min_val,
                imports,
            );
        }
        CsilValidationConstraint::MaxValue(max_val) => {
            emit_ordered_check(
                content,
                config,
                field,
                value_type,
                (">", "at most"),
                max_val,
                imports,
            );
        }
        CsilValidationConstraint::Custom { name, value } => {
            if name == "regex"
                && let CsilLiteralValue::Text(pattern) = value
            {
                imports.regexp = true;
                emit_regex_check(content, config, field, pattern);
            }
        }
    }
}

/// Emit a single `.`-control-operator. Comparison and size/regex operators become
/// runtime checks; `.default` is applied by the constructor instead; the
/// encoding-only operators (.bits/.and/.within/.json/.cbor/.cborseq) leave a doc
/// comment so their presence is visible but they never fail validation.
fn emit_control_op_check(
    content: &mut String,
    config: &GoConfig,
    field: FieldRef,
    value_type: &CsilTypeExpression,
    op: &CsilControlOperator,
    imports: &mut ValidationImports,
) {
    let i = &config.indent_style;
    let field_name = field.name;
    // One match, one operator list: each comparison passes its `(violation-op,
    // phrasing)` pair to the shared emitter, which turns it into a numeric, decimal,
    // or timestamp comparison by field type. This avoids the prior split between a
    // dispatch table and dead `unreachable!` arms.
    let ordered = |content: &mut String, op_pair, v, imports: &mut ValidationImports| {
        emit_ordered_check(content, config, field, value_type, op_pair, v, imports);
    };
    match op {
        CsilControlOperator::EnumNumber(_) => {}
        CsilControlOperator::GreaterEqual(v) => ordered(content, ("<", ">="), v, imports),
        CsilControlOperator::LessEqual(v) => ordered(content, (">", "<="), v, imports),
        CsilControlOperator::GreaterThan(v) => ordered(content, ("<=", ">"), v, imports),
        CsilControlOperator::LessThan(v) => ordered(content, (">=", "<"), v, imports),
        CsilControlOperator::Equal(v) => ordered(content, ("!=", "=="), v, imports),
        CsilControlOperator::NotEqual(v) => ordered(content, ("==", "!="), v, imports),
        CsilControlOperator::Size(size) => emit_size_check(content, config, field, size),
        CsilControlOperator::Regex(pattern) => {
            imports.regexp = true;
            emit_regex_check(content, config, field, pattern);
        }
        // Applied by the constructor (New<Type>), not validated here.
        CsilControlOperator::Default(_) => {}
        CsilControlOperator::Bits(bits) => {
            content.push_str(&format!(
                "{i}// field '{field_name}' carries .bits({bits}); a bit-set encoding hint, not a runtime check\n"
            ));
        }
        CsilControlOperator::And(_) => {
            content.push_str(&format!(
                "{i}// field '{field_name}' carries .and; intersection constraint left to the consumer\n"
            ));
        }
        CsilControlOperator::Within(_) => {
            content.push_str(&format!(
                "{i}// field '{field_name}' carries .within; range membership left to the consumer\n"
            ));
        }
        CsilControlOperator::Json | CsilControlOperator::Cbor | CsilControlOperator::Cborseq => {
            content.push_str(&format!(
                "{i}// field '{field_name}' carries an embedded-encoding operator; handled at (de)serialization, not validated\n"
            ));
        }
    }
}

/// `len()`-based check shared by `.size` forms; works for strings, byte slices,
/// arrays, and maps alike.
fn emit_size_check(
    content: &mut String,
    config: &GoConfig,
    field: FieldRef,
    size: &CsilSizeConstraint,
) {
    let mut one = |op: &str, n: u64, word: &str| {
        let tail = format!("{word} {n} elements");
        push_len_check(content, config, field, op, n, &tail);
    };
    match size {
        CsilSizeConstraint::Exact(n) => one("!=", *n, "exactly"),
        CsilSizeConstraint::Min(n) => one("<", *n, "at least"),
        CsilSizeConstraint::Max(n) => one(">", *n, "at most"),
        CsilSizeConstraint::Range { min, max } => {
            one("<", *min, "at least");
            one(">", *max, "at most");
        }
    }
}

fn emit_regex_check(content: &mut String, config: &GoConfig, field: FieldRef, pattern: &str) {
    let i = &config.indent_style;
    let access = field.read_expr();
    let name = field.name;
    // The pattern is rendered as a backtick raw literal for MatchString, but the
    // error message is a double-quoted literal: a raw pattern like `\d+` would form
    // an invalid Go escape there, so it is escaped to stay a well-formed literal.
    let shown = go_escape(pattern);
    let mut chk = String::new();
    chk.push_str(&format!(
        "{i}matched, _ := regexp.MatchString(`{pattern}`, {access})\n"
    ));
    chk.push_str(&format!("{i}if !matched {{\n"));
    chk.push_str(&format!(
        "{i}{i}return fmt.Errorf(\"field '{name}' must match pattern '{shown}'\")\n"
    ));
    chk.push_str(&format!("{i}}}\n"));
    push_optional_guard(content, config, field, &chk);
}

/// Whether a record gets a `New<Record>` constructor: some keyed field has a default.
fn record_has_defaults(group: &CsilGroupExpression) -> bool {
    group
        .entries
        .iter()
        .any(|entry| entry.key.is_some() && entry_default_value(entry).is_some())
}

fn generate_constructors(
    input: &WasmGeneratorInput,
    config: &GoConfig,
    _warnings: &mut Vec<GeneratorWarning>,
    timestamp_helper_defined: bool,
) -> Result<Option<String>, i32> {
    // The constructor bodies are built first so the import block (and a possible
    // local timestamp must-parser) can be derived from what the typed defaults
    // actually reference, never carrying an unused import.
    let mut body = String::new();

    for rule in &input.csil_spec.rules {
        // A record rule reaches us as either `GroupDef` or a `TypeDef` wrapping a
        // `Group`; both produce a struct, so a default on either must be applied.
        let group = match &rule.rule_type {
            CsilRuleType::GroupDef(group) => Some(group),
            CsilRuleType::TypeDef(CsilTypeExpression::Group(group)) => Some(group),
            _ => None,
        };
        let Some(group) = group else { continue };
        if !record_has_defaults(group) {
            continue;
        }

        // A default arrives either as the `@default(...)` annotation or the
        // `.default(...)` control operator on the field's type; both feed the same
        // constructor assignment.
        let fields_with_defaults: Vec<_> = group
            .entries
            .iter()
            .filter_map(|entry| {
                let key = entry.key.as_ref()?;
                let value = entry_default_value(entry)?;
                Some((
                    key,
                    value,
                    &entry.value_type,
                    &entry.occurrence,
                    &entry.metadata,
                ))
            })
            .collect();

        if fields_with_defaults.is_empty() {
            continue;
        }

        // Generate godoc comment with default values listed
        body.push_str(&format!(
            "// New{} creates a {} with default values:\n",
            rule.name, rule.name
        ));
        for (key, value, _, _, _) in &fields_with_defaults {
            let field_name = go_json_name_from_key(key);
            let value_str = literal_value_to_go_string(value);
            body.push_str(&format!("//   - {field_name}: {value_str}\n"));
        }
        body.push_str(&format!("func New{}() *{} {{\n", rule.name, rule.name));
        body.push_str(&format!("{}return &{}{{\n", config.indent_style, rule.name));

        let pairs: Vec<(String, String)> = fields_with_defaults
            .iter()
            .map(|(key, value, value_type, occurrence, metadata)| {
                let field_name = go_field_name_from_key_with_metadata(key, metadata);
                let go_value = literal_value_to_go_value(value, value_type, occurrence, config);
                (field_name, go_value)
            })
            .collect();
        body.push_str(&render_go_composite_pairs(&pairs, 2));

        body.push_str(&format!("{}}}\n", config.indent_style));
        body.push_str("}\n\n");
    }

    if body.is_empty() {
        return Ok(None);
    }

    // The timestamp must-parser lives in the validation file when one is emitted; a
    // constructor with a timestamp default but no Validate() must carry its own copy
    // so the package still defines the symbol exactly once.
    let needs_ts_helper = body.contains("mustParseTimestamp(") && !timestamp_helper_defined;
    if needs_ts_helper {
        body.push_str(TIMESTAMP_HELPER_GO);
    }

    // A library-mapped decimal default constructs through `decimal.RequireFromString`
    // (and an optional one names `*decimal.Decimal`); only then is shopspring imported
    // here. The default CsilDecimal mapping resolves in-package, needing no import.
    let needs_shopspring = body.contains("decimal.");
    // The `time` package is named only when this file declares the timestamp helper
    // or constructs an optional `*time.Time` default; a bare must-parse call does not.
    let needs_time = needs_ts_helper || body.contains("time.Time");

    let mut content = String::new();
    content.push_str(&format!(
        "// Package {} contains generated constructor functions.\n",
        config.package_name
    ));
    content.push_str("//\n");
    content.push_str("// Code generated by csilgen; DO NOT EDIT.\n");
    content.push_str(&format!("package {}\n\n", config.package_name));

    if needs_time || needs_shopspring {
        content.push_str("import (\n");
        if needs_time {
            content.push_str(&format!("{}\"time\"\n", config.indent_style));
        }
        if needs_shopspring {
            if needs_time {
                content.push('\n');
            }
            content.push_str(&format!(
                "{}\"github.com/shopspring/decimal\"\n",
                config.indent_style
            ));
        }
        content.push_str(")\n\n");
    }

    content.push_str(&body);

    Ok(Some(content))
}

/// The default literal for a field, honoring both constraint systems: the
/// `@default(...)` annotation (carried in metadata) and the `.default(...)`
/// control operator (carried inline on the field's type). The annotation wins if
/// both are somehow present.
fn entry_default_value(entry: &CsilGroupEntry) -> Option<&CsilLiteralValue> {
    for metadata in &entry.metadata {
        if let CsilFieldMetadata::Constraint(CsilValidationConstraint::Custom { name, value }) =
            metadata
            && name == "default"
        {
            return Some(value);
        }
    }
    if let CsilTypeExpression::Constrained { constraints, .. } = &entry.value_type {
        for op in constraints {
            if let CsilControlOperator::Default(value) = op {
                return Some(value);
            }
        }
    }
    None
}

/// Reduce an operation output to its success type by dropping a top-level
/// `ServiceError` member of a `Res / ServiceError` union — that error half is the
/// Go `error` return, not part of the typed response. Without this the whole
/// union maps to the untyped `interface{}` fallback.
fn go_success_type(type_expr: &CsilTypeExpression) -> CsilTypeExpression {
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

/// Whether any type anywhere in the spec is the named builtin (e.g. `timestamp`
/// or `decimal`). Used to decide whether to import `time`, pull in shopspring, or
/// inject the `CsilDecimal` helper — none of which should appear when unused.
fn spec_uses_builtin(input: &WasmGeneratorInput, builtin: &str) -> bool {
    input
        .csil_spec
        .rules
        .iter()
        .any(|rule| match &rule.rule_type {
            CsilRuleType::GroupDef(group) => group
                .entries
                .iter()
                .any(|e| type_uses_builtin(&e.value_type, builtin)),
            CsilRuleType::TypeDef(type_expr) => type_uses_builtin(type_expr, builtin),
            CsilRuleType::ServiceDef(service) => service.operations.iter().any(|op| {
                type_uses_builtin(&op.input_type, builtin)
                    || type_uses_builtin(&op.output_type, builtin)
            }),
            _ => false,
        })
}

/// A push op (`-> Event`) carries a `null` input type. On a unary RPC there is
/// no request to send, so the request parameter is dropped rather than surfaced
/// as a meaningless `interface{}` the caller would have to pass `nil` for.
fn op_input_is_null(type_expr: &CsilTypeExpression) -> bool {
    matches!(type_expr, CsilTypeExpression::Builtin(name) if name == "null" || name == "nil")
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

/// The literal a choice arm carries, if any, stripping a trailing control-operator
/// wrapper first. CSIL's grammar attaches a control operator to the immediately
/// The scalar Go type backing a literal-only choice (an enum), or `None` when the
/// choice mixes non-literal members (a true union, which has no single scalar form).
/// Every literal kind is checked so a numeric or boolean enum maps to its matching Go
/// scalar, not just text. An empty choice is not an enum.
fn literal_choice_scalar_go(choices: &[CsilTypeExpression]) -> Option<&'static str> {
    let all = |pred: fn(&CsilLiteralValue) -> bool| {
        !choices.is_empty()
            && choices
                .iter()
                .all(|c| choice_arm_literal(c).is_some_and(pred))
    };
    if all(|v| matches!(v, CsilLiteralValue::Text(_))) {
        Some("string")
    } else if all(|v| matches!(v, CsilLiteralValue::Integer(_))) {
        Some("int64")
    } else if all(|v| matches!(v, CsilLiteralValue::Float(_))) {
        Some("float64")
    } else if all(|v| matches!(v, CsilLiteralValue::Bool(_))) {
        Some("bool")
    } else {
        None
    }
}

/// The CSIL builtin an enum's literals back, for aliasing the enum to a scalar in the
/// codec. `None` when the choice is not a uniform literal enum. The builtin names line
/// up with what `go_enc_value`/`go_dec_func`/`scalar_alias_go_type` already handle.
/// Routes the ENUM-vs-UNION split through the shared `classify_choice` (THE
/// normative contract: ALL-literal, any kind mix, is an enum) and only layers
/// this generator's own uniform-kind sub-classification on top.
fn enum_scalar_builtin(choices: &[CsilTypeExpression]) -> Option<String> {
    let ChoiceClass::Enum(literals) = classify_choice(choices) else {
        return None;
    };
    let kind = |v: &CsilLiteralValue| match v {
        CsilLiteralValue::Text(_) => Some("text"),
        CsilLiteralValue::Integer(_) => Some("int"),
        CsilLiteralValue::Float(_) => Some("float"),
        CsilLiteralValue::Bool(_) => Some("bool"),
        _ => None,
    };
    let first = kind(literals.first()?)?;
    literals
        .iter()
        .all(|lit| kind(lit) == Some(first))
        .then(|| first.to_string())
}

/// The CSIL builtin (and matching Go dynamic type, once boxed into the shared
/// `interface{}` a mixed-kind enum field is typed as — see `map_csil_type_to_go`'s
/// `Choice` case) backing ONE arm of a MIXED-kind all-literal choice. Kept separate
/// from `enum_scalar_builtin`'s `kind` closure, which additionally requires every
/// arm to share the SAME kind (that narrower, uniform-kind case aliases the whole
/// enum to a single Go scalar type instead — see `literal_choice_scalar_go`). `None`
/// for a literal kind this can't classify (bytes, or a `null`/array literal),
/// matching `enum_scalar_builtin`'s restriction to the same four kinds.
fn mixed_enum_literal_kind(lit: &CsilLiteralValue) -> Option<(&'static str, &'static str)> {
    match lit {
        CsilLiteralValue::Text(_) => Some(("text", "string")),
        CsilLiteralValue::Integer(_) => Some(("int", "int64")),
        CsilLiteralValue::Float(_) => Some(("float", "float64")),
        CsilLiteralValue::Bool(_) => Some(("bool", "bool")),
        _ => None,
    }
}

/// Whether every arm of a choice is a literal go's bare-wire mixed-enum renderer
/// (`go_mixed_enum_enc_expr`/`go_mixed_enum_dec_func`) can classify a Go dynamic
/// type for. Routes the ENUM-vs-UNION split through the shared `classify_choice`
/// (THE normative contract: ALL-literal, ANY kind mix — `"a" / 1` — is an enum,
/// matching `csilgen_common::choice`'s module docs), then layers this generator's
/// OWN narrower kind restriction on top via `mixed_enum_literal_kind` — text/int/
/// float/bool only. A choice classified `Enum` by the shared contract but mixing
/// in a bytes/null/array literal (not reachable from real CSIL source today: the
/// core parser only ever produces a `Literal` choice arm of those four kinds, plus
/// `.default null`, which `choice_arm_literal` also strips through) still falls
/// through to the tagged-sum union path here rather than the bare-wire enum path
/// — safe (never silently drops data), just not maximally compact for a kind
/// combination no pinned spec exercises. Mirrors the PHP generator's
/// `choice_is_enum`.
fn choice_all_literal(choices: &[CsilTypeExpression]) -> bool {
    let ChoiceClass::Enum(literals) = classify_choice(choices) else {
        return false;
    };
    literals
        .iter()
        .all(|lit| mixed_enum_literal_kind(lit).is_some())
}

/// Bare-wire encode for a MIXED-kind all-literal choice (`choice_all_literal`, where
/// `enum_scalar_builtin` returned `None` because the literal kinds aren't uniform):
/// the CBOR wire value is just the literal itself, so this only needs to know which
/// Go dynamic type is boxed inside the field's `interface{}` at encode time (a type
/// switch) and then checks membership in the declared literals of that kind, as
/// every other enum encode path does.
fn go_mixed_enum_enc_expr(choices: &[CsilTypeExpression], expr: &str, indent: usize) -> String {
    let mut kinds: Vec<&'static str> = Vec::new();
    let mut members: std::collections::HashMap<&'static str, Vec<String>> =
        std::collections::HashMap::new();
    for c in choices {
        let lit =
            choice_arm_literal(c).expect("choice_all_literal guarantees every arm is literal");
        let (kind, _) = mixed_enum_literal_kind(lit)
            .expect("choice_all_literal guarantees a classifiable literal kind");
        if !kinds.contains(&kind) {
            kinds.push(kind);
        }
        members
            .entry(kind)
            .or_default()
            .push(literal_value_to_go_string(lit));
    }
    let base = indent + 1;
    let tb = "\t".repeat(base);
    let mut body = format!("switch csilX := {expr}.(type) {{\n");
    for kind in &kinds {
        let (go_type, cbor_ctor) = match *kind {
            "text" => ("string", "cborText(csilX)"),
            "int" => ("int64", "cborInt(csilX)"),
            "float" => ("float64", "cborFloat(csilX)"),
            "bool" => ("bool", "cborBool(csilX)"),
            _ => unreachable!("mixed_enum_literal_kind only yields text/int/float/bool"),
        };
        let list = members[kind].join(", ");
        body.push_str(&format!(
            "{tb}case {go_type}:\n{tb}\treturn csilRtEncMember(csilX, {cbor_ctor}, {list})\n"
        ));
    }
    body.push_str(&format!("{tb}}}\n{tb}return {}", go_not_a_member(expr)));
    format!(
        "{}()",
        go_closure("func() (cborValue, error)", &[body], indent)
    )
}

/// Bare-wire decode for a MIXED-kind all-literal choice (`choice_all_literal`), the
/// decode inverse of `go_mixed_enum_enc_expr`. CBOR major types are mutually
/// exclusive, so each present literal kind's `cborAs*` accessor is tried in turn:
/// the one whose major type actually matches succeeds structurally (the others
/// return an error and are skipped), and its declared-member set is then checked —
/// parity with every other enum decode path in this generator (`go_enum_dec_func`),
/// which all reject a well-typed-but-undeclared value rather than accepting it
/// silently. The field's Go type is always `interface{}` (`map_csil_type_to_go`'s
/// `Choice` case), matching a named union's own `interface{}` marker type.
fn go_mixed_enum_dec_func(choices: &[CsilTypeExpression], indent: usize) -> String {
    let mut order: Vec<&'static str> = Vec::new();
    let mut groups: std::collections::HashMap<&'static str, Vec<&CsilLiteralValue>> =
        std::collections::HashMap::new();
    for c in choices {
        let lit =
            choice_arm_literal(c).expect("choice_all_literal guarantees every arm is literal");
        let (kind, _) = mixed_enum_literal_kind(lit)
            .expect("choice_all_literal guarantees a classifiable literal kind");
        let entry = groups.entry(kind).or_default();
        if entry.is_empty() {
            order.push(kind);
        }
        entry.push(lit);
    }
    let mut stmts: Vec<String> = Vec::new();
    for kind in &order {
        let lits = &groups[kind];
        let accessor = match *kind {
            "text" => "cborAsText",
            "int" => "cborAsI64",
            "float" => "cborAsF64",
            "bool" => "cborAsBool",
            _ => unreachable!("mixed_enum_literal_kind only yields text/int/float/bool"),
        };
        let membership = lits
            .iter()
            .map(|l| format!("csilInner == {}", literal_value_to_go_string(l)))
            .collect::<Vec<_>>()
            .join(" || ");
        stmts.push(go_if(
            &format!("csilInner, csilErr := {accessor}(csilV); csilErr == nil"),
            &[
                go_if(
                    &format!("!({membership})"),
                    &[
                        "return nil, fmt.Errorf(\"csil cbor: value %v is not a member of the declared enum\", csilInner)"
                            .to_string(),
                    ],
                    indent + 2,
                ),
                "return csilInner, nil".to_string(),
            ],
            indent + 1,
        ));
    }
    stmts.push(
        "return nil, fmt.Errorf(\"csil cbor: value has no matching declared enum literal kind\")"
            .to_string(),
    );
    go_closure("func(csilV cborValue) (interface{}, error)", &stmts, indent)
}

fn map_csil_type_to_go(
    type_expr: &CsilTypeExpression,
    occurrence: &Option<CsilOccurrence>,
    decimal_type: &str,
) -> String {
    let base_type = match type_expr {
        CsilTypeExpression::Builtin(name) => match name.as_str() {
            "int" => "int64",
            "uint" => "uint64",
            // Negative integer (CBOR major type 1); the codec routes `nint`
            // through the signed-integer path, so it shares int64.
            "nint" => "int64",
            "float" => "float64",
            // `tstr`/`bstr` are the CDDL spellings of `text`/`bytes`; the lexer
            // accepts both, so every generator maps the pair identically.
            "text" | "tstr" => "string",
            "bytes" | "bstr" => "[]byte",
            "bool" => "bool",
            "date" => "string",
            // CBOR tag 0, RFC3339, always UTC per the wire contract; time.Time is
            // kept in UTC so encode/decode round-trips the `Z` offset.
            "timestamp" | "cddl_time" => "time.Time",
            // CBOR tag 4 exact decimal; the concrete Go type depends on the
            // decimal_mapping option (generated CsilDecimal vs. shopspring).
            "decimal" => decimal_type,
            "nil" | "null" => "interface{}",
            _ => name,
        },
        CsilTypeExpression::Reference(name) => name,
        CsilTypeExpression::Array { element_type, .. } => {
            let element = map_csil_type_to_go(element_type, &None, decimal_type);
            return format!("[]{element}");
        }
        CsilTypeExpression::Map { key, value, .. } => {
            let key_type = map_csil_type_to_go(key, &None, decimal_type);
            let value_type = map_csil_type_to_go(value, &None, decimal_type);
            return format!("map[{key_type}]{value_type}");
        }
        // Go has no tuple type, so a fixed-shape array becomes an anonymous
        // struct rather than `[]interface{}`, preserving the per-position types.
        CsilTypeExpression::Tuple(group) => {
            return go_tuple_struct(&group.entries, decimal_type);
        }
        CsilTypeExpression::Literal(lit) => match lit {
            CsilLiteralValue::Integer(_) => "int64",
            CsilLiteralValue::Float(_) => "float64",
            CsilLiteralValue::Text(_) => "string",
            CsilLiteralValue::Bool(_) => "bool",
            CsilLiteralValue::Bytes(_) => "[]byte",
            CsilLiteralValue::Null => "interface{}",
            CsilLiteralValue::Array(_) => "interface{}",
        },
        CsilTypeExpression::Constrained { base_type, .. } => {
            // Unwrap constrained types and map the base type
            // Constraints like .size, .default, .regex are validation rules, not Go types
            return map_csil_type_to_go(base_type, occurrence, decimal_type);
        }
        // An enum (`ProjectStatus = "active" / "archived"`) is a closed set of scalar
        // literals: model it as its scalar Go type (`type ProjectStatus string`), which
        // round-trips through the codec, rather than `interface{}`, which the codec
        // cannot (de)serialize and which a constructor cannot assign a typed value to.
        CsilTypeExpression::Choice(choices) => {
            literal_choice_scalar_go(choices).unwrap_or("interface{}")
        }
        _ => "interface{}", // Fallback for complex types
    };

    // Handle occurrence
    match occurrence {
        Some(CsilOccurrence::Optional) => format!("*{base_type}"),
        _ => base_type.to_string(),
    }
}

/// Builds the anonymous Go struct that stands in for a CSIL tuple. Keeping it a
/// pure `entries -> String` mapping (instead of hoisting a named type) lets a
/// tuple slot in anywhere a type string is expected — top-level alias, struct
/// field, slice element, or map value — and stay type-safe. Keyed entries take
/// their key's name; positional ones fall back to `Field0`/`Field1`/….
/// The Go field name for tuple element `index` — its key's PascalCase, or the
/// positional `Field<index>` fallback (matching `go_tuple_struct`).
fn go_tuple_field_name(entry: &CsilGroupEntry, index: usize) -> String {
    match &entry.key {
        Some(key) => go_field_name_from_key(key),
        None => format!("Field{index}"),
    }
}

/// Encode a fixed-shape tuple (an anonymous Go struct) positionally into a CBOR
/// array via an inline func; an absent optional element (a nil pointer) is held in
/// place as null so the array length is fixed.
fn go_tuple_enc(
    group: &CsilGroupExpression,
    expr: &str,
    records: &std::collections::HashSet<String>,
    aliases: &std::collections::HashMap<String, CsilTypeExpression>,
    config: &GoConfig,
    indent: usize,
) -> String {
    let st = reflow_go_type(
        &go_tuple_struct(&group.entries, config.decimal_go_type()),
        indent,
    );
    let mut parts = Vec::with_capacity(group.entries.len());
    for (i, entry) in group.entries.iter().enumerate() {
        let field = go_tuple_field_name(entry, i);
        if matches!(entry.occurrence, Some(CsilOccurrence::Optional)) {
            let inner = go_enc_value(
                &entry.value_type,
                "csilDeref",
                records,
                aliases,
                config,
                indent + 2,
            )
            .value();
            let deref = go_closure(
                "func() cborValue",
                &[
                    go_if(
                        &format!("csilT.{field} == nil"),
                        &["return cborNull{}".to_string()],
                        indent + 2,
                    ),
                    format!("csilDeref := *csilT.{field}"),
                    format!("return {inner}"),
                ],
                indent + 1,
            );
            parts.push(format!("{deref}()"));
        } else {
            let inner = go_enc_value(
                &entry.value_type,
                &format!("csilT.{field}"),
                records,
                aliases,
                config,
                indent + 1,
            )
            .value();
            parts.push(inner);
        }
    }
    let f = go_closure(
        &format!("func(csilT {st}) cborValue"),
        &[format!("return cborArray{{{}}}", parts.join(", "))],
        indent,
    );
    format!("{f}({expr})")
}

/// Decode a fixed-shape tuple positionally from a CBOR array into the anonymous Go
/// struct; an optional element reads `null` as a nil pointer.
fn go_tuple_dec(
    group: &CsilGroupExpression,
    records: &std::collections::HashSet<String>,
    aliases: &std::collections::HashMap<String, CsilTypeExpression>,
    config: &GoConfig,
    indent: usize,
) -> String {
    // The struct type is spelled twice at different depths: in the signature
    // (fields one tab past the expression's line) and in `var` statements inside
    // the body (one tab deeper still).
    let one_line = go_tuple_struct(&group.entries, config.decimal_go_type());
    let st_sig = reflow_go_type(&one_line, indent);
    let st_body = reflow_go_type(&one_line, indent + 1);
    let n = group.entries.len();
    let mut stmts = vec![
        format!("var csilZero {st_body}"),
        "csilArr, csilOk := csilV.(cborArray)".to_string(),
        go_if(
            &format!("!csilOk || len(csilArr) != {n}"),
            &[format!(
                "return csilZero, fmt.Errorf(\"csil cbor: tuple expects {n} elements\")"
            )],
            indent + 1,
        ),
        format!("var csilOut {st_body}"),
    ];
    for (i, entry) in group.entries.iter().enumerate() {
        let field = go_tuple_field_name(entry, i);
        if matches!(entry.occurrence, Some(CsilOccurrence::Optional)) {
            let dec = go_dec_func(&entry.value_type, records, aliases, config, indent + 2);
            stmts.push(go_if(
                &format!("_, csilNull{i} := csilArr[{i}].(cborNull); !csilNull{i}"),
                &[
                    format!("csilV{i}, csilErr{i} := ({dec})(csilArr[{i}])"),
                    go_if(
                        &format!("csilErr{i} != nil"),
                        &[format!("return csilZero, csilErr{i}")],
                        indent + 2,
                    ),
                    format!("csilOut.{field} = &csilV{i}"),
                ],
                indent + 1,
            ));
        } else {
            let dec = go_dec_func(&entry.value_type, records, aliases, config, indent + 1);
            stmts.push(format!("csilV{i}, csilErr{i} := ({dec})(csilArr[{i}])"));
            stmts.push(go_if(
                &format!("csilErr{i} != nil"),
                &[format!("return csilZero, csilErr{i}")],
                indent + 1,
            ));
            stmts.push(format!("csilOut.{field} = csilV{i}"));
        }
    }
    stmts.push("return csilOut, nil".to_string());
    go_closure(
        &format!("func(csilV cborValue) ({st_sig}, error)"),
        &stmts,
        indent,
    )
}

fn go_tuple_struct(entries: &[CsilGroupEntry], decimal_type: &str) -> String {
    let fields: Vec<String> = entries
        .iter()
        .enumerate()
        .map(|(index, entry)| {
            let field_name = match &entry.key {
                Some(key) => go_field_name_from_key(key),
                None => format!("Field{index}"),
            };
            let field_type =
                map_csil_type_to_go(&entry.value_type, &entry.occurrence, decimal_type);
            format!("{field_name} {field_type}")
        })
        .collect();
    format!("struct {{ {} }}", fields.join("; "))
}

fn go_field_name_from_key(key: &CsilGroupKey) -> String {
    match key {
        CsilGroupKey::Bare(name) => {
            // Convert to PascalCase for Go public fields
            pascal_case(name)
        }
        CsilGroupKey::Literal(CsilLiteralValue::Text(name)) => pascal_case(name),
        _ => "Field".to_string(),
    }
}

fn go_field_name_from_key_with_metadata(
    key: &CsilGroupKey,
    metadata: &[CsilFieldMetadata],
) -> String {
    // Check for go_name custom metadata
    for meta in metadata {
        if let CsilFieldMetadata::Custom { name, parameters } = meta
            && name == "go_name"
            && let Some(param) = parameters.first()
            && let CsilLiteralValue::Text(go_name) = &param.value
        {
            return go_name.clone();
        }
    }

    // Fall back to default naming
    go_field_name_from_key(key)
}

fn get_go_type_override(metadata: &[CsilFieldMetadata]) -> Option<String> {
    for meta in metadata {
        if let CsilFieldMetadata::Custom { name, parameters } = meta
            && name == "go_type"
            && let Some(param) = parameters.first()
            && let CsilLiteralValue::Text(go_type) = &param.value
        {
            return Some(go_type.clone());
        }
    }
    None
}

fn go_json_name_from_key(key: &CsilGroupKey) -> String {
    match key {
        CsilGroupKey::Bare(name) => name.clone(),
        CsilGroupKey::Literal(CsilLiteralValue::Text(name)) => name.clone(),
        _ => "field".to_string(),
    }
}

fn go_method_name(name: &str) -> String {
    pascal_case(name)
}

/// Exported names the generated package declares for itself. A schema type with one
/// of these names would declare it twice, so it is renamed before generation. The
/// codec's own unexported names use the `csilRt` prefix instead, which no per-type
/// `csilEnc<Type>`/`csilDec<Type>` name can have.
/// Go's predeclared identifiers. The generator writes a rule name verbatim, and a
/// rule named `error` would shadow the built-in type every codec signature uses.
const GO_PREDECLARED: &[&str] = &[
    "any",
    "append",
    "bool",
    "byte",
    "cap",
    "clear",
    "close",
    "comparable",
    "complex",
    "complex128",
    "complex64",
    "copy",
    "delete",
    "error",
    "false",
    "float32",
    "float64",
    "imag",
    "int",
    "int16",
    "int32",
    "int64",
    "int8",
    "iota",
    "len",
    "make",
    "max",
    "min",
    "new",
    "nil",
    "panic",
    "print",
    "println",
    "real",
    "recover",
    "rune",
    "string",
    "true",
    "uint",
    "uint16",
    "uint32",
    "uint64",
    "uint8",
    "uintptr",
];

const RESERVED_GO_NAMES: &[&str] = &[
    "Transport",
    "WireReply",
    "CsilDecimal",
    "ParseCsilDecimal",
    "ResolveRPCReply",
    "RPCDecodeError",
    "RPCEncodeError",
    "RPCApplicationError",
];

/// Package-level identifiers the generated code declares in addition to each rule's
/// own type, mapped to the rule that owns them (`None` for names built from a
/// service). Each entry uses the predicate of the emitter that writes it, so a name
/// is reserved only where the package declares it: a record that is its own op's
/// request keeps its name, while a record named like the per-op helper of a scalar
/// boundary is renamed.
fn derived_go_names(
    input: &WasmGeneratorInput,
) -> Result<HashMap<String, Vec<Option<String>>>, i32> {
    let (want_client, want_server) = go_surfaces(input)?;
    let records = record_names(input);
    let aliases = codec_aliases(input);
    let unions: std::collections::HashSet<String> =
        union_defs(input).into_iter().map(|(n, _)| n).collect();
    let config = GoConfig::from_options(&input.config.options)?;
    let spec = &input.csil_spec;
    let mut names: HashMap<String, Vec<Option<String>>> = HashMap::new();
    let mut add = |name: String, owner: Option<String>| names.entry(name).or_default().push(owner);
    let mut service_name = |name: String| add(name, None);
    let pair = |stem: &str| [format!("Encode{stem}"), format!("Decode{stem}")];
    for rule in &spec.rules {
        let CsilRuleType::ServiceDef(service) = &rule.rule_type else {
            continue;
        };
        let base = go_service_base(spec, &rule.name);
        if want_client {
            service_name(format!("{base}Client"));
            service_name(format!("New{base}Client"));
        }
        for op in &service.operations {
            let stem = op_codec_stem(spec, &rule.name, op);
            if let Some(plan) = op_codec_plan(op, &records, &aliases, &unions) {
                if plan.request {
                    pair(&format!("{stem}Request"))
                        .into_iter()
                        .for_each(&mut service_name);
                }
                if plan.response {
                    pair(&format!("{stem}Response"))
                        .into_iter()
                        .for_each(&mut service_name);
                }
            }
            if let Some(arms) = op.rpc_reply_arms() {
                service_name(format!("Encode{stem}Reply"));
                for (i, arm) in arms.iter().enumerate().skip(1) {
                    if !is_record_ref(arm, &records) {
                        pair(&format!("{stem}Error{i}"))
                            .into_iter()
                            .for_each(&mut service_name);
                    }
                }
            }
        }
        if want_server {
            let ident = go_service_ident(&rule.name);
            if service.wire_id.is_some() {
                service_name(format!("{ident}ServiceWireID"));
            }
            for op in &service.operations {
                if op.wire_id.is_some() && service.wire_id.is_some() {
                    service_name(format!("{ident}Op{}WireID", go_method_name(&op.name)));
                }
            }
            if service_has_channel_ops(service) {
                service_name("Codec".to_string());
                service_name(format!("Route{ident}Channel"));
                if service.wire_id.is_some() {
                    service_name(format!("Route{ident}ChannelCompact"));
                }
                for op in &service.operations {
                    if !matches!(op.direction, CsilServiceDirection::Unidirectional) {
                        service_name(format!("Encode{ident}{}", go_method_name(&op.name)));
                    }
                }
            }
        }
    }
    for rule in &spec.rules {
        let mut owned = |name: String| add(name, Some(rule.name.clone()));
        match &rule.rule_type {
            CsilRuleType::TypeDef(CsilTypeExpression::Choice(arms))
            | CsilRuleType::TypeChoice(arms)
                if csilgen_common::is_text_enum(arms) =>
            {
                go_text_enum_constants(&rule.name, arms)
                    .into_iter()
                    .for_each(&mut owned);
                if csilgen_common::enum_numbers(arms).is_some() {
                    owned(format!("{}FromNumber", pascal_case(&rule.name)));
                }
            }
            CsilRuleType::GroupDef(group)
            | CsilRuleType::TypeDef(CsilTypeExpression::Group(group)) => {
                pair(&rule.name).into_iter().for_each(&mut owned);
                if config.generate_constructors && record_has_defaults(group) {
                    owned(format!("New{}", rule.name));
                }
            }
            _ if unions.contains(&rule.name) => pair(&rule.name).into_iter().for_each(owned),
            _ => {}
        }
    }
    Ok(names)
}

/// The identifiers a rule declares for itself: its type, plus the `Encode`/`Decode`
/// pair of a record or union. A name that is not a rule (a rename candidate) is
/// checked with the pair, so a candidate never lands on a derived codec name.
fn rule_go_idents(spec: &CsilSpecSerialized, name: &str) -> Vec<String> {
    let ident = pascal_case(name);
    let has_pair = match spec.rules.iter().find(|rule| rule.name == name) {
        None => true,
        Some(rule) => match &rule.rule_type {
            CsilRuleType::GroupDef(_) | CsilRuleType::TypeDef(CsilTypeExpression::Group(_)) => true,
            CsilRuleType::TypeDef(CsilTypeExpression::Choice(arms))
            | CsilRuleType::TypeChoice(arms) => !choice_all_literal(arms),
            _ => false,
        },
    };
    if has_pair {
        vec![format!("Encode{name}"), format!("Decode{name}"), ident]
    } else {
        vec![ident]
    }
}

fn is_go_ident(name: &str) -> bool {
    let mut chars = name.chars();
    chars
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

fn pascal_case(s: &str) -> String {
    s.split(&['_', '-'][..])
        .map(|word| {
            let mut chars = word.chars();
            match chars.next() {
                None => String::new(),
                Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
            }
        })
        .collect()
}

fn visibility_comment(metadata: &[CsilFieldMetadata]) -> Option<String> {
    match get_field_visibility(metadata) {
        CsilFieldVisibility::SendOnly => Some("// send-only".to_string()),
        CsilFieldVisibility::ReceiveOnly => Some("// receive-only".to_string()),
        _ => None,
    }
}

fn get_field_visibility(metadata: &[CsilFieldMetadata]) -> CsilFieldVisibility {
    for meta in metadata {
        if let CsilFieldMetadata::Visibility(vis) = meta {
            return vis.clone();
        }
    }
    CsilFieldVisibility::Bidirectional
}

fn get_field_description(metadata: &[CsilFieldMetadata]) -> Option<&str> {
    metadata.iter().find_map(|meta| {
        if let CsilFieldMetadata::Description(desc) = meta {
            Some(desc.as_str())
        } else {
            None
        }
    })
}

/// The `@depends-on(...)` boolean condition, surfaced as a Go-comment string on
/// the field. Go has no native conditional-presence facility, so — like the
/// simple `DependsOn` form — the dependency is documentation rather than enforced
/// code; rendering it keeps the intent visible to a reader of the generated type.
fn get_depends_comment(metadata: &[CsilFieldMetadata]) -> Option<String> {
    metadata
        .iter()
        .find_map(|meta| match meta {
            CsilFieldMetadata::DependsOnExpr(condition) => {
                Some(render_depends_condition(condition))
            }
            // The parser keeps the common `@depends-on(x = "y")` (and the bare
            // presence test `@depends-on(x)`) as the simple form, not the
            // expression form; rendering it here is what actually surfaces the
            // dependency the doc comment above promises to handle.
            CsilFieldMetadata::DependsOn { field, value } => Some(match value {
                Some(value) => {
                    format!("{field} == {}", literal_value_to_go_string(value))
                }
                None => field.clone(),
            }),
            _ => None,
        })
        // A rendered text value can carry a newline; since this lands in a `//`
        // line comment, an embedded break would push the remainder onto a second,
        // uncommented line and break the file. Keep the condition on one line.
        .map(|rendered| rendered.replace(['\n', '\r'], " "))
}

fn render_depends_condition(condition: &CsilDependsCondition) -> String {
    match condition {
        CsilDependsCondition::Compare { field, op, value } => match (op, value) {
            (Some(op), Some(value)) => format!(
                "{field} {} {}",
                depends_compare_op_str(op),
                literal_value_to_go_string(value)
            ),
            // A bare field (no operator/value) is a presence test.
            _ => field.clone(),
        },
        // `&` and `|` in the source map onto Go's `&&`/`||` so the rendered
        // comment reads like the boolean expression a Go author would write.
        CsilDependsCondition::All(conditions) => join_depends_conditions(conditions, "&&"),
        CsilDependsCondition::Any(conditions) => join_depends_conditions(conditions, "||"),
    }
}

fn join_depends_conditions(conditions: &[CsilDependsCondition], separator: &str) -> String {
    conditions
        .iter()
        .map(render_depends_condition)
        .collect::<Vec<_>>()
        .join(&format!(" {separator} "))
}

fn depends_compare_op_str(op: &CsilDependsCompareOp) -> &'static str {
    match op {
        CsilDependsCompareOp::Eq => "==",
        CsilDependsCompareOp::Ne => "!=",
        CsilDependsCompareOp::Lt => "<",
        CsilDependsCompareOp::Le => "<=",
        CsilDependsCompareOp::Gt => ">",
        CsilDependsCompareOp::Ge => ">=",
    }
}

fn literal_value_to_go_string(value: &CsilLiteralValue) -> String {
    match value {
        CsilLiteralValue::Integer(i) => i.to_string(),
        CsilLiteralValue::Float(f) => f.to_string(),
        CsilLiteralValue::Text(s) => format!("{s:?}"),
        CsilLiteralValue::Bool(b) => b.to_string(),
        CsilLiteralValue::Null => "nil".to_string(),
        CsilLiteralValue::Bytes(bytes) => {
            let values = bytes
                .iter()
                .map(|b| b.to_string())
                .collect::<Vec<_>>()
                .join(", ");
            format!("[]byte{{{values}}}")
        }
        CsilLiteralValue::Array(elements) => {
            let formatted: Vec<String> = elements.iter().map(literal_value_to_go_string).collect();
            format!("[]interface{{}}{{{}}}", formatted.join(", "))
        }
    }
}

fn go_literal_cbor_expr(value: &CsilLiteralValue) -> String {
    match value {
        CsilLiteralValue::Integer(i) if *i >= 0 => format!("cborUint({i})"),
        CsilLiteralValue::Integer(i) => format!("cborInt({i})"),
        CsilLiteralValue::Float(f) => format!("cborFloat({f})"),
        CsilLiteralValue::Text(s) => format!("cborText({s:?})"),
        CsilLiteralValue::Bool(b) => format!("cborBool({b})"),
        CsilLiteralValue::Null => "cborNull{}".to_string(),
        CsilLiteralValue::Bytes(bytes) => {
            let values = bytes
                .iter()
                .map(|b| b.to_string())
                .collect::<Vec<_>>()
                .join(", ");
            format!("cborBytes{{{values}}}")
        }
        CsilLiteralValue::Array(items) => {
            let values = items
                .iter()
                .map(go_literal_cbor_expr)
                .collect::<Vec<_>>()
                .join(", ");
            format!("cborArray{{{values}}}")
        }
    }
}

fn literal_value_to_go_value(
    value: &CsilLiteralValue,
    value_type: &CsilTypeExpression,
    occurrence: &Option<CsilOccurrence>,
    config: &GoConfig,
) -> String {
    let optional = matches!(occurrence, Some(CsilOccurrence::Optional));

    // A `decimal`/`timestamp` field is a typed Go value (CsilDecimal/shopspring's
    // Decimal/time.Time), never a Go string. A bare string literal assigned to such
    // a field would not compile, so the bound text is parsed into the typed value
    // via the same must-parsers the validation code uses.
    match ordered_field_kind(value_type) {
        OrderedKind::Decimal => {
            if let Some(text) = literal_as_decimal_text(value) {
                let lit = go_string_lit(&text);
                let expr = match config.decimal_mapping {
                    DecimalMapping::Csil => format!("mustParseCsilDecimal({lit})"),
                    DecimalMapping::Library => format!("decimal.RequireFromString({lit})"),
                };
                let go_type = config.decimal_go_type();
                return if optional {
                    format!("{}()", go_optional_default_closure(go_type, &expr))
                } else {
                    expr
                };
            }
        }
        OrderedKind::Timestamp => {
            if let Some(text) = literal_as_timestamp_text(value) {
                let expr = format!("mustParseTimestamp({})", go_string_lit(&text));
                return if optional {
                    format!("{}()", go_optional_default_closure("time.Time", &expr))
                } else {
                    expr
                };
            }
        }
        OrderedKind::Numeric => {}
    }

    let base_value = match value {
        CsilLiteralValue::Integer(i) => i.to_string(),
        CsilLiteralValue::Float(f) => f.to_string(),
        CsilLiteralValue::Text(s) => format!("\"{s}\""),
        CsilLiteralValue::Bool(b) => b.to_string(),
        CsilLiteralValue::Null => "nil".to_string(),
        CsilLiteralValue::Bytes(_) => "[]byte{}".to_string(),
        CsilLiteralValue::Array(elements) => {
            let formatted: Vec<String> = elements.iter().map(literal_value_to_go_string).collect();
            format!("[]interface{{}}{{{}}}", formatted.join(", "))
        }
    };

    // An optional field is a pointer, so its default is a `*T` to a typed temporary.
    // The temporary must be the field's exact Go type, not the literal's natural type:
    // a `uint` default literal is an integer but the field is `*uint64`, and an enum
    // default is text but the field is `*ProjectStatus`. The literal is wrapped in a
    // conversion to that type (`uint64(50)`, `ProjectStatus("active")`); the non-pointer
    // path above needs no conversion since an untyped constant assigns to any matching
    // kind.
    match occurrence {
        Some(CsilOccurrence::Optional) => {
            let go_type = map_csil_type_to_go(value_type, &None, config.decimal_go_type());
            let lit = match value {
                CsilLiteralValue::Integer(i) => i.to_string(),
                CsilLiteralValue::Float(f) => f.to_string(),
                CsilLiteralValue::Text(s) => go_string_lit(s),
                CsilLiteralValue::Bool(b) => b.to_string(),
                _ => return "nil".to_string(),
            };
            format!(
                "{}()",
                go_optional_default_closure(&go_type, &format!("{go_type}({lit})"))
            )
        }
        _ => base_value,
    }
}

/// The `func() *T { v := …; return &v }` literal an optional default constructs
/// through, split per gofmt's budget for the rare oversized default expression.
/// Constructor pairs sit two tabs deep, which fixes the literal's indent.
fn go_optional_default_closure(go_type: &str, expr: &str) -> String {
    go_closure(
        &format!("func() *{go_type}"),
        &[format!("v := {expr}"), "return &v".to_string()],
        2,
    )
}

fn estimate_memory_usage() -> usize {
    // Simple memory usage estimate
    4096 // 4KB estimate
}

fn serialize_and_return_ptr<T: serde::Serialize>(data: &T) -> *mut u8 {
    let serialized = match serde_json::to_string(data) {
        Ok(json) => json,
        Err(_) => return std::ptr::null_mut(),
    };

    let bytes = serialized.as_bytes();
    let ptr = allocate(bytes.len() + 4);
    if ptr.is_null() {
        return std::ptr::null_mut();
    }

    unsafe {
        let len = bytes.len() as u32;
        std::ptr::write(ptr as *mut u32, len);
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), ptr.add(4), bytes.len());
    }

    ptr
}

fn create_error_result(error_code: i32) -> *mut u8 {
    let error_output = WasmGeneratorOutput {
        files: vec![],
        warnings: vec![GeneratorWarning {
            level: WarningLevel::Warning,
            message: format!("Generator failed with error code: {error_code}"),
            location: None,
            suggestion: None,
        }],
        stats: GenerationStats::default(),
    };

    serialize_and_return_ptr(&error_output)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decoder_checks_declared_lengths_before_conversion_or_allocation() {
        assert_eq!(
            CODEC_RUNTIME_GO
                .matches("if arg > uint64(len(b)-*pos) {")
                .count(),
            4
        );
        assert!(CODEC_RUNTIME_GO.contains("array length exceeds remaining input"));
        assert_eq!(
            CODEC_RUNTIME_GO
                .matches("reserve = csilCborPreallocLimit")
                .count(),
            2
        );
        assert!(!CODEC_RUNTIME_GO.contains("make(cborArray, 0, n)"));
        assert!(!CODEC_RUNTIME_GO.contains("make(cborMap, 0, n)"));
        assert!(CODEC_RUNTIME_GO.contains("map length exceeds remaining input"));
        assert!(CODEC_RUNTIME_GO.contains("if depth > 64"));
        assert!(CODEC_RUNTIME_GO.contains("if !utf8.Valid("));
    }
    use csilgen_common::{
        CsilPosition, CsilRule, CsilServiceDefinition, CsilServiceOperation, CsilSpecSerialized,
        GeneratorConfig,
    };
    use std::collections::HashMap;

    #[test]
    fn test_pascal_case() {
        assert_eq!(pascal_case("user_name"), "UserName");
        assert_eq!(pascal_case("api-key"), "ApiKey");
        assert_eq!(pascal_case("simple"), "Simple");
        assert_eq!(pascal_case("openbao_installed"), "OpenbaoInstalled");
        assert_eq!(pascal_case("dns_zones_created"), "DnsZonesCreated");
        assert_eq!(pascal_case("k8s_installed"), "K8sInstalled");
    }

    #[test]
    fn test_go_package_ident() {
        // Bare identifiers pass through unchanged.
        assert_eq!(go_package_ident("corndogsapi"), "corndogsapi");
        assert_eq!(go_package_ident("echoclient"), "echoclient");
        // A full module path collapses to its sanitized last segment.
        assert_eq!(
            go_package_ident("github.com/CatalystCommunity/corndogs/gen/corndogsapi"),
            "corndogsapi"
        );
        // Mixed case and disallowed characters are stripped to a legal identifier.
        assert_eq!(
            go_package_ident("github.com/org/Corn-Dogs.API"),
            "corndogsapi"
        );
        // A leading digit is illegal to start a Go identifier, so it is prefixed.
        assert_eq!(go_package_ident("github.com/org/2fa"), "_2fa");
        // A segment with nothing legal left falls back rather than emitting `package `.
        assert_eq!(go_package_ident("github.com/org/---"), "api");
        assert_eq!(go_package_ident(""), "api");
    }

    #[test]
    fn test_go_type_mapping() {
        assert_eq!(
            map_csil_type_to_go(
                &CsilTypeExpression::Builtin("text".to_string()),
                &None,
                "CsilDecimal"
            ),
            "string"
        );
        assert_eq!(
            map_csil_type_to_go(
                &CsilTypeExpression::Builtin("int".to_string()),
                &None,
                "CsilDecimal"
            ),
            "int64"
        );
        assert_eq!(
            map_csil_type_to_go(
                &CsilTypeExpression::Reference("User".to_string()),
                &None,
                "CsilDecimal"
            ),
            "User"
        );
        // The CDDL aliases `tstr`/`bstr` map identically to `text`/`bytes`,
        // matching the rust and python generators.
        assert_eq!(
            map_csil_type_to_go(
                &CsilTypeExpression::Builtin("tstr".to_string()),
                &None,
                "CsilDecimal"
            ),
            "string"
        );
        assert_eq!(
            map_csil_type_to_go(
                &CsilTypeExpression::Builtin("bstr".to_string()),
                &None,
                "CsilDecimal"
            ),
            "[]byte"
        );
        assert_eq!(
            map_csil_type_to_go(
                &CsilTypeExpression::Builtin("bytes".to_string()),
                &None,
                "CsilDecimal"
            ),
            "[]byte"
        );
    }

    #[test]
    fn test_timestamp_and_decimal_type_mapping() {
        assert_eq!(
            map_csil_type_to_go(
                &CsilTypeExpression::Builtin("timestamp".to_string()),
                &None,
                "CsilDecimal"
            ),
            "time.Time"
        );
        // The decimal Go type is whatever the active mapping passes through.
        assert_eq!(
            map_csil_type_to_go(
                &CsilTypeExpression::Builtin("decimal".to_string()),
                &None,
                "CsilDecimal"
            ),
            "CsilDecimal"
        );
        assert_eq!(
            map_csil_type_to_go(
                &CsilTypeExpression::Builtin("decimal".to_string()),
                &None,
                "decimal.Decimal"
            ),
            "decimal.Decimal"
        );
    }

    #[test]
    fn test_optional_types() {
        let optional = Some(CsilOccurrence::Optional);
        assert_eq!(
            map_csil_type_to_go(
                &CsilTypeExpression::Builtin("text".to_string()),
                &optional,
                "CsilDecimal"
            ),
            "*string"
        );
    }

    #[test]
    fn enum_maps_to_named_scalar_not_interface() {
        let choices = vec![
            CsilTypeExpression::Literal(CsilLiteralValue::Text("active".to_string())),
            CsilTypeExpression::Literal(CsilLiteralValue::Text("archived".to_string())),
        ];
        // A text-literal enum is a named string the codec can round-trip, not the
        // uncompilable `interface{}` it used to collapse to.
        assert_eq!(
            map_csil_type_to_go(
                &CsilTypeExpression::Choice(choices.clone()),
                &None,
                "CsilDecimal"
            ),
            "string"
        );
        assert_eq!(enum_scalar_builtin(&choices), Some("text".to_string()));
        // A mixed (non-literal) union has no scalar form and stays a union.
        let union = vec![
            CsilTypeExpression::Reference("A".to_string()),
            CsilTypeExpression::Reference("B".to_string()),
        ];
        assert_eq!(literal_choice_scalar_go(&union), None);
    }

    #[test]
    fn alias_decoder_converts_to_named_type() {
        use std::collections::{HashMap, HashSet};
        let config = GoConfig::from_options(&HashMap::new()).unwrap();
        let records = HashSet::new();
        let mut aliases = HashMap::new();
        aliases.insert(
            "MemberID".to_string(),
            CsilTypeExpression::Builtin("text".to_string()),
        );
        // A named scalar alias decodes the underlying primitive then converts to the
        // named type, so `cborDecArray` infers `[]MemberID` rather than `[]string`.
        let dec = go_dec_func(
            &CsilTypeExpression::Reference("MemberID".to_string()),
            &records,
            &aliases,
            &config,
            2,
        );
        assert!(
            dec.contains("MemberID(csilInner)"),
            "decoder must convert to the named type, got {dec}"
        );
    }

    #[test]
    fn optional_default_pointer_uses_field_type() {
        use std::collections::HashMap;
        let config = GoConfig::from_options(&HashMap::new()).unwrap();
        // A `uint` optional default is a `*uint64`, never the literal's natural `*int64`.
        let uint_default = literal_value_to_go_value(
            &CsilLiteralValue::Integer(50),
            &CsilTypeExpression::Builtin("uint".to_string()),
            &Some(CsilOccurrence::Optional),
            &config,
        );
        assert!(
            uint_default.contains("*uint64") && uint_default.contains("uint64(50)"),
            "got {uint_default}"
        );
        // An enum optional default points at the named enum type, not `*string`.
        let enum_default = literal_value_to_go_value(
            &CsilLiteralValue::Text("active".to_string()),
            &CsilTypeExpression::Reference("ProjectStatus".to_string()),
            &Some(CsilOccurrence::Optional),
            &config,
        );
        assert!(
            enum_default.contains("*ProjectStatus")
                && enum_default.contains("ProjectStatus(\"active\")"),
            "got {enum_default}"
        );
    }

    fn input_with_service(name: &str, ops: Vec<CsilServiceOperation>) -> WasmGeneratorInput {
        WasmGeneratorInput {
            csil_spec: CsilSpecSerialized {
                rules: vec![CsilRule {
                    name: name.to_string(),
                    rule_type: CsilRuleType::ServiceDef(CsilServiceDefinition {
                        operations: ops,
                        wire_id: None,
                    }),
                    position: CsilPosition {
                        line: 1,
                        column: 1,
                        offset: 0,
                    },
                    doc_comments: Vec::new(),
                }],
                source_content: None,
                service_count: 1,
                fields_with_metadata_count: 0,
                declared_names: Default::default(),
            },
            config: GeneratorConfig {
                target: "go".to_string(),
                output_dir: "/tmp".to_string(),
                options: HashMap::new(),
            },
            generator_metadata: GeneratorMetadata {
                name: "go".to_string(),
                version: "1.0.0".to_string(),
                description: String::new(),
                target: "go".to_string(),
                capabilities: vec![],
                author: None,
                homepage: None,
            },
        }
    }

    fn make_op(
        name: &str,
        input: &str,
        output: &str,
        direction: CsilServiceDirection,
    ) -> CsilServiceOperation {
        CsilServiceOperation {
            name: name.to_string(),
            input_type: CsilTypeExpression::Reference(input.to_string()),
            output_type: CsilTypeExpression::Reference(output.to_string()),
            direction,
            position: CsilPosition {
                line: 1,
                column: 1,
                offset: 0,
            },
            doc_comments: Vec::new(),
            wire_id: None,
        }
    }

    #[test]
    fn bidirectional_op_emits_inbound_method_router_and_outbound_encoder() {
        let input = input_with_service(
            "Match",
            vec![
                make_op(
                    "list-events",
                    "User",
                    "User",
                    CsilServiceDirection::Unidirectional,
                ),
                make_op("play", "User", "User", CsilServiceDirection::Bidirectional),
            ],
        );
        let config = GoConfig::from_options(&input.config.options).unwrap();
        let services = super::generate_services(&input, &config, &mut Vec::new())
            .unwrap()
            .expect("services emitted");

        // Codec interface emitted once.
        assert!(services.contains("type Codec interface"));

        // Unidirectional stays request/response.
        assert!(services.contains("ListEvents(ctx context.Context, req User) (User, error)"));
        // Bidirectional is a fire-and-forget inbound (no Send/Recv stream).
        assert!(services.contains("Play(ctx context.Context, msg User) error"));
        // The old Stream interface MUST NOT be emitted.
        assert!(!services.contains("PlayStream interface"));
        assert!(!services.contains("Send(User) error"));
        assert!(!services.contains("Recv() (User, error)"));

        // Router dispatches by the verbatim CSIL operation name, not the Go method.
        assert!(services.contains("func RouteMatchChannel(handlers Match, ctx context.Context, codec Codec, method string, data []byte) error"));
        assert!(services.contains("case \"play\":"));
        assert!(services.contains("return handlers.Play(ctx, msg)"));

        // Outbound encoder for the bidi op returns the verbatim wire event name.
        assert!(
            services
                .contains("func EncodeMatchPlay(codec Codec, msg User) (string, []byte, error)")
        );
        assert!(services.contains("return \"play\", data, nil"));
    }

    #[test]
    fn reverse_op_emits_only_outbound_encoder_no_inbound_method_or_on_callback() {
        let input = input_with_service(
            "Callbacks",
            vec![make_op(
                "notify",
                "User",
                "User",
                CsilServiceDirection::Reverse,
            )],
        );
        let config = GoConfig::from_options(&input.config.options).unwrap();
        let services = super::generate_services(&input, &config, &mut Vec::new())
            .unwrap()
            .expect("services emitted");

        // Reverse has no server-side inbound method or On<M> callback.
        assert!(!services.contains("Notify(ctx context.Context"));
        assert!(!services.contains("OnNotify"));

        // Router exists but has no Notify case (no inbound to dispatch).
        let router_start = services.find("func RouteCallbacksChannel").unwrap();
        let router_block = &services[router_start..];
        assert!(!router_block.contains("case \"notify\":"));

        // The server-pushed encoder is present.
        assert!(
            services.contains(
                "func EncodeCallbacksNotify(codec Codec, msg User) (string, []byte, error)"
            )
        );
    }

    #[test]
    fn unary_only_service_skips_codec_and_router() {
        let input = input_with_service(
            "Auth",
            vec![make_op(
                "login",
                "User",
                "User",
                CsilServiceDirection::Unidirectional,
            )],
        );
        let config = GoConfig::from_options(&input.config.options).unwrap();
        let services = super::generate_services(&input, &config, &mut Vec::new())
            .unwrap()
            .expect("services emitted");

        assert!(!services.contains("type Codec interface"));
        assert!(!services.contains("RouteAuthChannel"));
        assert!(!services.contains("EncodeAuthLogin"));
        // "fmt" should not be imported when no router exists.
        assert!(!services.contains("\"fmt\""));
    }

    fn unary_union_op(name: &str) -> CsilServiceOperation {
        CsilServiceOperation {
            name: name.to_string(),
            input_type: CsilTypeExpression::Reference("SubmitTaskRequest".to_string()),
            output_type: CsilTypeExpression::Choice(vec![
                CsilTypeExpression::Reference("SubmitTaskResponse".to_string()),
                CsilTypeExpression::Reference("ServiceError".to_string()),
            ]),
            direction: CsilServiceDirection::Unidirectional,
            position: CsilPosition {
                line: 1,
                column: 1,
                offset: 0,
            },
            doc_comments: Vec::new(),
            wire_id: None,
        }
    }

    #[test]
    fn types_drop_cbor_tags_codec_keys_by_csil_field_name() {
        // The reflection/derive payload path is gone: types carry only json/yaml
        // tags, and the generated codec — not a `cbor:` struct tag — keys the wire
        // by the CSIL field name verbatim.
        let input = group_input(
            "Task",
            vec![
                bare_entry(
                    "current_state",
                    CsilTypeExpression::Builtin("text".to_string()),
                ),
                CsilGroupEntry {
                    key: Some(CsilGroupKey::Bare("note".to_string())),
                    value_type: CsilTypeExpression::Builtin("text".to_string()),
                    occurrence: Some(CsilOccurrence::Optional),
                    metadata: vec![],
                    doc_comments: Vec::new(),
                },
            ],
            HashMap::new(),
        );
        let config = GoConfig::from_options(&input.config.options).unwrap();
        let types = super::generate_types(&input, &config, &mut Vec::new())
            .unwrap()
            .expect("types emitted");
        assert!(types.contains("`json:\"current_state\" yaml:\"current_state\"`"));
        assert!(!types.contains("cbor:"));

        let codec = super::generate_codec(&input, &config).expect("codec emitted");
        // The codec keys the map by the CSIL field name verbatim.
        assert!(codec.contains("cborText(\"current_state\")"));
        assert!(codec.contains("cborText(\"note\")"));
        // No third-party CBOR library is referenced anywhere in the codec.
        assert!(!codec.contains("fxamacker"));
    }

    #[test]
    fn typed_response_strips_service_error() {
        let input = input_with_service("CorndogsService", vec![unary_union_op("SubmitTask")]);
        let config = GoConfig::from_options(&input.config.options).unwrap();
        let services = super::generate_services(&input, &config, &mut Vec::new())
            .unwrap()
            .expect("services emitted");
        assert!(services.contains(
            "SubmitTask(ctx context.Context, req SubmitTaskRequest) (SubmitTaskResponse, error)"
        ));
        assert!(!services.contains("interface{}"));
    }

    /// A corndogs-shaped spec: a `Task` record (text/bytes/optional-int/map/list),
    /// `SubmitTaskRequest`, a `ServiceError`, and `CorndogsService` with one unary
    /// `submit-task: SubmitTaskRequest -> Task / ServiceError`.
    fn corndogs_input(target: &str) -> WasmGeneratorInput {
        let text = || CsilTypeExpression::Builtin("text".to_string());
        let group_rule = |name: &str, entries: Vec<CsilGroupEntry>| CsilRule {
            name: name.to_string(),
            rule_type: CsilRuleType::GroupDef(CsilGroupExpression {
                compact: false,
                entries,
            }),
            position: CsilPosition {
                line: 1,
                column: 1,
                offset: 0,
            },
            doc_comments: Vec::new(),
        };
        let optional_int = CsilGroupEntry {
            key: Some(CsilGroupKey::Bare("priority".to_string())),
            value_type: CsilTypeExpression::Builtin("int".to_string()),
            occurrence: Some(CsilOccurrence::Optional),
            metadata: vec![],
            doc_comments: Vec::new(),
        };
        let task = group_rule(
            "Task",
            vec![
                bare_entry("uuid", text()),
                bare_entry("current_state", text()),
                bare_entry("payload", CsilTypeExpression::Builtin("bytes".to_string())),
                optional_int,
                bare_entry(
                    "labels",
                    CsilTypeExpression::Map {
                        key: Box::new(text()),
                        value: Box::new(CsilTypeExpression::Builtin("int".to_string())),
                        occurrence: None,
                    },
                ),
                bare_entry(
                    "tags",
                    CsilTypeExpression::Array {
                        element_type: Box::new(text()),
                        occurrence: None,
                    },
                ),
                // Fields typed as named map ALIASES — the regression: their codec
                // must walk the underlying map, not stub it to null. One map-of-int
                // and one map-of-record.
                bare_entry(
                    "queue_counts",
                    CsilTypeExpression::Reference("StringInt64Map".to_string()),
                ),
                bare_entry(
                    "state_counts",
                    CsilTypeExpression::Reference("QueueAndStateCountsMap".to_string()),
                ),
            ],
        );
        let counts = group_rule(
            "QueueAndStateCounts",
            vec![bare_entry(
                "count",
                CsilTypeExpression::Builtin("int".to_string()),
            )],
        );
        // Named map aliases (`X = {* text => …}`) parse to a TypeDef carrying a Map.
        let alias = |name: &str, value: CsilTypeExpression| CsilRule {
            name: name.to_string(),
            rule_type: CsilRuleType::TypeDef(CsilTypeExpression::Map {
                key: Box::new(text()),
                value: Box::new(value),
                occurrence: None,
            }),
            position: CsilPosition {
                line: 1,
                column: 1,
                offset: 0,
            },
            doc_comments: Vec::new(),
        };
        let str_int_map = alias(
            "StringInt64Map",
            CsilTypeExpression::Builtin("int".to_string()),
        );
        let state_map = alias(
            "QueueAndStateCountsMap",
            CsilTypeExpression::Reference("QueueAndStateCounts".to_string()),
        );
        let req = group_rule(
            "SubmitTaskRequest",
            vec![
                bare_entry("task", CsilTypeExpression::Reference("Task".to_string())),
                bare_entry("queue", text()),
            ],
        );
        let err = group_rule(
            "ServiceError",
            vec![
                bare_entry("code", CsilTypeExpression::Builtin("int".to_string())),
                bare_entry("message", text()),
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
                    position: CsilPosition {
                        line: 1,
                        column: 1,
                        offset: 0,
                    },
                    doc_comments: Vec::new(),
                    wire_id: None,
                }],
                wire_id: None,
            }),
            position: CsilPosition {
                line: 1,
                column: 1,
                offset: 0,
            },
            doc_comments: Vec::new(),
        };
        WasmGeneratorInput {
            csil_spec: CsilSpecSerialized {
                rules: vec![str_int_map, state_map, counts, task, req, err, svc],
                source_content: None,
                service_count: 1,
                fields_with_metadata_count: 0,
                declared_names: Default::default(),
            },
            config: GeneratorConfig {
                target: target.to_string(),
                output_dir: "/tmp".to_string(),
                options: HashMap::new(),
            },
            generator_metadata: GeneratorMetadata {
                name: "go".to_string(),
                version: "1.0.0".to_string(),
                description: String::new(),
                target: "go".to_string(),
                capabilities: vec![],
                author: None,
                homepage: None,
            },
        }
    }

    #[test]
    fn go_client_target_emits_typed_client() {
        let output = super::process_generation(corndogs_input("go-client")).expect("generation ok");
        let client = output
            .files
            .iter()
            .find(|f| f.path == "client.gen.go")
            .expect("client.gen.go emitted");
        assert!(client.content.contains("type Transport interface"));
        // The transport is a dumb byte seam now: bytes in, bytes out.
        assert!(client.content.contains(
            "Call(ctx context.Context, service string, op string, req []byte) ([]byte, error)"
        ));
        // Client errors are the shared `RPC*Error` types in codec.gen.go.
        assert!(!client.content.contains("ClientError"));
        assert!(
            client
                .content
                .contains("func NewCorndogsClient(transport Transport) *CorndogsClient")
        );
        // Typed seam: a SubmitTaskRequest in, a Task out, codec called internally.
        assert!(client.content.contains(
            "func (c *CorndogsClient) SubmitTask(ctx context.Context, req SubmitTaskRequest) (Task, error)"
        ));
        // `submit-task` declares a `ServiceError` arm, so it rides the variant seam.
        assert!(client.content.contains(
            "CallReply(ctx context.Context, service string, op string, req []byte) (WireReply, error)"
        ));
        // The request is encoded before the transport call; a failure returns early.
        assert!(
            client
                .content
                .contains("csilReq, csilErr := EncodeSubmitTaskRequest(req)\n\tif csilErr != nil {\n\t\treturn csilZero, &RPCEncodeError{csilErr}\n\t}\n")
        );
        assert!(client.content.contains(
            "csilReply, csilErr := c.transport.CallReply(ctx, \"CorndogsService\", \"submit-task\", csilReq)"
        ));
        assert!(client.content.contains(
            "csilResp, csilErr := ResolveRPCReply(\"CorndogsService\", \"submit-task\", csilReply.Variant, csilReply.Payload)"
        ));
        assert!(
            client
                .content
                .contains("value, err := DecodeTask(csilResp)")
        );
        // The codec ships alongside the client.
        assert!(output.files.iter().any(|f| f.path == "codec.gen.go"));
        // Server interface must not be emitted for the client target.
        assert!(!output.files.iter().any(|f| f.path == "services.gen.go"));
    }

    #[test]
    fn codec_emitted_with_typed_client() {
        let output = super::process_generation(corndogs_input("go-client")).expect("generation ok");
        let codec = output
            .files
            .iter()
            .find(|f| f.path == "codec.gen.go")
            .expect("codec.gen.go emitted");
        // Public byte wrappers and the internal canonical-map encoder are present.
        assert!(
            codec
                .content
                .contains("func EncodeSubmitTaskRequest(csilV SubmitTaskRequest) ([]byte, error)")
        );
        assert!(
            codec
                .content
                .contains("func DecodeTask(csilData []byte) (Task, error)")
        );
        assert!(
            codec
                .content
                .contains("func csilEncTask(csilV Task, csilDepth int) (cborValue, error)")
        );
        // bytes -> CBOR byte string (major type 2), via the runtime's cborBytes.
        assert!(
            codec
                .content
                .contains("cborText(\"payload\"), cborBytes(csilV.Payload)")
        );
        // A nested record reference recurses into its codec.
        assert!(
            codec
                .content
                .contains("csilE.val(csilEncTask(csilV.Task, csilDepth+1))")
        );
        // Optional int is a pointer: guarded on encode, deref'd into the map.
        assert!(codec.content.contains("if csilV.Priority != nil"));
        assert!(codec.content.contains("cborInt((*csilV.Priority))"));
        // Keys are laid down in canonical (encoded-key) order: within Task the len-4
        // keys `tags`/`uuid` precede longer keys, and `current_state` (len 13) is last;
        // `tags` < `uuid` on content.
        let enc_start = codec.content.find("func csilEncTask").unwrap();
        let enc = &codec.content[enc_start..];
        let pos_tags = enc.find("\"tags\"").unwrap();
        let pos_uuid = enc.find("\"uuid\"").unwrap();
        let pos_state = enc.find("\"current_state\"").unwrap();
        assert!(
            pos_tags < pos_uuid && pos_uuid < pos_state,
            "fields not in canonical key order"
        );
    }

    #[test]
    fn go_server_alias_and_typesonly() {
        let mut input = input_with_service("CorndogsService", vec![unary_union_op("SubmitTask")]);
        input.config.target = "go-server".to_string();
        let output = super::process_generation(input).expect("generation ok");
        assert!(output.files.iter().any(|f| f.path == "services.gen.go"));
        assert!(!output.files.iter().any(|f| f.path == "client.gen.go"));

        let mut input = input_with_service("CorndogsService", vec![unary_union_op("SubmitTask")]);
        input.config.target = "go-typesonly".to_string();
        let output = super::process_generation(input).expect("generation ok");
        // This spec has no type rules, so the service surface is simply absent.
        assert!(!output.files.iter().any(|f| f.path == "services.gen.go"));
        assert!(!output.files.iter().any(|f| f.path == "client.gen.go"));
    }

    #[test]
    fn unknown_go_subtarget_errors() {
        let mut input = input_with_service("CorndogsService", vec![unary_union_op("SubmitTask")]);
        input.config.target = "go-bogus".to_string();
        assert!(super::process_generation(input).is_err());
    }

    fn group_input(
        type_name: &str,
        entries: Vec<CsilGroupEntry>,
        options: HashMap<String, serde_json::Value>,
    ) -> WasmGeneratorInput {
        WasmGeneratorInput {
            csil_spec: CsilSpecSerialized {
                rules: vec![CsilRule {
                    name: type_name.to_string(),
                    rule_type: CsilRuleType::GroupDef(csilgen_common::CsilGroupExpression {
                        compact: false,
                        entries,
                    }),
                    position: CsilPosition {
                        line: 1,
                        column: 1,
                        offset: 0,
                    },
                    doc_comments: Vec::new(),
                }],
                source_content: None,
                service_count: 0,
                fields_with_metadata_count: 0,
                declared_names: Default::default(),
            },
            config: GeneratorConfig {
                target: "go".to_string(),
                output_dir: "/tmp".to_string(),
                options,
            },
            generator_metadata: GeneratorMetadata {
                name: "go".to_string(),
                version: "1.0.0".to_string(),
                description: String::new(),
                target: "go".to_string(),
                capabilities: vec![],
                author: None,
                homepage: None,
            },
        }
    }

    fn string_opts(pairs: &[(&str, &str)]) -> HashMap<String, serde_json::Value> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), serde_json::Value::String(v.to_string())))
            .collect()
    }

    fn bare_entry(name: &str, value_type: CsilTypeExpression) -> CsilGroupEntry {
        CsilGroupEntry {
            key: Some(CsilGroupKey::Bare(name.to_string())),
            value_type,
            occurrence: None,
            metadata: vec![],
            doc_comments: Vec::new(),
        }
    }

    fn constrained_entry(
        name: &str,
        base: &str,
        constraints: Vec<CsilControlOperator>,
    ) -> CsilGroupEntry {
        bare_entry(
            name,
            CsilTypeExpression::Constrained {
                base_type: Box::new(CsilTypeExpression::Builtin(base.to_string())),
                constraints,
            },
        )
    }

    fn optional_entry(name: &str, value_type: CsilTypeExpression) -> CsilGroupEntry {
        CsilGroupEntry {
            key: Some(CsilGroupKey::Bare(name.to_string())),
            value_type,
            occurrence: Some(csilgen_common::CsilOccurrence::Optional),
            metadata: vec![],
            doc_comments: Vec::new(),
        }
    }

    /// An optional `bytes` field carries three distinct states — absent,
    /// present-and-empty, present-and-non-empty — and the codec must decide presence by
    /// whether the value is set, never by whether it is non-empty (cbor-wire-contract.md
    /// "Optional fields"). A `len(...) > 0` or truthiness guard would collapse
    /// present-empty into absent and silently lose a caller's "replace this with nothing".
    #[test]
    fn optional_bytes_encodes_on_presence_not_emptiness() {
        let input = group_input(
            "UpdateRequest",
            vec![
                bare_entry("id", CsilTypeExpression::Builtin("text".to_string())),
                optional_entry("payload", CsilTypeExpression::Builtin("bytes".to_string())),
            ],
            HashMap::new(),
        );
        let output = super::process_generation(input).expect("generation ok");
        let types = &output
            .files
            .iter()
            .find(|f| f.path == "types.gen.go")
            .expect("types emitted")
            .content;
        let codec = &output
            .files
            .iter()
            .find(|f| f.path == "codec.gen.go")
            .expect("codec emitted")
            .content;

        // The field type must be able to hold all three states: a pointer distinguishes
        // nil (absent) from a pointer to an empty slice (present-and-empty).
        assert!(
            types.contains("Payload *[]byte"),
            "optional bytes needs a presence-carrying type:\n{types}"
        );
        // Encode gates on presence.
        assert!(
            codec.contains("if csilV.Payload != nil {"),
            "encode must gate on presence, not emptiness:\n{codec}"
        );
        assert!(
            !codec.contains("len(*csilV.Payload) > 0"),
            "encode must not gate on emptiness:\n{codec}"
        );
        // Decode gates on the key being present in the map, and keeps a present-empty
        // value present by taking the address of the decoded slice.
        assert!(
            codec.contains("if csilField, csilOk := cborMapGet(csilRoot, \"payload\"); csilOk {"),
            "decode must gate on key presence:\n{codec}"
        );
        assert!(
            codec.contains("csilOut.Payload = &csilVal"),
            "a present value must stay present after decode:\n{codec}"
        );
    }

    #[test]
    fn timestamp_maps_to_time_and_imports_time() {
        let input = group_input(
            "Event",
            vec![bare_entry(
                "created_at",
                CsilTypeExpression::Builtin("timestamp".to_string()),
            )],
            HashMap::new(),
        );
        let config = GoConfig::from_options(&input.config.options).unwrap();
        let types = super::generate_types(&input, &config, &mut Vec::new())
            .unwrap()
            .expect("types emitted");
        assert!(types.contains("CreatedAt time.Time"));
        assert!(types.contains("import (\n\t\"time\"\n)"));
    }

    #[test]
    fn cddl_time_shares_time_type_and_bound_with_tag1_codec() {
        let input = group_input(
            "Reading",
            vec![constrained_entry(
                "seen_at",
                "cddl_time",
                vec![CsilControlOperator::GreaterEqual(CsilLiteralValue::Text(
                    "1970-01-01T00:00:00Z".to_string(),
                ))],
            )],
            HashMap::new(),
        );
        let config = GoConfig::from_options(&input.config.options).unwrap();
        let types = super::generate_types(&input, &config, &mut Vec::new())
            .unwrap()
            .expect("types emitted");
        assert!(types.contains("SeenAt time.Time"));
        assert!(types.contains("import (\n\t\"time\"\n)"));
        let validation = super::generate_validation(&input, &config, &mut Vec::new())
            .unwrap()
            .expect("validation emitted");
        assert!(
            validation
                .contains("if v.SeenAt.Before(mustParseTimestamp(\"1970-01-01T00:00:00Z\")) {")
        );
        let output = super::process_generation(input).expect("generation ok");
        let codec = output
            .files
            .iter()
            .find(|f| f.path == "codec.gen.go")
            .expect("codec emitted");
        assert!(codec.content.contains("\t\"time\"\n"));
        assert!(codec.content.contains("csilRtEncCddlTime(csilV.SeenAt)"));
        assert!(codec.content.contains("csilAsCddlTime"));
        assert!(
            codec
                .content
                .contains("cborTag{num: 1, inner: cborInt(seconds)}")
        );
        // The product is wrapped in float64(...) so Go may not fuse it into an FMA.
        assert!(
            codec
                .content
                .contains("scaled := float64((f - whole) * float64(csilEpochUnits))")
        );
        assert!(codec.content.contains("func cborHalfToFloat64"));
        assert!(!codec.content.contains("func csilAsTimestamp"));
    }

    #[test]
    fn decimal_csil_mode_emits_self_contained_helper() {
        let input = group_input(
            "Money",
            vec![bare_entry(
                "amount",
                CsilTypeExpression::Builtin("decimal".to_string()),
            )],
            HashMap::new(),
        );
        let output = super::process_generation(input).expect("generation ok");

        let types = output
            .files
            .iter()
            .find(|f| f.path == "types.gen.go")
            .expect("types emitted");
        assert!(types.content.contains("Amount CsilDecimal"));
        // Default mode must not pull in shopspring anywhere.
        assert!(!types.content.contains("shopspring"));

        let helper = output
            .files
            .iter()
            .find(|f| f.path == "csil_decimal.gen.go")
            .expect("CsilDecimal helper emitted");
        assert!(helper.content.contains("type CsilDecimal struct"));
        // The helper no longer owns the wire: no fxamacker, no Marshal/UnmarshalCBOR.
        assert!(!helper.content.contains("MarshalCBOR"));
        assert!(!helper.content.contains("fxamacker"));
        // Interop bridge present, but no hard dependency on shopspring.
        assert!(helper.content.contains("func ParseCsilDecimal"));
        assert!(
            helper
                .content
                .contains("func (d CsilDecimal) String() string")
        );
        // The bridge is documented, but shopspring is never imported.
        assert!(!helper.content.contains("\"github.com/shopspring/decimal\""));

        // The generated codec owns the CBOR tag-4 decimal wire form directly.
        let codec = output
            .files
            .iter()
            .find(|f| f.path == "codec.gen.go")
            .expect("codec.gen.go emitted");
        assert!(
            codec
                .content
                .contains("func csilRtEncDecimal(d CsilDecimal) cborValue")
        );
        assert!(codec.content.contains(
            "cborTag{num: 4, inner: cborArray{cborInt(d.Exponent), csilRtEncBigInt(d.mantissa())}}"
        ));
        assert!(codec.content.contains("\"math/big\""));
        assert!(!codec.content.contains("fxamacker"));
    }

    #[test]
    fn decimal_library_mode_uses_shopspring_and_no_helper() {
        let input = group_input(
            "Money",
            vec![bare_entry(
                "amount",
                CsilTypeExpression::Builtin("decimal".to_string()),
            )],
            string_opts(&[("decimal_mapping", "library")]),
        );
        let output = super::process_generation(input).expect("generation ok");

        let types = output
            .files
            .iter()
            .find(|f| f.path == "types.gen.go")
            .expect("types emitted");
        assert!(types.content.contains("Amount decimal.Decimal"));
        assert!(types.content.contains("\"github.com/shopspring/decimal\""));
        // The library type stands alone; no generated helper.
        assert!(!output.files.iter().any(|f| f.path == "csil_decimal.gen.go"));
        // shopspring keeps an int32 exponent, so a wider wire exponent is refused
        // before the conversion, which would otherwise wrap to another value.
        let codec = output
            .files
            .iter()
            .find(|f| f.path == "codec.gen.go")
            .expect("codec emitted");
        let range = codec
            .content
            .find("if exp < math.MinInt32 || exp > math.MaxInt32 {")
            .expect("exponent range check");
        let conversion = codec
            .content
            .find("decimal.NewFromBigInt(mant, int32(exp))")
            .expect("exponent conversion");
        assert!(range < conversion);
    }

    #[test]
    fn csil_decimal_helper_absent_when_decimal_unused() {
        let input = group_input(
            "Plain",
            vec![bare_entry(
                "name",
                CsilTypeExpression::Builtin("text".to_string()),
            )],
            HashMap::new(),
        );
        let output = super::process_generation(input).expect("generation ok");
        assert!(!output.files.iter().any(|f| f.path == "csil_decimal.gen.go"));
        let types = output
            .files
            .iter()
            .find(|f| f.path == "types.gen.go")
            .expect("types emitted");
        assert!(!types.content.contains("\"time\""));
    }

    #[test]
    fn unknown_decimal_mapping_is_hard_error() {
        let input = group_input(
            "Money",
            vec![bare_entry(
                "amount",
                CsilTypeExpression::Builtin("decimal".to_string()),
            )],
            string_opts(&[("decimal_mapping", "bogus")]),
        );
        assert!(super::process_generation(input).is_err());
    }

    #[test]
    fn mixed_union_encode_groups_shared_go_type_into_one_case() {
        // `OrderStatus = text / "pending" / "confirmed" / ...` (examples/real-world-api/
        // e-commerce-api.csil) is a MIXED union: a general `text` arm plus several
        // string-literal arms all map to the same Go type (`string`). A `case string:`
        // per variant would be a duplicate-case compile error, so the emitter must
        // group same-type arms into one clause and dispatch by value inside it —
        // literal arms first (more specific), the general arm as the fallback.
        let input = WasmGeneratorInput {
            csil_spec: CsilSpecSerialized {
                rules: vec![
                    CsilRule {
                        name: "OrderStatus".to_string(),
                        rule_type: CsilRuleType::TypeChoice(vec![
                            CsilTypeExpression::Builtin("text".to_string()),
                            CsilTypeExpression::Literal(CsilLiteralValue::Text(
                                "pending".to_string(),
                            )),
                            CsilTypeExpression::Literal(CsilLiteralValue::Text(
                                "confirmed".to_string(),
                            )),
                        ]),
                        position: CsilPosition {
                            line: 1,
                            column: 1,
                            offset: 0,
                        },
                        doc_comments: Vec::new(),
                    },
                    // `generate_codec` only runs when the spec has at least one record;
                    // this also mirrors the real spec, where `Order.status` is what
                    // actually references the union.
                    CsilRule {
                        name: "Order".to_string(),
                        rule_type: CsilRuleType::GroupDef(CsilGroupExpression {
                            compact: false,
                            entries: vec![bare_entry(
                                "status",
                                CsilTypeExpression::Reference("OrderStatus".to_string()),
                            )],
                        }),
                        position: CsilPosition {
                            line: 2,
                            column: 1,
                            offset: 0,
                        },
                        doc_comments: Vec::new(),
                    },
                ],
                source_content: None,
                service_count: 0,
                fields_with_metadata_count: 0,
                declared_names: Default::default(),
            },
            config: GeneratorConfig {
                target: "go".to_string(),
                output_dir: "/tmp".to_string(),
                options: HashMap::new(),
            },
            generator_metadata: GeneratorMetadata {
                name: "go".to_string(),
                version: "1.0.0".to_string(),
                description: String::new(),
                target: "go".to_string(),
                capabilities: vec![],
                author: None,
                homepage: None,
            },
        };
        let output = super::process_generation(input).expect("generation ok");
        let codec = output
            .files
            .iter()
            .find(|f| f.path == "codec.gen.go")
            .expect("codec emitted");

        // Exactly one `case string:` clause in the encode type switch — never two.
        assert_eq!(codec.content.matches("case string:").count(), 1);
        // Literal arms match by value and keep their own declared variant index.
        assert!(codec.content.contains("case \"pending\":"));
        assert!(codec.content.contains("cborUint(1)"));
        assert!(codec.content.contains("case \"confirmed\":"));
        assert!(codec.content.contains("cborUint(2)"));
        // The general `text` arm (index 0) is the fallback for every other string.
        assert!(codec.content.contains("cborUint(0)"));
    }

    /// A minimal spec with one named choice rule plus a record field referencing it
    /// (`generate_codec` only runs when the spec has at least one record), for the
    /// choice-classification/union-grouping tests below.
    fn choice_record_input(
        choice_name: &str,
        choices: Vec<CsilTypeExpression>,
    ) -> WasmGeneratorInput {
        WasmGeneratorInput {
            csil_spec: CsilSpecSerialized {
                rules: vec![
                    CsilRule {
                        name: choice_name.to_string(),
                        // A plain `Name = a / b` declaration parses to
                        // `TypeDef(Choice(..))` (csilgen-core's `parser.rs`,
                        // `TokenType::Assign` branch) — `RuleType::TypeChoice` is
                        // only the transient shape a `/=` GROUP-EXTENSION line
                        // parses to before `merge_type_choice_extensions` folds it
                        // back into the base rule, so it never actually reaches a
                        // generator as a standalone top-level rule. Matching the
                        // real post-parse shape here (not `TypeChoice`) is what
                        // makes `generate_types` — which only handles `TypeDef`
                        // (and `GroupDef`) at the top level — emit a declaration
                        // for it at all.
                        rule_type: CsilRuleType::TypeDef(CsilTypeExpression::Choice(choices)),
                        position: CsilPosition {
                            line: 1,
                            column: 1,
                            offset: 0,
                        },
                        doc_comments: Vec::new(),
                    },
                    CsilRule {
                        name: "Holder".to_string(),
                        rule_type: CsilRuleType::GroupDef(CsilGroupExpression {
                            compact: false,
                            entries: vec![bare_entry(
                                "value",
                                CsilTypeExpression::Reference(choice_name.to_string()),
                            )],
                        }),
                        position: CsilPosition {
                            line: 2,
                            column: 1,
                            offset: 0,
                        },
                        doc_comments: Vec::new(),
                    },
                ],
                source_content: None,
                service_count: 0,
                fields_with_metadata_count: 0,
                declared_names: Default::default(),
            },
            config: GeneratorConfig {
                target: "go".to_string(),
                output_dir: "/tmp".to_string(),
                options: HashMap::new(),
            },
            generator_metadata: GeneratorMetadata {
                name: "go".to_string(),
                version: "1.0.0".to_string(),
                description: String::new(),
                target: "go".to_string(),
                capabilities: vec![],
                author: None,
                homepage: None,
            },
        }
    }

    #[test]
    fn mixed_kind_literal_choice_rides_bare_not_a_tagged_union() {
        // `"a" / 1`: two literal arms of DIFFERENT kinds. The CSIL wire contract
        // says an ALL-literal choice always rides bare, self-discriminating by its
        // own CBOR major type, regardless of whether the declared literal kinds
        // happen to match — matches the Go/PHP/Python/TypeScript generators'
        // shared contract decision: only a choice with a non-literal arm is a
        // tagged-sum union.
        let input = choice_record_input(
            "MixedLit",
            vec![
                CsilTypeExpression::Literal(CsilLiteralValue::Text("a".to_string())),
                CsilTypeExpression::Literal(CsilLiteralValue::Integer(1)),
            ],
        );
        let output = super::process_generation(input).expect("generation ok");
        let types = output
            .files
            .iter()
            .find(|f| f.path == "types.gen.go")
            .expect("types emitted");
        let codec = output
            .files
            .iter()
            .find(|f| f.path == "codec.gen.go")
            .expect("codec emitted");

        // Field type is `interface{}` (no single Go scalar spans a mixed-kind set)
        // — never the tagged-sum union's own struct/interface marker shape.
        assert!(types.content.contains("type MixedLit interface{}"));
        // No `csilEncMixedLit`/`csilDecMixedLit` tagged-sum codec pair — a
        // mixed-kind bare enum has no codec of its own, it decodes through the
        // generic alias-conversion closure (`go_dec_func`'s alias-to-named-type
        // wrapper) exactly like a uniform-kind enum reference does.
        assert!(!codec.content.contains("func csilEncMixedLit("));
        assert!(!codec.content.contains("func csilDecMixedLit("));
        // Decode probes each present literal kind's accessor and validates
        // membership — never the `[variant_index, value]` tagged-sum shape.
        assert!(codec.content.contains("cborAsText(csilV)"));
        assert!(codec.content.contains("cborAsI64(csilV)"));
        assert!(
            codec
                .content
                .contains("is not a member of the declared enum")
        );
        assert!(
            !codec
                .content
                .contains("MixedLit union expects a 2-element array")
        );
    }

    #[test]
    fn mixed_kind_literal_choice_with_null_arm_is_a_compiling_union() {
        // `"a" / 1 / null`: a bare `null` choice arm always parses as
        // `Builtin("null")` (never `Literal(Null)`), so it is a genuine
        // non-literal "general" arm — the whole choice fails the all-literal test
        // on that arm alone and is a proper 3-variant tagged-sum union, matching
        // the Python/TypeScript generators' empirically-observed output for the
        // same CSIL source: `[0, "a"]` / `[1, 1]` / `[2, null]`. Every arm here is
        // either a hardcoded `Literal` (whose own `go_enc_value` ignores the
        // passed-in value) or the `null` builtin (whose `go_enc_value` also
        // ignores it), so the encode switch's bound `csilX` would be unused in
        // EVERY case — this guards the fix that drops the `csilX :=` binding
        // instead of emitting Go that fails to compile.
        let input = choice_record_input(
            "MixedLitNull",
            vec![
                CsilTypeExpression::Literal(CsilLiteralValue::Text("a".to_string())),
                CsilTypeExpression::Literal(CsilLiteralValue::Integer(1)),
                CsilTypeExpression::Builtin("null".to_string()),
            ],
        );
        let output = super::process_generation(input).expect("generation ok");
        let codec = output
            .files
            .iter()
            .find(|f| f.path == "codec.gen.go")
            .expect("codec emitted");

        assert!(codec.content.contains(
            "func csilEncMixedLitNull(csilV MixedLitNull, csilDepth int) (cborValue, error) {"
        ));
        // No case body references `csilX` for this all-single-arm union (every
        // arm is a hardcoded literal or the value-ignoring `null` builtin), so the
        // switch must not bind it -- `switch csilV.(type) {`, not
        // `switch csilX := csilV.(type) {`, or `go build` fails with "declared
        // and not used".
        assert!(codec.content.contains("switch csilV.(type) {"));
        assert!(!codec.content.contains("switch csilX := csilV.(type) {"));
        assert!(codec.content.contains("cborArray{cborUint(2), cborNull{}}"));
    }

    #[test]
    fn same_go_type_union_arms_pick_the_first_declared_arm_on_encode() {
        // Two DIFFERENT record types both map to distinct Go struct types
        // normally, so construct a collision the way this generator actually can:
        // two arms that both render to `interface{}` (an unmodeled/opaque shape),
        // landing in the same type-switch `case interface{}:` clause. The FIRST
        // declared arm must win on encode; before the fix, the grouping loop
        // unconditionally overwrote `general_idx` for every non-literal arm
        // sharing the Go type, so the LAST arm silently won instead.
        let input = choice_record_input(
            "Opaque",
            vec![
                CsilTypeExpression::Builtin("null".to_string()),
                CsilTypeExpression::Builtin("nil".to_string()),
            ],
        );
        let output = super::process_generation(input).expect("generation ok");
        let codec = output
            .files
            .iter()
            .find(|f| f.path == "codec.gen.go")
            .expect("codec emitted");

        // Both spellings describe the nil runtime value. They share one `case nil:`
        // clause, and the first declared arm wins.
        assert_eq!(codec.content.matches("case nil:").count(), 1);
        assert!(codec.content.contains("cborArray{cborUint(0), cborNull{}}"));
        assert!(!codec.content.contains("cborArray{cborUint(1), cborNull{}}"));
    }

    #[test]
    fn null_union_arm_only_matches_nil() {
        let input = choice_record_input(
            "NullableValue",
            vec![
                CsilTypeExpression::Builtin("null".to_string()),
                CsilTypeExpression::Builtin("bool".to_string()),
                CsilTypeExpression::Builtin("int".to_string()),
                CsilTypeExpression::Builtin("text".to_string()),
                CsilTypeExpression::Builtin("bytes".to_string()),
            ],
        );
        let output = super::process_generation(input).expect("generation ok");
        let codec = output
            .files
            .iter()
            .find(|f| f.path == "codec.gen.go")
            .expect("codec emitted");

        assert!(codec.content.contains("case nil:"));
        assert!(!codec.content.contains("case interface{}:"));
        assert!(codec.content.contains("case bool:"));
        assert!(codec.content.contains("case int64:"));
        assert!(codec.content.contains("case string:"));
        assert!(codec.content.contains("case []byte:"));
    }

    #[test]
    fn decimal_and_timestamp_aliases_convert_at_the_encode_boundary() {
        // `unit_price = decimal .ge "0.00"` (examples/tagged-types/orders.csil) makes
        // `unit_price` a distinct named Go type (`type unit_price CsilDecimal`), not a
        // bare alias. `csilRtEncDecimal`/`csilRtEncTimestamp` are genuine functions (unlike
        // `cborText`/`cborUint`, which are Go type CONVERSIONS any same-underlying-type
        // alias flows through unchanged), so passing a `unit_price` value where
        // `CsilDecimal` is required needs an explicit conversion or Go refuses to
        // compile it. Same class of bug for a `timestamp` alias against `time.Time`.
        let pos = || CsilPosition {
            line: 1,
            column: 1,
            offset: 0,
        };
        let alias = |name: &str, base: &str, bound: &str| CsilRule {
            name: name.to_string(),
            rule_type: CsilRuleType::TypeDef(CsilTypeExpression::Constrained {
                base_type: Box::new(CsilTypeExpression::Builtin(base.to_string())),
                constraints: vec![CsilControlOperator::GreaterEqual(CsilLiteralValue::Text(
                    bound.to_string(),
                ))],
            }),
            position: pos(),
            doc_comments: Vec::new(),
        };
        let record = CsilRule {
            name: "LineItem".to_string(),
            rule_type: CsilRuleType::GroupDef(CsilGroupExpression {
                compact: false,
                entries: vec![
                    bare_entry(
                        "unit_price",
                        CsilTypeExpression::Reference("unit_price".to_string()),
                    ),
                    bare_entry(
                        "start",
                        CsilTypeExpression::Reference("not_before".to_string()),
                    ),
                ],
            }),
            position: pos(),
            doc_comments: Vec::new(),
        };
        let input = WasmGeneratorInput {
            csil_spec: CsilSpecSerialized {
                rules: vec![
                    alias("unit_price", "decimal", "0.00"),
                    alias("not_before", "timestamp", "2000-01-01T00:00:00Z"),
                    record,
                ],
                source_content: None,
                service_count: 0,
                fields_with_metadata_count: 0,
                declared_names: Default::default(),
            },
            config: GeneratorConfig {
                target: "go".to_string(),
                output_dir: "/tmp".to_string(),
                options: HashMap::new(),
            },
            generator_metadata: GeneratorMetadata {
                name: "go".to_string(),
                version: "1.0.0".to_string(),
                description: String::new(),
                target: "go".to_string(),
                capabilities: vec![],
                author: None,
                homepage: None,
            },
        };
        let output = super::process_generation(input).expect("generation ok");
        let codec = output
            .files
            .iter()
            .find(|f| f.path == "codec.gen.go")
            .expect("codec emitted");

        // Encode: the alias is converted to the function's exact required type.
        assert!(
            codec
                .content
                .contains("csilRtEncDecimal(CsilDecimal(csilV.UnitPrice))")
        );
        assert!(
            codec
                .content
                .contains("csilRtEncTimestamp(time.Time(csilV.Start))")
        );
        // Decode: the raw decoded value converts back into the named alias type.
        assert!(codec.content.contains("unit_price(csilInner)"));
        assert!(codec.content.contains("not_before(csilInner)"));
    }

    #[test]
    fn control_operators_emit_validation_checks() {
        let entries = vec![
            constrained_entry(
                "username",
                "text",
                vec![
                    CsilControlOperator::Size(CsilSizeConstraint::Range { min: 3, max: 20 }),
                    CsilControlOperator::Regex("^[a-z]+$".to_string()),
                ],
            ),
            constrained_entry(
                "age",
                "int",
                vec![
                    CsilControlOperator::GreaterEqual(CsilLiteralValue::Integer(18)),
                    CsilControlOperator::LessEqual(CsilLiteralValue::Integer(120)),
                ],
            ),
            // Encoding-only operator: documented, never a check, never an error.
            constrained_entry("blob", "bytes", vec![CsilControlOperator::Cbor]),
        ];
        let input = group_input("Account", entries, HashMap::new());
        let config = GoConfig::from_options(&input.config.options).unwrap();
        let validation = super::generate_validation(&input, &config, &mut Vec::new())
            .unwrap()
            .expect("validation emitted");

        assert!(validation.contains("func (v *Account) Validate() error"));
        // A nil receiver returns an error before any field read.
        assert!(validation.contains(
            "func (v *Account) Validate() error {\n\tif v == nil {\n\t\treturn fmt.Errorf(\"Account is nil\")\n\t}\n"
        ));
        assert!(validation.contains("if len(v.Username) < 3 {"));
        assert!(validation.contains("if len(v.Username) > 20 {"));
        assert!(validation.contains("regexp.MatchString(`^[a-z]+$`, v.Username)"));
        // regexp is imported only because a pattern check landed.
        assert!(validation.contains("\"regexp\""));
        assert!(validation.contains("if v.Age < 18 {"));
        assert!(validation.contains("if v.Age > 120 {"));
        assert!(validation.contains("// field 'Blob' carries an embedded-encoding operator"));
    }

    #[test]
    fn both_constraint_systems_coexist_in_validate() {
        let entries = vec![
            CsilGroupEntry {
                key: Some(CsilGroupKey::Bare("name".to_string())),
                value_type: CsilTypeExpression::Builtin("text".to_string()),
                occurrence: None,
                metadata: vec![CsilFieldMetadata::Constraint(
                    CsilValidationConstraint::MinLength(2),
                )],
                doc_comments: Vec::new(),
            },
            constrained_entry(
                "count",
                "int",
                vec![CsilControlOperator::GreaterThan(CsilLiteralValue::Integer(
                    0,
                ))],
            ),
        ];
        let input = group_input("Mix", entries, HashMap::new());
        let config = GoConfig::from_options(&input.config.options).unwrap();
        let validation = super::generate_validation(&input, &config, &mut Vec::new())
            .unwrap()
            .expect("validation emitted");
        // The `@`-annotation and `.`-control-operator both land in one Validate().
        assert!(validation.contains("if len(v.Name) < 2 {"));
        assert!(validation.contains("if v.Count <= 0 {"));
        // No regex here, so regexp must not be imported.
        assert!(!validation.contains("\"regexp\""));
    }

    #[test]
    fn validation_skipped_when_only_encoding_operators() {
        let input = group_input(
            "Blobby",
            vec![constrained_entry(
                "raw",
                "bytes",
                vec![CsilControlOperator::Cborseq],
            )],
            HashMap::new(),
        );
        let config = GoConfig::from_options(&input.config.options).unwrap();
        // An encoding-only operator yields no runtime check, so no Validate() file.
        assert!(
            super::generate_validation(&input, &config, &mut Vec::new())
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn default_control_operator_feeds_constructor() {
        let input = group_input(
            "Config",
            vec![constrained_entry(
                "retries",
                "int",
                vec![CsilControlOperator::Default(CsilLiteralValue::Integer(3))],
            )],
            HashMap::new(),
        );
        let config = GoConfig::from_options(&input.config.options).unwrap();
        let ctors = super::generate_constructors(&input, &config, &mut Vec::new(), false)
            .unwrap()
            .expect("constructors emitted");
        assert!(ctors.contains("func NewConfig() *Config"));
        assert!(ctors.contains("Retries: 3,"));
    }

    fn decimal_and_timestamp_bound_entries() -> Vec<CsilGroupEntry> {
        vec![
            constrained_entry(
                "balance",
                "decimal",
                vec![CsilControlOperator::GreaterEqual(CsilLiteralValue::Text(
                    "0.00".to_string(),
                ))],
            ),
            constrained_entry(
                "created_at",
                "timestamp",
                vec![CsilControlOperator::GreaterEqual(CsilLiteralValue::Text(
                    "1970-01-01T00:00:00Z".to_string(),
                ))],
            ),
        ]
    }

    #[test]
    fn decimal_and_timestamp_bounds_parse_not_bare_compare_csil_mode() {
        let input = group_input(
            "User",
            decimal_and_timestamp_bound_entries(),
            HashMap::new(),
        );
        let config = GoConfig::from_options(&input.config.options).unwrap();
        let validation = super::generate_validation(&input, &config, &mut Vec::new())
            .unwrap()
            .expect("validation emitted");

        assert!(validation.contains("func (v *User) Validate() error"));

        // The decimal bound is parsed and compared through Cmp, never `v.Balance < "0.00"`.
        assert!(validation.contains("if v.Balance.Cmp(mustParseCsilDecimal(\"0.00\")) < 0 {"));
        assert!(!validation.contains("v.Balance < \"0.00\""));

        // The timestamp bound is parsed via RFC3339 and compared with Before.
        assert!(
            validation
                .contains("if v.CreatedAt.Before(mustParseTimestamp(\"1970-01-01T00:00:00Z\")) {")
        );
        assert!(!validation.contains("v.CreatedAt < \"1970-01-01T00:00:00Z\""));
        assert!(validation.contains("func mustParseTimestamp(s string) time.Time"));

        // time is imported because a timestamp comparison landed; the default
        // decimal mapping never references shopspring.
        assert!(validation.contains("\"time\""));
        assert!(!validation.contains("shopspring"));
        assert!(!validation.contains("decimal.RequireFromString"));
    }

    #[test]
    fn decimal_bound_uses_shopspring_in_library_mode() {
        let input = group_input(
            "User",
            decimal_and_timestamp_bound_entries(),
            string_opts(&[("decimal_mapping", "library")]),
        );
        let output = super::process_generation(input).expect("generation ok");
        let validation = output
            .files
            .iter()
            .find(|f| f.path == "validation.gen.go")
            .expect("validation emitted");

        // Library mode compares through shopspring's RequireFromString/Cmp and must
        // import the package in the validation file itself.
        assert!(
            validation
                .content
                .contains("if v.Balance.Cmp(decimal.RequireFromString(\"0.00\")) < 0 {")
        );
        assert!(
            validation
                .content
                .contains("\"github.com/shopspring/decimal\"")
        );
        assert!(!validation.content.contains("mustParseCsilDecimal"));
        // No CsilDecimal helper file in library mode.
        assert!(!output.files.iter().any(|f| f.path == "csil_decimal.gen.go"));
    }

    #[test]
    fn csil_decimal_helper_carries_cmp_and_must_parse() {
        // The Cmp method and must-parser the validation file relies on live in the
        // generated helper, so a decimal Validate() compiles against the same package.
        let input = group_input(
            "User",
            decimal_and_timestamp_bound_entries(),
            HashMap::new(),
        );
        let output = super::process_generation(input).expect("generation ok");
        let helper = output
            .files
            .iter()
            .find(|f| f.path == "csil_decimal.gen.go")
            .expect("CsilDecimal helper emitted");
        assert!(
            helper
                .content
                .contains("func (d CsilDecimal) Cmp(other CsilDecimal) int")
        );
        assert!(
            helper
                .content
                .contains("func mustParseCsilDecimal(s string) CsilDecimal")
        );
    }

    #[test]
    fn min_value_annotation_on_decimal_field_parses_bound() {
        // `@min-value` is the annotation form; it must get the same typed-compare
        // treatment as `.ge` so it does not emit a bare scalar comparison.
        let entry = CsilGroupEntry {
            key: Some(CsilGroupKey::Bare("balance".to_string())),
            value_type: CsilTypeExpression::Builtin("decimal".to_string()),
            occurrence: None,
            metadata: vec![CsilFieldMetadata::Constraint(
                CsilValidationConstraint::MinValue(CsilLiteralValue::Text("0.00".to_string())),
            )],
            doc_comments: Vec::new(),
        };
        let input = group_input("Wallet", vec![entry], HashMap::new());
        let config = GoConfig::from_options(&input.config.options).unwrap();
        let validation = super::generate_validation(&input, &config, &mut Vec::new())
            .unwrap()
            .expect("validation emitted");
        assert!(validation.contains("if v.Balance.Cmp(mustParseCsilDecimal(\"0.00\")) < 0 {"));
        assert!(validation.contains("must be at least 0.00"));
        assert!(!validation.contains("v.Balance < \"0.00\""));
    }

    #[test]
    fn bound_with_embedded_quote_stays_a_valid_literal() {
        // A pathological bound must never break the surrounding Go string literal;
        // the embedded quote is escaped in both the parse argument and the message.
        let entry = constrained_entry(
            "label",
            "timestamp",
            vec![CsilControlOperator::GreaterEqual(CsilLiteralValue::Text(
                "a\"b".to_string(),
            ))],
        );
        let input = group_input("Weird", vec![entry], HashMap::new());
        let config = GoConfig::from_options(&input.config.options).unwrap();
        let validation = super::generate_validation(&input, &config, &mut Vec::new())
            .unwrap()
            .expect("validation emitted");
        assert!(validation.contains("mustParseTimestamp(\"a\\\"b\")"));
        assert!(validation.contains("must be >= a\\\"b"));
    }

    fn optional_constrained_entry(
        name: &str,
        base: &str,
        constraints: Vec<CsilControlOperator>,
    ) -> CsilGroupEntry {
        CsilGroupEntry {
            key: Some(CsilGroupKey::Bare(name.to_string())),
            value_type: CsilTypeExpression::Constrained {
                base_type: Box::new(CsilTypeExpression::Builtin(base.to_string())),
                constraints,
            },
            occurrence: Some(CsilOccurrence::Optional),
            metadata: vec![],
            doc_comments: Vec::new(),
        }
    }

    #[test]
    fn regex_message_escapes_pattern_so_go_literal_stays_valid() {
        // A pattern with a backslash escape (`\d+`) must not be spliced raw into the
        // double-quoted error message: `\d` is an invalid Go escape and would not
        // compile. The MatchString call keeps the raw backtick form.
        let entry = constrained_entry(
            "code",
            "text",
            vec![CsilControlOperator::Regex(r"\d+".to_string())],
        );
        let input = group_input("Ticket", vec![entry], HashMap::new());
        let config = GoConfig::from_options(&input.config.options).unwrap();
        let validation = super::generate_validation(&input, &config, &mut Vec::new())
            .unwrap()
            .expect("validation emitted");

        // MatchString still uses the raw backtick literal verbatim.
        assert!(validation.contains("regexp.MatchString(`\\d+`, v.Code)"));
        // The message escapes the backslash so the double-quoted literal is valid.
        assert!(validation.contains("must match pattern '\\\\d+'"));
        // The invalid single-backslash form must never appear in the message.
        assert!(!validation.contains("must match pattern '\\d+'"));
    }

    #[test]
    fn optional_fields_are_nil_guarded_and_dereferenced() {
        // Optional fields are Go pointers; dereferencing a nil one in Validate()
        // would panic. Every check must sit behind a nil guard and read through a
        // deref so a missing optional is simply skipped.
        let entries = vec![
            optional_constrained_entry(
                "balance",
                "decimal",
                vec![CsilControlOperator::GreaterEqual(CsilLiteralValue::Text(
                    "0.00".to_string(),
                ))],
            ),
            optional_constrained_entry(
                "created_at",
                "timestamp",
                vec![CsilControlOperator::GreaterEqual(CsilLiteralValue::Text(
                    "1970-01-01T00:00:00Z".to_string(),
                ))],
            ),
            CsilGroupEntry {
                key: Some(CsilGroupKey::Bare("name".to_string())),
                value_type: CsilTypeExpression::Builtin("text".to_string()),
                occurrence: Some(CsilOccurrence::Optional),
                metadata: vec![CsilFieldMetadata::Constraint(
                    CsilValidationConstraint::MinLength(2),
                )],
                doc_comments: Vec::new(),
            },
        ];
        let input = group_input("Account", entries, HashMap::new());
        let config = GoConfig::from_options(&input.config.options).unwrap();
        let validation = super::generate_validation(&input, &config, &mut Vec::new())
            .unwrap()
            .expect("validation emitted");

        // Decimal: guarded, and the pointer is dereferenced for the Cmp.
        assert!(validation.contains("if v.Balance != nil {"));
        assert!(validation.contains("if (*v.Balance).Cmp(mustParseCsilDecimal(\"0.00\")) < 0 {"));
        // Timestamp: guarded, dereferenced for Before.
        assert!(validation.contains("if v.CreatedAt != nil {"));
        assert!(
            validation.contains(
                "if (*v.CreatedAt).Before(mustParseTimestamp(\"1970-01-01T00:00:00Z\")) {"
            )
        );
        // String length: guarded, dereferenced for len.
        assert!(validation.contains("if v.Name != nil {"));
        assert!(validation.contains("if len((*v.Name)) < 2 {"));
    }

    #[test]
    fn optional_slice_and_map_fields_are_nil_guarded_but_not_dereferenced() {
        // An optional array/map field stays a bare `[]T`/`map[K]V` (see
        // `optional_field_is_pointer`) — unlike a scalar/record optional, it is NOT
        // a Go pointer, so a check must still nil-guard it (a nil slice/map is a
        // valid "absent" state) but must read it directly rather than dereferencing,
        // or the emitted Go fails to compile (`cannot indirect`, bug: validation
        // hard-coded the scalar-optional deref for every optional field).
        let tags = CsilGroupEntry {
            key: Some(CsilGroupKey::Bare("tags".to_string())),
            value_type: CsilTypeExpression::Array {
                element_type: Box::new(CsilTypeExpression::Builtin("text".to_string())),
                occurrence: None,
            },
            occurrence: Some(CsilOccurrence::Optional),
            metadata: vec![CsilFieldMetadata::Constraint(
                CsilValidationConstraint::MaxItems(20),
            )],
            doc_comments: Vec::new(),
        };
        let custom_metadata = CsilGroupEntry {
            key: Some(CsilGroupKey::Bare("custom_metadata".to_string())),
            value_type: CsilTypeExpression::Map {
                key: Box::new(CsilTypeExpression::Builtin("text".to_string())),
                value: Box::new(CsilTypeExpression::Builtin("any".to_string())),
                occurrence: None,
            },
            occurrence: Some(CsilOccurrence::Optional),
            metadata: vec![CsilFieldMetadata::Constraint(
                CsilValidationConstraint::MaxItems(10),
            )],
            doc_comments: Vec::new(),
        };
        let input = group_input("Document", vec![tags, custom_metadata], HashMap::new());
        let config = GoConfig::from_options(&input.config.options).unwrap();
        let validation = super::generate_validation(&input, &config, &mut Vec::new())
            .unwrap()
            .expect("validation emitted");

        assert!(validation.contains("if v.Tags != nil {"));
        assert!(validation.contains("if len(v.Tags) > 20 {"));
        assert!(!validation.contains("(*v.Tags)"));

        assert!(validation.contains("if v.CustomMetadata != nil {"));
        assert!(validation.contains("if len(v.CustomMetadata) > 10 {"));
        assert!(!validation.contains("(*v.CustomMetadata)"));
    }

    #[test]
    fn typed_defaults_construct_decimal_and_timestamp_values() {
        // A `decimal`/`timestamp` default must build the typed Go value, never a bare
        // string literal assigned to a CsilDecimal/time.Time field (a compile error).
        let entries = vec![
            constrained_entry(
                "balance",
                "decimal",
                vec![CsilControlOperator::Default(CsilLiteralValue::Text(
                    "0.00".to_string(),
                ))],
            ),
            constrained_entry(
                "created_at",
                "timestamp",
                vec![CsilControlOperator::Default(CsilLiteralValue::Text(
                    "1970-01-01T00:00:00Z".to_string(),
                ))],
            ),
        ];
        let input = group_input("Wallet", entries, HashMap::new());
        let output = super::process_generation(input).expect("generation ok");
        let ctors = output
            .files
            .iter()
            .find(|f| f.path == "constructors.gen.go")
            .expect("constructors emitted");

        // Keys are column-aligned the way gofmt's tabwriter settles them.
        assert!(
            ctors
                .content
                .contains("Balance:   mustParseCsilDecimal(\"0.00\"),")
        );
        assert!(
            ctors
                .content
                .contains("CreatedAt: mustParseTimestamp(\"1970-01-01T00:00:00Z\"),")
        );
        // No Validate() lands here (defaults are not checks), so the constructor file
        // carries its own copy of the timestamp must-parser and imports time.
        assert!(
            ctors
                .content
                .contains("func mustParseTimestamp(s string) time.Time")
        );
        assert!(ctors.content.contains("\"time\""));
        // The CsilDecimal must-parser is provided by the helper file, in-package.
        assert!(output.files.iter().any(|f| f.path == "csil_decimal.gen.go"));
    }

    #[test]
    fn timestamp_default_does_not_redeclare_helper_when_validation_defines_it() {
        // When a timestamp field has both a bound (Validate() defines the must-parser)
        // and a default (constructor references it), the helper is defined once.
        let entry = constrained_entry(
            "created_at",
            "timestamp",
            vec![
                CsilControlOperator::GreaterEqual(CsilLiteralValue::Text(
                    "1970-01-01T00:00:00Z".to_string(),
                )),
                CsilControlOperator::Default(CsilLiteralValue::Text(
                    "1970-01-01T00:00:00Z".to_string(),
                )),
            ],
        );
        let input = group_input("Event", vec![entry], HashMap::new());
        let output = super::process_generation(input).expect("generation ok");

        let validation = output
            .files
            .iter()
            .find(|f| f.path == "validation.gen.go")
            .expect("validation emitted");
        assert!(
            validation
                .content
                .contains("func mustParseTimestamp(s string) time.Time")
        );

        let ctors = output
            .files
            .iter()
            .find(|f| f.path == "constructors.gen.go")
            .expect("constructors emitted");
        // The constructor references the must-parser but must not redeclare it.
        assert!(
            ctors
                .content
                .contains("CreatedAt: mustParseTimestamp(\"1970-01-01T00:00:00Z\"),")
        );
        assert!(!ctors.content.contains("func mustParseTimestamp"));
    }

    #[test]
    fn library_decimal_default_uses_shopspring_and_imports_it() {
        let entry = constrained_entry(
            "balance",
            "decimal",
            vec![CsilControlOperator::Default(CsilLiteralValue::Text(
                "0.00".to_string(),
            ))],
        );
        let input = group_input(
            "Wallet",
            vec![entry],
            string_opts(&[("decimal_mapping", "library")]),
        );
        let output = super::process_generation(input).expect("generation ok");
        let ctors = output
            .files
            .iter()
            .find(|f| f.path == "constructors.gen.go")
            .expect("constructors emitted");
        assert!(
            ctors
                .content
                .contains("Balance: decimal.RequireFromString(\"0.00\"),")
        );
        assert!(ctors.content.contains("\"github.com/shopspring/decimal\""));
    }

    #[test]
    fn typedef_group_record_gets_constructor_for_defaults() {
        // A record authored as a `TypeDef` wrapping a `Group` must apply defaults just
        // like a `GroupDef`; the constructor path handles both rule shapes.
        let group = csilgen_common::CsilGroupExpression {
            compact: false,
            entries: vec![constrained_entry(
                "retries",
                "int",
                vec![CsilControlOperator::Default(CsilLiteralValue::Integer(3))],
            )],
        };
        let input = WasmGeneratorInput {
            csil_spec: CsilSpecSerialized {
                rules: vec![CsilRule {
                    name: "Config".to_string(),
                    rule_type: CsilRuleType::TypeDef(CsilTypeExpression::Group(group)),
                    position: CsilPosition {
                        line: 1,
                        column: 1,
                        offset: 0,
                    },
                    doc_comments: Vec::new(),
                }],
                source_content: None,
                service_count: 0,
                fields_with_metadata_count: 0,
                declared_names: Default::default(),
            },
            config: GeneratorConfig {
                target: "go".to_string(),
                output_dir: "/tmp".to_string(),
                options: HashMap::new(),
            },
            generator_metadata: GeneratorMetadata {
                name: "go".to_string(),
                version: "1.0.0".to_string(),
                description: String::new(),
                target: "go".to_string(),
                capabilities: vec![],
                author: None,
                homepage: None,
            },
        };
        let config = GoConfig::from_options(&input.config.options).unwrap();
        let ctors = super::generate_constructors(&input, &config, &mut Vec::new(), false)
            .unwrap()
            .expect("constructors emitted");
        assert!(ctors.contains("func NewConfig() *Config"));
        assert!(ctors.contains("Retries: 3,"));
    }

    #[test]
    fn decimal_integer_bound_and_default_render_as_decimal_text() {
        // A `decimal` bound/default written as a bare integer literal is rendered to
        // its decimal string and parsed, not only handled when it arrives as text.
        let entry = constrained_entry(
            "balance",
            "decimal",
            vec![
                CsilControlOperator::GreaterEqual(CsilLiteralValue::Integer(5)),
                CsilControlOperator::Default(CsilLiteralValue::Integer(0)),
            ],
        );
        let input = group_input("Wallet", vec![entry], HashMap::new());
        let output = super::process_generation(input).expect("generation ok");

        let validation = output
            .files
            .iter()
            .find(|f| f.path == "validation.gen.go")
            .expect("validation emitted");
        assert!(
            validation
                .content
                .contains("if v.Balance.Cmp(mustParseCsilDecimal(\"5\")) < 0 {")
        );

        let ctors = output
            .files
            .iter()
            .find(|f| f.path == "constructors.gen.go")
            .expect("constructors emitted");
        assert!(
            ctors
                .content
                .contains("Balance: mustParseCsilDecimal(\"0\"),")
        );
    }

    #[test]
    fn equality_operators_still_emit_after_match_collapse() {
        // Collapsing the comparison dispatch must not drop any operator: `.eq`/`.ne`
        // still produce their checks.
        let entries = vec![
            constrained_entry(
                "exact",
                "int",
                vec![CsilControlOperator::Equal(CsilLiteralValue::Integer(7))],
            ),
            constrained_entry(
                "forbidden",
                "int",
                vec![CsilControlOperator::NotEqual(CsilLiteralValue::Integer(13))],
            ),
        ];
        let input = group_input("Limits", entries, HashMap::new());
        let config = GoConfig::from_options(&input.config.options).unwrap();
        let validation = super::generate_validation(&input, &config, &mut Vec::new())
            .unwrap()
            .expect("validation emitted");
        assert!(validation.contains("if v.Exact != 7 {"));
        assert!(validation.contains("if v.Forbidden == 13 {"));
    }

    fn tuple_entry(
        key: Option<&str>,
        value_type: CsilTypeExpression,
        occurrence: Option<CsilOccurrence>,
    ) -> CsilGroupEntry {
        CsilGroupEntry {
            key: key.map(|k| CsilGroupKey::Bare(k.to_string())),
            value_type,
            occurrence,
            metadata: vec![],
            doc_comments: Vec::new(),
        }
    }

    #[test]
    fn positional_tuple_maps_to_anonymous_struct() {
        // `[text, ?int, bool]` has no keys, so entries become Field0/Field1/Field2;
        // the optional entry keeps its pointer mapping inside the struct.
        let tuple = CsilTypeExpression::Tuple(csilgen_common::CsilGroupExpression {
            compact: false,
            entries: vec![
                tuple_entry(None, CsilTypeExpression::Builtin("text".to_string()), None),
                tuple_entry(
                    None,
                    CsilTypeExpression::Builtin("int".to_string()),
                    Some(CsilOccurrence::Optional),
                ),
                tuple_entry(None, CsilTypeExpression::Builtin("bool".to_string()), None),
            ],
        });
        assert_eq!(
            map_csil_type_to_go(&tuple, &None, "CsilDecimal"),
            "struct { Field0 string; Field1 *int64; Field2 bool }"
        );
    }

    #[test]
    fn keyed_tuple_uses_keys_for_field_names() {
        // `[tag: text, value: any]` names fields after its keys.
        let tuple = CsilTypeExpression::Tuple(csilgen_common::CsilGroupExpression {
            compact: false,
            entries: vec![
                tuple_entry(
                    Some("tag"),
                    CsilTypeExpression::Builtin("text".to_string()),
                    None,
                ),
                tuple_entry(
                    Some("value"),
                    CsilTypeExpression::Builtin("any".to_string()),
                    None,
                ),
            ],
        });
        assert_eq!(
            map_csil_type_to_go(&tuple, &None, "CsilDecimal"),
            "struct { Tag string; Value any }"
        );
    }

    #[test]
    fn tuple_typedef_emits_named_struct() {
        // A top-level tuple alias resolves to a named Go struct, so it stays
        // type-safe rather than collapsing to interface{}.
        let input = WasmGeneratorInput {
            csil_spec: CsilSpecSerialized {
                rules: vec![CsilRule {
                    name: "MixedArray".to_string(),
                    rule_type: CsilRuleType::TypeDef(CsilTypeExpression::Tuple(
                        csilgen_common::CsilGroupExpression {
                            compact: false,
                            entries: vec![
                                tuple_entry(
                                    None,
                                    CsilTypeExpression::Builtin("text".to_string()),
                                    None,
                                ),
                                tuple_entry(
                                    None,
                                    CsilTypeExpression::Builtin("int".to_string()),
                                    None,
                                ),
                            ],
                        },
                    )),
                    position: CsilPosition {
                        line: 1,
                        column: 1,
                        offset: 0,
                    },
                    doc_comments: Vec::new(),
                }],
                source_content: None,
                service_count: 0,
                fields_with_metadata_count: 0,
                declared_names: Default::default(),
            },
            config: GeneratorConfig {
                target: "go".to_string(),
                output_dir: "/tmp".to_string(),
                options: HashMap::new(),
            },
            generator_metadata: GeneratorMetadata {
                name: "go".to_string(),
                version: "1.0.0".to_string(),
                description: String::new(),
                target: "go".to_string(),
                capabilities: vec![],
                author: None,
                homepage: None,
            },
        };
        let config = GoConfig::from_options(&input.config.options).unwrap();
        let types = super::generate_types(&input, &config, &mut Vec::new())
            .unwrap()
            .expect("types emitted");
        // The two-field anonymous struct breaks one field per line, since gofmt
        // never keeps a multi-field field-list inline.
        assert!(types.contains("type MixedArray struct {\n\tField0 string\n\tField1 int64\n}"));
    }

    #[test]
    fn tuple_carrying_timestamp_pulls_time_import() {
        // A tuple entry typed `timestamp` must count toward the `time` import the
        // same way an array or group entry would.
        let tuple = CsilTypeExpression::Tuple(csilgen_common::CsilGroupExpression {
            compact: false,
            entries: vec![tuple_entry(
                Some("at"),
                CsilTypeExpression::Builtin("timestamp".to_string()),
                None,
            )],
        });
        assert!(type_uses_builtin(&tuple, "timestamp"));
        assert!(!type_uses_builtin(&tuple, "decimal"));
    }

    #[test]
    fn depends_on_expr_renders_boolean_tree() {
        // All -> &&, Any -> ||, with comparison and presence leaves.
        let condition = CsilDependsCondition::Any(vec![
            CsilDependsCondition::All(vec![
                CsilDependsCondition::Compare {
                    field: "account_type".to_string(),
                    op: Some(CsilDependsCompareOp::Eq),
                    value: Some(CsilLiteralValue::Text("enterprise".to_string())),
                },
                CsilDependsCondition::Compare {
                    field: "seats".to_string(),
                    op: Some(CsilDependsCompareOp::Gt),
                    value: Some(CsilLiteralValue::Integer(5)),
                },
            ]),
            // A bare field is a presence test, no operator.
            CsilDependsCondition::Compare {
                field: "override_flag".to_string(),
                op: None,
                value: None,
            },
        ]);
        assert_eq!(
            render_depends_condition(&condition),
            "account_type == \"enterprise\" && seats > 5 || override_flag"
        );
    }

    #[test]
    fn depends_on_expr_emits_field_comment() {
        // The dependency survives generation as a Go comment on the field.
        let entry = CsilGroupEntry {
            key: Some(CsilGroupKey::Bare("state".to_string())),
            value_type: CsilTypeExpression::Builtin("text".to_string()),
            occurrence: Some(CsilOccurrence::Optional),
            metadata: vec![CsilFieldMetadata::DependsOnExpr(
                CsilDependsCondition::Compare {
                    field: "country".to_string(),
                    op: Some(CsilDependsCompareOp::Ne),
                    value: Some(CsilLiteralValue::Text("US".to_string())),
                },
            )],
            doc_comments: Vec::new(),
        };
        let input = group_input("ShippingForm", vec![entry], HashMap::new());
        let config = GoConfig::from_options(&input.config.options).unwrap();
        let types = super::generate_types(&input, &config, &mut Vec::new())
            .unwrap()
            .expect("types emitted");
        assert!(types.contains("// depends-on: country != \"US\""));
    }

    #[test]
    fn reverse_op_with_null_input_emits_encoder_without_request_param() {
        // `op: <- Event` yields a null input on a Reverse op; it must produce a
        // server-push encoder keyed on the output type and never a request param.
        let push_op = CsilServiceOperation {
            name: "user-joined".to_string(),
            input_type: CsilTypeExpression::Builtin("null".to_string()),
            output_type: CsilTypeExpression::Reference("UserJoinedEvent".to_string()),
            direction: CsilServiceDirection::Reverse,
            position: CsilPosition {
                line: 1,
                column: 1,
                offset: 0,
            },
            doc_comments: Vec::new(),
            wire_id: None,
        };
        let input = input_with_service("ChatService", vec![push_op]);
        let config = GoConfig::from_options(&input.config.options).unwrap();
        let services = super::generate_services(&input, &config, &mut Vec::new())
            .unwrap()
            .expect("services emitted");

        // Push-only op rides the encoder surface, typed by the event it sends.
        assert!(
            services.contains("func EncodeChatServiceUserJoined(codec Codec, msg UserJoinedEvent)")
        );
        // No inbound interface method and no bogus request parameter for a push op.
        assert!(!services.contains("UserJoined(ctx context.Context, req"));
        assert!(!services.contains("UserJoined(ctx context.Context, msg"));
    }

    #[test]
    fn simple_depends_on_emits_field_comment() {
        // The parser keeps `@depends-on(x = "y")` as the simple `DependsOn` form;
        // both a string comparison and a boolean comparison must surface as a Go
        // comment rather than being silently dropped.
        let text_dep = CsilGroupEntry {
            key: Some(CsilGroupKey::Bare("region".to_string())),
            value_type: CsilTypeExpression::Builtin("text".to_string()),
            occurrence: Some(CsilOccurrence::Optional),
            metadata: vec![CsilFieldMetadata::DependsOn {
                field: "country".to_string(),
                value: Some(CsilLiteralValue::Text("US".to_string())),
            }],
            doc_comments: Vec::new(),
        };
        let bool_dep = CsilGroupEntry {
            key: Some(CsilGroupKey::Bare("tax_id".to_string())),
            value_type: CsilTypeExpression::Builtin("text".to_string()),
            occurrence: Some(CsilOccurrence::Optional),
            metadata: vec![CsilFieldMetadata::DependsOn {
                field: "is_business".to_string(),
                value: Some(CsilLiteralValue::Bool(true)),
            }],
            doc_comments: Vec::new(),
        };
        let input = group_input("Address", vec![text_dep, bool_dep], HashMap::new());
        let config = GoConfig::from_options(&input.config.options).unwrap();
        let types = super::generate_types(&input, &config, &mut Vec::new())
            .unwrap()
            .expect("types emitted");
        assert!(types.contains("// depends-on: country == \"US\""));
        assert!(types.contains("// depends-on: is_business == true"));
    }

    #[test]
    fn unidirectional_op_with_null_input_omits_request_param() {
        // `op: -> Event` carries a null input on a unary op; neither the client
        // method nor the interface method should surface a meaningless request
        // parameter the caller would have to pass `nil` for.
        let push_op = CsilServiceOperation {
            name: "ping".to_string(),
            input_type: CsilTypeExpression::Builtin("null".to_string()),
            output_type: CsilTypeExpression::Reference("Pong".to_string()),
            direction: CsilServiceDirection::Unidirectional,
            position: CsilPosition {
                line: 1,
                column: 1,
                offset: 0,
            },
            doc_comments: Vec::new(),
            wire_id: None,
        };
        let mut input = input_with_service("HealthService", vec![push_op]);
        // The typed client decodes the response through the codec, so the success
        // type must be a record; add a `Pong` so the method is emitted.
        input.csil_spec.rules.push(CsilRule {
            name: "Pong".to_string(),
            rule_type: CsilRuleType::GroupDef(CsilGroupExpression {
                compact: false,
                entries: vec![bare_entry(
                    "ok",
                    CsilTypeExpression::Builtin("bool".to_string()),
                )],
            }),
            position: CsilPosition {
                line: 1,
                column: 1,
                offset: 0,
            },
            doc_comments: Vec::new(),
        });
        let config = GoConfig::from_options(&input.config.options).unwrap();

        let services = super::generate_services(&input, &config, &mut Vec::new())
            .unwrap()
            .expect("services emitted");
        assert!(services.contains("Ping(ctx context.Context) (Pong, error)"));
        assert!(!services.contains("Ping(ctx context.Context, req"));

        let client = super::generate_client(&input, &config, &mut Vec::new())
            .unwrap()
            .expect("client emitted");
        assert!(client.contains("func (c *HealthClient) Ping(ctx context.Context) (Pong, error)"));
        assert!(!client.contains("Ping(ctx context.Context, req"));
        // A null input carries no body: the transport gets a nil payload, and the
        // response bytes decode through the codec.
        assert!(client.contains("c.transport.Call(ctx, \"HealthService\", \"ping\", nil)"));
        assert!(client.contains("value, err := DecodePong(csilResp)"));
        assert!(client.contains("return csilZero, &RPCDecodeError{err}"));
        // No operation declares several reply arms, so the seam keeps only Call.
        assert!(!client.contains("CallReply"));
        assert!(!client.contains("WireReply"));
    }

    fn wire_id_input() -> WasmGeneratorInput {
        let mut place = make_op(
            "place-order",
            "Order",
            "Receipt",
            CsilServiceDirection::Unidirectional,
        );
        place.wire_id = Some(7);
        let cancel = make_op(
            "cancel-order",
            "Order",
            "Receipt",
            CsilServiceDirection::Unidirectional,
        );
        let mut input = input_with_service("OrderService", vec![place, cancel]);
        if let CsilRuleType::ServiceDef(service) = &mut input.csil_spec.rules[0].rule_type {
            service.wire_id = Some(3);
        }
        input
    }

    #[test]
    fn wire_ids_emitted_when_present() {
        let input = wire_id_input();
        let config = GoConfig::from_options(&input.config.options).unwrap();
        let services = super::generate_services(&input, &config, &mut Vec::new())
            .unwrap()
            .expect("services emitted");
        assert!(
            services.contains("const OrderServiceServiceWireID uint64 = 3"),
            "expected service ordinal const, got:\n{services}"
        );
        assert!(
            services.contains("const OrderServiceOpPlaceOrderWireID uint64 = 7"),
            "expected operation ordinal const, got:\n{services}"
        );
        // Operation without a wire-id contributes no const.
        assert!(
            !services.contains("CancelOrderWireID"),
            "operation without wire-id must not emit a const"
        );
    }

    #[test]
    fn wire_id_op_named_service_does_not_collide() {
        let mut place = make_op(
            "service",
            "Order",
            "Receipt",
            CsilServiceDirection::Unidirectional,
        );
        place.wire_id = Some(7);
        let mut input = input_with_service("OrderService", vec![place]);
        if let CsilRuleType::ServiceDef(service) = &mut input.csil_spec.rules[0].rule_type {
            service.wire_id = Some(3);
        }
        let config = GoConfig::from_options(&input.config.options).unwrap();
        let services = super::generate_services(&input, &config, &mut Vec::new())
            .unwrap()
            .expect("services emitted");
        // Op `service` becomes OrderServiceOpServiceWireID, distinct from the
        // service const OrderServiceServiceWireID, so Go won't redeclare a name.
        assert!(
            services.contains("const OrderServiceServiceWireID uint64 = 3"),
            "expected service ordinal const, got:\n{services}"
        );
        assert!(
            services.contains("const OrderServiceOpServiceWireID uint64 = 7"),
            "expected distinct op ordinal const, got:\n{services}"
        );
    }

    #[test]
    fn wire_ids_absent_when_unset() {
        let input = input_with_service(
            "OrderService",
            vec![make_op(
                "place-order",
                "Order",
                "Receipt",
                CsilServiceDirection::Unidirectional,
            )],
        );
        let config = GoConfig::from_options(&input.config.options).unwrap();
        let services = super::generate_services(&input, &config, &mut Vec::new())
            .unwrap()
            .expect("services emitted");
        assert!(
            !services.contains("WireID"),
            "no wire-id output when service has no wire-id, got:\n{services}"
        );
    }

    // Build a channel (bidirectional) service carrying `@wire-id` ordinals so the
    // compact-router twin has something to dispatch on.
    fn wire_id_channel_input() -> WasmGeneratorInput {
        let mut play = make_op("play", "User", "User", CsilServiceDirection::Bidirectional);
        play.wire_id = Some(5);
        let mut input = input_with_service("Match", vec![play]);
        if let CsilRuleType::ServiceDef(service) = &mut input.csil_spec.rules[0].rule_type {
            service.wire_id = Some(1);
        }
        input
    }

    #[test]
    fn compact_router_emitted_for_wire_id_channel_service() {
        let input = wire_id_channel_input();
        let config = GoConfig::from_options(&input.config.options).unwrap();
        let services = super::generate_services(&input, &config, &mut Vec::new())
            .unwrap()
            .expect("services emitted");

        // Verbose router stays byte-identical alongside the compact twin.
        assert!(
            services.contains("func RouteMatchChannel(handlers Match, ctx context.Context, codec Codec, method string, data []byte) error"),
            "verbose router expected, got:\n{services}"
        );
        // Compact twin dispatches on the operation ordinal, not the wire name.
        assert!(
            services.contains("func RouteMatchChannelCompact(handlers Match, ctx context.Context, codec Codec, op uint64, data []byte) error"),
            "compact router expected, got:\n{services}"
        );
        assert!(
            services.contains("case 5:"),
            "compact router matches the op ordinal, got:\n{services}"
        );
        assert!(
            services.contains("return handlers.Play(ctx, msg)"),
            "compact router dispatches to the handler, got:\n{services}"
        );
        assert!(
            services.contains("unknown channel ordinal %d"),
            "compact router has an ordinal fallthrough, got:\n{services}"
        );
    }

    #[test]
    fn compact_router_absent_without_wire_id() {
        let input = input_with_service(
            "Match",
            vec![make_op(
                "play",
                "User",
                "User",
                CsilServiceDirection::Bidirectional,
            )],
        );
        let config = GoConfig::from_options(&input.config.options).unwrap();
        let services = super::generate_services(&input, &config, &mut Vec::new())
            .unwrap()
            .expect("services emitted");
        // The verbose router survives; the compact twin must not appear.
        assert!(
            services.contains("func RouteMatchChannel("),
            "verbose router expected, got:\n{services}"
        );
        assert!(
            !services.contains("Compact"),
            "no compact router without wire-ids, got:\n{services}"
        );
    }

    /// Compile the generated codec + typed client and round-trip a corndogs request
    /// through a loopback transport with `go run`. Skips cleanly when no Go toolchain
    /// is on PATH; with one present, this is the real proof the output is usable.
    #[test]
    fn codec_round_trips_through_go() {
        let probe = std::process::Command::new("go").arg("version").output();
        if probe.map(|o| !o.status.success()).unwrap_or(true) {
            eprintln!("skipping: no go toolchain on PATH");
            return;
        }

        let output = super::process_generation(corndogs_input("go-client")).expect("generation ok");

        let dir = std::env::temp_dir().join(format!("csilgen-go-codec-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let api_dir = dir.join("api");
        std::fs::create_dir_all(&api_dir).unwrap();
        for file in &output.files {
            std::fs::write(api_dir.join(&file.path), &file.content).unwrap();
        }
        // A go.mod pinning go 1.18 (the generics floor the codec needs) plus a driver
        // main wiring a loopback transport that decodes the request and re-encodes its
        // task as the response.
        std::fs::write(dir.join("go.mod"), "module csilroundtrip\n\ngo 1.18\n").unwrap();
        std::fs::write(dir.join("main.go"), GO_CODEC_DRIVER).unwrap();

        let run = std::process::Command::new("go")
            .arg("run")
            .arg(".")
            .current_dir(&dir)
            // Keep the build hermetic: never fetch a toolchain or hit the module proxy
            // (the generated code has no third-party deps), and confine the cache.
            .env("GOTOOLCHAIN", "local")
            .env("GOFLAGS", "-mod=mod")
            .env("GOPROXY", "off")
            .env("GO111MODULE", "on")
            .env("GOCACHE", dir.join(".gocache"))
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&run.stdout);
        let stderr = String::from_utf8_lossy(&run.stderr);
        assert!(
            run.status.success(),
            "go run failed:\nstdout:\n{stdout}\nstderr:\n{stderr}"
        );
        assert_eq!(
            stdout.trim(),
            "ok",
            "unexpected output:\nstdout:\n{stdout}\nstderr:\n{stderr}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Run the shared timestamp vectors through the generated Go codec with the
    /// fixture's own peer, so the unit tests and `check.sh go` hold one rule set.
    #[test]
    fn timestamp_codec_passes_shared_vectors() {
        let probe = std::process::Command::new("go").arg("version").output();
        if probe.map(|o| !o.status.success()).unwrap_or(true) {
            eprintln!("skipping: no go toolchain on PATH");
            return;
        }
        let mut input = input_with_service("Unused", vec![]);
        input.csil_spec.service_count = 0;
        input.csil_spec.rules = vec![CsilRule {
            name: "Stamp".to_string(),
            rule_type: CsilRuleType::GroupDef(CsilGroupExpression {
                compact: false,
                entries: vec![bare_entry(
                    "at",
                    CsilTypeExpression::Builtin("timestamp".to_string()),
                )],
            }),
            position: CsilPosition {
                line: 1,
                column: 1,
                offset: 0,
            },
            doc_comments: Vec::new(),
        }];
        let output = super::process_generation(input).expect("generation ok");
        let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../tests/interop/timestamp-vectors")
            .canonicalize()
            .expect("timestamp fixture exists");

        let dir = std::env::temp_dir().join(format!("csilgen-go-stamp-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let api_dir = dir.join("api");
        std::fs::create_dir_all(&api_dir).unwrap();
        for file in output.files.iter().filter(|f| f.path.ends_with(".go")) {
            std::fs::write(api_dir.join(&file.path), &file.content).unwrap();
        }
        std::fs::write(dir.join("go.mod"), "module stampcheck\n\ngo 1.18\n").unwrap();
        std::fs::copy(fixture.join("peer.go"), dir.join("main.go")).unwrap();
        let run = std::process::Command::new("go")
            .arg("run")
            .arg(".")
            .arg(fixture.join("vectors.tsv"))
            .current_dir(&dir)
            .env("GOTOOLCHAIN", "local")
            .env("GOFLAGS", "-mod=mod")
            .env("GOPROXY", "off")
            .env("GO111MODULE", "on")
            .env("GOCACHE", dir.join(".gocache"))
            .output()
            .unwrap();
        assert!(
            run.status.success(),
            "timestamp vectors failed:\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&run.stdout),
            String::from_utf8_lossy(&run.stderr)
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Run the shared epoch vectors through the generated Go codec with the
    /// fixture's own peer, so the unit tests and `check.sh go` hold one rule set.
    #[test]
    fn cddl_time_codec_passes_shared_vectors() {
        let probe = std::process::Command::new("go").arg("version").output();
        if probe.map(|o| !o.status.success()).unwrap_or(true) {
            eprintln!("skipping: no go toolchain on PATH");
            return;
        }
        let mut input = input_with_service("Unused", vec![]);
        input.csil_spec.service_count = 0;
        input.csil_spec.rules = vec![CsilRule {
            name: "Moment".to_string(),
            rule_type: CsilRuleType::GroupDef(CsilGroupExpression {
                compact: false,
                entries: vec![bare_entry(
                    "at",
                    CsilTypeExpression::Builtin("cddl_time".to_string()),
                )],
            }),
            position: CsilPosition {
                line: 1,
                column: 1,
                offset: 0,
            },
            doc_comments: Vec::new(),
        }];
        let output = super::process_generation(input).expect("generation ok");
        let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../tests/interop/epoch-vectors")
            .canonicalize()
            .expect("epoch fixture exists");

        let dir = std::env::temp_dir().join(format!("csilgen-go-epoch-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let api_dir = dir.join("api");
        std::fs::create_dir_all(&api_dir).unwrap();
        for file in output.files.iter().filter(|f| f.path.ends_with(".go")) {
            std::fs::write(api_dir.join(&file.path), &file.content).unwrap();
        }
        std::fs::write(dir.join("go.mod"), "module momentcheck\n\ngo 1.18\n").unwrap();
        std::fs::copy(fixture.join("peer.go"), dir.join("main.go")).unwrap();
        let run = std::process::Command::new("go")
            .arg("run")
            .arg(".")
            .arg(fixture.join("vectors.tsv"))
            .current_dir(&dir)
            .env("GOTOOLCHAIN", "local")
            .env("GOFLAGS", "-mod=mod")
            .env("GOPROXY", "off")
            .env("GO111MODULE", "on")
            .env("GOCACHE", dir.join(".gocache"))
            .output()
            .unwrap();
        assert!(
            run.status.success(),
            "epoch vectors failed:\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&run.stdout),
            String::from_utf8_lossy(&run.stderr)
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A timestamp, cddl_time, or date outside years 0001-9999 has no wire form.
    /// Encode must return an error, also through a slice, and must not panic. A
    /// value that refers to itself must stop at the nesting limit. The driver has
    /// no recover, so a panic or a stack overflow fails the run.
    #[test]
    fn out_of_range_instants_error_on_encode() {
        let probe = std::process::Command::new("go").arg("version").output();
        if probe.map(|o| !o.status.success()).unwrap_or(true) {
            eprintln!("skipping: no go toolchain on PATH");
            return;
        }
        let rule = |name: &str, ty: &str| CsilRule {
            name: name.to_string(),
            rule_type: CsilRuleType::GroupDef(CsilGroupExpression {
                compact: false,
                entries: vec![bare_entry(
                    "at",
                    CsilTypeExpression::Builtin(ty.to_string()),
                )],
            }),
            position: CsilPosition {
                line: 1,
                column: 1,
                offset: 0,
            },
            doc_comments: Vec::new(),
        };
        let mut input = input_with_service("Unused", vec![]);
        input.csil_spec.service_count = 0;
        let mut log = rule("Log", "timestamp");
        log.rule_type = CsilRuleType::GroupDef(CsilGroupExpression {
            compact: false,
            entries: vec![bare_entry(
                "at",
                CsilTypeExpression::Array {
                    element_type: Box::new(CsilTypeExpression::Builtin("timestamp".to_string())),
                    occurrence: None,
                },
            )],
        });
        let mut node = rule("Node", "int");
        node.rule_type = CsilRuleType::GroupDef(CsilGroupExpression {
            compact: false,
            entries: vec![optional_entry(
                "next",
                CsilTypeExpression::Reference("Node".to_string()),
            )],
        });
        input.csil_spec.rules = vec![
            rule("Stamp", "timestamp"),
            rule("Moment", "cddl_time"),
            rule("Day", "date"),
            log,
            node,
        ];
        let output = super::process_generation(input).expect("generation ok");
        let dir = std::env::temp_dir().join(format!("csilgen-go-range-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let api_dir = dir.join("api");
        std::fs::create_dir_all(&api_dir).unwrap();
        for file in output.files.iter().filter(|f| f.path.ends_with(".go")) {
            std::fs::write(api_dir.join(&file.path), &file.content).unwrap();
        }
        std::fs::write(dir.join("go.mod"), "module rangecheck\n\ngo 1.18\n").unwrap();
        std::fs::write(dir.join("main.go"), GO_RANGE_ERROR_DRIVER).unwrap();
        let run = std::process::Command::new("go")
            .arg("run")
            .arg(".")
            .current_dir(&dir)
            .env("GOTOOLCHAIN", "local")
            .env("GOFLAGS", "-mod=mod")
            .env("GOPROXY", "off")
            .env("GO111MODULE", "on")
            .env("GOCACHE", dir.join(".gocache"))
            .output()
            .unwrap();
        assert!(
            run.status.success() && String::from_utf8_lossy(&run.stdout).trim() == "ok",
            "range error driver failed:\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&run.stdout),
            String::from_utf8_lossy(&run.stderr)
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    const GO_RANGE_ERROR_DRIVER: &str = r#"package main

import (
	"fmt"
	"os"
	"strings"
	"time"

	api "rangecheck/api"
)

func main() {
	before := time.Date(0, time.December, 31, 23, 59, 59, 0, time.UTC)
	after := time.Date(10000, time.January, 1, 0, 0, 0, 0, time.UTC)
	edge := time.Date(9999, time.December, 31, 23, 59, 59, 0, time.UTC)
	first := time.Date(1, time.January, 1, 0, 0, 0, 0, time.UTC)
	encode := func(data []byte, err error) error {
		if err == nil && len(data) == 0 {
			return fmt.Errorf("no bytes and no error")
		}
		return err
	}
	cases := []struct {
		name, want string
		err        error
	}{
		{"timestamp in year 0000", "timestamp requires a UTC year from 0001 to 9999", encode(api.EncodeStamp(api.Stamp{At: before}))},
		{"timestamp in year 10000", "timestamp requires a UTC year from 0001 to 9999", encode(api.EncodeStamp(api.Stamp{At: after}))},
		{"cddl_time in year 0000", "cddl_time requires a UTC year from 0001 to 9999", encode(api.EncodeMoment(api.Moment{At: before}))},
		{"cddl_time in year 10000", "cddl_time requires a UTC year from 0001 to 9999", encode(api.EncodeMoment(api.Moment{At: after}))},
		{"date in year 0000", "outside years 0001-9999", encode(api.EncodeDay(api.Day{At: "0000-12-31"}))},
		{"date in year 10000", "invalid date", encode(api.EncodeDay(api.Day{At: "10000-01-01"}))},
		{"date that does not exist", "invalid date", encode(api.EncodeDay(api.Day{At: "2023-02-29"}))},
		{"timestamp in a slice", "timestamp requires a UTC year from 0001 to 9999", encode(api.EncodeLog(api.Log{At: []time.Time{edge, after}}))},
		{"timestamp at 9999", "", encode(api.EncodeStamp(api.Stamp{At: edge}))},
		{"cddl_time at 9999", "", encode(api.EncodeMoment(api.Moment{At: edge}))},
		{"cddl_time at 0001", "", encode(api.EncodeMoment(api.Moment{At: first}))},
		{"date at 0001", "", encode(api.EncodeDay(api.Day{At: "0001-01-01"}))},
		{"date at 9999", "", encode(api.EncodeDay(api.Day{At: "9999-12-31"}))},
		{"timestamps in a slice", "", encode(api.EncodeLog(api.Log{At: []time.Time{first, edge}}))},
	}
	failed := false
	for _, c := range cases {
		switch {
		case c.want == "" && c.err != nil:
			fmt.Printf("FAIL %s: unexpected error %v\n", c.name, c.err)
			failed = true
		case c.want != "" && (c.err == nil || !strings.Contains(c.err.Error(), c.want)):
			fmt.Printf("FAIL %s: error %v, want %q\n", c.name, c.err, c.want)
			failed = true
		}
	}
	loop := api.Node{}
	loop.Next = &loop
	if _, err := api.EncodeNode(loop); err == nil || !strings.Contains(err.Error(), "nesting limit") {
		fmt.Printf("FAIL cyclic value: error %v, want the nesting limit\n", err)
		failed = true
	}
	if _, err := api.DecodeDay([]byte("\xd9\x03\xec\x6a0000-12-31")); err == nil {
		fmt.Println("FAIL decode accepted the date 0000-12-31")
		failed = true
	}
	if failed {
		os.Exit(1)
	}
	fmt.Println("ok")
}
"#;

    /// A handler reply that has no wire form must reach the peer as an internal
    /// failure (status 6), not as a panic or a dropped connection. The server side
    /// is the dispatch the generated reply encoder feeds, over the real transport
    /// library. The typed client must also refuse a request it cannot encode before
    /// it calls the transport.
    #[test]
    fn unencodable_reply_becomes_internal_failure() {
        let probe = std::process::Command::new("go").arg("version").output();
        if probe.map(|o| !o.status.success()).unwrap_or(true) {
            eprintln!("skipping: no go toolchain on PATH");
            return;
        }
        let record = |name: &str, field: &str, ty: &str| CsilRule {
            name: name.to_string(),
            rule_type: CsilRuleType::GroupDef(CsilGroupExpression {
                compact: false,
                entries: vec![bare_entry(
                    field,
                    CsilTypeExpression::Builtin(ty.to_string()),
                )],
            }),
            position: CsilPosition {
                line: 1,
                column: 1,
                offset: 0,
            },
            doc_comments: Vec::new(),
        };
        let mut op = make_op(
            "now",
            "Stamp",
            "Stamp",
            CsilServiceDirection::Unidirectional,
        );
        op.output_type = CsilTypeExpression::Choice(vec![
            CsilTypeExpression::Reference("Stamp".to_string()),
            CsilTypeExpression::Reference("Refusal".to_string()),
        ]);
        let mut input = input_with_service("Clock", vec![op]);
        input.config.target = "go-client".to_string();
        input
            .csil_spec
            .rules
            .push(record("Stamp", "at", "timestamp"));
        input.csil_spec.rules.push(record("Refusal", "code", "int"));
        let output = super::process_generation(input).expect("generation ok");
        let dir = std::env::temp_dir().join(format!("csilgen-go-router-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let api_dir = dir.join("api");
        std::fs::create_dir_all(&api_dir).unwrap();
        for file in output.files.iter().filter(|f| f.path.ends_with(".go")) {
            std::fs::write(api_dir.join(&file.path), &file.content).unwrap();
        }
        let transports = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../transports/go")
            .canonicalize()
            .unwrap();
        std::fs::write(
            dir.join("go.mod"),
            format!(
                "module routercheck\n\ngo 1.26.3\n\n\
                 require github.com/catalystcommunity/csilgen/transports/go v0.0.0\n\n\
                 replace github.com/catalystcommunity/csilgen/transports/go => {}\n",
                transports.display()
            ),
        )
        .unwrap();
        std::fs::write(dir.join("main.go"), GO_ROUTER_FAILURE_DRIVER).unwrap();
        let run = std::process::Command::new("go")
            .arg("run")
            .arg(".")
            .current_dir(&dir)
            .env("GOTOOLCHAIN", "local")
            .env("GOFLAGS", "-mod=mod")
            .env("GOPROXY", "off")
            .env("GO111MODULE", "on")
            .env("GOCACHE", dir.join(".gocache"))
            .output()
            .unwrap();
        assert!(
            run.status.success() && String::from_utf8_lossy(&run.stdout).trim() == "ok",
            "router failure driver failed:\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&run.stdout),
            String::from_utf8_lossy(&run.stderr)
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    const GO_ROUTER_FAILURE_DRIVER: &str = r#"package main

import (
	"context"
	"errors"
	"fmt"
	"os"
	"strings"
	"time"

	transport "github.com/catalystcommunity/csilgen/transports/go"
	api "routercheck/api"
)

// now is a handler whose reply has no timestamp wire form.
func now(context.Context, api.Stamp) (api.Stamp, error) {
	return api.Stamp{At: time.Date(10000, time.January, 1, 0, 0, 0, 0, time.UTC)}, nil
}

// dispatch is the server router: a reply that cannot be encoded is an internal failure.
func dispatch(req *transport.RpcRequest) transport.HandlerOutcome {
	in, err := api.DecodeStamp(req.Payload)
	if err != nil {
		return transport.Transport(transport.StatusMalformedEnvelope, err.Error())
	}
	variant, payload, err := api.EncodeClockNowReply(now(context.Background(), in))
	if err != nil {
		return transport.Transport(transport.StatusInternal, err.Error())
	}
	return transport.Reply(variant, payload)
}

// wire runs one server exchange in memory for each call.
type wire struct {
	calls  int
	server *transport.LoopbackFrameCarrier
}

func (w *wire) Call(ctx context.Context, service, op string, req []byte) ([]byte, error) {
	reply, err := w.CallReply(ctx, service, op, req)
	return reply.Payload, err
}

func (w *wire) CallReply(_ context.Context, service, op string, req []byte) (api.WireReply, error) {
	w.calls++
	envelope, err := transport.NewRpcRequest(service, op, req).Encode()
	if err != nil {
		return api.WireReply{}, err
	}
	w.server.PushInbound(envelope)
	served, err := transport.NewRpcServer(w.server).ServeOne(dispatch)
	if err != nil || !served {
		return api.WireReply{}, fmt.Errorf("server did not answer: %v", err)
	}
	reply, err := transport.DecodeRpcResponse(w.server.TakeOutbound())
	if err != nil {
		return api.WireReply{}, err
	}
	if err := reply.AsTransportError(); err != nil {
		return api.WireReply{}, err
	}
	return api.WireReply{Variant: reply.Variant, Payload: reply.Payload}, nil
}

func fail(msg string, args ...any) {
	fmt.Printf("FAIL: "+msg+"\n", args...)
	os.Exit(1)
}

func main() {
	ctx := context.Background()
	if _, _, err := api.EncodeClockNowReply(now(ctx, api.Stamp{})); err == nil {
		fail("the reply encoder accepted year 10000")
	} else {
		var encodeErr *api.RPCEncodeError
		if !errors.As(err, &encodeErr) {
			fail("reply encode error is %T, want *RPCEncodeError", err)
		}
	}

	w := &wire{server: transport.NewLoopbackFrameCarrier()}
	client := api.NewClockClient(w)
	_, err := client.Now(ctx, api.Stamp{At: time.Date(2026, time.June, 29, 12, 0, 0, 0, time.UTC)})
	var status transport.StatusError
	if !errors.As(err, &status) {
		fail("client error %v, want a transport status", err)
	}
	if status.Code != transport.StatusInternal.Code() || !strings.Contains(status.Message, "timestamp") {
		fail("transport status %d %q, want an internal failure about the timestamp", status.Code, status.Message)
	}

	calls := w.calls
	if _, err := client.Now(ctx, api.Stamp{At: time.Date(0, time.June, 1, 0, 0, 0, 0, time.UTC)}); err == nil {
		fail("the client sent a request with year 0000")
	}
	if w.calls != calls {
		fail("the client called the transport with a request it could not encode")
	}
	fmt.Println("ok")
}
"#;

    /// Values a payload chooses must never make generated code panic or allocate
    /// without bound: a decimal exponent at the int64 limits (String, Cmp) and a
    /// byte-string key in a map whose Go key type is an interface.
    #[test]
    fn payload_chosen_values_never_panic() {
        let probe = std::process::Command::new("go").arg("version").output();
        if probe.map(|o| !o.status.success()).unwrap_or(true) {
            eprintln!("skipping: no go toolchain on PATH");
            return;
        }
        let input = group_input(
            "Bag",
            vec![
                bare_entry("d", CsilTypeExpression::Builtin("decimal".to_string())),
                bare_entry(
                    "m",
                    CsilTypeExpression::Map {
                        key: Box::new(CsilTypeExpression::Builtin("any".to_string())),
                        value: Box::new(CsilTypeExpression::Builtin("int".to_string())),
                        occurrence: None,
                    },
                ),
            ],
            HashMap::new(),
        );
        let output = super::process_generation(input).expect("generation ok");
        let dir = std::env::temp_dir().join(format!("csilgen-go-hostile-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let api_dir = dir.join("api");
        std::fs::create_dir_all(&api_dir).unwrap();
        for file in output.files.iter().filter(|f| f.path.ends_with(".go")) {
            std::fs::write(api_dir.join(&file.path), &file.content).unwrap();
        }
        std::fs::write(dir.join("go.mod"), "module hostilecheck\n\ngo 1.21\n").unwrap();
        std::fs::write(dir.join("main.go"), GO_HOSTILE_VALUES_DRIVER).unwrap();
        let run = std::process::Command::new("go")
            .arg("run")
            .arg(".")
            .current_dir(&dir)
            .env("GOTOOLCHAIN", "local")
            .env("GOFLAGS", "-mod=mod")
            .env("GOPROXY", "off")
            .env("GO111MODULE", "on")
            .env("GOCACHE", dir.join(".gocache"))
            .output()
            .unwrap();
        assert!(
            run.status.success() && String::from_utf8_lossy(&run.stdout).trim() == "ok",
            "hostile values driver failed:\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&run.stdout),
            String::from_utf8_lossy(&run.stderr)
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    const GO_HOSTILE_VALUES_DRIVER: &str = r#"package main

import (
	"bytes"
	"fmt"
	"math"
	"math/big"
	"os"

	api "hostilecheck/api"
)

var failed bool

func check(cond bool, msg string, args ...any) {
	if !cond {
		fmt.Printf("FAIL: "+msg+"\n", args...)
		failed = true
	}
}

func dec(s string) api.CsilDecimal {
	d, err := api.ParseCsilDecimal(s)
	check(err == nil, "parse %q: %v", s, err)
	return d
}

func main() {
	low := api.CsilDecimal{Exponent: math.MinInt64, Mantissa: big.NewInt(5)}
	high := api.CsilDecimal{Exponent: math.MaxInt64, Mantissa: big.NewInt(5)}
	data, err := api.EncodeBag(api.Bag{D: low, M: map[any]int64{"k": 1}})
	check(err == nil, "encode: %v", err)
	back, err := api.DecodeBag(data)
	check(err == nil, "decode: %v", err)
	check(back.D.Exponent == math.MinInt64, "exponent %d", back.D.Exponent)

	check(back.D.String() == "5e-9223372036854775808", "String %q", back.D.String())
	check(high.String() == "5e9223372036854775807", "String %q", high.String())
	check(dec("5e-9223372036854775808").Cmp(low) == 0, "exponent form does not round-trip")
	check(low.Cmp(high) == -1 && high.Cmp(low) == 1, "extreme exponents compare")
	check(high.Cmp(api.CsilDecimal{Exponent: math.MaxInt64, Mantissa: big.NewInt(-5)}) == 1, "sign wins")
	check(dec("1.50").Cmp(dec("1.5")) == 0, "1.50 == 1.5")
	check(dec("10").Cmp(api.CsilDecimal{Exponent: 1, Mantissa: big.NewInt(1)}) == 0, "10 == 1e1")
	check(dec("0.999").Cmp(dec("1")) == -1, "0.999 < 1")
	check(dec("-2").Cmp(dec("1")) == -1, "-2 < 1")
	check(dec("-0.5").Cmp(dec("-0.25")) == -1, "-0.5 < -0.25")
	check(dec("0").Cmp(api.CsilDecimal{}) == 0, "0 == zero value")
	check(dec("12.5e3").Cmp(dec("12500")) == 0, "12.5e3 == 12500")
	for _, bad := range []string{"+-5", "1.2.3", "5e", "5e99999999999999999999", "1-2"} {
		_, err := api.ParseCsilDecimal(bad)
		check(err != nil, "parse accepted %q", bad)
	}

	// A text key "k" becomes the byte string h'6b', which Go cannot hash as any.
	hostile := bytes.Replace(data, []byte("\x61k"), []byte("\x41k"), 1)
	check(!bytes.Equal(hostile, data), "map key not found in the encoded bytes")
	_, err = api.DecodeBag(hostile)
	check(err != nil, "decode accepted a byte-string key of type any")

	if failed {
		os.Exit(1)
	}
	fmt.Println("ok")
}
"#;

    const GO_CODEC_DRIVER: &str = r#"package main

import (
	"bytes"
	"context"
	"fmt"
	"os"

	"csilroundtrip/api"
)

// loopback is a "server" on the far side of the dumb byte seam: it decodes the
// typed request, then encodes its task as the typed response, exercising both
// decode and encode across the transport boundary.
type loopback struct{}

func (loopback) Call(ctx context.Context, service, op string, req []byte) ([]byte, error) {
	if service != "CorndogsService" || op != "submit-task" {
		return nil, fmt.Errorf("unexpected route %s/%s", service, op)
	}
	in, err := api.DecodeSubmitTaskRequest(req)
	if err != nil {
		return nil, err
	}
	return api.EncodeTask(in.Task)
}

// submit-task declares a ServiceError arm, so the client asks for the variant.
func (l loopback) CallReply(ctx context.Context, service, op string, req []byte) (api.WireReply, error) {
	payload, err := l.Call(ctx, service, op, req)
	variant := "Task"
	return api.WireReply{Variant: &variant, Payload: payload}, err
}

func check(cond bool, msg string) {
	if !cond {
		fmt.Println("FAIL:", msg)
		os.Exit(1)
	}
}

func must(err error) {
	if err != nil {
		fmt.Println("ERR:", err)
		os.Exit(1)
	}
}

func enc(data []byte, err error) []byte {
	must(err)
	return data
}

func main() {
	prio := int64(7)
	task := api.Task{
		Uuid:         "u-123",
		CurrentState: "PENDING",
		Payload:      []byte{0xde, 0xad, 0xbe},
		Priority:     &prio,
		Labels:       map[string]int64{"a": 1, "b": 2},
		Tags:         []string{"x", "y"},
		QueueCounts:  api.StringInt64Map{"q1": 3, "q2": 1},
		StateCounts:  api.QueueAndStateCountsMap{"q1": {Count: 5}},
	}
	req := api.SubmitTaskRequest{Task: task, Queue: "default"}

	// Direct codec round-trip through the nested record.
	back, err := api.DecodeSubmitTaskRequest(enc(api.EncodeSubmitTaskRequest(req)))
	must(err)
	check(back.Task.Uuid == "u-123", "uuid")
	check(bytes.Equal(back.Task.Payload, []byte{0xde, 0xad, 0xbe}), "payload")
	check(back.Task.Priority != nil && *back.Task.Priority == 7, "priority")
	check(len(back.Task.Labels) == 2 && back.Task.Labels["a"] == 1 && back.Task.Labels["b"] == 2, "labels")
	check(len(back.Task.Tags) == 2 && back.Task.Tags[0] == "x" && back.Task.Tags[1] == "y", "tags")
	check(back.Queue == "default", "queue")
	// Named map aliases must round-trip their entries, not drop them (the regression).
	check(len(back.Task.QueueCounts) == 2 && back.Task.QueueCounts["q1"] == 3 && back.Task.QueueCounts["q2"] == 1, "queue_counts map alias")
	check(len(back.Task.StateCounts) == 1 && back.Task.StateCounts["q1"].Count == 5, "state_counts map-of-record alias")

	// An absent optional must round-trip to nil, not a zero value.
	task2 := task
	task2.Priority = nil
	back2, err := api.DecodeSubmitTaskRequest(enc(api.EncodeSubmitTaskRequest(api.SubmitTaskRequest{Task: task2, Queue: "q"})))
	must(err)
	check(back2.Task.Priority == nil, "absent optional nil")

	// Typed client round-trip over the loopback carrier.
	client := api.NewCorndogsClient(loopback{})
	resp, err := client.SubmitTask(context.Background(), req)
	must(err)
	check(resp.Uuid == "u-123", "client uuid")
	check(bytes.Equal(resp.Payload, []byte{0xde, 0xad, 0xbe}), "client payload")
	check(resp.Priority != nil && *resp.Priority == 7, "client priority")
	check(len(resp.Tags) == 2 && resp.Tags[1] == "y", "client tags")

	fmt.Println("ok")
}
"#;

    /// Torture spec for inline-choice codec coverage: a record field typed as an
    /// inline MIXED choice whose trailing arm carries a `.default` control
    /// operator (general `text` arm + literal arms, one Constrained-wrapped —
    /// the confirmed silent-data-loss bug, `cborNull{}` on encode), a record
    /// field typed as an inline ALL-LITERAL choice (an enum), a field
    /// referencing a NAMED MIXED choice matching the task's own illustrative
    /// example verbatim (`text / "low" / "high" .default "normal"`), and a
    /// field referencing a NAMED ALL-LITERAL choice with the same
    /// trailing-`.default` shape. The parser attaches `.default` to the
    /// immediately preceding literal (`Constrained { base_type: Literal(..),
    /// .. }`), so classification must strip that wrapper everywhere a choice
    /// arm's literal-ness is inspected, or the wrapped arm is misclassified as
    /// a second "general" (non-literal) arm.
    fn torture_choice_input() -> WasmGeneratorInput {
        let pos = || CsilPosition {
            line: 1,
            column: 1,
            offset: 0,
        };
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
            position: pos(),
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
            position: pos(),
            doc_comments: Vec::new(),
        };
        let torture = CsilRule {
            name: "Torture".to_string(),
            rule_type: CsilRuleType::GroupDef(CsilGroupExpression {
                compact: false,
                entries: vec![
                    bare_entry(
                        "mixed_choice",
                        CsilTypeExpression::Choice(vec![
                            text(),
                            lit("not_found"),
                            default_lit("permission_denied", "permission_denied"),
                        ]),
                    ),
                    bare_entry(
                        "enum_choice",
                        CsilTypeExpression::Choice(vec![lit("red"), lit("green"), lit("blue")]),
                    ),
                    bare_entry("grade", CsilTypeExpression::Reference("Grade".to_string())),
                    bare_entry(
                        "priority",
                        CsilTypeExpression::Reference("Priority".to_string()),
                    ),
                ],
            }),
            position: pos(),
            doc_comments: Vec::new(),
        };
        WasmGeneratorInput {
            csil_spec: CsilSpecSerialized {
                rules: vec![grade, priority, torture],
                source_content: None,
                service_count: 0,
                fields_with_metadata_count: 0,
                declared_names: Default::default(),
            },
            config: GeneratorConfig {
                target: "go".to_string(),
                output_dir: "/tmp".to_string(),
                options: HashMap::new(),
            },
            generator_metadata: GeneratorMetadata {
                name: "go".to_string(),
                version: "1.0.0".to_string(),
                description: String::new(),
                target: "go".to_string(),
                capabilities: vec![],
                author: None,
                homepage: None,
            },
        }
    }

    #[test]
    fn inline_choice_fields_round_trip_and_stay_gofmt_clean() {
        let probe = std::process::Command::new("go").arg("version").output();
        if probe.map(|o| !o.status.success()).unwrap_or(true) {
            eprintln!("skipping: no go toolchain on PATH");
            return;
        }

        let output = super::process_generation(torture_choice_input()).expect("generation ok");

        let dir = std::env::temp_dir().join(format!("csilgen-go-choice-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let api_dir = dir.join("api");
        std::fs::create_dir_all(&api_dir).unwrap();
        for file in &output.files {
            std::fs::write(api_dir.join(&file.path), &file.content).unwrap();
        }
        std::fs::write(dir.join("go.mod"), "module csilchoice\n\ngo 1.18\n").unwrap();
        std::fs::write(dir.join("main.go"), GO_CHOICE_DRIVER).unwrap();

        // Gate: every regenerated .go file must be gofmt-clean.
        match std::process::Command::new("gofmt")
            .arg("-l")
            .arg(&api_dir)
            .output()
        {
            Ok(listing) => {
                let unformatted = String::from_utf8_lossy(&listing.stdout);
                assert!(
                    unformatted.trim().is_empty(),
                    "gofmt -l found unformatted files:\n{unformatted}"
                );
            }
            Err(_) => eprintln!("skipping gofmt -l check: no gofmt on PATH"),
        }

        let run = std::process::Command::new("go")
            .arg("run")
            .arg(".")
            .current_dir(&dir)
            .env("GOTOOLCHAIN", "local")
            .env("GOFLAGS", "-mod=mod")
            .env("GOPROXY", "off")
            .env("GO111MODULE", "on")
            .env("GOCACHE", dir.join(".gocache"))
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&run.stdout);
        let stderr = String::from_utf8_lossy(&run.stderr);
        assert!(
            run.status.success(),
            "go run failed:\nstdout:\n{stdout}\nstderr:\n{stderr}"
        );
        assert_eq!(
            stdout.trim(),
            "ok",
            "unexpected output:\nstdout:\n{stdout}\nstderr:\n{stderr}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    const GO_CHOICE_DRIVER: &str = r#"package main

import (
	"fmt"
	"os"

	"csilchoice/api"
)

func check(cond bool, msg string) {
	if !cond {
		fmt.Println("FAIL:", msg)
		os.Exit(1)
	}
}

func must(err error) {
	if err != nil {
		fmt.Println("ERR:", err)
		os.Exit(1)
	}
}

func enc(data []byte, err error) []byte {
	must(err)
	return data
}

func main() {
	// A literal arm ("not_found") wins over the general `text` arm on encode
	// (literal-first precedence) and must still round-trip byte-for-byte — the
	// confirmed bug silently replaced this field with `cborNull{}` on encode,
	// which would surface here as a decode failure or an empty string.
	t1 := api.Torture{MixedChoice: "not_found", EnumChoice: "red", Grade: "low", Priority: "low"}
	back1, err := api.DecodeTorture(enc(api.EncodeTorture(t1)))
	must(err)
	check(back1.MixedChoice == "not_found", "mixed_choice literal round-trip")
	check(back1.EnumChoice == "red", "enum_choice round-trip")
	check(back1.Grade == "low", "grade round-trip (non-default arm)")
	check(back1.Priority == "low", "priority round-trip (non-default arm)")

	// A value matching no literal arm falls back to the general `text` arm, for
	// both the inline mixed_choice field and the named Grade union.
	t2 := api.Torture{MixedChoice: "some other reason", EnumChoice: "blue", Grade: "something_else", Priority: "high"}
	back2, err := api.DecodeTorture(enc(api.EncodeTorture(t2)))
	must(err)
	check(back2.MixedChoice == "some other reason", "mixed_choice general-arm round-trip")
	check(back2.EnumChoice == "blue", "enum_choice round-trip 2")
	check(back2.Grade == "something_else", "grade general-arm round-trip")
	// Priority's trailing `.default "high"` arm is still a plain literal enum
	// member on the wire — bare text, not a tagged sum — and must still
	// classify (and round-trip) as an enum member despite the `.default`
	// control-operator wrapper the parser attaches to it.
	check(back2.Priority == "high", "priority round-trip (default-constrained arm)")

	// The Constrained-wrapped literal arm itself ("permission_denied" on
	// mixed_choice, "high" on Grade) must still classify and encode like a bare
	// literal arm: its own declared index, not folded into (or shadowed by) the
	// general arm.
	t3 := api.Torture{MixedChoice: "permission_denied", EnumChoice: "green", Grade: "high", Priority: "low"}
	back3, err := api.DecodeTorture(enc(api.EncodeTorture(t3)))
	must(err)
	check(back3.MixedChoice == "permission_denied", "mixed_choice default-constrained literal arm round-trip")
	check(back3.EnumChoice == "green", "enum bare-wire round-trip")
	check(back3.Grade == "high", "grade default-constrained literal arm round-trip")

	fmt.Println("ok")
}
"#;

    /// Enum decode must validate wire-value membership in the declared literal set
    /// (parity with the python/ocaml/php/ruby/elixir codecs' `_csil_decode_enum`-style
    /// check), for both a named enum reached through the `codec_aliases` alias path
    /// (`Priority`) and an inline enum decoded straight from `Choice` (`enum_choice`
    /// on `Torture`). A well-typed-but-undeclared value (`"purple"` for a text enum,
    /// or an out-of-range int for an int enum) must fail decode; every declared
    /// member must still round-trip.
    #[test]
    fn enum_decode_rejects_out_of_set_value() {
        let probe = std::process::Command::new("go").arg("version").output();
        if probe.map(|o| !o.status.success()).unwrap_or(true) {
            eprintln!("skipping: no go toolchain on PATH");
            return;
        }

        let output = super::process_generation(torture_choice_input()).expect("generation ok");

        let dir = std::env::temp_dir().join(format!("csilgen-go-enumval-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let api_dir = dir.join("api");
        std::fs::create_dir_all(&api_dir).unwrap();
        for file in &output.files {
            std::fs::write(api_dir.join(&file.path), &file.content).unwrap();
        }
        std::fs::write(dir.join("go.mod"), "module csilenumval\n\ngo 1.18\n").unwrap();
        std::fs::write(dir.join("main.go"), GO_ENUM_MEMBERSHIP_DRIVER).unwrap();

        let run = std::process::Command::new("go")
            .arg("run")
            .arg(".")
            .current_dir(&dir)
            .env("GOTOOLCHAIN", "local")
            .env("GOFLAGS", "-mod=mod")
            .env("GOPROXY", "off")
            .env("GO111MODULE", "on")
            .env("GOCACHE", dir.join(".gocache"))
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&run.stdout);
        let stderr = String::from_utf8_lossy(&run.stderr);
        assert!(
            run.status.success(),
            "go run failed:\nstdout:\n{stdout}\nstderr:\n{stderr}"
        );
        assert_eq!(
            stdout.trim(),
            "ok",
            "unexpected output:\nstdout:\n{stdout}\nstderr:\n{stderr}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    const GO_ENUM_MEMBERSHIP_DRIVER: &str = r#"package main

import (
	"bytes"
	"fmt"
	"os"

	"csilenumval/api"
)

func check(cond bool, msg string) {
	if !cond {
		fmt.Println("FAIL:", msg)
		os.Exit(1)
	}
}

func mustFail(err error, msg string) {
	if err == nil {
		fmt.Println("FAIL (expected error):", msg)
		os.Exit(1)
	}
}

func must(err error) {
	if err != nil {
		fmt.Println("ERR:", err)
		os.Exit(1)
	}
}

func enc(data []byte, err error) []byte {
	must(err)
	return data
}

func main() {
	valid := api.Torture{MixedChoice: "not_found", EnumChoice: "red", Grade: "low", Priority: "high"}
	data, err := api.EncodeTorture(valid)
	must(err)
	back, err := api.DecodeTorture(data)
	must(err)
	check(back.EnumChoice == "red", "valid enum_choice member round-trips")
	check(back.Priority == "high", "valid named-enum (Priority) member round-trips")

	// Encode refuses an out-of-set value, so no peer gets bytes it must refuse.
	_, err = api.EncodeTorture(api.Torture{MixedChoice: "not_found", EnumChoice: "red", Grade: "low", Priority: api.Priority("medium")})
	mustFail(err, "out-of-set Priority value \"medium\" must fail encode")
	_, err = api.EncodeTorture(api.Torture{MixedChoice: "not_found", EnumChoice: "purple", Grade: "low", Priority: "high"})
	mustFail(err, "out-of-set enum_choice value \"purple\" must fail encode")

	// A named enum (Priority) reached through the codec_aliases alias path: a
	// well-typed string that is NOT one of "low"/"high" must fail decode rather
	// than pass through unchecked. The bytes come from a valid encode with the
	// member text replaced, because the encoder refuses the value itself.
	badPriority := bytes.Replace(data, []byte("\x64high"), []byte("\x64huge"), 1)
	check(!bytes.Equal(badPriority, data), "Priority member text found in the encoded bytes")
	_, err = api.DecodeTorture(badPriority)
	mustFail(err, "out-of-set Priority value \"huge\" must fail decode")

	// An inline (hoisted) enum field: same contract, no named alias involved.
	badEnumChoice := bytes.Replace(data, []byte("\x63red"), []byte("\x63tan"), 1)
	check(!bytes.Equal(badEnumChoice, data), "enum_choice member text found in the encoded bytes")
	_, err = api.DecodeTorture(badEnumChoice)
	mustFail(err, "out-of-set enum_choice value \"tan\" must fail decode")

	fmt.Println("ok")
}
"#;

    /// Spec for the confirmed inline-GROUP data-loss bug: a direct inline-group
    /// field (`Widget.detail`, mirroring `examples/multi-file/mixed/standalone.csil`'s
    /// pinned `metadata: { created: int, version: text }` shape) and an
    /// array-of-inline-group field (`Widget.tags`). Before `hoist_inline_groups`,
    /// `go_enc_value`/`go_dec_func` had no `Group` arm: both fields silently
    /// encoded as `cborNull{}`/`[]` and decoded to their zero value.
    fn inline_group_input() -> WasmGeneratorInput {
        let pos = || CsilPosition {
            line: 1,
            column: 1,
            offset: 0,
        };
        let text = || CsilTypeExpression::Builtin("text".to_string());
        let int = || CsilTypeExpression::Builtin("int".to_string());
        let detail_group = CsilTypeExpression::Group(CsilGroupExpression {
            compact: false,
            entries: vec![bare_entry("created", int()), bare_entry("version", text())],
        });
        let tag_group = CsilTypeExpression::Group(CsilGroupExpression {
            compact: false,
            entries: vec![bare_entry("key", text()), bare_entry("count", int())],
        });
        let widget = CsilRule {
            name: "Widget".to_string(),
            rule_type: CsilRuleType::GroupDef(CsilGroupExpression {
                compact: false,
                entries: vec![
                    bare_entry("name", text()),
                    bare_entry("detail", detail_group),
                    CsilGroupEntry {
                        key: Some(CsilGroupKey::Bare("tags".to_string())),
                        value_type: CsilTypeExpression::Array {
                            element_type: Box::new(tag_group),
                            occurrence: None,
                        },
                        occurrence: None,
                        metadata: vec![],
                        doc_comments: vec![],
                    },
                ],
            }),
            position: pos(),
            doc_comments: Vec::new(),
        };
        WasmGeneratorInput {
            csil_spec: CsilSpecSerialized {
                rules: vec![widget],
                source_content: None,
                service_count: 0,
                fields_with_metadata_count: 0,
                declared_names: Default::default(),
            },
            config: GeneratorConfig {
                target: "go".to_string(),
                output_dir: "/tmp".to_string(),
                options: HashMap::new(),
            },
            generator_metadata: GeneratorMetadata {
                name: "go".to_string(),
                version: "1.0.0".to_string(),
                description: String::new(),
                target: "go".to_string(),
                capabilities: vec![],
                author: None,
                homepage: None,
            },
        }
    }

    #[test]
    fn inline_group_fields_hoist_to_named_records_not_null() {
        let output = super::process_generation(inline_group_input()).expect("generation ok");
        let types = &output
            .files
            .iter()
            .find(|f| f.path == "types.gen.go")
            .expect("types file")
            .content;
        // The synthesized records exist as real named structs, not `interface{}`.
        assert!(
            types.contains("type WidgetDetail struct"),
            "expected a hoisted WidgetDetail record, got:\n{types}"
        );
        assert!(
            types.contains("type WidgetTagsItem struct"),
            "expected a hoisted WidgetTagsItem record, got:\n{types}"
        );
        assert!(
            types.contains("Detail   WidgetDetail")
                || types.contains("Detail WidgetDetail")
                || types.contains("Detail    WidgetDetail"),
            "expected Widget.Detail to be typed WidgetDetail, got:\n{types}"
        );

        let codec = &output
            .files
            .iter()
            .find(|f| f.path == "codec.gen.go")
            .expect("codec file")
            .content;
        // The confirmed bug: before the fix, the field's encoder was `cborNull{}`.
        assert!(
            !codec.contains(r#"cborEntry{cborText("detail"), cborNull{}}"#),
            "detail field must not silently encode as null, got:\n{codec}"
        );
        assert!(
            codec.contains("csilEncWidgetDetail") && codec.contains("csilDecWidgetDetail"),
            "expected a real WidgetDetail codec pair, got:\n{codec}"
        );
    }

    #[test]
    fn inline_group_fields_round_trip_through_go() {
        let probe = std::process::Command::new("go").arg("version").output();
        if probe.map(|o| !o.status.success()).unwrap_or(true) {
            eprintln!("skipping: no go toolchain on PATH");
            return;
        }

        let output = super::process_generation(inline_group_input()).expect("generation ok");

        let dir =
            std::env::temp_dir().join(format!("csilgen-go-inlinegroup-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let api_dir = dir.join("api");
        std::fs::create_dir_all(&api_dir).unwrap();
        for file in &output.files {
            std::fs::write(api_dir.join(&file.path), &file.content).unwrap();
        }
        std::fs::write(dir.join("go.mod"), "module csilinlinegroup\n\ngo 1.18\n").unwrap();
        std::fs::write(dir.join("main.go"), GO_INLINE_GROUP_DRIVER).unwrap();

        // Gate: every regenerated .go file must be gofmt-clean.
        match std::process::Command::new("gofmt")
            .arg("-l")
            .arg(&api_dir)
            .output()
        {
            Ok(listing) => {
                let dirty = String::from_utf8_lossy(&listing.stdout);
                assert!(
                    dirty.trim().is_empty(),
                    "gofmt -l reports unformatted files:\n{dirty}"
                );
            }
            Err(e) => eprintln!("skipping gofmt check: {e}"),
        }

        let run = std::process::Command::new("go")
            .arg("run")
            .arg(".")
            .current_dir(&dir)
            .env("GOTOOLCHAIN", "local")
            .env("GOFLAGS", "-mod=mod")
            .env("GOPROXY", "off")
            .env("GO111MODULE", "on")
            .env("GOCACHE", dir.join(".gocache"))
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&run.stdout);
        let stderr = String::from_utf8_lossy(&run.stderr);
        assert!(
            run.status.success(),
            "go run failed:\nstdout:\n{stdout}\nstderr:\n{stderr}"
        );
        assert_eq!(
            stdout.trim(),
            "ok",
            "unexpected output:\nstdout:\n{stdout}\nstderr:\n{stderr}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    const GO_INLINE_GROUP_DRIVER: &str = r#"package main

import (
	"fmt"
	"os"

	"csilinlinegroup/api"
)

func check(cond bool, msg string) {
	if !cond {
		fmt.Println("FAIL:", msg)
		os.Exit(1)
	}
}

func must(err error) {
	if err != nil {
		fmt.Println("ERR:", err)
		os.Exit(1)
	}
}

func enc(data []byte, err error) []byte {
	must(err)
	return data
}

func main() {
	w := api.Widget{
		Name: "gizmo",
		Detail: api.WidgetDetail{
			Created: 2024,
			Version: "v1",
		},
		Tags: []api.WidgetTagsItem{
			{Key: "color", Count: 3},
			{Key: "size", Count: 7},
		},
	}
	back, err := api.DecodeWidget(enc(api.EncodeWidget(w)))
	must(err)
	// The confirmed bug: these fields silently decoded to their zero value
	// (Detail == WidgetDetail{}, Tags == nil) before the inline-group hoist fix.
	check(back.Detail.Created == 2024, "inline-group field: created")
	check(back.Detail.Version == "v1", "inline-group field: version")
	check(len(back.Tags) == 2, "array-of-inline-group: length")
	check(back.Tags[0].Key == "color" && back.Tags[0].Count == 3, "array-of-inline-group[0]")
	check(back.Tags[1].Key == "size" && back.Tags[1].Count == 7, "array-of-inline-group[1]")

	fmt.Println("ok")
}
"#;

    /// Pascal-collision regression (Finding (a) in `crates/csilgen-common/src/
    /// hoist.rs`'s own test suite, recast for Go's group-only hoisting): an
    /// existing rule named `UserData` and a synthesized name `User_data` (owner
    /// `User`, inline-group field `data`) pascal-collide — both canonicalize to
    /// `"userdata"`. The shared hoister's case-insensitive reservation must catch
    /// this and disambiguate the later one, or this generator would emit two Go
    /// declarations for the same exported identifier (`UserData` twice — does not
    /// compile).
    #[test]
    fn hoisted_inline_group_name_disambiguates_against_existing_collision() {
        let pos = || CsilPosition {
            line: 1,
            column: 1,
            offset: 0,
        };
        let text = || CsilTypeExpression::Builtin("text".to_string());
        let user_data = CsilRule {
            name: "UserData".to_string(),
            rule_type: CsilRuleType::GroupDef(CsilGroupExpression {
                compact: false,
                entries: vec![bare_entry("value", text())],
            }),
            position: pos(),
            doc_comments: Vec::new(),
        };
        // `User.data` is an inline group, so it hoists to a synthesized rule named
        // `User_data` — which pascal-collides with `UserData` above.
        let user = CsilRule {
            name: "User".to_string(),
            rule_type: CsilRuleType::GroupDef(CsilGroupExpression {
                compact: false,
                entries: vec![bare_entry(
                    "data",
                    CsilTypeExpression::Group(CsilGroupExpression {
                        compact: false,
                        entries: vec![bare_entry("x", text())],
                    }),
                )],
            }),
            position: pos(),
            doc_comments: Vec::new(),
        };
        let input = WasmGeneratorInput {
            csil_spec: CsilSpecSerialized {
                rules: vec![user_data, user],
                source_content: None,
                service_count: 0,
                fields_with_metadata_count: 0,
                declared_names: Default::default(),
            },
            config: GeneratorConfig {
                target: "go".to_string(),
                output_dir: "/tmp".to_string(),
                options: HashMap::new(),
            },
            generator_metadata: GeneratorMetadata {
                name: "go".to_string(),
                version: "1.0.0".to_string(),
                description: String::new(),
                target: "go".to_string(),
                capabilities: vec![],
                author: None,
                homepage: None,
            },
        };
        let output = super::process_generation(input).expect("generation ok");
        let types = &output
            .files
            .iter()
            .find(|f| f.path == "types.gen.go")
            .expect("types file")
            .content;
        // Both records exist, under distinct Go type names — `UserData` survives
        // unchanged, and the synthesized name must NOT also render as `UserData`.
        let user_data_count = types.matches("type UserData struct").count();
        assert_eq!(
            user_data_count, 1,
            "UserData must be declared exactly once (no duplicate from the hoisted \
             field), got:\n{types}"
        );
        assert!(
            types.contains("type User struct"),
            "expected the User record, got:\n{types}"
        );
    }

    #[test]
    fn non_record_op_boundaries_get_client_methods_and_per_op_codecs() {
        let pos = || CsilPosition {
            line: 1,
            column: 1,
            offset: 0,
        };
        let r#ref = |n: &str| CsilTypeExpression::Reference(n.to_string());
        let alias = |name: &str, ty: CsilTypeExpression| CsilRule {
            name: name.to_string(),
            rule_type: CsilRuleType::TypeDef(ty),
            position: pos(),
            doc_comments: Vec::new(),
        };
        let member = CsilRule {
            name: "Member".to_string(),
            rule_type: CsilRuleType::GroupDef(CsilGroupExpression {
                compact: false,
                entries: vec![
                    bare_entry("id", r#ref("MemberID")),
                    bare_entry("name", CsilTypeExpression::Builtin("text".to_string())),
                ],
            }),
            position: pos(),
            doc_comments: Vec::new(),
        };
        let op = |name: &str, input: CsilTypeExpression, output: CsilTypeExpression| {
            CsilServiceOperation {
                name: name.to_string(),
                input_type: input,
                output_type: output,
                direction: CsilServiceDirection::Unidirectional,
                position: pos(),
                doc_comments: Vec::new(),
                wire_id: None,
            }
        };
        let arr = |elem: CsilTypeExpression| CsilTypeExpression::Array {
            element_type: Box::new(elem),
            occurrence: None,
        };
        let svc = CsilRule {
            name: "MemberService".to_string(),
            rule_type: CsilRuleType::ServiceDef(CsilServiceDefinition {
                operations: vec![
                    op("create-member", r#ref("Member"), r#ref("Member")),
                    op("get-member", r#ref("MemberID"), r#ref("Member")),
                    op("list-members", r#ref("Member"), arr(r#ref("Member"))),
                    op(
                        "delete-task",
                        r#ref("MemberID"),
                        CsilTypeExpression::Builtin("bool".to_string()),
                    ),
                ],
                wire_id: None,
            }),
            position: pos(),
            doc_comments: Vec::new(),
        };
        let input = WasmGeneratorInput {
            csil_spec: CsilSpecSerialized {
                rules: vec![
                    alias("MemberID", CsilTypeExpression::Builtin("text".to_string())),
                    member,
                    svc,
                ],
                source_content: None,
                service_count: 1,
                fields_with_metadata_count: 0,
                declared_names: Default::default(),
            },
            config: GeneratorConfig {
                target: "go-client".to_string(),
                output_dir: "/tmp".to_string(),
                options: HashMap::new(),
            },
            generator_metadata: GeneratorMetadata {
                name: "go".to_string(),
                version: "1.0.0".to_string(),
                description: String::new(),
                target: "go".to_string(),
                capabilities: vec![],
                author: None,
                homepage: None,
            },
        };
        let config = GoConfig::from_options(&input.config.options).unwrap();

        let client = super::generate_client(&input, &config, &mut Vec::new())
            .unwrap()
            .expect("client emitted");
        // Every op gets a method — scalar-id request, bare-array and scalar responses included.
        assert!(client.contains(
            "func (c *MemberClient) GetMember(ctx context.Context, req MemberID) (Member, error)"
        ));
        assert!(client.contains(
            "func (c *MemberClient) ListMembers(ctx context.Context, req Member) ([]Member, error)"
        ));
        assert!(client.contains(
            "func (c *MemberClient) DeleteTask(ctx context.Context, req MemberID) (bool, error)"
        ));
        // No op is dropped with a note anymore.
        assert!(!client.contains("handle it manually"));
        // Record boundary keeps its `Encode<T>`/`Decode<T>` wrapper; non-record rides per-op helpers.
        assert!(client.contains("csilReq, csilErr := EncodeMember(req)"));
        assert!(client.contains("csilReq, csilErr := EncodeMemberGetMemberRequest(req)"));
        assert!(client.contains("DecodeMemberListMembersResponse(csilResp)"));

        let codec = super::generate_codec(&input, &config).expect("codec emitted");
        // Per-op helpers for non-record shapes are exported, so a server in another
        // package can compose decode(request)/encode(response) for every op.
        assert!(
            codec.contains("func DecodeMemberGetMemberRequest(csilData []byte) (MemberID, error)")
        );
        assert!(
            codec.contains("func EncodeMemberListMembersResponse(csilV []Member) ([]byte, error)")
        );
        assert!(codec.contains("func EncodeMemberDeleteTaskResponse(csilV bool) ([]byte, error)"));
    }

    // ---- gofmt-fixpoint rendering ----
    //
    // These pin the emitted text to what `gofmt -w` settles on, so a fresh regen
    // over unchanged CSIL produces a zero diff against checked-in output. The
    // expected strings were captured from real gofmt (go1.26) fixpoints.

    #[test]
    fn go_closure_respects_gofmt_one_line_budget() {
        // gofmt keeps a func literal on one line while header+body <= 100.
        let sig = "f".repeat(50);
        let at_budget = go_closure(&sig, &["s".repeat(50)], 1);
        assert_eq!(at_budget, format!("{sig} {{ {} }}", "s".repeat(50)));
        let over_budget = go_closure(&sig, &["s".repeat(51)], 1);
        assert_eq!(
            over_budget,
            format!("{sig} {{\n\t\t{}\n\t}}", "s".repeat(51))
        );
        // Two statements cost an extra 2 (semicolon + blank) against the budget.
        let two = go_closure(&sig, &["s".repeat(24), "t".repeat(24)], 0);
        assert_eq!(
            two,
            format!("{sig} {{ {}; {} }}", "s".repeat(24), "t".repeat(24))
        );
        let two_over = go_closure(&sig, &["s".repeat(24), "t".repeat(25)], 0);
        assert!(two_over.contains('\n'));
        // More than five statements never fits on one line.
        let six: Vec<String> = (0..6).map(|i| format!("s{i}")).collect();
        assert!(go_closure("func()", &six, 0).contains('\n'));
        // A block statement (rendered multi-line) forces the block form.
        let with_if = go_closure(
            "func() bool",
            &[go_if("x", &["return true".to_string()], 1)],
            0,
        );
        assert_eq!(with_if, "func() bool {\n\tif x {\n\t\treturn true\n\t}\n}");
    }

    #[test]
    fn struct_fields_align_like_gofmt_tabwriter() {
        // The linkkeys repro from the request: name and type columns pad to the
        // widest member + 1, tags ride unpadded as the last cell.
        let rows = vec![
            GoFieldRow {
                comments: vec![],
                name: "Result".to_string(),
                ty: "bool".to_string(),
                tag: Some("`json:\"result\" yaml:\"result\"`".to_string()),
            },
            GoFieldRow {
                comments: vec![],
                name: "Entries".to_string(),
                ty: "CheckEntries".to_string(),
                tag: Some("`json:\"entries\" yaml:\"entries\"`".to_string()),
            },
        ];
        assert_eq!(
            render_go_field_runs(&rows, 1),
            "\tResult  bool         `json:\"result\" yaml:\"result\"`\n\
             \tEntries CheckEntries `json:\"entries\" yaml:\"entries\"`\n"
        );
    }

    #[test]
    fn struct_field_comment_starts_a_new_alignment_run() {
        // gofmt aligns comment-separated runs independently: `A int` keeps a
        // single space while the run below the comment aligns to LongerName.
        let rows = vec![
            GoFieldRow {
                comments: vec![],
                name: "A".to_string(),
                ty: "int".to_string(),
                tag: Some("`json:\"a\"`".to_string()),
            },
            GoFieldRow {
                comments: vec!["// comment between".to_string()],
                name: "LongerName".to_string(),
                ty: "string".to_string(),
                tag: Some("`json:\"longer_name\"`".to_string()),
            },
            GoFieldRow {
                comments: vec![],
                name: "B".to_string(),
                ty: "bool".to_string(),
                tag: None,
            },
        ];
        assert_eq!(
            render_go_field_runs(&rows, 1),
            "\tA int `json:\"a\"`\n\
             \t// comment between\n\
             \tLongerName string `json:\"longer_name\"`\n\
             \tB          bool\n"
        );
    }

    #[test]
    fn multi_line_field_type_aligns_its_name_then_breaks_the_run() {
        // Captured from the interop fixpoint: `Pair` pads with the run above it,
        // the anonymous struct opens in place, and the next field starts fresh.
        let rows = vec![
            GoFieldRow {
                comments: vec![],
                name: "AtLeastOne".to_string(),
                ty: "[]int64".to_string(),
                tag: Some("`json:\"at_least_one\"`".to_string()),
            },
            GoFieldRow {
                comments: vec![],
                name: "Pair".to_string(),
                ty: reflow_go_type("struct { Field0 string; Field1 int64 }", 1),
                tag: Some("`json:\"pair\"`".to_string()),
            },
            GoFieldRow {
                comments: vec![],
                name: "Extra".to_string(),
                ty: "map[string]any".to_string(),
                tag: Some("`json:\"extra\"`".to_string()),
            },
        ];
        assert_eq!(
            render_go_field_runs(&rows, 1),
            "\tAtLeastOne []int64 `json:\"at_least_one\"`\n\
             \tPair       struct {\n\
             \t\tField0 string\n\
             \t\tField1 int64\n\
             \t} `json:\"pair\"`\n\
             \tExtra map[string]any `json:\"extra\"`\n"
        );
    }

    #[test]
    fn composite_pairs_align_and_break_on_outlier_keys() {
        // Small keys align; a key past gofmt's 40-char smallSize whose length is
        // 2.5x off the running geometric mean starts a new section, and so does
        // whatever follows it.
        let pairs = vec![
            ("Offset".to_string(), "int64(0)".to_string()),
            ("Limit".to_string(), "int64(20)".to_string()),
            (
                "AVeryVeryVeryLongKeyNameHereThatIsAnOutlierForSure".to_string(),
                "1".to_string(),
            ),
            ("X".to_string(), "2".to_string()),
        ];
        assert_eq!(
            render_go_composite_pairs(&pairs, 2),
            "\t\tOffset: int64(0),\n\
             \t\tLimit:  int64(20),\n\
             \t\tAVeryVeryVeryLongKeyNameHereThatIsAnOutlierForSure: 1,\n\
             \t\tX: 2,\n"
        );
    }

    #[test]
    fn reflow_splits_multi_field_anonymous_structs() {
        // gofmt never inlines a multi-field field-list; a single short field stays
        // inline in gofmt's `struct{ F T }` spelling (no blank after `struct`).
        assert_eq!(
            reflow_go_type("struct { Field0 string; Field1 int64 }", 1),
            "struct {\n\t\tField0 string\n\t\tField1 int64\n\t}"
        );
        assert_eq!(
            reflow_go_type("struct { Only text }", 0),
            "struct{ Only text }"
        );
        // Over the 30-char one-line field-list budget, a single field splits too.
        assert_eq!(
            reflow_go_type("struct { Only map[string][]VeryLongElementName }", 0),
            "struct {\n\tOnly map[string][]VeryLongElementName\n}"
        );
        // Non-struct types pass through untouched; nesting re-flows recursively.
        assert_eq!(reflow_go_type("map[string]int64", 0), "map[string]int64");
        assert_eq!(
            reflow_go_type("[]struct { A string; B struct { C int64; D bool } }", 0),
            "[]struct {\n\tA string\n\tB struct {\n\t\tC int64\n\t\tD bool\n\t}\n}"
        );
    }

    #[test]
    fn gofmt_finish_sorts_imports_and_trims_trailing_blank_lines() {
        let content = "package p\n\nimport (\n\t\"fmt\"\n\t\"math\"\n\t\"time\"\n\t\"math/big\"\n\n\t\"github.com/shopspring/decimal\"\n)\n\nfunc f() {}\n\n\n";
        assert_eq!(
            gofmt_finish(content.to_string()),
            "package p\n\nimport (\n\t\"fmt\"\n\t\"math\"\n\t\"math/big\"\n\t\"time\"\n\n\t\"github.com/shopspring/decimal\"\n)\n\nfunc f() {}\n"
        );
    }

    #[test]
    fn over_budget_decoder_closures_render_gofmt_block_form() {
        use std::collections::{HashMap, HashSet};
        let config = GoConfig::from_options(&HashMap::new()).unwrap();
        let mut records = HashSet::new();
        records.insert("RevocationCertificate".to_string());
        let aliases = HashMap::new();
        // 55-char header + 57-char body = 112 > 100: gofmt splits this one
        // (captured from the linkkeys fixpoint).
        let long = go_dec_func(
            &CsilTypeExpression::Array {
                element_type: Box::new(CsilTypeExpression::Reference(
                    "RevocationCertificate".to_string(),
                )),
                occurrence: None,
            },
            &records,
            &aliases,
            &config,
            2,
        );
        assert_eq!(
            long,
            "func(csilV cborValue) ([]RevocationCertificate, error) {\n\
             \t\t\treturn cborDecArray(csilV, csilDecRevocationCertificate)\n\
             \t\t}"
        );
        // 48-char header + 46-char body = 94 <= 100: stays on one line.
        let short = go_dec_func(
            &CsilTypeExpression::Array {
                element_type: Box::new(CsilTypeExpression::Builtin("text".to_string())),
                occurrence: None,
            },
            &records,
            &aliases,
            &config,
            2,
        );
        assert_eq!(
            short,
            "func(csilV cborValue) ([]string, error) { return cborDecArray(csilV, cborAsText) }"
        );
    }

    #[test]
    fn literal_decoder_closure_always_renders_block_form() {
        use std::collections::{HashMap, HashSet};
        let config = GoConfig::from_options(&HashMap::new()).unwrap();
        let records = HashSet::new();
        let aliases = HashMap::new();
        // The literal check carries an `if` block, which gofmt never inlines.
        let dec = go_dec_func(
            &CsilTypeExpression::Literal(CsilLiteralValue::Text("pending".to_string())),
            &records,
            &aliases,
            &config,
            2,
        );
        assert_eq!(
            dec,
            "func(csilV cborValue) (string, error) {\n\
             \t\t\tif !cborEqual(csilV, cborText(\"pending\")) {\n\
             \t\t\t\tvar csilZero string\n\
             \t\t\t\treturn csilZero, fmt.Errorf(\"csil cbor: literal mismatch\")\n\
             \t\t\t}\n\
             \t\t\treturn \"pending\", nil\n\
             \t\t}"
        );
    }

    #[test]
    fn generated_struct_fields_come_out_gofmt_aligned() {
        // End to end through generate_types: mixed-width members, optional
        // pointers, and blank-run-free structs land exactly where gofmt would.
        let input = group_input(
            "CheckResult",
            vec![
                bare_entry("result", CsilTypeExpression::Builtin("bool".to_string())),
                bare_entry(
                    "entries",
                    CsilTypeExpression::Reference("CheckEntries".to_string()),
                ),
            ],
            HashMap::new(),
        );
        let config = GoConfig::from_options(&input.config.options).unwrap();
        let types = super::generate_types(&input, &config, &mut Vec::new())
            .unwrap()
            .expect("types emitted");
        assert!(types.contains(
            "type CheckResult struct {\n\
             \tResult  bool         `json:\"result\" yaml:\"result\"`\n\
             \tEntries CheckEntries `json:\"entries\" yaml:\"entries\"`\n\
             }"
        ));
    }

    #[test]
    fn generated_go_files_end_with_exactly_one_newline() {
        let input = group_input(
            "Thing",
            vec![bare_entry(
                "name",
                CsilTypeExpression::Builtin("text".to_string()),
            )],
            HashMap::new(),
        );
        let output = super::process_generation(input).expect("generation ok");
        for file in output.files.iter().filter(|f| f.path.ends_with(".go")) {
            assert!(
                file.content.ends_with('\n') && !file.content.ends_with("\n\n"),
                "{} must end with exactly one newline",
                file.path
            );
        }
    }
}
