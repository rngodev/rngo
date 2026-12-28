use jiff::{SignedDuration, Timestamp};
use rngo::build::*;
use rngo::{Input, Simulation, SimulationBuilder};

fn start() -> Timestamp {
    "2024-01-01T00:00:00Z".parse().unwrap()
}

/// `upstream` spreads `limit` inputs over a few milliseconds, so several share a timestamp.
fn crowded_upstream(limit: u64) -> SimulationBuilder {
    Simulation::builder()
        .now(start() + SignedDuration::from_hours(1))
        .effect("upstream", |e| {
            e.start(start())
                .end(start() + SignedDuration::from_millis(3))
                .limit(limit)
                .generator(constant().value(1))
        })
}

fn run(simulation_builder: SimulationBuilder) -> Vec<Input> {
    simulation_builder
        .standalone()
        .unwrap()
        .map(|step| step.unwrap())
        .filter_map(|step| step.into_input())
        .collect()
}

fn of<'a>(inputs: &'a [Input], effect: &str) -> Vec<&'a Input> {
    inputs.iter().filter(|i| i.effect == effect).collect()
}

/// The id of the upstream input that `input`'s `context` `[trigger, event]` generator saw.
fn trigger_id(input: &Input) -> u64 {
    input.data["id"].as_u64().unwrap()
}

#[test]
fn fires_once_for_each_upstream_input_sharing_a_timestamp() {
    let inputs = run(crowded_upstream(9).effect("downstream", |e| {
        e.trigger_effect("upstream")
            .generator(context().path(["trigger", "event"]))
    }));
    let upstream = of(&inputs, "upstream");
    let downstream = of(&inputs, "downstream");

    assert_eq!(upstream.len(), 9);
    assert!(
        upstream
            .windows(2)
            .any(|w| w[0].timestamp == w[1].timestamp),
        "the upstream inputs should share timestamps"
    );
    assert_eq!(downstream.len(), upstream.len());
    for (up, down) in upstream.iter().zip(&downstream) {
        assert_eq!(trigger_id(down), up.id);
        assert_eq!(down.timestamp, up.timestamp);
    }
}

#[test]
fn fires_once_for_each_input_through_a_chain() {
    let inputs = run(crowded_upstream(7)
        .effect("middle", |e| {
            e.trigger_effect("upstream").generator(constant().value(2))
        })
        .effect("downstream", |e| {
            e.trigger_effect("middle")
                .generator(context().path(["trigger", "event"]))
        }));
    let middle = of(&inputs, "middle");
    let downstream = of(&inputs, "downstream");

    assert_eq!(of(&inputs, "upstream").len(), 7);
    assert_eq!(middle.len(), 7);
    assert_eq!(downstream.len(), 7);
    for (mid, down) in middle.iter().zip(&downstream) {
        assert_eq!(trigger_id(down), mid.id);
        assert_eq!(down.timestamp, mid.timestamp);
    }
}

#[test]
fn fires_for_an_upstream_input_at_the_simulations_start() {
    let inputs = run(Simulation::builder()
        .now(start() + SignedDuration::from_hours(1))
        .start(start())
        .effect("upstream", |e| {
            e.start(start())
                .end(start() + SignedDuration::from_millis(1))
                .limit(1)
                .generator(constant().value(1))
        })
        .effect("downstream", |e| {
            e.trigger_effect("upstream").generator(constant().value(2))
        }));
    let downstream = of(&inputs, "downstream");

    assert_eq!(downstream.len(), 1);
    assert_eq!(downstream[0].timestamp, start());
}

#[test]
fn the_same_seed_gives_the_same_run() {
    let simulation_builder = || {
        crowded_upstream(12)
            .seed(5)
            .effect("downstream", |e| {
                e.trigger_effect("upstream")
                    .generator(context().path(["trigger", "event"]))
            })
            .effect("other", |e| {
                e.trigger_hertz(1000.0)
                    .start(start())
                    .end(start() + SignedDuration::from_millis(5))
                    .generator(number().minimum(0).maximum(100))
            })
    };
    let first = run(simulation_builder());
    let again = run(simulation_builder());

    let summary = |inputs: &[Input]| {
        inputs
            .iter()
            .map(|i| (i.id, i.effect.clone(), i.timestamp, i.data.clone()))
            .collect::<Vec<_>>()
    };
    assert_eq!(summary(&first), summary(&again));
}
