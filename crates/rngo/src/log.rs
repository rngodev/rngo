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
    fn last_for_effect(&self, key: &str) -> Option<Arc<Input>>;
    fn random_for_effect(&self, key: &str, rng: &mut Rng) -> Option<Arc<Input>>;
    fn unique_for_effect(&self, key: &str, cursor: &str, rng: &mut Rng) -> Option<Arc<Input>>;
    /// Like `random_for_effect`, but only among inputs with an output `parse` can read: tied to
    /// the input and not error-level. The default never finds one.
    fn random_with_output(
        &self,
        _key: &str,
        _parse: OutputParse,
        _rng: &mut Rng,
    ) -> Option<Arc<Input>> {
        None
    }
    /// Like `unique_for_effect`, but only among inputs with an output `parse` can read. The
    /// default never finds one.
    fn unique_with_output(
        &self,
        _key: &str,
        _parse: OutputParse,
        _cursor: &str,
        _rng: &mut Rng,
    ) -> Option<Arc<Input>> {
        None
    }
    /// Every output tied to input `input_id`, in the order they were logged. The default returns
    /// none.
    fn outputs_for_input(&self, _input_id: u64) -> Vec<Output> {
        vec![]
    }
    /// Runs `query` against the log, returning its scalar result.
    fn query(&self, query: &str) -> Result<Value, LogError>;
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
