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

fn applied(scenario: Value) -> Spec {
    from_value(spec(scenario))
        .unwrap()
        .with_scenario("ci")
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
fn the_original_spec_is_unchanged_and_keeps_its_scenarios() {
    let spec = from_value(spec(json!({ "seed": 7 }))).unwrap();
    spec.with_scenario("ci").unwrap();

    assert_eq!(spec.seed, Some(1));
    assert!(spec.scenarios.contains_key("ci"));
}

#[test]
fn an_unknown_scenario_is_an_error_naming_it() {
    let error = from_value(spec(json!({})))
        .unwrap()
        .with_scenario("nope")
        .unwrap_err()
        .to_string();

    assert!(error.contains("no scenario \"nope\""), "{error}");
}

#[test]
fn mistakes_in_a_scenario_are_reported_at_their_path() {
    for (scenario, path, message) in [
        (json!({ "sede": 1 }), "scenarios.ci.sede", "unknown field"),
        (
            json!({ "effects": { "ping": { "limt": 1 } } }),
            "scenarios.ci.effects.ping.limt",
            "unknown field",
        ),
        (
            json!({ "effects": { "pnig": { "limit": 1 } } }),
            "scenarios.ci.effects.pnig",
            "missing field `generator`",
        ),
        (
            json!({ "channels": { "db": { "transport": null } } }),
            "scenarios.ci.channels.db",
            "missing field `transport`",
        ),
        (
            json!({ "prototypes": { "pp": { "limit": 1 } } }),
            "scenarios.ci.prototypes.pp",
            "no effect uses it",
        ),
        (json!({ "version": 1 }), "scenarios.ci.version", "can't set"),
        (
            json!({ "scenarios": {} }),
            "scenarios.ci.scenarios",
            "can't set",
        ),
        (json!([1]), "scenarios.ci", "expected a map"),
    ] {
        let error = error(scenario);
        assert!(error.contains(&format!("`{path}`")), "{error}");
        assert!(error.contains(message), "{error}");
    }
}

#[test]
fn every_broken_scenario_is_reported() {
    let mut value = spec(json!({ "sede": 1 }));
    value["scenarios"]["local"] = json!({ "strat": "now" });
    let errors = from_value(value).unwrap_err();

    assert_eq!(errors.len(), 2, "{errors}");
}
