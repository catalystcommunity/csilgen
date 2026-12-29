//! Unit tests for the OCaml generator. They exercise the private emitters
//! directly (asserting on the emitted OCaml source), mirroring the go generator's
//! inline `mod tests` style.

use super::*;
use csilgen_common::{
    CsilPosition, CsilRule, CsilServiceOperation, GeneratorConfig, GeneratorMetadata,
};
use std::collections::HashMap;

#[test]
fn decoder_rejects_bad_heads_depth_counts_and_invalid_text() {
    assert!(CSIL_CBOR_OCAML.contains("nesting limit exceeded"));
    assert!(CSIL_CBOR_OCAML.contains("truncated input"));
    assert!(CSIL_CBOR_OCAML.contains("array length exceeds remaining input"));
    assert!(CSIL_CBOR_OCAML.contains("valid_utf8"));
}

// --- identifier mapping -----------------------------------------------------

#[test]
fn ident_maps_snake_and_kebab() {
    assert_eq!(ocaml_ident("deposit-claim"), "deposit_claim");
    assert_eq!(ocaml_ident("current_state"), "current_state");
    assert_eq!(ocaml_ident("DepositClaim"), "deposit_claim");
}

#[test]
fn ident_escapes_keywords() {
    assert_eq!(ocaml_ident("type"), "type_");
    assert_eq!(ocaml_ident("method"), "method_");
    assert_eq!(ocaml_ident("end"), "end_");
    assert_eq!(ocaml_ident("val"), "val_");
}

#[test]
fn ident_fixes_leading_digit() {
    assert_eq!(ocaml_ident("3d"), "v_3_d");
}

#[test]
fn type_name_is_snake() {
    assert_eq!(
        ocaml_type_name("DepositClaimRequest"),
        "deposit_claim_request"
    );
}

#[test]
fn ctor_is_capitalized_snake() {
    assert_eq!(ocaml_ctor_name("not-found"), "Not_found");
    assert_eq!(
        ocaml_ctor_name("DepositClaimResponse"),
        "Deposit_claim_response"
    );
}

#[test]
fn module_is_capitalized() {
    assert_eq!(ocaml_module_name("attestation"), "Attestation");
    assert_eq!(
        ocaml_module_name("attestation-service"),
        "Attestation_service"
    );
}

// --- type mapping -----------------------------------------------------------

#[test]
fn builtin_type_mapping() {
    assert_eq!(map_type(&builtin("int")), "int64");
    assert_eq!(map_type(&builtin("uint")), "int64");
    assert_eq!(map_type(&builtin("text")), "string");
    assert_eq!(map_type(&builtin("tstr")), "string");
    assert_eq!(map_type(&builtin("bytes")), "bytes");
    assert_eq!(map_type(&builtin("bstr")), "bytes");
    assert_eq!(map_type(&builtin("bool")), "bool");
    assert_eq!(map_type(&builtin("float")), "float");
    assert_eq!(map_type(&builtin("timestamp")), "string");
    assert_eq!(map_type(&builtin("cddl_time")), "string");
    assert_eq!(map_type(&builtin("decimal")), "string");
    assert_eq!(map_type(&builtin("null")), "unit");
}

#[test]
fn reference_and_container_mapping() {
    assert_eq!(
        map_type(&CsilTypeExpression::Reference("User".into())),
        "user"
    );
    let arr = CsilTypeExpression::Array {
        element_type: Box::new(builtin("int")),
        occurrence: None,
    };
    assert_eq!(map_type(&arr), "int64 list");
    let map = CsilTypeExpression::Map {
        key: Box::new(builtin("text")),
        value: Box::new(builtin("int")),
        occurrence: None,
    };
    assert_eq!(map_type(&map), "(string * int64) list");
}

#[test]
fn optional_field_wraps_in_option() {
    let req = bare_entry("a", builtin("text"));
    assert_eq!(map_field_type(&req), "string");
    let opt = CsilGroupEntry {
        occurrence: Some(CsilOccurrence::Optional),
        ..bare_entry("b", builtin("text"))
    };
    assert_eq!(map_field_type(&opt), "string option");
    let opt_list = CsilGroupEntry {
        occurrence: Some(CsilOccurrence::Optional),
        ..bare_entry(
            "c",
            CsilTypeExpression::Array {
                element_type: Box::new(builtin("int")),
                occurrence: None,
            },
        )
    };
    assert_eq!(map_field_type(&opt_list), "int64 list option");
}

// --- records & variants -----------------------------------------------------

#[test]
fn record_emits_labelled_fields() {
    let group = CsilGroupExpression {
        compact: false,
        entries: vec![
            bare_entry("subject", builtin("text")),
            bare_entry("weight", builtin("int")),
            CsilGroupEntry {
                occurrence: Some(CsilOccurrence::Optional),
                ..bare_entry("note", builtin("text"))
            },
        ],
    };
    let out = generate_record("DepositClaimRequest", &group);
    assert!(out.contains("type deposit_claim_request = {"));
    assert!(out.contains("subject : string;"));
    assert!(out.contains("weight : int64;"));
    assert!(out.contains("note : string option;"));
}

#[test]
fn empty_record_is_unit() {
    let group = CsilGroupExpression {
        compact: false,
        entries: vec![],
    };
    assert_eq!(generate_record("Empty", &group), "type empty = unit");
}

#[test]
fn type_choice_emits_capitalized_constructors() {
    let choices = vec![
        CsilTypeExpression::Reference("DepositClaimResponse".into()),
        CsilTypeExpression::Reference("ServiceError".into()),
    ];
    let out = generate_type_choice("ClaimResult", &choices);
    assert!(out.contains("type claim_result ="));
    assert!(out.contains("| Deposit_claim_response of deposit_claim_response"));
    assert!(out.contains("| Service_error of service_error"));
}

#[test]
fn string_enum_emits_nullary_constructors() {
    let choices = vec![
        text_literal("active"),
        text_literal("suspended"),
        text_literal("closed"),
    ];
    let out = generate_type_choice("status", &choices);
    // A short enum collapses to the formatter's one-line form.
    assert_eq!(out, "type status = Active | Suspended | Closed");
    // A closed enum has no opaque catch-all and no duplicate constructors.
    assert!(!out.contains("Other"));
    assert!(!out.contains("Cbor.t"));
}

#[test]
fn open_string_enum_adds_other_arm() {
    // A leading `text` base means any string is valid, so unknown values ride an
    // `Other of string` arm rather than collapsing the type to an opaque blob.
    let choices = vec![
        builtin("text"),
        text_literal("created"),
        text_literal("updated"),
        text_literal("deleted"),
    ];
    let out = generate_type_choice("update_type", &choices);
    assert_eq!(
        out,
        "type update_type = Created | Updated | Deleted | Other of string"
    );
}

#[test]
fn success_type_drops_named_error_arm() {
    // The `Response / FooError` convention must reduce to the response, so the
    // generated client decodes the typed reply rather than an opaque CBOR value.
    let output = CsilTypeExpression::Choice(vec![
        CsilTypeExpression::Reference("account".into()),
        CsilTypeExpression::Reference("account_error".into()),
    ]);
    assert_eq!(map_type(&success_type(&output)), "account");
}

#[test]
fn type_decls_join_with_and() {
    let spec = CsilSpecSerialized {
        rules: vec![
            group_rule("A", vec![bare_entry("x", builtin("int"))]),
            group_rule("B", vec![bare_entry("y", builtin("text"))]),
        ],
        source_content: None,
        service_count: 0,
        fields_with_metadata_count: 0,
        declared_names: Default::default(),
    };
    let (ml, mli) = generate_types(&spec);
    assert!(ml.contains("type a = {"));
    assert!(ml.contains("and b = {"));
    // The interface mirrors the implementation's declarations.
    assert!(mli.contains("type a = {"));
    assert!(mli.contains("and b = {"));
}

#[test]
fn timestamp_and_decimal_get_wire_doc() {
    let group = CsilGroupExpression {
        compact: false,
        entries: vec![
            bare_entry("created_at", builtin("timestamp")),
            bare_entry("amount", builtin("decimal")),
            bare_entry("seen", builtin("cddl_time")),
        ],
    };
    let out = generate_record("Money", &group);
    assert!(out.contains("CBOR tag 1 epoch seconds, held as RFC3339 UTC timestamp text"));
    assert!(out.contains("CBOR tag 0 RFC3339"));
    assert!(out.contains("CBOR tag 4 exact decimal"));
}

// --- services: server -------------------------------------------------------

fn attestation_service() -> CsilServiceDefinition {
    CsilServiceDefinition {
        operations: vec![CsilServiceOperation {
            name: "deposit-claim".into(),
            input_type: CsilTypeExpression::Reference("DepositClaimRequest".into()),
            output_type: CsilTypeExpression::Choice(vec![
                CsilTypeExpression::Reference("DepositClaimResponse".into()),
                CsilTypeExpression::Reference("ServiceError".into()),
            ]),
            direction: CsilServiceDirection::Unidirectional,
            position: pos(),
            doc_comments: vec![],
            wire_id: Some(1),
        }],
        wire_id: Some(3),
    }
}

#[test]
fn server_module_emits_handler_and_routers() {
    let out = emit_service_module("Attestation", &attestation_service(), &Default::default());
    assert!(out.contains("module Attestation = struct"));
    // Wire-id ordinals.
    assert!(out.contains("let service_wire_id = 3L"));
    assert!(out.contains("let op_deposit_claim_wire_id = 1L"));
    // Handler record with a bytes-taking field that returns an outcome.
    assert!(out.contains("type handler = {"));
    assert!(out.contains("deposit_claim : deposit_claim_request -> (deposit_claim_response, [ `Service_error of service_error ]) result;"));
    // Verbose router dispatches by the verbatim wire op name (kebab preserved).
    assert!(out.contains("let route (h : handler) ~(op : string) ~(payload : bytes) ="));
    assert!(out.contains("| \"deposit-claim\" -> dispatch_deposit_claim h payload"));
    // Compact router dispatches by ordinal, emitted because the service has a wire id.
    assert!(out.contains("let route_compact (h : handler) ~(op_ord : int64)"));
    assert!(out.contains("| 1L -> dispatch_deposit_claim h payload"));
}

#[test]
fn compact_router_absent_without_wire_id() {
    let mut svc = attestation_service();
    svc.wire_id = None;
    svc.operations[0].wire_id = None;
    let out = emit_service_module("Attestation", &svc, &Default::default());
    assert!(!out.contains("route_compact"));
    assert!(!out.contains("service_wire_id"));
    // The verbose router is always present.
    assert!(out.contains("let route (h : handler)"));
}

#[test]
fn push_op_handler_takes_unit_payload() {
    let svc = CsilServiceDefinition {
        operations: vec![CsilServiceOperation {
            name: "subscribe".into(),
            input_type: builtin("null"),
            output_type: CsilTypeExpression::Reference("Event".into()),
            direction: CsilServiceDirection::Unidirectional,
            position: pos(),
            doc_comments: vec![],
            wire_id: None,
        }],
        wire_id: None,
    };
    let out = emit_service_module("Feed", &svc, &Default::default());
    assert!(out.contains("| \"subscribe\" -> ignore payload; h.subscribe Bytes.empty"));
}

// --- services: client -------------------------------------------------------

#[test]
fn client_module_emits_typed_calls() {
    let spec = CsilSpecSerialized {
        rules: vec![CsilRule {
            name: "Attestation".into(),
            rule_type: CsilRuleType::ServiceDef(attestation_service()),
            position: pos(),
            doc_comments: vec![],
        }],
        source_content: None,
        service_count: 1,
        fields_with_metadata_count: 0,
        declared_names: Default::default(),
    };
    let out = generate_client(&spec);
    assert!(out.contains("type client = {"));
    assert!(out.contains("module Attestation = struct"));
    // The success type drops the ServiceError arm.
    assert!(out.contains(
        "Codec.decode_attestation_deposit_claim_success (Codec.resolve_rpc_reply ~service:\"Attestation\" ~op:\"deposit-claim\" ~variant bytes)"
    ));
    // The multi-arm reply needs the variant, so the seam gains a required field.
    assert!(out.contains("match c.call_reply ~service:\"Attestation\""));
    assert!(out.contains("let make_client ~call ~call_reply = { call; call_reply }"));
    // The wire service/op strings are the CSIL names verbatim; the OCaml fn name is
    // snake_case.
    assert!(out.contains("let deposit_claim (c : client)"));
    assert!(out.contains("~op:\"deposit-claim\""));
    assert!(out.contains("~service:\"Attestation\""));
}

// --- surfaces ---------------------------------------------------------------

fn service_input(target: &str) -> WasmGeneratorInput {
    WasmGeneratorInput {
        csil_spec: CsilSpecSerialized {
            rules: vec![
                group_rule(
                    "DepositClaimRequest",
                    vec![bare_entry("subject", builtin("text"))],
                ),
                CsilRule {
                    name: "Attestation".into(),
                    rule_type: CsilRuleType::ServiceDef(attestation_service()),
                    position: pos(),
                    doc_comments: vec![],
                },
            ],
            source_content: None,
            service_count: 1,
            fields_with_metadata_count: 0,
            declared_names: Default::default(),
        },
        config: GeneratorConfig {
            target: target.into(),
            output_dir: "/tmp".into(),
            options: HashMap::new(),
        },
        generator_metadata: meta(),
    }
}

#[test]
fn server_surface_emits_types_and_services() {
    let files = generate_ocaml(
        &service_input("ocaml").csil_spec,
        &service_input("ocaml").config,
    )
    .unwrap();
    let paths: Vec<&str> = files.iter().map(|f| f.path.as_str()).collect();
    assert!(paths.contains(&"types.ml"));
    assert!(paths.contains(&"types.mli"));
    assert!(paths.contains(&"services.ml"));
    assert!(!paths.contains(&"client.ml"));
}

#[test]
fn client_surface_emits_client_not_services() {
    let input = service_input("ocaml-client");
    let files = generate_ocaml(&input.csil_spec, &input.config).unwrap();
    let paths: Vec<&str> = files.iter().map(|f| f.path.as_str()).collect();
    assert!(paths.contains(&"client.ml"));
    assert!(!paths.contains(&"services.ml"));
}

#[test]
fn typesonly_surface_emits_only_types() {
    let input = service_input("ocaml-typesonly");
    let files = generate_ocaml(&input.csil_spec, &input.config).unwrap();
    let paths: Vec<&str> = files.iter().map(|f| f.path.as_str()).collect();
    // The codec (and its standalone `csil_cbor.ml` value model) ride alongside the
    // types (the records' (de)serializers), so a typesonly consumer gets usable types
    // without a service surface.
    assert_eq!(
        paths,
        vec!["types.ml", "types.mli", "csil_cbor.ml", "codec.ml"]
    );
}

#[test]
fn unknown_subtarget_errors() {
    let input = service_input("ocaml-bogus");
    assert!(generate_ocaml(&input.csil_spec, &input.config).is_err());
}

#[test]
fn metadata_targets_ocaml() {
    // The discovery layer keys on the metadata target; guard it stays "ocaml".
    assert!(resolve_surface("ocaml").is_ok());
    assert!(resolve_surface("ocaml-server").is_ok());
}

// --- fixtures ---------------------------------------------------------------

fn builtin(name: &str) -> CsilTypeExpression {
    CsilTypeExpression::Builtin(name.to_string())
}

fn text_literal(value: &str) -> CsilTypeExpression {
    CsilTypeExpression::Literal(CsilLiteralValue::Text(value.to_string()))
}

fn bare_entry(name: &str, value_type: CsilTypeExpression) -> CsilGroupEntry {
    CsilGroupEntry {
        key: Some(CsilGroupKey::Bare(name.to_string())),
        value_type,
        occurrence: None,
        metadata: vec![],
        doc_comments: vec![],
    }
}

fn group_rule(name: &str, entries: Vec<CsilGroupEntry>) -> CsilRule {
    CsilRule {
        name: name.to_string(),
        rule_type: CsilRuleType::GroupDef(CsilGroupExpression {
            compact: false,
            entries,
        }),
        position: pos(),
        doc_comments: vec![],
    }
}

fn pos() -> CsilPosition {
    CsilPosition {
        line: 1,
        column: 1,
        offset: 0,
    }
}

fn meta() -> GeneratorMetadata {
    GeneratorMetadata {
        name: "ocaml".into(),
        version: "1.0.0".into(),
        description: String::new(),
        target: "ocaml".into(),
        capabilities: vec![],
        author: None,
        homepage: None,
    }
}

// --- codec ------------------------------------------------------------------

fn optional_entry(name: &str, value_type: CsilTypeExpression) -> CsilGroupEntry {
    CsilGroupEntry {
        key: Some(CsilGroupKey::Bare(name.to_string())),
        value_type,
        occurrence: Some(CsilOccurrence::Optional),
        metadata: vec![],
        doc_comments: vec![],
    }
}

/// A corndogs-shaped spec: text, bytes, an optional int, an assoc-list map, a list,
/// a nested record, and a service whose output is a `Res / ServiceError` choice.
fn corndogs_spec() -> CsilSpecSerialized {
    let text = || builtin("text");
    let task = group_rule(
        "Task",
        vec![
            bare_entry("uuid", text()),
            bare_entry("current_state", text()),
            bare_entry("payload", builtin("bytes")),
            optional_entry("priority", builtin("int")),
            bare_entry(
                "labels",
                CsilTypeExpression::Map {
                    key: Box::new(text()),
                    value: Box::new(builtin("int")),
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
        ],
    );
    let req = group_rule(
        "SubmitTaskRequest",
        vec![
            bare_entry("task", CsilTypeExpression::Reference("Task".into())),
            bare_entry("queue", text()),
        ],
    );
    let err = group_rule(
        "ServiceError",
        vec![
            bare_entry("code", builtin("int")),
            bare_entry("message", text()),
        ],
    );
    // A transparent map alias (`StringInt64Map = {* text => int}`) and a
    // map-of-record alias (`M = {* text => SomeRecord}`): a field typed as either
    // must encode/decode through its underlying shape, not the `failwith` stub.
    let string_int64_map = CsilRule {
        name: "StringInt64Map".into(),
        rule_type: CsilRuleType::TypeDef(CsilTypeExpression::Map {
            key: Box::new(text()),
            value: Box::new(builtin("int")),
            occurrence: None,
        }),
        position: pos(),
        doc_comments: vec![],
    };
    let some_record = group_rule("SomeRecord", vec![bare_entry("name", text())]);
    let m_alias = CsilRule {
        name: "M".into(),
        rule_type: CsilRuleType::TypeDef(CsilTypeExpression::Map {
            key: Box::new(text()),
            value: Box::new(CsilTypeExpression::Reference("SomeRecord".into())),
            occurrence: None,
        }),
        position: pos(),
        doc_comments: vec![],
    };
    let alias_holder = group_rule(
        "AliasHolder",
        vec![
            bare_entry(
                "counts",
                CsilTypeExpression::Reference("StringInt64Map".into()),
            ),
            bare_entry("by_name", CsilTypeExpression::Reference("M".into())),
        ],
    );
    let svc = CsilRule {
        name: "CorndogsService".into(),
        rule_type: CsilRuleType::ServiceDef(CsilServiceDefinition {
            operations: vec![CsilServiceOperation {
                name: "submit-task".into(),
                input_type: CsilTypeExpression::Reference("SubmitTaskRequest".into()),
                output_type: CsilTypeExpression::Choice(vec![
                    CsilTypeExpression::Reference("Task".into()),
                    CsilTypeExpression::Reference("ServiceError".into()),
                ]),
                direction: CsilServiceDirection::Unidirectional,
                position: pos(),
                doc_comments: vec![],
                wire_id: None,
            }],
            wire_id: None,
        }),
        position: pos(),
        doc_comments: vec![],
    };
    CsilSpecSerialized {
        rules: vec![
            task,
            req,
            err,
            string_int64_map,
            some_record,
            m_alias,
            alias_holder,
            svc,
        ],
        source_content: None,
        service_count: 1,
        fields_with_metadata_count: 0,
        declared_names: Default::default(),
    }
}

/// An optional `bytes` field carries three distinct states — absent, present-and-empty,
/// present-and-non-empty — and the codec must decide presence by whether the value is
/// set, never by whether it is non-empty (cbor-wire-contract.md "Optional fields"). A
/// `Bytes.length > 0` guard would collapse present-empty into absent and silently lose a
/// caller's "replace this with nothing".
#[test]
fn optional_bytes_encodes_on_presence_not_emptiness() {
    let spec = CsilSpecSerialized {
        rules: vec![group_rule(
            "UpdateRequest",
            vec![
                bare_entry("id", builtin("text")),
                optional_entry("payload", builtin("bytes")),
            ],
        )],
        source_content: None,
        service_count: 0,
        fields_with_metadata_count: 0,
        declared_names: Default::default(),
    };
    let (types, _mli) = generate_types(&spec);
    let codec = generate_codec(&spec).expect("codec emitted");

    // `bytes option` distinguishes None (absent) from `Some Bytes.empty`
    // (present-and-empty).
    assert!(
        types.contains("payload : bytes option"),
        "optional bytes needs a presence-carrying type:\n{types}"
    );
    // Encode matches on the option, never on the length.
    assert!(
        codec.contains("(match v.payload with Some csil_x -> Some (Cbor.Text \"payload\""),
        "encode must gate on presence, not emptiness:\n{codec}"
    );
    assert!(
        !codec.contains("Bytes.length v.payload"),
        "encode must not gate on emptiness:\n{codec}"
    );
    // Decode maps a missing key to None but keeps a present zero-length byte string as
    // `Some`, so the three states stay distinct.
    assert!(
        codec.contains("match csil_field \"payload\" with Some csil_v -> Some (Cbor.to_bytes csil_v) | None -> None"),
        "decode must gate on key presence:\n{codec}"
    );
}

#[test]
fn codec_emitted_with_typed_client() {
    let spec = corndogs_spec();
    let codec = generate_codec(&spec).expect("codec emitted");
    // The canonical-CBOR value model now lives in its own `csil_cbor.ml`; the codec
    // aliases it so the `any` core type and the codec share one value type.
    assert!(codec.contains("module Cbor = Csil_cbor"));
    assert!(codec.contains("let encode_task_bytes (v : task) : bytes"));
    assert!(codec.contains("let decode_submit_task_request_bytes"));
    // bytes -> Cbor.Bytes (major type 2); text -> Cbor.Text.
    assert!(codec.contains("(Cbor.Bytes v.payload)"));
    assert!(codec.contains("(Cbor.Text v.uuid)"));

    let client = generate_client(&spec);
    // Typed seam: a typed request in, a typed reply out, codec called internally.
    assert!(client.contains("let submit_task (c : client) (req : submit_task_request) ="));
    assert!(client.contains("Codec.encode_corndogs_service_submit_task_request req"));
    assert!(
        client
            .contains("Codec.decode_corndogs_service_submit_task_success (Codec.resolve_rpc_reply")
    );
}

/// Compile the generated OCaml and round-trip a typed request/response with dune.
/// Skips cleanly when dune/ocaml is not on PATH so the suite stays portable.
#[test]
fn codec_round_trips_through_dune() {
    let have = std::process::Command::new("dune")
        .arg("--version")
        .output()
        .is_ok();
    if !have {
        eprintln!("skipping: no dune on PATH");
        return;
    }
    let spec = corndogs_spec();
    let cfg = GeneratorConfig {
        target: "ocaml-client".into(),
        output_dir: "/tmp".into(),
        options: HashMap::new(),
    };
    let files = generate_ocaml(&spec, &cfg).unwrap();

    let dir = std::env::temp_dir().join(format!("csilgen-ocaml-codec-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    for f in &files {
        std::fs::write(dir.join(&f.path), &f.content).unwrap();
    }
    std::fs::write(dir.join("dune-project"), "(lang dune 3.0)\n").unwrap();
    std::fs::write(
        dir.join("dune"),
        "(executable (name test) (modules types csil_cbor codec client test))\n",
    )
    .unwrap();
    std::fs::write(dir.join("test.ml"), CODEC_DRIVER_OCAML).unwrap();

    let run = std::process::Command::new("dune")
        .arg("exec")
        .arg("--profile")
        .arg("release")
        .arg("--root")
        .arg(&dir)
        .arg("./test.exe")
        .output()
        .unwrap();
    assert!(
        run.status.success(),
        "ocaml round-trip failed:\n{}{}",
        String::from_utf8_lossy(&run.stdout),
        String::from_utf8_lossy(&run.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&run.stdout).trim(), "ok");
    let _ = std::fs::remove_dir_all(&dir);
}

const CODEC_DRIVER_OCAML: &str = r#"let () =
  let payload = Bytes.of_string "\xde\xad\xbe" in
  let task : Types.task =
    {
      uuid = "u-123";
      current_state = "PENDING";
      payload;
      priority = Some 7L;
      labels = [ ("a", 1L); ("b", 2L) ];
      tags = [ "x"; "y" ];
    }
  in
  let req : Types.submit_task_request = { task; queue = "default" } in
  (* direct codec round-trip through the nested record *)
  let bytes = Codec.encode_corndogs_service_submit_task_request req in
  let back = Codec.decode_submit_task_request_bytes bytes in
  assert (back.task.uuid = "u-123");
  assert (back.task.current_state = "PENDING");
  assert (Bytes.equal back.task.payload payload);
  assert (back.task.priority = Some 7L);
  assert (back.task.labels = [ ("a", 1L); ("b", 2L) ]);
  assert (back.task.tags = [ "x"; "y" ]);
  assert (back.queue = "default");
  (* an absent optional must round-trip to None *)
  let req2 = { req with task = { task with priority = None } } in
  let back2 = Codec.decode_submit_task_request_bytes (Codec.encode_corndogs_service_submit_task_request req2) in
  assert (back2.task.priority = None);
  (* typed client over a loopback carrier: decode the request, encode its task *)
  let call ~service:_ ~op:_ ~payload =
    let in_ = Codec.decode_submit_task_request_bytes payload in
    Ok (Codec.encode_task_bytes in_.task)
  in
  (* submit-task replies `Task / ServiceError`, so the client takes [call_reply]. *)
  let call_reply ~service ~op ~payload =
    Result.map (fun bytes -> (Some "Task", bytes)) (call ~service ~op ~payload)
  in
  let c = Client.make_client ~call ~call_reply in
  (match Client.Corndogs_service.submit_task c req with
   | Ok t ->
     assert (t.uuid = "u-123");
     assert (Bytes.equal t.payload payload);
     assert (t.priority = Some 7L)
   | Error (`Transport e | `Decode e) -> failwith e
   | Error (`Service_error _) -> failwith "unexpected service error");
  (* a named map alias and a map-of-record alias must survive the round-trip
     intact rather than being stubbed to an empty list / failwith *)
  let holder : Types.alias_holder =
    {
      counts = [ ("a", 1L); ("b", 2L) ];
      by_name = [ ("first", { Types.name = "alice" }); ("second", { Types.name = "bob" }) ];
    }
  in
  let holder_back =
    Codec.decode_alias_holder_bytes (Codec.encode_alias_holder_bytes holder)
  in
  assert (holder_back.counts = [ ("a", 1L); ("b", 2L) ]);
  assert (List.length holder_back.by_name = 2);
  assert ((List.assoc "first" holder_back.by_name).name = "alice");
  assert ((List.assoc "second" holder_back.by_name).name = "bob");
  print_string "ok\n"
"#;

/// A spec with a mixed-union type-choice (`OrderStatus = text / "pending" /
/// "confirmed" / "cancelled"`), matching `OrderStatus` in
/// examples/real-world-api/e-commerce-api.csil, referenced by a minimal `Order`
/// record so `generate_codec` emits the choice's own codec pair.
fn mixed_union_spec() -> CsilSpecSerialized {
    let status = CsilRule {
        name: "OrderStatus".to_string(),
        rule_type: CsilRuleType::TypeDef(CsilTypeExpression::Choice(vec![
            builtin("text"),
            text_literal("pending"),
            text_literal("confirmed"),
            text_literal("cancelled"),
        ])),
        position: pos(),
        doc_comments: vec![],
    };
    let order = group_rule(
        "Order",
        vec![bare_entry(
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

/// Regression test for the bare-text wire-incompatibility bug: `OrderStatus` is
/// modeled internally as a proper ADT (`Pending | Confirmed | Cancelled | Other of
/// string`, an *open* string enum — see `classify_choice`), but the generated codec
/// used to ENCODE the bare CBOR text for every arm, never the tagged sum, which is
/// wire-incompatible with go/python/rust/c/csharp/kotlin for this shape (any choice
/// with a non-literal arm). Compiles and runs the generated codec with dune to prove
/// the actual wire bytes, not just the generated source text. Skips cleanly when
/// dune is not on PATH.
#[test]
fn mixed_union_encodes_tagged_sum_not_bare_text() {
    let have = std::process::Command::new("dune")
        .arg("--version")
        .output()
        .is_ok();
    if !have {
        eprintln!("skipping: no dune on PATH");
        return;
    }
    let spec = mixed_union_spec();
    let cfg = GeneratorConfig {
        target: "ocaml-client".into(),
        output_dir: "/tmp".into(),
        options: HashMap::new(),
    };
    let files = generate_ocaml(&spec, &cfg).unwrap();

    let dir = std::env::temp_dir().join(format!("csilgen-ocaml-mixedunion-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    for f in &files {
        std::fs::write(dir.join(&f.path), &f.content).unwrap();
    }
    std::fs::write(dir.join("dune-project"), "(lang dune 3.0)\n").unwrap();
    std::fs::write(
        dir.join("dune"),
        "(executable (name test) (modules types csil_cbor codec test))\n",
    )
    .unwrap();
    std::fs::write(dir.join("test.ml"), MIXED_UNION_DRIVER_OCAML).unwrap();

    let run = std::process::Command::new("dune")
        .arg("exec")
        .arg("--profile")
        .arg("release")
        .arg("--root")
        .arg(&dir)
        .arg("./test.exe")
        .output()
        .unwrap();
    assert!(
        run.status.success(),
        "ocaml mixed-union check failed:\n{}{}",
        String::from_utf8_lossy(&run.stdout),
        String::from_utf8_lossy(&run.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&run.stdout).trim(), "ok");
    let _ = std::fs::remove_dir_all(&dir);
}

const MIXED_UNION_DRIVER_OCAML: &str = r#"let () =
  (* A declared literal must win its own index over the general `text` arm, even
     though both live in the same `order_status` type. *)
  (match Codec.encode_order_status Types.Pending with
   | Csil_cbor.Array [ Csil_cbor.Uint 1L; Csil_cbor.Text "pending" ] -> ()
   | _ -> failwith "pending: expected [1; \"pending\"]");
  (match Codec.encode_order_status Types.Confirmed with
   | Csil_cbor.Array [ Csil_cbor.Uint 2L; Csil_cbor.Text "confirmed" ] -> ()
   | _ -> failwith "confirmed: expected [2; \"confirmed\"]");
  (match Codec.encode_order_status Types.Cancelled with
   | Csil_cbor.Array [ Csil_cbor.Uint 3L; Csil_cbor.Text "cancelled" ] -> ()
   | _ -> failwith "cancelled: expected [3; \"cancelled\"]");
  (* A string matching no literal falls back to the general arm, index 0. *)
  (match Codec.encode_order_status (Types.Other "on-hold") with
   | Csil_cbor.Array [ Csil_cbor.Uint 0L; Csil_cbor.Text "on-hold" ] -> ()
   | _ -> failwith "on-hold: expected [0; \"on-hold\"]");
  (* Every declared index decodes back to its value, literal arms included. *)
  assert (
    Codec.decode_order_status (Codec.encode_order_status (Types.Other "on-hold"))
    = Types.Other "on-hold");
  assert (
    Codec.decode_order_status (Codec.encode_order_status Types.Pending) = Types.Pending);
  assert (
    Codec.decode_order_status (Codec.encode_order_status Types.Confirmed) = Types.Confirmed);
  assert (
    Codec.decode_order_status (Codec.encode_order_status Types.Cancelled) = Types.Cancelled);
  (* A full round-trip through a record field. *)
  let order : Types.order = { Types.status = Types.Pending } in
  let order_back = Codec.decode_order_bytes (Codec.encode_order_bytes order) in
  assert (order_back.status = Types.Pending);
  (* A literal arm still validates its payload rather than trusting the index: an
     index that claims "pending" but carries a different string must be rejected. *)
  (try
     let (_ : Types.order_status) =
       Codec.decode_order_status
         (Csil_cbor.Array [ Csil_cbor.Uint 1L; Csil_cbor.Text "confirmed" ])
     in
     failwith "expected failure for literal/value mismatch"
   with Failure _ -> ());
  (* An out-of-range index is rejected too. *)
  (try
     let (_ : Types.order_status) =
       Codec.decode_order_status
         (Csil_cbor.Array [ Csil_cbor.Uint 99L; Csil_cbor.Text "pending" ])
     in
     failwith "expected failure for unknown variant index"
   with Failure _ -> ());
  print_string "ok\n"
"#;

// --- inline (anonymous) group/choice fields ----------------------------------

/// A field whose type is directly an inline choice (no named rule behind it) used
/// to collapse to the opaque `Csil_cbor.t` and its codec fell to a `failwith`
/// field-shape stub — found verifying
/// examples/real-world-api/e-commerce-api.csil's `APIError.error_type`. It is now
/// hoisted to its own `<Record>_<field>` type (`csilgen_common::hoist_inline_composites`),
/// exactly like the corresponding shape already was for a *named* choice. The
/// hoist pass runs once in `generate_ocaml` (see that function), so a test
/// exercising `generate_types`/`generate_codec` directly must hoist first, same as
/// every real caller.
#[test]
fn inline_choice_field_hoists_to_synthesized_type() {
    let spec = CsilSpecSerialized {
        rules: vec![group_rule(
            "APIError",
            vec![bare_entry(
                "error_type",
                CsilTypeExpression::Choice(vec![
                    builtin("text"),
                    text_literal("not_found"),
                    text_literal("invalid_input"),
                ]),
            )],
        )],
        source_content: None,
        service_count: 0,
        fields_with_metadata_count: 0,
        declared_names: Default::default(),
    };
    let spec = csilgen_common::hoist_inline_composites(
        &spec,
        csilgen_common::HoistOptions {
            hoist_all_literal_choices: true,
        },
    );
    let (types_ml, mli) = generate_types(&spec);
    assert!(types_ml.contains("api_error_error_type"));
    assert!(!types_ml.contains("Csil_cbor.t"));
    assert!(mli.contains("api_error_error_type"));

    let codec = generate_codec(&spec).expect("codec emitted");
    assert!(codec.contains("encode_api_error_error_type"));
    assert!(codec.contains("decode_api_error_error_type"));
    assert!(!codec.contains("no codec for"));
}

/// The same nominal-type problem, but for an inline `{ ... }` group rather than a
/// choice (found sweeping examples/multi-file/mixed/standalone.csil's
/// `StandaloneType.metadata` while verifying this fix) — `csilgen_common::hoist_inline_composites`
/// covers both shapes with the same mechanism.
#[test]
fn inline_group_field_hoists_to_synthesized_record() {
    let spec = CsilSpecSerialized {
        rules: vec![group_rule(
            "StandaloneType",
            vec![bare_entry(
                "metadata",
                CsilTypeExpression::Group(CsilGroupExpression {
                    compact: false,
                    entries: vec![bare_entry("created", builtin("int"))],
                }),
            )],
        )],
        source_content: None,
        service_count: 0,
        fields_with_metadata_count: 0,
        declared_names: Default::default(),
    };
    let spec = csilgen_common::hoist_inline_composites(
        &spec,
        csilgen_common::HoistOptions {
            hoist_all_literal_choices: true,
        },
    );
    let (types_ml, _) = generate_types(&spec);
    assert!(types_ml.contains("standalone_type_metadata"));
    assert!(!types_ml.contains("Csil_cbor.t"));

    let codec = generate_codec(&spec).expect("codec emitted");
    assert!(codec.contains("encode_standalone_type_metadata"));
    assert!(codec.contains("decode_standalone_type_metadata"));
    assert!(!codec.contains("no codec for"));
}

/// Regression test for the `.default`-suffixed literal choice arm bug found while
/// sweeping examples/build-integration/npm-project/api.csil: CSIL's grammar
/// attaches a trailing control operator to the immediately preceding primary
/// type, so the last arm of `text / "low" / "normal" / "high" .default "normal"`
/// parses as `Constrained { base_type: Literal("high"), .. }`, not a bare
/// `Literal`. Before `choice_arm_literal`, that arm fell out of the literal-enum
/// classification entirely (dropping it into the general union path with no
/// codec for its still-constrained payload) instead of becoming its own
/// `High` constructor alongside the other literals.
#[test]
fn choice_literal_arm_survives_trailing_default() {
    let choices = vec![
        builtin("text"),
        text_literal("low"),
        text_literal("normal"),
        CsilTypeExpression::Constrained {
            base_type: Box::new(text_literal("high")),
            constraints: vec![csilgen_common::CsilControlOperator::Default(
                CsilLiteralValue::Text("normal".to_string()),
            )],
        },
    ];
    let decl = generate_type_choice("Priority", &choices);
    assert_eq!(
        decl,
        "type priority = Low | Normal | High | Other of string"
    );

    let records = std::collections::HashSet::new();
    let choice_set = std::collections::HashSet::new();
    let aliases = std::collections::HashMap::new();
    let (enc, dec) = emit_choice_codec("Priority", &choices, &records, &choice_set, &aliases);
    assert!(!enc.contains("no codec for"));
    assert!(!dec.contains("no codec for"));
    assert!(enc.contains("High -> Cbor.Array [Cbor.int64 3L; Cbor.Text \"high\"]"));
}

/// A spec with an inline (unnamed) *mixed* choice field — a named-record arm plus
/// a literal arm, so it has a non-literal member and must code as the tagged sum
/// `[variant_index, value]`, matching the contract already proven for named
/// choices by `mixed_union_encodes_tagged_sum_not_bare_text`.
fn inline_mixed_choice_spec() -> CsilSpecSerialized {
    let person = group_rule("Person", vec![bare_entry("name", builtin("text"))]);
    let ticket = group_rule(
        "Ticket",
        vec![
            bare_entry("id", builtin("text")),
            optional_entry(
                "assignee",
                CsilTypeExpression::Choice(vec![
                    CsilTypeExpression::Reference("Person".to_string()),
                    text_literal("unassigned"),
                ]),
            ),
        ],
    );
    CsilSpecSerialized {
        rules: vec![person, ticket],
        source_content: None,
        service_count: 0,
        fields_with_metadata_count: 0,
        declared_names: Default::default(),
    }
}

/// Compiles and round-trips an inline mixed-choice field's synthesized codec with
/// dune, proving the actual wire bytes (tagged sum) rather than just the
/// generated source text. Skips cleanly when dune is not on PATH.
#[test]
fn inline_choice_mixed_field_round_trips_through_dune() {
    let have = std::process::Command::new("dune")
        .arg("--version")
        .output()
        .is_ok();
    if !have {
        eprintln!("skipping: no dune on PATH");
        return;
    }
    let spec = inline_mixed_choice_spec();
    let cfg = GeneratorConfig {
        target: "ocaml-client".into(),
        output_dir: "/tmp".into(),
        options: HashMap::new(),
    };
    let files = generate_ocaml(&spec, &cfg).unwrap();

    let dir =
        std::env::temp_dir().join(format!("csilgen-ocaml-inline-mixed-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    for f in &files {
        std::fs::write(dir.join(&f.path), &f.content).unwrap();
    }
    std::fs::write(dir.join("dune-project"), "(lang dune 3.0)\n").unwrap();
    std::fs::write(
        dir.join("dune"),
        "(executable (name test) (modules types csil_cbor codec test))\n",
    )
    .unwrap();
    std::fs::write(dir.join("test.ml"), INLINE_MIXED_CHOICE_DRIVER_OCAML).unwrap();

    let run = std::process::Command::new("dune")
        .arg("exec")
        .arg("--profile")
        .arg("release")
        .arg("--root")
        .arg(&dir)
        .arg("./test.exe")
        .output()
        .unwrap();
    assert!(
        run.status.success(),
        "ocaml inline mixed-choice check failed:\n{}{}",
        String::from_utf8_lossy(&run.stdout),
        String::from_utf8_lossy(&run.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&run.stdout).trim(), "ok");
    let _ = std::fs::remove_dir_all(&dir);
}

const INLINE_MIXED_CHOICE_DRIVER_OCAML: &str = r#"let () =
  let alice : Types.person = { name = "Alice" } in
  let t1 : Types.ticket = { id = "T-1"; assignee = Some (Types.Person alice) } in
  let t1_back = Codec.decode_ticket_bytes (Codec.encode_ticket_bytes t1) in
  (match t1_back.assignee with
   | Some (Types.Person p) -> assert (p.name = "Alice")
   | _ -> failwith "expected Some (Person alice)");
  let t2 : Types.ticket = { id = "T-2"; assignee = Some Types.Unassigned } in
  let t2_back = Codec.decode_ticket_bytes (Codec.encode_ticket_bytes t2) in
  assert (t2_back.assignee = Some Types.Unassigned);
  let t3 : Types.ticket = { id = "T-3"; assignee = None } in
  let t3_back = Codec.decode_ticket_bytes (Codec.encode_ticket_bytes t3) in
  assert (t3_back.assignee = None);
  (* wire proof: the tagged sum, not a bare literal or an opaque blob, since the
     choice has a non-literal (Person) arm. *)
  (match Codec.encode_ticket_assignee Types.Unassigned with
   | Csil_cbor.Array [ Csil_cbor.Uint 1L; Csil_cbor.Text "unassigned" ] -> ()
   | _ -> failwith "expected [1; \"unassigned\"]");
  (match Codec.encode_ticket_assignee (Types.Person alice) with
   | Csil_cbor.Array [ Csil_cbor.Uint 0L; Csil_cbor.Map _ ] -> ()
   | _ -> failwith "expected [0; <person map>]");
  print_string "ok\n"
"#;

/// A spec with an inline (unnamed) *all-literal* choice field — the closed
/// literal-enum shape, so it must code as the bare CBOR literal (its own
/// discriminant), never the tagged sum.
fn inline_all_literal_choice_spec() -> CsilSpecSerialized {
    let order = group_rule(
        "Order",
        vec![
            bare_entry("id", builtin("text")),
            bare_entry(
                "status",
                CsilTypeExpression::Choice(vec![
                    text_literal("pending"),
                    text_literal("shipped"),
                    text_literal("delivered"),
                ]),
            ),
        ],
    );
    CsilSpecSerialized {
        rules: vec![order],
        source_content: None,
        service_count: 0,
        fields_with_metadata_count: 0,
        declared_names: Default::default(),
    }
}

/// Compiles and round-trips an inline all-literal-choice field's synthesized
/// codec with dune, proving the actual wire bytes (bare literal, not a tagged
/// sum) rather than just the generated source text. Skips cleanly when dune is
/// not on PATH.
#[test]
fn inline_choice_all_literal_field_round_trips_through_dune() {
    let have = std::process::Command::new("dune")
        .arg("--version")
        .output()
        .is_ok();
    if !have {
        eprintln!("skipping: no dune on PATH");
        return;
    }
    let spec = inline_all_literal_choice_spec();
    let cfg = GeneratorConfig {
        target: "ocaml-client".into(),
        output_dir: "/tmp".into(),
        options: HashMap::new(),
    };
    let files = generate_ocaml(&spec, &cfg).unwrap();

    let dir = std::env::temp_dir().join(format!(
        "csilgen-ocaml-inline-literal-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    for f in &files {
        std::fs::write(dir.join(&f.path), &f.content).unwrap();
    }
    std::fs::write(dir.join("dune-project"), "(lang dune 3.0)\n").unwrap();
    std::fs::write(
        dir.join("dune"),
        "(executable (name test) (modules types csil_cbor codec test))\n",
    )
    .unwrap();
    std::fs::write(dir.join("test.ml"), INLINE_ALL_LITERAL_CHOICE_DRIVER_OCAML).unwrap();

    let run = std::process::Command::new("dune")
        .arg("exec")
        .arg("--profile")
        .arg("release")
        .arg("--root")
        .arg(&dir)
        .arg("./test.exe")
        .output()
        .unwrap();
    assert!(
        run.status.success(),
        "ocaml inline all-literal-choice check failed:\n{}{}",
        String::from_utf8_lossy(&run.stdout),
        String::from_utf8_lossy(&run.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&run.stdout).trim(), "ok");
    let _ = std::fs::remove_dir_all(&dir);
}

const INLINE_ALL_LITERAL_CHOICE_DRIVER_OCAML: &str = r#"let () =
  let o1 : Types.order = { id = "O-1"; status = Types.Pending } in
  let o1_back = Codec.decode_order_bytes (Codec.encode_order_bytes o1) in
  assert (o1_back.status = Types.Pending);
  (* wire proof: an ALL-literal choice is the bare CBOR text, never a tagged
     sum. *)
  (match Codec.encode_order_status Types.Shipped with
   | Csil_cbor.Text "shipped" -> ()
   | _ -> failwith "expected bare CBOR text \"shipped\"");
  assert (Codec.decode_order_status (Csil_cbor.Text "delivered") = Types.Delivered);
  (* An unknown literal must be rejected, not silently accepted. *)
  (try
     let (_ : Types.order_status) = Codec.decode_order_status (Csil_cbor.Text "bogus") in
     failwith "expected failure for unknown literal"
   with Failure _ -> ());
  print_string "ok\n"
"#;

// --- generalized hoisting: array/map/tuple positions, nested -----------------

/// A "torture" spec exercising an inline choice (mixed, and OCaml's own
/// all-literal-must-still-be-named case) in every container position — an array
/// element, a map key, a map value, and a tuple slot — plus two shapes nested at
/// least two levels deep: an array of arrays, and a group nested inside an array
/// nested inside a field's own inline group. `csilgen_common::hoist_inline_composites`
/// must reach every one of these, not just a direct record field.
fn torture_spec() -> CsilSpecSerialized {
    let widget = group_rule("Widget", vec![bare_entry("name", builtin("text"))]);
    let mixed_choice = |literal: &str| {
        CsilTypeExpression::Choice(vec![
            CsilTypeExpression::Reference("Widget".to_string()),
            text_literal(literal),
        ])
    };
    let tuple_entry = |value_type: CsilTypeExpression| CsilGroupEntry {
        key: None,
        value_type,
        occurrence: None,
        metadata: vec![],
        doc_comments: vec![],
    };
    let torture = group_rule(
        "Torture",
        vec![
            // Array element: a mixed inline choice (tagged-sum shape).
            bare_entry(
                "tags",
                CsilTypeExpression::Array {
                    element_type: Box::new(mixed_choice("unassigned")),
                    occurrence: None,
                },
            ),
            // Array element: an all-literal inline choice — OCaml still hoists this
            // (unlike TS/Java/C#/Kotlin) because a field/element type must be named;
            // see hoist.rs's module doc.
            bare_entry(
                "codes",
                CsilTypeExpression::Array {
                    element_type: Box::new(CsilTypeExpression::Choice(vec![
                        text_literal("red"),
                        text_literal("green"),
                        text_literal("blue"),
                    ])),
                    occurrence: None,
                },
            ),
            // Map value: a mixed inline choice.
            bare_entry(
                "labels",
                CsilTypeExpression::Map {
                    key: Box::new(builtin("text")),
                    value: Box::new(mixed_choice("missing")),
                    occurrence: None,
                },
            ),
            // Map key: an all-literal inline choice.
            bare_entry(
                "flags",
                CsilTypeExpression::Map {
                    key: Box::new(CsilTypeExpression::Choice(vec![
                        text_literal("on"),
                        text_literal("off"),
                    ])),
                    value: Box::new(builtin("bool")),
                    occurrence: None,
                },
            ),
            // Tuple slot: a mixed inline choice at index 1 (index 0 stays a plain int).
            bare_entry(
                "coord",
                CsilTypeExpression::Tuple(CsilGroupExpression {
                    compact: false,
                    entries: vec![
                        tuple_entry(builtin("int")),
                        tuple_entry(mixed_choice("origin")),
                    ],
                }),
            ),
            // Nested two levels: an array of arrays of a mixed inline choice.
            bare_entry(
                "matrix",
                CsilTypeExpression::Array {
                    element_type: Box::new(CsilTypeExpression::Array {
                        element_type: Box::new(mixed_choice("empty_cell")),
                        occurrence: None,
                    }),
                    occurrence: None,
                },
            ),
            // Nested three levels: the field's own inline group, containing an array
            // of an inline group, containing a mixed inline choice.
            bare_entry(
                "nested",
                CsilTypeExpression::Group(CsilGroupExpression {
                    compact: false,
                    entries: vec![bare_entry(
                        "inner",
                        CsilTypeExpression::Array {
                            element_type: Box::new(CsilTypeExpression::Group(
                                CsilGroupExpression {
                                    compact: false,
                                    entries: vec![bare_entry("deep", mixed_choice("leaf"))],
                                },
                            )),
                            occurrence: None,
                        },
                    )],
                }),
            ),
        ],
    );
    CsilSpecSerialized {
        rules: vec![widget, torture],
        source_content: None,
        service_count: 0,
        fields_with_metadata_count: 0,
        declared_names: Default::default(),
    }
}

/// Every container position (array element, map key, map value, tuple slot) — and
/// every nesting depth among them, up to three levels for the field's own inline
/// group — resolves to its own named rule with a full codec, matching the
/// `<Owner>_<field>`/`_item`/`_key`/`_value`/`_<index>` naming
/// `wasm/csilgen-typescript-generator/src/hoist.rs` establishes. No position falls
/// through to the opaque `Csil_cbor.t` escape hatch or its `no codec for` stub.
#[test]
fn torture_spec_hoists_every_container_position_recursively() {
    let spec = csilgen_common::hoist_inline_composites(
        &torture_spec(),
        csilgen_common::HoistOptions {
            hoist_all_literal_choices: true,
        },
    );
    let (types_ml, mli) = generate_types(&spec);
    for name in [
        "torture_tags_item",              // array element (mixed choice)
        "torture_codes_item",             // array element (all-literal choice)
        "torture_labels_value",           // map value (mixed choice)
        "torture_flags_key",              // map key (all-literal choice)
        "torture_coord_1",                // tuple slot (mixed choice)
        "torture_matrix_item_item",       // array-of-array, 2 levels deep
        "torture_nested",                 // the field's own inline group
        "torture_nested_inner_item",      // array-of-group inside it, 2 levels deep
        "torture_nested_inner_item_deep", // choice inside that group, 3 levels deep
    ] {
        assert!(
            types_ml.contains(name),
            "missing synthesized type `{name}`:\n{types_ml}"
        );
        assert!(mli.contains(name), "missing from .mli `{name}`:\n{mli}");
    }
    assert!(
        !types_ml.contains("Csil_cbor.t"),
        "an inline composite fell through to the opaque escape hatch:\n{types_ml}"
    );

    let codec = generate_codec(&spec).expect("codec emitted");
    for f in [
        "encode_torture_tags_item",
        "decode_torture_tags_item",
        "encode_torture_codes_item",
        "decode_torture_codes_item",
        "encode_torture_labels_value",
        "decode_torture_labels_value",
        "encode_torture_flags_key",
        "decode_torture_flags_key",
        "encode_torture_coord_1",
        "decode_torture_coord_1",
        "encode_torture_matrix_item_item",
        "decode_torture_matrix_item_item",
        "encode_torture_nested",
        "decode_torture_nested",
        "encode_torture_nested_inner_item",
        "decode_torture_nested_inner_item",
        "encode_torture_nested_inner_item_deep",
        "decode_torture_nested_inner_item_deep",
    ] {
        assert!(codec.contains(f), "missing hoisted codec `{f}`:\n{codec}");
    }
    assert!(
        !codec.contains("no codec for"),
        "unsupported field shape:\n{codec}"
    );

    // The mixed choices code as the tagged sum (a record arm plus a literal arm);
    // the all-literal ones (codes/flags) stay the closed bare-literal enum, exactly
    // like a named choice — hoisting doesn't change which shape a choice gets.
    assert!(codec.contains(
        "match v with Widget csil_x -> Cbor.Array [Cbor.int64 0L; (encode_widget csil_x)] | Unassigned -> Cbor.Array [Cbor.int64 1L; Cbor.Text \"unassigned\"]"
    ));
    assert!(codec.contains("match v with Red -> Cbor.Text \"red\" | Green -> Cbor.Text \"green\" | Blue -> Cbor.Text \"blue\""));
}

/// Compiles and round-trips the torture spec's codec with dune, proving actual wire
/// bytes for two of the generalized positions: an array-of-inline-choice element
/// (`tags`) and a map-value inline choice (`labels`). Both assert the tagged-sum
/// `[variant_index, value]` shape at the correct 0-based index, and that decode
/// validates a literal arm's payload against its expected text rather than trusting
/// the index alone (a corrupted payload at a literal arm's index must fail, not
/// silently decode as that literal). Skips cleanly when dune is not on PATH.
#[test]
fn torture_array_and_map_positions_round_trip_through_dune() {
    let have = std::process::Command::new("dune")
        .arg("--version")
        .output()
        .is_ok();
    if !have {
        eprintln!("skipping: no dune on PATH");
        return;
    }
    let spec = torture_spec();
    let cfg = GeneratorConfig {
        target: "ocaml-client".into(),
        output_dir: "/tmp".into(),
        options: HashMap::new(),
    };
    let files = generate_ocaml(&spec, &cfg).unwrap();

    let dir = std::env::temp_dir().join(format!("csilgen-ocaml-torture-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    for f in &files {
        std::fs::write(dir.join(&f.path), &f.content).unwrap();
    }
    std::fs::write(dir.join("dune-project"), "(lang dune 3.0)\n").unwrap();
    std::fs::write(
        dir.join("dune"),
        "(executable (name test) (modules types csil_cbor codec test))\n",
    )
    .unwrap();
    std::fs::write(dir.join("test.ml"), TORTURE_DRIVER_OCAML).unwrap();

    let run = std::process::Command::new("dune")
        .arg("exec")
        .arg("--profile")
        .arg("release")
        .arg("--root")
        .arg(&dir)
        .arg("./test.exe")
        .output()
        .unwrap();
    assert!(
        run.status.success(),
        "ocaml torture-spec check failed:\n{}{}",
        String::from_utf8_lossy(&run.stdout),
        String::from_utf8_lossy(&run.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&run.stdout).trim(), "ok");
    let _ = std::fs::remove_dir_all(&dir);
}

const TORTURE_DRIVER_OCAML: &str = r#"let () =
  let widget : Types.widget = { name = "spinner" } in
  let t : Types.torture = {
    tags = [ Types.Widget widget; Types.Unassigned ];
    codes = [ Types.Red; Types.Green; Types.Blue ];
    labels = [ ("k1", Types.Widget widget); ("k2", Types.Missing) ];
    flags = [ (Types.On, true); (Types.Off, false) ];
    coord = (7L, Types.Widget widget);
    matrix = [ [ Types.Widget widget; Types.Empty_cell ] ];
    nested = { inner = [ { deep = Types.Widget widget }; { deep = Types.Leaf } ] };
  } in
  let t_back = Codec.decode_torture_bytes (Codec.encode_torture_bytes t) in
  assert (t_back.tags = t.tags);
  assert (t_back.codes = t.codes);
  assert (t_back.labels = t.labels);
  assert (t_back.flags = t.flags);
  assert (t_back.coord = t.coord);
  assert (t_back.matrix = t.matrix);
  assert (t_back.nested = t.nested);

  (* Array-of-inline-choice element (`tags`): wire proof of the tagged sum at its
     declared 0-based index, for both the record arm and the literal arm. *)
  (match Codec.encode_torture_tags_item Types.Unassigned with
   | Csil_cbor.Array [ Csil_cbor.Uint 1L; Csil_cbor.Text "unassigned" ] -> ()
   | _ -> failwith "expected [1; \"unassigned\"]");
  (match Codec.encode_torture_tags_item (Types.Widget widget) with
   | Csil_cbor.Array [ Csil_cbor.Uint 0L; Csil_cbor.Map _ ] -> ()
   | _ -> failwith "expected [0; <widget map>]");
  (* Literal validation: a payload that doesn't match the literal arm's own text at
     its own index must be rejected, not silently accepted as that arm. *)
  (try
     let (_ : Types.torture_tags_item) =
       Codec.decode_torture_tags_item
         (Csil_cbor.Array [ Csil_cbor.Uint 1L; Csil_cbor.Text "wrong" ])
     in
     failwith "expected failure for a mismatched literal payload"
   with Failure _ -> ());

  (* Map-value inline choice (`labels`): the same tagged-sum + literal-validation
     proof, one container position over. *)
  (match Codec.encode_torture_labels_value Types.Missing with
   | Csil_cbor.Array [ Csil_cbor.Uint 1L; Csil_cbor.Text "missing" ] -> ()
   | _ -> failwith "expected [1; \"missing\"]");
  (match Codec.encode_torture_labels_value (Types.Widget widget) with
   | Csil_cbor.Array [ Csil_cbor.Uint 0L; Csil_cbor.Map _ ] -> ()
   | _ -> failwith "expected [0; <widget map>]");
  (try
     let (_ : Types.torture_labels_value) =
       Codec.decode_torture_labels_value
         (Csil_cbor.Array [ Csil_cbor.Uint 1L; Csil_cbor.Text "wrong" ])
     in
     failwith "expected failure for a mismatched literal payload"
   with Failure _ -> ());

  print_string "ok\n"
"#;

// --- self-contained package mode --------------------------------------------

/// A `GeneratorConfig` for `target` whose `emit_packages` option is the given JSON
/// array (or absent when `None`), so a test can request — or not — a package.
fn package_config(target: &str, emit_packages: Option<serde_json::Value>) -> GeneratorConfig {
    let mut options = HashMap::new();
    if let Some(langs) = emit_packages {
        options.insert("emit_packages".to_string(), langs);
    }
    GeneratorConfig {
        target: target.into(),
        output_dir: "/tmp".into(),
        options,
    }
}

#[test]
fn package_files_absent_without_request() {
    // No `emit_packages`: the output is the unchanged flat surface (no scaffolding,
    // modules at the root rather than under `lib/`).
    let spec = corndogs_spec();
    let cfg = package_config("ocaml-client", None);
    let files = generate_ocaml(&spec, &cfg).unwrap();
    let paths: Vec<&str> = files.iter().map(|f| f.path.as_str()).collect();
    assert!(paths.contains(&"types.ml"));
    assert!(paths.contains(&"client.ml"));
    assert!(!paths.contains(&"dune-project"));
    assert!(!paths.iter().any(|p| p.ends_with(".opam")));
    assert!(!paths.contains(&"genquickstart.md"));
    assert!(!paths.iter().any(|p| p.starts_with("lib/")));
}

// --- package README + CSIL-RPC Quickstart -----------------------------------

/// `Name = { .. }` parses to `TypeDef(Group(..))` (not `GroupDef`), so build the
/// pingpong records that way to guard the README path against the real parser.
fn record_typedef(name: &str, entries: Vec<CsilGroupEntry>) -> CsilRule {
    CsilRule {
        name: name.to_string(),
        rule_type: CsilRuleType::TypeDef(CsilTypeExpression::Group(CsilGroupExpression {
            compact: false,
            entries,
        })),
        position: pos(),
        doc_comments: vec![],
    }
}

/// A minimal `ping: Ping -> Pong` service over two single-field records — the canonical
/// Quickstart shape, with records as `TypeDef(Group)` per the real parser.
fn pingpong_spec() -> CsilSpecSerialized {
    CsilSpecSerialized {
        rules: vec![
            record_typedef("Ping", vec![bare_entry("msg", builtin("text"))]),
            record_typedef("Pong", vec![bare_entry("msg", builtin("text"))]),
            CsilRule {
                name: "Echo".into(),
                rule_type: CsilRuleType::ServiceDef(CsilServiceDefinition {
                    operations: vec![CsilServiceOperation {
                        name: "ping".into(),
                        input_type: CsilTypeExpression::Reference("Ping".into()),
                        output_type: CsilTypeExpression::Reference("Pong".into()),
                        direction: CsilServiceDirection::Unidirectional,
                        position: pos(),
                        doc_comments: vec![],
                        wire_id: None,
                    }],
                    wire_id: None,
                }),
                position: pos(),
                doc_comments: vec![],
            },
        ],
        source_content: None,
        service_count: 1,
        fields_with_metadata_count: 0,
        declared_names: Default::default(),
    }
}

/// An `Echo` service with a `->` op (`ping`) AND a record `<->` op (`watch`), both over
/// the single-field `Ping`/`Pong` records — so all three genquickstart sections render
/// their full library-based examples.
fn transports_spec() -> CsilSpecSerialized {
    CsilSpecSerialized {
        rules: vec![
            record_typedef("Ping", vec![bare_entry("msg", builtin("text"))]),
            record_typedef("Pong", vec![bare_entry("msg", builtin("text"))]),
            CsilRule {
                name: "Echo".into(),
                rule_type: CsilRuleType::ServiceDef(CsilServiceDefinition {
                    operations: vec![
                        CsilServiceOperation {
                            name: "ping".into(),
                            input_type: CsilTypeExpression::Reference("Ping".into()),
                            output_type: CsilTypeExpression::Reference("Pong".into()),
                            direction: CsilServiceDirection::Unidirectional,
                            position: pos(),
                            doc_comments: vec![],
                            wire_id: Some(7),
                        },
                        CsilServiceOperation {
                            name: "watch".into(),
                            input_type: CsilTypeExpression::Reference("Ping".into()),
                            output_type: CsilTypeExpression::Reference("Pong".into()),
                            direction: CsilServiceDirection::Bidirectional,
                            position: pos(),
                            doc_comments: vec![],
                            wire_id: Some(3),
                        },
                    ],
                    wire_id: Some(1),
                }),
                position: pos(),
                doc_comments: vec![],
            },
        ],
        source_content: None,
        service_count: 1,
        fields_with_metadata_count: 0,
        declared_names: Default::default(),
    }
}

/// These assert the structural contract of the emitted genquickstart; the companion
/// `genquickstart_carriers_compile_against_lib` proves the same carriers actually
/// compile against the real package + transport library when a toolchain is present.
#[test]
fn single_arm_spec_keeps_the_one_method_seam() {
    let out = generate_client(&transports_spec());
    assert!(out.contains("let make_client ~call = { call }"));
    assert!(!out.contains("call_reply"));
}

#[test]
fn timestamp_codec_canonicalizes_both_ways() {
    let spec = CsilSpecSerialized {
        rules: vec![group_rule(
            "Stamp",
            vec![bare_entry("at", builtin("timestamp"))],
        )],
        source_content: None,
        service_count: 0,
        fields_with_metadata_count: 0,
        declared_names: Default::default(),
    };
    let codec = generate_codec(&spec).expect("codec");
    assert!(codec.contains("(Cbor.Tag (0, Cbor.Text (Cbor.canonical_timestamp v.at)))"));
    assert!(codec.contains("Cbor.Tag (0, Cbor.Text csil_s) -> Cbor.canonical_timestamp csil_s"));
}

#[test]
fn genquickstart_intro_credits_transport_lib() {
    let spec = transports_spec();
    let cfg = package_config("ocaml-client", Some(serde_json::json!(["ocaml"])));
    let files = generate_ocaml(&spec, &cfg).unwrap();
    let c = &readme_of(&files);

    // The intro credits the library for the envelope/framing/lifecycle and names the
    // carrier-only contribution; the Consume section adds the transport dep with a
    // "not yet published" caveat.
    assert!(c.contains("`csilgen-transport` library owns the"));
    assert!(c.contains("*carrier*"));
    assert!(c.contains("(libraries echo csilgen-transport unix)"));
    assert!(c.contains("not yet published"));
}

#[test]
fn genquickstart_rpc_section_uses_lib_envelope_over_http() {
    let spec = transports_spec();
    let cfg = package_config("ocaml-client", Some(serde_json::json!(["ocaml"])));
    let files = generate_ocaml(&spec, &cfg).unwrap();
    let c = &readme_of(&files);

    assert!(c.contains("## CSIL-RPC (HTTP)"));
    // The carrier implements the generated transport seam (the `client.call` record).
    assert!(c.contains("Client.make_client ~call"));
    // The envelope is the library's RPC request/response — never hand-rolled.
    assert!(c.contains("Rpc.new_request service op payload"));
    assert!(c.contains("Rpc.encode_request req"));
    assert!(c.contains("Rpc.decode_response resp_bytes"));
    assert!(c.contains("Rpc.as_transport_error resp"));
    // It POSTs the canonical mount over the stdlib HTTP carrier.
    assert!(c.contains("/csil/v1/rpc"));
    assert!(c.contains("POST %s HTTP/1.1"));
    // The carrier only moves bytes; the generated client resolves reply arms.
    assert!(!c.contains("resolve_rpc_reply"));
    // The typed client is constructed over the carrier with a base URL, and the example
    // call passes a generated sample request literal.
    assert!(c.contains("make_rpc_client \"http://localhost:5080\""));
    assert!(c.contains("Client.Echo.ping client req"));
    assert!(c.contains("let req : Types.ping = { msg = \"example\" }"));
}

#[test]
fn genquickstart_events_section_handshake_and_router_dispatch() {
    let spec = transports_spec();
    let cfg = package_config("ocaml-client", Some(serde_json::json!(["ocaml"])));
    let files = generate_ocaml(&spec, &cfg).unwrap();
    let c = &readme_of(&files);

    assert!(c.contains("## CSIL-Events (TLS)"));
    // A frame carrier built on the library's length-prefix framing over a stream.
    // The carrier is built with an explicit max-frame limit so an operator can see and
    // change the guard without editing generated source (conventions doc §5).
    assert!(c.contains("Carrier.stream_carrier_with_max_frame ~max_frame ic oc"));
    assert!(c.contains("let max_frame = Conventions.max_frame_default"));
    assert!(c.contains("TLS swap point"));
    // The $hello / $hello-ack handshake via the library control plane.
    assert!(c.contains("Events.encode_hello hello"));
    assert!(c.contains("Events.decode_hello_ack frame"));
    assert!(c.contains("Events.parse_profile ack.ack_profile"));
    // The $ping / $pong heartbeat answered with the library Heartbeat.
    assert!(c.contains("Events.ping_name"));
    assert!(c.contains("Events.encode_heartbeat hb"));
    // Dispatch into the generated server router + one outbound event via the codec.
    assert!(c.contains("Events.new_verbose_event (Some \"Echo\") \"watch\""));
    assert!(c.contains("Codec.encode_pong_bytes value"));
    assert!(c.contains("Services.Echo.route handler ~op:name ~payload:ev.payload"));
    // The handler record decodes the inbound channel payload with the generated codec.
    assert!(c.contains("Services.Echo.handler"));
    assert!(c.contains("Codec.decode_ping_bytes payload"));
}

#[test]
fn genquickstart_datagrams_section_send_and_late_response() {
    let spec = transports_spec();
    let cfg = package_config("ocaml-client", Some(serde_json::json!(["ocaml"])));
    let files = generate_ocaml(&spec, &cfg).unwrap();
    let c = &readme_of(&files);

    assert!(c.contains("## CSIL-Datagrams (UDP)"));
    // The UDP datagram carrier comes from the library, over a connected unix socket.
    assert!(c.contains("Udp.udp_datagram_carrier sock"));
    assert!(c.contains("Unix.SOCK_DGRAM"));
    // Encode the `->` request via the generated codec, wrap in the library's Datagram.
    assert!(c.contains("op_ord = 7L"));
    assert!(c.contains("let req : Types.ping = { msg = \"example\" }"));
    assert!(c.contains("Datagrams.new_datagram op_ord 0L (Codec.encode_ping_bytes req)"));
    assert!(c.contains("Datagrams.encode_datagram dg"));
    // The recv path decodes a late datagram into the RESPONSE type, with the caveat.
    assert!(c.contains("Datagrams.decode_datagram bytes"));
    assert!(c.contains("Codec.decode_pong_bytes dg.payload"));
    assert!(c.contains("MAY arrive later"));
    assert!(c.contains("synchronous response"));
}

#[test]
fn genquickstart_transports_option_selects_sections() {
    // A subset names only events: the RPC and Datagrams sections are suppressed.
    let spec = transports_spec();
    let mut cfg = package_config("ocaml-client", Some(serde_json::json!(["ocaml"])));
    cfg.options.insert(
        "genquickstart_transports".to_string(),
        serde_json::json!(["events"]),
    );
    let files = generate_ocaml(&spec, &cfg).unwrap();
    let c = &readme_of(&files);

    assert!(c.contains("## CSIL-Events (TLS)"));
    assert!(!c.contains("## CSIL-RPC (HTTP)"));
    assert!(!c.contains("## CSIL-Datagrams (UDP)"));
}

#[test]
fn genquickstart_no_channel_op_shows_handshake_note() {
    // The pingpong spec has no `<->` op: the Events section still shows the handshake +
    // heartbeat, with a note where the dispatch would go.
    let spec = pingpong_spec();
    let cfg = package_config("ocaml-client", Some(serde_json::json!(["ocaml"])));
    let files = generate_ocaml(&spec, &cfg).unwrap();
    let c = &readme_of(&files);

    assert!(c.contains("## CSIL-Events (TLS)"));
    assert!(c.contains("Events.encode_hello hello"));
    assert!(c.contains("no generated channel router"));
    // No handler/router dispatch is wired without a channel op.
    assert!(!c.contains("Services.Echo.route"));
}

/// The `genquickstart.md` body, or a panic naming the missing file.
fn readme_of(files: &[GeneratedFile]) -> String {
    files
        .iter()
        .find(|f| f.path == "genquickstart.md")
        .expect("genquickstart.md emitted at the package root")
        .content
        .clone()
}

#[test]
fn package_readme_absent_without_request() {
    let spec = pingpong_spec();
    let cfg = package_config("ocaml-client", None);
    let files = generate_ocaml(&spec, &cfg).unwrap();
    assert!(!files.iter().any(|f| f.path == "genquickstart.md"));
}

#[test]
fn package_readme_opt_out_suppresses_only_readme() {
    let spec = pingpong_spec();

    // By default the README is emitted alongside the package scaffolding.
    let default_cfg = package_config("ocaml-client", Some(serde_json::json!(["ocaml"])));
    let default_files = generate_ocaml(&spec, &default_cfg).unwrap();
    assert!(default_files.iter().any(|f| f.path == "genquickstart.md"));

    // An explicit `emit_readme: false` suppresses only the README; the dune/opam
    // scaffolding and the relocated sources are unchanged.
    let mut cfg = package_config("ocaml-client", Some(serde_json::json!(["ocaml"])));
    cfg.options
        .insert("emit_readme".to_string(), serde_json::json!(false));
    let files = generate_ocaml(&spec, &cfg).unwrap();
    let paths: Vec<&str> = files.iter().map(|f| f.path.as_str()).collect();
    assert!(!paths.contains(&"genquickstart.md"));
    assert!(paths.contains(&"dune-project"));
    assert!(paths.iter().any(|p| p.ends_with(".opam")));
    assert!(paths.contains(&"lib/types.ml"));
}

#[test]
fn package_files_absent_when_other_language_requested() {
    // A shared `emit_packages` naming only other languages must leave OCaml output
    // byte-identical to the no-option case.
    let spec = corndogs_spec();
    let cfg = package_config("ocaml-client", Some(serde_json::json!(["go", "rust"])));
    let files = generate_ocaml(&spec, &cfg).unwrap();
    let paths: Vec<&str> = files.iter().map(|f| f.path.as_str()).collect();
    assert!(!paths.contains(&"dune-project"));
    assert!(!paths.iter().any(|p| p.starts_with("lib/")));
}

#[test]
fn package_files_emitted_when_ocaml_requested() {
    let spec = corndogs_spec();
    let cfg = package_config("ocaml-client", Some(serde_json::json!(["go", "ocaml"])));
    let files = generate_ocaml(&spec, &cfg).unwrap();
    let paths: Vec<&str> = files.iter().map(|f| f.path.as_str()).collect();

    // The package name derives from the lone service (`CorndogsService`), sanitized
    // to a valid OCaml library name.
    assert!(paths.contains(&"dune-project"));
    assert!(paths.contains(&"corndogs_service.opam"));
    assert!(paths.contains(&"genquickstart.md"));
    assert!(paths.contains(&"lib/dune"));
    // The generated modules are relocated under `lib/`, none left at the root.
    assert!(paths.contains(&"lib/types.ml"));
    assert!(paths.contains(&"lib/codec.ml"));
    assert!(paths.contains(&"lib/client.ml"));
    assert!(!paths.contains(&"types.ml"));

    let lib_dune = files.iter().find(|f| f.path == "lib/dune").unwrap();
    assert!(lib_dune.content.contains("(name corndogs_service)"));
    assert!(lib_dune.content.contains("(public_name corndogs_service)"));
    let project = files.iter().find(|f| f.path == "dune-project").unwrap();
    assert!(project.content.contains("(lang dune 3.0)"));
    assert!(project.content.contains("(name corndogs_service)"));
}

#[test]
fn package_name_and_version_overrides_apply() {
    let spec = corndogs_spec();
    let mut options = HashMap::new();
    options.insert("emit_packages".to_string(), serde_json::json!(["ocaml"]));
    // A non-identifier override is sanitized to a valid OCaml lib name.
    options.insert("package_name".to_string(), serde_json::json!("My-Cool Lib"));
    options.insert("package_version".to_string(), serde_json::json!("2.3.4"));
    let cfg = GeneratorConfig {
        target: "ocaml-client".into(),
        output_dir: "/tmp".into(),
        options,
    };
    let files = generate_ocaml(&spec, &cfg).unwrap();
    let paths: Vec<&str> = files.iter().map(|f| f.path.as_str()).collect();
    assert!(paths.contains(&"my_cool_lib.opam"));
    assert!(paths.contains(&"lib/types.ml"));
    let opam = files.iter().find(|f| f.path == "my_cool_lib.opam").unwrap();
    assert!(opam.content.contains("version: \"2.3.4\""));
}

#[test]
fn sanitize_lib_name_produces_valid_names() {
    assert_eq!(sanitize_lib_name("CorndogsService"), "corndogs_service");
    assert_eq!(sanitize_lib_name("My-Cool Lib"), "my_cool_lib");
    // A leading digit is illegal for an OCaml lib name, so it gets a letter prefix.
    assert_eq!(sanitize_lib_name("3things"), "csil_3_things");
}

/// Generate an `ocaml-client` package into a temp dir and run `dune build` to prove
/// the emitted dune/opam scaffolding plus relocated modules form a buildable
/// package. Skips cleanly when dune is absent so the suite stays portable.
#[test]
fn package_builds_with_dune() {
    let have = std::process::Command::new("dune")
        .arg("--version")
        .output()
        .is_ok();
    if !have {
        eprintln!("skipping: no dune on PATH");
        return;
    }
    let spec = corndogs_spec();
    let cfg = package_config("ocaml-client", Some(serde_json::json!(["ocaml"])));
    let files = generate_ocaml(&spec, &cfg).unwrap();

    let dir = std::env::temp_dir().join(format!("csilgen-ocaml-pkg-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    for f in &files {
        let path = dir.join(&f.path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, &f.content).unwrap();
    }

    // The release profile mirrors the codec round-trip test: the generated source is
    // warning-clean there, so the build proves the package shape, not lint policy.
    let run = std::process::Command::new("dune")
        .arg("build")
        .arg("--profile")
        .arg("release")
        .arg("--root")
        .arg(&dir)
        .output()
        .unwrap();
    assert!(
        run.status.success(),
        "dune build of generated package failed:\n{}{}",
        String::from_utf8_lossy(&run.stdout),
        String::from_utf8_lossy(&run.stderr)
    );
    let _ = std::fs::remove_dir_all(&dir);
}

// --- genquickstart carrier verification -------------------------------------

/// Whether a tool answers `--version` on PATH (so the test skips cleanly off a CI
/// box without the OCaml toolchain rather than failing).
fn tool_on_path(tool: &str) -> bool {
    std::process::Command::new(tool)
        .arg("--version")
        .output()
        .is_ok()
}

/// Pull every fenced ```ocaml block out of the genquickstart, in document order.
/// Each block is a complete, copy-paste carrier example, so each becomes its own
/// executable for the compile-check.
fn ocaml_code_blocks(md: &str) -> Vec<String> {
    let mut blocks = Vec::new();
    let mut rest = md;
    while let Some(start) = rest.find("```ocaml\n") {
        let after = &rest[start + "```ocaml\n".len()..];
        let Some(end) = after.find("```") else { break };
        blocks.push(after[..end].to_string());
        rest = &after[end + 3..];
    }
    blocks
}

/// Compile-check the three transport carriers the genquickstart actually emits
/// against the REAL generated package and the reference `transports/ocaml` library.
///
/// The carriers use Unix sockets/TLS, so a `dune build` (typecheck + compile) is the
/// right bar — a full network run is not hermetic. The package is generated with both
/// surfaces (the package mode carries `Client` and `Services`), so all three sections
/// — CSIL-RPC (over `Client`), CSIL-Events (over `Services`), CSIL-Datagrams (over
/// `Client`) — resolve against one staged project. Skips cleanly when the OCaml
/// toolchain or the reference library is absent.
#[test]
fn genquickstart_carriers_compile_against_lib() {
    compile_genquickstart(transports_spec(), "single");
}

/// The multi-arm variant: the RPC carrier must also supply `call_reply`, which the
/// generated `Client.make_client` then requires.
#[test]
fn genquickstart_multi_arm_carriers_compile_against_lib() {
    let mut spec = transports_spec();
    spec.rules.push(record_typedef(
        "ServiceError",
        vec![bare_entry("code", builtin("int"))],
    ));
    if let CsilRuleType::ServiceDef(service) = &mut spec.rules[2].rule_type {
        service.operations[0].output_type = CsilTypeExpression::Choice(vec![
            CsilTypeExpression::Reference("Pong".into()),
            CsilTypeExpression::Reference("ServiceError".into()),
        ]);
    }
    let cfg = package_config("ocaml", Some(serde_json::json!(["ocaml"])));
    let md = readme_of(&generate_ocaml(&spec, &cfg).unwrap());
    assert!(md.contains("~call_reply:(fun ~service ~op ~payload ->"));
    assert!(!md.contains("resolve_rpc_reply"));
    compile_genquickstart(spec, "multi");
}

fn compile_genquickstart(spec: CsilSpecSerialized, tag: &str) {
    if !tool_on_path("dune") || !tool_on_path("ocaml") {
        eprintln!("skipping: no dune/ocaml on PATH");
        return;
    }
    // The reference transport library lives outside this crate, in the repo.
    let lib_src = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../transports/ocaml/lib")
        .canonicalize();
    let Ok(lib_src) = lib_src else {
        eprintln!("skipping: transports/ocaml/lib not found");
        return;
    };

    // A spec with a `->` op (drives RPC + Datagrams) AND a record `<->` op (drives the
    // Events router dispatch), so every section emits its full library-based example.
    let cfg = package_config("ocaml", Some(serde_json::json!(["ocaml"])));
    let files = generate_ocaml(&spec, &cfg).unwrap();

    let md = readme_of(&files);
    let blocks = ocaml_code_blocks(&md);
    assert_eq!(
        blocks.len(),
        3,
        "expected RPC + Events + Datagrams carrier blocks, got {}",
        blocks.len()
    );

    let dir = std::env::temp_dir().join(format!(
        "csilgen-ocaml-genquickstart-{tag}-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);

    // Stage the generated package as-is (its own dune-project is the build root); the
    // genquickstart.md doc itself is not a build input.
    for f in &files {
        if f.path == "genquickstart.md" {
            continue;
        }
        let path = dir.join(&f.path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, &f.content).unwrap();
    }

    // Vendor the reference transport library next to the package, as the library name
    // (`csilgen_transport`) the carriers `open Csilgen_transport`. A private
    // (public_name-less) copy needs no opam file; warnings are silenced so the
    // compile-check fails only on real type errors.
    let tdir = dir.join("transport");
    std::fs::create_dir_all(&tdir).unwrap();
    for entry in std::fs::read_dir(&lib_src).unwrap() {
        let entry = entry.unwrap();
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.ends_with(".ml") || name.ends_with(".mli") {
            std::fs::copy(entry.path(), tdir.join(name.as_ref())).unwrap();
        }
    }
    std::fs::write(
        tdir.join("dune"),
        "(library\n (name csilgen_transport)\n (libraries unix)\n (flags (:standard -w -a)))\n",
    )
    .unwrap();

    // Each carrier block becomes its own executable over the generated package
    // (`echo`) and the vendored transport library.
    for (i, block) in blocks.iter().enumerate() {
        let cdir = dir.join(format!("carrier_{i}"));
        std::fs::create_dir_all(&cdir).unwrap();
        std::fs::write(cdir.join("main.ml"), block).unwrap();
        std::fs::write(
            cdir.join("dune"),
            "(executable\n (name main)\n (libraries echo csilgen_transport unix)\n (flags (:standard -w -a)))\n",
        )
        .unwrap();
    }

    let run = std::process::Command::new("dune")
        .arg("build")
        .arg("--profile")
        .arg("release")
        .arg("--root")
        .arg(&dir)
        .output()
        .unwrap();
    assert!(
        run.status.success(),
        "dune build of emitted genquickstart carriers failed:\n{}{}",
        String::from_utf8_lossy(&run.stdout),
        String::from_utf8_lossy(&run.stderr)
    );
    let _ = std::fs::remove_dir_all(&dir);
}

// --- mixed-kind literal enum (the shared classify_choice migration fix) -----

fn int_literal(value: i64) -> CsilTypeExpression {
    CsilTypeExpression::Literal(CsilLiteralValue::Integer(value))
}

/// A spec with an inline choice mixing a text literal and an integer literal
/// (`"a" / 1`). Per the shared `csilgen_common::classify_choice` contract this is
/// STILL an all-literal `Enum` (ANY kind mix), not a `Union` — before this
/// generator's migration to the shared classifier it required a uniform
/// text-only or int-only vocabulary to recognize an enum at all, so a choice
/// like this misclassified as a `Union` (a `[variant_index, value]` tagged sum)
/// instead of the bare-literal wire every other all-literal choice gets.
fn mixed_kind_literal_choice_spec() -> CsilSpecSerialized {
    let record = group_rule(
        "MixedEnumRecord",
        vec![bare_entry(
            "code",
            CsilTypeExpression::Choice(vec![text_literal("a"), int_literal(1)]),
        )],
    );
    CsilSpecSerialized {
        rules: vec![record],
        source_content: None,
        service_count: 0,
        fields_with_metadata_count: 0,
        declared_names: Default::default(),
    }
}

/// The generated `types.ml` declares a real OCaml variant (one nullary
/// constructor per literal) for a mixed-kind enum, not a fallback to the opaque
/// `Csil_cbor.t` a generic `Union` arm without a payload type would otherwise
/// need.
#[test]
fn mixed_kind_literal_choice_emits_nullary_variant() {
    let cfg = GeneratorConfig {
        target: "ocaml-typesonly".into(),
        output_dir: "/tmp".into(),
        options: HashMap::new(),
    };
    let files = generate_ocaml(&mixed_kind_literal_choice_spec(), &cfg).unwrap();
    let types_ml = &files.iter().find(|f| f.path == "types.ml").unwrap().content;
    assert!(
        types_ml.contains("mixed_enum_record_code = A | V_1"),
        "expected a nullary-constructor variant for the mixed-kind choice:\n{types_ml}"
    );
    assert!(
        !types_ml.contains("Csil_cbor.t"),
        "a mixed-kind literal enum must be a real variant, not an opaque payload:\n{types_ml}"
    );
}

/// Compiles and round-trips the mixed-kind enum's generated codec with dune,
/// proving the actual wire bytes: a bare CBOR literal (never a tagged-sum array)
/// for BOTH the text member and the integer member, and that decode rejects an
/// unknown literal. Skips cleanly when dune is not on PATH.
#[test]
fn mixed_kind_literal_choice_round_trips_through_dune() {
    let have = std::process::Command::new("dune")
        .arg("--version")
        .output()
        .is_ok();
    if !have {
        eprintln!("skipping: no dune on PATH");
        return;
    }
    let spec = mixed_kind_literal_choice_spec();
    let cfg = GeneratorConfig {
        target: "ocaml-client".into(),
        output_dir: "/tmp".into(),
        options: HashMap::new(),
    };
    let files = generate_ocaml(&spec, &cfg).unwrap();

    let dir = std::env::temp_dir().join(format!("csilgen-ocaml-mixedenum-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    for f in &files {
        std::fs::write(dir.join(&f.path), &f.content).unwrap();
    }
    std::fs::write(dir.join("dune-project"), "(lang dune 3.0)\n").unwrap();
    std::fs::write(
        dir.join("dune"),
        "(executable (name test) (modules types csil_cbor codec test))\n",
    )
    .unwrap();
    std::fs::write(dir.join("test.ml"), MIXED_KIND_LITERAL_CHOICE_DRIVER_OCAML).unwrap();

    let run = std::process::Command::new("dune")
        .arg("exec")
        .arg("--profile")
        .arg("release")
        .arg("--root")
        .arg(&dir)
        .arg("./test.exe")
        .output()
        .unwrap();
    assert!(
        run.status.success(),
        "ocaml mixed-kind literal choice check failed:\n{}{}",
        String::from_utf8_lossy(&run.stdout),
        String::from_utf8_lossy(&run.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&run.stdout).trim(), "ok");
    let _ = std::fs::remove_dir_all(&dir);
}

const MIXED_KIND_LITERAL_CHOICE_DRIVER_OCAML: &str = r#"let () =
  (* Both kinds round-trip through the full record codec. *)
  let text_rec : Types.mixed_enum_record = { code = Types.A } in
  let text_back = Codec.decode_mixed_enum_record_bytes (Codec.encode_mixed_enum_record_bytes text_rec) in
  assert (text_back.code = Types.A);
  let int_rec : Types.mixed_enum_record = { code = Types.V_1 } in
  let int_back = Codec.decode_mixed_enum_record_bytes (Codec.encode_mixed_enum_record_bytes int_rec) in
  assert (int_back.code = Types.V_1);
  (* Wire proof: a mixed-kind ALL-literal choice is still the bare CBOR literal,
     never a tagged-sum array — the same enum contract every all-literal choice
     gets, regardless of the mix of literal kinds. *)
  (match Codec.encode_mixed_enum_record_code Types.A with
   | Csil_cbor.Text "a" -> ()
   | _ -> failwith "expected bare CBOR text \"a\"");
  (match Codec.encode_mixed_enum_record_code Types.V_1 with
   | Csil_cbor.Uint 1L -> ()
   | _ -> failwith "expected bare CBOR uint 1");
  (* An unknown literal (right general CBOR shape, wrong value) must be rejected. *)
  (try
     let (_ : Types.mixed_enum_record_code) =
       Codec.decode_mixed_enum_record_code (Csil_cbor.Text "z")
     in
     failwith "expected failure for unknown text literal"
   with Failure _ -> ());
  (try
     let (_ : Types.mixed_enum_record_code) =
       Codec.decode_mixed_enum_record_code (Csil_cbor.Uint 99L)
     in
     failwith "expected failure for unknown int literal"
   with Failure _ -> ());
  print_string "ok\n"
"#;

#[test]
fn cddl_time_codec_uses_the_epoch_helpers() {
    let spec = CsilSpecSerialized {
        rules: vec![group_rule(
            "Moment",
            vec![bare_entry("at", builtin("cddl_time"))],
        )],
        source_content: None,
        service_count: 0,
        fields_with_metadata_count: 0,
        declared_names: Default::default(),
    };
    let codec = generate_codec(&spec).expect("codec");
    assert!(codec.contains("(Cbor.epoch_to_cbor v.at)"), "{codec}");
    assert!(codec.contains("(Cbor.epoch_of_cbor "), "{codec}");
    assert!(!codec.contains("canonical_timestamp v.at"));
}

/// Runs the epoch helpers of the CBOR runtime through the real compiler:
/// integer and float encode, half-precision decode, rounding and carry, and
/// refusal of out-of-range, non-numeric, and untagged values. Skips cleanly when
/// dune is not on PATH.
#[test]
fn cddl_time_runtime_round_trips_through_dune() {
    let have = std::process::Command::new("dune")
        .arg("--version")
        .output()
        .is_ok();
    if !have {
        eprintln!("skipping: no dune on PATH");
        return;
    }
    let dir = std::env::temp_dir().join(format!("csilgen-ocaml-cddl-time-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("csil_cbor.ml"), CSIL_CBOR_OCAML).unwrap();
    std::fs::write(dir.join("dune-project"), "(lang dune 3.0)\n").unwrap();
    std::fs::write(
        dir.join("dune"),
        "(executable (name test) (modules csil_cbor test))\n",
    )
    .unwrap();
    std::fs::write(dir.join("test.ml"), CDDL_TIME_DRIVER_OCAML).unwrap();
    let run = std::process::Command::new("dune")
        .arg("exec")
        .arg("--profile")
        .arg("release")
        .arg("--root")
        .arg(&dir)
        .arg("./test.exe")
        .output()
        .unwrap();
    assert!(
        run.status.success(),
        "ocaml cddl_time proof failed:\n{}{}",
        String::from_utf8_lossy(&run.stdout),
        String::from_utf8_lossy(&run.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&run.stdout).trim(), "ok");
    let _ = std::fs::remove_dir_all(&dir);
}

const CDDL_TIME_DRIVER_OCAML: &str = r#"module C = Csil_cbor

let decode_hex h =
  let b = Bytes.init (String.length h / 2) (fun i -> Char.chr (int_of_string ("0x" ^ String.sub h (i * 2) 2))) in
  match C.decode b with Ok v -> v | Error e -> failwith e

let hex b = String.concat "" (List.init (Bytes.length b) (fun i -> Printf.sprintf "%02x" (Char.code (Bytes.get b i))))

let expect got want = if got <> want then failwith (Printf.sprintf "got %s, want %s" got want)

let () =
  (* Whole seconds go out as the shortest integer under tag 1. *)
  expect (hex (C.encode (C.epoch_to_cbor "2000-02-29T13:00:00+01:00"))) "c11a38bbb4c0";
  expect (hex (C.encode (C.epoch_to_cbor "2000-02-29T12:00:00.5Z"))) "c1fb41cc5dda60400000";
  expect (C.epoch_of_cbor (decode_hex "c11a38bbb4c0")) "2000-02-29T12:00:00Z";
  expect (C.epoch_of_cbor (decode_hex "c1f93c00")) "1970-01-01T00:00:01Z";
  expect (C.epoch_of_cbor (decode_hex "c1fbbfe0000000000000")) "1969-12-31T23:59:59.500Z";
  expect (C.epoch_of_cbor (decode_hex "c1fb3feffffffff24190")) "1970-01-01T00:00:01Z";
  expect (C.epoch_of_cbor (decode_hex "c120")) "1969-12-31T23:59:59Z";
  List.iter
    (fun h ->
      match C.epoch_of_cbor (decode_hex h) with
      | exception Failure _ -> ()
      | got -> failwith (Printf.sprintf "accepted %s as %s" h got))
    [ "c11b0000003afff44180"; "c13b0000000e7791f700"; "c1f97e00"; "c1f97c00"; "c16130"; "c000"; "00" ];
  (* A huge negative integer must not wrap into range. *)
  (match C.decode (Bytes.of_string "\xc1\x3b\xff\xff\xff\xff\xff\xff\xff\xff") with
   | Ok v -> (
     match C.epoch_of_cbor v with
     | exception Failure _ -> ()
     | got -> failwith ("accepted nint64-min as " ^ got))
   | Error _ -> ());
  print_endline "ok"
"#;

#[test]
fn reserved_rule_name_is_renamed_but_keeps_its_wire_variant() {
    let mut svc = attestation_service();
    svc.operations[0].output_type = CsilTypeExpression::Choice(vec![
        CsilTypeExpression::Reference("DepositClaimRequest".into()),
        CsilTypeExpression::Reference("Result".into()),
    ]);
    let spec = CsilSpecSerialized {
        rules: vec![
            group_rule(
                "DepositClaimRequest",
                vec![bare_entry("subject", builtin("text"))],
            ),
            group_rule("Result", vec![bare_entry("code", builtin("uint"))]),
            CsilRule {
                name: "Attestation".into(),
                rule_type: CsilRuleType::ServiceDef(svc),
                position: pos(),
                doc_comments: vec![],
            },
        ],
        source_content: None,
        service_count: 1,
        fields_with_metadata_count: 0,
        declared_names: Default::default(),
    };
    let files = generate_ocaml(&spec, &package_config("ocaml-client", None)).unwrap();
    let file = |path: &str| {
        files
            .iter()
            .find(|f| f.path == path)
            .map(|f| f.content.clone())
            .unwrap()
    };
    let types = file("types.ml");
    assert!(types.contains("result_type = {"));
    assert!(!types.contains("and result = {") && !types.contains("type result = {"));
    let codec = file("codec.ml");
    assert!(codec.contains("exception Result_type_refusal of result_type"));
    assert!(codec.contains("| Error (`Result_type value) -> (\"Result\", Cbor.encode"));
    assert!(codec.contains(
        "| \"Attestation\", \"deposit-claim\", Some \"Result\" ->\n      (match Cbor.decode payload with Ok root -> raise (Result_type_refusal"
    ));
    assert!(
        file("client.ml")
            .contains("| Codec.Result_type_refusal value -> Error (`Result_type value)")
    );
}

/// One `Svc.get: Holder -> Holder / <error_arm>` spec over the given records.
fn clash_spec(records: Vec<CsilRule>, error_arm: &str) -> CsilSpecSerialized {
    let mut rules = records;
    rules.push(CsilRule {
        name: "Svc".into(),
        rule_type: CsilRuleType::ServiceDef(CsilServiceDefinition {
            operations: vec![CsilServiceOperation {
                name: "get".into(),
                input_type: CsilTypeExpression::Reference("Holder".into()),
                output_type: CsilTypeExpression::Choice(vec![
                    CsilTypeExpression::Reference("Holder".into()),
                    CsilTypeExpression::Reference(error_arm.into()),
                ]),
                direction: CsilServiceDirection::Unidirectional,
                position: pos(),
                doc_comments: vec![],
                wire_id: None,
            }],
            wire_id: None,
        }),
        position: pos(),
        doc_comments: vec![],
    });
    CsilSpecSerialized {
        rules,
        source_content: None,
        service_count: 1,
        fields_with_metadata_count: 0,
        declared_names: Default::default(),
    }
}

fn reference(name: &str) -> CsilTypeExpression {
    CsilTypeExpression::Reference(name.into())
}

fn content(files: &[GeneratedFile], path: &str) -> String {
    files
        .iter()
        .find(|f| f.path == path)
        .map(|f| f.content.clone())
        .unwrap()
}

#[test]
fn rule_named_like_a_derived_helper_is_renamed() {
    // `SvcGetRequest`'s own codec would be `encode_svc_get_request`, which the
    // per-op request helper of `Svc.get` shadows; `FooBytes`'s codec would be
    // `encode_foo_bytes`, which is `Foo`'s bytes wrapper.
    let spec = clash_spec(
        vec![
            group_rule("Foo", vec![bare_entry("a", builtin("uint"))]),
            group_rule("FooBytes", vec![bare_entry("b", builtin("text"))]),
            group_rule("SvcGetRequest", vec![bare_entry("c", builtin("uint"))]),
            group_rule(
                "Holder",
                vec![
                    bare_entry("fb", reference("FooBytes")),
                    bare_entry("r", reference("SvcGetRequest")),
                ],
            ),
        ],
        "SvcGetRequest",
    );
    let files = generate_ocaml(&spec, &package_config("ocaml-client", None)).unwrap();
    let types = content(&files, "types.ml");
    assert!(types.contains("and foo_bytes_type = {") || types.contains("type foo_bytes_type = {"));
    assert!(types.contains("svc_get_request_type = {"));
    assert!(types.contains("fb : foo_bytes_type;"));
    let codec = content(&files, "codec.ml");
    assert!(codec.contains("let encode_foo_bytes (v : foo) : bytes"));
    assert!(codec.contains("encode_svc_get_request_type (v : svc_get_request_type)"));
    assert!(
        codec.contains("| Error (`Svc_get_request_type value) -> (\"SvcGetRequest\", Cbor.encode")
    );
    assert!(codec.contains("| \"Svc\", \"get\", Some \"SvcGetRequest\" ->"));
}

#[test]
fn rules_with_the_same_ocaml_name_are_told_apart() {
    let spec = clash_spec(
        vec![
            group_rule("Value", vec![bare_entry("a", builtin("uint"))]),
            group_rule("value", vec![bare_entry("b", builtin("text"))]),
            group_rule("user_id", vec![bare_entry("c", builtin("uint"))]),
            group_rule("UserId", vec![bare_entry("d", builtin("text"))]),
            group_rule(
                "Holder",
                vec![
                    bare_entry("v1", reference("Value")),
                    bare_entry("v2", reference("value")),
                    bare_entry("u1", reference("user_id")),
                    bare_entry("u2", reference("UserId")),
                ],
            ),
        ],
        "value",
    );
    let files = generate_ocaml(&spec, &package_config("ocaml-client", None)).unwrap();
    let types = content(&files, "types.ml");
    assert!(types.contains("v_1 : value;"));
    assert!(types.contains("v_2 : value_type;"));
    assert!(types.contains("u_1 : user_id;"));
    assert!(types.contains("u_2 : user_id_type;"));
    let codec = content(&files, "codec.ml");
    assert!(codec.contains("| Error (`Value_type value) -> (\"value\", Cbor.encode"));
    assert!(codec.contains("| \"Svc\", \"get\", Some \"value\" ->"));
}

#[test]
fn renamed_rules_are_reported_as_warnings() {
    let spec = clash_spec(
        vec![
            group_rule("Value", vec![bare_entry("a", builtin("uint"))]),
            group_rule("value", vec![bare_entry("b", builtin("text"))]),
            group_rule("Result", vec![bare_entry("c", builtin("uint"))]),
            group_rule(
                "Holder",
                vec![
                    bare_entry("v1", reference("Value")),
                    bare_entry("v2", reference("value")),
                    bare_entry("r", reference("Result")),
                ],
            ),
        ],
        "value",
    );
    let input = WasmGeneratorInput {
        csil_spec: spec,
        config: package_config("ocaml", None),
        generator_metadata: meta(),
    };
    let out = generate_output(&input).unwrap();
    let messages: Vec<&str> = out.warnings.iter().map(|w| w.message.as_str()).collect();
    assert_eq!(messages.len(), 2, "{messages:?}");
    assert!(
        messages
            .iter()
            .any(|m| m.contains("`value` is generated as `valueType` for ocaml"))
    );
    assert!(
        messages
            .iter()
            .any(|m| m.contains("`Result` is generated as `ResultType` for ocaml"))
    );
}

// --- derived names, service clashes, hoisted names, canonical maps ----------

fn unary_op(
    name: &str,
    input: CsilTypeExpression,
    output: CsilTypeExpression,
) -> CsilServiceOperation {
    CsilServiceOperation {
        name: name.into(),
        input_type: input,
        output_type: output,
        direction: CsilServiceDirection::Unidirectional,
        position: pos(),
        doc_comments: vec![],
        wire_id: None,
    }
}

fn service_rule(name: &str, operations: Vec<CsilServiceOperation>) -> CsilRule {
    CsilRule {
        name: name.into(),
        rule_type: CsilRuleType::ServiceDef(CsilServiceDefinition {
            operations,
            wire_id: None,
        }),
        position: pos(),
        doc_comments: vec![],
    }
}

fn spec_of(rules: Vec<CsilRule>) -> CsilSpecSerialized {
    CsilSpecSerialized {
        service_count: rules
            .iter()
            .filter(|r| matches!(r.rule_type, CsilRuleType::ServiceDef(_)))
            .count(),
        rules,
        source_content: None,
        fields_with_metadata_count: 0,
        declared_names: Default::default(),
    }
}

fn either(arms: &[&str]) -> CsilTypeExpression {
    CsilTypeExpression::Choice(arms.iter().map(|arm| reference(arm)).collect())
}

/// Generate `spec` as a package with both surfaces and return its files and warnings.
fn package_output(spec: CsilSpecSerialized) -> (Vec<GeneratedFile>, Vec<String>) {
    let out = generate_output(&WasmGeneratorInput {
        csil_spec: spec,
        config: package_config("ocaml", Some(serde_json::json!(["ocaml"]))),
        generator_metadata: meta(),
    })
    .unwrap();
    let warnings = out.warnings.into_iter().map(|w| w.message).collect();
    (out.files, warnings)
}

/// Build a generated package with dune. Skips when dune is absent.
fn assert_package_builds(files: &[GeneratedFile], tag: &str) {
    if !tool_on_path("dune") {
        eprintln!("skipping: no dune on PATH");
        return;
    }
    let dir = std::env::temp_dir().join(format!("csilgen-ocaml-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    for f in files {
        let path = dir.join(&f.path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, &f.content).unwrap();
    }
    let run = std::process::Command::new("dune")
        .args(["build", "--profile", "release", "--root"])
        .arg(&dir)
        .output()
        .unwrap();
    assert!(
        run.status.success(),
        "dune build of {tag} failed:\n{}{}",
        String::from_utf8_lossy(&run.stdout),
        String::from_utf8_lossy(&run.stderr)
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// The linkkeys request: `RpIssueAttestationRequest` is the op's own input record.
fn rp_spec() -> CsilSpecSerialized {
    spec_of(vec![
        record_typedef("Claim", vec![bare_entry("id", builtin("text"))]),
        record_typedef(
            "RpIssueAttestationRequest",
            vec![
                bare_entry("claim_type", builtin("text")),
                bare_entry("claim_value", builtin("bytes")),
            ],
        ),
        record_typedef(
            "RpIssueAttestationResponse",
            vec![
                bare_entry("claim", reference("Claim")),
                bare_entry("deposited", builtin("bool")),
            ],
        ),
        service_rule(
            "Rp",
            vec![
                unary_op(
                    "issue-attestation",
                    reference("RpIssueAttestationRequest"),
                    either(&["RpIssueAttestationResponse", "ServiceError"]),
                ),
                unary_op(
                    "issue-plain",
                    reference("RpIssueAttestationRequest"),
                    reference("RpIssueAttestationResponse"),
                ),
            ],
        ),
    ])
}

#[test]
fn op_boundary_record_keeps_its_name() {
    let (files, warnings) = package_output(rp_spec());
    assert!(warnings.is_empty(), "{warnings:?}");
    let types = content(&files, "lib/types.ml");
    assert!(types.contains("rp_issue_attestation_request = {"));
    assert!(!types.contains("rp_issue_attestation_request_type"));
    let codec = content(&files, "lib/codec.ml");
    assert_eq!(
        codec
            .matches("encode_rp_issue_attestation_request (")
            .count(),
        1
    );
    assert_eq!(
        codec
            .matches("decode_rp_issue_attestation_request (")
            .count(),
        1
    );
    assert!(!codec.contains("let encode_rp_issue_attestation_request value"));
    let client = content(&files, "lib/client.ml");
    assert!(client.contains("(Codec.encode_rp_issue_attestation_request_bytes req)"));
    let services = content(&files, "lib/services.ml");
    assert!(services.contains("Codec.decode_rp_issue_attestation_request_bytes payload"));
    assert_package_builds(&files, "rp-boundary");
}

#[test]
fn rule_clashing_with_an_emitted_op_helper_is_renamed() {
    let member = |output: CsilTypeExpression| {
        spec_of(vec![
            CsilRule {
                name: "MemberID".into(),
                rule_type: CsilRuleType::TypeDef(builtin("text")),
                position: pos(),
                doc_comments: vec![],
            },
            record_typedef(
                "MemberGetMemberRequest",
                vec![bare_entry("id", builtin("text"))],
            ),
            service_rule(
                "Member",
                vec![unary_op("get-member", reference("MemberID"), output)],
            ),
        ])
    };
    // A single-arm op has no per-op helpers in OCaml, so nothing clashes.
    let (files, warnings) = package_output(member(reference("MemberID")));
    assert!(warnings.is_empty(), "{warnings:?}");
    assert!(content(&files, "lib/types.ml").contains("member_get_member_request = {"));
    assert_package_builds(&files, "member-plain");

    let (files, warnings) = package_output(member(either(&["MemberID", "ServiceError"])));
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(warnings[0].contains(
        "rule `MemberGetMemberRequest` is generated as `MemberGetMemberRequestType` for ocaml"
    ));
    let codec = content(&files, "lib/codec.ml");
    assert!(codec.contains("let encode_member_get_member_request value = Cbor.encode"));
    assert!(
        codec
            .contains("encode_member_get_member_request_type (v : member_get_member_request_type)")
    );
    assert_package_builds(&files, "member-variant");
}

#[test]
fn package_names_are_reserved_only_when_emitted() {
    let rule = |name: &str| record_typedef(name, vec![bare_entry("x", builtin("int"))]);
    // No service: there is no `client`, `handler`, `outcome` or error tag.
    let (_, warnings) = package_output(spec_of(vec![
        rule("Client"),
        rule("Handler"),
        rule("Outcome"),
        rule("Transport"),
    ]));
    assert!(warnings.is_empty(), "{warnings:?}");
    // `Transport` is not an error arm, so only the package types clash.
    let mut rules = vec![
        rule("Client"),
        rule("Transport"),
        rule("Decode"),
        rule("Box"),
    ];
    rules.push(service_rule(
        "Svc",
        vec![unary_op(
            "get",
            reference("Transport"),
            either(&["Box", "Decode"]),
        )],
    ));
    let (files, warnings) = package_output(spec_of(rules));
    assert_eq!(warnings.len(), 2, "{warnings:?}");
    assert!(
        warnings
            .iter()
            .any(|w| w.contains("`Client` is generated as `ClientType`"))
    );
    assert!(
        warnings
            .iter()
            .any(|w| w.contains("`Decode` is generated as `DecodeType`"))
    );
    assert_package_builds(&files, "reserved");
}

#[test]
fn services_with_one_identifier_keep_their_wire_names() {
    let ping = record_typedef("Ping", vec![bare_entry("n", builtin("int"))]);
    let spec = spec_of(vec![
        ping,
        service_rule(
            "UserSvc",
            vec![unary_op(
                "ping",
                reference("Ping"),
                either(&["Ping", "ServiceError"]),
            )],
        ),
        service_rule(
            "user-svc",
            vec![unary_op("pong", reference("Ping"), reference("Ping"))],
        ),
    ]);
    let (files, warnings) = package_output(spec);
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(warnings[0].contains("service `user-svc` is generated as `user-svc2`"));
    let client = content(&files, "lib/client.ml");
    assert!(client.contains("module User_svc = struct"));
    assert!(client.contains("module User_svc_2 = struct"));
    assert!(client.contains("c.call_reply ~service:\"UserSvc\" ~op:\"ping\""));
    assert!(client.contains("c.call ~service:\"user-svc\" ~op:\"pong\""));
    let codec = content(&files, "lib/codec.ml");
    assert!(codec.contains("| \"UserSvc\", \"ping\", Some \"Ping\" -> payload"));
    let services = content(&files, "lib/services.ml");
    assert!(services.contains("module User_svc_2 = struct"));
    assert_package_builds(&files, "service-clash");
}

#[test]
fn hoisted_name_clashing_with_a_derived_name_is_renamed() {
    // The hoister names the inline field type `Thing_bytes`, whose own codec would be
    // `encode_thing_bytes`: the bytes wrapper of `Thing`.
    let spec = spec_of(vec![
        record_typedef(
            "Thing",
            vec![
                bare_entry(
                    "bytes",
                    CsilTypeExpression::Choice(vec![text_literal("a"), text_literal("b")]),
                ),
                bare_entry("n", builtin("int")),
            ],
        ),
        service_rule(
            "S",
            vec![unary_op("get", reference("Thing"), reference("Thing"))],
        ),
    ]);
    let (files, warnings) = package_output(spec);
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(warnings[0].contains("rule `Thing_bytes` is generated as `Thing_bytesType`"));
    let types = content(&files, "lib/types.ml");
    assert!(types.contains("bytes : thing_bytes_type;"));
    assert_package_builds(&files, "hoisted-clash");
}

#[test]
fn mixed_op_output_is_one_named_union() {
    let spec = spec_of(vec![
        record_typedef("Holder", vec![bare_entry("n", builtin("int"))]),
        record_typedef("Err", vec![bare_entry("message", builtin("text"))]),
        service_rule(
            "Lookup",
            vec![unary_op(
                "read-counts",
                reference("Holder"),
                CsilTypeExpression::Choice(vec![
                    CsilTypeExpression::Map {
                        key: Box::new(builtin("text")),
                        value: Box::new(builtin("int")),
                        occurrence: Some(CsilOccurrence::ZeroOrMore),
                    },
                    reference("Err"),
                ]),
            )],
        ),
    ]);
    let (files, warnings) = package_output(spec);
    assert!(warnings.is_empty(), "{warnings:?}");
    let types = content(&files, "lib/types.ml");
    assert!(
        types.contains("lookup_read_counts_output = Other of (string * int64) list | Err of err")
    );
    let client = content(&files, "lib/client.ml");
    assert!(client.contains("(req : holder) : (lookup_read_counts_output, string) result"));
    assert_package_builds(&files, "mixed-output");
}

#[test]
fn dynamic_maps_decode_only_in_canonical_order() {
    let ty = CsilTypeExpression::Map {
        key: Box::new(builtin("text")),
        value: Box::new(builtin("int")),
        occurrence: Some(CsilOccurrence::ZeroOrMore),
    };
    let dec = dec_value(
        &ty,
        "root",
        &Default::default(),
        &Default::default(),
        &Default::default(),
    );
    assert!(dec.contains("(Cbor.canonical_map csil_kvs)"));
    assert!(CSIL_CBOR_OCAML.contains("csil cbor: map keys are not in canonical order"));
    assert!(CSIL_CBOR_OCAML.contains("csil cbor: duplicate key %S"));
    assert!(CSIL_CBOR_OCAML.contains("unique_keys raw;"));
}

/// Run the map-key rules of the runtime on raw bytes with dune. Skips without dune.
#[test]
fn map_keys_are_checked_on_raw_bytes_in_shortest_form() {
    if !tool_on_path("dune") {
        eprintln!("skipping: no dune on PATH");
        return;
    }
    let dir = std::env::temp_dir().join(format!("csilgen-ocaml-map-keys-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("csil_cbor.ml"), CSIL_CBOR_OCAML).unwrap();
    std::fs::write(dir.join("dune-project"), "(lang dune 3.0)\n").unwrap();
    std::fs::write(
        dir.join("dune"),
        "(executable (name test) (modules csil_cbor test))\n",
    )
    .unwrap();
    std::fs::write(dir.join("test.ml"), MAP_KEY_DRIVER_OCAML).unwrap();
    let run = std::process::Command::new("dune")
        .args(["exec", "--profile", "release", "--root"])
        .arg(&dir)
        .arg("./test.exe")
        .output()
        .unwrap();
    assert!(
        run.status.success(),
        "ocaml map key proof failed:\n{}{}",
        String::from_utf8_lossy(&run.stdout),
        String::from_utf8_lossy(&run.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&run.stdout).trim(), "ok");
    let _ = std::fs::remove_dir_all(&dir);
}

const MAP_KEY_DRIVER_OCAML: &str = r#"module C = Csil_cbor

let decode hex =
  let b = Bytes.init (String.length hex / 2) (fun i -> Char.chr (int_of_string ("0x" ^ String.sub hex (i * 2) 2))) in
  C.decode b

let refused hex want =
  match decode hex with
  | Error e when e = want -> ()
  | Error e -> failwith (hex ^ ": wrong error " ^ e)
  | Ok _ -> failwith (hex ^ ": accepted")

(* The dynamic-map check, as a generated decoder applies it to a decoded map. *)
let dynamic hex =
  match decode hex with
  | Ok (C.Map kvs) -> (match C.canonical_map kvs with _ -> Ok () | exception Failure e -> Error e)
  | Ok _ -> failwith (hex ^ ": not a map")
  | Error e -> Error e

let () =
  (* A record may arrive in any key order. *)
  (match decode "a2616201616102" with Ok _ -> () | Error e -> failwith e);
  refused "a2616101616102" "csil cbor: duplicate key \"a\"";
  refused "a2616201616201" "csil cbor: duplicate key \"b\"";
  (* A long-form head on a key is refused in every map; on a value it is not. *)
  refused "a178016101" "csil cbor: map key is not in shortest form";
  refused "a1180101" "csil cbor: map key is not in shortest form";
  refused "a119000501" "csil cbor: map key is not in shortest form";
  refused "a11a0000ffff01" "csil cbor: map key is not in shortest form";
  refused "a11b00000000ffffffff01" "csil cbor: map key is not in shortest form";
  (match decode "a161611801" with Ok _ -> () | Error e -> failwith e);
  (* Dynamic maps: bytewise order of the raw keys, so "b" before "aa", 1 before -1. *)
  assert (dynamic "a261620162616102" = Ok ());
  assert (dynamic "a262616101616202" = Error "csil cbor: map keys are not in canonical order");
  assert (dynamic "a2016161206162" = Ok ());
  assert (dynamic "a2206161016162" = Error "csil cbor: map keys are not in canonical order");
  (* A float key keeps its raw width: the raw f9 bytes are ordered, not a re-encoding. *)
  assert (dynamic "a2f93c0001f9400002" = Ok ());
  refused "a2f9400001f93c0002" "csil cbor: map keys are not in canonical order";
  print_endline "ok"
"#;

/// Shapes the repo specs use that once had no OCaml type or codec: a tuple arm with
/// a literal slot, `true`/`false` fields, an inline record op input, and an `any`
/// type with no record beside it.
fn shapes_spec() -> CsilSpecSerialized {
    let tuple = |name: &str, tag: &str, value: (&str, CsilTypeExpression)| CsilRule {
        name: name.into(),
        rule_type: CsilRuleType::TypeDef(CsilTypeExpression::Tuple(CsilGroupExpression {
            compact: false,
            entries: vec![
                bare_entry(
                    "tag",
                    CsilTypeExpression::Literal(CsilLiteralValue::Text(tag.into())),
                ),
                bare_entry(value.0, value.1),
            ],
        })),
        position: pos(),
        doc_comments: vec![],
    };
    spec_of(vec![
        tuple("Success", "success", ("data", builtin("any"))),
        tuple("Failure", "error", ("message", builtin("text"))),
        CsilRule {
            name: "Outcome2".into(),
            rule_type: CsilRuleType::TypeDef(either(&["Success", "Failure"])),
            position: pos(),
            doc_comments: vec![],
        },
        record_typedef(
            "Flags",
            vec![
                bare_entry("yes", builtin("true")),
                bare_entry("no", builtin("false")),
                bare_entry("result", reference("Outcome2")),
            ],
        ),
        service_rule(
            "Shop",
            vec![unary_op(
                "get",
                CsilTypeExpression::Group(CsilGroupExpression {
                    compact: false,
                    entries: vec![bare_entry("id", builtin("int"))],
                }),
                reference("Flags"),
            )],
        ),
    ])
}

const SHAPES_DRIVER_OCAML: &str = r#"open Shapes

let hex b =
  String.concat "" (List.init (Bytes.length b) (fun i -> Printf.sprintf "%02x" (Char.code (Bytes.get b i))))

let () =
  let flags = { Types.yes = (); no = (); result = Types.Failure ((), "boom") } in
  let bytes = Codec.encode_flags_bytes flags in
  (* {"no": false, "yes": true, "result": [1, ["error", "boom"]]} in canonical key order. *)
  let want = "a3626e6ff463796573f566726573756c74820182656572726f7264626f6f6d" in
  if hex bytes <> want then failwith ("encoded " ^ hex bytes);
  if Codec.decode_flags_bytes bytes <> flags then failwith "round trip changed the value";
  (match Codec.decode_flags_bytes (Bytes.of_string "\xa3\x62no\xf5\x63yes\xf5\x66result\x82\x01\x82\x65error\x64boom") with
   | exception Failure _ -> ()
   | _ -> failwith "accepted no = true");
  (match Codec.decode_flags_bytes (Bytes.of_string "\xa3\x62no\xf4\x63yes\xf5\x66result\x82\x01\x82\x65other\x64boom") with
   | exception Failure _ -> ()
   | _ -> failwith "accepted a wrong literal tag");
  let input = { Types.id = 7L } in
  if Codec.decode_shop_get_input_bytes (Codec.encode_shop_get_input_bytes input) <> input then
    failwith "inline input round trip";
  print_endline "ok"
"#;

#[test]
fn literal_slots_and_inline_inputs_build_warning_clean_and_round_trip() {
    let mut cfg = package_config("ocaml", Some(serde_json::json!(["ocaml"])));
    cfg.options
        .insert("package_name".into(), serde_json::json!("shapes"));
    let out = generate_output(&WasmGeneratorInput {
        csil_spec: shapes_spec(),
        config: cfg,
        generator_metadata: meta(),
    })
    .unwrap();
    let types = content(&out.files, "lib/types.ml");
    assert!(
        types.contains("and success = unit * Csil_cbor.t")
            || types.contains("success = (unit * Csil_cbor.t)")
    );
    assert!(types.contains("yes : unit;"));
    assert!(types.contains("shop_get_input = { id : int64 }"));
    let codec = content(&out.files, "lib/codec.ml");
    assert!(!codec.contains("no codec for"));
    if !tool_on_path("dune") {
        eprintln!("skipping: no dune on PATH");
        return;
    }
    let dir = std::env::temp_dir().join(format!("csilgen-ocaml-shapes-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    for f in &out.files {
        let path = dir.join(&f.path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, &f.content).unwrap();
    }
    std::fs::create_dir_all(dir.join("drv")).unwrap();
    std::fs::write(dir.join("drv/main.ml"), SHAPES_DRIVER_OCAML).unwrap();
    std::fs::write(
        dir.join("drv/dune"),
        "(executable (name main) (libraries shapes))\n",
    )
    .unwrap();
    // The default (dev) profile makes every warning an error, as a consumer's build does.
    let run = std::process::Command::new("dune")
        .args(["exec", "--root"])
        .arg(&dir)
        .arg("./drv/main.exe")
        .output()
        .unwrap();
    assert!(
        run.status.success(),
        "dev-profile build or round trip failed:\n{}{}",
        String::from_utf8_lossy(&run.stdout),
        String::from_utf8_lossy(&run.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&run.stdout).trim(), "ok");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn any_without_a_codec_still_ships_the_value_model() {
    let spec = spec_of(vec![CsilRule {
        name: "Hello".into(),
        rule_type: CsilRuleType::TypeDef(builtin("any")),
        position: pos(),
        doc_comments: vec![],
    }]);
    let files = generate_ocaml(&spec, &package_config("ocaml", None)).unwrap();
    let paths: Vec<&str> = files.iter().map(|f| f.path.as_str()).collect();
    assert!(paths.contains(&"csil_cbor.ml"), "{paths:?}");
    assert!(!paths.contains(&"codec.ml"));
}

#[test]
fn codec_group_is_rec_only_when_it_recurses() {
    let lone = generate_codec(&spec_of(vec![record_typedef(
        "User",
        vec![bare_entry("n", builtin("int"))],
    )]))
    .unwrap();
    assert!(lone.contains("let encode_user (v : user)"));
    assert!(!lone.contains("let rec"));
    let nested = generate_codec(&spec_of(vec![
        record_typedef("User", vec![bare_entry("p", reference("Profile"))]),
        record_typedef("Profile", vec![bare_entry("n", builtin("int"))]),
    ]))
    .unwrap();
    assert!(nested.contains("let rec encode_user (v : user)"));
    assert!(nested.contains("let rec decode_user (csil_c : Cbor.t)"));
}

#[test]
fn enum_member_ctors_are_legal_and_keep_plain_names() {
    let plain = [
        "pending",
        "in-progress",
        "a b",
        "class",
        "404",
        "HTTPServer",
        "snake_case",
    ];
    let ctors = enum_member_ctors(&plain);
    for (value, ctor) in plain.iter().zip(&ctors) {
        assert_eq!(ctor, &ocaml_ctor_name(value), "{value}");
    }
    assert_eq!(
        enum_member_ctors(&[
            "calendars.read",
            "events.write",
            "a-b c",
            "2fa",
            "class",
            "a.b",
            "a-b"
        ]),
        [
            "Calendars_read",
            "Events_write",
            "A_b_c",
            "V_2_fa",
            "Class",
            "A_b",
            "A_b_2"
        ]
    );
}

fn scope_spec() -> CsilSpecSerialized {
    spec_of(vec![
        CsilRule {
            name: "Scope".into(),
            rule_type: CsilRuleType::TypeDef(CsilTypeExpression::Choice(
                SCOPE_VALUES.iter().map(|v| text_literal(v)).collect(),
            )),
            position: pos(),
            doc_comments: vec![],
        },
        record_typedef("Grant", vec![bare_entry("scope", reference("Scope"))]),
    ])
}

const SCOPE_VALUES: [&str; 5] = ["calendars.read", "events.write", "a-b c", "2fa", "class"];

const SCOPE_DRIVER_OCAML: &str = r#"open Scopes

let () =
  List.iter
    (fun (scope, wire) ->
      let bytes = Codec.encode_grant_bytes { Types.scope } in
      let want = Csil_cbor.encode (Csil_cbor.Map [ (Csil_cbor.Text "scope", Csil_cbor.Text wire) ]) in
      if bytes <> want then failwith ("wrong wire for " ^ wire);
      if (Codec.decode_grant_bytes bytes).Types.scope <> scope then failwith ("round trip " ^ wire))
    [ (Types.Calendars_read, "calendars.read"); (Types.Events_write, "events.write");
      (Types.A_b_c, "a-b c"); (Types.V_2_fa, "2fa"); (Types.Class, "class") ];
  print_endline "ok"
"#;

#[test]
fn text_enum_values_round_trip_with_legal_constructors() {
    let mut cfg = package_config("ocaml", Some(serde_json::json!(["ocaml"])));
    cfg.options
        .insert("package_name".into(), serde_json::json!("scopes"));
    let files = generate_ocaml(&scope_spec(), &cfg).unwrap();
    let types = content(&files, "lib/types.ml");
    assert!(
        types.contains("Calendars_read | Events_write | A_b_c | V_2_fa | Class"),
        "{types}"
    );
    if !tool_on_path("dune") {
        eprintln!("skipping: no dune on PATH");
        return;
    }
    let dir = std::env::temp_dir().join(format!("csilgen-ocaml-scopes-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    for f in &files {
        let path = dir.join(&f.path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, &f.content).unwrap();
    }
    std::fs::create_dir_all(dir.join("drv")).unwrap();
    std::fs::write(dir.join("drv/main.ml"), SCOPE_DRIVER_OCAML).unwrap();
    std::fs::write(
        dir.join("drv/dune"),
        "(executable (name main) (libraries scopes))\n",
    )
    .unwrap();
    let run = std::process::Command::new("dune")
        .args(["exec", "--root"])
        .arg(&dir)
        .arg("./drv/main.exe")
        .output()
        .unwrap();
    assert!(
        run.status.success(),
        "scope round trip failed:\n{}{}",
        String::from_utf8_lossy(&run.stdout),
        String::from_utf8_lossy(&run.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&run.stdout).trim(), "ok");
    let _ = std::fs::remove_dir_all(&dir);
}
