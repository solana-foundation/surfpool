use std::collections::HashMap;

use serde_json::json;

use super::TemplateRegistry;

const OPENING_MARKET: &[u8; 676] = include_bytes!("tests/opening-market.bin");

#[test]
fn forecast_templates_preserve_identity_and_unselected_fields() {
    let registry = TemplateRegistry::new();
    assert_eq!(registry.by_protocol("Jupiter Forecast").len(), 2);
    assert_eq!(
        &OPENING_MARKET[..8],
        &hex::decode("dbbed53700e3c69a").unwrap()
    );
    assert_eq!(OPENING_MARKET[8], 1);
    assert_eq!(&OPENING_MARKET[17..22], &[1, 0, 1, 0, 1]);
    for (id, values, ranges) in [
        (
            "jupiter-forecast-round-window",
            HashMap::from([
                ("opening_timestamp".into(), json!(1796432460_i64)),
                ("closing_timestamp".into(), json!(1796432760_i64)),
                ("expiry_timestamp".into(), json!(1796432760_i64)),
            ]),
            vec![(54, 62), (62, 70), (584, 592)],
        ),
        (
            "jupiter-forecast-opening-price",
            HashMap::from([("opening_price".into(), json!("1000000000000000000"))]),
            vec![(70, 86)],
        ),
    ] {
        let template = registry.get(id).expect("bundled Forecast template");
        assert!(template.raw_layout && template.idl.is_none());
        let result = template
            .materialize_raw_layout(OPENING_MARKET, &values, 0)
            .unwrap();
        assert_ne!(result, OPENING_MARKET);
        for (index, byte) in result.iter().enumerate() {
            if !ranges
                .iter()
                .any(|&(start, end)| (start..end).contains(&index))
            {
                assert_eq!(*byte, OPENING_MARKET[index], "{id} changed byte {index}");
            }
        }
        for property in &template.properties {
            let offset = property.offset.unwrap();
            let expected = property
                .encoding
                .as_ref()
                .unwrap()
                .encode(&values[&property.path], 0)
                .unwrap();
            assert_eq!(&result[offset..offset + expected.len()], expected);
        }
    }
}

#[test]
fn forecast_rejects_unknown_fields_truncation_and_integer_overflow() {
    let registry = TemplateRegistry::new();
    let template = registry.get("jupiter-forecast-opening-price").unwrap();
    for values in [
        HashMap::from([("winner".into(), json!(1))]),
        HashMap::from([(
            "opening_price".into(),
            json!("170141183460469231731687303715884105728"),
        )]),
        HashMap::from([("opening_price".into(), json!(1.5))]),
    ] {
        assert!(
            template
                .materialize_raw_layout(OPENING_MARKET, &values, 0)
                .is_err()
        );
    }
    let value = HashMap::from([("opening_price".into(), json!("1000000000000000000000000"))]);
    assert!(
        template
            .materialize_raw_layout(&OPENING_MARKET[..85], &value, 0)
            .is_err()
    );
    let output = template
        .materialize_raw_layout(OPENING_MARKET, &value, 0)
        .unwrap();
    assert_eq!(
        i128::from_le_bytes(output[70..86].try_into().unwrap()),
        1_000_000_000_000_000_000_000_000
    );
}
