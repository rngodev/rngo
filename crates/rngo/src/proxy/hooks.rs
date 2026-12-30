//! A channel's hooks: named commands, services and checks rngo runs around an eval, in a setup
//! phase before the proxy sends any input and a teardown phase when it finishes, each ordered by
//! the hooks' `needs`.

use crate::effect::generator::GeneratorMetadata;
use crate::error::{BuildError, ParseError, ParseErrors};
use crate::proxy::channel::{StderrTail, join_readers, shell};
use crate::proxy::output::LogRow;
use crate::proxy::stop::StopHandle;
use crate::{Level, Metadata, Output, spec};
use jiff::Timestamp;
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::{BufRead, BufReader, Read};
use std::process::{Child, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

const DEFAULT_READY_TIMEOUT: Duration = Duration::from_secs(30);
const READY_POLL_INTERVAL: Duration = Duration::from_millis(250);
const POLL_INTERVAL: Duration = Duration::from_millis(50);
const CHECK_POLL_INTERVAL: Duration = Duration::from_millis(5);
const SERVICE_STOP_GRACE: Duration = Duration::from_secs(5);
const SERVICE_KILL_WAIT: Duration = Duration::from_secs(2);

/// A channel's hooks, by name.
#[derive(Clone, Debug, Default)]
pub struct Hooks {
    hooks: Vec<(String, Hook)>,
}

impl Hooks {
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds a hook named `name`. Names must be unique.
    pub fn hook(mut self, name: impl Into<String>, hook: Hook) -> Self {
        self.hooks.push((name.into(), hook));
        self
    }
}

/// One hook: what it runs, in which phase, and the hooks it needs first.
#[derive(Clone, Debug)]
pub struct Hook {
    phase: Phase,
    needs: Vec<String>,
    run: Run,
}

impl Hook {
    /// A hook run before the proxy sends its first input.
    pub fn setup(run: Run) -> Self {
        Hook {
            phase: Phase::Setup,
            needs: vec![],
            run,
        }
    }

    /// A hook run when the proxy finishes, before its services are stopped. A `service` here
    /// fails the build.
    pub fn teardown(run: Run) -> Self {
        Hook {
            phase: Phase::Teardown,
            needs: vec![],
            run,
        }
    }

    /// Sets the hooks of the same channel that must succeed before this one starts. A teardown
    /// hook can need setup hooks; a setup hook can't need teardown hooks.
    pub fn needs<I, S>(mut self, needs: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.needs = needs.into_iter().map(Into::into).collect();
        self
    }
}

/// What a hook does.
#[derive(Clone, Debug)]
pub struct Run(RunKind);

#[derive(Clone, Debug)]
enum RunKind {
    Command(String),
    Service(String),
    Wait(Ready),
}

impl RunKind {
    fn name(&self) -> &'static str {
        match self {
            RunKind::Command(_) => "command",
            RunKind::Service(_) => "service",
            RunKind::Wait(_) => "wait",
        }
    }

    fn kind(&self) -> HookKind {
        match self {
            RunKind::Command(_) => HookKind::Command,
            RunKind::Service(_) => HookKind::Service,
            RunKind::Wait(_) => HookKind::Wait,
        }
    }
}

impl Run {
    /// Runs the shell command `command` to completion; it fails if the command exits non-zero.
    pub fn command(command: impl Into<String>) -> Self {
        Run(RunKind::Command(command.into()))
    }

    /// Starts the shell command `command` and keeps it running until the proxy finishes. The hook
    /// succeeds as soon as the command has started.
    pub fn service(command: impl Into<String>) -> Self {
        Run(RunKind::Service(command.into()))
    }

    /// Retries `ready` until it passes or its timeout runs out.
    pub fn wait(ready: Ready) -> Self {
        Run(RunKind::Wait(ready))
    }
}

/// A command retried until it exits zero or its timeout (30 seconds by default) runs out.
#[derive(Clone, Debug)]
pub struct Ready {
    command: String,
    timeout: Duration,
}

impl Ready {
    /// Passes once the shell command `command` exits zero.
    pub fn new(command: impl Into<String>) -> Self {
        Ready {
            command: command.into(),
            timeout: DEFAULT_READY_TIMEOUT,
        }
    }

    pub fn timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }
}

/// What went wrong in hooks after the proxy was built, for its owner to report once it finishes.
#[derive(Clone, Debug, Default)]
#[non_exhaustive]
pub struct HookReport {
    /// Services that exited before the proxy stopped them.
    pub exited_services: Vec<ServiceExit>,
    /// Teardown hooks that failed.
    pub failed_hooks: Vec<HookFailure>,
    /// Teardown hooks that didn't run, because a hook they need failed or didn't run.
    pub skipped_hooks: Vec<SkippedHook>,
}

/// A service that exited on its own.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct ServiceExit {
    pub channel: String,
    /// The name of the hook that started it.
    pub service: String,
    /// Its exit code, or `None` if a signal ended it.
    pub exit_status: Option<i32>,
}

/// A teardown hook that failed.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct HookFailure {
    pub channel: String,
    pub hook: String,
    /// What went wrong, such as the command's exit status.
    pub message: String,
}

/// A teardown hook that didn't run.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct SkippedHook {
    pub channel: String,
    pub hook: String,
}

/// Parses a spec channel's `hooks`; error paths are relative to the channel.
pub(crate) fn parse(channel: &spec::Channel) -> Result<Hooks, ParseErrors> {
    let mut errors: Vec<ParseError> = vec![];
    let mut parsed = Hooks::new();

    for (name, hook) in &channel.hooks {
        let run = match &hook.run {
            spec::Run::Command { command } => Run::command(command),
            spec::Run::Service { command } => Run::service(command),
            spec::Run::Wait(ready) => {
                let mut parsed = Ready::new(&ready.command);
                if let Some(timeout) = ready.timeout {
                    parsed = parsed.timeout(Duration::from_secs(timeout.get().into()));
                }
                Run::wait(parsed)
            }
        };
        let phase = match hook.phase {
            spec::Phase::Setup => Phase::Setup,
            spec::Phase::Teardown => Phase::Teardown,
        };
        parsed = parsed.hook(
            name,
            Hook {
                phase,
                needs: hook.needs.clone(),
                run,
            },
        );
    }
    for invalid in validate(&parsed.hooks) {
        let mut path = vec!["hooks", invalid.hook.as_str()];
        path.extend(invalid.field);
        errors.push(ParseError::invalid(invalid.message).at(path));
    }

    if errors.is_empty() {
        Ok(parsed)
    } else {
        Err(errors.into())
    }
}

/// A rule a hook breaks: the hook, the field under it, and why.
struct Invalid {
    hook: String,
    field: Vec<&'static str>,
    message: String,
}

/// Checks hooks' names, `needs` and phases.
fn validate(hooks: &[(String, Hook)]) -> Vec<Invalid> {
    let mut invalid = vec![];
    let mut phases: HashMap<&str, Phase> = HashMap::new();
    for (name, hook) in hooks {
        if phases.insert(name, hook.phase).is_some() {
            invalid.push(Invalid {
                hook: name.clone(),
                field: vec![],
                message: "is declared more than once".into(),
            });
        }
    }
    for (name, hook) in hooks {
        if hook.phase == Phase::Teardown && matches!(hook.run.0, RunKind::Service(_)) {
            invalid.push(Invalid {
                hook: name.clone(),
                field: vec!["run", "type"],
                message: "is a `service`, which teardown hooks can't be".into(),
            });
        }
        for need in &hook.needs {
            match phases.get(need.as_str()) {
                None => invalid.push(Invalid {
                    hook: name.clone(),
                    field: vec!["needs"],
                    message: format!("needs `{need}`, which isn't a hook of this channel"),
                }),
                Some(Phase::Teardown) if hook.phase == Phase::Setup => invalid.push(Invalid {
                    hook: name.clone(),
                    field: vec!["needs"],
                    message: format!("is a setup hook, so it can't need teardown hook `{need}`"),
                }),
                Some(_) => {}
            }
        }
    }
    let needs: HashMap<&str, &[String]> = hooks
        .iter()
        .map(|(name, hook)| (name.as_str(), hook.needs.as_slice()))
        .collect();
    let in_cycle: Vec<&str> = hooks
        .iter()
        .map(|(name, _)| name.as_str())
        .filter(|name| reaches(&needs, name, name))
        .collect();
    for name in &in_cycle {
        invalid.push(Invalid {
            hook: name.to_string(),
            field: vec!["needs"],
            message: format!(
                "is in a cycle of `needs` among {}",
                in_cycle
                    .iter()
                    .map(|n| format!("`{n}`"))
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        });
    }
    invalid
}

/// Whether `target` is reachable from `from` through one or more `needs`.
fn reaches(needs: &HashMap<&str, &[String]>, from: &str, target: &str) -> bool {
    let mut seen = HashSet::new();
    let mut stack: Vec<&str> = needs
        .get(from)
        .map_or(vec![], |n| n.iter().map(String::as_str).collect());
    while let Some(name) = stack.pop() {
        if name == target {
            return true;
        }
        if seen.insert(name)
            && let Some(more) = needs.get(name)
        {
            stack.extend(more.iter().map(String::as_str));
        }
    }
    false
}

pub(crate) type OnHook = Box<dyn FnMut(&HookEvent) + Send>;

/// When a hook runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Phase {
    /// Before the proxy sends its first input.
    Setup,
    /// When the proxy finishes.
    Teardown,
}

/// A change in a hook's status, passed to [`ProxyBuilder::on_hook`](crate::ProxyBuilder::on_hook).
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct HookEvent {
    pub channel: String,
    pub hook: String,
    /// The phase under way. A service has events in both: it's started in setup and stopped in
    /// teardown.
    pub phase: Phase,
    pub kind: HookKind,
    pub status: HookStatus,
}

/// What kind of [`Run`] a hook has.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum HookKind {
    Command,
    Service,
    Wait,
}

/// Where a hook is in its phase.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum HookStatus {
    /// It is part of the phase. Every hook of a phase, across channels, is `Pending` before any
    /// of them starts; one with no later event never ran, because setup failed first.
    Pending,
    Started,
    /// It finished. For a service, it was launched (in setup) or stopped (in teardown).
    Succeeded,
    /// It failed, or is a service that exited on its own. A service can fail after succeeding.
    Failed {
        message: String,
    },
    /// It was running when setup failed or the proxy was stopped, so it was stopped too.
    Cancelled,
    /// It won't run, because a hook it needs failed or didn't run.
    Skipped,
}

impl Phase {
    fn name(self) -> &'static str {
        match self {
            Phase::Setup => "setup",
            Phase::Teardown => "teardown",
        }
    }
}

/// What a hook's worker thread needs to run it and log what it did.
#[derive(Clone)]
struct Context {
    tx: Sender<LogRow>,
    stop: StopHandle,
}

/// A channel's teardown hooks, kept until teardown with the setup hooks that succeeded.
struct ChannelTeardown {
    channel: String,
    hooks: Vec<(String, Hook)>,
    setup_succeeded: HashSet<String>,
}

/// A `command` or `wait` hook running on its worker thread.
struct RunningHook {
    kind: HookKind,
    cancel: Arc<AtomicBool>,
    worker: JoinHandle<()>,
}

/// Why a hook didn't succeed.
enum HookError {
    /// It was stopped through its `cancel` flag.
    Cancelled,
    Failed(String),
}

/// What running one phase of a channel's hooks came to.
struct PhaseOutcome {
    succeeded: HashSet<String>,
    /// Why setup failed; teardown failures go into the report instead.
    failure: Option<String>,
}

/// Runs channels' hooks and tears them down, keeping what it started.
pub(crate) struct HookRunner {
    context: Context,
    on_hook: Option<OnHook>,
    services: Vec<RunningService>,
    teardowns: Vec<ChannelTeardown>,
    report: HookReport,
    torn_down: bool,
}

impl HookRunner {
    pub(crate) fn new(tx: Sender<LogRow>, stop: StopHandle, on_hook: Option<OnHook>) -> Self {
        HookRunner {
            context: Context { tx, stop },
            on_hook,
            services: vec![],
            teardowns: vec![],
            report: HookReport::default(),
            torn_down: false,
        }
    }

    /// Reports the setup hooks of every channel in `hooks` as pending.
    pub(crate) fn announce_setup(&mut self, hooks: &[(String, Hooks)]) {
        for (channel, hooks) in hooks {
            self.announce(channel, Phase::Setup, &hooks.hooks);
        }
    }

    /// Reports the hooks in `hooks` that belong to `phase` as pending, in name order.
    fn announce(&mut self, channel: &str, phase: Phase, hooks: &[(String, Hook)]) {
        let mut hooks: Vec<_> = hooks.iter().filter(|(_, h)| h.phase == phase).collect();
        hooks.sort_by(|a, b| a.0.cmp(&b.0));
        for (name, hook) in hooks {
            self.notify(channel, phase, name, hook.run.0.kind(), HookStatus::Pending);
        }
    }

    /// Runs `channel`'s setup hooks. Once they have begun, its services and teardown hooks are
    /// kept for teardown, even when setup fails.
    pub(crate) fn run(&mut self, channel: &str, hooks: Hooks) -> Result<(), BuildError> {
        let failed = |message: String| BuildError::Setup {
            channel: channel.to_string(),
            message,
        };
        let invalid = validate(&hooks.hooks);
        if !invalid.is_empty() {
            return Err(failed(
                invalid
                    .iter()
                    .map(|i| format!("hook `{}` {}", i.hook, i.message))
                    .collect::<Vec<_>>()
                    .join("; "),
            ));
        }
        let (setup, teardown): (Vec<_>, Vec<_>) = hooks
            .hooks
            .into_iter()
            .partition(|(_, hook)| hook.phase == Phase::Setup);
        let index = self.teardowns.len();
        self.teardowns.push(ChannelTeardown {
            channel: channel.to_string(),
            hooks: teardown,
            setup_succeeded: HashSet::new(),
        });

        let outcome = self.run_phase(channel, Phase::Setup, setup, &HashSet::new());
        self.teardowns[index].setup_succeeded = outcome.succeeded;
        match outcome.failure {
            Some(message) => Err(failed(message)),
            None => Ok(()),
        }
    }

    /// Runs every channel's teardown hooks, latest setup first, then stops the services, last
    /// started first. Runs once; later calls do nothing.
    pub(crate) fn teardown(&mut self) {
        if self.torn_down {
            return;
        }
        self.torn_down = true;

        let teardowns: Vec<_> = std::mem::take(&mut self.teardowns)
            .into_iter()
            .rev()
            .collect();
        let services: Vec<_> = self.services.drain(..).rev().collect();
        for teardown in &teardowns {
            self.announce(&teardown.channel, Phase::Teardown, &teardown.hooks);
        }
        for service in services.iter().filter(|service| !service.exit_reported) {
            self.notify_service(service, Phase::Teardown, HookStatus::Pending);
        }

        for teardown in teardowns {
            self.run_phase(
                &teardown.channel,
                Phase::Teardown,
                teardown.hooks,
                &teardown.setup_succeeded,
            );
        }

        for service in services {
            if let Some(status) = service.state.exit() {
                self.report.exited_services.push(ServiceExit {
                    channel: service.channel.clone(),
                    service: service.name.clone(),
                    exit_status: status.code(),
                });
                if !service.exit_reported {
                    let message = with_tail(format!("exited with {status}"), &service.tail.text());
                    self.notify_service(&service, Phase::Teardown, HookStatus::Failed { message });
                }
                service.stop(&self.context.stop);
            } else {
                self.notify_service(&service, Phase::Teardown, HookStatus::Started);
                let (channel, name) = (service.channel.clone(), service.name.clone());
                service.stop(&self.context.stop);
                self.notify(
                    &channel,
                    Phase::Teardown,
                    &name,
                    HookKind::Service,
                    HookStatus::Succeeded,
                );
            }
        }
    }

    pub(crate) fn report(&self) -> &HookReport {
        &self.report
    }

    /// Runs one phase of a channel's hooks, each once the hooks it needs have succeeded, starting
    /// those ready at the same time in name order. In setup, the first failure, a service exiting
    /// or a stop ends the phase and stops the hooks still running. In teardown, a failure is
    /// reported and the hooks that need it are skipped, as are those needing a setup hook that
    /// isn't in `setup_succeeded`.
    fn run_phase(
        &mut self,
        channel: &str,
        phase: Phase,
        hooks: Vec<(String, Hook)>,
        setup_succeeded: &HashSet<String>,
    ) -> PhaseOutcome {
        let in_phase: HashSet<String> = hooks.iter().map(|(name, _)| name.clone()).collect();
        let mut pending: BTreeMap<String, Hook> = hooks.into_iter().collect();
        let mut succeeded: HashSet<String> = HashSet::new();
        let mut unsuccessful: HashSet<String> = HashSet::new();
        let mut running: HashMap<String, RunningHook> = HashMap::new();
        let (done_tx, done_rx) = mpsc::channel::<(String, Result<(), HookError>)>();
        let watched = self.services.len();
        let mut failure: Option<String> = None;

        loop {
            while failure.is_none() {
                let mut progressed = false;
                let names: Vec<String> = pending.keys().cloned().collect();
                for name in names {
                    let needs = &pending[&name].needs;
                    let blocked = needs.iter().any(|need| {
                        if in_phase.contains(need) {
                            unsuccessful.contains(need)
                        } else {
                            !setup_succeeded.contains(need)
                        }
                    });
                    let ready = needs
                        .iter()
                        .all(|need| succeeded.contains(need) || setup_succeeded.contains(need));
                    if blocked {
                        let hook = pending.remove(&name).expect("pending");
                        self.skip(channel, phase, &name, &hook.run.0);
                        unsuccessful.insert(name);
                        progressed = true;
                        continue;
                    }
                    if !ready {
                        continue;
                    }
                    let hook = pending.remove(&name).expect("pending");
                    progressed = true;
                    let hook_kind = hook.run.0.kind();
                    self.notify(channel, phase, &name, hook_kind, HookStatus::Started);
                    match hook.run.0 {
                        RunKind::Service(command) => {
                            match self.start_service(channel, &name, &command) {
                                Ok(service) => {
                                    self.services.push(service);
                                    let status = HookStatus::Succeeded;
                                    self.notify(channel, phase, &name, hook_kind, status);
                                    succeeded.insert(name);
                                }
                                Err(message) => {
                                    failure = Some(format!("hook `{name}` {message}"));
                                    let status = HookStatus::Failed { message };
                                    self.notify(channel, phase, &name, hook_kind, status);
                                    break;
                                }
                            }
                        }
                        kind => {
                            let cancel = Arc::new(AtomicBool::new(false));
                            let worker = {
                                let (context, cancel, tx) =
                                    (self.context.clone(), cancel.clone(), done_tx.clone());
                                let (channel, name) = (channel.to_string(), name.clone());
                                thread::spawn(move || {
                                    let result =
                                        run_hook(&context, &channel, phase, &name, &kind, &cancel);
                                    let _ = tx.send((name, result));
                                })
                            };
                            running.insert(
                                name,
                                RunningHook {
                                    kind: hook_kind,
                                    cancel,
                                    worker,
                                },
                            );
                        }
                    }
                }
                if !progressed {
                    break;
                }
            }

            if running.is_empty() {
                break;
            }
            match done_rx.recv_timeout(POLL_INTERVAL) {
                Ok((name, result)) => {
                    let hook = running.remove(&name).expect("running");
                    let _ = hook.worker.join();
                    let status = match &result {
                        Ok(()) => HookStatus::Succeeded,
                        Err(HookError::Cancelled) => HookStatus::Cancelled,
                        Err(HookError::Failed(message)) => HookStatus::Failed {
                            message: message.clone(),
                        },
                    };
                    self.notify(channel, phase, &name, hook.kind, status);
                    match result {
                        Ok(()) => {
                            succeeded.insert(name);
                        }
                        Err(HookError::Cancelled) => {
                            unsuccessful.insert(name);
                        }
                        Err(HookError::Failed(message)) => {
                            unsuccessful.insert(name.clone());
                            match phase {
                                Phase::Setup => {
                                    failure.get_or_insert(format!("hook `{name}` {message}"));
                                }
                                Phase::Teardown => self.teardown_failed(channel, name, message),
                            }
                        }
                    }
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => unreachable!("done_tx is held here"),
            }
            if phase == Phase::Setup && failure.is_none() {
                failure = self.setup_interrupted(watched, " during setup");
            }
            if failure.is_some() {
                for hook in running.values() {
                    hook.cancel.store(true, Ordering::Relaxed);
                }
            }
        }

        if phase == Phase::Setup && failure.is_none() {
            failure = self.setup_interrupted(watched, " before setup finished");
        }
        PhaseOutcome { succeeded, failure }
    }

    /// Why setup must stop now, if it must: a service from index `watched` on has exited, or the
    /// proxy was stopped.
    fn setup_interrupted(&mut self, watched: usize, when: &str) -> Option<String> {
        if let Some((index, status)) = self.exited_service(watched) {
            self.services[index].exit_reported = true;
            let service = &self.services[index];
            let exit = with_tail(format!("exited with {status}{when}"), &service.tail.text());
            let (channel, name) = (service.channel.clone(), service.name.clone());
            let failure = format!("service `{name}` {exit}");
            self.notify(
                &channel,
                Phase::Setup,
                &name,
                HookKind::Service,
                HookStatus::Failed { message: exit },
            );
            Some(failure)
        } else if self.context.stop.is_stopped() {
            Some("stopped".into())
        } else {
            None
        }
    }

    fn teardown_failed(&mut self, channel: &str, hook: String, message: String) {
        send_output(
            &self.context.tx,
            channel,
            Level::Warning,
            format!("teardown hook `{hook}` {message}"),
            hook_tag(Phase::Teardown, &hook),
        );
        self.report.failed_hooks.push(HookFailure {
            channel: channel.to_string(),
            hook,
            message,
        });
    }

    /// Records a hook that won't run, because a hook it needs failed or didn't run.
    fn skip(&mut self, channel: &str, phase: Phase, hook: &str, run: &RunKind) {
        let now = Timestamp::now().as_millisecond();
        let _ = self.context.tx.send(LogRow::Metadata(
            Metadata::new("hook").segment(channel).data(json!({
                "channel": channel,
                "phase": phase.name(),
                "hook": hook,
                "type": run.name(),
                "started_at": now,
                "ended_at": now,
                "skipped": true,
            })),
        ));
        self.report.skipped_hooks.push(SkippedHook {
            channel: channel.to_string(),
            hook: hook.to_string(),
        });
        self.notify(channel, phase, hook, run.kind(), HookStatus::Skipped);
    }

    fn notify(
        &mut self,
        channel: &str,
        phase: Phase,
        hook: &str,
        kind: HookKind,
        status: HookStatus,
    ) {
        if let Some(on_hook) = self.on_hook.as_mut() {
            on_hook(&HookEvent {
                channel: channel.to_string(),
                hook: hook.to_string(),
                phase,
                kind,
                status,
            });
        }
    }

    fn notify_service(&mut self, service: &RunningService, phase: Phase, status: HookStatus) {
        self.notify(
            &service.channel,
            phase,
            &service.name,
            HookKind::Service,
            status,
        );
    }

    /// The index and exit status of the first service from index `from` on that has exited.
    fn exited_service(&self, from: usize) -> Option<(usize, ExitStatus)> {
        self.services
            .iter()
            .enumerate()
            .skip(from)
            .find_map(|(index, service)| Some((index, service.state.exit()?)))
    }

    fn start_service(
        &self,
        channel: &str,
        name: &str,
        command: &str,
    ) -> Result<RunningService, String> {
        let started_at = Timestamp::now();
        let mut child = spawn(command).map_err(|e| format!("failed to start: {e}"))?;
        let pid = child.id();
        self.context.stop.track(pid);
        let tail = StderrTail::default();
        let readers = spawn_readers(
            &mut child,
            &self.context.tx,
            channel,
            hook_tag(Phase::Setup, name),
            &tail,
        );
        let state = Arc::new(ServiceState::default());
        let watcher = {
            let state = state.clone();
            let tx = self.context.tx.clone();
            let stop = self.context.stop.clone();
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
                    send_output(
                        &tx,
                        &channel,
                        Level::Error,
                        format!("service `{name}` exited with {described}"),
                        hook_tag(Phase::Setup, &name),
                    );
                }
                let _ = tx.send(LogRow::Metadata(
                    Metadata::new("hook").segment(&channel).data(json!({
                        "channel": channel,
                        "phase": Phase::Setup.name(),
                        "hook": name,
                        "type": "service",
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
            exit_reported: false,
        })
    }
}

fn send_output(tx: &Sender<LogRow>, channel: &str, level: Level, message: String, tag: Value) {
    let _ = tx.send(LogRow::Output(
        Output::new(channel, level, message)
            .metadata(vec![GeneratorMetadata::new("hook").data(tag)]),
    ));
}

/// Runs a `command` or `wait` hook on its worker thread; the error says how it failed. Setting
/// `cancel` stops it.
fn run_hook(
    context: &Context,
    channel: &str,
    phase: Phase,
    name: &str,
    run: &RunKind,
    cancel: &AtomicBool,
) -> Result<(), HookError> {
    match run {
        RunKind::Command(command) => {
            let (status, tail) = run_command(context, channel, phase, name, command, cancel)
                .map_err(|e| HookError::Failed(format!("failed to start: {e}")))?;
            if cancel.load(Ordering::Relaxed) {
                Err(HookError::Cancelled)
            } else if status.success() {
                Ok(())
            } else {
                Err(HookError::Failed(with_tail(
                    format!("(`{command}`) exited with {status}"),
                    &tail,
                )))
            }
        }
        RunKind::Wait(ready) => {
            let started_at = Timestamp::now();
            let result = wait(&context.stop, ready, cancel);
            let _ = context.tx.send(LogRow::Metadata(
                Metadata::new("hook").segment(channel).data(json!({
                    "channel": channel,
                    "phase": phase.name(),
                    "hook": name,
                    "type": "wait",
                    "started_at": started_at.as_millisecond(),
                    "ended_at": Timestamp::now().as_millisecond(),
                    "passed": result.is_ok(),
                })),
            ));
            result
        }
        RunKind::Service(_) => Err(HookError::Failed(
            "is a service, which only runs in setup".into(),
        )),
    }
}

/// Runs one command to completion, logging its output and a `hook` metadata row. Setting
/// `cancel` kills it.
fn run_command(
    context: &Context,
    channel: &str,
    phase: Phase,
    name: &str,
    command: &str,
    cancel: &AtomicBool,
) -> std::io::Result<(ExitStatus, String)> {
    let started_at = Timestamp::now();
    let mut child = spawn(command)?;
    let pid = child.id();
    context.stop.track(pid);
    let tail = StderrTail::default();
    let mut readers = spawn_readers(
        &mut child,
        &context.tx,
        channel,
        hook_tag(phase, name),
        &tail,
    );
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if cancel.load(Ordering::Relaxed) {
            kill_tree(pid, true);
            break child.wait()?;
        }
        thread::sleep(POLL_INTERVAL);
    };
    context.stop.untrack(pid);
    join_readers(&mut readers);
    let _ = context.tx.send(LogRow::Metadata(
        Metadata::new("hook").segment(channel).data(json!({
            "channel": channel,
            "phase": phase.name(),
            "hook": name,
            "type": "command",
            "command": command,
            "started_at": started_at.as_millisecond(),
            "ended_at": Timestamp::now().as_millisecond(),
            "exit_status": status.code(),
        })),
    ));
    Ok((status, tail.text()))
}

/// Retries `ready` until it passes, its timeout runs out, or `cancel` is set; the error says
/// which, with the last failure. A check still running at that point is killed.
fn wait(stop: &StopHandle, ready: &Ready, cancel: &AtomicBool) -> Result<(), HookError> {
    let deadline = Instant::now() + ready.timeout;
    loop {
        let failure = match check(stop, &ready.command, deadline, cancel) {
            Ok(()) => return Ok(()),
            Err(Failure::Fatal(error)) => return Err(error),
            Err(Failure::NotYet(message)) => message,
        };
        if Instant::now() >= deadline {
            return Err(HookError::Failed(format!(
                "didn't pass within {}s: {failure}",
                ready.timeout.as_secs_f64()
            )));
        }
        let next = Instant::now() + READY_POLL_INTERVAL;
        while Instant::now() < next {
            if cancel.load(Ordering::Relaxed) {
                return Err(HookError::Cancelled);
            }
            thread::sleep(POLL_INTERVAL);
        }
    }
}

impl Drop for HookRunner {
    fn drop(&mut self) {
        self.teardown();
    }
}

impl std::fmt::Debug for HookRunner {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HookRunner").finish_non_exhaustive()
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
    /// Whether a setup event has already said that it exited.
    exit_reported: bool,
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
    /// Retrying can't help: the command couldn't be started, or the wait was cancelled.
    Fatal(HookError),
    NotYet(String),
}

/// Runs `command` once, killing it at `deadline` or once `cancel` is set; it passes if it exits zero.
fn check(
    stop: &StopHandle,
    command: &str,
    deadline: Instant,
    cancel: &AtomicBool,
) -> Result<(), Failure> {
    let failed_to_run =
        |e| Failure::Fatal(HookError::Failed(format!("`{command}` failed to run: {e}")));
    let mut child = shell(command)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(failed_to_run)?;
    let pid = child.id();
    stop.track(pid);
    let tail = StderrTail::default();
    let mut readers: Vec<_> = child
        .stderr
        .take()
        .map(|stderr| {
            let tail = tail.clone();
            thread::spawn(move || {
                for line in BufReader::new(stderr).lines().map_while(Result::ok) {
                    tail.push(&line);
                }
            })
        })
        .into_iter()
        .collect();

    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Ok(Some(status)),
            Ok(None) if cancel.load(Ordering::Relaxed) || Instant::now() >= deadline => {
                kill_tree(pid, true);
                break child.wait().map(|_| None);
            }
            Ok(None) => thread::sleep(CHECK_POLL_INTERVAL),
            Err(error) => break Err(error),
        }
    };
    stop.untrack(pid);
    join_readers(&mut readers);

    match status.map_err(failed_to_run)? {
        Some(status) if status.success() => Ok(()),
        Some(status) => Err(Failure::NotYet(with_tail(
            format!("`{command}` exited with {status}"),
            &tail.text(),
        ))),
        None if cancel.load(Ordering::Relaxed) => Err(Failure::Fatal(HookError::Cancelled)),
        None => Err(Failure::NotYet(with_tail(
            format!("`{command}` was still running"),
            &tail.text(),
        ))),
    }
}

fn spawn(command: &str) -> std::io::Result<Child> {
    shell(command)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
}

fn hook_tag(phase: Phase, hook: &str) -> Value {
    json!({ "phase": phase.name(), "hook": hook })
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
                .metadata(vec![GeneratorMetadata::new("hook").data(tag.clone())]);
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
