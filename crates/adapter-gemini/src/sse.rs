//! SSE and non-streaming response parsing for the Gemini generateContent API.

use magnus_adapter_proto::{ErrorClass, Event, Sink, Usage};
use serde_json::{json, Value};

const MAX_TOOL_CALLS_PER_TURN: usize = 256;

pub(crate) struct Sse {
    resp: reqwest::Response,
    frames: magnus_adapter_proto::SseFrames,
}

impl Sse {
    pub fn new(resp: reqwest::Response) -> Self {
        Self { resp, frames: magnus_adapter_proto::SseFrames::default() }
    }

    pub async fn next(&mut self) -> Option<Result<Value, (ErrorClass, String)>> {
        loop {
            while let Some(data) = self.frames.next_data() {
                if data == "[DONE]" {
                    continue;
                }
                return Some(serde_json::from_str::<Value>(&data).map_err(|_| (ErrorClass::Malformed, "unparseable Gemini stream event".to_string())));
            }
            match self.resp.chunk().await {
                Ok(Some(chunk)) => {
                    if let Err(e) = self.frames.push(&chunk) {
                        return Some(Err((ErrorClass::Malformed, e)));
                    }
                }
                Err(e) => return Some(Err((ErrorClass::Unavailable, format!("stream broke: {e}")))),
                Ok(None) => return None,
            }
        }
    }
}

pub(crate) struct Turn {
    pub served: Option<String>,
    pub stop: Option<String>,
    pub usage: Usage,
    pub calls: Vec<(String, String, Value)>,
    pub thought_parts: Vec<Value>,
    pub call_signatures: serde_json::Map<String, Value>,
    next_call_seq: usize,
}

impl Default for Turn {
    fn default() -> Self {
        Self { served: None, stop: None, usage: crate::zero_usage(), calls: Vec::new(), thought_parts: Vec::new(), call_signatures: serde_json::Map::new(), next_call_seq: 0 }
    }
}

impl Turn {
    pub async fn apply_chunk(&mut self, v: &Value, sink: &mut Sink) -> anyhow::Result<Result<(), (ErrorClass, String)>> {
        if let Some(err) = v.get("error").filter(|e| !e.is_null()) {
            let status = err["code"].as_u64().unwrap_or(500) as u16;
            let (class, msg) = crate::classify(status, &v.to_string());
            return Ok(Err((class, msg)));
        }
        if let Some(m) = v["modelVersion"].as_str().filter(|s| !s.is_empty()) {
            self.served = Some(m.strip_prefix("models/").unwrap_or(m).to_string());
        }
        if let Some(u) = v.get("usageMetadata").filter(|u| u.is_object()) {
            self.usage.input_tokens = u["promptTokenCount"].as_u64().unwrap_or(self.usage.input_tokens);
            let cand = u["candidatesTokenCount"].as_u64().unwrap_or(0);
            let thoughts = u["thoughtsTokenCount"].as_u64().unwrap_or(0);
            self.usage.output_tokens = self.usage.output_tokens.max(cand.saturating_add(thoughts));
            self.usage.cache_read_tokens = u["cachedContentTokenCount"].as_u64().unwrap_or(self.usage.cache_read_tokens);
        }
        let Some(cand) = v["candidates"].as_array().and_then(|c| c.first()) else {
            return Ok(Ok(()));
        };
        if let Some(reason) = cand["finishReason"].as_str() {
            self.stop = Some(match reason {
                "STOP" => "end_turn".to_string(),
                "MAX_TOKENS" => "max_tokens".to_string(),
                "SAFETY" | "RECITATION" | "PROHIBITED_CONTENT" | "SPII" => "refusal".to_string(),
                other => other.to_ascii_lowercase(),
            });
        }
        for part in cand["content"]["parts"].as_array().into_iter().flatten() {
            let is_thought = part["thought"].as_bool() == Some(true);
            if is_thought {
                self.thought_parts.push(part.clone());
                continue;
            }
            if let Some(t) = part["text"].as_str().filter(|s| !s.is_empty()) {
                sink.send(&Event::Text { text: t.to_string() }).await?;
            }
            if let Some(fc) = part.get("functionCall").filter(|f| f.is_object()) {
                if self.calls.len() >= MAX_TOOL_CALLS_PER_TURN {
                    return Ok(Err((ErrorClass::Malformed, format!("tool call count exceeded limit {MAX_TOOL_CALLS_PER_TURN}"))));
                }
                let Some(name) = fc["name"].as_str().filter(|s| !s.is_empty()).map(String::from) else {
                    return Ok(Err((ErrorClass::Malformed, "Gemini functionCall is missing its name".into())));
                };
                let args = fc.get("args").cloned().unwrap_or_else(|| json!({}));
                let id = fc["id"].as_str().filter(|s| !s.is_empty()).map(String::from).unwrap_or_else(|| {
                    self.next_call_seq += 1;
                    format!("call_{}", self.next_call_seq)
                });
                if let Some(sig) = part["thoughtSignature"].as_str() {
                    self.call_signatures.insert(id.clone(), json!(sig));
                }
                self.calls.push((id, name, args));
            }
        }
        Ok(Ok(()))
    }

    pub async fn emit_end(mut self, sink: &mut Sink, settings: &Value, model: &str) -> anyhow::Result<()> {
        let truncated_or_refused = matches!(self.stop.as_deref(), Some("max_tokens" | "refusal"));
        if !self.calls.is_empty() && !truncated_or_refused {
            self.stop = Some("tool_use".to_string());
            for (id, name, input) in self.calls {
                sink.send(&Event::ToolCall { id, name, input }).await?;
            }
        }
        if !self.thought_parts.is_empty() || !self.call_signatures.is_empty() {
            let mut state = serde_json::Map::new();
            if !self.thought_parts.is_empty() {
                state.insert("thought_parts".into(), Value::Array(self.thought_parts));
            }
            if !self.call_signatures.is_empty() {
                state.insert("call_signatures".into(), Value::Object(self.call_signatures));
            }
            sink.send(&Event::State { state: Value::Object(state) }).await?;
        }
        crate::finish(sink, settings, model, self.usage, self.served, self.stop.as_deref().unwrap_or("end_turn")).await
    }
}
