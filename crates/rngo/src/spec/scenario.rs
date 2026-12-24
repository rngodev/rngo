use crate::error::{ParseError, ParseErrors};
use serde_json::{Map, Value};

const TYPES: [&str; 1] = ["merge"];

/// What a scenario's `value` can set: every field of the spec but `version` and `scenarios`.
const SECTIONS: [&str; 9] = [
    "key",
    "seed",
    "start",
    "end",
    "prototypes",
    "effects",
    "channels",
    "generators",
    "signals",
];

/// Checks that each scenario of the raw `spec` has a known `type` and that type's fields. The strict parse would too, but it stops at the first problem and can't say which types there are when `type` is missing.
pub(super) fn check_shape(spec: &Value) -> Result<(), ParseErrors> {
    let errors: ParseErrors = spec
        .get("scenarios")
        .and_then(Value::as_object)
        .into_iter()
        .flatten()
        .flat_map(|(name, scenario)| {
            shape_errors(scenario)
                .into_iter()
                .map(move |error| error.prefixed(&["scenarios", name]))
        })
        .collect();
    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors)
    }
}

fn shape_errors(scenario: &Value) -> Vec<ParseError> {
    let Some(scenario) = scenario.as_object() else {
        return vec![ParseError::invalid(
            "expected a map with a `type` and a `value`",
        )];
    };
    let mut errors = vec![];
    match scenario.get("type") {
        None => errors.push(ParseError::invalid(format!(
            "missing field `type`, expected {}",
            known_types()
        ))),
        Some(Value::String(kind)) if TYPES.contains(&kind.as_str()) => {}
        Some(kind) => {
            let message = format!("unknown scenario type {kind}, expected {}", known_types());
            return vec![ParseError::invalid(message).at(["type"])];
        }
    }
    match scenario.get("value") {
        None => errors.push(ParseError::invalid("missing field `value`")),
        Some(Value::Object(_)) => {}
        Some(_) => errors.push(ParseError::invalid("expected a map").at(["value"])),
    }
    for key in scenario.keys() {
        let message = match key.as_str() {
            "type" | "value" => continue,
            section if SECTIONS.contains(&section) => {
                format!("a scenario's changes go under `value`; move `{section}` there")
            }
            _ => format!("unknown field `{key}`, expected `type` or `value`"),
        };
        errors.push(ParseError::invalid(message).at([key.as_str()]));
    }
    errors
}

fn known_types() -> String {
    TYPES.map(|kind| format!("`{kind}`")).join(" or ")
}

/// Merges `patch` into `base`: objects merge key by key, `null` removes a key and anything else replaces it. An object whose string `type` differs from the base's replaces it whole.
pub(super) fn merge(base: &mut Map<String, Value>, patch: &Map<String, Value>) {
    for (key, value) in patch {
        match (base.get_mut(key), value) {
            (_, Value::Null) => {
                base.remove(key);
            }
            (Some(Value::Object(old)), Value::Object(new)) if !changes_type(old, new) => {
                merge(old, new)
            }
            _ => {
                base.insert(key.clone(), value.clone());
            }
        }
    }
}

fn changes_type(old: &Map<String, Value>, new: &Map<String, Value>) -> bool {
    new.get("type")
        .is_some_and(|kind| kind.is_string() && old.get("type") != Some(kind))
}

#[cfg(feature = "schema")]
pub(super) mod schema {
    use serde_json::{Map, Value, json};

    const PREFIX: &str = "Scenario";
    const REFS: &str = "#/$defs/";

    /// The definition of a `merge` scenario's `value`.
    const VALUE: &str = "ScenarioValue";

    /// The schema of a scenario file, taken from the spec's.
    pub(crate) fn file(spec: &Value) -> Value {
        let mut root = spec["$defs"][PREFIX].clone();
        point_to_value(&mut root);
        root["$schema"] = spec["$schema"].clone();
        root["title"] = json!(PREFIX);
        root["$defs"] = value_defs(spec).into();
        root
    }

    /// Makes the scenarios in the spec's schema check their `value` rather than allow any object.
    pub(crate) fn add_to(spec: &mut Value) {
        let defs = value_defs(spec);
        point_to_value(&mut spec["$defs"][PREFIX]);
        if let Some(all) = spec["$defs"].as_object_mut() {
            all.extend(defs);
        }
    }

    fn point_to_value(scenario: &mut Value) {
        for variant in scenario["oneOf"].as_array_mut().into_iter().flatten() {
            let value = &mut variant["properties"]["value"];
            *value = json!({
                "description": value["description"],
                "$ref": format!("{REFS}{VALUE}"),
            });
        }
    }

    /// The definition of `value` and those it refers to, derived from the spec's schema: every field is optional and can be `null`, and `version` and `scenarios` are left out.
    fn value_defs(spec: &Value) -> Map<String, Value> {
        let mut root = spec.clone();
        let mut defs = Map::new();
        if let Some(root) = root.as_object_mut() {
            root.remove("$schema");
            root.remove("title");
            root.remove("description");
            if let Some(Value::Object(found)) = root.remove("$defs") {
                defs = found;
            }
        }
        defs.remove(PREFIX);
        if let Some(properties) = root["properties"].as_object_mut() {
            properties.remove("version");
            properties.remove("scenarios");
        }
        relax(&mut root);
        defs.into_iter()
            .map(|(name, mut def)| {
                relax(&mut def);
                (format!("{PREFIX}{name}"), def)
            })
            .chain([(VALUE.into(), root)])
            .collect()
    }

    fn relax(schema: &mut Value) {
        let Some(object) = schema.as_object_mut() else {
            return;
        };
        object.remove("required");
        object.remove("default");
        if let Some(variants) = object.remove("oneOf") {
            object.insert("anyOf".into(), variants);
        }
        if let Some(Value::String(target)) = object.get_mut("$ref")
            && let Some(name) = target.strip_prefix(REFS)
        {
            *target = format!("{REFS}{PREFIX}{name}");
        }
        for variant in object
            .get_mut("anyOf")
            .and_then(Value::as_array_mut)
            .into_iter()
            .flatten()
        {
            relax(variant);
        }
        for (_, property) in object
            .get_mut("properties")
            .and_then(Value::as_object_mut)
            .into_iter()
            .flatten()
        {
            relax(property);
            allow_null(property);
        }
        if let Some(values) = object.get_mut("additionalProperties") {
            relax(values);
            allow_null(values);
        }
    }

    fn allow_null(schema: &mut Value) {
        let Some(object) = schema.as_object_mut() else {
            return;
        };
        if object.contains_key("const") {
            return;
        }
        if let Some(target) = object.remove("$ref") {
            object.insert(
                "anyOf".into(),
                json!([{ "$ref": target }, { "type": "null" }]),
            );
        } else if let Some(Value::Array(variants)) = object.get_mut("anyOf") {
            let null = json!({ "type": "null" });
            if !variants.contains(&null) {
                variants.push(null);
            }
        } else if let Some(kind) = object.get_mut("type") {
            match kind {
                Value::Array(kinds) if !kinds.contains(&json!("null")) => kinds.push(json!("null")),
                Value::String(_) => *kind = json!([kind.clone(), "null"]),
                _ => {}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn merged(base: Value, patch: Value) -> Value {
        let mut base = base.as_object().unwrap().clone();
        merge(&mut base, patch.as_object().unwrap());
        Value::Object(base)
    }

    #[test]
    fn objects_merge_and_other_values_replace() {
        assert_eq!(
            merged(
                json!({ "a": { "x": 1, "y": [1, 2] }, "b": 1 }),
                json!({ "a": { "y": [3], "z": true } })
            ),
            json!({ "a": { "x": 1, "y": [3], "z": true }, "b": 1 })
        );
        assert_eq!(
            merged(
                json!({ "a": { "x": 1 }, "b": "s" }),
                json!({ "a": "s", "b": { "x": 1 } })
            ),
            json!({ "a": "s", "b": { "x": 1 } })
        );
    }

    #[test]
    fn an_empty_object_changes_nothing() {
        assert_eq!(
            merged(json!({ "a": { "x": 1 } }), json!({ "a": {} })),
            json!({ "a": { "x": 1 } })
        );
    }

    #[test]
    fn null_removes_a_key_whether_or_not_it_is_there() {
        assert_eq!(
            merged(
                json!({ "a": { "x": 1, "y": 2 } }),
                json!({ "a": { "x": null, "z": null } })
            ),
            json!({ "a": { "y": 2 } })
        );
    }

    #[test]
    fn a_new_or_replaced_object_keeps_its_nulls() {
        assert_eq!(
            merged(
                json!({ "a": { "type": "number", "minimum": 1 } }),
                json!({ "a": { "type": "constant", "value": null }, "b": { "value": null } })
            ),
            json!({ "a": { "type": "constant", "value": null }, "b": { "value": null } })
        );
    }

    #[test]
    fn only_a_different_string_type_replaces_the_object() {
        let base = json!({ "a": { "type": "batch", "size": 5 } });
        assert_eq!(
            merged(base.clone(), json!({ "a": { "type": "exec" } })),
            json!({ "a": { "type": "exec" } })
        );
        assert_eq!(
            merged(
                base.clone(),
                json!({ "a": { "type": "batch", "command": "c" } })
            ),
            json!({ "a": { "type": "batch", "size": 5, "command": "c" } })
        );
        assert_eq!(
            merged(base, json!({ "a": { "size": 6 } })),
            json!({ "a": { "type": "batch", "size": 6 } })
        );
        assert_eq!(
            merged(
                json!({ "a": { "type": null, "x": 1 } }),
                json!({ "a": { "type": "exec" } })
            ),
            json!({ "a": { "type": "exec" } })
        );
        assert_eq!(
            merged(
                json!({ "properties": { "type": { "type": "string" }, "id": 1 } }),
                json!({ "properties": { "type": { "type": "number" } } })
            ),
            json!({ "properties": { "type": { "type": "number" }, "id": 1 } })
        );
    }

    #[cfg(feature = "schema")]
    #[test]
    fn sections_are_the_fields_a_value_can_set() {
        let schema = crate::spec::json_schema("scenario").unwrap();
        let mut fields: Vec<_> = schema["$defs"]["ScenarioValue"]["properties"]
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        fields.sort();
        let mut sections = SECTIONS.to_vec();
        sections.sort();
        assert_eq!(fields, sections);
    }
}
