#![cfg(feature = "schema")]

use rngo::spec::{SCHEMA_NAMES, json_schema};
use serde_json::{Value, json};
use std::path::PathBuf;

fn schema_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../schema/v1")
}

#[test]
fn committed_schemas_are_up_to_date() {
    let update = std::env::var_os("UPDATE_SCHEMA").is_some();
    for name in SCHEMA_NAMES {
        let path = schema_dir().join(format!("{name}.schema.json"));
        let expected = serde_json::to_string_pretty(&json_schema(name).unwrap()).unwrap() + "\n";
        if update {
            std::fs::write(&path, &expected).unwrap();
        } else {
            let actual = std::fs::read_to_string(&path)
                .unwrap_or_default()
                .replace("\r\n", "\n");
            assert_eq!(
                actual,
                expected,
                "{} is out of date; run `just schema`",
                path.display()
            );
        }
    }
}

#[test]
fn scenario_fields_are_optional_and_nullable() {
    let schema = json_schema("scenario").unwrap();
    let properties = schema["properties"].as_object().unwrap();
    assert!(!properties.contains_key("version") && !properties.contains_key("scenarios"));
    assert!(schema.get("required").is_none());
    assert_eq!(
        properties["effects"]["additionalProperties"],
        json!({ "anyOf": [{ "$ref": "#/$defs/ScenarioEffect" }, { "type": "null" }] })
    );
    assert_eq!(properties["effects"]["type"], json!(["object", "null"]));

    let channel = &schema["$defs"]["ScenarioChannel"];
    assert!(channel.get("required").is_none());
    assert_eq!(
        channel["properties"]["setup"]["type"],
        json!(["object", "null"])
    );
    assert_eq!(channel["additionalProperties"], json!(false));
}

#[test]
fn every_schema_reference_resolves() {
    fn refs(value: &Value, found: &mut Vec<String>) {
        match value {
            Value::Object(object) => {
                if let Some(Value::String(target)) = object.get("$ref") {
                    found.push(target.clone());
                }
                object.values().for_each(|value| refs(value, found));
            }
            Value::Array(values) => values.iter().for_each(|value| refs(value, found)),
            _ => {}
        }
    }

    for name in SCHEMA_NAMES {
        let schema = json_schema(name).unwrap();
        let mut found = vec![];
        refs(&schema, &mut found);
        for target in found {
            let pointer = target.strip_prefix('#').unwrap();
            assert!(schema.pointer(pointer).is_some(), "{name}: {target}");
        }
    }
}
