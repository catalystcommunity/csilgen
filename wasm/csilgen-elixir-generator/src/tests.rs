use super::*;
use csilgen_common::{
    CsilPosition, CsilRule, CsilServiceDefinition, CsilServiceOperation, CsilSpecSerialized,
    GeneratorConfig,
};
use std::collections::HashMap;

#[test]
fn decoder_rejects_excessive_depth_counts_and_invalid_text() {
    assert!(CODEC_RUNTIME_ELIXIR.contains("depth > 64"));
    assert!(CODEC_RUNTIME_ELIXIR.contains("array length exceeds remaining input"));
    assert!(CODEC_RUNTIME_ELIXIR.contains("String.valid?"));
}

fn opts(pairs: &[(&str, serde_json::Value)]) -> HashMap<String, serde_json::Value> {
    pairs
        .iter()
        .map(|(k, v)| (k.to_string(), v.clone()))
        .collect()
}

fn bare_entry(name: &str, ty: CsilTypeExpression) -> CsilGroupEntry {
    CsilGroupEntry {
        key: Some(CsilGroupKey::Bare(name.to_string())),
        value_type: ty,
        occurrence: None,
        metadata: vec![],
        doc_comments: vec![],
    }
}

fn optional_entry(name: &str, ty: CsilTypeExpression) -> CsilGroupEntry {
    CsilGroupEntry {
        key: Some(CsilGroupKey::Bare(name.to_string())),
        value_type: ty,
        occurrence: Some(CsilOccurrence::Optional),
        metadata: vec![],
        doc_comments: vec![],
    }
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
                rule_type: CsilRuleType::GroupDef(CsilGroupExpression {
                    compact: false,
                    entries,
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
        },
        config: GeneratorConfig {
            target: "elixir".to_string(),
            output_dir: "/tmp".to_string(),
            options,
        },
        generator_metadata: meta(),
    }
}

fn meta() -> GeneratorMetadata {
    GeneratorMetadata {
        name: "elixir".to_string(),
        version: "0.1.0".to_string(),
        description: String::new(),
        target: "elixir".to_string(),
        capabilities: vec![],
        author: None,
        homepage: None,
    }
}

fn make_op(
    name: &str,
    input: &str,
    output: CsilTypeExpression,
    direction: CsilServiceDirection,
    wire_id: Option<u64>,
) -> CsilServiceOperation {
    CsilServiceOperation {
        name: name.to_string(),
        input_type: CsilTypeExpression::Reference(input.to_string()),
        output_type: output,
        direction,
        position: CsilPosition {
            line: 1,
            column: 1,
            offset: 0,
        },
        doc_comments: vec![],
        wire_id,
    }
}

fn service_input(
    name: &str,
    ops: Vec<CsilServiceOperation>,
    wire_id: Option<u64>,
    target: &str,
) -> WasmGeneratorInput {
    WasmGeneratorInput {
        csil_spec: CsilSpecSerialized {
            rules: vec![CsilRule {
                name: name.to_string(),
                rule_type: CsilRuleType::ServiceDef(CsilServiceDefinition {
                    operations: ops,
                    wire_id,
                }),
                position: CsilPosition {
                    line: 1,
                    column: 1,
                    offset: 0,
                },
                doc_comments: vec![],
            }],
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
        generator_metadata: meta(),
    }
}

fn file<'a>(out: &'a WasmGeneratorOutput, path: &str) -> &'a str {
    out.files
        .iter()
        .find(|f| f.path == path)
        .map(|f| f.content.as_str())
        .unwrap_or_else(|| panic!("file {path} not emitted"))
}

#[test]
fn test_pascal_and_snake_case() {
    assert_eq!(pascal_case("deposit-claim"), "DepositClaim");
    assert_eq!(pascal_case("user_name"), "UserName");
    assert_eq!(snake_case("deposit-claim"), "deposit_claim");
    assert_eq!(snake_case("DepositClaimRequest"), "deposit_claim_request");
    assert_eq!(snake_case("already_snake"), "already_snake");
}

#[test]
fn test_struct_emission() {
    let input = group_input(
        "DepositClaimRequest",
        vec![
            bare_entry("subject", CsilTypeExpression::Builtin("text".to_string())),
            bare_entry("claim", CsilTypeExpression::Builtin("bytes".to_string())),
            optional_entry("note", CsilTypeExpression::Builtin("text".to_string())),
        ],
        HashMap::new(),
    );
    let out = process_generation(input).unwrap();
    let types = file(&out, "types.gen.ex");
    assert!(types.contains("defmodule Csilgen.Generated.DepositClaimRequest do"));
    // Required fields are enforced; the optional one is not.
    assert!(types.contains("@enforce_keys [:subject, :claim]"));
    assert!(types.contains("defstruct [:subject, :claim, :note]"));
    assert!(types.contains("subject: String.t()"));
    assert!(types.contains("claim: binary()"));
    assert!(types.contains("note: String.t() | nil"));
    // Verbatim wire keys are preserved, never atomized on the wire.
    assert!(types.contains("@wire_keys [subject: \"subject\", claim: \"claim\", note: \"note\"]"));
}

/// An optional `bytes` field carries three distinct states — absent, present-and-empty,
/// present-and-non-empty — and the codec must decide presence by whether the value is
/// set, never by whether it is non-empty (cbor-wire-contract.md "Optional fields"). A
/// `byte_size(v.payload) > 0` guard would collapse present-empty into absent and silently
/// lose a caller's "replace this with nothing".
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
    let out = process_generation(input).unwrap();
    let types = file(&out, "types.gen.ex");

    // `binary() | nil` distinguishes nil (absent) from `<<>>` (present-and-empty).
    assert!(
        types.contains("payload: binary() | nil"),
        "optional bytes needs a presence-carrying type:\n{types}"
    );
    // Encode gates on `is_nil/1`, never on the byte size.
    assert!(
        types.contains(
            "if(is_nil(v.payload), do: nil, else: {{:text, \"payload\"}, {:bytes, v.payload}})"
        ),
        "encode must gate on presence, not emptiness:\n{types}"
    );
    assert!(
        !types.contains("byte_size(v.payload) > 0"),
        "encode must not gate on emptiness:\n{types}"
    );
    // Decode reads the key out of the map, so a present zero-length binary stays `<<>>`
    // rather than collapsing to nil.
    assert!(
        types.contains("case Map.get(csil_fields, {:text, \"payload\"}) do"),
        "decode must gate on key presence:\n{types}"
    );
}

#[test]
fn test_wire_keys_stay_verbatim_snake_case() {
    let input = group_input(
        "Task",
        vec![bare_entry(
            "current_state",
            CsilTypeExpression::Builtin("text".to_string()),
        )],
        HashMap::new(),
    );
    let out = process_generation(input).unwrap();
    let types = file(&out, "types.gen.ex");
    assert!(types.contains("current_state: \"current_state\""));
}

#[test]
fn test_custom_module_root() {
    let input = group_input(
        "Thing",
        vec![bare_entry(
            "a",
            CsilTypeExpression::Builtin("int".to_string()),
        )],
        opts(&[("elixir_module", serde_json::json!("MyApp"))]),
    );
    let out = process_generation(input).unwrap();
    let types = file(&out, "types.gen.ex");
    assert!(types.contains("defmodule MyApp.Thing do"));
}

#[test]
fn test_client_target() {
    let op = make_op(
        "deposit-claim",
        "DepositClaimRequest",
        CsilTypeExpression::Choice(vec![
            CsilTypeExpression::Reference("DepositClaimResponse".to_string()),
            CsilTypeExpression::Reference("ServiceError".to_string()),
        ]),
        CsilServiceDirection::Unidirectional,
        None,
    );
    // The typed byte seam only emits a call when both ends are records the codec
    // covers, so the request/response records must be declared in the spec.
    let mut input = service_input("Attestation", vec![op], None, "elixir-client");
    input.csil_spec.rules.insert(
        0,
        CsilRule {
            name: "DepositClaimRequest".to_string(),
            rule_type: CsilRuleType::GroupDef(CsilGroupExpression {
                compact: false,
                entries: vec![bare_entry(
                    "subject",
                    CsilTypeExpression::Builtin("text".to_string()),
                )],
            }),
            position: CsilPosition {
                line: 1,
                column: 1,
                offset: 0,
            },
            doc_comments: vec![],
        },
    );
    input.csil_spec.rules.insert(
        1,
        CsilRule {
            name: "DepositClaimResponse".to_string(),
            rule_type: CsilRuleType::GroupDef(CsilGroupExpression {
                compact: false,
                entries: vec![bare_entry(
                    "id",
                    CsilTypeExpression::Builtin("text".to_string()),
                )],
            }),
            position: CsilPosition {
                line: 1,
                column: 1,
                offset: 0,
            },
            doc_comments: vec![],
        },
    );
    let out = process_generation(input).unwrap();
    let client = file(&out, "client.gen.ex");
    assert!(client.contains("defmodule Csilgen.Generated.Transport do"));
    assert!(client.contains("defmodule Csilgen.Generated.AttestationClient do"));
    // The byte seam: the transport callback takes/returns bytes, not a term.
    assert!(client.contains(
        "@callback call(t(), service :: String.t(), method :: String.t(), req :: binary()) ::"
    ));
    // ServiceError half of the union is stripped; the success type is the response.
    // The @spec line overflows 98 cols, so mix wraps after `::` onto its own line.
    assert!(client.contains(
        "@spec deposit_claim(t(), Csilgen.Generated.DepositClaimRequest.t()) ::\n          Csilgen.Generated.DepositClaimResponse.t()"
    ));
    // Request is encoded to bytes, the reply decoded from bytes; the wire service and
    // op strings are the CSIL names verbatim (csil-rpc-transport.md §1.1). The call
    // overflows 98 cols flat, so mix breaks each argument onto its own line.
    // The ServiceError arm makes this a multi-arm reply, so the variant travels
    // through `call_reply/4` and the generated resolver picks the arm.
    assert!(client.contains(concat!(
        "    {variant, payload} =\n",
        "      Csilgen.Generated.Transport.call_reply(\n",
        "        transport,\n",
        "        \"Attestation\",\n",
        "        \"deposit-claim\",\n",
        "        Csilgen.Generated.DepositClaimRequest.to_cbor(req)\n",
        "      )\n\n",
        "    resp =\n",
        "      Csilgen.Generated.Cbor.resolve_rpc_reply(\"Attestation\", \"deposit-claim\", variant, payload)\n"
    )), "{client}");
    assert!(client.contains("  @callback call_reply(t(), service :: String.t()"));
    assert!(client.contains("Csilgen.Generated.DepositClaimResponse.from_cbor(resp)"));
    // The codec rides alongside; per-struct to_cbor/from_cbor are emitted.
    let codec = file(&out, "codec.gen.ex");
    assert!(codec.contains("defmodule Csilgen.Generated.Cbor do"));
    let types = file(&out, "types.gen.ex");
    assert!(types.contains("def to_cbor(v), do: Csilgen.Generated.Cbor.encode(to_cbor_value(v))"));
    // Server file must not be emitted for the client target.
    assert!(!out.files.iter().any(|f| f.path == "server.gen.ex"));
}

#[test]
fn test_server_target_handlers_and_routers() {
    let unary = make_op(
        "list-events",
        "User",
        CsilTypeExpression::Reference("User".to_string()),
        CsilServiceDirection::Unidirectional,
        Some(1),
    );
    let bidi = make_op(
        "play",
        "User",
        CsilTypeExpression::Reference("User".to_string()),
        CsilServiceDirection::Bidirectional,
        Some(2),
    );
    let input = service_input("Match", vec![unary, bidi], Some(7), "elixir");
    let out = process_generation(input).unwrap();
    let server = file(&out, "server.gen.ex");
    // Codec seam emitted because there is a channel op.
    assert!(server.contains("defmodule Csilgen.Generated.Codec do"));
    assert!(server.contains("defmodule Csilgen.Generated.MatchServer do"));
    // Handler callbacks: unary returns Output; bidi inbound is fire-and-forget.
    assert!(
        server.contains("@callback list_events(req :: Csilgen.Generated.User.t(), ctx :: map())")
    );
    assert!(
        server.contains("@callback play(msg :: Csilgen.Generated.User.t(), ctx :: map()) :: :ok")
    );
    // Verbose router dispatches by the verbatim wire method name.
    assert!(server.contains("def route(handler, codec, \"play\" = _method, data, ctx) do"));
    // Compact router (wire-id present) dispatches by ordinal.
    assert!(server.contains("def route_compact(handler, codec, 2 = _op, data, ctx) do"));
    // Wire-id accessors exposed.
    assert!(server.contains("def wire_id, do: 7"));
    assert!(server.contains("def wire_id(:play), do: 2"));
    // Outbound encoder for the bidi op.
    assert!(server.contains("def encode_play(codec, msg), do: {\"play\", codec.encode(msg)}"));
}

#[test]
fn test_callback_success_union_breaks_like_mix() {
    // Regression: a `@callback`'s `{:ok, A | B}` return tuple was spliced in as a
    // raw string with no fit check, so it rode straight past mix's 98-column
    // width instead of breaking the same way any other tuple-holding-a-union
    // does. Pinned to the exact shape `mix format --check-formatted` accepts
    // (verified against examples/build-integration/npm-project/api.csil's
    // `get_notifications`/`delete_notification` callbacks): the tuple always
    // opens onto its own line once it doesn't fit, and the union inside either
    // stays flat at that deeper indent or itself breaks at `|`, independently.
    let breaks_further = make_op(
        "get-notifications",
        "GetNotificationsRequest",
        CsilTypeExpression::Choice(vec![
            CsilTypeExpression::Reference("GetNotificationsResponse".to_string()),
            CsilTypeExpression::Reference("NotificationError".to_string()),
            CsilTypeExpression::Reference("ServiceError".to_string()),
        ]),
        CsilServiceDirection::Unidirectional,
        None,
    );
    let stays_flat = make_op(
        "delete-notification",
        "NotificationID",
        CsilTypeExpression::Choice(vec![
            CsilTypeExpression::Reference("DeleteResponse".to_string()),
            CsilTypeExpression::Reference("NotificationError".to_string()),
            CsilTypeExpression::Reference("ServiceError".to_string()),
        ]),
        CsilServiceDirection::Unidirectional,
        None,
    );
    let input = service_input(
        "NotificationAPI",
        vec![breaks_further, stays_flat],
        None,
        "elixir",
    );
    let out = process_generation(input).unwrap();
    let server = file(&out, "server.gen.ex");
    assert!(server.contains("{:ok, Csilgen.Generated.GetNotificationsResponse.t()}"));
    assert!(server.contains("{:ok, Csilgen.Generated.DeleteResponse.t()}"));
    assert!(server.contains("{:notification_error, Csilgen.Generated.NotificationError.t()}"));
    assert!(server.contains("{:service_error, Csilgen.Generated.ServiceError.t()}"));
}

#[test]
fn test_compact_router_absent_without_wire_ids() {
    let bidi = make_op(
        "play",
        "User",
        CsilTypeExpression::Reference("User".to_string()),
        CsilServiceDirection::Bidirectional,
        None,
    );
    let input = service_input("Match", vec![bidi], None, "elixir");
    let out = process_generation(input).unwrap();
    let server = file(&out, "server.gen.ex");
    assert!(server.contains("def route("));
    assert!(!server.contains("def route_compact("));
}

#[test]
fn test_unknown_subtarget_errors() {
    let input = service_input(
        "S",
        vec![make_op(
            "x",
            "User",
            CsilTypeExpression::Reference("User".to_string()),
            CsilServiceDirection::Unidirectional,
            None,
        )],
        None,
        "elixir-bogus",
    );
    assert!(process_generation(input).is_err());
}

#[test]
fn test_bad_decimal_mapping_errors() {
    let input = group_input(
        "T",
        vec![bare_entry(
            "a",
            CsilTypeExpression::Builtin("int".to_string()),
        )],
        opts(&[("decimal_mapping", serde_json::json!("nope"))]),
    );
    assert!(process_generation(input).is_err());
}

#[test]
fn test_validation_emission() {
    let entry = CsilGroupEntry {
        key: Some(CsilGroupKey::Bare("name".to_string())),
        value_type: CsilTypeExpression::Builtin("text".to_string()),
        occurrence: None,
        metadata: vec![
            CsilFieldMetadata::Constraint(CsilValidationConstraint::MinLength(1)),
            CsilFieldMetadata::Constraint(CsilValidationConstraint::MaxLength(100)),
        ],
        doc_comments: vec![],
    };
    let input = group_input("CreateUser", vec![entry], HashMap::new());
    let out = process_generation(input).unwrap();
    let v = file(&out, "validation.gen.ex");
    assert!(v.contains("defmodule Csilgen.Generated.Validation do"));
    assert!(v.contains("def validate_create_user(%Csilgen.Generated.CreateUser{} = v) do"));
    assert!(v.contains("String.length(v.name) >= 1"));
    assert!(v.contains("String.length(v.name) <= 100"));
}

#[test]
fn test_optional_validation_skips_nil() {
    let entry = CsilGroupEntry {
        key: Some(CsilGroupKey::Bare("note".to_string())),
        value_type: CsilTypeExpression::Builtin("text".to_string()),
        occurrence: Some(CsilOccurrence::Optional),
        metadata: vec![CsilFieldMetadata::Constraint(
            CsilValidationConstraint::MinLength(3),
        )],
        doc_comments: vec![],
    };
    let input = group_input("T", vec![entry], HashMap::new());
    let out = process_generation(input).unwrap();
    let v = file(&out, "validation.gen.ex");
    assert!(v.contains("is_nil(v.note)"));
}

#[test]
fn test_optional_ordered_check_omits_redundant_parens() {
    // Regression: `or` binds looser than every comparison this module emits, so
    // mix strips parens around the right-hand condition as redundant. The
    // generator used to always wrap it (`is_nil(v.count) or (v.count >= 0)`),
    // which `mix format --check-formatted` rejects.
    let entry = CsilGroupEntry {
        key: Some(CsilGroupKey::Bare("count".to_string())),
        value_type: CsilTypeExpression::Constrained {
            base_type: Box::new(CsilTypeExpression::Builtin("int".to_string())),
            constraints: vec![CsilControlOperator::GreaterEqual(
                CsilLiteralValue::Integer(0),
            )],
        },
        occurrence: Some(CsilOccurrence::Optional),
        metadata: vec![],
        doc_comments: vec![],
    };
    let input = group_input("T", vec![entry], HashMap::new());
    let out = process_generation(input).unwrap();
    let v = file(&out, "validation.gen.ex");
    assert!(v.contains("is_nil(v.count) or v.count >= 0,"));
    assert!(!v.contains("or (v.count >= 0)"));
}

#[test]
fn test_large_bound_literal_gets_mix_underscore_grouping() {
    // Regression: mix normalizes any integer literal with 6+ digits by grouping
    // it in 3s from the right (`104857600` -> `104_857_600`); the generator used
    // to emit the bare digit run for a `MaxValue`/`MinValue`/size bound, which
    // `mix format --check-formatted` then rejected. The five-digit message text
    // is untouched — grouping only applies inside a real Elixir integer literal,
    // never inside a string.
    let entry = CsilGroupEntry {
        key: Some(CsilGroupKey::Bare("size_bytes".to_string())),
        value_type: CsilTypeExpression::Constrained {
            base_type: Box::new(CsilTypeExpression::Builtin("int".to_string())),
            constraints: vec![CsilControlOperator::LessEqual(CsilLiteralValue::Integer(
                104_857_600,
            ))],
        },
        occurrence: None,
        metadata: vec![],
        doc_comments: vec![],
    };
    let input = group_input("T", vec![entry], HashMap::new());
    let out = process_generation(input).unwrap();
    let v = file(&out, "validation.gen.ex");
    assert!(v.contains("v.size_bytes <= 104_857_600,"));
    assert!(v.contains("must be at most 104857600"));
}

#[test]
fn test_long_regex_guard_breaks_through_the_call_not_past_the_width() {
    // Regression: a guard's `head` used to be spliced in as a raw string with no
    // fit check, so a long regex pattern rode past mix's 98-column width on the
    // `if(` line instead of breaking `Regex.match?`'s own arguments the way mix
    // does — pinned to the exact shape `mix format --check-formatted` accepts
    // (verified against examples/complex-metadata/advanced-api.csil). The error
    // message's own string literal is left as one long line: mix cannot break a
    // single string token, so it doesn't try, unlike the breakable call above it.
    // The stored pattern carries a literal `\/` (as CSIL source escapes a forward
    // slash inside `.regex "..."`, matching examples/complex-metadata/advanced-api.csil's
    // `content_type` field) so it round-trips unescaped into the `~r/.../` sigil.
    let pattern = "^[a-zA-Z0-9][a-zA-Z0-9!#$&\\-\\^_]*\\/[a-zA-Z0-9][a-zA-Z0-9!#$&\\-\\^_.]*$";
    let entry = CsilGroupEntry {
        key: Some(CsilGroupKey::Bare("content_type".to_string())),
        value_type: CsilTypeExpression::Constrained {
            base_type: Box::new(CsilTypeExpression::Builtin("text".to_string())),
            constraints: vec![CsilControlOperator::Regex(pattern.to_string())],
        },
        occurrence: None,
        metadata: vec![],
        doc_comments: vec![],
    };
    let input = group_input("MediaAsset", vec![entry], HashMap::new());
    let out = process_generation(input).unwrap();
    let v = file(&out, "validation.gen.ex");
    assert!(v.contains(
        "           if(\n             Regex.match?(\n               ~r/^[a-zA-Z0-9][a-zA-Z0-9!#$&\\-\\^_]*\\/[a-zA-Z0-9][a-zA-Z0-9!#$&\\-\\^_.]*$/,\n               v.content_type\n             ),\n"
    ));
    assert!(v.contains("             do: :ok,\n             else:\n               {:error,\n"));
}

#[test]
fn test_constructors_emission() {
    let entry = CsilGroupEntry {
        key: Some(CsilGroupKey::Bare("retries".to_string())),
        value_type: CsilTypeExpression::Builtin("int".to_string()),
        occurrence: None,
        metadata: vec![CsilFieldMetadata::Constraint(
            CsilValidationConstraint::Custom {
                name: "default".to_string(),
                value: CsilLiteralValue::Integer(3),
            },
        )],
        doc_comments: vec![],
    };
    let input = group_input(
        "Config",
        vec![entry],
        opts(&[("generate_constructors", serde_json::json!(true))]),
    );
    let out = process_generation(input).unwrap();
    let c = file(&out, "constructors.gen.ex");
    assert!(c.contains("def new_config() do"));
    assert!(c.contains("retries: 3"));
    // A defaulted field is part of defstruct with its default, not enforced. Every
    // field here has a default, so the whole list is a keyword list — mix elides the
    // brackets on a call's sole keyword-list argument (`defstruct(retries: 3)` and
    // `defstruct([retries: 3])` parse identically, and mix always prefers the former).
    let types = file(&out, "types.gen.ex");
    assert!(types.contains("defstruct retries: 3"));
    assert!(!types.contains("@enforce_keys"));
}

#[test]
fn test_formatter_always_emitted() {
    let input = group_input(
        "T",
        vec![bare_entry(
            "a",
            CsilTypeExpression::Builtin("int".to_string()),
        )],
        HashMap::new(),
    );
    let out = process_generation(input).unwrap();
    assert!(out.files.iter().any(|f| f.path == ".formatter.exs"));
}

#[test]
fn test_message_escaping_neutralizes_interpolation() {
    // A `#` in a constraint message must not open an Elixir interpolation.
    assert_eq!(escape_msg("a#{b}"), "a\\#{b}");
    assert_eq!(escape_msg("say \"hi\""), "say \\\"hi\\\"");
}

#[test]
fn test_choice_of_text_literals_dedups_union() {
    // `text / "a" / "b"` previously expanded to `String.t() | String.t() | String.t()`;
    // identical arms collapse to a single type so the spec reads cleanly.
    let cfg = ElixirConfig::from_options(&HashMap::new()).unwrap();
    let choice = CsilTypeExpression::Choice(vec![
        CsilTypeExpression::Builtin("text".into()),
        CsilTypeExpression::Literal(CsilLiteralValue::Text("a".into())),
        CsilTypeExpression::Literal(CsilLiteralValue::Text("b".into())),
    ]);
    assert_eq!(map_type(&choice, &cfg), "String.t()");
}

#[test]
fn test_validation_size_fn_matches_field_shape() {
    // `length/1` raises on a binary or map, so each shape must get its own BIF:
    // text → String.length, bytes → byte_size, map → map_size, list → length.
    let entries = vec![
        CsilGroupEntry {
            key: Some(CsilGroupKey::Bare("blob".to_string())),
            value_type: CsilTypeExpression::Builtin("bytes".to_string()),
            occurrence: None,
            metadata: vec![CsilFieldMetadata::Constraint(
                CsilValidationConstraint::MaxLength(8),
            )],
            doc_comments: vec![],
        },
        CsilGroupEntry {
            key: Some(CsilGroupKey::Bare("tags".to_string())),
            value_type: CsilTypeExpression::Array {
                element_type: Box::new(CsilTypeExpression::Builtin("text".to_string())),
                occurrence: None,
            },
            occurrence: None,
            metadata: vec![CsilFieldMetadata::Constraint(
                CsilValidationConstraint::MaxItems(3),
            )],
            doc_comments: vec![],
        },
        CsilGroupEntry {
            key: Some(CsilGroupKey::Bare("meta".to_string())),
            value_type: CsilTypeExpression::Map {
                key: Box::new(CsilTypeExpression::Builtin("text".to_string())),
                value: Box::new(CsilTypeExpression::Builtin("any".to_string())),
                occurrence: None,
            },
            occurrence: None,
            metadata: vec![CsilFieldMetadata::Constraint(
                CsilValidationConstraint::MaxItems(2),
            )],
            doc_comments: vec![],
        },
    ];
    let input = group_input("Shapes", entries, HashMap::new());
    let out = process_generation(input).unwrap();
    let v = file(&out, "validation.gen.ex");
    assert!(v.contains("byte_size(v.blob) <= 8"));
    assert!(v.contains("length(v.tags) <= 3"));
    assert!(v.contains("map_size(v.meta) <= 2"));
}

#[test]
fn test_channel_router_decodes_with_module_not_typespec() {
    // The codec's decode/2 takes a runtime module, never the `.t()` typespec —
    // emitting `Mod.t()` would call an undefined `t/0` at dispatch time.
    let bidi = make_op(
        "play",
        "MoveRequest",
        CsilTypeExpression::Reference("MoveResponse".to_string()),
        CsilServiceDirection::Bidirectional,
        None,
    );
    let input = service_input("Match", vec![bidi], None, "elixir");
    let out = process_generation(input).unwrap();
    let server = file(&out, "server.gen.ex");
    assert!(server.contains("codec.decode(data, Csilgen.Generated.MoveRequest)"));
    assert!(!server.contains("codec.decode(data, Csilgen.Generated.MoveRequest.t())"));
}

#[test]
fn test_type_mapping() {
    let cfg = ElixirConfig::from_options(&HashMap::new()).unwrap();
    assert_eq!(
        map_type(&CsilTypeExpression::Builtin("text".into()), &cfg),
        "String.t()"
    );
    assert_eq!(
        map_type(&CsilTypeExpression::Builtin("bstr".into()), &cfg),
        "binary()"
    );
    assert_eq!(
        map_type(&CsilTypeExpression::Builtin("uint".into()), &cfg),
        "integer()"
    );
    assert_eq!(
        map_type(&CsilTypeExpression::Builtin("timestamp".into()), &cfg),
        "DateTime.t()"
    );
    assert_eq!(
        map_type(&CsilTypeExpression::Builtin("cddl_time".into()), &cfg),
        "DateTime.t()"
    );
    assert_eq!(
        map_type(
            &CsilTypeExpression::Array {
                element_type: Box::new(CsilTypeExpression::Builtin("int".into())),
                occurrence: None
            },
            &cfg
        ),
        "[integer()]"
    );
}

// --- codec ------------------------------------------------------------------

/// A corndogs-shaped spec: text uuid/current_state, bytes payload, an optional int
/// priority, a map<text,int>, a list<text>, a nested request record, an error
/// record, and a service whose output is a `Task / ServiceError` choice.
fn corndogs_spec() -> CsilSpecSerialized {
    let text = || CsilTypeExpression::Builtin("text".to_string());
    let int = || CsilTypeExpression::Builtin("int".to_string());
    let task = CsilRule {
        name: "Task".to_string(),
        rule_type: CsilRuleType::GroupDef(CsilGroupExpression {
            compact: false,
            entries: vec![
                bare_entry("uuid", text()),
                bare_entry("current_state", text()),
                bare_entry("payload", CsilTypeExpression::Builtin("bytes".to_string())),
                optional_entry("priority", int()),
                bare_entry(
                    "labels",
                    CsilTypeExpression::Map {
                        key: Box::new(text()),
                        value: Box::new(int()),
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
                // A field typed as a named map alias (a `TypeDef` carrying a `{* text
                // => int}` map): the regression stubbed these to nil, dropping data.
                bare_entry(
                    "metrics",
                    CsilTypeExpression::Reference("StringInt64Map".to_string()),
                ),
                // A named map alias whose values are a record: each entry must route
                // through the referenced record module's codec.
                bare_entry(
                    "notes",
                    CsilTypeExpression::Reference("NoteMap".to_string()),
                ),
            ],
        }),
        position: CsilPosition {
            line: 1,
            column: 1,
            offset: 0,
        },
        doc_comments: vec![],
    };
    let req = CsilRule {
        name: "SubmitTaskRequest".to_string(),
        rule_type: CsilRuleType::GroupDef(CsilGroupExpression {
            compact: false,
            entries: vec![
                bare_entry("task", CsilTypeExpression::Reference("Task".to_string())),
                bare_entry("queue", text()),
            ],
        }),
        position: CsilPosition {
            line: 1,
            column: 1,
            offset: 0,
        },
        doc_comments: vec![],
    };
    let err = CsilRule {
        name: "ServiceError".to_string(),
        rule_type: CsilRuleType::GroupDef(CsilGroupExpression {
            compact: false,
            entries: vec![bare_entry("code", int()), bare_entry("message", text())],
        }),
        position: CsilPosition {
            line: 1,
            column: 1,
            offset: 0,
        },
        doc_comments: vec![],
    };
    let svc = CsilRule {
        name: "CorndogsService".to_string(),
        rule_type: CsilRuleType::ServiceDef(CsilServiceDefinition {
            operations: vec![make_op(
                "submit-task",
                "SubmitTaskRequest",
                CsilTypeExpression::Choice(vec![
                    CsilTypeExpression::Reference("Task".to_string()),
                    CsilTypeExpression::Reference("ServiceError".to_string()),
                ]),
                CsilServiceDirection::Unidirectional,
                None,
            )],
            wire_id: None,
        }),
        position: CsilPosition {
            line: 1,
            column: 1,
            offset: 0,
        },
        doc_comments: vec![],
    };
    // `StringInt64Map = {* text => int}` — a transparent map alias (a `TypeDef`
    // carrying a `Map`, not a group), the exact shape the codec used to stub out.
    let string_int64_map = CsilRule {
        name: "StringInt64Map".to_string(),
        rule_type: CsilRuleType::TypeDef(CsilTypeExpression::Map {
            key: Box::new(text()),
            value: Box::new(int()),
            occurrence: None,
        }),
        position: CsilPosition {
            line: 1,
            column: 1,
            offset: 0,
        },
        doc_comments: vec![],
    };
    let note = CsilRule {
        name: "Note".to_string(),
        rule_type: CsilRuleType::GroupDef(CsilGroupExpression {
            compact: false,
            entries: vec![bare_entry("body", text())],
        }),
        position: CsilPosition {
            line: 1,
            column: 1,
            offset: 0,
        },
        doc_comments: vec![],
    };
    // `NoteMap = {* text => Note}` — a named map alias of record values, which has no
    // struct module of its own; per-entry values route to `Note`'s codec.
    let note_map = CsilRule {
        name: "NoteMap".to_string(),
        rule_type: CsilRuleType::TypeDef(CsilTypeExpression::Map {
            key: Box::new(text()),
            value: Box::new(CsilTypeExpression::Reference("Note".to_string())),
            occurrence: None,
        }),
        position: CsilPosition {
            line: 1,
            column: 1,
            offset: 0,
        },
        doc_comments: vec![],
    };
    CsilSpecSerialized {
        rules: vec![task, req, err, note, string_int64_map, note_map, svc],
        source_content: None,
        service_count: 1,
        fields_with_metadata_count: 0,
        declared_names: Default::default(),
    }
}

fn corndogs_input(target: &str) -> WasmGeneratorInput {
    WasmGeneratorInput {
        csil_spec: corndogs_spec(),
        config: GeneratorConfig {
            target: target.to_string(),
            output_dir: "/tmp".to_string(),
            options: HashMap::new(),
        },
        generator_metadata: meta(),
    }
}

#[test]
fn test_codec_module_emitted_with_records() {
    let out = process_generation(corndogs_input("elixir-client")).unwrap();
    let codec = file(&out, "codec.gen.ex");
    // The shared value codec carries text vs bytes and exposes encode/decode.
    assert!(codec.contains("defmodule Csilgen.Generated.Cbor do"));
    assert!(codec.contains("def encode(value)"));
    assert!(codec.contains("def decode(bin)"));
    // bytes -> CBOR byte string (major type 2), text -> major type 3.
    assert!(codec.contains("defp enc({:bytes, b}), do: [head(2, byte_size(b)), b]"));
    assert!(codec.contains("defp enc({:text, s}), do: [head(3, byte_size(s)), s]"));
    // bool/null/float scalar heads per the wire contract.
    assert!(codec.contains("defp enc({:bool, false}), do: <<0xF4>>"));
    assert!(codec.contains("defp enc({:bool, true}), do: <<0xF5>>"));
    assert!(codec.contains("defp enc(:null), do: <<0xF6>>"));
    assert!(codec.contains("defp enc({:float, f}), do: <<0xFB, f::float-size(64)>>"));
}

#[test]
fn test_no_codec_without_records() {
    // A service-only spec (no record types) emits no codec file.
    let op = make_op(
        "ping",
        "Nothing",
        CsilTypeExpression::Reference("Nothing".to_string()),
        CsilServiceDirection::Unidirectional,
        None,
    );
    let input = service_input("S", vec![op], None, "elixir-client");
    let out = process_generation(input).unwrap();
    assert!(!out.files.iter().any(|f| f.path == "codec.gen.ex"));
}

#[test]
fn test_struct_codec_canonical_order_and_shapes() {
    let out = process_generation(corndogs_input("elixir-typesonly")).unwrap();
    let types = file(&out, "types.gen.ex");
    // Per-struct codec surface lands on the struct module itself.
    assert!(types.contains("def to_cbor_value(%__MODULE__{} = v) do"));
    assert!(types.contains("def from_cbor_value({:map, csil_kvs}) do"));
    assert!(types.contains("def to_cbor(v), do: Csilgen.Generated.Cbor.encode(to_cbor_value(v))"));
    assert!(types.contains(
        "def from_cbor(bytes), do: from_cbor_value(Csilgen.Generated.Cbor.decode(bytes))"
    ));
    // Canonical RFC 8949 key order is shorter-key-first, so `tags`/`uuid` precede
    // `payload`/`current_state`; verify `current_state` (longest) sorts last.
    let to_v = types
        .split("def to_cbor_value")
        .nth(1)
        .expect("Task to_cbor_value present");
    let pos_tags = to_v.find("\"tags\"").unwrap();
    let pos_uuid = to_v.find("\"uuid\"").unwrap();
    let pos_labels = to_v.find("\"labels\"").unwrap();
    let pos_payload = to_v.find("\"payload\"").unwrap();
    let pos_priority = to_v.find("\"priority\"").unwrap();
    let pos_state = to_v.find("\"current_state\"").unwrap();
    // 4-byte keys (uuid, tags) < 6-byte (labels) < 7 (payload) < 8 (priority) < 13.
    assert!(pos_uuid < pos_labels);
    assert!(pos_tags < pos_labels);
    assert!(pos_labels < pos_payload);
    assert!(pos_payload < pos_priority);
    assert!(pos_priority < pos_state);
    // bytes field uses the byte-string item; the optional priority is omitted when nil.
    assert!(types.contains("{{:text, \"payload\"}, {:bytes, v.payload}}"));
    assert!(types.contains(
        "if(is_nil(v.priority), do: nil, else: {{:text, \"priority\"}, {:int, v.priority}}),"
    ));
    // map/list encode through the value tree; a nested record delegates.
    assert!(types.contains("{:dynamic_map,\n"));
    assert!(types.contains(
        "Enum.map(v.labels, fn {csil_k, csil_v} -> {{:text, csil_k}, {:int, csil_v}} end)}"
    ));
    assert!(types.contains("{:array, Enum.map(v.tags, fn csil_e -> {:text, csil_e} end)}"));
    assert!(types.contains("Csilgen.Generated.Task.to_cbor_value(v.task)"));
}

/// An entry carrying a literal default, modeled the way the parser records one: a
/// `default` custom constraint in the field metadata.
fn default_entry(name: &str, ty: CsilTypeExpression, value: CsilLiteralValue) -> CsilGroupEntry {
    CsilGroupEntry {
        key: Some(CsilGroupKey::Bare(name.to_string())),
        value_type: ty,
        occurrence: None,
        metadata: vec![CsilFieldMetadata::Constraint(
            CsilValidationConstraint::Custom {
                name: "default".to_string(),
                value,
            },
        )],
        doc_comments: vec![],
    }
}

#[test]
fn test_defstruct_keyword_defaults_come_last() {
    // A defaulted field declared before later bare fields must still emit last in the
    // defstruct list: Elixir rejects a keyword entry followed by a bare atom. This is
    // the longhouse `Project` shape that previously produced invalid syntax.
    let input = group_input(
        "Project",
        vec![
            bare_entry("name", CsilTypeExpression::Builtin("text".to_string())),
            default_entry(
                "status",
                CsilTypeExpression::Builtin("text".to_string()),
                CsilLiteralValue::Text("active".to_string()),
            ),
            bare_entry(
                "created_by",
                CsilTypeExpression::Builtin("text".to_string()),
            ),
        ],
        HashMap::new(),
    );
    let out = process_generation(input).unwrap();
    let types = file(&out, "types.gen.ex");
    // Bare atoms first, the keyword default last — the only ordering Elixir accepts.
    assert!(types.contains("defstruct [:name, :created_by, status: \"active\"]"));
}

#[test]
fn test_empty_record_codec_has_no_unused_bindings() {
    // A fieldless record reads neither the struct nor the decoded pairs, so both must
    // bind underscored to compile warning-clean.
    let input = group_input("EmptyRequest", vec![], HashMap::new());
    let out = process_generation(input).unwrap();
    let types = file(&out, "types.gen.ex");
    assert!(types.contains("def to_cbor_value(%__MODULE__{} = _v) do"));
    assert!(types.contains("def from_cbor_value({:map, _csil_kvs}) do"));
    assert!(!types.contains("csil_fields = Map.new"));
}

#[test]
fn test_optional_undecodable_field_underscores_bound_value() {
    // An optional field referencing a non-record type has no real decoder (it falls
    // back to a `raise`), so the decoded value is never read; the case binding must be
    // underscored to avoid an unused-variable warning. A decodable optional keeps it.
    let input = group_input(
        "Project",
        vec![
            optional_entry(
                "status",
                CsilTypeExpression::Reference("ProjectStatus".to_string()),
            ),
            optional_entry("note", CsilTypeExpression::Builtin("text".to_string())),
        ],
        HashMap::new(),
    );
    let out = process_generation(input).unwrap();
    let types = file(&out, "types.gen.ex");
    // The `case` clauses overflow 98 cols flat (the module-qualified raise message is
    // long), so mix breaks each clause body onto its own line instead of packing them
    // with `;`.
    assert!(types.contains(concat!(
        "        case Map.get(csil_fields, {:text, \"status\"}) do\n",
        "          nil -> nil\n",
        "          _csil_v -> raise(\"csilgen: no codec for type ProjectStatus\")\n",
        "        end"
    )));
    assert!(types.contains(concat!(
        "        case Map.get(csil_fields, {:text, \"note\"}) do\n",
        "          nil -> nil\n",
        "          csil_v -> Csilgen.Generated.Cbor.to_text(csil_v)\n",
        "        end"
    )));
}

#[test]
fn test_codec_runtime_pins_size_arg() {
    // The decoder reads a length into `arg` then matches a binary of that size; the size
    // expression must pin (`^arg`) or recent Elixir warns about an outer variable in a
    // bitstring size.
    let out = process_generation(corndogs_input("elixir-typesonly")).unwrap();
    let codec = file(&out, "codec.gen.ex");
    assert!(codec.contains("<<b::binary-size(^arg), r::binary>> = rest"));
    assert!(codec.contains("<<s::binary-size(^arg), r::binary>> = rest"));
    assert!(!codec.contains("binary-size(arg)"));
}

/// Generate the corndogs `elixir-client` spec, write a driver that loads the
/// generated modules plus a loopback transport, round-trip via to_cbor/from_cbor
/// and the typed client, and run it with `elixir`. Skips when elixir is absent.
#[test]
fn codec_round_trips_through_elixir() {
    let have = std::process::Command::new("elixir")
        .arg("--version")
        .output()
        .is_ok();
    if !have {
        eprintln!("skipping: no elixir on PATH");
        return;
    }
    let out = process_generation(corndogs_input("elixir-client")).unwrap();

    let dir = std::env::temp_dir().join(format!("csilgen-elixir-codec-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    for f in &out.files {
        std::fs::write(dir.join(&f.path), &f.content).unwrap();
    }
    std::fs::write(dir.join("driver.exs"), CODEC_DRIVER_ELIXIR).unwrap();

    let run = std::process::Command::new("elixir")
        .arg(dir.join("driver.exs"))
        .output()
        .unwrap();
    assert!(
        run.status.success(),
        "elixir round-trip failed:\n{}{}",
        String::from_utf8_lossy(&run.stdout),
        String::from_utf8_lossy(&run.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&run.stdout).trim(), "ok");
    let _ = std::fs::remove_dir_all(&dir);
}

/// `OrderStatus = text / "pending" / "confirmed" / "processing" / "shipped" /
/// "delivered" / "cancelled" / "refunded"` (examples/real-world-api/e-commerce-api.csil
/// line 138) held by a single-field `Order` record: the mixed-union shape whose literal
/// arms used to be shadowed by the general `text` arm's blanket `is_binary` guard.
fn mixed_union_input() -> WasmGeneratorInput {
    let order_status = CsilRule {
        name: "OrderStatus".to_string(),
        rule_type: CsilRuleType::TypeDef(CsilTypeExpression::Choice(vec![
            CsilTypeExpression::Builtin("text".to_string()),
            CsilTypeExpression::Literal(CsilLiteralValue::Text("pending".to_string())),
            CsilTypeExpression::Literal(CsilLiteralValue::Text("confirmed".to_string())),
            CsilTypeExpression::Literal(CsilLiteralValue::Text("processing".to_string())),
            CsilTypeExpression::Literal(CsilLiteralValue::Text("shipped".to_string())),
            CsilTypeExpression::Literal(CsilLiteralValue::Text("delivered".to_string())),
            CsilTypeExpression::Literal(CsilLiteralValue::Text("cancelled".to_string())),
            CsilTypeExpression::Literal(CsilLiteralValue::Text("refunded".to_string())),
        ])),
        position: CsilPosition {
            line: 1,
            column: 1,
            offset: 0,
        },
        doc_comments: vec![],
    };
    let order = CsilRule {
        name: "Order".to_string(),
        rule_type: CsilRuleType::GroupDef(CsilGroupExpression {
            compact: false,
            entries: vec![bare_entry(
                "status",
                CsilTypeExpression::Reference("OrderStatus".to_string()),
            )],
        }),
        position: CsilPosition {
            line: 1,
            column: 1,
            offset: 0,
        },
        doc_comments: vec![],
    };
    WasmGeneratorInput {
        csil_spec: CsilSpecSerialized {
            rules: vec![order_status, order],
            source_content: None,
            service_count: 0,
            fields_with_metadata_count: 0,
            declared_names: Default::default(),
        },
        config: GeneratorConfig {
            target: "elixir-typesonly".to_string(),
            output_dir: "/tmp".to_string(),
            options: HashMap::new(),
        },
        generator_metadata: meta(),
    }
}

/// Drives the mixed-union `OrderStatus` codec through real `elixir`: each literal
/// wins its own declared index over the general `text` arm, an unmatched string falls
/// back to the general arm's index 0, and decoding a literal index validates the
/// payload equals the declared literal rather than trusting the wire. Skips cleanly
/// when `elixir` is absent.
#[test]
fn mixed_union_round_trips_through_elixir() {
    let have = std::process::Command::new("elixir")
        .arg("--version")
        .output()
        .is_ok();
    if !have {
        eprintln!("skipping: no elixir on PATH");
        return;
    }
    let out = process_generation(mixed_union_input()).unwrap();

    let dir = std::env::temp_dir().join(format!("csilgen-elixir-union-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    for f in &out.files {
        std::fs::write(dir.join(&f.path), &f.content).unwrap();
    }
    std::fs::write(dir.join("driver.exs"), MIXED_UNION_DRIVER_ELIXIR).unwrap();

    let run = std::process::Command::new("elixir")
        .arg(dir.join("driver.exs"))
        .output()
        .unwrap();
    assert!(
        run.status.success(),
        "elixir mixed-union round-trip failed:\n{}{}",
        String::from_utf8_lossy(&run.stdout),
        String::from_utf8_lossy(&run.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&run.stdout).trim(), "ok");
    let _ = std::fs::remove_dir_all(&dir);
}

const MIXED_UNION_DRIVER_ELIXIR: &str = r#"Code.require_file("codec.gen.ex", __DIR__)
Code.require_file("types.gen.ex", __DIR__)

alias Csilgen.Generated.Order
alias Csilgen.Generated.Cbor

# Declaration order: text=0, pending=1, confirmed=2, processing=3, shipped=4,
# delivered=5, cancelled=6, refunded=7.
literals = ["pending", "confirmed", "processing", "shipped", "delivered", "cancelled", "refunded"]

for {status, idx} <- Enum.with_index(literals, 1) do
  order = struct(Order, status: status)
  {:map, [{{:text, "status"}, value}]} = Order.to_cbor_value(order)
  true = value == {:array, [{:int, idx}, {:text, status}]}

  back = Order.from_cbor(Order.to_cbor(order))
  true = back.status == status
end

# A string matching no literal falls back to the general `text` arm at index 0.
order = struct(Order, status: "on-hold")
{:map, [{{:text, "status"}, value}]} = Order.to_cbor_value(order)
true = value == {:array, [{:int, 0}, {:text, "on-hold"}]}
back = Order.from_cbor(Order.to_cbor(order))
true = back.status == "on-hold"

# Decode validates a literal-index payload against the declared literal: index 1 is
# "pending", so a payload of "confirmed" at index 1 must raise rather than silently
# returning the wrong value.
bad_tree = {:map, [{{:text, "status"}, {:array, [{:int, 1}, {:text, "confirmed"}]}}]}

raised =
  try do
    Order.from_cbor_value(bad_tree)
    false
  rescue
    RuntimeError -> true
  end

true = raised

# Round-tripping every declared index through raw bytes recovers the same tree.
for idx <- 0..7 do
  inner = if idx == 0, do: {:text, "on-hold"}, else: {:text, Enum.at(literals, idx - 1)}
  bytes = Cbor.encode({:map, [{{:text, "status"}, {:array, [{:int, idx}, inner]}}]})
  order = Order.from_cbor(bytes)
  true = is_binary(order.status)
end

IO.puts("ok")
"#;

/// `Status = "pending" / "shipped" / 0 / 1` -- a named choice mixing text and
/// integer literal arms, held by a single-field `Ticket` record. Regression
/// fixture for the mixed-kind literal-enum defect: the old `enum_literal_kind`
/// derived its ONE scalar codec kind from `variants.first()` alone (here,
/// `Text("pending")`), so encode blindly wrapped every value -- including a `0`
/// or `1` -- as `{:text, v.status}`, and decode always read the wire value
/// through `Cbor.to_text`, both silently corrupting the integer arms.
fn mixed_literal_enum_input() -> WasmGeneratorInput {
    let pos = CsilPosition {
        line: 1,
        column: 1,
        offset: 0,
    };
    let status = CsilRule {
        name: "Status".to_string(),
        rule_type: CsilRuleType::TypeDef(CsilTypeExpression::Choice(vec![
            CsilTypeExpression::Literal(CsilLiteralValue::Text("pending".to_string())),
            CsilTypeExpression::Literal(CsilLiteralValue::Text("shipped".to_string())),
            CsilTypeExpression::Literal(CsilLiteralValue::Integer(0)),
            CsilTypeExpression::Literal(CsilLiteralValue::Integer(1)),
        ])),
        position: pos.clone(),
        doc_comments: vec![],
    };
    let ticket = CsilRule {
        name: "Ticket".to_string(),
        rule_type: CsilRuleType::GroupDef(CsilGroupExpression {
            compact: false,
            entries: vec![bare_entry(
                "status",
                CsilTypeExpression::Reference("Status".to_string()),
            )],
        }),
        position: pos,
        doc_comments: vec![],
    };
    WasmGeneratorInput {
        csil_spec: CsilSpecSerialized {
            rules: vec![status, ticket],
            source_content: None,
            service_count: 0,
            fields_with_metadata_count: 0,
            declared_names: Default::default(),
        },
        config: GeneratorConfig {
            target: "elixir-typesonly".to_string(),
            output_dir: "/tmp".to_string(),
            options: HashMap::new(),
        },
        generator_metadata: meta(),
    }
}

/// Pins the shared `classify_choice` contract now flowing through this generator
/// (a mixed-kind-literal choice classifies as an `Enum`, not a `Union` -- no
/// `[index, value]` tagged-sum array here) AND the per-crate fix: encode
/// dispatches each literal to its OWN kind's wire wrap (`{:text, ...}` for the
/// text arms, `{:int, ...}` for the integer arms, not one kind blindly applied
/// to all four), and decode dispatches on the wire's own CBOR tag before
/// validating membership within that tag's declared literals.
#[test]
fn mixed_literal_enum_dispatches_encode_and_decode_per_kind() {
    let out = process_generation(mixed_literal_enum_input()).unwrap();
    let types = file(&out, "types.gen.ex");

    // Not a tagged-sum union: no `{:array, [{:int, i}, ...]}` wrapper for this
    // field at all -- the whole mixed vocabulary is one bare-literal enum.
    assert!(!types.contains(":array,"));

    // Encode: each literal's OWN kind, chosen by runtime equality against the
    // literal (not a blind wrap in one kind derived from the first arm).
    assert!(types.contains("v.status === \"pending\" -> {:text, v.status}"));
    assert!(types.contains("v.status === \"shipped\" -> {:text, v.status}"));
    assert!(types.contains("v.status === 0 -> {:int, v.status}"));
    assert!(types.contains("v.status === 1 -> {:int, v.status}"));
    assert!(types.contains("raise(\"csilgen: value does not match any Status variant\")"));

    // Decode: an outer dispatch on the wire's own CBOR tag, THEN membership
    // validation within that tag's declared literals only.
    assert!(types.contains("{:text, _} ->"));
    assert!(types.contains("{:int, _} ->"));
    assert!(
        types.contains(
            "Csilgen.Generated.Cbor.to_text(Map.fetch!(csil_fields, {:text, \"status\"}))"
        )
    );
    assert!(
        types.contains(
            "Csilgen.Generated.Cbor.to_int(Map.fetch!(csil_fields, {:text, \"status\"}))"
        )
    );
    assert!(types.contains("raise(\"csilgen: unknown Status literal #{inspect(csil_other)}\")"));
}

/// The mixed-kind literal enum's generated output is `mix format
/// --check-formatted` clean. Skips cleanly when `mix` is absent.
#[test]
fn mixed_literal_enum_output_is_mix_format_clean() {
    let have_mix = std::process::Command::new("mix")
        .arg("--version")
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false);
    if !have_mix {
        eprintln!("skipping: no mix on PATH");
        return;
    }
    let out = process_generation(mixed_literal_enum_input()).unwrap();

    let dir = std::env::temp_dir().join(format!(
        "csilgen-elixir-mixed-enum-fmt-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    for f in &out.files {
        std::fs::write(dir.join(&f.path), &f.content).unwrap();
    }

    let ex_files: Vec<String> = out
        .files
        .iter()
        .filter(|f| f.path.ends_with(".ex"))
        .map(|f| f.path.clone())
        .collect();
    let mut cmd = std::process::Command::new("mix");
    cmd.arg("format")
        .arg("--check-formatted")
        .args(&ex_files)
        .current_dir(&dir);
    let run = cmd.output().unwrap();
    assert!(
        run.status.success(),
        "mix format --check-formatted rejected generated output:\n{}{}",
        String::from_utf8_lossy(&run.stdout),
        String::from_utf8_lossy(&run.stderr)
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// Drives the mixed-kind literal enum's codec through real `elixir`:
/// round-trips every declared literal of both kinds through raw CBOR bytes,
/// confirms each wire wrap uses its own literal's kind, and confirms decode
/// rejects (a) an out-of-vocabulary value of a declared kind (`2` when only
/// `0`/`1` are declared integers), (b) an out-of-vocabulary value of the other
/// declared kind (`"cancelled"` when only `"pending"`/`"shipped"` are declared
/// text), and (c) a wire kind with no declared literal at all (`bool`). Skips
/// cleanly when `elixir` is absent.
#[test]
fn mixed_literal_enum_round_trips_through_elixir() {
    let have = std::process::Command::new("elixir")
        .arg("--version")
        .output()
        .is_ok();
    if !have {
        eprintln!("skipping: no elixir on PATH");
        return;
    }
    let out = process_generation(mixed_literal_enum_input()).unwrap();

    let dir =
        std::env::temp_dir().join(format!("csilgen-elixir-mixed-enum-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    for f in &out.files {
        std::fs::write(dir.join(&f.path), &f.content).unwrap();
    }
    std::fs::write(dir.join("driver.exs"), MIXED_LITERAL_ENUM_DRIVER_ELIXIR).unwrap();

    let run = std::process::Command::new("elixir")
        .arg(dir.join("driver.exs"))
        .output()
        .unwrap();
    assert!(
        run.status.success(),
        "elixir mixed-literal-enum round-trip failed:\n{}{}",
        String::from_utf8_lossy(&run.stdout),
        String::from_utf8_lossy(&run.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&run.stdout).trim(), "ok");
    let _ = std::fs::remove_dir_all(&dir);
}

const MIXED_LITERAL_ENUM_DRIVER_ELIXIR: &str = r#"Code.require_file("codec.gen.ex", __DIR__)
Code.require_file("types.gen.ex", __DIR__)

alias Csilgen.Generated.Ticket

# Every declared literal of both kinds round-trips through raw CBOR bytes.
for status <- ["pending", "shipped", 0, 1] do
  ticket = struct(Ticket, status: status)
  bytes = Ticket.to_cbor(ticket)
  back = Ticket.from_cbor(bytes)
  true = back.status == status
end

# Each literal's wire wrap uses its OWN kind, not one kind for the whole enum
# (the bug: encode used to blindly wrap every value as {:text, ...}).
{:map, [{{:text, "status"}, {:text, "pending"}}]} =
  Ticket.to_cbor_value(struct(Ticket, status: "pending"))

{:map, [{{:text, "status"}, {:int, 0}}]} = Ticket.to_cbor_value(struct(Ticket, status: 0))

# An out-of-vocabulary value of a declared kind (2 when only 0/1 are declared
# integers) must be rejected, not silently accepted.
bad_int_tree = {:map, [{{:text, "status"}, {:int, 2}}]}

raised_bad_int =
  try do
    Ticket.from_cbor_value(bad_int_tree)
    false
  rescue
    RuntimeError -> true
  end

true = raised_bad_int

# Likewise for the text kind ("cancelled" is not a declared literal).
bad_text_tree = {:map, [{{:text, "status"}, {:text, "cancelled"}}]}

raised_bad_text =
  try do
    Ticket.from_cbor_value(bad_text_tree)
    false
  rescue
    RuntimeError -> true
  end

true = raised_bad_text

# A wire kind with no declared literal at all (bool) must also be rejected.
bad_kind_tree = {:map, [{{:text, "status"}, {:bool, true}}]}

raised_bad_kind =
  try do
    Ticket.from_cbor_value(bad_kind_tree)
    false
  rescue
    RuntimeError -> true
  end

true = raised_bad_kind

IO.puts("ok")
"#;

/// Torture spec exercising: a named all-literal enum (`Grade`) and a named mixed
/// choice (`Level`) whose *last* arm carries a trailing `.default` control
/// operator -- the parser attaches it to that one arm (`Constrained { base_type:
/// Literal, .. }`), which used to fall out of literal classification entirely
/// (both crashed with "no codec for this field shape") -- plus inline (anonymous)
/// choice fields at the record's own field position, as an array element, as a map
/// value, and as a tuple element, mirroring `APIError.error_type` in
/// examples/real-world-api/e-commerce-api.csil.
fn constrained_arm_torture_input() -> WasmGeneratorInput {
    let default_high = |lit: &str| CsilTypeExpression::Constrained {
        base_type: Box::new(CsilTypeExpression::Literal(CsilLiteralValue::Text(
            lit.to_string(),
        ))),
        constraints: vec![CsilControlOperator::Default(CsilLiteralValue::Text(
            "normal".to_string(),
        ))],
    };
    let lit = |s: &str| CsilTypeExpression::Literal(CsilLiteralValue::Text(s.to_string()));
    let pos = CsilPosition {
        line: 1,
        column: 1,
        offset: 0,
    };

    let grade = CsilRule {
        name: "Grade".to_string(),
        rule_type: CsilRuleType::TypeDef(CsilTypeExpression::Choice(vec![
            lit("low"),
            default_high("high"),
        ])),
        position: pos.clone(),
        doc_comments: vec![],
    };
    let level = CsilRule {
        name: "Level".to_string(),
        rule_type: CsilRuleType::TypeDef(CsilTypeExpression::Choice(vec![
            CsilTypeExpression::Builtin("text".to_string()),
            lit("low"),
            default_high("high"),
        ])),
        position: pos.clone(),
        doc_comments: vec![],
    };
    let inline_status = CsilTypeExpression::Choice(vec![
        CsilTypeExpression::Builtin("text".to_string()),
        lit("queued"),
        lit("shipped"),
        lit("delivered"),
    ]);
    let inline_priority = CsilTypeExpression::Choice(vec![lit("low"), lit("medium"), lit("high")]);
    let inline_color = CsilTypeExpression::Choice(vec![lit("red"), lit("green"), lit("blue")]);
    let inline_flag = CsilTypeExpression::Choice(vec![lit("on"), lit("off")]);
    let inline_yesno = CsilTypeExpression::Choice(vec![lit("yes"), lit("no")]);

    let torture = CsilRule {
        name: "Torture".to_string(),
        rule_type: CsilRuleType::GroupDef(CsilGroupExpression {
            compact: false,
            entries: vec![
                bare_entry("status", inline_status),
                bare_entry("priority", inline_priority),
                bare_entry(
                    "colors",
                    CsilTypeExpression::Array {
                        element_type: Box::new(inline_color),
                        occurrence: None,
                    },
                ),
                bare_entry(
                    "flags",
                    CsilTypeExpression::Map {
                        key: Box::new(CsilTypeExpression::Builtin("text".to_string())),
                        value: Box::new(inline_flag),
                        occurrence: None,
                    },
                ),
                bare_entry(
                    "pair",
                    CsilTypeExpression::Tuple(CsilGroupExpression {
                        compact: false,
                        entries: vec![
                            CsilGroupEntry {
                                key: None,
                                value_type: CsilTypeExpression::Builtin("text".to_string()),
                                occurrence: None,
                                metadata: vec![],
                                doc_comments: vec![],
                            },
                            CsilGroupEntry {
                                key: None,
                                value_type: inline_yesno,
                                occurrence: None,
                                metadata: vec![],
                                doc_comments: vec![],
                            },
                        ],
                    }),
                ),
                bare_entry("grade", CsilTypeExpression::Reference("Grade".to_string())),
                bare_entry("level", CsilTypeExpression::Reference("Level".to_string())),
            ],
        }),
        position: pos,
        doc_comments: vec![],
    };

    WasmGeneratorInput {
        csil_spec: CsilSpecSerialized {
            rules: vec![grade, level, torture],
            source_content: None,
            service_count: 0,
            fields_with_metadata_count: 0,
            declared_names: Default::default(),
        },
        config: GeneratorConfig {
            target: "elixir-typesonly".to_string(),
            output_dir: "/tmp".to_string(),
            options: HashMap::new(),
        },
        generator_metadata: meta(),
    }
}

/// Drives the constrained-last-arm and inline-choice-field contract through real
/// `elixir`. Skips cleanly when `elixir` is absent.
#[test]
fn constrained_arm_and_inline_choice_round_trip_through_elixir() {
    let have = std::process::Command::new("elixir")
        .arg("--version")
        .output()
        .is_ok();
    if !have {
        eprintln!("skipping: no elixir on PATH");
        return;
    }
    let out = process_generation(constrained_arm_torture_input()).unwrap();

    let dir = std::env::temp_dir().join(format!("csilgen-elixir-torture-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    for f in &out.files {
        std::fs::write(dir.join(&f.path), &f.content).unwrap();
    }
    std::fs::write(dir.join("driver.exs"), TORTURE_DRIVER_ELIXIR).unwrap();

    let run = std::process::Command::new("elixir")
        .arg(dir.join("driver.exs"))
        .output()
        .unwrap();
    assert!(
        run.status.success(),
        "elixir torture round-trip failed:\n{}{}",
        String::from_utf8_lossy(&run.stdout),
        String::from_utf8_lossy(&run.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&run.stdout).trim(), "ok");
    let _ = std::fs::remove_dir_all(&dir);
}

const TORTURE_DRIVER_ELIXIR: &str = r#"Code.require_file("codec.gen.ex", __DIR__)
Code.require_file("types.gen.ex", __DIR__)

alias Csilgen.Generated.Torture
alias Csilgen.Generated.Cbor

sample =
  struct(Torture,
    status: "queued",
    priority: "medium",
    colors: ["red", "blue"],
    flags: %{"a" => "on", "b" => "off"},
    pair: {"hi", "yes"},
    grade: :low,
    level: "low"
  )

# Grade is a closed literal enum (with a `.default`-suffixed last arm): bare-text
# wire, not a tagged-sum array.
{:map, kvs} = Torture.to_cbor_value(sample)
fields = Map.new(kvs)
true = fields[{:text, "grade"}] == {:text, "low"}

back = Torture.from_cbor(Torture.to_cbor(sample))
true = back == sample

# Level's constrained last arm ("high" .default "normal") keeps its own declared
# index (2) with literal-equality validation, and the general `text` arm (index 0)
# stays reachable for values that aren't "low"/"high".
for {level, want_idx} <- [{"low", 1}, {"high", 2}, {"other", 0}] do
  v = %{sample | level: level}
  {:map, kvs} = Torture.to_cbor_value(v)
  fields = Map.new(kvs)
  true = fields[{:text, "level"}] == {:array, [{:int, want_idx}, {:text, level}]}
  back = Torture.from_cbor(Torture.to_cbor(v))
  true = back.level == level
end

# Decode rejects a wrong-literal payload at a literal's declared index.
bad = {:map, [
  {{:text, "status"}, {:array, [{:int, 1}, {:text, "queued"}]}},
  {{:text, "priority"}, {:text, "low"}},
  {{:text, "colors"}, {:array, []}},
  {{:text, "flags"}, {:map, []}},
  {{:text, "pair"}, {:array, [{:text, "hi"}, {:text, "yes"}]}},
  {{:text, "grade"}, {:text, "low"}},
  {{:text, "level"}, {:array, [{:int, 2}, {:text, "not-high"}]}}
]}

raised =
  try do
    Torture.from_cbor_value(bad)
    false
  rescue
    RuntimeError -> true
  end

true = raised

# Grade decode validates enum membership: an unknown literal must raise, not
# silently pass through.
bad_grade = {:map, [
  {{:text, "status"}, {:array, [{:int, 1}, {:text, "queued"}]}},
  {{:text, "priority"}, {:text, "low"}},
  {{:text, "colors"}, {:array, []}},
  {{:text, "flags"}, {:map, []}},
  {{:text, "pair"}, {:array, [{:text, "hi"}, {:text, "yes"}]}},
  {{:text, "grade"}, {:text, "unknown"}},
  {{:text, "level"}, {:array, [{:int, 1}, {:text, "low"}]}}
]}

raised_grade =
  try do
    Torture.from_cbor_value(bad_grade)
    false
  rescue
    ArgumentError -> true
  end

true = raised_grade

# Inline all-literal choices (priority / array element / map value / tuple
# element) ride the wire as the bare literal, same as a named enum, and reject an
# unknown literal on decode.
true = fields[{:text, "priority"}] == {:text, "medium"}
true = fields[{:text, "colors"}] == {:array, [{:text, "red"}, {:text, "blue"}]}
true = fields[{:text, "flags"}] ==
         {:dynamic_map, [{{:text, "a"}, {:text, "on"}}, {{:text, "b"}, {:text, "off"}}]}
true = fields[{:text, "pair"}] == {:array, [{:text, "hi"}, {:text, "yes"}]}

bad_tree = {:map, [
  {{:text, "status"}, {:array, [{:int, 1}, {:text, "queued"}]}},
  {{:text, "priority"}, {:text, "unknown"}},
  {{:text, "colors"}, {:array, []}},
  {{:text, "flags"}, {:map, []}},
  {{:text, "pair"}, {:array, [{:text, "hi"}, {:text, "yes"}]}},
  {{:text, "grade"}, {:text, "low"}},
  {{:text, "level"}, {:array, [{:int, 1}, {:text, "low"}]}}
]}

raised_priority =
  try do
    Torture.from_cbor_value(bad_tree)
    false
  rescue
    RuntimeError -> true
  end

true = raised_priority

IO.puts("ok")
"#;

// --- publishable Mix package mode ---------------------------------------------

#[test]
fn test_package_mode_off_by_default() {
    // Without `emit_packages`, nothing changes: flat layout, no mix.exs.
    let input = group_input(
        "Thing",
        vec![bare_entry(
            "a",
            CsilTypeExpression::Builtin("int".to_string()),
        )],
        HashMap::new(),
    );
    let out = process_generation(input).unwrap();
    assert!(!out.files.iter().any(|f| f.path == "mix.exs"));
    assert!(out.files.iter().any(|f| f.path == "types.gen.ex"));
}

#[test]
fn test_package_mode_requires_elixir_member() {
    // An `emit_packages` array that omits "elixir" must not trigger the package.
    let input = group_input(
        "Thing",
        vec![bare_entry(
            "a",
            CsilTypeExpression::Builtin("int".to_string()),
        )],
        opts(&[("emit_packages", serde_json::json!(["go", "rust"]))]),
    );
    let out = process_generation(input).unwrap();
    assert!(!out.files.iter().any(|f| f.path == "mix.exs"));
    assert!(out.files.iter().any(|f| f.path == "types.gen.ex"));
}

#[test]
fn test_package_mode_defensive_parse() {
    // A malformed `emit_packages` (not an array) degrades to no package, never errors.
    let input = group_input(
        "Thing",
        vec![bare_entry(
            "a",
            CsilTypeExpression::Builtin("int".to_string()),
        )],
        opts(&[("emit_packages", serde_json::json!("elixir"))]),
    );
    let out = process_generation(input).unwrap();
    assert!(!out.files.iter().any(|f| f.path == "mix.exs"));
}

#[test]
fn test_package_mode_emits_mix_and_lib_layout() {
    let input = group_input(
        "Thing",
        vec![bare_entry(
            "a",
            CsilTypeExpression::Builtin("int".to_string()),
        )],
        opts(&[("emit_packages", serde_json::json!(["elixir"]))]),
    );
    let out = process_generation(input).unwrap();
    // mix.exs at root with the default app/version.
    let mix = file(&out, "mix.exs");
    assert!(mix.contains("defmodule CsilgenClient.MixProject do"));
    assert!(mix.contains("app: :csilgen_client"));
    assert!(mix.contains("version: \"0.1.0\""));
    assert!(mix.contains("elixir: \"~> 1.14\""));
    assert!(mix.contains("defp deps do\n    []\n  end"));
    // Modules move under lib/; the flat path is gone.
    assert!(out.files.iter().any(|f| f.path == "lib/types.gen.ex"));
    assert!(!out.files.iter().any(|f| f.path == "types.gen.ex"));
    // .formatter.exs stays at the root and reaches lib/.
    let fmt = file(&out, ".formatter.exs");
    assert!(fmt.contains("lib/**/*.ex"));
    assert!(out.files.iter().any(|f| f.path == ".formatter.exs"));
}

#[test]
fn emit_readme_false_suppresses_only_readme() {
    let entries = || {
        vec![bare_entry(
            "a",
            CsilTypeExpression::Builtin("int".to_string()),
        )]
    };
    // Default package mode: the README rides along.
    let on = process_generation(group_input(
        "Thing",
        entries(),
        opts(&[("emit_packages", serde_json::json!(["elixir"]))]),
    ))
    .unwrap();
    assert!(on.files.iter().any(|f| f.path == "genquickstart.md"));

    // An explicit `emit_readme: false` drops only the README.
    let off = process_generation(group_input(
        "Thing",
        entries(),
        opts(&[
            ("emit_packages", serde_json::json!(["elixir"])),
            ("emit_readme", serde_json::json!(false)),
        ]),
    ))
    .unwrap();
    assert!(!off.files.iter().any(|f| f.path == "genquickstart.md"));
    // The rest of the publishable package is unchanged.
    assert!(off.files.iter().any(|f| f.path == "mix.exs"));
    let on_without_readme: Vec<_> = on
        .files
        .iter()
        .filter(|f| f.path != "genquickstart.md")
        .map(|f| &f.path)
        .collect();
    let off_paths: Vec<_> = off.files.iter().map(|f| &f.path).collect();
    assert_eq!(on_without_readme, off_paths);
}

#[test]
fn test_package_mode_honors_name_and_version() {
    let input = group_input(
        "Thing",
        vec![bare_entry(
            "a",
            CsilTypeExpression::Builtin("int".to_string()),
        )],
        opts(&[
            ("emit_packages", serde_json::json!(["elixir"])),
            ("package_name", serde_json::json!("MyCool-App")),
            ("package_version", serde_json::json!("2.3.4")),
        ]),
    );
    let out = process_generation(input).unwrap();
    let mix = file(&out, "mix.exs");
    // package_name is normalized to a valid snake_case atom; module is PascalCased.
    assert!(mix.contains("app: :my_cool_app"));
    assert!(mix.contains("defmodule MyCoolApp.MixProject do"));
    assert!(mix.contains("version: \"2.3.4\""));
}

/// An input with a `user` record and a `user_service` with a unary `get-user` op, in
/// `elixir-client` package mode — so the README's full carrier Quickstart is exercised.
fn readme_package_input() -> WasmGeneratorInput {
    let user = CsilRule {
        name: "user".to_string(),
        rule_type: CsilRuleType::GroupDef(CsilGroupExpression {
            compact: false,
            entries: vec![
                bare_entry("name", CsilTypeExpression::Builtin("text".to_string())),
                bare_entry("id", CsilTypeExpression::Builtin("int".to_string())),
            ],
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
    WasmGeneratorInput {
        csil_spec: CsilSpecSerialized {
            rules: vec![user, service],
            source_content: None,
            service_count: 1,
            fields_with_metadata_count: 0,
            declared_names: Default::default(),
        },
        config: GeneratorConfig {
            target: "elixir-client".to_string(),
            output_dir: "/tmp".to_string(),
            options: opts(&[("emit_packages", serde_json::json!(["elixir"]))]),
        },
        generator_metadata: meta(),
    }
}

/// A package-mode input with a `->` op AND a record-typed `<->` op, so all three
/// genquickstart sections render their full library-based examples (the unary op feeds
/// RPC + Datagrams; the channel op feeds Events dispatch).
fn transports_package_input() -> WasmGeneratorInput {
    let user = CsilRule {
        name: "user".to_string(),
        rule_type: CsilRuleType::GroupDef(CsilGroupExpression {
            compact: false,
            entries: vec![
                bare_entry("name", CsilTypeExpression::Builtin("text".to_string())),
                bare_entry("id", CsilTypeExpression::Builtin("int".to_string())),
            ],
        }),
        position: CsilPosition {
            line: 1,
            column: 1,
            offset: 0,
        },
        doc_comments: vec![],
    };
    let success = CsilTypeExpression::Choice(vec![
        CsilTypeExpression::Reference("user".to_string()),
        CsilTypeExpression::Reference("ServiceError".to_string()),
    ]);
    let service = CsilRule {
        name: "user_service".to_string(),
        rule_type: CsilRuleType::ServiceDef(CsilServiceDefinition {
            operations: vec![
                make_op(
                    "get-user",
                    "user",
                    success.clone(),
                    CsilServiceDirection::Unidirectional,
                    Some(7),
                ),
                make_op(
                    "watch-user",
                    "user",
                    success,
                    CsilServiceDirection::Bidirectional,
                    Some(3),
                ),
            ],
            wire_id: Some(1),
        }),
        position: CsilPosition {
            line: 1,
            column: 1,
            offset: 0,
        },
        doc_comments: vec![],
    };
    WasmGeneratorInput {
        csil_spec: CsilSpecSerialized {
            rules: vec![user, service],
            source_content: None,
            service_count: 1,
            fields_with_metadata_count: 0,
            declared_names: Default::default(),
        },
        config: GeneratorConfig {
            target: "elixir-client".to_string(),
            output_dir: "/tmp".to_string(),
            options: opts(&[("emit_packages", serde_json::json!(["elixir"]))]),
        },
        generator_metadata: meta(),
    }
}

/// Hermetic verification that the `genquickstart.md` transport carriers are not just
/// well-formed strings but actually compile and run against the real `csilgen_transport`
/// library and the package's own generated codec. The genquickstart names both the
/// client surface (RPC) and the server surface (Events router), so this stages both.
///
/// What it proves, end to end, under the real BEAM:
/// - CSIL-RPC: the emitted `CsilRpcHttpCarrier` compiles; a typed request round-trips
///   through the generated codec + the library's RPC request/response envelope, with an
///   in-process echo standing in for the HTTP carrier.
/// - CSIL-Datagrams: the emitted `UdpDatagramCarrier` is run for real over a localhost
///   UDP echo — `:gen_udp` open/send/recv and `Datagrams` encode/decode included — and the
///   typed value round-trips through the generated codec.
/// - CSIL-Events: the interactive TLS session (`TlsFrameCarrier` + handshake + heartbeat +
///   router dispatch) is compile-checked rather than dialed (no live peer).
///
/// The transport library is loaded from its `lib/` sources (no `mix`/`_build` needed), so
/// the only external requirement is `elixir` on PATH; the test skips cleanly without it.
#[test]
fn genquickstart_carriers_run_and_compile() {
    use std::process::Command;
    if Command::new("elixir").arg("--version").output().is_err() {
        eprintln!("skipping: no elixir on PATH");
        return;
    }

    // The genquickstart RPC example drives the client surface; its Events example drives
    // the server router surface. Package mode emits BOTH surfaces into the one package, so
    // a SINGLE generation of the genquickstart's own target stages everything the three
    // sections reference — no second generation, mirroring the OCaml reference.
    let out = process_generation(transports_package_input()).unwrap();
    assert!(
        out.files.iter().any(|f| f.path == "lib/client.gen.ex"),
        "package mode must emit the client surface for the RPC section"
    );
    assert!(
        out.files.iter().any(|f| f.path == "lib/server.gen.ex"),
        "package mode must emit the server router surface for the Events section"
    );

    let dir = std::env::temp_dir().join(format!("csilgen-elixir-genqs-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let pkg = dir.join("pkg");
    for f in &out.files {
        let p = pkg.join(&f.path);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, &f.content).unwrap();
    }

    // The transport library lives at the repo root, two levels up from this crate.
    let lib = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../transports/elixir/lib/csilgen");
    assert!(
        lib.join("transport/rpc.ex").exists(),
        "transport lib sources not found at {}",
        lib.display()
    );

    let harness = dir.join("verify.exs");
    std::fs::write(&harness, GENQUICKSTART_HARNESS_ELIXIR).unwrap();

    let run = Command::new("elixir")
        .arg(&harness)
        .arg(&pkg)
        .arg(&lib)
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&run.stdout);
    let stderr = String::from_utf8_lossy(&run.stderr);
    assert!(
        run.status.success()
            && stdout.contains("EVENTS_COMPILE_OK")
            && stdout.contains("RPC_RUN_OK")
            && stdout.contains("DG_RUN_OK"),
        "genquickstart carrier verification failed:\n--- stdout ---\n{stdout}\n--- stderr ---\n{stderr}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// The Elixir driver for `genquickstart_carriers_run_and_compile`. Argv is `[pkg, lib]`:
/// the staged package directory and the transport library's `lib/csilgen` source root.
/// It loads the library + generated modules, extracts the three transport code blocks
/// from `genquickstart.md`, runs RPC + Datagrams, and compile-checks Events. Structs are
/// built with `struct/2` (not `%Mod{}` literals) because the script is one compile unit
/// and the generated modules only exist after `Code.require_file` runs.
const GENQUICKSTART_HARNESS_ELIXIR: &str = r#"[pkg, lib] = System.argv()

for f <- ~w(transport/cbor.ex transport/status.ex transport/conventions.ex transport/carrier.ex transport/rpc.ex transport/datagrams.ex transport/events.ex transport.ex) do
  Code.require_file(Path.join(lib, f))
end

# Codec before the types whose to_cbor/from_cbor call it; then client + server.
Code.require_file(Path.join([pkg, "lib", "codec.gen.ex"]))
Code.require_file(Path.join([pkg, "lib", "types.gen.ex"]))
Code.require_file(Path.join([pkg, "lib", "client.gen.ex"]))
Code.require_file(Path.join([pkg, "lib", "server.gen.ex"]))

md = File.read!(Path.join(pkg, "genquickstart.md"))

blocks =
  Regex.scan(~r/```elixir\n(.*?)```/s, md)
  |> Enum.map(fn [_, b] -> b end)

rpc = Enum.find(blocks, &String.contains?(&1, "CsilRpcHttpCarrier"))
events = Enum.find(blocks, &String.contains?(&1, "TlsFrameCarrier"))
datagrams = Enum.find(blocks, &String.contains?(&1, "UdpDatagramCarrier"))

# --- Events: compile-check the carrier + session (no live peer to dial) ---
[events_mods, _] = String.split(events, "\nEventsSession.run(", parts: 2)
Code.compile_string(events_mods)
IO.puts("EVENTS_COMPILE_OK")

# --- RPC: compile the emitted carrier, then run the typed round-trip through an
#     in-process echo standing in for the HTTP carrier (lib RPC envelope included) ---
[rpc_carrier, _] = String.split(rpc, "\ntransport = CsilRpcHttpCarrier.new", parts: 2)
Code.compile_string(rpc_carrier)
IO.puts("RPC_CARRIER_COMPILE_OK")

defmodule EchoRpc do
  @behaviour Csilgen.Generated.Transport
  alias Csilgen.Transport.RPC
  defstruct []

  @impl true
  def call(%__MODULE__{}, service, op, req) when is_binary(req),
    do: round_trip(service, op, req).payload

  # get-user has a ServiceError arm, so the typed client asks for the variant.
  @impl true
  def call_reply(%__MODULE__{}, service, op, req) when is_binary(req) do
    resp = round_trip(service, op, req)
    {resp.variant, resp.payload}
  end

  defp round_trip(service, op, req) do
    # Build and parse the request through the library envelope the emitted carrier uses,
    # then echo the request payload back as an ok response the typed client decodes.
    envelope = RPC.encode_request(RPC.new_request(service, op, req))
    {:ok, dreq} = RPC.decode_request(envelope)
    body = RPC.encode_response(RPC.new_response_ok("user", dreq.payload))
    {:ok, resp} = RPC.decode_response(body)
    :ok = RPC.as_transport_error(resp)
    resp
  end
end

rpc_req = struct(Csilgen.Generated.User, name: "example", id: 7)
rpc_client = Csilgen.Generated.UserClient.new(struct(EchoRpc, []))
^rpc_req = Csilgen.Generated.UserClient.get_user(rpc_client, rpc_req)
IO.puts("RPC_RUN_OK")

# --- Datagrams: run the emitted :gen_udp carrier for real over a localhost UDP echo ---
[dg_carrier, _] = String.split(datagrams, "\nalias Csilgen.Transport.Datagrams", parts: 2)
Code.compile_string(dg_carrier)
IO.puts("DG_CARRIER_COMPILE_OK")

alias Csilgen.Transport.Datagrams

{:ok, srv} = :gen_udp.open(0, [:binary, active: false])
{:ok, srv_port} = :inet.port(srv)

spawn(fn ->
  {:ok, {addr, port, data}} = :gen_udp.recv(srv, 0, 5000)
  :gen_udp.send(srv, addr, port, data)
end)

{:ok, carrier} = UdpDatagramCarrier.open("localhost", srv_port)
dg_req = struct(Csilgen.Generated.User, name: "example", id: 9)
payload = Csilgen.Generated.User.to_cbor(dg_req)
datagram = Datagrams.encode_datagram(Datagrams.new_datagram(7, 0, payload))
{:ok, carrier} = UdpDatagramCarrier.send_datagram(carrier, datagram)

case UdpDatagramCarrier.recv_datagram(carrier) do
  {:ok, bytes, _carrier} ->
    {:ok, dg} = Datagrams.decode_datagram(bytes)
    ^dg_req = Csilgen.Generated.User.from_cbor(dg.payload)
    IO.puts("DG_RUN_OK")

  :empty ->
    raise "datagram echo did not arrive"
end
"#;

#[test]
fn genquickstart_intro_credits_transport_lib() {
    let out = process_generation(transports_package_input()).unwrap();
    let body = file(&out, "genquickstart.md");

    // Title + a deps install hint naming this package and the transport library.
    assert!(body.starts_with("# csilgen_client\n"));
    assert!(body.contains("{:csilgen_client,"));
    assert!(body.contains("csilgen_transport"));
    assert!(body.contains("not yet published"));
    // The intro credits the library for the envelope/framing/lifecycle and the
    // carrier-only contribution.
    assert!(body.contains("`csilgen_transport` library owns the"));
    assert!(body.contains("*carrier*"));
}

#[test]
fn genquickstart_rpc_section_uses_lib_envelope_over_http() {
    let out = process_generation(transports_package_input()).unwrap();
    let body = file(&out, "genquickstart.md");

    assert!(body.contains("## CSIL-RPC (HTTP)"));
    // The carrier implements the generated transport seam (the behaviour).
    assert!(body.contains("defmodule CsilRpcHttpCarrier do"));
    assert!(body.contains("@behaviour Csilgen.Generated.Transport"));
    assert!(body.contains("def call(%__MODULE__{} = carrier, service, op, req)"));
    // The spec has a ServiceError arm, so the carrier also returns the variant.
    assert!(body.contains("def call_reply(%__MODULE__{} = carrier, service, op, req)"));
    assert!(body.contains("{resp.variant, resp.payload}"));
    assert!(!body.contains("resolve_rpc_reply"));

    // The envelope is the library's RPC request/response — never hand-rolled.
    assert!(body.contains("alias Csilgen.Transport.RPC"));
    assert!(body.contains("RPC.encode_request(RPC.new_request(service, op, req))"));
    assert!(body.contains("RPC.decode_response(body)"));
    assert!(body.contains("RPC.as_transport_error(resp)"));

    // It POSTs to the CSIL-RPC endpoint over a plain :gen_tcp HTTP client (in
    // :kernel — runs under mix/releases with no extra_applications), not :inets/:httpc.
    assert!(body.contains("/csil/v1/rpc"));
    assert!(body.contains(":gen_tcp.connect("));
    assert!(body.contains("POST #{path} HTTP/1.1"));
    assert!(!body.contains(":httpc"));
    assert!(!body.contains(":inets"));

    // Client construction over the carrier + the first unary call with a generated
    // sample struct literal (required fields only, struct field atoms).
    assert!(body.contains("transport = CsilRpcHttpCarrier.new(\"http://localhost:5080\")"));
    assert!(body.contains("client = Csilgen.Generated.UserClient.new(transport)"));
    assert!(body.contains(
        "resp = Csilgen.Generated.UserClient.get_user(client, %Csilgen.Generated.User{name: \"example\", id: 0})"
    ));
}

#[test]
fn genquickstart_events_section_handshake_and_router_dispatch() {
    let out = process_generation(transports_package_input()).unwrap();
    let body = file(&out, "genquickstart.md");

    assert!(body.contains("## CSIL-Events (TLS)"));
    // A TLS frame carrier built on the library's length-prefix framing.
    assert!(body.contains("defmodule TlsFrameCarrier do"));
    assert!(body.contains("@behaviour Csilgen.Transport.Carrier"));
    // Framing carries an explicit max-frame limit so an operator can see and change the
    // guard without editing generated source (conventions doc §5).
    assert!(body.contains("Carrier.frame_length_prefixed(frame, @max_frame)"));
    assert!(body.contains("Carrier.read_length_prefixed(c.buffer, @max_frame)"));
    assert!(body.contains("@max_frame Csilgen.Transport.Conventions.max_frame_default()"));
    assert!(body.contains(":ssl.connect("));

    // The $hello / $hello-ack handshake via the library control plane.
    assert!(body.contains("Events.encode_hello(%Hello{versions: [1], profiles: [\"verbose\"]"));
    assert!(body.contains("Events.parse_profile(profile_name)"));
    // The $ping / $pong heartbeat answered with the library Heartbeat.
    assert!(body.contains("event: \"$ping\""));
    assert!(body.contains("Events.encode_heartbeat(%Heartbeat{nonce: nonce})"));

    // Dispatch into the generated server router + one outbound event via the encoder.
    assert!(body.contains("Csilgen.Generated.UserServer.encode_watch_user(ExampleCodec,"));
    assert!(
        body.contains("Csilgen.Generated.UserServer.route(ExampleHandler, ExampleCodec, ev.event")
    );
    assert!(body.contains("@behaviour Csilgen.Generated.UserServer"));
    assert!(body.contains("def watch_user(msg, _ctx)"));
    // The Codec seam is backed by the generated per-type helpers.
    assert!(body.contains("@behaviour Csilgen.Generated.Codec"));
    assert!(body.contains("def encode(value), do: value.__struct__.to_cbor(value)"));
    assert!(body.contains("def decode(data, type), do: type.from_cbor(data)"));
}

#[test]
fn genquickstart_datagrams_section_send_and_late_response() {
    let out = process_generation(transports_package_input()).unwrap();
    let body = file(&out, "genquickstart.md");

    assert!(body.contains("## CSIL-Datagrams (UDP)"));
    // A UDP datagram carrier over the stdlib :gen_udp.
    assert!(body.contains("defmodule UdpDatagramCarrier do"));
    assert!(body.contains(":gen_udp.open("));
    assert!(body.contains(":gen_udp.send("));

    // Encode the `->` request via the generated codec, wrap in the library's Datagram.
    assert!(body.contains("alias Csilgen.Transport.Datagrams"));
    assert!(body.contains("op_ord = 7"));
    assert!(body.contains("payload = Csilgen.Generated.User.to_cbor(req)"));
    assert!(body.contains("Datagrams.encode_datagram(Datagrams.new_datagram(op_ord, 0, payload))"));

    // The recv path decodes a late datagram into the RESPONSE type, with the "may
    // arrive later — or never" caveat.
    assert!(body.contains("Datagrams.decode_datagram(bytes)"));
    assert!(body.contains("resp = Csilgen.Generated.User.from_cbor(dg.payload)"));
    assert!(body.contains("MAY arrive later"));
    assert!(body.contains("synchronous response"));
}

#[test]
fn genquickstart_transports_option_selects_sections() {
    // A subset names only events: the RPC and Datagrams sections are suppressed.
    let mut input = transports_package_input();
    input.config.options.insert(
        "genquickstart_transports".to_string(),
        serde_json::json!(["events"]),
    );
    let out = process_generation(input).unwrap();
    let body = file(&out, "genquickstart.md");

    assert!(body.contains("## CSIL-Events (TLS)"));
    assert!(!body.contains("## CSIL-RPC (HTTP)"));
    assert!(!body.contains("## CSIL-Datagrams (UDP)"));
}

#[test]
fn genquickstart_no_channel_op_shows_handshake_note() {
    // The single-unary-op spec has no `<->` op: the Events section still shows the
    // handshake + heartbeat, with a note where the dispatch would go.
    let out = process_generation(readme_package_input()).unwrap();
    let body = file(&out, "genquickstart.md");

    assert!(body.contains("## CSIL-Events (TLS)"));
    assert!(body.contains("Events.encode_hello(%Hello{versions: [1], profiles: [\"verbose\"]})"));
    assert!(body.contains("no generated channel router"));
    // No router/handler dispatch is wired without a channel op.
    assert!(!body.contains("ExampleHandler"));
}

#[test]
fn package_readme_absent_without_package_mode() {
    // The flat (non-package) layout never ships a README.
    let mut input = transports_package_input();
    input.config.options = HashMap::new();
    let out = process_generation(input).unwrap();
    assert!(!out.files.iter().any(|f| f.path == "genquickstart.md"));
}

/// Build the corndogs `elixir-client` spec in package mode and prove the emitted Mix
/// project compiles: `mix compile` when Mix is present (no network — deps are empty),
/// else `elixirc` over `lib/` plus an `elixir`-side parse of `mix.exs`. Skips when no
/// Elixir toolchain is on PATH.
#[test]
fn elixir_package_compiles() {
    use std::process::Command;
    if Command::new("elixir").arg("--version").output().is_err() {
        eprintln!("skipping: no elixir on PATH");
        return;
    }
    let input = WasmGeneratorInput {
        csil_spec: corndogs_spec(),
        config: GeneratorConfig {
            target: "elixir-client".to_string(),
            output_dir: "/tmp".to_string(),
            options: opts(&[("emit_packages", serde_json::json!(["elixir"]))]),
        },
        generator_metadata: meta(),
    };
    let out = process_generation(input).unwrap();
    assert!(out.files.iter().any(|f| f.path == "mix.exs"));
    assert!(out.files.iter().all(|f| {
        // Every Elixir module is under lib/ in package mode; config files stay at root.
        !f.path.ends_with(".ex") || f.path.starts_with("lib/")
    }));

    let dir = std::env::temp_dir().join(format!("csilgen-elixir-pkg-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    for f in &out.files {
        let path = dir.join(&f.path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, &f.content).unwrap();
    }

    let have_mix = Command::new("mix")
        .arg("--version")
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false);

    // Prefer the real publish path: a `mix compile` of the project. MIX_ENV=prod and
    // empty deps keep it offline; clearing MIX_HOME/HOME-derived caches is unnecessary
    // because nothing is fetched.
    let compiled_via_mix = have_mix
        && Command::new("mix")
            .arg("compile")
            .current_dir(&dir)
            .env("MIX_ENV", "prod")
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false);

    if !compiled_via_mix {
        // Fallback for hosts without Mix/Hex: compile the lib modules directly and
        // confirm mix.exs is at least syntactically valid Elixir.
        let beam = dir.join("_beam");
        std::fs::create_dir_all(&beam).unwrap();
        let mut ec = Command::new("elixirc");
        ec.arg("-o").arg(&beam);
        for f in &out.files {
            if f.path.ends_with(".ex") {
                ec.arg(dir.join(&f.path));
            }
        }
        let r = ec.output().unwrap();
        assert!(
            r.status.success(),
            "elixirc failed:\n{}{}",
            String::from_utf8_lossy(&r.stdout),
            String::from_utf8_lossy(&r.stderr)
        );
        let parse = Command::new("elixir")
            .arg("-e")
            .arg("File.read!(\"mix.exs\") |> Code.string_to_quoted!()")
            .current_dir(&dir)
            .output()
            .unwrap();
        assert!(
            parse.status.success(),
            "mix.exs did not parse:\n{}",
            String::from_utf8_lossy(&parse.stderr)
        );
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn non_record_op_boundaries_get_client_methods() {
    let pos = || CsilPosition {
        line: 1,
        column: 1,
        offset: 0,
    };
    let alias = |name: &str| CsilRule {
        name: name.to_string(),
        rule_type: CsilRuleType::TypeDef(CsilTypeExpression::Builtin("text".to_string())),
        position: pos(),
        doc_comments: vec![],
    };
    let record = |name: &str, entries: Vec<CsilGroupEntry>| CsilRule {
        name: name.to_string(),
        rule_type: CsilRuleType::GroupDef(CsilGroupExpression {
            compact: false,
            entries,
        }),
        position: pos(),
        doc_comments: vec![],
    };
    let arr = CsilTypeExpression::Array {
        element_type: Box::new(CsilTypeExpression::Reference("Member".to_string())),
        occurrence: Some(CsilOccurrence::ZeroOrMore),
    };
    let map = CsilTypeExpression::Map {
        key: Box::new(CsilTypeExpression::Builtin("text".to_string())),
        value: Box::new(CsilTypeExpression::Builtin("text".to_string())),
        occurrence: None,
    };
    let ops = vec![
        // record -> record (the only shape the old filter kept)
        make_op(
            "create-member",
            "Member",
            CsilTypeExpression::Reference("Member".to_string()),
            CsilServiceDirection::Unidirectional,
            None,
        ),
        // scalar-id request -> record response
        make_op(
            "get-member",
            "MemberID",
            CsilTypeExpression::Reference("Member".to_string()),
            CsilServiceDirection::Unidirectional,
            None,
        ),
        // record request -> bare-array response
        make_op(
            "list-members",
            "ListMembersRequest",
            arr,
            CsilServiceDirection::Unidirectional,
            None,
        ),
        // scalar-id request -> scalar response
        make_op(
            "delete-task",
            "TaskID",
            CsilTypeExpression::Builtin("bool".to_string()),
            CsilServiceDirection::Unidirectional,
            None,
        ),
        // record request -> map response
        make_op(
            "member-names",
            "ListMembersRequest",
            map,
            CsilServiceDirection::Unidirectional,
            None,
        ),
    ];
    let mut input = service_input("MemberService", ops, None, "elixir-client");
    let rules = &mut input.csil_spec.rules;
    rules.insert(0, alias("MemberID"));
    rules.insert(1, alias("TaskID"));
    rules.insert(
        2,
        record(
            "Member",
            vec![
                bare_entry("id", CsilTypeExpression::Reference("MemberID".to_string())),
                bare_entry("name", CsilTypeExpression::Builtin("text".to_string())),
            ],
        ),
    );
    rules.insert(
        3,
        record(
            "ListMembersRequest",
            vec![optional_entry(
                "limit",
                CsilTypeExpression::Builtin("uint".to_string()),
            )],
        ),
    );

    let out = process_generation(input).unwrap();
    let client = file(&out, "client.gen.ex");

    // Every op gets a method now — scalar-id request, bare-array and scalar/map responses included.
    assert!(client.contains("def create_member(%__MODULE__{transport: transport}, req) do"));
    assert!(client.contains("def get_member(%__MODULE__{transport: transport}, req) do"));
    assert!(client.contains("def list_members(%__MODULE__{transport: transport}, req) do"));
    assert!(client.contains("def delete_task(%__MODULE__{transport: transport}, req) do"));
    assert!(client.contains("def member_names(%__MODULE__{transport: transport}, req) do"));
    // No op is dropped with a note anymore.
    assert!(!client.contains("handle it manually"));
    assert!(!client.contains("non-record payload"));
    // Record boundary keeps its module's to_cbor/from_cbor wrappers, byte-for-byte unchanged.
    assert!(client.contains("Csilgen.Generated.Member.to_cbor(req)"));
    assert!(client.contains("Csilgen.Generated.Member.from_cbor(resp)"));
    // Non-record boundaries ride per-op helpers over the shared value codec.
    assert!(client.contains(concat!(
        "  defp encode_get_member_request(req) do\n",
        "    Csilgen.Generated.Cbor.encode({:text, req})\n",
        "  end"
    )));
    assert!(client.contains("defp decode_list_members_response(csil_bytes) do"));
    assert!(client.contains("defp decode_delete_task_response(csil_bytes) do"));
    assert!(client.contains("decode_member_names_response(resp)"));
    // Non-record response @specs map to their real shapes, not a record `.t()`. The
    // list_members spec overflows 98 cols flat, so mix wraps after `::`.
    assert!(client.contains(concat!(
        "@spec list_members(t(), Csilgen.Generated.ListMembersRequest.t()) ::\n",
        "          [Csilgen.Generated.Member.t()]"
    )));
    assert!(client.contains(":: boolean()"));
}

// The generated structs are built with `struct/2` rather than `%Mod{}` literals:
// a script is compiled as one unit, so a `%Mod{}` literal would expand at compile
// time before `Code.require_file` has loaded the generated modules; `struct/2`
// resolves the module at runtime instead.
const CODEC_DRIVER_ELIXIR: &str = r#"# Load the codec before the types (whose to_cbor calls it) and the client.
Code.require_file("codec.gen.ex", __DIR__)
Code.require_file("types.gen.ex", __DIR__)
Code.require_file("client.gen.ex", __DIR__)

alias Csilgen.Generated.Task
alias Csilgen.Generated.SubmitTaskRequest
alias Csilgen.Generated.CorndogsClient
alias Csilgen.Generated.Note

defmodule Loopback do
  @moduledoc "A byte-loopback transport: decode the request, re-encode its task."
  defstruct []

  def call(%Loopback{}, _service, _op, _req_bytes),
    do: raise("submit-task has two reply arms, so it must use call_reply")

  def call_reply(%Loopback{}, _service, _op, req_bytes) do
    req = Csilgen.Generated.SubmitTaskRequest.from_cbor(req_bytes)
    {"Task", Csilgen.Generated.Task.to_cbor(req.task)}
  end
end

payload = <<0xDE, 0xAD, 0xBE>>

task =
  struct(Task,
    uuid: "u-123",
    current_state: "PENDING",
    payload: payload,
    priority: 7,
    labels: %{"a" => 1, "b" => 2},
    tags: ["x", "y"],
    metrics: %{"hits" => 10, "misses" => 2},
    notes: %{"n1" => struct(Note, body: "first"), "n2" => struct(Note, body: "second")}
  )

# Direct codec round-trip through the struct.
back = Task.from_cbor(Task.to_cbor(task))
true = back.uuid == "u-123"
true = back.current_state == "PENDING"
true = back.payload == payload
true = back.priority == 7
true = back.labels == %{"a" => 1, "b" => 2}
true = back.tags == ["x", "y"]

# A named map alias (StringInt64Map = {* text => int}) used to be stubbed to nil;
# its entries must survive the round-trip intact.
true = back.metrics == %{"hits" => 10, "misses" => 2}

# A map-of-record alias (NoteMap = {* text => Note}): each value rehydrates as a
# Note struct through the referenced record's codec.
true = back.notes["n1"].body == "first"
true = back.notes["n2"].body == "second"

# An absent optional must round-trip to nil (omitted from the wire map).
task2 = struct(task, priority: nil)
back2 = Task.from_cbor(Task.to_cbor(task2))
true = back2.priority == nil

# Nested record round-trip.
req = struct(SubmitTaskRequest, task: task, queue: "default")
rback = SubmitTaskRequest.from_cbor(SubmitTaskRequest.to_cbor(req))
true = rback.task.uuid == "u-123"
true = rback.queue == "default"

# Typed client over the loopback byte carrier.
client = CorndogsClient.new(struct(Loopback, []))
result = CorndogsClient.submit_task(client, req)
true = result.uuid == "u-123"
true = result.payload == payload
true = result.priority == 7

IO.puts("ok")
"#;

/// `DateTime.from_iso8601` accepts a space separator and a comma fraction, so the
/// timestamp codec must check the wire shape itself and refuse what it cannot hold.
#[test]
fn timestamp_codec_is_strict_and_canonical() {
    let out = process_generation(group_input(
        "Stamp",
        vec![bare_entry(
            "at",
            CsilTypeExpression::Builtin("timestamp".into()),
        )],
        HashMap::new(),
    ))
    .unwrap();
    let types = file(&out, "types.gen.ex");
    assert!(
        types.contains("Csilgen.Generated.Cbor.enc_timestamp(v.at)"),
        "{types}"
    );
    assert!(
        types.contains("Csilgen.Generated.Cbor.as_timestamp("),
        "{types}"
    );
    let codec = file(&out, "codec.gen.ex");
    assert!(!codec.contains("DateTime.from_iso8601("));
    assert!(codec.contains("timestamp fraction exceeds microseconds"));

    let have = std::process::Command::new("elixir")
        .arg("--version")
        .output()
        .is_ok();
    if !have {
        eprintln!("skipping: no elixir on PATH");
        return;
    }
    let dir = std::env::temp_dir().join(format!("csilgen-elixir-ts-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    for f in &out.files {
        std::fs::write(dir.join(&f.path), &f.content).unwrap();
    }
    std::fs::write(dir.join("driver.exs"), TIMESTAMP_DRIVER_ELIXIR).unwrap();
    let run = std::process::Command::new("elixir")
        .arg(dir.join("driver.exs"))
        .output()
        .unwrap();
    assert!(
        run.status.success(),
        "elixir timestamp check failed:\n{}{}",
        String::from_utf8_lossy(&run.stdout),
        String::from_utf8_lossy(&run.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&run.stdout).trim(), "ok");
    let _ = std::fs::remove_dir_all(&dir);
}

const TIMESTAMP_DRIVER_ELIXIR: &str = r#"Code.require_file("codec.gen.ex", __DIR__)
Code.require_file("types.gen.ex", __DIR__)

alias Csilgen.Generated.{Cbor, Stamp}

round = fn text ->
  stamp = Stamp.from_cbor_value({:map, [{{:text, "at"}, {:tag, 0, {:text, text}}}]})
  {:tag, 0, {:text, out}} = Cbor.enc_timestamp(stamp.at)
  out
end

"2000-02-29T12:00:00.500Z" = round.("2000-02-29T13:30:00.5+01:30")
"2000-02-29T12:00:00.000500Z" = round.("2000-02-29t12:00:00.000500z")
"2000-02-29T12:00:00Z" = round.("2000-02-29T12:00:00.000Z")

for bad <- [
      "2000-02-29 12:00:00Z",
      "2000-02-29T23:59:60Z",
      "2001-02-29T12:00:00Z",
      "2000-02-29T12:00:00,5Z",
      "2000-02-29T12:00:00.000000001Z",
      "2000-02-29T12:00:00",
      "0001-01-01T00:30:00+01:00"
    ] do
  try do
    Cbor.as_timestamp({:tag, 0, {:text, bad}})
    raise "accepted #{bad}"
  rescue
    e in RuntimeError -> reraise e, __STACKTRACE__
    _ -> :ok
  end
end

IO.puts("ok")
"#;

/// `cddl_time` shares `timestamp`'s `DateTime` but rides as tag-1 epoch seconds with
/// the contract's six-digit rounding.
#[test]
fn cddl_time_codec_is_tag_one_epoch_seconds() {
    let out = process_generation(group_input(
        "Moment",
        vec![bare_entry(
            "at",
            CsilTypeExpression::Builtin("cddl_time".into()),
        )],
        HashMap::new(),
    ))
    .unwrap();
    let types = file(&out, "types.gen.ex");
    assert!(
        types.contains("Csilgen.Generated.Cbor.enc_cddl_time(v.at)"),
        "{types}"
    );
    assert!(
        types.contains("Csilgen.Generated.Cbor.as_cddl_time("),
        "{types}"
    );
    assert!(types.contains("at: DateTime.t()"), "{types}");

    let have = std::process::Command::new("elixir")
        .arg("--version")
        .output()
        .is_ok();
    if !have {
        eprintln!("skipping: no elixir on PATH");
        return;
    }
    let dir = std::env::temp_dir().join(format!("csilgen-elixir-cddl-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    for f in &out.files {
        std::fs::write(dir.join(&f.path), &f.content).unwrap();
    }
    std::fs::write(dir.join("driver.exs"), CDDL_TIME_DRIVER_ELIXIR).unwrap();
    let run = std::process::Command::new("elixir")
        .arg(dir.join("driver.exs"))
        .output()
        .unwrap();
    assert!(
        run.status.success(),
        "elixir cddl_time check failed:\n{}{}",
        String::from_utf8_lossy(&run.stdout),
        String::from_utf8_lossy(&run.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&run.stdout).trim(), "ok");
    let _ = std::fs::remove_dir_all(&dir);
}

const CDDL_TIME_DRIVER_ELIXIR: &str = r##"Code.require_file("codec.gen.ex", __DIR__)
Code.require_file("types.gen.ex", __DIR__)

alias Csilgen.Generated.{Cbor, Moment}

hexed = fn dt -> Base.encode16(Cbor.encode(Moment.to_cbor_value(struct(Moment, at: dt))), case: :lower) end
decoded = fn hex -> Moment.from_cbor(Base.decode16!(hex, case: :lower)).at end
at = fn text ->
  {:ok, dt, _} = DateTime.from_iso8601(text)
  dt
end

"a1626174c11a38bbb4c0" = hexed.(at.("2000-02-29T13:00:00+01:00"))
"a1626174c1fbbfe0000000000000" = hexed.(at.("1969-12-31T23:59:59.5Z"))
"a1626174c120" = hexed.(at.("1969-12-31T23:59:59Z"))
# A binary64 whole-second float re-encodes as the shortest integer.
true = decoded.("a1626174c1fb41cc5dda60000000") == at.("2000-02-29T12:00:00Z")
# Half and single precision content widen to binary64.
true = decoded.("a1626174c1f93c00") == at.("1970-01-01T00:00:01Z")
true = decoded.("a1626174c1fa3fc00000") == at.("1970-01-01T00:00:01.500Z")
true = decoded.("a1626174c1fbbfe0000000000000") == at.("1969-12-31T23:59:59.500Z")

for bad <- [
      # tag 0 text, no tag, tag 2, true, null, text, bytes, array
      "a1626174c074323030302d30322d32395431323a30303a30305a",
      "a16261741a38bbb4c0",
      "a1626174c21a38bbb4c0",
      "a1626174c1f5",
      "a1626174c1f6",
      "a1626174c16131",
      "a1626174c14131",
      "a1626174c18101",
      # half NaN, binary64 infinity, u64 max, most negative nint, one past the end, 1e300
      "a1626174c1f97e00",
      "a1626174c1fb7ff0000000000000",
      "a1626174c11bffffffffffffffff",
      "a1626174c13bffffffffffffffff",
      "a1626174c11b0000003afff44180",
      "a1626174c1fb7e37e43c8800759c"
    ] do
  try do
    decoded.(bad)
    raise "accepted #{bad}"
  rescue
    e in RuntimeError -> if e.message =~ "accepted", do: reraise(e, __STACKTRACE__), else: :ok
    _ -> :ok
  end
end

IO.puts("ok")
"##;

/// A spec with no multi-arm operation keeps the one-callback seam unchanged.
#[test]
fn single_arm_spec_keeps_the_call_only_seam() {
    let out = process_generation(service_input(
        "Echo",
        vec![make_op(
            "ping",
            "Ping",
            CsilTypeExpression::Builtin("text".into()),
            CsilServiceDirection::Unidirectional,
            None,
        )],
        None,
        "elixir-client",
    ))
    .unwrap();
    let client = file(&out, "client.gen.ex");
    assert!(client.contains("@callback call(t()"), "{client}");
    assert!(!client.contains("call_reply"), "{client}");
}

#[test]
fn reserved_rule_name_is_renamed_but_keeps_its_wire_variant() {
    let reply = CsilTypeExpression::Choice(vec![
        CsilTypeExpression::Reference("Req".to_string()),
        CsilTypeExpression::Reference("Transport".to_string()),
    ]);
    let mut input = service_input(
        "Svc",
        vec![make_op(
            "op",
            "Req",
            reply,
            CsilServiceDirection::Unidirectional,
            None,
        )],
        None,
        "elixir-client",
    );
    for name in ["Req", "Transport"] {
        let record = group_input(
            name,
            vec![bare_entry(
                "code",
                CsilTypeExpression::Builtin("uint".to_string()),
            )],
            HashMap::new(),
        );
        input.csil_spec.rules.extend(record.csil_spec.rules);
    }
    let out = process_generation(input).unwrap();
    let types = file(&out, "types.gen.ex");
    assert!(types.contains("defmodule Csilgen.Generated.TransportType do"));
    assert!(!types.contains("defmodule Csilgen.Generated.Transport do"));
    let codec = file(&out, "codec.gen.ex");
    assert!(codec.contains("defmodule Csilgen.Generated.TransportTypeRefusal do"));
    assert!(codec.contains("{\"Transport\", encode("));
    assert!(codec.contains("def resolve_rpc_reply(\"Svc\", \"op\", \"Transport\", payload) do"));
    assert!(codec.contains("raise Csilgen.Generated.TransportTypeRefusal, value: value"));
}

/// The channel router builds the framework `ServiceError` with `code` and
/// `message`, so a spec's `ServiceError` of that shape is kept and any other
/// shape is renamed out of the framework's way.
#[test]
fn spec_service_error_yields_to_the_channel_router_only_when_its_shape_differs() {
    for (second_field, renamed) in [("message", false), ("detail", true)] {
        let mut input = service_input(
            "Chat",
            vec![make_op(
                "talk",
                "Msg",
                CsilTypeExpression::Reference("Msg".to_string()),
                CsilServiceDirection::Bidirectional,
                None,
            )],
            None,
            "elixir-server",
        );
        let text = || CsilTypeExpression::Builtin("text".to_string());
        let records = [
            group_input("Msg", vec![bare_entry("body", text())], HashMap::new()),
            group_input(
                "ServiceError",
                vec![
                    bare_entry("code", CsilTypeExpression::Builtin("int".to_string())),
                    bare_entry(second_field, text()),
                ],
                HashMap::new(),
            ),
        ];
        for record in records {
            input.csil_spec.rules.extend(record.csil_spec.rules);
        }
        let out = process_generation(input).unwrap();
        let types = file(&out, "types.gen.ex");
        let server = file(&out, "server.gen.ex");
        assert_eq!(
            types.contains("defmodule Csilgen.Generated.ServiceErrorType do"),
            renamed
        );
        assert_eq!(
            server.contains("defmodule Csilgen.Generated.ServiceError do"),
            renamed
        );
    }
}

/// `Msg / ServiceError / [* text]` is not an RPC reply (one arm has no variant name),
/// so the whole union is the payload: it becomes the named union `ChatAskOutput`, and
/// no arm is dropped, whether the spec's `ServiceError` kept its name or was renamed
/// out of the channel router's way.
#[test]
fn mixed_output_union_keeps_every_arm() {
    let cases = [
        (
            "ServiceError",
            "message",
            "Csilgen.Generated.ServiceError.t()",
        ),
        (
            "ServiceError",
            "detail",
            "Csilgen.Generated.ServiceErrorType.t()",
        ),
        (
            "Transport",
            "message",
            "Csilgen.Generated.TransportType.t()",
        ),
    ];
    for (error_rule, second_field, kept) in cases {
        let output = CsilTypeExpression::Choice(vec![
            CsilTypeExpression::Reference("Msg".to_string()),
            CsilTypeExpression::Reference(error_rule.to_string()),
            CsilTypeExpression::Array {
                element_type: Box::new(CsilTypeExpression::Builtin("text".to_string())),
                occurrence: None,
            },
        ]);
        let msg = || CsilTypeExpression::Reference("Msg".to_string());
        let mut input = service_input(
            "Chat",
            vec![
                make_op(
                    "talk",
                    "Msg",
                    msg(),
                    CsilServiceDirection::Bidirectional,
                    None,
                ),
                make_op(
                    "ask",
                    "Msg",
                    output,
                    CsilServiceDirection::Unidirectional,
                    None,
                ),
            ],
            None,
            "elixir-server",
        );
        let text = || CsilTypeExpression::Builtin("text".to_string());
        let records = [
            group_input("Msg", vec![bare_entry("body", text())], HashMap::new()),
            group_input(
                error_rule,
                vec![
                    bare_entry("code", CsilTypeExpression::Builtin("int".to_string())),
                    bare_entry(second_field, text()),
                ],
                HashMap::new(),
            ),
        ];
        for record in records {
            input.csil_spec.rules.extend(record.csil_spec.rules);
        }
        let out = process_generation(input).unwrap();
        let server = file(&out, "server.gen.ex");
        let start = server.find("@callback ask(").expect("ask callback");
        let ok_start = start + server[start..].find("{:ok,").unwrap();
        let ok_end = ok_start + server[ok_start..].find("{:error,").unwrap();
        let ok = &server[ok_start..ok_end];
        assert!(ok.contains("Csilgen.Generated.ChatAskOutput.t()"), "{ok}");
        let types = file(&out, "types.gen.ex");
        let start = types
            .find("defmodule Csilgen.Generated.ChatAskOutput do")
            .expect("named output union");
        let union = &types[start..start + types[start..].find("@doc").unwrap()];
        assert!(union.contains("Csilgen.Generated.Msg.t()"), "{union}");
        assert!(union.contains("[String.t()]"), "{union}");
        assert!(union.contains(kept), "{union}");
    }
}

/// `Svc.get: Holder -> Holder / <error_arm>` over `Holder = { <field>: <rule> }`
/// records, one record per name in `records`.
fn clash_input(records: &[&str], error_arm: &str) -> WasmGeneratorInput {
    let reply = CsilTypeExpression::Choice(vec![
        CsilTypeExpression::Reference("Holder".to_string()),
        CsilTypeExpression::Reference(error_arm.to_string()),
    ]);
    let mut input = service_input(
        "Svc",
        vec![make_op(
            "get",
            "Holder",
            reply,
            CsilServiceDirection::Unidirectional,
            None,
        )],
        None,
        "elixir-client",
    );
    let fields = records
        .iter()
        .enumerate()
        .map(|(i, name)| {
            bare_entry(
                &format!("f{i}"),
                CsilTypeExpression::Reference(name.to_string()),
            )
        })
        .collect();
    let mut rules = vec![group_input("Holder", fields, HashMap::new())];
    for name in records {
        let code = CsilTypeExpression::Builtin("uint".to_string());
        rules.push(group_input(
            name,
            vec![bare_entry("code", code)],
            HashMap::new(),
        ));
    }
    for rule in rules {
        input.csil_spec.rules.extend(rule.csil_spec.rules);
    }
    input
}

#[test]
fn rule_named_like_a_derived_module_is_renamed() {
    let out = process_generation(clash_input(&["Foo", "FooRefusal", "SvcClient"], "Foo")).unwrap();
    let types = file(&out, "types.gen.ex");
    assert!(types.contains("defmodule Csilgen.Generated.FooRefusalType do"));
    assert!(types.contains("defmodule Csilgen.Generated.SvcClientType do"));
    let codec = file(&out, "codec.gen.ex");
    assert!(codec.contains("defmodule Csilgen.Generated.FooRefusal do"));
    assert!(codec.contains("{\"Foo\", encode(Csilgen.Generated.Foo.to_cbor_value(value))}"));
    assert!(file(&out, "client.gen.ex").contains("defmodule Csilgen.Generated.SvcClient do"));
}

#[test]
fn rules_with_the_same_module_or_function_name_are_told_apart() {
    let out = process_generation(clash_input(
        &["Value", "value", "UserId", "UserID"],
        "value",
    ))
    .unwrap();
    let types = file(&out, "types.gen.ex");
    for module in ["Value", "ValueType", "UserId", "UserIDType"] {
        assert!(
            types.contains(&format!("defmodule Csilgen.Generated.{module} do")),
            "{module}"
        );
    }
    let codec = file(&out, "codec.gen.ex");
    assert!(
        codec.contains("{\"value\", encode(Csilgen.Generated.ValueType.to_cbor_value(value))}")
    );
    assert!(codec.contains("def resolve_rpc_reply(\"Svc\", \"get\", \"value\", payload) do"));
    assert!(codec.contains("raise Csilgen.Generated.ValueTypeRefusal, value: value"));
}

#[test]
fn renamed_rules_are_reported_as_warnings() {
    let out = process_generation(clash_input(&["Value", "value", "Cbor"], "value")).unwrap();
    let messages: Vec<&str> = out.warnings.iter().map(|w| w.message.as_str()).collect();
    assert_eq!(messages.len(), 2, "{messages:?}");
    assert!(
        messages
            .iter()
            .any(|m| m.contains("`value` is generated as `valueType` for elixir-client"))
    );
    assert!(
        messages
            .iter()
            .any(|m| m.contains("`Cbor` is generated as `CborType` for elixir-client"))
    );
}

fn pos() -> CsilPosition {
    CsilPosition {
        line: 1,
        column: 1,
        offset: 0,
    }
}

fn rref(name: &str) -> CsilTypeExpression {
    CsilTypeExpression::Reference(name.to_string())
}

fn builtin(name: &str) -> CsilTypeExpression {
    CsilTypeExpression::Builtin(name.to_string())
}

fn rule(name: &str, rule_type: CsilRuleType) -> CsilRule {
    CsilRule {
        name: name.to_string(),
        rule_type,
        position: pos(),
        doc_comments: vec![],
    }
}

fn record(name: &str, fields: &[(&str, CsilTypeExpression)]) -> CsilRule {
    rule(
        name,
        CsilRuleType::GroupDef(CsilGroupExpression {
            compact: false,
            entries: fields
                .iter()
                .map(|(field, ty)| bare_entry(field, ty.clone()))
                .collect(),
        }),
    )
}

fn unary(
    name: &str,
    input: CsilTypeExpression,
    output: CsilTypeExpression,
) -> CsilServiceOperation {
    CsilServiceOperation {
        input_type: input,
        ..make_op(name, "", output, CsilServiceDirection::Unidirectional, None)
    }
}

fn service(name: &str, operations: Vec<CsilServiceOperation>) -> CsilRule {
    rule(
        name,
        CsilRuleType::ServiceDef(CsilServiceDefinition {
            operations,
            wire_id: None,
        }),
    )
}

fn spec_input(rules: Vec<CsilRule>, target: &str) -> WasmGeneratorInput {
    let service_count = rules
        .iter()
        .filter(|r| matches!(r.rule_type, CsilRuleType::ServiceDef(_)))
        .count();
    WasmGeneratorInput {
        csil_spec: CsilSpecSerialized {
            rules,
            source_content: None,
            service_count,
            fields_with_metadata_count: 0,
            declared_names: Default::default(),
        },
        config: GeneratorConfig {
            target: target.to_string(),
            output_dir: "/tmp".to_string(),
            options: HashMap::new(),
        },
        generator_metadata: meta(),
    }
}

/// Load every generated module into `elixir` and run `driver` after them. `None`
/// when no `elixir` is on PATH; otherwise the script's stdout, after asserting that
/// it exited cleanly and printed no compiler warning.
fn run_generated_elixir(out: &WasmGeneratorOutput, tag: &str, driver: &str) -> Option<String> {
    use std::process::Command;
    if Command::new("elixir").arg("--version").output().is_err() {
        eprintln!("skipping: no elixir on PATH");
        return None;
    }
    let dir = std::env::temp_dir().join(format!("csilgen-elixir-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let mut script = String::new();
    for name in ["codec", "types", "client", "server", "validation"] {
        let path = format!("{name}.gen.ex");
        if let Some(f) = out.files.iter().find(|f| f.path == path) {
            std::fs::write(dir.join(&path), &f.content).unwrap();
        }
    }
    // One parallel require resolves the modules' calls into each other, so a warning
    // left over is a real one.
    script.push_str(
        "{:ok, _, _} =\n  Kernel.ParallelCompiler.require(Path.wildcard(Path.join(__DIR__, \"*.gen.ex\")),\n    return_diagnostics: true\n  )\n",
    );
    script.push_str(driver);
    std::fs::write(dir.join("driver.exs"), script).unwrap();
    let run = Command::new("elixir")
        .arg(dir.join("driver.exs"))
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&run.stdout).to_string();
    let stderr = String::from_utf8_lossy(&run.stderr).to_string();
    assert!(
        run.status.success() && !stderr.contains("warning"),
        "generated Elixir failed to load or run:\n{stdout}\n{stderr}"
    );
    let _ = std::fs::remove_dir_all(&dir);
    Some(stdout)
}

fn defmodule_count(out: &WasmGeneratorOutput, module: &str) -> usize {
    let needle = format!("defmodule {module} do");
    out.files
        .iter()
        .map(|f| f.content.matches(&needle).count())
        .sum()
}

/// The linkkeys request: an op whose boundaries are its own records. Elixir derives
/// no module from an operation, so the records keep their names and are declared
/// once, for every surface.
#[test]
fn op_boundary_records_keep_their_names() {
    for target in ["elixir", "elixir-client"] {
        let rules = vec![
            record(
                "RpIssueAttestationRequest",
                &[
                    ("claim_type", builtin("text")),
                    ("claim_value", builtin("bytes")),
                ],
            ),
            record(
                "RpIssueAttestationResponse",
                &[("deposited", builtin("bool"))],
            ),
            service(
                "Rp",
                vec![unary(
                    "issue-attestation",
                    rref("RpIssueAttestationRequest"),
                    rref("RpIssueAttestationResponse"),
                )],
            ),
        ];
        let out = process_generation(spec_input(rules, target)).unwrap();
        assert!(out.warnings.is_empty(), "{target}: {:?}", out.warnings);
        assert_eq!(
            defmodule_count(&out, "Csilgen.Generated.RpIssueAttestationRequest"),
            1
        );
        run_generated_elixir(&out, &format!("rp-{target}"), "IO.puts(\"ok\")\n");
    }
}

/// The request's second schema. A `MemberID` boundary gets a private per-op helper
/// inside the client module (`encode_get_member_request/1`), which cannot clash with a
/// type module, so Elixir has no real clash here and renames nothing.
#[test]
fn per_op_helpers_never_clash_with_type_modules() {
    let rules = vec![
        rule("MemberID", CsilRuleType::TypeDef(builtin("text"))),
        record("MemberGetMemberRequest", &[("id", builtin("text"))]),
        service(
            "Member",
            vec![unary("get-member", rref("MemberID"), rref("MemberID"))],
        ),
    ];
    let out = process_generation(spec_input(rules, "elixir-client")).unwrap();
    assert!(out.warnings.is_empty(), "{:?}", out.warnings);
    assert!(file(&out, "client.gen.ex").contains("defp encode_get_member_request(req) do"));
    assert_eq!(
        defmodule_count(&out, "Csilgen.Generated.MemberGetMemberRequest"),
        1
    );
    run_generated_elixir(&out, "member", "IO.puts(\"ok\")\n");
}

/// A rule named like a derived module is renamed only when this run emits that
/// module: `RpClient` clashes with the client surface, not with a server-only or a
/// types-only build.
#[test]
fn derived_module_names_are_reserved_only_when_emitted() {
    let rules = || {
        vec![
            record("RpClient", &[("id", builtin("text"))]),
            record("Ping", &[("id", builtin("text"))]),
            service("Rp", vec![unary("ping", rref("Ping"), rref("RpClient"))]),
        ]
    };
    let out = process_generation(spec_input(rules(), "elixir-client")).unwrap();
    assert_eq!(out.warnings.len(), 1, "{:?}", out.warnings);
    assert!(
        out.warnings[0]
            .message
            .contains("`RpClient` is generated as `RpClientType`")
    );
    assert_eq!(defmodule_count(&out, "Csilgen.Generated.RpClient"), 1);
    assert_eq!(defmodule_count(&out, "Csilgen.Generated.RpClientType"), 1);
    run_generated_elixir(&out, "rpclient", "IO.puts(\"ok\")\n");
    for target in ["elixir", "elixir-typesonly"] {
        let out = process_generation(spec_input(rules(), target)).unwrap();
        assert!(out.warnings.is_empty(), "{target}: {:?}", out.warnings);
        assert_eq!(defmodule_count(&out, "Csilgen.Generated.RpClient"), 1);
    }
}

/// `UserSvc` and `user-svc` are one Elixir identifier. The second service gets other
/// module names, and both keep their declared names on the wire.
#[test]
fn clashing_service_identifiers_keep_their_wire_names() {
    let rules = vec![
        record("Ping", &[("id", builtin("text"))]),
        service("UserSvc", vec![unary("ping", rref("Ping"), rref("Ping"))]),
        service("user-svc", vec![unary("ping", rref("Ping"), rref("Ping"))]),
    ];
    let mut input = spec_input(rules, "elixir-client");
    input.config.options = opts(&[("emit_packages", serde_json::json!(["elixir"]))]);
    let out = process_generation(input).unwrap();
    assert!(
        out.warnings.iter().any(|w| w
            .message
            .contains("service `user-svc` is generated as `user-svc2`")),
        "{:?}",
        out.warnings
    );
    let client = file(&out, "lib/client.gen.ex");
    assert!(client.contains("defmodule Csilgen.Generated.UserSvcClient do"));
    assert!(client.contains("defmodule Csilgen.Generated.UserSvc2Client do"));
    assert!(client.contains("\"UserSvc\""));
    assert!(client.contains("\"user-svc\""));
    assert!(!client.contains("\"user-svc2\""));
    let server = file(&out, "lib/server.gen.ex");
    assert!(server.contains("defmodule Csilgen.Generated.UserSvc2Server do"));
    let flat = WasmGeneratorOutput {
        files: out
            .files
            .iter()
            .filter(|f| f.path.ends_with(".gen.ex"))
            .map(|f| GeneratedFile {
                path: f.path.trim_start_matches("lib/").to_string(),
                content: f.content.clone(),
            })
            .collect(),
        ..out
    };
    let driver = r##"
defmodule Recorder do
  defstruct [:pid]
  def call(%{pid: pid}, service, method, req) do
    send(pid, {:wire, service, method})
    req
  end
end

ping = struct(Csilgen.Generated.Ping, id: "x")
t = struct(Recorder, pid: self())
^ping = Csilgen.Generated.UserSvcClient.ping(Csilgen.Generated.UserSvcClient.new(t), ping)
^ping = Csilgen.Generated.UserSvc2Client.ping(Csilgen.Generated.UserSvc2Client.new(t), ping)
receive do {:wire, s, m} -> IO.puts("#{s}/#{m}") end
receive do {:wire, s, m} -> IO.puts("#{s}/#{m}") end
"##;
    if let Some(stdout) = run_generated_elixir(&flat, "svc-clash", driver) {
        assert_eq!(stdout, "UserSvc/ping\nuser-svc/ping\n");
    }
}

/// A name the hoister invents goes through the reserved-name check like any rule:
/// the inline record of field `refusal` on `Bad` is `Bad_refusal`, the same module as
/// the `BadRefusal` exception of the `Bad` reply arm, so the synthesized rule is
/// renamed and the user's rules keep their names.
#[test]
fn hoisted_names_are_checked_against_derived_modules() {
    let inline = CsilTypeExpression::Group(CsilGroupExpression {
        compact: false,
        entries: vec![bare_entry("x", builtin("int"))],
    });
    let rules = vec![
        record("Good", &[("v", builtin("int"))]),
        record("Bad", &[("refusal", inline)]),
        service(
            "S",
            vec![unary(
                "go",
                rref("Good"),
                CsilTypeExpression::Choice(vec![rref("Good"), rref("Bad")]),
            )],
        ),
    ];
    let out = process_generation(spec_input(rules, "elixir-client")).unwrap();
    assert_eq!(out.warnings.len(), 1, "{:?}", out.warnings);
    assert!(
        out.warnings[0]
            .message
            .contains("`Bad_refusal` is generated as `Bad_refusalType`"),
        "{:?}",
        out.warnings
    );
    assert_eq!(defmodule_count(&out, "Csilgen.Generated.BadRefusal"), 1);
    assert_eq!(defmodule_count(&out, "Csilgen.Generated.BadRefusalType"), 1);
    assert_eq!(defmodule_count(&out, "Csilgen.Generated.Bad"), 1);
    run_generated_elixir(&out, "hoist-clash", "IO.puts(\"ok\")\n");
}

/// The shapes of `tests/interop/wire-vectors/wire.csil` after `//=` merging: a record
/// union, dynamic maps, and an op output with an inline map arm.
fn wire_vector_rules() -> Vec<CsilRule> {
    let map = |k: &str, v: &str| CsilTypeExpression::Map {
        key: Box::new(builtin(k)),
        value: Box::new(builtin(v)),
        occurrence: None,
    };
    let group = |fields: &[(&str, &str)]| {
        CsilTypeExpression::Group(CsilGroupExpression {
            compact: false,
            entries: fields
                .iter()
                .map(|(f, t)| bare_entry(f, builtin(t)))
                .collect(),
        })
    };
    vec![
        rule("Counts", CsilRuleType::TypeDef(map("text", "int"))),
        rule("Labels", CsilRuleType::TypeDef(map("int", "text"))),
        record(
            "Holder",
            &[("counts", rref("Counts")), ("labels", rref("Labels"))],
        ),
        rule(
            "Contact",
            CsilRuleType::TypeDef(CsilTypeExpression::Choice(vec![
                group(&[("id", "int"), ("name", "text")]),
                group(&[("id", "int")]),
                group(&[("email", "text")]),
            ])),
        ),
        record("Err", &[("message", builtin("text"))]),
        service(
            "Lookup",
            vec![unary(
                "read-counts",
                rref("Holder"),
                CsilTypeExpression::Choice(vec![map("text", "int"), rref("Err")]),
            )],
        ),
    ]
}

/// The mixed output is the named union `LookupReadCountsOutput` with both arms, in
/// the client and in the server behaviour.
#[test]
fn mixed_op_output_is_a_named_union_with_every_arm() {
    let mut input = spec_input(wire_vector_rules(), "elixir");
    input.config.options = opts(&[("emit_packages", serde_json::json!(["elixir"]))]);
    let out = process_generation(input).unwrap();
    let types = file(&out, "lib/types.gen.ex");
    assert!(
        types.contains(
            "@type t :: %{optional(String.t()) => integer()} | Csilgen.Generated.Err.t()"
        )
    );
    assert!(
        file(&out, "lib/client.gen.ex")
            .contains("Csilgen.Generated.LookupReadCountsOutput.from_cbor(resp)")
    );
    assert!(
        file(&out, "lib/server.gen.ex")
            .contains("{:ok, Csilgen.Generated.LookupReadCountsOutput.t()}")
    );
}

/// Elixir values carry their arm: a record arm is its struct, so the encoder picks
/// the arm whose struct the value is, and a map arm never takes a struct. Decode
/// dispatches by index, refuses an unsorted dynamic map and a repeated key, and
/// accepts record fields in any order.
#[test]
fn unions_and_maps_follow_the_wire_contract() {
    let out = process_generation(spec_input(wire_vector_rules(), "elixir")).unwrap();
    let driver = r#"
alias Csilgen.Generated.{Contact, Contact0, Contact1, Holder, LookupReadCountsOutput, Err}
hex = &Base.encode16(&1, case: :lower)
"8200a262696401646e616d656178" = hex.(Contact.to_cbor(struct(Contact0, id: 1, name: "x")))
"8201a162696401" = hex.(Contact.to_cbor(struct(Contact1, id: 1)))
"8201a1676d6573736167656178" = hex.(LookupReadCountsOutput.to_cbor(struct(Err, message: "x")))
"8200a261620162616102" = hex.(LookupReadCountsOutput.to_cbor(%{"aa" => 2, "b" => 1}))
h = struct(Holder, counts: %{"aa" => 2, "b" => 1}, labels: %{-1 => "m", 10 => "t", 1 => "o"})
^h = Holder.from_cbor(Holder.to_cbor(h))
"a266636f756e7473a261620162616102666c6162656c73a301616f0a61742061" <> "6d" = hex.(Holder.to_cbor(h))
rejects = fn bin ->
  try do
    Holder.from_cbor(Base.decode16!(bin, case: :lower))
    "accepted"
  rescue
    e -> Exception.message(e)
  end
end
"csil cbor: map keys are not in canonical order" =
  rejects.("a266636f756e7473a262616102616201666c6162656c73a0")
"csil cbor: duplicate key \"a\"" = rejects.("a266636f756e7473a2616101616102666c6162656c73a0")
"csil cbor: duplicate key \"counts\"" =
  rejects.("a366636f756e7473a066636f756e7473a0666c6162656c73a0")
for bin <- [
      "a266636f756e7473a178016101666c6162656c73a0",
      "a266636f756e7473a0666c6162656c73a11801636f6e65",
      "a27806636f756e7473a0666c6162656c73a0"
    ] do
  "csil cbor: map key is not in shortest form" = rejects.(bin)
end
true = is_struct(Holder.from_cbor(Base.decode16!("a2666c6162656c73a066636f756e7473a0", case: :lower)), Holder)
IO.puts("ok")
"#;
    if let Some(stdout) = run_generated_elixir(&out, "wire", driver) {
        assert_eq!(stdout.trim(), "ok");
    }
}

/// Mix allows a line past its width only when nothing on it can break: one token,
/// or a definition head that is one long name.
fn unbreakable(line: &str) -> bool {
    let t = line.trim();
    !t.contains(' ')
        || (t.starts_with('"') && t.ends_with('"') && t.matches('"').count() == 2)
        || t.split_once(' ').is_some_and(|(attr, rest)| {
            attr.starts_with('@')
                && rest.starts_with('"')
                && rest.ends_with('"')
                && rest.matches('"').count() == 2
        })
        || (t.starts_with("defmodule ") && t.ends_with(" do") && t.matches(' ').count() == 2)
        || ((t.starts_with("def ") || t.starts_with("defp "))
            && t.ends_with('(')
            && t.matches(' ').count() == 1)
        || (t.starts_with("raise ") && t.ends_with(',') && t.matches(' ').count() == 1)
}

/// No generated line is wider than mix's width, for long names and large enums,
/// except a line with nothing on it that mix could break.
#[test]
fn no_line_is_wider_than_mix_allows() {
    let long_record = "ExtraordinarilyLongRecordNameForFormatterChecksAcrossEveryTargetLanguage";
    let long_field = "this_field_name_is_long_enough_to_push_any_signature_past_the_line_limit";
    let text_enum = |names: &[&str]| {
        CsilTypeExpression::Choice(
            names
                .iter()
                .map(|n| CsilTypeExpression::Literal(CsilLiteralValue::Text(n.to_string())))
                .collect(),
        )
    };
    let mut rules = wire_vector_rules();
    rules.extend([
        rule(
            "ClaimValueType",
            CsilRuleType::TypeDef(text_enum(&[
                "text",
                "url",
                "email",
                "bool",
                "int",
                "float",
                "decimal",
                "date",
                "timestamp",
                "opaque",
            ])),
        ),
        rule(
            "NotificationChannelKindWithAnUnusuallyLongDescriptiveTypeNameForTesting",
            CsilRuleType::TypeDef(text_enum(&[
                "electronic-mail-address-delivery",
                "short-message-service-delivery",
                "push-notification-delivery-to-registered-device",
                "allow-always-for-this-application-and-all-of-its-registered-domains-x",
            ])),
        ),
        record(
            long_record,
            &[
                (
                    long_field,
                    rref("NotificationChannelKindWithAnUnusuallyLongDescriptiveTypeNameForTesting"),
                ),
                (
                    "map_from_identifier_to_holder_with_a_very_long_field_name",
                    CsilTypeExpression::Map {
                        key: Box::new(builtin("text")),
                        value: Box::new(rref("Holder")),
                        occurrence: None,
                    },
                ),
                (
                    "timestamp_of_the_last_modification_made_by_any_user",
                    builtin("timestamp"),
                ),
                (
                    "list_of_extraordinarily_long_records_for_the_type_spec",
                    CsilTypeExpression::Array {
                        element_type: Box::new(rref(long_record)),
                        occurrence: None,
                    },
                ),
                ("kind", rref("ClaimValueType")),
            ],
        ),
        record("ErrorForLongOperations", &[("message", builtin("text"))]),
        service(
            "ServiceWithAnExceedinglyLongNameUsedOnlyForFormatterChecks",
            vec![
                unary(
                    "operation-with-an-exceedingly-long-name-that-returns-a-choice",
                    rref(long_record),
                    CsilTypeExpression::Choice(vec![
                        rref(long_record),
                        rref("ErrorForLongOperations"),
                    ]),
                ),
                unary(
                    "read-mixed-output-with-an-inline-map-arm",
                    rref("Holder"),
                    CsilTypeExpression::Choice(vec![
                        CsilTypeExpression::Map {
                            key: Box::new(builtin("text")),
                            value: Box::new(builtin("int")),
                            occurrence: None,
                        },
                        rref("ErrorForLongOperations"),
                    ]),
                ),
            ],
        ),
    ]);
    let mut input = spec_input(rules, "elixir");
    input.config.options = opts(&[("emit_packages", serde_json::json!(["elixir"]))]);
    let out = process_generation(input).unwrap();
    for f in out.files.iter().filter(|f| f.path.ends_with(".ex")) {
        for line in f.content.lines() {
            assert!(
                line.len() <= exfmt::MAX_WIDTH || unbreakable(line),
                "{}: line wider than {}: {line}",
                f.path,
                exfmt::MAX_WIDTH
            );
        }
    }
    let types = file(&out, "lib/types.gen.ex");
    assert!(types.contains(
        "  @type t ::\n          :text | :url | :email | :bool | :int | :float | :decimal | :date | :timestamp | :opaque\n"
    ));
}

/// A channel op with inline boundaries decodes into named modules: a router hands
/// the codec a module, and `map()` is a type, not a value.
#[test]
fn inline_channel_boundaries_get_modules() {
    let group = CsilTypeExpression::Group(CsilGroupExpression {
        compact: false,
        entries: vec![bare_entry("at", builtin("text"))],
    });
    let map = CsilTypeExpression::Map {
        key: Box::new(builtin("text")),
        value: Box::new(builtin("int")),
        occurrence: None,
    };
    let mut ping = make_op(
        "ping",
        "",
        group.clone(),
        CsilServiceDirection::Bidirectional,
        None,
    );
    ping.input_type = group;
    let mut tally = make_op(
        "tally",
        "",
        map.clone(),
        CsilServiceDirection::Bidirectional,
        None,
    );
    tally.input_type = map;
    let out = process_generation(spec_input(
        vec![service("Chat", vec![ping, tally])],
        "elixir",
    ))
    .unwrap();
    let server = file(&out, "server.gen.ex");
    assert!(server.contains("codec.decode(data, Csilgen.Generated.ChatPingInput)"));
    assert!(server.contains("codec.decode(data, Csilgen.Generated.ChatTallyInput)"));
    assert!(!server.contains("decode(data, map())"), "{server}");
    run_generated_elixir(&out, "channel-inline", "IO.puts(\"ok\")\n");
}

/// Text enum values that are not identifiers become plain atoms, and each value
/// keeps its wire text: a dot, a hyphen and a space, a leading digit, a keyword,
/// and the three words whose atoms are the values `nil`, `true` and `false`.
#[test]
fn text_enum_values_make_plain_atoms_and_round_trip() {
    let values = [
        "calendars.read",
        "events.write",
        "a-b c",
        "2fa",
        "class",
        "nil",
        "true",
        "false",
    ];
    let scope = CsilTypeExpression::Choice(
        values
            .iter()
            .map(|v| CsilTypeExpression::Literal(CsilLiteralValue::Text(v.to_string())))
            .collect(),
    );
    let rules = vec![
        rule("Scope", CsilRuleType::TypeDef(scope)),
        record("Grant", &[("scope", rref("Scope"))]),
    ];
    let out = process_generation(spec_input(rules, "elixir-typesonly")).unwrap();
    let types = file(&out, "types.gen.ex");
    for atom in [
        ":calendars_read",
        ":a_b_c",
        ":value_2fa",
        ":class",
        ":value_nil",
        ":value_false",
    ] {
        assert!(types.contains(&format!("def to_wire({atom})")), "{types}");
    }
    let driver = r#"
alias Csilgen.Generated.Grant
atoms = [:calendars_read, :events_write, :a_b_c, :value_2fa, :class, :value_nil, :value_true, :value_false]
wires = ["calendars.read", "events.write", "a-b c", "2fa", "class", "nil", "true", "false"]
for {atom, wire} <- Enum.zip(atoms, wires) do
  bytes = Grant.to_cbor(struct(Grant, scope: atom))
  {:map, [{{:text, "scope"}, {:text, ^wire}}]} = Csilgen.Generated.Cbor.decode(bytes)
  ^atom = Grant.from_cbor(bytes).scope
end
IO.puts("ok")
"#;
    if let Some(stdout) = run_generated_elixir(&out, "enum-atoms", driver) {
        assert_eq!(stdout.trim(), "ok");
    }
}

#[test]
fn cond_pattern_measures_width_without_its_arrow() {
    // Elixir 1.18.3 and 1.20.4 both keep a cond pattern flat when it ends at
    // column 98, although the trailing ` ->` takes the line past the width.
    let cond_at = |name_len: usize| {
        let field = format!("v.{}", "x".repeat(name_len));
        let doc = exfmt::Doc::Cond {
            clauses: vec![
                (
                    exfmt::Doc::Call {
                        fun: "is_struct".into(),
                        args: vec![
                            exfmt::Doc::flat(field.clone()),
                            exfmt::Doc::flat("Csilgen.Generated.Leaf"),
                        ],
                        tail_fn: None,
                    },
                    exfmt::Doc::flat(format!("Csilgen.Generated.Leaf.to_cbor_value({field})")),
                ),
                (exfmt::Doc::flat("true"), exfmt::Doc::flat(":error")),
            ],
        };
        (field, doc.render(14, 0))
    };
    // Clause column 16 plus `is_struct(`, `, Csilgen.Generated.Leaf)` and `v.`.
    let fits = 98 - 16 - "is_struct(".len() - ", Csilgen.Generated.Leaf)".len() - 2;
    let (field, flat) = cond_at(fits);
    let line = format!("                is_struct({field}, Csilgen.Generated.Leaf) ->");
    assert_eq!(line.len(), 101);
    assert!(flat.contains(&format!("{line}\n")), "{flat}");

    let (field, broken) = cond_at(fits + 1);
    let expected = format!(
        "                is_struct(\n                  {field},\n                  Csilgen.Generated.Leaf\n                ) ->\n"
    );
    assert!(broken.contains(&expected), "{broken}");
}

#[test]
fn long_union_guards_and_decimal_parts_break_like_mix() {
    let long = format!("f{}", "x".repeat(70));
    let union = CsilTypeExpression::Choice(vec![
        CsilTypeExpression::Map {
            key: Box::new(CsilTypeExpression::Builtin("text".to_string())),
            value: Box::new(CsilTypeExpression::Builtin("uint".to_string())),
            occurrence: None,
        },
        CsilTypeExpression::Builtin("text".to_string()),
    ]);
    let input = group_input(
        "Holder",
        vec![
            optional_entry(&long, union),
            optional_entry(
                &long.replacen('f', "d", 1),
                CsilTypeExpression::Builtin("decimal".into()),
            ),
        ],
        HashMap::new(),
    );
    let out = process_generation(input).unwrap();
    let types = file(&out, "types.gen.ex");
    // A map arm is one call, so it breaks like any other one-argument guard
    // instead of taking the `and` operator's break ladder.
    assert!(
        types.contains(&format!(
            "Csilgen.Generated.Cbor.plain_map?(\n                  v.{long}\n                ) ->"
        )),
        "{types}"
    );
    assert!(
        types.contains(&format!(
            "is_binary(\n                  v.{long}\n                ) ->"
        )),
        "{types}"
    );
    let dec = long.replacen('f', "d", 1);
    assert!(
        types.contains(&format!("{{:int,\n                   v.{dec}.exponent}},")),
        "{types}"
    );
    assert!(
        file(&out, "codec.gen.ex")
            .contains("def plain_map?(value), do: is_map(value) and not is_struct(value)"),
        "the runtime must define the map-arm guard"
    );
}
