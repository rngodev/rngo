use jiff::Timestamp;
use rngo::{BuildError, Dialect, PrototypePart, Simulation, SimulationKey, Step};
use serde_json::{Value, json};

fn spec(prototypes: Value, effects: Value) -> Value {
    json!({
        "seed": 1,
        "start": "2024-01-01",
        "end": "2024-01-11",
        "channels": { "db": { "transport": { "type": "stdout" } }, "api": { "transport": { "type": "stdout" } } },
        "prototypes": prototypes,
        "effects": effects,})
}

fn effect(prototype: Option<&str>, extra: Value) -> Value {
    let mut effect = json!({
        "trigger": "hz(1, day)",
        "generator": { "type": "constant", "value": 1 },});
    if let Some(prototype) = prototype {
        effect["prototype"] = json!(prototype);
    }
    effect
        .as_object_mut()
        .unwrap()
        .extend(extra.as_object().unwrap().clone());
    effect
}

fn errors(value: Value) -> Vec<String> {
    match rngo::spec::from_value(value)
        .and_then(|spec| Dialect::primitive().parse_simulation(&spec))
    {
        Err(errors) => errors
            .iter()
            .map(|e| format!("{}: {}", e.path().join("."), e))
            .collect(),
        Ok(builder) => match builder.standalone() {
            Err(errors) => errors.iter().map(|e| e.to_string()).collect(),
            Ok(_) => vec![],
        },
    }
}

fn dates(value: Value, effect: &str) -> Vec<String> {
    let simulation = Dialect::primitive()
        .parse_simulation(&rngo::spec::from_value(value).unwrap())
        .unwrap()
        .standalone()
        .unwrap();
    simulation
        .filter_map(|step| step.unwrap().into_input())
        .filter(|input| input.effect == effect)
        .map(|input| {
            input
                .timestamp
                .to_zoned(jiff::tz::TimeZone::UTC)
                .strftime("%Y-%m-%d")
                .to_string()
        })
        .collect()
}

#[test]
fn effects_follow_their_prototype_bounds_and_stay_time_ordered() {
    let value = spec(
        json!({ "late": { "start": "2024-01-06", "end": "2024-01-11" } }),
        json!({ "a": effect(None, json!({})), "b": effect(Some("late"), json!({})) }),
    );
    let simulation = Dialect::primitive()
        .parse_simulation(&rngo::spec::from_value(value.clone()).unwrap())
        .unwrap()
        .standalone()
        .unwrap();
    let timestamps: Vec<_> = simulation
        .filter_map(|step| step.unwrap().into_input())
        .map(|i| i.timestamp)
        .collect();
    assert!(timestamps.windows(2).all(|w| w[0] <= w[1]));

    let b = dates(value, "b");
    assert_eq!(b.first().map(String::as_str), Some("2024-01-06"));
    assert_eq!(b.last().map(String::as_str), Some("2024-01-10"));
}

#[test]
fn effect_without_prototype_uses_default_prototype() {
    let value = spec(
        json!({ "late": { "start": "2024-01-06", "end": "2024-01-11" } }),
        json!({ "a": effect(None, json!({})) }),
    );
    assert_eq!(dates(value, "a").first().unwrap(), "2024-01-01");
}

#[test]
fn an_effect_overrides_its_prototype() {
    let value = spec(
        json!({ "late": { "start": "2024-01-06", "end": "2024-01-11" } }),
        json!({ "a": effect(Some("late"), json!({ "start": "2024-01-02", "end": "2024-01-04" })) }),
    );
    let a = dates(value, "a");
    assert_eq!(a.first().unwrap(), "2024-01-02");
    assert_eq!(a.last().unwrap(), "2024-01-03");
}

#[test]
fn an_effect_expression_can_refer_to_its_prototype() {
    let value = spec(
        json!({ "late": { "start": "2024-01-06", "end": "2024-01-11" } }),
        json!({ "a": effect(Some("late"), json!({ "end": "prototype.end - days(2)" })) }),
    );
    let a = dates(value, "a");
    assert_eq!(a.first().unwrap(), "2024-01-06");
    assert_eq!(a.last().unwrap(), "2024-01-08");
}

#[test]
fn an_effect_without_a_prototype_refers_to_the_default_prototype() {
    let value = spec(
        json!({}),
        json!({ "a": effect(None, json!({ "start": "prototype.start + days(3)" })) }),
    );
    assert_eq!(dates(value, "a").first().unwrap(), "2024-01-04");
}

#[test]
fn a_prototype_expression_refers_to_the_default_prototype_as_prototype() {
    let value = spec(
        json!({ "late": { "start": "prototype.start + days(5)", "end": "prototype.end" } }),
        json!({ "a": effect(Some("late"), json!({})) }),
    );
    assert_eq!(dates(value, "a").first().unwrap(), "2024-01-06");
}

#[test]
fn an_effect_can_refer_to_a_prototype_that_only_has_a_start() {
    let value = spec(
        json!({ "p": { "start": "2024-01-06" } }),
        json!({ "a": effect(Some("p"), json!({ "end": "prototype.start + days(2)" })) }),
    );
    let a = dates(value, "a");
    assert_eq!(a.first().unwrap(), "2024-01-06");
    assert_eq!(a.last().unwrap(), "2024-01-07");
}

#[test]
fn referring_to_a_missing_prototype_bound_is_an_error() {
    let value = spec(
        json!({ "p": { "start": "2024-01-06" } }),
        json!({ "a": effect(Some("p"), json!({ "end": "prototype.end" })) }),
    );
    assert!(!errors(value).is_empty());
}

#[test]
fn an_expression_cannot_refer_to_the_simulation() {
    let value = spec(
        json!({ "late": { "start": "simulation.start", "end": "2024-01-11" } }),
        json!({ "a": effect(Some("late"), json!({})) }),
    );
    assert!(!errors(value).is_empty());
}

#[test]
fn an_effect_expression_cannot_refer_to_the_simulation() {
    let value = spec(
        json!({}),
        json!({ "a": effect(None, json!({ "end": "simulation.end" })) }),
    );
    assert!(!errors(value).is_empty());
}

#[test]
fn a_prototype_does_not_inherit_from_the_default_prototype() {
    let value = spec(
        json!({ "late": { "start": "2024-01-06" } }),
        json!({ "a": effect(Some("late"), json!({})) }),
    );
    let errors = errors(value);
    assert!(
        errors
            .iter()
            .any(|e| e.contains("end or limit must be set")),
        "{errors:?}"
    );
}

#[test]
fn a_prototype_limit_caps_its_effects_unless_they_set_their_own() {
    let value = spec(
        json!({ "few": { "start": "2024-01-01", "limit": 3 } }),
        json!({
            "a": effect(Some("few"), json!({})),
            "b": effect(Some("few"), json!({ "limit": 2 })),}),
    );
    assert_eq!(dates(value.clone(), "a").len(), 3);
    assert_eq!(dates(value, "b").len(), 2);
}

#[test]
fn a_limit_and_an_end_stop_at_whichever_comes_first() {
    let value = spec(
        json!({}),
        json!({ "a": effect(None, json!({ "limit": 20 })) }),
    );
    let capped = dates(value, "a");
    assert!(capped.len() < 20);
    assert!(capped.iter().all(|date| date.as_str() <= "2024-01-11"));

    let value = spec(
        json!({}),
        json!({ "a": effect(None, json!({ "limit": 4 })) }),
    );
    assert_eq!(dates(value, "a").len(), 4);
}

#[test]
fn invalid_prototypes_are_rejected() {
    let effects = json!({ "a": effect(None, json!({})) });
    let cases = [
        (
            json!({ "p": { "start": "2024-01-09", "end": "2024-01-05" } }),
            "start must be before end",
        ),
        (json!({ "p": { "effects": ["a"] } }), "effects"),
        (json!({ "p": { "channels": ["db"] } }), "channels"),
    ];
    for (prototypes, expected) in cases {
        let errors = errors(spec(prototypes.clone(), effects.clone()));
        assert!(
            errors.iter().any(|e| e.contains(expected)),
            "{prototypes}: {errors:?}"
        );
    }
}

/// The build errors of a spec whose top-level `start` and `end` are those given.
fn build_errors(start: &str, end: &str, prototypes: Value) -> Vec<BuildError> {
    let mut value = spec(prototypes, json!({ "a": effect(None, json!({})) }));
    value["start"] = json!(start);
    value["end"] = json!(end);
    Dialect::primitive()
        .parse_simulation(&rngo::spec::from_value(value).unwrap())
        .unwrap()
        .standalone()
        .unwrap_err()
        .into_vec()
}

#[test]
fn an_invalid_bound_names_its_prototype_and_field() {
    let errors = build_errors(
        "2024-01-01",
        "2024-01-11",
        json!({
            "both": { "start": "bogus(", "end": "nope" },
            "swapped": { "start": "2024-01-09", "end": "2024-01-05" },
        }),
    );
    let found: Vec<_> = errors
        .iter()
        .map(|error| match error {
            BuildError::Prototype { prototype, key, .. } => (prototype.as_str(), *key),
            other => panic!("expected a prototype error, got {other:?}"),
        })
        .collect();
    assert_eq!(
        found,
        [
            ("both", PrototypePart::Start),
            ("both", PrototypePart::End),
            ("swapped", PrototypePart::Start),
        ]
    );
    for (error, expected) in errors.iter().zip([
        "failed to build `prototypes.both.start`: could not compile start expression: ",
        "failed to build `prototypes.both.end`: could not execute end expression: ",
        "failed to build `prototypes.swapped.start`: start must be before end",
    ]) {
        assert!(error.to_string().starts_with(expected), "{error}");
    }
}

#[test]
fn a_top_level_start_after_the_end_names_the_field() {
    let errors = build_errors("2024-01-11", "2024-01-01", json!({}));
    assert!(matches!(
        errors[..],
        [BuildError::Simulation {
            key: SimulationKey::Start,
            ..
        }]
    ));
    assert_eq!(
        errors[0].to_string(),
        "failed to build `start`: start must be before end"
    );
}

#[test]
fn an_invalid_default_bound_names_its_field() {
    let simulation = Simulation::builder().start("nope").end("bogus(");
    let errors = simulation.standalone().unwrap_err();
    assert!(matches!(
        errors.as_slice(),
        [
            BuildError::Simulation {
                key: SimulationKey::Start,
                ..
            },
            BuildError::Simulation {
                key: SimulationKey::End,
                ..
            }
        ]
    ));
}

#[test]
fn a_mistyped_date_is_an_error_wherever_it_is() {
    for field in ["start", "end"] {
        for date in ["2024-13-01", "2024/01/01", "2024-01-01T25:00:00Z"] {
            let mut top_level = spec(json!({}), json!({ "a": effect(None, json!({})) }));
            top_level[field] = json!(date);
            let in_prototype = spec(
                json!({ "p": { field: date } }),
                json!({ "a": effect(None, json!({})) }),
            );
            let in_effect = spec(
                json!({}),
                json!({ "a": effect(None, json!({ field: date })) }),
            );
            for (value, path) in [
                (top_level, field.to_string()),
                (in_prototype, format!("prototypes.p.{field}")),
                (in_effect, format!("effects.a.{field}")),
            ] {
                let errors = errors(value);
                assert_eq!(errors.len(), 1, "{errors:?}");
                let expected = format!("`{path}`: \"{date}\" isn't a valid date: ");
                assert!(errors[0].contains(&expected), "{errors:?}");
            }
        }
    }
}

#[test]
fn an_unknown_prototype_names_the_effect_and_the_prototype() {
    let value = spec(json!({}), json!({ "a": effect(Some("nope"), json!({})) }));
    let errors = errors(value);
    assert!(
        errors.iter().any(|e| e.starts_with("effects.a.prototype:")
            && e.contains("\"a\"")
            && e.contains("\"nope\"")),
        "{errors:?}"
    );
}

#[test]
fn phases_are_no_longer_a_spec_field() {
    let mut value = spec(json!({}), json!({ "a": effect(None, json!({})) }));
    value["phases"] = json!({});
    assert!(rngo::spec::from_value(value).is_err());
}

fn proxy_errors(value: Value) -> Vec<String> {
    match Dialect::primitive().parse_proxy(&rngo::spec::from_value(value).unwrap()) {
        Err(errors) => errors
            .iter()
            .map(|e| format!("{}: {}", e.path().join("."), e))
            .collect(),
        Ok(_) => vec![],
    }
}

#[test]
fn a_prototype_channel_applies_unless_the_effect_sets_its_own() {
    let mut value = spec(
        json!({ "p": { "start": "2024-01-01", "limit": 1, "channel": "db" } }),
        json!({ "a": effect(Some("p"), json!({})) }),
    );
    assert!(proxy_errors(value.clone()).is_empty());

    value["effects"]["a"]["channel"] = json!("api");
    assert!(proxy_errors(value).is_empty());
}

#[test]
fn an_unknown_prototype_channel_is_reported_once_on_the_prototype() {
    let value = spec(
        json!({ "p": { "start": "2024-01-01", "limit": 1, "channel": "nope" } }),
        json!({ "a": effect(Some("p"), json!({})), "b": effect(Some("p"), json!({})) }),
    );
    let errors = proxy_errors(value);
    assert_eq!(errors.len(), 1, "{errors:?}");
    assert!(errors[0].starts_with("prototypes.p.channel:"), "{errors:?}");
}

/// The timestamp of every input `value` gives, with `now` at an instant that isn't a whole second.
fn timestamps(value: Value) -> Vec<Timestamp> {
    let spec = rngo::spec::from_value(value).unwrap();
    Dialect::primitive()
        .parse_simulation(&spec)
        .unwrap()
        .now("2024-02-01T10:00:00.804Z".parse().unwrap())
        .standalone()
        .unwrap()
        .filter_map(|step| match step.unwrap() {
            Step::Input(input) => Some(input.timestamp),
            _ => None,
        })
        .collect()
}

#[test]
fn an_expression_gives_the_same_times_as_the_date_it_stands_for() {
    let top_level = |start: &str, end: &str| {
        let mut value = spec(json!({}), json!({ "a": effect(None, json!({})) }));
        value["start"] = json!(start);
        value["end"] = json!(end);
        value
    };
    let in_prototype = |start: &str, end: &str| {
        spec(
            json!({ "p": { "start": start, "end": end } }),
            json!({ "a": effect(Some("p"), json!({})) }),
        )
    };
    let in_effect = |start: &str, end: &str| {
        spec(
            json!({}),
            json!({ "a": effect(None, json!({ "start": start, "end": end })) }),
        )
    };

    let fixed = (
        "timestamp(\"2024-01-03T00:00:00Z\")",
        "2024-01-03T00:00:00Z",
    );
    let relative = ("now - days(3)", "2024-01-29T10:00:00.804Z");
    for (expression, date) in [fixed, relative] {
        let end = "2024-02-20";
        for build in [
            &top_level as &dyn Fn(&str, &str) -> Value,
            &in_prototype,
            &in_effect,
        ] {
            let expected = timestamps(build(date, end));
            assert!(!expected.is_empty());
            assert_eq!(timestamps(build(expression, end)), expected, "{expression}");
        }
    }

    for build in [&in_prototype as &dyn Fn(&str, &str) -> Value, &in_effect] {
        assert_eq!(
            timestamps(build("prototype.start + days(5)", "prototype.end")),
            timestamps(build("2024-01-06", "2024-01-11"))
        );
        assert_eq!(
            timestamps(build("prototype.start", "prototype.end - days(2)")),
            timestamps(build("2024-01-01", "2024-01-09"))
        );
    }
}
