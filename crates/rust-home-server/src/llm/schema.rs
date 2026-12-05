use serde_json::{Map, Value, json};

use super::{LlmError, ProviderId, Usage};

const MAX_SCHEMA_NAME_LEN: usize = 64;

/// JSON Schema specification for structured output (`CompletionRequest::response_schema` or
/// `LlmClient::complete_json`).
#[derive(Debug, Clone, PartialEq)]
pub struct JsonSchema {
    pub name: String,
    pub description: Option<String>,
    pub schema: Value,
    pub strict: bool,
}

impl JsonSchema {
    pub fn new(name: impl Into<String>, schema: Value) -> Self {
        Self {
            name: name.into(),
            description: None,
            schema,
            strict: true,
        }
    }

    pub fn with_description(mut self, description: impl Into<String>) -> Self {
        self.description = Some(description.into());
        self
    }

    pub fn with_strict(mut self, strict: bool) -> Self {
        self.strict = strict;
        self
    }

    pub(crate) fn validate(&self) -> Result<(), LlmError> {
        if self.name.is_empty() || self.name.len() > MAX_SCHEMA_NAME_LEN {
            return Err(LlmError::InvalidRequest(format!(
                "schema.name must be 1..={MAX_SCHEMA_NAME_LEN} ASCII characters matching [A-Za-z0-9_-]"
            )));
        }
        if !self
            .name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
        {
            return Err(LlmError::InvalidRequest(format!(
                "schema.name '{}' must contain only ASCII letters, digits, '_' or '-'",
                self.name
            )));
        }
        if !self.schema.is_object() {
            return Err(LlmError::InvalidRequest(
                "schema.schema must be a JSON object".into(),
            ));
        }
        if let Some(desc) = &self.description
            && desc.trim().is_empty()
        {
            return Err(LlmError::InvalidRequest(
                "schema.description must not be blank when set".into(),
            ));
        }
        Ok(())
    }

    pub(crate) fn to_response_format(&self) -> Value {
        let mut inner = Map::new();
        inner.insert("name".into(), Value::String(self.name.clone()));
        if let Some(description) = &self.description {
            inner.insert("description".into(), Value::String(description.clone()));
        }
        inner.insert("strict".into(), Value::Bool(self.strict));
        inner.insert("schema".into(), self.schema.clone());
        json!({
            "type": "json_schema",
            "json_schema": Value::Object(inner),
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StructuredCompletion<T> {
    pub provider: ProviderId,
    pub model: String,
    pub value: T,
    pub raw_text: String,
    pub usage: Option<Usage>,
}
