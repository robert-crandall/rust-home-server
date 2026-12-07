use std::collections::VecDeque;
use std::fmt;
use std::time::Duration;

use serde::Deserialize;
use serde_json::Value;

use super::config::ProviderId;
use super::wire::{
    WireError, WireUsage, extract_content_refusal, extract_content_text, map_reqwest_error,
    scrub_text,
};
use super::{Completion, FinishReason, LlmError, Usage};

const MAX_SSE_EVENT_BYTES: usize = 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StreamEvent {
    Delta(String),
    Completed {
        provider: ProviderId,
        model: String,
        finish_reason: FinishReason,
        usage: Option<Usage>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SseFrame {
    Data(String),
    Done,
}

/// Byte-buffered SSE frame parser that preserves multi-byte UTF-8 characters split across
/// arbitrary TCP/HTTP chunk boundaries and ignores `:` keepalive comment lines.
#[derive(Debug, Default)]
pub(crate) struct SseParser {
    line_buf: Vec<u8>,
    data_lines: Vec<String>,
    event_bytes: usize,
    pending_cr: bool,
    started: bool,
    frames: VecDeque<SseFrame>,
}

impl SseParser {
    pub(crate) fn push_bytes(&mut self, bytes: &[u8]) -> Result<(), String> {
        for &byte in bytes {
            if self.pending_cr {
                self.pending_cr = false;
                if byte == b'\n' {
                    continue;
                }
            }
            if byte == b'\n' || byte == b'\r' {
                if byte == b'\r' {
                    self.pending_cr = true;
                }
                let line = std::mem::take(&mut self.line_buf);
                self.process_line(&line)?;
            } else {
                self.line_buf.push(byte);
                if self.line_buf.len() + self.event_bytes > MAX_SSE_EVENT_BYTES {
                    return Err(format!(
                        "SSE event exceeded {MAX_SSE_EVENT_BYTES}-byte safety limit"
                    ));
                }
            }
        }
        Ok(())
    }

    pub(crate) fn pop_frame(&mut self) -> Option<SseFrame> {
        self.frames.pop_front()
    }

    fn process_line(&mut self, mut raw: &[u8]) -> Result<(), String> {
        if !self.started {
            self.started = true;
            raw = raw.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(raw);
        }
        if raw.is_empty() {
            self.flush_event();
            return Ok(());
        }
        if raw[0] == b':' {
            return Ok(());
        }
        let line = std::str::from_utf8(raw)
            .map_err(|err| format!("invalid UTF-8 in SSE stream: {err}"))?;
        if let Some(rest) = line.strip_prefix("data:") {
            let payload = rest.strip_prefix(' ').unwrap_or(rest);
            // Count the joining newline too so repeated empty `data:` lines remain bounded.
            self.event_bytes += payload.len() + 1;
            if self.event_bytes > MAX_SSE_EVENT_BYTES {
                return Err(format!(
                    "SSE event exceeded {MAX_SSE_EVENT_BYTES}-byte safety limit"
                ));
            }
            self.data_lines.push(payload.to_string());
        }
        Ok(())
    }

    fn flush_event(&mut self) {
        if self.data_lines.is_empty() {
            return;
        }
        let joined = self.data_lines.join("\n");
        self.data_lines.clear();
        self.event_bytes = 0;
        if joined == "[DONE]" {
            self.frames.push_back(SseFrame::Done);
        } else {
            self.frames.push_back(SseFrame::Data(joined));
        }
    }
}

/// Pull-based SSE stream returned by `LlmClient::stream`.
///
/// Dropping `CompletionStream` drops the underlying `reqwest::Response`, cancelling the HTTP
/// stream cleanly.
pub struct CompletionStream {
    resp: reqwest::Response,
    provider: ProviderId,
    api_key: String,
    timeout: Duration,
    max_output_tokens: u32,
    model: String,
    parser: SseParser,
    finish_reason: Option<FinishReason>,
    usage: Option<Usage>,
    refusal_buf: String,
    seen_choice: bool,
    emitted_text_bytes: usize,
    emitted_non_whitespace: bool,
    pending_error: Option<LlmError>,
    done: bool,
}

impl fmt::Debug for CompletionStream {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CompletionStream")
            .field("provider", &self.provider)
            .field("model", &self.model)
            .field("done", &self.done)
            .finish_non_exhaustive()
    }
}

impl CompletionStream {
    pub(crate) fn new(
        resp: reqwest::Response,
        provider: ProviderId,
        api_key: String,
        timeout: Duration,
        max_output_tokens: u32,
        requested_model: String,
    ) -> Self {
        Self {
            resp,
            provider,
            api_key,
            timeout,
            max_output_tokens,
            model: requested_model,
            parser: SseParser::default(),
            finish_reason: None,
            usage: None,
            refusal_buf: String::new(),
            seen_choice: false,
            emitted_text_bytes: 0,
            emitted_non_whitespace: false,
            pending_error: None,
            done: false,
        }
    }

    pub async fn next(&mut self) -> Option<Result<StreamEvent, LlmError>> {
        if self.done {
            return None;
        }

        loop {
            if let Some(frame) = self.parser.pop_frame() {
                match self.handle_frame(frame) {
                    FrameOutcome::Continue => continue,
                    FrameOutcome::Yield(event) => return Some(Ok(event)),
                    FrameOutcome::Finish(result) => {
                        self.done = true;
                        return Some(result);
                    }
                }
            }

            if let Some(err) = self.pending_error.take() {
                self.done = true;
                return Some(Err(err));
            }

            match self.resp.chunk().await {
                Ok(Some(chunk)) => {
                    if let Err(msg) = self.parser.push_bytes(&chunk) {
                        self.pending_error = Some(LlmError::Provider {
                            provider: self.provider,
                            code: None,
                            message: scrub_text(&msg, &self.api_key),
                        });
                    }
                }
                Ok(None) => {
                    self.done = true;
                    if !self.refusal_buf.trim().is_empty() {
                        return Some(Err(LlmError::Refusal {
                            provider: self.provider,
                            model: self.model.clone(),
                            refusal: scrub_text(self.refusal_buf.trim(), &self.api_key),
                        }));
                    }
                    return Some(Err(LlmError::StreamIncomplete {
                        provider: self.provider,
                    }));
                }
                Err(err) => {
                    self.done = true;
                    return Some(Err(map_reqwest_error(
                        err,
                        self.provider,
                        self.timeout,
                        &self.api_key,
                    )));
                }
            }
        }
    }

    /// Consumes the stream to completion and collects all text deltas into a `Completion`.
    pub async fn collect(mut self) -> Result<Completion, LlmError> {
        let mut text = String::new();
        while let Some(item) = self.next().await {
            match item? {
                StreamEvent::Delta(delta) => text.push_str(&delta),
                StreamEvent::Completed {
                    provider,
                    model,
                    finish_reason,
                    usage,
                } => {
                    return Ok(Completion {
                        provider,
                        model,
                        text,
                        finish_reason,
                        usage,
                    });
                }
            }
        }
        Err(LlmError::StreamIncomplete {
            provider: self.provider,
        })
    }

    fn handle_frame(&mut self, frame: SseFrame) -> FrameOutcome {
        match frame {
            SseFrame::Done => {
                if !self.refusal_buf.trim().is_empty() {
                    return FrameOutcome::Finish(Err(LlmError::Refusal {
                        provider: self.provider,
                        model: self.model.clone(),
                        refusal: scrub_text(self.refusal_buf.trim(), &self.api_key),
                    }));
                }
                if self.finish_reason == Some(FinishReason::Length) && !self.emitted_non_whitespace
                {
                    return FrameOutcome::Finish(Err(LlmError::OutputBudgetExhausted {
                        provider: self.provider,
                        model: self.model.clone(),
                        max_output_tokens: self.max_output_tokens,
                        reasoning_tokens: self.usage.and_then(|u| u.reasoning_tokens),
                    }));
                }
                if !self.emitted_non_whitespace {
                    let detail = if self.emitted_text_bytes > 0 {
                        format!(
                            "stream ended with whitespace-only deltas ({} bytes)",
                            self.emitted_text_bytes
                        )
                    } else if self.seen_choice {
                        "stream ended without text deltas".to_string()
                    } else {
                        "stream ended without choices".to_string()
                    };
                    return FrameOutcome::Finish(Err(LlmError::EmptyResponse {
                        provider: self.provider,
                        model: self.model.clone(),
                        finish_reason: self.finish_reason.clone(),
                        usage: self.usage,
                        detail: Some(detail),
                    }));
                }
                let finish_reason = self.finish_reason.clone().unwrap_or(FinishReason::Stop);
                FrameOutcome::Finish(Ok(StreamEvent::Completed {
                    provider: self.provider,
                    model: self.model.clone(),
                    finish_reason,
                    usage: self.usage,
                }))
            }
            SseFrame::Data(payload) => self.handle_data(&payload),
        }
    }

    fn handle_data(&mut self, payload: &str) -> FrameOutcome {
        let chunk: WireStreamChunk = match serde_json::from_str(payload) {
            Ok(parsed) => parsed,
            Err(err) => {
                return FrameOutcome::Finish(Err(LlmError::Provider {
                    provider: self.provider,
                    code: None,
                    message: format!(
                        "failed to decode SSE chunk JSON: {}",
                        scrub_text(&err.to_string(), &self.api_key)
                    ),
                }));
            }
        };

        if let Some(error) = chunk.error {
            return FrameOutcome::Finish(Err(LlmError::Provider {
                provider: self.provider,
                code: error.numeric_code(),
                message: scrub_text(&error.format_message(), &self.api_key),
            }));
        }

        if let Some(model) = chunk.model.filter(|m| !m.trim().is_empty()) {
            self.model = model;
        }

        if let Some(usage) = chunk.usage {
            self.usage = Some(usage.into_usage());
        }

        let Some(choice) = chunk.choices.into_iter().find(|c| c.index == 0) else {
            return FrameOutcome::Continue;
        };
        self.seen_choice = true;

        if let Some(error) = choice.error {
            return FrameOutcome::Finish(Err(LlmError::Provider {
                provider: self.provider,
                code: error.numeric_code(),
                message: scrub_text(&error.format_message(), &self.api_key),
            }));
        }

        if let Some(delta) = choice.delta.as_ref() {
            if let Some(refusal) = delta.refusal.as_deref().filter(|s| !s.is_empty()) {
                self.refusal_buf.push_str(refusal);
            } else if let Some(refusal) = extract_content_refusal(delta.content.as_ref()) {
                self.refusal_buf.push_str(&refusal);
            }
        }

        if let Some(finish_raw) = choice.finish_reason.as_deref().filter(|s| !s.is_empty()) {
            if finish_raw == "error" {
                return FrameOutcome::Finish(Err(LlmError::Provider {
                    provider: self.provider,
                    code: None,
                    message: "upstream returned finish_reason=error".into(),
                }));
            }
            if !self.refusal_buf.trim().is_empty() {
                return FrameOutcome::Finish(Err(LlmError::Refusal {
                    provider: self.provider,
                    model: self.model.clone(),
                    refusal: scrub_text(self.refusal_buf.trim(), &self.api_key),
                }));
            }
            if finish_raw == "content_filter" {
                return FrameOutcome::Finish(Err(LlmError::ContentFilter {
                    provider: self.provider,
                    model: self.model.clone(),
                }));
            }
            self.finish_reason = Some(FinishReason::from_wire(&scrub_text(
                finish_raw,
                &self.api_key,
            )));
        }

        if let Some(delta) = choice.delta {
            let content = extract_content_text(delta.content.as_ref());
            if !content.is_empty() {
                self.emitted_text_bytes = self.emitted_text_bytes.saturating_add(content.len());
                if !content.trim().is_empty() {
                    self.emitted_non_whitespace = true;
                }
                return FrameOutcome::Yield(StreamEvent::Delta(content));
            }
        }

        FrameOutcome::Continue
    }
}

enum FrameOutcome {
    Continue,
    Yield(StreamEvent),
    Finish(Result<StreamEvent, LlmError>),
}

#[derive(Debug, Deserialize)]
struct WireStreamChunk {
    model: Option<String>,
    #[serde(default)]
    choices: Vec<WireStreamChoice>,
    usage: Option<WireUsage>,
    error: Option<WireError>,
}

#[derive(Debug, Deserialize)]
struct WireStreamChoice {
    #[serde(default)]
    index: u32,
    delta: Option<WireStreamDelta>,
    finish_reason: Option<String>,
    error: Option<WireError>,
}

#[derive(Debug, Deserialize)]
struct WireStreamDelta {
    content: Option<Value>,
    refusal: Option<String>,
}
