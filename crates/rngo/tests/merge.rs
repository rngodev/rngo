use rngo::{Dialect, LogWriter, Metadata, SqliteLog, Step};
use rusqlite::Connection;
use serde_json::{Value, json};
use std::sync::Arc;
use tempfile::TempDir;

fn spec(effects: Value, generators: Value) -> rngo::spec::Spec {
    rngo::spec::from_value(json!({
        "seed": 1,
        "start": "2024-01-01",
        "end": "2024-01-02",
        "generators": generators,
        "effects": effects,
    }))
    .unwrap()
}

/// Every step of a day of `generator`, as the only effect, fired hourly.
fn steps(generator: Value, generators: Value) -> Vec<Step> {
    let spec = spec(
        json!({ "e": { "trigger": "hz(1, hour)", "generator": generator } }),
        generators,
    );
    Dialect::primitive()
        .parse_simulation(&spec)
        .unwrap()
        .standalone()
        .unwrap()
        .map(Result::unwrap)
        .collect()
}

fn values(generator: Value, generators: Value) -> Vec<Value> {
    steps(generator, generators)
        .into_iter()
        .filter_map(Step::into_input)
        .map(|input| input.data)
        .collect()
}

fn skipped_metadata(generator: Value) -> Vec<rngo::generator::GeneratorMetadata> {
    steps(generator, json!({}))
        .into_iter()
        .flat_map(|step| match step {
            Step::Skipped(skipped) => skipped.metadata,
            _ => vec![],
        })
        .collect()
}

fn parse_error(generator: Value) -> String {
    let spec = spec(json!({ "e": { "generator": generator } }), json!({}));
    Dialect::primitive()
        .parse_simulation(&spec)
        .unwrap_err()
        .to_string()
}

fn constant_object(fields: Value) -> Value {
    json!({ "type": "constant", "value": fields })
}

#[test]
fn combines_the_fields_of_every_generator() {
    let values = values(
        json!({
            "type": "merge",
            "generators": [
                constant_object(json!({ "a": 1, "b": 2 })),
                { "type": "object", "properties": { "c": { "type": "constant", "value": 3 } } }
            ]
        }),
        json!({}),
    );

    assert!(!values.is_empty());
    assert!(
        values
            .iter()
            .all(|v| *v == json!({ "a": 1, "b": 2, "c": 3 }))
    );
}

#[test]
fn a_later_generator_overrides_a_field_and_the_merge_is_shallow() {
    let values = values(
        json!({
            "type": "merge",
            "generators": [
                constant_object(json!({ "a": 1, "nested": { "x": 1, "y": 1 } })),
                constant_object(json!({ "a": 2, "nested": { "x": 2 } }))
            ]
        }),
        json!({}),
    );

    assert_eq!(values[0], json!({ "a": 2, "nested": { "x": 2 } }));
}

#[test]
fn merges_custom_types_and_nested_merges() {
    let values = values(
        json!({
            "type": "merge",
            "generators": [
                { "type": "row" },
                {
                    "type": "merge",
                    "generators": [
                        constant_object(json!({ "title": "hello" })),
                        constant_object(json!({ "deleted_at": null }))
                    ]
                }
            ]
        }),
        json!({
            "row": {
                "generator": {
                    "type": "object",
                    "properties": {
                        "id": { "type": "string", "pattern": "[a-z]{8}" },
                        "created_at": { "type": "context", "path": ["clock", "now"] }
                    }
                }
            }
        }),
    );

    let keys: Vec<_> = values[0].as_object().unwrap().keys().cloned().collect();
    assert_eq!(keys, ["created_at", "deleted_at", "id", "title"]);
    assert!(values[0]["id"].as_str().unwrap().len() == 8);
}

#[test]
fn a_skipping_generator_skips_the_input() {
    let steps = steps(
        json!({
            "type": "merge",
            "generators": [
                constant_object(json!({ "a": 1 })),
                {
                    "type": "object",
                    "properties": { "other": { "type": "reference", "effect": "nothing" } }
                }
            ]
        }),
        json!({}),
    );

    assert!(!steps.is_empty());
    assert!(steps.iter().all(|step| matches!(step, Step::Skipped(_))));
}

#[test]
fn a_generator_that_produces_no_object_is_an_error_that_skips_the_input() {
    for (value, kind) in [(json!(null), "null"), (json!(7), "a number")] {
        let metadata = skipped_metadata(json!({
            "type": "merge",
            "generators": [
                constant_object(json!({ "a": 1 })),
                { "type": "constant", "value": value }
            ]
        }));

        assert!(!metadata.is_empty());
        assert!(metadata.iter().all(|m| m.kind == "error"
            && m.data.as_ref().unwrap()["message"]
                == format!("merge expected an object from generators[1], got {kind}")));
    }
}

#[test]
fn an_error_inside_a_generator_points_at_its_field() {
    let metadata = skipped_metadata(json!({
        "type": "merge",
        "generators": [
            constant_object(json!({ "a": 1 })),
            {
                "type": "object",
                "properties": { "trigger": { "type": "context", "path": ["trigger", "event"] } }
            }
        ]
    }));

    assert!(!metadata.is_empty());
    assert!(
        metadata
            .iter()
            .all(|m| m.kind == "error" && m.attribute.as_ref().unwrap().to_string() == "/trigger"),
        "{metadata:?}"
    );
}

#[test]
fn missing_or_empty_generators_fail_to_load() {
    let missing = parse_error(json!({ "type": "merge" }));
    assert!(
        missing.contains("effects.e.generator") && missing.contains("generators must be specified"),
        "{missing}"
    );

    let empty = parse_error(json!({ "type": "merge", "generators": [] }));
    assert!(
        empty.contains("effects.e.generator.generators")
            && empty.contains("generators must not be empty"),
        "{empty}"
    );

    let unknown = parse_error(json!({ "type": "merge", "generators": [{ "type": "nope" }] }));
    assert!(
        unknown.contains("effects.e.generator.generators.0"),
        "{unknown}"
    );
}

#[test]
fn the_same_seed_gives_the_same_values() {
    let generator = json!({
        "type": "merge",
        "generators": [
            { "type": "object", "properties": { "a": { "type": "number", "minimum": 0, "maximum": 1000 } } },
            { "type": "object", "properties": { "b": { "type": "string", "pattern": "[a-z]{12}" } } }
        ]
    });
    let first = values(generator.clone(), json!({}));
    let again = values(generator, json!({}));

    assert_eq!(first, again);
    assert_ne!(first[0]["a"], first[1]["a"]);
}

#[test]
fn a_references_path_runs_through_the_merge() {
    let spec = spec(
        json!({
            "takes": {
                "trigger": "hz(1, hour)",
                "generator": constant_object(json!({ "n": 1 }))
            },
            "pairs": {
                "trigger": "hz(1, hour)",
                "generator": {
                    "type": "merge",
                    "generators": [
                        constant_object(json!({ "a": 1 })),
                        {
                            "type": "object",
                            "properties": { "take": { "type": "reference", "effect": "takes" } }
                        }
                    ]
                }
            }
        }),
        json!({}),
    );
    let tmp = TempDir::new().unwrap();
    let log = Arc::new(SqliteLog::in_dir(tmp.path()).unwrap());
    let simulation = Dialect::primitive()
        .parse_simulation(&spec)
        .unwrap()
        .log_reader(log.clone())
        .build()
        .unwrap();
    for step in simulation {
        match step.unwrap() {
            Step::Input(input) => log.push_input(input).unwrap(),
            Step::Skipped(skipped) => log.push_metadata(Metadata::from(skipped)).unwrap(),
            _ => {}
        }
    }
    drop(log);

    let connection = Connection::open(tmp.path().join("log.sqlite")).unwrap();
    let references: Vec<String> = connection
        .prepare("SELECT DISTINCT reference FROM input_references")
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(references, ["generators.1.properties.take"]);
}

#[test]
fn a_built_merge_needs_a_generator() {
    let errors = rngo::Simulation::builder()
        .effect("e", |e| e.generator(rngo::build::merge()))
        .standalone()
        .unwrap_err();

    assert_eq!(errors.len(), 1);
    assert!(
        errors[0]
            .to_string()
            .contains("generators must not be empty"),
        "{}",
        errors[0]
    );
}
