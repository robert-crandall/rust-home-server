use std::collections::BTreeMap;
use std::env;
use std::fmt;
use std::str::FromStr;
use std::time::Duration;

use reqwest::header::HeaderValue;
use serde::{Deserialize, Serialize};
use url::{Host, Url};

use super::LlmError;

pub const DEFAULT_OPENAI_BASE_URL: &str = "https://api.openai.com/v1";
pub const DEFAULT_OPENROUTER_BASE_URL: &str = "https://openrouter.ai/api/v1";
pub const DEFAULT_OPENAI_MODEL: &str = "gpt-4.1-mini";
pub const DEFAULT_OPENROUTER_MODEL: &str = "openai/gpt-4.1-mini";
pub const DEFAULT_MAX_OUTPUT_TOKENS: u32 = 16_384;
pub const DEFAULT_CONTEXT_WINDOW: u32 = 128_000;
pub const DEFAULT_TIMEOUT_SECS: u64 = 120;

const MIN_TEMPERATURE: f64 = 0.0;
const MAX_TEMPERATURE: f64 = 2.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ProviderId {
    OpenAi,
    OpenRouter,
}

impl ProviderId {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::OpenAi => "openai",
            Self::OpenRouter => "openrouter",
        }
    }

    pub fn default_base_url(self) -> &'static str {
        match self {
            Self::OpenAi => DEFAULT_OPENAI_BASE_URL,
            Self::OpenRouter => DEFAULT_OPENROUTER_BASE_URL,
        }
    }

    pub fn default_model(self) -> &'static str {
        match self {
            Self::OpenAi => DEFAULT_OPENAI_MODEL,
            Self::OpenRouter => DEFAULT_OPENROUTER_MODEL,
        }
    }
}

impl fmt::Display for ProviderId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for ProviderId {
    type Err = LlmError;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "openai" => Ok(Self::OpenAi),
            "openrouter" => Ok(Self::OpenRouter),
            other => Err(LlmError::InvalidConfig(format!(
                "unsupported provider '{other}' (expected 'openai' or 'openrouter')"
            ))),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ReasoningEffort {
    None,
    Minimal,
    Low,
    Medium,
    High,
    #[serde(rename = "xhigh")]
    XHigh,
    Max,
}

impl ReasoningEffort {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Minimal => "minimal",
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
            Self::XHigh => "xhigh",
            Self::Max => "max",
        }
    }
}

impl fmt::Display for ReasoningEffort {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for ReasoningEffort {
    type Err = LlmError;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "none" => Ok(Self::None),
            "minimal" => Ok(Self::Minimal),
            "low" => Ok(Self::Low),
            "medium" => Ok(Self::Medium),
            "high" => Ok(Self::High),
            "xhigh" => Ok(Self::XHigh),
            "max" => Ok(Self::Max),
            other => Err(LlmError::InvalidConfig(format!(
                "invalid reasoning effort '{other}' (expected none, minimal, low, medium, high, xhigh, or max)"
            ))),
        }
    }
}

/// Tri-state override for optional provider parameters like temperature and reasoning effort.
///
/// `Inherit` defers to the next lower tier, `Unset` explicitly omits the parameter even when a
/// lower tier sets one, and `Set(v)` overrides lower tiers with `v`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ParamOverride<T> {
    #[default]
    Inherit,
    Unset,
    Set(T),
}

pub(crate) fn resolve_override<T: Copy>(layers: &[ParamOverride<T>]) -> Option<T> {
    for layer in layers {
        match *layer {
            ParamOverride::Set(value) => return Some(value),
            ParamOverride::Unset => return None,
            ParamOverride::Inherit => {}
        }
    }
    None
}

#[derive(Clone, PartialEq, Eq)]
pub struct ApiKey(String);

impl ApiKey {
    pub fn new(raw: impl Into<String>) -> Result<Self, LlmError> {
        let key = raw.into();
        if key.is_empty() {
            return Err(LlmError::InvalidConfig("API key must not be empty".into()));
        }
        if key
            .bytes()
            .any(|b| b.is_ascii_whitespace() || b.is_ascii_control())
        {
            return Err(LlmError::InvalidConfig(
                "API key must not contain whitespace or control characters".into(),
            ));
        }
        HeaderValue::from_str(&format!("Bearer {key}")).map_err(|_| {
            LlmError::InvalidConfig("API key contains invalid HTTP header characters".into())
        })?;
        Ok(Self(key))
    }

    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for ApiKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[REDACTED]")
    }
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct LlmDefaults {
    pub model: Option<String>,
    pub max_output_tokens: Option<u32>,
    pub context_window: Option<u32>,
    pub temperature: ParamOverride<f64>,
    pub reasoning_effort: ParamOverride<ReasoningEffort>,
    pub timeout: Option<Duration>,
}

impl LlmDefaults {
    pub(crate) fn validate(&self, scope: &str) -> Result<(), LlmError> {
        if let Some(model) = &self.model
            && model.trim().is_empty()
        {
            return Err(LlmError::InvalidConfig(format!(
                "{scope}: model must not be blank"
            )));
        }
        if let Some(max_tokens) = self.max_output_tokens
            && max_tokens == 0
        {
            return Err(LlmError::InvalidConfig(format!(
                "{scope}: max_output_tokens must be greater than 0"
            )));
        }
        if let Some(window) = self.context_window
            && window == 0
        {
            return Err(LlmError::InvalidConfig(format!(
                "{scope}: context_window must be greater than 0"
            )));
        }
        if let ParamOverride::Set(temp) = self.temperature {
            validate_temperature(temp)
                .map_err(|msg| LlmError::InvalidConfig(format!("{scope}: {msg}")))?;
        }
        if let Some(timeout) = self.timeout {
            validate_timeout(timeout)
                .map_err(|msg| LlmError::InvalidConfig(format!("{scope}: {msg}")))?;
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct ProviderConfig {
    pub api_key: ApiKey,
    pub base_url: String,
    pub defaults: LlmDefaults,
    pub app_url: Option<String>,
    pub app_name: Option<String>,
}

impl ProviderConfig {
    pub fn openai(api_key: ApiKey) -> Self {
        Self {
            api_key,
            base_url: DEFAULT_OPENAI_BASE_URL.to_string(),
            defaults: LlmDefaults::default(),
            app_url: None,
            app_name: None,
        }
    }

    pub fn openrouter(api_key: ApiKey) -> Self {
        Self {
            api_key,
            base_url: DEFAULT_OPENROUTER_BASE_URL.to_string(),
            defaults: LlmDefaults::default(),
            app_url: None,
            app_name: None,
        }
    }

    pub fn with_base_url(mut self, base_url: impl Into<String>) -> Self {
        self.base_url = base_url.into();
        self
    }

    pub fn with_model(mut self, model: impl Into<String>) -> Self {
        self.defaults.model = Some(model.into());
        self
    }

    pub fn with_max_output_tokens(mut self, tokens: u32) -> Self {
        self.defaults.max_output_tokens = Some(tokens);
        self
    }

    pub fn with_context_window(mut self, tokens: u32) -> Self {
        self.defaults.context_window = Some(tokens);
        self
    }

    pub fn with_temperature(mut self, temperature: f64) -> Self {
        self.defaults.temperature = ParamOverride::Set(temperature);
        self
    }

    pub fn without_temperature(mut self) -> Self {
        self.defaults.temperature = ParamOverride::Unset;
        self
    }

    pub fn with_reasoning_effort(mut self, effort: ReasoningEffort) -> Self {
        self.defaults.reasoning_effort = ParamOverride::Set(effort);
        self
    }

    pub fn without_reasoning_effort(mut self) -> Self {
        self.defaults.reasoning_effort = ParamOverride::Unset;
        self
    }

    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.defaults.timeout = Some(timeout);
        self
    }

    pub fn with_app_url(mut self, url: impl Into<String>) -> Self {
        self.app_url = Some(url.into());
        self
    }

    pub fn with_app_name(mut self, name: impl Into<String>) -> Self {
        self.app_name = Some(name.into());
        self
    }
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct LlmConfig {
    pub default_provider: Option<ProviderId>,
    pub providers: BTreeMap<ProviderId, ProviderConfig>,
    pub defaults: LlmDefaults,
}

impl LlmConfig {
    pub fn from_env() -> Result<Option<Self>, LlmError> {
        let _ = dotenvy::dotenv();
        let vars: BTreeMap<String, String> = env::vars().collect();
        Self::from_map(&vars)
    }

    pub fn from_map(vars: &BTreeMap<String, String>) -> Result<Option<Self>, LlmError> {
        const KNOWN_VARS: &[&str] = &[
            "LLM_PROVIDER",
            "LLM_MODEL",
            "LLM_MAX_OUTPUT_TOKENS",
            "LLM_CONTEXT_WINDOW",
            "LLM_TEMPERATURE",
            "LLM_REASONING_EFFORT",
            "LLM_TIMEOUT_SECS",
            "OPENAI_API_KEY",
            "OPENAI_BASE_URL",
            "OPENAI_MODEL",
            "OPENAI_MAX_OUTPUT_TOKENS",
            "OPENAI_CONTEXT_WINDOW",
            "OPENAI_TEMPERATURE",
            "OPENAI_REASONING_EFFORT",
            "OPENAI_TIMEOUT_SECS",
            "OPENROUTER_API_KEY",
            "OPENROUTER_BASE_URL",
            "OPENROUTER_MODEL",
            "OPENROUTER_MAX_OUTPUT_TOKENS",
            "OPENROUTER_CONTEXT_WINDOW",
            "OPENROUTER_TEMPERATURE",
            "OPENROUTER_REASONING_EFFORT",
            "OPENROUTER_TIMEOUT_SECS",
            "OPENROUTER_APP_URL",
            "OPENROUTER_APP_NAME",
        ];

        let any_set = KNOWN_VARS
            .iter()
            .any(|key| vars.get(*key).is_some_and(|value| !value.is_empty()));
        if !any_set {
            return Ok(None);
        }

        let default_provider = match read_non_empty(vars, "LLM_PROVIDER")? {
            Some(raw) => Some(raw.parse::<ProviderId>()?),
            None => None,
        };
        let defaults = parse_defaults(vars, "LLM")?;

        let mut providers = BTreeMap::new();
        if let Some(openai) = parse_provider_env(vars, ProviderId::OpenAi, "OPENAI")? {
            providers.insert(ProviderId::OpenAi, openai);
        }
        if let Some(openrouter) = parse_provider_env(vars, ProviderId::OpenRouter, "OPENROUTER")? {
            providers.insert(ProviderId::OpenRouter, openrouter);
        }

        let mut cfg = Self {
            default_provider,
            providers,
            defaults,
        };
        cfg.normalize_and_validate()?;
        Ok(Some(cfg))
    }

    pub fn with_provider(mut self, id: ProviderId, provider: ProviderConfig) -> Self {
        self.providers.insert(id, provider);
        self
    }

    pub fn with_default_provider(mut self, id: ProviderId) -> Self {
        self.default_provider = Some(id);
        self
    }

    pub(crate) fn normalize_and_validate(&mut self) -> Result<(), LlmError> {
        if self.providers.is_empty() {
            return Err(LlmError::InvalidConfig(
                "at least one provider must be configured (set OPENAI_API_KEY or OPENROUTER_API_KEY)"
                    .into(),
            ));
        }

        self.defaults.validate("global defaults")?;

        if let Some(default_provider) = self.default_provider
            && !self.providers.contains_key(&default_provider)
        {
            return Err(LlmError::InvalidConfig(format!(
                "default provider '{default_provider}' is not configured"
            )));
        }

        for (&id, provider) in &mut self.providers {
            provider.base_url = validate_base_url(&provider.base_url)
                .map_err(|msg| LlmError::InvalidConfig(format!("{id} base_url: {msg}")))?;
            provider.defaults.validate(&format!("{id} defaults"))?;
            if let Some(app_url) = &provider.app_url {
                validate_header_value(app_url, "app_url")?;
            }
            if let Some(app_name) = &provider.app_name {
                validate_header_value(app_name, "app_name")?;
            }
        }

        Ok(())
    }
}

fn parse_provider_env(
    vars: &BTreeMap<String, String>,
    id: ProviderId,
    prefix: &str,
) -> Result<Option<ProviderConfig>, LlmError> {
    let key_var = format!("{prefix}_API_KEY");
    let raw_key = vars.get(&key_var).filter(|value| !value.is_empty());

    let extra_keys: Vec<String> = [
        "BASE_URL",
        "MODEL",
        "MAX_OUTPUT_TOKENS",
        "CONTEXT_WINDOW",
        "TEMPERATURE",
        "REASONING_EFFORT",
        "TIMEOUT_SECS",
    ]
    .iter()
    .map(|suffix| format!("{prefix}_{suffix}"))
    .chain(
        (id == ProviderId::OpenRouter)
            .then(|| {
                [
                    "OPENROUTER_APP_URL".to_string(),
                    "OPENROUTER_APP_NAME".to_string(),
                ]
            })
            .into_iter()
            .flatten(),
    )
    .collect();

    let any_extra = extra_keys
        .iter()
        .any(|key| vars.get(key).is_some_and(|value| !value.is_empty()));

    let Some(raw_key) = raw_key else {
        if any_extra {
            return Err(LlmError::InvalidConfig(format!(
                "{key_var} is required when {prefix}_* variables are set"
            )));
        }
        return Ok(None);
    };

    let api_key = ApiKey::new(raw_key.as_str())
        .map_err(|err| LlmError::InvalidConfig(format!("{key_var}: {err}")))?;

    let base_url = match read_non_empty(vars, &format!("{prefix}_BASE_URL"))? {
        Some(raw) => validate_base_url(&raw)
            .map_err(|msg| LlmError::InvalidConfig(format!("{prefix}_BASE_URL: {msg}")))?,
        None => id.default_base_url().to_string(),
    };

    let defaults = parse_defaults(vars, prefix)?;
    let (app_url, app_name) = if id == ProviderId::OpenRouter {
        (
            read_non_empty(vars, "OPENROUTER_APP_URL")?,
            read_non_empty(vars, "OPENROUTER_APP_NAME")?,
        )
    } else {
        (None, None)
    };

    Ok(Some(ProviderConfig {
        api_key,
        base_url,
        defaults,
        app_url,
        app_name,
    }))
}

fn parse_defaults(vars: &BTreeMap<String, String>, prefix: &str) -> Result<LlmDefaults, LlmError> {
    let model = read_non_empty(vars, &format!("{prefix}_MODEL"))?;
    let max_output_tokens = parse_positive_u32(vars, &format!("{prefix}_MAX_OUTPUT_TOKENS"))?;
    let context_window = parse_positive_u32(vars, &format!("{prefix}_CONTEXT_WINDOW"))?;
    let temperature = parse_temperature_override(vars, &format!("{prefix}_TEMPERATURE"))?;
    let reasoning_effort =
        parse_reasoning_effort_override(vars, &format!("{prefix}_REASONING_EFFORT"))?;
    let timeout =
        parse_positive_u64(vars, &format!("{prefix}_TIMEOUT_SECS"))?.map(Duration::from_secs);

    Ok(LlmDefaults {
        model,
        max_output_tokens,
        context_window,
        temperature,
        reasoning_effort,
        timeout,
    })
}

fn read_non_empty(vars: &BTreeMap<String, String>, name: &str) -> Result<Option<String>, LlmError> {
    let Some(raw) = vars.get(name) else {
        return Ok(None);
    };
    if raw.is_empty() {
        return Ok(None);
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(LlmError::InvalidConfig(format!(
            "{name} must not be whitespace-only"
        )));
    }
    Ok(Some(trimmed.to_string()))
}

fn parse_positive_u32(
    vars: &BTreeMap<String, String>,
    name: &str,
) -> Result<Option<u32>, LlmError> {
    let Some(raw) = read_non_empty(vars, name)? else {
        return Ok(None);
    };
    let parsed = raw.parse::<u32>().map_err(|_| {
        LlmError::InvalidConfig(format!("{name} must be a positive integer (got '{raw}')"))
    })?;
    if parsed == 0 {
        return Err(LlmError::InvalidConfig(format!(
            "{name} must be greater than 0"
        )));
    }
    Ok(Some(parsed))
}

fn parse_positive_u64(
    vars: &BTreeMap<String, String>,
    name: &str,
) -> Result<Option<u64>, LlmError> {
    let Some(raw) = read_non_empty(vars, name)? else {
        return Ok(None);
    };
    let parsed = raw.parse::<u64>().map_err(|_| {
        LlmError::InvalidConfig(format!("{name} must be a positive integer (got '{raw}')"))
    })?;
    if parsed == 0 {
        return Err(LlmError::InvalidConfig(format!(
            "{name} must be greater than 0"
        )));
    }
    Ok(Some(parsed))
}

fn parse_temperature_override(
    vars: &BTreeMap<String, String>,
    name: &str,
) -> Result<ParamOverride<f64>, LlmError> {
    let Some(raw) = read_non_empty(vars, name)? else {
        return Ok(ParamOverride::Inherit);
    };
    if raw.eq_ignore_ascii_case("unset") {
        return Ok(ParamOverride::Unset);
    }
    let parsed = raw.parse::<f64>().map_err(|_| {
        LlmError::InvalidConfig(format!(
            "{name} must be a number in 0.0..=2.0 or 'unset' (got '{raw}')"
        ))
    })?;
    validate_temperature(parsed)
        .map_err(|msg| LlmError::InvalidConfig(format!("{name}: {msg}")))?;
    Ok(ParamOverride::Set(parsed))
}

fn parse_reasoning_effort_override(
    vars: &BTreeMap<String, String>,
    name: &str,
) -> Result<ParamOverride<ReasoningEffort>, LlmError> {
    let Some(raw) = read_non_empty(vars, name)? else {
        return Ok(ParamOverride::Inherit);
    };
    if raw.eq_ignore_ascii_case("unset") {
        return Ok(ParamOverride::Unset);
    }
    let effort = raw
        .parse::<ReasoningEffort>()
        .map_err(|err| LlmError::InvalidConfig(format!("{name}: {err}")))?;
    Ok(ParamOverride::Set(effort))
}

pub(crate) fn validate_temperature(value: f64) -> Result<(), String> {
    if !value.is_finite() || !(MIN_TEMPERATURE..=MAX_TEMPERATURE).contains(&value) {
        return Err(format!(
            "temperature must be finite and between {MIN_TEMPERATURE} and {MAX_TEMPERATURE} (got {value})"
        ));
    }
    Ok(())
}

pub(crate) fn validate_timeout(timeout: Duration) -> Result<(), String> {
    if timeout.is_zero() {
        return Err("timeout must be greater than 0".into());
    }
    if tokio::time::Instant::now().checked_add(timeout).is_none() {
        return Err("timeout is too large to schedule".into());
    }
    Ok(())
}

pub(crate) fn validate_base_url(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        return Err("must not be empty".into());
    }
    let parsed = Url::parse(trimmed).map_err(|err| format!("invalid URL: {err}"))?;
    let Some(host) = parsed.host() else {
        return Err("URL must include a host".into());
    };
    let is_loopback = match host {
        Host::Domain(domain) => domain.eq_ignore_ascii_case("localhost"),
        Host::Ipv4(ip) => ip.is_loopback(),
        Host::Ipv6(ip) => ip.is_loopback(),
    };
    match parsed.scheme() {
        "https" => {}
        "http" if is_loopback => {}
        "http" => return Err("non-loopback base URL must use https://".into()),
        other => return Err(format!("unsupported scheme '{other}' (expected https://)")),
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err("base URL must not include userinfo credentials".into());
    }
    if parsed.query().is_some() || parsed.fragment().is_some() {
        return Err("base URL must not include a query string or fragment".into());
    }
    Ok(trimmed.to_string())
}

fn validate_header_value(raw: &str, field: &str) -> Result<(), LlmError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(LlmError::InvalidConfig(format!(
            "{field} must not be blank"
        )));
    }
    HeaderValue::from_str(trimmed).map_err(|_| {
        LlmError::InvalidConfig(format!("{field} contains invalid HTTP header characters"))
    })?;
    Ok(())
}
