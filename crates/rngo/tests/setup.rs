#![cfg(unix)]

use rngo::{Dialect, LogError, LogWriter, Metadata, Output, ProxyBuilder, StopHandle, spec};
use serde_json::{Value, json};
use std::io::{Read, Write};
use std::net::TcpListener;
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
}

impl Recording {
    fn setup_rows(&self) -> Vec<Value> {
        self.metadata
            .lock()
            .unwrap()
            .iter()
            .filter(|m| m.kind == "setup")
            .filter_map(|m| m.data.clone())
            .collect()
    }

    fn setup_lines(&self) -> Vec<(String, Value)> {
        self.outputs
            .lock()
            .unwrap()
            .iter()
            .filter_map(|o| {
                let tag = o.metadata.iter().find(|m| m.kind == "setup")?;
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
    let mut used_channel = json!({ "type": "stdout" });
    let mut unused_channel = json!({ "type": "stdout" });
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

#[test]
fn setup_runs_services_then_before_steps_then_ready_and_after_steps_on_finish() {
    let trace = Trace::new();
    let spec = spec_with(
        json!({ "setup": {
            "services": {
                "server": {
                    "command": format!("{}; echo listening; echo 'warming up' >&2; exec sleep 30", trace.append("service")),
                    "ready": { "command": trace.has("service") }
                }
            },
            "before": [trace.append("before"), "echo truncated"],
            "ready": { "command": trace.has("before") },
            "after": [trace.append("after")]
        }}),
        json!({}),
    );
    let log = Arc::new(Recording::default());

    let mut proxy = proxy_builder(&spec, &log).build().unwrap();
    assert_eq!(trace.lines(), ["service", "before"]);
    proxy.finish().unwrap();

    assert_eq!(trace.lines(), ["service", "before", "after"]);
    assert!(proxy.setup_report().exited_services.is_empty());
    assert!(proxy.setup_report().failed_steps.is_empty());

    let lines = log.setup_lines();
    assert!(lines.contains(&(
        "listening".to_string(),
        json!({ "phase": "service", "service": "server" })
    )));
    assert!(lines.contains(&(
        "truncated".to_string(),
        json!({ "phase": "before", "step": 2 })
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

    let rows = log.setup_rows();
    let service = rows.iter().find(|r| r["phase"] == "service").unwrap();
    assert_eq!(service["channel"], "used");
    assert_eq!(service["stopped"], true);
    let phases: Vec<_> = rows
        .iter()
        .filter(|r| r["phase"] != "service")
        .map(|r| {
            (
                r["phase"].clone(),
                r["step"].clone(),
                r["exit_status"].clone(),
            )
        })
        .collect();
    assert_eq!(
        phases,
        [
            (json!("before"), json!(1), json!(0)),
            (json!("before"), json!(2), json!(0)),
            (json!("after"), json!(1), json!(0)),
        ]
    );
}

#[test]
fn a_failed_before_step_fails_the_build_and_still_tears_down() {
    let trace = Trace::new();
    let spec = spec_with(
        json!({ "setup": {
            "services": {
                "server": { "command": "exec sleep 30", "ready": { "command": "true" } }
            },
            "before": ["echo 'no database' >&2; exit 3", trace.append("never")],
            "after": [trace.append("after")]
        }}),
        json!({}),
    );
    let log = Arc::new(Recording::default());

    let error = error_of(proxy_builder(&spec, &log).build());

    assert!(error.contains("setup of channel `used` failed"), "{error}");
    assert!(error.contains("before step 1"), "{error}");
    assert!(error.contains("no database"), "{error}");
    assert_eq!(trace.lines(), ["after"]);
    let rows = log.setup_rows();
    assert!(
        rows.iter()
            .any(|r| r["phase"] == "service" && r["stopped"] == true)
    );
}

#[test]
fn a_ready_check_that_never_passes_times_out() {
    let spec = spec_with(
        json!({ "setup": { "ready": { "command": "echo 'not yet' >&2; false", "timeout": "500ms" } } }),
        json!({}),
    );
    let log = Arc::new(Recording::default());

    let started = Instant::now();
    let error = error_of(proxy_builder(&spec, &log).build());

    assert!(started.elapsed() < Duration::from_secs(5));
    assert!(error.contains("wasn't ready within 0.5s"), "{error}");
    assert!(error.contains("not yet"), "{error}");
}

#[test]
fn a_service_that_exits_before_it_is_ready_fails_at_once() {
    let spec = spec_with(
        json!({ "setup": { "services": {
            "server": { "command": "echo 'port taken' >&2; exit 1", "ready": { "command": "false" } }
        } } }),
        json!({}),
    );
    let log = Arc::new(Recording::default());

    let started = Instant::now();
    let error = error_of(proxy_builder(&spec, &log).build());

    assert!(started.elapsed() < Duration::from_secs(10));
    assert!(
        error.contains("service `server` exited with exit status: 1 before it was ready"),
        "{error}"
    );
    assert!(error.contains("port taken"), "{error}");
}

#[test]
fn a_service_that_exits_mid_eval_is_reported_without_failing_finish() {
    let trace = Trace::new();
    let spec = spec_with(
        json!({ "setup": { "services": { "server": {
            "command": format!("{}; sleep 0.2; exit 4", trace.append("up")),
            "ready": { "command": trace.has("up") }
        } } } }),
        json!({}),
    );
    let log = Arc::new(Recording::default());

    let mut proxy = proxy_builder(&spec, &log).build().unwrap();
    std::thread::sleep(Duration::from_millis(800));
    proxy.finish().unwrap();

    let exited = &proxy.setup_report().exited_services;
    assert_eq!(exited.len(), 1);
    assert_eq!(exited[0].service, "server");
    assert_eq!(exited[0].exit_status, Some(4));
    let rows = log.setup_rows();
    let row = rows.iter().find(|r| r["phase"] == "service").unwrap();
    assert_eq!(row["stopped"], false);
    assert_eq!(row["exit_status"], 4);
}

#[test]
fn a_failed_after_step_is_reported_and_later_ones_still_run() {
    let trace = Trace::new();
    let spec = spec_with(
        json!({ "setup": { "after": ["exit 2", trace.append("second")] } }),
        json!({}),
    );
    let log = Arc::new(Recording::default());

    let mut proxy = proxy_builder(&spec, &log).build().unwrap();
    proxy.finish().unwrap();

    let failed = &proxy.setup_report().failed_steps;
    assert_eq!(failed.len(), 1);
    assert_eq!(failed[0].step, 1);
    assert_eq!(failed[0].exit_status, Some(2));
    assert_eq!(trace.lines(), ["second"]);
}

#[test]
fn a_channel_no_effect_sends_to_runs_no_setup() {
    let trace = Trace::new();
    let spec = spec_with(
        json!({}),
        json!({ "setup": { "before": [trace.append("before")], "after": [trace.append("after")] } }),
    );
    let log = Arc::new(Recording::default());

    let mut proxy = proxy_builder(&spec, &log).build().unwrap();
    proxy.finish().unwrap();

    assert!(trace.lines().is_empty());
}

#[test]
fn a_channel_sent_to_through_its_prototype_runs_its_setup() {
    let trace = Trace::new();
    let spec = spec::from_value(json!({
        "prototypes": { "backfill": { "channel": "db" } },
        "effects": {
            "ping": { "prototype": "backfill", "generator": { "type": "constant", "value": 1 } }
        },
        "channels": {
            "db": { "type": "stdout", "setup": { "before": [trace.append("before")] } }
        }
    }))
    .unwrap();
    let log = Arc::new(Recording::default());

    proxy_builder(&spec, &log)
        .build()
        .unwrap()
        .finish()
        .unwrap();

    assert_eq!(trace.lines(), ["before"]);
}

#[test]
fn dropping_a_proxy_without_finishing_still_tears_down() {
    let trace = Trace::new();
    let spec = spec_with(
        json!({ "setup": {
            "services": { "server": { "command": "exec sleep 30", "ready": { "command": "true" } } },
            "after": [trace.append("after")]
        } }),
        json!({}),
    );
    let log = Arc::new(Recording::default());

    drop(proxy_builder(&spec, &log).build().unwrap());

    assert_eq!(trace.lines(), ["after"]);
}

#[test]
fn stopping_during_a_ready_wait_fails_setup_promptly() {
    let spec = spec_with(
        json!({ "setup": { "ready": { "command": "false", "timeout": "1m" } } }),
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
fn an_http_ready_check_reads_the_url_from_the_environment() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        let mut answered = 0;
        for stream in listener.incoming() {
            let mut stream = stream.unwrap();
            let mut buffer = [0; 1024];
            let _ = stream.read(&mut buffer);
            answered += 1;
            let status = if answered == 1 {
                "503 Service Unavailable"
            } else {
                "200 OK"
            };
            let _ = write!(
                stream,
                "HTTP/1.1 {status}\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
            );
        }
    });
    // SAFETY: no other test reads or writes this variable.
    unsafe {
        std::env::set_var(
            "RNGO_SETUP_TEST_BASE_URL",
            format!("http://127.0.0.1:{port}"),
        )
    };
    let spec = spec_with(
        json!({ "setup": { "ready": { "http": "${RNGO_SETUP_TEST_BASE_URL}/api/health", "timeout": "10s" } } }),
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
fn a_scenario_removes_or_replaces_a_channels_setup() {
    let trace = Trace::new();
    let spec = spec_with(
        json!({
            "setup": { "before": [trace.append("default")] },
            "scenarios": {
                "ci": { "setup": null },
                "forced": { "setup": { "before": [trace.append("forced")] } }
            }
        }),
        json!({}),
    );
    let log = Arc::new(Recording::default());

    for scenario in ["ci", "forced"] {
        let spec = spec.with_scenario(scenario).unwrap();
        proxy_builder(&spec, &log)
            .build()
            .unwrap()
            .finish()
            .unwrap();
    }
    proxy_builder(&spec, &log)
        .build()
        .unwrap()
        .finish()
        .unwrap();

    assert_eq!(trace.lines(), ["forced", "default"]);
}

#[test]
fn malformed_setup_is_a_parse_error_at_its_path() {
    let spec = spec_with(
        json!({ "setup": {
            "services": { "server": { "command": "true", "ready": { "http": "http://x", "command": "true" } } },
            "ready": { "command": "true", "timeout": "soon" }
        }}),
        json!({}),
    );

    let errors = error_of(Dialect::primitive().parse_proxy(&spec));

    assert!(
        errors.contains("channels.used.setup.services.server.ready"),
        "{errors}"
    );
    assert!(
        errors.contains("set exactly one of `http` and `command`"),
        "{errors}"
    );
    assert!(
        errors.contains("channels.used.setup.ready.timeout"),
        "{errors}"
    );
}

#[test]
fn unknown_setup_fields_are_rejected() {
    let error = spec::from_value(json!({
        "effects": {},
        "channels": { "db": { "type": "stdout", "setup": { "befor": ["true"] } } }
    }))
    .unwrap_err()
    .to_string();

    assert!(error.contains("befor"), "{error}");
}
