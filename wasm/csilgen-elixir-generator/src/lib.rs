//! Elixir code generator for csilgen (WASM module).
//!
//! Discovered dynamically as `--target elixir` from `csilgen_elixir_generator.wasm`.
//! Emits idiomatic Elixir source — structs with `@type t`/`@enforce_keys`, tagged
//! tuples for handler outcomes, `@behaviour` server handlers, typed clients, and
//! verbose/compact routers — but never the wire bytes. The hand-rolled canonical
//! CBOR codec and the envelopes live in the `:csilgen_transport` library, not here.

use csilgen_common::{
    ChoiceClass, CsilControlOperator, CsilFieldMetadata, CsilFieldVisibility, CsilGroupEntry,
    CsilGroupExpression, CsilGroupKey, CsilLiteralValue, CsilOccurrence, CsilRuleType,
    CsilServiceDefinition, CsilServiceDirection, CsilServiceOperation, CsilSizeConstraint,
    CsilTypeExpression, CsilValidationConstraint, GeneratedFile, GenerationStats,
    GeneratorCapability, GeneratorMetadata, GeneratorWarning, WarningLevel, WasmGeneratorInput,
    WasmGeneratorOutput, all_literal, choice_arm_literal, classify_choice, wasm_interface::*,
};
use std::collections::{HashMap, HashSet};

mod exfmt;
use exfmt::{
    Doc, attr_list, attr_spec, attr_type, def_head, defstruct_list, indent, normalize_blank_lines,
    render_binding, render_def_kw, render_no_paren_call,
};

#[unsafe(no_mangle)]
pub extern "C" fn get_metadata() -> *const u8 {
    let metadata = GeneratorMetadata {
        name: "elixir-generator".to_string(),
        version: "0.1.0".to_string(),
        description: "Elixir code generator".to_string(),
        target: "elixir".to_string(),
        capabilities: vec![
            GeneratorCapability::BasicTypes,
            GeneratorCapability::ComplexStructures,
            GeneratorCapability::Services,
            GeneratorCapability::FieldMetadata,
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
    match deserialize_input(input_ptr, input_len) {
        Ok(input) => match process_generation(input) {
            Ok(output) => write_json(&output),
            Err(_) => std::ptr::null_mut(),
        },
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

fn deserialize_input(input_ptr: *const u8, input_len: usize) -> Result<WasmGeneratorInput, i32> {
    if input_ptr.is_null() || input_len == 0 || input_len > MAX_INPUT_SIZE {
        return Err(error_codes::INVALID_INPUT);
    }
    let input_slice = unsafe { std::slice::from_raw_parts(input_ptr, input_len) };
    let input_str = std::str::from_utf8(input_slice).map_err(|_| error_codes::INVALID_INPUT)?;
    serde_json::from_str::<WasmGeneratorInput>(input_str)
        .map_err(|_| error_codes::SERIALIZATION_ERROR)
}

/// Which surface a (sub-)target emits. The base `elixir` (and explicit
/// `elixir-server`) emits server handler behaviours + routers; `elixir-client`
/// emits typed clients; `elixir-typesonly` emits the structs alone.
enum Surface {
    Server,
    Client,
    TypesOnly,
}

/// The stock module root. A custom root drives a derived package name; the stock
/// one falls back to the documented default so the common case is stable.
const DEFAULT_MODULE_ROOT: &str = "Csilgen.Generated";

/// The package name used when nothing else can supply one (no explicit
/// `package_name`, stock module root).
const DEFAULT_PACKAGE_NAME: &str = "csilgen_client";

struct ElixirConfig {
    /// Root module namespace, e.g. `MyApp` → `MyApp.DepositClaimRequest`.
    module_root: String,
    generate_validation: bool,
    generate_constructors: bool,
    /// When set, the output directory is laid out as a publishable Mix project:
    /// a `mix.exs` at the root and the generated modules under `lib/`.
    emit_elixir_package: bool,
    /// The Mix app/package name (a snake_case atom), resolved from `package_name`,
    /// a derivation of the module root, or the documented fallback.
    package_name: String,
    /// The package version string emitted into `mix.exs`.
    package_version: String,
}

impl ElixirConfig {
    fn from_options(options: &HashMap<String, serde_json::Value>) -> Result<Self, i32> {
        // Elixir has no exact-decimal type in the stdlib, so both `csil` and
        // `library` map to the same in-memory shape (a host-supplied Decimal
        // struct); an unrecognized value is a hard error, matching the other
        // generators, so a typo never silently degrades.
        if let Some(v) = options.get("decimal_mapping") {
            match v.as_str() {
                Some("csil") | Some("library") => {}
                _ => return Err(error_codes::GENERATION_ERROR),
            }
        }
        let module_root = options
            .get("elixir_module")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .unwrap_or(DEFAULT_MODULE_ROOT)
            .to_string();

        // `emit_packages` is a free-form JSON array authored by the caller, so every
        // step is fallible-but-tolerant: a missing key, a non-array, or non-string
        // members all degrade to "no package", never an error.
        let emit_elixir_package = options
            .get("emit_packages")
            .and_then(|v| v.as_array())
            .map(|arr| arr.iter().any(|e| e.as_str() == Some("elixir")))
            .unwrap_or(false);

        let package_name = options
            .get("package_name")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            // A path-style `package_name` is the cross-ecosystem source of truth; Hex
            // wants only its tail. See `package_name_last_segment`.
            .map(csilgen_common::package_name_last_segment)
            .map(snake_case)
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| derive_package_name(&module_root));

        let package_version = options
            .get("package_version")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("0.1.0")
            .to_string();

        Ok(Self {
            module_root,
            generate_validation: options
                .get("generate_validation")
                .and_then(|v| v.as_bool())
                .unwrap_or(true),
            generate_constructors: options
                .get("generate_constructors")
                .and_then(|v| v.as_bool())
                .unwrap_or(false),
            emit_elixir_package,
            package_name,
            package_version,
        })
    }

    /// The fully-qualified module name for a CSIL type/service reference.
    fn module(&self, name: &str) -> String {
        format!("{}.{}", self.module_root, pascal_case(name))
    }
}

/// Derive a Mix app name from the module root by snake_casing each dotted segment.
/// The stock root carries no caller intent, so it maps to the documented fallback
/// rather than the literal `csilgen_generated`.
fn derive_package_name(module_root: &str) -> String {
    if module_root == DEFAULT_MODULE_ROOT {
        return DEFAULT_PACKAGE_NAME.to_string();
    }
    let derived = module_root
        .split('.')
        .map(snake_case)
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join("_");
    if derived.is_empty() {
        DEFAULT_PACKAGE_NAME.to_string()
    } else {
        derived
    }
}

/// The `mix.exs` for the publishable package: a minimal `def project` with the app
/// atom, version, an Elixir requirement, and empty deps (the generated tree pulls in
/// nothing third-party — its CBOR codec is self-contained). The MixProject module is
/// PascalCased from the app name so two packages never collide on `MixProject`.
fn mix_exs(config: &ElixirConfig) -> String {
    let app = &config.package_name;
    let version = &config.package_version;
    let project_module = pascal_case(app);
    format!(
        "defmodule {project_module}.MixProject do\n  \
         use Mix.Project\n\n  \
         def project do\n    [\n      \
         app: :{app},\n      \
         version: \"{version}\",\n      \
         elixir: \"~> 1.14\",\n      \
         deps: deps()\n    ]\n  \
         end\n\n  \
         defp deps do\n    []\n  end\nend\n"
    )
}

/// Rewrite the emitted file set into a Mix project layout: generated modules move
/// under `lib/`, a `mix.exs` lands at the root, and the `.formatter.exs` already
/// at the root is left in place (config, not a module). Only `.ex` modules move —
/// `.exs` scripts and `mix.exs` stay at the root where Mix expects them.
fn apply_elixir_package(files: &mut Vec<GeneratedFile>, config: &ElixirConfig) {
    for file in files.iter_mut() {
        if file.path.ends_with(".ex") {
            file.path = format!("lib/{}", file.path);
        }
    }
    files.push(GeneratedFile {
        path: "mix.exs".to_string(),
        content: mix_exs(config),
    });
}

// ---------------------------------------------------------------------------
// Package genquickstart: a 3-transport, library-based Quickstart
// ---------------------------------------------------------------------------

/// Which transport sections the consumer wants in `genquickstart.md`. The
/// `genquickstart_transports` option is a JSON array subset of
/// `["rpc","events","datagrams"]`; unknown entries are ignored, and an absent or
/// empty value means "all three". Sections always render in a fixed order so the
/// document reads the same regardless of how the subset was written.
fn wanted_transports(input: &WasmGeneratorInput) -> (bool, bool, bool) {
    let listed = match input.config.options.get("genquickstart_transports") {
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
/// `csilgen_transport` library. The generated codec owns CBOR (de)serialization and
/// the library owns the envelope/framing/lifecycle; you supply only a *carrier* that
/// moves bytes. Each requested section (CSIL-RPC over HTTP, CSIL-Events over TLS,
/// CSIL-Datagrams over UDP) is a complete, copy-paste example built on the library.
fn readme(input: &WasmGeneratorInput, config: &ElixirConfig) -> String {
    let pkg = &config.package_name;
    let mut out = format!(
        "# {pkg}\n\n\
         Generated by csilgen. A typed CSIL client: the generated codec owns CBOR\n\
         (de)serialization and the official `csilgen_transport` library owns the\n\
         envelope, framing, and connection lifecycle. You supply only a *carrier* that\n\
         moves bytes, so the same typed surface rides HTTP, TLS, a WebSocket, QUIC, or\n\
         raw UDP unchanged.\n\n\
         ## Install\n\n\
         ```elixir\n\
         # TODO: publish {pkg} to Hex, then add it (and the transport lib) to deps:\n\
         def deps do\n  \
         [\n    \
         {{:{pkg}, \"~> {ver}\"}},\n    \
         # not yet published — vendor or git for now:\n    \
         {{:csilgen_transport, github: \"catalystcommunity/csilgen\", sparse: \"transports/elixir\"}}\n  \
         ]\n\
         end\n\
         ```\n\n",
        ver = config.package_version
    );

    let (rpc, events, datagrams) = wanted_transports(input);
    let unary = first_unary_example(input, config);
    let channel = first_channel_example(input, config);
    if rpc {
        out.push_str(&rpc_section(
            config,
            unary.as_ref(),
            input.csil_spec.rpc_operations().next().is_some(),
        ));
    }
    if events {
        out.push_str(&events_section(config, channel.as_ref()));
    }
    if datagrams {
        out.push_str(&datagrams_section(unary.as_ref()));
    }
    out
}

/// CSIL-RPC over HTTP: a carrier implementing the generated `<root>.Transport` byte
/// seam that builds/parses the envelope with the library's `Csilgen.Transport.RPC`
/// request/response (never hand-rolled) and POSTs it to `{base}/csil/v1/rpc` over
/// `:gen_tcp`. The typed client decodes the success payload; a non-zero transport status
/// and the `ServiceError` application arm are surfaced distinctly.
fn rpc_section(config: &ElixirConfig, ex: Option<&UnaryExample>, has_reply: bool) -> String {
    let mut out = String::from("## CSIL-RPC (HTTP)\n\n");
    out.push_str(
        "Request/response. The library owns the envelope (`Csilgen.Transport.RPC`\n\
         request/response); you bring a carrier that moves bytes. The `:gen_tcp` carrier\n\
         below is just one example — swap it for any HTTP client (it implements the\n\
         generated byte seam). It uses only `:gen_tcp` (in `:kernel`), so it runs as-is\n\
         under `mix`/releases with no `extra_applications`.\n\n",
    );
    let Some(ex) = ex else {
        out.push_str(
            "This package declares no `->` operations, so there is no RPC call to make.\n\n",
        );
        return out;
    };
    out.push_str("```elixir\n");
    out.push_str(&rpc_carrier_elixir(config, has_reply));
    out.push('\n');
    // The example: construct the typed client over the carrier and call the first op.
    out.push_str("transport = CsilRpcHttpCarrier.new(\"http://localhost:5080\")\n");
    out.push_str(&format!("client = {}.new(transport)\n", ex.client_module));
    if ex.has_request {
        out.push_str(&format!(
            "resp = {}.{}(client, {})\n",
            ex.client_module, ex.method, ex.sample
        ));
    } else {
        out.push_str(&format!(
            "resp = {}.{}(client)\n",
            ex.client_module, ex.method
        ));
    }
    out.push_str("IO.inspect(resp)\n");
    out.push_str("```\n\n");
    out
}

/// The HTTP carrier: a struct implementing the generated `<root>.Transport` behaviour.
/// It encodes the request with the library's `RPC.encode_request`, POSTs it to
/// `{base}/csil/v1/rpc` over `:gen_tcp`, and decodes the reply with `RPC.decode_response`
/// — the library owns the envelope, the carrier owns only the transport. A non-zero
/// transport status (`RPC.as_transport_error`) and the typed `ServiceError` arm are
/// raised so the generated client decodes success only.
///
/// `has_reply` adds `call_reply/4`, which the seam requires only for a spec with a
/// multi-arm operation; the generated client resolves the variant itself.
fn rpc_carrier_elixir(config: &ElixirConfig, has_reply: bool) -> String {
    let root = &config.module_root;
    let call_reply = if has_reply {
        "\n  # The generated client calls this seam for an operation with more than one\n  # reply arm; it picks the arm from the variant.\n  @impl true\n  def call_reply(%__MODULE__{} = carrier, service, op, req) when is_binary(req) do\n    resp = round_trip(carrier, service, op, req)\n    {resp.variant, resp.payload}\n  end\n"
    } else {
        ""
    };
    // The behaviour module name is spec-derived (module root), so the carrier is a
    // format! rather than a constant.
    format!(
        r#"defmodule CsilRpcHttpCarrier do
  # The library owns the CSIL-RPC envelope (`Csilgen.Transport.RPC`); this carrier owns
  # only the HTTP transport. It implements the generated `{root}.Transport` behaviour so
  # the typed client can drive it.
  @behaviour {root}.Transport

  alias Csilgen.Transport.RPC

  defstruct [:rpc_url]

  def new(base_url),
    do: %__MODULE__{{rpc_url: String.trim_trailing(base_url, "/") <> "/csil/v1/rpc"}}

  # The generated client calls this seam with the already-encoded request bytes.
  @impl true
  def call(%__MODULE__{{}} = carrier, service, op, req) when is_binary(req) do
    round_trip(carrier, service, op, req).payload
  end
{call_reply}
  defp round_trip(%__MODULE__{{rpc_url: url}}, service, op, req) do
    # Encode the request with the library's RPC envelope (never hand-rolled).
    envelope = RPC.encode_request(RPC.new_request(service, op, req))

    body =
      case post(url, envelope) do
        {{:ok, b}} -> b
        {{:error, reason}} -> raise "csil-rpc #{{service}}/#{{op}}: #{{inspect(reason)}}"
      end

    # Decode the library's RPC response and surface a non-zero transport status.
    {{:ok, resp}} = RPC.decode_response(body)

    case RPC.as_transport_error(resp) do
      :ok -> :ok
      {{:error, reason}} -> raise "csil-rpc #{{service}}/#{{op}}: #{{inspect(reason)}}"
    end

    resp
  end

  # --- Plain-HTTP POST over :gen_tcp ---
  # `:gen_tcp` lives in `:kernel`, which is always loaded, so this carrier
  # copy-paste-runs inside a `mix` project (or a release) with no
  # `extra_applications` to discover. (TLS — the CSIL-Events example — does need
  # `:ssl`; see that section.)
  defp post(url, body) do
    uri = URI.parse(url)
    host = String.to_charlist(uri.host)
    port = uri.port || 80
    path = uri.path || "/"

    head =
      "POST #{{path}} HTTP/1.1\r\n" <>
        "Host: #{{uri.host}}:#{{port}}\r\n" <>
        "Content-Type: application/cbor\r\n" <>
        "Content-Length: #{{byte_size(body)}}\r\n" <>
        "Connection: close\r\n\r\n"

    with {{:ok, sock}} <-
           :gen_tcp.connect(host, port, [:binary, active: false, packet: :raw], 10_000),
         :ok <- :gen_tcp.send(sock, [head, body]) do
      result = recv_response(sock, <<>>)
      :gen_tcp.close(sock)
      result
    end
  end

  # The server sends `Connection: close`, so read until the socket closes, then
  # split the status line + headers from the body on the blank line.
  defp recv_response(sock, acc) do
    case :gen_tcp.recv(sock, 0, 30_000) do
      {{:ok, data}} -> recv_response(sock, acc <> data)
      {{:error, :closed}} -> parse_response(acc)
      {{:error, reason}} -> {{:error, reason}}
    end
  end

  defp parse_response(raw) do
    case :binary.split(raw, "\r\n\r\n") do
      [head, body] ->
        [status_line | _] = String.split(head, "\r\n")
        case String.split(status_line, " ", parts: 3) do
          [_http, code, _reason] ->
            case Integer.parse(code) do
              {{n, _}} when n in 200..299 -> {{:ok, body}}
              {{n, _}} -> {{:error, {{:http, n}}}}
              :error -> {{:error, :bad_status}}
            end

          _ ->
            {{:error, :bad_status_line}}
        end

      _ ->
        {{:error, :incomplete_response}}
    end
  end
end
"#
    )
}

/// CSIL-Events over TLS: a full session example. Opens a TLS byte stream wrapped as a
/// `Csilgen.Transport.Carrier` (CSIL length-prefix framing), performs the
/// `$hello`/`$hello-ack` handshake, sends one outbound event via the generated
/// `encode_<op>`, and runs a recv loop that decodes each frame to an `Event`, answers
/// `$ping` with `$pong`, and dispatches typed events to the generated server `route/5`.
/// When the spec has no record channel op the dispatch wiring is replaced with a note
/// (the handshake + heartbeat still apply to any connection).
fn events_section(config: &ElixirConfig, ch: Option<&ChannelExample>) -> String {
    let mut out = String::from("## CSIL-Events (TLS)\n\n");
    out.push_str(
        "Typed, bidirectional event streams over a long-lived connection. The library\n\
         owns the `$hello`/`$hello-ack` handshake, the `$ping`/`$pong` heartbeat, and\n\
         length-prefix framing; the generated router dispatches typed events. The TLS\n\
         carrier below is just one example — a WebSocket/QUIC carrier drops in unchanged.\n\n\
         > This example uses `:ssl` for TLS. Under `mix`/releases, add it to your app's\n\
         > `extra_applications` so it is loaded: `def application, do: [extra_applications: [:ssl]]`.\n\n",
    );
    out.push_str("```elixir\n");
    out.push_str(EVENTS_CARRIER_ELIXIR);
    out.push('\n');
    match ch {
        Some(ch) => out.push_str(&events_session(config, ch)),
        None => out.push_str(EVENTS_NO_CHANNEL_SESSION_ELIXIR),
    }
    out.push_str("```\n\n");
    out
}

/// The TLS `Csilgen.Transport.Carrier` adapter — spec-independent, so a constant. It
/// length-prefixes each outbound frame with the library's `frame_length_prefixed` and
/// deframes inbound socket bytes with `read_length_prefixed`, so the session logic is
/// transport-agnostic.
const EVENTS_CARRIER_ELIXIR: &str = r#"defmodule TlsFrameCarrier do
  # One example carrier: a TLS byte stream framed with CSIL's 4-byte length prefix. It
  # implements `Csilgen.Transport.Carrier` so the session logic stays transport-agnostic;
  # the library owns framing, the carrier owns only the socket.
  @behaviour Csilgen.Transport.Carrier

  alias Csilgen.Transport.Carrier

  # The max-frame guard is a carrier setting, not a generated constant: raise it when a
  # peer accepts payloads larger than the 16 MiB default (the envelope adds framing and
  # request metadata around the payload, so the limit must exceed the largest payload), or
  # lower it to harden an exposed listener. Valid limits are 1..max_frame_limit; the
  # framing functions reject anything outside that range.
  @max_frame Csilgen.Transport.Conventions.max_frame_default()

  defstruct [:socket, buffer: <<>>]

  def connect(host, port) do
    :ssl.start()
    opts = [:binary, active: false, packet: :raw]

    case :ssl.connect(String.to_charlist(host), port, opts, 10_000) do
      {:ok, socket} -> {:ok, %__MODULE__{socket: socket}}
      {:error, reason} -> {:error, reason}
    end
  end

  @impl true
  def send_frame(%__MODULE__{socket: socket} = c, frame) do
    with {:ok, wire} <- Carrier.frame_length_prefixed(frame, @max_frame),
         :ok <- :ssl.send(socket, wire) do
      {:ok, c}
    end
  end

  @impl true
  def recv_frame(%__MODULE__{} = c) do
    case Carrier.read_length_prefixed(c.buffer, @max_frame) do
      {:ok, frame, rest} ->
        {:ok, frame, %{c | buffer: rest}}

      :incomplete ->
        case :ssl.recv(c.socket, 0, 30_000) do
          {:ok, data} -> recv_frame(%{c | buffer: c.buffer <> data})
          {:error, :closed} -> :closed
          {:error, reason} -> {:error, reason}
        end

      {:error, reason} ->
        {:error, reason}
    end
  end
end
"#;

/// The channel session body for an Events connection that has a record `<->` op: a
/// `Codec` backed by the op's generated per-type helpers, a handler implementing the
/// generated server behaviour, the handshake, one outbound event via the generated
/// encoder, and the recv loop that heartbeats and dispatches into the generated router.
fn events_session(config: &ElixirConfig, ch: &ChannelExample) -> String {
    format!(
        r#"defmodule ExampleCodec do
  # Back the library's channel Codec seam with this package's generated per-type
  # `to_cbor`/`from_cbor`. encode/1 dispatches on the struct's module; the router hands
  # decode/2 the target module to rebuild.
  @behaviour {root}.Codec

  @impl true
  def encode(value), do: value.__struct__.to_cbor(value)

  @impl true
  def decode(data, type), do: type.from_cbor(data)
end

defmodule ExampleHandler do
  # The generated router dispatches inbound `{wire_method}` events here.
  @behaviour {server}

  @impl true
  def {handler_fn}(msg, _ctx) do
    IO.inspect(msg, label: "event {wire_method}")
    :ok
  end
end

defmodule EventsSession do
  alias Csilgen.Transport.{{Conventions, Events}}
  alias Csilgen.Transport.Events.{{Hello, Heartbeat}}

  def run(host, port) do
    {{:ok, carrier}} = TlsFrameCarrier.connect(host, port)

    # $hello / $hello-ack handshake. The peer's $hello-ack pins the wire profile.
    hello = Events.encode_hello(%Hello{{versions: [1], profiles: ["verbose"], service: "{wire_service}"}})
    {{:ok, carrier}} = TlsFrameCarrier.send_frame(carrier, hello)
    {{:ok, ack, carrier}} = TlsFrameCarrier.recv_frame(carrier)
    {{:ok, ack_map}} = Conventions.decode_envelope(ack)
    {{:ok, profile_name}} = Conventions.get_text(ack_map, "profile")
    {{:ok, profile}} = Events.parse_profile(profile_name)

    # Send one outbound event via the generated encoder, framed as a typed Event.
    {{method, bytes}} = {server}.{encode_fn}(ExampleCodec, %{out_module}{{{sample_field}}})
    out = Events.encode_event(Events.new_verbose("{wire_service}", method, bytes), profile)
    {{:ok, carrier}} = TlsFrameCarrier.send_frame(carrier, out)

    recv_loop(carrier, profile)
  end

  # Recv loop: decode each frame to an Event, answer $ping with $pong (heartbeat), and
  # dispatch the rest into the generated router.
  defp recv_loop(carrier, profile) do
    case TlsFrameCarrier.recv_frame(carrier) do
      {{:ok, frame, carrier}} ->
        {{:ok, ev}} = Events.decode_event(frame, profile)
        carrier = handle_event(carrier, profile, ev)
        recv_loop(carrier, profile)

      :closed ->
        :ok
    end
  end

  defp handle_event(carrier, profile, %Events.Event{{event: "$ping", payload: payload}}) do
    {{:ok, hb}} = Conventions.decode_envelope(payload)
    {{:ok, nonce}} = Conventions.get_int(hb, "nonce")
    pong = Events.new_verbose("{wire_service}", "$pong", Events.encode_heartbeat(%Heartbeat{{nonce: nonce}}))
    {{:ok, carrier}} = TlsFrameCarrier.send_frame(carrier, Events.encode_event(pong, profile))
    carrier
  end

  defp handle_event(carrier, _profile, ev) do
    {server}.route(ExampleHandler, ExampleCodec, ev.event, ev.payload, %{{}})
    carrier
  end
end

EventsSession.run("localhost", 7443)
"#,
        root = config.module_root,
        server = ch.server_module,
        handler_fn = ch.handler_fn,
        wire_method = ch.wire_method,
        wire_service = ch.wire_service,
        encode_fn = ch.encode_fn,
        out_module = ch.out_module,
        sample_field = ch.sample_field,
    )
}

/// The Events session body when the spec declares no record channel op: the handshake
/// and heartbeat still apply, so they are shown, with a note where the dispatch would go.
const EVENTS_NO_CHANNEL_SESSION_ELIXIR: &str = r#"defmodule EventsSession do
  alias Csilgen.Transport.{Conventions, Events}
  alias Csilgen.Transport.Events.{Hello, Heartbeat}

  def run(host, port) do
    {:ok, carrier} = TlsFrameCarrier.connect(host, port)

    # $hello / $hello-ack handshake. The peer's $hello-ack pins the wire profile.
    hello = Events.encode_hello(%Hello{versions: [1], profiles: ["verbose"]})
    {:ok, carrier} = TlsFrameCarrier.send_frame(carrier, hello)
    {:ok, ack, carrier} = TlsFrameCarrier.recv_frame(carrier)
    {:ok, ack_map} = Conventions.decode_envelope(ack)
    {:ok, profile_name} = Conventions.get_text(ack_map, "profile")
    {:ok, profile} = Events.parse_profile(profile_name)

    recv_loop(carrier, profile)
  end

  # Recv loop: answer $ping with $pong. This build exposes no generated channel router
  # (it is emitted by the `elixir`/`elixir-server` target for record `<->`/`<-` ops), so
  # there is no typed dispatch to wire here.
  defp recv_loop(carrier, profile) do
    case TlsFrameCarrier.recv_frame(carrier) do
      {:ok, frame, carrier} ->
        {:ok, ev} = Events.decode_event(frame, profile)

        carrier =
          if ev.event == "$ping" do
            {:ok, hb} = Conventions.decode_envelope(ev.payload)
            {:ok, nonce} = Conventions.get_int(hb, "nonce")
            pong = Events.new_verbose(nil, "$pong", Events.encode_heartbeat(%Heartbeat{nonce: nonce}))
            {:ok, carrier} = TlsFrameCarrier.send_frame(carrier, Events.encode_event(pong, profile))
            carrier
          else
            carrier
          end

        recv_loop(carrier, profile)

      :closed ->
        :ok
    end
  end
end

EventsSession.run("localhost", 7443)
"#;

/// CSIL-Datagrams over UDP: encode a `->` request with the generated codec, wrap it in
/// the library's `Datagram`, and send it fire-and-forget over `:gen_udp`. The recv path
/// `Datagrams.decode_datagram`s an inbound datagram and decodes its payload with the
/// generated codec into the RESPONSE type — there is NO synchronous response.
fn datagrams_section(ex: Option<&UnaryExample>) -> String {
    let mut out = String::from("## CSIL-Datagrams (UDP)\n\n");
    out.push_str(
        "Unreliable, unordered, message-oriented. The library owns the `Datagram`\n\
         envelope; you bring a datagram carrier. The `:gen_udp` carrier below is one\n\
         example — a WebRTC unreliable channel or QUIC datagrams drop in unchanged.\n\n",
    );
    let Some(ex) = ex else {
        out.push_str(
            "This package declares no `->` operations, so there is no datagram payload to encode.\n\n",
        );
        return out;
    };
    let (Some(req_mod), Some(res_mod)) = (&ex.req_module, &ex.res_module) else {
        out.push_str(
            "This package's `->` operations have non-record payloads; (de)serialize them manually before framing.\n\n",
        );
        return out;
    };
    out.push_str("```elixir\n");
    out.push_str(DATAGRAMS_CARRIER_ELIXIR);
    out.push('\n');
    out.push_str(&format!(
        r#"alias Csilgen.Transport.Datagrams

# The operation's datagram ordinal — its @wire-id, or a channel-agreed number.
op_ord = {op_ord}

{{:ok, carrier}} = UdpDatagramCarrier.open("localhost", 9000)

# Fire-and-forget: encode the `->` request via the generated codec, wrap it in the
# library's Datagram, and send it. seq 0 marks an unsequenced datagram.
req = {sample}
payload = {req_mod}.to_cbor(req)

datagram = Datagrams.encode_datagram(Datagrams.new_datagram(op_ord, 0, payload))
{{:ok, carrier}} = UdpDatagramCarrier.send_datagram(carrier, datagram)

# Recv path: a datagram of the RESPONSE type MAY arrive later — or never. There is NO
# synchronous response; the caller must tolerate loss and reordering and handle a reply
# whenever (if ever) it shows up.
case UdpDatagramCarrier.recv_datagram(carrier) do
  {{:ok, bytes, _carrier}} ->
    {{:ok, dg}} = Datagrams.decode_datagram(bytes)
    resp = {res_mod}.from_cbor(dg.payload)
    IO.inspect(resp, label: "late response")

  :empty ->
    :ok
end
```

"#,
        op_ord = ex.op_ord,
        sample = ex.sample,
        req_mod = req_mod,
        res_mod = res_mod,
    ));
    out
}

/// The UDP datagram carrier adapter — spec-independent, so a constant. `send_datagram`
/// writes one UDP packet; `recv_datagram` returns the next inbound packet (or `:empty`)
/// and never waits for or correlates a reply.
const DATAGRAMS_CARRIER_ELIXIR: &str = r#"defmodule UdpDatagramCarrier do
  # One example carrier: UDP via :gen_udp. Datagrams are unreliable and unordered, so the
  # carrier never waits for or correlates a reply. The library owns the Datagram envelope;
  # the carrier owns only the socket.
  defstruct [:socket, :host, :port]

  def open(host, port) do
    case :gen_udp.open(0, [:binary, active: false]) do
      {:ok, socket} ->
        {:ok, %__MODULE__{socket: socket, host: String.to_charlist(host), port: port}}

      {:error, reason} ->
        {:error, reason}
    end
  end

  def send_datagram(%__MODULE__{socket: socket, host: host, port: port} = c, bytes) do
    case :gen_udp.send(socket, host, port, bytes) do
      :ok -> {:ok, c}
      {:error, reason} -> {:error, reason}
    end
  end

  def recv_datagram(%__MODULE__{socket: socket} = c) do
    case :gen_udp.recv(socket, 0, 1_000) do
      {:ok, {_addr, _port, bytes}} -> {:ok, bytes, c}
      {:error, _reason} -> :empty
    end
  end
end
"#;

/// The pieces a unary (`->`) example call needs: the client module + method to call, a
/// constructible sample request literal, the request/response record module names (so
/// the datagram section can name `to_cbor`/`from_cbor`), and the op's datagram ordinal.
struct UnaryExample {
    client_module: String,
    method: String,
    has_request: bool,
    sample: String,
    req_module: Option<String>,
    res_module: Option<String>,
    op_ord: u32,
}

/// The first service (in rule order, matching the emitted client order) with a unary
/// `->` op the generated client actually exposes (record success, and a null or record
/// request — the only shapes `emit_client_module` turns into a callable method),
/// reduced to an example call. `None` when no service has a usable unary op.
fn first_unary_example(input: &WasmGeneratorInput, config: &ElixirConfig) -> Option<UnaryExample> {
    let records = record_csil_names(input);
    for rule in &input.csil_spec.rules {
        let CsilRuleType::ServiceDef(service) = &rule.rule_type else {
            continue;
        };
        for op in &service.operations {
            if !matches!(op.direction, CsilServiceDirection::Unidirectional) {
                continue;
            }
            let success = success_type(op.success_output(), &input.csil_spec);
            let null_input = is_null_input(&op.input_type);
            if !is_record_ref(&success, &records)
                || !(null_input || is_record_ref(&op.input_type, &records))
            {
                continue;
            }
            let base = service_base(&input.csil_spec, &rule.name);
            return Some(UnaryExample {
                client_module: format!("{}.{base}Client", config.module_root),
                method: snake_case(&op.name),
                has_request: !null_input,
                sample: if null_input {
                    String::new()
                } else {
                    struct_literal(input, config, &ref_name(&op.input_type))
                },
                req_module: (!null_input).then(|| config.module(&ref_name(&op.input_type))),
                res_module: Some(config.module(&ref_name(&success))),
                // The datagram ordinal is the op's @wire-id when present; otherwise a
                // channel-agreed placeholder the user fills in.
                op_ord: op.wire_id.map(|id| id as u32).unwrap_or(1),
            });
        }
    }
    None
}

/// The pieces the Events session needs: the generated server module + router/encoder
/// names, the inbound handler function, the outbound record module, a sample field for
/// the outbound literal, and the wire method/service strings.
struct ChannelExample {
    server_module: String,
    handler_fn: String,
    wire_method: String,
    wire_service: String,
    encode_fn: String,
    out_module: String,
    sample_field: String,
}

/// The first service (in rule order) with a `<->` op whose input and success output are
/// both records (so the generated router + encoder + per-type codec helpers exist).
/// `None` when no service has a usable channel op — the Events section then shows the
/// handshake/heartbeat without dispatch wiring.
fn first_channel_example(
    input: &WasmGeneratorInput,
    config: &ElixirConfig,
) -> Option<ChannelExample> {
    let records = record_csil_names(input);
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
            // The router decodes the input; the encoder encodes the success output.
            // Require both to be records for a compiling sample.
            let success = success_type(op.success_output(), &input.csil_spec);
            if !is_record_ref(&op.input_type, &records) || !is_record_ref(&success, &records) {
                continue;
            }
            let base = service_base(&input.csil_spec, &rule.name);
            return Some(ChannelExample {
                server_module: format!("{}.{base}Server", config.module_root),
                handler_fn: snake_case(&op.name),
                wire_method: op.name.clone(),
                wire_service: input.csil_spec.declared_name(&rule.name).to_string(),
                encode_fn: format!("encode_{}", snake_case(&op.name)),
                out_module: config.module(&ref_name(&success)),
                sample_field: channel_sample_field(input, config, &ref_name(&success)),
            });
        }
    }
    None
}

/// The `field: <sample>, ...` body for the outbound record literal in the Events
/// session — every required field of the outbound record, or empty for a record with
/// none. All `@enforce_keys` must be supplied or the `%Mod{...}` literal won't even
/// compile, so this mirrors `struct_literal` rather than naming just the first field.
fn channel_sample_field(input: &WasmGeneratorInput, config: &ElixirConfig, name: &str) -> String {
    let Some(group) = find_record(input, name) else {
        return String::new();
    };
    group
        .entries
        .iter()
        .filter(|e| !is_optional(e))
        .filter_map(|e| {
            field_atom(e)
                .map(|atom| format!("{atom}: {}", elixir_sample(input, config, &e.value_type)))
        })
        .collect::<Vec<_>>()
        .join(", ")
}

/// `%Root.Type{field: <sample>, ...}` over a record's required fields, keyed by the
/// struct field atoms the generated struct uses.
fn struct_literal(input: &WasmGeneratorInput, config: &ElixirConfig, name: &str) -> String {
    let module = config.module(name);
    let Some(group) = find_record(input, name) else {
        return format!("%{module}{{}}");
    };
    let fields: Vec<String> = group
        .entries
        .iter()
        .filter(|e| !is_optional(e))
        .filter_map(|e| {
            field_atom(e)
                .map(|atom| format!("{atom}: {}", elixir_sample(input, config, &e.value_type)))
        })
        .collect();
    if fields.is_empty() {
        format!("%{module}{{}}")
    } else {
        format!("%{module}{{{}}}", fields.join(", "))
    }
}

/// A constructible Elixir literal for `ty`: real values for scalars/collections and a
/// struct literal for a record reference (required fields only). Shapes a generic
/// sample can't fabricate fall back to `nil`, which the user fills in.
fn elixir_sample(
    input: &WasmGeneratorInput,
    config: &ElixirConfig,
    ty: &CsilTypeExpression,
) -> String {
    let base = match ty {
        CsilTypeExpression::Constrained { base_type, .. } => base_type.as_ref(),
        other => other,
    };
    match base {
        CsilTypeExpression::Builtin(name) => match name.as_str() {
            "date" => "~D[1970-01-01]".to_string(),
            "text" | "tstr" => "\"example\"".to_string(),
            "bool" => "false".to_string(),
            "bytes" | "bstr" => "<<>>".to_string(),
            "int" | "uint" => "0".to_string(),
            "float" => "0.0".to_string(),
            _ => "nil".to_string(),
        },
        CsilTypeExpression::Array { .. } => "[]".to_string(),
        CsilTypeExpression::Map { .. } => "%{}".to_string(),
        CsilTypeExpression::Reference(name) => match find_record(input, name) {
            Some(_) => struct_literal(input, config, name),
            None => "nil".to_string(),
        },
        _ => "nil".to_string(),
    }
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

/// Modules the package declares itself under the module root. A rule of the same
/// name would define that module a second time, and Elixir lets the later
/// definition replace the earlier one at load time instead of failing the build.
/// `ServiceError` is absent on purpose: the router defers to a spec's own record
/// when it can (see `reserved_type_name`).
const RESERVED_TYPE_NAMES: &[&str] = &[
    "Cbor",
    "Decimal",
    "Transport",
    "Codec",
    "Validation",
    "Constructors",
];

/// Besides the fixed modules, the package derives `<Service>Client`,
/// `<Service>Server` and `<ErrorArm>Refusal` modules from schema names, so a rule
/// that spells one of those out would collide in the same way. Only the modules this
/// run emits count (`derived_modules` is the predicate the emitters use too), so a
/// rule never gets a `Type` suffix for a module that is not in the output.
///
/// A channel router builds `%ServiceError{code: .., message: ..}` itself, so a spec's
/// own `ServiceError` of any other shape cannot stand in for the framework one
/// there; it is renamed and the framework record is emitted beside it.
fn reserved_type_name(
    spec: &csilgen_common::CsilSpecSerialized,
    surfaces: Surfaces,
) -> impl Fn(&str) -> bool {
    let derived = derived_modules(spec, surfaces);
    move |name| {
        let module = pascal_case(name);
        RESERVED_TYPE_NAMES.contains(&module.as_str()) || derived.contains(&module)
    }
}

/// Which generated surfaces one run writes. The rename pass and the emitters read
/// the same value, so a name is reserved exactly when its module is emitted.
#[derive(Clone, Copy)]
struct Surfaces {
    client: bool,
    server: bool,
}

impl Surfaces {
    fn new(surface: &Surface, config: &ElixirConfig) -> Self {
        // A package's `genquickstart.md` shows both the calling side and the handling
        // side, so a package carries both surfaces whatever the target named.
        let pkg = config.emit_elixir_package && !matches!(surface, Surface::TypesOnly);
        Self {
            client: matches!(surface, Surface::Client) || pkg,
            server: matches!(surface, Surface::Server) || pkg,
        }
    }
}

/// The unqualified module names this run derives from services and reply arms.
fn derived_modules(
    spec: &csilgen_common::CsilSpecSerialized,
    surfaces: Surfaces,
) -> HashSet<String> {
    let mut derived = HashSet::new();
    let bases = service_bases(spec);
    let mut has_channel = false;
    for rule in &spec.rules {
        if let CsilRuleType::ServiceDef(service) = &rule.rule_type {
            let base = &bases[&rule.name];
            if surfaces.client {
                derived.insert(format!("{base}Client"));
            }
            if surfaces.server {
                derived.insert(format!("{base}Server"));
            }
            has_channel |= service_has_channel_ops(service);
        }
    }
    let framework_shaped = spec.rules.iter().any(|rule| {
        let group = match &rule.rule_type {
            CsilRuleType::GroupDef(g) => g,
            CsilRuleType::TypeDef(CsilTypeExpression::Group(g)) => g,
            _ => return false,
        };
        let keys: HashSet<&str> = group
            .entries
            .iter()
            .filter_map(|entry| match &entry.key {
                Some(CsilGroupKey::Bare(key)) => Some(key.as_str()),
                _ => None,
            })
            .collect();
        rule.name == "ServiceError"
            && group.entries.len() == 2
            && keys == HashSet::from(["code", "message"])
    });
    if surfaces.server && has_channel && !framework_shaped {
        derived.insert("ServiceError".to_string());
    }
    derived.extend(refusal_exceptions(spec).into_keys());
    derived
}

/// The `<Arm>Refusal` exception modules `codec.gen.ex` declares, unqualified, with
/// the wire variant each one carries as its message.
fn refusal_exceptions(
    spec: &csilgen_common::CsilSpecSerialized,
) -> std::collections::BTreeMap<String, String> {
    let mut exceptions = std::collections::BTreeMap::new();
    for (_, _, arms) in spec.rpc_operations() {
        for arm in &arms[1..] {
            if let Some(variant) = arm.rpc_variant_name() {
                exceptions.insert(
                    format!("{}Refusal", pascal_case(variant)),
                    spec.declared_name(variant).to_string(),
                );
            }
        }
    }
    exceptions
}

/// The module base (`<Base>Client`, `<Base>Server`) for each service rule. A
/// trailing `Service` is dropped for readability, but only while no earlier service
/// already owns the shorter base: services `Foo` and `FooService` would otherwise
/// both be `FooClient`.
fn service_bases(spec: &csilgen_common::CsilSpecSerialized) -> HashMap<String, String> {
    let mut taken = HashSet::new();
    let mut bases = HashMap::new();
    for rule in &spec.rules {
        if !matches!(rule.rule_type, CsilRuleType::ServiceDef(_)) {
            continue;
        }
        let full = pascal_case(&rule.name);
        let mut base = full
            .strip_suffix("Service")
            .filter(|s| !s.is_empty() && !taken.contains(*s))
            .map(str::to_string)
            .unwrap_or_else(|| full.clone());
        // The same digit suffix `rename_ident_collisions` gives a clashing service.
        let stem = base.clone();
        let mut n = 2;
        while taken.contains(&base) {
            base = format!("{stem}{n}");
            n += 1;
        }
        taken.insert(base.clone());
        bases.insert(rule.name.clone(), base);
    }
    bases
}

/// Give each inline record at an op boundary (`ping: {at: text} <-> {at: text}`) a
/// named rule `<Service><Op>Input` / `<Service><Op>Output`. The shared hoister leaves
/// op boundaries alone, and a router needs a module to decode a message into, which
/// an anonymous group does not have; for the same reason a channel op's inline map,
/// array or tuple gets a name too. A unary op keeps those inline, because its per-op
/// helper codes them directly. The wire is unchanged: a record is a map either
/// way. A digit suffix keeps the name free of every other rule name.
fn hoist_op_group_boundaries(
    spec: &csilgen_common::CsilSpecSerialized,
) -> csilgen_common::CsilSpecSerialized {
    let key = |name: &str| snake_case(name).replace('_', "");
    let mut used: HashSet<String> = spec.rules.iter().map(|r| key(&r.name)).collect();
    let mut out = spec.clone();
    let mut synth = Vec::new();
    for rule in &mut out.rules {
        let CsilRuleType::ServiceDef(service) = &mut rule.rule_type else {
            continue;
        };
        for op in &mut service.operations {
            for (boundary, suffix) in [
                (&mut op.input_type, "Input"),
                (&mut op.output_type, "Output"),
            ] {
                let channel = !matches!(op.direction, CsilServiceDirection::Unidirectional);
                let rule_type = match &*boundary {
                    CsilTypeExpression::Group(group) => CsilRuleType::GroupDef(group.clone()),
                    ty @ (CsilTypeExpression::Map { .. }
                    | CsilTypeExpression::Array { .. }
                    | CsilTypeExpression::Tuple(_))
                        if channel =>
                    {
                        CsilRuleType::TypeDef(ty.clone())
                    }
                    _ => continue,
                };
                let base = format!(
                    "{}{}{suffix}",
                    pascal_case(&rule.name),
                    pascal_case(&op.name)
                );
                let mut name = base.clone();
                let mut n = 2;
                while !used.insert(key(&name)) {
                    name = format!("{base}{n}");
                    n += 1;
                }
                synth.push(csilgen_common::CsilRule {
                    name: name.clone(),
                    rule_type,
                    position: rule.position.clone(),
                    doc_comments: Vec::new(),
                });
                *boundary = CsilTypeExpression::Reference(name);
            }
        }
    }
    out.rules.extend(synth);
    out
}

fn process_generation(mut input: WasmGeneratorInput) -> Result<WasmGeneratorOutput, i32> {
    let config = ElixirConfig::from_options(&input.config.options)?;
    let surface = match input.config.target.as_str() {
        "elixir" | "elixir-server" => Surface::Server,
        "elixir-client" => Surface::Client,
        "elixir-typesonly" => Surface::TypesOnly,
        _ => return Err(error_codes::GENERATION_ERROR),
    };
    let surfaces = Surfaces::new(&surface, &config);
    // Naming happens before any rename, so a name the hoisters invent goes through
    // the same reserved-name and collision checks as a rule the user wrote. The
    // synthesized rules come last in the spec, so a clash renames them and not the
    // user's rule.
    input.csil_spec = csilgen_common::hoist_op_union_boundaries(&input.csil_spec);
    input.csil_spec = hoist_op_group_boundaries(&input.csil_spec);
    input.csil_spec = csilgen_common::hoist_inline_composites(
        &input.csil_spec,
        csilgen_common::HoistOptions::default(),
    );
    // Service renames come first: the derived module names depend on them.
    input.csil_spec = csilgen_common::rename_ident_collisions(&input.csil_spec, pascal_case);
    input.csil_spec = csilgen_common::rename_reserved(
        &input.csil_spec,
        reserved_type_name(&input.csil_spec, surfaces),
    );
    // A rule is a module (`Value` and `value` are both `<root>.Value`) and also a
    // snake_case function name (`UserId` and `UserID` are both `new_user_id/0` in
    // `Constructors`), so both spellings must be unique.
    input.csil_spec = csilgen_common::rename_ident_collisions(&input.csil_spec, pascal_case);
    input.csil_spec = csilgen_common::rename_ident_collisions(&input.csil_spec, snake_case);
    let rename_warnings = csilgen_common::rename_warnings(&input.csil_spec, &input.config.target);
    input.csil_spec = csilgen_common::hoist_inline_named_numbers(&input.csil_spec);
    input.csil_spec.supply_implicit_service_error();

    let mut files = Vec::new();
    let mut warnings = rename_warnings;

    if let Some(types) = generate_types(&input, &config, &mut warnings) {
        files.push(GeneratedFile {
            path: "types.gen.ex".to_string(),
            content: types,
        });
    }

    // The self-contained canonical-CBOR value codec rides alongside the types (like
    // the OCaml/Go targets): emitted whenever the spec declares a record, since every
    // payload now (de)serializes through it rather than a host-supplied reflection
    // codec. It carries text-vs-bytes explicitly because both are Elixir binaries.
    if let Some(codec) = generate_codec(&input, &config) {
        files.push(GeneratedFile {
            path: "codec.gen.ex".to_string(),
            content: codec,
        });
    }

    // A flat (non-package) build emits only the requested surface; see `Surfaces`.
    if input.csil_spec.service_count > 0 {
        if surfaces.client
            && let Some(client) = generate_clients(&input, &config)
        {
            files.push(GeneratedFile {
                path: "client.gen.ex".to_string(),
                content: client,
            });
        }
        if surfaces.server
            && let Some(server) = generate_servers(&input, &config)
        {
            files.push(GeneratedFile {
                path: "server.gen.ex".to_string(),
                content: server,
            });
        }
    }

    if config.generate_validation
        && let Some(validation) = generate_validation(&input, &config)
    {
        files.push(GeneratedFile {
            path: "validation.gen.ex".to_string(),
            content: validation,
        });
    }

    if config.generate_constructors
        && let Some(constructors) = generate_constructors(&input, &config)
    {
        files.push(GeneratedFile {
            path: "constructors.gen.ex".to_string(),
            content: constructors,
        });
    }

    // A `.formatter.exs` ships alongside so the generated tree runs cleanly
    // through `mix format`, matching the gofmt-stability of the Go target. In
    // package mode the modules live under `lib/`, so the inputs glob must reach
    // there rather than the flat-layout `*.ex`.
    let formatter_inputs = if config.emit_elixir_package {
        "[inputs: [\"mix.exs\", \"lib/**/*.ex\"]]\n"
    } else {
        "[inputs: [\"*.ex\", \"*.exs\"]]\n"
    };
    files.push(GeneratedFile {
        path: ".formatter.exs".to_string(),
        content: formatter_inputs.to_string(),
    });

    // In package mode the output directory must be a valid, publishable Mix project:
    // modules under `lib/`, a `mix.exs` at the root. The default flat layout is left
    // untouched otherwise.
    if config.emit_elixir_package {
        apply_elixir_package(&mut files, &config);
        // The Quickstart carrier rides with the publishable package only; it names the
        // generated modules, so it stays at the root beside `mix.exs`. It is named
        // `genquickstart.md` rather than `README.md` so it never collides with a
        // consumer's own hand-written `README.md` (the consumer supplies that).
        // Only an explicit `emit_readme: false` suppresses it; absent or non-bool keeps it.
        if input
            .config
            .options
            .get("emit_readme")
            .and_then(|v| v.as_bool())
            != Some(false)
        {
            files.push(GeneratedFile {
                path: "genquickstart.md".to_string(),
                content: readme(&input, &config),
            });
        }
    }

    // Mix collapses blank-line runs, strips blanks before `end`, and pins one
    // trailing newline; normalizing the assembled modules once keeps every
    // emitter simple while the files stay `mix format --check-formatted` clean.
    for file in files.iter_mut() {
        if file.path.ends_with(".ex") {
            file.content = normalize_blank_lines(&file.content);
        }
    }

    let total_size: usize = files.iter().map(|f| f.content.len()).sum();
    let stats = GenerationStats {
        files_generated: files.len(),
        total_size_bytes: total_size,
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

const GEN_HEADER: &str = "# Code generated by csilgen; DO NOT EDIT.\n\n";

// ---------------------------------------------------------------------------
// Types
// ---------------------------------------------------------------------------

fn generate_types(
    input: &WasmGeneratorInput,
    config: &ElixirConfig,
    warnings: &mut Vec<GeneratorWarning>,
) -> Option<String> {
    let mut content = String::new();
    content.push_str(GEN_HEADER);
    let mut emitted = false;
    let records = record_csil_names(input);
    let aliases = codec_aliases(input);
    let choices = choice_csil_types(input);
    let cx = Codec {
        config,
        records: &records,
        aliases: &aliases,
        choices: &choices,
    };

    for rule in &input.csil_spec.rules {
        let group = match &rule.rule_type {
            CsilRuleType::GroupDef(group) => Some(group),
            CsilRuleType::TypeDef(CsilTypeExpression::Group(group)) => Some(group),
            _ => None,
        };
        if let Some(group) = group {
            emit_struct_module(&mut content, &rule.name, group, &cx, warnings);
            emitted = true;
        } else if let CsilRuleType::TypeDef(type_expr) = &rule.rule_type {
            // A bare type alias has no struct, but a `@type` keeps the name visible
            // and usable in specs that reference it.
            let module = config.module(&rule.name);
            if let CsilTypeExpression::Choice(arms) = type_expr
                && let Some(members) = csilgen_common::text_enum_members(arms)
            {
                let tags = members
                    .iter()
                    .map(|(name, _)| format!(":{}", enum_atom(name)))
                    .collect::<Vec<_>>();
                content.push_str(&format!(
                    "defmodule {module} do\n{}\n",
                    attr_type(2, "t", &tags)
                ));
                // Mix separates a multi-line clause from its neighbors with a blank
                // line; `normalize_blank_lines` folds the doubled ones.
                let mut clause = |head: String, body: Doc| {
                    let rendered = render_def_kw(2, &head, &body);
                    if rendered.contains('\n') {
                        content.push_str(&format!("\n{rendered}\n\n"));
                    } else {
                        content.push_str(&format!("{rendered}\n"));
                    }
                };
                for ((_, wire), tag) in members.iter().zip(&tags) {
                    let literal = literal_to_elixir(&CsilLiteralValue::Text(wire.to_string()));
                    clause(format!("def to_wire({tag})"), Doc::flat(literal));
                }
                for ((_, wire), tag) in members.iter().zip(&tags) {
                    let literal = literal_to_elixir(&CsilLiteralValue::Text(wire.to_string()));
                    clause(format!("def from_wire({literal})"), Doc::flat(tag.clone()));
                }
                clause(
                    "def from_wire(value)".to_string(),
                    Doc::Call {
                        fun: "raise".to_string(),
                        args: vec![
                            Doc::flat("ArgumentError"),
                            Doc::flat(format!("\"unknown {}: #{{inspect(value)}}\"", rule.name)),
                        ],
                        tail_fn: None,
                    },
                );
                if let Some(numbers) = csilgen_common::enum_numbers(arms) {
                    for (index, tag) in numbers.iter().zip(&tags) {
                        clause(
                            format!("def to_number({tag})"),
                            Doc::flat(index.to_string()),
                        );
                    }
                    for (index, tag) in numbers.iter().zip(&tags) {
                        clause(format!("def from_number({index})"), Doc::flat(tag.clone()));
                    }
                    content.push_str(
                        "  def from_number(_), do: raise(ArgumentError, \"unknown enum number\")\n",
                    );
                }
                content.push_str("end\n\n");
                emitted = true;
                continue;
            }
            content.push_str(&format!("defmodule {module} do\n"));
            content.push_str(&format!("  @moduledoc \"Type alias for {}.\"\n", rule.name));
            content.push_str(&attr_type(2, "t", &type_members(type_expr, config)));
            content.push('\n');
            if let CsilTypeExpression::Choice(arms) = type_expr
                && has_union_codec(arms)
            {
                emit_union_codec(&mut content, &rule.name, arms, &cx);
            }
            content.push_str("end\n\n");
            emitted = true;
        }
    }

    if emitted { Some(content) } else { None }
}

/// One `atom: type` line of a struct `@type t`. Mix keeps the pair on one line when
/// it fits; otherwise a map or list type opens its bracket on the key line and a single-token
/// type moves to the next line at +2.
/// The atom of a text enum member, from the shared member name (`CALENDARS_READ`
/// for `"calendars.read"`). Lowercase words joined by `_` and starting with a letter
/// always make a plain atom literal, but `:nil`, `:true` and `:false` are the values
/// `nil`, `true` and `false`, which an optional field and a union guard read as
/// something else, so those three get a `value_` prefix like a leading digit does.
fn enum_atom(member: &str) -> String {
    let atom = member.to_ascii_lowercase();
    if matches!(atom.as_str(), "nil" | "true" | "false") {
        format!("value_{atom}")
    } else {
        atom
    }
}

fn struct_type_field(atom: &str, ty: &str, comma: &str) -> String {
    let flat = format!("          {atom}: {ty}{comma}");
    if flat.len() <= exfmt::MAX_WIDTH {
        return flat;
    }
    for (prefix, close) in [("%{", '}'), ("[", ']')] {
        if let Some(inner) = ty.strip_prefix(prefix).and_then(|t| t.strip_suffix(close)) {
            return format!(
                "          {atom}: {prefix}\n            {inner}\n          {close}{comma}"
            );
        }
    }
    format!("          {atom}:\n            {ty}{comma}")
}

fn emit_struct_module(
    content: &mut String,
    name: &str,
    group: &CsilGroupExpression,
    cx: &Codec,
    warnings: &mut Vec<GeneratorWarning>,
) {
    let config = cx.config;
    let module = config.module(name);
    let keyed: Vec<(&CsilGroupEntry, String)> = group
        .entries
        .iter()
        .filter_map(|e| field_atom(e).map(|atom| (e, atom)))
        .collect();

    // @enforce_keys are the required fields with no default: a defaulted field
    // can't be enforced (it always has a value), and an optional field is nilable.
    let enforced: Vec<&str> = keyed
        .iter()
        .filter(|(e, _)| !is_optional(e) && entry_default_value(e).is_none())
        .map(|(_, a)| a.as_str())
        .collect();

    content.push_str(&format!("defmodule {module} do\n"));
    content.push_str(&format!(
        "  @moduledoc \"Generated struct for the {name} type.\"\n\n"
    ));

    if !enforced.is_empty() {
        let items: Vec<String> = enforced.iter().map(|a| format!(":{a}")).collect();
        content.push_str(&attr_list(2, "@enforce_keys ", &items));
        content.push('\n');
    }

    // defstruct: a field with a default carries it; everything else defaults to nil.
    // Elixir requires keyword entries (`key: default`) to come last in the list, so the
    // defaulted fields are partitioned after the bare atoms. The split is stable, so
    // within each group fields keep CSIL declaration order, and the canonical wire layout
    // (computed independently in `codec_fields`) is unaffected.
    let bare_fields: Vec<String> = keyed
        .iter()
        .filter(|(e, _)| entry_default_value(e).is_none())
        .map(|(_, atom)| format!(":{atom}"))
        .collect();
    let defaulted_fields: Vec<String> = keyed
        .iter()
        .filter_map(|(e, atom)| {
            entry_default_value(e).map(|value| {
                let mut ty = &e.value_type;
                if let CsilTypeExpression::Constrained { base_type, .. } = ty {
                    ty = base_type;
                }
                if let (CsilTypeExpression::Reference(name), CsilLiteralValue::Text(text)) =
                    (ty, value)
                    && let Some(arms) = cx.choices.get(name)
                    && let Some(members) = csilgen_common::text_enum_members(arms)
                    && let Some((tag, _)) = members.iter().find(|(_, wire)| wire == text)
                {
                    return format!("{atom}: :{}", enum_atom(tag));
                }
                format!("{atom}: {}", default_literal(&e.value_type, value, config))
            })
        })
        .collect();
    let struct_fields: Vec<String> = bare_fields.into_iter().chain(defaulted_fields).collect();
    content.push_str(&defstruct_list(2, &struct_fields));
    content.push_str("\n\n");

    // @type t with one line per field. A fieldless record's type collapses to
    // `%__MODULE__{}` on one line — mix never breaks an empty struct literal.
    if keyed.is_empty() {
        content.push_str("  @type t :: %__MODULE__{}\n");
    } else {
        content.push_str("  @type t :: %__MODULE__{\n");
        for (i, (entry, atom)) in keyed.iter().enumerate() {
            let mut ty = map_type(&entry.value_type, config);
            if is_optional(entry) {
                ty = format!("{ty} | nil");
            }
            let comma = if i + 1 < keyed.len() { "," } else { "" };
            content.push_str(&struct_type_field(atom, &ty, comma));
            content.push('\n');
        }
        content.push_str("        }\n");
    }
    for (entry, atom) in &keyed {
        if matches!(visibility(&entry.metadata), CsilFieldVisibility::SendOnly) {
            warnings.push(GeneratorWarning {
                level: WarningLevel::Info,
                message: format!(
                    "Field '{atom}' on '{name}' is @send-only; consider separate request/response types"
                ),
                location: None,
                suggestion: None,
            });
        }
    }

    // The verbatim CBOR wire keys (snake_case, never atomized on the wire) live in
    // a module attribute so a hand-written encoder/decoder can map struct keys to
    // the exact map keys the conformance contract requires.
    let wire_pairs: Vec<String> = keyed
        .iter()
        .map(|(e, atom)| format!("{atom}: \"{}\"", wire_key(e)))
        .collect();
    content.push('\n');
    content.push_str(&attr_list(2, "@wire_keys ", &wire_pairs));
    content.push('\n');
    content.push_str("  @doc \"Maps struct field atoms to their verbatim CBOR wire keys.\"\n");
    content.push_str("  @spec wire_keys() :: keyword()\n");
    content.push_str("  def wire_keys, do: @wire_keys\n");

    emit_struct_codec(content, group, cx);

    content.push_str("end\n\n");
}

/// True when a field's (possibly constrained) type is the exact-decimal core type.
fn is_decimal_type(ty: &CsilTypeExpression) -> bool {
    match ty {
        CsilTypeExpression::Constrained { base_type, .. } => is_decimal_type(base_type),
        CsilTypeExpression::Builtin(name) => name == "decimal",
        _ => false,
    }
}

/// Render a field's `@default(...)` literal as an Elixir defstruct default. A decimal
/// default is built into the generated `Decimal` struct at generation time (parsing
/// the literal the way `Decimal.from_string/1` would) so the default needs no
/// compile-time call into another module.
fn default_literal(
    ty: &CsilTypeExpression,
    value: &CsilLiteralValue,
    config: &ElixirConfig,
) -> String {
    if is_decimal_type(ty)
        && let CsilLiteralValue::Text(s) = value
    {
        let (exp, mant) = parse_decimal(s);
        return format!(
            "%{}.Decimal{{exponent: {}, mantissa: {}}}",
            config.module_root,
            format_elixir_int(i128::from(exp)),
            format_elixir_int(mant)
        );
    }
    literal_to_elixir(value)
}

/// Parse a decimal string into the exact `(exponent, mantissa)` pair the wire's CBOR
/// tag-4 fraction carries, identical to the reference `CsilDecimal::from_str`: mantissa
/// is every digit run together, exponent is the negated fractional-digit count.
fn parse_decimal(s: &str) -> (i64, i128) {
    let t = s.trim();
    let (negative, rest) = match t.strip_prefix('-') {
        Some(r) => (true, r),
        None => (false, t.strip_prefix('+').unwrap_or(t)),
    };
    let (int_part, frac_part) = rest.split_once('.').unwrap_or((rest, ""));
    let digits: String = format!("{int_part}{frac_part}");
    let magnitude: i128 = digits.parse().unwrap_or(0);
    let mantissa = if negative { -magnitude } else { magnitude };
    (-(frac_part.len() as i64), mantissa)
}

// ---------------------------------------------------------------------------
// Per-type CBOR codec (codec.gen.ex + per-struct to_cbor/from_cbor)
// ---------------------------------------------------------------------------

/// The set of CSIL record (group) names — references to these get a generated
/// codec call, anything else falls back to a runtime `raise` in the codec body.
fn record_csil_names(input: &WasmGeneratorInput) -> HashSet<String> {
    input
        .csil_spec
        .rules
        .iter()
        .filter_map(|r| match &r.rule_type {
            CsilRuleType::GroupDef(_) => Some(r.name.clone()),
            CsilRuleType::TypeDef(CsilTypeExpression::Group(_)) => Some(r.name.clone()),
            _ => None,
        })
        .collect()
}

/// The transparent type aliases the codec resolves through: a `TypeDef` whose target
/// is a map / array / scalar / reference / tuple / constrained (NOT a record group or
/// a choice, which have their own handling). A field referencing one has no codec of
/// its own, so it must encode/decode as the underlying type rather than the runtime
/// `raise` a bare non-record reference would otherwise yield.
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

/// The CBOR encoding of a text key (major type 3 head + bytes); comparing these
/// byte vectors lexicographically is RFC 8949 §4.2.1 canonical key ordering,
/// computed once at generation time so a record's map is canonical without a
/// runtime sort.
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

/// One codec field: its struct atom, the verbatim CBOR wire key, its value type,
/// and whether it is optional. `key_bytes` drives the canonical sort.
struct CodecField<'a> {
    atom: String,
    wire: String,
    key_bytes: Vec<u8>,
    value_type: &'a CsilTypeExpression,
    optional: bool,
}

/// The codec fields of a record, sorted into canonical CBOR map-key order so the
/// emitted map matches the wire contract byte-for-byte without a runtime sort.
fn codec_fields(group: &CsilGroupExpression) -> Vec<CodecField<'_>> {
    let mut fields: Vec<CodecField> = group
        .entries
        .iter()
        .filter_map(|entry| {
            let atom = field_atom(entry)?;
            let wire = match entry.key.as_ref()? {
                CsilGroupKey::Bare(name) => name.clone(),
                CsilGroupKey::Literal(CsilLiteralValue::Text(name)) => name.clone(),
                _ => return None,
            };
            Some(CodecField {
                key_bytes: cbor_text_key_bytes(&wire),
                atom,
                wire,
                value_type: &entry.value_type,
                optional: is_optional(entry),
            })
        })
        .collect();
    if !group.compact {
        fields.sort_by(|a, b| a.key_bytes.cmp(&b.key_bytes));
    }
    fields
}

/// The codec context threaded through the per-field encoder/decoder: the module
/// config, the record name set, the transparent aliases, and the named choice types
/// (enums and unions) whose codecs are emitted inline. Bundled so adding a construct
/// touches one place rather than every signature.
struct Codec<'a> {
    config: &'a ElixirConfig,
    records: &'a HashSet<String>,
    aliases: &'a HashMap<String, CsilTypeExpression>,
    choices: &'a HashMap<String, Vec<CsilTypeExpression>>,
}

/// The named choice types (`Color = "a" / "b"`, `IdOrName = uint / text`) keyed by
/// name. A field referencing one gets an inline enum (bare-literal) or union
/// (tagged-sum) codec rather than the runtime `raise` a bare reference yields.
fn choice_csil_types(input: &WasmGeneratorInput) -> HashMap<String, Vec<CsilTypeExpression>> {
    input
        .csil_spec
        .rules
        .iter()
        .filter_map(|rule| match &rule.rule_type {
            CsilRuleType::TypeDef(CsilTypeExpression::Choice(variants)) => {
                Some((rule.name.clone(), variants.clone()))
            }
            _ => None,
        })
        .collect()
}

/// The CBOR wire tag atom (without the leading `:`) a literal's bare-enum wrap
/// uses. Shared by `enum_enc`/`enum_dec`'s per-kind branch and
/// `enum_wire_kinds`'s mixed-kind grouping, so both agree on what "the same
/// kind" means.
fn literal_wire_tag(kind: &CsilLiteralValue) -> &'static str {
    match kind {
        CsilLiteralValue::Integer(_) => "int",
        CsilLiteralValue::Float(_) => "float",
        CsilLiteralValue::Bool(_) => "bool",
        CsilLiteralValue::Bytes(_) => "bytes",
        _ => "text",
    }
}

/// The bare-literal encode for an enum value of the given literal kind.
fn enum_enc(kind: &CsilLiteralValue, expr: &str) -> String {
    let tag = literal_wire_tag(kind);
    format!("{{:{tag}, {expr}}}")
}

/// The bare-literal decode for an enum value of the given literal kind.
fn enum_dec(kind: &CsilLiteralValue, expr: &str, root: &str) -> String {
    let tag = literal_wire_tag(kind);
    format!("{root}.Cbor.to_{tag}({expr})")
}

/// The distinct CBOR wire kinds among `literals`, in first-declared order.
/// Length 1 means every literal shares one wire kind (the historically
/// supported, and overwhelmingly common, case); length > 1 is a genuinely
/// mixed-kind enum (`"pending" / "shipped" / 0 / 1`), which needs its own
/// runtime dispatch on both encode and decode -- see `enc_enum`/`dec_enum`.
fn enum_wire_kinds(literals: &[&CsilLiteralValue]) -> Vec<&'static str> {
    let mut kinds: Vec<&'static str> = Vec::new();
    for lit in literals {
        let tag = literal_wire_tag(lit);
        if !kinds.contains(&tag) {
            kinds.push(tag);
        }
    }
    kinds
}

/// Encode a choice classified as `ChoiceClass::Enum` by
/// `csilgen_common::classify_choice` (every arm a literal, any kind, possibly
/// mixed). Elixir models the field as the bare runtime value with no wrapper,
/// so encode must decide which CBOR wire kind to wrap it in. A uniform-kind
/// enum (all declared literals share one wire kind) blindly wraps the value in
/// that one kind -- exactly the output this generator emitted before this
/// migration, since there is nothing to branch on. A mixed-kind enum has no
/// single kind to blindly wrap into: `expr` could hold any of the declared
/// literals' runtime shapes, so each literal gets its own equality guard
/// picking its own kind's wire wrap, ending in a `raise` fallback for a value
/// that matches none of them. This is the fix for the bug where the old
/// `enum_literal_kind` derived ONE kind from `variants.first()` alone and used
/// it for every arm, silently corrupting encode of a later arm whose literal
/// was a different kind.
fn enc_enum(name: &str, literals: &[&CsilLiteralValue], expr: &str) -> Doc {
    if enum_wire_kinds(literals).len() <= 1 {
        return Doc::flat(enum_enc(literals[0], expr));
    }
    let mut clauses: Vec<(Doc, Doc)> = literals
        .iter()
        .map(|lit| {
            (
                Doc::flat(format!("{expr} === {}", literal_to_elixir(lit))),
                Doc::flat(enum_enc(lit, expr)),
            )
        })
        .collect();
    clauses.push((
        Doc::flat("true"),
        call1(
            "raise",
            format!("\"csilgen: value does not match any {name} variant\""),
        ),
    ));
    Doc::Cond { clauses }
}

/// Decode a choice classified as `ChoiceClass::Enum`. The wire form carries no
/// discriminator of its own (a bare literal value), so a uniform-kind enum (all
/// declared literals share one wire kind) reads the value at that one kind and
/// validates it is one of the declared literals -- exactly what this generator
/// emitted before this migration. A mixed-kind enum has no single kind to read
/// at: the wire value's own CBOR tag is the only thing that tells you which
/// kind it is, so decode first dispatches on that tag (`{:text, _}` /
/// `{:int, _}` / ...), then validates membership within that kind's declared
/// literals only. Either an unrecognized wire tag (no declared literal has that
/// kind at all) or a recognized tag whose value isn't one of THAT kind's
/// declared literals (e.g. `2` when only `0`/`1` are declared) raises -- the
/// full membership check across the whole mixed vocabulary the old
/// single-kind-from-`variants.first()` implementation was missing (it decoded
/// every arm through one kind's `Cbor.to_*` reader, corrupting or crashing on
/// any arm of a different kind).
fn dec_enum(name: &str, literals: &[&CsilLiteralValue], expr: &str, root: &str) -> Doc {
    let unknown_literal = || {
        Doc::flat(format!(
            "raise(\"csilgen: unknown {name} literal #{{inspect(csil_other)}}\")"
        ))
    };
    if enum_wire_kinds(literals).len() <= 1 {
        let mut clauses: Vec<(String, Doc)> = literals
            .iter()
            .map(|lit| {
                let repr = literal_to_elixir(lit);
                (repr.clone(), Doc::flat(repr))
            })
            .collect();
        clauses.push(("csil_other".to_string(), unknown_literal()));
        return Doc::Case {
            subject: enum_dec(literals[0], expr, root),
            clauses,
        };
    }
    // Group the declared literals by wire kind, preserving first-declaration
    // order both across groups and within a group, so the emitted case's
    // clause order is deterministic and traceable back to the CSIL source.
    let mut groups: Vec<(&'static str, &CsilLiteralValue, Vec<&CsilLiteralValue>)> = Vec::new();
    for &lit in literals {
        let tag = literal_wire_tag(lit);
        match groups.iter_mut().find(|(t, ..)| *t == tag) {
            Some(group) => group.2.push(lit),
            None => groups.push((tag, lit, vec![lit])),
        }
    }
    let mut outer_clauses: Vec<(String, Doc)> = groups
        .into_iter()
        .map(|(tag, rep, kind_literals)| {
            let mut inner_clauses: Vec<(String, Doc)> = kind_literals
                .iter()
                .map(|lit| {
                    let repr = literal_to_elixir(lit);
                    (repr.clone(), Doc::flat(repr))
                })
                .collect();
            inner_clauses.push(("csil_other".to_string(), unknown_literal()));
            let inner = Doc::Case {
                subject: enum_dec(rep, expr, root),
                clauses: inner_clauses,
            };
            (format!("{{:{tag}, _}}"), inner)
        })
        .collect();
    outer_clauses.push(("csil_other".to_string(), unknown_literal()));
    Doc::Case {
        subject: expr.to_string(),
        clauses: outer_clauses,
    }
}

/// A runtime guard selecting a union variant from a bare in-memory value (Elixir
/// models a union as the underlying value, not a tagged wrapper), so the encoder
/// picks the first declared variant whose guard matches the value's shape.
fn union_guard(ty: &CsilTypeExpression, expr: &str, cx: &Codec) -> Doc {
    match ty {
        CsilTypeExpression::Constrained { base_type, .. } => union_guard(base_type, expr, cx),
        // A record value is its struct, so the struct names the arm. A plain map does
        // not, which is why a map arm must not take a struct (see the `Map` guard).
        CsilTypeExpression::Reference(name) if cx.records.contains(name) => {
            call2("is_struct", expr, cx.config.module(name))
        }
        CsilTypeExpression::Reference(name) if cx.aliases.contains_key(name) => {
            union_guard(&cx.aliases[name], expr, cx)
        }
        CsilTypeExpression::Reference(name)
            if cx
                .choices
                .get(name)
                .is_some_and(|arms| csilgen_common::text_enum_members(arms).is_some()) =>
        {
            call1("is_atom", expr)
        }
        CsilTypeExpression::Builtin(name) => match name.as_str() {
            "int" | "uint" | "nint" => call1("is_integer", expr),
            "float" | "double" | "float16" | "float32" | "float64" => call1("is_float", expr),
            "timestamp" | "cddl_time" => call2("is_struct", expr, "DateTime"),
            "date" => call2("is_struct", expr, "Date"),
            "text" | "tstr" | "bytes" | "bstr" => call1("is_binary", expr),
            "bool" | "true" | "false" => call1("is_boolean", expr),
            "null" | "nil" | "undefined" => call1("is_nil", expr),
            _ => Doc::flat("true"),
        },
        CsilTypeExpression::Array { .. } => call1("is_list", expr),
        CsilTypeExpression::Map { .. } => {
            // One call instead of `is_map(x) and not is_struct(x)`: a long field name
            // then breaks the same way as every other guard call, where the `and`
            // form takes mix's operator break ladder.
            call1(format!("{}.Cbor.plain_map?", cx.config.module_root), expr)
        }
        CsilTypeExpression::Tuple(_) => call1("is_tuple", expr),
        _ => Doc::flat("true"),
    }
}

/// Whether a literal arm's runtime representation collides with a general arm's
/// guard (e.g. a `text` general arm and a `"pending"` literal both guard
/// `is_binary`): if so, the literal must be tested by value ahead of the general
/// arm in the emitted `cond`, or the general arm's blanket guard shadows it.
fn literal_shares_guard_family(lit: &CsilLiteralValue, general: &CsilTypeExpression) -> bool {
    match general {
        CsilTypeExpression::Constrained { base_type, .. } => {
            literal_shares_guard_family(lit, base_type)
        }
        CsilTypeExpression::Builtin(name) => matches!(
            (lit, name.as_str()),
            (CsilLiteralValue::Integer(_), "int" | "uint" | "nint")
                | (
                    CsilLiteralValue::Float(_),
                    "float" | "double" | "float16" | "float32" | "float64"
                )
                | (
                    CsilLiteralValue::Text(_) | CsilLiteralValue::Bytes(_),
                    "text" | "tstr" | "bytes" | "bstr"
                )
                | (CsilLiteralValue::Bool(_), "bool" | "true" | "false")
        ),
        CsilTypeExpression::Array { .. } => matches!(lit, CsilLiteralValue::Array(_)),
        _ => false,
    }
}

/// Encode a named choice: an enum as the bare literal, a union as the locked
/// `[variant_index, value]` tagged-sum CBOR array (index = 0-based declaration order).
fn enc_choice(name: &str, variants: &[CsilTypeExpression], expr: &str, cx: &Codec) -> Doc {
    if let ChoiceClass::Enum(literals) = classify_choice(variants) {
        return enc_enum(name, &literals, expr);
    }
    let mut clauses: Vec<(Doc, Doc)> = Vec::new();
    let mut emitted = vec![false; variants.len()];
    for (i, v) in variants.iter().enumerate() {
        if emitted[i] {
            continue;
        }
        if choice_arm_literal(v).is_none() {
            // A mixed union (`text / "pending" / ...`) declares its general arm
            // ahead of the literal arms that share its guard; pull any such
            // not-yet-emitted literal ahead of this general arm's own clause (in
            // its own declaration order) so it is checked by value first, instead
            // of `is_binary` (etc.) matching first and shadowing it forever.
            // `choice_arm_literal` sees through a `.default`-style control-operator
            // wrapper on the arm, same as the classification above.
            for (j, lv) in variants.iter().enumerate() {
                if emitted[j] || j == i {
                    continue;
                }
                let Some(lit) = choice_arm_literal(lv) else {
                    continue;
                };
                if !literal_shares_guard_family(lit, v) {
                    continue;
                }
                let guard = Doc::flat(format!("{expr} === {}", literal_to_elixir(lit)));
                let body = Doc::Tuple(vec![
                    Doc::flat(":array"),
                    Doc::List(vec![
                        Doc::flat(format!("{{:int, {j}}}")),
                        Doc::flat(enum_enc(lit, expr)),
                    ]),
                ]);
                clauses.push((guard, body));
                emitted[j] = true;
            }
        }
        let (guard, inner) = match choice_arm_literal(v) {
            Some(lit) => (
                Doc::flat(format!("{expr} === {}", literal_to_elixir(lit))),
                Doc::flat(enum_enc(lit, expr)),
            ),
            None => (union_guard(v, expr, cx), enc_value(v, expr, cx)),
        };
        let body = Doc::Tuple(vec![
            Doc::flat(":array"),
            Doc::List(vec![Doc::flat(format!("{{:int, {i}}}")), inner]),
        ]);
        clauses.push((guard, body));
        emitted[i] = true;
    }
    clauses.push((
        Doc::flat("true"),
        call1(
            "raise",
            format!("\"csilgen: value does not match any {name} variant\""),
        ),
    ));
    Doc::Cond { clauses }
}

/// A single-argument function call doc (`fun(arg)`). Building these as `Call`
/// rather than flat text lets a long field-access expression push the call
/// over the line width and wrap to `fun(\n  arg\n)`, matching mix — a `Flat`
/// doc has no such fallback and would just spill past the width instead.
fn call1(fun: impl Into<String>, arg: impl Into<String>) -> Doc {
    Doc::Call {
        fun: fun.into(),
        args: vec![Doc::flat(arg.into())],
        tail_fn: None,
    }
}

/// A two-argument function call doc (`fun(a, b)`), for the same reason as `call1`.
fn call2(fun: impl Into<String>, a: impl Into<String>, b: impl Into<String>) -> Doc {
    Doc::Call {
        fun: fun.into(),
        args: vec![Doc::flat(a.into()), Doc::flat(b.into())],
        tail_fn: None,
    }
}

/// A doc building the CBOR value tree for `expr` (a value of the field's
/// in-memory type). A shape the codec cannot model (a bare non-record,
/// non-choice reference) raises at runtime so the module still compiles and the
/// supported paths stay total.
/// `{:kind, expr}` as a tuple doc, so a long `expr` breaks the way mix breaks it.
fn tagged(kind: &str, expr: &str) -> Doc {
    Doc::Tuple(vec![Doc::flat(format!(":{kind}")), Doc::flat(expr)])
}

fn enc_value(ty: &CsilTypeExpression, expr: &str, cx: &Codec) -> Doc {
    match ty {
        CsilTypeExpression::Constrained { base_type, .. } => enc_value(base_type, expr, cx),
        CsilTypeExpression::Builtin(name) => match name.as_str() {
            "int" | "uint" | "nint" => tagged("int", expr),
            "float" | "double" | "float16" | "float32" | "float64" => tagged("float", expr),
            "text" | "tstr" => tagged("text", expr),
            "bytes" | "bstr" => tagged("bytes", expr),
            "bool" | "true" | "false" => tagged("bool", expr),
            "date" => call1(format!("{}.Cbor.enc_date", cx.config.module_root), expr),
            "timestamp" => call1(
                format!("{}.Cbor.enc_timestamp", cx.config.module_root),
                expr,
            ),
            "cddl_time" => call1(
                format!("{}.Cbor.enc_cddl_time", cx.config.module_root),
                expr,
            ),
            // CBOR tag 4 exact decimal fraction `[exponent, mantissa]` against the
            // generated self-contained Decimal struct.
            "decimal" => Doc::Tuple(vec![
                Doc::flat(":tag"),
                Doc::flat("4"),
                Doc::Tuple(vec![
                    Doc::flat(":array"),
                    Doc::List(vec![
                        tagged("int", &format!("{expr}.exponent")),
                        tagged("int", &format!("{expr}.mantissa")),
                    ]),
                ]),
            ]),
            // `any` rides as the codec's own value tree, so it passes through unchanged.
            "any" => Doc::flat(expr),
            "null" | "nil" | "undefined" => {
                call1(format!("{}.Cbor.enc_null", cx.config.module_root), expr)
            }
            other => enc_named(other, expr, cx),
        },
        CsilTypeExpression::Reference(name) => enc_named(name, expr, cx),
        CsilTypeExpression::Array { element_type, .. } => {
            let inner = enc_value(element_type, "csil_e", cx);
            Doc::Tuple(vec![
                Doc::flat(":array"),
                Doc::Call {
                    fun: "Enum.map".to_string(),
                    args: vec![Doc::flat(expr)],
                    tail_fn: Some(("csil_e".to_string(), Box::new(inner))),
                },
            ])
        }
        CsilTypeExpression::Map { key, value, .. } => {
            let ek = enc_value(key, "csil_k", cx);
            let ev = enc_value(value, "csil_v", cx);
            // `:dynamic_map` makes the runtime sort the entries by encoded key.
            Doc::Tuple(vec![
                Doc::flat(":dynamic_map"),
                Doc::Call {
                    fun: "Enum.map".to_string(),
                    args: vec![Doc::flat(expr)],
                    tail_fn: Some((
                        "{csil_k, csil_v}".to_string(),
                        Box::new(Doc::Tuple(vec![ek, ev])),
                    )),
                },
            ])
        }
        // A tuple is a positional CBOR array; an absent optional element is `null`
        // in place (fixed length), matching the locked wire.
        CsilTypeExpression::Tuple(group) => {
            let parts: Vec<Doc> = group
                .entries
                .iter()
                .enumerate()
                .map(|(i, e)| {
                    let elem = format!("elem({expr}, {i})");
                    let enc = enc_value(&e.value_type, &elem, cx);
                    if is_optional(e) {
                        Doc::KwCall {
                            fun: "if".to_string(),
                            head: Box::new(Doc::flat(format!("is_nil({elem})"))),
                            kwargs: vec![
                                ("do".to_string(), Doc::flat(":null")),
                                ("else".to_string(), enc),
                            ],
                        }
                    } else {
                        enc
                    }
                })
                .collect();
            Doc::Tuple(vec![Doc::flat(":array"), Doc::List(parts)])
        }
        CsilTypeExpression::Choice(variants) => enc_choice("inline", variants, expr, cx),
        _ => Doc::flat("raise(\"csilgen: no codec for this field shape\")"),
    }
}

/// Encode a reference to a named type: a record delegates to its generated
/// `to_cbor_value/1`; a named choice gets its enum/union codec; a transparent alias
/// (`StringInt64Map = {* text => int}`, `Tags = [* text]`, `Uuid = text`) encodes as
/// its underlying type. Anything else raises.
fn enc_named(name: &str, expr: &str, cx: &Codec) -> Doc {
    if cx.records.contains(name) {
        call1(format!("{}.to_cbor_value", cx.config.module(name)), expr)
    } else if let Some(variants) = cx.choices.get(name) {
        if csilgen_common::text_enum_members(variants).is_some() {
            let (kind, method) = if csilgen_common::enum_numbers(variants).is_some() {
                ("int", "to_number")
            } else {
                ("text", "to_wire")
            };
            Doc::Tuple(vec![
                Doc::flat(format!(":{kind}")),
                call1(format!("{}.{method}", cx.config.module(name)), expr),
            ])
        } else {
            enc_choice(name, variants, expr, cx)
        }
    } else if let Some(underlying) = cx.aliases.get(name) {
        enc_value(underlying, expr, cx)
    } else {
        Doc::flat(format!("raise(\"csilgen: no codec for type {name}\")"))
    }
}

/// Decode a named choice: an enum from its bare literal, a union from the locked
/// `[variant_index, value]` tagged-sum CBOR array (dispatch on the 0-based index).
fn dec_choice(name: &str, variants: &[CsilTypeExpression], expr: &str, cx: &Codec) -> Doc {
    let root = &cx.config.module_root;
    if let ChoiceClass::Enum(literals) = classify_choice(variants) {
        return dec_enum(name, &literals, expr, root);
    }
    let mut arms: Vec<(String, Doc)> = variants
        .iter()
        .enumerate()
        .map(|(i, v)| {
            let body = match choice_arm_literal(v) {
                // A literal-index payload must decode to exactly the declared
                // literal; trusting the wire and returning whatever value rode
                // along would let an encoder bug (wrong index) or a hostile
                // payload silently swap in the wrong value. `choice_arm_literal`
                // sees through a `.default`-style control-operator wrapper on the
                // arm, same as the classification above.
                Some(lit) => {
                    let repr = literal_to_elixir(lit);
                    // The message uses `bound_display`, not the raw `repr` pattern: a
                    // text literal's `repr` is itself a quoted Elixir string, and
                    // splicing quotes-within-quotes into the raise message would break
                    // the emitted source (mirrors `ordered_check`'s bound messages).
                    let display = bound_display(lit);
                    // Built as a `Call` (not `Doc::flat`) so a long variant/literal
                    // name can wrap to `raise(\n  "..."\n)` the way mix actually
                    // breaks an overlong single-string-arg call, instead of a flat
                    // doc spilling straight past the line width.
                    let message = format!(
                        "\"csilgen: {name} variant {i} expects {display}, got #{{inspect(csil_other)}}\""
                    );
                    Doc::Case {
                        subject: enum_dec(lit, "csil_inner", root),
                        clauses: vec![
                            (repr.clone(), Doc::flat(repr.clone())),
                            ("csil_other".to_string(), call1("raise", message)),
                        ],
                    }
                }
                None => dec_value(v, "csil_inner", cx),
            };
            (i.to_string(), body)
        })
        .collect();
    arms.push((
        "csil_other".to_string(),
        call1(
            "raise",
            format!("\"csilgen: unknown {name} variant index #{{csil_other}}\""),
        ),
    ));
    Doc::Case {
        subject: expr.to_string(),
        clauses: vec![(
            "{:array, [{:int, csil_idx}, csil_inner]}".to_string(),
            Doc::Case {
                subject: "csil_idx".to_string(),
                clauses: arms,
            },
        )],
    }
}

/// A doc decoding `expr` (a CBOR value tree) into the field's in-memory value.
fn dec_value(ty: &CsilTypeExpression, expr: &str, cx: &Codec) -> Doc {
    let root = &cx.config.module_root;
    match ty {
        CsilTypeExpression::Constrained { base_type, .. } => dec_value(base_type, expr, cx),
        CsilTypeExpression::Builtin(name) => match name.as_str() {
            "int" | "uint" | "nint" => call1(format!("{root}.Cbor.to_int"), expr),
            "float" | "double" | "float16" | "float32" | "float64" => {
                call1(format!("{root}.Cbor.to_float"), expr)
            }
            "text" | "tstr" => call1(format!("{root}.Cbor.to_text"), expr),
            "bytes" | "bstr" => call1(format!("{root}.Cbor.to_bytes"), expr),
            "bool" | "true" | "false" => call1(format!("{root}.Cbor.to_bool"), expr),
            "date" => call1(format!("{root}.Cbor.as_date"), expr),
            "timestamp" => call1(format!("{root}.Cbor.as_timestamp"), expr),
            "cddl_time" => call1(format!("{root}.Cbor.as_cddl_time"), expr),
            "decimal" => Doc::Case {
                subject: expr.to_string(),
                clauses: vec![(
                    "{:tag, 4, {:array, [{:int, csil_exp}, {:int, csil_mant}]}}".to_string(),
                    Doc::flat(format!(
                        "%{root}.Decimal{{exponent: csil_exp, mantissa: csil_mant}}"
                    )),
                )],
            },
            "any" => Doc::flat(expr),
            "null" | "nil" | "undefined" => call1(format!("{root}.Cbor.to_null"), expr),
            other => dec_named(other, expr, cx),
        },
        CsilTypeExpression::Reference(name) => dec_named(name, expr, cx),
        CsilTypeExpression::Array { element_type, .. } => {
            let inner = dec_value(element_type, "csil_e", cx);
            Doc::Case {
                subject: expr.to_string(),
                clauses: vec![(
                    "{:array, csil_xs}".to_string(),
                    Doc::Call {
                        fun: "Enum.map".to_string(),
                        args: vec![Doc::flat("csil_xs")],
                        tail_fn: Some(("csil_e".to_string(), Box::new(inner))),
                    },
                )],
            }
        }
        CsilTypeExpression::Map { key, value, .. } => {
            let dk = dec_value(key, "csil_k", cx);
            let dv = dec_value(value, "csil_v", cx);
            Doc::Case {
                subject: expr.to_string(),
                clauses: vec![
                    (
                        "{:map, csil_kvs}".to_string(),
                        Doc::Call {
                            fun: "Map.new".to_string(),
                            args: vec![Doc::flat("csil_kvs")],
                            tail_fn: Some((
                                "{csil_k, csil_v}".to_string(),
                                Box::new(Doc::Tuple(vec![dk, dv])),
                            )),
                        },
                    ),
                    (
                        "{:unordered_map, _}".to_string(),
                        Doc::Call {
                            fun: "raise".to_string(),
                            args: vec![
                                Doc::flat("ArgumentError"),
                                Doc::flat("\"csil cbor: map keys are not in canonical order\""),
                            ],
                            tail_fn: None,
                        },
                    ),
                ],
            }
        }
        // Positional tuple decode: bind each array element, rebuild the tuple; a `null`
        // in an optional slot becomes `nil`.
        CsilTypeExpression::Tuple(group) => {
            let binds: Vec<String> = (0..group.entries.len())
                .map(|i| format!("csil_t{i}"))
                .collect();
            let parts: Vec<Doc> = group
                .entries
                .iter()
                .enumerate()
                .map(|(i, e)| {
                    let b = format!("csil_t{i}");
                    let dec = dec_value(&e.value_type, &b, cx);
                    if is_optional(e) {
                        Doc::Case {
                            subject: b,
                            clauses: vec![
                                (":null".to_string(), Doc::flat("nil")),
                                ("_".to_string(), dec),
                            ],
                        }
                    } else {
                        dec
                    }
                })
                .collect();
            Doc::Case {
                subject: expr.to_string(),
                clauses: vec![(
                    format!("{{:array, [{}]}}", binds.join(", ")),
                    Doc::Tuple(parts),
                )],
            }
        }
        CsilTypeExpression::Choice(variants) => dec_choice("inline", variants, expr, cx),
        _ => Doc::flat("raise(\"csilgen: no codec for this field shape\")"),
    }
}

/// Decode a reference to a named type: a record delegates to its generated
/// `from_cbor_value/1`; a named choice gets its enum/union codec; a transparent alias
/// decodes as its underlying type. Anything else raises.
fn dec_named(name: &str, expr: &str, cx: &Codec) -> Doc {
    if cx.records.contains(name) {
        call1(format!("{}.from_cbor_value", cx.config.module(name)), expr)
    } else if let Some(variants) = cx.choices.get(name) {
        if csilgen_common::text_enum_members(variants).is_some() {
            let (kind, method) = if csilgen_common::enum_numbers(variants).is_some() {
                ("to_int", "from_number")
            } else {
                ("to_text", "from_wire")
            };
            Doc::Call {
                fun: format!("{}.{method}", cx.config.module(name)),
                args: vec![call1(
                    format!("{}.Cbor.{kind}", cx.config.module_root),
                    expr,
                )],
                tail_fn: None,
            }
        } else {
            dec_choice(name, variants, expr, cx)
        }
    } else if let Some(underlying) = cx.aliases.get(name) {
        dec_value(underlying, expr, cx)
    } else {
        Doc::flat(format!("raise(\"csilgen: no codec for type {name}\")"))
    }
}

/// Emit the per-struct codec surface inside a record's module: `to_cbor_value/1`
/// and `from_cbor_value/1` over the shared CBOR value tree, plus the
/// `to_cbor/1`/`from_cbor/1` byte wrappers the typed client calls.
fn emit_struct_codec(content: &mut String, group: &CsilGroupExpression, cx: &Codec) {
    let root = &cx.config.module_root;
    let fields = codec_fields(group);

    content.push_str("\n  @doc \"Builds the canonical CBOR value tree for this struct.\"\n");
    content.push_str(&format!(
        "  @spec to_cbor_value(t()) :: {root}.Cbor.value()\n"
    ));
    // A fieldless record never reads the struct, so bind it underscored to stay clean.
    let value_binding = if fields.is_empty() { "_v" } else { "v" };
    content.push_str(&format!(
        "  def to_cbor_value(%__MODULE__{{}} = {value_binding}) do\n"
    ));
    if group.compact {
        let mut slots = Vec::new();
        let mut keys = Vec::new();
        for field in &fields {
            let read = format!("v.{}", field.atom);
            let value = enc_value(field.value_type, &read, cx);
            slots.push(if field.optional {
                Doc::KwCall {
                    fun: "if".into(),
                    head: Box::new(Doc::flat(format!("is_nil({read})"))),
                    kwargs: vec![("do".into(), Doc::flat(":null")), ("else".into(), value)],
                }
            } else {
                value
            });
            keys.push(format!("{{:text, \"{}\"}}", field.wire));
        }
        let len = slots.len();
        let array = Doc::Tuple(vec![Doc::flat(":array"), Doc::List(slots)]);
        content.push_str(&format!("    {}\n  end\n\n  def from_cbor_value({{:array, slots}}) when length(slots) == {len} do\n    csil_fields = Map.new(Enum.zip([{}], slots))\n",array.render(4,0),keys.join(", ")));
        emit_from_cbor_fields(content, &fields, cx, true);
        content.push_str("    }\n  end\n");
    } else {
        content.push_str("    {:map,\n     Enum.reject(\n");
        if fields.is_empty() {
            // Mix collapses an empty list literal onto one line rather than breaking
            // an empty `[\n]` pair.
            content.push_str("       [],\n");
        } else {
            content.push_str("       [\n");
            for (i, f) in fields.iter().enumerate() {
                let access = format!("v.{}", f.atom);
                let enc = enc_value(f.value_type, &access, cx);
                let key = Doc::flat(format!("{{:text, \"{}\"}}", f.wire));
                let entry = if f.optional {
                    // An absent optional is omitted from the map, never present-with-null.
                    Doc::KwCall {
                        fun: "if".to_string(),
                        head: Box::new(Doc::flat(format!("is_nil({access})"))),
                        kwargs: vec![
                            ("do".to_string(), Doc::flat("nil")),
                            ("else".to_string(), Doc::Tuple(vec![key, enc])),
                        ],
                    }
                } else {
                    Doc::Tuple(vec![key, enc])
                };
                let last = i + 1 == fields.len();
                content.push_str(&indent(9));
                content.push_str(&entry.render(9, usize::from(!last)));
                if !last {
                    content.push(',');
                }
                content.push('\n');
            }
            content.push_str("       ],\n");
        }
        content.push_str("       &is_nil/1\n     )}\n  end\n");

        content.push_str("\n  @doc \"Reconstructs this struct from a decoded CBOR value tree.\"\n");
        content.push_str("  @spec from_cbor_value(term()) :: t()\n");
        // A fieldless record never reads the decoded pairs, so bind them underscored.
        // A record takes its fields in any order, so a map that is not in canonical
        // order is still a record; the decoder has already refused a repeated key.
        content.push_str(
        "  def from_cbor_value({:unordered_map, csil_kvs}), do: from_cbor_value({:map, csil_kvs})\n\n",
    );
        if fields.is_empty() {
            content.push_str("  def from_cbor_value({:map, _csil_kvs}) do\n");
            content.push_str("    %__MODULE__{}\n  end\n");
        } else {
            content.push_str("  def from_cbor_value({:map, csil_kvs}) do\n");
            // The struct literal below always spans multiple lines, and mix separates a
            // multi-line block expression from its neighbor with one blank line.
            content.push_str("    csil_fields = Map.new(csil_kvs)\n");
            emit_from_cbor_fields(content, &fields, cx, false);
            content.push_str("    }\n  end\n");
        }
    }
    content.push_str("\n  @doc \"Encodes this struct to canonical CBOR bytes.\"\n");
    content.push_str("  @spec to_cbor(t()) :: binary()\n");
    content.push_str(&format!(
        "  def to_cbor(v), do: {root}.Cbor.encode(to_cbor_value(v))\n"
    ));

    content.push_str("\n  @doc \"Decodes canonical CBOR bytes into this struct.\"\n");
    content.push_str("  @spec from_cbor(binary()) :: t()\n");
    content.push_str(&format!(
        "  def from_cbor(bytes), do: from_cbor_value({root}.Cbor.decode(bytes))\n"
    ));
}

/// Emit the `field: <decoder>` body of a record's `from_cbor_value/1`. An optional
/// field decodes inside a `case` whose present-arm binds the decoded value; when that
/// field's type has no real decoder (a non-record reference falls back to a `raise`),
/// the bound value is never read, so the binding is underscored to stay warning-clean.
fn emit_from_cbor_fields(
    content: &mut String,
    fields: &[CodecField<'_>],
    cx: &Codec,
    compact: bool,
) {
    let field_doc = |f: &CodecField<'_>, fetched: &str| {
        if f.optional {
            let dec = dec_value(f.value_type, "csil_v", cx);
            let bind = if dec.mentions("csil_v") {
                "csil_v"
            } else {
                "_csil_v"
            };
            Doc::Case {
                subject: fetched.to_string(),
                clauses: vec![
                    (
                        if compact { ":null" } else { "nil" }.to_string(),
                        Doc::flat("nil"),
                    ),
                    (bind.to_string(), dec),
                ],
            }
        } else {
            dec_value(f.value_type, fetched, cx)
        }
    };
    let mut bindings: Vec<String> = Vec::new();
    let mut body = String::new();
    for (i, f) in fields.iter().enumerate() {
        let last = i + 1 == fields.len();
        let head = format!("{}: ", f.atom);
        let fun = if f.optional { "Map.get" } else { "Map.fetch!" };
        let key = format!("{{:text, \"{}\"}}", f.wire);
        let fetch = format!("{fun}(csil_fields, {key})");
        let mut rendered = render_binding(6, &head, &field_doc(f, &fetch), usize::from(!last));
        // The lookup is one flat token to the field decoders, so when it pushes a line
        // past the width, it moves to a binding of its own, where it can break.
        if rendered.lines().any(|line| line.len() > exfmt::MAX_WIDTH) {
            let var = format!("csil_f{i}");
            let lookup = Doc::Call {
                fun: fun.to_string(),
                args: vec![Doc::flat("csil_fields"), Doc::flat(key)],
                tail_fn: None,
            };
            bindings.push(render_binding(4, &format!("{var} = "), &lookup, 0));
            rendered = render_binding(6, &head, &field_doc(f, &var), usize::from(!last));
        }
        body.push_str(&rendered);
        if !last {
            body.push(',');
        }
        body.push('\n');
    }
    // Mix sets a multi-line statement apart from its neighbors with a blank line.
    let mut prev_multi = false;
    for binding in &bindings {
        let multi = binding.contains('\n');
        if multi || prev_multi {
            content.push('\n');
        }
        content.push_str(binding);
        content.push('\n');
        prev_multi = multi;
    }
    content.push_str("\n    %__MODULE__{\n");
    content.push_str(&body);
}

/// Build `codec.gen.ex`: the shared self-contained canonical-CBOR value codec the
/// per-struct `to_cbor`/`from_cbor` build on. `None` when the spec declares no
/// record types (nothing references the codec).
fn generate_codec(input: &WasmGeneratorInput, config: &ElixirConfig) -> Option<String> {
    if !codec_emitted(input) {
        return None;
    }
    let mut content = String::new();
    content.push_str(GEN_HEADER);
    content.push_str(&format!("defmodule {}.Cbor do\n", config.module_root));
    content.push_str(CODEC_RUNTIME_ELIXIR);
    let records = record_csil_names(input);
    let aliases = codec_aliases(input);
    let choices = choice_csil_types(input);
    let cx = Codec {
        config,
        records: &records,
        aliases: &aliases,
        choices: &choices,
    };
    let mut resolve = String::new();
    for (service, op, arms) in input.csil_spec.rpc_operations() {
        let stem = snake_case(&format!("{service}_{}", op.name));
        let encode_fn = format!("encode_{stem}_reply");
        // The wire carries the declared service name, not the renamed rule.
        let wire_service = format!("{:?}", input.csil_spec.declared_name(service));
        let method = format!("{:?}", op.name);
        let success = input
            .csil_spec
            .declared_name(arms[0].rpc_variant_name().unwrap());
        content.push_str(&encode_reply_clause(
            &encode_fn,
            "{:ok, value}",
            success,
            enc_value(&arms[0], "value", &cx),
        ));
        let head = |variant: &str, payload: &str| {
            def_head(
                2,
                "def",
                "resolve_rpc_reply",
                &[
                    wire_service.clone(),
                    method.clone(),
                    variant.to_string(),
                    payload.to_string(),
                ],
            )
        };
        resolve.push_str(&format!(
            "\n{}\n    payload\n  end\n",
            head(&format!("{success:?}"), "payload")
        ));
        for arm in &arms[1..] {
            let variant = arm.rpc_variant_name().unwrap();
            let wire = input.csil_spec.declared_name(variant);
            let tag = snake_case(variant);
            let pattern = if arms.len() == 2 {
                "{:error, value}".to_string()
            } else {
                format!("{{:error, {{:{tag}, value}}}}")
            };
            content.push_str(&encode_reply_clause(
                &encode_fn,
                &pattern,
                wire,
                enc_value(arm, "value", &cx),
            ));
            let dec = dec_value(arm, "decode(payload)", &cx);
            let binding = render_binding(4, "value = ", &dec, 0);
            let gap = if binding.contains('\n') { "\n" } else { "" };
            let exception = format!("{}Refusal", config.module(variant));
            resolve.push_str(&format!(
                "\n{}\n{binding}\n{gap}{}\n  end\n",
                head(&format!("{wire:?}"), "payload"),
                render_no_paren_call(4, &format!("raise {exception}"), "value: value")
            ));
        }
        resolve.push_str(&format!(
            "\n{}\n    raise ArgumentError, \"invalid reply variant: #{{inspect(variant)}}\"\n  end\n",
            head("variant", "_payload")
        ));
    }
    content.push_str(&resolve);
    content.push_str("\n  def resolve_rpc_reply(_service, _op, _variant, payload), do: payload\n");
    content.push_str("end\n");
    let root = &config.module_root;
    for (exception, wire) in refusal_exceptions(&input.csil_spec).into_iter().rev() {
        let fields = [":value".to_string(), format!("message: {wire:?}")];
        content.insert_str(
            GEN_HEADER.len(),
            &format!(
                "defmodule {root}.{exception} do\n{}\nend\n\n",
                attr_list(2, "defexception ", &fields)
            ),
        );
    }
    // The exact-decimal core type rides on a self-contained struct (Elixir has no
    // stdlib decimal); emit it only when the spec actually uses `decimal`.
    if spec_uses_decimal(input) {
        content.push('\n');
        content.push_str(&format!("defmodule {}.Decimal do\n", config.module_root));
        content.push_str(DECIMAL_MODULE_ELIXIR);
        content.push_str("end\n");
    }
    Some(content)
}

/// Whether `codec.gen.ex` (the `<root>.Cbor` module) is part of the output.
/// A named union counts, because its module calls the codec (`emit_union_codec`).
fn codec_emitted(input: &WasmGeneratorInput) -> bool {
    !record_csil_names(input).is_empty()
        || input.csil_spec.rpc_operations().next().is_some()
        || choice_csil_types(input)
            .values()
            .any(|arms| has_union_codec(arms))
}

/// Whether a named choice is a union (tagged sum) rather than an enum, so its module
/// carries a codec of its own.
fn has_union_codec(arms: &[CsilTypeExpression]) -> bool {
    matches!(classify_choice(arms), ChoiceClass::Union(_))
}

/// The `@type t` members of a type alias: one per distinct arm for a choice.
fn type_members(type_expr: &CsilTypeExpression, config: &ElixirConfig) -> Vec<String> {
    let CsilTypeExpression::Choice(choices) = type_expr else {
        return vec![map_type(type_expr, config)];
    };
    let mut seen = Vec::new();
    for c in choices {
        let mapped = map_type(c, config);
        if !seen.contains(&mapped) {
            seen.push(mapped);
        }
    }
    seen
}

/// The codec surface of a named union's module, the same four functions a record
/// module has, so a union can be a top-level payload (an op boundary, a peer test)
/// and not only a field.
fn emit_union_codec(content: &mut String, name: &str, arms: &[CsilTypeExpression], cx: &Codec) {
    let root = &cx.config.module_root;
    content.push_str("\n  @doc \"Builds the canonical CBOR value tree for this union.\"\n");
    content.push_str(&format!(
        "  @spec to_cbor_value(t()) :: {root}.Cbor.value()\n"
    ));
    content.push_str("  def to_cbor_value(v) do\n    ");
    content.push_str(&enc_choice(name, arms, "v", cx).render(4, 0));
    content.push_str("\n  end\n");
    content.push_str("\n  @doc \"Reconstructs this union from a decoded CBOR value tree.\"\n");
    content.push_str("  @spec from_cbor_value(term()) :: t()\n");
    content.push_str("  def from_cbor_value(csil_value) do\n    ");
    content.push_str(&dec_choice(name, arms, "csil_value", cx).render(4, 0));
    content.push_str("\n  end\n");
    content.push_str("\n  @doc \"Encodes this union to canonical CBOR bytes.\"\n");
    content.push_str("  @spec to_cbor(t()) :: binary()\n");
    content.push_str(&format!(
        "  def to_cbor(v), do: {root}.Cbor.encode(to_cbor_value(v))\n"
    ));
    content.push_str("\n  @doc \"Decodes canonical CBOR bytes into this union.\"\n");
    content.push_str("  @spec from_cbor(binary()) :: t()\n");
    content.push_str(&format!(
        "  def from_cbor(bytes), do: from_cbor_value({root}.Cbor.decode(bytes))\n"
    ));
}

/// One `encode_<op>_reply/1` clause: the reply variant and the encoded payload.
fn encode_reply_clause(fun: &str, pattern: &str, variant: &str, value: Doc) -> String {
    let reply = Doc::Tuple(vec![
        Doc::flat(format!("{variant:?}")),
        Doc::Call {
            fun: "encode".to_string(),
            args: vec![value],
            tail_fn: None,
        },
    ]);
    format!(
        "\n{}\n    {}\n  end\n",
        def_head(2, "def", fun, &[pattern.to_string()]),
        reply.render(4, 0)
    )
}

/// Whether any record field is the exact-decimal core type (directly, or nested in an
/// array/map/tuple/constrained), so the generated `Decimal` struct is emitted only
/// when something needs it.
fn spec_uses_decimal(input: &WasmGeneratorInput) -> bool {
    fn ty_uses_decimal(ty: &CsilTypeExpression) -> bool {
        match ty {
            CsilTypeExpression::Builtin(name) => name == "decimal",
            CsilTypeExpression::Constrained { base_type, .. } => ty_uses_decimal(base_type),
            CsilTypeExpression::Array { element_type, .. } => ty_uses_decimal(element_type),
            CsilTypeExpression::Map { key, value, .. } => {
                ty_uses_decimal(key) || ty_uses_decimal(value)
            }
            CsilTypeExpression::Tuple(group) | CsilTypeExpression::Group(group) => {
                group.entries.iter().any(|e| ty_uses_decimal(&e.value_type))
            }
            CsilTypeExpression::Choice(variants) => variants.iter().any(ty_uses_decimal),
            _ => false,
        }
    }
    input
        .csil_spec
        .rules
        .iter()
        .any(|rule| match &rule.rule_type {
            CsilRuleType::GroupDef(group) => {
                group.entries.iter().any(|e| ty_uses_decimal(&e.value_type))
            }
            CsilRuleType::TypeDef(ty) => ty_uses_decimal(ty),
            _ => false,
        })
}

// ---------------------------------------------------------------------------
// Clients
// ---------------------------------------------------------------------------

/// The transport seam every generated client delegates to. Defined once at the top
/// of the client file: a `@behaviour` plus a dispatch helper. The transport is an
/// opaque host-owned struct whose module implements `call/4` — the generator never
/// owns the wire. `has_reply` adds `call_reply/4` only when an operation has more
/// than one reply arm, so a spec without one keeps the one-callback seam.
fn client_prelude(config: &ElixirConfig, has_reply: bool) -> String {
    let root = &config.module_root;
    let mut out = String::new();
    out.push_str(&format!("defmodule {root}.Transport do\n"));
    out.push_str(
        "  @moduledoc \"\"\"\n  Caller-supplied byte carrier. The host implements this behaviour for its\n  carrier (CBOR over HTTP/WebSocket/etc.): `call/4` takes the already-encoded\n  request bytes and returns the response bytes. The generated client owns\n  (de)serialization via the codec; the carrier only moves bytes.\n  \"\"\"\n\n",
    );
    out.push_str("  @type t :: struct()\n\n");
    out.push_str(
        "  @callback call(t(), service :: String.t(), method :: String.t(), req :: binary()) ::\n              binary()\n\n",
    );
    out.push_str("  @doc \"Dispatches to the transport struct's implementing module.\"\n");
    out.push_str("  @spec call(t(), String.t(), String.t(), binary()) :: binary()\n");
    out.push_str("  def call(%mod{} = transport, service, method, req) do\n");
    out.push_str("    mod.call(transport, service, method, req)\n");
    out.push_str("  end\n");
    if has_reply {
        out.push_str(
            "\n  @doc \"\"\"\n  Performs a call for an operation with more than one reply arm and returns\n  `{variant, payload}`; `variant` is `nil` when the reply carries none.\n  \"\"\"\n  @callback call_reply(t(), service :: String.t(), method :: String.t(), req :: binary()) ::\n              {String.t() | nil, binary()}\n\n",
        );
        out.push_str(
            "  @doc \"Dispatches a multi-arm call to the transport struct's implementing module.\"\n",
        );
        out.push_str(
            "  @spec call_reply(t(), String.t(), String.t(), binary()) :: {String.t() | nil, binary()}\n",
        );
        out.push_str("  def call_reply(%mod{} = transport, service, method, req) do\n");
        out.push_str("    mod.call_reply(transport, service, method, req)\n");
        out.push_str("  end\n");
    }
    out.push_str("end\n\n");
    out
}

fn generate_clients(input: &WasmGeneratorInput, config: &ElixirConfig) -> Option<String> {
    let mut content = String::new();
    content.push_str(GEN_HEADER);
    content.push_str(&client_prelude(
        config,
        input.csil_spec.rpc_operations().next().is_some(),
    ));

    let records = record_csil_names(input);
    let aliases = codec_aliases(input);
    let choices = choice_csil_types(input);
    let cx = Codec {
        config,
        records: &records,
        aliases: &aliases,
        choices: &choices,
    };
    let mut emitted = false;
    for rule in &input.csil_spec.rules {
        if let CsilRuleType::ServiceDef(service) = &rule.rule_type {
            emit_client_module(&mut content, &rule.name, service, &cx, &input.csil_spec);
            emitted = true;
        }
    }
    if emitted { Some(content) } else { None }
}

/// Whether a type is a reference to a record the codec can (de)serialize, so a
/// typed client method can call the generated `to_cbor`/`from_cbor` directly.
fn is_record_ref(ty: &CsilTypeExpression, records: &HashSet<String>) -> bool {
    matches!(ty, CsilTypeExpression::Reference(name) if records.contains(name))
}

/// Whether a boundary is a named type whose module has `to_cbor`/`from_cbor`: a
/// record, or a named union (`emit_union_codec`).
fn module_codec_ref(ty: &CsilTypeExpression, cx: &Codec) -> bool {
    match ty {
        CsilTypeExpression::Reference(name) => {
            cx.records.contains(name)
                || cx
                    .choices
                    .get(name)
                    .is_some_and(|arms| has_union_codec(arms))
        }
        _ => false,
    }
}

/// Whether `enc_value`/`dec_value` model an op-boundary type faithfully, so a per-op
/// codec helper is correct rather than silently lossy. Records, scalars, transparent
/// aliases, named choices (enums and unions), inline enums, arrays, maps, and tuples
/// all resolve to real codec expressions. An inline multi-variant non-literal choice
/// carries no wire discriminator the bare in-memory value can recover, and an unmodeled
/// reference has no codec, so those two keep the skip-with-note path the client falls
/// back to.
fn op_boundary_expressible(
    ty: &CsilTypeExpression,
    records: &HashSet<String>,
    aliases: &HashMap<String, CsilTypeExpression>,
    choices: &HashMap<String, Vec<CsilTypeExpression>>,
) -> bool {
    match ty {
        CsilTypeExpression::Constrained { base_type, .. } => {
            op_boundary_expressible(base_type, records, aliases, choices)
        }
        CsilTypeExpression::Builtin(_) => true,
        CsilTypeExpression::Reference(name) => {
            records.contains(name) || aliases.contains_key(name) || choices.contains_key(name)
        }
        CsilTypeExpression::Array { element_type, .. } => {
            op_boundary_expressible(element_type, records, aliases, choices)
        }
        CsilTypeExpression::Map { key, value, .. } => {
            op_boundary_expressible(key, records, aliases, choices)
                && op_boundary_expressible(value, records, aliases, choices)
        }
        CsilTypeExpression::Tuple(_) => true,
        CsilTypeExpression::Choice(variants) => all_literal(variants),
        _ => false,
    }
}

/// The bare CSIL name of a record reference. Only called after `is_record_ref`
/// confirmed the type is one, so the fallback is never reached.
fn ref_name(ty: &CsilTypeExpression) -> String {
    match ty {
        CsilTypeExpression::Reference(name) => name.clone(),
        _ => String::new(),
    }
}

fn rpc_error_type(op: &CsilServiceOperation, config: &ElixirConfig) -> String {
    match op.rpc_reply_arms() {
        Some([_, error]) => map_type(error, config),
        Some(arms) => arms[1..]
            .iter()
            .map(|arm| {
                let tag = snake_case(arm.rpc_variant_name().unwrap());
                format!("{{:{tag}, {}}}", map_type(arm, config))
            })
            .collect::<Vec<_>>()
            .join(" | "),
        None => format!("{}.ServiceError.t()", config.module_root),
    }
}

fn emit_client_module(
    content: &mut String,
    name: &str,
    service: &CsilServiceDefinition,
    cx: &Codec,
    spec: &csilgen_common::CsilSpecSerialized,
) {
    let config = cx.config;
    let records = cx.records;
    let base = service_base(spec, name);
    let module = format!("{}.{base}Client", config.module_root);
    let root = &config.module_root;
    // Canonical wire strings carry the CSIL service/op names verbatim
    // (docs/csil-rpc-transport.md §1.1) — no case transform may leak onto the wire.
    let wire_service = spec.declared_name(name);
    // The shared `<root>.Cbor` module the per-op helpers call is only emitted when the
    // spec declares records; without it a non-record boundary has no (de)serializer.
    let has_codec = !records.is_empty()
        || cx.choices.values().any(|arms| has_union_codec(arms))
        || service
            .operations
            .iter()
            .any(|op| op.rpc_reply_arms().is_some());

    content.push_str(&format!("defmodule {module} do\n"));
    content.push_str(&format!(
        "  @moduledoc \"Typed client for the {name} service. The client owns (de)serialization via the codec; the transport only moves bytes.\"\n\n"
    ));
    content.push_str("  @enforce_keys [:transport]\n");
    content.push_str("  defstruct [:transport]\n");
    content.push_str(&format!(
        "  @type t :: %__MODULE__{{transport: {root}.Transport.t()}}\n\n"
    ));
    content.push_str(&format!("  @spec new({root}.Transport.t()) :: t()\n"));
    content.push_str("  def new(transport), do: %__MODULE__{transport: transport}\n");

    // Per-op private (de)serializers for non-record boundaries, accumulated and emitted
    // after the public methods so they live in the same module the methods call.
    let mut helpers = String::new();
    for op in &service.operations {
        // Only unary request/response ops belong on the RPC client; channel ops
        // ride the router/encoder surface emitted by the server target.
        if !matches!(op.direction, CsilServiceDirection::Unidirectional) {
            content.push_str(&format!(
                "\n  # channel operation {} is not part of the RPC client\n",
                op.name
            ));
            continue;
        }
        let success = success_type(op.success_output(), spec);
        let null_input = is_null_input(&op.input_type);
        let req_ok =
            null_input || op_boundary_expressible(&op.input_type, records, cx.aliases, cx.choices);
        let resp_ok = op_boundary_expressible(&success, records, cx.aliases, cx.choices);
        // A non-record boundary rides the `<root>.Cbor` module via a per-op helper, which
        // only exists when the spec declares records. Only a genuinely inexpressible
        // boundary (an inline multi-variant choice with no wire discriminator, or an
        // unmodeled reference) — or any non-record boundary in a spec with no codec — is
        // skipped now; every other op gets a method.
        let needs_codec = (!null_input && !module_codec_ref(&op.input_type, cx))
            || !module_codec_ref(&success, cx);
        if !req_ok || !resp_ok || (needs_codec && !has_codec) {
            content.push_str(&format!(
                "\n  # operation {} has a payload csilgen can't (de)serialize; handle it manually\n",
                op.name
            ));
            continue;
        }
        let func = snake_case(&op.name);
        let wire_method = &op.name;
        // A record success reuses its module's `from_cbor`; any other shape gets a per-op
        // decoder built from the same value builders the record codec uses.
        let (out_ty, decode_resp) = if module_codec_ref(&success, cx) {
            let resp_mod = config.module(&ref_name(&success));
            (
                format!("{resp_mod}.t()"),
                call1(format!("{resp_mod}.from_cbor"), "resp"),
            )
        } else {
            let dec = dec_value(&success, "csil_root", cx);
            let body = indent(4) + &dec.render(4, 0);
            // A multi-line decode expression gets the blank line mix inserts between
            // it and the preceding single-line binding.
            let gap = if body.contains('\n') { "\n" } else { "" };
            helpers.push_str(&format!(
                "\n  defp decode_{func}_response(csil_bytes) do\n    csil_root = {root}.Cbor.decode(csil_bytes)\n{gap}{body}\n  end\n"
            ));
            (
                map_type(&success, config),
                call1(format!("decode_{func}_response"), "resp"),
            )
        };
        content.push('\n');
        let (spec_args, head_line, encode_req) = if null_input {
            (
                vec!["t()".to_string()],
                def_head(
                    2,
                    "def",
                    &func,
                    &["%__MODULE__{transport: transport}".to_string()],
                ),
                Doc::flat("<<>>"),
            )
        } else {
            // A record request reuses its module's `to_cbor`; any other shape gets a
            // per-op encoder over the shared value builders.
            let (in_ty, encode_req) = if module_codec_ref(&op.input_type, cx) {
                let req_mod = config.module(&ref_name(&op.input_type));
                (
                    format!("{req_mod}.t()"),
                    call1(format!("{req_mod}.to_cbor"), "req"),
                )
            } else {
                let enc = Doc::Call {
                    fun: format!("{root}.Cbor.encode"),
                    args: vec![enc_value(&op.input_type, "req", cx)],
                    tail_fn: None,
                };
                helpers.push_str(&format!(
                    "\n  defp encode_{func}_request(req) do\n{}{}\n  end\n",
                    indent(4),
                    enc.render(4, 0)
                ));
                (
                    map_type(&op.input_type, config),
                    call1(format!("encode_{func}_request"), "req"),
                )
            };
            (
                vec!["t()".to_string(), in_ty],
                def_head(
                    2,
                    "def",
                    &func,
                    &[
                        "%__MODULE__{transport: transport}".to_string(),
                        "req".to_string(),
                    ],
                ),
                encode_req,
            )
        };
        content.push_str(&attr_spec(2, "@spec", &func, &spec_args, &[out_ty]));
        content.push('\n');
        content.push_str(&head_line);
        content.push('\n');
        let service_lit = || Doc::flat(format!("\"{wire_service}\""));
        let method_lit = || Doc::flat(format!("\"{wire_method}\""));
        // A multi-arm reply needs its variant to pick the arm, which `call/4`'s bare
        // bytes cannot carry, so those operations go through `call_reply/4`.
        let (fun, head) = if op.rpc_reply_arms().is_some() {
            ("call_reply", "{variant, payload} = ")
        } else {
            ("call", "resp = ")
        };
        let call = Doc::Call {
            fun: format!("{root}.Transport.{fun}"),
            args: vec![
                Doc::flat("transport"),
                service_lit(),
                method_lit(),
                encode_req,
            ],
            tail_fn: None,
        };
        let mut statements = vec![render_binding(4, head, &call, 0)];
        if op.rpc_reply_arms().is_some() {
            let resolve = Doc::Call {
                fun: format!("{root}.Cbor.resolve_rpc_reply"),
                args: vec![
                    service_lit(),
                    method_lit(),
                    Doc::flat("variant"),
                    Doc::flat("payload"),
                ],
                tail_fn: None,
            };
            statements.push(render_binding(4, "resp = ", &resolve, 0));
        }
        statements.push(format!("    {}", decode_resp.render(4, 0)));
        // Mix separates a multi-line expression from the next statement with a blank.
        for (i, statement) in statements.iter().enumerate() {
            let multi = statement.contains('\n')
                || statements
                    .get(i + 1)
                    .is_some_and(|next| next.contains('\n'));
            content.push_str(statement);
            content.push('\n');
            if multi && i + 1 < statements.len() {
                content.push('\n');
            }
        }
        content.push_str("  end\n");
    }
    content.push_str(&helpers);
    content.push_str("end\n\n");
}

// ---------------------------------------------------------------------------
// Servers (handler behaviours + routers + encoders)
// ---------------------------------------------------------------------------

/// The codec seam routers/encoders use; emitted once when any channel op exists.
fn server_prelude(
    config: &ElixirConfig,
    has_channel: bool,
    spec_defines_service_error: bool,
) -> String {
    let root = &config.module_root;
    let mut out = String::new();
    if !spec_defines_service_error {
        out.push_str(&format!("defmodule {root}.ServiceError do\n"));
        out.push_str("  @moduledoc \"Transport-level error raised by routers and handlers.\"\n");
        out.push_str("  @enforce_keys [:code, :message]\n");
        out.push_str("  defstruct [:code, :message]\n");
        out.push_str("  @type t :: %__MODULE__{code: integer(), message: String.t()}\nend\n\n");
    }

    if has_channel {
        out.push_str(&format!("defmodule {root}.Codec do\n"));
        out.push_str(
            "  @moduledoc \"\"\"\n  Caller-supplied (de)serialization for channel messages. The generator is\n  codec-agnostic; the host wires this to CBOR, JSON, or anything else.\n  \"\"\"\n\n",
        );
        out.push_str("  @type t :: module()\n\n");
        out.push_str("  @callback encode(value :: term()) :: binary()\n");
        out.push_str("  @callback decode(data :: binary(), type :: module()) :: term()\nend\n\n");
    }
    out
}

fn generate_servers(input: &WasmGeneratorInput, config: &ElixirConfig) -> Option<String> {
    let has_channel = input.csil_spec.rules.iter().any(|r| match &r.rule_type {
        CsilRuleType::ServiceDef(def) => service_has_channel_ops(def),
        _ => false,
    });

    // A spec that declares its own `ServiceError` record already emits that module
    // (with a codec) in types.gen.ex; emitting the framework's plain twin here would
    // redefine the module and drop the codec. Defer to the spec's when present.
    let spec_defines_service_error =
        record_csil_names(input).contains("ServiceError")
            || input.csil_spec.rules.iter().any(|r| {
                r.name == "ServiceError" && matches!(r.rule_type, CsilRuleType::TypeDef(_))
            });

    let mut content = String::new();
    content.push_str(GEN_HEADER);
    content.push_str(&server_prelude(
        config,
        has_channel,
        spec_defines_service_error,
    ));

    let mut emitted = false;
    for rule in &input.csil_spec.rules {
        if let CsilRuleType::ServiceDef(service) = &rule.rule_type {
            emit_server_module(&mut content, &rule.name, service, config, &input.csil_spec);
            emitted = true;
        }
    }
    if emitted { Some(content) } else { None }
}

fn emit_server_module(
    content: &mut String,
    name: &str,
    service: &CsilServiceDefinition,
    config: &ElixirConfig,
    spec: &csilgen_common::CsilSpecSerialized,
) {
    let base = service_base(spec, name);
    let module = format!("{}.{base}Server", config.module_root);

    content.push_str(&format!("defmodule {module} do\n"));
    content.push_str(&format!(
        "  @moduledoc \"Server handler behaviour + routers for the {name} service.\"\n\n"
    ));

    // The `@wire-id` ordinals, exposed so a host can reference them rather than
    // hardcoding. Purely additive: emitted only when present.
    if let Some(service_id) = service.wire_id {
        content.push_str(&format!(
            "  @doc \"The @wire-id service ordinal (transport compact profiles).\"\n  def wire_id, do: {service_id}\n\n"
        ));
        // A single `@doc` for the whole `wire_id/1` function — Elixir attaches it to
        // the first clause, and a per-clause `@doc` warns about redefining it.
        if service.operations.iter().any(|op| op.wire_id.is_some()) {
            content
                .push_str("  @doc \"The @wire-id ordinal for an operation, by its name atom.\"\n");
        }
        for op in &service.operations {
            if let Some(op_id) = op.wire_id {
                content.push_str(&format!(
                    "  def wire_id(:{}), do: {op_id}\n",
                    snake_case(&op.name)
                ));
            }
        }
        content.push('\n');
    }

    // Handler behaviour: unidirectional ops return Output; bidirectional inbound is
    // fire-and-forget (`:ok`). Reverse ops have no server inbound here.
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

    for op in &inbound {
        let func = snake_case(&op.name);
        let ctx = "ctx :: map()".to_string();
        match op.direction {
            CsilServiceDirection::Unidirectional => {
                let out_ty = map_type(&success_type(op.success_output(), spec), config);
                let errors = rpc_error_type(op, config);
                let ret = vec![
                    format!("{{:ok, {out_ty}}}"),
                    format!("{{:error, {errors}}}"),
                ];
                let args = if is_null_input(&op.input_type) {
                    vec![ctx]
                } else {
                    let in_ty = map_type(&op.input_type, config);
                    vec![format!("req :: {in_ty}"), ctx]
                };
                content.push_str(&attr_spec(2, "@callback", &func, &args, &ret));
                content.push('\n');
            }
            CsilServiceDirection::Bidirectional | CsilServiceDirection::OneWay => {
                let args = if is_null_input(&op.input_type) {
                    vec![ctx]
                } else {
                    let in_ty = map_type(&op.input_type, config);
                    vec![format!("msg :: {in_ty}"), ctx]
                };
                content.push_str(&attr_spec(
                    2,
                    "@callback",
                    &func,
                    &args,
                    &[":ok".to_string()],
                ));
                content.push('\n');
            }
            CsilServiceDirection::Reverse => {}
        }
    }
    if !inbound.is_empty() {
        content.push('\n');
    }

    if service_has_channel_ops(service) {
        emit_channel_router(content, name, service, config, false);
        if service.wire_id.is_some() {
            emit_channel_router(content, name, service, config, true);
        }
        emit_channel_encoders(content, service, config);
    }

    content.push_str("end\n\n");
}

/// Emit the verbose (`route/4`) or compact (`route_compact/4`) channel dispatcher.
/// Verbose matches on the wire method name; compact on the `@wire-id` ordinal.
fn emit_channel_router(
    content: &mut String,
    name: &str,
    service: &CsilServiceDefinition,
    config: &ElixirConfig,
    compact: bool,
) {
    let root = &config.module_root;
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
    let fn_name = if compact { "route_compact" } else { "route" };
    let key_param = if compact { "op" } else { "method" };
    let key_ty = if compact {
        "non_neg_integer()"
    } else {
        "String.t()"
    };

    if compact {
        content.push_str(&format!(
            "  @doc \"Compact-profile router for {name}: dispatch one inbound frame by @wire-id ordinal.\"\n"
        ));
    } else {
        content.push_str(&format!(
            "  @doc \"Verbose-profile router for {name}: dispatch one inbound frame by wire method name.\"\n"
        ));
    }
    content.push_str(&attr_spec(
        2,
        "@spec",
        fn_name,
        &[
            "module()".to_string(),
            format!("{root}.Codec.t()"),
            key_ty.to_string(),
            "binary()".to_string(),
            "map()".to_string(),
        ],
        &[
            ":ok".to_string(),
            format!("{{:error, {root}.ServiceError.t()}}"),
        ],
    ));
    content.push('\n');

    // Each bidirectional op gets its own function head; the catch-all reports an
    // unknown channel as a transport error.
    let mut defs: Vec<String> = Vec::new();
    for op in &bidi {
        let func = snake_case(&op.name);
        let head = if compact {
            // The all-or-nothing wire-id rule means a bidi op here always has one.
            match op.wire_id {
                Some(id) => id.to_string(),
                None => continue,
            }
        } else {
            format!("\"{}\"", op.name)
        };
        if is_null_input(&op.input_type) {
            defs.push(render_def_kw(
                2,
                &format!("def {fn_name}(handler, _codec, {head} = _{key_param}, _data, ctx)"),
                &Doc::flat(format!("handler.{func}(ctx)")),
            ));
        } else {
            let in_mod = type_module(&op.input_type, config);
            let mut body =
                format!("  def {fn_name}(handler, codec, {head} = _{key_param}, data, ctx) do\n");
            // The codec's decode/2 takes the target *module* (a runtime value), not the
            // `.t()` typespec — passing `Mod.t()` would call an undefined `t/0`.
            let assign = render_binding(
                4,
                "msg = ",
                &Doc::Call {
                    fun: "codec.decode".to_string(),
                    args: vec![Doc::flat("data"), Doc::flat(in_mod)],
                    tail_fn: None,
                },
                0,
            );
            let gap = if assign.contains('\n') { "\n" } else { "" };
            body.push_str(&format!("{assign}\n{gap}    handler.{func}(msg, ctx)\n"));
            body.push_str("  end");
            defs.push(body);
        }
    }
    defs.push(render_def_kw(
        2,
        &format!("def {fn_name}(_handler, _codec, {key_param}, _data, _ctx)"),
        &Doc::Tuple(vec![
            Doc::flat(":error"),
            Doc::flat(format!(
                "%{root}.ServiceError{{code: 2, message: \"unknown channel #{{inspect({key_param})}}\"}}"
            )),
        ]),
    ));
    // Mix separates def clauses with a blank line whenever either neighbor spans
    // multiple lines; adjacent one-liner clauses stay packed.
    let mut prev_multi = false;
    for (i, def) in defs.iter().enumerate() {
        let multi = def.contains('\n');
        if i > 0 && (prev_multi || multi) {
            content.push('\n');
        }
        content.push_str(def);
        content.push('\n');
        prev_multi = multi;
    }
    content.push('\n');
}

/// Outbound encoders for `<->` and `<-` ops: the server pushes Output to a peer.
fn emit_channel_encoders(
    content: &mut String,
    service: &CsilServiceDefinition,
    config: &ElixirConfig,
) {
    let root = &config.module_root;
    for op in &service.operations {
        if !matches!(
            op.direction,
            CsilServiceDirection::Bidirectional | CsilServiceDirection::Reverse
        ) {
            continue;
        }
        let func = format!("encode_{}", snake_case(&op.name));
        let out_ty = map_type(&op.output_type, config);
        let wire = &op.name;
        content.push_str(&format!(
            "  @doc \"Encode a `{wire}` message the server pushes to a peer; returns {{method, bytes}}.\"\n"
        ));
        content.push_str(&attr_spec(
            2,
            "@spec",
            &func,
            &[format!("{root}.Codec.t()"), out_ty],
            &["{String.t(), binary()}".to_string()],
        ));
        content.push('\n');
        content.push_str(&render_def_kw(
            2,
            &format!("def {func}(codec, msg)"),
            &Doc::Tuple(vec![
                Doc::flat(format!("\"{wire}\"")),
                Doc::flat("codec.encode(msg)"),
            ]),
        ));
        content.push_str("\n\n");
    }
}

// ---------------------------------------------------------------------------
// Validation
// ---------------------------------------------------------------------------

/// Emit a `<Root>.Validation` module with one `validate_<type>/1` per struct that
/// carries at least one runtime check. Each returns `:ok | {:error, message}`,
/// short-circuiting on the first failure with `with`.
fn generate_validation(input: &WasmGeneratorInput, config: &ElixirConfig) -> Option<String> {
    let mut body = String::new();

    for rule in &input.csil_spec.rules {
        let group = match &rule.rule_type {
            CsilRuleType::GroupDef(group) => Some(group),
            CsilRuleType::TypeDef(CsilTypeExpression::Group(group)) => Some(group),
            _ => None,
        };
        let Some(group) = group else { continue };
        if !group.entries.iter().any(entry_has_check) {
            continue;
        }

        let module = config.module(&rule.name);
        let func = format!("validate_{}", snake_case(&rule.name));
        body.push_str(&attr_spec(
            2,
            "@spec",
            &func,
            &[format!("{module}.t()")],
            &[":ok".to_string(), "{:error, String.t()}".to_string()],
        ));
        body.push('\n');
        body.push_str(&def_head(2, "def", &func, &[format!("%{module}{{}} = v")]));
        body.push('\n');

        let mut checks: Vec<Doc> = Vec::new();
        for entry in &group.entries {
            let Some(atom) = field_atom(entry) else {
                continue;
            };
            let optional = is_optional(entry);
            // Length/size checks must call the right BIF for the field's runtime shape:
            // `length/1` raises on a binary or map, so text uses `String.length`, bytes
            // `byte_size`, and maps `map_size` — only lists use `length`.
            let size_fn = collection_size_fn(&entry.value_type);
            // A decimal field's ordered bounds compare exact decimal values, never the
            // Elixir term order of the wrapping struct, so the check must route through
            // the generated `Decimal` comparison.
            let decimal = is_decimal_type(&entry.value_type);
            for meta in &entry.metadata {
                if let CsilFieldMetadata::Constraint(c) = meta {
                    emit_metadata_check(&mut checks, &atom, optional, size_fn, decimal, c);
                }
            }
            if let CsilTypeExpression::Constrained { constraints, .. } = &entry.value_type {
                for op in constraints {
                    if matches!(&entry.value_type, CsilTypeExpression::Constrained {base_type, ..}
                        if matches!(base_type.as_ref(), CsilTypeExpression::Builtin(n) if n == "date"))
                        && let Some((cmp, bound)) = op.text_comparison()
                    {
                        checks.push(guard_clause(
                            &atom,
                            optional,
                            Doc::flat(format!("Date.to_iso8601(v.{atom}) {cmp} {bound:?}")),
                            &format!("field '{atom}' must be {cmp} {bound}"),
                        ));
                        continue;
                    }
                    emit_control_check(&mut checks, &atom, optional, size_fn, decimal, op);
                }
            }
        }

        if checks.is_empty() {
            body.push_str("    :ok\n");
        } else {
            for (i, doc) in checks.iter().enumerate() {
                let last = i + 1 == checks.len();
                // The last clause is followed by ` do` (3 bytes); earlier ones by `,`.
                let trailing = if last { 3 } else { 1 };
                let mut line = render_binding(9, ":ok <- ", doc, trailing);
                if i == 0 {
                    line.replace_range(0..9, "    with ");
                }
                body.push_str(&line);
                body.push_str(if last { " do\n" } else { ",\n" });
            }
            body.push_str("      :ok\n    end\n");
        }
        body.push_str("  end\n\n");
    }

    if body.is_empty() {
        return None;
    }

    let mut content = String::new();
    content.push_str(GEN_HEADER);
    content.push_str(&format!("defmodule {}.Validation do\n", config.module_root));
    content.push_str("  @moduledoc \"Generated validators from CSIL constraints.\"\n\n");
    // Decimal bounds reference the generated Decimal module through an alias so the
    // comparison conditions stay short enough for mix's simple keyword-wrap forms.
    if body.contains("Decimal.compare(") {
        content.push_str(&format!("  alias {}.Decimal\n\n", config.module_root));
    }
    content.push_str(&body);
    content.push_str("end\n");
    Some(content)
}

/// A `with`-clause that holds when the field passes; the `else` of the surrounding
/// `with` is implicit (the failing `{:error, _}` short-circuits out). Optional
/// fields skip the check when nil. `cond` renders through the `Doc` engine (not
/// as a spliced-in string) so a condition too long to fit — a regex pattern,
/// say — keeps breaking through `Doc::Call`/`Doc::Or` instead of overflowing:
/// mix does not stop wrapping just because it has reached a guard's leaf.
fn guard_clause(atom: &str, optional: bool, cond: Doc, message: &str) -> Doc {
    let access = format!("v.{atom}");
    let head = if optional {
        // `or` binds looser than every comparison/call `cond` is built from
        // here, so mix never parenthesizes it — `Doc::Or` reproduces that
        // (and mix's break-after-`or` ladder) directly, with no paren logic
        // needed.
        Doc::Or(
            Box::new(Doc::flat(format!("is_nil({access})"))),
            Box::new(cond),
        )
    } else {
        cond
    };
    Doc::KwCall {
        fun: "if".to_string(),
        head: Box::new(head),
        kwargs: vec![
            ("do".to_string(), Doc::flat(":ok")),
            (
                "else".to_string(),
                // A `Tuple`, not a flat string: a long message (an author-supplied
                // regex pattern quoted back into the error text) needs the same
                // break-the-second-element room mix gives any other 2-tuple.
                Doc::Tuple(vec![
                    Doc::flat(":error"),
                    Doc::flat(format!("\"{message}\"")),
                ]),
            ),
        ],
    }
}

/// Display a comparison bound without surrounding quotes so a text bound (a decimal
/// literal like `"0.0"`) cannot break the emitted Elixir message string literal.
/// This lands inside a string, not as a real Elixir literal, so — unlike
/// `literal_to_elixir` — it never gets mix's underscore-grouping treatment.
fn bound_display(v: &CsilLiteralValue) -> String {
    match v {
        CsilLiteralValue::Text(s) => escape_msg(s),
        CsilLiteralValue::Integer(i) => i.to_string(),
        other => literal_to_elixir(other),
    }
}

/// A `must be {desc} {bound}` ordered comparison check. A decimal field compares exact
/// decimal values via the generated `Decimal` codec (through the module alias the
/// validation module declares); everything else uses the native Elixir comparison.
fn ordered_check(
    checks: &mut Vec<Doc>,
    atom: &str,
    optional: bool,
    decimal: bool,
    ex_op: &str,
    desc: &str,
    v: &CsilLiteralValue,
) {
    let access = format!("v.{atom}");
    let cond = if decimal {
        let bound = format!("Decimal.from_string({})", literal_to_elixir(v));
        let cmp = format!("Decimal.compare({access}, {bound})");
        match ex_op {
            ">=" => format!("{cmp} != :lt"),
            "<=" => format!("{cmp} != :gt"),
            ">" => format!("{cmp} == :gt"),
            "<" => format!("{cmp} == :lt"),
            "==" => format!("{cmp} == :eq"),
            _ => format!("{cmp} != :eq"),
        }
    } else {
        format!("{access} {ex_op} {}", literal_to_elixir(v))
    };
    checks.push(guard_clause(
        atom,
        optional,
        Doc::flat(cond),
        &format!("field '{atom}' must be {desc} {}", bound_display(v)),
    ));
}

fn emit_metadata_check(
    checks: &mut Vec<Doc>,
    atom: &str,
    optional: bool,
    size_fn: &str,
    decimal: bool,
    c: &CsilValidationConstraint,
) {
    let access = format!("v.{atom}");
    match c {
        CsilValidationConstraint::MinLength(n) => checks.push(guard_clause(
            atom,
            optional,
            Doc::flat(format!(
                "{size_fn}({access}) >= {}",
                format_elixir_int(i128::from(*n))
            )),
            &format!("field '{atom}' must have at least {n} characters"),
        )),
        CsilValidationConstraint::MaxLength(n) => checks.push(guard_clause(
            atom,
            optional,
            Doc::flat(format!(
                "{size_fn}({access}) <= {}",
                format_elixir_int(i128::from(*n))
            )),
            &format!("field '{atom}' must have at most {n} characters"),
        )),
        CsilValidationConstraint::MinItems(n) => checks.push(guard_clause(
            atom,
            optional,
            Doc::flat(format!(
                "{size_fn}({access}) >= {}",
                format_elixir_int(i128::from(*n))
            )),
            &format!("field '{atom}' must have at least {n} items"),
        )),
        CsilValidationConstraint::MaxItems(n) => checks.push(guard_clause(
            atom,
            optional,
            Doc::flat(format!(
                "{size_fn}({access}) <= {}",
                format_elixir_int(i128::from(*n))
            )),
            &format!("field '{atom}' must have at most {n} items"),
        )),
        CsilValidationConstraint::MinValue(v) => {
            ordered_check(checks, atom, optional, decimal, ">=", "at least", v)
        }
        CsilValidationConstraint::MaxValue(v) => {
            ordered_check(checks, atom, optional, decimal, "<=", "at most", v)
        }
        CsilValidationConstraint::Custom { name, value } => {
            if name == "regex"
                && let CsilLiteralValue::Text(pattern) = value
            {
                checks.push(guard_clause(
                    atom,
                    optional,
                    regex_match_doc(pattern, &access),
                    &format!(
                        "field '{atom}' must match pattern '{}'",
                        escape_msg(pattern)
                    ),
                ));
            }
        }
    }
}

/// `Regex.match?(~r/pattern/, expr)` as a call doc, not a spliced-in string —
/// a long pattern (from an author-supplied regex) needs to be able to break
/// its own arguments onto separate lines like any other over-width call.
fn regex_match_doc(pattern: &str, expr: &str) -> Doc {
    Doc::Call {
        fun: "Regex.match?".to_string(),
        args: vec![Doc::flat(format!("~r/{pattern}/")), Doc::flat(expr)],
        tail_fn: None,
    }
}

fn emit_control_check(
    checks: &mut Vec<Doc>,
    atom: &str,
    optional: bool,
    size_fn: &str,
    decimal: bool,
    op: &CsilControlOperator,
) {
    let access = format!("v.{atom}");
    let ordered = |checks: &mut Vec<Doc>, ex_op: &str, desc: &str, v: &CsilLiteralValue| {
        ordered_check(checks, atom, optional, decimal, ex_op, desc, v);
    };
    match op {
        CsilControlOperator::GreaterEqual(v) => ordered(checks, ">=", "at least", v),
        CsilControlOperator::LessEqual(v) => ordered(checks, "<=", "at most", v),
        CsilControlOperator::GreaterThan(v) => ordered(checks, ">", "greater than", v),
        CsilControlOperator::LessThan(v) => ordered(checks, "<", "less than", v),
        CsilControlOperator::Equal(v) => ordered(checks, "==", "equal to", v),
        CsilControlOperator::NotEqual(v) => ordered(checks, "!=", "not equal to", v),
        CsilControlOperator::Size(size) => emit_size_check(checks, atom, optional, size_fn, size),
        CsilControlOperator::Regex(pattern) => checks.push(guard_clause(
            atom,
            optional,
            regex_match_doc(pattern, &access),
            &format!(
                "field '{atom}' must match pattern '{}'",
                escape_msg(pattern)
            ),
        )),
        // .default is applied by the constructor; the encoding-only operators carry
        // no runtime check.
        _ => {}
    }
}

fn emit_size_check(
    checks: &mut Vec<Doc>,
    atom: &str,
    optional: bool,
    size_fn: &str,
    size: &CsilSizeConstraint,
) {
    let access = format!("v.{atom}");
    let mut one = |ex_op: &str, n: u64, word: &str| {
        checks.push(guard_clause(
            atom,
            optional,
            Doc::flat(format!(
                "{size_fn}({access}) {ex_op} {}",
                format_elixir_int(i128::from(n))
            )),
            &format!("field '{atom}' must have {word} {n} elements"),
        ));
    };
    match size {
        CsilSizeConstraint::Exact(n) => one("==", *n, "exactly"),
        CsilSizeConstraint::Min(n) => one(">=", *n, "at least"),
        CsilSizeConstraint::Max(n) => one("<=", *n, "at most"),
        CsilSizeConstraint::Range { min, max } => {
            one(">=", *min, "at least");
            one("<=", *max, "at most");
        }
    }
}

/// The Elixir size BIF appropriate to a field's runtime shape. `length/1` only
/// accepts lists (it raises on a binary or map), so a `.size`/`@max-length` check
/// must dispatch on the type: text → `String.length`, bytes → `byte_size`, map →
/// `map_size`, list → `length`. Defaults to `String.length` since a bare scalar
/// constraint is overwhelmingly a text length.
fn collection_size_fn(type_expr: &CsilTypeExpression) -> &'static str {
    match type_expr {
        CsilTypeExpression::Constrained { base_type, .. } => collection_size_fn(base_type),
        CsilTypeExpression::Array { .. } => "length",
        CsilTypeExpression::Map { .. } => "map_size",
        CsilTypeExpression::Tuple(_) => "tuple_size",
        CsilTypeExpression::Builtin(name) => match name.as_str() {
            "bytes" | "bstr" => "byte_size",
            _ => "String.length",
        },
        _ => "String.length",
    }
}

fn entry_has_check(entry: &CsilGroupEntry) -> bool {
    let meta = entry.metadata.iter().any(|m| match m {
        CsilFieldMetadata::Constraint(CsilValidationConstraint::Custom { name, .. }) => {
            name == "regex"
        }
        CsilFieldMetadata::Constraint(_) => true,
        _ => false,
    });
    let op = match &entry.value_type {
        CsilTypeExpression::Constrained { constraints, .. } => constraints.iter().any(|op| {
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
        }),
        _ => false,
    };
    meta || op
}

// ---------------------------------------------------------------------------
// Constructors
// ---------------------------------------------------------------------------

/// Emit a `<Root>.Constructors` module with a `new_<type>/0` per struct that has at
/// least one defaulted field, building the struct with those defaults applied.
fn generate_constructors(input: &WasmGeneratorInput, config: &ElixirConfig) -> Option<String> {
    let mut body = String::new();

    for rule in &input.csil_spec.rules {
        let group = match &rule.rule_type {
            CsilRuleType::GroupDef(group) => Some(group),
            CsilRuleType::TypeDef(CsilTypeExpression::Group(group)) => Some(group),
            _ => None,
        };
        let Some(group) = group else { continue };

        let defaults: Vec<(String, &CsilLiteralValue)> = group
            .entries
            .iter()
            .filter_map(|e| {
                let atom = field_atom(e)?;
                let value = entry_default_value(e)?;
                Some((atom, value))
            })
            .collect();
        if defaults.is_empty() {
            continue;
        }

        let module = config.module(&rule.name);
        let func = format!("new_{}", snake_case(&rule.name));
        body.push_str(&format!("  @spec {func}() :: {module}.t()\n"));
        body.push_str(&format!("  def {func}() do\n"));
        body.push_str(&format!("    %{module}{{\n"));
        for (i, (atom, value)) in defaults.iter().enumerate() {
            let comma = if i + 1 < defaults.len() { "," } else { "" };
            body.push_str(&format!(
                "      {atom}: {}{comma}\n",
                literal_to_elixir(value)
            ));
        }
        body.push_str("    }\n  end\n\n");
    }

    if body.is_empty() {
        return None;
    }

    let mut content = String::new();
    content.push_str(GEN_HEADER);
    content.push_str(&format!(
        "defmodule {}.Constructors do\n",
        config.module_root
    ));
    content.push_str("  @moduledoc \"Constructors applying CSIL default values.\"\n\n");
    content.push_str(&body);
    content.push_str("end\n");
    Some(content)
}

// ---------------------------------------------------------------------------
// Type mapping + helpers
// ---------------------------------------------------------------------------

fn map_type(type_expr: &CsilTypeExpression, config: &ElixirConfig) -> String {
    match type_expr {
        CsilTypeExpression::Builtin(name) => map_builtin(name, config),
        CsilTypeExpression::Reference(name) => format!("{}.t()", config.module(name)),
        CsilTypeExpression::Array { element_type, .. } => {
            format!("[{}]", map_type(element_type, config))
        }
        CsilTypeExpression::Map { key, value, .. } => {
            format!(
                "%{{optional({}) => {}}}",
                map_type(key, config),
                map_type(value, config)
            )
        }
        CsilTypeExpression::Tuple(group) => {
            if group.entries.is_empty() {
                return "tuple()".to_string();
            }
            let parts: Vec<String> = group
                .entries
                .iter()
                .map(|e| {
                    let t = map_type(&e.value_type, config);
                    if is_optional(e) {
                        format!("{t} | nil")
                    } else {
                        t
                    }
                })
                .collect();
            format!("{{{}}}", parts.join(", "))
        }
        CsilTypeExpression::Choice(choices) => {
            // A choice over text/int literals (e.g. `text / "a" / "b"`) collapses to a
            // repeated `String.t() | String.t()`; dedup so the spec reads as one type.
            let mut seen = Vec::new();
            for c in choices {
                let mapped = map_type(c, config);
                if !seen.contains(&mapped) {
                    seen.push(mapped);
                }
            }
            seen.join(" | ")
        }
        CsilTypeExpression::Constrained { base_type, .. } => map_type(base_type, config),
        CsilTypeExpression::Group(_) => "map()".to_string(),
        CsilTypeExpression::Literal(lit) => match lit {
            CsilLiteralValue::Integer(_) => "integer()".to_string(),
            CsilLiteralValue::Float(_) => "float()".to_string(),
            CsilLiteralValue::Text(_) => "String.t()".to_string(),
            CsilLiteralValue::Bytes(_) => "binary()".to_string(),
            CsilLiteralValue::Bool(_) => "boolean()".to_string(),
            CsilLiteralValue::Null => "nil".to_string(),
            CsilLiteralValue::Array(_) => "list()".to_string(),
        },
        _ => "term()".to_string(),
    }
}

/// The runtime module reference for a message type (no `.t()` suffix) — what a
/// codec's `decode/2` is handed. Channel inputs are always named message types, so
/// the common case is a reference; anything else falls back to stripping `.t()`.
fn type_module(type_expr: &CsilTypeExpression, config: &ElixirConfig) -> String {
    match type_expr {
        CsilTypeExpression::Reference(name) => config.module(name),
        other => {
            let mapped = map_type(other, config);
            mapped
                .strip_suffix(".t()")
                .map(str::to_string)
                .unwrap_or(mapped)
        }
    }
}

fn map_builtin(name: &str, config: &ElixirConfig) -> String {
    match name {
        "int" | "uint" | "nint" => "integer()".to_string(),
        "float" | "double" | "float16" | "float32" | "float64" => "float()".to_string(),
        // `tstr`/`bstr` are the CDDL spellings of `text`/`bytes`.
        "text" | "tstr" => "String.t()".to_string(),
        "bytes" | "bstr" => "binary()".to_string(),
        "bool" | "true" | "false" => "boolean()".to_string(),
        "date" => "Date.t()".to_string(),
        // CBOR tag 0 RFC3339 UTC instant.
        "timestamp" => "DateTime.t()".to_string(),
        // CBOR tag 1 epoch seconds: the same in-memory type as `timestamp`.
        "cddl_time" => "DateTime.t()".to_string(),
        // CBOR tag 4 exact decimal. Elixir has no stdlib decimal; the value rides as
        // a host-supplied struct under the transport's Decimal namespace.
        "decimal" => format!("{}.Decimal.t()", config.module_root),
        "null" | "nil" | "undefined" => "nil".to_string(),
        "any" => "term()".to_string(),
        // An unknown name is treated as a reference to a generated type.
        other => format!("{}.t()", config.module(other)),
    }
}

/// The snake_case struct-field atom for an entry, or None for non-named keys.
fn field_atom(entry: &CsilGroupEntry) -> Option<String> {
    match entry.key.as_ref()? {
        CsilGroupKey::Bare(name) => Some(snake_case(name)),
        CsilGroupKey::Literal(CsilLiteralValue::Text(name)) => Some(snake_case(name)),
        _ => None,
    }
}

/// The verbatim CBOR wire key for an entry (never case-transformed — the wire
/// contract keys by the CSIL field name as written).
fn wire_key(entry: &CsilGroupEntry) -> String {
    match entry.key.as_ref() {
        Some(CsilGroupKey::Bare(name)) => name.clone(),
        Some(CsilGroupKey::Literal(CsilLiteralValue::Text(name))) => name.clone(),
        _ => "field".to_string(),
    }
}

fn is_optional(entry: &CsilGroupEntry) -> bool {
    matches!(entry.occurrence, Some(CsilOccurrence::Optional))
}

fn is_null_input(type_expr: &CsilTypeExpression) -> bool {
    matches!(type_expr, CsilTypeExpression::Builtin(name) if name == "null" || name == "nil")
}

fn visibility(metadata: &[CsilFieldMetadata]) -> CsilFieldVisibility {
    for m in metadata {
        if let CsilFieldMetadata::Visibility(v) = m {
            return v.clone();
        }
    }
    CsilFieldVisibility::Bidirectional
}

/// The default literal for a field, honoring both the `@default(...)` annotation
/// and the `.default(...)` control operator (annotation wins if both present).
fn entry_default_value(entry: &CsilGroupEntry) -> Option<&CsilLiteralValue> {
    for m in &entry.metadata {
        if let CsilFieldMetadata::Constraint(CsilValidationConstraint::Custom { name, value }) = m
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
/// `ServiceError` member of a `Res / ServiceError` union — that half is the error
/// channel of the `{:ok, _} | {:error, _}` return, not part of the typed response.
/// The member is found by its declared name because `reserved_type_name` can rename
/// the spec's own `ServiceError` out of the framework's way; any other renamed rule
/// keeps its own declared name and stays in the union.
fn success_type(
    type_expr: &CsilTypeExpression,
    spec: &csilgen_common::CsilSpecSerialized,
) -> CsilTypeExpression {
    if let CsilTypeExpression::Choice(choices) = type_expr {
        let kept: Vec<CsilTypeExpression> = choices
            .iter()
            .filter(|c| {
                !matches!(c, CsilTypeExpression::Reference(n) if spec.declared_name(n) == "ServiceError")
            })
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

/// The module base of one service; see `service_bases`. Wire strings carry the
/// declared CSIL service name instead (docs/csil-rpc-transport.md section 1.1).
fn service_base(spec: &csilgen_common::CsilSpecSerialized, name: &str) -> String {
    service_bases(spec)
        .remove(name)
        .unwrap_or_else(|| pascal_case(name))
}

fn pascal_case(s: &str) -> String {
    s.split(['_', '-'])
        .map(|word| {
            let mut chars = word.chars();
            match chars.next() {
                None => String::new(),
                Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
            }
        })
        .collect()
}

fn snake_case(s: &str) -> String {
    // CSIL identifiers are already snake_case fields / kebab-case operations; map
    // both to snake_case Elixir atoms/functions. Insert `_` only between a
    // lower/digit→upper boundary so an already-snake name is unchanged.
    let mut out = String::new();
    let mut prev_lower_or_digit = false;
    for ch in s.chars() {
        if ch == '-' || ch == ' ' {
            out.push('_');
            prev_lower_or_digit = false;
        } else if ch.is_uppercase() {
            if prev_lower_or_digit {
                out.push('_');
            }
            out.extend(ch.to_lowercase());
            prev_lower_or_digit = false;
        } else {
            out.push(ch);
            prev_lower_or_digit = ch.is_lowercase() || ch.is_ascii_digit();
        }
    }
    out
}

fn literal_to_elixir(value: &CsilLiteralValue) -> String {
    match value {
        CsilLiteralValue::Integer(i) => format_elixir_int(i128::from(*i)),
        CsilLiteralValue::Float(f) => f.to_string(),
        CsilLiteralValue::Text(s) => format!("\"{}\"", escape_msg(s)),
        CsilLiteralValue::Bool(b) => b.to_string(),
        CsilLiteralValue::Null => "nil".to_string(),
        CsilLiteralValue::Bytes(_) => "<<>>".to_string(),
        CsilLiteralValue::Array(elements) => {
            let parts: Vec<String> = elements.iter().map(literal_to_elixir).collect();
            format!("[{}]", parts.join(", "))
        }
    }
}

/// Render an integer literal the way mix normalizes one: digits grouped in
/// 3s from the right with `_`, once the magnitude reaches 6 digits (mix
/// leaves anything shorter, e.g. `99999`, alone). Takes `i128` so it covers
/// both a plain `int` bound and a decimal literal's arbitrary-precision
/// mantissa.
fn format_elixir_int(i: i128) -> String {
    let sign = if i < 0 { "-" } else { "" };
    let digits = i.unsigned_abs().to_string();
    if digits.len() < 6 {
        return format!("{sign}{digits}");
    }
    let mut grouped = String::with_capacity(digits.len() + digits.len() / 3);
    for (n, c) in digits.chars().rev().enumerate() {
        if n > 0 && n % 3 == 0 {
            grouped.push('_');
        }
        grouped.push(c);
    }
    format!("{sign}{}", grouped.chars().rev().collect::<String>())
}

/// Escape a string for safe inclusion in an Elixir double-quoted literal.
fn escape_msg(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '#' => out.push_str("\\#"), // neutralize `#{}` interpolation
            _ => out.push(c),
        }
    }
    out
}

/// The self-contained canonical-CBOR value codec injected as the body of the
/// generated `<Root>.Cbor` module. Its value tree carries the bool/float/null items
/// a payload may hold and keeps text distinct from bytes (both are Elixir binaries),
/// so the generated output round-trips without any third-party CBOR dependency.
const CODEC_RUNTIME_ELIXIR: &str = r#"  @moduledoc """
  Self-contained canonical-CBOR value codec. The value tree carries text vs bytes
  explicitly (both are Elixir binaries), so a record's fields encode to the exact
  wire bytes the CSIL contract requires with no third-party dependency.
  """

  import Bitwise

  @type value ::
          {:int, integer()}
          | {:float, float()}
          | {:bool, boolean()}
          | :null
          | {:text, binary()}
          | {:bytes, binary()}
          | {:array, [value()]}
          | {:map, [{value(), value()}]}
          | {:dynamic_map, [{value(), value()}]}
          | {:unordered_map, [{value(), value()}]}
          | {:tag, non_neg_integer(), value()}

  @doc "Encodes a CBOR value tree to canonical bytes."
  @spec encode(value()) :: binary()
  def encode(value), do: IO.iodata_to_binary(enc(value))

  defp enc({:int, n}) when n >= 0, do: head(0, n)
  defp enc({:int, n}), do: head(1, -n - 1)
  defp enc({:bool, false}), do: <<0xF4>>
  defp enc({:bool, true}), do: <<0xF5>>
  defp enc(:null), do: <<0xF6>>
  defp enc({:float, f}), do: <<0xFB, f::float-size(64)>>
  defp enc({:text, s}), do: [head(3, byte_size(s)), s]
  defp enc({:bytes, b}), do: [head(2, byte_size(b)), b]
  defp enc({:array, xs}), do: [head(4, length(xs)) | Enum.map(xs, &enc/1)]

  defp enc({:map, kvs}),
    do: [head(5, length(kvs)) | Enum.map(kvs, fn {k, v} -> [enc(k), enc(v)] end)]

  # A decoded map that is not in canonical order goes back out as it came in.
  defp enc({:unordered_map, kvs}), do: enc({:map, kvs})

  # A dynamic map sorts by the bytes of each encoded key (RFC 8949 section 4.2.1).
  # Binary term order is bytewise with a shorter prefix first, so it is that order.
  defp enc({:dynamic_map, kvs}) do
    entries =
      kvs
      |> Enum.map(fn {k, v} -> {IO.iodata_to_binary(enc(k)), enc(v)} end)
      |> Enum.sort_by(&elem(&1, 0))

    [head(5, length(entries)) | Enum.map(entries, fn {k, v} -> [k, v] end)]
  end

  defp enc({:tag, t, v}), do: [head(6, t), enc(v)]

  # Shortest-length argument head per RFC 8949 §3 (the canonical encoding).
  defp head(major, n) do
    mt = bsl(major, 5)

    cond do
      n < 24 -> <<bor(mt, n)>>
      n < 0x100 -> <<bor(mt, 24), n::size(8)>>
      n < 0x10000 -> <<bor(mt, 25), n::size(16)>>
      n < 0x100000000 -> <<bor(mt, 26), n::size(32)>>
      true -> <<bor(mt, 27), n::size(64)>>
    end
  end

  @doc "Decodes canonical CBOR bytes into a value tree."
  @spec decode(binary()) :: value()
  def decode(bin) do
    {value, rest} = dec(bin, 0)
    if rest != <<>>, do: raise("csilgen: trailing bytes after CBOR value")
    value
  end

  defp dec(_, depth) when depth > 64, do: raise("csilgen: nesting limit exceeded")
  defp dec(<<7::size(3), 20::size(5), rest::binary>>, _depth), do: {{:bool, false}, rest}
  defp dec(<<7::size(3), 21::size(5), rest::binary>>, _depth), do: {{:bool, true}, rest}

  defp dec(<<7::size(3), low::size(5), rest::binary>>, _depth) when low in [22, 23],
    do: {:null, rest}

  defp dec(<<7::size(3), 25::size(5), f::float-size(16), rest::binary>>, _depth),
    do: {{:float, f}, rest}

  defp dec(<<7::size(3), 26::size(5), f::float-size(32), rest::binary>>, _depth),
    do: {{:float, f}, rest}

  defp dec(<<7::size(3), 27::size(5), f::float-size(64), rest::binary>>, _depth),
    do: {{:float, f}, rest}

  # A float pattern does not match NaN or an infinity, which the BEAM cannot hold.
  defp dec(<<7::size(3), low::size(5), _::binary>>, _depth) when low in [25, 26, 27],
    do: raise(ArgumentError, "csilgen: non-finite or truncated float")

  defp dec(<<major::size(3), low::size(5), rest::binary>>, depth) do
    {arg, rest} = read_arg(low, rest)

    case major do
      0 ->
        {{:int, arg}, rest}

      1 ->
        {{:int, -arg - 1}, rest}

      2 ->
        <<b::binary-size(^arg), r::binary>> = rest
        {{:bytes, b}, r}

      3 ->
        <<s::binary-size(^arg), r::binary>> = rest
        if not String.valid?(s), do: raise("csilgen: invalid UTF-8 text string")
        {{:text, s}, r}

      4 ->
        if arg > byte_size(rest), do: raise("csilgen: array length exceeds remaining input")
        dec_array(arg, rest, [], depth + 1)

      5 ->
        if arg > byte_size(rest), do: raise("csilgen: map length exceeds remaining input")
        dec_map(arg, rest, [], [], true, depth + 1)

      6 ->
        {inner, r} = dec(rest, depth + 1)
        {{:tag, arg, inner}, r}
    end
  end

  defp read_arg(low, rest) when low < 24, do: {low, rest}
  defp read_arg(24, <<a::size(8), rest::binary>>), do: {a, rest}
  defp read_arg(25, <<a::size(16), rest::binary>>), do: {a, rest}
  defp read_arg(26, <<a::size(32), rest::binary>>), do: {a, rest}
  defp read_arg(27, <<a::size(64), rest::binary>>), do: {a, rest}

  defp dec_array(0, rest, acc, _depth), do: {{:array, Enum.reverse(acc)}, rest}

  defp dec_array(n, rest, acc, depth) do
    {v, r} = dec(rest, depth)
    dec_array(n - 1, r, [v | acc], depth)
  end

  # A map whose raw keys are strictly ascending is `:map`. Any other map is
  # `:unordered_map`, which a record accepts and a dynamic map refuses, so the
  # order is checked here once, against the previous key only.
  defp dec_map(0, rest, acc, _raws, true, _depth), do: {{:map, Enum.reverse(acc)}, rest}

  defp dec_map(0, rest, acc, raws, false, _depth) do
    unique_keys!(raws, MapSet.new())
    {{:unordered_map, Enum.reverse(acc)}, rest}
  end

  defp dec_map(n, rest, acc, raws, ordered, depth) do
    {k, r1} = dec(rest, depth)
    raw = binary_part(rest, 0, byte_size(rest) - byte_size(r1))
    shortest_key!(raw)
    {v, r2} = dec(r1, depth)
    ordered = ordered and (raws == [] or hd(raws) < raw)
    dec_map(n - 1, r2, [{k, v} | acc], [raw | raws], ordered, depth)
  end

  # Map key order compares raw bytes, so a key must have one byte form: its head
  # carries its argument in the fewest bytes. Major type 7 heads are floats and
  # simple values, which have their own encoding rules.
  defp shortest_key!(<<major::size(3), 24::size(5), n::size(8), _::binary>>)
       when major != 7 and n < 24,
       do: long_key!()

  defp shortest_key!(<<major::size(3), 25::size(5), n::size(16), _::binary>>)
       when major != 7 and n < 0x100,
       do: long_key!()

  defp shortest_key!(<<major::size(3), 26::size(5), n::size(32), _::binary>>)
       when major != 7 and n < 0x10000,
       do: long_key!()

  defp shortest_key!(<<major::size(3), 27::size(5), n::size(64), _::binary>>)
       when major != 7 and n < 0x100000000,
       do: long_key!()

  defp shortest_key!(_raw), do: :ok

  defp long_key!, do: raise(ArgumentError, "csil cbor: map key is not in shortest form")

  defp unique_keys!([], _seen), do: :ok

  defp unique_keys!([raw | raws], seen) do
    if MapSet.member?(seen, raw), do: raise(ArgumentError, duplicate_key_message(raw))
    unique_keys!(raws, MapSet.put(seen, raw))
  end

  defp duplicate_key_message(raw) do
    case dec(raw, 0) do
      {{:text, text}, ""} -> "csil cbor: duplicate key #{inspect(text)}"
      _ -> "csil cbor: duplicate key 0x#{Base.encode16(raw, case: :lower)}"
    end
  end

  @doc "Whether a value is a map and not a struct, the shape a CSIL map arm takes."
  @spec plain_map?(term()) :: boolean()
  def plain_map?(value), do: is_map(value) and not is_struct(value)

  @doc "Encodes a `null` field; the value is always `nil`."
  @spec enc_null(nil) :: value()
  def enc_null(nil), do: :null

  @doc "Unwraps a CBOR null item."
  @spec to_null(value()) :: nil
  def to_null(:null), do: nil

  @doc "Unwraps a CBOR integer item."
  @spec to_int(value()) :: integer()
  def to_int({:int, n}), do: n

  @doc "Unwraps a CBOR text item."
  @spec to_text(value()) :: binary()
  def enc_date(%Date{calendar: Calendar.ISO} = date) do
    text = Date.to_iso8601(date)
    tag = {:tag, 1004, {:text, text}}
    as_date(tag)
    tag
  end

  def as_date({:tag, 1004, {:text, text}}) when byte_size(text) == 10 do
    date = Date.from_iso8601!(text)
    ^text = Date.to_iso8601(date)
    date
  end

  @doc """
  Encodes a `DateTime` as CBOR tag 0 RFC 3339 text in UTC, with no fraction when
  it is zero, else the fewest of 3 or 6 digits that hold it exactly.
  """
  @spec enc_timestamp(DateTime.t()) :: value()
  def enc_timestamp(%DateTime{} = dt) do
    utc = DateTime.from_unix!(DateTime.to_unix(dt, :microsecond), :microsecond)
    if utc.year < 1 or utc.year > 9999, do: raise(ArgumentError, "timestamp year out of range")
    {micro, _} = utc.microsecond

    fraction =
      cond do
        micro == 0 -> ""
        rem(micro, 1000) == 0 -> "." <> pad(div(micro, 1000), 3)
        true -> "." <> pad(micro, 6)
      end

    text =
      pad(utc.year, 4) <>
        "-" <>
        pad(utc.month, 2) <>
        "-" <>
        pad(utc.day, 2) <>
        "T" <>
        pad(utc.hour, 2) <>
        ":" <> pad(utc.minute, 2) <> ":" <> pad(utc.second, 2) <> fraction <> "Z"

    {:tag, 0, {:text, text}}
  end

  # The wire contract is stricter than DateTime.from_iso8601 (which accepts a
  # space separator, comma fractions and leap-second carry), so the shape is
  # checked byte by byte.
  @doc "Decodes a CBOR tag 0 RFC 3339 instant into a UTC `DateTime`."
  @spec as_timestamp(value()) :: DateTime.t()
  def as_timestamp(
        {:tag, 0,
         {:text,
          <<y::binary-size(4), ?-, mo::binary-size(2), ?-, d::binary-size(2), sep,
            h::binary-size(2), ?:, mi::binary-size(2), ?:, s::binary-size(2), rest::binary>>}}
      )
      when sep in [?T, ?t] do
    {nanos, zone} = ts_fraction(rest)
    offset = ts_offset(zone)
    {hour, minute, second} = {ts_digits(h), ts_digits(mi), ts_digits(s)}
    if hour > 23 or minute > 59 or second > 59, do: raise(ArgumentError, "bad timestamp time")
    if rem(nanos, 1000) != 0, do: raise(ArgumentError, "timestamp fraction exceeds microseconds")
    micro = div(nanos, 1000)
    year = ts_digits(y)
    if year < 1, do: raise(ArgumentError, "timestamp year out of range")
    date = Date.new!(year, ts_digits(mo), ts_digits(d))
    naive = NaiveDateTime.new!(date, Time.new!(hour, minute, second, {micro, 6}))
    utc = NaiveDateTime.add(naive, -offset, :second)
    if utc.year < 1 or utc.year > 9999, do: raise(ArgumentError, "timestamp year out of range")

    precision =
      cond do
        micro == 0 -> 0
        rem(micro, 1000) == 0 -> 3
        true -> 6
      end

    DateTime.from_naive!(%{utc | microsecond: {micro, precision}}, "Etc/UTC")
  end

  defp ts_fraction(<<?., rest::binary>>) do
    {digits, zone} = ts_take_digits(rest, "")
    n = byte_size(digits)
    if n < 1 or n > 9, do: raise(ArgumentError, "bad timestamp fraction")
    {String.to_integer(digits) * Integer.pow(10, 9 - n), zone}
  end

  defp ts_fraction(zone), do: {0, zone}

  defp ts_take_digits(<<c, rest::binary>>, acc) when c in ?0..?9,
    do: ts_take_digits(rest, acc <> <<c>>)

  defp ts_take_digits(rest, acc), do: {acc, rest}

  defp ts_offset(zone) when zone in ["Z", "z"], do: 0

  defp ts_offset(<<sign, hh::binary-size(2), ?:, mm::binary-size(2)>>) when sign in [?+, ?-] do
    {oh, om} = {ts_digits(hh), ts_digits(mm)}
    if oh > 23 or om > 59, do: raise(ArgumentError, "bad timestamp offset")
    if sign == ?+, do: (oh * 60 + om) * 60, else: -(oh * 60 + om) * 60
  end

  defp ts_digits(s) do
    if s == "" or not Enum.all?(:binary.bin_to_list(s), &(&1 in ?0..?9)),
      do: raise(ArgumentError, "bad timestamp digits")

    String.to_integer(s)
  end

  @cddl_time_first -62_135_596_800
  @cddl_time_last 253_402_300_799

  @doc """
  Encodes a `DateTime` as CBOR tag 1 epoch seconds: an integer when the fraction
  is zero, else a binary64 float.
  """
  @spec enc_cddl_time(DateTime.t()) :: value()
  def enc_cddl_time(%DateTime{} = dt) do
    micros = DateTime.to_unix(dt, :microsecond)
    seconds = Integer.floor_div(micros, 1_000_000)
    micro = Integer.mod(micros, 1_000_000)

    if seconds < @cddl_time_first or seconds > @cddl_time_last,
      do: raise(ArgumentError, "cddl_time year out of range")

    # `:erlang.float` keeps each step binary64, as the wire contract requires.
    if micro == 0,
      do: {:tag, 1, {:int, seconds}},
      else: {:tag, 1, {:float, :erlang.float(seconds) + :erlang.float(micro) / 1_000_000.0}}
  end

  @doc "Decodes CBOR tag 1 epoch seconds into a UTC `DateTime`."
  @spec as_cddl_time(value()) :: DateTime.t()
  def as_cddl_time({:tag, 1, {:int, seconds}}), do: cddl_time_from(seconds, 0)

  def as_cddl_time({:tag, 1, {:float, f}}) do
    # The bounds are checked before `trunc` so that it never makes a huge integer.
    if f < @cddl_time_first - 1.0 or f > @cddl_time_last + 1.0,
      do: raise(ArgumentError, "cddl_time year out of range")

    whole = Float.floor(f)
    scaled = (f - whole) * 1_000_000.0
    units = trunc(Float.floor(scaled + 0.5))
    seconds = trunc(whole)

    if units == 1_000_000,
      do: cddl_time_from(seconds + 1, 0),
      else: cddl_time_from(seconds, units)
  end

  def as_cddl_time(_), do: raise(ArgumentError, "expected tag 1 with epoch seconds")

  defp cddl_time_from(seconds, micro) do
    if seconds < @cddl_time_first or seconds > @cddl_time_last,
      do: raise(ArgumentError, "cddl_time year out of range")

    # The same precision rule as `as_timestamp`, so equal instants compare equal.
    precision =
      cond do
        micro == 0 -> 0
        rem(micro, 1000) == 0 -> 3
        true -> 6
      end

    dt = DateTime.from_unix!(seconds * 1_000_000 + micro, :microsecond)
    %{dt | microsecond: {micro, precision}}
  end

  defp pad(n, width), do: String.pad_leading(Integer.to_string(n), width, "0")

  def to_text({:text, s}), do: s

  @doc "Unwraps a CBOR byte-string item."
  @spec to_bytes(value()) :: binary()
  def to_bytes({:bytes, b}), do: b

  @doc "Unwraps a CBOR boolean item."
  @spec to_bool(value()) :: boolean()
  def to_bool({:bool, b}), do: b

  @doc "Unwraps a CBOR float item, widening an integer item when present."
  @spec to_float(value()) :: float()
  def to_float({:float, f}), do: f
  def to_float({:int, n}), do: n * 1.0
"#;

/// The self-contained exact-decimal struct injected as the body of the generated
/// `<Root>.Decimal` module. It carries the exact `(exponent, mantissa)` the CBOR tag-4
/// fraction wire form needs (value = mantissa * 10^exponent), with parsing identical to
/// the reference generators so the bytes interoperate, plus an exact value comparison
/// the generated validators use for `.ge`/`.le` decimal bounds.
const DECIMAL_MODULE_ELIXIR: &str = r#"  @moduledoc """
  Exact base-10 decimal carried on the wire as a CBOR tag-4 decimal fraction — the
  two-element array `[exponent, mantissa]`, value = mantissa * 10^exponent — so it
  interoperates byte-for-byte with the other CSIL generators.
  """

  @enforce_keys [:exponent, :mantissa]
  defstruct [:exponent, :mantissa]

  @type t :: %__MODULE__{exponent: integer(), mantissa: integer()}

  @doc "Parse a decimal string into the exact (exponent, mantissa) pair."
  @spec from_string(String.t()) :: t()
  def from_string(s) do
    t = String.trim(s)

    {negative, rest} =
      case t do
        "-" <> r -> {true, r}
        "+" <> r -> {false, r}
        _ -> {false, t}
      end

    {int_part, frac_part} =
      case String.split(rest, ".", parts: 2) do
        [i, f] -> {i, f}
        [i] -> {i, ""}
      end

    digits = int_part <> frac_part
    magnitude = if digits == "", do: 0, else: String.to_integer(digits)
    mantissa = if negative, do: -magnitude, else: magnitude
    %__MODULE__{exponent: -String.length(frac_part), mantissa: mantissa}
  end

  @doc "Compare two decimals by exact value: :lt | :eq | :gt."
  @spec compare(t(), t()) :: :lt | :eq | :gt
  def compare(%__MODULE__{} = a, %__MODULE__{} = b) do
    e = min(a.exponent, b.exponent)
    av = a.mantissa * pow10(a.exponent - e)
    bv = b.mantissa * pow10(b.exponent - e)

    cond do
      av < bv -> :lt
      av > bv -> :gt
      true -> :eq
    end
  end

  @doc "True when a >= b by exact value."
  @spec gte?(t(), t()) :: boolean()
  def gte?(a, b), do: compare(a, b) != :lt

  @doc "True when a <= b by exact value."
  @spec lte?(t(), t()) :: boolean()
  def lte?(a, b), do: compare(a, b) != :gt

  # Scaling a mantissa to a common (smaller) exponent only ever raises 10 to a
  # non-negative power, so a simple repeated-multiply stays exact with no float.
  defp pow10(0), do: 1
  defp pow10(n) when n > 0, do: 10 * pow10(n - 1)
"#;

#[cfg(test)]
mod tests;
