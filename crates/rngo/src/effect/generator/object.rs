use super::{
    Generator, GeneratorBuildVisitor, GeneratorBuilder, GeneratorContext, GeneratorResult,
};
use crate::effect::generator::{
    GeneratorEdge, GeneratorEdgeKind, GeneratorMetadata, GeneratorParseVisitor, GeneratorParser,
    InputReference,
};
use crate::error::{BuildErrors, ParseErrors};
use crate::spec;
use indexmap::IndexMap;
use serde_json::Map;

#[derive(Debug)]
pub(crate) struct Object {
    properties: IndexMap<String, Box<dyn Generator>>,
}

impl Object {
    pub(crate) fn builder() -> ObjectBuilder {
        ObjectBuilder {
            property_builders: IndexMap::new(),
        }
    }

    pub(crate) fn parser() -> ObjectParser {
        ObjectParser {}
    }
}

impl Generator for Object {
    fn next(&mut self, context: &GeneratorContext) -> GeneratorResult {
        let mut map = Map::new();
        let mut complete = true;
        let mut metadata: Vec<GeneratorMetadata> = Vec::new();
        let mut references: Vec<InputReference> = Vec::new();

        for (key, generator) in &mut self.properties {
            let result = generator.next(context);

            if let Some(value) = result.value {
                map.insert(key.clone(), value);
            } else {
                complete = false;
            }

            for mut result_metadata in result.metadata {
                result_metadata.prefix_attribute(key.clone().into());
                metadata.push(result_metadata)
            }

            references.extend(result.references);
        }

        let value = if complete { Some(map.into()) } else { None };

        GeneratorResult {
            value,
            metadata,
            references,
        }
    }
}

#[derive(Debug)]
pub struct ObjectBuilder {
    property_builders: IndexMap<String, Box<dyn GeneratorBuilder>>,
}

impl ObjectBuilder {
    pub fn property(
        mut self,
        key: impl Into<String>,
        builder: impl GeneratorBuilder + 'static,
    ) -> Self {
        self.property_builders.insert(key.into(), Box::new(builder));
        self
    }
}

impl GeneratorBuilder for ObjectBuilder {
    fn build(
        self: Box<Self>,
        visitor: GeneratorBuildVisitor,
    ) -> Result<Box<dyn Generator>, BuildErrors> {
        let mut errors = vec![];
        let mut properties = IndexMap::new();

        for (key, builder) in self.property_builders {
            let property_visitor =
                visitor.follow_edge(GeneratorEdge::new(GeneratorEdgeKind::Property, key.clone()));
            match builder.build(property_visitor) {
                Ok(generator) => {
                    properties.insert(key, generator);
                }
                Err(e) => errors.extend(e),
            }
        }

        if errors.is_empty() {
            Ok(Box::new(Object { properties }))
        } else {
            Err(errors.into())
        }
    }
}

pub(crate) struct ObjectParser {}

impl GeneratorParser for ObjectParser {
    fn key(&self) -> &str {
        "object"
    }

    fn parse(
        &self,
        visitor: GeneratorParseVisitor,
    ) -> Result<Box<dyn GeneratorBuilder>, ParseErrors> {
        if let Some(input) = visitor.spec().fields.get("properties") {
            serde_json::from_value::<IndexMap<String, spec::Generator>>(input.clone())
                .map_err(|err| {
                    ParseErrors::from(
                        visitor
                            .field_error("properties", format!("properties parsing failed: {err}")),
                    )
                })
                .and_then(|properties| {
                    let mut errors = vec![];
                    let mut builder = Object::builder();

                    for (key, generator) in properties.into_iter() {
                        match visitor.parse_input_generator(
                            vec!["properties".into(), key.clone()],
                            generator,
                        ) {
                            Ok(stream) => {
                                builder = builder.property(&key, stream);
                            }
                            Err(e) => errors.extend(e),
                        };
                    }

                    if errors.is_empty() {
                        Ok(Box::new(builder) as Box<dyn GeneratorBuilder>)
                    } else {
                        Err(errors.into())
                    }
                })
        } else {
            Err(visitor.field_error("properties", "not specified").into())
        }
    }
}
