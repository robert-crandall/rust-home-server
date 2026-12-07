//! Outbound Chat Completions client supporting OpenAI and OpenRouter with
//! 4-tier overridable defaults (request -> provider config -> global env -> built-in).

pub mod config;
pub mod schema;
pub mod sse;
mod wire;

use std::collections::BTreeMap;
use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

pub use config::{
    ApiKey, DEFAULT_CONTEXT_WINDOW, DEFAULT_MAX_OUTPUT_TOKENS, DEFAULT_OPENAI_BASE_URL,
    DEFAULT_OPENAI_MODEL, DEFAULT_OPENROUTER_BASE_URL, DEFAULT_OPENROUTER_MODEL,
    DEFAULT_TIMEOUT_SECS, LlmConfig, LlmDefaults, ParamOverride, ProviderConfig, ProviderId,
    ReasoningEffort,
};
pub use schema::{JsonSchema, StructuredCompletion};
pub use sse::{CompletionStream, StreamEvent};

use config::{resolve_override, validate_temperature, validate_timeout};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

const TYPED_EXTRA_KEYS: &[&str] = &[
    "model",
    "messages",
    "max_tokens",
    "max_completion_tokens",
    "temperature",
];
const STREAM_EXTRA_KEYS: &[&str] = &["stream", "stream_options"];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    System,
    User,
    Assistant,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Message {
    pub role: Role,
    pub content: String,
}

impl Message {
    pub fn system(content: impl Into<String>) -> Self {
        Self {
            role: Role::System,
            content: content.into(),
        }
    }

    pub fn user(content: impl Into<String>) -> Self {
        Self {
            role: Role::User,
            content: content.into(),
        }
    }

    pub fn assistant(content: impl Into<String>) -> Self {
        Self {
            role: Role::Assistant,
            content: content.into(),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct CompletionRequest {
    pub provider: Option<ProviderId>,
    pub model: Option<String>,
    pub messages: Vec<Message>,
    pub max_output_tokens: Option<u32>,
    pub context_window: Option<u32>,
    pub temperature: ParamOverride<f64>,
    pub reasoning_effort: ParamOverride<ReasoningEffort>,
    pub timeout: Option<Duration>,
    pub response_schema: Option<JsonSchema>,
    pub extra_body: Map<String, Value>,
}

impl CompletionRequest {
    pub fn new(messages: Vec<Message>) -> Self {
        Self {
            messages,
            ..Self::default()
        }
    }

    pub fn provider(mut self, provider: ProviderId) -> Self {
        self.provider = Some(provider);
        self
    }

    pub fn model(mut self, model: impl Into<String>) -> Self {
        self.model = Some(model.into());
        self
    }

    pub fn max_output_tokens(mut self, tokens: u32) -> Self {
        self.max_output_tokens = Some(tokens);
        self
    }

    pub fn context_window(mut self, tokens: u32) -> Self {
        self.context_window = Some(tokens);
        self
    }

    pub fn temperature(mut self, temperature: f64) -> Self {
        self.temperature = ParamOverride::Set(temperature);
        self
    }

    pub fn without_temperature(mut self) -> Self {
        self.temperature = ParamOverride::Unset;
        self
    }

    pub fn reasoning_effort(mut self, effort: ReasoningEffort) -> Self {
        self.reasoning_effort = ParamOverride::Set(effort);
        self
    }

    pub fn without_reasoning_effort(mut self) -> Self {
        self.reasoning_effort = ParamOverride::Unset;
        self
    }

    pub fn timeout(mut self, timeout: Duration) -> Self {
        self.timeout = Some(timeout);
        self
    }

    pub fn response_schema(mut self, schema: JsonSchema) -> Self {
        self.response_schema = Some(schema);
        self
    }

    pub fn extra_param(mut self, key: impl Into<String>, value: Value) -> Self {
        self.extra_body.insert(key.into(), value);
        self
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct EffectiveParams {
    pub provider: ProviderId,
    pub model: String,
    pub max_output_tokens: u32,
    pub context_window: u32,
    pub temperature: Option<f64>,
    pub reasoning_effort: Option<ReasoningEffort>,
    pub timeout: Duration,
}

impl EffectiveParams {
    /// Tokens remaining in the configured context window after reserving `max_output_tokens`.
    pub fn available_input_tokens(&self) -> u32 {
        self.context_window.saturating_sub(self.max_output_tokens)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FinishReason {
    Stop,
    Length,
    ToolCalls,
    ContentFilter,
    Other(String),
}

impl FinishReason {
    pub(crate) fn from_wire(raw: &str) -> Self {
        match raw {
            "stop" => Self::Stop,
            "length" => Self::Length,
            "tool_calls" => Self::ToolCalls,
            "content_filter" => Self::ContentFilter,
            other => Self::Other(other.to_string()),
        }
    }

    pub fn as_str(&self) -> &str {
        match self {
            Self::Stop => "stop",
            Self::Length => "length",
            Self::ToolCalls => "tool_calls",
            Self::ContentFilter => "content_filter",
            Self::Other(other) => other.as_str(),
        }
    }
}

impl fmt::Display for FinishReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Usage {
    pub prompt_tokens: u32,
    pub completion_tokens: u32,
    pub total_tokens: u32,
    pub reasoning_tokens: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Completion {
    pub provider: ProviderId,
    pub model: String,
    pub text: String,
    pub finish_reason: FinishReason,
    pub usage: Option<Usage>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LlmError {
    InvalidConfig(String),
    InvalidRequest(String),
    Timeout {
        provider: ProviderId,
        timeout: Duration,
    },
    Transport {
        provider: ProviderId,
        message: String,
    },
    Http {
        provider: ProviderId,
        status: u16,
        retry_after: Option<Duration>,
        body: String,
    },
    Provider {
        provider: ProviderId,
        code: Option<u16>,
        message: String,
    },
    Refusal {
        provider: ProviderId,
        model: String,
        refusal: String,
    },
    ContentFilter {
        provider: ProviderId,
        model: String,
    },
    OutputBudgetExhausted {
        provider: ProviderId,
        model: String,
        max_output_tokens: u32,
        reasoning_tokens: Option<u32>,
    },
    EmptyResponse {
        provider: ProviderId,
        model: String,
        finish_reason: Option<FinishReason>,
        usage: Option<Usage>,
        detail: Option<String>,
    },
    IncompleteStructuredOutput {
        provider: ProviderId,
        model: String,
        finish_reason: Option<FinishReason>,
        max_output_tokens: u32,
        reasoning_tokens: Option<u32>,
    },
    InvalidStructuredOutput {
        provider: ProviderId,
        model: String,
        schema_name: String,
        message: String,
    },
    StreamIncomplete {
        provider: ProviderId,
    },
}

impl LlmError {
    pub fn is_retryable(&self) -> bool {
        match self {
            Self::Timeout { .. } | Self::Transport { .. } | Self::StreamIncomplete { .. } => true,
            Self::Http {
                provider,
                status,
                retry_after,
                ..
            } => {
                is_retryable_status(*status)
                    || (*provider == ProviderId::OpenRouter
                        && *status == 402
                        && retry_after.is_some())
            }
            Self::Provider {
                code: Some(status), ..
            } => is_retryable_status(*status),
            _ => false,
        }
    }
}

fn is_retryable_status(status: u16) -> bool {
    matches!(status, 408 | 429 | 500 | 502 | 503 | 504 | 529)
}

impl fmt::Display for LlmError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidConfig(msg) => write!(f, "invalid LLM configuration: {msg}"),
            Self::InvalidRequest(msg) => write!(f, "invalid LLM request: {msg}"),
            Self::Timeout { provider, timeout } => {
                write!(
                    f,
                    "LLM request to {provider} timed out after {}ms",
                    timeout.as_millis()
                )
            }
            Self::Transport { provider, message } => {
                write!(f, "LLM transport error ({provider}): {message}")
            }
            Self::Http {
                provider,
                status,
                retry_after,
                body,
            } => {
                write!(f, "LLM HTTP {status} from {provider}")?;
                if let Some(delay) = retry_after {
                    write!(f, " (retry-after {}s)", delay.as_secs())?;
                }
                if !body.is_empty() {
                    write!(f, ": {body}")?;
                }
                Ok(())
            }
            Self::Provider {
                provider, message, ..
            } => {
                write!(f, "LLM provider error ({provider}): {message}")
            }
            Self::Refusal {
                provider,
                model,
                refusal,
            } => {
                write!(f, "LLM refusal from {provider} ({model}): {refusal}")
            }
            Self::ContentFilter { provider, model } => {
                write!(
                    f,
                    "LLM response from {provider} ({model}) was blocked by content_filter"
                )
            }
            Self::OutputBudgetExhausted {
                provider,
                model,
                max_output_tokens,
                reasoning_tokens,
            } => match reasoning_tokens {
                Some(reasoning) if *reasoning > 0 => write!(
                    f,
                    "LLM output token budget exhausted on {provider} ({model}): finish_reason=length with empty text after {reasoning} reasoning tokens (max_output_tokens={max_output_tokens}); raise max_output_tokens or lower reasoning_effort"
                ),
                _ => write!(
                    f,
                    "LLM output token budget exhausted on {provider} ({model}): finish_reason=length with empty text (max_output_tokens={max_output_tokens}); raise max_output_tokens"
                ),
            },
            Self::EmptyResponse {
                provider,
                model,
                finish_reason,
                usage,
                detail,
            } => {
                write!(
                    f,
                    "LLM returned an empty response from {provider} ({model})"
                )?;
                let mut meta = Vec::new();
                if let Some(reason) = finish_reason {
                    meta.push(format!("finish_reason={reason}"));
                }
                if let Some(usage) = usage {
                    meta.push(format!(
                        "prompt_tokens={}, completion_tokens={}",
                        usage.prompt_tokens, usage.completion_tokens
                    ));
                    if let Some(reasoning) = usage.reasoning_tokens {
                        meta.push(format!("reasoning_tokens={reasoning}"));
                    }
                }
                if let Some(detail) = detail.as_deref().filter(|s| !s.is_empty()) {
                    meta.push(detail.to_string());
                }
                if !meta.is_empty() {
                    write!(f, " ({})", meta.join(", "))?;
                }
                Ok(())
            }
            Self::IncompleteStructuredOutput {
                provider,
                model,
                finish_reason,
                max_output_tokens,
                reasoning_tokens,
            } => {
                let reason = finish_reason
                    .as_ref()
                    .map_or("missing", FinishReason::as_str);
                match reasoning_tokens {
                    Some(reasoning)
                        if *reasoning > 0 && *finish_reason == Some(FinishReason::Length) =>
                    {
                        write!(
                            f,
                            "structured LLM response on {provider} ({model}) did not complete: finish_reason={reason} after {reasoning} reasoning tokens (max_output_tokens={max_output_tokens}); raise max_output_tokens or lower reasoning_effort"
                        )
                    }
                    _ => write!(
                        f,
                        "structured LLM response on {provider} ({model}) did not complete: finish_reason={reason} (max_output_tokens={max_output_tokens})"
                    ),
                }
            }
            Self::InvalidStructuredOutput {
                provider,
                model,
                schema_name,
                message,
            } => write!(
                f,
                "structured LLM response on {provider} ({model}, schema '{schema_name}') failed JSON decoding: {message}"
            ),
            Self::StreamIncomplete { provider } => {
                write!(
                    f,
                    "LLM stream from {provider} ended before the [DONE] sentinel"
                )
            }
        }
    }
}

impl std::error::Error for LlmError {}

struct ClientInner {
    config: LlmConfig,
    http: reqwest::Client,
}

/// Boxed future returned by [`Completer::complete`].
pub type CompletionFuture<'a> =
    Pin<Box<dyn Future<Output = Result<Completion, LlmError>> + Send + 'a>>;

/// Object-safe async completion seam implemented by [`LlmClient`].
///
/// Downstream apps can accept `Arc<dyn Completer>` to wrap `LlmClient` in
/// decorators (for example, prompt/response/latency logging) or substitute a
/// deterministic stub in tests and local demos without real API keys.
/// Requests with [`CompletionRequest::response_schema`] travel through this
/// single method.
pub trait Completer: Send + Sync {
    fn complete<'a>(&'a self, req: &'a CompletionRequest) -> CompletionFuture<'a>;
}

#[derive(Clone)]
pub struct LlmClient {
    inner: Arc<ClientInner>,
}

impl Completer for LlmClient {
    fn complete<'a>(&'a self, req: &'a CompletionRequest) -> CompletionFuture<'a> {
        Box::pin(LlmClient::complete(self, req))
    }
}

impl fmt::Debug for LlmClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LlmClient")
            .field("config", &self.inner.config)
            .finish()
    }
}

impl LlmClient {
    pub fn new(mut config: LlmConfig) -> Result<Self, LlmError> {
        config.normalize_and_validate()?;
        let http = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(CONNECT_TIMEOUT)
            .build()
            .map_err(|err| {
                LlmError::InvalidConfig(format!("failed to build HTTP client: {err}"))
            })?;

        Ok(Self {
            inner: Arc::new(ClientInner { config, http }),
        })
    }

    pub fn from_env() -> Result<Option<Self>, LlmError> {
        let Some(config) = LlmConfig::from_env()? else {
            return Ok(None);
        };
        Ok(Some(Self::new(config)?))
    }

    pub fn from_map(vars: &BTreeMap<String, String>) -> Result<Option<Self>, LlmError> {
        let Some(config) = LlmConfig::from_map(vars)? else {
            return Ok(None);
        };
        Ok(Some(Self::new(config)?))
    }

    pub fn config(&self) -> &LlmConfig {
        &self.inner.config
    }

    /// Resolves and validates all effective parameters for `req` without sending any network call.
    pub fn resolve(&self, req: &CompletionRequest) -> Result<EffectiveParams, LlmError> {
        let cfg = &self.inner.config;
        let provider = match req.provider.or(cfg.default_provider) {
            Some(id) => id,
            None if cfg.providers.len() == 1 => *cfg.providers.keys().next().unwrap(),
            None => {
                return Err(LlmError::InvalidRequest(
                    "multiple providers are configured; set request.provider or LLM_PROVIDER"
                        .into(),
                ));
            }
        };

        let provider_cfg = cfg.providers.get(&provider).ok_or_else(|| {
            LlmError::InvalidRequest(format!("provider '{provider}' is not configured"))
        })?;

        let model = req
            .model
            .as_deref()
            .or(provider_cfg.defaults.model.as_deref())
            .or(cfg.defaults.model.as_deref())
            .unwrap_or_else(|| provider.default_model())
            .trim()
            .to_string();
        if model.is_empty() {
            return Err(LlmError::InvalidRequest("model must not be blank".into()));
        }

        let max_output_tokens = req
            .max_output_tokens
            .or(provider_cfg.defaults.max_output_tokens)
            .or(cfg.defaults.max_output_tokens)
            .unwrap_or(DEFAULT_MAX_OUTPUT_TOKENS);
        if max_output_tokens == 0 {
            return Err(LlmError::InvalidRequest(
                "max_output_tokens must be greater than 0".into(),
            ));
        }

        let context_window = req
            .context_window
            .or(provider_cfg.defaults.context_window)
            .or(cfg.defaults.context_window)
            .unwrap_or(DEFAULT_CONTEXT_WINDOW);
        if context_window == 0 {
            return Err(LlmError::InvalidRequest(
                "context_window must be greater than 0".into(),
            ));
        }
        if max_output_tokens >= context_window {
            return Err(LlmError::InvalidRequest(format!(
                "max_output_tokens ({max_output_tokens}) must be smaller than context_window ({context_window}); raise context_window or lower max_output_tokens"
            )));
        }

        let temperature = resolve_override(&[
            req.temperature,
            provider_cfg.defaults.temperature,
            cfg.defaults.temperature,
        ]);
        if let Some(temp) = temperature {
            validate_temperature(temp).map_err(LlmError::InvalidRequest)?;
        }

        let reasoning_effort = resolve_override(&[
            req.reasoning_effort,
            provider_cfg.defaults.reasoning_effort,
            cfg.defaults.reasoning_effort,
        ]);

        let timeout = req
            .timeout
            .or(provider_cfg.defaults.timeout)
            .or(cfg.defaults.timeout)
            .unwrap_or_else(|| Duration::from_secs(DEFAULT_TIMEOUT_SECS));
        validate_timeout(timeout).map_err(LlmError::InvalidRequest)?;

        validate_messages(&req.messages)?;
        if let Some(schema) = &req.response_schema {
            schema.validate()?;
        }
        validate_extra_body(
            provider,
            reasoning_effort,
            req.response_schema.is_some(),
            &req.extra_body,
        )?;

        Ok(EffectiveParams {
            provider,
            model,
            max_output_tokens,
            context_window,
            temperature,
            reasoning_effort,
            timeout,
        })
    }

    pub async fn complete(&self, req: &CompletionRequest) -> Result<Completion, LlmError> {
        let params = self.resolve(req)?;
        let provider_cfg = &self.inner.config.providers[&params.provider];
        wire::complete(&self.inner.http, provider_cfg, &params, req).await
    }

    /// Runs a structured JSON completion with `response_format` (`json_schema`), requires
    /// `finish_reason == Stop`, and deserializes the returned JSON into `T`.
    pub async fn complete_json<T: DeserializeOwned>(
        &self,
        req: &CompletionRequest,
        schema: &JsonSchema,
    ) -> Result<StructuredCompletion<T>, LlmError> {
        let owned_req;
        let effective_req = match &req.response_schema {
            Some(existing) if existing != schema => {
                return Err(LlmError::InvalidRequest(
                    "CompletionRequest::response_schema conflicts with the schema passed to complete_json"
                        .into(),
                ));
            }
            Some(_) => req,
            None => {
                owned_req = req.clone().response_schema(schema.clone());
                &owned_req
            }
        };

        let completion = self.complete(effective_req).await?;
        let api_key = self.inner.config.providers[&completion.provider]
            .api_key
            .expose();
        let value = serde_json::from_str::<T>(&completion.text).map_err(|err| {
            LlmError::InvalidStructuredOutput {
                provider: completion.provider,
                model: completion.model.clone(),
                schema_name: schema.name.clone(),
                message: wire::scrub_text(&err.to_string(), api_key),
            }
        })?;

        Ok(StructuredCompletion {
            provider: completion.provider,
            model: completion.model,
            value,
            raw_text: completion.text,
            usage: completion.usage,
        })
    }

    /// Starts a streaming Chat Completions request and returns a pull-based `CompletionStream`.
    pub async fn stream(&self, req: &CompletionRequest) -> Result<CompletionStream, LlmError> {
        if req.response_schema.is_some() {
            return Err(LlmError::InvalidRequest(
                "CompletionRequest::response_schema is not supported with LlmClient::stream; use complete or complete_json instead"
                    .into(),
            ));
        }
        let params = self.resolve(req)?;
        let provider_cfg = &self.inner.config.providers[&params.provider];
        wire::stream(&self.inner.http, provider_cfg, &params, req).await
    }
}

fn validate_messages(messages: &[Message]) -> Result<(), LlmError> {
    if messages.is_empty() {
        return Err(LlmError::InvalidRequest(
            "messages must contain at least one message".into(),
        ));
    }
    for (idx, message) in messages.iter().enumerate() {
        if message.content.trim().is_empty() {
            return Err(LlmError::InvalidRequest(format!(
                "messages[{idx}].content must not be empty"
            )));
        }
    }
    Ok(())
}

fn validate_extra_body(
    provider: ProviderId,
    reasoning_effort: Option<ReasoningEffort>,
    structured: bool,
    extra_body: &Map<String, Value>,
) -> Result<(), LlmError> {
    if let Some(key) = TYPED_EXTRA_KEYS
        .iter()
        .find(|k| extra_body.contains_key(**k))
    {
        return Err(LlmError::InvalidRequest(format!(
            "extra_body key '{key}' is reserved; use the typed CompletionRequest field instead"
        )));
    }
    if let Some(key) = STREAM_EXTRA_KEYS
        .iter()
        .find(|k| extra_body.contains_key(**k))
    {
        return Err(LlmError::InvalidRequest(format!(
            "extra_body key '{key}' is reserved; use LlmClient::stream instead"
        )));
    }
    if extra_body.contains_key("response_format") {
        return Err(LlmError::InvalidRequest(
            "extra_body key 'response_format' is reserved; use CompletionRequest::response_schema or LlmClient::complete_json instead"
                .into(),
        ));
    }

    match provider {
        ProviderId::OpenAi => {
            if reasoning_effort.is_some() && extra_body.contains_key("reasoning_effort") {
                return Err(LlmError::InvalidRequest(
                    "extra_body key 'reasoning_effort' collides with resolved reasoning_effort; use without_reasoning_effort() or drop extra_body.reasoning_effort".into(),
                ));
            }
        }
        ProviderId::OpenRouter => {
            if let Some(reasoning) = extra_body.get("reasoning") {
                let obj = reasoning.as_object().ok_or_else(|| {
                    LlmError::InvalidRequest(
                        "extra_body.reasoning must be a JSON object for OpenRouter".into(),
                    )
                })?;
                if reasoning_effort.is_some()
                    && let Some(key) = ["effort", "max_tokens"]
                        .into_iter()
                        .find(|k| obj.contains_key(*k))
                {
                    return Err(LlmError::InvalidRequest(format!(
                        "extra_body.reasoning.{key} collides with resolved reasoning_effort; use without_reasoning_effort() or drop extra_body.reasoning.{key}"
                    )));
                }
            }
            if let Some(provider_val) = extra_body.get("provider") {
                let provider_obj = provider_val.as_object().ok_or_else(|| {
                    LlmError::InvalidRequest(
                        "extra_body.provider must be a JSON object for OpenRouter".into(),
                    )
                })?;
                if structured
                    && let Some(existing) = provider_obj.get("require_parameters")
                    && existing != &Value::Bool(true)
                {
                    return Err(LlmError::InvalidRequest(
                        "extra_body.provider.require_parameters conflicts with structured output (must be true or omitted)"
                            .into(),
                    ));
                }
            }
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests;
