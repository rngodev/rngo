use rngo::spec::{Spec, from_value};
use serde_json::{Value, json};

fn spec(scenario: Value) -> Value {
    json!({
        "version": 1,
        "seed": 1,
        "start": "2024-01-01",
        "end": "2024-02-01",
        "prototypes": { "p": { "start": "2024-01-05", "limit": 10 } },
        "effects": {
            "ping": {
                "prototype": "p",
                "channel": "db",
                "trigger": { "type": "effect", "key": "pong" },
                "generator": { "type": "number", "minimum": 1, "maximum": 5 }
            },
            "pong": { "generator": { "type": "constant", "value": 1 } }
        },
        "channels": {
            "db": {
                "transport": { "type": "batch", "command": "load", "size": 5 },
                "hooks": {
                    "pg": { "phase": "setup", "run": { "type": "service", "command": "postgres" } },
                    "truncate": { "phase": "setup", "run": { "type": "command", "command": "truncate" } }
                }
            }
        },
        "generators": { "name": { "generator": { "type": "string" } } },
        "signals": { "count": { "type": "sql", "query": "SELECT 1" } },
        "scenarios": { "ci": scenario }
    })
}

fn merge(value: Value) -> Value {
    json!({ "type": "merge", "value": value })
}

fn applied(value: Value) -> Spec {
    Spec::builder(spec(merge(value)))
        .scenario("ci")
        .build()
        .unwrap()
}

fn error(scenario: Value) -> String {
    from_value(spec(scenario)).unwrap_err().to_string()
}

#[test]
fn a_scenario_can_change_every_section() {
    let spec = applied(json!({
        "key": "app",
        "seed": 7,
        "start": "2024-01-20",
        "prototypes": { "p": { "limit": 3 } },
        "effects": { "ping": { "generator": { "maximum": 9 } } },
        "channels": { "db": { "transport": { "size": 1 } } },
        "generators": { "name": { "generator": { "pattern": "x" } } },
        "signals": { "count": { "query": "SELECT 2" } }
    }));

    assert_eq!(spec.key.as_deref(), Some("app"));
    assert_eq!(spec.seed, Some(7));
    assert_eq!(spec.start.as_deref(), Some("2024-01-20"));
    assert_eq!(spec.end.as_deref(), Some("2024-02-01"));
    assert_eq!(spec.prototypes["p"].limit.unwrap().get(), 3);
    assert_eq!(spec.prototypes["p"].start.as_deref(), Some("2024-01-05"));
    let generator = &spec.effects["ping"].generator.fields;
    assert_eq!(
        (&generator["minimum"], &generator["maximum"]),
        (&json!(1), &json!(9))
    );
    assert_eq!(spec.channels["db"].transport.fields["size"], 1);
    assert_eq!(spec.channels["db"].transport.fields["command"], "load");
    assert_eq!(spec.generators["name"].generator.fields["pattern"], "x");
    assert_eq!(spec.signals["count"].fields["query"], "SELECT 2");
    assert!(spec.scenarios.is_empty());
}

#[test]
fn a_new_type_leaves_no_fields_of_the_old_one() {
    let spec = applied(json!({
        "effects": { "ping": { "trigger": { "type": "clock", "rate": "hz(1, day)" } } },
        "channels": { "db": { "transport": { "type": "exec" } } }
    }));

    assert!(spec.channels["db"].transport.fields.is_empty());
    assert_eq!(
        spec.channels["db"].hooks.keys().collect::<Vec<_>>(),
        ["pg", "truncate"]
    );
    assert_eq!(
        serde_json::to_value(&spec.effects["ping"].trigger).unwrap(),
        json!({ "type": "clock", "rate": "hz(1, day)" })
    );
}

#[test]
fn null_clears_hooks_or_removes_one_hook() {
    let spec = applied(json!({ "channels": { "db": { "hooks": null } } }));
    assert!(!spec.channels["db"].has_hooks());

    let spec = applied(json!({ "channels": { "db": { "hooks": { "pg": null } } } }));
    assert_eq!(
        spec.channels["db"].hooks.keys().collect::<Vec<_>>(),
        ["truncate"]
    );
}

#[test]
fn null_removes_an_effect() {
    let spec = applied(json!({ "effects": { "ping": null } }));

    assert_eq!(spec.effects.keys().collect::<Vec<_>>(), ["pong"]);
}

#[test]
fn a_scenario_can_add_a_channel_and_a_prototype_an_effect_uses() {
    let spec = applied(json!({
        "prototypes": { "short": { "limit": 1 } },
        "effects": { "pong": { "prototype": "short", "channel": "out" } },
        "channels": { "out": { "transport": { "type": "stdout" } } }
    }));

    assert!(spec.prototypes.contains_key("short"));
    assert!(spec.channels.contains_key("out"));
}

#[test]
fn without_a_scenario_the_spec_is_unchanged_and_keeps_its_scenarios() {
    let spec = from_value(spec(merge(json!({ "seed": 7 })))).unwrap();

    assert_eq!(spec.seed, Some(1));
    assert!(spec.scenarios.contains_key("ci"));
}

#[test]
fn an_unknown_scenario_is_an_error_naming_it() {
    let error = Spec::builder(spec(merge(json!({}))))
        .scenario("nope")
        .build()
        .unwrap_err()
        .to_string();

    assert!(error.contains("no scenario \"nope\""), "{error}");
}

/// Applies `names` to the spec with the scenarios `a` and `b`.
fn combined(a: Value, b: Value, names: &[&str]) -> Result<Spec, rngo::ParseErrors> {
    let mut value = spec(merge(json!({})));
    value["scenarios"] = json!({ "a": merge(a), "b": merge(b) });
    names
        .iter()
        .fold(Spec::builder(value), |builder, name| {
            builder.scenario(*name)
        })
        .build()
}

#[test]
fn several_scenarios_apply_in_order_and_the_last_wins() {
    let a = json!({ "seed": 7, "prototypes": { "p": { "limit": 3 } } });
    let b = json!({ "seed": 8, "start": "2024-01-20" });

    for (names, seed) in [
        (&["a", "b"][..], 8),
        (&["b", "a"], 7),
        (&["a", "b", "a"], 7),
        (&["a", "a", "b"], 8),
    ] {
        let spec = combined(a.clone(), b.clone(), names).unwrap();
        assert_eq!(spec.seed, Some(seed), "{names:?}");
        assert_eq!(spec.prototypes["p"].limit.unwrap().get(), 3);
        assert_eq!(spec.start.as_deref(), Some("2024-01-20"));
        assert!(spec.scenarios.is_empty());
    }
}

#[test]
fn a_repeated_scenario_has_the_effect_of_one() {
    let patch = json!({
        "channels": { "db": { "transport": { "type": "exec", "extra": { "x": null } } } }
    });
    let once = combined(patch.clone(), json!({}), &["a"]).unwrap();
    let twice = combined(patch, json!({}), &["a", "a"]).unwrap();

    assert_eq!(
        serde_json::to_value(&once).unwrap(),
        serde_json::to_value(&twice).unwrap()
    );
}

#[test]
fn a_builder_lists_its_scenarios_without_repeats() {
    let builder = Spec::builder(json!({}))
        .scenario("a")
        .scenario("b")
        .scenario("a");

    assert_eq!(builder.scenarios(), ["b", "a"]);
}

#[test]
fn every_unknown_scenario_is_reported() {
    let errors = combined(json!({}), json!({}), &["nope", "a", "nah", "nope"]).unwrap_err();

    let messages: Vec<_> = errors.iter().map(ToString::to_string).collect();
    assert_eq!(messages.len(), 2, "{messages:?}");
    assert!(messages[0].contains("no scenario \"nah\""));
    assert!(messages[1].contains("no scenario \"nope\""));
}

#[test]
fn scenarios_that_clash_name_the_one_that_failed_and_those_before_it() {
    let remove = json!({ "effects": { "pong": null } });
    let change = json!({ "effects": { "pong": { "limit": 1 } } });

    combined(remove.clone(), change.clone(), &["b", "a"]).unwrap();
    let error = combined(remove, change, &["a", "b"])
        .unwrap_err()
        .to_string();

    assert!(error.contains("scenarios.b.value.effects.pong"), "{error}");
    assert!(error.contains("missing field `generator`"), "{error}");
    assert!(error.contains("(after applying scenario `a`)"), "{error}");
}

#[test]
fn mistakes_in_a_scenarios_value_are_reported_at_their_path() {
    for (value, path, message) in [
        (
            json!({ "sede": 1 }),
            "scenarios.ci.value.sede",
            "unknown field",
        ),
        (
            json!({ "effects": { "ping": { "limt": 1 } } }),
            "scenarios.ci.value.effects.ping.limt",
            "unknown field",
        ),
        (
            json!({ "effects": { "pnig": { "limit": 1 } } }),
            "scenarios.ci.value.effects.pnig",
            "missing field `generator`",
        ),
        (
            json!({ "channels": { "db": { "transport": null } } }),
            "scenarios.ci.value.channels.db",
            "missing field `transport`",
        ),
        (
            json!({ "prototypes": { "pp": { "limit": 1 } } }),
            "scenarios.ci.value.prototypes.pp",
            "no effect uses it",
        ),
        (
            json!({ "version": 1 }),
            "scenarios.ci.value.version",
            "can't set",
        ),
        (
            json!({ "scenarios": {} }),
            "scenarios.ci.value.scenarios",
            "can't set",
        ),
        (json!([1]), "scenarios.ci.value", "expected a map"),
    ] {
        let error = error(merge(value));
        assert!(error.contains(&format!("`{path}`")), "{error}");
        assert!(error.contains(message), "{error}");
    }
}

#[test]
fn every_broken_scenario_is_reported() {
    let mut value = spec(merge(json!({ "sede": 1 })));
    value["scenarios"]["local"] = merge(json!({ "strat": "now" }));
    let errors = from_value(value).unwrap_err();

    assert_eq!(errors.len(), 2, "{errors}");
}

#[test]
fn an_empty_value_changes_nothing() {
    let mut expected = spec(json!({}));
    expected.as_object_mut().unwrap().remove("scenarios");
    let expected = from_value(expected).unwrap();

    assert_eq!(
        serde_json::to_value(applied(json!({}))).unwrap(),
        serde_json::to_value(expected).unwrap()
    );
}

#[test]
fn a_misshapen_scenario_is_an_error_even_when_it_is_not_selected() {
    for (scenario, expected) in [
        (
            json!({ "value": {} }),
            vec![("scenarios.ci", "missing field `type`, expected `merge`")],
        ),
        (
            json!({ "type": "replace", "value": {} }),
            vec![(
                "scenarios.ci.type",
                "unknown scenario type \"replace\", expected `merge`",
            )],
        ),
        (
            json!({ "type": null, "value": {} }),
            vec![(
                "scenarios.ci.type",
                "unknown scenario type null, expected `merge`",
            )],
        ),
        (
            json!({ "type": "merge" }),
            vec![("scenarios.ci", "missing field `value`")],
        ),
        (
            json!({ "type": "merge", "value": null }),
            vec![("scenarios.ci.value", "expected a map")],
        ),
        (
            json!({ "type": "merge", "value": {}, "vlaue": {} }),
            vec![(
                "scenarios.ci.vlaue",
                "unknown field `vlaue`, expected `type` or `value`",
            )],
        ),
        (
            json!({ "seed": 7 }),
            vec![
                ("scenarios.ci", "missing field `type`, expected `merge`"),
                ("scenarios.ci", "missing field `value`"),
                (
                    "scenarios.ci.seed",
                    "a scenario's changes go under `value`; move `seed` there",
                ),
            ],
        ),
        (
            json!([1]),
            vec![("scenarios.ci", "expected a map with a `type` and a `value`")],
        ),
    ] {
        let errors = from_value(spec(scenario)).unwrap_err();
        let found: Vec<_> = errors
            .iter()
            .map(|error| (error.path().join("."), error.message()))
            .collect();
        let expected: Vec<_> = expected
            .into_iter()
            .map(|(path, message)| (path.to_string(), message.to_string()))
            .collect();
        assert_eq!(found, expected);
    }
}

#[test]
fn every_misshapen_scenario_is_reported() {
    let mut value = spec(json!({ "type": "nope", "value": {} }));
    value["scenarios"]["local"] = json!({ "type": "merge" });

    assert_eq!(from_value(value).unwrap_err().len(), 2);
}
