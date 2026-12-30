// Some tests rely on POSIX shell features and are unix-only, leaving their helpers unused on Windows.
#![cfg_attr(windows, allow(dead_code))]

use rngo::{Level, LogWriter, Metadata, Output, SqliteLog};
use rngo_cli::audit::{Format, export, export_schema};
use rngo_cli::eval::{EvalOptions, Seed, eval};
use serde_json::{Value, json};
use std::fs;
use std::path::{Path, PathBuf};
use tempfile::TempDir;

/// Checks `value` against `schema`, a part of `root`. It knows only the keywords the export's
/// schema uses, and panics on any other.
fn check(root: &Value, schema: &Value, value: &Value, at: &str) -> Result<(), String> {
    if schema == &json!(true) {
        return Ok(());
    }
    for (keyword, expected) in schema.as_object().unwrap() {
        let valid = match keyword.as_str() {
            "$schema" | "$defs" | "title" | "description" | "format" => true,
            "$ref" => {
                let target = expected.as_str().unwrap().strip_prefix('#').unwrap();
                check(root, root.pointer(target).unwrap(), value, at)?;
                true
            }
            "type" => {
                let types = match expected {
                    Value::Array(types) => types.clone(),
                    single => vec![single.clone()],
                };
                types.iter().any(|name| match name.as_str().unwrap() {
                    "null" => value.is_null(),
                    "string" => value.is_string(),
                    "integer" => value.is_u64() || value.is_i64(),
                    "array" => value.is_array(),
                    "object" => value.is_object(),
                    other => panic!("unknown type {other}"),
                })
            }
            "properties" => {
                for (name, property) in expected.as_object().unwrap() {
                    if let Some(value) = value.get(name) {
                        check(root, property, value, &format!("{at}.{name}"))?;
                    }
                }
                // Undescribed fields are allowed to readers, but the export shouldn't have any.
                let names = value.as_object().unwrap().keys();
                names.clone().all(|name| expected.get(name).is_some())
            }
            "required" => {
                let names = expected.as_array().unwrap();
                names
                    .iter()
                    .all(|name| value.get(name.as_str().unwrap()).is_some())
            }
            "items" => {
                for (i, item) in value.as_array().into_iter().flatten().enumerate() {
                    check(root, expected, item, &format!("{at}[{i}]"))?;
                }
                true
            }
            "minimum" => value
                .as_i64()
                .is_none_or(|n| n >= expected.as_i64().unwrap()),
            "const" => value == expected,
            "enum" => expected.as_array().unwrap().contains(value),
            "oneOf" => {
                let options = expected.as_array().unwrap().iter();
                options
                    .filter(|option| check(root, option, value, at).is_ok())
                    .count()
                    == 1
            }
            other => panic!("unknown keyword {other}"),
        };
        if !valid {
            return Err(format!("{at}: {value} fails {keyword}: {expected}"));
        }
    }
    Ok(())
}

/// The JSON export of `eval`, checked against its schema.
fn json_export(project: &Path, eval: impl AsRef<Path>) -> Value {
    let text = export(project, eval.as_ref(), Format::Json).unwrap();
    let value = serde_json::from_str(&text).unwrap();
    let schema = export_schema();
    check(&schema, &schema, &value, "$").unwrap();
    value
}

fn error(project: &Path, eval: impl AsRef<Path>) -> String {
    export(project, eval.as_ref(), Format::Json)
        .unwrap_err()
        .to_string()
}

fn write_spec(base: &Path, spec: &Value) {
    fs::create_dir_all(base.join(".rngo")).unwrap();
    fs::write(
        base.join(".rngo/spec.yml"),
        serde_yaml::to_string(spec).unwrap(),
    )
    .unwrap();
}

/// A spec with one passing signal that sends no input anywhere.
fn write_small_spec(base: &Path) {
    write_spec(
        base,
        &json!({
            "seed": 5,
            "start": "2024-01-01",
            "end": "2024-01-04",
            "effects": {
                "ping": {
                    "trigger": "hz(1, day)",
                    "limit": 2,
                    "generator": { "type": "constant", "value": "x" }
                }
            },
            "signals": {
                "sent": {
                    "type": "sql",
                    "query": "SELECT count(*) FROM inputs",
                    "expect": "result == 2"
                }
            }
        }),
    );
}

/// The directory of the only eval in `base`.
fn only_eval(base: &Path) -> PathBuf {
    let evals = fs::read_dir(base.join(".rngo/evals")).unwrap();
    let mut dirs = evals
        .map(|entry| entry.unwrap().path())
        .filter(|path| !path.ends_with("last"));
    let dir = dirs.next().unwrap();
    assert!(dirs.next().is_none());
    dir
}

/// Makes a log in `base`, for an eval called `made`, and returns its directory.
fn make_log(base: &Path, fill: impl Fn(&SqliteLog)) -> PathBuf {
    let dir = base.join("made");
    fs::create_dir_all(&dir).unwrap();
    let log = SqliteLog::in_dir(&dir).unwrap();
    fill(&log);
    log.commit().unwrap();
    dir
}

fn file_names(dir: &Path) -> Vec<String> {
    let mut names: Vec<_> = fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    names
}

#[test]
fn committed_schema_is_up_to_date() {
    let path =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../schema/audit-export/v1.schema.json");
    let expected = serde_json::to_string_pretty(&export_schema()).unwrap() + "\n";
    if std::env::var_os("UPDATE_SCHEMA").is_some() {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, &expected).unwrap();
    } else {
        let actual = fs::read_to_string(&path)
            .unwrap_or_default()
            .replace("\r\n", "\n");
        assert_eq!(actual, expected, "out of date; run `just schema`");
    }
}

#[test]
fn an_eval_is_found_by_id_directory_or_log() {
    let tmp = TempDir::new().unwrap();
    let base = tmp.path();
    write_small_spec(base);
    assert!(
        eval(
            Some(base),
            EvalOptions {
                seed: Some(Seed::Fixed(u64::MAX)),
                ..Default::default()
            }
        )
        .unwrap()
    );
    let dir = only_eval(base);
    let files = file_names(&dir);

    let last = json_export(base, "last");
    let id = dir.file_name().unwrap();
    assert_eq!(last["eval"]["id"], id.to_str().unwrap());
    assert_eq!(last["eval"]["status"], "passed");
    assert_eq!(last["eval"]["seed"], u64::MAX);
    assert_eq!(last["eval"]["scenarios"], json!([]));
    assert!(last["eval"]["started_at"].is_string() && last["eval"]["ended_at"].is_string());
    assert_eq!(
        last["effects"],
        json!([{ "name": "ping", "inputs": 2, "failed": 0 }])
    );
    assert_eq!(
        last["signals"],
        json!([{
            "name": "sent",
            "status": "passed",
            "value": 2,
            "expectation": "result == 2",
            "error": null
        }])
    );

    let elsewhere = TempDir::new().unwrap();
    assert_eq!(json_export(base, id), last);
    assert_eq!(json_export(elsewhere.path(), &dir), last);
    assert_eq!(json_export(elsewhere.path(), dir.join("log.sqlite")), last);
    assert_eq!(file_names(&dir), files, "exporting leaves no files behind");
}

#[test]
fn an_eval_that_isnt_there_is_an_error() {
    let tmp = TempDir::new().unwrap();
    let base = tmp.path();
    assert!(error(base, "last").contains("no evals found"));
    assert!(error(base, "nope").contains("nope: no such eval"));
    assert!(error(base, base).contains("no log.sqlite found"));

    let not_a_log = base.join("not-a-log");
    fs::write(&not_a_log, "some text that is not a database").unwrap();
    assert!(error(base, &not_a_log).contains("not-a-log"));

    let dir = make_log(base, |_| {});
    let connection = rusqlite::Connection::open(dir.join("log.sqlite")).unwrap();
    connection.pragma_update(None, "user_version", 99).unwrap();
    drop(connection);
    assert!(error(base, &dir).contains("unsupported log version 99"));
}

#[test]
fn a_log_that_says_nothing_about_its_run_is_unknown() {
    let tmp = TempDir::new().unwrap();
    let dir = make_log(tmp.path(), |_| {});

    let export_json = json_export(tmp.path(), &dir);
    assert_eq!(
        export_json["eval"],
        json!({
            "id": "made",
            "status": "unknown",
            "error": null,
            "seed": null,
            "scenarios": null,
            "started_at": null,
            "ended_at": null
        })
    );

    let markdown = export(tmp.path(), &dir, Format::Markdown).unwrap();
    assert!(markdown.starts_with("# Eval has no recorded ending\n"));
    assert!(markdown.contains("may be incomplete"), "{markdown}");
}

#[test]
fn a_log_that_is_still_open_can_be_exported() {
    let tmp = TempDir::new().unwrap();
    let log = SqliteLog::in_dir(tmp.path()).unwrap();
    log.push_metadata(Metadata::new("run").data(json!({ "seed": 3, "scenarios": ["a"] })))
        .unwrap();
    log.commit().unwrap();

    let running = json_export(tmp.path(), tmp.path());
    assert_eq!(running["eval"]["status"], "unknown");
    assert_eq!(running["eval"]["seed"], 3);
    assert_eq!(running["eval"]["scenarios"], json!(["a"]));
}

#[test]
#[cfg(unix)]
fn a_log_in_a_read_only_directory_can_be_exported() {
    use std::os::unix::fs::PermissionsExt;
    let tmp = TempDir::new().unwrap();
    let dir = make_log(tmp.path(), |_| {});
    let log = dir.join("log.sqlite");
    fs::set_permissions(&log, fs::Permissions::from_mode(0o444)).unwrap();
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o555)).unwrap();

    let result = export(tmp.path(), &dir, Format::Json);

    fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).unwrap();
    result.unwrap();
}

#[test]
fn long_lists_and_texts_are_cut_short() {
    let tmp = TempDir::new().unwrap();
    let dir = make_log(tmp.path(), |log| {
        for i in 0..60 {
            let text = format!("{i} {}", "x".repeat(1000));
            log.push_output(Output::new("api", Level::Error, text))
                .unwrap();
        }
        log.push_output(Output::new("api", Level::Info, "fine"))
            .unwrap();
    });

    let export_json = json_export(tmp.path(), &dir);
    let outputs = &export_json["failures"]["outputs"];
    assert_eq!(outputs["total"], 60);
    assert_eq!(outputs["items"].as_array().unwrap().len(), 50);
    let first = outputs["items"][0]["error"].as_str().unwrap();
    assert!(first.starts_with("0 xxx") && first.ends_with("x…"));
    assert_eq!(first.chars().count(), 501);
    assert_eq!(
        export_json["outputs"],
        json!([
            { "channel": "api", "level": "error", "count": 60 },
            { "channel": "api", "level": "info", "count": 1 }
        ])
    );

    let markdown = export(tmp.path(), &dir, Format::Markdown).unwrap();
    assert!(
        markdown.contains("## Other errors (first 50 of 60)"),
        "{markdown}"
    );
}

/// Runs an eval where `visit` sends `/ok`, whose command only warns on stderr, and `/bad`, whose
/// command fails; a teardown hook fails too.
#[cfg(unix)]
fn failing_eval(base: &Path) {
    write_spec(
        base,
        &json!({
            "seed": 1,
            "start": "2024-01-01",
            "end": "2024-01-10",
            "channels": {
                "browser": {
                    "transport": { "type": "exec" },
                    "format": {
                        "type": "template",
                        "template": "echo 'a | <b>' >&2; test {{data.page}} = /ok"
                    },
                    "hooks": {
                        "cleanup": {
                            "phase": "teardown",
                            "run": { "type": "command", "command": "echo 'no db' >&2; exit 4" }
                        }
                    }
                }
            },
            "effects": {
                "visit.ok": {
                    "channel": "browser",
                    "limit": 2,
                    "trigger": "hz(1, day)",
                    "generator": { "type": "constant", "value": { "page": "/ok" } }
                },
                "visit.bad": {
                    "channel": "browser",
                    "limit": 1,
                    "trigger": "hz(1, day)",
                    "generator": { "type": "constant", "value": { "page": "/bad" } }
                }
            },
            "signals": {
                "count": { "type": "sql", "query": "SELECT count(*) FROM inputs" },
                "none": {
                    "type": "sql",
                    "query": "SELECT count(*) FROM inputs",
                    "expect": "result == 0"
                },
                "broken": { "type": "sql", "query": "SELECT nope" }
            }
        }),
    );
    assert!(!eval(Some(base), EvalOptions::default()).unwrap());
}

#[test]
#[cfg(unix)]
fn failures_come_with_what_caused_them() {
    let tmp = TempDir::new().unwrap();
    failing_eval(tmp.path());

    let export_json = json_export(tmp.path(), "last");
    assert_eq!(export_json["eval"]["status"], "failed");
    assert_eq!(
        export_json["effects"],
        json!([
            { "name": "visit.bad", "inputs": 1, "failed": 1 },
            { "name": "visit.ok", "inputs": 2, "failed": 0 }
        ])
    );

    let inputs = &export_json["failures"]["inputs"];
    assert_eq!(inputs["total"], 1);
    let input = &inputs["items"][0];
    assert_eq!(input["effect"], "visit.bad");
    assert_eq!(input["channel"], "browser");
    let data: Value = serde_json::from_str(input["data"].as_str().unwrap()).unwrap();
    assert_eq!(data, json!({ "page": "/bad" }));
    assert_eq!(input["errors"]["total"], 2);
    assert_eq!(input["errors"]["items"][0], "a | <b>");

    let hooks = &export_json["failures"]["hooks"];
    assert_eq!(hooks["total"], 1);
    let hook = &hooks["items"][0];
    assert_eq!(hook["channel"], "browser");
    assert_eq!(hook["hook"], "cleanup");
    assert_eq!(hook["type"], "command");
    assert_eq!(hook["phase"], "teardown");
    assert_eq!(hook["reason"], "exited with 4");
    assert_eq!(hook["errors"]["items"][0], "no db");
    assert_eq!(export_json["failures"]["outputs"]["total"], 0);

    let signals: Vec<_> = export_json["signals"]
        .as_array()
        .unwrap()
        .iter()
        .map(|signal| (signal["name"].as_str(), signal["status"].as_str()))
        .collect();
    assert!(signals.contains(&(Some("count"), Some("unchecked"))));
    assert!(signals.contains(&(Some("none"), Some("failed"))));
    assert!(signals.contains(&(Some("broken"), Some("errored"))));
}

#[test]
#[cfg(unix)]
fn markdown_shows_the_same_results_without_breaking_its_tables() {
    let tmp = TempDir::new().unwrap();
    failing_eval(tmp.path());

    let markdown = export(tmp.path(), Path::new("last"), Format::Markdown).unwrap();
    for expected in [
        "# Eval failed\n",
        "| none | **failed** | 3 | result == 0 |",
        "## Failed inputs (1)",
        "| visit.bad | {\"page\":\"/bad\"} | a \\| &lt;b&gt;<br>command exited with",
        "| browser | cleanup | teardown | exited with 4 | no db<br>",
        "| visit.ok | 2 | 0 |",
    ] {
        assert!(markdown.contains(expected), "{expected}\n---\n{markdown}");
    }
    assert!(!markdown.contains("Other errors"), "{markdown}");
}

/// The class, name and problem's tag of each test case in the JUnit export of the last eval.
fn junit_cases(base: &Path) -> Vec<(String, String, Option<String>)> {
    let xml = export(base, Path::new("last"), Format::Junit).unwrap();
    let document = roxmltree::Document::parse(&xml).unwrap();
    let cases = document
        .descendants()
        .filter(|node| node.has_tag_name("testcase"));
    cases
        .map(|case| {
            let problem = case
                .children()
                .find(|node| node.has_tag_name("failure") || node.has_tag_name("error"));
            (
                case.attribute("classname").unwrap().to_string(),
                case.attribute("name").unwrap().to_string(),
                problem.map(|node| node.tag_name().name().to_string()),
            )
        })
        .collect()
}

#[test]
#[cfg(unix)]
fn junit_has_a_case_for_the_eval_and_each_signal() {
    let tmp = TempDir::new().unwrap();
    failing_eval(tmp.path());

    let mut cases = junit_cases(tmp.path());
    cases.sort();
    let case = |class: &str, name: &str, problem: Option<&str>| {
        (class.into(), name.into(), problem.map(Into::into))
    };
    assert_eq!(
        cases,
        [
            case("rngo.eval", "eval", None),
            case("rngo.signal", "broken", Some("error")),
            case("rngo.signal", "count", None),
            case("rngo.signal", "none", Some("failure")),
        ]
    );
}

#[test]
#[cfg(unix)]
fn an_exited_service_or_failed_setup_shows_in_junit() {
    for (run, status, problem) in [
        (
            json!({ "type": "service", "command": "sleep 0.3; echo 'port in use' >&2; exit 3" }),
            "failed",
            "failure",
        ),
        (
            json!({ "type": "command", "command": "exit 3" }),
            "errored",
            "error",
        ),
    ] {
        let tmp = TempDir::new().unwrap();
        let spec = json!({
            "start": "2024-01-01",
            "end": "2024-01-10",
            "channels": {
                "api": {
                    "transport": { "type": "exec" },
                    "format": { "type": "template", "template": "sleep 1" },
                    "hooks": { "serve": { "phase": "setup", "run": run } }
                }
            },
            "effects": {
                "ping": {
                    "channel": "api",
                    "limit": 1,
                    "trigger": "hz(1, day)",
                    "generator": { "type": "constant", "value": "x" }
                }
            }
        });
        write_spec(tmp.path(), &spec);
        assert!(!eval(Some(tmp.path()), EvalOptions::default()).unwrap_or(false));

        let json = json_export(tmp.path(), "last");
        assert_eq!(json["eval"]["status"], status);
        assert_eq!(json["failures"]["hooks"]["items"][0]["type"], run["type"]);
        let expected = ("rngo.eval".into(), "eval".into(), Some(problem.into()));
        assert_eq!(junit_cases(tmp.path()), [expected]);
    }
}

#[test]
#[cfg(unix)]
fn without_exec_rows_an_error_output_marks_its_input_failed() {
    let tmp = TempDir::new().unwrap();
    failing_eval(tmp.path());
    let log = only_eval(tmp.path()).join("log.sqlite");
    let connection = rusqlite::Connection::open(log).unwrap();
    connection
        .execute("DELETE FROM metadata WHERE type = 'exec'", [])
        .unwrap();
    drop(connection);

    let inputs = json_export(tmp.path(), "last")["failures"]["inputs"].clone();
    assert_eq!(inputs["total"], 3);
    assert_eq!(inputs["items"][0]["channel"], "browser");
}

#[test]
fn the_command_prints_only_the_export_and_exits_0_for_a_failed_eval() {
    let tmp = TempDir::new().unwrap();
    let base = tmp.path();
    let run = |args: &[&str]| {
        let output = std::process::Command::new(env!("CARGO_BIN_EXE_rngo"))
            .args(args)
            .current_dir(base)
            .output()
            .unwrap();
        (
            output.status.code().unwrap(),
            String::from_utf8(output.stdout).unwrap(),
            String::from_utf8(output.stderr).unwrap(),
        )
    };

    let (code, stdout, stderr) = run(&["audit", "export"]);
    assert_eq!((code, stdout.as_str()), (1, ""));
    assert!(stderr.starts_with("error: "), "{stderr}");

    write_small_spec(base);
    assert_eq!(run(&["eval", "--limit", "1"]).0, 1);

    let (code, stdout, stderr) = run(&["audit", "export"]);
    assert_eq!((code, stderr.as_str()), (0, ""));
    let export: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(export["eval"]["status"], "failed");

    let (code, stdout, _) = run(&["audit", "export", "--format", "markdown", "--eval", "last"]);
    assert_eq!(code, 0);
    assert!(stdout.starts_with("# Eval failed\n"), "{stdout}");

    let (code, stdout, _) = run(&["audit", "export", "--format", "junit"]);
    assert_eq!(code, 0);
    assert!(stdout.starts_with("<?xml version=\"1.0\""), "{stdout}");

    let (code, stdout, _) = run(&["audit", "export", "--format", "xml"]);
    assert_eq!((code, stdout.as_str()), (2, ""));
}
