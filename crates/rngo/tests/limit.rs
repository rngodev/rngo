use rngo::build::*;
use rngo::{BuildError, Dialect, Input, Simulation};

fn count_for(inputs: &[Input], effect: &str) -> usize {
    inputs.iter().filter(|i| i.effect == effect).count()
}

#[test]
fn unlimited_effect_keeps_running_after_limited_effect_stops() {
    let simulation_builder = Simulation::builder()
        .effect("limited", |e| {
            e.trigger_hertz(1.0).limit(3).generator(constant().value(1))
        })
        .effect("unlimited", |e| {
            e.trigger_expression("hz(1, hour)")
                .generator(constant().value(1))
        });

    let inputs: Vec<_> = simulation_builder
        .log_reader(std::sync::Arc::new(rngo::SimpleLog::new()))
        .build()
        .unwrap()
        .filter_map(|step| step.unwrap().into_input())
        .collect();

    assert_eq!(count_for(&inputs, "limited"), 3);
    assert!(count_for(&inputs, "unlimited") > 3);

    let last_limited = inputs.iter().rfind(|i| i.effect == "limited").unwrap();
    assert!(
        inputs
            .iter()
            .any(|i| i.effect == "unlimited" && i.timestamp > last_limited.timestamp),
        "the unlimited effect should keep producing after the limit is reached"
    );
}

#[test]
fn dependent_effect_stops_after_upstream_limit() {
    let simulation_builder = Simulation::builder()
        .effect("upstream", |e| {
            e.trigger_expression("hz(1, hour)")
                .limit(4)
                .generator(constant().value(1))
        })
        .effect("downstream", |e| {
            e.trigger_effect("upstream").generator(constant().value(2))
        });

    let inputs: Vec<_> = simulation_builder
        .standalone()
        .unwrap()
        .filter_map(|step| step.unwrap().into_input())
        .collect();

    assert_eq!(count_for(&inputs, "upstream"), 4);
    assert_eq!(count_for(&inputs, "downstream"), 4);
}

#[test]
fn run_limit_lower_than_effect_limit_wins() {
    let mut simulation_builder = Simulation::builder();
    simulation_builder = simulation_builder.effect("ping", |e| {
        e.trigger_hertz(1.0)
            .limit(10)
            .generator(constant().value(1))
    });

    let inputs: Vec<_> = simulation_builder
        .limit(4)
        .log_reader(std::sync::Arc::new(rngo::SimpleLog::new()))
        .build()
        .unwrap()
        .filter_map(|step| step.unwrap().into_input())
        .collect();

    assert_eq!(inputs.len(), 4);
}

#[test]
fn effect_limit_lower_than_run_limit_wins() {
    let mut simulation_builder = Simulation::builder();
    simulation_builder = simulation_builder.effect("ping", |e| {
        e.trigger_hertz(1.0).limit(4).generator(constant().value(1))
    });

    let inputs: Vec<_> = simulation_builder
        .limit(10)
        .log_reader(std::sync::Arc::new(rngo::SimpleLog::new()))
        .build()
        .unwrap()
        .filter_map(|step| step.unwrap().into_input())
        .collect();

    assert_eq!(inputs.len(), 4);
}

#[test]
fn spec_limit_is_applied() {
    let value = serde_json::json!({
        "seed": 1,
        "start": "2024-01-01",
        "end": "2024-01-02",
        "effects": {
            "ping": {
                "trigger": "hz(1, hour)",
                "limit": 5,
                "generator": { "type": "constant", "value": 1 }
            }
        }
    });

    let inputs: Vec<_> = Dialect::primitive()
        .parse_simulation(&rngo::spec::from_value(value).unwrap())
        .unwrap()
        .log_reader(std::sync::Arc::new(rngo::SimpleLog::new()))
        .build()
        .unwrap()
        .filter_map(|step| step.unwrap().into_input())
        .collect();

    assert_eq!(inputs.len(), 5);
}

#[test]
fn invalid_spec_limit_is_rejected_with_effect_path() {
    for invalid in [
        serde_json::json!(0),
        serde_json::json!(-1),
        serde_json::json!(1.5),
    ] {
        let value = serde_json::json!({
            "seed": 1,
            "start": "2024-01-01",
            "end": "2024-01-02",
            "effects": {
                "ping": {
                    "trigger": "hz(1, hour)",
                    "limit": invalid,
                    "generator": { "type": "constant", "value": 1 }
                }
            }
        });

        let errors = rngo::spec::from_value(value).unwrap_err();

        assert_eq!(errors.len(), 1, "limit {invalid} should be rejected");
        assert_eq!(
            errors[0].path(),
            ["effects", "ping", "limit"],
            "limit {invalid} should be rejected at the effect's limit path"
        );
        assert!(
            errors[0].to_string().contains("effects.ping.limit"),
            "error for limit {invalid} should name the effect: {}",
            errors[0]
        );
    }
}

#[test]
fn zero_effect_limit_is_a_build_error() {
    let errors = Simulation::builder()
        .effect("ping", |e| e.limit(0).generator(constant().value(1)))
        .standalone()
        .unwrap_err();

    assert_eq!(errors.len(), 1);
    assert!(matches!(errors[0], BuildError::Effect { .. }));
    assert!(
        errors[0].to_string().contains("effects.ping.limit"),
        "{}",
        errors[0]
    );
}

#[test]
fn zero_prototype_limit_is_a_build_error() {
    let errors = Simulation::builder()
        .prototype("capped", |p| p.limit(0))
        .standalone()
        .unwrap_err();

    assert_eq!(errors.len(), 1);
    assert!(matches!(
        errors[0],
        BuildError::Simulation {
            key: rngo::SimulationKey::Limit,
            ..
        }
    ));
    assert!(errors[0].message().contains("capped"), "{}", errors[0]);
}

#[test]
fn zero_simulation_limit_is_a_build_error() {
    let errors = Simulation::builder()
        .effect("ping", |e| e.generator(constant().value(1)))
        .limit(0)
        .standalone()
        .unwrap_err();

    assert_eq!(errors.len(), 1);
    assert!(matches!(
        errors[0],
        BuildError::Simulation {
            key: rngo::SimulationKey::Limit,
            ..
        }
    ));
}

fn spec_inputs(value: serde_json::Value, scenario: Option<&str>) -> Vec<Input> {
    let mut spec = rngo::spec::from_value(value).unwrap();
    if let Some(scenario) = scenario {
        spec = spec.with_scenario(scenario).unwrap();
    }
    Dialect::primitive()
        .parse_simulation(&spec)
        .unwrap()
        .standalone()
        .unwrap()
        .filter_map(|step| step.unwrap().into_input())
        .collect()
}

fn year_spec(effect: serde_json::Value) -> serde_json::Value {
    serde_json::json!({
        "seed": 1,
        "start": "2024-01-01",
        "end": "2025-01-01",
        "effects": { "ping": effect },
    })
}

fn timestamps(inputs: &[Input], effect: &str) -> Vec<jiff::Timestamp> {
    inputs
        .iter()
        .filter(|i| i.effect == effect)
        .map(|i| i.timestamp)
        .collect()
}

fn ts(date: &str) -> jiff::Timestamp {
    format!("{date}T00:00:00Z").parse().unwrap()
}

#[test]
fn an_untriggered_limit_is_spread_across_the_window() {
    let inputs = spec_inputs(
        year_spec(serde_json::json!({
            "limit": 40,
            "generator": { "type": "constant", "value": 1 }
        })),
        None,
    );
    let stamps = timestamps(&inputs, "ping");

    assert_eq!(stamps.len(), 40);
    assert!(
        stamps
            .iter()
            .all(|t| *t >= ts("2024-01-01") && *t < ts("2025-01-01"))
    );
    assert!(stamps.windows(2).all(|w| w[0] < w[1]));
    for (low, high) in [
        ("2024-01-01", "2024-04-01"),
        ("2024-04-01", "2024-07-01"),
        ("2024-07-01", "2024-10-01"),
        ("2024-10-01", "2025-01-01"),
    ] {
        let count = stamps
            .iter()
            .filter(|t| **t >= ts(low) && **t < ts(high))
            .count();
        assert!((8..=12).contains(&count), "{low}..{high}: {count}");
    }
    let gaps: Vec<_> = stamps
        .windows(2)
        .map(|w| w[1].duration_since(w[0]))
        .collect();
    assert!(gaps.iter().any(|gap| *gap != gaps[0]));
}

#[test]
fn the_same_seed_spreads_the_same_timestamps() {
    let effect = serde_json::json!({
        "limit": 10,
        "generator": { "type": "constant", "value": 1 }
    });
    let first = spec_inputs(year_spec(effect.clone()), None);
    let again = spec_inputs(year_spec(effect.clone()), None);
    let mut other_seed = year_spec(effect);
    other_seed["seed"] = serde_json::json!(2);
    let other = spec_inputs(other_seed, None);

    assert_eq!(timestamps(&first, "ping"), timestamps(&again, "ping"));
    assert_ne!(timestamps(&first, "ping"), timestamps(&other, "ping"));
}

#[test]
fn a_prototype_or_scenario_window_and_limit_are_spread() {
    let value = serde_json::json!({
        "seed": 1,
        "start": "2024-01-01",
        "end": "2024-01-02",
        "prototypes": {
            "year": {
                "start": "2024-01-01",
                "end": "2025-01-01",
                "limit": 12,
                "scenarios": { "later": { "start": "2026-01-01", "end": "2027-01-01" } }
            }
        },
        "effects": {
            "ping": { "prototype": "year", "generator": { "type": "constant", "value": 1 } }
        }
    });

    for (scenario, low, high) in [
        (None, "2024-01-01", "2025-01-01"),
        (Some("later"), "2026-01-01", "2027-01-01"),
    ] {
        let stamps = timestamps(&spec_inputs(value.clone(), scenario), "ping");
        assert_eq!(stamps.len(), 12, "{scenario:?}");
        assert!(stamps.iter().all(|t| *t >= ts(low) && *t < ts(high)));
        let last_half = stamps
            .iter()
            .filter(|t| **t >= ts(&low.replace("-01-01", "-07-01")))
            .count();
        assert_eq!(last_half, 6, "{scenario:?}");
    }
}

#[test]
fn an_effect_triggered_by_a_spread_effect_fires_once_per_input() {
    let inputs = spec_inputs(
        serde_json::json!({
            "seed": 1,
            "start": "2024-01-01",
            "end": "2025-01-01",
            "effects": {
                "ping": { "limit": 25, "generator": { "type": "constant", "value": 1 } },
                "pong": { "trigger": { "type": "effect", "key": "ping" }, "generator": { "type": "constant", "value": 2 } }
            }
        }),
        None,
    );

    assert_eq!(count_for(&inputs, "ping"), 25);
    assert_eq!(timestamps(&inputs, "pong"), timestamps(&inputs, "ping"));
}

#[test]
fn an_explicit_trigger_with_a_limit_and_an_end_is_not_spread() {
    let inputs = spec_inputs(
        year_spec(serde_json::json!({
            "trigger": "hz(1, day)",
            "limit": 10,
            "generator": { "type": "constant", "value": 1 }
        })),
        None,
    );
    let stamps = timestamps(&inputs, "ping");

    assert_eq!(stamps.len(), 10);
    assert!(stamps.iter().all(|t| *t < ts("2024-02-01")), "{stamps:?}");
}

#[test]
fn an_untriggered_limit_without_an_end_stays_daily() {
    let inputs: Vec<_> = Simulation::builder()
        .prototype("open", |p| p.start(ts("2024-01-01")).limit(5))
        .effect("ping", |e| {
            e.prototype_key("open").generator(constant().value(1))
        })
        .standalone()
        .unwrap()
        .filter_map(|step| step.unwrap().into_input())
        .collect();
    let stamps = timestamps(&inputs, "ping");

    assert_eq!(stamps.len(), 5);
    assert!(stamps.iter().all(|t| *t < ts("2024-02-01")), "{stamps:?}");
}

#[test]
fn a_window_shorter_than_the_limit_in_milliseconds_is_an_error() {
    let errors = Simulation::builder()
        .effect("ping", |e| {
            e.start(ts("2024-01-01"))
                .end(ts("2024-01-01") + jiff::SignedDuration::from_millis(5))
                .limit(6)
                .generator(constant().value(1))
        })
        .standalone()
        .unwrap_err();

    assert_eq!(errors.len(), 1);
    assert!(
        errors[0].to_string().contains("effects.ping.limit"),
        "{}",
        errors[0]
    );

    let inputs: Vec<_> = Simulation::builder()
        .effect("ping", |e| {
            e.start(ts("2024-01-01"))
                .end(ts("2024-01-01") + jiff::SignedDuration::from_millis(5))
                .limit(5)
                .generator(constant().value(1))
        })
        .standalone()
        .unwrap()
        .filter_map(|step| step.unwrap().into_input())
        .collect();
    assert_eq!(inputs.len(), 5);
}
