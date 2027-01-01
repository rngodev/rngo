//! Writes an [`Export`] as JUnit XML: a test case for the eval and one for each signal.

use super::{Eval, Export, HookType, Signal, SignalStatus, Status, cut, duration, value_text};
use console::strip_ansi_codes;

/// What a test case found wrong.
enum Problem {
    /// It ran, and the result was wrong.
    Failure { message: String, details: String },
    /// It couldn't run to its end.
    Error(String),
}

struct Case<'a> {
    class: &'static str,
    name: &'a str,
    /// How long it took, in seconds.
    time: Option<f64>,
    problem: Option<Problem>,
    output: Option<String>,
}

pub(super) fn render(export: &Export) -> String {
    let eval = &export.eval;
    let mut cases = vec![Case {
        class: "rngo.eval",
        name: "eval",
        time: duration(eval),
        problem: eval_problem(export),
        output: None,
    }];
    cases.extend(export.signals.iter().map(signal_case));

    let count = |matches: fn(&Problem) -> bool| {
        let problems = cases.iter().filter_map(|case| case.problem.as_ref());
        problems.filter(|problem| matches(problem)).count()
    };
    let mut totals = format!(
        r#" tests="{}" failures="{}" errors="{}""#,
        cases.len(),
        count(|problem| matches!(problem, Problem::Failure { .. })),
        count(|problem| matches!(problem, Problem::Error(_))),
    );
    totals.push_str(&time(duration(eval)));
    let started_at = eval
        .started_at
        .as_ref()
        .map(|at| format!(r#" timestamp="{}""#, escape(at)))
        .unwrap_or_default();

    let mut out = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<testsuites{totals}>\n  \
         <testsuite name=\"rngo eval\"{totals}{started_at}>\n"
    );
    out.push_str(&properties(eval));
    for case in &cases {
        out.push_str(&test_case(case));
    }
    out.push_str("  </testsuite>\n</testsuites>\n");
    out
}

/// Why the eval itself failed, or `None` if it passed or only its signals failed.
fn eval_problem(export: &Export) -> Option<Problem> {
    let eval = &export.eval;
    let with_error = |text: &str| match &eval.error {
        Some(error) => format!("{text}: {error}"),
        None => text.to_string(),
    };
    match eval.status {
        Status::Passed => None,
        Status::Errored => Some(Problem::Error(with_error("the eval broke"))),
        Status::Stopped => Some(Problem::Error(with_error("the eval was stopped early"))),
        Status::Unknown => Some(Problem::Error(
            "the eval has no recorded ending: it was killed, is still running, or ran with an \
             older rngo"
                .to_string(),
        )),
        Status::Failed => {
            let hooks = &export.failures.hooks.items;
            let (mut messages, mut details) = (vec![], vec![]);
            for hook in hooks.iter().filter(|hook| hook.kind == HookType::Service) {
                let message = format!(
                    "service `{}` of channel `{}` {}",
                    hook.hook, hook.channel, hook.reason
                );
                details.push(message.clone());
                details.extend(hook.errors.items.iter().cloned());
                messages.push(message);
            }
            let signal_failed = export.signals.iter().any(|signal| {
                matches!(signal.status, SignalStatus::Failed | SignalStatus::Errored)
            });
            if messages.is_empty() {
                if signal_failed {
                    return None;
                }
                let message = "the eval failed, but its log doesn't say why".to_string();
                messages.push(message.clone());
                details.push(message);
            }
            Some(Problem::Failure {
                message: messages.join("; "),
                details: details.join("\n"),
            })
        }
    }
}

fn signal_case(signal: &Signal) -> Case<'_> {
    let value = cut(&value_text(&signal.value));
    let problem = match signal.status {
        SignalStatus::Passed | SignalStatus::Unchecked => None,
        SignalStatus::Failed => {
            let expectation = signal.expectation.as_deref().unwrap_or_default();
            let message = format!("expected `{expectation}`, got `{value}`");
            Some(Problem::Failure {
                details: message.clone(),
                message,
            })
        }
        SignalStatus::Errored => Some(Problem::Error(match &signal.error {
            Some(error) => cut(error),
            None => "the signal couldn't be evaluated".to_string(),
        })),
    };
    Case {
        class: "rngo.signal",
        name: &signal.name,
        time: None,
        output: (signal.status == SignalStatus::Unchecked).then(|| format!("result: {value}")),
        problem,
    }
}

fn properties(eval: &Eval) -> String {
    let mut properties = vec![("eval", eval.id.clone())];
    if let Some(seed) = eval.seed {
        properties.push(("seed", seed.to_string()));
    }
    if let Some(now) = &eval.now {
        properties.push(("now", now.clone()));
    }
    if let Some(scenarios) = eval.scenarios.as_ref().filter(|names| !names.is_empty()) {
        properties.push(("scenarios", scenarios.join(", ")));
    }
    let mut out = "    <properties>\n".to_string();
    for (name, value) in properties {
        let value = escape(&value);
        out.push_str(&format!(
            "      <property name=\"{name}\" value=\"{value}\"/>\n"
        ));
    }
    out + "    </properties>\n"
}

fn test_case(case: &Case) -> String {
    let start = format!(
        "    <testcase classname=\"{}\" name=\"{}\"{}",
        case.class,
        escape(case.name),
        time(case.time)
    );
    let mut children = String::new();
    // Tools differ in whether they show the message or the text, so both say what went wrong.
    let mut problem = |tag: &str, message: &str, details: &str| {
        children.push_str(&format!(
            "      <{tag} message=\"{}\">{}</{tag}>\n",
            escape(message),
            escape(details)
        ));
    };
    match &case.problem {
        Some(Problem::Failure { message, details }) => problem("failure", message, details),
        Some(Problem::Error(message)) => problem("error", message, message),
        None => {}
    }
    if let Some(output) = &case.output {
        let output = escape(output);
        children.push_str(&format!("      <system-out>{output}</system-out>\n"));
    }
    if children.is_empty() {
        return start + "/>\n";
    }
    format!("{start}>\n{children}    </testcase>\n")
}

/// A `time` attribute, or nothing if the time isn't known.
fn time(seconds: Option<f64>) -> String {
    seconds
        .map(|seconds| format!(r#" time="{seconds:.3}""#))
        .unwrap_or_default()
}

/// `text` for an attribute or an element, without the characters XML can't hold.
fn escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in strip_ansi_codes(text).chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\n' => out.push_str("&#10;"),
            '\t' => out.push_str("&#9;"),
            '\u{fffe}' | '\u{ffff}' => {}
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::super::{Capped, EXPORT_VERSION, FailedHook, Failures};
    use super::*;
    use roxmltree::{Document, Node};
    use serde_json::{Value, json};

    fn none<T>() -> Capped<T> {
        Capped {
            total: 0,
            items: vec![],
        }
    }

    fn export(status: Status, signals: Vec<Signal>) -> Export {
        Export {
            version: EXPORT_VERSION,
            eval: Eval {
                id: "made".into(),
                status,
                error: None,
                seed: Some(7),
                now: Some("2024-01-01T12:00:00Z".into()),
                scenarios: Some(vec!["small".into(), "ci".into()]),
                started_at: Some("2024-01-01T00:00:00Z".into()),
                ended_at: Some("2024-01-01T00:00:01.25Z".into()),
            },
            signals,
            failures: Failures {
                inputs: none(),
                hooks: none(),
                outputs: none(),
            },
            effects: vec![],
            outputs: vec![],
        }
    }

    fn signal(name: &str, status: SignalStatus, value: Value) -> Signal {
        let checked = matches!(status, SignalStatus::Passed | SignalStatus::Failed);
        Signal {
            name: name.into(),
            status,
            value,
            expectation: checked.then(|| "result == 0".into()),
            error: (status == SignalStatus::Errored).then(|| "no such column".into()),
        }
    }

    fn hook(kind: HookType, errors: &[&str]) -> FailedHook {
        FailedHook {
            channel: "api".into(),
            hook: "serve".into(),
            kind,
            phase: "setup".into(),
            reason: "exited with 1 before the eval finished".into(),
            errors: Capped {
                total: errors.len() as u64,
                items: errors.iter().map(ToString::to_string).collect(),
            },
        }
    }

    /// Each test case's class and name, then its problem's tag, message and text.
    type Found = Vec<(String, Option<(String, String, String)>)>;

    /// Parses what `export` renders as, checking its totals against its test cases.
    fn cases(export: &Export) -> Found {
        let xml = render(export);
        let document = Document::parse(&xml).unwrap();
        let suite = document.root_element().first_element_child().unwrap();
        let count = |tag: &str| {
            let nodes = suite.descendants().filter(|node| node.has_tag_name(tag));
            nodes.count().to_string()
        };
        for node in [document.root_element(), suite] {
            assert_eq!(node.attribute("tests").unwrap(), count("testcase"));
            assert_eq!(node.attribute("failures").unwrap(), count("failure"));
            assert_eq!(node.attribute("errors").unwrap(), count("error"));
        }
        let problem = |case: Node| {
            let node = case
                .children()
                .find(|node| node.has_tag_name("failure") || node.has_tag_name("error"))?;
            Some((
                node.tag_name().name().to_string(),
                node.attribute("message").unwrap().to_string(),
                node.text().unwrap().to_string(),
            ))
        };
        suite
            .children()
            .filter(|node| node.has_tag_name("testcase"))
            .map(|case| {
                let (class, name) = (case.attribute("classname"), case.attribute("name"));
                (
                    format!("{}/{}", class.unwrap(), name.unwrap()),
                    problem(case),
                )
            })
            .collect()
    }

    /// The problem of the eval's own test case.
    fn eval_case(export: &Export) -> Option<(String, String, String)> {
        let (name, problem) = cases(export).remove(0);
        assert_eq!(name, "rngo.eval/eval");
        problem
    }

    #[test]
    fn renders_the_whole_file() {
        let signals = vec![
            signal("failed-posts", SignalStatus::Failed, json!(3)),
            signal("posts", SignalStatus::Unchecked, json!(5)),
        ];
        let expected = r#"<?xml version="1.0" encoding="UTF-8"?>
<testsuites tests="3" failures="1" errors="0" time="1.250">
  <testsuite name="rngo eval" tests="3" failures="1" errors="0" time="1.250" timestamp="2024-01-01T00:00:00Z">
    <properties>
      <property name="eval" value="made"/>
      <property name="seed" value="7"/>
      <property name="now" value="2024-01-01T12:00:00Z"/>
      <property name="scenarios" value="small, ci"/>
    </properties>
    <testcase classname="rngo.eval" name="eval" time="1.250"/>
    <testcase classname="rngo.signal" name="failed-posts">
      <failure message="expected `result == 0`, got `3`">expected `result == 0`, got `3`</failure>
    </testcase>
    <testcase classname="rngo.signal" name="posts">
      <system-out>result: 5</system-out>
    </testcase>
  </testsuite>
</testsuites>
"#;
        assert_eq!(render(&export(Status::Failed, signals)), expected);
    }

    #[test]
    fn each_signal_status_has_its_result() {
        let found = cases(&export(
            Status::Failed,
            vec![
                signal("eval", SignalStatus::Passed, json!(0)),
                signal("b", SignalStatus::Failed, json!("x")),
                signal("c", SignalStatus::Errored, Value::Null),
                signal("d", SignalStatus::Unchecked, Value::Null),
            ],
        ));
        let failure = "expected `result == 0`, got `x`".to_string();
        let error = "no such column".to_string();
        assert_eq!(
            found,
            [
                ("rngo.eval/eval".to_string(), None),
                ("rngo.signal/eval".to_string(), None),
                (
                    "rngo.signal/b".to_string(),
                    Some(("failure".to_string(), failure.clone(), failure))
                ),
                (
                    "rngo.signal/c".to_string(),
                    Some(("error".to_string(), error.clone(), error))
                ),
                ("rngo.signal/d".to_string(), None),
            ]
        );
    }

    #[test]
    fn an_eval_that_didnt_finish_is_an_error() {
        assert_eq!(eval_case(&export(Status::Passed, vec![])), None);
        for (status, expected) in [
            (Status::Errored, "the eval broke: no server"),
            (Status::Stopped, "the eval was stopped early: no server"),
            (Status::Unknown, "the eval has no recorded ending"),
        ] {
            let passing = signal("a", SignalStatus::Passed, json!(0));
            let mut export = export(status, vec![passing]);
            export.eval.error = Some("no server".into());
            let (tag, message, _) = eval_case(&export).unwrap();
            assert_eq!(tag, "error");
            assert!(message.starts_with(expected), "{message}");
        }
    }

    #[test]
    fn an_exited_service_fails_the_eval_and_a_failed_command_doesnt() {
        for signal_status in [SignalStatus::Passed, SignalStatus::Failed] {
            let mut export = export(Status::Failed, vec![signal("a", signal_status, json!(1))]);
            export.failures.hooks.items = vec![
                hook(HookType::Command, &["ignored"]),
                hook(HookType::Service, &["port in use"]),
            ];
            let (tag, message, text) = eval_case(&export).unwrap();
            let expected =
                "service `serve` of channel `api` exited with 1 before the eval finished";
            assert_eq!((tag.as_str(), message.as_str()), ("failure", expected));
            assert_eq!(text, format!("{expected}\nport in use"));
        }

        let failed = signal("a", SignalStatus::Failed, json!(1));
        let mut export = export(Status::Failed, vec![failed]);
        export.failures.hooks.items = vec![hook(HookType::Command, &[])];
        assert_eq!(eval_case(&export), None);
    }

    #[test]
    fn a_failed_eval_is_never_all_passes() {
        let passed = signal("a", SignalStatus::Passed, json!(0));
        let (tag, message, _) = eval_case(&export(Status::Failed, vec![passed])).unwrap();
        assert_eq!(tag, "failure");
        assert!(message.contains("doesn't say why"), "{message}");
    }

    #[test]
    fn awkward_text_survives_parsing() {
        let awkward = "a \"b\" <c> & 'd' ]]>\n\t\u{1b}[31mred\u{1b}[0m \u{0}\u{8}\u{ffff}é😀";
        let clean = "a \"b\" <c> & 'd' ]]>\n\tred é😀";
        let mut signals = vec![
            signal(awkward, SignalStatus::Failed, json!(awkward)),
            signal("broken", SignalStatus::Errored, Value::Null),
        ];
        signals[1].error = Some(awkward.into());
        let mut export = export(Status::Errored, signals);
        export.eval.error = Some(awkward.into());
        export.eval.id = awkward.into();

        let found = cases(&export);
        assert_eq!(
            found[0].1.as_ref().unwrap().1,
            format!("the eval broke: {clean}")
        );
        assert_eq!(found[1].0, format!("rngo.signal/{clean}"));
        let got = format!("expected `result == 0`, got `{clean}`");
        let (_, message, text) = found[1].1.as_ref().unwrap();
        assert_eq!((message, text), (&got, &got));
        let (_, message, text) = found[2].1.as_ref().unwrap();
        assert_eq!((message.as_str(), text.as_str()), (clean, clean));
    }
}
