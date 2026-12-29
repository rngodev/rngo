mod pool;
mod simple;
mod sqlite;

use crate::effect::Input;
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

/// The input `metadata` says failed to run, whose outputs no output pool takes: an `exec` row
/// whose `exit_status` isn't 0. [`FAILED_INPUT_SQL`] says the same in SQL.
pub(crate) fn failed_input(metadata: &Metadata) -> Option<u64> {
    let exit_status = metadata
        .data
        .as_ref()
        .and_then(|data| data.get("exit_status"));
    (metadata.kind == "exec" && exit_status.and_then(Value::as_i64) != Some(0))
        .then_some(metadata.input_id)
        .flatten()
}

/// SQL true for a `metadata` row aliased `m` that [`failed_input`] reads as a failed input.
pub(crate) const FAILED_INPUT_SQL: &str = "m.type = 'exec' AND (m.data ->> 'exit_status') IS NOT 0";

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
        .data(serde_json::json!({ "effect": effect, "parse": parse.as_str(), "error": error }))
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
    pub segment: Option<String>,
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
            segment: None,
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

    pub fn segment(mut self, segment: impl Into<String>) -> Self {
        self.segment = Some(segment.into());
        self
    }

    /// When its subject occurred in simulation time.
    pub fn timestamp(mut self, timestamp: Timestamp) -> Self {
        self.timestamp = Some(timestamp);
        self
    }
}
