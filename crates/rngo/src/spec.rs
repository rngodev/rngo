mod scenario;

use crate::error::{ParseError, ParseErrorKind, ParseErrors};
use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::num::{NonZeroU32, NonZeroU64};

/// The spec format version this rngo reads; a spec with no `version` is version 1.
pub const SPEC_VERSION: u32 = 1;

/// Where changes between spec format versions are explained.
pub const MIGRATION_URL: &str = "https://github.com/rngodev/rngo/blob/main/MIGRATING.md";

/// Parses a spec from its JSON form; short for [`Spec::builder`] with no scenario.
pub fn from_value(value: Value) -> Result<Spec, ParseErrors> {
    Spec::builder(value).build()
}

/// Builds a [`Spec`] from its JSON form, with any of its scenarios applied if asked.
#[derive(Clone, Debug)]
pub struct SpecBuilder {
    value: Value,
    scenarios: Vec<String>,
}

impl SpecBuilder {
    /// Applies the scenario `name` to the spec, after any already given; the spec is then built with no `scenarios`. A name given again only applies at its last position.
    pub fn scenario(mut self, name: impl Into<String>) -> Self {
        let name = name.into();
        self.scenarios.retain(|given| *given != name);
        self.scenarios.push(name);
        self
    }

    /// The names of the scenarios to apply, in order and without repeats.
    pub fn scenarios(&self) -> &[String] {
        &self.scenarios
    }

    /// Errors if the spec's `version` isn't supported, or if the spec isn't valid on its own and with each of its scenarios.
    pub fn build(self) -> Result<Spec, ParseErrors> {
        check_version(&self.value)?;
        scenario::check_shape(&self.value)?;
        let spec = parse_strict(self.value)?;
        let errors: ParseErrors = spec
            .scenarios
            .iter()
            .filter_map(|(name, scenario)| apply_scenario(&spec, name, scenario).err())
            .flatten()
            .collect();
        if !errors.is_empty() {
            return Err(errors);
        }
        apply_scenarios(spec, &self.scenarios)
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
            return Some(scenario::schema::file(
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

/// A whole spec: the inputs to generate, where they go and the checks to run on what comes back.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct Spec {
    /// The spec format version; 1 when omitted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<u32>,
    /// A name for the project, and the namespace of every effect's fully qualified key.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
    /// Seed for the run's random numbers; 1 when omitted.
    pub seed: Option<u64>,
    /// Start of the default prototype: a date (`2024-01-31`), a date and time
    /// (`2024-01-31T10:00:00Z`, in UTC if it has no zone) or a CEL expression that gives a time
    /// (`now - days(30)`).
    pub start: Option<String>,
    /// End of the default prototype, in the same forms as `start`.
    pub end: Option<String>,
    /// Named defaults that effects can opt into, by key.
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
    pub scenarios: IndexMap<String, Scenario>,
}

impl Spec {
    /// Builds a spec from its JSON form, `value`.
    pub fn builder(value: Value) -> SpecBuilder {
        SpecBuilder {
            value,
            scenarios: vec![],
        }
    }
}

/// Returns `spec` with its scenarios `names` applied in order; errors if it doesn't define one or isn't valid with them combined. Each must already be valid on its own, so an error past the first scenario names those applied before it.
fn apply_scenarios(spec: Spec, names: &[String]) -> Result<Spec, ParseErrors> {
    let unknown: ParseErrors = names
        .iter()
        .filter(|name| !spec.scenarios.contains_key(*name))
        .map(|name| {
            ParseError::invalid(format!("the spec defines no scenario \"{name}\""))
                .at(["scenarios"])
        })
        .collect();
    if !unknown.is_empty() {
        return Err(unknown);
    }

    let scenarios = spec.scenarios.clone();
    let mut patched = spec;
    for (index, name) in names.iter().enumerate() {
        patched = apply_scenario(&patched, name, &scenarios[name])
            .map_err(|errors| after_scenarios(errors, &names[..index]))?;
    }
    Ok(patched)
}

/// Says in each of `errors` that the scenarios `earlier` were applied first, if there are any.
fn after_scenarios(errors: ParseErrors, earlier: &[String]) -> ParseErrors {
    if earlier.is_empty() {
        return errors;
    }
    let names: Vec<_> = earlier.iter().map(|name| format!("`{name}`")).collect();
    let plural = if earlier.len() == 1 { "" } else { "s" };
    let names = names.join(", ");
    errors
        .into_iter()
        .map(|error| {
            ParseError::invalid(format!(
                "{} (after applying scenario{plural} {names})",
                error.message()
            ))
            .at(error.path().to_vec())
        })
        .collect()
}

/// Returns `spec` with `scenario`, named `name`, applied and no `scenarios` left; errors if it isn't valid with it.
fn apply_scenario(spec: &Spec, name: &str, scenario: &Scenario) -> Result<Spec, ParseErrors> {
    let Scenario::Merge { value: patch } = scenario;
    for key in ["version", "scenarios"] {
        if patch.contains_key(key) {
            return Err(ParseError::invalid(format!("a scenario can't set `{key}`"))
                .at(["scenarios", name, "value", key])
                .into());
        }
    }

    let mut base = spec.clone();
    base.scenarios.clear();
    let mut merged = match serde_json::to_value(&base) {
        Ok(Value::Object(merged)) => merged,
        Ok(_) => Map::new(),
        Err(error) => return Err(ParseError::invalid(error.to_string()).into()),
    };
    scenario::merge(&mut merged, patch);
    let patched =
        parse_strict(merged.into()).map_err(|e| e.prefixed(&["scenarios", name, "value"]))?;

    let unused: ParseErrors = patched
        .prototypes
        .keys()
        .filter(|key| !spec.prototypes.contains_key(*key))
        .filter(|key| {
            !patched
                .effects
                .values()
                .any(|effect| effect.prototype.as_ref() == Some(key))
        })
        .map(|key| {
            ParseError::invalid("the scenario adds this prototype, but no effect uses it").at([
                "scenarios",
                name,
                "value",
                "prototypes",
                key.as_str(),
            ])
        })
        .collect();
    if unused.is_empty() {
        Ok(patched)
    } else {
        Err(unused)
    }
}

/// A named change to the rest of the spec: a `type`, which says how it's applied, plus that type's
/// own fields.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(tag = "type", rename_all = "camelCase", deny_unknown_fields)]
#[non_exhaustive]
pub enum Scenario {
    /// Merges `value` into the spec.
    Merge {
        /// The changes, in the same shape as the spec. Objects merge key by key, `null` removes a
        /// key, and any other value, including a list, replaces the spec's. An object given a
        /// different `type` replaces the spec's whole object.
        value: Map<String, Value>,
    },
}

impl Scenario {
    /// A `merge` scenario.
    pub fn merge(value: Map<String, Value>) -> Self {
        Scenario::Merge { value }
    }
}

/// Named defaults for the effects that name it, which can each override them; a missing part stays unset.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct Prototype {
    /// When its effects start, in the same forms as the spec's `start`.
    pub start: Option<String>,
    /// When its effects end, in the same forms as the spec's `start`.
    pub end: Option<String>,
    /// The most inputs each of its effects produces.
    pub limit: Option<NonZeroU64>,
    /// Key of the channel its effects' inputs are delivered to.
    pub channel: Option<String>,
}

/// What fires an effect.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
#[serde(tag = "type")]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub enum Trigger {
    /// Fires at a rate.
    Clock {
        /// A CEL expression, such as `hz(1, day)`.
        rate: String,
    },
    /// Fires once for each input of another effect.
    Effect {
        /// The other effect's key.
        key: String,
    },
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

/// A kind of input: when it happens, where it goes and how its data is generated.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct Effect {
    /// Key of the prototype whose window and defaults this effect uses.
    pub prototype: Option<String>,
    /// Key of the channel this effect's inputs are delivered to.
    pub channel: Option<String>,
    /// When the effect starts, overriding its prototype's; in the same forms as the spec's `start`.
    pub start: Option<String>,
    /// When the effect ends, overriding its prototype's; in the same forms as the spec's `start`.
    pub end: Option<String>,
    /// The most inputs the effect produces, overriding its prototype's. With an `end` and no
    /// `trigger`, the effect fires exactly this many times, spread across its window; in a window
    /// shorter than this many milliseconds, several fire at the same timestamp.
    pub limit: Option<NonZeroU64>,
    /// What fires the effect. Without one, an effect with an `end` and a `limit` spreads its limit
    /// across its window, and any other fires about once a day (`hz(1, day)`).
    pub trigger: Option<TriggerUnion>,
    /// Facts about the effect for its channel and format to read, such as the `table` the `sql`
    /// format inserts into.
    pub metadata: Option<Value>,
    /// How each input's data is generated.
    pub generator: Generator,
}

/// How an input is rendered: a `type` plus that type's own fields.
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

/// How a value is generated: a `type` plus that type's own fields.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
#[non_exhaustive]
pub struct Generator {
    /// The generator type: a built-in one, or a custom one from the spec's `generators`.
    #[serde(rename = "type")]
    pub kind: Option<String>,
    #[serde(flatten)]
    pub fields: IndexMap<String, Value>,
}

/// A custom generator type, which generators name as their `type`.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct GeneratorType {
    /// The generator to run wherever the type is used.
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
    /// stdin), `exec` (runs each input as a shell command, up to `concurrency` at once, 1 by
    /// default), `stdout` (prints each input) and `batch` (appends inputs to a file in the run directory and runs `command` on each full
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

/// A readiness check: a command retried until it passes.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct Ready {
    /// The shell command to retry until it exits zero.
    pub command: String,
    /// How many seconds to keep trying; 30 when omitted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout: Option<NonZeroU32>,
}

impl Ready {
    /// A check that retries `command` for the default time.
    pub fn new(command: impl Into<String>) -> Self {
        Ready {
            command: command.into(),
            timeout: None,
        }
    }
}

/// A check on the log: a `type` plus that type's own fields.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
#[non_exhaustive]
pub struct Signal {
    /// The signal type. Built in: `sql`.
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
            "failed to parse `effects.a.trigger`: invalid type: integer `1`, expected a rate expression or a { type, ... } object"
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
                        "run": { "type": "wait", "command": "pg_isready", "timeout": 60 }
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
            matches!(&hooks["pg-up"].run, Run::Wait(ready) if ready.command == "pg_isready" && ready.timeout.is_some_and(|t| t.get() == 60))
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
                json!({ "phase": "setup", "run": { "type": "wait", "http": "http://localhost" } }),
                "unknown field `http`",
            ),
            (
                json!({ "phase": "setup", "run": { "type": "wait" } }),
                "missing field `command`",
            ),
            (
                json!({ "phase": "setup", "run": { "type": "wait", "command": "true", "timeout": "30s" } }),
                "invalid type: string \"30s\"",
            ),
            (
                json!({ "phase": "setup", "run": { "type": "wait", "command": "true", "timeout": 0 } }),
                "expected a nonzero u32",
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
