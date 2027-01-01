//! Magnus model adapter for the Google Gemini `generateContent` API.
//!
//! Settings:
//! - `base_url`: default `https://generativelanguage.googleapis.com/v1beta`
//! - `allow_private_network`: allow non-loopback LAN endpoints
//! - `prices`: `{ "<model id prefix>": { input, output, cache_read } }` USD/1M tokens
//! - `fixed_models`: list of fixed-version model ids
//! - `thinking_budgets`: optional `{ "off": 0, "low": 1024, "medium": 8192, "high": 24576 }`
//! - `headers`: extra HTTP request headers

mod sse;
#[cfg(test)]
mod tests;

use magnus_adapter_proto::{self as proto, Block, CompleteParams, ErrorClass, Event, ModelInfo, Request, Role, Sink, Usage};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::time::Duration;

const DEFAULT_BASE: &str = "https://generativelanguage.googleapis.com/v1beta";
const CONNECT_TIMEOUT_SECS: Duration = Duration::from_secs(10);
const STREAM_IDLE_TIMEOUT_SECS: Duration = Duration::from_secs(300);
const MAX_NON_STREAM_BODY_BYTES: usize = 32 * 1024 * 1024;
const THINKING_BUDGET_OFF_TOKENS: u64 = 0;
const THINKING_BUDGET_LOW_TOKENS: u64 = 1024;
const THINKING_BUDGET_MEDIUM_TOKENS: u64 = 8192;
const THINKING_BUDGET_HIGH_TOKENS: u64 = 24_576;

pub(crate) fn build_http_client() -> Result<reqwest::Client, reqwest::Error> {
    reqwest::Client::builder().connect_timeout(CONNECT_TIMEOUT_SECS).read_timeout(STREAM_IDLE_TIMEOUT_SECS).redirect(reqwest::redirect::Policy::none()).build()
}

pub(crate) fn base(settings: &Value) -> Result<String, (ErrorClass, String)> {
    proto::url_guard::validate_adapter_settings(settings, false, true, true).map_err(|e| (ErrorClass::InvalidRequest, e))?;
    Ok(settings["base_url"].as_str().unwrap_or(DEFAULT_BASE).trim_end_matches('/').to_string())
}

pub(crate) fn normalize_model_id(raw: &str) -> Result<&str, (ErrorClass, String)> {
    let trimmed = raw.trim().strip_prefix("models/").unwrap_or(raw.trim());
    if trimmed.is_empty() || trimmed.contains(['?', '#', '/', '\\']) {
        return Err((ErrorClass::InvalidRequest, format!("invalid Gemini model id {raw:?}")));
    }
    Ok(trimmed)
}

async fn read_bounded_text(mut resp: reqwest::Response, max_bytes: usize) -> Result<String, String> {
    let mut out = Vec::new();
    while let Some(chunk) = resp.chunk().await.map_err(|e| format!("response stream broke: {e}"))? {
        if out.len().saturating_add(chunk.len()) > max_bytes {
            return Err(format!("response body exceeded {max_bytes} bytes"));
        }
        out.extend_from_slice(&chunk);
    }
    Ok(String::from_utf8_lossy(&out).into_owned())
}

pub fn main() {
    let socket = match proto::socket_arg() {
        Ok(s) => s,
        Err(e) => {
            eprintln!("{e}");
            std::process::exit(2);
        }
    };
    let rt = match tokio::runtime::Runtime::new() {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("tokio runtime: {e}");
            std::process::exit(1);
        }
    };
    let http = match build_http_client() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("http client: {e}");
            std::process::exit(1);
        }
    };
    if let Err(e) = rt.block_on(proto::serve(&socket, move |req, sink| handle(http.clone(), req, sink))) {
        eprintln!("adapter stopped: {e:#}");
        std::process::exit(1);
    }
}

pub(crate) fn zero_usage() -> Usage {
    Usage { input_tokens: 0, output_tokens: 0, cache_read_tokens: 0, cache_write_tokens: 0, cost_usd: 0.0 }
}

pub(crate) fn cost(settings: &Value, model: &str, u: &Usage) -> Option<f64> {
    let model = model.strip_prefix("models/").unwrap_or(model);
    let prices = settings["prices"].as_object()?;
    let (_, p) = prices.iter().filter(|(k, _)| model.starts_with(k.as_str())).max_by_key(|(k, _)| k.len())?;
    let g = |k: &str| p[k].as_f64().unwrap_or(0.0);
    let uncached = u.input_tokens.saturating_sub(u.cache_read_tokens) as f64;
    Some((uncached * g("input") + u.cache_read_tokens as f64 * g("cache_read") + u.output_tokens as f64 * g("output")) / 1_000_000.0)
}

pub(crate) fn unpriced(model: &str) -> String {
    format!("{model} has no price in this adapter's settings, so what it spends cannot be counted against a task's budget: add it under prices (USD per million tokens)")
}

pub(crate) fn classify(status: u16, body: &str) -> (ErrorClass, String) {
    let parsed: Value = serde_json::from_str(body).unwrap_or(Value::Null);
    let v = parsed.as_array().and_then(|a| a.first()).unwrap_or(&parsed);
    let kind = v["error"]["status"].as_str().unwrap_or_default();
    let detail = v["error"]["message"].as_str().map(String::from).unwrap_or_else(|| body.chars().take(300).collect());
    let class = match status {
        401 | 403 => ErrorClass::AuthExpired,
        429 => ErrorClass::UsageLimit,
        400 | 404 | 413 | 422 => ErrorClass::InvalidRequest,
        _ => ErrorClass::Unavailable,
    };
    (class, format!("Gemini returned {status}{}: {detail}", if kind.is_empty() { String::new() } else { format!(" ({kind})") }))
}

fn retry_after(h: &reqwest::header::HeaderMap) -> Option<f64> {
    h.get("retry-after").and_then(|v| v.to_str().ok()).and_then(|s| s.parse::<f64>().ok())
}

fn apply_headers(mut req: reqwest::RequestBuilder, settings: &Value, key: &str) -> reqwest::RequestBuilder {
    req = req.header("x-goog-api-key", key);
    if let Some(hs) = settings["headers"].as_object() {
        for (k, v) in hs {
            if !k.eq_ignore_ascii_case("x-goog-api-key") {
                if let Some(val) = v.as_str() {
                    req = req.header(k, val);
                }
            }
        }
    }
    req
}

/// Sanitize JSON Schema into the subset Gemini's `Schema` object supports.
pub(crate) fn sanitize_schema(v: &Value) -> Value {
    match v {
        Value::Object(map) => {
            let mut out = serde_json::Map::new();
            for (k, val) in map {
                if matches!(k.as_str(), "$schema" | "$id" | "additionalProperties" | "default") {
                    continue;
                }
                if k == "type" {
                    if let Value::Array(arr) = val {
                        if let Some(first) = arr.iter().find(|x| x.as_str() != Some("null")).cloned() {
                            out.insert("type".into(), first);
                        }
                        continue;
                    }
                }
                out.insert(k.clone(), sanitize_schema(val));
            }
            Value::Object(out)
        }
        Value::Array(arr) => Value::Array(arr.iter().map(sanitize_schema).collect()),
        other => other.clone(),
    }
}

pub(crate) fn request_body(p: &CompleteParams) -> Value {
    let mut call_names: HashMap<String, String> = HashMap::new();
    let mut contents = Vec::new();
    for m in &p.messages {
        match m.role {
            Role::User => {
                let mut parts = Vec::new();
                for b in &m.content {
                    match b {
                        Block::Text { text } if !text.is_empty() => parts.push(json!({ "text": text })),
                        Block::Text { .. } => {}
                        Block::Image { media_type, data_b64 } | Block::Document { media_type, data_b64, .. } => {
                            parts.push(json!({ "inlineData": { "mimeType": media_type, "data": data_b64 } }));
                        }
                        Block::ToolResult { call_id, content, is_error } => {
                            let name = call_names.get(call_id).cloned().unwrap_or_else(|| call_id.clone());
                            let text: String = content
                                .iter()
                                .filter_map(|c| match c {
                                    Block::Text { text } => Some(text.as_str()),
                                    _ => None,
                                })
                                .collect::<Vec<_>>()
                                .join("\n");
                            let resp = if *is_error { json!({ "error": text }) } else { json!({ "output": text }) };
                            parts.push(json!({ "functionResponse": { "name": name, "response": resp } }));
                            for c in content {
                                if let Block::Image { media_type, data_b64 } = c {
                                    parts.push(json!({ "inlineData": { "mimeType": media_type, "data": data_b64 } }));
                                }
                            }
                        }
                        Block::ToolCall { .. } => {}
                    }
                }
                if !parts.is_empty() {
                    contents.push(json!({ "role": "user", "parts": parts }));
                }
            }
            Role::Assistant => {
                let mut parts = Vec::new();
                if let Some(tp) = m.state.as_ref().and_then(|s| s["thought_parts"].as_array()) {
                    parts.extend(tp.iter().cloned());
                }
                let sigs = m.state.as_ref().and_then(|s| s["call_signatures"].as_object());
                for b in &m.content {
                    match b {
                        Block::Text { text } if !text.is_empty() => parts.push(json!({ "text": text })),
                        Block::ToolCall { id, name, input } => {
                            call_names.insert(id.clone(), name.clone());
                            let mut part = json!({ "functionCall": { "name": name, "args": input } });
                            if let Some(sig) = sigs.and_then(|m| m.get(id)).and_then(Value::as_str) {
                                part["thoughtSignature"] = json!(sig);
                            }
                            parts.push(part);
                        }
                        _ => {}
                    }
                }
                if !parts.is_empty() {
                    contents.push(json!({ "role": "model", "parts": parts }));
                }
            }
        }
    }

    let mut body = json!({ "contents": contents });
    if !p.system.is_empty() {
        body["systemInstruction"] = json!({ "parts": [{ "text": p.system }] });
    }
    if !p.tools.is_empty() {
        let decls: Vec<Value> = p
            .tools
            .iter()
            .map(|t| {
                let params = sanitize_schema(&t.input_schema);
                json!({ "name": t.name, "description": t.description, "parameters": params })
            })
            .collect();
        body["tools"] = json!([{ "functionDeclarations": decls }]);
    }
    let mut gen = serde_json::Map::new();
    if p.max_tokens > 0 {
        gen.insert("maxOutputTokens".into(), json!(p.max_tokens));
    }
    if let Some(effort) = p.settings["reasoning_effort"].as_str() {
        let custom = p.settings["thinking_budgets"].get(effort).and_then(Value::as_u64);
        let budget = match effort {
            "off" => custom.or(Some(THINKING_BUDGET_OFF_TOKENS)),
            "low" => custom.or(Some(THINKING_BUDGET_LOW_TOKENS)),
            "medium" => custom.or(Some(THINKING_BUDGET_MEDIUM_TOKENS)),
            "high" | "max" => custom.or(Some(THINKING_BUDGET_HIGH_TOKENS)),
            _ => None,
        };
        if let Some(b) = budget {
            // Gemini 2.5 Pro refuses thinkingBudget == 0.
            if !(b == 0 && p.model.contains("pro")) {
                gen.insert("thinkingConfig".into(), json!({ "thinkingBudget": b }));
            }
        }
    }
    if !gen.is_empty() {
        body["generationConfig"] = Value::Object(gen);
    }
    body
}

async fn handle(http: reqwest::Client, req: Request, mut sink: Sink) -> anyhow::Result<()> {
    match req {
        Request::Hello {} => sink.send(&Event::Hello { contract: proto::CONTRACT.into(), adapter: "gemini".into(), version: env!("CARGO_PKG_VERSION").into() }).await,
        Request::Catalog { settings, credential } => catalog(&http, &settings, credential, &mut sink).await,
        Request::Complete(p) => complete(&http, p, &mut sink).await,
        Request::Quote { settings, model, input_tokens, output_tokens } => {
            let input_usd = cost(&settings, &model, &Usage { input_tokens, ..zero_usage() });
            let output_usd = cost(&settings, &model, &Usage { output_tokens, ..zero_usage() });
            match input_usd.zip(output_usd) {
                Some((input_usd, output_usd)) => sink.send(&Event::Quote { input_usd, output_usd }).await,
                None => sink.error(ErrorClass::InvalidRequest, unpriced(&model)).await,
            }
        }
        Request::EstimatePrompt(p) => {
            let full = CompleteParams {
                model: p.model,
                settings: p.settings,
                credential: None,
                system: p.system,
                messages: p.messages,
                tools: p.tools,
                max_tokens: 0,
                conversation: None,
            };
            let body = request_body(&full);
            let chars = serde_json::to_string(&body).map(|s| s.len()).unwrap_or(0);
            sink.send(&Event::PromptSize { input_tokens: proto::chars_to_tokens(chars) }).await
        }
        Request::Image(_) => sink.error(ErrorClass::InvalidRequest, "this adapter cannot make images").await,
        Request::AuthRevoke { .. } => {
            let detail = "an API key is revoked in Google AI Studio (https://aistudio.google.com/apikey)".into();
            sink.send(&Event::AuthRevoked { at_provider: false, detail }).await
        }
        Request::AuthBegin { .. } => {
            sink.send(&Event::AuthStep {
                flow: json!({ "kind": "api_key" }),
                url: Some("https://aistudio.google.com/apikey".into()),
                user_code: None,
                instructions: "Create a Gemini API key in Google AI Studio and paste it here.".into(),
            })
            .await
        }
        Request::AuthComplete { settings, input, .. } => {
            let base_url = match base(&settings) {
                Ok(u) => u,
                Err((c, m)) => return sink.error(c, m).await,
            };
            let key = input["api_key"].as_str().unwrap_or_default().trim().to_string();
            if key.is_empty() {
                return sink.error(ErrorClass::AuthExpired, "no API key given").await;
            }
            let r = apply_headers(http.get(format!("{base_url}/models?pageSize=10")), &settings, &key).send().await;
            match r {
                Ok(r) if r.status().is_success() => sink.send(&Event::AuthDone { credential: key }).await,
                Ok(r) => {
                    let status = r.status().as_u16();
                    let body = read_bounded_text(r, MAX_NON_STREAM_BODY_BYTES).await.unwrap_or_default();
                    let (class, msg) = classify(status, &body);
                    sink.error(class, msg).await
                }
                Err(e) => sink.error(ErrorClass::Unavailable, format!("could not reach Gemini: {e}")).await,
            }
        }
    }
}

async fn catalog(http: &reqwest::Client, settings: &Value, credential: Option<String>, sink: &mut Sink) -> anyhow::Result<()> {
    let base_url = match base(settings) {
        Ok(u) => u,
        Err((c, m)) => return sink.error(c, m).await,
    };
    let Some(key) = credential else {
        return sink.error(ErrorClass::AuthExpired, "no credential in the vault; sign in first").await;
    };
    let resp = match apply_headers(http.get(format!("{base_url}/models?pageSize=100")), settings, &key).send().await {
        Ok(r) => r,
        Err(e) => return sink.error(ErrorClass::Unavailable, format!("could not reach Gemini: {e}")).await,
    };
    let status = resp.status().as_u16();
    let text = match read_bounded_text(resp, MAX_NON_STREAM_BODY_BYTES).await {
        Ok(t) => t,
        Err(e) => {
            if !(200..300).contains(&status) {
                let (c, m) = classify(status, &e);
                return sink.error(c, m).await;
            }
            return sink.error(ErrorClass::Malformed, e).await;
        }
    };
    if !(200..300).contains(&status) {
        let (c, m) = classify(status, &text);
        return sink.error(c, m).await;
    }
    let v: Value = match serde_json::from_str(&text) {
        Ok(v) => v,
        Err(_) => return sink.error(ErrorClass::Malformed, "Gemini model list is not JSON").await,
    };
    let models = parse_catalog(&v, settings);
    sink.send(&Event::Catalog { models }).await
}

pub(crate) fn parse_catalog(v: &Value, settings: &Value) -> Vec<ModelInfo> {
    let fixed: Vec<String> = settings["fixed_models"].as_array().into_iter().flatten().filter_map(|m| m.as_str().map(String::from)).collect();
    v["models"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|m| {
            let raw = m["name"].as_str()?;
            let id = raw.strip_prefix("models/").unwrap_or(raw);
            let ctx = m["inputTokenLimit"].as_u64();
            Some(ModelInfo { id: id.into(), fixed_version: fixed.iter().any(|f| f == id), context_window: ctx, native_adaptive_reasoning: None })
        })
        .collect()
}

async fn complete(http: &reqwest::Client, p: CompleteParams, sink: &mut Sink) -> anyhow::Result<()> {
    let base_url = match base(&p.settings) {
        Ok(u) => u,
        Err((c, m)) => return sink.error(c, m).await,
    };
    let model_id = match normalize_model_id(&p.model) {
        Ok(m) => m,
        Err((c, m)) => return sink.error(c, m).await,
    };
    let Some(key) = p.credential.as_deref() else {
        return sink.error(ErrorClass::AuthExpired, "no credential in the vault; sign in first").await;
    };
    let body = request_body(&p);
    let url = format!("{base_url}/models/{model_id}:streamGenerateContent?alt=sse");
    let req = apply_headers(http.post(&url).header("content-type", "application/json"), &p.settings, key).json(&body);
    let resp = match req.send().await {
        Ok(r) => r,
        Err(e) => return sink.error(ErrorClass::Unavailable, format!("could not reach Gemini: {e}")).await,
    };
    let status = resp.status().as_u16();
    if !(200..300).contains(&status) {
        let retry = retry_after(resp.headers());
        let text = read_bounded_text(resp, MAX_NON_STREAM_BODY_BYTES).await.unwrap_or_default();
        let (class, message) = classify(status, &text);
        return sink.send(&Event::Error { class, message, retry_after_s: retry }).await;
    }

    let is_sse = resp.headers().get("content-type").and_then(|v| v.to_str().ok()).is_some_and(|v| v.starts_with("text/event-stream"));
    let mut turn = sse::Turn::default();
    if is_sse {
        let mut stream = sse::Sse::new(resp);
        while let Some(next) = stream.next().await {
            let v = match next {
                Ok(v) => v,
                Err((c, m)) => return fail(sink, &p.settings, &p.model, &turn.usage, turn.served.as_deref(), c, m).await,
            };
            if let Err((c, m)) = turn.apply_chunk(&v, sink).await? {
                return fail(sink, &p.settings, &p.model, &turn.usage, turn.served.as_deref(), c, m).await;
            }
        }
    } else {
        let text = match read_bounded_text(resp, MAX_NON_STREAM_BODY_BYTES).await {
            Ok(t) => t,
            Err(e) => return sink.error(ErrorClass::Malformed, e).await,
        };
        let parsed: Value = match serde_json::from_str(&text) {
            Ok(v) => v,
            Err(_) => return sink.error(ErrorClass::Malformed, "Gemini response is not JSON").await,
        };
        let chunks = if let Some(arr) = parsed.as_array() { arr.clone() } else { vec![parsed] };
        for chunk in chunks {
            if let Err((c, m)) = turn.apply_chunk(&chunk, sink).await? {
                return fail(sink, &p.settings, &p.model, &turn.usage, turn.served.as_deref(), c, m).await;
            }
        }
    }
    turn.emit_end(sink, &p.settings, &p.model).await
}

pub(crate) async fn fail(sink: &mut Sink, settings: &Value, model: &str, usage: &Usage, served: Option<&str>, class: ErrorClass, message: impl Into<String>) -> anyhow::Result<()> {
    let mut usage = usage.clone();
    usage.cost_usd = served.and_then(|m| cost(settings, m, &usage)).or_else(|| cost(settings, model, &usage)).unwrap_or_default();
    sink.charged_error(&usage, class, message).await
}

pub(crate) async fn finish(sink: &mut Sink, settings: &Value, model: &str, mut usage: Usage, served: Option<String>, stop: &str) -> anyhow::Result<()> {
    usage.cost_usd = served.as_deref().and_then(|m| cost(settings, m, &usage)).or_else(|| cost(settings, model, &usage)).unwrap_or_default();
    sink.send(&Event::Usage(usage)).await?;
    let served = served.filter(|s| !s.is_empty()).unwrap_or_else(|| model.strip_prefix("models/").unwrap_or(model).to_string());
    sink.send(&Event::ServedModel { id: served }).await?;
    sink.send(&Event::Done { stop: stop.into() }).await
}
