mod pool;
mod simple;
mod sqlite;

use crate::effect::{EffectKey, Input};
use crate::generator::OutputParse;
use crate::{Level, LogError, Output, Rng};
use jiff::Timestamp;
use serde_json::Value;
use std::sync::Arc;

pub use simple::SimpleLog;
pub use sqlite::SqliteLog;

pub trait LogWriter: std::fmt::Debug + Send + Sync {
    fn push_input(&self, input: Input) -> Result<(), LogError>;
    fn push_output(&self, output: Output) -> Result<(), LogError>;
    fn push_metadata(&self, metadata: Metadata) -> Result<(), LogError>;
    /// Records the run of an input's command, after the input itself.
    fn push_exec(&self, exec: ExecRun) -> Result<(), LogError>;
    /// Records that there's a channel `name` whose transport is of type `kind`, whether or not
    /// anything is sent to it.
    fn describe_channel(&self, name: &str, kind: &str) -> Result<(), LogError>;
    /// Records that there's an effect `name`, whether or not it produces any input; `channel` is
    /// the name of the channel its inputs go to. An effect never described is recorded from its
    /// first input.
    fn describe_effect(
        &self,
        name: &str,
        key: &EffectKey,
        channel: Option<&str>,
    ) -> Result<(), LogError>;
    /// Persists any buffered writes; a no-op for writers that don't buffer.
    fn flush(&self) -> Result<(), LogError> {
        Ok(())
    }
}

/// Lookups return `None` when nothing matches. A log that fails to read also returns `None`, and
/// reports the failure from its next write or flush instead.
pub trait LogReader: std::fmt::Debug + Send + Sync {
    fn last(&self) -> Option<Arc<Input>>;
    /// The earliest-logged input of effect `key` whose id is greater than `after_id`.
    fn next_for_effect(&self, key: &str, after_id: u64) -> Option<Arc<Input>>;
    /// A random input of effect `key` that passes `filter`, possibly one sampled before.
    fn random_for_effect(
        &self,
        key: &str,
        filter: &InputFilter,
        rng: &mut Rng,
    ) -> Option<Arc<Input>>;
    /// A random input of effect `key` that passes `filter` and that no earlier call with the
    /// same `cursor` and `filter` returned.
    fn unique_for_effect(
        &self,
        key: &str,
        filter: &InputFilter,
        cursor: &str,
        rng: &mut Rng,
    ) -> Option<Arc<Input>>;
    /// Every output tied to input `input_id`, in the order they were logged.
    fn outputs_for_input(&self, input_id: u64) -> Vec<Output>;
    /// Runs `query` against the log, returning its scalar result.
    fn query(&self, query: &str) -> Result<Value, LogError>;
}

/// Which of an effect's inputs a sample may return. The default lets every input through.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub struct InputFilter {
    /// Only inputs with an output this can read: one tied to the input, not at `error` level,
    /// that parses.
    pub output: Option<OutputParse>,
}

impl InputFilter {
    /// A filter that lets every input through.
    pub fn new() -> Self {
        Self::default()
    }

    /// Only lets through inputs with an output `parse` can read.
    pub fn output(mut self, parse: OutputParse) -> Self {
        self.output = Some(parse);
        self
    }

    /// The input pool key for `effect`'s inputs that pass this filter.
    pub(crate) fn pool_key(&self, effect: &str) -> String {
        match self.output {
            None => effect.to_string(),
            Some(parse) => output_pool_key(effect, parse),
        }
    }
}

/// The input pool key for `effect`'s inputs that have an output `parse` can read.
pub(crate) fn output_pool_key(effect: &str, parse: OutputParse) -> String {
    format!("{effect}\0output:{}", parse.as_str())
}

/// Whether `output` makes its input sampleable for `parse`: `Ok(true)` if it can be read, `Ok(false)`
/// if it can't count at all (no input, or error-level), and `Err` with the reason if it can't be
/// parsed.
pub(crate) fn readable(output: &Output, parse: OutputParse) -> Result<bool, String> {
    if output.input_id.is_none() || output.level == Level::Error {
        return Ok(false);
    }
    parse
        .read(&output.data)
        .map(|_| true)
        .map_err(|e| e.to_string())
}

/// The `unparsed_output` row for an output `parse` couldn't read.
pub(crate) fn unparsed_output(
    effect: &str,
    parse: OutputParse,
    input_id: u64,
    output_id: u64,
    error: String,
) -> Metadata {
    Metadata::new("unparsed_output")
        .input_id(input_id)
        .output_id(output_id)
        .effect(effect)
        .data(serde_json::json!({ "parse": parse.as_str(), "error": error }))
}

/// The run of the command an input was sent as, by an `exec` channel.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct ExecRun {
    pub input_id: u64,
    pub started_at: Timestamp,
    pub ended_at: Timestamp,
    /// The command's exit code, or `None` if a signal killed it.
    pub exit_status: Option<i32>,
}

impl ExecRun {
    /// A run of input `input_id`'s command that exited with `exit_status`.
    pub fn new(
        input_id: u64,
        started_at: Timestamp,
        ended_at: Timestamp,
        exit_status: Option<i32>,
    ) -> Self {
        ExecRun {
            input_id,
            started_at,
            ended_at,
            exit_status,
        }
    }

    /// Whether the command failed, so no output pool takes its input's outputs.
    pub(crate) fn failed(&self) -> bool {
        self.exit_status != Some(0)
    }
}

/// A log row about the run itself or one of its inputs or outputs, such as a skipped attempt
/// or a signal outcome.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct Metadata {
    pub kind: String,
    pub input_id: Option<u64>,
    pub output_id: Option<u64>,
    pub data: Option<Value>,
    /// The name of the channel it's about.
    pub channel: Option<String>,
    /// The name of the effect it's about.
    pub effect: Option<String>,
    /// When the metadata's subject occurred in simulation time, e.g. a skipped attempt.
    pub timestamp: Option<Timestamp>,
}

impl Metadata {
    /// Metadata of type `kind`, with every other field unset.
    pub fn new(kind: impl Into<String>) -> Self {
        Metadata {
            kind: kind.into(),
            input_id: None,
            output_id: None,
            data: None,
            channel: None,
            effect: None,
            timestamp: None,
        }
    }

    /// Ties it to an input.
    pub fn input_id(mut self, input_id: u64) -> Self {
        self.input_id = Some(input_id);
        self
    }

    /// Ties it to an output.
    pub fn output_id(mut self, output_id: u64) -> Self {
        self.output_id = Some(output_id);
        self
    }

    pub fn data(mut self, data: Value) -> Self {
        self.data = Some(data);
        self
    }

    /// Ties it to the channel named `channel`.
    pub fn channel(mut self, channel: impl Into<String>) -> Self {
        self.channel = Some(channel.into());
        self
    }

    /// Ties it to the effect named `effect`.
    pub fn effect(mut self, effect: impl Into<String>) -> Self {
        self.effect = Some(effect.into());
        self
    }

    /// When its subject occurred in simulation time.
    pub fn timestamp(mut self, timestamp: Timestamp) -> Self {
        self.timestamp = Some(timestamp);
        self
    }
}
