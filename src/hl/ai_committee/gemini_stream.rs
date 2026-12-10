use reqwest::{header::CONTENT_TYPE, Response};
use serde_json::{json, Map, Value};

use super::{append_gemini_text, sanitize_error_str, GeminiCallError};
use crate::ai_activity::{AiEventKind, AiRunLog};

const MAX_STREAM_BYTES: usize = 2 * 1024 * 1024;

pub(super) async fn read_response(
    mut response: Response,
    log: Option<&AiRunLog>,
    stage: &str,
    api_key: &str,
) -> Result<Value, GeminiCallError> {
    let is_stream = response
        .headers()
        .get(CONTENT_TYPE)
        .is_some_and(|value| value.as_bytes().starts_with(b"text/event-stream"));
    let read_error = |err: reqwest::Error| {
        GeminiCallError::ParseError(format!(
            "[{stage}] {}",
            super::format_reqwest_error_detail(&err, api_key)
        ))
    };
    if !is_stream {
        let raw = response.json::<Value>().await.map_err(read_error)?;
        record_thought_parts(&raw, log, stage, api_key);
        return Ok(raw);
    }

    let mut stream = ContentStream::default();
    let mut pending = Vec::new();
    let mut bytes_read = 0usize;
    while let Some(chunk) = response.chunk().await.map_err(read_error)? {
        bytes_read += chunk.len();
        if bytes_read > MAX_STREAM_BYTES {
            return Err(GeminiCallError::ParseError(format!(
                "[{stage}] Gemini response exceeds the size limit"
            )));
        }
        pending.extend_from_slice(&chunk);
        if let Some(last_line) = pending.iter().rposition(|&byte| byte == b'\n') {
            for line in pending[..=last_line].split_inclusive(|&byte| byte == b'\n') {
                stream.line(&line[..line.len() - 1], log, stage, api_key)?;
            }
            pending.drain(..=last_line);
        }
    }
    stream.line(&pending, log, stage, api_key)?;
    stream.flush(log, stage, api_key)?;
    Ok(json!({
        "candidates": [{"content": {"parts": [{"text": stream.answer}]}}],
        "usageMetadata": stream.usage,
    }))
}

#[derive(Default)]
struct ContentStream {
    data: Vec<u8>,
    answer: String,
    usage: Map<String, Value>,
}

impl ContentStream {
    fn line(
        &mut self,
        line: &[u8],
        log: Option<&AiRunLog>,
        stage: &str,
        api_key: &str,
    ) -> Result<(), GeminiCallError> {
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        if line.is_empty() {
            self.flush(log, stage, api_key)?;
        } else if let Some(data) = line.strip_prefix(b"data:") {
            if !self.data.is_empty() {
                self.data.push(b'\n');
            }
            self.data
                .extend_from_slice(data.strip_prefix(b" ").unwrap_or(data));
        }
        Ok(())
    }

    fn flush(
        &mut self,
        log: Option<&AiRunLog>,
        stage: &str,
        api_key: &str,
    ) -> Result<(), GeminiCallError> {
        let data = std::mem::take(&mut self.data);
        if data.is_empty() || data == b"[DONE]" {
            return Ok(());
        }
        let raw: Value = serde_json::from_slice(&data).map_err(|err| {
            GeminiCallError::ParseError(format!("[{stage}] Gemini stream event: {err}"))
        })?;
        if let Some(error) = raw.get("error") {
            let code = error.get("code").and_then(Value::as_u64).unwrap_or(0);
            let message = error
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("Gemini stream error");
            let detail = format!(
                "[{stage}] HTTP {code}: {}",
                sanitize_error_str(message, api_key)
            );
            return Err(match code {
                429 => GeminiCallError::RateLimited(detail),
                500..=599 => GeminiCallError::ServerError(detail),
                _ => GeminiCallError::Transport(detail),
            });
        }
        if let Some(reason) = raw
            .pointer("/candidates/0/finishReason")
            .and_then(Value::as_str)
            .filter(|&reason| reason != "STOP" && reason != "FINISH_REASON_UNSPECIFIED")
        {
            return Err(GeminiCallError::ParseError(format!(
                "[{stage}] Gemini finished with {reason}"
            )));
        }
        record_thought_parts(&raw, log, stage, api_key);
        append_gemini_text(&raw, &mut self.answer);
        if let Some(usage) = raw.get("usageMetadata").and_then(Value::as_object) {
            self.usage.extend(usage.clone());
        }
        Ok(())
    }
}

fn record_thought_parts(raw: &Value, log: Option<&AiRunLog>, stage: &str, api_key: &str) {
    let Some((log, parts)) = log.zip(
        raw.pointer("/candidates/0/content/parts")
            .and_then(Value::as_array),
    ) else {
        return;
    };
    for part in parts {
        if part.get("thought").and_then(Value::as_bool) == Some(true) {
            if let Some(text) = part.get("text").and_then(Value::as_str) {
                log.record(
                    stage,
                    AiEventKind::Thought,
                    &sanitize_error_str(text, api_key),
                );
            }
        }
    }
}
