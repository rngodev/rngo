use crate::ParseErrorKind;
use crate::audit::signal::{SignalBuilder, SignalParseContext, SignalParser};
use crate::audit::{Audit, AuditBuilder};
use crate::effect::generator::custom::CustomParser;
use crate::effect::generator::{GeneratorParseVisitor, GeneratorParser};
use crate::effect::simulation::{Simulation, SimulationBuilder};
use crate::error::{ParseError, ParseErrors};
use crate::moment::Moment;
use crate::proxy::channel::{ChannelBuilder, ChannelParseContext, ChannelParser};
use crate::proxy::format::FormatParser;
use crate::proxy::{Proxy, ProxyBuilder, setup};
use crate::spec::{self, Spec};
use serde_json::Value;
use std::collections::HashSet;
use std::sync::Arc;

pub struct Dialect {
    generator_parsers: Arc<Vec<Box<dyn GeneratorParser>>>,
    format_parsers: Arc<Vec<Box<dyn FormatParser>>>,
    channel_parsers: Arc<Vec<Box<dyn ChannelParser>>>,
    signal_parsers: Arc<Vec<Box<dyn SignalParser>>>,
}

impl Dialect {
    /// A dialect with exactly these parsers; see [`crate::parse`] for the built-in ones.
    pub fn new(
        generator_parsers: Vec<Box<dyn GeneratorParser>>,
        format_parsers: Vec<Box<dyn FormatParser>>,
        channel_parsers: Vec<Box<dyn ChannelParser>>,
        signal_parsers: Vec<Box<dyn SignalParser>>,
    ) -> Self {
        Dialect {
            generator_parsers: Arc::new(generator_parsers),
            format_parsers: Arc::new(format_parsers),
            channel_parsers: Arc::new(channel_parsers),
            signal_parsers: Arc::new(signal_parsers),
        }
    }

    /// Adds a parser for a generator `type`, alongside the dialect's existing ones.
    pub fn with_generator_parser(mut self, parser: impl GeneratorParser + 'static) -> Self {
        Arc::get_mut(&mut self.generator_parsers)
            .expect("generator parsers are only shared during a parse")
            .push(Box::new(parser));
        self
    }

    /// Adds a parser for a format `type`, alongside the dialect's existing ones.
    pub fn with_format_parser(mut self, parser: impl FormatParser + 'static) -> Self {
        Arc::get_mut(&mut self.format_parsers)
            .expect("format parsers are only shared during a parse")
            .push(Box::new(parser));
        self
    }

    /// Adds a parser for a channel `type`, alongside the dialect's existing ones.
    pub fn with_channel_parser(mut self, parser: impl ChannelParser + 'static) -> Self {
        Arc::get_mut(&mut self.channel_parsers)
            .expect("channel parsers are only shared during a parse")
            .push(Box::new(parser));
        self
    }

    /// Adds a parser for a signal `type`, alongside the dialect's existing ones.
    pub fn with_signal_parser(mut self, parser: impl SignalParser + 'static) -> Self {
        Arc::get_mut(&mut self.signal_parsers)
            .expect("signal parsers are only shared during a parse")
            .push(Box::new(parser));
        self
    }

    /// The built-in generator, format, channel and signal parsers.
    pub fn primitive() -> Self {
        use crate::parse::*;
        Dialect::new(
            vec![
                Box::new(array()),
                Box::new(constant()),
                Box::new(context()),
                Box::new(function()),
                Box::new(number()),
                Box::new(object()),
                Box::new(reference()),
                Box::new(select()),
                Box::new(string()),
            ],
            vec![
                Box::new(csv_format()),
                Box::new(sql_format()),
                Box::new(template_format()),
            ],
            vec![
                Box::new(batch()),
                Box::new(exec()),
                Box::new(stdout()),
                Box::new(stream()),
            ],
            vec![Box::new(sql_signal())],
        )
    }

    /// Parses the spec's seed, time window, prototypes and effects into a simulation builder.
    pub fn parse_simulation(&self, spec: &Spec) -> Result<SimulationBuilder, ParseErrors> {
        let mut errors = vec![];
        let mut simulation_builder = Simulation::builder();
        let simulation_moment_parser = Moment::parser();

        if let Some(seed) = spec.seed {
            simulation_builder = simulation_builder.seed(seed);
        }

        if let Some(key) = &spec.key {
            simulation_builder = simulation_builder.namespace(key);
        }

        if let Some(start) = &spec.start {
            match simulation_moment_parser.parse("start", start) {
                Ok(timestamp) => {
                    simulation_builder = simulation_builder.start(timestamp);
                }
                Err(e) => errors.extend(e),
            };
        };

        if let Some(end) = &spec.end {
            match simulation_moment_parser.parse("end", end) {
                Ok(timestamp) => {
                    simulation_builder = simulation_builder.end(timestamp);
                }
                Err(e) => errors.extend(e),
            };
        };

        for (name, prototype) in &spec.prototypes {
            simulation_builder = simulation_builder.prototype(name, |mut prototype_builder| {
                if let Some(start) = &prototype.start {
                    prototype_builder = prototype_builder.start(start.as_str());
                }

                if let Some(end) = &prototype.end {
                    prototype_builder = prototype_builder.end(end.as_str());
                }

                if let Some(limit) = prototype.limit {
                    prototype_builder = prototype_builder.limit(limit.get());
                }

                if let Some(channel) = &prototype.channel {
                    prototype_builder = prototype_builder.channel(channel.clone());
                }

                prototype_builder
            });
        }

        for name in spec.generators.keys() {
            if self.generator_parsers.iter().any(|p| p.key() == name) {
                errors.push(ParseError::invalid(format!(
                        "\"{name}\" is a primitive generator type and cannot be used as a custom generator name"
                    )).at(["generators", name.as_str()]));
            }
        }

        let custom_generators: Arc<Vec<CustomParser>> = Arc::new(
            spec.generators
                .iter()
                .map(|(name, generator_type)| {
                    CustomParser::new(name.clone(), generator_type.clone())
                })
                .collect(),
        );

        for (key, effect) in &spec.effects {
            if let Some(prototype) = &effect.prototype
                && !spec.prototypes.contains_key(prototype)
            {
                errors.push(
                    ParseError::invalid(format!(
                        "effect \"{key}\" names unknown prototype \"{prototype}\""
                    ))
                    .at(["effects", key.as_str(), "prototype"]),
                );
                continue;
            }

            let visitor = GeneratorParseVisitor::new(
                self.generator_parsers.clone(),
                Arc::clone(&custom_generators),
                effect.generator.clone(),
                vec![],
                vec!["effects".into(), key.clone(), "generator".into()],
            );

            let generator_builder = match visitor.parse() {
                Ok(generator_builder) => generator_builder,
                Err(e) => {
                    errors.extend(e);
                    continue;
                }
            };

            simulation_builder = simulation_builder.effect(key, |mut effect_builder| {
                effect_builder = effect_builder.generator(generator_builder);
                if let Some(prototype) = &effect.prototype {
                    effect_builder = effect_builder.prototype_key(prototype.clone());
                }

                if let Some(start) = &effect.start {
                    effect_builder = effect_builder.start(start.as_str());
                }

                if let Some(end) = &effect.end {
                    effect_builder = effect_builder.end(end.as_str());
                }

                if let Some(limit) = effect.limit {
                    effect_builder = effect_builder.limit(limit.get());
                }

                if let Some(channel) = &effect.channel {
                    effect_builder = effect_builder.channel(channel.clone());
                }

                if let Some(trigger_union) = &effect.trigger {
                    let trigger = match trigger_union {
                        spec::TriggerUnion::Shorthand(rate) => {
                            spec::Trigger::Clock { rate: rate.clone() }
                        }
                        spec::TriggerUnion::Full(trigger) => trigger.clone(),
                    };

                    effect_builder = match trigger {
                        spec::Trigger::Clock { rate } => effect_builder.trigger_expression(rate),
                        spec::Trigger::Effect { key } => effect_builder.trigger_effect(key),
                    };
                }

                effect_builder
            });
        }

        errors.extend(self.check_output_references(spec));

        if !errors.is_empty() {
            Err(errors.into())
        } else {
            Ok(simulation_builder)
        }
    }

    /// Parses the spec's channels, and checks the channels its effects and prototypes name.
    pub fn parse_proxy(&self, spec: &Spec) -> Result<ProxyBuilder, ParseErrors> {
        let mut errors = vec![];
        let mut proxy_builder = Proxy::builder();

        for (name, prototype) in &spec.prototypes {
            if let Some(channel_key) = &prototype.channel
                && !spec.channels.contains_key(channel_key)
            {
                errors.push(
                    ParseError::new(ParseErrorKind::UnknownChannel(channel_key.clone())).at([
                        "prototypes",
                        name.as_str(),
                        "channel",
                    ]),
                );
            }
        }

        for (effect_key, effect) in &spec.effects {
            if let Some(channel_key) = &effect.channel
                && !spec.channels.contains_key(channel_key)
            {
                errors.push(
                    ParseError::new(ParseErrorKind::UnknownChannel(channel_key.clone())).at([
                        "effects",
                        effect_key.as_str(),
                        "channel",
                    ]),
                );
            }
        }

        let formats = ChannelParseContext::new(&self.format_parsers, spec);
        let used = used_channels(spec);

        for (key, channel) in &spec.channels {
            if let Some(channel_setup) = &channel.setup {
                match setup::parse(channel_setup) {
                    Ok(parsed) if used.contains(key.as_str()) => {
                        proxy_builder = proxy_builder.setup(key.clone(), parsed);
                    }
                    Ok(_) => {}
                    Err(e) => errors.extend(
                        e.into_iter()
                            .map(|e| e.prefixed(&["channels", key, "setup"])),
                    ),
                }
            }
            if channel.fields.contains_key("target") {
                errors.push(
                    ParseError::invalid(
                        "channels no longer take a target; set `type` (and e.g. `command`) \
                              directly on the channel",
                    )
                    .at(["channels", key.as_str(), "target"]),
                );
            } else {
                match self.parse_channel(channel, &formats) {
                    Ok(channel_builder) => {
                        proxy_builder = proxy_builder.channel(key.clone(), channel_builder);
                    }
                    Err(e) => errors.extend(e.into_iter().map(|e| e.prefixed(&["channels", key]))),
                }
            }
        }

        if !errors.is_empty() {
            Err(errors.into())
        } else {
            Ok(proxy_builder)
        }
    }

    /// Parses the spec's signals into an audit builder.
    pub fn parse_audit(&self, spec: &Spec) -> Result<AuditBuilder, ParseErrors> {
        let mut errors = vec![];
        let mut audit_builder = Audit::builder();

        for (key, signal) in &spec.signals {
            match self.parse_signal(signal, spec) {
                Ok(built) => {
                    audit_builder = audit_builder.signal(key.clone(), built);
                }
                Err(e) => errors.extend(e.prefixed(&["signals", key])),
            }
        }

        if !errors.is_empty() {
            Err(errors.into())
        } else {
            Ok(audit_builder)
        }
    }

    fn parse_signal(
        &self,
        signal: &spec::Signal,
        spec: &Spec,
    ) -> Result<Box<dyn SignalBuilder>, ParseErrors> {
        let matching: Vec<_> = self
            .signal_parsers
            .iter()
            .filter(|p| signal.kind.as_deref() == Some(p.key()))
            .collect();

        match matching.as_slice() {
            [parser] => parser.parse(signal, &SignalParseContext::new(spec)),
            [] => Err(ParseError::new(ParseErrorKind::UnknownType {
                kind: "signal",
                found: signal.kind.clone(),
            })
            .at(["type"])
            .into()),
            _ => Err(ParseError::new(ParseErrorKind::AmbiguousType {
                kind: "signal",
                count: matching.len(),
            })
            .at(["type"])
            .into()),
        }
    }

    /// Errors for each `reference` with `output` whose effect has no channel, or one that never
    /// ties outputs to inputs. Unknown effects and channels are left to other checks.
    fn check_output_references(&self, spec: &Spec) -> Vec<ParseError> {
        let mut found = vec![];
        for (key, effect) in &spec.effects {
            if let Ok(generator) = serde_json::to_value(&effect.generator) {
                let path = vec!["effects".into(), key.clone(), "generator".into()];
                collect_output_references(&generator, path, &mut found);
            }
        }
        for (name, custom) in &spec.generators {
            if let Ok(generator) = serde_json::to_value(&custom.generator) {
                let path = vec!["generators".into(), name.clone(), "generator".into()];
                collect_output_references(&generator, path, &mut found);
            }
        }

        let formats = ChannelParseContext::new(&self.format_parsers, spec);
        let mut errors = vec![];
        for (mut path, target) in found {
            let Some(effect) = spec.effects.get(&target) else {
                continue;
            };
            let channel_key = effect.channel.as_ref().or_else(|| {
                effect
                    .prototype
                    .as_ref()
                    .and_then(|name| spec.prototypes.get(name))
                    .and_then(|prototype| prototype.channel.as_ref())
            });
            let message = match channel_key {
                None => {
                    format!("effect \"{target}\" has no channel, so it has no outputs to sample")
                }
                Some(channel_key) => {
                    let Some(channel) = spec.channels.get(channel_key) else {
                        continue;
                    };
                    match self.parse_channel(channel, &formats) {
                        Ok(builder) if !builder.answers_inputs() => format!(
                            "effect \"{target}\" sends to channel \"{channel_key}\", which never \
                             ties outputs to inputs, so it has no outputs to sample"
                        ),
                        _ => continue,
                    }
                }
            };
            path.push("output".into());
            errors.push(ParseError::invalid(message).at(path));
        }
        errors
    }

    fn parse_channel(
        &self,
        channel: &spec::Channel,
        formats: &ChannelParseContext,
    ) -> Result<Box<dyn ChannelBuilder>, ParseErrors> {
        let matching: Vec<_> = self
            .channel_parsers
            .iter()
            .filter(|p| channel.kind.as_deref() == Some(p.key()))
            .collect();

        match matching.as_slice() {
            [parser] => parser.parse(channel, formats),
            [] => Err(ParseError::new(ParseErrorKind::UnknownType {
                kind: "channel",
                found: channel.kind.clone(),
            })
            .at(["type"])
            .into()),
            _ => Err(ParseError::new(ParseErrorKind::AmbiguousType {
                kind: "channel",
                count: matching.len(),
            })
            .at(["type"])
            .into()),
        }
    }
}

/// The channels some effect sends to: its own `channel`, else its prototype's.
fn used_channels(spec: &Spec) -> HashSet<&str> {
    spec.effects
        .values()
        .filter_map(|effect| {
            effect.channel.as_deref().or_else(|| {
                effect
                    .prototype
                    .as_ref()
                    .and_then(|name| spec.prototypes.get(name))
                    .and_then(|prototype| prototype.channel.as_deref())
            })
        })
        .collect()
}

/// Adds the spec path and target effect of each `reference` with `output` in `value`, which sits at
/// `path`.
fn collect_output_references(
    value: &Value,
    path: Vec<String>,
    found: &mut Vec<(Vec<String>, String)>,
) {
    match value {
        Value::Object(map) => {
            if map.get("type").and_then(Value::as_str) == Some("reference")
                && map.contains_key("output")
                && let Some(effect) = map.get("effect").and_then(Value::as_str)
            {
                found.push((path.clone(), effect.to_string()));
            }
            for (key, value) in map {
                let mut path = path.clone();
                path.push(key.clone());
                collect_output_references(value, path, found);
            }
        }
        Value::Array(items) => {
            for (index, value) in items.iter().enumerate() {
                let mut path = path.clone();
                path.push(index.to_string());
                collect_output_references(value, path, found);
            }
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn proxy_errors(channels: serde_json::Value) -> ParseErrors {
        let spec =
            spec::from_value(serde_json::json!({ "effects": {}, "channels": channels })).unwrap();
        match Dialect::primitive().parse_proxy(&spec) {
            Ok(_) => panic!("expected parse errors"),
            Err(errors) => errors,
        }
    }

    fn paths(errors: &[ParseError]) -> Vec<String> {
        errors.iter().map(|e| e.path().join(".")).collect()
    }

    #[test]
    fn format_errors_name_the_channel() {
        let channel = serde_json::json!({ "type": "stream", "command": "cat" });
        for format in [
            serde_json::json!({ "type": "template" }),
            serde_json::json!({ "type": "template", "template": 1 }),
            serde_json::json!({ "type": "template", "template": "{{#if}}" }),
            serde_json::json!({ "type": "nope" }),
        ] {
            let mut channel = channel.clone();
            channel["format"] = format;
            let errors = proxy_errors(serde_json::json!({ "logger": channel }));
            assert_eq!(paths(&errors).len(), 1);
            assert!(
                paths(&errors)[0].starts_with("channels.logger.format"),
                "{:?}",
                paths(&errors)
            );
        }
    }

    #[test]
    fn exec_command_is_rejected_with_a_pointer_to_format() {
        let errors = proxy_errors(serde_json::json!({
            "logger": { "type": "exec", "command": "echo hi" }
        }));
        assert_eq!(paths(&errors), vec!["channels.logger.command"]);
        assert!(errors[0].to_string().contains("format"));
    }

    #[test]
    fn nested_target_is_rejected_with_a_pointer_to_the_flat_form() {
        let errors = proxy_errors(serde_json::json!({
            "logger": { "target": { "type": "stream", "command": "cat" } }
        }));
        assert_eq!(paths(&errors), vec!["channels.logger.target"]);
        assert!(errors[0].to_string().contains("type"));
    }

    #[test]
    fn unknown_channel_type_names_the_type_field() {
        let errors = proxy_errors(serde_json::json!({ "logger": { "type": "nope" } }));
        assert_eq!(
            errors.to_string(),
            "failed to parse `channels.logger.type`: `unknown channel type \"nope\"`"
        );
    }

    #[test]
    fn unknown_format_type_names_the_type_field() {
        let errors = proxy_errors(serde_json::json!({
            "logger": { "type": "stdout", "format": { "type": "nope" } }
        }));
        assert_eq!(
            errors.to_string(),
            "failed to parse `channels.logger.format.type`: `unknown format type \"nope\"`"
        );
    }

    fn audit_errors(signals: serde_json::Value) -> ParseErrors {
        let spec =
            spec::from_value(serde_json::json!({ "effects": {}, "signals": signals })).unwrap();
        match Dialect::primitive().parse_audit(&spec) {
            Ok(_) => panic!("expected parse errors"),
            Err(errors) => errors,
        }
    }

    #[test]
    fn unknown_signal_type_names_the_type_field() {
        let errors = audit_errors(serde_json::json!({ "s": { "type": "nope" } }));
        assert_eq!(
            errors.to_string(),
            "failed to parse `signals.s.type`: `unknown signal type \"nope\"`"
        );
    }

    #[test]
    fn missing_signal_type_names_the_type_field() {
        let errors = audit_errors(serde_json::json!({ "s": { "query": "select 1" } }));
        assert_eq!(
            errors.to_string(),
            "failed to parse `signals.s.type`: `missing signal type`"
        );
    }

    #[test]
    fn sql_signal_errors_name_the_signal() {
        let errors = audit_errors(serde_json::json!({ "s": { "type": "sql" } }));
        assert_eq!(paths(&errors), vec!["signals.s.query"]);
    }

    fn first_values(seed: Option<u64>) -> Vec<serde_json::Value> {
        let mut value = serde_json::json!({
            "start": "2024-01-01",
            "end": "2024-02-01",
            "effects": {
                "n": {
                    "trigger": "hz(1, day)",
                    "generator": { "type": "number", "minimum": 0, "maximum": 1000000 }
                }
            }
        });
        if let Some(seed) = seed {
            value["seed"] = serde_json::json!(seed);
        }
        Dialect::primitive()
            .parse_simulation(&spec::from_value(value).unwrap())
            .unwrap()
            .standalone()
            .unwrap()
            .filter_map(|step| step.unwrap().into_input())
            .map(|input| input.data)
            .take(5)
            .collect()
    }

    #[test]
    fn spec_seed_is_applied_to_the_simulation() {
        assert_eq!(first_values(Some(42)), first_values(Some(42)));
        assert_ne!(first_values(Some(42)), first_values(Some(1)));
    }

    #[test]
    fn missing_spec_seed_defaults_to_one() {
        assert_eq!(first_values(None), first_values(Some(1)));
    }

    fn first_key(key: Option<&str>) -> crate::EffectKey {
        let mut value = serde_json::json!({
            "start": "2024-01-01",
            "end": "2024-02-01",
            "effects": {
                "user.post": { "trigger": "hz(1, day)", "generator": { "type": "constant", "value": 1 } }
            }
        });
        if let Some(key) = key {
            value["key"] = serde_json::json!(key);
        }
        Dialect::primitive()
            .parse_simulation(&spec::from_value(value).unwrap())
            .unwrap()
            .standalone()
            .unwrap()
            .find_map(|step| step.unwrap().into_input())
            .unwrap()
            .key
    }

    #[test]
    fn spec_key_is_the_namespace_of_every_input() {
        let key = first_key(Some("shop"));
        assert_eq!(key.namespace.as_deref(), Some("shop"));
        assert_eq!(key.resource.as_deref(), Some("user"));
        assert_eq!(key.action, "post");
        assert_eq!(key.to_string(), "shop/user.post");
    }

    #[test]
    fn without_a_spec_key_inputs_have_no_namespace() {
        assert_eq!(first_key(None).to_string(), "user.post");
    }
}
