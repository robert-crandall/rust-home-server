use std::time::Duration;

use chrono::{DateTime, Utc};
use reqwest::header::{ACCEPT, AUTHORIZATION, HeaderMap, HeaderName, HeaderValue, RETRY_AFTER};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Map, Value, json};

use super::config::{ProviderConfig, ProviderId};
use super::schema::{JsonSchema, StructuredCompletion};
use super::sse::CompletionStream;
use super::{Completion, CompletionRequest, EffectiveParams, FinishReason, LlmError, Usage};

const MAX_ERROR_BODY_BYTES: usize = 4096;
const REDACTED: &str = "[REDACTED]";

pub(crate) fn build_request_body(
    params: &EffectiveParams,
    req: &CompletionRequest,
) -> Map<String, Value> {
    let mut body = req.extra_body.clone();
    body.insert("model".into(), Value::String(params.model.clone()));
    body.insert(
        "messages".into(),
        serde_json::to_value(&req.messages).expect("Message serialization is infallible"),
    );

    if let Some(temperature) = params.temperature {
        body.insert("temperature".into(), json!(temperature));
    }

    match params.provider {
        ProviderId::OpenAi => {
            body.insert(
                "max_completion_tokens".into(),
                Value::from(params.max_output_tokens),
            );
            if let Some(effort) = params.reasoning_effort {
                body.insert(
                    "reasoning_effort".into(),
                    Value::String(effort.as_str().into()),
                );
            }
        }
        ProviderId::OpenRouter => {
            body.insert("max_tokens".into(), Value::from(params.max_output_tokens));
            if let Some(effort) = params.reasoning_effort {
                let reasoning = body
                    .entry("reasoning".to_string())
                    .or_insert_with(|| Value::Object(Map::new()));
                if let Some(obj) = reasoning.as_object_mut() {
                    obj.insert("effort".into(), Value::String(effort.as_str().into()));
                }
            }
        }
    }

    body
}

pub(crate) async fn post_json(
    http: &reqwest::Client,
    provider_id: ProviderId,
    provider_cfg: &ProviderConfig,
    body: &Map<String, Value>,
    accept: &'static str,
    timeout: Duration,
) -> Result<reqwest::Response, LlmError> {
    let endpoint = format!("{}/chat/completions", provider_cfg.base_url);
    let mut headers = HeaderMap::new();
    let auth = HeaderValue::from_str(&format!("Bearer {}", provider_cfg.api_key.expose()))
        .map_err(|_| {
            LlmError::InvalidConfig(format!(
                "{provider_id}: API key contains invalid HTTP header characters"
            ))
        })?;
    headers.insert(AUTHORIZATION, auth);
    headers.insert(ACCEPT, HeaderValue::from_static(accept));

    if provider_id == ProviderId::OpenRouter {
        if let Some(app_url) = &provider_cfg.app_url {
            let val = HeaderValue::from_str(app_url.trim()).map_err(|_| {
                LlmError::InvalidConfig("app_url contains invalid HTTP header characters".into())
            })?;
            headers.insert(HeaderName::from_static("http-referer"), val);
        }
        if let Some(app_name) = &provider_cfg.app_name {
            let val = HeaderValue::from_str(app_name.trim()).map_err(|_| {
                LlmError::InvalidConfig("app_name contains invalid HTTP header characters".into())
            })?;
            headers.insert(HeaderName::from_static("x-title"), val);
        }
    }

    let resp = http
        .post(&endpoint)
        .headers(headers)
        .timeout(timeout)
        .json(body)
        .send()
        .await
        .map_err(|err| {
            map_reqwest_error(err, provider_id, timeout, provider_cfg.api_key.expose())
        })?;

    if !resp.status().is_success() {
        let status = resp.status().as_u16();
        let retry_after = parse_retry_after(resp.headers());
        let snippet = read_error_snippet(resp, provider_cfg.api_key.expose()).await;
        return Err(LlmError::Http {
            provider: provider_id,
            status,
            retry_after,
            body: snippet,
        });
    }

    Ok(resp)
}

pub(crate) async fn complete(
    http: &reqwest::Client,
    provider_cfg: &ProviderConfig,
    params: &EffectiveParams,
    req: &CompletionRequest,
) -> Result<Completion, LlmError> {
    let body = build_request_body(params, req);
    let (completion, _) = execute_blocking(http, provider_cfg, params, &body).await?;
    Ok(completion)
}

pub(crate) async fn complete_json<T: DeserializeOwned>(
    http: &reqwest::Client,
    provider_cfg: &ProviderConfig,
    params: &EffectiveParams,
    req: &CompletionRequest,
    schema: &JsonSchema,
) -> Result<StructuredCompletion<T>, LlmError> {
    let mut body = build_request_body(params, req);
    body.insert("response_format".into(), schema.to_response_format());

    if params.provider == ProviderId::OpenRouter {
        let provider_entry = body
            .entry("provider".to_string())
            .or_insert_with(|| Value::Object(Map::new()));
        let provider_obj = provider_entry.as_object_mut().ok_or_else(|| {
            LlmError::InvalidRequest(
                "extra_body.provider must be a JSON object for OpenRouter".into(),
            )
        })?;
        if let Some(existing) = provider_obj.get("require_parameters")
            && existing != &Value::Bool(true)
        {
            return Err(LlmError::InvalidRequest(
                "extra_body.provider.require_parameters conflicts with structured output (must be true or omitted)".into(),
            ));
        }
        provider_obj.insert("require_parameters".into(), Value::Bool(true));
    }

    let (completion, raw_finish_reason) =
        execute_blocking(http, provider_cfg, params, &body).await?;
    if raw_finish_reason != Some(FinishReason::Stop) {
        return Err(LlmError::IncompleteStructuredOutput {
            provider: completion.provider,
            model: completion.model,
            finish_reason: raw_finish_reason,
            max_output_tokens: params.max_output_tokens,
            reasoning_tokens: completion.usage.and_then(|u| u.reasoning_tokens),
        });
    }

    let value = serde_json::from_str::<T>(&completion.text).map_err(|err| {
        LlmError::InvalidStructuredOutput {
            provider: completion.provider,
            model: completion.model.clone(),
            schema_name: schema.name.clone(),
            message: scrub_text(&err.to_string(), provider_cfg.api_key.expose()),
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

pub(crate) async fn stream(
    http: &reqwest::Client,
    provider_cfg: &ProviderConfig,
    params: &EffectiveParams,
    req: &CompletionRequest,
) -> Result<CompletionStream, LlmError> {
    let mut body = build_request_body(params, req);
    body.insert("stream".into(), Value::Bool(true));
    if params.provider == ProviderId::OpenAi {
        body.insert("stream_options".into(), json!({ "include_usage": true }));
    }

    let resp = post_json(
        http,
        params.provider,
        provider_cfg,
        &body,
        "text/event-stream",
        params.timeout,
    )
    .await?;

    Ok(CompletionStream::new(
        resp,
        params.provider,
        provider_cfg.api_key.expose().to_string(),
        params.timeout,
        params.max_output_tokens,
        params.model.clone(),
    ))
}

async fn execute_blocking(
    http: &reqwest::Client,
    provider_cfg: &ProviderConfig,
    params: &EffectiveParams,
    body: &Map<String, Value>,
) -> Result<(Completion, Option<FinishReason>), LlmError> {
    let resp = post_json(
        http,
        params.provider,
        provider_cfg,
        body,
        "application/json",
        params.timeout,
    )
    .await?;

    let bytes = resp.bytes().await.map_err(|err| {
        map_reqwest_error(
            err,
            params.provider,
            params.timeout,
            provider_cfg.api_key.expose(),
        )
    })?;

    let parsed: WireResponse =
        serde_json::from_slice(&bytes).map_err(|err| LlmError::Provider {
            provider: params.provider,
            code: None,
            message: format!(
                "failed to decode response JSON: {}",
                scrub_text(&err.to_string(), provider_cfg.api_key.expose())
            ),
        })?;

    if let Some(error) = parsed.error {
        return Err(LlmError::Provider {
            provider: params.provider,
            code: error.numeric_code(),
            message: scrub_text(&error.format_message(), provider_cfg.api_key.expose()),
        });
    }

    let model = parsed
        .model
        .filter(|m| !m.trim().is_empty())
        .unwrap_or_else(|| params.model.clone());

    let Some(choice) = parsed.choices.into_iter().next() else {
        return Err(LlmError::EmptyResponse {
            provider: params.provider,
            model,
        });
    };

    if let Some(error) = choice.error {
        return Err(LlmError::Provider {
            provider: params.provider,
            code: error.numeric_code(),
            message: scrub_text(&error.format_message(), provider_cfg.api_key.expose()),
        });
    }

    let finish_raw = choice.finish_reason.as_deref().map(str::trim).unwrap_or("");
    if finish_raw == "error" {
        return Err(LlmError::Provider {
            provider: params.provider,
            code: None,
            message: "upstream returned finish_reason=error".into(),
        });
    }

    if let Some(refusal) = choice
        .message
        .as_ref()
        .and_then(|msg| msg.refusal.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return Err(LlmError::Refusal {
            provider: params.provider,
            model,
            refusal: scrub_text(refusal, provider_cfg.api_key.expose()),
        });
    }

    if finish_raw == "content_filter" {
        return Err(LlmError::ContentFilter {
            provider: params.provider,
            model,
        });
    }

    let usage = parsed.usage.map(WireUsage::into_usage);

    let raw_finish_reason = (!finish_raw.is_empty()).then(|| FinishReason::from_wire(finish_raw));
    let finish_reason = raw_finish_reason.clone().unwrap_or(FinishReason::Stop);

    let text = choice
        .message
        .and_then(|msg| msg.content)
        .unwrap_or_default();

    if finish_reason == FinishReason::Length && text.is_empty() {
        return Err(LlmError::OutputBudgetExhausted {
            provider: params.provider,
            model,
            max_output_tokens: params.max_output_tokens,
            reasoning_tokens: usage.and_then(|u| u.reasoning_tokens),
        });
    }

    if text.is_empty() {
        return Err(LlmError::EmptyResponse {
            provider: params.provider,
            model,
        });
    }

    Ok((
        Completion {
            provider: params.provider,
            model,
            text,
            finish_reason,
            usage,
        },
        raw_finish_reason,
    ))
}

async fn read_error_snippet(mut resp: reqwest::Response, api_key: &str) -> String {
    let mut raw = Vec::with_capacity(MAX_ERROR_BODY_BYTES + 1);
    let mut truncated = false;

    loop {
        match resp.chunk().await {
            Ok(Some(chunk)) => {
                let take = chunk
                    .len()
                    .min((MAX_ERROR_BODY_BYTES + 1).saturating_sub(raw.len()));
                raw.extend_from_slice(&chunk[..take]);
                if raw.len() > MAX_ERROR_BODY_BYTES {
                    truncated = true;
                    raw.truncate(MAX_ERROR_BODY_BYTES);
                    break;
                }
            }
            Ok(None) => break,
            Err(_) => {
                truncated = true;
                break;
            }
        }
    }

    scrub_error_bytes(&raw, truncated, api_key)
}

pub(crate) fn map_reqwest_error(
    err: reqwest::Error,
    provider: ProviderId,
    timeout: Duration,
    api_key: &str,
) -> LlmError {
    if err.is_timeout() {
        LlmError::Timeout { provider, timeout }
    } else {
        LlmError::Transport {
            provider,
            message: scrub_text(&err.to_string(), api_key),
        }
    }
}

pub(crate) fn scrub_error_bytes(raw: &[u8], truncated: bool, api_key: &str) -> String {
    let mut body = String::from_utf8_lossy(raw).into_owned();
    if !api_key.is_empty() {
        body = body.replace(api_key, REDACTED);
        if truncated {
            body = trim_trailing_key_prefix(body, api_key);
        }
    }
    let trimmed = body.trim();
    if trimmed.len() <= MAX_ERROR_BODY_BYTES {
        trimmed.to_string()
    } else {
        let end = trimmed.floor_char_boundary(MAX_ERROR_BODY_BYTES);
        trimmed[..end].to_string()
    }
}

pub(crate) fn scrub_text(text: &str, api_key: &str) -> String {
    if api_key.is_empty() {
        return text.to_string();
    }
    text.replace(api_key, REDACTED)
}

fn trim_trailing_key_prefix(mut body: String, api_key: &str) -> String {
    for len in (1..api_key.len()).rev() {
        if api_key.is_char_boundary(len) && body.ends_with(&api_key[..len]) {
            let new_len = body.len() - len;
            body.truncate(new_len);
            break;
        }
    }
    body
}

fn parse_retry_after(headers: &HeaderMap) -> Option<Duration> {
    if let Some(ms) = headers
        .get("retry-after-ms")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.trim().parse::<u64>().ok())
    {
        return Some(Duration::from_millis(ms));
    }
    let raw = headers.get(RETRY_AFTER)?.to_str().ok()?.trim();
    if let Ok(secs) = raw.parse::<u64>() {
        return Some(Duration::from_secs(secs));
    }
    let target = DateTime::parse_from_rfc2822(raw).ok()?.to_utc();
    Some((target - Utc::now()).to_std().unwrap_or(Duration::ZERO))
}

#[derive(Debug, Deserialize)]
struct WireResponse {
    model: Option<String>,
    #[serde(default)]
    choices: Vec<WireChoice>,
    usage: Option<WireUsage>,
    error: Option<WireError>,
}

#[derive(Debug, Deserialize)]
struct WireChoice {
    message: Option<WireMessage>,
    finish_reason: Option<String>,
    error: Option<WireError>,
}

#[derive(Debug, Deserialize)]
struct WireMessage {
    content: Option<String>,
    refusal: Option<String>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct WireUsage {
    #[serde(default)]
    pub(crate) prompt_tokens: u32,
    #[serde(default)]
    pub(crate) completion_tokens: u32,
    #[serde(default)]
    pub(crate) total_tokens: u32,
    pub(crate) completion_tokens_details: Option<WireCompletionTokensDetails>,
}

impl WireUsage {
    pub(crate) fn into_usage(self) -> Usage {
        Usage {
            prompt_tokens: self.prompt_tokens,
            completion_tokens: self.completion_tokens,
            total_tokens: self.total_tokens,
            reasoning_tokens: self
                .completion_tokens_details
                .and_then(|d| d.reasoning_tokens),
        }
    }
}

#[derive(Debug, Deserialize)]
pub(crate) struct WireCompletionTokensDetails {
    pub(crate) reasoning_tokens: Option<u32>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct WireError {
    code: Option<Value>,
    #[serde(rename = "type")]
    kind: Option<String>,
    message: Option<String>,
    metadata: Option<WireErrorMetadata>,
}

#[derive(Debug, Deserialize)]
struct WireErrorMetadata {
    error_type: Option<String>,
    provider_name: Option<String>,
}

impl WireError {
    pub(crate) fn numeric_code(&self) -> Option<u16> {
        match self.code.as_ref()? {
            Value::Number(n) => n.as_u64().and_then(|v| u16::try_from(v).ok()),
            Value::String(s) => s.trim().parse::<u16>().ok(),
            _ => None,
        }
    }

    pub(crate) fn format_message(&self) -> String {
        let mut parts = Vec::new();
        if let Some(code) = &self.code {
            match code {
                Value::String(s) if !s.trim().is_empty() => parts.push(s.trim().to_string()),
                Value::Number(n) => parts.push(n.to_string()),
                _ => {}
            }
        }
        if let Some(kind) = self
            .kind
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            parts.push(kind.to_string());
        }
        if let Some(meta) = &self.metadata {
            if let Some(provider_name) = meta
                .provider_name
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                parts.push(provider_name.to_string());
            }
            if let Some(error_type) = meta
                .error_type
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                parts.push(error_type.to_string());
            }
        }
        let msg = self
            .message
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("unknown provider error");
        if parts.is_empty() {
            msg.to_string()
        } else {
            format!("[{}] {msg}", parts.join(" / "))
        }
    }
}
