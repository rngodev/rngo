mod scenario;

use crate::error::{ParseError, ParseErrorKind, ParseErrors};
use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::num::NonZeroU64;

/// The spec format version this rngo reads; a spec with no `version` is version 1.
pub const SPEC_VERSION: u32 = 1;

/// Where changes between spec format versions are explained.
pub const MIGRATION_URL: &str = "https://github.com/rngodev/rngo/blob/main/MIGRATING.md";

/// Parses a spec from a JSON value, checking its `version` and flagging pre-versioning keys before the strict parse. Also checks that the spec is valid with each of its scenarios applied.
pub fn from_value(value: serde_json::Value) -> Result<Spec, ParseErrors> {
    check_version(&value)?;
    let spec = parse_strict(value)?;
    let errors: ParseErrors = spec
        .scenarios
        .keys()
        .filter_map(|name| spec.with_scenario(name).err())
        .flatten()
        .collect();
    if errors.is_empty() {
        Ok(spec)
    } else {
        Err(errors)
    }
}

fn parse_strict(value: Value) -> Result<Spec, ParseErrors> {
    let mut track = serde_path_to_error::Track::new();
    let deserializer = serde_path_to_error::Deserializer::new(value, &mut track);
    serde_path_to_error::deserialize(deserializer).map_err(|e| {
        ParseError::invalid(e.inner().to_string())
            .at(e.path().to_string().split('.'))
            .into()
    })
}

fn check_version(value: &Value) -> Result<(), ParseErrors> {
    match value.get("version") {
        Some(version) => match version.as_u64() {
            Some(found) if found == u64::from(SPEC_VERSION) => Ok(()),
            Some(found) if found > 0 => Err(ParseError::new(ParseErrorKind::UnsupportedVersion {
                found,
                supported: SPEC_VERSION,
            })
            .at(["version"])
            .into()),
            _ => Err(ParseError::invalid("version must be a positive integer")
                .at(["version"])
                .into()),
        },
        None => match legacy_key(value) {
            Some(path) => Err(ParseError::invalid(format!(
                "`{}` is from a spec format that predates versioning; see {MIGRATION_URL}",
                path.last().map_or("", String::as_str)
            ))
            .at(path)
            .into()),
            None => Ok(()),
        },
    }
}

fn legacy_key(spec: &Value) -> Option<Vec<String>> {
    for key in ["phases", "schemas"] {
        if spec.get(key).is_some() {
            return Some(vec![key.into()]);
        }
    }
    let section = |name: &str| {
        spec.get(name)
            .and_then(Value::as_object)
            .into_iter()
            .flatten()
    };
    for (name, prototype) in section("prototypes") {
        for key in ["effects", "channels"] {
            if prototype.get(key).is_some() {
                return Some(vec!["prototypes".into(), name.clone(), key.into()]);
            }
        }
    }
    for (name, channel) in section("channels") {
        if channel.get("target").is_some() {
            return Some(vec!["channels".into(), name.clone(), "target".into()]);
        }
    }
    None
}

/// The JSON Schema for the document `name` (`spec`, `effect`, `channel`, `generator`, `signal` or `scenario`), or `None` for any other name.
#[cfg(feature = "schema")]
pub fn json_schema(name: &str) -> Option<Value> {
    let schema = match name {
        "spec" => {
            let mut spec = schemars::schema_for!(Spec).to_value();
            scenario::schema::add_to(&mut spec);
            return Some(spec);
        }
        "scenario" => {
            return Some(scenario::schema::scenario(
                &schemars::schema_for!(Spec).to_value(),
            ));
        }
        "effect" => schemars::schema_for!(Effect),
        "channel" => schemars::schema_for!(Channel),
        "generator" => schemars::schema_for!(GeneratorType),
        "signal" => schemars::schema_for!(Signal),
        _ => return None,
    };
    Some(schema.to_value())
}

/// The names `json_schema` accepts.
#[cfg(feature = "schema")]
pub const SCHEMA_NAMES: [&str; 6] = [
    "spec",
    "effect",
    "channel",
    "generator",
    "signal",
    "scenario",
];

#[derive(Clone, Debug, Deserialize, Serialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct Spec {
    /// The spec format version; 1 when omitted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    /// A name for the project, and the namespace of every effect's fully qualified key.
    pub key: Option<String>,
    /// Seed for the run's random numbers; 1 when omitted.
    pub seed: Option<u64>,
    /// Start of the default prototype: RFC 3339, `YYYY-MM-DD` or a CEL expression.
    pub start: Option<String>,
    /// End of the default prototype, in the same forms as `start`.
    pub end: Option<String>,
    #[serde(default, skip_serializing_if = "IndexMap::is_empty")]
    pub prototypes: IndexMap<String, Prototype>,
    /// The kinds of input to generate, by key.
    pub effects: IndexMap<String, Effect>,
    /// Where inputs are delivered, by key.
    #[serde(default)]
    pub channels: IndexMap<String, Channel>,
    /// Named custom generator types that effects can reference.
    #[serde(default)]
    pub generators: IndexMap<String, GeneratorType>,
    /// Checks run once after the simulation, by key.
    #[serde(default)]
    pub signals: IndexMap<String, Signal>,
    /// Named changes to the rest of the spec, applied by `rngo eval --scenario`.
    #[serde(default, skip_serializing_if = "IndexMap::is_empty")]
    pub scenarios: IndexMap<String, Map<String, Value>>,
}

impl Spec {
    /// Returns the spec with scenario `name` merged into it, and no `scenarios` left; errors if the spec doesn't define it or isn't valid with it.
    pub fn with_scenario(&self, name: &str) -> Result<Spec, ParseErrors> {
        let Some(patch) = self.scenarios.get(name) else {
            return Err(
                ParseError::invalid(format!("the spec defines no scenario \"{name}\""))
                    .at(["scenarios"])
                    .into(),
            );
        };
        for key in ["version", "scenarios"] {
            if patch.contains_key(key) {
                return Err(ParseError::invalid(format!("a scenario can't set `{key}`"))
                    .at(["scenarios", name, key])
                    .into());
            }
        }

        let mut base = self.clone();
        base.scenarios.clear();
        let mut merged = match serde_json::to_value(&base) {
            Ok(Value::Object(merged)) => merged,
            Ok(_) => Map::new(),
            Err(error) => return Err(ParseError::invalid(error.to_string()).into()),
        };
        scenario::merge(&mut merged, patch);
        let spec = parse_strict(merged.into()).map_err(|e| e.prefixed(&["scenarios", name]))?;

        let unused: ParseErrors =
            spec.prototypes
                .keys()
                .filter(|key| !self.prototypes.contains_key(*key))
                .filter(|key| {
                    !spec
                        .effects
                        .values()
                        .any(|effect| effect.prototype.as_ref() == Some(key))
                })
                .map(|key| {
                    ParseError::invalid("the scenario adds this prototype, but no effect uses it")
                        .at(["scenarios", name, "prototypes", key.as_str()])
                })
                .collect();
        if unused.is_empty() {
            Ok(spec)
        } else {
            Err(unused)
        }
    }
}

/// Named defaults for the effects that name it, which can each override them; a missing part stays unset.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct Prototype {
    pub start: Option<String>,
    pub end: Option<String>,
    pub limit: Option<NonZeroU64>,
    pub channel: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
#[serde(tag = "type")]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub enum Trigger {
    Clock { rate: String },
    Effect { key: String },
}

/// An effect's `trigger`: a clock rate expression, or a `{ type, ... }` trigger object.
#[derive(Clone, Debug, Serialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(untagged)]
#[non_exhaustive]
pub enum TriggerUnion {
    Shorthand(String),
    Full(Trigger),
}

impl<'de> Deserialize<'de> for TriggerUnion {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct TriggerVisitor;

        impl<'de> serde::de::Visitor<'de> for TriggerVisitor {
            type Value = TriggerUnion;

            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str("a rate expression or a { type, ... } object")
            }

            fn visit_str<E: serde::de::Error>(self, rate: &str) -> Result<TriggerUnion, E> {
                Ok(TriggerUnion::Shorthand(rate.to_string()))
            }

            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                map: A,
            ) -> Result<TriggerUnion, A::Error> {
                Trigger::deserialize(serde::de::value::MapAccessDeserializer::new(map))
                    .map(TriggerUnion::Full)
            }
        }

        deserializer.deserialize_any(TriggerVisitor)
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct Effect {
    /// Key of the prototype whose window and defaults this effect uses.
    pub prototype: Option<String>,
    /// Key of the channel this effect's inputs are delivered to.
    pub channel: Option<String>,
    /// When the effect starts, overriding its prototype's.
    pub start: Option<String>,
    /// When the effect ends, overriding its prototype's.
    pub end: Option<String>,
    /// Maximum number of inputs the effect produces. With an `end` and no `trigger`, the effect
    /// instead spreads exactly this many attempts across its window, each at a random time in its
    /// own equal slice; the window must be at least `limit` milliseconds long, and an attempt whose
    /// generator skips isn't retried.
    pub limit: Option<NonZeroU64>,
    /// What fires the effect: a clock rate expression or another effect. Without one, an effect
    /// with an `end` and a `limit` spreads its limit across its window, and otherwise fires about
    /// once a day (`hz(1, day)`).
    pub trigger: Option<TriggerUnion>,
    /// Extra data attached to every input.
    pub metadata: Option<Value>,
    /// How each input's data is generated.
    pub generator: Generator,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
#[non_exhaustive]
pub struct Format {
    /// The format type. Built in: `sql` (an `INSERT` into the effect's `metadata.table`, else a
    /// table named after the effect), `csv` (the `data` object as one CSV row, no header, one
    /// field per key in key order) and `template` (a Handlebars `template` over the input).
    #[serde(rename = "type")]
    pub kind: Option<String>,
    #[serde(flatten)]
    pub fields: IndexMap<String, Value>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
#[non_exhaustive]
pub struct Generator {
    #[serde(rename = "type")]
    pub kind: Option<String>,
    #[serde(flatten)]
    pub fields: IndexMap<String, Value>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct GeneratorType {
    pub generator: Generator,
}

/// Where inputs go: a `transport` that delivers them, an optional `format` for them, and the commands
/// rngo runs around an eval that sends inputs here (`hooks`).
#[derive(Clone, Debug, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct Channel {
    /// How the channel delivers inputs.
    pub transport: Transport,
    /// How each input is rendered before the transport gets it: a `type` plus that type's own fields.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub format: Option<Value>,
    /// Commands, services and checks rngo runs around an eval that sends inputs here, by name.
    #[serde(default, skip_serializing_if = "IndexMap::is_empty")]
    pub hooks: IndexMap<String, Hook>,
}

impl Channel {
    /// A channel with `transport` and nothing else.
    pub fn new(transport: Transport) -> Self {
        Channel {
            transport,
            format: None,
            hooks: IndexMap::new(),
        }
    }

    /// Whether the channel has any hooks.
    pub fn has_hooks(&self) -> bool {
        !self.hooks.is_empty()
    }
}

/// How a channel delivers inputs: a `type` plus that type's own fields.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
#[non_exhaustive]
pub struct Transport {
    /// The transport type. Built in: `stream` (one long-lived `command`, one line per input on its
    /// stdin), `exec` (runs each input as a shell command), `stdout` (prints each input) and
    /// `batch` (appends inputs to a file in the run directory and runs `command` on each full
    /// file, with the file's path in `RNGO_BATCH_FILE` and its contents on stdin; `size` caps the
    /// inputs per batch, 10000 by default, and a partial batch is sent before the run switches to
    /// another channel or waits in `--realtime`; `split: effect` writes
    /// one file per effect and column list, loaded parents first, and sets `RNGO_BATCH_EFFECT`,
    /// `RNGO_BATCH_TABLE` and `RNGO_BATCH_COLUMNS`, plus `RNGO_BATCH_TABLE_QUOTED` and
    /// `RNGO_BATCH_COLUMNS_QUOTED` with each name double-quoted).
    #[serde(rename = "type")]
    pub kind: Option<String>,
    #[serde(flatten)]
    pub fields: IndexMap<String, Value>,
}

impl Transport {
    /// A transport of type `kind` with no fields.
    pub fn new(kind: impl Into<String>) -> Self {
        Transport {
            kind: Some(kind.into()),
            fields: IndexMap::new(),
        }
    }

    /// Sets the field `key`.
    pub fn field(mut self, key: impl Into<String>, value: impl Into<Value>) -> Self {
        self.fields.insert(key.into(), value.into());
        self
    }
}

/// A command, service or check rngo runs around an eval, in one `phase`, once the hooks it
/// `needs` have succeeded.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct Hook {
    /// When the hook runs: `setup`, before the eval sends its first input (a failure stops the
    /// eval), or `teardown`, once the eval ends, however it ends, before rngo stops the services
    /// (a failure is a warning).
    pub phase: Phase,
    /// Hooks of the same channel that must succeed before this one starts. Hooks that don't
    /// need each other may run at the same time. A teardown hook can need setup hooks.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub needs: Vec<String>,
    /// What the hook does: `command`, `service` or `wait`.
    pub run: Run,
}

impl Hook {
    /// A hook in `phase` that runs `run` and needs nothing.
    pub fn new(phase: Phase, run: Run) -> Self {
        Hook {
            phase,
            needs: vec![],
            run,
        }
    }
}

/// When a hook runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
#[non_exhaustive]
pub enum Phase {
    Setup,
    Teardown,
}

/// What a hook does: a `type` plus that type's fields.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(tag = "type", rename_all = "camelCase", deny_unknown_fields)]
#[non_exhaustive]
pub enum Run {
    /// Runs `command` to completion; it fails if the command exits non-zero.
    Command {
        /// The shell command to run.
        command: String,
    },
    /// Starts a long-running `command` that stays up until the eval ends. The hook succeeds once
    /// the command has started; a `wait` hook that needs it waits until it's ready. Setup only.
    Service {
        /// The shell command that runs the service.
        command: String,
    },
    /// Retries a check until it passes or its `timeout` runs out.
    Wait(Ready),
}

impl Run {
    /// A `command` run.
    pub fn command(command: impl Into<String>) -> Self {
        Run::Command {
            command: command.into(),
        }
    }

    /// A `service` run.
    pub fn service(command: impl Into<String>) -> Self {
        Run::Service {
            command: command.into(),
        }
    }

    /// A `wait` run.
    pub fn wait(ready: Ready) -> Self {
        Run::Wait(ready)
    }
}

/// A readiness check: exactly one of `http` and `command`.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct Ready {
    /// A URL that must answer a GET with a 2xx status. `$VAR` and `${VAR}` are read from the
    /// environment.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub http: Option<String>,
    /// A shell command that must exit zero.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    /// How long to keep checking, e.g. `30s` (the default) or `2m`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
#[non_exhaustive]
pub struct Signal {
    #[serde(rename = "type")]
    pub kind: Option<String>,
    #[serde(flatten)]
    pub fields: IndexMap<String, Value>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn parse(value: Value) -> Result<Spec, ParseErrors> {
        from_value(value)
    }

    #[test]
    fn trigger_of_the_wrong_type_says_what_was_expected() {
        let errors = parse(json!({
            "effects": { "a": { "trigger": 1, "generator": { "type": "number" } } }
        }))
        .unwrap_err();
        assert_eq!(
            errors.to_string(),
            "failed to parse `effects.a.trigger`: `invalid type: integer `1`, expected a rate expression or a { type, ... } object`"
        );
    }

    #[test]
    fn trigger_with_an_unknown_type_names_it() {
        let errors = parse(json!({
            "effects": { "a": { "trigger": { "type": "nope" }, "generator": { "type": "number" } } }
        }))
        .unwrap_err();
        let message = errors.to_string();
        assert!(message.contains("`effects.a.trigger.type`"), "{message}");
        assert!(message.contains("unknown variant `nope`"), "{message}");
    }

    #[test]
    fn triggers_parse_as_shorthand_or_full() {
        let spec = parse(json!({
            "effects": {
                "a": { "trigger": "hz(1, day)", "generator": { "type": "number" } },
                "b": { "trigger": { "type": "effect", "key": "a" }, "generator": { "type": "number" } }
            }
        }))
        .unwrap();
        assert!(matches!(
            spec.effects["a"].trigger,
            Some(TriggerUnion::Shorthand(_))
        ));
        assert!(matches!(
            spec.effects["b"].trigger,
            Some(TriggerUnion::Full(Trigger::Effect { .. }))
        ));
    }

    #[test]
    fn missing_version_is_accepted() {
        assert!(parse(json!({ "seed": 1, "effects": {} })).is_ok());
    }

    #[test]
    fn current_version_is_accepted() {
        let spec = parse(json!({ "version": 1, "seed": 1, "effects": {} })).unwrap();
        assert_eq!(spec.version, Some(1));
    }

    #[test]
    fn newer_version_points_at_migration_notes() {
        let errors = parse(json!({ "version": 2, "effects": {} })).unwrap_err();
        let message = errors[0].to_string();
        assert!(message.contains("version 2"), "{message}");
        assert!(message.contains(MIGRATION_URL), "{message}");
    }

    #[test]
    fn newer_version_wins_over_unknown_fields() {
        let errors = parse(json!({ "version": 2, "phases": {}, "effects": {} })).unwrap_err();
        assert!(matches!(
            errors[0].kind(),
            ParseErrorKind::UnsupportedVersion { found: 2, .. }
        ));
    }

    #[test]
    fn invalid_version_is_rejected() {
        for version in [json!(0), json!("1"), json!(-1), json!(1.5)] {
            let errors = parse(json!({ "version": version, "effects": {} })).unwrap_err();
            assert!(errors[0].to_string().contains("positive integer"));
        }
    }

    #[test]
    fn legacy_keys_point_at_migration_notes() {
        let specs = [
            json!({ "phases": {}, "effects": {} }),
            json!({ "schemas": {}, "effects": {} }),
            json!({ "effects": {}, "prototypes": { "p": { "effects": [] } } }),
            json!({ "effects": {}, "channels": { "c": { "target": { "type": "stdout" } } } }),
        ];
        for spec in specs {
            let errors = parse(spec).unwrap_err();
            assert!(errors[0].to_string().contains(MIGRATION_URL));
        }
    }

    #[test]
    fn unknown_fields_are_rejected_at_their_path() {
        let cases = [
            (
                json!({ "effects": { "user": { "limt": 10, "generator": { "type": "number" } } } }),
                "effects.user.limt",
            ),
            (
                json!({ "effects": {}, "prototypes": { "p": { "scenarios": {} } } }),
                "prototypes.p.scenarios",
            ),
            (
                json!({ "effects": {}, "generators": { "name": { "generator": { "type": "number" }, "typ": "x" } } }),
                "generators.name.typ",
            ),
            (
                json!({ "effects": { "a": { "trigger": { "type": "effect", "key": "b", "extra": 1 }, "generator": { "type": "number" } } } }),
                "effects.a.trigger",
            ),
        ];
        for (spec, path) in cases {
            let message = parse(spec).unwrap_err().to_string();
            assert!(message.contains(&format!("`{path}`")), "{message}");
            assert!(message.contains("unknown field"), "{message}");
        }
    }

    #[test]
    fn legacy_keys_are_plain_unknown_fields_once_versioned() {
        let errors = parse(json!({ "version": 1, "phases": {}, "effects": {} })).unwrap_err();
        assert!(!errors[0].to_string().contains(MIGRATION_URL));
    }

    fn channel_errors(channel: Value) -> String {
        parse(json!({ "version": 1, "effects": {}, "channels": { "db": channel } }))
            .unwrap_err()
            .to_string()
    }

    #[test]
    fn a_channel_needs_a_transport() {
        let message = channel_errors(json!({ "format": { "type": "json" } }));
        assert!(message.contains("`channels.db`"), "{message}");
        assert!(message.contains("missing field `transport`"), "{message}");
    }

    #[test]
    fn a_channel_rejects_transport_fields_and_old_setup_fields_at_its_top_level() {
        for (channel, field) in [
            (json!({ "type": "stdout" }), "type"),
            (
                json!({ "transport": { "type": "stream" }, "command": "cat" }),
                "command",
            ),
            (
                json!({ "transport": { "type": "stdout" }, "before": ["true"] }),
                "before",
            ),
            (
                json!({ "transport": { "type": "stdout" }, "after": ["true"] }),
                "after",
            ),
            (
                json!({ "transport": { "type": "stdout" }, "ready": { "command": "true" } }),
                "ready",
            ),
            (
                json!({ "transport": { "type": "stdout" }, "services": {} }),
                "services",
            ),
            (
                json!({ "transport": { "type": "stdout" }, "setup": {} }),
                "setup",
            ),
            (
                json!({ "transport": { "type": "stdout" }, "teardown": {} }),
                "teardown",
            ),
            (
                json!({ "transport": { "type": "stdout" }, "scenarios": {} }),
                "scenarios",
            ),
        ] {
            let message = channel_errors(channel);
            assert!(
                message.contains(&format!("`channels.db.{field}`")),
                "{message}"
            );
            assert!(message.contains("unknown field"), "{message}");
        }
    }

    #[test]
    fn hooks_parse_their_phase_needs_and_run() {
        let spec = parse(json!({
            "effects": {},
            "channels": { "db": {
                "transport": { "type": "stdout" },
                "hooks": {
                    "pg": { "phase": "setup", "run": { "type": "service", "command": "postgres" } },
                    "pg-up": {
                        "phase": "setup",
                        "needs": ["pg"],
                        "run": { "type": "wait", "command": "pg_isready", "timeout": "1m" }
                    },
                    "dump": { "phase": "teardown", "run": { "type": "command", "command": "dump" } }
                }
            } }
        }))
        .unwrap();
        let hooks = &spec.channels["db"].hooks;
        assert!(matches!(&hooks["pg"].run, Run::Service { command } if command == "postgres"));
        assert_eq!(hooks["pg-up"].needs, ["pg"]);
        assert!(
            matches!(&hooks["pg-up"].run, Run::Wait(ready) if ready.command.as_deref() == Some("pg_isready") && ready.timeout.as_deref() == Some("1m"))
        );
        assert_eq!(hooks["dump"].phase, Phase::Teardown);
    }

    #[test]
    fn a_hook_rejects_unknown_types_and_fields_and_needs_its_phase_and_run() {
        for (hook, expected) in [
            (
                json!({ "phase": "setup", "run": { "type": "nope" } }),
                "unknown variant `nope`",
            ),
            (
                json!({ "phase": "setup", "run": { "type": "command", "command": "true", "ready": {} } }),
                "unknown field `ready`",
            ),
            (
                json!({ "phase": "setup", "after": [], "run": { "type": "command", "command": "true" } }),
                "unknown field `after`",
            ),
            (
                json!({ "phase": "before", "run": { "type": "command", "command": "true" } }),
                "unknown variant `before`",
            ),
            (
                json!({ "run": { "type": "command", "command": "true" } }),
                "missing field `phase`",
            ),
            (json!({ "phase": "setup" }), "missing field `run`"),
        ] {
            let message = channel_errors(json!({
                "transport": { "type": "stdout" },
                "hooks": { "truncate": hook }
            }));
            assert!(message.contains("`channels.db.hooks.truncate"), "{message}");
            assert!(message.contains(expected), "{message}");
        }
    }
}
