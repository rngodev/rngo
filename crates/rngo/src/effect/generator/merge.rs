use super::{
    Generator, GeneratorBuildVisitor, GeneratorBuilder, GeneratorContext, GeneratorResult,
};
use crate::effect::generator::{
    GeneratorEdge, GeneratorEdgeKind, GeneratorMetadata, GeneratorParseVisitor, GeneratorParser,
};
use crate::error::{BuildErrors, ParseErrors};
use crate::spec;
use serde_json::{Map, Value};

/// Combines the objects its generators produce into one; a later generator's field replaces an
/// earlier one's.
#[derive(Debug)]
pub(crate) struct Merge {
    generators: Vec<Box<dyn Generator>>,
}

impl Merge {
    pub(crate) fn builder() -> MergeBuilder {
        MergeBuilder {
            generator_builders: vec![],
        }
    }

    pub(crate) fn parser() -> MergeParser {
        MergeParser {}
    }
}

impl Generator for Merge {
    fn next(&mut self, context: &GeneratorContext) -> GeneratorResult {
        let mut map = Map::new();
        let mut complete = true;
        let mut metadata = vec![];
        let mut references = vec![];

        // Every generator runs each time, even after one skips, so each keeps drawing in step.
        for (i, generator) in self.generators.iter_mut().enumerate() {
            let result = generator.next(context);
            metadata.extend(result.metadata);
            references.extend(result.references);

            match result.value {
                Some(Value::Object(fields)) => map.extend(fields),
                Some(other) => {
                    complete = false;
                    metadata.push(GeneratorMetadata::new("error").data(serde_json::json!({
                        "message": format!(
                            "merge expected an object from generators[{i}], got {}",
                            kind_of(&other)
                        )
                    })));
                }
                None => complete = false,
            }
        }

        GeneratorResult {
            value: complete.then(|| map.into()),
            metadata,
            references,
        }
    }
}

fn kind_of(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "a boolean",
        Value::Number(_) => "a number",
        Value::String(_) => "a string",
        Value::Array(_) => "an array",
        Value::Object(_) => "an object",
    }
}

/// Builds a [`merge`](crate::build::merge) generator from the generators added with
/// [`generator`](MergeBuilder::generator), in order; it needs at least one.
#[derive(Debug)]
pub struct MergeBuilder {
    generator_builders: Vec<Box<dyn GeneratorBuilder>>,
}

impl MergeBuilder {
    /// Adds a generator whose object is merged over the ones added before it.
    pub fn generator(mut self, builder: impl GeneratorBuilder + 'static) -> Self {
        self.generator_builders.push(Box::new(builder));
        self
    }
}

impl GeneratorBuilder for MergeBuilder {
    fn build(
        self: Box<Self>,
        visitor: GeneratorBuildVisitor,
    ) -> Result<Box<dyn Generator>, BuildErrors> {
        if self.generator_builders.is_empty() {
            return Err(visitor.error("generators must not be empty").into());
        }

        let mut errors = vec![];
        let mut generators = vec![];

        for (i, builder) in self.generator_builders.into_iter().enumerate() {
            let child_visitor = visitor.follow_edge(GeneratorEdge::new(
                GeneratorEdgeKind::Generator,
                i.to_string(),
            ));
            match builder.build(child_visitor) {
                Ok(generator) => generators.push(generator),
                Err(e) => errors.extend(e),
            }
        }

        if errors.is_empty() {
            Ok(Box::new(Merge { generators }))
        } else {
            Err(errors.into())
        }
    }
}

pub(crate) struct MergeParser {}

impl GeneratorParser for MergeParser {
    fn key(&self) -> &str {
        "merge"
    }

    fn parse(
        &self,
        visitor: GeneratorParseVisitor,
    ) -> Result<Box<dyn GeneratorBuilder>, ParseErrors> {
        let Some(generators_value) = visitor.spec().fields.get("generators").cloned() else {
            return Err(visitor.error("generators must be specified").into());
        };

        let generator_specs: Vec<spec::Generator> = serde_json::from_value(generators_value)
            .map_err(|e| {
                vec![visitor.field_error(
                    "generators",
                    format!("generators must be a list of generators: {e}"),
                )]
            })?;

        if generator_specs.is_empty() {
            return Err(visitor
                .field_error("generators", "generators must not be empty")
                .into());
        }

        let mut errors = vec![];
        let mut builder = Merge::builder();

        for (i, generator_spec) in generator_specs.into_iter().enumerate() {
            let path = vec!["generators".into(), i.to_string()];
            match visitor.parse_input_generator(path, generator_spec) {
                Ok(generator_builder) => builder.generator_builders.push(generator_builder),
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
