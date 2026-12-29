//! Ruby code generator for csilgen (WASM module).
//!
//! Discovered dynamically as `--target ruby` from `csilgen_ruby_generator.wasm`.
//! Emits idiomatic Ruby 3.2+ source: `Data.define` value objects, transport-agnostic
//! clients, server handler classes with verbose/compact router twins, and `validate`
//! methods. The generator emits *shapes and routing only* — never wire bytes; the host
//! supplies a duck-typed transport/codec seam.
//!
//! Sub-targets dispatch on `config.target`:
//! - `ruby` / `ruby-server` → value types + server handlers + routers + encoders
//! - `ruby-client`          → value types + transport-agnostic client classes
//! - `ruby-typesonly`       → value types alone
//!
//! The WASM-boundary exports (`get_metadata`/`allocate`/`deallocate`/`generate`) and the
//! `write_json` helper are the stable ABI; the codegen lives in
//! `generate_ruby_code_from_serialized`, which is also the entry the integration tests call.

use convert_case::{Case, Casing};
use csilgen_common::{
    CsilControlOperator, CsilDependsCompareOp, CsilDependsCondition, CsilFieldMetadata,
    CsilGroupEntry, CsilGroupExpression, CsilGroupKey, CsilLiteralValue, CsilOccurrence,
    CsilRuleType, CsilServiceDefinition, CsilServiceDirection, CsilServiceOperation,
    CsilSizeConstraint, CsilSpecSerialized, CsilTypeExpression, CsilValidationConstraint,
    GeneratedFile, GenerationStats, GeneratorCapability, GeneratorConfig, GeneratorMetadata,
    WasmGeneratorInput, WasmGeneratorOutput, wasm_interface::*,
};

#[unsafe(no_mangle)]
pub extern "C" fn get_metadata() -> *const u8 {
    let metadata = GeneratorMetadata {
        name: "ruby-generator".to_string(),
        version: "0.1.0".to_string(),
        description: "Ruby code generator".to_string(),
        target: "ruby".to_string(),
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

fn process_generation(input_ptr: *const u8, input_len: usize) -> Result<WasmGeneratorOutput, i32> {
    if input_ptr.is_null() || input_len == 0 || input_len > MAX_INPUT_SIZE {
        return Err(error_codes::INVALID_INPUT);
    }
    let input_slice = unsafe { std::slice::from_raw_parts(input_ptr, input_len) };
    let input_str = std::str::from_utf8(input_slice).map_err(|_| error_codes::INVALID_INPUT)?;
    let input: WasmGeneratorInput =
        serde_json::from_str(input_str).map_err(|_| error_codes::SERIALIZATION_ERROR)?;

    run_generation(&input)
}

/// Generate the files for one wasm request, with one warning per renamed rule.
pub fn run_generation(input: &WasmGeneratorInput) -> Result<WasmGeneratorOutput, i32> {
    let files = generate_ruby_code_from_serialized(&input.csil_spec, &input.config)?;
    let total_size: usize = files.iter().map(|f| f.content.len()).sum();
    let files_generated = files.len();

    Ok(WasmGeneratorOutput {
        files,
        warnings: csilgen_common::rename_warnings(
            &prepare_spec(&input.csil_spec, &input.config),
            &input.config.target,
        ),
        stats: GenerationStats {
            files_generated,
            total_size_bytes: total_size,
            services_count: input.csil_spec.service_count,
            fields_with_metadata_count: input.csil_spec.fields_with_metadata_count,
            generation_time_ms: 0,
            peak_memory_bytes: None,
        },
    })
}

/// Which generated surface a target requests. Mirrors Go/Python's `Surface` so the
/// three sub-targets (server, client, types-only) stay aligned across generators.
enum Surface {
    Server,
    Client,
    TypesOnly,
}

/// Public entry the integration tests call directly (the cdylib's `generate` export
/// goes through `process_generation` instead). Returns the emitted `.rb` files, or a
/// WASM error code on an unknown sub-target so a typo fails loudly rather than
/// silently degrading to the default surface.
/// Constant names a record must not take. Records are top-level constants, so a
/// record named after a core or loaded stdlib constant (`String`, `Data`,
/// `Time`, `BigDecimal`) silently reassigns it for the whole process, and Ruby
/// only warns. `CsilCbor` is the codec module, and `Tag` is `CsilCbor::Tag`,
/// which hides a `Tag` record inside the codec. The core list is the
/// Pascal-case `Object.constants` of Ruby 3.4 after the `bigdecimal`, `date`,
/// `time`, and `set` requires.
const RESERVED_TYPE_NAMES: &[&str] = &[
    "ArgumentError",
    "Array",
    "BasicObject",
    "BigDecimal",
    "BigMath",
    "Binding",
    "Class",
    "ClosedQueueError",
    "Comparable",
    "Complex",
    "ConditionVariable",
    "CsilCbor",
    "Data",
    "Date",
    "DateTime",
    "DidYouMean",
    "Dir",
    "Encoding",
    "EncodingError",
    "Enumerable",
    "Enumerator",
    "Errno",
    "ErrorHighlight",
    "Exception",
    "FalseClass",
    "Fiber",
    "FiberError",
    "File",
    "FileTest",
    "Float",
    "FloatDomainError",
    "FrozenError",
    "Gem",
    "Hash",
    "IndexError",
    "Integer",
    "Interrupt",
    "Kernel",
    "KeyError",
    "LoadError",
    "LocalJumpError",
    "Marshal",
    "MatchData",
    "Math",
    "Method",
    "Module",
    "Monitor",
    "MonitorMixin",
    "Mutex",
    "NameError",
    "NilClass",
    "NoMatchingPatternError",
    "NoMatchingPatternKeyError",
    "NoMemoryError",
    "NoMethodError",
    "NotImplementedError",
    "Numeric",
    "Object",
    "ObjectSpace",
    "Proc",
    "Process",
    "Queue",
    "Ractor",
    "Random",
    "Range",
    "RangeError",
    "Rational",
    "RbConfig",
    "Refinement",
    "Regexp",
    "RegexpError",
    "RuntimeError",
    "ScriptError",
    "SecurityError",
    "Set",
    "Signal",
    "SignalException",
    "SizedQueue",
    "SortedSet",
    "StandardError",
    "StopIteration",
    "String",
    "Struct",
    "Symbol",
    "SyntaxError",
    "SyntaxSuggest",
    "SystemCallError",
    "SystemExit",
    "SystemStackError",
    "Tag",
    "Thread",
    "ThreadError",
    "ThreadGroup",
    "Time",
    "TracePoint",
    "TrueClass",
    "TypeError",
    "UnboundMethod",
    "UncaughtThrowError",
    "UnicodeNormalize",
    "Warning",
    "ZeroDivisionError",
];

/// Which client/server files a request emits. Both the emitter and the derived-name
/// reservation read this, so a name is reserved exactly when its class is emitted.
/// A package carries both surfaces, because its genquickstart uses the client and
/// the router. `None` for an unknown sub-target.
fn emitted_surfaces(config: &GeneratorConfig) -> Option<(bool, bool)> {
    let surface = match config.target.as_str() {
        "ruby" | "ruby-server" => Surface::Server,
        "ruby-client" => Surface::Client,
        "ruby-typesonly" => Surface::TypesOnly,
        _ => return None,
    };
    let pkg_mode = emit_packages_includes(config, "ruby");
    let typesonly = matches!(surface, Surface::TypesOnly);
    let client = matches!(surface, Surface::Client) || (pkg_mode && !typesonly);
    let server = matches!(surface, Surface::Server) || (pkg_mode && !typesonly);
    Some((client, server))
}

/// The top-level constants the emitted client/server/codec files declare from
/// services and RPC error arms, for this request's surfaces only.
fn derived_ruby_names(
    spec: &CsilSpecSerialized,
    config: &GeneratorConfig,
) -> std::collections::HashSet<String> {
    let mut derived = std::collections::HashSet::new();
    let (client, server) = emitted_surfaces(config).unwrap_or((false, false));
    for rule in &spec.rules {
        if let CsilRuleType::ServiceDef(service) = &rule.rule_type {
            let base = service_base(&rule.name);
            if client {
                derived.insert(format!("{base}Client"));
                if service.wire_id.is_some() {
                    derived.insert(format!("{base}WireIds"));
                }
            }
            if server {
                derived.insert(format!("{base}Handlers"));
                if service_has_channel_ops(service) {
                    derived.insert(format!("{base}Router"));
                }
            }
        }
    }
    // The codec file declares the refusal classes on every surface.
    for (_, _, arms) in spec.rpc_operations() {
        for arm in &arms[1..] {
            if let Some(name) = arm.rpc_variant_name() {
                derived.insert(format!("{}Refusal", ruby_class_name(name)));
            }
        }
    }
    derived
}

/// Rename each rule whose constant is reserved, or equals a constant the generator
/// emits from a service or an RPC error arm (`derived_ruby_names`). A reopened
/// `<Base>Client` replaces the record's constructor, a `<Base>Router` or
/// `<Base>WireIds` module cannot reopen the record class, and `<Arm>Refusal`
/// hides the record in the codec.
fn rename_reserved_ruby_names(
    spec: &CsilSpecSerialized,
    config: &GeneratorConfig,
) -> CsilSpecSerialized {
    let derived = derived_ruby_names(spec, config);
    csilgen_common::rename_reserved(spec, |name| {
        let class = ruby_class_name(name);
        RESERVED_TYPE_NAMES.contains(&class.as_str()) || derived.contains(&class)
    })
}

/// Rename rules whose constants are equal (`user_id` and `UserId`), because the
/// second constant would reassign the first. A service declares only `<Base>...`
/// constants, so services are compared by base, apart from the records. A name
/// that is not a rule yet is a candidate the shared pass builds for a renamed
/// service (`<name>2`).
fn rename_ruby_ident_collisions(spec: &CsilSpecSerialized) -> CsilSpecSerialized {
    let names: std::collections::HashSet<&str> =
        spec.rules.iter().map(|rule| rule.name.as_str()).collect();
    let services: std::collections::HashSet<&str> = spec
        .rules
        .iter()
        .filter(|rule| matches!(rule.rule_type, CsilRuleType::ServiceDef(_)))
        .map(|rule| rule.name.as_str())
        .collect();
    csilgen_common::rename_ident_collisions(spec, |name| {
        let candidate = !names.contains(name)
            && services.contains(name.trim_end_matches(|c: char| c.is_ascii_digit()));
        if services.contains(name) || candidate {
            format!("service {}", service_base(name))
        } else {
            ruby_class_name(name)
        }
    })
}

/// The spec the generator works on. The shared hoists run first, so the names they
/// synthesize (`<Service><Op>Output`, `<Owner>_<field>`) get the same rename checks
/// as declared rules; they come last in the spec, so a clash renames them and not a
/// user rule. Services are renamed before the derived names are computed from them,
/// and the collision pass runs again for the names `rename_reserved` picks.
fn prepare_spec(spec: &CsilSpecSerialized, config: &GeneratorConfig) -> CsilSpecSerialized {
    let spec = csilgen_common::hoist_op_union_boundaries(spec);
    let spec = csilgen_common::hoist_inline_composites(&spec, Default::default());
    let spec = rename_ruby_ident_collisions(&spec);
    let spec = rename_reserved_ruby_names(&spec, config);
    rename_ruby_ident_collisions(&spec)
}

pub fn generate_ruby_code_from_serialized(
    spec: &CsilSpecSerialized,
    config: &GeneratorConfig,
) -> Result<Vec<GeneratedFile>, i32> {
    let (want_client, want_server) =
        emitted_surfaces(config).ok_or(error_codes::GENERATION_ERROR)?;
    let spec = &prepare_spec(spec, config);

    let mut files = Vec::new();

    if let Some(types) = generate_types_file(spec) {
        files.push(GeneratedFile {
            path: "types.rb".to_string(),
            content: types,
        });
    }

    // The per-type CBOR codec rides alongside the types (every surface that has the
    // value classes can serialize them), so a typesonly consumer still gets usable,
    // wire-ready types. Emitted only when the spec declares record types.
    if let Some(codec) = generate_codec_file(spec) {
        files.push(GeneratedFile {
            path: "codec.rb".to_string(),
            content: codec,
        });
    }

    // A package's `genquickstart.md` demonstrates both the calling side (the RPC and
    // Datagrams sections, over the `<Service>Client`) and the handling side (the Events
    // section, over the `<Service>Router` that lives in `server.rb`), so a package must
    // carry both surfaces for its own quickstart to load/run — regardless of which surface
    // was requested. A flat (non-package) build stays byte-identical: it emits only the
    // requested surface.
    if spec.service_count > 0 {
        if want_client && let Some(client) = generate_client_file(spec) {
            files.push(GeneratedFile {
                path: "client.rb".to_string(),
                content: client,
            });
        }
        if want_server && let Some(server) = generate_server_file(spec) {
            files.push(GeneratedFile {
                path: "server.rb".to_string(),
                content: server,
            });
        }
    }

    // Package mode is opt-in and additive: only when the host asks for a Ruby package
    // does the flat set of `.rb` files become a self-contained, publishable RubyGem.
    if emit_packages_includes(config, "ruby") {
        return Ok(wrap_as_ruby_gem(files, config, spec));
    }

    Ok(files)
}

// ---------------------------------------------------------------------------
// Self-contained publishable RubyGem packaging (opt-in via `emit_packages`)
// ---------------------------------------------------------------------------

/// True when `config.options["emit_packages"]` is a JSON array that contains `lang`.
/// Parsed defensively: a missing key, a non-array value, or non-string elements all
/// read as "not requested" rather than erroring, so a malformed option degrades to the
/// unchanged (non-package) output.
fn emit_packages_includes(config: &GeneratorConfig, lang: &str) -> bool {
    config
        .options
        .get("emit_packages")
        .and_then(|value| value.as_array())
        .map(|array| array.iter().any(|element| element.as_str() == Some(lang)))
        .unwrap_or(false)
}

/// A non-empty string option, treating absent / wrong-typed / empty as "not set".
fn option_str<'a>(config: &'a GeneratorConfig, key: &str) -> Option<&'a str> {
    config
        .options
        .get(key)
        .and_then(|value| value.as_str())
        .filter(|text| !text.is_empty())
}

/// The gem name: `package_name` if given, else derived from the output directory's
/// basename, else `csilgen_client`. Always sanitized to a valid lib-file stem so
/// `require "<gem>"` resolves `lib/<gem>.rb`.
fn package_gem_name(config: &GeneratorConfig) -> String {
    if let Some(name) = option_str(config, "package_name") {
        // A path-style `package_name` is the cross-ecosystem source of truth; the gem
        // name wants only its tail. See `package_name_last_segment`.
        let sanitized = sanitize_gem_name(csilgen_common::package_name_last_segment(name));
        if !sanitized.is_empty() {
            return sanitized;
        }
    }
    // The output directory is usually named for the package, so its basename is the
    // most meaningful fallback before the generic default.
    let derived = config
        .output_dir
        .rsplit(['/', '\\'])
        .find(|segment| !segment.is_empty())
        .map(sanitize_gem_name)
        .unwrap_or_default();
    if derived.is_empty() {
        "csilgen_client".to_string()
    } else {
        derived
    }
}

/// Reduce an arbitrary name to a gem-safe `snake_case` stem: lowercase alphanumerics,
/// every other run collapsed to a single `_`, no leading/trailing separator. Hyphens
/// are folded to `_` rather than kept so the gem name and its single `lib/<gem>.rb`
/// entry agree (a hyphenated gem name conventionally maps to a nested `lib/<a>/<b>.rb`).
fn sanitize_gem_name(raw: &str) -> String {
    let mut out = String::new();
    let mut pending_underscore = false;
    for ch in raw.chars() {
        let lowered = ch.to_ascii_lowercase();
        if lowered.is_ascii_alphanumeric() {
            if pending_underscore && !out.is_empty() {
                out.push('_');
            }
            out.push(lowered);
            pending_underscore = false;
        } else {
            pending_underscore = true;
        }
    }
    out
}

/// The gem version: `package_version` if it is a plausible `Gem::Version` string, else
/// `0.1.0`. The shape check keeps a malformed option from producing a gemspec that
/// `gem build` would reject.
fn package_version(config: &GeneratorConfig) -> String {
    match option_str(config, "package_version") {
        Some(version) if is_gem_version(version) => version.to_string(),
        _ => "0.1.0".to_string(),
    }
}

fn is_gem_version(version: &str) -> bool {
    version.chars().next().is_some_and(|c| c.is_ascii_digit())
        && version
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-')
}

/// Repackage the flat `.rb` output as a publishable RubyGem: relocate every generated
/// source under `lib/`, add a `lib/<gem>.rb` entry point that `require_relative`s them,
/// and a root `<gem>.gemspec`. The relative requires inside the generated files stay
/// valid because the whole set moves together into `lib/`.
fn wrap_as_ruby_gem(
    files: Vec<GeneratedFile>,
    config: &GeneratorConfig,
    spec: &CsilSpecSerialized,
) -> Vec<GeneratedFile> {
    let gem_name = package_gem_name(config);
    let version = package_version(config);

    // The entry point loads each generated module by basename; capture them before the
    // files are relocated under `lib/`.
    let requires: Vec<String> = files
        .iter()
        .map(|file| file.path.trim_end_matches(".rb").to_string())
        .collect();

    let mut out: Vec<GeneratedFile> = files
        .into_iter()
        .map(|file| GeneratedFile {
            path: format!("lib/{}", file.path),
            content: file.content,
        })
        .collect();

    out.push(GeneratedFile {
        path: format!("lib/{gem_name}.rb"),
        content: emit_gem_entry(&requires),
    });
    out.push(GeneratedFile {
        path: format!("{gem_name}.gemspec"),
        content: emit_gemspec(&gem_name, &version),
    });
    // The README is opt-out: an explicit `emit_readme: false` suppresses it, while an
    // absent, non-bool, or `true` value keeps the default emission.
    if emit_readme_enabled(config) {
        // Named `genquickstart.md` rather than `README.md` so it never collides with a
        // consumer's own hand-written `README.md`; the consumer supplies that themselves.
        out.push(GeneratedFile {
            path: "genquickstart.md".to_string(),
            content: emit_readme(&gem_name, spec, config),
        });
    }
    out
}

/// Whether the package README should be emitted. Only an explicit `emit_readme: false`
/// opts out; any other value (absent, non-bool, or `true`) keeps the README.
fn emit_readme_enabled(config: &GeneratorConfig) -> bool {
    config
        .options
        .get("emit_readme")
        .and_then(|value| value.as_bool())
        != Some(false)
}

// ---------------------------------------------------------------------------
// Package README with a copy-paste CSIL-RPC Quickstart
// ---------------------------------------------------------------------------

/// Which transport sections the `genquickstart.md` should carry. The
/// `genquickstart_transports` option is a JSON array subset of
/// `["rpc","events","datagrams"]`; unknown entries are ignored, and an absent or empty
/// value means "all three". The CLI sets this from its `--readme-csil-*` flags.
fn wanted_transports(config: &GeneratorConfig) -> (bool, bool, bool) {
    let listed = match config.options.get("genquickstart_transports") {
        Some(serde_json::Value::Array(items)) => {
            let names: std::collections::BTreeSet<&str> =
                items.iter().filter_map(|v| v.as_str()).collect();
            // An array naming none of the known transports (all unknown, or empty) falls
            // back to all three rather than rendering an empty document.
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

/// The package README: a transport-by-transport Quickstart built on the official
/// `csilgen-transport` gem. The generated codec owns CBOR (de)serialization; the library
/// owns the envelope, framing, and connection lifecycle; the consumer supplies only a
/// *carrier* that moves bytes. Each requested section (CSIL-RPC over HTTP, CSIL-Events
/// over TLS, CSIL-Datagrams over UDP) is a complete example built on the library, so the
/// same typed surface rides HTTP/TLS/WebSocket/QUIC/UDP unchanged.
fn emit_readme(gem_name: &str, spec: &CsilSpecSerialized, config: &GeneratorConfig) -> String {
    let mut out = format!(
        "# {gem_name}\n\n\
         Generated by csilgen. A typed CSIL client: the generated codec owns CBOR\n\
         (de)serialization and the `csilgen-transport` gem owns the envelope, framing, and\n\
         connection lifecycle. You supply only a *carrier* that moves bytes, so the same\n\
         typed surface rides HTTP, TLS, a WebSocket, QUIC, or raw UDP unchanged.\n\n\
         ## Install\n\n\
         ```sh\n\
         # TODO: publish {gem_name} to rubygems.org, then:\n\
         gem install {gem_name}\n\
         # or, from a local checkout, in your Gemfile:\n\
         #   gem \"{gem_name}\", path: \".\"\n\
         ```\n\n\
         This client builds on the `csilgen-transport` gem (not yet published — vendor it\n\
         or use a Bundler git source for now):\n\n\
         ```ruby\n\
         # Gemfile\n\
         gem \"csilgen-transport\", git: \"https://github.com/catalystcommunity/csilgen\"\n\
         ```\n\n"
    );

    let (rpc, events, datagrams) = wanted_transports(config);
    let unary = first_unary_example(spec);
    let channel = first_channel_example(spec);
    if rpc {
        out.push_str(&rpc_section(
            gem_name,
            unary.as_ref(),
            spec.rpc_operations().next().is_some(),
        ));
    }
    if events {
        out.push_str(&events_section(gem_name, channel.as_ref()));
    }
    if datagrams {
        out.push_str(&datagrams_section(gem_name, unary.as_ref()));
    }
    finalize(out)
}

/// CSIL-RPC over HTTP: a carrier implementing the generated `call` byte seam (and
/// `call_reply` when the spec has a multi-arm reply) that builds the envelope with the
/// library's `RpcRequest` and parses the library's `RpcResponse` (never hand-rolled),
/// POSTing to `{base_url}/csil/v1/rpc` with stdlib `net/http`. A non-zero transport
/// status raises `StatusError`; the generated client picks typed reply arms itself.
fn rpc_section(gem_name: &str, ex: Option<&UnaryExample>, multi_arm: bool) -> String {
    let mut out = String::from("## CSIL-RPC (HTTP)\n\n");
    out.push_str(
        "Request/response. The library owns the envelope (`RpcRequest`/`RpcResponse`); you\n\
         bring a carrier that moves bytes. The HTTP carrier below is just one example — swap\n\
         `net/http` for any client (it implements the generated `call` byte seam).\n\n",
    );
    if multi_arm {
        out.push_str(
            "Some operations here have more than one reply arm, so the carrier also implements\n\
             `call_reply`, which returns the envelope `variant` with the payload. The generated\n\
             client uses it to return the success value or raise the typed error arm.\n\n",
        );
    }
    let Some(ex) = ex else {
        out.push_str(
            "This package declares no `->` operations, so there is no RPC call to make.\n\n",
        );
        return out;
    };
    out.push_str("```ruby\n");
    out.push_str("require \"csilgen/transport\"\n");
    out.push_str("require \"net/http\"\n");
    out.push_str("require \"uri\"\n");
    out.push_str(&format!("require {}\n\n", ruby_string_literal(gem_name)));
    out.push_str(RPC_CARRIER_RUBY);
    if multi_arm {
        out.push_str(RPC_CARRIER_REPLY_RUBY);
    }
    out.push_str(RPC_CARRIER_EXCHANGE_RUBY);
    out.push('\n');
    out.push_str(&format!(
        "client = {}.new(HttpRpcTransport.new(\"http://localhost:5080\"))\n",
        ex.client_class
    ));
    if ex.has_request {
        out.push_str(&format!("resp = client.{}({})\n", ex.method, ex.sample));
    } else {
        out.push_str(&format!("resp = client.{}\n", ex.method));
    }
    out.push_str("puts resp.inspect\n```\n\n");
    out
}

/// The HTTP carrier body — spec-independent, so a constant. It encodes the request with
/// the library's `RpcRequest`, POSTs it to `{base_url}/csil/v1/rpc`, and returns the
/// success payload bytes the typed client decodes. `into_transport_error` raises on a
/// non-zero transport status; the typed `ServiceError` arm (a status-0 variant) is
/// surfaced separately so the typed client only ever decodes a success payload.
const RPC_CARRIER_RUBY: &str = r##"# One example carrier: CSIL-RPC over an HTTP POST. The library owns the RpcRequest/
# RpcResponse envelope; the carrier owns only the transport. Swap net/http for any client.
RPC = Csilgen::Transport::RPC

class HttpRpcTransport
  def initialize(base_url)
    @uri = URI("#{base_url.chomp("/")}/csil/v1/rpc")
  end

  # The generated client calls this seam with the already-encoded request bytes.
  def call(service, op, req_bytes)
    exchange(service, op, req_bytes).payload
  end
"##;

/// The second seam method, emitted only for a spec with a multi-arm reply: the
/// generated client needs the envelope `variant` to pick the reply arm.
const RPC_CARRIER_REPLY_RUBY: &str = r##"
  # Multi-arm operations call this seam instead: the client needs the reply variant
  # to pick the success value or the typed error arm.
  def call_reply(service, op, req_bytes)
    reply = exchange(service, op, req_bytes)
    [reply.variant, reply.payload]
  end
"##;

const RPC_CARRIER_EXCHANGE_RUBY: &str = r##"
  private

  def exchange(service, op, req_bytes)
    # The library builds the envelope from the already-encoded request bytes; we never
    # hand-roll the wire form.
    envelope = RPC::RpcRequest.new(service: service, op: op, payload: req_bytes.b).encode
    http = Net::HTTP.new(@uri.host, @uri.port)
    http.use_ssl = (@uri.scheme == "https")
    post = Net::HTTP::Post.new(@uri.request_uri)
    post["content-type"] = "application/cbor"
    post["accept"] = "application/cbor"
    post.body = envelope
    res = http.request(post)
    raise "csil-rpc #{service}/#{op}: http #{res.code}" unless res.code.to_i.between?(200, 299)

    # The library parses the envelope and raises StatusError on a non-zero transport status.
    RPC::RpcResponse.decode((res.body || "").b).into_transport_error
  end
end
"##;

/// CSIL-Events over TLS: a full session example. Opens a TLS byte stream wrapped as the
/// library's `StreamCarrier` (CSIL length-prefix framing), performs the
/// `$hello`/`$hello-ack` handshake, sends one outbound event via the generated
/// `<Service>Router.encode_<op>`, and runs a recv loop that decodes each frame to an
/// `Event`, answers `$ping` with `$pong`, and dispatches typed events to the generated
/// `<Service>Router.route_channel`. When the spec has no usable channel op the dispatch
/// wiring is replaced with a note (the handshake + heartbeat still apply to any connection).
fn events_section(gem_name: &str, ch: Option<&ChannelExample>) -> String {
    let mut out = String::from("## CSIL-Events (TLS)\n\n");
    out.push_str(
        "Typed, bidirectional event streams over a long-lived connection. The library owns\n\
         the `$hello`/`$hello-ack` handshake, the `$ping`/`$pong` heartbeat, and framing; the\n\
         generated router dispatches typed events. The TLS carrier below is just one example —\n\
         a WebSocket/WebTransport/QUIC carrier drops in unchanged.\n\n",
    );
    out.push_str("```ruby\n");
    out.push_str("require \"csilgen/transport\"\n");
    out.push_str("require \"openssl\"\n");
    out.push_str("require \"socket\"\n");
    out.push_str(&format!("require {}\n\n", ruby_string_literal(gem_name)));
    out.push_str(EVENTS_CARRIER_RUBY);
    out.push('\n');
    match ch {
        Some(ch) => out.push_str(&events_session(ch)),
        None => out.push_str(EVENTS_NO_CHANNEL_SESSION_RUBY),
    }
    out.push_str("```\n\n");
    out
}

/// The TLS `StreamCarrier` adapter — spec-independent. The library's `StreamCarrier` owns
/// the 4-byte length-prefix framing over the TLS socket, so the session logic stays
/// transport-agnostic.
const EVENTS_CARRIER_RUBY: &str = r#"# One example carrier: a TLS byte stream framed with CSIL's 4-byte length prefix. The
# library's StreamCarrier owns the framing; we own only the socket.
Events = Csilgen::Transport::Events

# The max-frame guard is a carrier setting, not a generated constant: raise it when a peer
# accepts payloads larger than the 16 MiB default (the envelope adds framing and request
# metadata around the payload, so the limit must exceed the largest payload), or lower it
# to harden an exposed listener. Valid limits are 1..MAX_FRAME_LIMIT and are checked at
# construction.
MAX_FRAME = Csilgen::Transport::Conventions::MAX_FRAME_DEFAULT

def open_tls_carrier(host, port)
  socket = TCPSocket.new(host, port)
  ssl = OpenSSL::SSL::SSLSocket.new(socket)
  ssl.connect
  Csilgen::Transport::StreamCarrier.new(ssl, max_frame: MAX_FRAME)
end
"#;

/// The channel session body for an Events connection that has a record-typed `<->` op: a
/// duck-typed codec backed by the generated per-type helpers, the handshake, one outbound
/// event via the generated encoder, and the recv loop that heartbeats and dispatches into
/// the generated router. `handlers` is a parameter (the host's `<Service>Handlers`) so the
/// snippet need not stub every operation inline.
fn events_session(ch: &ChannelExample) -> String {
    format!(
        r#"
# Back the generated router's codec with this gem's per-type CBOR helpers (inbound
# {inbound}, outbound {outbound}).
channel_codec = Object.new
def channel_codec.encode(value) = value.to_cbor
def channel_codec.decode(bytes, type) = type.from_cbor(bytes)

# `handlers` is your {handlers} instance; the generated router dispatches typed events into
# it. Run the session with e.g. `session({handlers}.new, channel_codec)`.
def session(handlers, codec)
  carrier = open_tls_carrier("localhost", 7443)

  # $hello / $hello-ack handshake. The peer's $hello-ack pins the wire profile for the
  # connection's lifetime.
  carrier.send_frame(Events::Hello.new(versions: [1], profiles: ["verbose"], service: "{service}").encode)
  ack = carrier.recv_frame or raise "connection closed during handshake"
  profile = Events::Profile.parse(Events::HelloAck.decode(ack).profile) || Events::Profile::VERBOSE

  # Send one outbound event via the generated encoder, framed under the negotiated profile.
  event, bytes = {router}.{encode}(codec, {sample})
  carrier.send_frame(Events::Event.verbose("{service}", event, bytes).encode(profile))

  # Recv loop: decode each frame to an Event, answer $ping with $pong, dispatch the rest to
  # the generated router.
  while (frame = carrier.recv_frame)
    ev = Events::Event.decode(frame, profile)
    if ev.event == Events::Control::PING_NAME
      ping = Events::Heartbeat.decode(ev.payload)
      pong = Events::Event.verbose("{service}", Events::Control::PONG_NAME, Events::Heartbeat.new(nonce: ping.nonce).encode)
      carrier.send_frame(pong.encode(profile))
    else
      {router}.route_channel(handlers, codec, ev.event, ev.payload)
    end
  end
end
"#,
        inbound = ch.inbound_class,
        outbound = ch.outbound_class,
        handlers = ch.handlers_class,
        service = ch.wire_service,
        router = ch.router_module,
        encode = ch.encode_fn,
        sample = ch.outbound_sample,
    )
}

/// The Events session body when the spec declares no usable channel op: the handshake and
/// heartbeat still apply to any connection, so they are shown, with a note where the
/// generated channel dispatch would otherwise wire in.
const EVENTS_NO_CHANNEL_SESSION_RUBY: &str = r#"
def session
  carrier = open_tls_carrier("localhost", 7443)

  # $hello / $hello-ack handshake (control plane).
  carrier.send_frame(Events::Hello.new(versions: [1], profiles: ["verbose"]).encode)
  ack = carrier.recv_frame or raise "connection closed during handshake"
  profile = Events::Profile.parse(Events::HelloAck.decode(ack).profile) || Events::Profile::VERBOSE

  # Recv loop: answer $ping with $pong. This package declares no <->/<- operations, so there
  # is no generated channel router to dispatch typed events into.
  while (frame = carrier.recv_frame)
    ev = Events::Event.decode(frame, profile)
    if ev.event == Events::Control::PING_NAME
      ping = Events::Heartbeat.decode(ev.payload)
      pong = Events::Event.verbose(nil, Events::Control::PONG_NAME, Events::Heartbeat.new(nonce: ping.nonce).encode)
      carrier.send_frame(pong.encode(profile))
    end
  end
end
"#;

/// CSIL-Datagrams over UDP: encode a `->` request with the generated codec, wrap it in the
/// library's `Datagram`, and `send_datagram` it fire-and-forget. The recv path
/// `Datagram.decode`s an inbound datagram and decodes its payload with the generated codec
/// into the RESPONSE type — there is NO synchronous response.
fn datagrams_section(gem_name: &str, ex: Option<&UnaryExample>) -> String {
    let mut out = String::from("## CSIL-Datagrams (UDP)\n\n");
    out.push_str(
        "Unreliable, unordered, message-oriented. The library owns the `Datagram` envelope;\n\
         you bring a datagram carrier. The UDP carrier below is one example — a WebRTC\n\
         unreliable DataChannel or QUIC datagrams drop in unchanged.\n\n",
    );
    let Some(ex) = ex else {
        out.push_str(
            "This package declares no record `->` operations, so there is no datagram payload to encode.\n\n",
        );
        return out;
    };
    let (Some(_req_class), Some(res_class)) = (&ex.req_class, &ex.res_class) else {
        out.push_str(
            "This package's `->` operations have non-record payloads; (de)serialize them manually before framing.\n\n",
        );
        return out;
    };
    out.push_str("```ruby\n");
    out.push_str("require \"csilgen/transport\"\n");
    out.push_str("require \"socket\"\n");
    out.push_str(&format!("require {}\n\n", ruby_string_literal(gem_name)));
    out.push_str(DATAGRAMS_CARRIER_RUBY);
    out.push('\n');
    out.push_str(&format!(
        r##"# The operation's datagram ordinal — its @wire-id, or a channel-agreed number.
OP_ORD = {op_ord}

carrier = open_udp_carrier("localhost", 9000)

# Fire-and-forget: encode the `->` request and send it. seq 0 marks an unsequenced datagram.
req = {sample}
carrier.send_datagram(Datagrams::Datagram.new(op_ord: OP_ORD, seq: 0, payload: req.to_cbor).encode)

# Recv path: a datagram of the RESPONSE type MAY arrive later — or never. There is NO
# synchronous response; the caller must tolerate loss and reordering and handle a reply
# whenever (if ever) it shows up.
inbound = carrier.recv_datagram
unless inbound.nil?
  dg = Datagrams::Datagram.decode(inbound)
  resp = {res_class}.from_cbor(dg.payload)
  puts "late response: #{{resp.inspect}}"
end
"##,
        op_ord = ex.op_ord,
        sample = ex.sample,
        res_class = res_class,
    ));
    out.push_str("```\n\n");
    out
}

/// The UDP datagram carrier adapter — spec-independent. It wraps a connected `UDPSocket`
/// as the library's `UdpDatagramCarrier`. Datagrams are unreliable and unordered, so the
/// carrier never waits for or correlates a reply.
const DATAGRAMS_CARRIER_RUBY: &str = r#"# One example carrier: a UDP socket wrapped as the library's UdpDatagramCarrier.
# Datagrams are unreliable and unordered, so the carrier never correlates a reply.
Datagrams = Csilgen::Transport::Datagrams

def open_udp_carrier(host, port)
  socket = UDPSocket.new
  socket.connect(host, port)
  Csilgen::Transport::UdpDatagramCarrier.new(socket)
end
"#;

/// The pieces a unary (`->`) example call needs: the client class + method to call, a
/// constructible sample request literal, the request/response record class names (so the
/// datagram section can name `req.to_cbor`/`<Res>.from_cbor`), and the op's datagram ordinal.
struct UnaryExample {
    client_class: String,
    method: String,
    has_request: bool,
    sample: String,
    req_class: Option<String>,
    res_class: Option<String>,
    op_ord: u64,
}

/// The first service (in rule order, matching the emitted client order) that has a unary
/// `->` operation, reduced to an example call. `None` for a serviceless / no-unary spec.
fn first_unary_example(spec: &CsilSpecSerialized) -> Option<UnaryExample> {
    for rule in &spec.rules {
        let CsilRuleType::ServiceDef(service) = &rule.rule_type else {
            continue;
        };
        let Some(op) = service
            .operations
            .iter()
            .find(|op| matches!(op.direction, CsilServiceDirection::Unidirectional))
        else {
            continue;
        };
        let has_request = !op_input_is_null(&op.input_type);
        let success = success_type(op.success_output());
        return Some(UnaryExample {
            client_class: format!("{}Client", service_base(&rule.name)),
            method: ruby_method_name(&op.name),
            has_request,
            sample: if has_request {
                ruby_sample(spec, &op.input_type)
            } else {
                String::new()
            },
            // The datagram section needs record class names; a null-input or non-record
            // payload leaves the class absent (and that section then shows its note).
            req_class: if has_request {
                record_class(spec, &op.input_type)
            } else {
                None
            },
            res_class: record_class(spec, &success),
            // The datagram ordinal is the op's @wire-id when present; otherwise a
            // channel-agreed placeholder the user fills in.
            op_ord: op.wire_id.unwrap_or(1),
        });
    }
    None
}

/// The Ruby class name a type expression names *iff* it references a generated record;
/// `None` for any other type (so the datagram/events sections only fire for records).
fn record_class(spec: &CsilSpecSerialized, ty: &CsilTypeExpression) -> Option<String> {
    match ty {
        CsilTypeExpression::Reference(name) if find_record(spec, name).is_some() => {
            Some(ruby_class_name(name))
        }
        _ => None,
    }
}

/// The pieces the Events session needs: the generated router module, its outbound encoder,
/// the handler class, the wire service, the inbound/outbound record class names, and a
/// constructible outbound record literal.
struct ChannelExample {
    router_module: String,
    wire_service: String,
    encode_fn: String,
    handlers_class: String,
    inbound_class: String,
    outbound_class: String,
    outbound_sample: String,
}

/// The first service (in rule order) with a `<->` op whose inbound (input) and outbound
/// (success output) are both record references, so the generated router + encoder + per-type
/// codec helpers all exist. `None` when no service has a usable channel op — the Events
/// section then shows the handshake/heartbeat without dispatch wiring.
fn first_channel_example(spec: &CsilSpecSerialized) -> Option<ChannelExample> {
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
            let (Some(inbound), Some(outbound)) = (
                record_class(spec, &op.input_type),
                record_class(spec, &success),
            ) else {
                continue;
            };
            let base = service_base(&rule.name);
            let method = ruby_method_name(&op.name);
            return Some(ChannelExample {
                router_module: format!("{base}Router"),
                wire_service: spec.declared_name(&rule.name).to_string(),
                encode_fn: format!("encode_{method}"),
                handlers_class: format!("{base}Handlers"),
                inbound_class: inbound,
                outbound_class: outbound,
                outbound_sample: ruby_sample(spec, &success),
            });
        }
    }
    None
}

/// A constructible Ruby literal for `ty`: real values for scalars/collections and a
/// `Type.new(field: ...)` for a record reference (required fields only). Shapes a
/// generic sample can't fabricate (choices, tuples, unknown refs) fall back to `nil`,
/// which the user fills in.
fn ruby_sample(spec: &CsilSpecSerialized, ty: &CsilTypeExpression) -> String {
    match codec_unwrap(ty) {
        CsilTypeExpression::Builtin(name) => match name.as_str() {
            "text" | "tstr" => "\"example\"".to_string(),
            "bool" => "false".to_string(),
            "bytes" | "bstr" => "\"\".b".to_string(),
            "date" => "Date.new(1970, 1, 1)".to_string(),
            "timestamp" | "cddl_time" => "Time.now".to_string(),
            "decimal" => "BigDecimal(\"0\")".to_string(),
            "int" | "uint" => "0".to_string(),
            "float" => "0.0".to_string(),
            _ => "nil".to_string(),
        },
        CsilTypeExpression::Array { .. } => "[]".to_string(),
        CsilTypeExpression::Map { .. } => "{}".to_string(),
        CsilTypeExpression::Reference(name) => match find_record(spec, name) {
            Some(group) => record_literal(spec, name, group),
            None => "nil".to_string(),
        },
        _ => "nil".to_string(),
    }
}

/// `Type.new(field: <sample>, ...)` over a record's required fields, keyed by the
/// `Data.define` member names the generated value object uses (`ruby_member_name`,
/// escaped when a field collides with a method Ruby already defines on the instance).
fn record_literal(spec: &CsilSpecSerialized, name: &str, group: &CsilGroupExpression) -> String {
    let class = ruby_class_name(name);
    let fields: Vec<String> = group
        .entries
        .iter()
        .filter(|e| e.key.is_some())
        .filter(|e| !matches!(e.occurrence, Some(CsilOccurrence::Optional)))
        .map(|e| {
            let member = ruby_member_name(&field_name(e.key.as_ref().unwrap()));
            format!("{member}: {}", ruby_sample(spec, &e.value_type))
        })
        .collect();
    if fields.is_empty() {
        format!("{class}.new")
    } else {
        format!("{class}.new({})", fields.join(", "))
    }
}

/// The record a type reference names, if any. A `Name = { ... }` rule parses as
/// `TypeDef(Group(..))`, while a bare group rule is `GroupDef(..)`; both are records.
fn find_record<'a>(spec: &'a CsilSpecSerialized, name: &str) -> Option<&'a CsilGroupExpression> {
    spec.rules
        .iter()
        .filter(|r| r.name == name)
        .find_map(|r| match &r.rule_type {
            CsilRuleType::GroupDef(g) => Some(g),
            CsilRuleType::TypeDef(CsilTypeExpression::Group(g)) => Some(g),
            _ => None,
        })
}

/// The `lib/<gem>.rb` entry point: a require_relative for each relocated source so a
/// single `require "<gem>"` loads the whole generated surface.
fn emit_gem_entry(requires: &[String]) -> String {
    let mut content = String::new();
    content.push_str(FROZEN_HEADER);
    content.push('\n');
    content.push_str("# Code generated by csilgen; DO NOT EDIT.\n\n");
    for module in requires {
        content.push_str(&format!(
            "require_relative {}\n",
            ruby_string_literal(module)
        ));
    }
    finalize(content)
}

/// The `<gem>.gemspec`. `files` is globbed from `lib/` so it tracks whatever surface
/// was generated, and `required_ruby_version` is `>= 3.2` because the value objects are
/// `Data.define`. No runtime dependencies: the generated codec is self-contained.
fn emit_gemspec(gem_name: &str, version: &str) -> String {
    let name_lit = ruby_string_literal(gem_name);
    let version_lit = ruby_string_literal(version);
    let summary_lit = ruby_string_literal(&format!("CSIL-generated Ruby package {gem_name}."));

    let mut content = String::new();
    content.push_str(FROZEN_HEADER);
    content.push('\n');
    content.push_str("# Code generated by csilgen; DO NOT EDIT.\n\n");
    content.push_str("Gem::Specification.new do |spec|\n");
    content.push_str(&format!("  spec.name = {name_lit}\n"));
    content.push_str(&format!("  spec.version = {version_lit}\n"));
    content.push_str(&format!("  spec.summary = {summary_lit}\n"));
    content.push_str("  spec.authors = [\"csilgen\"]\n");
    content.push_str("  spec.license = \"Apache-2.0\"\n");
    content.push_str("  spec.required_ruby_version = \">= 3.2\"\n");
    content.push_str("  spec.files = Dir[\"lib/**/*.rb\"]\n");
    content.push_str("  spec.require_paths = [\"lib\"]\n");
    content.push_str("end\n");
    finalize(content)
}

// ---------------------------------------------------------------------------
// Naming
// ---------------------------------------------------------------------------

/// A CSIL type name (snake_case) → a Ruby class/constant name (PascalCase).
fn ruby_class_name(name: &str) -> String {
    name.to_case(Case::Pascal)
}

/// A CSIL operation name (kebab-case) → a Ruby method name (snake_case). A kebab is
/// illegal in a Ruby method name, so `deposit-claim` → `deposit_claim`.
fn ruby_method_name(name: &str) -> String {
    name.to_case(Case::Snake)
}

/// A field-reader reference safe to use as a bare expression inside an instance method.
/// A CSIL field whose name is a Ruby keyword (e.g. `when`, `class`, `end`) generates a
/// `Data` reader of that name, but the keyword cannot be written bare — only with an
/// explicit receiver — so reserved names are qualified as `self.<name>`. The field name
/// itself is never altered (it is the verbatim CBOR map key), only how it is read.
fn ruby_reader_ref(field: &str) -> String {
    const RUBY_KEYWORDS: &[&str] = &[
        "BEGIN",
        "END",
        "alias",
        "and",
        "begin",
        "break",
        "case",
        "class",
        "def",
        "defined?",
        "do",
        "else",
        "elsif",
        "end",
        "ensure",
        "false",
        "for",
        "if",
        "in",
        "module",
        "next",
        "nil",
        "not",
        "or",
        "redo",
        "rescue",
        "retry",
        "return",
        "self",
        "super",
        "then",
        "true",
        "undef",
        "unless",
        "until",
        "when",
        "while",
        "yield",
        "__FILE__",
        "__LINE__",
        "__ENCODING__",
    ];
    if RUBY_KEYWORDS.contains(&field) {
        format!("self.{field}")
    } else {
        field.to_string()
    }
}

/// Every method Ruby already defines on a `Data.define` instance — Object/Kernel/
/// BasicObject plus Data's own `with`/`to_h`/`members`/`deconstruct`/`deconstruct_keys`
/// — computed empirically on Ruby 3.4.8 via
/// `Data.define(:probe).instance_methods(true) - [:probe]`. Declaring a member of one
/// of these names doesn't just add a reader: it silently redefines that method on the
/// instance. Three (`object_id`, `__id__`, `__send__`) are hardcoded into MRI's
/// "redefining '%s' may cause serious problems" warning. Several more break outright
/// the moment the shadowed method is used the normal way, since the generated
/// accessor takes no arguments where the real method requires one:
/// `Data.define(:initialize)` breaks the constructor itself (`ArgumentError` on
/// `.new`), `Data.define(:with)`/`:deconstruct_keys` break Data's own copy/pattern-
/// match affordances, and `:send`/`:method`/etc. break the moment a caller invokes
/// them with an argument. The rest (`class`, `hash`, `frozen?`, `itself`, ...) neither
/// warn nor raise — they just silently return the field instead of the real value,
/// which is the same hazard RuboCop's `Lint/StructNewOverride` flags for `Struct.new`
/// (this list is the `Data` analogue of that cop's `STRUCT_METHOD_NAMES`).
const RUBY_RESERVED_MEMBERS: &[&str] = &[
    "Array",
    "Complex",
    "Float",
    "Hash",
    "Integer",
    "Rational",
    "String",
    "__callee__",
    "__dir__",
    "__id__",
    "__method__",
    "__send__",
    "abort",
    "at_exit",
    "autoload",
    "autoload?",
    "binding",
    "block_given?",
    "caller",
    "caller_locations",
    "catch",
    "class",
    "clone",
    "deconstruct",
    "deconstruct_keys",
    "define_singleton_method",
    "display",
    "dup",
    "enum_for",
    "eql?",
    "equal?",
    "eval",
    "exec",
    "exit",
    "exit!",
    "extend",
    "fail",
    "fork",
    "format",
    "freeze",
    "frozen?",
    "gem",
    "gem_original_require",
    "gets",
    "global_variables",
    "hash",
    "initialize",
    "initialize_clone",
    "initialize_copy",
    "initialize_dup",
    "inspect",
    "instance_eval",
    "instance_exec",
    "instance_of?",
    "instance_variable_defined?",
    "instance_variable_get",
    "instance_variable_set",
    "instance_variables",
    "is_a?",
    "iterator?",
    "itself",
    "kind_of?",
    "lambda",
    "load",
    "local_variables",
    "loop",
    "members",
    "method",
    "method_missing",
    "methods",
    "nil?",
    "object_id",
    "open",
    "p",
    "pp",
    "print",
    "printf",
    "private_methods",
    "proc",
    "protected_methods",
    "public_method",
    "public_methods",
    "public_send",
    "putc",
    "puts",
    "raise",
    "rand",
    "readline",
    "readlines",
    "remove_instance_variable",
    "require",
    "require_relative",
    "respond_to?",
    "respond_to_missing?",
    "select",
    "send",
    "set_trace_func",
    "singleton_class",
    "singleton_method",
    "singleton_method_added",
    "singleton_method_removed",
    "singleton_method_undefined",
    "singleton_methods",
    "sleep",
    "spawn",
    "sprintf",
    "srand",
    "syscall",
    "system",
    "tap",
    "test",
    "then",
    "throw",
    "to_enum",
    "to_h",
    "to_s",
    "trace_var",
    "trap",
    "untrace_var",
    "warn",
    "with",
    "yield_self",
];

/// The `Data.define` member identifier for a CSIL field: a name that collides with a
/// method Ruby already defines on the instance (`RUBY_RESERVED_MEMBERS`) takes a
/// trailing underscore, exactly as `c_member`/the C# self-named-type escape do for
/// their own collision classes. The CBOR wire key is never routed through this — it
/// stays the verbatim CSIL field name (`field_name`), so `object_id` still round-trips
/// as `"object_id"` on the wire while the Ruby accessor is `object_id_`.
fn ruby_member_name(field: &str) -> String {
    if RUBY_RESERVED_MEMBERS.contains(&field) {
        format!("{field}_")
    } else {
        field.to_string()
    }
}

/// PascalCase a name with a simple hand-rolled rule (capitalize after `-`/`_`).
/// convert_case diverges on acronyms, and the class names built from this must stay
/// stable, so it is not `to_case(Case::Pascal)`. Used only for Ruby identifiers —
/// wire strings carry the verbatim CSIL names instead (csil-rpc-transport.md §1.1).
fn pascal_name(name: &str) -> String {
    let mut out = String::new();
    let mut cap = true;
    for ch in name.chars() {
        if ch == '-' || ch == '_' {
            cap = true;
        } else if cap {
            out.extend(ch.to_uppercase());
            cap = false;
        } else {
            out.push(ch);
        }
    }
    out
}

/// Strip a trailing `Service` suffix and PascalCase, used only for Ruby identifiers
/// (the `<Base>Client`/`<Base>Handlers`/`<Base>Router` class and module names). Wire
/// strings carry the verbatim CSIL service name instead (csil-rpc-transport.md §1.1).
fn service_base(name: &str) -> String {
    let pascal = pascal_name(name);
    pascal
        .strip_suffix("Service")
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or(pascal)
}

// ---------------------------------------------------------------------------
// Ruby string literals
// ---------------------------------------------------------------------------

/// A complete, always-valid Ruby double-quoted string literal for `s`, so an embedded
/// quote, backslash, or newline can never break the surrounding source. `#` is escaped
/// because Ruby performs `#{...}`/`#@`/`#$` interpolation inside double quotes.
fn ruby_string_literal(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '#' => out.push_str("\\#"),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

// ---------------------------------------------------------------------------
// Value types
// ---------------------------------------------------------------------------

const FROZEN_HEADER: &str = "# frozen_string_literal: true\n";

/// Normalize a generated file to exactly one trailing newline. The per-type/-class
/// emitters each append a separating blank line, which would otherwise leave the file
/// ending in two newlines (a `Layout/TrailingEmptyLines` offense under standardrb).
fn finalize(mut content: String) -> String {
    while content.ends_with('\n') {
        content.pop();
    }
    content.push('\n');
    content
}

/// Constants the enum class declares itself, which a member must not reassign.
const RUBY_ENUM_CONSTANTS: &[&str] = &["NUMBERS", "BY_NUMBER", "MEMBERS_BY_WIRE"];

/// The member constants (`CALENDARS_READ`) and wire values of a text enum, or `None`
/// for any other choice. The shared splitter makes the words, so every generator
/// agrees on them; a constant must start with a letter and must not be one of the
/// class's own constants.
fn ruby_enum_members(arms: &[CsilTypeExpression]) -> Option<Vec<(String, &str)>> {
    let values: Vec<&str> = csilgen_common::text_enum_members(arms)?
        .into_iter()
        .map(|(_, value)| value)
        .collect();
    let idents = csilgen_common::member_idents(
        &values,
        |words| words.join("_").to_ascii_uppercase(),
        |name| {
            name.starts_with(|c: char| c.is_ascii_alphabetic())
                && !RUBY_ENUM_CONSTANTS.contains(&name)
        },
    );
    Some(idents.into_iter().zip(values).collect())
}

fn generate_types_file(spec: &CsilSpecSerialized) -> Option<String> {
    let mut body = String::new();
    let mut has_types = false;

    for rule in &spec.rules {
        let group = match &rule.rule_type {
            CsilRuleType::GroupDef(group) => Some(group),
            CsilRuleType::TypeDef(CsilTypeExpression::Group(group)) => Some(group),
            _ => None,
        };
        if let Some(group) = group {
            has_types = true;
            body.push_str(&emit_value_type(&rule.name, &rule.doc_comments, group));
            continue;
        }
        if let CsilRuleType::TypeDef(CsilTypeExpression::Choice(arms))
        | CsilRuleType::TypeChoice(arms) = &rule.rule_type
            && let Some(members) = ruby_enum_members(arms)
        {
            has_types = true;
            let class = ruby_class_name(&rule.name);
            body.push_str(&format!("class {class} < String\n"));
            for (member, wire) in &members {
                body.push_str(&format!(
                    "  {member} = new({}).freeze\n",
                    ruby_string_literal(wire)
                ));
            }
            let names = members
                .iter()
                .map(|(name, _)| name.as_str())
                .collect::<Vec<_>>()
                .join(", ");
            if let Some(numbers) = csilgen_common::enum_numbers(arms) {
                let entries = members
                    .iter()
                    .zip(&numbers)
                    .map(|((member, _), n)| format!("{member} => {n}"))
                    .collect::<Vec<_>>()
                    .join(", ");
                body.push_str(&format!("  NUMBERS = {{{entries}}}.freeze\n  BY_NUMBER = NUMBERS.invert.freeze\n  def self.to_number(value)\n    NUMBERS.fetch(value) {{ raise ArgumentError, \"unknown {class} member\" }}\n  end\n\n  def self.from_number(value)\n    BY_NUMBER.fetch(value) {{ raise ArgumentError, \"unknown {class} number\" }}\n  end\n\n"));
            }
            body.push_str(&format!("  MEMBERS_BY_WIRE = [{names}].to_h {{ |v| [v, v] }}.freeze\n  private_class_method :new\n\n  def self.from_wire(value)\n    MEMBERS_BY_WIRE.fetch(value) {{ raise ArgumentError, \"unknown {class} value: #{{value.inspect}}\" }}\n  end\nend\n\n"));
            continue;
        }
        if let CsilRuleType::TypeDef(type_expr) = &rule.rule_type {
            has_types = true;
            // Ruby is dynamically typed and has no type alias; surface the aliased
            // shape as a comment so the intent stays visible to a reader.
            for line in &rule.doc_comments {
                body.push_str(&format!("# {line}\n"));
            }
            body.push_str(&format!(
                "# {} is an alias for {}.\n\n",
                ruby_class_name(&rule.name),
                map_csil_type_to_ruby(type_expr)
            ));
        }
    }

    if !has_types && spec.rpc_operations().next().is_none() {
        return None;
    }

    let mut content = String::new();
    content.push_str(FROZEN_HEADER);
    content.push('\n');
    content.push_str("# Code generated by csilgen; DO NOT EDIT.\n\n");
    // Only `require` what mapped/validated types actually use, so a spec of plain
    // scalars never pulls in bigdecimal/time.
    let mut needs_blank = false;
    if spec.uses_builtin("decimal") {
        content.push_str("require \"bigdecimal\"\n");
        needs_blank = true;
    }
    if spec.uses_builtin("date") {
        content.push_str("require \"date\"\n");
        needs_blank = true;
    }
    // `cddl_time` bounds and defaults are RFC 3339 text read by `Time.iso8601`.
    if spec.uses_builtin("timestamp") || spec.uses_builtin("cddl_time") {
        content.push_str("require \"time\"\n");
        needs_blank = true;
    }
    if needs_blank {
        content.push('\n');
    }
    content.push_str(&body);
    Some(finalize(content))
}

/// Emit one `Data.define` value object. Optional fields and `.default`/`@default`
/// operators force an `initialize` override (Data has no default-arg constructor), and
/// any field carrying a runtime constraint adds a `validate` method.
fn emit_value_type(name: &str, doc_comments: &[String], group: &CsilGroupExpression) -> String {
    let class_name = ruby_class_name(name);
    let mut out = String::new();

    for line in doc_comments {
        out.push_str(&format!("# {line}\n"));
    }

    let fields: Vec<&CsilGroupEntry> = group.entries.iter().filter(|e| e.key.is_some()).collect();

    // A per-field summary comment: Ruby can't attach a doc to a `Data.define` member,
    // so the field/type lines sit above the class as a readable header. A field whose
    // name collides with a method Ruby already defines (RUBY_RESERVED_MEMBERS) notes
    // the escaped Ruby member alongside the verbatim wire field, since the two diverge.
    for entry in &fields {
        let field = field_name(entry.key.as_ref().unwrap());
        let member = ruby_member_name(&field);
        let ty = map_csil_type_to_ruby(&entry.value_type);
        let suffix = if member == field {
            String::new()
        } else {
            format!(" (Ruby member: {member})")
        };
        if let Some(desc) = field_description(&entry.metadata) {
            out.push_str(&format!("# {field} [{ty}]{suffix} {desc}\n"));
        } else {
            out.push_str(&format!("# {field} [{ty}]{suffix}\n"));
        }
        if let Some(depends) = depends_comment(&entry.metadata) {
            out.push_str(&format!("#   depends-on: {depends}\n"));
        }
    }

    let members: Vec<String> = fields
        .iter()
        .map(|e| {
            format!(
                ":{}",
                ruby_member_name(&field_name(e.key.as_ref().unwrap()))
            )
        })
        .collect();

    let needs_initialize = fields.iter().any(|e| {
        matches!(e.occurrence, Some(CsilOccurrence::Optional)) || entry_default_value(e).is_some()
    });
    let needs_validate = fields.iter().any(|e| entry_has_check(e));

    if members.is_empty() {
        out.push_str(&format!("{class_name} = Data.define\n\n"));
        return out;
    }

    if !needs_initialize && !needs_validate {
        out.push_str(&format!(
            "{class_name} = Data.define({})\n\n",
            members.join(", ")
        ));
        return out;
    }

    out.push_str(&format!(
        "{class_name} = Data.define({}) do\n",
        members.join(", ")
    ));

    if needs_initialize {
        out.push_str(&emit_initialize(&fields));
    }

    if needs_validate {
        if needs_initialize {
            out.push('\n');
        }
        out.push_str(&emit_validate(&fields));
    }

    out.push_str("end\n\n");
    out
}

/// `Data.define` generates a keyword constructor with no defaults; reopening it lets
/// optional fields default to `nil` and `.default(...)` fields to their literal. A bare
/// `super` forwards the same-named keyword args to the generated constructor.
fn emit_initialize(fields: &[&CsilGroupEntry]) -> String {
    // Ruby requires every optional keyword parameter to follow the required ones, so
    // the two are collected separately and concatenated. `super` forwards arguments by
    // name, so this reordering relative to the field/member order is purely cosmetic.
    let mut required = Vec::new();
    let mut optional = Vec::new();
    for entry in fields {
        let member = ruby_member_name(&field_name(entry.key.as_ref().unwrap()));
        if let Some(default) = entry_default_value(entry) {
            let value = literal_value_to_ruby_value(default, &entry.value_type);
            optional.push(format!("{member}: {value}"));
        } else if matches!(entry.occurrence, Some(CsilOccurrence::Optional)) {
            optional.push(format!("{member}: nil"));
        } else {
            required.push(format!("{member}:"));
        }
    }
    let mut params = required;
    params.extend(optional);
    let mut out = String::new();
    out.push_str(&format!("  def initialize({})\n", params.join(", ")));
    out.push_str("    super\n");
    out.push_str("  end\n");
    out
}

/// A field's Ruby reader name plus whether it is optional (may be `nil`). Threaded
/// through the check emitters so each guards a `nil` optional before reading it.
#[derive(Clone, Copy)]
struct FieldRef<'a> {
    name: &'a str,
    optional: bool,
}

/// Emit the `validate` method: idiomatic Ruby raises `ArgumentError` on the first
/// violation. Optional fields are guarded so a `nil` value is skipped rather than
/// raising a `NoMethodError`.
fn emit_validate(fields: &[&CsilGroupEntry]) -> String {
    let mut out = String::new();
    out.push_str("  # Raises ArgumentError on the first constraint violation.\n");
    out.push_str("  def validate\n");
    for entry in fields {
        let member = ruby_member_name(&field_name(entry.key.as_ref().unwrap()));
        let fref = FieldRef {
            name: &member,
            optional: matches!(entry.occurrence, Some(CsilOccurrence::Optional)),
        };
        for metadata in &entry.metadata {
            if let CsilFieldMetadata::Constraint(constraint) = metadata {
                emit_metadata_constraint(&mut out, fref, &entry.value_type, constraint);
            }
        }
        if let CsilTypeExpression::Constrained { constraints, .. } = &entry.value_type {
            for op in constraints {
                emit_control_op_check(&mut out, fref, &entry.value_type, op);
            }
        }
    }
    out.push_str("    nil\n");
    out.push_str("  end\n");
    out
}

/// Emit a single guarded check: `raise ArgumentError, <msg> if <guard><condition>`. The
/// guard skips the check when an optional field is `nil`.
fn push_guarded(out: &mut String, field: FieldRef, condition: &str, message: &str) {
    let lit = ruby_string_literal(message);
    let guard = if field.optional {
        format!("!{}.nil? && ", field.name)
    } else {
        String::new()
    };
    out.push_str(&format!(
        "    raise ArgumentError, {lit} if {guard}{condition}\n"
    ));
}

// ---------------------------------------------------------------------------
// Validation: which constraints actually yield a runtime check
// ---------------------------------------------------------------------------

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
    // `@default` is a constructor concern; every other annotation (including a `regex`
    // Custom) produces a runtime check.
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

/// Whether a field's (possibly constrained) base is an ordered core type needing a
/// typed bound rather than a bare scalar compare: `decimal` parses through
/// `BigDecimal`, `timestamp` through `Time.iso8601`.
enum OrderedKind {
    Numeric,
    Decimal,
    Timestamp,
    Date,
}

fn ordered_field_kind(value_type: &CsilTypeExpression) -> OrderedKind {
    let base = match value_type {
        CsilTypeExpression::Constrained { base_type, .. } => base_type.as_ref(),
        other => other,
    };
    if let CsilTypeExpression::Builtin(name) = base {
        match name.as_str() {
            "decimal" => OrderedKind::Decimal,
            "date" => OrderedKind::Date,
            "timestamp" | "cddl_time" => OrderedKind::Timestamp,
            _ => OrderedKind::Numeric,
        }
    } else {
        OrderedKind::Numeric
    }
}

fn literal_as_decimal_text(value: &CsilLiteralValue) -> Option<String> {
    match value {
        CsilLiteralValue::Text(s) => Some(s.clone()),
        CsilLiteralValue::Integer(i) => Some(i.to_string()),
        CsilLiteralValue::Float(f) => Some(f.to_string()),
        _ => None,
    }
}

fn literal_as_timestamp_text(value: &CsilLiteralValue) -> Option<String> {
    match value {
        CsilLiteralValue::Text(s) => Some(s.clone()),
        _ => None,
    }
}

/// Emit one ordered comparison honoring the field's type. `ruby_op` is the operator
/// whose truth means the constraint is violated (`.ge` is violated when the value is
/// `<` the bound). Numeric fields compare directly; `decimal`/`timestamp` parse the
/// bound into the matching Ruby value so the comparison always type-checks at runtime.
fn emit_ordered_check(
    out: &mut String,
    field: FieldRef,
    value_type: &CsilTypeExpression,
    op: (&str, &str),
    value: &CsilLiteralValue,
) {
    let (ruby_op, desc) = op;
    let access = field.name;
    let name = field.name;
    match ordered_field_kind(value_type) {
        OrderedKind::Numeric => {
            let bound = literal_value_to_ruby(value);
            let condition = format!("{access} {ruby_op} {bound}");
            let message = format!("field '{name}' must be {desc} {bound}");
            push_guarded(out, field, &condition, &message);
        }
        OrderedKind::Decimal => {
            let Some(text) = literal_as_decimal_text(value) else {
                return;
            };
            let bound = format!("BigDecimal({})", ruby_string_literal(&text));
            let condition = format!("{access} {ruby_op} {bound}");
            let message = format!("field '{name}' must be {desc} {text}");
            push_guarded(out, field, &condition, &message);
        }
        OrderedKind::Date => {
            let Some(text) = literal_as_timestamp_text(value) else {
                return;
            };
            let bound = format!(
                "Date.iso8601({}, Date::GREGORIAN)",
                ruby_string_literal(&text)
            );
            let condition = format!("{access} {ruby_op} {bound}");
            let message = format!("field '{name}' must be {desc} {text}");
            push_guarded(out, field, &condition, &message);
        }
        OrderedKind::Timestamp => {
            let Some(text) = literal_as_timestamp_text(value) else {
                return;
            };
            let bound = format!("Time.iso8601({})", ruby_string_literal(&text));
            let condition = format!("{access} {ruby_op} {bound}");
            let message = format!("field '{name}' must be {desc} {text}");
            push_guarded(out, field, &condition, &message);
        }
    }
}

/// Emit a single `@`-annotation ValidationConstraint as a Ruby check.
fn emit_metadata_constraint(
    out: &mut String,
    field: FieldRef,
    value_type: &CsilTypeExpression,
    constraint: &CsilValidationConstraint,
) {
    match constraint {
        CsilValidationConstraint::MinLength(n) => {
            let unit = if *n == 1 { "character" } else { "characters" };
            emit_len_check(out, field, "<", *n, &format!("at least {n} {unit}"));
        }
        CsilValidationConstraint::MaxLength(n) => {
            let unit = if *n == 1 { "character" } else { "characters" };
            emit_len_check(out, field, ">", *n, &format!("at most {n} {unit}"));
        }
        CsilValidationConstraint::MinItems(n) => {
            let unit = if *n == 1 { "item" } else { "items" };
            emit_len_check(out, field, "<", *n, &format!("at least {n} {unit}"));
        }
        CsilValidationConstraint::MaxItems(n) => {
            let unit = if *n == 1 { "item" } else { "items" };
            emit_len_check(out, field, ">", *n, &format!("at most {n} {unit}"));
        }
        CsilValidationConstraint::MinValue(v) => {
            emit_ordered_check(out, field, value_type, ("<", "at least"), v);
        }
        CsilValidationConstraint::MaxValue(v) => {
            emit_ordered_check(out, field, value_type, (">", "at most"), v);
        }
        CsilValidationConstraint::Custom { name, value } => {
            if name == "regex"
                && let CsilLiteralValue::Text(pattern) = value
            {
                emit_regex_check(out, field, pattern);
            }
        }
    }
}

/// Emit a single `.`-control-operator. Comparisons and size/regex become runtime
/// checks; `.default` is applied by `initialize`; the encoding-only operators
/// (.bits/.and/.within/.json/.cbor/.cborseq) leave a comment so their presence is
/// visible but they never fail validation.
fn emit_control_op_check(
    out: &mut String,
    field: FieldRef,
    value_type: &CsilTypeExpression,
    op: &CsilControlOperator,
) {
    let name = field.name;
    match op {
        CsilControlOperator::EnumNumber(_) => {}
        CsilControlOperator::GreaterEqual(v) => {
            emit_ordered_check(out, field, value_type, ("<", "at least"), v)
        }
        CsilControlOperator::LessEqual(v) => {
            emit_ordered_check(out, field, value_type, (">", "at most"), v)
        }
        CsilControlOperator::GreaterThan(v) => {
            emit_ordered_check(out, field, value_type, ("<=", "greater than"), v)
        }
        CsilControlOperator::LessThan(v) => {
            emit_ordered_check(out, field, value_type, (">=", "less than"), v)
        }
        CsilControlOperator::Equal(v) => {
            emit_ordered_check(out, field, value_type, ("!=", "equal to"), v)
        }
        CsilControlOperator::NotEqual(v) => {
            emit_ordered_check(out, field, value_type, ("==", "not equal to"), v)
        }
        CsilControlOperator::Size(size) => emit_size_check(out, field, size),
        CsilControlOperator::Regex(pattern) => emit_regex_check(out, field, pattern),
        CsilControlOperator::Default(_) => {}
        CsilControlOperator::Bits(bits) => {
            out.push_str(&format!(
                "    # field '{name}' carries .bits({bits}); a bit-set encoding hint, not a runtime check\n"
            ));
        }
        CsilControlOperator::And(_) => {
            out.push_str(&format!(
                "    # field '{name}' carries .and; intersection constraint left to the consumer\n"
            ));
        }
        CsilControlOperator::Within(_) => {
            out.push_str(&format!(
                "    # field '{name}' carries .within; range membership left to the consumer\n"
            ));
        }
        CsilControlOperator::Json | CsilControlOperator::Cbor | CsilControlOperator::Cborseq => {
            out.push_str(&format!(
                "    # field '{name}' carries an embedded-encoding operator; handled at (de)serialization, not validated\n"
            ));
        }
    }
}

/// A `.length`-based check shared by `@min-length`/`.size`/etc.; Ruby strings, arrays,
/// and hashes all respond to `.length`.
fn emit_len_check(out: &mut String, field: FieldRef, op: &str, n: u64, tail: &str) {
    let access = field.name;
    let name = field.name;
    let condition = format!("{access}.length {op} {n}");
    let message = format!("field '{name}' must have {tail}");
    push_guarded(out, field, &condition, &message);
}

fn emit_size_check(out: &mut String, field: FieldRef, size: &CsilSizeConstraint) {
    let mut one = |op: &str, n: u64, word: &str| {
        emit_len_check(out, field, op, n, &format!("{word} {n} elements"));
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

/// `Regexp.new(<literal>)` is used rather than a `/.../ ` literal so an arbitrary
/// pattern string can't break out of the regex delimiter; `match?` avoids setting the
/// `$~` global. The check fails when the value does NOT match.
fn emit_regex_check(out: &mut String, field: FieldRef, pattern: &str) {
    let access = field.name;
    let name = field.name;
    let condition = format!(
        "!{access}.match?(Regexp.new({}))",
        ruby_string_literal(pattern)
    );
    let message = format!("field '{name}' must match pattern '{pattern}'");
    push_guarded(out, field, &condition, &message);
}

// ---------------------------------------------------------------------------
// Defaults
// ---------------------------------------------------------------------------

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

/// A literal as a Ruby value for an `initialize` default, honoring `decimal`/`timestamp`
/// fields (a bare string literal would be the wrong runtime type for those).
fn literal_value_to_ruby_value(
    value: &CsilLiteralValue,
    value_type: &CsilTypeExpression,
) -> String {
    match ordered_field_kind(value_type) {
        OrderedKind::Decimal => {
            if let Some(text) = literal_as_decimal_text(value) {
                return format!("BigDecimal({})", ruby_string_literal(&text));
            }
        }
        OrderedKind::Date => {
            if let Some(text) = literal_as_timestamp_text(value) {
                return format!(
                    "Date.iso8601({}, Date::GREGORIAN)",
                    ruby_string_literal(&text)
                );
            }
        }
        OrderedKind::Timestamp => {
            if let Some(text) = literal_as_timestamp_text(value) {
                return format!("Time.iso8601({})", ruby_string_literal(&text));
            }
        }
        OrderedKind::Numeric => {}
    }
    literal_value_to_ruby(value)
}

fn literal_value_to_ruby(value: &CsilLiteralValue) -> String {
    match value {
        CsilLiteralValue::Integer(i) => i.to_string(),
        CsilLiteralValue::Float(f) => f.to_string(),
        CsilLiteralValue::Text(s) => ruby_string_literal(s),
        CsilLiteralValue::Bool(b) => b.to_string(),
        CsilLiteralValue::Null => "nil".to_string(),
        CsilLiteralValue::Bytes(_) => "\"\".b".to_string(),
        CsilLiteralValue::Array(elements) => {
            let formatted: Vec<String> = elements.iter().map(literal_value_to_ruby).collect();
            format!("[{}]", formatted.join(", "))
        }
    }
}

// ---------------------------------------------------------------------------
// Per-type CBOR codec (codec.rb)
// ---------------------------------------------------------------------------
//
// Ruby has no derive/serde CBOR ecosystem and a record's wire form must match the
// other languages byte-for-byte, so — like the C/Zig/OCaml/Dart/Swift/Go/Python
// generators — the Ruby generator emits a self-contained per-type codec. It is the
// one place this generator emits payload-wire bytes rather than shapes only, because
// nothing else can. Each record's map keys are laid down in canonical RFC 8949
// §4.2.1 order, fixed at generation time, so the bytes are stable without a runtime
// sort.

/// The CBOR encoding of a text key (major type 3 head + bytes); comparing these byte
/// vectors lexicographically is RFC 8949 §4.2.1 key ordering, computed once at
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

/// The CSIL rule names that get a generated codec. Only records (which encode as a
/// CBOR map) are covered; a `Reference` to one of these recurses into its codec.
fn codec_record_names(spec: &CsilSpecSerialized) -> std::collections::HashSet<String> {
    spec.rules
        .iter()
        .filter_map(|r| match &r.rule_type {
            CsilRuleType::GroupDef(_) => Some(r.name.clone()),
            CsilRuleType::TypeDef(CsilTypeExpression::Group(_)) => Some(r.name.clone()),
            _ => None,
        })
        .collect()
}

/// The transparent type aliases the codec resolves through: a `TypeDef` whose target
/// is a map / array / scalar / reference / tuple / constrained / all-literal choice
/// (NOT a record group or a *mixed* choice, which have their own handling). A field
/// referencing one must encode/decode as the underlying type rather than passing the
/// bare value through the stub. An all-literal named choice (an enum) is included
/// here rather than excluded outright: `enc_tree`/`dec_tree`'s own `Choice` arm
/// already gives a bare-literal value the identity encode plus decode membership
/// validation a reference to it needs, the same treatment an inline enum field
/// gets, so routing the reference through it here needs no separate mechanism.
fn codec_aliases(
    spec: &CsilSpecSerialized,
) -> std::collections::HashMap<String, CsilTypeExpression> {
    spec.rules
        .iter()
        .filter_map(|rule| match &rule.rule_type {
            CsilRuleType::TypeDef(t) => match t {
                CsilTypeExpression::Group(_) => None,
                CsilTypeExpression::Choice(choices) if !is_enum_choice(choices) => None,
                other => Some((rule.name.clone(), other.clone())),
            },
            _ => None,
        })
        .collect()
}

/// `choice_arm_literal` is the shared `csilgen_common` implementation now (was a local
/// duplicate here, mirroring the OCaml generator's own copy before its migration): it
/// sees through a trailing control-operator wrapper (`text / "a" / "b" .default "b"`'s
/// last arm parses as `Constrained { base_type: Literal("b"), .. }`, not a bare
/// `Literal`) so a `.default`-suffixed literal arm still counts as literal.
use csilgen_common::choice_arm_literal;

/// Is `choices` an all-literal choice (an enum like `"a" / "b"` or a MIXED-kind one
/// like `"a" / 1`)? Such a choice carries its own discriminant — the literal is the
/// value — so it rides the wire bare. A choice with any non-literal arm is a
/// tagged-sum union (handled separately). Thin wrapper over the shared
/// `csilgen_common::all_literal` (which is what actually implements the "any kind, or
/// a mix of kinds, is still an Enum" contract) kept so the many `is_enum_choice(...)`
/// call sites below don't all need renaming.
fn is_enum_choice(choices: &[CsilTypeExpression]) -> bool {
    csilgen_common::all_literal(choices)
}

/// The representative literal of an all-literal choice (any arm's, since
/// `enc_tree`'s inline `Choice` arm only needs to know *whether* every arm is a
/// literal, not which kind), or `None` for a mixed choice. Kept distinct from
/// `is_enum_choice` (a plain bool) because callers that already have the choices in
/// hand want the `Option` for an `if let`.
fn enum_literal_kind(choices: &[CsilTypeExpression]) -> Option<&CsilLiteralValue> {
    if choices.iter().any(|c| choice_arm_literal(c).is_none()) {
        return None;
    }
    choices.first().and_then(choice_arm_literal)
}

/// Named tagged-sum unions: a `TypeDef` whose target is a choice with at least one
/// non-literal arm (e.g. `IdOrName = uint / text`). The locked wire form is a 2-element
/// `[variant_index, value]` CBOR array, the index being the 0-based arm position in
/// declaration order. All-literal choices (enums) are excluded — they stay bare.
fn codec_unions(
    spec: &CsilSpecSerialized,
) -> std::collections::HashMap<String, Vec<CsilTypeExpression>> {
    spec.rules
        .iter()
        .filter_map(|rule| match &rule.rule_type {
            CsilRuleType::TypeDef(CsilTypeExpression::Choice(choices))
                if !is_enum_choice(choices) =>
            {
                Some((rule.name.clone(), choices.clone()))
            }
            _ => None,
        })
        .collect()
}

/// The Ruby `case` matcher that recognizes a value belonging to union arm `ty` at
/// encode time. Ruby carries no variant wrapper for a union (the value is just a raw
/// Integer/String/record), so the encoder dispatches on the runtime class, first match
/// in declaration order winning when two arms share a Ruby class.
fn ruby_union_guard(
    ty: &CsilTypeExpression,
    records: &std::collections::HashSet<String>,
) -> String {
    match codec_unwrap(ty) {
        CsilTypeExpression::Builtin(name) => match name.as_str() {
            "int" | "uint" => "Integer".to_string(),
            "float" => "Float".to_string(),
            "text" | "tstr" | "bytes" | "bstr" => "String".to_string(),
            "bool" => "TrueClass, FalseClass".to_string(),
            "date" => "Date".to_string(),
            "timestamp" | "cddl_time" => "Time".to_string(),
            "decimal" => "BigDecimal".to_string(),
            "nil" | "null" => "NilClass".to_string(),
            _ => "Object".to_string(),
        },
        CsilTypeExpression::Reference(name) if records.contains(name) => ruby_class_name(name),
        CsilTypeExpression::Array { .. } | CsilTypeExpression::Tuple(_) => "Array".to_string(),
        CsilTypeExpression::Map { .. } => "Hash".to_string(),
        // A literal arm (e.g. `"pending"`) shares its runtime class with any general
        // arm of the same base type (`text / "pending"` both guard `String`), so it
        // groups with that arm here instead of degrading to the catch-all `Object`
        // guard, which would shadow nothing ahead of it in declaration order.
        CsilTypeExpression::Literal(lit) => match lit {
            CsilLiteralValue::Integer(_) => "Integer".to_string(),
            CsilLiteralValue::Float(_) => "Float".to_string(),
            CsilLiteralValue::Text(_) | CsilLiteralValue::Bytes(_) => "String".to_string(),
            CsilLiteralValue::Bool(_) => "TrueClass, FalseClass".to_string(),
            CsilLiteralValue::Null => "NilClass".to_string(),
            CsilLiteralValue::Array(_) => "Array".to_string(),
        },
        _ => "Object".to_string(),
    }
}

/// A constraint wraps its base for codec purposes; the wire form is the base's.
fn codec_unwrap(ty: &CsilTypeExpression) -> &CsilTypeExpression {
    match ty {
        CsilTypeExpression::Constrained { base_type, .. } => codec_unwrap(base_type),
        other => other,
    }
}

/// A Ruby expression building the value-tree node for `expr` (a value of the Ruby
/// type for `ty`). The tree is plain Ruby (Integer/Float/bool/nil/String/Array/Hash)
/// plus `CsilCbor::Tag` for the tagged core types; `CsilCbor.encode` walks it. A
/// `bytes` field is forced to a binary String so the encoder keys it to CBOR major
/// type 2 — the text/bytes choice is driven by the CSIL field type here, not by the
/// runtime Ruby class (both are `String`).
fn enc_tree(
    ty: &CsilTypeExpression,
    expr: &str,
    records: &std::collections::HashSet<String>,
    aliases: &std::collections::HashMap<String, CsilTypeExpression>,
    unions: &std::collections::HashMap<String, Vec<CsilTypeExpression>>,
) -> String {
    match codec_unwrap(ty) {
        CsilTypeExpression::Builtin(name) => match name.as_str() {
            "int" | "uint" | "bool" => expr.to_string(),
            // An Integer in a float field would go out as a CBOR integer, which no
            // decoder accepts for a float.
            "float" => format!("Float({expr})"),
            "text" | "tstr" => expr.to_string(),
            "bytes" | "bstr" => format!("({expr}).b"),
            "date" => format!("CsilCbor.enc_date({expr})"),
            "timestamp" => format!("CsilCbor.enc_timestamp({expr})"),
            "cddl_time" => format!("CsilCbor.enc_cddl_time({expr})"),
            "decimal" => format!("CsilCbor::Tag.new(4, CsilCbor.decimal_to_tag({expr}))"),
            "nil" | "null" => "nil".to_string(),
            _ => format!("({expr})"),
        },
        CsilTypeExpression::Reference(name) if records.contains(name) => {
            format!("({expr}).csil_to_tree")
        }
        // A named tagged-sum union encodes via its generated helper to the locked
        // `[variant_index, value]` array form.
        CsilTypeExpression::Reference(name) if unions.contains_key(name) => {
            format!("CsilCbor.enc_union_{name}({expr})")
        }
        // A reference to a transparent alias (`StringInt64Map = {* text => int}`,
        // `Tags = [* text]`, `Uuid = text`) has no codec of its own; its Ruby value is
        // just the underlying Hash/Array/scalar, so encode it as the underlying type and
        // let the same `expr` flow through. A map-of-record alias recurses into the
        // record codec via the underlying Map's value type.
        CsilTypeExpression::Reference(name) if matches!(aliases.get(name), Some(CsilTypeExpression::Choice(arms)) if csilgen_common::enum_numbers(arms).is_some()) =>
        {
            format!("{}.to_number({expr})", ruby_class_name(name))
        }
        CsilTypeExpression::Reference(name) if aliases.contains_key(name) => {
            enc_tree(&aliases[name], expr, records, aliases, unions)
        }
        CsilTypeExpression::Array { element_type, .. } => {
            let inner = enc_tree(element_type, "csil_e", records, aliases, unions);
            format!("({expr}).map {{ |csil_e| {inner} }}")
        }
        CsilTypeExpression::Map { key, value, .. } => {
            let ek = enc_tree(key, "csil_k", records, aliases, unions);
            let ev = enc_tree(value, "csil_v", records, aliases, unions);
            format!(
                "({expr}).each_with_object({{}}) {{ |(csil_k, csil_v), csil_h| csil_h[{ek}] = {ev} }}"
            )
        }
        // A tuple is a positional CBOR array; its Ruby value is a same-length Array,
        // each position encoded per its own declared type (an absent optional
        // position rides as `nil` in place, matching the locked fixed-length wire).
        CsilTypeExpression::Tuple(group) => {
            let parts: Vec<String> = group
                .entries
                .iter()
                .enumerate()
                .map(|(i, e)| {
                    let elem = format!("({expr})[{i}]");
                    let enc = enc_tree(&e.value_type, &elem, records, aliases, unions);
                    if matches!(e.occurrence, Some(CsilOccurrence::Optional)) {
                        format!("({elem}).nil? ? nil : ({enc})")
                    } else {
                        enc
                    }
                })
                .collect();
            format!("[{}]", parts.join(", "))
        }
        // An inline (anonymous) choice at a field / array-element / map-value /
        // tuple-element position gets exactly the same wire treatment a reference to
        // a named choice would: an all-literal choice rides bare (Ruby's value
        // already IS the literal, so encoding it is the identity), a mixed choice
        // encodes to the locked `[variant_index, value]` tagged sum via
        // `union_encode_body` (the same arm-grouping/precedence logic
        // `emit_union_codec` uses for a named union, inlined rather than routed
        // through a top-level `enc_union_<name>` helper since an anonymous choice has
        // no rule name to hang one on).
        CsilTypeExpression::Choice(choices) => {
            if enum_literal_kind(choices).is_some() {
                format!("({expr})")
            } else {
                format!(
                    "({})",
                    union_encode_body(
                        choices,
                        &format!("({expr})"),
                        "inline",
                        records,
                        aliases,
                        unions
                    )
                )
            }
        }
        _ => format!("({expr})"),
    }
}

/// A Ruby expression decoding the value-tree node `expr` back into the Ruby value
/// for `ty`. `decode` already returns a binary String for major type 2 and a UTF-8
/// String for major type 3, so `text`/`bytes` need no further coercion here.
fn dec_tree(
    ty: &CsilTypeExpression,
    expr: &str,
    records: &std::collections::HashSet<String>,
    aliases: &std::collections::HashMap<String, CsilTypeExpression>,
    unions: &std::collections::HashMap<String, Vec<CsilTypeExpression>>,
) -> String {
    match codec_unwrap(ty) {
        CsilTypeExpression::Builtin(name) => match name.as_str() {
            "int" => format!("CsilCbor.dec_int({expr})"),
            "uint" => format!("CsilCbor.dec_uint({expr})"),
            "float" => format!("CsilCbor.dec_float({expr})"),
            "bool" => format!("CsilCbor.dec_bool({expr})"),
            "text" | "tstr" => format!("CsilCbor.dec_text({expr})"),
            "bytes" | "bstr" => format!("CsilCbor.dec_bytes({expr})"),
            "date" => format!("CsilCbor.as_date({expr})"),
            "timestamp" => format!("CsilCbor.as_timestamp({expr})"),
            "cddl_time" => format!("CsilCbor.as_cddl_time({expr})"),
            "decimal" => format!("CsilCbor.tag_to_decimal(({expr}).value)"),
            "nil" | "null" => "nil".to_string(),
            _ => expr.to_string(),
        },
        CsilTypeExpression::Reference(name) if records.contains(name) => {
            format!("{}.csil_from_tree({expr})", ruby_class_name(name))
        }
        // A named tagged-sum union decodes via its generated helper, reading the
        // `[variant_index, value]` array form back to the bare Ruby value.
        CsilTypeExpression::Reference(name) if unions.contains_key(name) => {
            format!("CsilCbor.dec_union_{name}({expr})")
        }
        // A reference to a transparent alias decodes as its underlying type; the decoded
        // Hash/Array/scalar is the alias's Ruby value verbatim. A map-of-record alias
        // recurses into the record codec via the underlying Map's value type.
        CsilTypeExpression::Reference(name) if matches!(aliases.get(name), Some(CsilTypeExpression::Choice(arms)) if csilgen_common::text_enum_members(arms).is_some()) =>
        {
            let Some(CsilTypeExpression::Choice(arms)) = aliases.get(name) else {
                unreachable!()
            };
            let method = if csilgen_common::enum_numbers(arms).is_some() {
                "from_number"
            } else {
                "from_wire"
            };
            format!("{}.{method}({expr})", ruby_class_name(name))
        }
        CsilTypeExpression::Reference(name) if aliases.contains_key(name) => {
            dec_tree(&aliases[name], expr, records, aliases, unions)
        }
        CsilTypeExpression::Array { element_type, .. } => {
            let inner = dec_tree(element_type, "csil_e", records, aliases, unions);
            format!("({expr}).map {{ |csil_e| {inner} }}")
        }
        CsilTypeExpression::Map { key, value, .. } => {
            let dk = dec_tree(key, "csil_k", records, aliases, unions);
            let dv = dec_tree(value, "csil_v", records, aliases, unions);
            format!(
                "CsilCbor.dyn_map({expr}).each_with_object({{}}) {{ |(csil_k, csil_v), csil_h| csil_h[{dk}] = {dv} }}"
            )
        }
        // Positional tuple decode: rebuild the Array from each position's own
        // declared type; an absent optional position decodes back to `nil`.
        CsilTypeExpression::Tuple(group) => {
            let parts: Vec<String> = group
                .entries
                .iter()
                .enumerate()
                .map(|(i, e)| {
                    let elem = format!("({expr})[{i}]");
                    let dec = dec_tree(&e.value_type, &elem, records, aliases, unions);
                    if matches!(e.occurrence, Some(CsilOccurrence::Optional)) {
                        format!("({elem}).nil? ? nil : ({dec})")
                    } else {
                        dec
                    }
                })
                .collect();
            format!("[{}]", parts.join(", "))
        }
        // An inline choice decodes with the same validation a named choice reference
        // gets: an all-literal choice validates wire-membership (`enum_literal_kind`
        // is `Some`), a mixed choice reads the `[variant_index, value]` tagged sum via
        // `union_decode_body`, both inlined for the same reason `enc_tree`'s `Choice`
        // arm is.
        CsilTypeExpression::Choice(choices) => {
            if enum_literal_kind(choices).is_some() {
                let mut whens = String::new();
                for c in choices {
                    if let Some(lit) = choice_arm_literal(c) {
                        let repr = literal_value_to_ruby(lit);
                        whens.push_str(&format!("when {repr} then {repr}\n"));
                    }
                }
                format!(
                    "(case ({expr})\n{whens}else\n  raise ArgumentError, \"csilgen: unknown inline literal #{{({expr}).inspect}}\"\nend)"
                )
            } else {
                let node = format!("({expr})");
                let idx_expr = format!("({node})[0]");
                let inner_expr = format!("({node})[1]");
                let body = union_decode_body(
                    choices,
                    &idx_expr,
                    &inner_expr,
                    "inline",
                    records,
                    aliases,
                    unions,
                );
                format!(
                    "(raise(ArgumentError, \"csilgen: inline union is not a 2-element array\") unless ({node}).is_a?(::Array) && ({node}).length == 2\n{body})"
                )
            }
        }
        _ => expr.to_string(),
    }
}

/// Choice arms grouped by their Ruby runtime-class guard (`ruby_union_guard`), in
/// first-declaration order, each guard's member arm indices in declaration order.
/// Shared by named-union codec emission (`emit_union_codec`) and the inline-choice
/// codec (`enc_tree`/`dec_tree`'s own `Choice` arm) so a value routes through
/// identical index/precedence logic whether the choice came from a named rule
/// reference or sits directly at a field/array-element/map-value/tuple-element
/// position.
fn guard_groups(
    choices: &[CsilTypeExpression],
    records: &std::collections::HashSet<String>,
) -> (Vec<String>, std::collections::HashMap<String, Vec<usize>>) {
    let mut guard_order: Vec<String> = Vec::new();
    let mut groups: std::collections::HashMap<String, Vec<usize>> =
        std::collections::HashMap::new();
    for (idx, arm) in choices.iter().enumerate() {
        let guard = ruby_union_guard(arm, records);
        let entry = groups.entry(guard.clone()).or_default();
        if entry.is_empty() {
            guard_order.push(guard);
        }
        entry.push(idx);
    }
    (guard_order, groups)
}

/// The `case #{value_expr} ... end` body (without the enclosing `def`) encoding a
/// union value to the locked `[variant_index, value]` CBOR-array wire form.
/// `value_expr` is any side-effect-free Ruby expression naming the candidate value
/// (a bare parameter for a named union, or a parenthesized field/element accessor
/// for an inline choice) -- it is referenced multiple times, so it must be cheap
/// and idempotent to evaluate. `ctx` names the choice for the "no arm matched"
/// error.
fn union_encode_body(
    choices: &[CsilTypeExpression],
    value_expr: &str,
    ctx: &str,
    records: &std::collections::HashSet<String>,
    aliases: &std::collections::HashMap<String, CsilTypeExpression>,
    unions: &std::collections::HashMap<String, Vec<CsilTypeExpression>>,
) -> String {
    let (guard_order, groups) = guard_groups(choices, records);
    let mut out = String::new();
    out.push_str(&format!("case {value_expr}\n"));
    // A mixed union (`text / "pending" / ...`) has a general arm and several literal
    // arms that all share one Ruby guard class (`String`); grouping by that guard —
    // mirroring the Go/Python generators' type-switch grouping — lets a literal arm
    // be checked by value ahead of the general arm within their shared class, instead
    // of the general arm's `when String` shadowing every literal that would otherwise
    // be unreachable in declaration order. `choice_arm_literal` sees through a
    // `.default`-style control-operator wrapper on the arm.
    for guard in &guard_order {
        let idxs = &groups[guard];
        let has_literal = idxs
            .iter()
            .any(|&i| choice_arm_literal(&choices[i]).is_some());
        if !has_literal {
            // Two non-literal arms CAN share one Ruby guard class (`text / bytes` both
            // guard `String`; two differently-shaped `Array`/`Hash` arms guard the
            // same container class) -- `ruby_union_guard` is a runtime-class dispatch,
            // not a structural one, so it genuinely cannot tell them apart. `idxs` is
            // already in ascending declaration order (built by iterating `choices` in
            // order in `guard_groups`), so `idxs[0]` deterministically picks the FIRST
            // declared arm of the group -- the only signal the spec author actually
            // controls -- rather than an arbitrary one.
            let i = idxs[0];
            let enc = enc_tree(&choices[i], value_expr, records, aliases, unions);
            out.push_str(&format!("when {guard}\n  [{i}, {enc}]\n"));
            continue;
        }
        // At least one literal shares this guard class: it is more specific than a
        // general arm of the same class and wins on value collision, so literals are
        // checked first by equality and keep their own declared index, and the
        // general arm — if present — is the fallback for every other value of that
        // class.
        let mut literal_idxs = Vec::new();
        let mut general_idx = None;
        for &i in idxs {
            if choice_arm_literal(&choices[i]).is_some() {
                literal_idxs.push(i);
            } else if general_idx.is_none() {
                // A guard group can hold TWO OR MORE general (non-literal) arms
                // alongside a literal (e.g. `text / "pending" / bytes`: `text` and
                // `bytes` both guard `String`, same as the literal "pending"). This
                // used to unconditionally overwrite `general_idx` on every non-literal
                // arm, so the LAST general arm silently won the runtime-type fallback
                // instead of the first -- for `text / "pending" / bytes` a plain text
                // value would wire-encode as variant 2 (`bytes`) rather than variant 0
                // (`text`), corrupting cross-language round-trips. Declaration order is
                // the only signal the spec author actually controls, so the FIRST
                // general arm wins (same fix shape as PHP's `union_encode_body`).
                general_idx = Some(i);
            }
        }
        out.push_str(&format!("when {guard}\n  case {value_expr}\n"));
        for i in literal_idxs {
            let lit = choice_arm_literal(&choices[i])
                .expect("literal_idxs filtered to literal-carrying arms above");
            let lit_value = literal_value_to_ruby(lit);
            let enc = enc_tree(&choices[i], value_expr, records, aliases, unions);
            out.push_str(&format!("  when {lit_value}\n    [{i}, {enc}]\n"));
        }
        out.push_str("  else\n");
        match general_idx {
            Some(gi) => {
                let enc = enc_tree(&choices[gi], value_expr, records, aliases, unions);
                out.push_str(&format!("    [{gi}, {enc}]\n"));
            }
            // No general arm to fall back to (every literal in this class is covered
            // but the value matched none of them): raise the same "no variant
            // matched" error the outer `case`'s own `else` would, rather than
            // inventing a new failure mode.
            None => out.push_str(&format!(
                "    raise ArgumentError, \"csilgen: value does not match any {ctx} variant\"\n"
            )),
        }
        out.push_str("  end\n");
    }
    out.push_str(&format!(
        "else\n  raise ArgumentError, \"csilgen: value does not match any {ctx} variant\"\nend\n"
    ));
    out
}

/// The `case #{idx_expr} ... end` body decoding a union's declared-index arm.
/// `inner_expr` (also referenced multiple times, so must be cheap/idempotent) names
/// the arm's payload; a literal arm validates it against the declared literal
/// rather than trusting the wire.
fn union_decode_body(
    choices: &[CsilTypeExpression],
    idx_expr: &str,
    inner_expr: &str,
    ctx: &str,
    records: &std::collections::HashSet<String>,
    aliases: &std::collections::HashMap<String, CsilTypeExpression>,
    unions: &std::collections::HashMap<String, Vec<CsilTypeExpression>>,
) -> String {
    let mut out = String::new();
    out.push_str(&format!("case {idx_expr}\n"));
    for (idx, arm) in choices.iter().enumerate() {
        if let Some(lit) = choice_arm_literal(arm) {
            let lit_value = literal_value_to_ruby(lit);
            out.push_str(&format!(
                "when {idx}\n  raise ArgumentError, \"csilgen: {ctx} variant {idx} expects #{{{lit_value}.inspect}}\" unless {inner_expr} == {lit_value}\n  {inner_expr}\n"
            ));
        } else {
            let dec = dec_tree(arm, inner_expr, records, aliases, unions);
            out.push_str(&format!("when {idx}\n  {dec}\n"));
        }
    }
    out.push_str(&format!(
        "else\n  raise ArgumentError, \"csilgen: unknown {ctx} variant index #{{{idx_expr}}}\"\nend\n"
    ));
    out
}

/// Re-indent a `union_encode_body`/`union_decode_body` block (each line at column 0)
/// under a method body, prefixing every line with `indent`.
fn reindent(block: &str, indent: &str) -> String {
    // `split` (not `lines`, which drops a trailing empty segment) so a block ending
    // in `\n` (every `union_encode_body`/`union_decode_body` does) keeps that
    // trailing newline -- otherwise the next `push_str` lands on the same source
    // line as this block's closing `end`.
    block
        .split('\n')
        .map(|line| {
            if line.is_empty() {
                String::new()
            } else {
                format!("{indent}{line}")
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Emit the tagged-sum encode/decode helpers for one named union, reopening `CsilCbor`.
/// `enc_union_<Name>` dispatches on the value's runtime class to its 0-based arm index,
/// pairing it with the arm's own encoded value; `dec_union_<Name>` reads `[index, value]`
/// and decodes the value per the arm at that index.
fn emit_union_codec(
    name: &str,
    choices: &[CsilTypeExpression],
    records: &std::collections::HashSet<String>,
    aliases: &std::collections::HashMap<String, CsilTypeExpression>,
    unions: &std::collections::HashMap<String, Vec<CsilTypeExpression>>,
) -> String {
    let mut out = String::new();
    out.push_str(&format!(
        "# Tagged-sum codec for the {name} union: the locked `[variant_index, value]`\n"
    ));
    out.push_str("# CBOR-array wire form, index being the 0-based arm in declaration order.\n");
    out.push_str("module CsilCbor\n  module_function\n\n");

    out.push_str(&format!("  def enc_union_{name}(value)\n"));
    let enc_body = union_encode_body(choices, "value", name, records, aliases, unions);
    out.push_str(&reindent(&enc_body, "    "));
    out.push_str("  end\n\n");

    out.push_str(&format!("  def dec_union_{name}(node)\n"));
    out.push_str(&format!(
        "    raise ArgumentError, \"csilgen: {name} is not a 2-element union array\" unless node.is_a?(::Array) && node.length == 2\n"
    ));
    out.push_str("    csil_idx, csil_inner = node\n");
    let dec_body = union_decode_body(
        choices,
        "csil_idx",
        "csil_inner",
        name,
        records,
        aliases,
        unions,
    );
    out.push_str(&reindent(&dec_body, "    "));
    out.push_str("  end\nend\n\n");
    out
}

/// Reopen one generated value class with `to_cbor` / `self.from_cbor` and the
/// internal tree builders the nested-record path calls. The map is built in
/// canonical key order; an absent optional is omitted on encode and read back as
/// `nil` (a missing key) on decode.
fn emit_record_codec(
    name: &str,
    group: &CsilGroupExpression,
    records: &std::collections::HashSet<String>,
    aliases: &std::collections::HashMap<String, CsilTypeExpression>,
    unions: &std::collections::HashMap<String, Vec<CsilTypeExpression>>,
) -> String {
    let class = ruby_class_name(name);
    let in_order: Vec<&CsilGroupEntry> = group.entries.iter().filter(|e| e.key.is_some()).collect();

    let mut out = String::new();
    out.push_str(&format!(
        "# CBOR codec for {class}: a map keyed by the verbatim CSIL field names in\n"
    ));
    out.push_str("# canonical RFC 8949 order.\n");
    out.push_str(&format!("class {class}\n"));

    out.push_str("  def to_cbor\n");
    out.push_str("    CsilCbor.encode(csil_to_tree)\n");
    out.push_str("  end\n\n");

    out.push_str("  def csil_to_tree\n");
    out.push_str("    csil_map = {}\n");
    // Canonical RFC 8949 key order, fixed here so the emitted map needs no runtime sort.
    let mut canonical = in_order.clone();
    canonical.sort_by(|a, b| {
        let ka = cbor_text_key_bytes(&field_name(a.key.as_ref().unwrap()));
        let kb = cbor_text_key_bytes(&field_name(b.key.as_ref().unwrap()));
        ka.cmp(&kb)
    });
    for entry in &canonical {
        // `field` is the verbatim CBOR map key (wire); `member` is the Ruby accessor,
        // escaped when the field collides with a method Ruby already defines on the
        // Data instance (RUBY_RESERVED_MEMBERS) — the two diverge only for those.
        let field = field_name(entry.key.as_ref().unwrap());
        let member = ruby_member_name(&field);
        let reader = ruby_reader_ref(&member);
        let node = enc_tree(&entry.value_type, &reader, records, aliases, unions);
        if matches!(entry.occurrence, Some(CsilOccurrence::Optional)) {
            out.push_str(&format!(
                "    csil_map[\"{field}\"] = {node} unless {reader}.nil?\n"
            ));
        } else {
            out.push_str(&format!("    csil_map[\"{field}\"] = {node}\n"));
        }
    }
    let keys = in_order
        .iter()
        .map(|e| field_name(e.key.as_ref().unwrap()))
        .collect::<Vec<_>>();
    if group.compact {
        out.push_str(&format!("    csil_map.values_at(*{keys:?})\n"));
    } else {
        out.push_str("    csil_map\n");
    }
    out.push_str("  end\n\n");

    out.push_str("  def self.from_cbor(bytes)\n");
    out.push_str("    csil_from_tree(CsilCbor.decode(bytes))\n");
    out.push_str("  end\n\n");

    out.push_str("  def self.csil_from_tree(node)\n");
    if group.compact {
        out.push_str(&format!("    raise ArgumentError, 'invalid compact record' unless node.is_a?(Array) && node.length == {}\n    node = {keys:?}.zip(node).to_h\n",keys.len()));
        for (entry, key) in in_order.iter().zip(keys) {
            if matches!(entry.occurrence, Some(CsilOccurrence::Optional)) {
                out.push_str(&format!("    node.delete({key:?}) if node[{key:?}].nil?\n"));
            }
        }
    } else {
        out.push_str(&format!("    CsilCbor.record_map(node, {class:?})\n"));
    }
    if in_order.is_empty() {
        out.push_str("    new\n");
    } else {
        out.push_str("    new(\n");
        let parts: Vec<String> = in_order
            .iter()
            .map(|entry| {
                // `field` stays the verbatim wire key for the `node[...]` lookup;
                // `member` (escaped when reserved) labels the constructor keyword arg.
                let field = field_name(entry.key.as_ref().unwrap());
                let member = ruby_member_name(&field);
                if matches!(entry.occurrence, Some(CsilOccurrence::Optional)) {
                    let access = format!("node[\"{field}\"]");
                    let dec = dec_tree(&entry.value_type, &access, records, aliases, unions);
                    format!("      {member}: (node.key?(\"{field}\") ? {dec} : nil)")
                } else {
                    let access = format!("CsilCbor.required(node, \"{field}\")");
                    let dec = dec_tree(&entry.value_type, &access, records, aliases, unions);
                    format!("      {member}: {dec}")
                }
            })
            .collect();
        out.push_str(&parts.join(",\n"));
        out.push('\n');
        if in_order.iter().any(|e| entry_has_check(e)) {
            out.push_str("    ).tap(&:validate)\n");
        } else {
            out.push_str("    )\n");
        }
    }
    out.push_str("  end\n");
    out.push_str("end\n\n");
    out
}

/// Build `codec.rb`: the self-contained canonical-CBOR module plus a reopening of
/// every generated value class with `to_cbor` / `self.from_cbor`. `None` when the
/// spec declares no record types. Named `codec.rb` (not `codec.gen.rb`) so a
/// consumer can `require_relative "codec"`.
fn generate_codec_file(spec: &CsilSpecSerialized) -> Option<String> {
    let records = codec_record_names(spec);
    if records.is_empty() && spec.rpc_operations().next().is_none() {
        return None;
    }
    let aliases = codec_aliases(spec);
    let unions = codec_unions(spec);

    let mut content = String::new();
    content.push_str(FROZEN_HEADER);
    content.push('\n');
    content.push_str("# Code generated by csilgen; DO NOT EDIT.\n\n");
    // The codec reopens the generated classes, so it needs them loaded first.
    content.push_str("require_relative \"types\"\n");
    if spec.uses_builtin("timestamp") {
        content.push_str("require \"time\"\n");
    }
    if spec.uses_builtin("decimal") {
        content.push_str("require \"bigdecimal\"\n");
    }
    content.push('\n');
    content.push_str(CODEC_RUNTIME_RUBY);
    if spec.uses_builtin("decimal") {
        content.push_str(CODEC_DECIMAL_RUBY);
    }
    if spec.uses_builtin("timestamp") {
        content.push_str(CODEC_TIMESTAMP_RUBY);
    }
    if spec.uses_builtin("cddl_time") {
        content.push_str(CODEC_CDDL_TIME_RUBY);
    }
    content.push('\n');

    // Union helpers precede the record codecs that call them (resolution is at call
    // time, but emitting the support code first reads top-down).
    for rule in &spec.rules {
        if let CsilRuleType::TypeDef(CsilTypeExpression::Choice(choices)) = &rule.rule_type
            && !is_enum_choice(choices)
        {
            content.push_str(&emit_union_codec(
                &rule.name, choices, &records, &aliases, &unions,
            ));
        }
    }

    for rule in &spec.rules {
        let group = match &rule.rule_type {
            CsilRuleType::GroupDef(group) => Some(group),
            CsilRuleType::TypeDef(CsilTypeExpression::Group(group)) => Some(group),
            _ => None,
        };
        if let Some(group) = group {
            content.push_str(&emit_record_codec(
                &rule.name, group, &records, &aliases, &unions,
            ));
        }
    }

    let mut refusals = std::collections::BTreeSet::new();
    content.push_str("module CsilCbor\n  module_function\n\n");
    let mut resolve = String::from("  def resolve_rpc_reply(service, op, variant, payload)\n");
    for (service, op, arms) in spec.rpc_operations() {
        let stem = ruby_method_name(&format!("{service}_{}", op.name));
        let method = &op.name;
        let success = spec.declared_name(arms[0].rpc_variant_name().unwrap());
        let enc = enc_tree(&arms[0], "value", &records, &aliases, &unions);
        let mut handler = format!(
            "  def encode_{stem}_reply\n    value = yield\n    [{success:?}, encode({enc})]\n"
        );
        let wire_service = spec.declared_name(service);
        resolve.push_str(&format!("    if service == {wire_service:?} && op == {method:?}\n      case variant\n      when {success:?} then return payload\n"));
        for arm in &arms[1..] {
            let name = arm.rpc_variant_name().unwrap();
            let wire = spec.declared_name(name);
            let class = format!("{}Refusal", ruby_class_name(name));
            if refusals.insert(class.clone()) {
                content.push_str(&format!("  class {class} < StandardError\n    attr_reader :value\n\n    def initialize(value)\n      @value = value\n      super({wire:?})\n    end\n  end\n\n"));
            }
            let enc = enc_tree(arm, "refusal.value", &records, &aliases, &unions);
            let dec = dec_tree(arm, "decode(payload)", &records, &aliases, &unions);
            handler.push_str(&format!(
                "  rescue {class} => refusal\n    [{wire:?}, encode({enc})]\n"
            ));
            resolve.push_str(&format!(
                "      when {wire:?} then raise {class}.new({dec})\n"
            ));
        }
        content.push_str(&handler);
        content.push_str("  end\n\n");
        resolve.push_str("      else raise ArgumentError, \"invalid RPC reply variant: #{variant.inspect}\"\n      end\n    end\n");
    }
    content.push_str(&resolve);
    content.push_str("    payload\n  end\nend\n");
    Some(finalize(content))
}

/// The self-contained canonical-CBOR runtime every generated codec builds on. It
/// walks a plain Ruby value tree (Integer/Float/true/false/nil/String/Array/Hash)
/// plus `CsilCbor::Tag` for the tagged core types, so the generated output needs no
/// third-party CBOR gem. The text/bytes split is by String encoding: a binary
/// (ASCII-8BIT) String is a `bytes` field (major type 2), any other encoding is
/// `text` (major type 3); the per-record codec sets the encoding from the CSIL type.
const CODEC_RUNTIME_RUBY: &str = r#"# A tagged CBOR value (major type 6): a semantic tag wrapping an inner value,
# carrying the timestamp (tag 0) and decimal (tag 4) core types through the
# otherwise-plain Ruby value tree.
module CsilCbor
  Tag = Struct.new(:tag, :value)

  module_function

  def enc_date(value)
    raise ArgumentError, "expected a calendar date" unless value.instance_of?(Date)
    tag = Tag.new(1004, value.iso8601.encode(Encoding::UTF_8))
    as_date(tag)
    tag
  end

  def as_date(node)
    unless node.is_a?(Tag) && node.tag == 1004 && node.value.is_a?(String) &&
           node.value.encoding == Encoding::UTF_8 && /\A[0-9]{4}-[0-9]{2}-[0-9]{2}\z/.match?(node.value)
      raise ArgumentError, "expected tag 1004 with YYYY-MM-DD text"
    end
    Date.iso8601(node.value, Date::GREGORIAN)
  end

  # Canonical-CBOR encode of a Ruby value tree to a binary String.
  def encode(value)
    buf = "".b
    put(buf, value)
    buf
  end

  def put_head(buf, major, arg)
    mt = major << 5
    if arg < 24
      buf << (mt | arg).chr
    elsif arg < 0x100
      buf << (mt | 24).chr << arg.chr
    elsif arg < 0x10000
      buf << (mt | 25).chr << [arg].pack("n")
    elsif arg < 0x100000000
      buf << (mt | 26).chr << [arg].pack("N")
    else
      buf << (mt | 27).chr << [arg >> 32, arg & 0xffffffff].pack("NN")
    end
  end

  def put(buf, value)
    case value
    when Integer
      if value >= 0
        put_head(buf, 0, value)
      else
        put_head(buf, 1, -1 - value)
      end
    when Float
      buf << "\xfb".b << [value].pack("G")
    when true
      buf << "\xf5".b
    when false
      buf << "\xf4".b
    when nil
      buf << "\xf6".b
    when String
      if value.encoding == Encoding::BINARY
        put_head(buf, 2, value.bytesize)
        buf << value
      else
        bin = value.b
        put_head(buf, 3, bin.bytesize)
        buf << bin
      end
    when Array
      put_head(buf, 4, value.length)
      value.each { |item| put(buf, item) }
    when Hash
      # RFC 8949 section 4.2.1: entries sorted by the bytes of each encoded key, which
      # is not the order of the Ruby keys ("b" sorts before "aa", 10 before -1).
      entries = value.map do |k, v|
        key = "".b
        put(key, k)
        [key, v]
      end
      entries.sort_by!(&:first)
      put_head(buf, 5, entries.length)
      entries.each do |key, v|
        buf << key
        put(buf, v)
      end
    when Tag
      put_head(buf, 6, value.tag)
      put(buf, value.value)
    else
      raise ArgumentError, "csilgen: cannot encode #{value.class}"
    end
  end

  # A decoded dynamic map (`{ * K => V }`): its keys must arrive in canonical order.
  def dyn_map(node)
    raise ArgumentError, "csil cbor: expected a map" unless node.is_a?(Hash)
    unless node.instance_variable_get(:@csil_canonical)
      raise ArgumentError, "csil cbor: map keys are not in canonical order"
    end

    node
  end

  # A decoded record: a map in any key order (`decode` already refused a repeated key).
  def record_map(node, name)
    raise ArgumentError, "csil cbor: #{name} is not a map" unless node.is_a?(Hash)

    node
  end

  def required(node, key)
    node.fetch(key) { raise ArgumentError, "csil cbor: missing key #{key.inspect}" }
  end

  def dec_int(value)
    raise ArgumentError, "csil cbor: expected an integer" unless value.is_a?(Integer)

    value
  end

  def dec_uint(value)
    raise ArgumentError, "csil cbor: expected an unsigned integer" unless value.is_a?(Integer) && value >= 0

    value
  end

  def dec_float(value)
    raise ArgumentError, "csil cbor: expected a float" unless value.is_a?(Float)

    value
  end

  def dec_bool(value)
    raise ArgumentError, "csil cbor: expected a bool" unless [true, false].include?(value)

    value
  end

  def dec_text(value)
    unless value.is_a?(String) && value.encoding == Encoding::UTF_8
      raise ArgumentError, "csil cbor: expected a text string"
    end

    value
  end

  def dec_bytes(value)
    unless value.is_a?(String) && value.encoding == Encoding::BINARY
      raise ArgumentError, "csil cbor: expected a byte string"
    end

    value
  end

  # Two encodings of one key would pass the key-order check as different keys, so a
  # map key must use the shortest head for its value or length.
  def shortest_head?(bin, pos)
    return true if pos >= bin.bytesize

    ib = bin.getbyte(pos)
    low = ib & 0x1f
    return true if (ib >> 5) == 7 || low < 24 || low > 27

    arg, = read_arg(bin, pos, low)
    arg >= { 24 => 24, 25 => 0x100, 26 => 0x10000, 27 => 0x100000000 }[low]
  end

  # Decode a binary String to a Ruby value tree.
  def decode(bytes)
    bin = bytes.b
    value, pos = take(bin, 0, 0)
    raise ArgumentError, "csilgen: trailing bytes" unless pos == bin.bytesize

    value
  end

  def read_arg(bin, pos, low)
    width = { 24 => 1, 25 => 2, 26 => 4, 27 => 8 }[low]
    if low >= 24 && (width.nil? || bin.bytesize - pos - 1 < width)
      raise ArgumentError, "csilgen: truncated argument"
    end
    if low < 24
      [low, pos + 1]
    elsif low == 24
      [bin.getbyte(pos + 1), pos + 2]
    elsif low == 25
      [bin[pos + 1, 2].unpack1("n"), pos + 3]
    elsif low == 26
      [bin[pos + 1, 4].unpack1("N"), pos + 5]
    elsif low == 27
      hi, lo = bin[pos + 1, 8].unpack("NN")
      [(hi << 32) | lo, pos + 9]
    else
      raise ArgumentError, "csilgen: bad head"
    end
  end

  # `unpack` has no half-precision code. Every half value is exact in binary64.
  def half_to_float(half)
    exponent = (half >> 10) & 0x1f
    mantissa = half & 0x3ff
    value =
      if exponent.zero? then Math.ldexp(mantissa, -24)
      elsif exponent == 31 then mantissa.zero? ? Float::INFINITY : Float::NAN
      else Math.ldexp(mantissa + 1024, exponent - 25)
      end
    (half & 0x8000).zero? ? value : -value
  end

  def take(bin, pos, depth)
    raise ArgumentError, "csilgen: nesting limit exceeded" if depth > 64
    raise ArgumentError, "csilgen: unexpected end of input" if pos >= bin.bytesize
    ib = bin.getbyte(pos)
    major = ib >> 5
    low = ib & 0x1f
    if major == 7
      case low
      when 20 then [false, pos + 1]
      when 21 then [true, pos + 1]
      when 22, 23 then [nil, pos + 1]
      when 25, 26, 27
        width = { 25 => 2, 26 => 4, 27 => 8 }[low]
        raise ArgumentError, "csilgen: truncated float" if bin.bytesize - pos - 1 < width
        case low
        when 25 then [half_to_float(bin[pos + 1, 2].unpack1("n")), pos + 3]
        when 26 then [[bin[pos + 1, 4].unpack1("N")].pack("N").unpack1("g"), pos + 5]
        else [bin[pos + 1, 8].unpack1("G"), pos + 9]
        end
      else raise ArgumentError, "csilgen: unsupported simple value"
      end
    else
      arg, p = read_arg(bin, pos, low)
      case major
      when 0
        [arg, p]
      when 1
        [-1 - arg, p]
      when 2
        raise ArgumentError, "csilgen: truncated byte string" if arg > bin.bytesize - p
        [bin[p, arg].b, p + arg]
      when 3
        raise ArgumentError, "csilgen: truncated text string" if arg > bin.bytesize - p
        text = bin[p, arg].dup.force_encoding(Encoding::UTF_8)
        raise ArgumentError, "csilgen: invalid utf-8" unless text.valid_encoding?
        [text, p + arg]
      when 4
        raise ArgumentError, "csilgen: array length exceeds remaining input" if arg > bin.bytesize - p
        items = []
        arg.times do
          item, p = take(bin, p, depth + 1)
          items << item
        end
        [items, p]
      when 5
        raise ArgumentError, "csilgen: map length exceeds remaining input" if arg > bin.bytesize - p
        hash = {}
        previous = nil
        canonical = true
        arg.times do
          start = p
          raise ArgumentError, "csil cbor: map key is not in shortest form" unless shortest_head?(bin, start)

          k, p = take(bin, p, depth + 1)
          raise ArgumentError, "csil cbor: duplicate key #{k.inspect}" if hash.key?(k)

          # Each key's encoded bytes are compared to the previous key's only, so the
          # check stays linear; a record ignores the result, a dynamic map needs it.
          key = bin.byteslice(start, p - start)
          canonical &&= previous.nil? || previous < key
          previous = key
          v, p = take(bin, p, depth + 1)
          hash[k] = v
        end
        hash.instance_variable_set(:@csil_canonical, canonical)
        [hash, p]
      when 6
        inner, p = take(bin, p, depth + 1)
        [Tag.new(arg, inner), p]
      else
        raise ArgumentError, "csilgen: bad major"
      end
    end
  end
end
"#;

/// The `decimal` core type's tag-4 (de)serializers, appended to `CsilCbor` only when
/// the spec uses `decimal` so a `bigdecimal` dependency is never pulled in otherwise.
/// Strict `timestamp` (tag 0) helpers per docs/cbor-wire-contract.md. The shape is
/// matched by hand because `Time.iso8601`/`Time.parse` accept forms the contract
/// refuses (a space separator, leap seconds, out-of-range offsets) and would make
/// this peer weaker than the others. `Time` keeps an exact Rational fraction, so
/// all nine digits survive and nothing is rounded.
const CODEC_TIMESTAMP_RUBY: &str = r#"
module CsilCbor
  module_function

  TIMESTAMP_SHAPE = /\A([0-9]{4})-([0-9]{2})-([0-9]{2})[Tt]([0-9]{2}):([0-9]{2}):([0-9]{2})(?:\.([0-9]{1,9}))?(?:[Zz]|([+-])([0-9]{2}):([0-9]{2}))\z/

  def timestamp_days_in_month(year, month)
    return 29 if month == 2 && (year % 4).zero? && (!(year % 100).zero? || (year % 400).zero?)

    [31, 28, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31][month - 1]
  end

  def as_timestamp(node)
    text = node.value if node.is_a?(Tag) && node.tag.zero?
    match = TIMESTAMP_SHAPE.match(text) if text.is_a?(String) && text.encoding == Encoding::UTF_8
    raise ArgumentError, "expected tag 0 with RFC 3339 timestamp text" unless match

    year, month, day, hour, minute, second = match[1..6].map { |part| Integer(part, 10) }
    unless year >= 1 && (1..12).cover?(month) && day >= 1 && day <= timestamp_days_in_month(year, month) &&
           hour <= 23 && minute <= 59 && second <= 59
      raise ArgumentError, "timestamp field out of range"
    end
    offset = 0
    if match[8]
      offset_hour = Integer(match[9], 10)
      offset_minute = Integer(match[10], 10)
      raise ArgumentError, "timestamp offset out of range" if offset_hour > 23 || offset_minute > 59

      offset = (offset_hour * 3600 + offset_minute * 60) * (match[8] == "-" ? -1 : 1)
    end
    nanos = match[7] ? Integer(match[7].ljust(9, "0"), 10) : 0
    value = Time.utc(year, month, day, hour, minute, second) - offset + Rational(nanos, 1_000_000_000)
    raise ArgumentError, "timestamp year outside 0001-9999" unless (1..9999).cover?(value.year)

    value
  end

  def enc_timestamp(value)
    raise ArgumentError, "expected a Time for a timestamp" unless value.is_a?(Time)

    utc = value.getutc
    raise ArgumentError, "timestamp year outside 0001-9999" unless (1..9999).cover?(utc.year)

    nanos = utc.subsec * 1_000_000_000
    raise ArgumentError, "timestamp fraction finer than nanoseconds" unless nanos.denominator == 1

    nanos = nanos.to_i
    fraction =
      if nanos.zero? then ""
      elsif (nanos % 1_000_000).zero? then format(".%03d", nanos / 1_000_000)
      elsif (nanos % 1000).zero? then format(".%06d", nanos / 1000)
      else format(".%09d", nanos)
      end
    text = format("%04d-%02d-%02dT%02d:%02d:%02d%sZ", utc.year, utc.month, utc.day, utc.hour, utc.min, utc.sec, fraction)
    Tag.new(0, text.encode(Encoding::UTF_8))
  end
end
"#;

/// `cddl_time` (tag 1, epoch seconds) helpers per docs/cbor-wire-contract.md. The
/// value is the same `Time` as `timestamp`, which holds nanoseconds, so p = 9. The
/// float steps use `Float` operands on both sides because an `Integer` or
/// `Rational` operand would make Ruby do exact arithmetic instead of binary64.
const CODEC_CDDL_TIME_RUBY: &str = r#"
module CsilCbor
  module_function

  CDDL_TIME_FIRST = -62_135_596_800
  CDDL_TIME_LAST = 253_402_300_799

  def as_cddl_time(node)
    raise ArgumentError, "expected tag 1 with epoch seconds" unless node.is_a?(Tag) && node.tag == 1

    number = node.value
    case number
    when Integer
      seconds = number
      nanos = 0
    when Float
      # The bounds are checked first so that `to_i` never makes a huge Integer.
      unless number.finite? && number >= CDDL_TIME_FIRST - 1 && number <= CDDL_TIME_LAST + 1
        raise ArgumentError, "cddl_time is not finite or outside years 0001-9999"
      end

      whole = number.floor.to_f
      scaled = (number - whole) * 1_000_000_000.0
      nanos = (scaled + 0.5).floor
      seconds = whole.to_i
      if nanos == 1_000_000_000
        seconds += 1
        nanos = 0
      end
    else
      raise ArgumentError, "cddl_time content must be an integer or a float"
    end
    raise ArgumentError, "cddl_time year outside 0001-9999" unless (CDDL_TIME_FIRST..CDDL_TIME_LAST).cover?(seconds)

    Time.at(seconds, nanos, :nsec).getutc
  end

  def enc_cddl_time(value)
    raise ArgumentError, "expected a Time for a cddl_time" unless value.is_a?(Time)

    seconds = value.to_i
    raise ArgumentError, "cddl_time year outside 0001-9999" unless (CDDL_TIME_FIRST..CDDL_TIME_LAST).cover?(seconds)

    nanos = value.subsec * 1_000_000_000
    raise ArgumentError, "cddl_time fraction finer than nanoseconds" unless nanos.denominator == 1

    nanos = nanos.to_i
    return Tag.new(1, seconds) if nanos.zero?

    Tag.new(1, seconds.to_f + nanos.to_f / 1_000_000_000.0)
  end
end
"#;

const CODEC_DECIMAL_RUBY: &str = r#"
module CsilCbor
  module_function

  # The CBOR tag-4 decimal-fraction payload [exponent, mantissa] for a BigDecimal,
  # exact: value = mantissa * 10**exponent.
  def decimal_to_tag(value)
    sign, digits, _base, exp = value.split
    [exp - digits.length, sign * digits.to_i]
  end

  def tag_to_decimal(pair)
    exp, mant = pair
    BigDecimal(mant) * (BigDecimal(10)**exp)
  end
end
"#;

// ---------------------------------------------------------------------------
// Type mapping (doc-comment only — Ruby is dynamically typed)
// ---------------------------------------------------------------------------

fn map_csil_type_to_ruby(type_expr: &CsilTypeExpression) -> String {
    match type_expr {
        CsilTypeExpression::Builtin(name) => match name.as_str() {
            "int" | "uint" => "Integer".to_string(),
            "float" => "Float".to_string(),
            "text" | "tstr" => "String".to_string(),
            "bytes" | "bstr" => "String".to_string(),
            "bool" => "Boolean".to_string(),
            "date" => "Date".to_string(),
            "timestamp" | "cddl_time" => "Time".to_string(),
            "decimal" => "BigDecimal".to_string(),
            "nil" | "null" => "nil".to_string(),
            other => ruby_class_name(other),
        },
        CsilTypeExpression::Reference(name) => ruby_class_name(name),
        CsilTypeExpression::Array { element_type, .. } => {
            format!("Array<{}>", map_csil_type_to_ruby(element_type))
        }
        CsilTypeExpression::Map { key, value, .. } => format!(
            "Hash<{}, {}>",
            map_csil_type_to_ruby(key),
            map_csil_type_to_ruby(value)
        ),
        CsilTypeExpression::Constrained { base_type, .. } => map_csil_type_to_ruby(base_type),
        CsilTypeExpression::Choice(choices) => {
            // Literal arms (a string/enum choice like `"a" / "b"`) all map to the same
            // underlying Ruby class, so collapse duplicates: `String | "a" | "b"`
            // becomes a clean `String` rather than `String | Object | Object`.
            let mut parts: Vec<String> = Vec::new();
            for choice in choices {
                let mapped = map_csil_type_to_ruby(choice);
                if !parts.contains(&mapped) {
                    parts.push(mapped);
                }
            }
            parts.join(" | ")
        }
        CsilTypeExpression::Literal(value) => literal_type_name(value).to_string(),
        CsilTypeExpression::Tuple(_) => "Array".to_string(),
        _ => "Object".to_string(),
    }
}

/// The Ruby class a literal value documents as. A literal type arm (e.g. an enum's
/// `"pending"`) is shown by its class so a choice of string literals reads as `String`.
fn literal_type_name(value: &CsilLiteralValue) -> &'static str {
    match value {
        CsilLiteralValue::Integer(_) => "Integer",
        CsilLiteralValue::Float(_) => "Float",
        CsilLiteralValue::Text(_) | CsilLiteralValue::Bytes(_) => "String",
        CsilLiteralValue::Bool(_) => "Boolean",
        CsilLiteralValue::Null => "nil",
        CsilLiteralValue::Array(_) => "Array",
    }
}

// ---------------------------------------------------------------------------
// Field metadata helpers
// ---------------------------------------------------------------------------

fn field_name(key: &CsilGroupKey) -> String {
    // CSIL fields are snake_case and double as the verbatim CBOR map key, so they are
    // kept as-is — no case transform that could leak onto the wire.
    match key {
        CsilGroupKey::Bare(name) => name.clone(),
        CsilGroupKey::Literal(CsilLiteralValue::Text(name)) => name.clone(),
        _ => "field".to_string(),
    }
}

fn field_description(metadata: &[CsilFieldMetadata]) -> Option<&str> {
    metadata.iter().find_map(|meta| {
        if let CsilFieldMetadata::Description(desc) = meta {
            Some(desc.as_str())
        } else {
            None
        }
    })
}

fn depends_comment(metadata: &[CsilFieldMetadata]) -> Option<String> {
    metadata
        .iter()
        .find_map(|meta| match meta {
            CsilFieldMetadata::DependsOnExpr(condition) => {
                Some(render_depends_condition(condition))
            }
            CsilFieldMetadata::DependsOn { field, value } => Some(match value {
                Some(value) => format!("{field} == {}", literal_value_to_ruby(value)),
                None => field.clone(),
            }),
            _ => None,
        })
        // The condition lands in a `#` line comment; an embedded break would push the
        // remainder onto an uncommented line, so collapse it to one line.
        .map(|rendered| rendered.replace(['\n', '\r'], " "))
}

fn render_depends_condition(condition: &CsilDependsCondition) -> String {
    match condition {
        CsilDependsCondition::Compare { field, op, value } => match (op, value) {
            (Some(op), Some(value)) => format!(
                "{field} {} {}",
                depends_compare_op_str(op),
                literal_value_to_ruby(value)
            ),
            _ => field.clone(),
        },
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

// ---------------------------------------------------------------------------
// Operation helpers
// ---------------------------------------------------------------------------

/// A push op (`<- Event`) carries a `null` input type: there is no request body to
/// send, so the client/handler method drops the request parameter.
fn op_input_is_null(type_expr: &CsilTypeExpression) -> bool {
    matches!(type_expr, CsilTypeExpression::Builtin(name) if name == "null" || name == "nil")
}

/// Reduce an operation output to its success type by dropping a top-level
/// `ServiceError` member of a `Res / ServiceError` union — that error half rides the
/// transport, not the returned value.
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

fn service_has_channel_ops(def: &CsilServiceDefinition) -> bool {
    def.operations
        .iter()
        .any(|op| !matches!(op.direction, CsilServiceDirection::Unidirectional))
}

// ---------------------------------------------------------------------------
// Client
// ---------------------------------------------------------------------------

const CLIENT_PRELUDE: &str = "\
# Each generated client owns (de)serialization via the generated CBOR codec and
# delegates only byte movement to a host-supplied transport seam: a duck-typed
# object responding to `call(service, op, req_bytes) -> resp_bytes`. The carrier
# moves bytes (HTTP, a queue, an in-process loop); it never sees the typed values.
";

/// The extra seam a spec with a multi-arm (`A / B`) reply needs. It is required
/// whenever emitted, and only emitted then, so a spec without such an op keeps the
/// one-method `call` seam unchanged.
const CLIENT_REPLY_SEAM: &str = "\
#
# This spec has operations with more than one reply arm, so the transport must
# also respond to `call_reply(service, op, req_bytes) -> [variant, payload]`:
# `variant` is the CSIL-RPC response envelope's `variant` text (nil when absent)
# and `payload` the reply bytes. The client picks the arm from `variant`: the
# success arm returns its value, a declared error arm raises its
# `CsilCbor::<Arm>Refusal`, and a missing or unknown variant raises ArgumentError.
";

const CLIENT_REPLY_HELPER: &str = "\
module CsilCbor
  module_function

  def rpc_reply_payload(transport, service, op, req_bytes)
    unless transport.respond_to?(:call_reply)
      raise NotImplementedError,
            \"transport must implement call_reply(service, op, req_bytes) -> [variant, payload] for #{service}/#{op}\"
    end
    variant, payload = transport.call_reply(service, op, req_bytes)
    resolve_rpc_reply(service, op, variant, payload)
  end
end

";

fn generate_client_file(spec: &CsilSpecSerialized) -> Option<String> {
    let records = codec_record_names(spec);
    let aliases = codec_aliases(spec);
    let unions = codec_unions(spec);
    let mut body = String::new();
    let mut emitted = false;
    for rule in &spec.rules {
        if let CsilRuleType::ServiceDef(service) = &rule.rule_type {
            body.push_str(&emit_client_class(
                spec, &rule.name, service, &records, &aliases, &unions,
            ));
            if let Some(wire_ids) = emit_wire_ids(&rule.name, service) {
                body.push_str(&wire_ids);
            }
            emitted = true;
        }
    }
    if !emitted {
        return None;
    }

    let mut content = String::new();
    content.push_str(FROZEN_HEADER);
    content.push('\n');
    content.push_str("# Code generated by csilgen; DO NOT EDIT.\n\n");
    // The typed methods call `to_cbor`/`from_cbor` on the generated value classes,
    // which the codec defines; pull it in (it requires the types) when records exist.
    if !records.is_empty() || spec.rpc_operations().next().is_some() {
        content.push_str("require_relative \"codec\"\n\n");
    }
    content.push_str(CLIENT_PRELUDE);
    let multi_arm = spec.rpc_operations().next().is_some();
    if multi_arm {
        content.push_str(CLIENT_REPLY_SEAM);
    }
    content.push('\n');
    if multi_arm {
        content.push_str(CLIENT_REPLY_HELPER);
    }
    content.push_str(&body);
    Some(finalize(content))
}

fn emit_client_class(
    spec: &CsilSpecSerialized,
    name: &str,
    service: &CsilServiceDefinition,
    records: &std::collections::HashSet<String>,
    aliases: &std::collections::HashMap<String, CsilTypeExpression>,
    unions: &std::collections::HashMap<String, Vec<CsilTypeExpression>>,
) -> String {
    let base = service_base(name);
    let client = format!("{base}Client");
    // The wire service string is the CSIL service name as declared
    // (docs/csil-rpc-transport.md §1.1): neither a case transform nor a collision
    // rename may leak onto the wire.
    let wire_service = spec.declared_name(name);

    let mut out = String::new();
    out.push_str(&format!("# Typed client for the {name} service.\n"));
    out.push_str(&format!("class {client}\n"));
    out.push_str("  def initialize(transport)\n");
    out.push_str("    @transport = transport\n");
    out.push_str("  end\n");

    for op in &service.operations {
        // Only unary request/response ops belong on the RPC client; channel ops ride
        // the router/encoder surface emitted by the server target.
        if !matches!(op.direction, CsilServiceDirection::Unidirectional) {
            out.push_str(&format!(
                "\n  # channel operation {} is not part of the RPC client\n",
                op.name
            ));
            continue;
        }
        let method = ruby_method_name(&op.name);
        let wire_method = &op.name;
        let has_input = !op_input_is_null(&op.input_type);
        let success = success_type(op.success_output());
        let out_ty = map_csil_type_to_ruby(&success);

        out.push('\n');
        if op.doc_comments.is_empty() {
            out.push_str(&format!("  # {}: -> {out_ty}\n", op.name));
        } else {
            for line in &op.doc_comments {
                out.push_str(&format!("  # {line}\n"));
            }
        }
        // The request encodes to its canonical CBOR bytes; a null-input op sends an
        // empty byte payload since it carries no request body.
        let typed_codec = op.rpc_reply_arms().is_some()
            || matches!(&success, CsilTypeExpression::Reference(name) if unions.contains_key(name));
        let payload = match (has_input, &op.input_type) {
            (false, _) => "\"\".b".to_string(),
            (true, CsilTypeExpression::Reference(name))
                if records.contains(name)
                    || !typed_codec
                    || (!aliases.contains_key(name) && !unions.contains_key(name)) =>
            {
                "req.to_cbor".to_string()
            }
            (true, ty) if typed_codec => {
                let tree = enc_tree(ty, "req", records, aliases, unions);
                format!("CsilCbor.encode({tree})")
            }
            // A non-record request can't self-serialize; the caller passes ready bytes.
            (true, _) => "req".to_string(),
        };
        // A multi-arm reply needs the envelope variant to pick its arm, which the
        // bytes-only `call` seam cannot carry, so it goes through `call_reply`.
        let call = if op.rpc_reply_arms().is_some() {
            format!(
                "CsilCbor.rpc_reply_payload(@transport, \"{wire_service}\", \"{wire_method}\", {payload})"
            )
        } else {
            format!("@transport.call(\"{wire_service}\", \"{wire_method}\", {payload})")
        };
        // A reference success type is a generated value class, so decode the reply
        // bytes through its codec; anything else rides back as raw bytes.
        let body = match &success {
            CsilTypeExpression::Reference(resp)
                if records.contains(resp)
                    || !typed_codec
                    || (!aliases.contains_key(resp) && !unions.contains_key(resp)) =>
            {
                format!("{}.from_cbor({call})", ruby_class_name(resp))
            }
            ty if typed_codec => dec_tree(
                ty,
                &format!("CsilCbor.decode({call})"),
                records,
                aliases,
                unions,
            ),
            _ => call,
        };
        if has_input {
            out.push_str(&format!("  def {method}(req)\n"));
        } else {
            out.push_str(&format!("  def {method}\n"));
        }
        out.push_str(&format!("    {body}\n"));
        out.push_str("  end\n");
    }

    out.push_str("end\n\n");
    out
}

// ---------------------------------------------------------------------------
// Server
// ---------------------------------------------------------------------------

const SERVER_CODEC_NOTE: &str = "\
# The router/encoder functions take a host-supplied codec: a duck-typed object
# responding to `encode(value) -> bytes` and `decode(bytes, type) -> value`. The
# generator is codec-agnostic; the implementer wires it to CBOR, JSON, or anything else.
";

fn generate_server_file(spec: &CsilSpecSerialized) -> Option<String> {
    let mut body = String::new();
    let mut emitted = false;
    let has_channel_ops = spec.rules.iter().any(
        |r| matches!(&r.rule_type, CsilRuleType::ServiceDef(def) if service_has_channel_ops(def)),
    );

    for rule in &spec.rules {
        if let CsilRuleType::ServiceDef(service) = &rule.rule_type {
            body.push_str(&emit_handlers_class(&rule.name, service));
            if service_has_channel_ops(service) {
                body.push_str(&emit_router_module(&rule.name, service));
            }
            emitted = true;
        }
    }
    if !emitted {
        return None;
    }

    let mut content = String::new();
    content.push_str(FROZEN_HEADER);
    content.push('\n');
    content.push_str("# Code generated by csilgen; DO NOT EDIT.\n\n");
    if has_channel_ops {
        content.push_str(SERVER_CODEC_NOTE);
        content.push('\n');
    }
    content.push_str(&body);
    Some(finalize(content))
}

fn emit_handlers_class(name: &str, service: &CsilServiceDefinition) -> String {
    let base = service_base(name);
    let handler_class = format!("{base}Handlers");
    let mut out = String::new();

    out.push_str(&format!(
        "# Server-side handlers for the {name} service. Subclass and override each\n"
    ));
    out.push_str("# operation; the unimplemented base raises NotImplementedError.\n");
    out.push_str(&format!("class {handler_class}\n"));

    // Unidirectional ops are request/response; bidirectional are fire-and-forget
    // inbound. Reverse ops are server-push only and have no inbound handler.
    let inbound: Vec<&CsilServiceOperation> = service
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

    if inbound.is_empty() {
        out.push_str("  # Reverse-only service: the server only pushes, never receives.\n");
    } else {
        for (i, op) in inbound.iter().enumerate() {
            if i > 0 {
                out.push('\n');
            }
            let method = ruby_method_name(&op.name);
            let has_input = !op_input_is_null(&op.input_type);
            let param = match (has_input, &op.direction) {
                (false, _) => String::new(),
                (true, CsilServiceDirection::Bidirectional | CsilServiceDirection::OneWay) => {
                    "(msg)".to_string()
                }
                (true, _) => "(req)".to_string(),
            };
            if op.doc_comments.is_empty() {
                out.push_str(&format!("  # {}\n", op.name));
            } else {
                for line in &op.doc_comments {
                    out.push_str(&format!("  # {line}\n"));
                }
            }
            out.push_str(&format!("  def {method}{param}\n"));
            out.push_str(&format!(
                "    raise NotImplementedError, \"{handler_class}#{method}\"\n"
            ));
            out.push_str("  end\n");
        }
    }
    out.push_str("end\n\n");
    out
}

/// Emit the router module for a channel-bearing service: wire-id constants, the verbose
/// router (dispatch on the wire method string), the compact router twin (dispatch on
/// the `@wire-id` ordinal, only when wire-ids are present so wire-id-free output stays
/// byte-identical), and the per-op outbound encoders.
fn emit_router_module(name: &str, service: &CsilServiceDefinition) -> String {
    let base = service_base(name);
    let router = format!("{base}Router");
    let mut out = String::new();

    out.push_str(&format!(
        "# Channel router and encoders for the {name} service.\n"
    ));
    out.push_str(&format!("module {router}\n"));
    out.push_str("  module_function\n\n");

    // Wire-id constants, additive: nothing emitted unless the service carries them.
    if let Some(consts) = emit_wire_id_consts(service) {
        out.push_str(&consts);
    }

    let bidi: Vec<&CsilServiceOperation> = service
        .operations
        .iter()
        .filter(|op| {
            matches!(
                op.direction,
                CsilServiceDirection::Bidirectional | CsilServiceDirection::OneWay
            )
        })
        .collect();

    // Verbose router: dispatch one inbound frame by its wire method name.
    out.push_str(&format!(
        "  # Decode one inbound channel frame for {name} and dispatch to a handler\n"
    ));
    out.push_str("  # method, keyed by the verbose wire method name.\n");
    out.push_str("  def route_channel(handlers, codec, method, data)\n");
    out.push_str("    case method\n");
    for op in &bidi {
        let wire = &op.name;
        let method = ruby_method_name(&op.name);
        out.push_str(&format!("    when \"{wire}\"\n"));
        if op_input_is_null(&op.input_type) {
            out.push_str(&format!("      handlers.{method}\n"));
        } else {
            let ty = map_csil_type_to_ruby(&op.input_type);
            out.push_str(&format!("      msg = codec.decode(data, {ty})\n"));
            out.push_str(&format!("      handlers.{method}(msg)\n"));
        }
    }
    out.push_str("    else\n");
    out.push_str("      raise ArgumentError, \"unknown channel method #{method}\"\n");
    out.push_str("    end\n");
    out.push_str("  end\n\n");

    // Compact router twin: dispatch by @wire-id ordinal, only for wire-id services.
    if service.wire_id.is_some() {
        out.push_str("  # Compact transport profile: dispatch one inbound frame by its @wire-id\n");
        out.push_str("  # ordinal. The verbose twin is route_channel; the host calls whichever\n");
        out.push_str("  # matches the profile negotiated on the wire.\n");
        out.push_str("  def route_channel_compact(handlers, codec, op, data)\n");
        out.push_str("    case op\n");
        for op in &bidi {
            let Some(op_id) = op.wire_id else { continue };
            let method = ruby_method_name(&op.name);
            out.push_str(&format!("    when {op_id}\n"));
            if op_input_is_null(&op.input_type) {
                out.push_str(&format!("      handlers.{method}\n"));
            } else {
                let ty = map_csil_type_to_ruby(&op.input_type);
                out.push_str(&format!("      msg = codec.decode(data, {ty})\n"));
                out.push_str(&format!("      handlers.{method}(msg)\n"));
            }
        }
        out.push_str("    else\n");
        out.push_str("      raise ArgumentError, \"unknown channel ordinal #{op}\"\n");
        out.push_str("    end\n");
        out.push_str("  end\n\n");
    }

    // Outbound encoders for <-> and <- ops (server pushes Output to a peer).
    for op in &service.operations {
        if !matches!(
            op.direction,
            CsilServiceDirection::Bidirectional | CsilServiceDirection::Reverse
        ) {
            continue;
        }
        let wire = &op.name;
        let method = ruby_method_name(&op.name);
        out.push_str(&format!(
            "  # Encode a `{wire}` message the server pushes to a peer; returns\n"
        ));
        out.push_str("  # [method, bytes] for the implementer to frame on its connection.\n");
        out.push_str(&format!("  def encode_{method}(codec, msg)\n"));
        out.push_str(&format!("    [\"{wire}\", codec.encode(msg)]\n"));
        out.push_str("  end\n\n");
    }

    // Trim the trailing blank line before the module's `end`.
    if out.ends_with("\n\n") {
        out.pop();
    }
    out.push_str("end\n\n");
    out
}

/// The wire-id constants for a router module, indented two spaces. Returns None for a
/// wire-id-free service so its output stays byte-identical.
fn emit_wire_id_consts(service: &CsilServiceDefinition) -> Option<String> {
    let service_id = service.wire_id?;
    let mut out = String::new();
    out.push_str("  # Wire-id ordinals (transport compact profiles).\n");
    out.push_str(&format!("  SERVICE_WIRE_ID = {service_id}\n"));
    for op in &service.operations {
        if let Some(op_id) = op.wire_id {
            let const_name = format!("OP_{}_WIRE_ID", op.name.to_case(Case::ScreamingSnake));
            out.push_str(&format!("  {const_name} = {op_id}\n"));
        }
    }
    out.push('\n');
    Some(out)
}

/// Module-level wire-id constants emitted alongside a client class (so a host can
/// reference ordinals without a router). Additive: None when the service is wire-id-free.
fn emit_wire_ids(name: &str, service: &CsilServiceDefinition) -> Option<String> {
    let service_id = service.wire_id?;
    let base = service_base(name);
    let module = format!("{base}WireIds");
    let mut out = String::new();
    out.push_str(&format!(
        "# Wire-id ordinals for the {name} service (transport compact profiles).\n"
    ));
    out.push_str(&format!("module {module}\n"));
    out.push_str(&format!("  SERVICE = {service_id}\n"));
    for op in &service.operations {
        if let Some(op_id) = op.wire_id {
            let const_name = format!("OP_{}", op.name.to_case(Case::ScreamingSnake));
            out.push_str(&format!("  {const_name} = {op_id}\n"));
        }
    }
    out.push_str("end\n\n");
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use csilgen_common::{CsilPosition, CsilRule};

    #[test]
    fn decoder_rejects_bad_heads_depth_counts_and_invalid_text() {
        assert!(CODEC_RUNTIME_RUBY.contains("nesting limit exceeded"));
        assert!(CODEC_RUNTIME_RUBY.contains("truncated argument"));
        assert!(CODEC_RUNTIME_RUBY.contains("array length exceeds remaining input"));
        assert!(CODEC_RUNTIME_RUBY.contains("valid_encoding?"));
    }

    #[test]
    fn class_and_method_naming() {
        assert_eq!(ruby_class_name("user_profile"), "UserProfile");
        assert_eq!(ruby_method_name("deposit-claim"), "deposit_claim");
        assert_eq!(pascal_name("deposit-claim"), "DepositClaim");
        assert_eq!(service_base("CorndogsService"), "Corndogs");
    }

    #[test]
    fn string_literal_escapes_interpolation() {
        assert_eq!(ruby_string_literal("a#{b}"), "\"a\\#{b}\"");
        assert_eq!(ruby_string_literal("x\"y"), "\"x\\\"y\"");
    }

    fn bare(name: &str, ty: CsilTypeExpression) -> CsilGroupEntry {
        CsilGroupEntry {
            key: Some(CsilGroupKey::Bare(name.to_string())),
            value_type: ty,
            occurrence: None,
            metadata: vec![],
            doc_comments: vec![],
        }
    }

    fn opt(name: &str, ty: CsilTypeExpression) -> CsilGroupEntry {
        CsilGroupEntry {
            occurrence: Some(CsilOccurrence::Optional),
            ..bare(name, ty)
        }
    }

    fn builtin(name: &str) -> CsilTypeExpression {
        CsilTypeExpression::Builtin(name.to_string())
    }

    fn pos() -> CsilPosition {
        CsilPosition {
            line: 1,
            column: 1,
            offset: 0,
        }
    }

    fn task_group() -> CsilGroupExpression {
        CsilGroupExpression {
            compact: false,
            entries: vec![
                bare("uuid", builtin("text")),
                bare("current_state", builtin("text")),
                bare("payload", builtin("bytes")),
                opt("priority", builtin("int")),
                bare(
                    "labels",
                    CsilTypeExpression::Map {
                        key: Box::new(builtin("text")),
                        value: Box::new(builtin("int")),
                        occurrence: None,
                    },
                ),
                bare(
                    "tags",
                    CsilTypeExpression::Array {
                        element_type: Box::new(builtin("text")),
                        occurrence: None,
                    },
                ),
            ],
        }
    }

    /// An optional `bytes` field carries three distinct states — absent,
    /// present-and-empty, present-and-non-empty — and the codec must decide presence by
    /// whether the value is set, never by whether it is non-empty
    /// (cbor-wire-contract.md "Optional fields"). `unless payload.nil?` is the presence
    /// test; a bare `if payload` would treat an empty String as absent in Ruby only if
    /// the value were nil, but the emitted guard must stay explicitly nil-based so the
    /// three states survive.
    #[test]
    fn optional_bytes_encodes_on_presence_not_emptiness() {
        let group = CsilGroupExpression {
            compact: false,
            entries: vec![
                bare("id", builtin("text")),
                opt("payload", builtin("bytes")),
            ],
        };
        let mut records = std::collections::HashSet::new();
        records.insert("UpdateRequest".to_string());
        let out = emit_record_codec(
            "UpdateRequest",
            &group,
            &records,
            &std::collections::HashMap::new(),
            &std::collections::HashMap::new(),
        );

        // Encode gates on nil (presence), not on emptiness.
        assert!(
            out.contains("csil_map[\"payload\"] = (payload).b unless payload.nil?"),
            "encode must gate on presence, not emptiness:\n{out}"
        );
        assert!(
            !out.contains("unless payload.empty?"),
            "encode must not gate on emptiness:\n{out}"
        );
        // Decode gates on the key being present, so a present empty binary stays
        // present rather than collapsing to nil.
        assert!(
            out.contains(
                "payload: (node.key?(\"payload\") ? CsilCbor.dec_bytes(node[\"payload\"]) : nil)"
            ),
            "decode must gate on key presence:\n{out}"
        );
    }

    #[test]
    fn codec_keys_in_canonical_order() {
        let mut records = std::collections::HashSet::new();
        records.insert("Task".to_string());
        let aliases = std::collections::HashMap::new();
        let unions = std::collections::HashMap::new();
        let out = emit_record_codec("Task", &task_group(), &records, &aliases, &unions);
        assert!(out.contains("class Task"));
        assert!(out.contains("def to_cbor"));
        assert!(out.contains("def self.from_cbor(bytes)"));
        // text -> the value as-is; bytes -> forced binary (CBOR major type 2).
        assert!(out.contains("csil_map[\"uuid\"] = uuid"));
        assert!(out.contains("csil_map[\"payload\"] = (payload).b"));
        // An absent optional is omitted on encode.
        assert!(out.contains("csil_map[\"priority\"] = priority unless priority.nil?"));
        // Canonical RFC 8949 key order: tags(4) < uuid(4) < labels(6) < payload(7) <
        // priority(8) < current_state(13).
        let body = &out[out.find("csil_to_tree").unwrap()..];
        let p_tags = body.find("\"tags\"").unwrap();
        let p_uuid = body.find("\"uuid\"").unwrap();
        let p_state = body.find("\"current_state\"").unwrap();
        assert!(p_tags < p_uuid && p_uuid < p_state);
        // A missing optional decodes to nil.
        assert!(out.contains(
            "priority: (node.key?(\"priority\") ? CsilCbor.dec_int(node[\"priority\"]) : nil)"
        ));
    }

    #[test]
    fn reserved_word_field_read_with_explicit_receiver() {
        // A field named after a Ruby keyword (here `when`, a timestamp) cannot be read
        // bare inside an instance method, so its encode reference is `self.when`; the
        // CBOR map key stays the verbatim field name.
        let group = CsilGroupExpression {
            compact: false,
            entries: vec![bare("when", builtin("timestamp"))],
        };
        let records = std::collections::HashSet::new();
        let aliases = std::collections::HashMap::new();
        let unions = std::collections::HashMap::new();
        let out = emit_record_codec("Evt", &group, &records, &aliases, &unions);
        assert!(out.contains("csil_map[\"when\"] = CsilCbor.enc_timestamp(self.when)"));
        // The keyword is legal as a constructor keyword label, so decode stays bare.
        assert!(out.contains("when: CsilCbor.as_timestamp(CsilCbor.required(node, \"when\"))"));
    }

    #[test]
    fn reserved_member_field_escapes_to_trailing_underscore() {
        // A field named `object_id` (RUBY_RESERVED_MEMBERS) would otherwise become a
        // `Data.define(:object_id)` member, redefining `Object#object_id` and tripping
        // Ruby's "redefining 'object_id' may cause serious problems" warning. The Ruby
        // member is escaped to `object_id_`; the CBOR wire key stays the verbatim
        // "object_id" field name at every reference site.
        let group = CsilGroupExpression {
            compact: false,
            entries: vec![bare("object_id", builtin("text"))],
        };
        let records = std::collections::HashSet::new();
        let aliases = std::collections::HashMap::new();
        let unions = std::collections::HashMap::new();

        let value_type = emit_value_type("Relation", &[], &group);
        assert!(
            value_type.contains("Relation = Data.define(:object_id_)"),
            "expected escaped Data.define member, got:\n{value_type}"
        );
        assert!(
            !value_type.contains(":object_id)"),
            "the raw `object_id` member must never be declared, got:\n{value_type}"
        );

        let out = emit_record_codec("Relation", &group, &records, &aliases, &unions);
        // Encode reads the escaped Ruby accessor but writes the verbatim wire key.
        assert!(
            out.contains("csil_map[\"object_id\"] = object_id_"),
            "encode must read `object_id_` and write wire key \"object_id\", got:\n{out}"
        );
        // Decode's constructor keyword label is the escaped member; the map lookup
        // keys off the verbatim wire field.
        assert!(
            out.contains("object_id_: CsilCbor.dec_text(CsilCbor.required(node, \"object_id\"))"),
            "decode must key the constructor arg `object_id_:` off wire \"object_id\", got:\n{out}"
        );
    }

    #[test]
    fn reserved_member_record_literal_uses_escaped_keyword() {
        // `record_literal` builds the `Type.new(field: sample)` genquickstart/sample
        // call; a reserved-member field must key the constructor by its escaped Ruby
        // member, not the raw wire name.
        let spec = CsilSpecSerialized {
            rules: vec![CsilRule {
                name: "Relation".to_string(),
                rule_type: CsilRuleType::GroupDef(CsilGroupExpression {
                    compact: false,
                    entries: vec![bare("object_id", builtin("text"))],
                }),
                position: pos(),
                doc_comments: vec![],
            }],
            source_content: None,
            service_count: 0,
            fields_with_metadata_count: 0,
            declared_names: Default::default(),
        };
        let group = CsilGroupExpression {
            compact: false,
            entries: vec![bare("object_id", builtin("text"))],
        };
        let literal = record_literal(&spec, "Relation", &group);
        assert_eq!(literal, "Relation.new(object_id_: \"example\")");
    }

    #[test]
    fn union_emits_tagged_sum_codec() {
        // `IdOrName = uint / text` is a non-literal choice: a tagged-sum union whose wire
        // form is the locked `[variant_index, value]` array (0-based declaration order).
        let spec = CsilSpecSerialized {
            rules: vec![
                CsilRule {
                    name: "IdOrName".to_string(),
                    rule_type: CsilRuleType::TypeDef(CsilTypeExpression::Choice(vec![
                        builtin("uint"),
                        builtin("text"),
                    ])),
                    position: pos(),
                    doc_comments: vec![],
                },
                CsilRule {
                    name: "Holder".to_string(),
                    rule_type: CsilRuleType::GroupDef(CsilGroupExpression {
                        compact: false,
                        entries: vec![bare(
                            "who",
                            CsilTypeExpression::Reference("IdOrName".to_string()),
                        )],
                    }),
                    position: pos(),
                    doc_comments: vec![],
                },
            ],
            source_content: None,
            service_count: 0,
            fields_with_metadata_count: 0,
            declared_names: Default::default(),
        };
        let out = generate_codec_file(&spec).unwrap();
        // Encode dispatches on the runtime class to the arm index; decode reads it back.
        assert!(out.contains("def enc_union_IdOrName(value)"));
        assert!(out.contains("when Integer\n      [0, value]"));
        assert!(out.contains("when String\n      [1, value]"));
        assert!(out.contains("def dec_union_IdOrName(node)"));
        // The field routes through the union helper rather than passing the bare value.
        assert!(out.contains("csil_map[\"who\"] = CsilCbor.enc_union_IdOrName(who)"));
        assert!(out.contains("who: CsilCbor.dec_union_IdOrName(CsilCbor.required(node, \"who\"))"));
    }

    #[test]
    fn all_literal_choice_is_not_a_union() {
        // `Color = "red" / "green" / "blue"` is an enum: it carries its own discriminant
        // and rides bare, so it must NOT get a tagged-sum union helper.
        let spec = CsilSpecSerialized {
            rules: vec![
                CsilRule {
                    name: "Color".to_string(),
                    rule_type: CsilRuleType::TypeDef(CsilTypeExpression::Choice(vec![
                        CsilTypeExpression::Literal(CsilLiteralValue::Text("red".to_string())),
                        CsilTypeExpression::Literal(CsilLiteralValue::Text("green".to_string())),
                    ])),
                    position: pos(),
                    doc_comments: vec![],
                },
                CsilRule {
                    name: "Holder".to_string(),
                    rule_type: CsilRuleType::GroupDef(CsilGroupExpression {
                        compact: false,
                        entries: vec![bare(
                            "color",
                            CsilTypeExpression::Reference("Color".to_string()),
                        )],
                    }),
                    position: pos(),
                    doc_comments: vec![],
                },
            ],
            source_content: None,
            service_count: 0,
            fields_with_metadata_count: 0,
            declared_names: Default::default(),
        };
        let out = generate_codec_file(&spec).unwrap();
        assert!(!out.contains("enc_union_Color"));
        // The enum value is laid down bare (the literal is its own discriminant).
        assert!(out.contains("csil_map[\"color\"] = (color)"));
    }

    #[test]
    fn codec_file_carries_runtime_and_classes() {
        let spec = CsilSpecSerialized {
            rules: vec![CsilRule {
                name: "Task".to_string(),
                rule_type: CsilRuleType::GroupDef(task_group()),
                position: CsilPosition {
                    line: 1,
                    column: 1,
                    offset: 0,
                },
                doc_comments: vec![],
            }],
            source_content: None,
            service_count: 0,
            fields_with_metadata_count: 0,
            declared_names: Default::default(),
        };
        let codec = generate_codec_file(&spec).expect("records present -> codec emitted");
        assert!(codec.starts_with("# frozen_string_literal: true\n"));
        assert!(codec.contains("require_relative \"types\""));
        assert!(codec.contains("module CsilCbor"));
        assert!(codec.contains("def encode(value)"));
        assert!(codec.contains("def decode(bytes)"));
        // No timestamp/decimal in this spec, so no extra requires or helpers.
        assert!(!codec.contains("require \"bigdecimal\""));
        assert!(!codec.contains("decimal_to_tag"));
    }

    #[test]
    fn no_codec_without_records() {
        let spec = CsilSpecSerialized {
            rules: vec![],
            source_content: None,
            service_count: 0,
            fields_with_metadata_count: 0,
            declared_names: Default::default(),
        };
        assert!(generate_codec_file(&spec).is_none());
    }

    #[test]
    fn client_uses_byte_seam_and_codec() {
        let service = CsilServiceDefinition {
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
                doc_comments: vec![],
                wire_id: None,
            }],
            wire_id: None,
        };
        let spec = CsilSpecSerialized {
            rules: vec![],
            source_content: None,
            service_count: 1,
            fields_with_metadata_count: 0,
            declared_names: Default::default(),
        };
        let out = emit_client_class(
            &spec,
            "CorndogsService",
            &service,
            &["SubmitTaskRequest".into(), "Task".into()].into(),
            &Default::default(),
            &Default::default(),
        );
        // The request self-encodes, the reply self-decodes; the transport only moves
        // bytes over the verbatim CSIL service/op wire strings. The ServiceError arm
        // is dropped from the success type.
        // The multi-arm reply needs the envelope variant, so it rides `call_reply`
        // (through the helper that refuses a transport without it).
        assert!(out.contains(
            "Task.from_cbor(CsilCbor.rpc_reply_payload(@transport, \"CorndogsService\", \"submit-task\", req.to_cbor))"
        ));
        assert!(!out.contains("@transport.call("));
    }

    /// `pingpong_spec`'s `get-user` already replies `user / ServiceError`; the
    /// single-arm variant drops the error arm so both seam shapes can be compared.
    fn multi_arm_spec(multi: bool) -> CsilSpecSerialized {
        let mut spec = three_transport_spec();
        if !multi {
            for rule in &mut spec.rules {
                if let CsilRuleType::ServiceDef(service) = &mut rule.rule_type {
                    for op in &mut service.operations {
                        if let CsilTypeExpression::Choice(arms) = &op.output_type {
                            op.output_type = arms[0].clone();
                        }
                    }
                }
            }
        }
        spec
    }

    #[test]
    fn client_reply_seam_only_for_multi_arm_specs() {
        let multi = generate_client_file(&multi_arm_spec(true)).expect("client");
        assert!(multi.contains("`call_reply(service, op, req_bytes) -> [variant, payload]`"));
        assert!(multi.contains("def rpc_reply_payload(transport, service, op, req_bytes)"));
        assert!(multi.contains("raise NotImplementedError"));
        assert!(multi.contains("resolve_rpc_reply(service, op, variant, payload)"));

        let single = generate_client_file(&multi_arm_spec(false)).expect("client");
        assert!(!single.contains("call_reply"));
        assert!(!single.contains("rpc_reply_payload"));
    }

    #[test]
    fn genquickstart_carrier_implements_call_reply_when_needed() {
        let multi = generate_ruby_code_from_serialized(&multi_arm_spec(true), &package_config())
            .expect("package generation succeeded");
        let readme = &multi
            .iter()
            .find(|f| f.path == "genquickstart.md")
            .expect("genquickstart.md")
            .content;
        assert!(readme.contains("def call_reply(service, op, req_bytes)"));
        assert!(readme.contains("[reply.variant, reply.payload]"));
        assert!(!readme.contains("resolve_rpc_reply"));

        let single = generate_ruby_code_from_serialized(&multi_arm_spec(false), &package_config())
            .expect("package generation succeeded");
        let readme = &single
            .iter()
            .find(|f| f.path == "genquickstart.md")
            .expect("genquickstart.md")
            .content;
        assert!(!readme.contains("call_reply"));
    }

    #[test]
    fn timestamp_codec_is_strict_and_canonical() {
        let ts = CsilTypeExpression::Builtin("timestamp".to_string());
        let none = Default::default();
        let aliases = Default::default();
        let unions = Default::default();
        assert_eq!(
            enc_tree(&ts, "v", &none, &aliases, &unions),
            "CsilCbor.enc_timestamp(v)"
        );
        assert_eq!(
            dec_tree(&ts, "n", &none, &aliases, &unions),
            "CsilCbor.as_timestamp(n)"
        );
        // The hand-written shape check refuses what `Time.iso8601` would accept.
        assert!(CODEC_TIMESTAMP_RUBY.contains("[Tt]"));
        assert!(CODEC_TIMESTAMP_RUBY.contains("(?:[Zz]|([+-])([0-9]{2}):([0-9]{2}))\\z"));
        assert!(!CODEC_TIMESTAMP_RUBY.contains("Time.iso8601"));
        assert!(!CODEC_TIMESTAMP_RUBY.contains("Time.parse"));
    }

    /// A spec with a record and a unary service, generated in package mode, so the
    /// README's full carrier Quickstart is exercised end to end.
    fn pingpong_spec() -> CsilSpecSerialized {
        let user = CsilRule {
            name: "user".to_string(),
            rule_type: CsilRuleType::GroupDef(CsilGroupExpression {
                compact: false,
                entries: vec![bare("name", builtin("text")), bare("id", builtin("int"))],
            }),
            position: CsilPosition {
                line: 1,
                column: 1,
                offset: 0,
            },
            doc_comments: vec![],
        };
        let service = CsilRule {
            name: "user_service".to_string(),
            rule_type: CsilRuleType::ServiceDef(CsilServiceDefinition {
                operations: vec![CsilServiceOperation {
                    name: "get-user".to_string(),
                    input_type: CsilTypeExpression::Reference("user".to_string()),
                    output_type: CsilTypeExpression::Choice(vec![
                        CsilTypeExpression::Reference("user".to_string()),
                        CsilTypeExpression::Reference("ServiceError".to_string()),
                    ]),
                    direction: CsilServiceDirection::Unidirectional,
                    position: CsilPosition {
                        line: 1,
                        column: 1,
                        offset: 0,
                    },
                    doc_comments: vec![],
                    wire_id: None,
                }],
                wire_id: None,
            }),
            position: CsilPosition {
                line: 1,
                column: 1,
                offset: 0,
            },
            doc_comments: vec![],
        };
        CsilSpecSerialized {
            rules: vec![user, service],
            source_content: None,
            service_count: 1,
            fields_with_metadata_count: 0,
            declared_names: Default::default(),
        }
    }

    fn package_config() -> GeneratorConfig {
        let mut options = std::collections::HashMap::new();
        options.insert("emit_packages".to_string(), serde_json::json!(["ruby"]));
        options.insert("package_name".to_string(), serde_json::json!("user_client"));
        GeneratorConfig {
            target: "ruby-client".to_string(),
            output_dir: "/tmp/csilgen-ruby-readme".to_string(),
            options,
        }
    }

    /// The pingpong records plus a record-typed `<->` channel op (`watch-users`), so the
    /// genquickstart exercises all three transport sections (the unary `get-user` drives
    /// RPC + Datagrams; the channel op drives Events).
    fn three_transport_spec() -> CsilSpecSerialized {
        let watch_request = CsilRule {
            name: "watch_request".to_string(),
            rule_type: CsilRuleType::GroupDef(CsilGroupExpression {
                compact: false,
                entries: vec![bare("uuid", builtin("text"))],
            }),
            position: CsilPosition {
                line: 1,
                column: 1,
                offset: 0,
            },
            doc_comments: vec![],
        };
        let status_update = CsilRule {
            name: "status_update".to_string(),
            rule_type: CsilRuleType::GroupDef(CsilGroupExpression {
                compact: false,
                entries: vec![bare("state", builtin("text"))],
            }),
            position: CsilPosition {
                line: 1,
                column: 1,
                offset: 0,
            },
            doc_comments: vec![],
        };
        let mut spec = pingpong_spec();
        spec.rules.insert(0, watch_request);
        spec.rules.insert(1, status_update);
        // Append the channel op to the user_service.
        if let Some(rule) = spec
            .rules
            .iter_mut()
            .find(|r| matches!(r.rule_type, CsilRuleType::ServiceDef(_)))
            && let CsilRuleType::ServiceDef(def) = &mut rule.rule_type
        {
            def.operations.push(CsilServiceOperation {
                name: "watch-users".to_string(),
                input_type: CsilTypeExpression::Reference("watch_request".to_string()),
                output_type: CsilTypeExpression::Reference("status_update".to_string()),
                direction: CsilServiceDirection::Bidirectional,
                position: CsilPosition {
                    line: 1,
                    column: 1,
                    offset: 0,
                },
                doc_comments: vec![],
                wire_id: None,
            });
        }
        spec
    }

    /// The genquickstart is a three-transport, library-based Quickstart: CSIL-RPC over an
    /// HTTP carrier (lib `RpcRequest`/`RpcResponse`), CSIL-Events over a TLS frame carrier
    /// (lib `$hello` handshake + heartbeat + the generated router), and CSIL-Datagrams over
    /// UDP (lib `Datagram`). No Ruby toolchain is available here, so each section is asserted
    /// by content, not compiled or run — runtime verify is not possible.
    #[test]
    fn genquickstart_has_three_lib_based_sections() {
        let files = generate_ruby_code_from_serialized(&three_transport_spec(), &package_config())
            .expect("package generation succeeded");
        let readme = files
            .iter()
            .find(|f| f.path == "genquickstart.md")
            .expect("genquickstart.md emitted in package mode");
        let body = &readme.content;

        // Title + the transport gem in Install.
        assert!(body.starts_with("# user_client\n"));
        assert!(body.contains("`csilgen-transport` gem owns the envelope"));
        assert!(body.contains("gem \"csilgen-transport\", git:"));

        // --- CSIL-RPC (HTTP) ------------------------------------------------------------
        assert!(body.contains("## CSIL-RPC (HTTP)"));
        assert!(body.contains("require \"csilgen/transport\""));
        assert!(body.contains("RPC = Csilgen::Transport::RPC"));
        assert!(body.contains("class HttpRpcTransport"));
        assert!(body.contains("def call(service, op, req_bytes)"));
        assert!(body.contains(
            "RPC::RpcRequest.new(service: service, op: op, payload: req_bytes.b).encode"
        ));
        assert!(body.contains("/csil/v1/rpc"));
        assert!(body.contains("Net::HTTP::Post"));
        // Non-zero transport status + typed ServiceError arm handled distinctly.
        assert!(
            body.contains("RPC::RpcResponse.decode((res.body || \"\").b).into_transport_error")
        );
        // The carrier no longer resolves reply arms; the generated client does.
        assert!(!body.contains("resolve_rpc_reply"));
        assert!(body.contains("exchange(service, op, req_bytes).payload"));
        // Typed client + the first `->` call with a generated sample literal.
        assert!(body.contains("UserClient.new(HttpRpcTransport.new(\"http://localhost:5080\"))"));
        assert!(body.contains("resp = client.get_user(User.new(name: \"example\", id: 0))"));

        // --- CSIL-Events (TLS) ----------------------------------------------------------
        assert!(body.contains("## CSIL-Events (TLS)"));
        assert!(body.contains("Events = Csilgen::Transport::Events"));
        assert!(body.contains("def open_tls_carrier(host, port)"));
        // The carrier is built with an explicit max-frame limit so an operator can see
        // and change the guard without editing generated source (conventions doc §5).
        assert!(body.contains("Csilgen::Transport::StreamCarrier.new(ssl, max_frame: MAX_FRAME)"));
        assert!(body.contains("MAX_FRAME = Csilgen::Transport::Conventions::MAX_FRAME_DEFAULT"));
        // The $hello handshake + the $ping/$pong heartbeat from the lib.
        assert!(body.contains(
            "Events::Hello.new(versions: [1], profiles: [\"verbose\"], service: \"user_service\").encode"
        ));
        assert!(body.contains("Events::HelloAck.decode(ack).profile"));
        assert!(body.contains("if ev.event == Events::Control::PING_NAME"));
        assert!(
            body.contains("Events::Control::PONG_NAME, Events::Heartbeat.new(nonce: ping.nonce)")
        );
        // One outbound event via the generated encoder + dispatch into the generated router.
        assert!(body.contains(
            "UserRouter.encode_watch_users(codec, StatusUpdate.new(state: \"example\"))"
        ));
        assert!(body.contains("UserRouter.route_channel(handlers, codec, ev.event, ev.payload)"));

        // --- CSIL-Datagrams (UDP) -------------------------------------------------------
        assert!(body.contains("## CSIL-Datagrams (UDP)"));
        assert!(body.contains("Datagrams = Csilgen::Transport::Datagrams"));
        assert!(body.contains("Csilgen::Transport::UdpDatagramCarrier.new(socket)"));
        // Encode the `->` request via the generated codec, wrap in the lib's Datagram, send.
        assert!(body.contains("req = User.new(name: \"example\", id: 0)"));
        assert!(body.contains(
            "carrier.send_datagram(Datagrams::Datagram.new(op_ord: OP_ORD, seq: 0, payload: req.to_cbor).encode)"
        ));
        // The recv path decodes the RESPONSE type, with the explicit "may arrive later" note.
        assert!(body.contains("resp = User.from_cbor(dg.payload)"));
        assert!(body.contains("MAY arrive later — or never"));
    }

    /// `genquickstart_transports` selects a subset of sections; an absent value renders all
    /// three.
    #[test]
    fn genquickstart_transports_subset_selects_sections() {
        let mut config = package_config();
        config.options.insert(
            "genquickstart_transports".to_string(),
            serde_json::json!(["datagrams"]),
        );
        let files = generate_ruby_code_from_serialized(&three_transport_spec(), &config)
            .expect("package generation succeeded");
        let body = &files
            .iter()
            .find(|f| f.path == "genquickstart.md")
            .unwrap()
            .content;
        assert!(body.contains("## CSIL-Datagrams (UDP)"));
        assert!(!body.contains("## CSIL-RPC (HTTP)"));
        assert!(!body.contains("## CSIL-Events (TLS)"));

        // An empty array falls back to all three.
        let mut config = package_config();
        config.options.insert(
            "genquickstart_transports".to_string(),
            serde_json::json!([]),
        );
        let files = generate_ruby_code_from_serialized(&three_transport_spec(), &config)
            .expect("package generation succeeded");
        let body = &files
            .iter()
            .find(|f| f.path == "genquickstart.md")
            .unwrap()
            .content;
        assert!(body.contains("## CSIL-RPC (HTTP)"));
        assert!(body.contains("## CSIL-Events (TLS)"));
        assert!(body.contains("## CSIL-Datagrams (UDP)"));
    }

    /// A serviceless package degrades each section to its note, and the no-channel Events
    /// section still shows the handshake/heartbeat — referencing no missing client/router.
    #[test]
    fn serviceless_package_readme_falls_back_to_notes() {
        let spec = CsilSpecSerialized {
            rules: vec![CsilRule {
                name: "user".to_string(),
                rule_type: CsilRuleType::GroupDef(CsilGroupExpression {
                    compact: false,
                    entries: vec![bare("name", builtin("text"))],
                }),
                position: CsilPosition {
                    line: 1,
                    column: 1,
                    offset: 0,
                },
                doc_comments: vec![],
            }],
            source_content: None,
            service_count: 0,
            fields_with_metadata_count: 0,
            declared_names: Default::default(),
        };
        let mut config = package_config();
        config.target = "ruby-typesonly".to_string();
        let files = generate_ruby_code_from_serialized(&spec, &config)
            .expect("package generation succeeded");
        let readme = files
            .iter()
            .find(|f| f.path == "genquickstart.md")
            .expect("genquickstart.md emitted");
        let body = &readme.content;
        // No carrier classes; each section degrades to its note.
        assert!(!body.contains("class HttpRpcTransport"));
        assert!(body.contains("no `->` operations"));
        assert!(body.contains("generated channel router to dispatch typed events into"));
    }

    #[test]
    fn package_readme_opt_out_suppresses_only_readme() {
        // By default the README is emitted alongside the rest of the gem.
        let default_files = generate_ruby_code_from_serialized(&pingpong_spec(), &package_config())
            .expect("package generation succeeded");
        assert!(default_files.iter().any(|f| f.path == "genquickstart.md"));

        // An explicit `emit_readme: false` suppresses only the README; everything else
        // the package emits is unchanged.
        let mut config = package_config();
        config
            .options
            .insert("emit_readme".to_string(), serde_json::json!(false));
        let opted_out = generate_ruby_code_from_serialized(&pingpong_spec(), &config)
            .expect("package generation succeeded");
        assert!(!opted_out.iter().any(|f| f.path == "genquickstart.md"));
        assert!(opted_out.iter().any(|f| f.path == "user_client.gemspec"));
        assert!(opted_out.iter().any(|f| f.path == "lib/user_client.rb"));
        assert!(opted_out.iter().any(|f| f.path == "lib/types.rb"));
    }
}
