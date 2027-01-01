use super::{
    Generator, GeneratorBuildVisitor, GeneratorBuilder, GeneratorContext, GeneratorResult,
};
use crate::effect::Input;
use crate::effect::generator::{
    GeneratorMetadata, GeneratorParseVisitor, GeneratorParser, InputReference,
};
use crate::error::{BuildErrors, ParseErrors};
use crate::log::{InputFilter, LogReader};
use crate::{Level, ParseError, Rng};
use serde_json::{Value, json};
use std::sync::Arc;

/// How a reference picks among an effect's inputs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Cursor {
    /// Any input, possibly one sampled before.
    Random,
    /// An input this reference hasn't sampled yet.
    Unique,
}

/// Which of a sampled input's outputs a reference with `output` returns.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum OutputSelect {
    First,
    #[default]
    Last,
    /// Every output, in the order they were logged.
    All,
}

/// How a reference with `output` reads each output's text.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum OutputParse {
    /// As a string.
    #[default]
    Text,
    /// As JSON; an output that isn't valid JSON is passed over.
    Json,
}

impl OutputParse {
    /// The spec's name for it, e.g. `json`.
    pub fn as_str(&self) -> &'static str {
        match self {
            OutputParse::Text => "text",
            OutputParse::Json => "json",
        }
    }

    /// Reads an output's text as a value.
    pub(crate) fn read(&self, data: &str) -> Result<Value, serde_json::Error> {
        match self {
            OutputParse::Text => Ok(Value::String(data.to_string())),
            OutputParse::Json => serde_json::from_str(data),
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct OutputOptions {
    select: OutputSelect,
    parse: OutputParse,
}

#[derive(Debug)]
pub(crate) struct Reference {
    log_reader: Arc<dyn LogReader>,
    key: String,
    path: String,
    unique_cursor: Option<String>,
    output: Option<OutputOptions>,
    rng: Rng,
}

impl Reference {
    pub(crate) fn builder() -> ReferenceBuilder {
        ReferenceBuilder {
            effect: None,
            cursor: Cursor::Random,
            output: None,
        }
    }

    pub(crate) fn parser() -> ReferenceParser {
        ReferenceParser {}
    }
}

impl Reference {
    fn sample(&mut self) -> Option<Arc<Input>> {
        let log = &self.log_reader;
        let rng = &mut self.rng;
        let mut filter = InputFilter::new();
        if let Some(output) = self.output {
            filter = filter.output(output.parse);
        }
        match self.unique_cursor.as_deref() {
            None => log.random_for_effect(&self.key, &filter, rng),
            Some(cursor) => log.unique_for_effect(&self.key, &filter, cursor, rng),
        }
    }

    /// `{ input, output }` for `input`, or `None` if it has no output `output` can read.
    fn with_output(&self, input: &Input, output: OutputOptions) -> Option<Value> {
        let mut outputs: Vec<Value> = self
            .log_reader
            .outputs_for_input(input.id)
            .iter()
            .filter(|o| o.level != Level::Error)
            .filter_map(|o| output.parse.read(&o.data).ok())
            .collect();
        let selected = match output.select {
            OutputSelect::First if !outputs.is_empty() => outputs.swap_remove(0),
            OutputSelect::Last => outputs.pop()?,
            OutputSelect::All if !outputs.is_empty() => Value::Array(outputs),
            _ => return None,
        };
        Some(json!({ "input": input.data, "output": selected }))
    }
}

impl Generator for Reference {
    fn next(&mut self, _context: &GeneratorContext) -> GeneratorResult {
        let value = self.sample().and_then(|input| {
            let value = match self.output {
                Some(output) => self.with_output(&input, output)?,
                None => input.data.clone(),
            };
            Some((value, input.id))
        });

        match value {
            Some((value, id)) => GeneratorResult::from(value)
                .references(vec![InputReference::new(self.path.clone(), id)]),
            None => GeneratorResult::skip().metadata(vec![GeneratorMetadata::new("skipped")]),
        }
    }
}

#[derive(Debug)]
pub struct ReferenceBuilder {
    effect: Option<String>,
    cursor: Cursor,
    output: Option<OutputOptions>,
}

impl ReferenceBuilder {
    pub fn effect(mut self, effect: impl Into<String>) -> Self {
        self.effect = Some(effect.into());
        self
    }

    pub fn cursor(mut self, cursor: Cursor) -> Self {
        self.cursor = cursor;
        self
    }

    /// Samples only inputs with an output `parse` can read, and returns `{ input, output }`:
    /// the input's data and its outputs as `select` picks them.
    pub fn output(mut self, select: OutputSelect, parse: OutputParse) -> Self {
        self.output = Some(OutputOptions { select, parse });
        self
    }
}

impl GeneratorBuilder for ReferenceBuilder {
    fn build(
        self: Box<Self>,
        visitor: GeneratorBuildVisitor,
    ) -> Result<Box<dyn Generator>, BuildErrors> {
        if let Some(key) = self.effect {
            if self.output.is_some() {
                visitor.reads_outputs_of(&key);
            }
            let unique_cursor = matches!(self.cursor, Cursor::Unique).then(|| visitor.path_id());

            Ok(Box::new(Reference {
                log_reader: visitor.log_reader.clone(),
                key,
                path: visitor.reference_path(),
                unique_cursor,
                output: self.output,
                rng: visitor.rng(),
            }))
        } else {
            Err(visitor.error("config was not set").into())
        }
    }
}

pub(crate) struct ReferenceParser {}

impl GeneratorParser for ReferenceParser {
    fn key(&self) -> &str {
        "reference"
    }

    fn parse(
        &self,
        visitor: GeneratorParseVisitor,
    ) -> Result<Box<dyn GeneratorBuilder>, ParseErrors> {
        let mut builder = Reference::builder();
        let mut errors = vec![];

        match visitor.spec().fields.get("effect").map(|v| v.as_str()) {
            Some(Some(effect)) => {
                builder = builder.effect(effect.to_string());
            }
            Some(_) => errors.push(visitor.error("effect must be a string")),
            None => errors.push(visitor.error("effect must be specified")),
        }

        if let Some(v) = visitor.spec().fields.get("cursor") {
            match v.as_str() {
                Some("random") => {
                    builder = builder.cursor(Cursor::Random);
                }
                Some("unique") => {
                    builder = builder.cursor(Cursor::Unique);
                }
                _ => errors.push(
                    visitor.field_error("cursor", "cursor must be either \"random\" or \"unique\""),
                ),
            }
        }

        if let Some(v) = visitor.spec().fields.get("output") {
            match parse_output(v, &visitor) {
                Ok((select, parse)) => builder = builder.output(select, parse),
                Err(e) => errors.extend(e),
            }
        }

        if errors.is_empty() {
            Ok(Box::new(builder))
        } else {
            Err(errors.into())
        }
    }
}

/// Parses a reference's `output` object into its `select` and `parse`.
fn parse_output(
    value: &Value,
    visitor: &GeneratorParseVisitor,
) -> Result<(OutputSelect, OutputParse), Vec<ParseError>> {
    let error = |field: &str, message: &str| {
        let mut path = visitor.source_path();
        path.push("output".into());
        if !field.is_empty() {
            path.push(field.into());
        }
        ParseError::invalid(message).at(path)
    };

    let Some(fields) = value.as_object() else {
        return Err(vec![error("", "output must be an object")]);
    };

    let mut errors = vec![];
    let mut select = OutputSelect::default();
    let mut parse = OutputParse::default();

    for (key, value) in fields {
        match (key.as_str(), value.as_str()) {
            ("select", Some("first")) => select = OutputSelect::First,
            ("select", Some("last")) => select = OutputSelect::Last,
            ("select", Some("all")) => select = OutputSelect::All,
            ("select", _) => errors.push(error(
                "select",
                "select must be \"first\", \"last\" or \"all\"",
            )),
            ("parse", Some("text")) => parse = OutputParse::Text,
            ("parse", Some("json")) => parse = OutputParse::Json,
            ("parse", _) => errors.push(error("parse", "parse must be \"json\" or \"text\"")),
            _ => errors.push(error(key, "unknown field; output takes select and parse")),
        }
    }

    if errors.is_empty() {
        Ok((select, parse))
    } else {
        Err(errors)
    }
}
