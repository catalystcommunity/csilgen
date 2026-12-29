use csilgen_core::*;

#[test]
fn compact_and_one_way_round_trip() {
    let source = "@compact\nFrame = { x: int, ? boost: bool }\nservice Play { input: Frame ->, rpc: Frame -> nil, last: Frame -> }";
    let spec = parse_csil(source).unwrap();
    let formatted = format_spec(&spec, &Default::default()).unwrap();
    let parsed = parse_csil(&formatted).unwrap();
    assert!(
        matches!(&parsed.rules[0].rule_type,RuleType::TypeDef(TypeExpression::Group(g)) if g.compact)
    );
    let RuleType::ServiceDef(service) = &parsed.rules[1].rule_type else {
        panic!()
    };
    assert_eq!(service.operations[0].direction, ServiceDirection::OneWay);
    assert_eq!(
        service.operations[1].direction,
        ServiceDirection::Unidirectional
    );
    assert_eq!(service.operations[2].direction, ServiceDirection::OneWay);
}

#[test]
fn compact_layout_is_part_of_compatibility() {
    let changed = |old: &str, new: &str| {
        detect_breaking_changes(&parse_csil(old).unwrap(), &parse_csil(new).unwrap())
            .unwrap()
            .has_breaking_changes
    };
    let xy = "P = { x: int, y: int }";
    let yx = "P = { y: int, x: int }";
    let compact = format!("@compact {xy}");
    assert!(!changed(xy, yx));
    assert!(!changed(&compact, &compact));
    assert!(changed(&compact, &format!("@compact {yx}")));
    assert!(changed(xy, &compact));
    assert!(changed(&compact, xy));
    assert!(changed(
        &compact,
        "@compact P = { x: int, ? z: int, y: int }"
    ));
}

#[test]
fn reject_ambiguous_slots() {
    assert!(parse_csil("@compact P = int").is_err());
    assert!(parse_csil("@compact service P { x: int -> }").is_err());
    for source in [
        "@compact P = { ? x: int / null }",
        "Maybe = null\n@compact P = { ? x: Maybe }",
        "@compact P = { x: int, x: int }",
    ] {
        let spec = parse_csil(source).unwrap();
        assert!(validate_spec(&spec).is_err(), "{source}");
    }
}
