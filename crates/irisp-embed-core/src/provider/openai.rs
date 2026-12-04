//! OpenAI-compatible `/chat/completions` streaming provider.

use async_trait::async_trait;
use futures_util::StreamExt;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::time::Duration;

use super::{is_cancelled, CancelToken, ChatRequest, Delta, Provider};
use crate::protocol::{AgentError, ErrorCode, Result, ToolCall, Usage};
use crate::sse::SseParser;

const IDLE_TIMEOUT: Duration = Duration::from_secs(120);

pub struct OpenAiProvider {
    client: reqwest::Client,
    base_url: String,
    api_key: String,
}

impl OpenAiProvider {
    pub fn new(base_url: &str, api_key: &str, timeout: Duration) -> Result<Self> {
        let client = reqwest::Client::builder()
            .timeout(timeout)
            .user_agent("irisp-embed/0.1")
            .build()
            .map_err(|e| AgentError::internal(format!("failed to build http client: {e}")))?;
        Ok(Self {
            client,
            base_url: base_url.trim().trim_end_matches('/').to_string(),
            api_key: api_key.trim().to_string(),
        })
    }

    fn endpoint(&self) -> String {
        if self.base_url.ends_with("/chat/completions") {
            self.base_url.clone()
        } else {
            format!("{}/chat/completions", self.base_url)
        }
    }

    fn body(&self, request: &ChatRequest) -> Value {
        let messages: Vec<Value> = request.messages.iter().map(|m| m.to_openai()).collect();
        let mut body = json!({
            "model": request.model,
            "messages": messages,
            "stream": true,
        });
        if request.send_stream_options {
            body["stream_options"] = json!({"include_usage": true});
        }
        if !request.tools.is_empty() {
            let tools: Vec<Value> = request
                .tools
                .iter()
                .map(|spec| {
                    json!({
                        "type": "function",
                        "function": {
                            "name": spec.name,
                            "description": spec.description,
                            "parameters": spec.parameters,
                        }
                    })
                })
                .collect();
            body["tools"] = Value::Array(tools);
        }
        if let Some(temp) = request.temperature {
            body["temperature"] = json!(temp);
        }
        if let Some(max) = request.max_tokens {
            body["max_tokens"] = json!(max);
        }
        body
    }
}

#[async_trait]
impl Provider for OpenAiProvider {
    async fn chat(
        &self,
        request: ChatRequest,
        cancel: CancelToken,
        on_delta: &mut (dyn FnMut(Delta) + Send),
    ) -> Result<()> {
        if is_cancelled(&cancel) {
            return Err(AgentError::cancelled());
        }
        let mut builder = self
            .client
            .post(self.endpoint())
            .header("Accept", "text/event-stream")
            .json(&self.body(&request));
        if !self.api_key.is_empty() {
            builder = builder.bearer_auth(&self.api_key);
        }

        let response = builder.send().await.map_err(map_reqwest_error)?;
        let status = response.status();
        if !status.is_success() {
            let body = response.text().await.unwrap_or_default();
            return Err(map_http_error(status.as_u16(), &body));
        }

        let content_type = response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_string();

        if !content_type.contains("event-stream") {
            let body = response.text().await.unwrap_or_default();
            if let Ok(value) = serde_json::from_str::<Value>(&body) {
                if value.get("error").is_some() {
                    return Err(map_error_value(&value));
                }
            }
            return Err(AgentError::provider(format!(
                "expected SSE response, got content-type {content_type:?}"
            )));
        }

        let mut stream = response.bytes_stream();
        let mut parser = SseParser::new();
        let mut accumulator = StreamAccumulator::default();

        loop {
            if is_cancelled(&cancel) {
                return Err(AgentError::cancelled());
            }
            let next = tokio::time::timeout(IDLE_TIMEOUT, stream.next()).await;
            let chunk = match next {
                Err(_) => {
                    return Err(AgentError::new(
                        ErrorCode::Timeout,
                        "模型响应超时（120s 内无数据）",
                    ))
                }
                Ok(None) => break,
                Ok(Some(Err(e))) => return Err(map_reqwest_error(e)),
                Ok(Some(Ok(bytes))) => bytes,
            };

            for frame in parser
                .push(&chunk)
                .map_err(|e| AgentError::provider(e.to_string()))?
            {
                let data = frame.data.trim();
                if data.is_empty() {
                    continue;
                }
                if data == "[DONE]" {
                    for delta in accumulator.flush() {
                        on_delta(delta);
                    }
                    return Ok(());
                }
                let value: Value = match serde_json::from_str(data) {
                    Ok(value) => value,
                    Err(_) => continue,
                };
                for delta in accumulator.push(&value)? {
                    on_delta(delta);
                }
            }
        }

        flush_tail(&mut parser, &mut accumulator, on_delta)?;
        Ok(())
    }
}

/// Drain frames that were never terminated by a blank line. Errors carried by
/// the tail (for example a final `{"error":...}`) must propagate exactly like
/// errors seen in the main loop instead of being turned into an empty reply.
fn flush_tail(
    parser: &mut SseParser,
    accumulator: &mut StreamAccumulator,
    on_delta: &mut (dyn FnMut(Delta) + Send),
) -> Result<()> {
    if let Some(frame) = parser.finish() {
        if let Ok(value) = serde_json::from_str::<Value>(&frame.data) {
            for delta in accumulator.push(&value)? {
                on_delta(delta);
            }
        }
    }
    for delta in accumulator.flush() {
        on_delta(delta);
    }
    Ok(())
}

/// Turns streamed chunks into `Delta`s. Kept separate from HTTP so it can be
/// tested against recorded payloads.
#[derive(Default, Debug)]
pub struct StreamAccumulator {
    tools: BTreeMap<u64, ToolCall>,
    finished: bool,
}

impl StreamAccumulator {
    pub fn push(&mut self, value: &Value) -> Result<Vec<Delta>> {
        if value.get("error").is_some() {
            return Err(map_error_value(value));
        }
        let mut out = Vec::new();
        if let Some(usage) = value.get("usage").and_then(Usage::from_openai) {
            out.push(Delta::Usage(usage));
        }
        let Some(choice) = value
            .get("choices")
            .and_then(Value::as_array)
            .and_then(|c| c.first())
        else {
            return Ok(out);
        };

        if let Some(delta) = choice.get("delta") {
            for key in ["reasoning_content", "reasoning", "thinking"] {
                if let Some(text) = delta.get(key).and_then(Value::as_str) {
                    if !text.is_empty() {
                        out.push(Delta::Reasoning(text.to_string()));
                    }
                }
            }
            if let Some(text) = delta.get("content").and_then(Value::as_str) {
                if !text.is_empty() {
                    out.push(Delta::Text(text.to_string()));
                }
            }
            if let Some(calls) = delta.get("tool_calls").and_then(Value::as_array) {
                for call in calls {
                    let index = call.get("index").and_then(Value::as_u64).unwrap_or(0);
                    let entry = self.tools.entry(index).or_default();
                    if let Some(id) = call.get("id").and_then(Value::as_str) {
                        if !id.is_empty() && entry.id.is_empty() {
                            entry.id = id.to_string();
                        }
                    }
                    let function = call.get("function");
                    if let Some(name) = function.and_then(|f| f.get("name")).and_then(Value::as_str)
                    {
                        // Some compatible servers repeat the complete name in
                        // every chunk; only skip in that exact case, otherwise
                        // append so fragmented names keep their real content.
                        if !name.is_empty() && entry.name != name {
                            entry.name.push_str(name);
                        }
                    }
                    if let Some(args) = function
                        .and_then(|f| f.get("arguments"))
                        .and_then(Value::as_str)
                    {
                        entry.arguments.push_str(args);
                    }
                }
            }
        }

        if let Some(reason) = choice.get("finish_reason").and_then(Value::as_str) {
            self.finished = true;
            out.push(Delta::Finish(Some(reason.to_string())));
        }
        Ok(out)
    }

    pub fn flush(&mut self) -> Vec<Delta> {
        let mut out = Vec::new();
        for (index, call) in std::mem::take(&mut self.tools) {
            if call.name.is_empty() {
                continue;
            }
            let id = if call.id.is_empty() {
                format!("call_{index}")
            } else {
                call.id.clone()
            };
            out.push(Delta::ToolCall(ToolCall { id, ..call }));
        }
        if !self.finished {
            self.finished = true;
        }
        out
    }
}

fn map_error_value(value: &Value) -> AgentError {
    let error = value.get("error").unwrap_or(value);
    let message = error
        .get("message")
        .and_then(Value::as_str)
        .map(|s| s.to_string())
        .unwrap_or_else(|| error.to_string());
    let lower = message.to_lowercase();
    let code = if lower.contains("rate limit") || lower.contains("429") {
        ErrorCode::RateLimited
    } else if lower.contains("unauthorized")
        || lower.contains("invalid api key")
        || lower.contains("401")
        || lower.contains("403")
    {
        ErrorCode::AuthError
    } else {
        ErrorCode::ProviderError
    };
    AgentError::new(code, message)
}

fn map_http_error(status: u16, body: &str) -> AgentError {
    let snippet: String = body.chars().take(600).collect();
    let code = match status {
        401 | 403 => ErrorCode::AuthError,
        429 => ErrorCode::RateLimited,
        408 => ErrorCode::Timeout,
        _ => ErrorCode::ProviderError,
    };
    AgentError::new(code, format!("HTTP {status}: {snippet}"))
}

fn map_reqwest_error(error: reqwest::Error) -> AgentError {
    if error.is_timeout() {
        AgentError::new(ErrorCode::Timeout, format!("请求超时：{error}"))
    } else {
        AgentError::new(ErrorCode::ProviderError, format!("网络错误：{error}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn assembles_fragmented_tool_call() {
        let mut acc = StreamAccumulator::default();
        let chunks = [
            json!({"choices":[{"delta":{"role":"assistant","tool_calls":[{"index":0,"id":"call_1","type":"function","function":{"name":"get_weather","arguments":"{\"ci"}}]},"finish_reason":null}]}),
            json!({"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"ty\":\"北京\"}"}}]},"finish_reason":null}]}),
            json!({"choices":[{"delta":{},"finish_reason":"tool_calls"}]}),
        ];
        let mut deltas = Vec::new();
        for chunk in chunks {
            deltas.extend(acc.push(&chunk).unwrap());
        }
        deltas.extend(acc.flush());
        let calls: Vec<_> = deltas
            .into_iter()
            .filter_map(|d| match d {
                Delta::ToolCall(call) => Some(call),
                _ => None,
            })
            .collect();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].name, "get_weather");
        assert_eq!(calls[0].arguments, "{\"city\":\"北京\"}");
    }

    #[test]
    fn forwards_reasoning_from_any_known_field() {
        let mut acc = StreamAccumulator::default();
        let out = acc
            .push(&json!({"choices":[{"delta":{"reasoning_content":"想","content":"答"}}]}))
            .unwrap();
        assert!(matches!(&out[0], Delta::Reasoning(t) if t == "想"));
        assert!(matches!(&out[1], Delta::Text(t) if t == "答"));
        let out = acc
            .push(&json!({"choices":[{"delta":{"reasoning":"再看"}}]}))
            .unwrap();
        assert!(matches!(&out[0], Delta::Reasoning(t) if t == "再看"));
    }

    #[test]
    fn parses_usage_details() {
        let mut acc = StreamAccumulator::default();
        let out = acc
            .push(&json!({
                "choices":[{"delta":{"content":""},"finish_reason":"stop"}],
                "usage":{"prompt_tokens":6,"completion_tokens":26,"total_tokens":32,
                         "prompt_tokens_details":{"cached_tokens":4},
                         "completion_tokens_details":{"reasoning_tokens":22}}
            }))
            .unwrap();
        let usage = out
            .iter()
            .find_map(|d| match d {
                Delta::Usage(u) => Some(u.clone()),
                _ => None,
            })
            .expect("usage");
        assert_eq!(usage.output_tokens, Some(26));
        assert_eq!(usage.cached_input_tokens, Some(4));
        assert_eq!(usage.reasoning_tokens, Some(22));
    }

    #[test]
    fn maps_rate_limit_error_frame() {
        let mut acc = StreamAccumulator::default();
        let err = acc
            .push(&json!({"error":{"message":"七牛云: rate limit reached for RPM","type":"api_error"}}))
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::RateLimited);
        assert!(err.retryable);
    }

    #[test]
    fn ignores_repeated_full_tool_name() {
        let mut acc = StreamAccumulator::default();
        for _ in 0..2 {
            acc.push(&json!({"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"name":"echo"}}]}}]}))
                .unwrap();
        }
        let calls: Vec<_> = acc
            .flush()
            .into_iter()
            .filter_map(|d| match d {
                Delta::ToolCall(call) => Some(call),
                _ => None,
            })
            .collect();
        assert_eq!(calls[0].name, "echo");
    }

    #[test]
    fn appends_distinct_tool_name_fragments() {
        let mut acc = StreamAccumulator::default();
        for name in ["get_", "weather"] {
            acc.push(&json!({"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"name":name}}]}}]}))
                .unwrap();
        }
        let calls: Vec<_> = acc
            .flush()
            .into_iter()
            .filter_map(|d| match d {
                Delta::ToolCall(call) => Some(call),
                _ => None,
            })
            .collect();
        assert_eq!(calls[0].name, "get_weather");
    }

    fn request(send_stream_options: bool) -> ChatRequest {
        ChatRequest {
            model: "m".into(),
            messages: Vec::new(),
            tools: Vec::new(),
            temperature: None,
            max_tokens: None,
            send_stream_options,
        }
    }

    #[test]
    fn body_includes_stream_options_by_default() {
        let provider =
            OpenAiProvider::new("http://127.0.0.1:9/v1", "", Duration::from_secs(5)).unwrap();
        let body = provider.body(&request(true));
        assert_eq!(body["stream_options"]["include_usage"], json!(true));
    }

    #[test]
    fn body_omits_stream_options_when_disabled() {
        let provider =
            OpenAiProvider::new("http://127.0.0.1:9/v1", "", Duration::from_secs(5)).unwrap();
        let body = provider.body(&request(false));
        assert!(body.get("stream_options").is_none(), "{body}");
    }

    #[test]
    fn tail_error_frame_is_propagated() {
        let mut parser = SseParser::new();
        parser
            .push(br#"data: {"error":{"message":"rate limit reached for RPM"}}"#)
            .unwrap();
        let mut acc = StreamAccumulator::default();
        let mut on_delta = |_delta: Delta| {};
        let error = flush_tail(&mut parser, &mut acc, &mut on_delta).unwrap_err();
        assert_eq!(error.code, ErrorCode::RateLimited);
        assert!(error.retryable);
    }

    #[test]
    fn usage_merge_is_additive() {
        let mut total = Usage::default();
        total.merge(&Usage {
            input_tokens: Some(3),
            total_tokens: Some(5),
            ..Default::default()
        });
        total.merge(&Usage {
            input_tokens: Some(4),
            total_tokens: Some(6),
            ..Default::default()
        });
        assert_eq!(total.input_tokens, Some(7));
        assert_eq!(total.total_tokens, Some(11));
        assert_eq!(total.output_tokens, None);
    }
}
