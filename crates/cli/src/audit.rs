//! `rngo audit`: what an eval found, read back from its log.

mod junit;
mod log;
mod markdown;

use jiff::Timestamp;
use serde::Serialize;
use serde_json::Value;
use std::error::Error;
use std::path::{Path, PathBuf};

/// The version of the JSON [`Export`]; a change that could break a reader needs a new one.
pub const EXPORT_VERSION: u32 = 1;

/// The most failures of each kind an export lists.
const FAILURE_LIMIT: usize = 50;
/// The most errors an export lists for one failure.
const ERROR_LIMIT: usize = 10;
/// The most characters an export keeps of an error or of an input's data.
const TEXT_LIMIT: usize = 500;

/// How to write an export.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, clap::ValueEnum)]
pub enum Format {
    #[default]
    Json,
    Markdown,
    Junit,
}

/// The results of one eval.
#[derive(Clone, Debug, Serialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct Export {
    /// The version of this format.
    #[cfg_attr(feature = "schema", schemars(extend("const" = EXPORT_VERSION)))]
    pub version: u32,
    pub eval: Eval,
    /// The result of each signal, in the order they ran.
    pub signals: Vec<Signal>,
    /// What went wrong along the way. An eval can pass with failures, since only its signals and
    /// services decide that.
    pub failures: Failures,
    /// Each effect that sent an input, by name.
    pub effects: Vec<Effect>,
    /// How many outputs each channel logged at each level, including those of its hooks.
    pub outputs: Vec<OutputCount>,
}

/// Which eval it was, and how it went.
#[derive(Clone, Debug, Serialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct Eval {
    /// The name of its directory.
    pub id: String,
    pub status: Status,
    /// Why it broke or stopped early, if it ended with an error.
    pub error: Option<String>,
    /// The seed it used. Null if its log doesn't say.
    pub seed: Option<u64>,
    /// What `now` meant in its spec, in RFC 3339 format. Null if its log doesn't say.
    pub now: Option<String>,
    /// The scenarios applied, in order. Null if its log doesn't say.
    pub scenarios: Option<Vec<String>>,
    /// When it started, in RFC 3339 format. Null if its log doesn't say.
    pub started_at: Option<String>,
    /// When it ended, in RFC 3339 format. Null if its log doesn't say.
    pub ended_at: Option<String>,
}

/// How an eval ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum Status {
    /// It finished, and every expectation held.
    Passed,
    /// It finished, but a signal failed or errored, or a service exited early.
    Failed,
    /// It was interrupted.
    Stopped,
    /// It broke before it could finish.
    Errored,
    /// Its log doesn't say: it was killed, is still running, or ran with an older rngo.
    Unknown,
}

#[derive(Clone, Debug, Serialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct Signal {
    pub name: String,
    pub status: SignalStatus,
    /// The query's result. Null if it errored.
    pub value: Value,
    /// The expression its value was checked against, if it has one.
    pub expectation: Option<String>,
    /// Why it couldn't be evaluated.
    pub error: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum SignalStatus {
    Passed,
    Failed,
    /// It couldn't be evaluated.
    Errored,
    /// It has no expectation, so it can't pass or fail.
    Unchecked,
}

#[derive(Clone, Debug, Serialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct Failures {
    /// The first inputs that failed: their command exited with an error or, on a channel that runs no
    /// command for each input, they caused an error output.
    pub inputs: Capped<FailedInput>,
    /// The first hooks that failed, including services that exited early.
    pub hooks: Capped<FailedHook>,
    /// The first error outputs tied to no input or hook.
    pub outputs: Capped<ErrorOutput>,
}

/// Part of a list, and how long the whole list is.
#[derive(Clone, Debug, Serialize)]
#[cfg_attr(
    feature = "schema",
    derive(schemars::JsonSchema),
    schemars(rename = "{T}List")
)]
pub struct Capped<T> {
    /// How many there were, including any not listed.
    pub total: u64,
    /// The ones listed, in the order they happened.
    pub items: Vec<T>,
}

#[derive(Clone, Debug, Serialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct FailedInput {
    /// The input's `id` in the log.
    pub input_id: u64,
    pub effect: String,
    /// The channel it was sent to. Null if its log doesn't say.
    pub channel: Option<String>,
    /// The input's data as JSON text. Text cut short ends in `…`.
    pub data: String,
    /// The first things it reported at `error` level.
    pub errors: Capped<String>,
}

#[derive(Clone, Debug, Serialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct FailedHook {
    pub channel: String,
    pub hook: String,
    #[serde(rename = "type")]
    pub kind: HookType,
    /// `setup` or `teardown`.
    pub phase: String,
    /// What went wrong.
    pub reason: String,
    /// The last things it reported at `warning` or `error` level, which includes its stderr.
    pub errors: Capped<String>,
}

/// What a hook runs. A failed `service` is one that exited early.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum HookType {
    Command,
    Service,
    Wait,
}

#[derive(Clone, Debug, Serialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct ErrorOutput {
    pub channel: String,
    pub error: String,
}

#[derive(Clone, Debug, Serialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct Effect {
    pub name: String,
    /// How many inputs it sent.
    pub inputs: u64,
    /// How many of them failed.
    pub failed: u64,
}

#[derive(Clone, Debug, Serialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct OutputCount {
    pub channel: String,
    /// `info`, `warning` or `error`.
    pub level: String,
    pub count: u64,
}

/// The JSON Schema of [`Export`].
#[cfg(feature = "schema")]
pub fn export_schema() -> Value {
    schemars::generate::SchemaSettings::draft2020_12()
        .for_serialize()
        .into_generator()
        .into_root_schema_for::<Export>()
        .to_value()
}

/// The results of `eval` as text: the ID of an eval of the project in `project`, or the path of an
/// eval's directory or log.
pub fn export(project: &Path, eval: &Path, format: Format) -> Result<String, Box<dyn Error>> {
    let log = find_log(project, eval)?;
    let export = log::read(&log).map_err(|e| format!("{}: {e}", log.display()))?;
    Ok(match format {
        Format::Json => serde_json::to_string_pretty(&export)? + "\n",
        Format::Markdown => markdown::render(&export),
        Format::Junit => junit::render(&export),
    })
}

/// What an eval ran with, besides its spec.
pub(crate) struct Conditions {
    /// In milliseconds since the Unix epoch.
    pub now: i64,
    pub seed: u64,
    pub scenarios: Vec<String>,
}

/// What `eval`, named as in [`export`], ran with, or an error if its log doesn't say.
pub(crate) fn conditions(project: &Path, eval: &Path) -> Result<Conditions, Box<dyn Error>> {
    let log = find_log(project, eval)?;
    log::conditions(&log).map_err(|e| format!("{}: {e}", log.display()).into())
}

/// The log of the eval that `eval` names. An ID wins over a path of the same name.
fn find_log(project: &Path, eval: &Path) -> Result<PathBuf, Box<dyn Error>> {
    let evals = project.join(".rngo/evals");
    let is_id = eval.components().count() == 1 && evals.join(eval).is_dir();
    let path = if is_id {
        evals.join(eval)
    } else {
        eval.to_path_buf()
    };
    if path.is_file() {
        return Ok(path);
    }
    if path.is_dir() {
        let log = path.join("log.sqlite");
        if log.is_file() {
            return Ok(log);
        }
        return Err(format!(
            "{}: no log.sqlite found, so it isn't an eval",
            path.display()
        )
        .into());
    }
    if eval == Path::new("last") {
        return Err(format!("{}: no evals found; run `rngo eval` first", evals.display()).into());
    }
    Err(format!(
        "{}: no such eval in {}, and no such file or directory",
        eval.display(),
        evals.display()
    )
    .into())
}

/// The first [`TEXT_LIMIT`] characters of `text`, ending in `…` if that cut anything.
fn cut(text: &str) -> String {
    match text.char_indices().nth(TEXT_LIMIT) {
        Some((end, _)) => format!("{}…", &text[..end]),
        None => text.to_string(),
    }
}

/// How long `eval` took in seconds, if its log says.
fn duration(eval: &Eval) -> Option<f64> {
    let time = |text: &Option<String>| text.as_ref()?.parse::<Timestamp>().ok();
    let took = time(&eval.ended_at)?.duration_since(time(&eval.started_at)?);
    Some(took.as_secs_f64().max(0.0))
}

/// A signal's `value` as text, with no quotes around a string.
fn value_text(value: &Value) -> String {
    match value {
        Value::String(value) => value.clone(),
        value => value.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cut_keeps_whole_characters() {
        let fits = "é".repeat(TEXT_LIMIT);
        assert_eq!(cut(&fits), fits);
        assert_eq!(cut(&format!("{fits}é")), format!("{fits}…"));
    }
}
