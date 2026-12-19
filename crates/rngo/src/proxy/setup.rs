//! A channel's setup: services and `before` steps run before the proxy sends any input, a
//! readiness check, and `after` steps run when it finishes.

use crate::effect::generator::GeneratorMetadata;
use crate::error::{BuildError, ParseError, ParseErrors};
use crate::proxy::channel::{StderrTail, join_readers, shell};
use crate::proxy::output::LogRow;
use crate::proxy::stop::StopHandle;
use crate::{Level, Metadata, Output, spec};
use jiff::Timestamp;
use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Read};
use std::process::{Child, ExitStatus, Stdio};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

const DEFAULT_READY_TIMEOUT: Duration = Duration::from_secs(30);
const READY_POLL_INTERVAL: Duration = Duration::from_millis(250);
const READY_REQUEST_TIMEOUT: Duration = Duration::from_secs(5);
const STEP_POLL_INTERVAL: Duration = Duration::from_millis(50);
const SERVICE_STOP_GRACE: Duration = Duration::from_secs(5);
const SERVICE_KILL_WAIT: Duration = Duration::from_secs(2);

/// What a channel's setup runs: services, then `before` steps, then a `ready` check, all before
/// the proxy sends its first input; `after` steps once it finishes.
#[derive(Clone, Debug, Default)]
pub struct Setup {
    services: Vec<(String, Service)>,
    before: Vec<String>,
    ready: Option<Ready>,
    after: Vec<String>,
}

impl Setup {
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds a long-running process named `name`, started before the `before` steps.
    pub fn service(mut self, name: impl Into<String>, service: Service) -> Self {
        self.services.push((name.into(), service));
        self
    }

    /// Adds a shell command run to completion, after the services are ready.
    pub fn before(mut self, command: impl Into<String>) -> Self {
        self.before.push(command.into());
        self
    }

    /// Sets a check that must pass after the `before` steps.
    pub fn ready(mut self, ready: Ready) -> Self {
        self.ready = Some(ready);
        self
    }

    /// Adds a shell command run when the proxy finishes.
    pub fn after(mut self, command: impl Into<String>) -> Self {
        self.after.push(command.into());
        self
    }
}

/// A long-running process a setup starts and stops.
#[derive(Clone, Debug)]
pub struct Service {
    command: String,
    ready: Ready,
}

impl Service {
    /// A service that runs the shell command `command` and is started once `ready` passes.
    pub fn new(command: impl Into<String>, ready: Ready) -> Self {
        Service {
            command: command.into(),
            ready,
        }
    }
}

/// A readiness check, retried until it passes or its timeout (30 seconds by default) runs out.
#[derive(Clone, Debug)]
pub struct Ready {
    check: Check,
    timeout: Duration,
}

#[derive(Clone, Debug)]
enum Check {
    Http(String),
    Command(String),
}

impl Ready {
    /// Passes once a GET of `url` answers with a 2xx status. `$VAR` and `${VAR}` in it are read
    /// from the environment when the check runs.
    pub fn http(url: impl Into<String>) -> Self {
        Ready {
            check: Check::Http(url.into()),
            timeout: DEFAULT_READY_TIMEOUT,
        }
    }

    /// Passes once the shell command `command` exits zero.
    pub fn command(command: impl Into<String>) -> Self {
        Ready {
            check: Check::Command(command.into()),
            timeout: DEFAULT_READY_TIMEOUT,
        }
    }

    pub fn timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }
}

/// What went wrong in setup after the proxy was built, for its owner to report once it finishes.
#[derive(Clone, Debug, Default)]
#[non_exhaustive]
pub struct SetupReport {
    /// Services that exited before the proxy stopped them.
    pub exited_services: Vec<ServiceExit>,
    /// `after` steps that exited non-zero.
    pub failed_steps: Vec<StepFailure>,
}

/// A service that exited on its own.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct ServiceExit {
    pub channel: String,
    pub service: String,
    /// Its exit code, or `None` if a signal ended it.
    pub exit_status: Option<i32>,
}

/// A setup step that exited non-zero.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct StepFailure {
    pub channel: String,
    /// Its position in its list, from 1.
    pub step: usize,
    pub command: String,
    /// Its exit code, or `None` if a signal ended it.
    pub exit_status: Option<i32>,
}

/// Parses a spec channel's `services`, `before`, `ready` and `after`; error paths are relative to
/// the channel.
pub(crate) fn parse(channel: &spec::Channel) -> Result<Setup, ParseErrors> {
    let mut errors: Vec<ParseError> = vec![];
    let mut parsed = Setup::new();

    for (name, service) in &channel.services {
        match parse_ready(&service.ready) {
            Ok(ready) => parsed = parsed.service(name, Service::new(&service.command, ready)),
            Err(e) => errors.extend(
                e.into_iter()
                    .map(|e| e.prefixed(&["services", name.as_str(), "ready"])),
            ),
        }
    }
    for command in &channel.before {
        parsed = parsed.before(command);
    }
    if let Some(ready) = &channel.ready {
        match parse_ready(ready) {
            Ok(ready) => parsed = parsed.ready(ready),
            Err(e) => errors.extend(e.into_iter().map(|e| e.prefixed(&["ready"]))),
        }
    }
    for command in &channel.after {
        parsed = parsed.after(command);
    }

    if errors.is_empty() {
        Ok(parsed)
    } else {
        Err(errors.into())
    }
}

fn parse_ready(ready: &spec::Ready) -> Result<Ready, ParseErrors> {
    let mut parsed = match (&ready.http, &ready.command) {
        (Some(url), None) => Ready::http(url),
        (None, Some(command)) => Ready::command(command),
        _ => {
            return Err(ParseError::invalid("set exactly one of `http` and `command`").into());
        }
    };
    if let Some(timeout) = &ready.timeout {
        let duration = timeout
            .parse::<jiff::SignedDuration>()
            .ok()
            .filter(|d| d.is_positive())
            .and_then(|d| Duration::try_from(d).ok())
            .ok_or_else(|| {
                ParseError::invalid(format!(
                    "`{timeout}` isn't a positive duration, such as `30s` or `2m`"
                ))
                .at(["timeout"])
            })?;
        parsed = parsed.timeout(duration);
    }
    Ok(parsed)
}

pub(crate) type OnSetup = Box<dyn FnMut(&str) + Send>;

#[derive(Clone, Copy)]
enum Phase {
    Before,
    After,
}

impl Phase {
    fn name(self) -> &'static str {
        match self {
            Phase::Before => "before",
            Phase::After => "after",
        }
    }
}

/// Runs channels' setups and tears them down, keeping what it started.
pub(crate) struct SetupRunner {
    tx: Sender<LogRow>,
    stop: StopHandle,
    on_setup: Option<OnSetup>,
    services: Vec<RunningService>,
    after: Vec<(String, Vec<String>)>,
    report: SetupReport,
    torn_down: bool,
}

impl SetupRunner {
    pub(crate) fn new(tx: Sender<LogRow>, stop: StopHandle, on_setup: Option<OnSetup>) -> Self {
        SetupRunner {
            tx,
            stop,
            on_setup,
            services: vec![],
            after: vec![],
            report: SetupReport::default(),
            torn_down: false,
        }
    }

    /// Runs `channel`'s setup up to its readiness check. Once it has begun, its services and
    /// `after` steps are kept for teardown, even when it fails.
    pub(crate) fn run(&mut self, channel: &str, setup: Setup) -> Result<(), BuildError> {
        self.after.push((channel.to_string(), setup.after));
        let failed = |message: String| BuildError::Setup {
            channel: channel.to_string(),
            message,
        };

        for (name, service) in setup.services {
            self.notify(&format!("{channel}: starting service `{name}`"));
            let running = self.start_service(channel, &name, &service.command)?;
            self.services.push(running);
            let running = self.services.last().expect("just pushed");
            self.wait_ready(&service.ready, Some(running))
                .map_err(|message| failed(format!("service `{name}` {message}")))?;
        }

        for (index, command) in setup.before.iter().enumerate() {
            let step = index + 1;
            self.notify(&format!("{channel}: running `{command}`"));
            let (status, tail) = self
                .run_step(channel, Phase::Before, step, command, true)
                .map_err(|e| failed(format!("before step {step} failed to start: {e}")))?;
            if self.stop.is_stopped() {
                return Err(failed("stopped".into()));
            }
            if !status.success() {
                return Err(failed(with_tail(
                    format!("before step {step} (`{command}`) exited with {status}"),
                    &tail,
                )));
            }
        }

        if let Some(ready) = &setup.ready {
            self.notify(&format!("{channel}: waiting until ready"));
            self.wait_ready(ready, None)
                .map_err(|message| failed(format!("not ready: {message}")))?;
        }

        Ok(())
    }

    /// Stops the services, last started first, then runs every `after` step. Runs once; later
    /// calls do nothing.
    pub(crate) fn teardown(&mut self) {
        if self.torn_down {
            return;
        }
        self.torn_down = true;

        for service in self.services.drain(..).rev().collect::<Vec<_>>() {
            if let Some(status) = service.state.exit() {
                self.report.exited_services.push(ServiceExit {
                    channel: service.channel.clone(),
                    service: service.name.clone(),
                    exit_status: status.code(),
                });
            } else {
                self.notify(&format!(
                    "{}: stopping service `{}`",
                    service.channel, service.name
                ));
            }
            service.stop(&self.stop);
        }

        for (channel, steps) in std::mem::take(&mut self.after) {
            for (index, command) in steps.iter().enumerate() {
                let step = index + 1;
                self.notify(&format!("{channel}: running `{command}`"));
                let exit_status = match self.run_step(&channel, Phase::After, step, command, false)
                {
                    Ok((status, _)) if status.success() => continue,
                    Ok((status, _)) => status.code(),
                    Err(error) => {
                        self.send_output(
                            &channel,
                            Level::Warning,
                            format!("after step {step} failed to start: {error}"),
                            step_tag(Phase::After, step),
                        );
                        None
                    }
                };
                self.report.failed_steps.push(StepFailure {
                    channel: channel.clone(),
                    step,
                    command: command.clone(),
                    exit_status,
                });
            }
        }
    }

    pub(crate) fn report(&self) -> &SetupReport {
        &self.report
    }

    fn notify(&mut self, message: &str) {
        if let Some(on_setup) = self.on_setup.as_mut() {
            on_setup(message);
        }
    }

    fn send_output(&self, channel: &str, level: Level, message: String, tag: Value) {
        let _ = self.tx.send(LogRow::Output(
            Output::new(channel, level, message)
                .metadata(vec![GeneratorMetadata::new("setup").data(tag)]),
        ));
    }

    /// Runs one step to completion, logging its output and a `setup` metadata row. When
    /// `stoppable`, a stop kills it.
    fn run_step(
        &self,
        channel: &str,
        phase: Phase,
        step: usize,
        command: &str,
        stoppable: bool,
    ) -> std::io::Result<(ExitStatus, String)> {
        let started_at = Timestamp::now();
        let mut child = spawn(command)?;
        let pid = child.id();
        self.stop.track(pid);
        let tail = StderrTail::default();
        let mut readers =
            spawn_readers(&mut child, &self.tx, channel, step_tag(phase, step), &tail);

        let status = loop {
            if let Some(status) = child.try_wait()? {
                break status;
            }
            if self.stop.wait_timeout(STEP_POLL_INTERVAL) && stoppable {
                kill_tree(pid, true);
                break child.wait()?;
            }
        };
        self.stop.untrack(pid);
        join_readers(&mut readers);

        let _ = self.tx.send(LogRow::Metadata(
            Metadata::new("setup").segment(channel).data(json!({
                "channel": channel,
                "phase": phase.name(),
                "step": step,
                "command": command,
                "started_at": started_at.as_millisecond(),
                "ended_at": Timestamp::now().as_millisecond(),
                "exit_status": status.code(),
            })),
        ));
        Ok((status, tail.text()))
    }

    fn start_service(
        &self,
        channel: &str,
        name: &str,
        command: &str,
    ) -> Result<RunningService, BuildError> {
        let started_at = Timestamp::now();
        let mut child = spawn(command).map_err(|e| BuildError::Setup {
            channel: channel.to_string(),
            message: format!("service `{name}` failed to start: {e}"),
        })?;
        let pid = child.id();
        self.stop.track(pid);
        let tail = StderrTail::default();
        let readers = spawn_readers(
            &mut child,
            &self.tx,
            channel,
            json!({ "phase": "service", "service": name }),
            &tail,
        );
        let state = Arc::new(ServiceState::default());
        let watcher = {
            let state = state.clone();
            let tx = self.tx.clone();
            let stop = self.stop.clone();
            let (channel, name, command) =
                (channel.to_string(), name.to_string(), command.to_string());
            thread::spawn(move || {
                let status = child.wait();
                stop.untrack(pid);
                let stopped = state.is_stopping();
                let code = status.as_ref().ok().and_then(ExitStatus::code);
                if !stopped {
                    let described = status
                        .as_ref()
                        .map_or_else(|e| e.to_string(), ToString::to_string);
                    let _ = tx.send(LogRow::Output(
                        Output::new(
                            &channel,
                            Level::Error,
                            format!("service `{name}` exited with {described}"),
                        )
                        .metadata(vec![
                            GeneratorMetadata::new("setup").data(json!({
                                "phase": "service",
                                "service": name,
                            })),
                        ]),
                    ));
                }
                let _ = tx.send(LogRow::Metadata(
                    Metadata::new("setup").segment(&channel).data(json!({
                        "channel": channel,
                        "phase": "service",
                        "service": name,
                        "command": command,
                        "started_at": started_at.as_millisecond(),
                        "ended_at": Timestamp::now().as_millisecond(),
                        "exit_status": code,
                        "stopped": stopped,
                    })),
                ));
                state.exited(status.ok());
            })
        };
        Ok(RunningService {
            channel: channel.to_string(),
            name: name.to_string(),
            pid,
            state,
            tail,
            readers,
            watcher,
        })
    }

    /// Retries `ready` until it passes, its timeout runs out, the proxy is stopped, or `service`
    /// exits; the error says which, with the last failure.
    fn wait_ready(&self, ready: &Ready, service: Option<&RunningService>) -> Result<(), String> {
        let deadline = Instant::now() + ready.timeout;
        loop {
            let failure = match check(&ready.check) {
                Ok(()) => return Ok(()),
                Err(Failure::Fatal(message)) => return Err(message),
                Err(Failure::NotYet(message)) => message,
            };
            if let Some(service) = service
                && let Some(status) = service.state.exit()
            {
                return Err(with_tail(
                    format!("exited with {status} before it was ready"),
                    &service.tail.text(),
                ));
            }
            if Instant::now() >= deadline {
                return Err(format!(
                    "wasn't ready within {}s: {failure}",
                    ready.timeout.as_secs_f64()
                ));
            }
            if self.stop.wait_timeout(READY_POLL_INTERVAL) {
                return Err("stopped while waiting until ready".into());
            }
        }
    }
}

impl Drop for SetupRunner {
    fn drop(&mut self) {
        self.teardown();
    }
}

impl std::fmt::Debug for SetupRunner {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SetupRunner").finish_non_exhaustive()
    }
}

struct RunningService {
    channel: String,
    name: String,
    pid: u32,
    state: Arc<ServiceState>,
    tail: StderrTail,
    readers: Vec<JoinHandle<()>>,
    watcher: JoinHandle<()>,
}

impl RunningService {
    /// Stops the service if it is still running: politely first, then by force.
    fn stop(mut self, stop: &StopHandle) {
        self.state.stopping();
        if self.state.exit().is_none() {
            kill_tree(self.pid, false);
            if !self.state.wait_exit(SERVICE_STOP_GRACE) {
                kill_tree(self.pid, true);
                self.state.wait_exit(SERVICE_KILL_WAIT);
            }
        }
        stop.untrack(self.pid);
        if self.watcher.is_finished() {
            let _ = self.watcher.join();
        }
        join_readers(&mut self.readers);
    }
}

/// A service's exit, set by its watcher thread.
#[derive(Default)]
struct ServiceState {
    exit: Mutex<Exit>,
    changed: Condvar,
}

#[derive(Default)]
struct Exit {
    stopping: bool,
    status: Option<Option<ExitStatus>>,
}

impl ServiceState {
    fn lock(&self) -> std::sync::MutexGuard<'_, Exit> {
        self.exit.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn stopping(&self) {
        self.lock().stopping = true;
    }

    fn is_stopping(&self) -> bool {
        self.lock().stopping
    }

    fn exited(&self, status: Option<ExitStatus>) {
        self.lock().status = Some(status);
        self.changed.notify_all();
    }

    /// Its exit status, once it has exited and the status could be read.
    fn exit(&self) -> Option<ExitStatus> {
        self.lock().status.flatten()
    }

    /// Waits up to `timeout` for it to exit; returns whether it did.
    fn wait_exit(&self, timeout: Duration) -> bool {
        let (guard, _) = self
            .changed
            .wait_timeout_while(self.lock(), timeout, |exit| exit.status.is_none())
            .unwrap_or_else(PoisonError::into_inner);
        guard.status.is_some()
    }
}

enum Failure {
    /// Retrying can't help, e.g. a variable in the URL isn't set.
    Fatal(String),
    NotYet(String),
}

fn check(check: &Check) -> Result<(), Failure> {
    match check {
        Check::Http(url) => {
            let url = expand_env(url).map_err(Failure::Fatal)?;
            let agent: ureq::Agent = ureq::Agent::config_builder()
                .timeout_global(Some(READY_REQUEST_TIMEOUT))
                .http_status_as_error(false)
                .build()
                .into();
            match agent.get(&url).call() {
                Ok(response) if response.status().is_success() => Ok(()),
                Ok(response) => Err(Failure::NotYet(format!(
                    "{url} answered {}",
                    response.status()
                ))),
                Err(error) => Err(Failure::NotYet(format!("{url}: {error}"))),
            }
        }
        Check::Command(command) => {
            let output = shell(command)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::piped())
                .output()
                .map_err(|e| Failure::Fatal(format!("`{command}` failed to start: {e}")))?;
            if output.status.success() {
                Ok(())
            } else {
                let stderr = String::from_utf8_lossy(&output.stderr);
                Err(Failure::NotYet(with_tail(
                    format!("`{command}` exited with {}", output.status),
                    stderr.trim(),
                )))
            }
        }
    }
}

/// Replaces `$NAME` and `${NAME}` with environment variables; an unset one is an error.
pub(crate) fn expand_env(text: &str) -> Result<String, String> {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find('$') {
        out.push_str(&rest[..at]);
        let after = &rest[at + 1..];
        let (name, consumed) = if let Some(braced) = after.strip_prefix('{') {
            match braced.find('}') {
                Some(end) => (&braced[..end], end + 2),
                None => return Err(format!("unclosed `${{` in `{text}`")),
            }
        } else {
            let end = after
                .char_indices()
                .find(|&(i, c)| {
                    !(c == '_' || c.is_ascii_alphabetic() || (i > 0 && c.is_ascii_digit()))
                })
                .map_or(after.len(), |(i, _)| i);
            (&after[..end], end)
        };
        if name.is_empty() {
            out.push('$');
            rest = after;
            continue;
        }
        let value =
            std::env::var(name).map_err(|_| format!("environment variable `{name}` is not set"))?;
        out.push_str(&value);
        rest = &after[consumed..];
    }
    out.push_str(rest);
    Ok(out)
}

fn spawn(command: &str) -> std::io::Result<Child> {
    shell(command)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
}

fn step_tag(phase: Phase, step: usize) -> Value {
    json!({ "phase": phase.name(), "step": step })
}

fn with_tail(message: String, tail: &str) -> String {
    if tail.is_empty() {
        message
    } else {
        format!("{message}:\n{tail}")
    }
}

/// Logs each non-empty line of `child`'s stdout (info) and stderr (warning, kept in `tail`) as an
/// output on `channel`, tagged with `tag`. Stderr isn't an error level, since many tools log
/// normal progress there, and a signal counting a channel's errors shouldn't count it.
fn spawn_readers(
    child: &mut Child,
    tx: &Sender<LogRow>,
    channel: &str,
    tag: Value,
    tail: &StderrTail,
) -> Vec<JoinHandle<()>> {
    let mut readers = vec![];
    if let Some(stdout) = child.stdout.take() {
        readers.push(spawn_reader(stdout, Level::Info, tx, channel, &tag, None));
    }
    if let Some(stderr) = child.stderr.take() {
        readers.push(spawn_reader(
            stderr,
            Level::Warning,
            tx,
            channel,
            &tag,
            Some(tail.clone()),
        ));
    }
    readers
}

fn spawn_reader(
    pipe: impl Read + Send + 'static,
    level: Level,
    tx: &Sender<LogRow>,
    channel: &str,
    tag: &Value,
    tail: Option<StderrTail>,
) -> JoinHandle<()> {
    let tx = tx.clone();
    let channel = channel.to_string();
    let tag = tag.clone();
    thread::spawn(move || {
        for line in BufReader::new(pipe).lines().map_while(Result::ok) {
            if line.is_empty() {
                continue;
            }
            if let Some(tail) = &tail {
                tail.push(&line);
            }
            let output = Output::new(&channel, level, line)
                .metadata(vec![GeneratorMetadata::new("setup").data(tag.clone())]);
            if tx.send(LogRow::Output(output)).is_err() {
                break;
            }
        }
    })
}

/// Signals the process group led by `pid` (each setup process leads its own): SIGTERM, or
/// SIGKILL when `force`. On Windows, kills the process tree either way.
pub(crate) fn kill_tree(pid: u32, force: bool) {
    #[cfg(unix)]
    {
        let signal = if force { libc::SIGKILL } else { libc::SIGTERM };
        if let Ok(pgid) = libc::pid_t::try_from(pid) {
            // SAFETY: killpg only sends a signal; a stale pid makes it fail with ESRCH.
            unsafe {
                libc::killpg(pgid, signal);
            }
        }
    }
    #[cfg(windows)]
    {
        let _ = force;
        let _ = std::process::Command::new("taskkill")
            .args(["/T", "/F", "/PID", &pid.to_string()])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expand_env_replaces_plain_and_braced_variables() {
        // SAFETY: tests that read these names don't run concurrently with other writers.
        unsafe {
            std::env::set_var("RNGO_SETUP_TEST_HOST", "localhost");
            std::env::set_var("RNGO_SETUP_TEST_PORT", "8080");
        }
        assert_eq!(
            expand_env("http://$RNGO_SETUP_TEST_HOST:${RNGO_SETUP_TEST_PORT}/health").unwrap(),
            "http://localhost:8080/health"
        );
        assert_eq!(expand_env("cost: $5 and $").unwrap(), "cost: $5 and $");
    }

    #[test]
    fn expand_env_rejects_unset_variables() {
        let error = expand_env("${RNGO_SETUP_TEST_UNSET}/health").unwrap_err();
        assert!(error.contains("RNGO_SETUP_TEST_UNSET"), "{error}");
        assert!(expand_env("${OPEN").is_err());
    }
}
