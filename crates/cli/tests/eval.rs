// Some tests rely on POSIX shell features and are unix-only, leaving their helpers unused on Windows.
#![cfg_attr(windows, allow(dead_code))]

use jiff::Timestamp;
use rngo::{LogWriter, Metadata, SqliteLog, StopHandle};
use rngo_cli::eval::{EvalOptions, Seed, eval, parse_now};
use rngo_cli::report::format_error;
use serde_json::json;
use std::fs;
use std::path::{Path, PathBuf};
use tempfile::TempDir;

/// A shell command appending its stdin to `path`.
fn append_stdin_to(path: &Path) -> String {
    if cfg!(windows) {
        format!("findstr \"^\" >> \"{}\"", path.display())
    } else {
        format!("cat >> {}", path.display())
    }
}

/// A shell command appending `text` plus a newline to `path`. The parentheses keep `cmd` from
/// treating a trailing digit as a file descriptor, and from writing a space before the `>>`.
fn echo_to(text: &str, path: &Path) -> String {
    format!("(echo {text})>> {}", path.display())
}

/// A shell command printing the lines `one` and `two`.
fn two_lines_command() -> &'static str {
    if cfg!(windows) {
        "(echo one& echo two)"
    } else {
        "printf 'one\\ntwo\\n'"
    }
}

/// A shell command copying its stdin to its stdout.
fn stdin_passthrough() -> &'static str {
    if cfg!(windows) {
        "findstr \"^\""
    } else {
        "cat"
    }
}

fn write_yaml(path: impl AsRef<Path>, value: &serde_json::Value) {
    fs::write(path, serde_yaml::to_string(value).unwrap()).unwrap();
}

fn signal_outcome(base: &Path, key: &str) -> (serde_json::Value, bool) {
    let connection = rusqlite::Connection::open(base.join(".rngo/evals/last/log.sqlite")).unwrap();
    let mut statement = connection
        .prepare("SELECT data FROM metadata WHERE type = 'signal'")
        .unwrap();
    let outcome = statement
        .query_map([], |row| row.get::<_, String>(0))
        .unwrap()
        .map(|data| serde_json::from_str::<serde_json::Value>(&data.unwrap()).unwrap())
        .find(|outcome| outcome["key"] == key)
        .unwrap_or_else(|| panic!("no signal metadata found for key {key}"));

    let passed = outcome["eval"]["passed"].as_bool().unwrap_or(false);
    (outcome["value"].clone(), passed)
}

fn write_stdout_fixture(base: &Path, marker: &Path) {
    fs::create_dir_all(base.join(".rngo/effects")).unwrap();
    fs::create_dir_all(base.join(".rngo/channels")).unwrap();

    write_yaml(
        base.join(".rngo/spec.yml"),
        &json!({ "seed": 1, "start": "2024-01-01", "end": "2024-01-04" }),
    );
    write_yaml(
        base.join(".rngo/effects/ping.yml"),
        &json!({
            "channel": "logger",
            "trigger": "hz(1, day)",
            "generator": { "type": "constant", "value": "x" }
        }),
    );
    write_yaml(
        base.join(".rngo/channels/logger.yml"),
        &json!({
            "transport": { "type": "exec" },
            "format": { "type": "template", "template": format!("touch {}", marker.display()) }
        }),
    );
    write_yaml(
        base.join(".rngo/channels/tail.yml"),
        &json!({ "transport": { "type": "stream", "command": format!("touch {}; cat", marker.display()) } }),
    );
}

#[test]
fn stdout_prints_instead_of_running_channels_and_records_the_rewritten_spec() {
    let tmp = TempDir::new().unwrap();
    let base = tmp.path();
    let marker = base.join("ran");
    write_stdout_fixture(base, &marker);

    eval(
        Some(base),
        EvalOptions {
            stdout: true,
            ..Default::default()
        },
    )
    .unwrap();

    assert!(
        !marker.exists(),
        "no channel should have run under --stdout"
    );

    let read = |name: &str| -> serde_json::Value {
        serde_json::from_str(&fs::read_to_string(base.join(".rngo/evals/last").join(name)).unwrap())
            .unwrap()
    };
    assert_eq!(
        read("spec.json")["channels"]["logger"]["transport"]["type"],
        "exec"
    );
    let rewritten = read("spec.rewritten.json");
    assert_eq!(
        rewritten["channels"]["logger"]["transport"]["type"],
        "stdout"
    );
    assert_eq!(
        rewritten["channels"]["logger"]["format"]["type"],
        "template"
    );
    assert_eq!(
        rewritten["channels"]["tail"],
        json!({ "transport": { "type": "stdout" } })
    );
}

#[test]
fn no_rewritten_spec_is_recorded_without_stdout() {
    let tmp = TempDir::new().unwrap();
    let base = tmp.path();
    write_stdout_fixture(base, &base.join("ran"));

    eval(Some(base), EvalOptions::default()).unwrap();

    assert!(base.join(".rngo/evals/last/spec.json").exists());
    assert!(!base.join(".rngo/evals/last/spec.rewritten.json").exists());
}

#[test]
fn exec_channel_runs_command_per_event() {
    let tmp = TempDir::new().unwrap();
    let base = tmp.path();
    let output = base.join("exec_output.txt");

    fs::create_dir_all(base.join(".rngo/effects")).unwrap();
    fs::create_dir_all(base.join(".rngo/channels")).unwrap();

    write_yaml(
        base.join(".rngo/spec.yml"),
        &json!({
            "seed": 1,
            "start": "2024-01-01",
            "end": "2024-01-04"
        }),
    );

    write_yaml(
        base.join(".rngo/effects/ping.yml"),
        &json!({
            "channel": "logger",
            "trigger": "hz(1, day)",
            "generator": {
                "type": "object",
                "properties": {
                    "id": { "type": "number", "minimum": 1, "scale": 0, "step": 1 }
                }
            }
        }),
    );

    let command = echo_to("{{data.id}}", &output);
    write_yaml(
        base.join(".rngo/channels/logger.yml"),
        &json!({
            "format": { "type": "template", "template": command },
            "transport": { "type": "exec" }
        }),
    );

    eval(Some(base), EvalOptions::default()).unwrap();

    let content = fs::read_to_string(&output).unwrap();
    assert!(
        content.lines().count() > 0,
        "exec command should have run once per event"
    );
}

#[test]
fn exec_channel_runs_string_data_without_a_format() {
    let tmp = TempDir::new().unwrap();
    let base = tmp.path();
    let output = base.join("exec_output.txt");

    fs::create_dir_all(base.join(".rngo/effects")).unwrap();
    fs::create_dir_all(base.join(".rngo/channels")).unwrap();

    write_yaml(
        base.join(".rngo/spec.yml"),
        &json!({
            "seed": 1,
            "start": "2024-01-01",
            "end": "2024-01-04"
        }),
    );

    let command = echo_to("hi", &output);
    write_yaml(
        base.join(".rngo/effects/ping.yml"),
        &json!({
            "channel": "logger",
            "trigger": "hz(1, day)",
            "generator": { "type": "constant", "value": command }
        }),
    );

    write_yaml(
        base.join(".rngo/channels/logger.yml"),
        &json!({ "transport": { "type": "exec" } }),
    );

    eval(Some(base), EvalOptions::default()).unwrap();

    let content = fs::read_to_string(&output).unwrap();
    assert!(content.lines().all(|line| line == "hi"));
    assert!(content.lines().count() > 0);
}

/// The inputs of the eval last run in `base`, and how many pairs of its commands overlapped.
#[cfg(unix)]
fn inputs_and_overlaps(base: &Path) -> (Vec<(String, String)>, i64) {
    let log = rusqlite::Connection::open(base.join(".rngo/evals/last/log.sqlite")).unwrap();
    let inputs = log
        .prepare("SELECT effect, data FROM view_inputs ORDER BY id")
        .unwrap()
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    let overlaps = log
        .query_row(
            "SELECT count(*) FROM execs a JOIN execs b
            ON a.input_id < b.input_id AND a.started_at < b.ended_at AND b.started_at < a.ended_at",
            [],
            |row| row.get(0),
        )
        .unwrap();
    (inputs, overlaps)
}

#[test]
#[cfg(unix)]
fn a_scenario_can_run_exec_commands_at_once_without_changing_the_inputs() {
    let tmp = TempDir::new().unwrap();
    let base = tmp.path();
    fs::create_dir_all(base.join(".rngo")).unwrap();
    write_yaml(
        base.join(".rngo/spec.yml"),
        &json!({
            "seed": 1,
            "start": "2024-01-01",
            "end": "2024-01-02",
            "channels": {
                "api": {
                    "transport": { "type": "exec" },
                    "format": { "type": "template", "template": "sleep 0.0{{data.wait}}; echo {{data.user}}" }
                }
            },
            "effects": {
                "sign_in": {
                    "channel": "api",
                    "trigger": "hz(1, hour)",
                    "generator": { "type": "object", "properties": {
                        "user": { "type": "string", "pattern": "[a-z]{8}" },
                        "wait": { "type": "number", "minimum": 1, "maximum": 5, "scale": 0 }
                    } }
                },
                "visit": {
                    "channel": "api",
                    "trigger": "hz(2, hour)",
                    "generator": { "type": "object", "properties": {
                        "user": {
                            "type": "function",
                            "expression": "session.output",
                            "variables": { "session": { "type": "reference", "effect": "sign_in", "output": {} } }
                        },
                        "wait": { "type": "constant", "value": 5 }
                    } }
                }
            },
            "scenarios": {
                "busy": { "type": "merge", "value": { "channels": { "api": { "transport": { "concurrency": 8 } } } } }
            }
        }),
    );

    assert!(eval(Some(base), EvalOptions::default()).unwrap());
    let (expected, overlaps) = inputs_and_overlaps(base);
    assert!(expected.len() > 40);
    assert_eq!(overlaps, 0);

    let options = EvalOptions {
        scenarios: vec!["busy".into()],
        ..Default::default()
    };
    assert!(eval(Some(base), options).unwrap());
    let (inputs, overlaps) = inputs_and_overlaps(base);
    assert_eq!(inputs, expected);
    assert!(overlaps > 10, "{overlaps} overlapped");
}

#[test]
fn exec_channel_records_output_when_command_fails() {
    let tmp = TempDir::new().unwrap();
    let base = tmp.path();

    fs::create_dir_all(base.join(".rngo/effects")).unwrap();
    fs::create_dir_all(base.join(".rngo/channels")).unwrap();
    fs::create_dir_all(base.join(".rngo/signals")).unwrap();

    write_yaml(
        base.join(".rngo/spec.yml"),
        &json!({
            "seed": 1,
            "start": "2024-01-01",
            "end": "2024-01-04"
        }),
    );

    write_yaml(
        base.join(".rngo/signals/has-failure-output.yml"),
        &json!({
            "type": "sql",
            "query": "SELECT COUNT(*) FROM outputs WHERE data LIKE 'command exited with%'",
            "expect": "result >= 1"
        }),
    );

    write_yaml(
        base.join(".rngo/effects/ping.yml"),
        &json!({
            "channel": "logger",
            "trigger": "hz(1, day)",
            "generator": {
                "type": "object",
                "properties": {
                    "id": { "type": "number", "minimum": 1, "scale": 0, "step": 1 }
                }
            }
        }),
    );

    write_yaml(
        base.join(".rngo/channels/logger.yml"),
        &json!({
            "format": { "type": "template", "template": "exit 1" },
            "transport": { "type": "exec" }
        }),
    );

    eval(Some(base), EvalOptions::default()).unwrap();

    let (_, passed) = signal_outcome(base, "has-failure-output");
    assert!(passed);
}

#[test]
fn stream_channel_does_not_drop_trailing_output() {
    let tmp = TempDir::new().unwrap();
    let base = tmp.path();

    fs::create_dir_all(base.join(".rngo/effects")).unwrap();
    fs::create_dir_all(base.join(".rngo/channels")).unwrap();
    fs::create_dir_all(base.join(".rngo/signals")).unwrap();

    write_yaml(
        base.join(".rngo/spec.yml"),
        &json!({
            "seed": 1,
            "start": "2024-01-01",
            "end": "2024-01-04"
        }),
    );

    // Every event fed to `cat` is echoed straight back out over stdout, so the number of
    // outputs recorded should match the number of effects exactly - including the one
    // produced by the very last event, which arrives only after the subprocess is closed.
    write_yaml(
        base.join(".rngo/signals/matches-effect-count.yml"),
        &json!({
            "type": "sql",
            "query": "SELECT (SELECT COUNT(*) FROM inputs) - (SELECT COUNT(*) FROM outputs)",
            "expect": "result == 0"
        }),
    );

    write_yaml(
        base.join(".rngo/effects/ping.yml"),
        &json!({
            "channel": "logger",
            "trigger": "hz(1, day)",
            "generator": {
                "type": "object",
                "properties": {
                    "id": { "type": "number", "minimum": 1, "scale": 0, "step": 1 }
                }
            }
        }),
    );

    write_yaml(
        base.join(".rngo/channels/logger.yml"),
        &json!({
            "format": {},
            "transport": { "type": "stream", "command": stdin_passthrough() }
        }),
    );

    eval(Some(base), EvalOptions::default()).unwrap();

    let (value, passed) = signal_outcome(base, "matches-effect-count");
    assert!(
        passed,
        "expected output count to match effect count, got {value}"
    );
}

#[test]
fn stream_channel_pipes_events_to_subprocess() {
    let tmp = TempDir::new().unwrap();
    let base = tmp.path();
    let output = base.join("stream_output.txt");

    fs::create_dir_all(base.join(".rngo/effects")).unwrap();
    fs::create_dir_all(base.join(".rngo/channels")).unwrap();

    write_yaml(
        base.join(".rngo/spec.yml"),
        &json!({
            "seed": 1,
            "start": "2024-01-01",
            "end": "2024-01-04"
        }),
    );

    write_yaml(
        base.join(".rngo/effects/ping.yml"),
        &json!({
            "channel": "logger",
            "trigger": "hz(1, day)",
            "generator": {
                "type": "object",
                "properties": {
                    "id": { "type": "number", "minimum": 1, "scale": 0, "step": 1 }
                }
            }
        }),
    );

    let command = append_stdin_to(&output);
    write_yaml(
        base.join(".rngo/channels/logger.yml"),
        &json!({
            "format": {},
            "transport": { "type": "stream", "command": command }
        }),
    );

    eval(Some(base), EvalOptions::default()).unwrap();

    let content = fs::read_to_string(&output).unwrap();
    assert!(
        content.lines().count() > 0,
        "stream subprocess should have received events"
    );
}

#[test]
fn template_format_is_written_to_a_stream_channel() {
    let tmp = TempDir::new().unwrap();
    let base = tmp.path();
    let output = base.join("template_output.txt");

    fs::create_dir_all(base.join(".rngo/effects")).unwrap();
    fs::create_dir_all(base.join(".rngo/channels")).unwrap();

    write_yaml(
        base.join(".rngo/spec.yml"),
        &json!({
            "seed": 1,
            "start": "2024-01-01",
            "end": "2024-01-04"
        }),
    );

    write_yaml(
        base.join(".rngo/effects/ping.yml"),
        &json!({
            "channel": "logger",
            "trigger": "hz(1, day)",
            "generator": {
                "type": "object",
                "properties": { "tag": { "type": "constant", "value": "<a&b>" } }
            }
        }),
    );

    let command = append_stdin_to(&output);
    write_yaml(
        base.join(".rngo/channels/logger.yml"),
        &json!({
            "format": { "type": "template", "template": "{{effect.key}} {{data.tag}} {{json data}}" },
            "transport": { "type": "stream", "command": command }
        }),
    );

    eval(Some(base), EvalOptions::default()).unwrap();

    let content = fs::read_to_string(&output).unwrap();
    let first = content
        .lines()
        .next()
        .expect("stream should receive events");
    assert_eq!(first, r#"ping <a&b> {"tag":"<a&b>"}"#);
}

#[test]
fn sql_format_uses_table_from_effect_metadata() {
    let tmp = TempDir::new().unwrap();
    let base = tmp.path();
    let output = base.join("sql_output.txt");

    fs::create_dir_all(base.join(".rngo/effects")).unwrap();
    fs::create_dir_all(base.join(".rngo/channels")).unwrap();

    write_yaml(
        base.join(".rngo/spec.yml"),
        &json!({
            "seed": 1,
            "start": "2024-01-01",
            "end": "2024-01-02"
        }),
    );

    write_yaml(
        base.join(".rngo/effects/ping.yml"),
        &json!({
            "channel": "db",
            "metadata": { "table": "accounts" },
            "trigger": "hz(1, hour)",
            "generator": {
                "type": "object",
                "properties": {
                    "id": { "type": "number", "minimum": 1, "scale": 0, "step": 1 }
                }
            }
        }),
    );

    let command = append_stdin_to(&output);
    write_yaml(
        base.join(".rngo/channels/db.yml"),
        &json!({
            "format": { "type": "sql" },
            "transport": { "type": "stream", "command": command }
        }),
    );

    eval(Some(base), EvalOptions::default()).unwrap();

    let content = fs::read_to_string(&output).unwrap();
    assert!(
        content.lines().count() > 0,
        "expected at least one formatted line"
    );
    for line in content.lines() {
        assert!(
            line.starts_with("INSERT INTO accounts ("),
            "expected sql format using metadata table, got: {line}"
        );
    }
}

fn ping_spec(command: &str) -> serde_json::Value {
    json!({
        "seed": 1,
        "start": "2024-01-01",
        "end": "2024-01-04",
        "channels": {
            "logger": { "format": {}, "transport": { "type": "stream", "command": command } }
        },
        "effects": {
            "ping": {
                "channel": "logger",
                "trigger": "hz(1, day)",
                "generator": {
                    "type": "object",
                    "properties": {
                        "id": { "type": "number", "minimum": 1, "scale": 0, "step": 1 }
                    }
                }
            }
        }
    })
}

struct RestoreCwd(std::path::PathBuf);

impl Drop for RestoreCwd {
    fn drop(&mut self) {
        std::env::set_current_dir(&self.0).unwrap();
    }
}

fn lines(path: &Path) -> usize {
    fs::read_to_string(path).unwrap().lines().count()
}

#[test]
fn path_to_file_uses_only_that_file() {
    let tmp = TempDir::new().unwrap();
    let base = tmp.path();
    let output = base.join("file_output.txt");

    fs::create_dir_all(base.join(".rngo/effects")).unwrap();
    fs::write(base.join(".rngo/spec.yml"), "not: [valid").unwrap();
    fs::write(base.join(".rngo/effects/other.yml"), "not: [valid").unwrap();

    let command = append_stdin_to(&output);
    let spec_path = base.join("external_spec.yml");
    write_yaml(&spec_path, &ping_spec(&command));

    let _restore = RestoreCwd(std::env::current_dir().unwrap());
    std::env::set_current_dir(base).unwrap();
    eval(Some(&spec_path), EvalOptions::default()).unwrap();

    assert!(lines(&output) > 0);
    assert!(base.join(".rngo/evals/last/log.sqlite").exists());
}

#[test]
fn path_to_rngo_dir_merges_its_files() {
    let tmp = TempDir::new().unwrap();
    let base = tmp.path();
    let output = base.join("rngo_dir_output.txt");

    let rngo_dir = base.join("project/.rngo");
    fs::create_dir_all(rngo_dir.join("effects")).unwrap();
    fs::create_dir_all(rngo_dir.join("channels")).unwrap();
    let mut spec = ping_spec("unused");
    let effect = spec["effects"]["ping"].take();
    write_yaml(rngo_dir.join("effects/ping.yml"), &effect);
    let mut channel = spec["channels"]["logger"].take();
    channel["transport"]["command"] = json!(append_stdin_to(&output));
    write_yaml(rngo_dir.join("channels/logger.yml"), &channel);
    write_yaml(
        rngo_dir.join("spec.yml"),
        &json!({ "seed": 1, "start": "2024-01-01", "end": "2024-01-04" }),
    );

    eval(Some(&rngo_dir), EvalOptions::default()).unwrap();

    assert!(lines(&output) > 0);
    assert!(rngo_dir.join("evals/last/log.sqlite").exists());
}

#[test]
fn unknown_field_in_an_effect_file_is_reported_at_its_path() {
    let tmp = TempDir::new().unwrap();
    let rngo_dir = tmp.path().join(".rngo");
    fs::create_dir_all(rngo_dir.join("effects")).unwrap();
    let mut effect = ping_spec("unused")["effects"]["ping"].take();
    effect["limt"] = json!(10);
    write_yaml(rngo_dir.join("effects/ping.yml"), &effect);
    write_yaml(rngo_dir.join("spec.yml"), &json!({ "seed": 1 }));

    let options = EvalOptions {
        dry_run: true,
        ..EvalOptions::default()
    };
    let error = eval(Some(&rngo_dir), options).unwrap_err();

    let message = error.to_string();
    assert!(message.contains("`effects.ping.limt`"), "{message}");
    assert!(!rngo_dir.join("evals").exists());
}

#[test]
fn path_to_project_dir_uses_the_rngo_dir_inside() {
    let tmp = TempDir::new().unwrap();
    let base = tmp.path();
    let output = base.join("project_output.txt");

    fs::create_dir_all(base.join(".rngo")).unwrap();
    let command = append_stdin_to(&output);
    write_yaml(base.join(".rngo/spec.yml"), &ping_spec(&command));

    eval(Some(base), EvalOptions::default()).unwrap();

    assert!(lines(&output) > 0);
    assert!(base.join(".rngo/evals/last/log.sqlite").exists());
}

#[test]
fn a_last_link_that_cant_be_replaced_doesnt_stop_the_run() {
    let tmp = TempDir::new().unwrap();
    let base = tmp.path();
    let output = base.join("output.txt");

    let last = base.join(".rngo/evals/last");
    fs::create_dir_all(&last).unwrap();
    fs::write(last.join("keep.txt"), "kept").unwrap();
    write_yaml(
        base.join(".rngo/spec.yml"),
        &ping_spec(&append_stdin_to(&output)),
    );

    assert!(eval(Some(base), EvalOptions::default()).unwrap());

    assert!(lines(&output) > 0);
    assert_eq!(fs::read_to_string(last.join("keep.txt")).unwrap(), "kept");
    let runs: Vec<_> = fs::read_dir(base.join(".rngo/evals"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path != &last)
        .collect();
    assert_eq!(runs.len(), 1);
    assert!(runs[0].join("log.sqlite").exists());
}

#[test]
fn path_to_dir_without_rngo_dir_is_an_error() {
    let tmp = TempDir::new().unwrap();

    let error = eval(Some(tmp.path()), EvalOptions::default()).unwrap_err();

    let message = error.to_string();
    assert!(message.contains(&tmp.path().display().to_string()));
    assert!(message.contains("no .rngo directory"));
}

#[test]
fn path_that_does_not_exist_is_an_error() {
    let tmp = TempDir::new().unwrap();
    let missing = tmp.path().join("missing.yml");

    let error = eval(Some(&missing), EvalOptions::default()).unwrap_err();

    assert!(error.to_string().contains(&missing.display().to_string()));
}

#[test]
fn generators_dir_yml_files_are_referenceable_by_type_name() {
    let tmp = TempDir::new().unwrap();
    let base = tmp.path();
    let output = base.join("generators_output.txt");

    fs::create_dir_all(base.join(".rngo/effects")).unwrap();
    fs::create_dir_all(base.join(".rngo/channels")).unwrap();
    fs::create_dir_all(base.join(".rngo/generators")).unwrap();

    write_yaml(
        base.join(".rngo/spec.yml"),
        &json!({
            "seed": 1,
            "start": "2024-01-01",
            "end": "2024-01-02"
        }),
    );

    write_yaml(
        base.join(".rngo/generators/title.yml"),
        &json!({
            "generator": {
                "type": "select",
                "options": [
                    { "generator": { "type": "constant", "value": "Mr." } },
                    { "generator": { "type": "constant", "value": "Mrs." } },
                    { "generator": { "type": "constant", "value": "Dr." } }
                ]
            }
        }),
    );

    write_yaml(
        base.join(".rngo/effects/ping.yml"),
        &json!({
            "channel": "logger",
            "trigger": "hz(1, hour)",
            "generator": {
                "type": "object",
                "properties": {
                    "title": { "type": "title" }
                }
            }
        }),
    );

    let command = append_stdin_to(&output);
    write_yaml(
        base.join(".rngo/channels/logger.yml"),
        &json!({
            "format": {},
            "transport": { "type": "stream", "command": command }
        }),
    );

    eval(Some(base), EvalOptions::default()).unwrap();

    let content = fs::read_to_string(&output).unwrap();
    let lines: Vec<_> = content.lines().collect();
    assert!(!lines.is_empty(), "expected at least one emitted event");
    for line in lines {
        let value: serde_json::Value = serde_json::from_str(line).unwrap();
        let title = value["title"].as_str().unwrap();
        assert!(
            ["Mr.", "Mrs.", "Dr."].contains(&title),
            "unexpected title {title:?}"
        );
    }
}

#[test]
fn signals_are_evaluated_and_written_to_eval_dir() {
    let tmp = TempDir::new().unwrap();
    let base = tmp.path();

    fs::create_dir_all(base.join(".rngo/effects")).unwrap();

    write_yaml(
        base.join(".rngo/spec.yml"),
        &json!({
            "seed": 1,
            "start": "2024-01-01",
            "end": "2024-01-04",
            "signals": {
                "hasEvents": {
                    "type": "sql",
                    "query": "SELECT COUNT(*) FROM inputs",
                    "expect": "result >= 1"
                },
                "tooMany": {
                    "type": "sql",
                    "query": "SELECT COUNT(*) FROM inputs",
                    "expect": "result > 1000"
                }
            }
        }),
    );

    write_yaml(
        base.join(".rngo/effects/ping.yml"),
        &json!({
            "trigger": "hz(1, day)",
            "generator": {
                "type": "object",
                "properties": {
                    "id": { "type": "number", "minimum": 1, "scale": 0, "step": 1 }
                }
            }
        }),
    );

    eval(Some(base), EvalOptions::default()).unwrap();

    let (has_events_value, has_events_passed) = signal_outcome(base, "hasEvents");
    assert!(has_events_passed);
    assert!(has_events_value.as_i64().unwrap() >= 1);

    let (_, too_many_passed) = signal_outcome(base, "tooMany");
    assert!(!too_many_passed);
}

#[test]
fn signals_dir_yml_files_are_merged_into_spec() {
    let tmp = TempDir::new().unwrap();
    let base = tmp.path();

    fs::create_dir_all(base.join(".rngo/effects")).unwrap();
    fs::create_dir_all(base.join(".rngo/signals")).unwrap();

    write_yaml(
        base.join(".rngo/spec.yml"),
        &json!({
            "seed": 1,
            "start": "2024-01-01",
            "end": "2024-01-04"
        }),
    );

    write_yaml(
        base.join(".rngo/signals/has-events.yml"),
        &json!({
            "type": "sql",
            "query": "SELECT COUNT(*) FROM inputs",
            "expect": "result >= 1"
        }),
    );

    write_yaml(
        base.join(".rngo/effects/ping.yml"),
        &json!({
            "trigger": "hz(1, day)",
            "generator": {
                "type": "object",
                "properties": {
                    "id": { "type": "number", "minimum": 1, "scale": 0, "step": 1 }
                }
            }
        }),
    );

    eval(Some(base), EvalOptions::default()).unwrap();

    let (_, passed) = signal_outcome(base, "has-events");
    assert!(passed);
}

#[test]
fn run_returns_false_when_a_signal_fails() {
    let tmp = TempDir::new().unwrap();
    let base = tmp.path();

    fs::create_dir_all(base.join(".rngo/effects")).unwrap();

    write_yaml(
        base.join(".rngo/spec.yml"),
        &json!({
            "seed": 1,
            "start": "2024-01-01",
            "end": "2024-01-04",
            "signals": {
                "tooMany": {
                    "type": "sql",
                    "query": "SELECT COUNT(*) FROM inputs",
                    "expect": "result > 1000"
                }
            }
        }),
    );

    write_yaml(
        base.join(".rngo/effects/ping.yml"),
        &json!({
            "trigger": "hz(1, day)",
            "generator": {
                "type": "object",
                "properties": {
                    "id": { "type": "number", "minimum": 1, "scale": 0, "step": 1 }
                }
            }
        }),
    );

    let passed = eval(Some(base), EvalOptions::default()).unwrap();
    assert!(!passed, "eval should fail when a signal's expect fails");
    assert_eq!(logged_outcome(base), ("failed".into(), None));
}

#[test]
fn run_returns_false_when_a_signal_errors() {
    let tmp = TempDir::new().unwrap();
    let base = tmp.path();

    fs::create_dir_all(base.join(".rngo/effects")).unwrap();

    write_yaml(
        base.join(".rngo/spec.yml"),
        &json!({
            "seed": 1,
            "start": "2024-01-01",
            "end": "2024-01-04",
            "signals": {
                "notABool": {
                    "type": "sql",
                    "query": "SELECT COUNT(*) FROM inputs",
                    // `expect` compiles fine but evaluates to a number, not a bool, so this
                    // signal errors at evaluation time rather than failing an assertion.
                    "expect": "result"
                }
            }
        }),
    );

    write_yaml(
        base.join(".rngo/effects/ping.yml"),
        &json!({
            "trigger": "hz(1, day)",
            "generator": {
                "type": "object",
                "properties": {
                    "id": { "type": "number", "minimum": 1, "scale": 0, "step": 1 }
                }
            }
        }),
    );

    let passed = eval(Some(base), EvalOptions::default()).unwrap();
    assert!(!passed, "eval should fail when a signal errors");
}

#[test]
fn channel_with_no_effects_is_an_output_source() {
    let tmp = TempDir::new().unwrap();
    let base = tmp.path();

    fs::create_dir_all(base.join(".rngo/effects")).unwrap();
    fs::create_dir_all(base.join(".rngo/channels")).unwrap();
    fs::create_dir_all(base.join(".rngo/signals")).unwrap();

    write_yaml(
        base.join(".rngo/spec.yml"),
        &json!({
            "seed": 1,
            "start": "2024-01-01",
            "end": "2024-01-04"
        }),
    );

    write_yaml(
        base.join(".rngo/effects/ping.yml"),
        &json!({
            "trigger": "hz(1, day)",
            "generator": {
                "type": "object",
                "properties": {
                    "id": { "type": "number", "minimum": 1, "scale": 0, "step": 1 }
                }
            }
        }),
    );

    // No effect sets `channel: tail`, so this channel is a pure output source: its subprocess
    // still runs for the duration of the simulation and its output becomes outputs.
    write_yaml(
        base.join(".rngo/channels/tail.yml"),
        &json!({
            "transport": { "type": "stream", "command": two_lines_command() }
        }),
    );

    write_yaml(
        base.join(".rngo/signals/tail-outputs.yml"),
        &json!({
            "type": "sql",
            "query": "SELECT COUNT(*) FROM view_outputs WHERE input_id IS NULL AND channel = 'tail'",
            "expect": "result == 2"
        }),
    );

    eval(Some(base), EvalOptions::default()).unwrap();

    let (value, passed) = signal_outcome(base, "tail-outputs");
    assert!(
        passed,
        "expected 2 outputs from the effect-less channel, got {value}"
    );
}

#[test]
fn dry_run_does_not_persist_or_run_channels() {
    let tmp = TempDir::new().unwrap();
    let base = tmp.path();
    let output = base.join("dry_run_output.txt");

    fs::create_dir_all(base.join(".rngo/effects")).unwrap();
    fs::create_dir_all(base.join(".rngo/channels")).unwrap();

    write_yaml(
        base.join(".rngo/spec.yml"),
        &json!({
            "seed": 1,
            "start": "2024-01-01",
            "end": "2024-01-04"
        }),
    );

    write_yaml(
        base.join(".rngo/effects/ping.yml"),
        &json!({
            "channel": "logger",
            "trigger": "hz(1, day)",
            "generator": {
                "type": "object",
                "properties": {
                    "id": { "type": "number", "minimum": 1, "scale": 0, "step": 1 }
                }
            }
        }),
    );

    let command = echo_to("{{data.id}}", &output);
    write_yaml(
        base.join(".rngo/channels/logger.yml"),
        &json!({
            "format": { "type": "template", "template": command },
            "transport": { "type": "exec" }
        }),
    );

    let passed = eval(
        Some(base),
        EvalOptions {
            dry_run: true,
            ..Default::default()
        },
    )
    .unwrap();

    assert!(passed, "dry eval of a valid spec should succeed");
    assert!(
        !base.join(".rngo/evals").exists(),
        "dry eval should not create an eval directory"
    );
    assert!(
        !output.exists(),
        "dry eval should not invoke channel side effects"
    );
}

#[test]
fn dry_run_reports_a_mistyped_date() {
    let tmp = TempDir::new().unwrap();
    let base = tmp.path();
    fs::create_dir_all(base.join(".rngo")).unwrap();
    write_yaml(
        base.join(".rngo/spec.yml"),
        &json!({
            "start": "2024-13-01",
            "effects": {
                "ping": { "generator": { "type": "constant", "value": "x" } }
            }
        }),
    );

    let options = EvalOptions {
        dry_run: true,
        ..Default::default()
    };
    let error = eval(Some(base), options).unwrap_err().to_string();
    let expected = "failed to parse `start`: \"2024-13-01\" isn't a valid date: ";
    assert!(error.starts_with(expected), "{error}");
}

#[test]
fn dry_run_returns_error_when_simulation_cannot_be_built() {
    let tmp = TempDir::new().unwrap();
    let base = tmp.path();

    fs::create_dir_all(base.join(".rngo/effects")).unwrap();

    write_yaml(
        base.join(".rngo/spec.yml"),
        &json!({
            "seed": 1,
            "start": "2024-01-01",
            "end": "2024-01-04"
        }),
    );

    // minimum > maximum is a build-time generator error.
    write_yaml(
        base.join(".rngo/effects/broken.yml"),
        &json!({
            "trigger": "hz(1, day)",
            "generator": {
                "type": "number",
                "minimum": 100,
                "maximum": 18
            }
        }),
    );

    let result = eval(
        Some(base),
        EvalOptions {
            dry_run: true,
            ..Default::default()
        },
    );

    assert!(
        result.is_err(),
        "dry eval should return an error when the simulation can't be built"
    );
    assert!(
        !base.join(".rngo/evals").exists(),
        "a failed dry eval should not create an eval directory either"
    );
}

#[test]
fn dry_run_rejects_invalid_effect_limit() {
    let tmp = TempDir::new().unwrap();
    let base = tmp.path();

    fs::create_dir_all(base.join(".rngo/effects")).unwrap();

    write_yaml(
        base.join(".rngo/spec.yml"),
        &json!({
            "seed": 1,
            "start": "2024-01-01",
            "end": "2024-01-04"
        }),
    );

    write_yaml(
        base.join(".rngo/effects/ping.yml"),
        &json!({
            "trigger": "hz(1, day)",
            "limit": 0,
            "generator": { "type": "constant", "value": 1 }
        }),
    );

    let error = eval(
        Some(base),
        EvalOptions {
            dry_run: true,
            ..Default::default()
        },
    )
    .unwrap_err();

    assert!(
        error.to_string().contains("effects.ping.limit"),
        "error should name the effect: {error}"
    );
}

#[test]
fn limit_caps_total_effects_produced() {
    let tmp = TempDir::new().unwrap();
    let base = tmp.path();
    let output = base.join("limit_output.txt");

    fs::create_dir_all(base.join(".rngo/effects")).unwrap();
    fs::create_dir_all(base.join(".rngo/channels")).unwrap();

    write_yaml(
        base.join(".rngo/spec.yml"),
        &json!({
            "seed": 1,
            "start": "2024-01-01",
            "end": "2024-02-01"
        }),
    );

    write_yaml(
        base.join(".rngo/effects/ping.yml"),
        &json!({
            "channel": "logger",
            "trigger": "hz(1, hour)",
            "generator": {
                "type": "object",
                "properties": {
                    "id": { "type": "number", "minimum": 1, "scale": 0, "step": 1 }
                }
            }
        }),
    );

    let command = echo_to("{{data.id}}", &output);
    write_yaml(
        base.join(".rngo/channels/logger.yml"),
        &json!({
            "format": { "type": "template", "template": command },
            "transport": { "type": "exec" }
        }),
    );

    eval(
        Some(base),
        EvalOptions {
            limit: Some(3),
            ..Default::default()
        },
    )
    .unwrap();

    let content = fs::read_to_string(&output).unwrap();
    assert_eq!(
        content.lines().count(),
        3,
        "limit should cap the eval at exactly 3 effects"
    );
}

fn eval_with_limit(base: &Path, spec: serde_json::Value, limit: u64) {
    fs::create_dir_all(base.join(".rngo")).unwrap();
    write_yaml(base.join(".rngo/spec.yml"), &spec);
    eval(
        Some(base),
        EvalOptions {
            limit: Some(limit),
            ..Default::default()
        },
    )
    .unwrap();
}

fn limited_inputs(base: &Path) -> Vec<(String, i64, String)> {
    let connection = rusqlite::Connection::open(base.join(".rngo/evals/last/log.sqlite")).unwrap();
    let mut statement = connection
        .prepare("SELECT effect, timestamp, data FROM view_inputs ORDER BY id")
        .unwrap();
    statement
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect()
}

fn limited_ping_spec(effect_limit: u64) -> serde_json::Value {
    json!({
        "seed": 1,
        "start": "2024-01-01",
        "end": "2024-02-01",
        "effects": {
            "ping": {
                "trigger": "hz(1, hour)",
                "limit": effect_limit,
                "generator": { "type": "number", "minimum": 0, "maximum": 1000 }
            }
        }
    })
}

#[test]
fn limit_lower_than_an_effect_limit_wins() {
    let tmp = TempDir::new().unwrap();
    eval_with_limit(tmp.path(), limited_ping_spec(10), 4);

    assert_eq!(limited_inputs(tmp.path()).len(), 4);
}

#[test]
fn effect_limit_lower_than_the_limit_wins() {
    let tmp = TempDir::new().unwrap();
    eval_with_limit(tmp.path(), limited_ping_spec(4), 10);

    assert_eq!(limited_inputs(tmp.path()).len(), 4);
}

#[test]
fn skipped_attempts_do_not_count_toward_the_limit() {
    let tmp = TempDir::new().unwrap();
    let base = tmp.path();
    eval_with_limit(
        base,
        json!({
            "seed": 1,
            "start": "2024-01-01",
            "end": "2024-02-01",
            "effects": {
                "user": {
                    "start": "2024-01-02",
                    "trigger": "hz(1, day)",
                    "generator": { "type": "constant", "value": "u" }
                },
                "post": {
                    "trigger": "hz(1, hour)",
                    "generator": { "type": "reference", "effect": "user" }
                }
            }
        }),
        3,
    );

    let inputs = limited_inputs(base);
    assert_eq!(
        inputs.len(),
        3,
        "skipped attempts should not use up the limit"
    );
    let last_input = inputs.last().unwrap().1;

    let connection = rusqlite::Connection::open(base.join(".rngo/evals/last/log.sqlite")).unwrap();
    let mut statement = connection
        .prepare("SELECT timestamp FROM metadata WHERE type = 'skipped'")
        .unwrap();
    let skipped: Vec<i64> = statement
        .query_map([], |row| row.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert!(
        !skipped.is_empty(),
        "posts before the first user should be skipped"
    );
    assert!(
        skipped.iter().all(|&timestamp| timestamp <= last_input),
        "nothing should be attempted after the last input the limit allows"
    );
}

#[test]
fn the_same_seed_gives_the_same_limited_inputs() {
    let first = TempDir::new().unwrap();
    let second = TempDir::new().unwrap();
    eval_with_limit(first.path(), limited_ping_spec(100), 5);
    eval_with_limit(second.path(), limited_ping_spec(100), 5);

    let inputs = limited_inputs(first.path());
    assert_eq!(inputs.len(), 5);
    assert_eq!(inputs, limited_inputs(second.path()));
}

#[test]
fn signals_can_read_simulation_timing() {
    let tmp = TempDir::new().unwrap();
    let base = tmp.path();

    fs::create_dir_all(base.join(".rngo/effects")).unwrap();
    fs::create_dir_all(base.join(".rngo/signals")).unwrap();

    write_yaml(
        base.join(".rngo/spec.yml"),
        &json!({
            "seed": 1,
            "start": "2024-01-01",
            "end": "2024-01-04"
        }),
    );

    write_yaml(
        base.join(".rngo/effects/ping.yml"),
        &json!({
            "trigger": "hz(1, day)",
            "generator": { "type": "constant", "value": 1 }
        }),
    );

    write_yaml(
        base.join(".rngo/signals/simulation-times.yml"),
        &json!({
            "type": "sql",
            "query": "SELECT COUNT(*) FROM metadata WHERE type = 'timing' AND data ->> 'key' IN ('simulation_start', 'simulation_end')",
            "expect": "result == 2"
        }),
    );

    assert!(eval(Some(base), EvalOptions::default()).unwrap());

    let (_, passed) = signal_outcome(base, "simulation-times");
    assert!(
        passed,
        "signals should be able to read the simulation start and end times"
    );
}

fn write_timed_spec(base: &Path, end: &str, sent_log: &Path) {
    fs::create_dir_all(base.join(".rngo/effects")).unwrap();
    fs::create_dir_all(base.join(".rngo/channels")).unwrap();
    fs::create_dir_all(base.join(".rngo/signals")).unwrap();

    write_yaml(
        base.join(".rngo/spec.yml"),
        &json!({ "seed": 1, "start": "now", "end": end }),
    );

    write_yaml(
        base.join(".rngo/effects/ping.yml"),
        &json!({
            "channel": "logger",
            "trigger": "hz(1, second)",
            "generator": { "type": "constant", "value": 1 }
        }),
    );

    let command = format!(
        "echo \"{{{{timestamp}}}} $(date +%s)\" >> {}",
        sent_log.to_str().unwrap()
    );
    write_yaml(
        base.join(".rngo/channels/logger.yml"),
        &json!({
            "format": { "type": "template", "template": command },
            "transport": { "type": "exec" }
        }),
    );

    write_yaml(
        base.join(".rngo/signals/held-inputs.yml"),
        &json!({
            "type": "sql",
            "query": "SELECT COUNT(*) FROM inputs WHERE timestamp > (SELECT data ->> 'timestamp' FROM metadata WHERE type = 'timing' AND data ->> 'key' = 'simulation_end')"
        }),
    );
}

/// Each line is `(input timestamp, wall-clock second it was sent)`.
fn read_sent_log(path: &Path) -> Vec<(Timestamp, i64)> {
    fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .map(|line| {
            let (timestamp, sent) = line.split_once(' ').unwrap();
            (timestamp.parse().unwrap(), sent.parse().unwrap())
        })
        .collect()
}

fn input_count(base: &Path) -> i64 {
    rusqlite::Connection::open(base.join(".rngo/evals/last/log.sqlite"))
        .unwrap()
        .query_row("SELECT COUNT(*) FROM inputs", [], |row| row.get(0))
        .unwrap()
}

#[test]
#[cfg(unix)]
fn future_inputs_are_sent_once_their_time_arrives() {
    let tmp = TempDir::new().unwrap();
    let base = tmp.path();
    let sent_log = base.join("sent.txt");
    write_timed_spec(base, "now + seconds(3)", &sent_log);

    eval(
        Some(base),
        EvalOptions {
            realtime: true,
            ..Default::default()
        },
    )
    .unwrap();

    let sent = read_sent_log(&sent_log);
    assert!(!sent.is_empty());
    for (timestamp, sent_at) in &sent {
        assert!(
            timestamp.as_second() <= *sent_at,
            "input at {timestamp} was sent early, at {sent_at}"
        );
    }
    assert!(sent.windows(2).all(|w| w[0].0 <= w[1].0));
}

#[test]
#[cfg(unix)]
fn future_inputs_are_sent_right_away_by_default() {
    let tmp = TempDir::new().unwrap();
    let base = tmp.path();
    let sent_log = base.join("sent.txt");
    write_timed_spec(base, "now + minutes(10)", &sent_log);

    let started = std::time::Instant::now();
    eval(
        Some(base),
        EvalOptions {
            limit: Some(10),
            ..Default::default()
        },
    )
    .unwrap();

    assert!(started.elapsed() < std::time::Duration::from_secs(5));
    let sent = read_sent_log(&sent_log);
    assert_eq!(sent.len(), 10);
    assert!(
        sent.iter()
            .any(|(timestamp, sent_at)| timestamp.as_second() > *sent_at),
        "some inputs should have been sent before their time"
    );
}

#[test]
#[cfg(unix)]
fn stopping_a_waiting_run_still_audits_it() {
    let tmp = TempDir::new().unwrap();
    let base = tmp.path();
    let sent_log = base.join("sent.txt");
    write_timed_spec(base, "now + minutes(10)", &sent_log);

    let stop = StopHandle::new();
    let stopper = {
        let stop = stop.clone();
        std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(1500));
            stop.stop();
        })
    };

    let started = std::time::Instant::now();
    let succeeded = eval(
        Some(base),
        EvalOptions {
            realtime: true,
            stop,
            ..Default::default()
        },
    )
    .unwrap();
    stopper.join().unwrap();

    assert!(!succeeded, "an interrupted eval reports failure");
    assert_eq!(logged_outcome(base), ("stopped".into(), None));

    assert!(started.elapsed() < std::time::Duration::from_secs(5));

    let sent = read_sent_log(&sent_log).len() as i64;
    let (held, _) = signal_outcome(base, "held-inputs");
    assert_eq!(held.as_i64().unwrap(), 0, "the waiting input is not logged");
    assert_eq!(
        input_count(base),
        sent,
        "every input logged before the stop was sent"
    );
}

#[test]
fn non_mapping_spec_file_is_an_error_naming_the_file() {
    let tmp = TempDir::new().unwrap();
    let base = tmp.path();

    fs::create_dir_all(base.join(".rngo")).unwrap();
    fs::write(base.join(".rngo/spec.yml"), "this is not a spec").unwrap();

    let error = eval(Some(base), EvalOptions::default())
        .unwrap_err()
        .to_string();

    assert!(error.contains("spec.yml"), "{error}");
    assert!(error.contains("expected a YAML mapping"), "{error}");
}

#[test]
#[cfg(unix)]
fn stream_channel_whose_command_dies_fails_the_run_with_status_and_stderr() {
    let tmp = TempDir::new().unwrap();
    let base = tmp.path();

    fs::create_dir_all(base.join(".rngo/effects")).unwrap();
    fs::create_dir_all(base.join(".rngo/channels")).unwrap();

    write_yaml(
        base.join(".rngo/spec.yml"),
        &json!({ "seed": 1, "start": "2024-01-01", "end": "2024-01-04" }),
    );
    write_yaml(
        base.join(".rngo/effects/ping.yml"),
        &json!({
            "channel": "db",
            "trigger": "hz(1, day)",
            "generator": { "type": "constant", "value": "x" }
        }),
    );
    write_yaml(
        base.join(".rngo/channels/db.yml"),
        &json!({ "transport": { "type": "stream", "command": "echo 'connection refused' >&2; exit 2" } }),
    );

    let error = eval(Some(base), EvalOptions::default())
        .unwrap_err()
        .to_string();

    assert!(error.contains("channel `db`"), "{error}");
    assert!(error.contains("exit status: 2"), "{error}");
    assert!(error.contains("connection refused"), "{error}");
}

fn write_prototype_fixture(base: &Path) {
    fs::create_dir_all(base.join(".rngo/effects")).unwrap();
    write_yaml(
        base.join(".rngo/spec.yml"),
        &json!({
            "seed": 1,
            "start": "2024-01-01",
            "end": "2024-01-11",
            "prototypes": {
                "late": {
                    "end": "2024-01-11",
                    "start": "2024-01-06"
                }
            },
            "scenarios": {
                "later": {
                    "type": "merge",
                    "value": { "prototypes": { "late": { "start": "2024-01-09" } } }
                }
            }
        }),
    );
    write_yaml(
        base.join(".rngo/effects/ping.yml"),
        &json!({
            "prototype": "late",
            "trigger": "hz(1, day)",
            "generator": { "type": "constant", "value": "x" }
        }),
    );
}

fn first_input_timestamp(base: &Path) -> i64 {
    let connection = rusqlite::Connection::open(base.join(".rngo/evals/last/log.sqlite")).unwrap();
    connection
        .query_row("SELECT MIN(timestamp) FROM inputs", [], |row| row.get(0))
        .unwrap()
}

#[test]
fn a_scenario_patches_the_spec_and_records_the_rewritten_spec() {
    let tmp = TempDir::new().unwrap();
    let base = tmp.path();
    write_prototype_fixture(base);

    eval(Some(base), EvalOptions::default()).unwrap();
    let first = first_input_timestamp(base);
    assert!((1_704_499_200_000..1_704_758_400_000).contains(&first));

    eval(
        Some(base),
        EvalOptions {
            scenarios: vec!["later".into()],
            ..Default::default()
        },
    )
    .unwrap();
    assert!(first_input_timestamp(base) >= 1_704_758_400_000);

    let read = |name: &str| -> serde_json::Value {
        serde_json::from_str(&fs::read_to_string(base.join(".rngo/evals/last").join(name)).unwrap())
            .unwrap()
    };
    assert_eq!(
        read("spec.json")["prototypes"]["late"]["start"],
        "2024-01-06"
    );
    assert_eq!(
        read("spec.rewritten.json")["prototypes"]["late"]["start"],
        "2024-01-09"
    );
}

/// Breaks the fixture's `ping` trigger and adds a `pong` effect with another broken trigger.
fn write_two_broken_triggers(base: &Path) {
    write_prototype_fixture(base);
    for (name, trigger) in [("ping", "hz(1, day"), ("pong", "hz(1, day) +* 2")] {
        write_yaml(
            base.join(format!(".rngo/effects/{name}.yml")),
            &json!({
                "trigger": trigger,
                "generator": { "type": "constant", "value": "x" }
            }),
        );
    }
}

fn printed_dry_run_error(base: &Path, scenario: Option<&str>) -> String {
    let error = eval(
        Some(base),
        EvalOptions {
            scenarios: scenario.into_iter().map(Into::into).collect(),
            dry_run: true,
            ..Default::default()
        },
    )
    .unwrap_err();
    format_error(error.as_ref())
}

#[test]
fn each_spec_error_is_printed_on_its_own_error_line() {
    let tmp = TempDir::new().unwrap();
    let base = tmp.path();
    write_two_broken_triggers(base);

    let printed = printed_dry_run_error(base, None);
    let lines: Vec<_> = printed.lines().collect();
    assert_eq!(lines.len(), 2, "{printed}");
    assert!(
        lines[0].starts_with("error: failed to build `effects.ping.trigger`: could not compile")
    );
    assert!(
        lines[1].starts_with("error: failed to build `effects.pong.trigger`: could not compile")
    );
    assert!(
        !printed.contains(": `"),
        "messages aren't wrapped in backticks: {printed}"
    );
}

#[test]
fn a_scenarios_spec_errors_are_indented_under_its_name() {
    let tmp = TempDir::new().unwrap();
    let base = tmp.path();
    write_two_broken_triggers(base);

    let printed = printed_dry_run_error(base, Some("later"));
    let lines: Vec<_> = printed.lines().collect();
    assert_eq!(lines.len(), 3, "{printed}");
    assert_eq!(lines[0], "error: with scenario `later` applied:");
    assert!(lines[1].starts_with("  failed to build `effects.ping.trigger`: "));
    assert!(lines[2].starts_with("  failed to build `effects.pong.trigger`: "));
}

#[test]
fn unknown_scenario_is_an_error() {
    let tmp = TempDir::new().unwrap();
    let base = tmp.path();
    write_prototype_fixture(base);

    let error = eval(
        Some(base),
        EvalOptions {
            scenarios: vec!["nope".into()],
            dry_run: true,
            ..Default::default()
        },
    )
    .unwrap_err();
    assert!(
        error
            .to_string()
            .contains("the spec defines no scenario \"nope\"")
    );
}

/// The `run` rows of the last eval's log, without the time each started.
fn logged_runs(base: &Path) -> Vec<serde_json::Value> {
    let mut runs = metadata_rows(base, "run");
    for run in &mut runs {
        let started_at = run.as_object_mut().unwrap().remove("started_at").unwrap();
        let age = Timestamp::now().as_millisecond() - started_at.as_i64().unwrap();
        assert!((0..60_000).contains(&age), "{age}");
        let now = run.as_object_mut().unwrap().remove("now").unwrap();
        assert!(now.is_i64(), "{now}");
    }
    runs
}

/// How the last eval ended: its status and error.
fn logged_outcome(base: &Path) -> (String, Option<String>) {
    let outcomes = metadata_rows(base, "outcome");
    let [outcome] = outcomes.as_slice() else {
        panic!("expected one outcome: {outcomes:?}");
    };
    let run = &metadata_rows(base, "run")[0];
    assert!(outcome["ended_at"].as_i64() >= run["started_at"].as_i64());
    (
        outcome["status"].as_str().unwrap().to_string(),
        outcome["error"].as_str().map(ToString::to_string),
    )
}

#[test]
fn several_scenarios_apply_in_order_and_are_logged_without_repeats() {
    let tmp = TempDir::new().unwrap();
    let base = tmp.path();
    write_prototype_fixture(base);
    write_scenario(
        base,
        "latest",
        json!({ "seed": 7, "prototypes": { "late": { "start": "2024-01-10" } } }),
    );
    let run = |names: &[&str]| {
        eval(
            Some(base),
            EvalOptions {
                scenarios: names.iter().map(ToString::to_string).collect(),
                ..Default::default()
            },
        )
        .unwrap();
        let rewritten: serde_json::Value = serde_json::from_str(
            &fs::read_to_string(base.join(".rngo/evals/last/spec.rewritten.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(rewritten["seed"], 7);
        rewritten["prototypes"]["late"]["start"].clone()
    };

    assert_eq!(run(&["later", "latest"]), "2024-01-10");
    assert_eq!(
        logged_runs(base),
        [json!({ "seed": 7, "scenarios": ["later", "latest"] })]
    );
    assert_eq!(run(&["later", "latest", "later"]), "2024-01-09");
    assert_eq!(
        logged_runs(base),
        [json!({ "seed": 7, "scenarios": ["latest", "later"] })]
    );
}

#[test]
fn an_eval_without_scenarios_logs_an_empty_list() {
    let tmp = TempDir::new().unwrap();
    let base = tmp.path();
    write_prototype_fixture(base);

    eval(Some(base), EvalOptions::default()).unwrap();

    assert_eq!(logged_runs(base), [json!({ "seed": 1, "scenarios": [] })]);
}

#[test]
fn an_eval_whose_setup_fails_still_logs_its_seed_and_scenarios() {
    let tmp = TempDir::new().unwrap();
    let base = tmp.path();
    write_setup_fixture(base, json!({}));
    write_scenario(
        base,
        "broken",
        json!({ "channels": { "db": { "hooks": { "fail": hook("setup", command("exit 3")) } } } }),
    );

    eval(
        Some(base),
        EvalOptions {
            scenarios: vec!["broken".into()],
            seed: Some(Seed::Fixed(9)),
            ..Default::default()
        },
    )
    .unwrap_err();

    assert_eq!(
        logged_runs(base),
        [json!({ "seed": 9, "scenarios": ["broken"] })]
    );
}

/// A spec with fixed bounds whose `roll` effect draws random numbers, with `extra` added to it.
fn write_random_fixture(base: &Path, extra: serde_json::Value) {
    fs::create_dir_all(base.join(".rngo")).unwrap();
    let mut spec = json!({
        "start": "2024-01-01",
        "end": "2024-01-11",
        "effects": { "roll": {
            "channel": "out",
            "trigger": "hz(1, day)",
            "generator": { "type": "number", "minimum": 1, "maximum": 1_000_000 }
        } },
        "channels": { "out": { "transport": { "type": "stdout" } } }
    });
    spec.as_object_mut()
        .unwrap()
        .extend(extra.as_object().unwrap().clone());
    write_yaml(base.join(".rngo/spec.yml"), &spec);
}

/// Evals with `seed` and `scenarios`; returns the inputs' timestamps and data.
fn seeded_inputs(base: &Path, seed: Option<Seed>, scenarios: &[&str]) -> Vec<(i64, String)> {
    eval(
        Some(base),
        EvalOptions {
            seed,
            scenarios: scenarios.iter().map(ToString::to_string).collect(),
            ..Default::default()
        },
    )
    .unwrap();
    let connection = rusqlite::Connection::open(base.join(".rngo/evals/last/log.sqlite")).unwrap();
    let mut statement = connection
        .prepare("SELECT timestamp, data FROM inputs ORDER BY id")
        .unwrap();
    let inputs: Vec<_> = statement
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert!(!inputs.is_empty());
    inputs
}

fn rewritten_spec(base: &Path) -> serde_json::Value {
    let path = base.join(".rngo/evals/last/spec.rewritten.json");
    serde_json::from_str(&fs::read_to_string(path).unwrap()).unwrap()
}

#[test]
fn a_given_seed_wins_over_the_spec_and_its_scenarios() {
    let tmp = TempDir::new().unwrap();
    let base = tmp.path();
    write_random_fixture(
        base,
        json!({
            "seed": 3,
            "scenarios": { "other": { "type": "merge", "value": { "seed": 4 } } }
        }),
    );

    let spec_seed = seeded_inputs(base, None, &[]);
    assert_eq!(logged_runs(base)[0]["seed"], 3);
    assert!(!base.join(".rngo/evals/last/spec.rewritten.json").exists());

    let given = seeded_inputs(base, Some(Seed::Fixed(5)), &[]);
    assert_eq!(logged_runs(base)[0]["seed"], 5);
    assert_eq!(rewritten_spec(base)["seed"], 5);
    assert!(rewritten_spec(base).get("scenarios").is_none());
    assert_ne!(given, spec_seed);

    assert_ne!(seeded_inputs(base, None, &["other"]), given);
    assert_eq!(logged_runs(base)[0]["seed"], 4);
    assert_eq!(seeded_inputs(base, Some(Seed::Fixed(5)), &["other"]), given);
    assert_eq!(rewritten_spec(base)["seed"], 5);
    assert_eq!(
        seeded_inputs(base, Some(Seed::Fixed(3)), &["other"]),
        spec_seed
    );
}

#[test]
fn a_random_seed_is_logged_and_repeats_the_inputs_when_given_back() {
    let tmp = TempDir::new().unwrap();
    let base = tmp.path();
    write_random_fixture(base, json!({}));

    let random = seeded_inputs(base, Some(Seed::Random), &[]);
    let seed = logged_runs(base)[0]["seed"].as_u64().unwrap();
    assert!((1..=u64::from(u32::MAX)).contains(&seed));

    assert_eq!(seeded_inputs(base, Some(Seed::Fixed(seed)), &[]), random);
    seeded_inputs(base, Some(Seed::Random), &[]);
    assert_ne!(logged_runs(base)[0]["seed"], seed);
}

#[test]
fn an_eval_with_no_seed_logs_the_default() {
    let tmp = TempDir::new().unwrap();
    let base = tmp.path();
    write_random_fixture(base, json!({}));

    let default = seeded_inputs(base, None, &[]);
    assert_eq!(logged_runs(base), [json!({ "seed": 1, "scenarios": [] })]);
    assert_eq!(seeded_inputs(base, Some(Seed::Fixed(1)), &[]), default);
}

#[test]
fn the_seed_is_printed_to_stderr_and_the_flag_is_checked() {
    let tmp = TempDir::new().unwrap();
    let base = tmp.path();
    write_random_fixture(base, json!({}));
    let run = |args: &[&str]| run_binary(base, args);

    let (code, stdout, stderr) = run(&["--seed", "42", "--stdout"]);
    assert_eq!(code, 0, "{stderr}");
    assert!(stderr.contains("  seed       42\n"), "{stderr}");
    assert!(!stdout.is_empty() && !stdout.contains("seed"), "{stdout}");

    let (code, _, stderr) = run(&["--seed", "random", "--dry-run"]);
    assert_eq!(code, 0, "{stderr}");
    assert!(stderr.contains("  seed       "), "{stderr}");

    let (_, _, stderr) = run(&["--dry-run"]);
    assert!(stderr.contains("  seed       1\n"), "{stderr}");

    let (code, _, stderr) = run(&["--seed", "42", "--scenario", "nope"]);
    assert_eq!(code, 1);
    assert!(stderr.starts_with("error: "), "{stderr}");

    fs::remove_dir_all(base.join(".rngo/evals")).unwrap();
    for bad in ["1.5", "Random", "", "-1", "18446744073709551616"] {
        let (code, _, stderr) = run(&[&format!("--seed={bad}")]);
        assert_eq!(code, 2, "{bad}: {stderr}");
        assert!(stderr.contains("--seed"), "{stderr}");
    }
    assert!(!base.join(".rngo/evals").exists());
}

#[test]
fn number_generator_without_bounds_produces_finite_numbers() {
    let tmp = TempDir::new().unwrap();
    let base = tmp.path();
    fs::create_dir_all(base.join(".rngo")).unwrap();

    write_yaml(
        base.join(".rngo/spec.yml"),
        &json!({
            "seed": 1,
            "start": "2024-01-01",
            "end": "2024-01-04",
            "effects": {
                "a": { "trigger": "hz(100, day)", "generator": { "type": "number" } }
            }
        }),
    );

    assert!(eval(Some(base), EvalOptions::default()).unwrap());

    let connection = rusqlite::Connection::open(base.join(".rngo/evals/last/log.sqlite")).unwrap();
    let mut statement = connection.prepare("SELECT data FROM inputs").unwrap();
    let values: Vec<f64> = statement
        .query_map([], |row| row.get::<_, String>(0))
        .unwrap()
        .map(|data| serde_json::from_str::<f64>(&data.unwrap()).unwrap())
        .collect();

    assert!(!values.is_empty());
    assert!(values.iter().all(|v| v.is_finite()));
    assert!(values.iter().any(|v| v.fract() != 0.0));
}

#[test]
fn number_range_too_wide_is_a_parse_error() {
    let tmp = TempDir::new().unwrap();
    let base = tmp.path();
    fs::create_dir_all(base.join(".rngo")).unwrap();

    write_yaml(
        base.join(".rngo/spec.yml"),
        &json!({
            "seed": 1,
            "start": "2024-01-01",
            "end": "2024-01-04",
            "effects": {
                "a": {
                    "trigger": "hz(1, day)",
                    "generator": { "type": "number", "minimum": -1e308, "maximum": 1e308 }
                }
            }
        }),
    );

    let error = eval(Some(base), EvalOptions::default()).unwrap_err();

    assert!(
        error.to_string().contains("effects.a.generator"),
        "error should name the field: {error}"
    );
    assert!(
        !base.join(".rngo/evals").exists(),
        "a parse error should stop the run before it starts"
    );
}

#[test]
fn trigger_failing_mid_run_stops_with_an_error_and_keeps_the_log() {
    let tmp = TempDir::new().unwrap();
    let base = tmp.path();
    fs::create_dir_all(base.join(".rngo")).unwrap();

    write_yaml(
        base.join(".rngo/spec.yml"),
        &json!({
            "seed": 1,
            "effects": {
                "a": {
                    "start": "2026-01-01",
                    "end": "now",
                    "trigger": "offset > 0.0 ? 'oops' : 1.0",
                    "generator": { "type": "number", "minimum": 0, "maximum": 10 }
                }
            }
        }),
    );

    let error = eval(Some(base), EvalOptions::default()).unwrap_err();

    assert!(
        error.to_string().contains("effects.a.trigger"),
        "error should name the field: {error}"
    );

    let inputs: i64 = rusqlite::Connection::open(base.join(".rngo/evals/last/log.sqlite"))
        .unwrap()
        .query_row("SELECT COUNT(*) FROM inputs", [], |row| row.get(0))
        .unwrap();
    assert_eq!(
        inputs, 1,
        "the input logged before the failure should be kept"
    );
    assert_eq!(
        logged_outcome(base),
        ("errored".into(), Some(error.to_string()))
    );
}

#[test]
fn unsupported_spec_version_points_at_migration_notes() {
    let tmp = TempDir::new().unwrap();
    let base = tmp.path();
    fs::create_dir_all(base.join(".rngo")).unwrap();
    write_yaml(
        base.join(".rngo/spec.yml"),
        &json!({ "version": 99, "seed": 1, "phases": {} }),
    );

    let error = eval(
        Some(base),
        EvalOptions {
            dry_run: true,
            ..Default::default()
        },
    )
    .unwrap_err()
    .to_string();

    assert!(
        error.contains("spec version 99 is not supported"),
        "{error}"
    );
    assert!(error.contains("MIGRATING.md"), "{error}");
    assert!(!error.contains("unknown field"), "{error}");
}

fn write_batch_fixture(base: &Path, channel: serde_json::Value) {
    fs::create_dir_all(base.join(".rngo/effects")).unwrap();
    fs::create_dir_all(base.join(".rngo/channels")).unwrap();
    write_yaml(
        base.join(".rngo/spec.yml"),
        &json!({ "seed": 1, "start": "2024-01-01", "end": "2024-01-11" }),
    );
    write_yaml(
        base.join(".rngo/effects/user.yml"),
        &json!({
            "channel": "db",
            "trigger": "hz(1, day)",
            "generator": { "type": "constant", "value": "x" }
        }),
    );
    write_yaml(base.join(".rngo/channels/db.yml"), &channel);
}

fn logged_inputs(base: &Path) -> usize {
    let connection = rusqlite::Connection::open(base.join(".rngo/evals/last/log.sqlite")).unwrap();
    let count: i64 = connection
        .query_row("SELECT count(*) FROM inputs", [], |row| row.get(0))
        .unwrap();
    count as usize
}

fn batch_files(base: &Path) -> Vec<std::path::PathBuf> {
    match fs::read_dir(base.join(".rngo/evals/last/batches/db")) {
        Ok(entries) => entries.map(|entry| entry.unwrap().path()).collect(),
        Err(_) => vec![],
    }
}

#[test]
fn batch_channel_loads_every_logged_input_and_deletes_its_files() {
    let tmp = TempDir::new().unwrap();
    let base = tmp.path();
    let loaded = base.join("loaded");
    write_batch_fixture(
        base,
        json!({ "transport": { "type": "batch", "command": append_stdin_to(&loaded), "size": 3 } }),
    );

    assert!(eval(Some(base), EvalOptions::default()).unwrap());

    let inputs = logged_inputs(base);
    assert!(inputs > 3, "the run should span several batches");
    assert_eq!(fs::read_to_string(&loaded).unwrap().lines().count(), inputs);
    assert!(base.join(".rngo/evals/last/batches/db").is_dir());
    assert!(batch_files(base).is_empty());
}

#[test]
fn a_failed_batch_fails_the_run_and_keeps_its_file() {
    let tmp = TempDir::new().unwrap();
    let base = tmp.path();
    let command = if cfg!(windows) {
        "echo no such table 1>&2 & exit 3"
    } else {
        "cat > /dev/null; echo 'no such table' >&2; exit 3"
    };
    write_batch_fixture(
        base,
        json!({ "transport": { "type": "batch", "command": command } }),
    );

    let error = eval(Some(base), EvalOptions::default())
        .unwrap_err()
        .to_string();

    let status = if cfg!(windows) {
        "exit code: 3"
    } else {
        "exit status: 3"
    };
    assert!(error.contains(status), "{error}");
    assert!(error.contains("no such table"), "{error}");
    let kept = batch_files(base);
    assert_eq!(kept.len(), 1);
    assert_eq!(
        fs::read_to_string(&kept[0]).unwrap().lines().count(),
        logged_inputs(base)
    );
}

#[test]
fn stdout_writes_no_batch_files() {
    let tmp = TempDir::new().unwrap();
    let base = tmp.path();
    let loaded = base.join("loaded");
    write_batch_fixture(
        base,
        json!({ "transport": { "type": "batch", "command": append_stdin_to(&loaded) } }),
    );

    eval(
        Some(base),
        EvalOptions {
            stdout: true,
            ..Default::default()
        },
    )
    .unwrap();

    assert!(!loaded.exists());
    assert!(!base.join(".rngo/evals/last/batches").exists());
}

#[test]
fn dry_run_rejects_a_batch_size_that_isnt_positive() {
    let tmp = TempDir::new().unwrap();
    let base = tmp.path();
    write_batch_fixture(
        base,
        json!({ "transport": { "type": "batch", "command": "cat", "size": 0 } }),
    );

    let error = eval(
        Some(base),
        EvalOptions {
            dry_run: true,
            ..Default::default()
        },
    )
    .unwrap_err()
    .to_string();

    assert!(error.contains("channels.db.transport.size"), "{error}");
}

/// A `.rngo` dir whose `spec.yml` defines prototype `api` (writing to `logger`, which appends to
/// `output`) and prototype `quiet` (no channel).
fn prototype_rngo_dir(base: &Path, output: &Path) -> std::path::PathBuf {
    let rngo_dir = base.join(".rngo");
    fs::create_dir_all(rngo_dir.join("effects")).unwrap();
    let window = json!({ "start": "2024-01-01", "end": "2024-01-04" });
    let mut api = window.clone();
    api["channel"] = json!("logger");
    write_yaml(
        rngo_dir.join("spec.yml"),
        &json!({
            "seed": 1,
            "channels": {
                "logger": { "format": {}, "transport": { "type": "stream", "command": append_stdin_to(output) } }
            },
            "prototypes": { "api": api, "quiet": window }
        }),
    );
    rngo_dir
}

fn subdirectory_effect() -> serde_json::Value {
    let mut effect = ping_spec("unused")["effects"]["ping"].take();
    effect.as_object_mut().unwrap().remove("channel");
    effect
}

fn dry_run_error(rngo_dir: &Path) -> String {
    let options = EvalOptions {
        dry_run: true,
        ..EvalOptions::default()
    };
    eval(Some(rngo_dir), options).unwrap_err().to_string()
}

#[test]
fn an_effect_in_a_subdirectory_uses_the_prototype_named_after_it() {
    let tmp = TempDir::new().unwrap();
    let output = tmp.path().join("output.txt");
    let rngo_dir = prototype_rngo_dir(tmp.path(), &output);
    fs::create_dir_all(rngo_dir.join("effects/api")).unwrap();
    write_yaml(
        rngo_dir.join("effects/api/user.post.yml"),
        &subdirectory_effect(),
    );

    eval(Some(&rngo_dir), EvalOptions::default()).unwrap();

    assert!(lines(&output) > 0);
    let connection = rusqlite::Connection::open(rngo_dir.join("evals/last/log.sqlite")).unwrap();
    let (effect, resource, action): (String, String, String) = connection
        .query_row(
            "SELECT name, resource, action FROM effects LIMIT 1",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!(
        (effect.as_str(), resource.as_str(), action.as_str()),
        ("user.post", "user", "post")
    );
}

#[test]
fn an_effects_own_prototype_beats_its_subdirectory() {
    let tmp = TempDir::new().unwrap();
    let output = tmp.path().join("output.txt");
    let rngo_dir = prototype_rngo_dir(tmp.path(), &output);
    fs::create_dir_all(rngo_dir.join("effects/api")).unwrap();
    let mut effect = subdirectory_effect();
    effect["prototype"] = json!("quiet");
    write_yaml(rngo_dir.join("effects/api/ping.yml"), &effect);

    eval(Some(&rngo_dir), EvalOptions::default()).unwrap();

    assert!(!output.exists() || lines(&output) == 0);
}

#[test]
fn a_subdirectory_naming_no_prototype_is_an_unknown_prototype() {
    let tmp = TempDir::new().unwrap();
    let rngo_dir = prototype_rngo_dir(tmp.path(), &tmp.path().join("output.txt"));
    fs::create_dir_all(rngo_dir.join("effects/nope")).unwrap();
    write_yaml(
        rngo_dir.join("effects/nope/ping.yml"),
        &subdirectory_effect(),
    );

    let message = dry_run_error(&rngo_dir);
    assert!(message.contains("effects.ping.prototype"), "{message}");
}

#[test]
fn effect_files_with_the_same_name_are_an_error_naming_both() {
    let tmp = TempDir::new().unwrap();
    let rngo_dir = prototype_rngo_dir(tmp.path(), &tmp.path().join("output.txt"));
    fs::create_dir_all(rngo_dir.join("effects/api")).unwrap();
    fs::create_dir_all(rngo_dir.join("effects/quiet")).unwrap();
    write_yaml(
        rngo_dir.join("effects/api/ping.yml"),
        &subdirectory_effect(),
    );
    write_yaml(
        rngo_dir.join("effects/quiet/ping.yml"),
        &subdirectory_effect(),
    );

    let message = dry_run_error(&rngo_dir);
    assert!(
        message.contains(&format!("api{}ping.yml", std::path::MAIN_SEPARATOR)),
        "{message}"
    );
    assert!(
        message.contains(&format!("quiet{}ping.yml", std::path::MAIN_SEPARATOR)),
        "{message}"
    );
}

#[test]
fn nested_effect_subdirectories_are_an_error_naming_the_file() {
    let tmp = TempDir::new().unwrap();
    let rngo_dir = prototype_rngo_dir(tmp.path(), &tmp.path().join("output.txt"));
    fs::create_dir_all(rngo_dir.join("effects/api/v2")).unwrap();
    write_yaml(
        rngo_dir.join("effects/api/v2/ping.yml"),
        &subdirectory_effect(),
    );

    let message = dry_run_error(&rngo_dir);
    assert!(
        message.contains(&format!("v2{}ping.yml", std::path::MAIN_SEPARATOR)),
        "{message}"
    );
}

/// A spec whose `ping` effect sends one input to channel `db`, an `exec` channel with the fields
/// in `fields` (such as `hooks`).
fn write_setup_fixture(base: &Path, setup: serde_json::Value) {
    fs::create_dir_all(base.join(".rngo/channels")).unwrap();
    write_yaml(
        base.join(".rngo/spec.yml"),
        &json!({
            "seed": 1,
            "start": "2024-01-01",
            "end": "2024-01-02",
            "effects": {
                "ping": {
                    "channel": "db",
                    "limit": 1,
                    "generator": { "type": "constant", "value": "true" }
                }
            }
        }),
    );
    let mut channel = json!({ "transport": { "type": "exec" } });
    channel
        .as_object_mut()
        .unwrap()
        .extend(setup.as_object().unwrap().clone());
    write_yaml(base.join(".rngo/channels/db.yml"), &channel);
}

/// A hook in `phase` that runs `run`.
fn hook(phase: &str, run: serde_json::Value) -> serde_json::Value {
    json!({ "phase": phase, "run": run })
}

fn command(command: impl Into<String>) -> serde_json::Value {
    json!({ "type": "command", "command": command.into() })
}

fn hook_rows(base: &Path) -> Vec<serde_json::Value> {
    metadata_rows(base, "hook")
}

/// The data of the last eval's metadata rows of type `kind`.
fn metadata_rows(base: &Path, kind: &str) -> Vec<serde_json::Value> {
    let connection = rusqlite::Connection::open(base.join(".rngo/evals/last/log.sqlite")).unwrap();
    let mut statement = connection
        .prepare("SELECT data FROM metadata WHERE type = ?1 ORDER BY rowid")
        .unwrap();
    statement
        .query_map([kind], |row| row.get::<_, String>(0))
        .unwrap()
        .map(|data| serde_json::from_str(&data.unwrap()).unwrap())
        .collect()
}

#[cfg(unix)]
#[test]
fn setup_runs_around_the_eval_and_its_output_is_logged() {
    let tmp = TempDir::new().unwrap();
    let base = tmp.path();
    let trace = base.join("trace");
    write_setup_fixture(
        base,
        json!({ "hooks": {
            "truncate": hook(
                "setup",
                command(format!("echo truncating; {}", echo_to("before", &trace)))
            ),
            "cleanup": hook("teardown", command(echo_to("after", &trace)))
        } }),
    );

    assert!(eval(Some(base), EvalOptions::default()).unwrap());

    assert_eq!(fs::read_to_string(&trace).unwrap(), "before\nafter\n");
    let phases: Vec<_> = hook_rows(base)
        .iter()
        .map(|row| (row["phase"].clone(), row["hook"].clone()))
        .collect();
    assert_eq!(
        phases,
        [
            (json!("setup"), json!("truncate")),
            (json!("teardown"), json!("cleanup"))
        ]
    );

    let connection = rusqlite::Connection::open(base.join(".rngo/evals/last/log.sqlite")).unwrap();
    let (channel, input_id): (String, Option<i64>) = connection
        .query_row(
            "SELECT channel, input_id FROM view_outputs WHERE data = 'truncating'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(channel, "db");
    assert_eq!(input_id, None);
}

#[cfg(unix)]
#[test]
fn a_failed_setup_is_an_error_and_its_rows_are_kept() {
    let tmp = TempDir::new().unwrap();
    let base = tmp.path();
    write_setup_fixture(
        base,
        json!({ "hooks": {
            "truncate": hook("setup", command("echo 'no database' >&2; exit 1"))
        } }),
    );

    let error = eval(Some(base), EvalOptions::default())
        .unwrap_err()
        .to_string();

    assert!(error.contains("setup of channel `db` failed"), "{error}");
    assert!(error.contains("no database"), "{error}");
    assert_eq!(hook_rows(base)[0]["exit_status"], 1);
    assert_eq!(logged_outcome(base), ("errored".into(), Some(error)));
    assert_eq!(
        logged_effects(base),
        [row("ping", Some("db"), Some("exec"))]
    );
}

/// The name, channel and channel type of each effect in the last eval's log.
fn logged_effects(base: &Path) -> Vec<(String, Option<String>, Option<String>)> {
    let connection = rusqlite::Connection::open(base.join(".rngo/evals/last/log.sqlite")).unwrap();
    connection
        .prepare(
            "SELECT e.name, c.name, c.type FROM effects e
            LEFT JOIN channels c ON c.id = e.channel_id ORDER BY e.name",
        )
        .unwrap()
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect()
}

fn row(
    effect: &str,
    channel: Option<&str>,
    kind: Option<&str>,
) -> (String, Option<String>, Option<String>) {
    (effect.into(), channel.map(Into::into), kind.map(Into::into))
}

#[test]
fn effects_and_channels_that_were_never_used_are_logged() {
    let tmp = TempDir::new().unwrap();
    let base = tmp.path();
    fs::create_dir_all(base.join(".rngo")).unwrap();
    write_yaml(
        base.join(".rngo/spec.yml"),
        &json!({
            "seed": 1,
            "start": "2024-01-01",
            "end": "2024-01-02",
            "channels": {
                "api": { "transport": { "type": "exec" } },
                "unused": { "transport": { "type": "stdout" } }
            },
            "effects": {
                "idle": {
                    "channel": "api",
                    "trigger": { "type": "effect", "key": "quiet" },
                    "generator": { "type": "constant", "value": "true" }
                },
                "quiet": {
                    "generator": { "type": "reference", "effect": "idle" }
                }
            },
            "signals": {
                "unused-channel": {
                    "type": "sql",
                    "query": "SELECT type FROM channels WHERE name = 'unused'",
                    "expect": "result == 'stdout'"
                },
                "idle-effects": {
                    "type": "sql",
                    "query": "SELECT count(*) FROM effects WHERE id NOT IN (SELECT effect_id FROM inputs)",
                    "expect": "result == 2"
                }
            }
        }),
    );

    assert!(eval(Some(base), EvalOptions::default()).unwrap());
    assert_eq!(
        logged_effects(base),
        [
            row("idle", Some("api"), Some("exec")),
            row("quiet", None, None)
        ]
    );
}

#[cfg(unix)]
#[test]
fn a_service_that_exits_mid_eval_fails_the_eval_at_the_end() {
    let tmp = TempDir::new().unwrap();
    let base = tmp.path();
    let ready = base.join("ready");
    write_setup_fixture(
        base,
        json!({ "hooks": {
            "server": hook("setup", json!({
                "type": "service",
                "command": format!("touch {}; sleep 1; exit 3", ready.display())
            })),
            "server-up": {
                "phase": "setup",
                "needs": ["server"],
                "run": { "type": "wait", "command": format!("test -f {}", ready.display()) }
            },
            "linger": hook("teardown", command("sleep 1.5"))
        } }),
    );

    assert!(!eval(Some(base), EvalOptions::default()).unwrap());
    let service = hook_rows(base)
        .into_iter()
        .find(|row| row["type"] == "service")
        .unwrap();
    assert_eq!(service["stopped"], false);
    assert_eq!(service["exit_status"], 3);
    assert_eq!(logged_outcome(base), ("failed".into(), None));
}

#[cfg(unix)]
#[test]
fn a_failed_teardown_hook_does_not_fail_the_eval() {
    let tmp = TempDir::new().unwrap();
    let base = tmp.path();
    write_setup_fixture(
        base,
        json!({ "hooks": { "cleanup": hook("teardown", command("exit 1")) } }),
    );

    assert!(eval(Some(base), EvalOptions::default()).unwrap());
    assert_eq!(logged_outcome(base), ("passed".into(), None));
}

#[test]
fn stdout_runs_no_setup() {
    let tmp = TempDir::new().unwrap();
    let base = tmp.path();
    let trace = base.join("trace");
    write_setup_fixture(
        base,
        json!({ "hooks": {
            "truncate": hook("setup", command(echo_to("before", &trace))),
            "cleanup": hook("teardown", command(echo_to("after", &trace)))
        } }),
    );

    eval(
        Some(base),
        EvalOptions {
            stdout: true,
            ..Default::default()
        },
    )
    .unwrap();

    assert!(!trace.exists());
}

#[test]
fn dry_run_reports_malformed_setup_without_running_any() {
    let tmp = TempDir::new().unwrap();
    let base = tmp.path();
    let trace = base.join("trace");
    write_setup_fixture(
        base,
        json!({ "hooks": {
            "truncate": hook("setup", command(echo_to("before", &trace))),
            "health": hook("setup", json!({ "type": "wait", "timeout": 30 }))
        } }),
    );

    let error = eval(
        Some(base),
        EvalOptions {
            dry_run: true,
            ..Default::default()
        },
    )
    .unwrap_err()
    .to_string();

    assert!(error.contains("channels.db.hooks.health.run"), "{error}");
    assert!(!trace.exists());
}

#[test]
fn a_scenario_can_clear_a_channels_setup() {
    let tmp = TempDir::new().unwrap();
    let base = tmp.path();
    let trace = base.join("trace");
    write_setup_fixture(
        base,
        json!({ "hooks": { "truncate": hook("setup", command(echo_to("before", &trace))) } }),
    );
    write_scenario(
        base,
        "ci",
        json!({ "channels": { "db": { "hooks": { "truncate": null } } } }),
    );

    eval(
        Some(base),
        EvalOptions {
            scenarios: vec!["ci".into()],
            ..Default::default()
        },
    )
    .unwrap();

    assert!(!trace.exists());
}

fn write_scenario(base: &Path, name: &str, value: serde_json::Value) {
    let dir = base.join(".rngo/scenarios");
    fs::create_dir_all(&dir).unwrap();
    write_yaml(
        dir.join(format!("{name}.yml")),
        &json!({ "type": "merge", "value": value }),
    );
}

#[test]
fn a_scenario_changes_signals() {
    let tmp = TempDir::new().unwrap();
    let base = tmp.path();
    write_prototype_fixture(base);
    fs::create_dir_all(base.join(".rngo/signals")).unwrap();
    write_yaml(
        base.join(".rngo/signals/answer.yml"),
        &json!({ "type": "sql", "query": "SELECT 1" }),
    );
    write_scenario(
        base,
        "ci",
        json!({ "signals": { "answer": { "query": "SELECT 2" } } }),
    );

    eval(
        Some(base),
        EvalOptions {
            scenarios: vec!["ci".into()],
            ..Default::default()
        },
    )
    .unwrap();

    assert_eq!(signal_outcome(base, "answer").0, json!(2));
}

#[test]
fn a_scenario_with_an_unknown_field_fails_even_when_it_is_not_selected() {
    let tmp = TempDir::new().unwrap();
    let base = tmp.path();
    write_prototype_fixture(base);
    write_scenario(base, "ci", json!({ "effects": { "ping": { "limt": 1 } } }));

    let error = eval(
        Some(base),
        EvalOptions {
            dry_run: true,
            ..Default::default()
        },
    )
    .unwrap_err()
    .to_string();

    assert!(
        error.contains("scenarios.ci.value.effects.ping.limt"),
        "{error}"
    );
}

#[test]
fn a_scenario_file_with_no_type_says_where_its_changes_go() {
    let tmp = TempDir::new().unwrap();
    let base = tmp.path();
    write_prototype_fixture(base);
    fs::create_dir_all(base.join(".rngo/scenarios")).unwrap();
    write_yaml(
        base.join(".rngo/scenarios/ci.yml"),
        &json!({ "prototypes": { "late": { "limit": 1 } } }),
    );

    let error = eval(
        Some(base),
        EvalOptions {
            dry_run: true,
            ..Default::default()
        },
    )
    .unwrap_err()
    .to_string();

    assert!(error.contains("missing field `type`"), "{error}");
    assert!(error.contains("move `prototypes` there"), "{error}");
}

#[test]
fn a_parse_or_build_error_under_a_scenario_names_it() {
    for (patch, field) in [
        (
            json!({ "effects": { "ping": { "generator": { "type": "nope" } } } }),
            "effects.ping.generator.type",
        ),
        (
            json!({ "signals": { "bad": { "type": "nope" } } }),
            "signals.bad.type",
        ),
        (
            json!({ "channels": { "extra": { "transport": { "type": "nope" } } } }),
            "channels.extra.transport.type",
        ),
        (
            json!({ "effects": { "ping": { "end": "2023-01-01" } } }),
            "effects.ping",
        ),
    ] {
        let tmp = TempDir::new().unwrap();
        let base = tmp.path();
        write_prototype_fixture(base);
        write_scenario(base, "ci", patch);
        let run = |scenarios: Vec<String>| {
            eval(
                Some(base),
                EvalOptions {
                    scenarios,
                    dry_run: true,
                    ..Default::default()
                },
            )
        };

        assert!(run(vec![]).unwrap());
        let error = run(vec!["ci".into()]).unwrap_err().to_string();
        assert!(error.contains("scenario `ci`"), "{error}");
        assert!(error.contains(field), "{error}");
    }
}

#[test]
fn stdout_keeps_the_format_a_scenario_sets_and_runs_no_setup() {
    let tmp = TempDir::new().unwrap();
    let base = tmp.path();
    let trace = base.join("trace");
    write_setup_fixture(base, json!({}));
    write_scenario(
        base,
        "ci",
        json!({ "channels": { "db": {
            "format": { "type": "csv" },
            "hooks": { "truncate": hook("setup", command(echo_to("before", &trace))) }
        } } }),
    );

    eval(
        Some(base),
        EvalOptions {
            scenarios: vec!["ci".into()],
            stdout: true,
            ..Default::default()
        },
    )
    .unwrap();

    assert!(!trace.exists());
    let rewritten: serde_json::Value = serde_json::from_str(
        &fs::read_to_string(base.join(".rngo/evals/last/spec.rewritten.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(
        rewritten["channels"]["db"],
        json!({ "transport": { "type": "stdout" }, "format": { "type": "csv" } })
    );
    assert!(rewritten.get("scenarios").is_none());
}

/// A spec whose `sign_in` effect runs `echo` through `exec`, printing a session for its user, and
/// whose `action` effect samples a sign-in with its output.
#[cfg(unix)]
fn sign_in_spec(base: &Path) {
    fs::create_dir_all(base.join(".rngo")).unwrap();
    write_yaml(
        base.join(".rngo/spec.yml"),
        &json!({
            "seed": 1,
            "start": "2024-01-01",
            "end": "2024-01-02",
            "channels": {
                "api": {
                    "transport": { "type": "exec" },
                    "format": {
                        "type": "template",
                        "template": "echo signing in; echo '{\"session\": \"{{data.user}}-session\"}'"
                    }
                }
            },
            "effects": {
                "sign_in": {
                    "channel": "api",
                    "trigger": "hz(1, hour)",
                    "generator": {
                        "type": "object",
                        "properties": { "user": { "type": "string", "pattern": "[a-z]{8}" } }
                    }
                },
                "action": {
                    "trigger": "hz(1, hour)",
                    "generator": {
                        "type": "function",
                        "expression": "{'user': sign_in.input.user, 'session': sign_in.output.session}",
                        "variables": {
                            "sign_in": {
                                "type": "reference",
                                "effect": "sign_in",
                                "output": { "parse": "json" }
                            }
                        }
                    }
                }
            }
        }),
    );
}

#[cfg(unix)]
fn action_data(base: &Path) -> Vec<serde_json::Value> {
    let connection = rusqlite::Connection::open(base.join(".rngo/evals/last/log.sqlite")).unwrap();
    connection
        .prepare("SELECT data FROM view_inputs WHERE effect = 'action'")
        .unwrap()
        .query_map([], |row| row.get::<_, String>(0))
        .unwrap()
        .map(|data| serde_json::from_str(&data.unwrap()).unwrap())
        .collect()
}

#[test]
#[cfg(unix)]
fn a_reference_reads_an_exec_inputs_json_output() {
    let tmp = TempDir::new().unwrap();
    let base = tmp.path();
    sign_in_spec(base);

    eval(Some(base), EvalOptions::default()).unwrap();

    let actions = action_data(base);
    assert!(!actions.is_empty());
    for action in actions {
        let user = action["user"].as_str().unwrap();
        assert_eq!(action["session"], format!("{user}-session"));
    }
}

#[test]
#[cfg(unix)]
fn under_stdout_a_reference_with_output_skips_instead_of_failing_the_spec_check() {
    let tmp = TempDir::new().unwrap();
    let base = tmp.path();
    sign_in_spec(base);

    eval(
        Some(base),
        EvalOptions {
            stdout: true,
            ..Default::default()
        },
    )
    .unwrap();

    assert!(action_data(base).is_empty());
}

#[test]
fn dry_run_rejects_a_reference_to_outputs_of_an_effect_with_no_channel() {
    let tmp = TempDir::new().unwrap();
    let base = tmp.path();
    fs::create_dir_all(base.join(".rngo")).unwrap();
    write_yaml(
        base.join(".rngo/spec.yml"),
        &json!({
            "effects": {
                "sign_in": { "generator": { "type": "constant", "value": 1 } },
                "action": {
                    "generator": { "type": "reference", "effect": "sign_in", "output": {} }
                }
            }
        }),
    );

    let error = eval(
        Some(base),
        EvalOptions {
            dry_run: true,
            ..Default::default()
        },
    )
    .unwrap_err();

    let message = error.to_string();
    assert!(
        message.contains("effects.action.generator.output"),
        "{message}"
    );
    assert!(message.contains("has no channel"), "{message}");
}

/// Runs `rngo eval` on `base` with `args`; returns its exit code, stdout and stderr.
fn run_binary(base: &Path, args: &[&str]) -> (i32, String, String) {
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_rngo"))
        .arg("eval")
        .args(args)
        .arg(base)
        .output()
        .unwrap();
    (
        output.status.code().unwrap(),
        String::from_utf8(output.stdout).unwrap(),
        String::from_utf8(output.stderr).unwrap(),
    )
}

/// `text` with each duration, such as `0.3s`, replaced by `T`.
fn without_durations(text: &str) -> String {
    let mut out = String::new();
    let mut rest = text;
    while let Some(start) = rest.find(|c: char| c.is_ascii_digit()) {
        let (before, from) = rest.split_at(start);
        out.push_str(before);
        let end = from
            .find(|c: char| !c.is_ascii_digit() && c != '.')
            .unwrap_or(from.len());
        let (number, after) = from.split_at(end);
        if number.contains('.') && after.starts_with('s') {
            out.push('T');
            rest = &after[1..];
        } else {
            out.push_str(number);
            rest = after;
        }
    }
    out + rest
}

fn write_signals(base: &Path, signals: serde_json::Value) {
    fs::create_dir_all(base.join(".rngo/signals")).unwrap();
    for (key, signal) in signals.as_object().unwrap() {
        write_yaml(base.join(format!(".rngo/signals/{key}.yml")), signal);
    }
}

#[cfg(unix)]
#[test]
fn piped_output_has_a_plain_line_per_hook_change_and_results_on_stdout() {
    let tmp = TempDir::new().unwrap();
    let base = tmp.path();
    write_setup_fixture(
        base,
        json!({ "hooks": {
            "server": hook("setup", json!({ "type": "service", "command": "sleep 30" })),
            "truncate": {
                "phase": "setup",
                "needs": ["server"],
                "run": command("true")
            },
            "cleanup": hook("teardown", command("echo oops >&2; exit 1"))
        } }),
    );
    write_signals(
        base,
        json!({
            "inputs": { "type": "sql", "query": "SELECT COUNT(*) FROM inputs", "expect": "result == 1" },
            "plain": { "type": "sql", "query": "SELECT 5" }
        }),
    );

    let (code, stdout, stderr) = run_binary(base, &["--now", "2024-02-01"]);

    assert_eq!(code, 0, "{stderr}");
    assert_eq!(
        without_durations(&stderr),
        "rngo eval
  seed       1
  now        2024-02-01T00:00:00.000Z
  start      2024-01-01 00:00:00 UTC
  end        2024-01-02 00:00:00 UTC

Setup
  db › server: started
  db › truncate: running
  db › truncate: done (T)

Simulation
  time  2024-01-01 05:36:03
  db    1 input, 0 outputs

Teardown
  db › cleanup: running
  db › cleanup: failed (T)
    (`echo oops >&2; exit 1`) exited with exit status: 1:
    oops
  db › server: stopping
  db › server: stopped
"
    );
    assert_eq!(
        without_durations(&stdout),
        "
Audit
  ✓ inputs  1
  · plain   5

✓ Passed  1 signal passed in T (1 teardown hook failed)
"
    );
}

#[cfg(unix)]
#[test]
fn a_failed_setup_is_explained_once_and_summarized() {
    let tmp = TempDir::new().unwrap();
    let base = tmp.path();
    write_setup_fixture(
        base,
        json!({ "hooks": {
            "migrate": hook("setup", command("echo 'no database' >&2; exit 1")),
            "seed": { "phase": "setup", "needs": ["migrate"], "run": command("true") }
        } }),
    );

    let (code, stdout, stderr) = run_binary(base, &[]);

    assert_eq!(code, 1);
    assert_eq!(stderr.matches("exit status: 1").count(), 1, "{stderr}");
    assert!(stderr.contains("  db › seed: not run\n"), "{stderr}");
    assert!(!stderr.contains("Simulation"), "{stderr}");
    assert_eq!(stdout, "\n✗ Errored  setup failed: db › migrate\n");
}

#[test]
fn failing_signals_are_explained_and_counted() {
    let tmp = TempDir::new().unwrap();
    let base = tmp.path();
    write_setup_fixture(base, json!({}));
    write_signals(
        base,
        json!({
            "broken": { "type": "sql", "query": "SELECT nope" },
            "none": { "type": "sql", "query": "SELECT COUNT(*) FROM inputs", "expect": "result == 0" }
        }),
    );

    let (code, stdout, stderr) = run_binary(base, &[]);

    assert_eq!(code, 1, "{stderr}");
    assert!(stdout.contains("  ! broken  "), "{stdout}");
    assert!(
        stdout.contains("  ✗ none    1  expected `result == 0`\n"),
        "{stdout}"
    );
    assert!(
        without_durations(&stdout).ends_with("\n✗ Failed  1 failed, 1 errored in T\n"),
        "{stdout}"
    );
}

#[cfg(unix)]
#[test]
fn a_service_that_exits_is_named_in_the_summary() {
    let tmp = TempDir::new().unwrap();
    let base = tmp.path();
    let ready = base.join("ready");
    write_setup_fixture(
        base,
        json!({ "hooks": {
            "server": hook("setup", json!({
                "type": "service",
                "command": format!("touch {}; sleep 1; exit 3", ready.display())
            })),
            "up": {
                "phase": "setup",
                "needs": ["server"],
                "run": { "type": "wait", "command": format!("test -f {}", ready.display()) }
            },
            "linger": hook("teardown", command("sleep 1.5"))
        } }),
    );

    let (code, stdout, stderr) = run_binary(base, &[]);

    assert_eq!(code, 1, "{stderr}");
    assert!(
        stderr.contains("  db › server: failed\n    exited with exit status: 3\n"),
        "{stderr}"
    );
    assert_eq!(
        stdout,
        "\n✗ Failed  service `server` exited with exit code 3\n"
    );
}

#[test]
fn stdout_holds_only_inputs_with_the_stdout_flag() {
    let tmp = TempDir::new().unwrap();
    let base = tmp.path();
    write_setup_fixture(base, json!({}));
    write_signals(
        base,
        json!({ "inputs": { "type": "sql", "query": "SELECT COUNT(*) FROM inputs" } }),
    );

    let (code, stdout, stderr) = run_binary(base, &["--stdout"]);

    assert_eq!(code, 0, "{stderr}");
    assert_eq!(stdout, "true\n");
    assert!(
        stderr.contains("\nAudit\n  · inputs  1\n\n✓ Passed  "),
        "{stderr}"
    );
}

#[test]
fn a_dry_run_prints_only_the_header() {
    let tmp = TempDir::new().unwrap();
    let base = tmp.path();
    write_setup_fixture(base, json!({}));

    let (code, stdout, stderr) = run_binary(base, &["--dry-run", "--now", "2024-02-01"]);

    assert_eq!((code, stdout.as_str()), (0, ""));
    assert_eq!(
        stderr,
        "rngo eval\n  seed       1\n  now        2024-02-01T00:00:00.000Z\n  start      2024-01-01 00:00:00 UTC\n  end        2024-01-02 00:00:00 UTC\n"
    );
}

/// A spec whose inputs all depend on `now`, and whose `small` scenario lowers the limit.
fn write_now_fixture(base: &Path) {
    write_random_fixture(
        base,
        json!({
            "start": "now - days(10)",
            "end": "now",
            "scenarios": { "small": {
                "type": "merge",
                "value": { "effects": { "roll": { "limit": 3 } } }
            } }
        }),
    );
}

/// The last eval's ID, `now` and inputs' timestamps and data.
fn last_eval(base: &Path) -> (String, i64, Vec<(i64, String)>) {
    let dir = fs::canonicalize(base.join(".rngo/evals/last")).unwrap();
    let connection = rusqlite::Connection::open(dir.join("log.sqlite")).unwrap();
    let mut statement = connection
        .prepare("SELECT timestamp, data FROM inputs ORDER BY id")
        .unwrap();
    let inputs = statement
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    (
        dir.file_name().unwrap().to_string_lossy().into_owned(),
        metadata_rows(base, "run")[0]["now"].as_i64().unwrap(),
        inputs,
    )
}

#[test]
fn a_given_now_moves_every_relative_bound() {
    let tmp = TempDir::new().unwrap();
    let base = tmp.path();
    write_now_fixture(base);
    let now = parse_now("2024-02-01T10:00:00.1239Z").unwrap();

    eval(
        Some(base),
        EvalOptions {
            now: Some(now),
            ..Default::default()
        },
    )
    .unwrap();

    let (_, logged, inputs) = last_eval(base);
    assert_eq!(logged, now.as_millisecond());
    assert!(!inputs.is_empty());
    let start = logged - 10 * 86_400_000;
    assert!(inputs.iter().all(|(at, _)| (start..=logged).contains(at)));
}

#[test]
fn an_expression_that_rounds_now_uses_the_given_one() {
    let tmp = TempDir::new().unwrap();
    let base = tmp.path();
    write_random_fixture(
        base,
        json!({ "start": "now - hours(now.getHours())", "end": "now + days(5)" }),
    );
    let first = |now: &str| {
        eval(
            Some(base),
            EvalOptions {
                now: Some(parse_now(now).unwrap()),
                ..Default::default()
            },
        )
        .unwrap();
        last_eval(base).2[0].0
    };

    assert_eq!(first("2024-02-01T03:00:00Z"), first("2024-02-01T21:00:00Z"));
}

#[test]
fn an_eval_like_an_earlier_one_repeats_its_inputs() {
    let tmp = TempDir::new().unwrap();
    let base = tmp.path();
    write_now_fixture(base);
    let run = |options: EvalOptions| {
        eval(Some(base), options).unwrap();
        last_eval(base)
    };
    let like = |id: &str| Some(PathBuf::from(id));

    let (id, now, inputs) = run(EvalOptions {
        seed: Some(Seed::Random),
        scenarios: vec!["small".into()],
        ..Default::default()
    });
    assert_eq!(inputs.len(), 3);
    std::thread::sleep(std::time::Duration::from_millis(5));
    let (other, other_now, other_inputs) = run(EvalOptions::default());
    assert_ne!((other_now, &other_inputs), (now, &inputs));

    let repeated = run(EvalOptions {
        like: like(&id),
        ..Default::default()
    });
    assert_eq!((repeated.1, &repeated.2), (now, &inputs));
    let repeated = run(EvalOptions {
        like: like("last"),
        ..Default::default()
    });
    assert_eq!((repeated.1, &repeated.2), (now, &inputs));
    let log = base.join(".rngo/evals").join(&other).join("log.sqlite");
    let repeated = run(EvalOptions {
        like: Some(log),
        ..Default::default()
    });
    assert_eq!((repeated.1, repeated.2), (other_now, other_inputs));

    let reseeded = run(EvalOptions {
        like: like(&id),
        seed: Some(Seed::Fixed(0)),
        ..Default::default()
    });
    assert_eq!((reseeded.1, reseeded.2.len()), (now, 3));
    assert_ne!(reseeded.2, inputs);
    let moved = run(EvalOptions {
        like: like(&id),
        now: Some(Timestamp::UNIX_EPOCH),
        ..Default::default()
    });
    assert_eq!((moved.1, moved.2.len()), (0, 3));
}

#[test]
fn an_eval_that_cant_be_repeated_is_an_error_before_anything_runs() {
    let tmp = TempDir::new().unwrap();
    let base = tmp.path();
    write_now_fixture(base);
    let error = |like: &Path| {
        eval(
            Some(base),
            EvalOptions {
                like: Some(like.into()),
                ..Default::default()
            },
        )
        .unwrap_err()
        .to_string()
    };
    let last = Path::new("last");

    let message = error(last);
    assert!(message.contains("no evals found"), "{message}");
    assert!(!base.join(".rngo/evals").exists());

    eval(
        Some(base),
        EvalOptions {
            scenarios: vec!["small".into()],
            ..Default::default()
        },
    )
    .unwrap();
    write_random_fixture(base, json!({}));
    let message = error(last);
    assert!(
        message.contains("`small`, which the spec no longer has"),
        "{message}"
    );

    let old = TempDir::new().unwrap();
    let log = SqliteLog::in_dir(old.path()).unwrap();
    log.push_metadata(Metadata::new("run").data(json!({ "seed": 1, "scenarios": [] })))
        .unwrap();
    log.commit().unwrap();
    let message = error(old.path());
    assert!(message.contains("rngo 0.46 or older"), "{message}");
}

#[test]
fn now_is_a_date_or_time_but_not_an_expression() {
    let parsed = |text| parse_now(text).map(|now| now.to_string());
    assert_eq!(parsed("2024-01-31").unwrap(), "2024-01-31T00:00:00Z");
    assert_eq!(
        parsed("2024-01-31T10:00:00+02:00").unwrap(),
        "2024-01-31T08:00:00Z"
    );
    for text in [
        "now",
        "now - days(1)",
        "days(1)",
        "1704067200",
        "2024-13-01",
        "",
    ] {
        assert!(parsed(text).is_err(), "{text}");
    }
}
