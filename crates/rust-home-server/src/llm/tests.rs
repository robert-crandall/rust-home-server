use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::Body;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::Response;
use axum::routing::post;
use axum::{Json, Router};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

use super::sse::{SseFrame, SseParser};
use super::wire::scrub_error_bytes;
use super::{
    ApiKey, CompletionRequest, DEFAULT_CONTEXT_WINDOW, DEFAULT_MAX_OUTPUT_TOKENS,
    DEFAULT_OPENAI_MODEL, DEFAULT_OPENROUTER_MODEL, DEFAULT_TIMEOUT_SECS, FinishReason, JsonSchema,
    LlmClient, LlmConfig, LlmError, Message, ProviderConfig, ProviderId, ReasoningEffort,
    StreamEvent,
};

fn env_map(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
        .collect()
}

async fn spawn_mock(app: Router) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    format!("http://{addr}/v1")
}

#[derive(Clone, Default)]
struct Capture {
    headers: Arc<Mutex<Vec<(String, String)>>>,
    body: Arc<Mutex<Option<Value>>>,
}

impl Capture {
    fn header(&self, name: &str) -> Option<String> {
        self.headers
            .lock()
            .unwrap()
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.clone())
    }

    fn body(&self) -> Value {
        self.body.lock().unwrap().clone().expect("captured body")
    }
}

#[test]
fn empty_env_returns_none() {
    let vars = env_map(&[("DATABASE_URL", "postgres://localhost/db")]);
    assert!(LlmConfig::from_map(&vars).unwrap().is_none());
    assert!(LlmClient::from_map(&vars).unwrap().is_none());
}

#[test]
fn debug_redacts_api_keys() {
    let secret = "sk-super-secret-value-987654321";
    let vars = env_map(&[("OPENAI_API_KEY", secret)]);
    let client = LlmClient::from_map(&vars).unwrap().unwrap();
    let rendered = format!("{client:?}");
    assert!(!rendered.contains(secret));
    assert!(rendered.contains("[REDACTED]"));
}

#[test]
fn rejects_whitespace_or_missing_provider_keys() {
    let err = ApiKey::new("sk-with space").unwrap_err();
    assert!(matches!(err, LlmError::InvalidConfig(_)));

    let err = LlmConfig::from_map(&env_map(&[("OPENAI_MODEL", "gpt-5")])).unwrap_err();
    assert!(matches!(err, LlmError::InvalidConfig(_)));

    let err = LlmConfig::from_map(&env_map(&[
        ("OPENAI_API_KEY", "sk-openai"),
        ("LLM_PROVIDER", "openrouter"),
    ]))
    .unwrap_err();
    assert!(matches!(err, LlmError::InvalidConfig(_)));

    let err = LlmConfig::from_map(&env_map(&[
        ("OPENAI_API_KEY", "sk-openai"),
        ("OPENAI_BASE_URL", "http://example.com/v1"),
    ]))
    .unwrap_err();
    assert!(matches!(err, LlmError::InvalidConfig(_)));

    let err = LlmConfig::from_map(&env_map(&[
        ("OPENAI_API_KEY", "sk-openai"),
        ("OPENAI_BASE_URL", "https://user:pass@api.openai.com/v1"),
    ]))
    .unwrap_err();
    assert!(matches!(err, LlmError::InvalidConfig(_)));
}

#[test]
fn four_tier_precedence_and_unset_overrides() {
    let vars = env_map(&[
        ("LLM_PROVIDER", "openai"),
        ("LLM_MODEL", "global-model"),
        ("LLM_MAX_OUTPUT_TOKENS", "12000"),
        ("LLM_CONTEXT_WINDOW", "200000"),
        ("LLM_TEMPERATURE", "1.4"),
        ("LLM_REASONING_EFFORT", "medium"),
        ("LLM_TIMEOUT_SECS", "90"),
        ("OPENAI_API_KEY", "sk-openai-key"),
        ("OPENAI_MODEL", "openai-provider-model"),
        ("OPENAI_MAX_OUTPUT_TOKENS", "24000"),
        ("OPENAI_TEMPERATURE", "unset"),
        ("OPENROUTER_API_KEY", "sk-or-key"),
        ("OPENROUTER_REASONING_EFFORT", "max"),
    ]);

    let client = LlmClient::from_map(&vars).unwrap().unwrap();

    // Inherits OpenAI defaults; OPENAI_TEMPERATURE=unset clears global LLM_TEMPERATURE.
    let base_req = CompletionRequest::new(vec![Message::user("hello")]);
    let resolved = client.resolve(&base_req).unwrap();
    assert_eq!(resolved.provider, ProviderId::OpenAi);
    assert_eq!(resolved.model, "openai-provider-model");
    assert_eq!(resolved.max_output_tokens, 24_000);
    assert_eq!(resolved.context_window, 200_000);
    assert_eq!(resolved.available_input_tokens(), 176_000);
    assert_eq!(resolved.temperature, None);
    assert_eq!(resolved.reasoning_effort, Some(ReasoningEffort::Medium));
    assert_eq!(resolved.timeout, Duration::from_secs(90));

    // Request overrides beat provider + global defaults, including clearing reasoning_effort
    // and setting high token limits (> 4000) and temperature up to 2.0.
    let override_req = CompletionRequest::new(vec![Message::user("hello")])
        .provider(ProviderId::OpenRouter)
        .model("anthropic/claude-opus-4.6")
        .max_output_tokens(32_768)
        .context_window(400_000)
        .temperature(1.8)
        .without_reasoning_effort()
        .timeout(Duration::from_secs(45));
    let resolved_or = client.resolve(&override_req).unwrap();
    assert_eq!(resolved_or.provider, ProviderId::OpenRouter);
    assert_eq!(resolved_or.model, "anthropic/claude-opus-4.6");
    assert_eq!(resolved_or.max_output_tokens, 32_768);
    assert_eq!(resolved_or.context_window, 400_000);
    assert_eq!(resolved_or.available_input_tokens(), 367_232);
    assert_eq!(resolved_or.temperature, Some(1.8));
    assert_eq!(resolved_or.reasoning_effort, None);
    assert_eq!(resolved_or.timeout, Duration::from_secs(45));

    // Switching to OpenRouter without request overrides picks up OpenRouter's reasoning_effort=max
    // and global LLM_TEMPERATURE=1.4.
    let or_defaults = client
        .resolve(
            &CompletionRequest::new(vec![Message::user("hi")]).provider(ProviderId::OpenRouter),
        )
        .unwrap();
    assert_eq!(or_defaults.model, "global-model");
    assert_eq!(or_defaults.max_output_tokens, 12_000);
    assert_eq!(or_defaults.temperature, Some(1.4));
    assert_eq!(or_defaults.reasoning_effort, Some(ReasoningEffort::Max));
}

#[test]
fn sensible_builtin_defaults_and_single_provider_autoselect() {
    let openai_client = LlmClient::from_map(&env_map(&[("OPENAI_API_KEY", "sk-openai")]))
        .unwrap()
        .unwrap();
    let resolved = openai_client
        .resolve(&CompletionRequest::new(vec![Message::user("hi")]))
        .unwrap();
    assert_eq!(resolved.provider, ProviderId::OpenAi);
    assert_eq!(resolved.model, DEFAULT_OPENAI_MODEL);
    assert_eq!(resolved.max_output_tokens, DEFAULT_MAX_OUTPUT_TOKENS);
    assert_eq!(resolved.context_window, DEFAULT_CONTEXT_WINDOW);
    assert_eq!(resolved.temperature, None);
    assert_eq!(resolved.reasoning_effort, None);
    assert_eq!(resolved.timeout, Duration::from_secs(DEFAULT_TIMEOUT_SECS));

    let or_client = LlmClient::from_map(&env_map(&[("OPENROUTER_API_KEY", "sk-or")]))
        .unwrap()
        .unwrap();
    let resolved_or = or_client
        .resolve(&CompletionRequest::new(vec![Message::user("hi")]))
        .unwrap();
    assert_eq!(resolved_or.provider, ProviderId::OpenRouter);
    assert_eq!(resolved_or.model, DEFAULT_OPENROUTER_MODEL);
}

#[test]
fn rejects_invalid_request_limits_and_extra_body_collisions() {
    let client = LlmClient::new(
        LlmConfig::default()
            .with_provider(
                ProviderId::OpenAi,
                ProviderConfig::openai(ApiKey::new("sk-oai").unwrap()),
            )
            .with_provider(
                ProviderId::OpenRouter,
                ProviderConfig::openrouter(ApiKey::new("sk-or").unwrap()),
            ),
    )
    .unwrap();

    // Ambiguous provider when both configured and neither LLM_PROVIDER nor req.provider set.
    let err = client
        .resolve(&CompletionRequest::new(vec![Message::user("hi")]))
        .unwrap_err();
    assert!(matches!(err, LlmError::InvalidRequest(_)));

    // max_output_tokens >= context_window rejected.
    let err = client
        .resolve(
            &CompletionRequest::new(vec![Message::user("hi")])
                .provider(ProviderId::OpenAi)
                .max_output_tokens(128_000)
                .context_window(128_000),
        )
        .unwrap_err();
    assert!(matches!(err, LlmError::InvalidRequest(_)));

    // Temperature > 2.0 rejected.
    let err = client
        .resolve(
            &CompletionRequest::new(vec![Message::user("hi")])
                .provider(ProviderId::OpenAi)
                .temperature(2.1),
        )
        .unwrap_err();
    assert!(matches!(err, LlmError::InvalidRequest(_)));

    // Reserved typed extra_body key directs callers to the typed CompletionRequest field;
    // unsupported features report unsupported instead of a nonexistent field.
    let err = client
        .resolve(
            &CompletionRequest::new(vec![Message::user("hi")])
                .provider(ProviderId::OpenAi)
                .extra_param("max_tokens", json!(1000)),
        )
        .unwrap_err();
    assert!(matches!(err, LlmError::InvalidRequest(_)));
    assert!(err.to_string().contains("typed CompletionRequest field"));

    for (key, expected_hint) in [
        ("stream", "LlmClient::stream"),
        ("stream_options", "LlmClient::stream"),
        ("response_format", "LlmClient::complete_json"),
    ] {
        let err = client
            .resolve(
                &CompletionRequest::new(vec![Message::user("hi")])
                    .provider(ProviderId::OpenAi)
                    .extra_param(key, json!(true)),
            )
            .unwrap_err();
        assert!(matches!(err, LlmError::InvalidRequest(_)));
        assert!(err.to_string().contains(expected_hint));
        assert!(!err.to_string().contains("typed CompletionRequest field"));
    }

    // OpenRouter reasoning.effort collision rejected when typed reasoning_effort is set.
    let err = client
        .resolve(
            &CompletionRequest::new(vec![Message::user("hi")])
                .provider(ProviderId::OpenRouter)
                .reasoning_effort(ReasoningEffort::High)
                .extra_param("reasoning", json!({ "effort": "low", "max_tokens": 2000 })),
        )
        .unwrap_err();
    assert!(matches!(err, LlmError::InvalidRequest(_)));

    // OpenRouter reasoning.max_tokens also collides with resolved reasoning_effort (including
    // inherited defaults) and succeeds once cleared via without_reasoning_effort().
    let inherited_or = LlmClient::from_map(&env_map(&[
        ("OPENROUTER_API_KEY", "sk-or"),
        ("LLM_REASONING_EFFORT", "medium"),
    ]))
    .unwrap()
    .unwrap();
    let err = inherited_or
        .resolve(
            &CompletionRequest::new(vec![Message::user("hi")])
                .extra_param("reasoning", json!({ "max_tokens": 2000 })),
        )
        .unwrap_err();
    assert!(matches!(err, LlmError::InvalidRequest(_)));
    assert!(err.to_string().contains("without_reasoning_effort"));
    assert!(
        inherited_or
            .resolve(
                &CompletionRequest::new(vec![Message::user("hi")])
                    .without_reasoning_effort()
                    .extra_param("reasoning", json!({ "max_tokens": 2000 })),
            )
            .is_ok()
    );

    // Unrepresentable timeout rejected instead of panicking on deadline calculation.
    let err = client
        .resolve(
            &CompletionRequest::new(vec![Message::user("hi")])
                .provider(ProviderId::OpenAi)
                .timeout(Duration::MAX),
        )
        .unwrap_err();
    assert!(matches!(err, LlmError::InvalidRequest(_)));

    // OpenRouter 402 with Retry-After is retryable; plain 402 without Retry-After is permanent.
    assert!(
        LlmError::Http {
            provider: ProviderId::OpenRouter,
            status: 402,
            retry_after: Some(Duration::from_secs(5)),
            body: String::new(),
        }
        .is_retryable()
    );
    assert!(
        !LlmError::Http {
            provider: ProviderId::OpenRouter,
            status: 402,
            retry_after: None,
            body: String::new(),
        }
        .is_retryable()
    );

    // Consecutive user messages and system-only prompts are allowed.
    let ok = client.resolve(
        &CompletionRequest::new(vec![
            Message::system("You are terse."),
            Message::user("part 1"),
            Message::user("part 2"),
        ])
        .provider(ProviderId::OpenAi),
    );
    assert!(ok.is_ok());
}

#[test]
fn scrub_error_bytes_caps_and_trims_partial_key_prefix() {
    let key = "sk-live-secret-token-123456";
    let mut payload = vec![b'a'; 4096 - 10];
    payload.extend_from_slice(&key.as_bytes()[..10]);
    let scrubbed = scrub_error_bytes(&payload, true, key);
    assert!(!scrubbed.contains("sk-live-se"));
    assert_eq!(scrubbed.len(), 4096 - 10);

    let full = format!("invalid key {key} rejected");
    let scrubbed_full = scrub_error_bytes(full.as_bytes(), false, key);
    assert_eq!(scrubbed_full, "invalid key [REDACTED] rejected");
}

#[tokio::test]
async fn openai_complete_sends_max_completion_tokens_and_reasoning_effort() {
    let capture = Capture::default();
    let app = Router::new()
        .route(
            "/v1/chat/completions",
            post(
                |State(cap): State<Capture>, headers: HeaderMap, Json(body): Json<Value>| async move {
                    *cap.headers.lock().unwrap() = headers
                        .iter()
                        .filter_map(|(k, v)| Some((k.as_str().to_string(), v.to_str().ok()?.to_string())))
                        .collect();
                    *cap.body.lock().unwrap() = Some(body);
                    Json(json!({
                        "model": "gpt-5",
                        "choices": [{
                            "message": { "role": "assistant", "content": "Hello from OpenAI" },
                            "finish_reason": "stop"
                        }],
                        "usage": {
                            "prompt_tokens": 12,
                            "completion_tokens": 34,
                            "total_tokens": 46,
                            "completion_tokens_details": { "reasoning_tokens": 10 }
                        }
                    }))
                },
            ),
        )
        .with_state(capture.clone());

    let base_url = spawn_mock(app).await;
    let client = LlmClient::new(LlmConfig::default().with_provider(
        ProviderId::OpenAi,
        ProviderConfig::openai(ApiKey::new("sk-openai-test").unwrap()).with_base_url(base_url),
    ))
    .unwrap();

    let req = CompletionRequest::new(vec![Message::user("Write a haiku")])
        .model("gpt-5")
        .max_output_tokens(32_768)
        .context_window(256_000)
        .reasoning_effort(ReasoningEffort::High)
        .extra_param("seed", json!(42));

    let resp = client.complete(&req).await.unwrap();
    assert_eq!(resp.provider, ProviderId::OpenAi);
    assert_eq!(resp.model, "gpt-5");
    assert_eq!(resp.text, "Hello from OpenAI");
    assert_eq!(resp.finish_reason, FinishReason::Stop);
    let usage = resp.usage.unwrap();
    assert_eq!(usage.prompt_tokens, 12);
    assert_eq!(usage.completion_tokens, 34);
    assert_eq!(usage.reasoning_tokens, Some(10));

    assert_eq!(
        capture.header("authorization").as_deref(),
        Some("Bearer sk-openai-test")
    );
    let sent = capture.body();
    assert_eq!(sent["model"], json!("gpt-5"));
    assert_eq!(sent["max_completion_tokens"], json!(32_768));
    assert!(sent.get("max_tokens").is_none());
    assert!(sent.get("context_window").is_none());
    assert!(sent.get("temperature").is_none());
    assert_eq!(sent["reasoning_effort"], json!("high"));
    assert_eq!(sent["seed"], json!(42));
}

#[tokio::test]
async fn openrouter_complete_maps_max_tokens_merges_reasoning_and_sends_attribution() {
    let capture = Capture::default();
    let app = Router::new()
        .route(
            "/v1/chat/completions",
            post(
                |State(cap): State<Capture>, headers: HeaderMap, Json(body): Json<Value>| async move {
                    *cap.headers.lock().unwrap() = headers
                        .iter()
                        .filter_map(|(k, v)| Some((k.as_str().to_string(), v.to_str().ok()?.to_string())))
                        .collect();
                    *cap.body.lock().unwrap() = Some(body);
                    Json(json!({
                        "model": "anthropic/claude-opus-4.6",
                        "choices": [{
                            "message": { "role": "assistant", "content": "Hello from OpenRouter" },
                            "finish_reason": "stop"
                        }]
                    }))
                },
            ),
        )
        .with_state(capture.clone());

    let base_url = spawn_mock(app).await;
    let client = LlmClient::new(
        LlmConfig::default().with_provider(
            ProviderId::OpenRouter,
            ProviderConfig::openrouter(ApiKey::new("sk-or-test").unwrap())
                .with_base_url(base_url)
                .with_app_url("https://app.example.com")
                .with_app_name("Example App"),
        ),
    )
    .unwrap();

    let req = CompletionRequest::new(vec![Message::user("Summarize my entry")])
        .max_output_tokens(32_768)
        .reasoning_effort(ReasoningEffort::XHigh)
        .extra_param("reasoning", json!({ "exclude": true }))
        .extra_param("provider", json!({ "zdr": true }));

    let resp = client.complete(&req).await.unwrap();
    assert_eq!(resp.provider, ProviderId::OpenRouter);
    assert_eq!(resp.text, "Hello from OpenRouter");

    assert_eq!(
        capture.header("http-referer").as_deref(),
        Some("https://app.example.com")
    );
    assert_eq!(capture.header("x-title").as_deref(), Some("Example App"));

    let sent = capture.body();
    assert_eq!(sent["max_tokens"], json!(32_768));
    assert!(sent.get("max_completion_tokens").is_none());
    assert!(sent.get("context_window").is_none());
    assert_eq!(
        sent["reasoning"],
        json!({ "effort": "xhigh", "exclude": true })
    );
    assert_eq!(sent["provider"], json!({ "zdr": true }));
}

#[tokio::test]
async fn handles_http_errors_retry_after_redaction_and_blocks_redirects() {
    let secret = "sk-very-secret-key-xyz";
    let target_hit = Arc::new(Mutex::new(false));
    let target_hit_clone = target_hit.clone();

    let redirect_target = spawn_mock(Router::new().route(
        "/v1/chat/completions",
        post(move || {
            let hit = target_hit_clone.clone();
            async move {
                *hit.lock().unwrap() = true;
                StatusCode::OK
            }
        }),
    ))
    .await;

    let app = Router::new()
        .route(
            "/err/chat/completions",
            post(move || async move {
                Response::builder()
                    .status(StatusCode::TOO_MANY_REQUESTS)
                    .header(header::RETRY_AFTER, "7")
                    .body(Body::from(format!("rate limited for {secret}")))
                    .unwrap()
            }),
        )
        .route(
            "/redir/chat/completions",
            post(move || {
                let target = format!("{redirect_target}/chat/completions");
                async move {
                    Response::builder()
                        .status(StatusCode::TEMPORARY_REDIRECT)
                        .header(header::LOCATION, target)
                        .body(Body::empty())
                        .unwrap()
                }
            }),
        );

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    // 429 with Retry-After and key redaction
    let err_client = LlmClient::new(
        LlmConfig::default().with_provider(
            ProviderId::OpenAi,
            ProviderConfig::openai(ApiKey::new(secret).unwrap())
                .with_base_url(format!("http://{addr}/err")),
        ),
    )
    .unwrap();
    let err = err_client
        .complete(&CompletionRequest::new(vec![Message::user("hi")]))
        .await
        .unwrap_err();
    assert!(err.is_retryable());
    match err {
        LlmError::Http {
            status,
            retry_after,
            body,
            ..
        } => {
            assert_eq!(status, 429);
            assert_eq!(retry_after, Some(Duration::from_secs(7)));
            assert!(!body.contains(secret));
            assert!(body.contains("[REDACTED]"));
        }
        other => panic!("expected Http error, got {other:?}"),
    }

    // 307 redirect must NOT be followed (credential leak defense).
    let redir_client = LlmClient::new(
        LlmConfig::default().with_provider(
            ProviderId::OpenAi,
            ProviderConfig::openai(ApiKey::new(secret).unwrap())
                .with_base_url(format!("http://{addr}/redir")),
        ),
    )
    .unwrap();
    let redir_err = redir_client
        .complete(&CompletionRequest::new(vec![Message::user("hi")]))
        .await
        .unwrap_err();
    assert!(matches!(redir_err, LlmError::Http { status: 307, .. }));
    assert!(!*target_hit.lock().unwrap());
}

#[tokio::test]
async fn handles_inband_errors_refusal_content_filter_and_budget_exhaustion() {
    let secret = "sk-inband-secret";
    let app = Router::new()
        .route(
            "/inband/chat/completions",
            post(move || async move {
                Json(json!({
                    "error": {
                        "code": 502,
                        "message": format!("upstream rejected {secret}"),
                        "metadata": { "provider_name": "DeepInfra", "error_type": "provider_error" }
                    }
                }))
            }),
        )
        .route(
            "/refusal/chat/completions",
            post(|| async {
                Json(json!({
                    "model": "gpt-5",
                    "choices": [{
                        "message": { "role": "assistant", "content": null, "refusal": "Cannot help with that." },
                        "finish_reason": "stop"
                    }]
                }))
            }),
        )
        .route(
            "/filter/chat/completions",
            post(|| async {
                Json(json!({
                    "model": "gpt-5",
                    "choices": [{
                        "message": { "role": "assistant", "content": "" },
                        "finish_reason": "content_filter"
                    }]
                }))
            }),
        )
        .route(
            "/exhausted-reasoning/chat/completions",
            post(|| async {
                Json(json!({
                    "model": "o3",
                    "choices": [{
                        "message": { "role": "assistant", "content": "" },
                        "finish_reason": "length"
                    }],
                    "usage": {
                        "prompt_tokens": 500,
                        "completion_tokens": 4000,
                        "total_tokens": 4500,
                        "completion_tokens_details": { "reasoning_tokens": 4000 }
                    }
                }))
            }),
        )
        .route(
            "/partial-length/chat/completions",
            post(|| async {
                Json(json!({
                    "model": "gpt-5",
                    "choices": [{
                        "message": { "role": "assistant", "content": "Partial answer..." },
                        "finish_reason": "length"
                    }]
                }))
            }),
        );

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let make_client = |path: &str| {
        LlmClient::new(
            LlmConfig::default().with_provider(
                ProviderId::OpenRouter,
                ProviderConfig::openrouter(ApiKey::new(secret).unwrap())
                    .with_base_url(format!("http://{addr}/{path}")),
            ),
        )
        .unwrap()
    };

    // HTTP 200 in-band error preserves retryable code and is scrubbed.
    let err = make_client("inband")
        .complete(&CompletionRequest::new(vec![Message::user("hi")]))
        .await
        .unwrap_err();
    assert!(err.is_retryable());
    match &err {
        LlmError::Provider { code, message, .. } => {
            assert_eq!(*code, Some(502));
            assert!(!message.contains(secret));
            assert!(message.contains("[REDACTED]"));
            assert!(message.contains("DeepInfra"));
        }
        other => panic!("expected Provider error, got {other:?}"),
    }

    // Refusal
    let err = make_client("refusal")
        .complete(&CompletionRequest::new(vec![Message::user("hi")]))
        .await
        .unwrap_err();
    assert!(matches!(err, LlmError::Refusal { .. }));

    // Content filter
    let err = make_client("filter")
        .complete(&CompletionRequest::new(vec![Message::user("hi")]))
        .await
        .unwrap_err();
    assert!(matches!(err, LlmError::ContentFilter { .. }));

    // Empty output with finish_reason=length reports OutputBudgetExhausted with reasoning tokens.
    let err = make_client("exhausted-reasoning")
        .complete(&CompletionRequest::new(vec![Message::user("hi")]).max_output_tokens(4000))
        .await
        .unwrap_err();
    match &err {
        LlmError::OutputBudgetExhausted {
            max_output_tokens,
            reasoning_tokens,
            ..
        } => {
            assert_eq!(*max_output_tokens, 4000);
            assert_eq!(*reasoning_tokens, Some(4000));
            assert!(err.to_string().contains("reasoning tokens"));
        }
        other => panic!("expected OutputBudgetExhausted, got {other:?}"),
    }

    // Non-empty output with finish_reason=length returns partial prose with FinishReason::Length.
    let partial = make_client("partial-length")
        .complete(&CompletionRequest::new(vec![Message::user("hi")]))
        .await
        .unwrap();
    assert_eq!(partial.text, "Partial answer...");
    assert_eq!(partial.finish_reason, FinishReason::Length);
}

#[tokio::test]
async fn empty_length_without_reasoning_tokens_does_not_claim_reasoning() {
    let base_url = spawn_mock(Router::new().route(
        "/v1/chat/completions",
        post(|| async {
            Json(json!({
                "model": "gpt-4.1-mini",
                "choices": [{
                    "message": { "role": "assistant", "content": "" },
                    "finish_reason": "length"
                }]
            }))
        }),
    ))
    .await;

    let client = LlmClient::new(
        LlmConfig::default().with_provider(
            ProviderId::OpenAi,
            ProviderConfig::openai(ApiKey::new("sk-no-reason").unwrap())
                .with_base_url(format!("{base_url}/"))
                .with_temperature(0.7),
        ),
    )
    .unwrap();

    // Also verifies trailing slash normalization on base_url and without_temperature() omission.
    let req = CompletionRequest::new(vec![Message::user("hi")])
        .max_output_tokens(2000)
        .without_temperature();
    assert_eq!(client.resolve(&req).unwrap().temperature, None);

    let err = client.complete(&req).await.unwrap_err();
    match &err {
        LlmError::OutputBudgetExhausted {
            max_output_tokens,
            reasoning_tokens,
            ..
        } => {
            assert_eq!(*max_output_tokens, 2000);
            assert_eq!(*reasoning_tokens, None);
            assert!(!err.to_string().contains("reasoning tokens"));
        }
        other => panic!("expected OutputBudgetExhausted, got {other:?}"),
    }
}

#[tokio::test]
async fn caps_oversized_http_error_body_and_scrubs_split_key_end_to_end() {
    let secret = "sk-split-boundary-secret-99999";
    let base_url = spawn_mock(Router::new().route(
        "/v1/chat/completions",
        post(move || async move {
            let mut body = vec![b'x'; 4096 - 12];
            body.extend_from_slice(secret.as_bytes());
            body.extend_from_slice(b" trailing noise beyond 4kib");
            Response::builder()
                .status(StatusCode::BAD_GATEWAY)
                .body(Body::from(body))
                .unwrap()
        }),
    ))
    .await;

    let client = LlmClient::new(LlmConfig::default().with_provider(
        ProviderId::OpenAi,
        ProviderConfig::openai(ApiKey::new(secret).unwrap()).with_base_url(base_url),
    ))
    .unwrap();

    let err = client
        .complete(&CompletionRequest::new(vec![Message::user("hi")]))
        .await
        .unwrap_err();
    match err {
        LlmError::Http { status, body, .. } => {
            assert_eq!(status, 502);
            assert!(body.len() <= 4096);
            assert!(!body.contains("sk-split-bou"));
        }
        other => panic!("expected Http error, got {other:?}"),
    }
}

#[tokio::test]
async fn scrubs_partial_key_when_small_error_body_disconnects_mid_secret() {
    let secret = "sk-interrupted-secret-key-98765";
    let partial = &secret[..secret.len() - 1];
    let payload = format!("upstream rejected {partial}");

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        if let Ok((mut socket, _)) = listener.accept().await {
            let mut buf = [0u8; 1024];
            let _ = socket.read(&mut buf).await;
            let resp = format!(
                "HTTP/1.1 502 Bad Gateway\r\nTransfer-Encoding: chunked\r\n\r\n{:x}\r\n{payload}\r\n",
                payload.len()
            );
            let _ = socket.write_all(resp.as_bytes()).await;
            let _ = socket.flush().await;
            // Drop socket without terminating chunk to simulate disconnect mid-secret.
        }
    });

    let client = LlmClient::new(
        LlmConfig::default().with_provider(
            ProviderId::OpenAi,
            ProviderConfig::openai(ApiKey::new(secret).unwrap())
                .with_base_url(format!("http://{addr}/v1")),
        ),
    )
    .unwrap();

    let err = client
        .complete(&CompletionRequest::new(vec![Message::user("hi")]))
        .await
        .unwrap_err();
    match err {
        LlmError::Http { status, body, .. } => {
            assert_eq!(status, 502);
            assert!(!body.contains("sk-inter"));
            assert_eq!(body, "upstream rejected");
        }
        other => panic!("expected Http error, got {other:?}"),
    }
}

#[tokio::test]
async fn parses_http_date_retry_after_and_clamps_past_dates() {
    let future_date = (chrono::Utc::now() + chrono::TimeDelta::seconds(60))
        .format("%a, %d %b %Y %H:%M:%S GMT")
        .to_string();

    let app = Router::new()
        .route(
            "/future/chat/completions",
            post(move || {
                let date = future_date.clone();
                async move {
                    Response::builder()
                        .status(StatusCode::PAYMENT_REQUIRED)
                        .header(header::RETRY_AFTER, date)
                        .body(Body::from("try later"))
                        .unwrap()
                }
            }),
        )
        .route(
            "/past/chat/completions",
            post(|| async {
                Response::builder()
                    .status(StatusCode::PAYMENT_REQUIRED)
                    .header(header::RETRY_AFTER, "Wed, 21 Oct 2015 07:28:00 GMT")
                    .body(Body::from("past date"))
                    .unwrap()
            }),
        )
        .route(
            "/invalid/chat/completions",
            post(|| async {
                Response::builder()
                    .status(StatusCode::PAYMENT_REQUIRED)
                    .header(header::RETRY_AFTER, "not-a-valid-retry-after")
                    .body(Body::from("invalid date"))
                    .unwrap()
            }),
        );

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let make_client = |path: &str| {
        LlmClient::new(
            LlmConfig::default().with_provider(
                ProviderId::OpenRouter,
                ProviderConfig::openrouter(ApiKey::new("sk-or-test").unwrap())
                    .with_base_url(format!("http://{addr}/{path}")),
            ),
        )
        .unwrap()
    };

    let future_err = make_client("future")
        .complete(&CompletionRequest::new(vec![Message::user("hi")]))
        .await
        .unwrap_err();
    assert!(future_err.is_retryable());
    match future_err {
        LlmError::Http {
            status,
            retry_after: Some(delay),
            ..
        } => {
            assert_eq!(status, 402);
            assert!(delay > Duration::ZERO && delay <= Duration::from_secs(60));
        }
        other => panic!("expected Http 402 with future retry_after, got {other:?}"),
    }

    let past_err = make_client("past")
        .complete(&CompletionRequest::new(vec![Message::user("hi")]))
        .await
        .unwrap_err();
    assert!(past_err.is_retryable());
    match past_err {
        LlmError::Http {
            status,
            retry_after,
            ..
        } => {
            assert_eq!(status, 402);
            assert_eq!(retry_after, Some(Duration::ZERO));
        }
        other => panic!("expected Http 402 with zero retry_after, got {other:?}"),
    }

    let invalid_err = make_client("invalid")
        .complete(&CompletionRequest::new(vec![Message::user("hi")]))
        .await
        .unwrap_err();
    assert!(!invalid_err.is_retryable());
    assert!(matches!(
        invalid_err,
        LlmError::Http {
            status: 402,
            retry_after: None,
            ..
        }
    ));
}

#[tokio::test]
async fn enforces_total_deadline_across_headers_and_body() {
    // 1. Delayed response headers.
    let slow_headers_url = spawn_mock(Router::new().route(
        "/v1/chat/completions",
        post(|| async {
            tokio::time::sleep(Duration::from_millis(300)).await;
            Json(json!({ "choices": [] }))
        }),
    ))
    .await;

    // 2. Immediate headers followed by a stalled chunked body.
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let slow_body_addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        if let Ok((mut socket, _)) = listener.accept().await {
            let mut buf = [0u8; 1024];
            let _ = socket.read(&mut buf).await;
            let _ = socket
                .write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\n\r\n1\r\n{\r\n",
                )
                .await;
            let _ = socket.flush().await;
            tokio::time::sleep(Duration::from_millis(300)).await;
        }
    });
    let slow_body_url = format!("http://{slow_body_addr}/v1");

    for (label, base_url) in [
        ("slow-headers", slow_headers_url),
        ("slow-body", slow_body_url),
    ] {
        let client = LlmClient::new(LlmConfig::default().with_provider(
            ProviderId::OpenAi,
            ProviderConfig::openai(ApiKey::new("sk-timeout").unwrap()).with_base_url(base_url),
        ))
        .unwrap();
        let err = client
            .complete(
                &CompletionRequest::new(vec![Message::user("hi")])
                    .timeout(Duration::from_millis(80)),
            )
            .await
            .unwrap_err();
        assert!(
            matches!(err, LlmError::Timeout { .. }),
            "case {label}: {err:?}"
        );
    }
}

#[derive(Debug, serde::Deserialize, PartialEq, Eq)]
struct JournalSummary {
    mood: String,
    highlights: Vec<String>,
}

#[tokio::test]
async fn complete_json_openrouter_merges_provider_and_enforces_stop_and_schema() {
    let capture = Capture::default();
    let app = Router::new()
        .route(
            "/ok/chat/completions",
            post(
                |State(cap): State<Capture>, Json(body): Json<Value>| async move {
                    *cap.body.lock().unwrap() = Some(body);
                    Json(json!({
                        "model": "openai/gpt-4.1-mini",
                        "choices": [{
                            "message": {
                                "role": "assistant",
                                "content": "{\"mood\":\"calm\",\"highlights\":[\"walked outside\"]}"
                            },
                            "finish_reason": "stop"
                        }],
                        "usage": { "prompt_tokens": 20, "completion_tokens": 15, "total_tokens": 35 }
                    }))
                },
            ),
        )
        .route(
            "/truncated/chat/completions",
            post(|| async {
                Json(json!({
                    "model": "openai/o3",
                    "choices": [{
                        "message": { "role": "assistant", "content": "{\"mood\":\"ca" },
                        "finish_reason": "length"
                    }],
                    "usage": {
                        "prompt_tokens": 20,
                        "completion_tokens": 4000,
                        "total_tokens": 4020,
                        "completion_tokens_details": { "reasoning_tokens": 3990 }
                    }
                }))
            }),
        )
        .route(
            "/truncated-empty/chat/completions",
            post(|| async {
                Json(json!({
                    "model": "openai/o3",
                    "choices": [{
                        "message": { "role": "assistant", "content": null },
                        "finish_reason": "length"
                    }],
                    "usage": {
                        "prompt_tokens": 20,
                        "completion_tokens": 4000,
                        "total_tokens": 4020,
                        "completion_tokens_details": { "reasoning_tokens": 4000 }
                    }
                }))
            }),
        )
        .route(
            "/bad-json/chat/completions",
            post(|| async {
                Json(json!({
                    "model": "openai/gpt-4.1-mini",
                    "choices": [{
                        "message": { "role": "assistant", "content": "\"sk-or-json\"" },
                        "finish_reason": "stop"
                    }]
                }))
            }),
        )
        .route(
            "/missing-finish/chat/completions",
            post(|| async {
                Json(json!({
                    "model": "openai/gpt-4.1-mini",
                    "choices": [{
                        "message": {
                            "role": "assistant",
                            "content": "{\"mood\":\"calm\",\"highlights\":[]}"
                        }
                    }]
                }))
            }),
        )
        .route(
            "/null-finish/chat/completions",
            post(|| async {
                Json(json!({
                    "model": "openai/gpt-4.1-mini",
                    "choices": [{
                        "message": {
                            "role": "assistant",
                            "content": "{\"mood\":\"calm\",\"highlights\":[]}"
                        },
                        "finish_reason": null
                    }]
                }))
            }),
        )
        .route(
            "/empty-finish/chat/completions",
            post(|| async {
                Json(json!({
                    "model": "openai/gpt-4.1-mini",
                    "choices": [{
                        "message": {
                            "role": "assistant",
                            "content": "{\"mood\":\"calm\",\"highlights\":[]}"
                        },
                        "finish_reason": ""
                    }]
                }))
            }),
        )
        .with_state(capture.clone());

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let schema = JsonSchema::new(
        "journal_summary",
        json!({
            "type": "object",
            "additionalProperties": false,
            "required": ["mood", "highlights"],
            "properties": {
                "mood": { "type": "string" },
                "highlights": { "type": "array", "items": { "type": "string" } }
            }
        }),
    )
    .with_description("Structured journal summary");

    let make_client = |path: &str| {
        LlmClient::new(
            LlmConfig::default().with_provider(
                ProviderId::OpenRouter,
                ProviderConfig::openrouter(ApiKey::new("sk-or-json").unwrap())
                    .with_base_url(format!("http://{addr}/{path}")),
            ),
        )
        .unwrap()
    };

    // Valid structured completion preserves caller extra_body.provider fields while inserting
    // require_parameters=true.
    let req = CompletionRequest::new(vec![Message::user("Summarize")])
        .extra_param("provider", json!({ "zdr": true, "only": ["openai"] }));
    let res: super::StructuredCompletion<JournalSummary> = make_client("ok")
        .complete_json(&req, &schema)
        .await
        .unwrap();
    assert_eq!(
        res.value,
        JournalSummary {
            mood: "calm".into(),
            highlights: vec!["walked outside".into()],
        }
    );
    let sent = capture.body();
    assert_eq!(
        sent["provider"],
        json!({ "zdr": true, "only": ["openai"], "require_parameters": true })
    );
    assert_eq!(sent["response_format"]["type"], json!("json_schema"));
    assert_eq!(
        sent["response_format"]["json_schema"]["name"],
        json!("journal_summary")
    );
    assert_eq!(
        sent["response_format"]["json_schema"]["strict"],
        json!(true)
    );

    // Explicit require_parameters=false conflicts with structured output before HTTP.
    let conflict_req = CompletionRequest::new(vec![Message::user("Summarize")])
        .extra_param("provider", json!({ "require_parameters": false }));
    let err = make_client("ok")
        .complete_json::<JournalSummary>(&conflict_req, &schema)
        .await
        .unwrap_err();
    assert!(matches!(err, LlmError::InvalidRequest(_)));

    // Invalid schema name or non-object schema rejected before HTTP.
    let bad_schema = JsonSchema::new("bad name!", json!({ "type": "object" }));
    assert!(matches!(
        make_client("ok")
            .complete_json::<JournalSummary>(
                &CompletionRequest::new(vec![Message::user("hi")]),
                &bad_schema
            )
            .await
            .unwrap_err(),
        LlmError::InvalidRequest(_)
    ));

    // Truncated JSON (finish_reason=length) returns IncompleteStructuredOutput with reasoning count.
    let trunc_err = make_client("truncated")
        .complete_json::<JournalSummary>(
            &CompletionRequest::new(vec![Message::user("hi")]).max_output_tokens(4000),
            &schema,
        )
        .await
        .unwrap_err();
    assert!(matches!(
        trunc_err,
        LlmError::IncompleteStructuredOutput {
            finish_reason: Some(FinishReason::Length),
            max_output_tokens: 4000,
            reasoning_tokens: Some(3990),
            ..
        }
    ));

    // Empty length-truncated response (e.g., reasoning budget exhausted) also returns
    // IncompleteStructuredOutput for structured calls while prose keeps OutputBudgetExhausted.
    let empty_trunc_err = make_client("truncated-empty")
        .complete_json::<JournalSummary>(
            &CompletionRequest::new(vec![Message::user("hi")]).max_output_tokens(4000),
            &schema,
        )
        .await
        .unwrap_err();
    assert!(matches!(
        empty_trunc_err,
        LlmError::IncompleteStructuredOutput {
            finish_reason: Some(FinishReason::Length),
            max_output_tokens: 4000,
            reasoning_tokens: Some(4000),
            ..
        }
    ));
    let prose_exhausted = make_client("truncated-empty")
        .complete(&CompletionRequest::new(vec![Message::user("hi")]).max_output_tokens(4000))
        .await
        .unwrap_err();
    assert!(matches!(
        prose_exhausted,
        LlmError::OutputBudgetExhausted {
            max_output_tokens: 4000,
            reasoning_tokens: Some(4000),
            ..
        }
    ));

    // Missing, null, or empty finish_reason is rejected for structured output even with valid JSON,
    // while prose complete() preserves the FinishReason::Stop fallback.
    for path in ["missing-finish", "null-finish", "empty-finish"] {
        let missing_err = make_client(path)
            .complete_json::<JournalSummary>(
                &CompletionRequest::new(vec![Message::user("hi")]),
                &schema,
            )
            .await
            .unwrap_err();
        assert!(
            matches!(
                missing_err,
                LlmError::IncompleteStructuredOutput {
                    finish_reason: None,
                    ..
                }
            ),
            "case {path}: {missing_err:?}"
        );
        assert!(missing_err.to_string().contains("finish_reason=missing"));

        let prose = make_client(path)
            .complete(&CompletionRequest::new(vec![Message::user("hi")]))
            .await
            .unwrap();
        assert_eq!(prose.finish_reason, FinishReason::Stop);
    }

    // Malformed JSON despite finish_reason=stop returns scrubbed InvalidStructuredOutput.
    let bad_json_err = make_client("bad-json")
        .complete_json::<JournalSummary>(
            &CompletionRequest::new(vec![Message::user("hi")]),
            &schema,
        )
        .await
        .unwrap_err();
    match &bad_json_err {
        LlmError::InvalidStructuredOutput { message, .. } => {
            assert!(!message.contains("sk-or-json"));
            assert!(message.contains("[REDACTED]"));
        }
        other => panic!("expected InvalidStructuredOutput, got {other:?}"),
    }
}

#[test]
fn sse_parser_handles_byte_by_byte_multibyte_utf8_crlf_and_comments() {
    let raw = concat!(
        ": OPENROUTER PROCESSING\r\n",
        "\r\n",
        "event: message\r\n",
        "data: {\"text\":\"hi 🎉\"}\r\n",
        "\r\n",
        "data: line1\n",
        "data: line2\n",
        "\n",
        "data: cr-only\r\r",
        "data: [DONE]\r\n",
        "\r\n",
    );

    let mut parser = SseParser::default();
    let mut frames = Vec::new();
    for &byte in raw.as_bytes() {
        parser.push_bytes(&[byte]).unwrap();
        while let Some(frame) = parser.pop_frame() {
            frames.push(frame);
        }
    }

    assert_eq!(
        frames,
        vec![
            SseFrame::Data("{\"text\":\"hi 🎉\"}".into()),
            SseFrame::Data("line1\nline2".into()),
            SseFrame::Data("cr-only".into()),
            SseFrame::Done,
        ]
    );

    // A leading UTF-8 BOM split across chunks is stripped on the first line only.
    let mut bom_parser = SseParser::default();
    let bom_stream = concat!(
        "\u{FEFF}data: first\n\n",
        "\u{FEFF}data: ignored-second-bom\n\n",
        "data: [DONE]\n\n",
    );
    let mut bom_frames = Vec::new();
    for &byte in bom_stream.as_bytes() {
        bom_parser.push_bytes(&[byte]).unwrap();
        while let Some(frame) = bom_parser.pop_frame() {
            bom_frames.push(frame);
        }
    }
    assert_eq!(
        bom_frames,
        vec![SseFrame::Data("first".into()), SseFrame::Done]
    );

    // Oversized SSE event (> 1 MiB) is rejected instead of growing unboundedly.
    let mut oversized = SseParser::default();
    let chunk = vec![b'a'; 1024 * 1024 + 16];
    assert!(oversized.push_bytes(&chunk).is_err());

    // Repeated empty `data:\n` lines also count toward the 1 MiB event cap.
    let mut empty_flood = SseParser::default();
    let flood_batch = b"data:\n".repeat(1024);
    let mut rejected = false;
    for _ in 0..1026 {
        if empty_flood.push_bytes(&flood_batch).is_err() {
            rejected = true;
            break;
        }
    }
    assert!(rejected);
}

#[tokio::test]
async fn stream_collects_deltas_late_usage_and_errors_on_premature_eof_or_late_failure() {
    let secret = "sk-stream-secret";
    let capture = Capture::default();
    let app = Router::new()
        .route(
            "/ok/chat/completions",
            post(
                |State(cap): State<Capture>, headers: HeaderMap, Json(body): Json<Value>| async move {
                    *cap.headers.lock().unwrap() = headers
                        .iter()
                        .filter_map(|(k, v)| {
                            Some((k.as_str().to_string(), v.to_str().ok()?.to_string()))
                        })
                        .collect();
                    *cap.body.lock().unwrap() = Some(body);
                    let sse = concat!(
                        ": OPENROUTER PROCESSING\n\n",
                        "data: {\"model\":\"gpt-5\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"Hello \"}}]}\n\n",
                        "data: {\"model\":\"gpt-5\",\"choices\":[{\"index\":1,\"delta\":{\"content\":\"IGNORE ME\"},\"finish_reason\":\"length\"}]}\n\n",
                        "data: {\"model\":\"gpt-5\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"world 🎉\"},\"finish_reason\":\"stop\"}]}\n\n",
                        "data: {\"model\":\"gpt-5\",\"choices\":[],\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":25,\"total_tokens\":35,\"completion_tokens_details\":{\"reasoning_tokens\":5}}}\n\n",
                        "data: [DONE]\n\n"
                    );
                    Response::builder()
                        .status(StatusCode::OK)
                        .header(header::CONTENT_TYPE, "text/event-stream")
                        .body(Body::from(sse))
                        .unwrap()
                },
            ),
        )
        .route(
            "/eof/chat/completions",
            post(|| async {
                let sse = "data: {\"model\":\"gpt-5\",\"choices\":[{\"delta\":{\"content\":\"partial\"}}]}\n\n";
                Response::builder()
                    .status(StatusCode::OK)
                    .header(header::CONTENT_TYPE, "text/event-stream")
                    .body(Body::from(sse))
                    .unwrap()
            }),
        )
        .route(
            "/late-error/chat/completions",
            post(move || async move {
                let sse = format!(
                    "data: {{\"model\":\"gpt-5\",\"choices\":[{{\"delta\":{{\"content\":\"partial\"}}}}]}}\n\n\
                     data: {{\"error\":{{\"code\":503,\"message\":\"provider failed for {secret}\"}}}}\n\n"
                );
                Response::builder()
                    .status(StatusCode::OK)
                    .header(header::CONTENT_TYPE, "text/event-stream")
                    .body(Body::from(sse))
                    .unwrap()
            }),
        )
        .route(
            "/late-refusal/chat/completions",
            post(|| async {
                let sse = concat!(
                    "data: {\"model\":\"gpt-5\",\"choices\":[{\"delta\":{\"refusal\":\"Cannot \"}}]}\n\n",
                    "data: {\"model\":\"gpt-5\",\"choices\":[{\"delta\":{\"refusal\":\"comply.\"},\"finish_reason\":\"stop\"}]}\n\n",
                    "data: [DONE]\n\n"
                );
                Response::builder()
                    .status(StatusCode::OK)
                    .header(header::CONTENT_TYPE, "text/event-stream")
                    .body(Body::from(sse))
                    .unwrap()
            }),
        )
        .route(
            "/delta-then-bad-utf8/chat/completions",
            post(|| async {
                let mut payload =
                    b"data: {\"model\":\"gpt-5\",\"choices\":[{\"delta\":{\"content\":\"before error\"}}]}\n\n"
                        .to_vec();
                payload.extend_from_slice(b"data: \xff\xfe\n\n");
                Response::builder()
                    .status(StatusCode::OK)
                    .header(header::CONTENT_TYPE, "text/event-stream")
                    .body(Body::from(payload))
                    .unwrap()
            }),
        )
        .with_state(capture.clone());

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let make_client = |path: &str| {
        LlmClient::new(
            LlmConfig::default().with_provider(
                ProviderId::OpenAi,
                ProviderConfig::openai(ApiKey::new(secret).unwrap())
                    .with_base_url(format!("http://{addr}/{path}")),
            ),
        )
        .unwrap()
    };

    // Full stream yields deltas and Completed with late usage-only chunk data, ignoring index != 0.
    let mut stream = make_client("ok")
        .stream(&CompletionRequest::new(vec![Message::user("hi")]))
        .await
        .unwrap();
    assert!(!format!("{stream:?}").contains(secret));
    let mut events = Vec::new();
    while let Some(ev) = stream.next().await {
        events.push(ev.unwrap());
    }
    assert_eq!(events.len(), 3);
    assert_eq!(events[0], StreamEvent::Delta("Hello ".into()));
    assert_eq!(events[1], StreamEvent::Delta("world 🎉".into()));
    match &events[2] {
        StreamEvent::Completed {
            model,
            finish_reason,
            usage,
            ..
        } => {
            assert_eq!(model, "gpt-5");
            assert_eq!(*finish_reason, FinishReason::Stop);
            let usage = usage.expect("late usage chunk preserved");
            assert_eq!(usage.total_tokens, 35);
            assert_eq!(usage.reasoning_tokens, Some(5));
        }
        other => panic!("expected Completed, got {other:?}"),
    }
    assert_eq!(
        capture.header("accept").as_deref(),
        Some("text/event-stream")
    );
    let sent = capture.body();
    assert_eq!(sent["stream"], json!(true));
    assert_eq!(sent["stream_options"], json!({ "include_usage": true }));

    // EOF before [DONE] returns retryable StreamIncomplete even after partial deltas.
    let eof_err = make_client("eof")
        .stream(&CompletionRequest::new(vec![Message::user("hi")]))
        .await
        .unwrap()
        .collect()
        .await
        .unwrap_err();
    assert!(eof_err.is_retryable());
    assert!(matches!(eof_err, LlmError::StreamIncomplete { .. }));

    // Late in-band error after text surfaces scrubbed retryable Provider error.
    let late_err = make_client("late-error")
        .stream(&CompletionRequest::new(vec![Message::user("hi")]))
        .await
        .unwrap()
        .collect()
        .await
        .unwrap_err();
    assert!(late_err.is_retryable());
    match late_err {
        LlmError::Provider { code, message, .. } => {
            assert_eq!(code, Some(503));
            assert!(!message.contains(secret));
            assert!(message.contains("[REDACTED]"));
        }
        other => panic!("expected Provider error, got {other:?}"),
    }

    // Streamed refusal fragments accumulate into LlmError::Refusal.
    let refusal_err = make_client("late-refusal")
        .stream(&CompletionRequest::new(vec![Message::user("hi")]))
        .await
        .unwrap()
        .collect()
        .await
        .unwrap_err();
    match refusal_err {
        LlmError::Refusal { refusal, .. } => assert_eq!(refusal, "Cannot comply."),
        other => panic!("expected Refusal error, got {other:?}"),
    }

    // Valid frames parsed before a later error in the same HTTP chunk are yielded in order first.
    let mut mixed_stream = make_client("delta-then-bad-utf8")
        .stream(&CompletionRequest::new(vec![Message::user("hi")]))
        .await
        .unwrap();
    assert_eq!(
        mixed_stream.next().await.unwrap().unwrap(),
        StreamEvent::Delta("before error".into())
    );
    assert!(matches!(
        mixed_stream.next().await.unwrap().unwrap_err(),
        LlmError::Provider { .. }
    ));
    assert!(mixed_stream.next().await.is_none());
}

#[tokio::test]
async fn stream_keepalives_cannot_bypass_total_deadline_and_drop_closes_stream() {
    // 1. Continuous keepalive comments past deadline still hit LlmError::Timeout.
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let keepalive_addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        if let Ok((mut socket, _)) = listener.accept().await {
            let mut buf = [0u8; 1024];
            let _ = socket.read(&mut buf).await;
            let _ = socket
                .write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\n\r\n",
                )
                .await;
            for _ in 0..20 {
                let chunk = b"19\r\n: OPENROUTER PROCESSING\n\n\r\n";
                if socket.write_all(chunk).await.is_err() {
                    break;
                }
                let _ = socket.flush().await;
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        }
    });

    let client = LlmClient::new(
        LlmConfig::default().with_provider(
            ProviderId::OpenRouter,
            ProviderConfig::openrouter(ApiKey::new("sk-keepalive").unwrap())
                .with_base_url(format!("http://{keepalive_addr}/v1")),
        ),
    )
    .unwrap();
    let mut stream = client
        .stream(
            &CompletionRequest::new(vec![Message::user("hi")]).timeout(Duration::from_millis(90)),
        )
        .await
        .unwrap();
    let err = stream.next().await.unwrap().unwrap_err();
    assert!(matches!(err, LlmError::Timeout { .. }), "got {err:?}");

    // 2. Dropping CompletionStream early closes the underlying HTTP connection.
    let closed = Arc::new(tokio::sync::Notify::new());
    let closed_server = closed.clone();
    let drop_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let drop_addr = drop_listener.local_addr().unwrap();
    tokio::spawn(async move {
        if let Ok((mut socket, _)) = drop_listener.accept().await {
            let mut buf = [0u8; 1024];
            let _ = socket.read(&mut buf).await;
            let _ = socket
                .write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\n\r\n",
                )
                .await;
            let delta = b"data: {\"model\":\"gpt-5\",\"choices\":[{\"delta\":{\"content\":\"first\"}}]}\n\n";
            let frame = format!("{:x}\r\n", delta.len());
            let _ = socket.write_all(frame.as_bytes()).await;
            let _ = socket.write_all(delta).await;
            let _ = socket.write_all(b"\r\n").await;
            let _ = socket.flush().await;

            // Wait for peer close (either write failure or read EOF).
            let mut probe = [0u8; 16];
            loop {
                tokio::select! {
                    res = socket.read(&mut probe) => {
                        if matches!(res, Ok(0) | Err(_)) {
                            closed_server.notify_one();
                            break;
                        }
                    }
                    _ = tokio::time::sleep(Duration::from_millis(20)) => {
                        if socket.write_all(b"2\r\n:\n\r\n").await.is_err() {
                            closed_server.notify_one();
                            break;
                        }
                    }
                }
            }
        }
    });

    let drop_client = LlmClient::new(
        LlmConfig::default().with_provider(
            ProviderId::OpenAi,
            ProviderConfig::openai(ApiKey::new("sk-drop").unwrap())
                .with_base_url(format!("http://{drop_addr}/v1")),
        ),
    )
    .unwrap();
    let mut drop_stream = drop_client
        .stream(&CompletionRequest::new(vec![Message::user("hi")]))
        .await
        .unwrap();
    assert_eq!(
        drop_stream.next().await.unwrap().unwrap(),
        StreamEvent::Delta("first".into())
    );
    drop(drop_stream);

    tokio::time::timeout(Duration::from_secs(2), closed.notified())
        .await
        .expect("server should observe connection close when CompletionStream is dropped");
}

#[tokio::test]
async fn response_schema_on_request_maps_wire_validates_resolve_and_rejects_stream() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let capture = Capture::default();
    let hits = Arc::new(AtomicUsize::new(0));

    let app = Router::new()
        .route(
            "/ok/chat/completions",
            post({
                let hits = Arc::clone(&hits);
                move |State(cap): State<Capture>, Json(body): Json<Value>| {
                    let hits = Arc::clone(&hits);
                    async move {
                        hits.fetch_add(1, Ordering::SeqCst);
                        *cap.body.lock().unwrap() = Some(body);
                        (
                            StatusCode::OK,
                            Json(json!({
                                "model": "gpt-4.1-mini",
                                "choices": [{
                                    "message": { "content": r#"{"mood":"focused","highlights":["shipped"]}"# },
                                    "finish_reason": "stop"
                                }],
                                "usage": { "prompt_tokens": 10, "completion_tokens": 8, "total_tokens": 18 }
                            })),
                        )
                    }
                }
            }),
        )
        .route(
            "/truncated/chat/completions",
            post({
                let hits = Arc::clone(&hits);
                move |State(cap): State<Capture>, Json(body): Json<Value>| {
                    let hits = Arc::clone(&hits);
                    async move {
                        hits.fetch_add(1, Ordering::SeqCst);
                        *cap.body.lock().unwrap() = Some(body);
                        (
                            StatusCode::OK,
                            Json(json!({
                                "model": "gpt-4.1-mini",
                                "choices": [{
                                    "message": { "content": r#"{"mood":"foc"# },
                                    "finish_reason": "length"
                                }]
                            })),
                        )
                    }
                }
            }),
        )
        .with_state(capture.clone());

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let schema = JsonSchema::new(
        "journal_entry",
        json!({
            "type": "object",
            "additionalProperties": false,
            "required": ["mood", "highlights"],
            "properties": {
                "mood": { "type": "string" },
                "highlights": { "type": "array", "items": { "type": "string" } }
            }
        }),
    )
    .with_description("Structured journal entry");

    let openai = LlmClient::new(
        LlmConfig::default().with_provider(
            ProviderId::OpenAi,
            ProviderConfig::openai(ApiKey::new("sk-openai").unwrap())
                .with_base_url(format!("http://{addr}/ok")),
        ),
    )
    .unwrap();

    let openrouter = LlmClient::new(
        LlmConfig::default().with_provider(
            ProviderId::OpenRouter,
            ProviderConfig::openrouter(ApiKey::new("sk-openrouter").unwrap())
                .with_base_url(format!("http://{addr}/ok")),
        ),
    )
    .unwrap();

    // Invalid schema is rejected offline in resolve().
    let bad_schema = JsonSchema::new("bad name!", json!({ "type": "object" }));
    assert!(matches!(
        openai
            .resolve(&CompletionRequest::new(vec![Message::user("hi")]).response_schema(bad_schema))
            .unwrap_err(),
        LlmError::InvalidRequest(_)
    ));

    // OpenRouter resolve() rejects false, null, and non-bool require_parameters when structured,
    // while allowing require_parameters=false on unstructured requests.
    for conflicting in [json!(false), json!(null), json!("true")] {
        let err = openrouter
            .resolve(
                &CompletionRequest::new(vec![Message::user("hi")])
                    .response_schema(schema.clone())
                    .extra_param("provider", json!({ "require_parameters": conflicting })),
            )
            .unwrap_err();
        assert!(matches!(err, LlmError::InvalidRequest(_)));
    }
    openrouter
        .resolve(
            &CompletionRequest::new(vec![Message::user("hi")])
                .response_schema(schema.clone())
                .extra_param("provider", json!({ "require_parameters": true })),
        )
        .expect("structured request may explicitly pass require_parameters=true");
    openrouter
        .resolve(
            &CompletionRequest::new(vec![Message::user("hi")])
                .extra_param("provider", json!({ "require_parameters": false })),
        )
        .expect("unstructured request may explicitly pass require_parameters=false");

    // stream() rejects response_schema before issuing any HTTP call.
    let stream_err = openai
        .stream(&CompletionRequest::new(vec![Message::user("hi")]).response_schema(schema.clone()))
        .await
        .unwrap_err();
    assert!(matches!(stream_err, LlmError::InvalidRequest(_)));
    assert_eq!(hits.load(Ordering::SeqCst), 0);

    // complete_json rejects mismatched request.response_schema before HTTP.
    let other_schema = JsonSchema::new("other_schema", json!({ "type": "object" }));
    let mismatch_err = openai
        .complete_json::<Value>(
            &CompletionRequest::new(vec![Message::user("hi")]).response_schema(other_schema),
            &schema,
        )
        .await
        .unwrap_err();
    assert!(matches!(mismatch_err, LlmError::InvalidRequest(_)));
    assert_eq!(hits.load(Ordering::SeqCst), 0);

    // OpenAI complete() with response_schema sends response_format and no provider key.
    let openai_completion = openai
        .complete(
            &CompletionRequest::new(vec![Message::user("hi")]).response_schema(schema.clone()),
        )
        .await
        .unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&openai_completion.text).unwrap()["mood"],
        json!("focused")
    );
    let sent_openai = capture.body();
    assert!(sent_openai.get("provider").is_none());
    assert_eq!(
        sent_openai["response_format"],
        json!({
            "type": "json_schema",
            "json_schema": {
                "name": "journal_entry",
                "description": "Structured journal entry",
                "strict": true,
                "schema": schema.schema
            }
        })
    );

    // OpenRouter complete() with response_schema merges provider.require_parameters=true.
    let or_req = CompletionRequest::new(vec![Message::user("hi")])
        .response_schema(schema.clone())
        .extra_param("provider", json!({ "order": ["openai"] }));
    let or_completion = openrouter.complete(&or_req).await.unwrap();
    assert_eq!(or_completion.finish_reason, FinishReason::Stop);
    let sent_or = capture.body();
    assert_eq!(
        sent_or["provider"],
        json!({ "order": ["openai"], "require_parameters": true })
    );
    assert_eq!(sent_or["response_format"]["type"], json!("json_schema"));

    // complete_json accepts a request that already carries the identical response_schema.
    let typed = openrouter
        .complete_json::<Value>(&or_req, &schema)
        .await
        .unwrap();
    assert_eq!(typed.value["mood"], json!("focused"));

    // complete() with response_schema enforces finish_reason == Stop.
    let trunc_client = LlmClient::new(
        LlmConfig::default().with_provider(
            ProviderId::OpenAi,
            ProviderConfig::openai(ApiKey::new("sk-openai").unwrap())
                .with_base_url(format!("http://{addr}/truncated")),
        ),
    )
    .unwrap();
    let trunc_err = trunc_client
        .complete(
            &CompletionRequest::new(vec![Message::user("hi")])
                .max_output_tokens(2000)
                .response_schema(schema),
        )
        .await
        .unwrap_err();
    assert!(matches!(
        trunc_err,
        LlmError::IncompleteStructuredOutput {
            finish_reason: Some(FinishReason::Length),
            max_output_tokens: 2000,
            ..
        }
    ));
}

#[tokio::test]
async fn completer_trait_supports_arc_dyn_decorator_stub_and_tokio_spawn() {
    use super::{Completer, Completion, CompletionFuture};

    struct StubCompleter;

    impl Completer for StubCompleter {
        fn complete<'a>(&'a self, req: &'a CompletionRequest) -> CompletionFuture<'a> {
            Box::pin(async move {
                let text = match &req.response_schema {
                    Some(schema) => json!({ "stubSchema": schema.name }).to_string(),
                    None => "stub prose".to_string(),
                };
                Ok(Completion {
                    provider: ProviderId::OpenAi,
                    model: req.model.clone().unwrap_or_else(|| "stub-model".into()),
                    text,
                    finish_reason: FinishReason::Stop,
                    usage: None,
                })
            })
        }
    }

    #[derive(Debug)]
    struct RecordedCall {
        schema_name: Option<String>,
        ok: bool,
    }

    struct RecordingCompleter {
        inner: Arc<dyn Completer>,
        calls: Arc<Mutex<Vec<RecordedCall>>>,
    }

    impl Completer for RecordingCompleter {
        fn complete<'a>(&'a self, req: &'a CompletionRequest) -> CompletionFuture<'a> {
            Box::pin(async move {
                let res = self.inner.complete(req).await;
                self.calls.lock().unwrap().push(RecordedCall {
                    schema_name: req.response_schema.as_ref().map(|s| s.name.clone()),
                    ok: res.is_ok(),
                });
                res
            })
        }
    }

    // 1. Credential-free stub behind Arc<dyn Completer> works across tokio::spawn (Send + Sync).
    let stub: Arc<dyn Completer> = Arc::new(StubCompleter);
    let schema = JsonSchema::new("stub_out", json!({ "type": "object" }));
    let spawned = tokio::spawn({
        let completer = Arc::clone(&stub);
        let req = CompletionRequest::new(vec![Message::user("hi")]).response_schema(schema.clone());
        async move { completer.complete(&req).await }
    })
    .await
    .unwrap()
    .unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&spawned.text).unwrap(),
        json!({ "stubSchema": "stub_out" })
    );

    // 2. Decorator wrapping real LlmClient records structured success and provider errors,
    // and direct LlmClient::complete still resolves cleanly with Completer in scope.
    let app = Router::new()
        .route(
            "/ok/chat/completions",
            post(|| async {
                (
                    StatusCode::OK,
                    Json(json!({
                        "model": "gpt-4.1-mini",
                        "choices": [{
                            "message": { "content": r#"{"ok":true}"# },
                            "finish_reason": "stop"
                        }]
                    })),
                )
            }),
        )
        .route(
            "/fail/chat/completions",
            post(|| async { (StatusCode::BAD_GATEWAY, "upstream unavailable") }),
        );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let ok_client = LlmClient::new(
        LlmConfig::default().with_provider(
            ProviderId::OpenAi,
            ProviderConfig::openai(ApiKey::new("sk-real").unwrap())
                .with_base_url(format!("http://{addr}/ok")),
        ),
    )
    .unwrap();

    // Inherent LlmClient::complete remains directly callable with Completer imported.
    let direct = ok_client
        .complete(&CompletionRequest::new(vec![Message::user("direct")]))
        .await
        .unwrap();
    assert_eq!(direct.text, r#"{"ok":true}"#);

    let calls = Arc::new(Mutex::new(Vec::new()));
    let decorated_ok: Arc<dyn Completer> = Arc::new(RecordingCompleter {
        inner: Arc::new(ok_client),
        calls: Arc::clone(&calls),
    });
    let res = decorated_ok
        .complete(&CompletionRequest::new(vec![Message::user("hi")]).response_schema(schema))
        .await
        .unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&res.text).unwrap(),
        json!({ "ok": true })
    );

    let fail_client = LlmClient::new(
        LlmConfig::default().with_provider(
            ProviderId::OpenAi,
            ProviderConfig::openai(ApiKey::new("sk-real").unwrap())
                .with_base_url(format!("http://{addr}/fail")),
        ),
    )
    .unwrap();
    let decorated_fail: Arc<dyn Completer> = Arc::new(RecordingCompleter {
        inner: Arc::new(fail_client),
        calls: Arc::clone(&calls),
    });
    let err = decorated_fail
        .complete(&CompletionRequest::new(vec![Message::user("fail")]))
        .await
        .unwrap_err();
    assert!(matches!(err, LlmError::Http { status: 502, .. }));

    let recorded = calls.lock().unwrap();
    assert_eq!(recorded.len(), 2);
    assert_eq!(recorded[0].schema_name.as_deref(), Some("stub_out"));
    assert!(recorded[0].ok);
    assert_eq!(recorded[1].schema_name, None);
    assert!(!recorded[1].ok);
}

#[tokio::test]
async fn array_content_parts_extract_visible_text_for_blocking_and_streaming() {
    let base_url = spawn_mock(
        Router::new().nest(
            "/v1",
            Router::new()
                .route(
                    "/blocking/chat/completions",
                    post(|| async {
                        Json(json!({
                            "model": "google/gemini-test",
                            "choices": [{
                                "finish_reason": "stop",
                                "message": {
                                    "role": "assistant",
                                    "reasoning": { "unexpected": "object shape" },
                                    "reasoning_details": { "also": "not an array" },
                                    "content": [
                                        { "type": "thinking", "text": "private scratchpad" },
                                        { "type": 123, "text": "ignored non-string type" },
                                        { "type": "text", "text": "Hello " },
                                        { "type": "output_text", "text": "world" },
                                        { "text": "!" }
                                    ]
                                }
                            }],
                            "usage": {
                                "prompt_tokens": 5,
                                "completion_tokens": 2,
                                "total_tokens": 7,
                                "reasoning_tokens": "non-numeric-provider-quirk"
                            }
                        }))
                    }),
                )
                .route(
                    "/streaming/chat/completions",
                    post(|| async {
                        let sse = concat!(
                            "data: {\"model\":\"google/gemini-test\",\"choices\":[{\"index\":0,\"delta\":{\"content\":[{\"type\":\"thinking\",\"text\":\"hidden\"},{\"type\":\"text\",\"text\":\"Hello \"}]}}]}\n\n",
                            "data: {\"model\":\"google/gemini-test\",\"choices\":[{\"index\":0,\"delta\":{\"content\":[{\"type\":\"output_text\",\"text\":\"stream\"}]},\"finish_reason\":\"stop\"}]}\n\n",
                            "data: [DONE]\n\n"
                        );
                        Response::builder()
                            .status(StatusCode::OK)
                            .header(header::CONTENT_TYPE, "text/event-stream")
                            .body(Body::from(sse))
                            .unwrap()
                    }),
                )
                .route(
                    "/streaming-refusal-part/chat/completions",
                    post(|| async {
                        let sse = concat!(
                            "data: {\"model\":\"openai/gpt-test\",\"choices\":[{\"index\":0,\"delta\":{\"content\":[{\"type\":\"refusal\",\"refusal\":\"Cannot \"}]}}]}\n\n",
                            "data: {\"model\":\"openai/gpt-test\",\"choices\":[{\"index\":0,\"delta\":{\"content\":[{\"type\":\"refusal\",\"refusal\":\"comply for sk-or-test\"}]},\"finish_reason\":\"stop\"}]}\n\n",
                            "data: [DONE]\n\n"
                        );
                        Response::builder()
                            .status(StatusCode::OK)
                            .header(header::CONTENT_TYPE, "text/event-stream")
                            .body(Body::from(sse))
                            .unwrap()
                    }),
                )
                .route(
                    "/refusal-part/chat/completions",
                    post(|| async {
                        Json(json!({
                            "model": "openai/gpt-test",
                            "choices": [{
                                "finish_reason": "stop",
                                "message": {
                                    "role": "assistant",
                                    "content": [
                                        { "type": "refusal", "refusal": "Cannot comply for sk-or-test" }
                                    ]
                                }
                            }]
                        }))
                    }),
                ),
        ),
    )
    .await;

    let make_client = |prefix: &str| {
        LlmClient::new(
            LlmConfig::default().with_provider(
                ProviderId::OpenRouter,
                ProviderConfig::openrouter(ApiKey::new("sk-or-test").unwrap())
                    .with_base_url(format!("{base_url}/{prefix}")),
            ),
        )
        .unwrap()
    };

    let blocking = make_client("blocking")
        .complete(&CompletionRequest::new(vec![Message::user("hi")]))
        .await
        .unwrap();
    assert_eq!(blocking.text, "Hello world!");
    assert_eq!(blocking.usage.and_then(|u| u.reasoning_tokens), None);

    let streamed = make_client("streaming")
        .stream(&CompletionRequest::new(vec![Message::user("hi")]))
        .await
        .unwrap()
        .collect()
        .await
        .unwrap();
    assert_eq!(streamed.text, "Hello stream");

    let stream_refusal = make_client("streaming-refusal-part")
        .stream(&CompletionRequest::new(vec![Message::user("hi")]))
        .await
        .unwrap()
        .collect()
        .await
        .unwrap_err();
    match stream_refusal {
        LlmError::Refusal { refusal, .. } => {
            assert_eq!(refusal, "Cannot comply for [REDACTED]");
        }
        other => panic!("expected Refusal, got {other:?}"),
    }

    let refusal = make_client("refusal-part")
        .complete(&CompletionRequest::new(vec![Message::user("hi")]))
        .await
        .unwrap_err();
    match refusal {
        LlmError::Refusal { refusal, .. } => {
            assert_eq!(refusal, "Cannot comply for [REDACTED]");
        }
        other => panic!("expected Refusal, got {other:?}"),
    }
}

#[tokio::test]
async fn empty_response_carries_structured_diagnostics_without_leaking_reasoning() {
    let private_reasoning = "private journal reasoning should stay out of errors";
    let base_url = spawn_mock(
        Router::new().nest(
            "/v1",
            Router::new()
                .route(
                    "/no-choices/chat/completions",
                    post(|| async {
                        Json(json!({
                            "model": "google/gemini-test",
                            "choices": [],
                            "usage": {
                                "prompt_tokens": 40,
                                "completion_tokens": 12,
                                "total_tokens": 52,
                                "reasoning_tokens": 12
                            }
                        }))
                    }),
                )
                .route(
                    "/empty-with-reasoning/chat/completions",
                    post(move || async move {
                        Json(json!({
                            "model": "google/gemini-test",
                            "choices": [{
                                "finish_reason": "stop",
                                "message": {
                                    "role": "assistant",
                                    "content": null,
                                    "reasoning": private_reasoning,
                                    "reasoning_details": [{ "text": private_reasoning }]
                                }
                            }],
                            "usage": {
                                "prompt_tokens": 100,
                                "completion_tokens": 80,
                                "total_tokens": 180,
                                "completion_tokens_details": { "reasoning_tokens": 80 }
                            }
                        }))
                    }),
                )
                .route(
                    "/thinking-only-array/chat/completions",
                    post(move || async move {
                        Json(json!({
                            "model": "google/gemini-test",
                            "choices": [{
                                "finish_reason": "stop",
                                "message": {
                                    "role": "assistant",
                                    "content": [
                                        { "type": "thinking", "text": private_reasoning }
                                    ]
                                }
                            }]
                        }))
                    }),
                )
                .route(
                    "/whitespace-stop/chat/completions",
                    post(|| async {
                        Json(json!({
                            "model": "google/gemini-test",
                            "choices": [{
                                "finish_reason": "stop",
                                "message": { "role": "assistant", "content": "   \n" }
                            }]
                        }))
                    }),
                )
                .route(
                    "/whitespace-length/chat/completions",
                    post(|| async {
                        Json(json!({
                            "model": "openai/o3",
                            "choices": [{
                                "finish_reason": "length",
                                "message": { "role": "assistant", "content": "  \n" }
                            }],
                            "usage": {
                                "prompt_tokens": 10,
                                "completion_tokens": 2000,
                                "total_tokens": 2010,
                                "reasoning_tokens": 1995
                            }
                        }))
                    }),
                )
                .route(
                    "/stream-no-text/chat/completions",
                    post(|| async {
                        let sse = concat!(
                            "data: {\"model\":\"google/gemini-test\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":5,\"total_tokens\":15,\"reasoning_tokens\":5}}\n\n",
                            "data: [DONE]\n\n"
                        );
                        Response::builder()
                            .status(StatusCode::OK)
                            .header(header::CONTENT_TYPE, "text/event-stream")
                            .body(Body::from(sse))
                            .unwrap()
                    }),
                )
                .route(
                    "/stream-no-choices/chat/completions",
                    post(|| async {
                        let sse = "data: {\"model\":\"google/gemini-test\",\"choices\":[]}\n\ndata: [DONE]\n\n";
                        Response::builder()
                            .status(StatusCode::OK)
                            .header(header::CONTENT_TYPE, "text/event-stream")
                            .body(Body::from(sse))
                            .unwrap()
                    }),
                )
                .route(
                    "/stream-whitespace-stop/chat/completions",
                    post(|| async {
                        let sse = concat!(
                            "data: {\"model\":\"google/gemini-test\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"  \\n\"},\"finish_reason\":\"stop\"}]}\n\n",
                            "data: [DONE]\n\n"
                        );
                        Response::builder()
                            .status(StatusCode::OK)
                            .header(header::CONTENT_TYPE, "text/event-stream")
                            .body(Body::from(sse))
                            .unwrap()
                    }),
                )
                .route(
                    "/stream-whitespace-length/chat/completions",
                    post(|| async {
                        let sse = concat!(
                            "data: {\"model\":\"openai/o3\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"  \"},\"finish_reason\":\"length\"}],\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":2000,\"total_tokens\":2010,\"reasoning_tokens\":1995}}\n\n",
                            "data: [DONE]\n\n"
                        );
                        Response::builder()
                            .status(StatusCode::OK)
                            .header(header::CONTENT_TYPE, "text/event-stream")
                            .body(Body::from(sse))
                            .unwrap()
                    }),
                )
                .route(
                    "/scrub-diagnostics/chat/completions",
                    post(|| async {
                        Json(json!({
                            "model": "google/gemini-test",
                            "choices": [{
                                "finish_reason": "custom_sk-or-test_reason",
                                "message": {
                                    "role": "assistant",
                                    "content": [
                                        { "type": "sk-or-test", "text": "hidden" }
                                    ]
                                }
                            }]
                        }))
                    }),
                )
                .route(
                    "/stream-scrub-reason/chat/completions",
                    post(|| async {
                        let sse = concat!(
                            "data: {\"model\":\"google/gemini-test\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"custom_sk-or-test_reason\"}]}\n\n",
                            "data: [DONE]\n\n"
                        );
                        Response::builder()
                            .status(StatusCode::OK)
                            .header(header::CONTENT_TYPE, "text/event-stream")
                            .body(Body::from(sse))
                            .unwrap()
                    }),
                ),
        ),
    )
    .await;

    let make_client = |prefix: &str| {
        LlmClient::new(
            LlmConfig::default().with_provider(
                ProviderId::OpenRouter,
                ProviderConfig::openrouter(ApiKey::new("sk-or-test").unwrap())
                    .with_base_url(format!("{base_url}/{prefix}")),
            ),
        )
        .unwrap()
    };

    // Empty choices includes usage (including top-level reasoning_tokens fallback) and detail.
    let no_choices = make_client("no-choices")
        .complete(&CompletionRequest::new(vec![Message::user("hi")]))
        .await
        .unwrap_err();
    match &no_choices {
        LlmError::EmptyResponse {
            finish_reason,
            usage,
            detail,
            ..
        } => {
            assert_eq!(*finish_reason, None);
            assert_eq!(usage.and_then(|u| u.reasoning_tokens), Some(12));
            assert_eq!(detail.as_deref(), Some("response contained no choices"));
        }
        other => panic!("expected EmptyResponse, got {other:?}"),
    }
    let msg = no_choices.to_string();
    assert!(msg.contains("response contained no choices"), "msg={msg}");
    assert!(msg.contains("reasoning_tokens=12"), "msg={msg}");

    // Null content with mirrored reasoning reports reasoning_bytes once and never leaks prose.
    let empty_reasoning = make_client("empty-with-reasoning")
        .complete(&CompletionRequest::new(vec![Message::user("hi")]))
        .await
        .unwrap_err();
    match &empty_reasoning {
        LlmError::EmptyResponse {
            finish_reason,
            usage,
            detail,
            ..
        } => {
            assert_eq!(*finish_reason, Some(FinishReason::Stop));
            assert_eq!(usage.and_then(|u| u.reasoning_tokens), Some(80));
            let detail_str = detail.as_deref().unwrap_or("");
            assert!(
                detail_str.contains("content_type=null"),
                "detail={detail_str}"
            );
            assert!(
                detail_str.contains(&format!("reasoning_bytes={}", private_reasoning.len())),
                "detail={detail_str}"
            );
            assert!(!detail_str.contains(private_reasoning));
        }
        other => panic!("expected EmptyResponse, got {other:?}"),
    }
    let msg = empty_reasoning.to_string();
    assert!(msg.contains("finish_reason=stop"), "msg={msg}");
    assert!(msg.contains("reasoning_tokens=80"), "msg={msg}");
    assert!(!msg.contains(private_reasoning), "leaked reasoning: {msg}");

    // Thinking-only content arrays report safe part types without leaking text.
    let thinking_only = make_client("thinking-only-array")
        .complete(&CompletionRequest::new(vec![Message::user("hi")]))
        .await
        .unwrap_err();
    let thinking_msg = thinking_only.to_string();
    assert!(
        matches!(thinking_only, LlmError::EmptyResponse { .. })
            && thinking_msg.contains("content_type=array(parts=[thinking])")
            && !thinking_msg.contains(private_reasoning),
        "got {thinking_msg}"
    );

    // Whitespace-only content fails as EmptyResponse on stop and OutputBudgetExhausted on length.
    let ws_stop = make_client("whitespace-stop")
        .complete(&CompletionRequest::new(vec![Message::user("hi")]))
        .await
        .unwrap_err();
    assert!(
        matches!(ws_stop, LlmError::EmptyResponse { .. })
            && ws_stop
                .to_string()
                .contains("whitespace-only content (4 bytes)"),
        "got {ws_stop}"
    );

    let ws_len = make_client("whitespace-length")
        .complete(&CompletionRequest::new(vec![Message::user("hi")]).max_output_tokens(2000))
        .await
        .unwrap_err();
    assert!(
        matches!(
            ws_len,
            LlmError::OutputBudgetExhausted {
                max_output_tokens: 2000,
                reasoning_tokens: Some(1995),
                ..
            }
        ),
        "got {ws_len:?}"
    );

    // Streaming empty responses distinguish no text deltas from no choices.
    let stream_no_text = make_client("stream-no-text")
        .stream(&CompletionRequest::new(vec![Message::user("hi")]))
        .await
        .unwrap()
        .collect()
        .await
        .unwrap_err();
    assert!(
        matches!(
            stream_no_text,
            LlmError::EmptyResponse {
                finish_reason: Some(FinishReason::Stop),
                ..
            }
        ) && stream_no_text
            .to_string()
            .contains("stream ended without text deltas")
            && stream_no_text.to_string().contains("reasoning_tokens=5"),
        "got {stream_no_text}"
    );

    let stream_no_choices = make_client("stream-no-choices")
        .stream(&CompletionRequest::new(vec![Message::user("hi")]))
        .await
        .unwrap()
        .collect()
        .await
        .unwrap_err();
    assert!(
        matches!(
            stream_no_choices,
            LlmError::EmptyResponse {
                finish_reason: None,
                ..
            }
        ) && stream_no_choices
            .to_string()
            .contains("stream ended without choices"),
        "got {stream_no_choices}"
    );

    // Streaming whitespace-only deltas match blocking EmptyResponse / OutputBudgetExhausted rules.
    let stream_ws_stop = make_client("stream-whitespace-stop")
        .stream(&CompletionRequest::new(vec![Message::user("hi")]))
        .await
        .unwrap()
        .collect()
        .await
        .unwrap_err();
    assert!(
        matches!(stream_ws_stop, LlmError::EmptyResponse { .. })
            && stream_ws_stop
                .to_string()
                .contains("stream ended with whitespace-only deltas (3 bytes)"),
        "got {stream_ws_stop}"
    );

    let stream_ws_len = make_client("stream-whitespace-length")
        .stream(&CompletionRequest::new(vec![Message::user("hi")]).max_output_tokens(2000))
        .await
        .unwrap()
        .collect()
        .await
        .unwrap_err();
    assert!(
        matches!(
            stream_ws_len,
            LlmError::OutputBudgetExhausted {
                max_output_tokens: 2000,
                reasoning_tokens: Some(1995),
                ..
            }
        ),
        "got {stream_ws_len:?}"
    );

    // Reflected API keys in unknown finish_reason or part types are scrubbed from diagnostics.
    let scrubbed_blocking = make_client("scrub-diagnostics")
        .complete(&CompletionRequest::new(vec![Message::user("hi")]))
        .await
        .unwrap_err()
        .to_string();
    assert!(
        !scrubbed_blocking.contains("sk-or-test")
            && scrubbed_blocking.contains("custom_[REDACTED]_reason")
            && scrubbed_blocking.contains("content_type=array(parts=[other])"),
        "got {scrubbed_blocking}"
    );

    let scrubbed_stream = make_client("stream-scrub-reason")
        .stream(&CompletionRequest::new(vec![Message::user("hi")]))
        .await
        .unwrap()
        .collect()
        .await
        .unwrap_err()
        .to_string();
    assert!(
        !scrubbed_stream.contains("sk-or-test")
            && scrubbed_stream.contains("custom_[REDACTED]_reason"),
        "got {scrubbed_stream}"
    );
}
