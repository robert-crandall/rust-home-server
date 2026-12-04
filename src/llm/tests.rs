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

use super::wire::scrub_error_bytes;
use super::{
    ApiKey, CompletionRequest, DEFAULT_CONTEXT_WINDOW, DEFAULT_MAX_OUTPUT_TOKENS,
    DEFAULT_OPENAI_MODEL, DEFAULT_OPENROUTER_MODEL, DEFAULT_TIMEOUT_SECS, FinishReason, LlmClient,
    LlmConfig, LlmError, Message, ProviderConfig, ProviderId, ReasoningEffort,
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

    for unsupported in ["stream", "stream_options", "response_format"] {
        let err = client
            .resolve(
                &CompletionRequest::new(vec![Message::user("hi")])
                    .provider(ProviderId::OpenAi)
                    .extra_param(unsupported, json!(true)),
            )
            .unwrap_err();
        assert!(matches!(err, LlmError::InvalidRequest(_)));
        assert!(err.to_string().contains("not supported"));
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
                .with_app_url("https://journal.home.arpa")
                .with_app_name("Home Journal"),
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
        Some("https://journal.home.arpa")
    );
    assert_eq!(capture.header("x-title").as_deref(), Some("Home Journal"));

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
