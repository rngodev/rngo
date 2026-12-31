#![cfg(unix)]

use rngo::hooks::{Hook, HookStatus, Hooks, Phase, Run};
use rngo::{
    Dialect, EffectKey, ExecRun, LogError, LogWriter, Metadata, Output, ProxyBuilder, StopHandle,
    spec,
};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[derive(Debug, Default)]
struct Recording {
    outputs: Mutex<Vec<Output>>,
    metadata: Mutex<Vec<Metadata>>,
}

impl LogWriter for Recording {
    fn push_input(&self, _input: rngo::Input) -> Result<(), LogError> {
        Ok(())
    }
    fn push_output(&self, output: Output) -> Result<(), LogError> {
        self.outputs.lock().unwrap().push(output);
        Ok(())
    }
    fn push_metadata(&self, metadata: Metadata) -> Result<(), LogError> {
        self.metadata.lock().unwrap().push(metadata);
        Ok(())
    }
    fn push_exec(&self, _exec: ExecRun) -> Result<(), LogError> {
        Ok(())
    }
    fn describe_channel(&self, _name: &str, _kind: &str) -> Result<(), LogError> {
        Ok(())
    }
    fn describe_effect(
        &self,
        _name: &str,
        _key: &EffectKey,
        _channel: Option<&str>,
    ) -> Result<(), LogError> {
        Ok(())
    }
}

impl Recording {
    /// The data of each `hook` row, with the row's channel.
    fn hook_rows(&self) -> Vec<Value> {
        self.metadata
            .lock()
            .unwrap()
            .iter()
            .filter(|m| m.kind == "hook")
            .filter_map(|m| {
                let mut data = m.data.clone()?;
                data["channel"] = json!(m.channel);
                Some(data)
            })
            .collect()
    }

    fn hook_lines(&self) -> Vec<(String, Value)> {
        self.outputs
            .lock()
            .unwrap()
            .iter()
            .filter_map(|o| {
                let tag = o.metadata.iter().find(|m| m.kind == "hook")?;
                Some((o.data.clone(), tag.data.clone().unwrap_or_default()))
            })
            .collect()
    }
}

/// A file the commands of one test append to, so the test can see what ran in which order.
struct Trace(tempfile::TempDir);

impl Trace {
    fn new() -> Self {
        Trace(tempfile::tempdir().unwrap())
    }

    fn path(&self) -> PathBuf {
        self.0.path().join("trace")
    }

    fn append(&self, word: &str) -> String {
        format!("echo {word} >> '{}'", self.path().display())
    }

    fn has(&self, word: &str) -> String {
        format!("grep -qx {word} '{}'", self.path().display())
    }

    fn lines(&self) -> Vec<String> {
        read_lines(&self.path())
    }
}

fn read_lines(path: &Path) -> Vec<String> {
    std::fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .map(str::to_string)
        .collect()
}

/// A spec whose `ping` effect sends to channel `used`; `unused` gets no inputs.
fn spec_with(used: Value, unused: Value) -> spec::Spec {
    let mut used_channel = json!({ "transport": { "type": "stdout" } });
    let mut unused_channel = json!({ "transport": { "type": "stdout" } });
    used_channel
        .as_object_mut()
        .unwrap()
        .extend(used.as_object().unwrap().clone());
    unused_channel
        .as_object_mut()
        .unwrap()
        .extend(unused.as_object().unwrap().clone());
    spec::from_value(json!({
        "effects": {
            "ping": {
                "channel": "used",
                "limit": 1,
                "generator": { "type": "constant", "value": 1 }
            }
        },
        "channels": { "used": used_channel, "unused": unused_channel }
    }))
    .unwrap()
}

/// `spec` with its scenario `ci` applied.
fn with_ci(spec: &spec::Spec) -> spec::Spec {
    spec::Spec::builder(serde_json::to_value(spec).unwrap())
        .scenario("ci")
        .build()
        .unwrap()
}

/// The error `result` must hold.
fn error_of<T>(result: Result<T, impl std::fmt::Display>) -> String {
    match result {
        Ok(_) => panic!("expected an error"),
        Err(error) => error.to_string(),
    }
}

fn proxy_builder(spec: &spec::Spec, log: &Arc<Recording>) -> ProxyBuilder {
    Dialect::primitive()
        .parse_proxy(spec)
        .unwrap()
        .log_writer(log.clone())
}

fn command(command: impl Into<String>) -> Value {
    json!({ "type": "command", "command": command.into() })
}

fn service(command: impl Into<String>) -> Value {
    json!({ "type": "service", "command": command.into() })
}

fn wait_for(command: impl Into<String>) -> Value {
    json!({ "type": "wait", "command": command.into() })
}

fn setup(run: Value) -> Value {
    json!({ "phase": "setup", "run": run })
}

fn teardown(run: Value) -> Value {
    json!({ "phase": "teardown", "run": run })
}

/// `hook` with `needs` set.
fn needing(mut hook: Value, needs: &[&str]) -> Value {
    hook["needs"] = json!(needs);
    hook
}

/// A command that waits up to 5 seconds for `word` to appear in `trace`, failing if it doesn't.
fn await_word(trace: &Trace, word: &str) -> String {
    format!(
        "for i in $(seq 100); do {} && exit 0; sleep 0.05; done; exit 1",
        trace.has(word)
    )
}

#[test]
fn hooks_run_once_their_needs_succeed_and_teardown_runs_on_finish() {
    let trace = Trace::new();
    let spec = spec_with(
        json!({ "hooks": {
            "truncate": setup(command(format!("{}; echo truncated", trace.append("truncate")))),
            "server": setup(service(format!(
                "{}; echo listening; echo 'warming up' >&2; exec sleep 30",
                trace.append("server")
            ))),
            "server-up": needing(setup(wait_for(trace.has("server"))), &["server"]),
            "seed": needing(setup(command(trace.append("seed"))), &["server-up", "truncate"]),
            "dump": needing(teardown(command(trace.append("dump"))), &["truncate"]),
        } }),
        json!({}),
    );
    let log = Arc::new(Recording::default());

    let mut proxy = proxy_builder(&spec, &log).build().unwrap();
    let mut lines = trace.lines();
    assert_eq!(lines.pop().as_deref(), Some("seed"));
    lines.sort();
    assert_eq!(lines, ["server", "truncate"]);
    proxy.finish().unwrap();

    assert_eq!(trace.lines().last().map(String::as_str), Some("dump"));
    assert!(proxy.hook_report().exited_services.is_empty());
    assert!(proxy.hook_report().failed_hooks.is_empty());
    assert!(proxy.hook_report().skipped_hooks.is_empty());

    let lines = log.hook_lines();
    assert!(lines.contains(&(
        "listening".to_string(),
        json!({ "phase": "setup", "hook": "server" })
    )));
    assert!(lines.contains(&(
        "truncated".to_string(),
        json!({ "phase": "setup", "hook": "truncate" })
    )));

    let stderr_levels: Vec<_> = log
        .outputs
        .lock()
        .unwrap()
        .iter()
        .filter(|o| o.data == "warming up")
        .map(|o| o.level)
        .collect();
    assert_eq!(stderr_levels, [rngo::Level::Warning]);

    let rows = log.hook_rows();
    let row = |hook: &str| rows.iter().find(|r| r["hook"] == hook).unwrap().clone();
    assert_eq!(row("server")["type"], "service");
    assert_eq!(row("server")["channel"], "used");
    assert_eq!(row("server")["stopped"], true);
    assert_eq!(row("server-up")["type"], "wait");
    assert_eq!(row("server-up")["passed"], true);
    assert_eq!(row("seed")["exit_status"], 0);
    assert_eq!(row("dump")["phase"], "teardown");
}

#[test]
fn hooks_that_dont_need_each_other_run_at_the_same_time() {
    let trace = Trace::new();
    let spec = spec_with(
        json!({ "hooks": {
            "a": setup(command(format!("{}; {}", trace.append("a"), await_word(&trace, "b")))),
            "b": setup(command(format!("{}; {}", trace.append("b"), await_word(&trace, "a")))),
        } }),
        json!({}),
    );
    let log = Arc::new(Recording::default());

    proxy_builder(&spec, &log)
        .build()
        .unwrap()
        .finish()
        .unwrap();
}

#[test]
fn teardown_runs_before_services_stop() {
    let trace = Trace::new();
    let spec = spec_with(
        json!({ "hooks": {
            "server": setup(service(format!(
                "trap '{}; exit 0' TERM; {}; while true; do sleep 0.05; done",
                trace.append("server stopped"),
                trace.append("server")
            ))),
            "server-up": needing(setup(wait_for(trace.has("server"))), &["server"]),
            "dump": teardown(command(trace.append("dump"))),
        } }),
        json!({}),
    );
    let log = Arc::new(Recording::default());

    proxy_builder(&spec, &log)
        .build()
        .unwrap()
        .finish()
        .unwrap();

    assert_eq!(trace.lines(), ["server", "dump", "server stopped"]);
}

#[test]
fn a_failed_setup_hook_stops_the_others_and_teardown_still_runs() {
    let trace = Trace::new();
    let spec = spec_with(
        json!({ "hooks": {
            "server": setup(service("exec sleep 30")),
            "truncate": setup(command("echo 'no database' >&2; exit 3")),
            "slow": setup(command(format!("sleep 30; {}", trace.append("slow")))),
            "seed": needing(setup(command(trace.append("seed"))), &["truncate"]),
            "cleanup": teardown(command(trace.append("cleanup"))),
        } }),
        json!({}),
    );
    let log = Arc::new(Recording::default());

    let started = Instant::now();
    let error = error_of(proxy_builder(&spec, &log).build());

    assert!(started.elapsed() < Duration::from_secs(10));
    assert!(error.contains("setup of channel `used` failed"), "{error}");
    assert!(error.contains("hook `truncate`"), "{error}");
    assert!(error.contains("no database"), "{error}");
    assert_eq!(trace.lines(), ["cleanup"]);
    let rows = log.hook_rows();
    assert!(
        rows.iter()
            .any(|r| r["hook"] == "server" && r["stopped"] == true)
    );
}

#[test]
fn a_teardown_hook_needing_a_setup_hook_that_didnt_succeed_is_skipped() {
    let trace = Trace::new();
    let spec = spec_with(
        json!({ "hooks": {
            "truncate": setup(command("exit 1")),
            "seed": needing(setup(command(trace.append("seed"))), &["truncate"]),
            "untruncate": needing(teardown(command(trace.append("untruncate"))), &["truncate"]),
            "unseed": needing(teardown(command(trace.append("unseed"))), &["seed"]),
            "cleanup": teardown(command(trace.append("cleanup"))),
        } }),
        json!({}),
    );
    let log = Arc::new(Recording::default());

    error_of(proxy_builder(&spec, &log).build());

    assert_eq!(trace.lines(), ["cleanup"]);
    let mut skipped: Vec<_> = log
        .hook_rows()
        .into_iter()
        .filter(|r| r["skipped"] == true)
        .map(|r| (r["phase"].clone(), r["hook"].clone()))
        .collect();
    skipped.sort_by_key(|(_, hook)| hook.to_string());
    assert_eq!(
        skipped,
        [
            (json!("teardown"), json!("unseed")),
            (json!("teardown"), json!("untruncate")),
        ]
    );
}

#[test]
fn a_failed_teardown_hook_is_reported_and_the_hooks_needing_it_are_skipped() {
    let trace = Trace::new();
    let spec = spec_with(
        json!({ "hooks": {
            "first": teardown(command("exit 2")),
            "second": needing(teardown(command(trace.append("second"))), &["first"]),
            "third": teardown(command(trace.append("third"))),
        } }),
        json!({}),
    );
    let log = Arc::new(Recording::default());

    let mut proxy = proxy_builder(&spec, &log).build().unwrap();
    proxy.finish().unwrap();

    let report = proxy.hook_report();
    assert_eq!(report.failed_hooks.len(), 1);
    assert_eq!(report.failed_hooks[0].hook, "first");
    assert!(
        report.failed_hooks[0]
            .message
            .contains("exited with exit status: 2"),
        "{}",
        report.failed_hooks[0].message
    );
    assert_eq!(report.skipped_hooks.len(), 1);
    assert_eq!(report.skipped_hooks[0].hook, "second");
    assert_eq!(trace.lines(), ["third"]);
}

#[test]
fn a_wait_that_never_passes_times_out() {
    let spec = spec_with(
        json!({ "hooks": { "ready": setup(json!({
            "type": "wait",
            "command": "echo 'not yet' >&2; false",
            "timeout": 1
        })) } }),
        json!({}),
    );
    let log = Arc::new(Recording::default());

    let started = Instant::now();
    let error = error_of(proxy_builder(&spec, &log).build());

    assert!(started.elapsed() < Duration::from_secs(5));
    assert!(
        error.contains("hook `ready` didn't pass within 1s"),
        "{error}"
    );
    assert!(error.contains("not yet"), "{error}");
}

#[test]
fn a_wait_check_that_hangs_is_killed_at_the_timeout() {
    let spec = spec_with(
        json!({ "hooks": { "ready": setup(json!({
            "type": "wait",
            "command": "echo 'connecting' >&2; sleep 30",
            "timeout": 1
        })) } }),
        json!({}),
    );
    let log = Arc::new(Recording::default());

    let started = Instant::now();
    let error = error_of(proxy_builder(&spec, &log).build());

    assert!(started.elapsed() < Duration::from_secs(10));
    assert!(error.contains("didn't pass within 1s"), "{error}");
    assert!(error.contains("was still running"), "{error}");
    assert!(error.contains("connecting"), "{error}");
}

#[test]
fn a_failing_hook_kills_a_wait_check_that_hangs() {
    let spec = spec_with(
        json!({ "hooks": {
            "broken": setup(command("exit 3")),
            "ready": setup(wait_for("sleep 30")),
        } }),
        json!({}),
    );
    let log = Arc::new(Recording::default());

    let started = Instant::now();
    let error = error_of(proxy_builder(&spec, &log).build());

    assert!(started.elapsed() < Duration::from_secs(10));
    assert!(error.contains("broken"), "{error}");
}

#[test]
fn a_service_that_exits_during_setup_fails_it_at_once() {
    let spec = spec_with(
        json!({ "hooks": {
            "server": setup(service("echo 'port taken' >&2; exit 1")),
            "server-up": needing(
                setup(json!({ "type": "wait", "command": "false", "timeout": 60 })),
                &["server"]
            ),
        } }),
        json!({}),
    );
    let log = Arc::new(Recording::default());

    let started = Instant::now();
    let error = error_of(proxy_builder(&spec, &log).build());

    assert!(started.elapsed() < Duration::from_secs(10));
    assert!(
        error.contains("service `server` exited with exit status: 1"),
        "{error}"
    );
    assert!(error.contains("port taken"), "{error}");
}

#[test]
fn a_service_that_exits_during_setup_stops_a_running_command() {
    let trace = Trace::new();
    let spec = spec_with(
        json!({ "hooks": {
            "server": setup(service("sleep 0.2; echo 'crashed' >&2; exit 1")),
            "migrate": setup(command(format!("sleep 30; {}", trace.append("migrated")))),
        } }),
        json!({}),
    );
    let log = Arc::new(Recording::default());

    let started = Instant::now();
    let error = error_of(proxy_builder(&spec, &log).build());

    assert!(started.elapsed() < Duration::from_secs(10));
    assert!(
        error.contains("service `server` exited with exit status: 1 during setup"),
        "{error}"
    );
    assert!(error.contains("crashed"), "{error}");
    assert!(trace.lines().is_empty());
}

#[test]
fn a_service_that_exits_mid_eval_is_reported_without_failing_finish() {
    let trace = Trace::new();
    let spec = spec_with(
        json!({ "hooks": {
            "server": setup(service(format!("{}; sleep 0.2; exit 4", trace.append("up")))),
            "server-up": needing(setup(wait_for(trace.has("up"))), &["server"]),
        } }),
        json!({}),
    );
    let log = Arc::new(Recording::default());

    let mut proxy = proxy_builder(&spec, &log).build().unwrap();
    std::thread::sleep(Duration::from_millis(800));
    proxy.finish().unwrap();

    let exited = &proxy.hook_report().exited_services;
    assert_eq!(exited.len(), 1);
    assert_eq!(exited[0].service, "server");
    assert_eq!(exited[0].exit_status, Some(4));
    let rows = log.hook_rows();
    let row = rows.iter().find(|r| r["type"] == "service").unwrap();
    assert_eq!(row["stopped"], false);
    assert_eq!(row["exit_status"], 4);
}

#[test]
fn a_channel_no_effect_sends_to_runs_no_hooks() {
    let trace = Trace::new();
    let spec = spec_with(
        json!({}),
        json!({ "hooks": {
            "truncate": setup(command(trace.append("setup"))),
            "cleanup": teardown(command(trace.append("teardown"))),
        } }),
    );
    let log = Arc::new(Recording::default());

    let mut proxy = proxy_builder(&spec, &log).build().unwrap();
    proxy.finish().unwrap();

    assert!(trace.lines().is_empty());
}

#[test]
fn a_channel_sent_to_through_its_prototype_runs_its_hooks() {
    let trace = Trace::new();
    let spec = spec::from_value(json!({
        "prototypes": { "backfill": { "channel": "db" } },
        "effects": {
            "ping": { "prototype": "backfill", "generator": { "type": "constant", "value": 1 } }
        },
        "channels": {
            "db": {
                "transport": { "type": "stdout" },
                "hooks": { "truncate": setup(command(trace.append("setup"))) }
            }
        }
    }))
    .unwrap();
    let log = Arc::new(Recording::default());

    proxy_builder(&spec, &log)
        .build()
        .unwrap()
        .finish()
        .unwrap();

    assert_eq!(trace.lines(), ["setup"]);
}

#[test]
fn dropping_a_proxy_without_finishing_still_tears_down() {
    let trace = Trace::new();
    let spec = spec_with(
        json!({ "hooks": {
            "server": setup(service("exec sleep 30")),
            "cleanup": teardown(command(trace.append("teardown"))),
        } }),
        json!({}),
    );
    let log = Arc::new(Recording::default());

    drop(proxy_builder(&spec, &log).build().unwrap());

    assert_eq!(trace.lines(), ["teardown"]);
}

#[test]
fn stopping_during_a_wait_fails_setup_promptly() {
    let spec = spec_with(
        json!({ "hooks": {
            "ready": setup(json!({ "type": "wait", "command": "false", "timeout": 60 }))
        } }),
        json!({}),
    );
    let log = Arc::new(Recording::default());
    let stop = StopHandle::new();
    let stopper = stop.clone();
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(300));
        stopper.stop();
    });

    let started = Instant::now();
    let error = error_of(proxy_builder(&spec, &log).stop_handle(stop).build());

    assert!(started.elapsed() < Duration::from_secs(10));
    assert!(error.contains("stopped"), "{error}");
}

#[test]
fn a_scenario_removes_replaces_or_clears_hooks() {
    type Case = fn(&Trace) -> (Value, Vec<&'static str>);
    let cases: [Case; 3] = [
        |_| (json!({ "truncate": null }), vec!["seed"]),
        |trace| {
            (
                json!({ "seed": setup(command(trace.append("forced"))) }),
                vec!["forced", "truncate"],
            )
        },
        |_| (json!(null), vec![]),
    ];
    for case in cases {
        let trace = Trace::new();
        let (scenario, expected) = case(&trace);
        let mut spec = spec_with(
            json!({ "hooks": {
                "truncate": setup(command(trace.append("truncate"))),
                "seed": setup(command(trace.append("seed"))),
            } }),
            json!({}),
        );
        let patch = json!({ "channels": { "used": { "hooks": scenario } } });
        spec.scenarios.insert(
            "ci".into(),
            spec::Scenario::merge(patch.as_object().unwrap().clone()),
        );
        let log = Arc::new(Recording::default());

        let spec = with_ci(&spec);
        proxy_builder(&spec, &log)
            .build()
            .unwrap()
            .finish()
            .unwrap();

        let mut lines = trace.lines();
        lines.sort();
        assert_eq!(lines, expected);
    }
}

#[test]
fn removing_a_hook_another_needs_is_an_error() {
    let mut spec = spec_with(
        json!({ "hooks": {
            "truncate": setup(command("true")),
            "seed": needing(setup(command("true")), &["truncate"]),
        } }),
        json!({}),
    );
    let patch = json!({ "channels": { "used": { "hooks": { "truncate": null } } } });
    spec.scenarios.insert(
        "ci".into(),
        spec::Scenario::merge(patch.as_object().unwrap().clone()),
    );

    let spec = with_ci(&spec);
    let errors = error_of(Dialect::primitive().parse_proxy(&spec));

    assert!(
        errors.contains("channels.used.hooks.seed.needs"),
        "{errors}"
    );
    assert!(
        errors.contains("needs `truncate`, which isn't a hook of this channel"),
        "{errors}"
    );
}

#[test]
fn malformed_hooks_are_parse_errors_at_their_paths() {
    let spec = spec_with(
        json!({ "hooks": {
            "server": teardown(service("true")),
            "lost": needing(setup(command("true")), &["nowhere"]),
            "a": needing(setup(command("true")), &["b"]),
            "b": needing(setup(command("true")), &["a"]),
            "early": needing(setup(command("true")), &["late"]),
            "late": teardown(command("true")),
        } }),
        json!({}),
    );

    let errors = error_of(Dialect::primitive().parse_proxy(&spec));

    for (path, message) in [
        (
            "channels.used.hooks.server.run.type",
            "is a `service`, which teardown hooks can't be",
        ),
        ("channels.used.hooks.lost.needs", "needs `nowhere`"),
        ("channels.used.hooks.a.needs", "is in a cycle of `needs`"),
        ("channels.used.hooks.b.needs", "is in a cycle of `needs`"),
        (
            "channels.used.hooks.early.needs",
            "can't need teardown hook `late`",
        ),
    ] {
        assert!(errors.contains(path), "{path} in {errors}");
        assert!(errors.contains(message), "{message} in {errors}");
    }
}

#[test]
fn the_dsl_checks_hooks_before_running_any() {
    let trace = Trace::new();
    let proxy = ProxyBuilder::new()
        .channel("db", rngo::build::stdout())
        .hooks(
            "db",
            Hooks::new()
                .hook("truncate", Hook::setup(Run::command(trace.append("setup"))))
                .hook("server", Hook::teardown(Run::service("true")))
                .hook("seed", Hook::setup(Run::command("true")).needs(["nowhere"])),
        )
        .build();

    let error = error_of(proxy);
    assert!(
        error.contains("hook `server` is a `service`, which teardown hooks can't be"),
        "{error}"
    );
    assert!(error.contains("hook `seed` needs `nowhere`"), "{error}");
    assert!(trace.lines().is_empty());
}

#[test]
fn the_old_setup_fields_are_rejected() {
    for field in ["services", "before", "ready", "after", "setup", "teardown"] {
        let mut channel = json!({ "transport": { "type": "stdout" } });
        channel[field] = json!({});
        let error = spec::from_value(json!({ "effects": {}, "channels": { "db": channel } }))
            .unwrap_err()
            .to_string();

        assert!(error.contains("unknown field"), "{error}");
        assert!(error.contains(field), "{error}");
    }
}

/// Builds and finishes a proxy for `used`; returns its hook events as `phase hook status` lines,
/// with only the first line of a failure's message.
fn events_of(used: Value) -> Vec<String> {
    let events = Arc::new(Mutex::new(vec![]));
    let recorded = events.clone();
    let built = proxy_builder(&spec_with(used, json!({})), &Arc::default())
        .on_hook(move |event| {
            let phase = match event.phase {
                Phase::Setup => "setup",
                Phase::Teardown => "teardown",
            };
            let status = match &event.status {
                HookStatus::Failed { message } => {
                    format!("failed: {}", message.lines().next().unwrap_or_default())
                }
                status => format!("{status:?}").to_lowercase(),
            };
            assert_eq!(event.channel, "used");
            recorded
                .lock()
                .unwrap()
                .push(format!("{phase} {} {status}", event.hook));
        })
        .build();
    if let Ok(mut proxy) = built {
        proxy.finish().unwrap();
    }
    let events = events.lock().unwrap();
    events.clone()
}

#[test]
fn hook_events_list_a_phases_hooks_before_running_them() {
    let events = events_of(json!({ "hooks": {
        "server": setup(service("sleep 30")),
        "after": needing(setup(command("true")), &["server"]),
        "cleanup": teardown(command("exit 2")),
        "report": needing(teardown(command("true")), &["cleanup"]),
    } }));

    assert_eq!(
        events,
        [
            "setup after pending",
            "setup server pending",
            "setup server started",
            "setup server succeeded",
            "setup after started",
            "setup after succeeded",
            "teardown cleanup pending",
            "teardown report pending",
            "teardown server pending",
            "teardown cleanup started",
            "teardown cleanup failed: (`exit 2`) exited with exit status: 2",
            "teardown report skipped",
            "teardown server started",
            "teardown server succeeded",
        ]
    );
}

#[test]
fn hook_events_tell_a_failed_hook_from_those_it_cancelled() {
    let events = events_of(json!({ "hooks": {
        "bad": setup(command("sleep 0.3; exit 1")),
        "later": needing(setup(command("true")), &["bad"]),
        "slow": setup(command("sleep 30")),
        "slow-wait": setup(wait_for("false")),
    } }));

    let has = |event: &str| events.iter().any(|e| e == event);
    assert!(has(
        "setup bad failed: (`sleep 0.3; exit 1`) exited with exit status: 1"
    ));
    assert!(has("setup slow cancelled"), "{events:?}");
    assert!(has("setup slow-wait cancelled"), "{events:?}");
    let later: Vec<_> = events.iter().filter(|e| e.contains(" later ")).collect();
    assert_eq!(later, ["setup later pending"]);
}

#[test]
fn a_service_that_exits_during_setup_fails_once() {
    let events = events_of(json!({ "hooks": {
        "server": setup(service("sleep 0.2; exit 3")),
        "ready": setup(wait_for("false")),
    } }));

    let server: Vec<_> = events.iter().filter(|e| e.contains(" server ")).collect();
    assert_eq!(
        server,
        [
            "setup server pending",
            "setup server started",
            "setup server succeeded",
            "setup server failed: exited with exit status: 3 during setup",
        ]
    );
}
