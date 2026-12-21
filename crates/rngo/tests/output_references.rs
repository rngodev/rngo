use jiff::Timestamp;
use rngo::generator::OutputParse;
use rngo::{
    Dialect, Input, InputFilter, Level, LogReader, LogWriter, Metadata, Output, Rng, SimpleLog,
    SqliteLog, Step,
};
use serde_json::{Value, json};
use std::collections::HashSet;
use std::sync::Arc;
use tempfile::TempDir;

/// An hourly `sign_in` effect on an `exec` channel (never run: `run` logs its outputs), plus `action` built from `generator`, for a day.
fn spec(generator: Value) -> rngo::spec::Spec {
    rngo::spec::from_value(json!({
        "seed": 1,
        "start": "2024-01-01",
        "end": "2024-01-02",
        "channels": { "api": { "transport": { "type": "exec" } } },
        "effects": {
            "sign_in": {
                "channel": "api",
                "trigger": "hz(1, hour)",
                "generator": {
                    "type": "object",
                    "properties": { "user": { "type": "string", "pattern": "[a-z]{8}" } }
                }
            },
            "action": { "trigger": "hz(2, hour)", "generator": generator }
        }
    }))
    .unwrap()
}

struct Run {
    actions: Vec<Value>,
    skipped: usize,
}

/// Runs `spec` against `log`, logging each `sign_in` input's outputs from `respond` right after
/// it, as the proxy does.
fn run<L: LogReader + LogWriter + 'static>(
    spec: &rngo::spec::Spec,
    log: Arc<L>,
    respond: impl Fn(&Input) -> Vec<(Level, String)>,
) -> Run {
    let simulation = Dialect::primitive()
        .parse_simulation(spec)
        .unwrap()
        .log_reader(log.clone())
        .build()
        .unwrap();

    let mut run = Run {
        actions: vec![],
        skipped: 0,
    };
    for step in simulation {
        match step.unwrap() {
            Step::Input(input) => {
                let outputs = if input.effect == "sign_in" {
                    respond(&input)
                } else {
                    vec![]
                };
                if input.effect == "action" {
                    run.actions.push(input.data.clone());
                }
                let id = input.id;
                log.push_input(input).unwrap();
                for (level, data) in outputs {
                    log.push_output(Output::new("api", level, data).input_id(id))
                        .unwrap();
                }
            }
            Step::Skipped(skipped) => {
                if skipped.effect == "action" {
                    run.skipped += 1;
                }
                log.push_metadata(Metadata::from(skipped)).unwrap();
            }
            _ => {}
        }
    }
    run
}

/// A line that isn't JSON, then the session for the input's user.
fn session(input: &Input) -> Vec<(Level, String)> {
    let user = input.data["user"].as_str().unwrap();
    vec![
        (Level::Info, "signing in".into()),
        (
            Level::Info,
            json!({ "session": format!("{user}-session") }).to_string(),
        ),
    ]
}

fn sqlite() -> (TempDir, Arc<SqliteLog>) {
    let tmp = TempDir::new().unwrap();
    let log = Arc::new(SqliteLog::in_dir(tmp.path()).unwrap());
    (tmp, log)
}

#[test]
fn returns_the_input_and_its_last_readable_output() {
    let (_tmp, log) = sqlite();
    let run = run(
        &spec(json!({ "type": "reference", "effect": "sign_in", "output": { "parse": "json" } })),
        log.clone(),
        session,
    );

    assert!(!run.actions.is_empty());
    for action in &run.actions {
        let user = action["input"]["user"].as_str().unwrap();
        assert_eq!(
            action["output"],
            json!({ "session": format!("{user}-session") })
        );
    }

    let unparsed = log
        .query("SELECT COUNT(*) FROM metadata WHERE type = 'unparsed_output' AND data ->> 'effect' = 'sign_in' AND output_id IS NOT NULL")
        .unwrap();
    let sign_ins = log
        .query("SELECT COUNT(*) FROM inputs WHERE effect = 'sign_in'")
        .unwrap();
    assert_eq!(unparsed, sign_ins, "one row per sign-in's non-JSON line");
}

#[test]
fn select_picks_first_last_or_all_as_text_by_default() {
    let (_tmp, log) = sqlite();
    let run = run(
        &spec(json!({
            "type": "object",
            "properties": {
                "first": { "type": "reference", "effect": "sign_in", "output": { "select": "first" } },
                "last": { "type": "reference", "effect": "sign_in", "output": {} },
                "all": { "type": "reference", "effect": "sign_in", "output": { "select": "all" } }
            }
        })),
        log,
        |_| vec![(Level::Info, "one".into()), (Level::Info, "two".into())],
    );

    assert!(!run.actions.is_empty());
    for action in &run.actions {
        assert_eq!(action["first"]["output"], "one");
        assert_eq!(action["last"]["output"], "two");
        assert_eq!(action["all"]["output"], json!(["one", "two"]));
    }
}

#[test]
fn inputs_with_only_error_outputs_are_never_sampled() {
    let (_tmp, log) = sqlite();
    let run = run(
        &spec(
            json!({ "type": "reference", "effect": "sign_in", "output": { "select": "all", "parse": "json" } }),
        ),
        log,
        |input| {
            let id = json!({ "id": input.id }).to_string();
            if input.id % 2 == 0 {
                vec![(Level::Error, id.clone()), (Level::Info, id)]
            } else {
                vec![(Level::Error, id)]
            }
        },
    );

    assert!(!run.actions.is_empty());
    for action in &run.actions {
        let outputs = action["output"].as_array().unwrap();
        assert_eq!(outputs.len(), 1, "error outputs are left out: {action}");
        assert_eq!(outputs[0]["id"].as_u64().unwrap() % 2, 0);
    }
}

#[test]
fn skips_while_no_input_has_an_output() {
    let (_tmp, log) = sqlite();
    let run = run(
        &spec(json!({ "type": "reference", "effect": "sign_in", "output": {} })),
        log,
        |_| vec![],
    );

    assert!(run.actions.is_empty());
    assert!(run.skipped > 0);
}

#[test]
fn unique_never_samples_an_input_twice() {
    let (_tmp, log) = sqlite();
    let run = run(
        &spec(json!({
            "type": "reference",
            "effect": "sign_in",
            "cursor": "unique",
            "output": { "parse": "json" }
        })),
        log,
        |input| vec![(Level::Info, json!({ "id": input.id }).to_string())],
    );

    let ids: Vec<u64> = run
        .actions
        .iter()
        .map(|action| action["output"]["id"].as_u64().unwrap())
        .collect();
    assert!(!ids.is_empty());
    assert_eq!(ids.len(), ids.iter().collect::<HashSet<_>>().len());
    assert!(run.skipped > 0, "action runs out of sign-ins to sample");
}

#[test]
fn simple_and_sqlite_logs_sample_the_same_inputs() {
    let spec = spec(json!({
        "type": "reference",
        "effect": "sign_in",
        "output": { "parse": "json" }
    }));
    let (_tmp, sqlite) = sqlite();

    let from_sqlite = run(&spec, sqlite, session).actions;
    let from_simple = run(&spec, Arc::new(SimpleLog::new()), session).actions;

    assert!(!from_sqlite.is_empty());
    assert_eq!(from_sqlite, from_simple);
}

#[test]
fn a_reopened_log_remembers_what_a_unique_cursor_sampled() {
    let tmp = TempDir::new().unwrap();
    let mut rng = Rng::from_seed("reopen");
    let draw = |log: &SqliteLog, rng: &mut Rng| {
        log.unique_for_effect(
            "a",
            &InputFilter::new().output(OutputParse::Json),
            "cursor",
            rng,
        )
        .map(|input| input.id)
    };

    let first = {
        let log = SqliteLog::in_dir(tmp.path()).unwrap();
        for id in 1..=4 {
            log.push_input(Input::new(id, "a", Timestamp::now(), json!(id)))
                .unwrap();
            log.push_output(Output::new("api", Level::Info, "{}").input_id(id))
                .unwrap();
        }
        vec![draw(&log, &mut rng).unwrap(), draw(&log, &mut rng).unwrap()]
    };

    let log = SqliteLog::in_dir(tmp.path()).unwrap();
    let rest = [draw(&log, &mut rng).unwrap(), draw(&log, &mut rng).unwrap()];
    assert_eq!(draw(&log, &mut rng), None);

    let all: HashSet<u64> = first.into_iter().chain(rest).collect();
    assert_eq!(all, HashSet::from([1, 2, 3, 4]));
}

fn parse_errors(spec: Value) -> Vec<(String, String)> {
    let spec = rngo::spec::from_value(spec).unwrap();
    match Dialect::primitive().parse_simulation(&spec) {
        Ok(_) => vec![],
        Err(errors) => errors
            .iter()
            .map(|e| (e.path().join("."), e.message()))
            .collect(),
    }
}

fn checked(sign_in_channel: Value, action_generator: Value) -> Vec<(String, String)> {
    checked_with(sign_in_channel, action_generator, json!({}))
}

fn checked_with(
    sign_in_channel: Value,
    action_generator: Value,
    generators: Value,
) -> Vec<(String, String)> {
    parse_errors(json!({
        "prototypes": { "api": { "channel": "api" } },
        "channels": {
            "api": { "transport": { "type": "exec" } },
            "print": { "transport": { "type": "stdout" } },
            "tail": { "transport": { "type": "stream", "command": "tail -f log" } }
        },
        "generators": generators,
        "effects": {
            "sign_in": {
                "channel": sign_in_channel,
                "generator": { "type": "constant", "value": 1 }
            },
            "via_prototype": {
                "prototype": "api",
                "generator": { "type": "constant", "value": 1 }
            },
            "action": { "generator": action_generator }
        }
    }))
}

#[test]
fn output_references_need_a_channel_that_ties_outputs_to_inputs() {
    let reference = json!({ "type": "reference", "effect": "sign_in", "output": {} });

    assert_eq!(checked(json!("api"), reference.clone()), vec![]);

    for channel in ["print", "tail"] {
        let errors = checked(json!(channel), reference.clone());
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert_eq!(errors[0].0, "effects.action.generator.output");
        assert!(
            errors[0].1.contains(&format!("channel \"{channel}\"")),
            "{errors:?}"
        );
    }

    let errors = checked(Value::Null, reference);
    assert_eq!(errors.len(), 1, "{errors:?}");
    assert!(errors[0].1.contains("has no channel"), "{errors:?}");
}

#[test]
fn output_references_are_checked_through_prototypes_and_custom_types() {
    assert_eq!(
        checked(
            json!("api"),
            json!({ "type": "reference", "effect": "via_prototype", "output": {} })
        ),
        vec![]
    );

    let errors = checked_with(
        json!("print"),
        json!({ "type": "session" }),
        json!({
            "session": { "generator": { "type": "reference", "effect": "sign_in", "output": {} } }
        }),
    );
    assert_eq!(errors.len(), 1, "{errors:?}");
    assert_eq!(errors[0].0, "generators.session.generator.output");

    assert_eq!(
        checked(
            json!("print"),
            json!({ "type": "reference", "effect": "sign_in" })
        ),
        vec![],
        "references without output aren't checked"
    );
}

#[test]
fn output_rejects_unknown_values_and_fields() {
    let errors = checked(
        json!("api"),
        json!({
            "type": "reference",
            "effect": "sign_in",
            "output": { "select": "middle", "parse": "xml", "pick": "last" }
        }),
    );
    let paths: HashSet<_> = errors.iter().map(|(path, _)| path.as_str()).collect();
    assert_eq!(
        paths,
        HashSet::from([
            "effects.action.generator.output.select",
            "effects.action.generator.output.parse",
            "effects.action.generator.output.pick",
        ])
    );

    let errors = checked(
        json!("api"),
        json!({ "type": "reference", "effect": "sign_in", "output": "json" }),
    );
    assert_eq!(errors.len(), 1, "{errors:?}");
    assert_eq!(errors[0].0, "effects.action.generator.output");
}

#[test]
fn a_reopened_log_notes_each_unreadable_output_once() {
    let tmp = TempDir::new().unwrap();
    let mut rng = Rng::from_seed("reopen");
    let count = |log: &SqliteLog| {
        log.query("SELECT COUNT(*) FROM metadata WHERE type = 'unparsed_output'")
            .unwrap()
    };

    {
        let log = SqliteLog::in_dir(tmp.path()).unwrap();
        log.push_input(Input::new(1, "a", Timestamp::now(), json!(1)))
            .unwrap();
        log.push_output(Output::new("api", Level::Info, "not json").input_id(1))
            .unwrap();
        assert!(
            log.random_for_effect("a", &InputFilter::new().output(OutputParse::Json), &mut rng)
                .is_none()
        );
        assert_eq!(count(&log), json!(1));
    }

    let log = SqliteLog::in_dir(tmp.path()).unwrap();
    assert!(
        log.random_for_effect("a", &InputFilter::new().output(OutputParse::Json), &mut rng)
            .is_none()
    );
    assert_eq!(count(&log), json!(1));
}
