use crate::error::{BuildErrors, ParseErrors};
use serde_json::Value;
use std::collections::HashMap;

use crate::effect::Input;
use crate::proxy::format::{
    Format, FormatBuildContext, FormatBuilder, FormatContext, FormatParseContext, FormatParser,
};
use crate::{FormatError, spec};

#[derive(Debug)]
pub(crate) struct SqlFormat {
    effect_tables: HashMap<String, String>,
}

impl SqlFormat {
    pub(crate) fn parser() -> SqlFormatParser {
        SqlFormatParser {}
    }

    pub(crate) fn builder() -> SqlFormatBuilder {
        SqlFormatBuilder {
            effect_tables: HashMap::new(),
        }
    }
}

/// Builds the `sql` format, which renders each input as an `INSERT` into its effect's table.
#[derive(Debug)]
pub struct SqlFormatBuilder {
    effect_tables: HashMap<String, String>,
}

impl SqlFormatBuilder {
    /// Inserts the inputs of `effect_key` into `table` instead of a table named after the effect.
    pub fn effect_table(mut self, effect_key: impl Into<String>, table: impl Into<String>) -> Self {
        self.effect_tables.insert(effect_key.into(), table.into());
        self
    }
}

impl FormatBuilder for SqlFormatBuilder {
    fn build(
        self: Box<Self>,
        _context: FormatBuildContext,
    ) -> Result<Box<dyn Format>, BuildErrors> {
        Ok(Box::new(SqlFormat {
            effect_tables: self.effect_tables,
        }))
    }
}

impl Format for SqlFormat {
    fn format(&self, event: &Input, _context: &FormatContext) -> Result<String, FormatError> {
        let table = self
            .effect_tables
            .get(&event.effect)
            .map(String::as_str)
            .unwrap_or(&event.effect);

        Ok(match &event.data {
            Value::Null => {
                format!("INSERT INTO {table} VALUES (null);")
            }
            Value::Bool(b) => {
                format!("INSERT INTO {table} VALUES ({b:?});")
            }
            Value::Number(n) => {
                format!("INSERT INTO {table} VALUES ({n});")
            }
            Value::String(s) => {
                format!("INSERT INTO {table} VALUES ({s});")
            }
            Value::Array(a) => {
                let json_array = serde_json::to_string(a).unwrap();
                format!("INSERT INTO {table} VALUES ('{json_array}');")
            }
            Value::Object(map) => {
                let columns = map
                    .keys()
                    .map(|k| format!("\"{k}\""))
                    .collect::<Vec<_>>()
                    .join(", ");

                let values = map
                    .values()
                    .map(|v| match v {
                        Value::Null => "null".to_string(),
                        Value::String(s) => format!("'{}'", s.replace('\'', "''")),
                        Value::Array(a) => {
                            let json_array = serde_json::to_string(a).unwrap();
                            format!("'{}'", json_array.replace('\'', "''"))
                        }
                        Value::Object(o) => {
                            let json_object = serde_json::to_string(o).unwrap();
                            format!("'{}'", json_object.replace('\'', "''"))
                        }
                        other => other.to_string(),
                    })
                    .collect::<Vec<_>>()
                    .join(", ");

                format!("INSERT INTO {table} ({columns}) VALUES ({values});")
            }
        })
    }
}

pub(crate) struct SqlFormatParser;

impl FormatParser for SqlFormatParser {
    fn key(&self) -> &str {
        "sql"
    }

    fn parse(
        &self,
        _format: &spec::Format,
        context: &FormatParseContext,
    ) -> Result<Box<dyn FormatBuilder>, ParseErrors> {
        let effect_tables = context
            .spec()
            .effects
            .iter()
            .filter_map(|(key, effect)| {
                let table = effect.metadata.as_ref()?.get("table")?.as_str()?;
                Some((key.clone(), table.to_string()))
            })
            .collect();

        Ok(Box::new(SqlFormatBuilder { effect_tables }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use jiff::Timestamp;
    use serde_json::json;

    fn event(data: Value) -> Input {
        Input {
            channel: None,
            references: vec![],
            triggered_by: None,
            id: 1,
            effect: "user".to_string(),
            key: crate::EffectKey::parse("user"),
            timestamp: Timestamp::now(),
            data,
            metadata: vec![],
        }
    }

    #[test]
    fn defaults_table_to_effect_key() {
        let format = SqlFormat {
            effect_tables: HashMap::new(),
        };
        let event = event(json!({ "id": 1, "name": "alice" }));
        let sql = format.format(&event, &FormatContext::new()).unwrap();
        assert!(
            sql.starts_with("INSERT INTO user ("),
            "expected INSERT INTO user, got: {sql}"
        );
        assert!(sql.contains("\"id\""));
        assert!(sql.contains("\"name\""));
    }

    #[test]
    fn table_can_be_overridden_by_metadata() {
        let format = SqlFormat {
            effect_tables: HashMap::from([("user".to_string(), "accounts".to_string())]),
        };
        let event = event(json!({ "id": 1 }));
        let sql = format.format(&event, &FormatContext::new()).unwrap();
        assert!(
            sql.starts_with("INSERT INTO accounts ("),
            "expected INSERT INTO accounts, got: {sql}"
        );
    }

    #[test]
    fn builder_defaults_table_to_effect_key() {
        let format = Box::new(SqlFormat::builder())
            .build(FormatBuildContext::new("db"))
            .unwrap();
        let event = event(json!({ "id": 1 }));
        let sql = format.format(&event, &FormatContext::new()).unwrap();
        assert!(
            sql.starts_with("INSERT INTO user ("),
            "expected INSERT INTO user, got: {sql}"
        );
    }

    #[test]
    fn builder_effect_table_overrides_the_effect_key() {
        let format = Box::new(SqlFormat::builder().effect_table("user", "accounts"))
            .build(FormatBuildContext::new("db"))
            .unwrap();
        let event = event(json!({ "id": 1 }));
        let sql = format.format(&event, &FormatContext::new()).unwrap();
        assert!(
            sql.starts_with("INSERT INTO accounts ("),
            "expected INSERT INTO accounts, got: {sql}"
        );
    }
}
