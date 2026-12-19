use serde_json::{Map, Value};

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

    /// The schema of a scenario file, derived from the spec's: every field is optional and can be `null`, and `version` and `scenarios` are left out.
    pub(crate) fn scenario(spec: &Value) -> Value {
        let mut root = spec.clone();
        let defs = root
            .as_object_mut()
            .and_then(|root| root.remove("$defs"))
            .unwrap_or_default();
        if let Some(properties) = root["properties"].as_object_mut() {
            properties.remove("version");
            properties.remove("scenarios");
        }
        relax(&mut root);
        root["title"] = json!(PREFIX);
        root["description"] = json!(
            "Changes to the rest of the spec, applied by `rngo eval --scenario`. Objects merge key by key, `null` removes a key, and any other value, including a list, replaces the spec's. An object given a different `type` replaces the spec's whole object."
        );
        root["$defs"] = defs
            .as_object()
            .into_iter()
            .flatten()
            .map(|(name, def)| {
                let mut def = def.clone();
                relax(&mut def);
                (format!("{PREFIX}{name}"), def)
            })
            .collect::<Map<_, _>>()
            .into();
        root
    }

    /// Makes the spec schema's `scenarios` hold scenarios rather than free-form objects.
    pub(crate) fn add_to(spec: &mut Value) {
        let mut scenario = scenario(spec);
        let Some(root) = scenario.as_object_mut() else {
            return;
        };
        root.remove("$schema");
        root.remove("title");
        let defs = root.remove("$defs").unwrap_or_default();
        if let (Some(all), Value::Object(defs)) = (spec["$defs"].as_object_mut(), defs) {
            all.extend(defs);
            all.insert(PREFIX.into(), scenario);
        }
        spec["properties"]["scenarios"]["additionalProperties"] =
            json!({ "$ref": format!("{REFS}{PREFIX}") });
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
}
