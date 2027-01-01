pub mod channel;
pub mod format;
pub mod hooks;
pub(crate) mod output;
mod running;
mod stop;

use crate::error::{BuildError, BuildErrors};
use crate::{ChannelError, Input, LogError, LogWriter, Metadata, ProxyError, SimpleLog};
use channel::{Channel, ChannelBuildContext, ChannelBuilder, JobResult, SendContext};
use hooks::{HookEvent, HookReport, HookRunner, Hooks, OnHook};
use jiff::Timestamp;
use output::{LogRow, OutputSender};
use running::{JobDone, Running};
use std::collections::HashMap;
use std::panic;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::mpsc::{self, Receiver, Sender};
use std::time::Duration;
pub use stop::StopHandle;

const WAIT_TICK: Duration = Duration::from_secs(1);

type OnWait = Box<dyn FnMut(Timestamp) + Send>;

pub struct Proxy {
    log_writer: Arc<dyn LogWriter>,
    channels: HashMap<String, Box<dyn Channel>>,
    output_tx: Sender<LogRow>,
    output_rx: Receiver<LogRow>,
    running: Running,
    /// The first error from a running input, until a call returns it.
    failure: Option<ChannelError>,
    realtime: bool,
    on_wait: Option<OnWait>,
    stop: StopHandle,
    last_channel: Option<String>,
    started: bool,
    finished: bool,
    hooks: HookRunner,
}

impl Proxy {
    pub fn builder() -> ProxyBuilder {
        ProxyBuilder::new()
    }

    /// Logs `input` and sends it to its channel ([`Input::channel`]), if it has one. In realtime
    /// mode, first waits until its timestamp. Before a wait, and before sending to a different
    /// channel than the last input's, flushes that last channel ([`Channel::flush`]), so `input`
    /// can rely on earlier inputs having arrived. Once stopped, does nothing. The first call records the
    /// `simulation_start` timing. An input naming a channel the proxy doesn't have is
    /// [`ProxyError::UnknownChannel`], and isn't logged.
    ///
    /// On a channel whose [`Channel::concurrency`] is above 1, returns once `input` has started.
    /// Before logging any input, waits for the running inputs it references or was triggered by,
    /// then for its channel to have room. An error from a running input is returned by a later
    /// call, which sends nothing.
    pub fn send(&mut self, input: &Input) -> Result<(), ProxyError> {
        if !self.started {
            self.started = true;
            self.record_timing("simulation_start")?;
        }

        if self.stop.is_stopped() {
            return Ok(());
        }

        if self.realtime && input.timestamp > Timestamp::now() {
            self.flush_last()?;
            if !self.wait_until(input.timestamp)? {
                return Ok(());
            }
        }

        if let Some(channel_key) = &input.channel
            && !self.channels.contains_key(channel_key)
        {
            return Err(ProxyError::UnknownChannel {
                effect: input.effect.clone(),
                channel: channel_key.clone(),
            });
        }

        if input.channel.is_some() && self.last_channel != input.channel {
            self.flush_last()?;
        }

        let concurrency = input
            .channel
            .as_ref()
            .and_then(|key| self.channels.get(key))
            .map_or(1, |channel| channel.concurrency());
        if !self.wait_for_room(input, concurrency)? {
            return Ok(());
        }

        self.log_writer.push_input(input.clone())?;

        if let Some(channel_key) = &input.channel
            && let Some(channel) = self.channels.get_mut(channel_key)
        {
            self.last_channel = Some(channel_key.clone());
            if concurrency > 1
                && let Some(job) = channel.job(input, &SendContext::new())
            {
                self.running.start(
                    input.id,
                    &input.effect,
                    channel_key,
                    job,
                    self.output_tx.clone(),
                )?;
                return self.drain_outputs();
            }
            let outputs = match channel.send(input, &SendContext::new()) {
                Ok(outputs) => outputs,
                Err(error) => {
                    self.drain_outputs()?;
                    return Err(error.into());
                }
            };
            // Log what the channel queued while sending, such as whether an `exec` command
            // failed, before its outputs, so the log knows when it indexes them.
            self.drain_outputs()?;
            for output in outputs {
                self.log_writer
                    .push_output(output.into_output(channel_key, Some(input.id)))?;
            }
        }

        self.drain_outputs()?;
        Ok(())
    }

    /// Flushes the channel the last input went to, if any, and logs its outputs.
    fn flush_last(&mut self) -> Result<(), ProxyError> {
        let Some(key) = self.last_channel.take() else {
            return Ok(());
        };
        let flushed = match self.channels.get_mut(&key) {
            Some(channel) => channel.flush(),
            None => Ok(()),
        };
        self.drain_outputs()?;
        Ok(flushed?)
    }

    /// Waits until no input of `effects` is running and logs their outputs. Does nothing unless a
    /// channel's [`Channel::concurrency`] is above 1. See
    /// [`Simulation::next_reads_outputs_of`](crate::Simulation::next_reads_outputs_of).
    pub fn wait_for_effects(&mut self, effects: &[String]) -> Result<(), ProxyError> {
        self.wait_while(|running| effects.iter().any(|effect| running.has_effect(effect)))?;
        self.take_failure()
    }

    /// Waits for the running inputs `input` depends on, and for its channel to have fewer than
    /// `concurrency` running; returns `false` if stopped meanwhile.
    fn wait_for_room(&mut self, input: &Input, concurrency: usize) -> Result<bool, ProxyError> {
        if self.running.is_empty() && self.failure.is_none() {
            return Ok(true);
        }
        self.wait_while(|running| {
            input
                .references
                .iter()
                .map(|reference| reference.input_id)
                .chain(input.triggered_by)
                .any(|id| running.has_input(id))
                || input
                    .channel
                    .as_ref()
                    .is_some_and(|key| running.on_channel(key) >= concurrency)
        })?;
        self.take_failure()?;
        Ok(!self.stop.is_stopped())
    }

    /// Logs rows as they arrive until `waiting` is false. `waiting` must only hold while an input
    /// is running.
    fn wait_while(&mut self, waiting: impl Fn(&Running) -> bool) -> Result<(), ProxyError> {
        self.drain_outputs()?;
        while waiting(&self.running) {
            let Ok(row) = self.output_rx.recv() else {
                break;
            };
            self.log_row(row)?;
        }
        Ok(())
    }

    fn take_failure(&mut self) -> Result<(), ProxyError> {
        self.failure
            .take()
            .map_or(Ok(()), |error| Err(error.into()))
    }

    /// A handle that can stop this proxy from any thread.
    pub fn stop_handle(&self) -> StopHandle {
        self.stop.clone()
    }

    /// Blocks until `timestamp` has passed, calling `on_wait` about once a second meanwhile;
    /// returns `false` if stopped first. Logs what running inputs report meanwhile.
    fn wait_until(&mut self, timestamp: Timestamp) -> Result<bool, ProxyError> {
        loop {
            self.drain_outputs()?;
            self.take_failure()?;
            let remaining = Timestamp::now().duration_until(timestamp);
            if !remaining.is_positive() {
                return Ok(true);
            }
            let remaining = remaining.unsigned_abs();

            if let Some(on_wait) = self.on_wait.as_mut() {
                on_wait(timestamp);
            }

            if self.stop.wait_timeout(remaining.min(WAIT_TICK)) {
                return Ok(false);
            }
        }
    }

    /// Waits for every running input, records the `simulation_end` timing (if anything was sent),
    /// finishes every channel, then tears down the channels' hooks (running teardown hooks, then
    /// stopping services), returning the first channel error once all that is done and the outputs
    /// are logged. What went wrong in hooks meanwhile is in [`Proxy::hook_report`].
    pub fn finish(&mut self) -> Result<(), ProxyError> {
        self.wait_while(|running| !running.is_empty())?;
        if self.started && !self.finished {
            self.finished = true;
            self.record_timing("simulation_end")?;
        }

        let mut failure = self.failure.take();
        let mut keys: Vec<_> = self.channels.keys().cloned().collect();
        keys.sort();
        for key in keys {
            if let Some(channel) = self.channels.get_mut(&key)
                && let Err(error) = channel.finish()
            {
                failure.get_or_insert(error);
            }
        }
        self.drain_outputs()?;
        self.hooks.teardown();
        self.drain_outputs()?;
        failure.map_or(Ok(()), |error| Err(error.into()))
    }

    /// Services that exited on their own and teardown hooks that failed or were skipped; complete
    /// once [`Proxy::finish`] has returned.
    pub fn hook_report(&self) -> &HookReport {
        self.hooks.report()
    }

    fn record_timing(&self, key: &str) -> Result<(), LogError> {
        self.log_writer
            .push_metadata(Metadata::new("timing").data(serde_json::json!({
                "key": key,
                "timestamp": Timestamp::now().as_millisecond(),
            })))
    }

    fn drain_outputs(&mut self) -> Result<(), ProxyError> {
        while let Ok(row) = self.output_rx.try_recv() {
            self.log_row(row)?;
        }
        Ok(())
    }

    fn log_row(&mut self, row: LogRow) -> Result<(), ProxyError> {
        match row {
            LogRow::Output(output) => self.log_writer.push_output(output)?,
            LogRow::Metadata(metadata) => self.log_writer.push_metadata(metadata)?,
            LogRow::Exec(run) => self.log_writer.push_exec(run)?,
            LogRow::Job(done) => self.finish_job(done)?,
        }
        Ok(())
    }

    /// Logs the results of `done`, and of those held back by it, keeping its error for later.
    /// Panics if its job did.
    fn finish_job(&mut self, done: JobDone) -> Result<(), LogError> {
        let result = match done.result {
            Ok(Ok(result)) => result,
            Ok(Err(error)) => {
                self.failure.get_or_insert(error);
                JobResult::default()
            }
            Err(payload) => {
                self.running
                    .finish(done.input_id, done.ended_at, JobResult::default());
                panic::resume_unwind(payload)
            }
        };
        for finished in self.running.finish(done.input_id, done.ended_at, result) {
            if let Some(run) = finished.result.exec {
                self.log_writer.push_exec(run)?;
            }
            for output in finished.result.outputs {
                self.log_writer.push_output(
                    output
                        .into_output(&finished.channel, Some(finished.input_id))
                        .timestamp(finished.ended_at),
                )?;
            }
        }
        Ok(())
    }
}

impl Drop for Proxy {
    fn drop(&mut self) {
        while !self.running.is_empty() {
            let Ok(row) = self.output_rx.recv() else {
                break;
            };
            if let LogRow::Job(JobDone {
                input_id,
                ended_at,
                result: Err(_),
            }) = row
            {
                self.running
                    .finish(input_id, ended_at, JobResult::default());
            } else {
                let _ = self.log_row(row);
            }
        }
        self.hooks.teardown();
        let _ = self.drain_outputs();
    }
}

pub struct ProxyBuilder {
    log_writer: Option<Arc<dyn LogWriter>>,
    channel_builders: Vec<(String, Box<dyn ChannelBuilder>)>,
    hooks: Vec<(String, Hooks)>,
    realtime: bool,
    on_wait: Option<OnWait>,
    on_hook: Option<OnHook>,
    stop: StopHandle,
    dir: Option<PathBuf>,
}

impl ProxyBuilder {
    pub fn new() -> Self {
        Self {
            log_writer: None,
            channel_builders: vec![],
            hooks: vec![],
            dir: None,
            realtime: false,
            on_wait: None,
            on_hook: None,
            stop: StopHandle::new(),
        }
    }

    pub fn log_writer<T: LogWriter + 'static>(mut self, writer: Arc<T>) -> Self {
        self.log_writer = Some(writer as Arc<dyn LogWriter>);
        self
    }

    /// When true, holds each input until its timestamp has passed; otherwise sends it right away.
    pub fn realtime(mut self, value: bool) -> Self {
        self.realtime = value;
        self
    }

    /// Called with the awaited timestamp when a realtime wait starts and about once a second
    /// while it lasts.
    pub fn on_wait(mut self, f: impl FnMut(Timestamp) + Send + 'static) -> Self {
        self.on_wait = Some(Box::new(f));
        self
    }

    /// A directory channels may write files in, such as the `batch` channel's batch files.
    /// Without one, such channels use a new directory under the system's temporary directory.
    pub fn dir(mut self, dir: impl Into<PathBuf>) -> Self {
        self.dir = Some(dir.into());
        self
    }

    /// Called each time a hook's status changes, e.g. to show progress. It runs on the thread
    /// that builds or finishes the proxy, which waits for it.
    pub fn on_hook(mut self, f: impl FnMut(&HookEvent) + Send + 'static) -> Self {
        self.on_hook = Some(Box::new(f));
        self
    }

    /// Uses `handle` to stop the built proxy, so it can be shared before the proxy exists.
    pub fn stop_handle(mut self, handle: StopHandle) -> Self {
        self.stop = handle;
        self
    }

    /// Adds a channel under `key`.
    pub fn channel(
        mut self,
        key: impl Into<String>,
        builder: impl ChannelBuilder + 'static,
    ) -> Self {
        self.channel_builders.push((key.into(), Box::new(builder)));
        self
    }

    /// Gives the channel under `key` hooks: `build` runs their setup phase (channels in key order)
    /// before building any channel, and [`Proxy::finish`] runs their teardown phase.
    pub fn hooks(mut self, key: impl Into<String>, hooks: Hooks) -> Self {
        self.hooks.push((key.into(), hooks));
        self
    }

    /// Describes the channels to the log, runs their setup hooks, then builds them. If a hook or a
    /// channel fails, tears down what started (logging its outputs) before returning the errors.
    pub fn build(mut self) -> Result<Proxy, BuildErrors> {
        let mut errors = vec![];
        let mut channels = HashMap::new();
        let (output_tx, output_rx) = mpsc::channel::<LogRow>();

        let log_writer = self
            .log_writer
            .take()
            .unwrap_or_else(|| Arc::new(SimpleLog::new()));

        for (key, _) in &self.hooks {
            if !self
                .channel_builders
                .iter()
                .any(|(channel, _)| channel == key)
            {
                errors.push(BuildError::proxy(format!(
                    "hooks for unknown channel `{key}`"
                )));
            }
        }
        for (key, builder) in &self.channel_builders {
            if let Err(error) = log_writer.describe_channel(key, builder.kind()) {
                errors.push(BuildError::proxy(format!(
                    "failed to log channel `{key}`: {error}"
                )));
            }
        }
        if !errors.is_empty() {
            return Err(errors.into());
        }

        let mut runner = HookRunner::new(output_tx.clone(), self.stop.clone(), self.on_hook.take());
        let mut hooks = std::mem::take(&mut self.hooks);
        hooks.sort_by(|a, b| a.0.cmp(&b.0));
        runner.announce_setup(&hooks);
        for (key, channel_hooks) in hooks {
            if let Err(error) = runner.run(&key, channel_hooks) {
                errors.push(error);
                break;
            }
        }
        drain(&output_rx, log_writer.as_ref());

        if errors.is_empty() {
            for (key, channel_builder) in std::mem::take(&mut self.channel_builders) {
                let outputs = OutputSender::new(&key, output_tx.clone());

                let context = ChannelBuildContext::new(&key, outputs)
                    .with_dir(self.dir.as_deref())
                    .with_realtime(self.realtime);
                match channel_builder.build(context) {
                    Ok(channel) => {
                        channels.insert(key, channel);
                    }
                    Err(e) => errors.extend(e),
                };
            }
        }

        if !errors.is_empty() {
            runner.teardown();
            drop(output_tx);
            drain(&output_rx, log_writer.as_ref());
            return Err(errors.into());
        }

        Ok(Proxy {
            log_writer,
            channels,
            output_tx,
            output_rx,
            running: Running::default(),
            failure: None,
            realtime: self.realtime,
            on_wait: self.on_wait,
            stop: self.stop,
            last_channel: None,
            started: false,
            finished: false,
            hooks: runner,
        })
    }
}

/// Logs every row waiting on `rx`, ignoring log errors: it runs on failure paths that already
/// have an error to return.
fn drain(rx: &Receiver<LogRow>, log_writer: &dyn LogWriter) {
    while let Ok(row) = rx.try_recv() {
        let _ = match row {
            LogRow::Output(output) => log_writer.push_output(output),
            LogRow::Metadata(metadata) => log_writer.push_metadata(metadata),
            LogRow::Exec(run) => log_writer.push_exec(run),
            LogRow::Job(_) => Ok(()),
        };
    }
}

impl Default for ProxyBuilder {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Level;
    use crate::log::Metadata;
    use crate::proxy::channel::{Channel, ChannelBuilder, render};
    use crate::proxy::format::Format;
    use crate::proxy::output::{ChannelOutput, Output};
    use jiff::{SignedDuration, Timestamp};
    use serde_json::{Value, json};
    use std::sync::Mutex;
    use std::time::Instant;

    #[derive(Debug, Default)]
    struct RecordingLog {
        inputs: Mutex<Vec<Input>>,
        outputs: Mutex<Vec<Output>>,
        metadata: Mutex<Vec<Metadata>>,
    }

    impl LogWriter for RecordingLog {
        fn push_input(&self, input: Input) -> Result<(), LogError> {
            self.inputs.lock().unwrap().push(input);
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

        fn push_exec(&self, _exec: crate::ExecRun) -> Result<(), LogError> {
            Ok(())
        }

        fn describe_channel(&self, _name: &str, _kind: &str) -> Result<(), LogError> {
            Ok(())
        }

        fn describe_effect(
            &self,
            _name: &str,
            _key: &crate::EffectKey,
            _channel: Option<&str>,
        ) -> Result<(), LogError> {
            Ok(())
        }
    }

    #[derive(Debug)]
    struct FailOnEvenIds;

    impl Format for FailOnEvenIds {
        fn format(
            &self,
            event: &Input,
            _context: &crate::format::FormatContext,
        ) -> Result<String, crate::FormatError> {
            if event.id.is_multiple_of(2) {
                Err(crate::FormatError::Render("boom".into()))
            } else {
                Ok(event.id.to_string())
            }
        }
    }

    #[derive(Debug)]
    struct RecordingSink {
        sent: Arc<Mutex<Vec<Value>>>,
        format: Option<Arc<dyn Format>>,
    }

    impl Channel for RecordingSink {
        fn send(
            &mut self,
            input: &Input,
            context: &SendContext,
        ) -> Result<Vec<ChannelOutput>, crate::ChannelError> {
            match render(self.format.as_deref(), input, context) {
                Ok(data) => {
                    self.sent.lock().unwrap().push(data);
                    Ok(vec![])
                }
                Err(output) => Ok(vec![output]),
            }
        }
    }

    struct RecordingSinkBuilder {
        sent: Arc<Mutex<Vec<Value>>>,
        format: Option<Arc<dyn Format>>,
    }

    impl RecordingSinkBuilder {
        fn new(sent: &Arc<Mutex<Vec<Value>>>) -> Self {
            RecordingSinkBuilder {
                sent: sent.clone(),
                format: None,
            }
        }
    }

    impl ChannelBuilder for RecordingSinkBuilder {
        fn build(
            self: Box<Self>,
            _context: ChannelBuildContext,
        ) -> Result<Box<dyn Channel>, BuildErrors> {
            Ok(Box::new(RecordingSink {
                sent: self.sent,
                format: self.format,
            }))
        }

        fn kind(&self) -> &str {
            "test"
        }
    }

    fn input(id: u64) -> Input {
        Input {
            id,
            effect: "ping".into(),
            key: crate::EffectKey::parse("ping"),
            timestamp: Timestamp::now(),
            data: json!(null),
            metadata: vec![],
            channel: Some("logger".into()),
            references: vec![],
            triggered_by: None,
        }
    }

    /// An input with no channel, which the proxy only logs.
    fn unrouted(id: u64) -> Input {
        Input {
            channel: None,
            ..input(id)
        }
    }

    #[test]
    fn format_failure_records_an_error_output_and_keeps_going() {
        let log = Arc::new(RecordingLog::default());
        let sent = Arc::new(Mutex::new(vec![]));
        let mut channel = RecordingSinkBuilder::new(&sent);
        channel.format = Some(Arc::new(FailOnEvenIds));
        let mut proxy = Proxy::builder()
            .log_writer(log.clone())
            .channel("logger", channel)
            .build()
            .unwrap();

        for id in 1..=3 {
            proxy.send(&input(id)).unwrap();
        }

        assert_eq!(*sent.lock().unwrap(), vec![json!("1"), json!("3")]);
        let outputs = log.outputs.lock().unwrap();
        assert_eq!(outputs.len(), 1);
        assert_eq!(outputs[0].input_id, Some(2));
        assert_eq!(outputs[0].channel, "logger");
        assert!(matches!(outputs[0].level, Level::Error));
        assert!(outputs[0].data.contains("boom"));
    }

    #[test]
    fn unformatted_channels_send_the_input_data() {
        let sent = Arc::new(Mutex::new(vec![]));
        let mut proxy = Proxy::builder()
            .channel("logger", RecordingSinkBuilder::new(&sent))
            .build()
            .unwrap();

        let mut ping = input(1);
        ping.data = json!({ "a": 1 });
        proxy.send(&ping).unwrap();

        assert_eq!(*sent.lock().unwrap(), vec![json!({ "a": 1 })]);
    }

    #[test]
    fn channel_outputs_are_tied_to_the_input() {
        let log = Arc::new(RecordingLog::default());
        let mut proxy = Proxy::builder()
            .log_writer(log.clone())
            .channel("logger", channel::Exec::builder())
            .build()
            .unwrap();

        let mut ping = input(5);
        ping.data = json!("echo hi");
        proxy.send(&ping).unwrap();

        let outputs = log.outputs.lock().unwrap();
        assert_eq!(outputs.len(), 1);
        assert_eq!(outputs[0].input_id, Some(5));
        assert_eq!(outputs[0].data, "hi");
    }

    fn recording_proxy(builder: ProxyBuilder, sent: &Arc<Mutex<Vec<Value>>>) -> Proxy {
        builder
            .channel("logger", RecordingSinkBuilder::new(sent))
            .build()
            .unwrap()
    }

    #[test]
    fn build_passes_the_channel_key_to_its_builder() {
        struct KeyRecorder(Arc<Mutex<Option<String>>>);

        impl ChannelBuilder for KeyRecorder {
            fn build(
                self: Box<Self>,
                context: ChannelBuildContext,
            ) -> Result<Box<dyn Channel>, BuildErrors> {
                *self.0.lock().unwrap() = Some(context.key().to_string());
                Ok(Box::new(RecordingSink {
                    sent: Arc::new(Mutex::new(vec![])),
                    format: None,
                }))
            }

            fn kind(&self) -> &str {
                "test"
            }
        }

        let seen = Arc::new(Mutex::new(None));
        Proxy::builder()
            .channel("db", KeyRecorder(seen.clone()))
            .build()
            .unwrap();

        assert_eq!(seen.lock().unwrap().as_deref(), Some("db"));
    }

    #[test]
    fn an_input_for_an_unknown_channel_is_an_error_and_is_not_logged() {
        let log = Arc::new(RecordingLog::default());
        let mut proxy = Proxy::builder().log_writer(log.clone()).build().unwrap();

        let result = proxy.send(&input(1).channel("nope"));

        assert!(matches!(
            result,
            Err(ProxyError::UnknownChannel { ref effect, ref channel, .. })
                if effect == "ping" && channel == "nope"
        ));
        assert!(log.inputs.lock().unwrap().is_empty());
    }

    #[test]
    fn an_input_with_no_channel_is_logged_but_not_sent() {
        let log = Arc::new(RecordingLog::default());
        let sent = Arc::new(Mutex::new(vec![]));
        let mut proxy = Proxy::builder()
            .log_writer(log.clone())
            .channel("logger", RecordingSinkBuilder::new(&sent))
            .build()
            .unwrap();

        proxy.send(&unrouted(1)).unwrap();

        assert_eq!(log.inputs.lock().unwrap().len(), 1);
        assert!(sent.lock().unwrap().is_empty());
    }

    #[test]
    fn realtime_holds_future_inputs_until_due() {
        let sent = Arc::new(Mutex::new(vec![]));
        let waits = Arc::new(Mutex::new(vec![]));
        let waits_hook = waits.clone();
        let builder = Proxy::builder()
            .realtime(true)
            .on_wait(move |until| waits_hook.lock().unwrap().push(until));
        let mut proxy = recording_proxy(builder, &sent);

        let mut past = input(1);
        past.timestamp -= SignedDuration::from_secs(10);
        let mut future = input(2);
        future.timestamp += SignedDuration::from_millis(300);

        let started = Instant::now();
        proxy.send(&past).unwrap();
        assert!(waits.lock().unwrap().is_empty(), "past inputs aren't held");
        proxy.send(&future).unwrap();

        assert!(Timestamp::now() >= future.timestamp);
        assert!(started.elapsed() >= Duration::from_millis(250));
        assert_eq!(waits.lock().unwrap().first(), Some(&future.timestamp));
        assert_eq!(sent.lock().unwrap().len(), 2);
    }

    #[test]
    fn stop_interrupts_a_wait_and_ignores_later_inputs() {
        let sent = Arc::new(Mutex::new(vec![]));
        let mut proxy = recording_proxy(Proxy::builder().realtime(true), &sent);
        let handle = proxy.stop_handle();

        let stopper = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(100));
            handle.stop();
        });

        let mut future = input(1);
        future.timestamp += SignedDuration::from_mins(10);
        let started = Instant::now();
        proxy.send(&future).unwrap();
        stopper.join().unwrap();

        assert!(started.elapsed() < Duration::from_secs(5));
        proxy.send(&input(2)).unwrap();
        assert!(sent.lock().unwrap().is_empty());
    }

    #[test]
    fn stop_handle_can_be_shared_before_build() {
        let sent = Arc::new(Mutex::new(vec![]));
        let handle = StopHandle::new();
        let mut proxy = recording_proxy(Proxy::builder().stop_handle(handle.clone()), &sent);

        proxy.send(&input(1)).unwrap();
        handle.stop();
        proxy.send(&input(2)).unwrap();

        assert_eq!(sent.lock().unwrap().len(), 1);
        assert!(proxy.stop_handle().is_stopped());
    }

    #[derive(Debug)]
    struct Finishing {
        fail: bool,
        outputs: OutputSender,
    }

    impl Channel for Finishing {
        fn send(
            &mut self,
            _input: &Input,
            _context: &SendContext,
        ) -> Result<Vec<ChannelOutput>, crate::ChannelError> {
            Ok(vec![])
        }

        fn finish(&mut self) -> Result<(), crate::ChannelError> {
            self.outputs
                .send(ChannelOutput::new(Level::Info, "finished"));
            if self.fail {
                Err(crate::ChannelError::exited("bad", "exit status: 1", ""))
            } else {
                Ok(())
            }
        }
    }

    struct FinishingBuilder(bool);

    impl ChannelBuilder for FinishingBuilder {
        fn build(
            self: Box<Self>,
            context: ChannelBuildContext,
        ) -> Result<Box<dyn Channel>, BuildErrors> {
            Ok(Box::new(Finishing {
                fail: self.0,
                outputs: context.outputs(),
            }))
        }

        fn kind(&self) -> &str {
            "test"
        }
    }

    #[test]
    fn finish_finishes_every_channel_and_returns_a_failure() {
        let log = Arc::new(RecordingLog::default());
        let mut proxy = Proxy::builder()
            .log_writer(log.clone())
            .channel("bad", FinishingBuilder(true))
            .channel("good", FinishingBuilder(false))
            .build()
            .unwrap();

        let error = proxy.finish().unwrap_err();

        assert!(matches!(error, ProxyError::Channel(_)), "{error}");
        let mut finished: Vec<_> = log
            .outputs
            .lock()
            .unwrap()
            .iter()
            .map(|output| output.channel.clone())
            .collect();
        finished.sort();
        assert_eq!(finished, ["bad", "good"]);
    }

    #[test]
    fn records_start_and_end_timing() {
        let log = Arc::new(RecordingLog::default());
        let mut proxy = Proxy::builder().log_writer(log.clone()).build().unwrap();

        proxy.finish().unwrap();
        assert!(
            log.metadata.lock().unwrap().is_empty(),
            "nothing sent, no timing"
        );

        proxy.send(&unrouted(1)).unwrap();
        proxy.finish().unwrap();
        proxy.finish().unwrap();

        let kinds: Vec<_> = log
            .metadata
            .lock()
            .unwrap()
            .iter()
            .map(|m| match &m.data {
                Some(data) if m.kind == "timing" => data["key"].as_str().unwrap().to_string(),
                _ => m.kind.clone(),
            })
            .collect();
        assert_eq!(kinds, ["simulation_start", "simulation_end"]);
    }

    #[derive(Debug)]
    struct Holding {
        key: String,
        events: Arc<Mutex<Vec<String>>>,
        fail: bool,
    }

    impl Channel for Holding {
        fn send(
            &mut self,
            input: &Input,
            _context: &SendContext,
        ) -> Result<Vec<ChannelOutput>, crate::ChannelError> {
            self.events
                .lock()
                .unwrap()
                .push(format!("send {} {}", self.key, input.id));
            Ok(vec![])
        }

        fn flush(&mut self) -> Result<(), crate::ChannelError> {
            self.events
                .lock()
                .unwrap()
                .push(format!("flush {}", self.key));
            if self.fail {
                Err(crate::ChannelError::exited(
                    self.key.clone(),
                    "exit status: 1",
                    "",
                ))
            } else {
                Ok(())
            }
        }
    }

    struct HoldingBuilder {
        events: Arc<Mutex<Vec<String>>>,
        fail: bool,
    }

    impl ChannelBuilder for HoldingBuilder {
        fn build(
            self: Box<Self>,
            context: ChannelBuildContext,
        ) -> Result<Box<dyn Channel>, BuildErrors> {
            Ok(Box::new(Holding {
                key: context.key().to_string(),
                events: self.events,
                fail: self.fail,
            }))
        }

        fn kind(&self) -> &str {
            "test"
        }
    }

    fn holding_proxy(builder: ProxyBuilder, events: &Arc<Mutex<Vec<String>>>) -> Proxy {
        let holding = |fail| HoldingBuilder {
            events: events.clone(),
            fail,
        };
        builder
            .channel("db", holding(false))
            .channel("api", holding(false))
            .channel("bad", holding(true))
            .build()
            .unwrap()
    }

    #[test]
    fn switching_channels_flushes_the_last_one_first() {
        let events = Arc::new(Mutex::new(vec![]));
        let mut proxy = holding_proxy(Proxy::builder(), &events);

        proxy.send(&input(1).channel("db")).unwrap();
        proxy.send(&input(2).channel("db")).unwrap();
        proxy.send(&unrouted(3)).unwrap();
        proxy.send(&input(4).channel("api")).unwrap();
        proxy.send(&input(5).channel("db")).unwrap();

        assert_eq!(
            *events.lock().unwrap(),
            [
                "send db 1",
                "send db 2",
                "flush db",
                "send api 4",
                "flush api",
                "send db 5",
            ]
        );
    }

    #[test]
    fn realtime_flushes_the_last_channel_before_waiting() {
        let events = Arc::new(Mutex::new(vec![]));
        let mut proxy = holding_proxy(Proxy::builder().realtime(true), &events);

        let mut past = input(1).channel("db");
        past.timestamp -= SignedDuration::from_secs(10);
        let mut future = input(2).channel("db");
        future.timestamp += SignedDuration::from_millis(50);

        proxy.send(&past).unwrap();
        proxy.send(&past.clone()).unwrap();
        proxy.send(&future).unwrap();

        assert_eq!(
            *events.lock().unwrap(),
            ["send db 1", "send db 1", "flush db", "send db 2"]
        );
    }

    #[test]
    fn a_failed_flush_is_an_error_and_the_next_input_is_not_logged() {
        let log = Arc::new(RecordingLog::default());
        let events = Arc::new(Mutex::new(vec![]));
        let mut proxy = holding_proxy(Proxy::builder().log_writer(log.clone()), &events);

        proxy.send(&input(1).channel("bad")).unwrap();
        let error = proxy.send(&input(2).channel("db")).unwrap_err();

        assert!(matches!(error, ProxyError::Channel(_)), "{error}");
        let ids: Vec<_> = log.inputs.lock().unwrap().iter().map(|i| i.id).collect();
        assert_eq!(ids, [1]);
        assert_eq!(*events.lock().unwrap(), ["send bad 1", "flush bad"]);
    }

    #[test]
    fn a_batch_is_loaded_before_an_input_on_another_channel_reads_it() {
        let dir = tempfile::TempDir::new().unwrap();
        let table = dir.path().join("table");
        let log = Arc::new(RecordingLog::default());
        let mut proxy = Proxy::builder()
            .log_writer(log.clone())
            .dir(dir.path())
            .channel(
                "db",
                crate::build::batch().command(format!("cat >> {}", table.display())),
            )
            .channel("api", channel::Exec::builder())
            .build()
            .unwrap();

        for id in 1..=3 {
            let mut row = input(id).channel("db");
            row.data = json!(id);
            proxy.send(&row).unwrap();
        }
        let mut read = input(4).channel("api");
        read.data = json!(format!("wc -l < {}", table.display()));
        proxy.send(&read).unwrap();
        proxy.finish().unwrap();

        let outputs = log.outputs.lock().unwrap();
        let read = outputs.iter().find(|o| o.input_id == Some(4)).unwrap();
        assert_eq!(read.data.trim(), "3");
    }

    #[cfg(unix)]
    #[test]
    fn a_failed_send_still_logs_the_rows_and_outputs_its_channel_sent() {
        let dir = tempfile::TempDir::new().unwrap();
        let log = Arc::new(RecordingLog::default());
        let mut proxy = Proxy::builder()
            .log_writer(log.clone())
            .dir(dir.path())
            .channel(
                "db",
                crate::build::batch()
                    .command("cat > /dev/null; echo nope >&2; exit 2")
                    .size(1),
            )
            .build()
            .unwrap();

        let error = proxy.send(&input(1).channel("db")).unwrap_err();

        assert!(matches!(error, ProxyError::Channel(_)), "{error}");
        let metadata = log.metadata.lock().unwrap();
        let batch = metadata.iter().find(|m| m.kind == "batch").unwrap();
        assert_eq!(batch.data.as_ref().unwrap()["exit_status"], 2);
        let outputs = log.outputs.lock().unwrap();
        assert!(outputs.iter().any(|o| o.data == "nope"));
    }

    #[test]
    fn logs_inputs_unless_stopped() {
        let log = Arc::new(RecordingLog::default());
        let mut proxy = Proxy::builder().log_writer(log.clone()).build().unwrap();

        proxy.send(&unrouted(1)).unwrap();
        proxy.stop_handle().stop();
        proxy.send(&unrouted(2)).unwrap();

        let ids: Vec<_> = log.inputs.lock().unwrap().iter().map(|i| i.id).collect();
        assert_eq!(ids, [1]);
    }
}
