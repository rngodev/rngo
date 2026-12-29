use crate::effect::generator::GeneratorEdge;
use std::fmt;
use std::ops::Deref;
use thiserror::Error;

/// A problem found while parsing a spec, located by the path of the field it concerns.
#[derive(Error, Debug)]
#[error("failed to parse{}: {kind}", display_path(.path))]
pub struct ParseError {
    path: Vec<String>,
    kind: ParseErrorKind,
}

/// What went wrong while parsing a spec.
#[derive(Error, Debug)]
#[non_exhaustive]
pub enum ParseErrorKind {
    /// A free-form problem, described by its message.
    #[error("{0}")]
    Invalid(String),
    /// No parser matched the `type`; `kind` is what was being parsed (e.g. `generator`) and `found`
    /// the `type` given, `None` if there was none.
    #[error("{}", display_unknown_type(kind, found.as_deref()))]
    UnknownType {
        kind: &'static str,
        found: Option<String>,
    },
    /// More than one parser matched the `type`; `count` is how many did.
    #[error("{count} {kind} parsers matched")]
    AmbiguousType { kind: &'static str, count: usize },
    /// The spec names a channel it doesn't define.
    #[error("unknown channel: {0}")]
    UnknownChannel(String),
    /// The spec's `version` is `found`, but this rngo reads only `supported`.
    #[error(
        "spec version {found} is not supported; this rngo reads version {supported} (see {})",
        crate::spec::MIGRATION_URL
    )]
    UnsupportedVersion { found: u64, supported: u32 },
}

impl ParseError {
    /// An error of `kind` with no path, i.e. one that concerns the document being parsed itself.
    pub fn new(kind: ParseErrorKind) -> Self {
        ParseError { path: vec![], kind }
    }

    /// An error with the free-form `message` and no path.
    pub fn invalid(message: impl Into<String>) -> Self {
        Self::new(ParseErrorKind::Invalid(message.into()))
    }

    /// Replaces the error's path.
    pub fn at<S: Into<String>>(mut self, path: impl IntoIterator<Item = S>) -> Self {
        self.path = path.into_iter().map(Into::into).collect();
        self
    }

    /// Prepends `prefix` to the error's path, so an error from a nested parser says where it
    /// came from.
    pub fn prefixed(mut self, prefix: &[&str]) -> Self {
        self.path.splice(0..0, prefix.iter().map(|s| s.to_string()));
        self
    }

    /// The path of the field the error concerns; empty if it concerns the whole document.
    pub fn path(&self) -> &[String] {
        &self.path
    }

    /// What went wrong.
    pub fn kind(&self) -> &ParseErrorKind {
        &self.kind
    }

    /// The error's message, without its path.
    pub fn message(&self) -> String {
        self.kind.to_string()
    }
}

fn display_unknown_type(kind: &str, found: Option<&str>) -> String {
    match found {
        Some(found) => format!("unknown {kind} type \"{found}\""),
        None => format!("missing {kind} type"),
    }
}

fn display_path(path: &[String]) -> String {
    if path.is_empty() {
        String::new()
    } else {
        format!(" `{}`", path.join("."))
    }
}

/// Indents every line of `message` after the first by two spaces, so a multi-line error in a list
/// stays visibly grouped under its first line.
fn indent_continuation(message: &str) -> String {
    message.replace('\n', "\n  ")
}

/// A problem found while turning parsed builders into runnable simulations, proxies or audits.
///
/// Each variant can gain fields, so build one with its constructor (such as [`BuildError::proxy`])
/// rather than a struct literal, and end patterns on a variant with `..`:
///
/// ```compile_fail,E0639
/// let error = rngo::BuildError::Proxy { message: "no channels".into() };
/// ```
#[derive(Error, Debug)]
#[non_exhaustive]
pub enum BuildError {
    #[error("failed to build {}: {message}", key.subject())]
    #[non_exhaustive]
    Simulation { key: SimulationKey, message: String },
    #[error("failed to build `prototypes.{prototype}.{}`: {message}", key.field())]
    #[non_exhaustive]
    Prototype {
        prototype: String,
        key: PrototypePart,
        message: String,
    },
    #[error("failed to build `effects.{effect}{}`: {message}", key.path_suffix())]
    #[non_exhaustive]
    Effect {
        effect: String,
        key: EffectPart,
        message: String,
    },
    #[error("failed to build `{}`: {message}", spec_path.join("."))]
    #[non_exhaustive]
    Generator {
        effect: String,
        path: Vec<GeneratorEdge>,
        spec_path: Vec<String>,
        message: String,
    },
    #[error("failed to build proxy: {message}")]
    #[non_exhaustive]
    Proxy { message: String },
    #[error("failed to build channel `{channel}`: {message}")]
    #[non_exhaustive]
    Channel { channel: String, message: String },
    /// A channel's setup failed before the proxy could send anything.
    #[error("setup of channel `{channel}` failed: {message}")]
    #[non_exhaustive]
    Setup { channel: String, message: String },
    #[error("failed to build signal `{signal}`: {message}")]
    #[non_exhaustive]
    Signal { signal: String, message: String },
    #[error("failed to build audit: {message}")]
    #[non_exhaustive]
    Audit { message: String },
}

impl BuildError {
    /// An error in the simulation's own settings; `key` says which.
    pub fn simulation(key: SimulationKey, message: impl Into<String>) -> Self {
        BuildError::Simulation {
            key,
            message: message.into(),
        }
    }

    /// An error in the prototype named `prototype`; `key` is the part of its spec it concerns.
    pub fn prototype(
        prototype: impl Into<String>,
        key: PrototypePart,
        message: impl Into<String>,
    ) -> Self {
        BuildError::Prototype {
            prototype: prototype.into(),
            key,
            message: message.into(),
        }
    }

    /// An error in effect `effect`; `key` is the part of its spec it concerns.
    pub fn effect(effect: impl Into<String>, key: EffectPart, message: impl Into<String>) -> Self {
        BuildError::Effect {
            effect: effect.into(),
            key,
            message: message.into(),
        }
    }

    /// An error in a generator of effect `effect`; `path` leads from the effect's generator to the failing one.
    pub fn generator(
        effect: impl Into<String>,
        path: Vec<GeneratorEdge>,
        message: impl Into<String>,
    ) -> Self {
        let effect = effect.into();
        let spec_path = ["effects", effect.as_str(), "generator"]
            .into_iter()
            .map(String::from)
            .chain(path.iter().flat_map(GeneratorEdge::spec_path))
            .collect();
        BuildError::Generator {
            effect,
            path,
            spec_path,
            message: message.into(),
        }
    }

    pub(crate) fn at_spec_path(mut self, path: Vec<String>) -> Self {
        if let BuildError::Generator { spec_path, .. } = &mut self {
            *spec_path = path;
        }
        self
    }

    /// An error in the proxy as a whole.
    pub fn proxy(message: impl Into<String>) -> Self {
        BuildError::Proxy {
            message: message.into(),
        }
    }

    /// An error in channel `channel`.
    pub fn channel(channel: impl Into<String>, message: impl Into<String>) -> Self {
        BuildError::Channel {
            channel: channel.into(),
            message: message.into(),
        }
    }

    /// An error in signal `signal`.
    pub fn signal(signal: impl Into<String>, message: impl Into<String>) -> Self {
        BuildError::Signal {
            signal: signal.into(),
            message: message.into(),
        }
    }

    /// An error in the audit as a whole.
    pub fn audit(message: impl Into<String>) -> Self {
        BuildError::Audit {
            message: message.into(),
        }
    }

    /// The error's message, without the part of the simulation it concerns.
    pub fn message(&self) -> &str {
        match self {
            BuildError::Simulation { message, .. }
            | BuildError::Prototype { message, .. }
            | BuildError::Effect { message, .. }
            | BuildError::Generator { message, .. }
            | BuildError::Proxy { message }
            | BuildError::Channel { message, .. }
            | BuildError::Setup { message, .. }
            | BuildError::Signal { message, .. }
            | BuildError::Audit { message } => message,
        }
    }

    /// The path through the generator tree to the generator that failed, for generator errors.
    pub fn generator_path(&self) -> Option<&[GeneratorEdge]> {
        match self {
            BuildError::Generator { path, .. } => Some(path),
            _ => None,
        }
    }

    /// The spec path of the generator that failed, for generator errors; inside a custom type it is
    /// under `generators.<name>.generator`.
    pub fn spec_path(&self) -> Option<&[String]> {
        match self {
            BuildError::Generator { spec_path, .. } => Some(spec_path),
            _ => None,
        }
    }
}

macro_rules! error_list {
    ($(#[$meta:meta])* $name:ident, $item:ty) => {
        $(#[$meta])*
        #[derive(Debug, Default)]
        pub struct $name(Vec<$item>);

        impl $name {
            /// The individual errors.
            pub fn as_slice(&self) -> &[$item] {
                &self.0
            }

            /// The individual errors, as an owned `Vec`.
            pub fn into_vec(self) -> Vec<$item> {
                self.0
            }

            /// Appends one error.
            pub fn push(&mut self, error: $item) {
                self.0.push(error);
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                for (i, error) in self.0.iter().enumerate() {
                    if i > 0 {
                        writeln!(f)?;
                    }
                    write!(f, "{}", indent_continuation(&error.to_string()))?;
                }
                Ok(())
            }
        }

        impl std::error::Error for $name {}

        impl Deref for $name {
            type Target = [$item];

            fn deref(&self) -> &[$item] {
                &self.0
            }
        }

        impl From<$item> for $name {
            fn from(error: $item) -> Self {
                $name(vec![error])
            }
        }

        impl From<Vec<$item>> for $name {
            fn from(errors: Vec<$item>) -> Self {
                $name(errors)
            }
        }

        impl From<$name> for Vec<$item> {
            fn from(errors: $name) -> Self {
                errors.0
            }
        }

        impl FromIterator<$item> for $name {
            fn from_iter<I: IntoIterator<Item = $item>>(iter: I) -> Self {
                $name(iter.into_iter().collect())
            }
        }

        impl Extend<$item> for $name {
            fn extend<I: IntoIterator<Item = $item>>(&mut self, iter: I) {
                self.0.extend(iter);
            }
        }

        impl IntoIterator for $name {
            type Item = $item;
            type IntoIter = std::vec::IntoIter<$item>;

            fn into_iter(self) -> Self::IntoIter {
                self.0.into_iter()
            }
        }

        impl<'a> IntoIterator for &'a $name {
            type Item = &'a $item;
            type IntoIter = std::slice::Iter<'a, $item>;

            fn into_iter(self) -> Self::IntoIter {
                self.0.iter()
            }
        }
    };
}

error_list!(
    /// Every problem found while parsing a spec, displayed one per line.
    ParseErrors,
    ParseError
);

error_list!(
    /// Every problem found while building a simulation, proxy or audit, displayed one per line.
    BuildErrors,
    BuildError
);

impl ParseErrors {
    /// Prepends `prefix` to every error's path; see [`ParseError::prefixed`].
    pub fn prefixed(self, prefix: &[&str]) -> Self {
        self.into_iter().map(|e| e.prefixed(prefix)).collect()
    }
}

/// The part of a simulation's settings an error concerns.
#[derive(Debug)]
#[non_exhaustive]
pub enum SimulationKey {
    /// The default prototype's `start`.
    Start,
    /// The default prototype's `end`.
    End,
    /// The log the simulation reads earlier inputs from.
    LogReader,
}

impl SimulationKey {
    /// What an error says failed to build: the spec field, or the simulation if it isn't one.
    fn subject(&self) -> &'static str {
        match self {
            SimulationKey::Start => "`start`",
            SimulationKey::End => "`end`",
            SimulationKey::LogReader => "simulation",
        }
    }
}

/// The part of a named prototype's spec an error concerns.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum PrototypePart {
    /// The prototype's `start`.
    Start,
    /// The prototype's `end`.
    End,
    /// The prototype's `limit`.
    Limit,
}

impl PrototypePart {
    fn field(self) -> &'static str {
        match self {
            PrototypePart::Start => "start",
            PrototypePart::End => "end",
            PrototypePart::Limit => "limit",
        }
    }
}

/// The part of an effect's spec an error concerns.
#[derive(Debug)]
#[non_exhaustive]
pub enum EffectPart {
    /// The effect's `generator`.
    Generator,
    /// The effect's `trigger`.
    Trigger,
    /// The effect as a whole.
    Config,
    /// The effect's `start`.
    Start,
    /// The effect's `end`.
    End,
    /// The effect's `limit`.
    Limit,
}

impl EffectPart {
    /// The field's name, appended to the effect's path; empty for `Config`, which concerns the effect as a whole.
    fn path_suffix(&self) -> &'static str {
        match self {
            EffectPart::Generator => ".generator",
            EffectPart::Trigger => ".trigger",
            EffectPart::Config => "",
            EffectPart::Start => ".start",
            EffectPart::End => ".end",
            EffectPart::Limit => ".limit",
        }
    }
}

/// A spec problem a simulation finds partway through, which stops it; inputs logged before it are kept.
#[derive(Error, Debug)]
#[error("simulation failed at `effects.{effect}{}`: {message}", key.path_suffix())]
pub struct SimulationError {
    effect: String,
    key: EffectPart,
    message: String,
}

impl SimulationError {
    pub(crate) fn new(
        effect: impl Into<String>,
        key: EffectPart,
        message: impl Into<String>,
    ) -> Self {
        SimulationError {
            effect: effect.into(),
            key,
            message: message.into(),
        }
    }

    /// The key of the effect that failed.
    pub fn effect(&self) -> &str {
        &self.effect
    }

    /// The part of the effect's spec the error concerns.
    pub fn key(&self) -> &EffectPart {
        &self.key
    }

    /// The error's message, without the effect it concerns.
    pub fn message(&self) -> &str {
        &self.message
    }
}

/// A failure reading from or writing to a log.
///
/// A SQLite failure keeps the underlying error as its [`source`](std::error::Error::source), boxed
/// so that upgrading SQLite isn't a breaking change. Match it with `LogError::Sqlite(..)`; only
/// the crate builds one:
///
/// ```compile_fail,E0639
/// let error = rngo::LogError::Sqlite("disk full".into());
/// ```
#[derive(Error, Debug)]
#[non_exhaustive]
pub enum LogError {
    #[error("sqlite: {0}")]
    #[non_exhaustive]
    Sqlite(#[source] Box<dyn std::error::Error + Send + Sync>),
    #[error("json: {0}")]
    Json(#[from] serde_json::Error),
    #[error("this log does not support running queries")]
    Unsupported,
    #[error("the query's result can't be represented as JSON")]
    UnrepresentableValue,
    /// An existing `log.sqlite` uses a table layout this version doesn't read; `found` is `None`
    /// for a log written before logs were versioned.
    #[error(
        "log.sqlite {}, but this rngo reads log version {supported}; start a new log (see {})",
        found.map_or("was written before logs were versioned".to_string(), |found| format!("uses log version {found}")),
        crate::spec::MIGRATION_URL
    )]
    #[non_exhaustive]
    UnsupportedVersion { found: Option<u32>, supported: u32 },
}

/// A failure turning an input into the string a channel delivers.
#[derive(Error, Debug)]
#[non_exhaustive]
pub enum FormatError {
    #[error("failed to serialize the input: {0}")]
    Serialize(#[from] serde_json::Error),
    #[error("invalid template: {0}")]
    Template(String),
    #[error("{0}")]
    Render(String),
}

/// A failure delivering an input to a channel, which the run can't carry on past.
///
/// Each variant can gain fields, so build one with its constructor (such as [`ChannelError::write`])
/// rather than a struct literal, and end patterns on a variant with `..`:
///
/// ```compile_fail,E0639
/// let error = rngo::ChannelError::Write {
///     channel: "db".into(),
///     source: std::io::ErrorKind::BrokenPipe.into(),
/// };
/// ```
#[derive(Error, Debug)]
#[non_exhaustive]
pub enum ChannelError {
    #[error("channel `{channel}`: failed to write: {source}")]
    #[non_exhaustive]
    Write {
        channel: String,
        #[source]
        source: std::io::Error,
    },
    #[error(
        "channel `{channel}`: command exited ({status}){}",
        format_stderr(stderr)
    )]
    #[non_exhaustive]
    Exited {
        channel: String,
        status: String,
        stderr: String,
    },
    #[error("channel `{channel}`: failed to run command: {source}")]
    #[non_exhaustive]
    Spawn {
        channel: String,
        #[source]
        source: std::io::Error,
    },
    #[error(
        "channel `{channel}`: command exited ({status}) loading a batch of {inputs} input{}{}, kept at {}{}",
        if *inputs == 1 { "" } else { "s" },
        format_batch_target(target.as_deref()),
        path.display(),
        format_stderr(stderr)
    )]
    #[non_exhaustive]
    Batch {
        channel: String,
        status: String,
        inputs: usize,
        stderr: String,
        path: std::path::PathBuf,
        /// The effect and table of the file, for a batch split by effect.
        target: Option<Box<BatchTarget>>,
    },
}

/// The effect whose inputs a batch file split by effect held, and the table it loaded into.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct BatchTarget {
    pub effect: String,
    pub table: String,
}

impl BatchTarget {
    pub fn new(effect: impl Into<String>, table: impl Into<String>) -> Self {
        BatchTarget {
            effect: effect.into(),
            table: table.into(),
        }
    }
}

impl ChannelError {
    /// Writing to channel `channel` failed with `source`.
    pub fn write(channel: impl Into<String>, source: std::io::Error) -> Self {
        ChannelError::Write {
            channel: channel.into(),
            source,
        }
    }

    /// Channel `channel`'s command exited with `status`; `stderr` is the end of its stderr, empty if none.
    pub fn exited(
        channel: impl Into<String>,
        status: impl Into<String>,
        stderr: impl Into<String>,
    ) -> Self {
        ChannelError::Exited {
            channel: channel.into(),
            status: status.into(),
            stderr: stderr.into(),
        }
    }

    /// Channel `channel`'s command exited with `status` while loading the batch of `inputs` inputs
    /// kept at `path`; `stderr` is the end of its stderr, empty if none.
    pub fn batch(
        channel: impl Into<String>,
        status: impl Into<String>,
        inputs: usize,
        stderr: impl Into<String>,
        path: impl Into<std::path::PathBuf>,
    ) -> Self {
        ChannelError::Batch {
            channel: channel.into(),
            status: status.into(),
            inputs,
            stderr: stderr.into(),
            path: path.into(),
            target: None,
        }
    }

    /// Names the effect and table of a [`ChannelError::Batch`] file split by effect; leaves other
    /// variants as they are.
    pub fn with_batch_target(mut self, target: BatchTarget) -> Self {
        if let ChannelError::Batch { target: t, .. } = &mut self {
            *t = Some(Box::new(target));
        }
        self
    }

    /// Channel `channel` couldn't start its command, failing with `source`.
    pub fn spawn(channel: impl Into<String>, source: std::io::Error) -> Self {
        ChannelError::Spawn {
            channel: channel.into(),
            source,
        }
    }
}

fn format_batch_target(target: Option<&BatchTarget>) -> String {
    match target {
        Some(BatchTarget { effect, table }) => {
            format!(" of effect `{effect}` into table `{table}`")
        }
        None => String::new(),
    }
}

fn format_stderr(stderr: &str) -> String {
    if stderr.is_empty() {
        String::new()
    } else {
        format!(":\n{stderr}")
    }
}

/// A failure sending an input through a proxy.
#[derive(Error, Debug)]
#[non_exhaustive]
pub enum ProxyError {
    #[error(transparent)]
    Channel(#[from] ChannelError),
    #[error(transparent)]
    Log(#[from] LogError),
    /// An input from effect `effect` named channel `channel`, which the proxy doesn't have.
    #[error("effect `{effect}` sends to unknown channel `{channel}`")]
    #[non_exhaustive]
    UnknownChannel { effect: String, channel: String },
}

/// A failure evaluating a signal.
#[derive(Error, Debug)]
#[non_exhaustive]
pub enum SignalError {
    #[error("expect expression failed to compile: {0}")]
    Compile(String),
    #[error("expect expression failed to evaluate: {0}")]
    Evaluate(String),
    #[error("expect expression must evaluate to a bool, got {0}")]
    NotBool(String),
    #[error("query failed: {0}")]
    Query(#[from] LogError),
}

#[cfg(test)]
mod tests {
    use super::*;

    fn two_errors() -> ParseErrors {
        [
            ParseError::invalid("first").at(["a"]),
            ParseError::invalid("second").at(["b", "c"]),
        ]
        .into_iter()
        .collect()
    }

    #[test]
    fn displays_one_error_per_line() {
        assert_eq!(
            two_errors().to_string(),
            "failed to parse `a`: first\nfailed to parse `b.c`: second"
        );
    }

    #[test]
    fn indents_the_continuation_lines_of_a_multi_line_error() {
        let errors: ParseErrors = [
            ParseError::invalid("bad expression\n  a +\n    ^").at(["a"]),
            ParseError::invalid("second").at(["b"]),
        ]
        .into_iter()
        .collect();
        assert_eq!(
            errors.to_string(),
            "failed to parse `a`: bad expression\n    a +\n      ^\nfailed to parse `b`: second"
        );
    }

    #[test]
    fn propagates_with_question_mark_into_box_dyn_error() {
        fn parse() -> Result<(), Box<dyn std::error::Error>> {
            Err(two_errors())?
        }

        assert_eq!(parse().unwrap_err().to_string(), two_errors().to_string());
    }

    #[test]
    fn exposes_individual_errors() {
        let errors = two_errors();
        assert_eq!(errors.len(), 2);
        assert_eq!(errors[1].path(), ["b", "c"]);
        let messages: Vec<_> = errors.into_iter().map(|e| e.message()).collect();
        assert_eq!(messages, ["first", "second"]);
    }

    #[test]
    fn prefixes_every_error() {
        let paths: Vec<_> = two_errors()
            .prefixed(&["channels", "x"])
            .iter()
            .map(|e| e.path().join("."))
            .collect();
        assert_eq!(paths, ["channels.x.a", "channels.x.b.c"]);
    }

    #[test]
    fn converts_a_single_build_error() {
        let errors: BuildErrors = BuildError::proxy("broken").into();
        assert_eq!(errors.to_string(), "failed to build proxy: broken");
    }
}
