use anyhow::{anyhow, Result};
use chrono::Utc;
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{OnceLock, RwLock};

const USER_AGENT: &str = "antigravity/2.36.0 darwin/arm64";
static REQ_COUNTER: AtomicU64 = AtomicU64::new(1);
const LIVE_MODELS_TTL_SECS: u64 = 600;
static LIVE_MODELS_CACHE: OnceLock<RwLock<(Vec<String>, u64)>> = OnceLock::new();

const DEFAULT_MODELS: &[&str] = &[
    "gemini-3-flash",
    "gemini-3.1-flash-lite",
    "gemini-3.5-flash-lite",
    "gemini-2.5-flash",
    "gemini-2.5-flash-lite",
    "gemini-2.5-flash-thinking",
    "gemini-3.8-flash-tiered",
    "gemini-4-hydrogen-sonar",
    "gemini-3.1-flash-image",
    "gemini-nano-banana-3",
    "tab_flash_lite_preview",
    "tab_jump_flash_lite_preview",
];

fn now_epoch_secs() -> u64 {
    Utc::now().timestamp().max(0) as u64
}

pub fn update_live_models(models: Vec<String>) {
    let mut filtered: Vec<String> = models
        .into_iter()
        .map(|m| m.trim().to_string())
        .filter(|m| !m.is_empty() && !m.to_ascii_lowercase().contains("disabled"))
        .collect();
    filtered.sort();
    filtered.dedup();
    if filtered.is_empty() {
        return;
    }
    let cache = LIVE_MODELS_CACHE.get_or_init(|| RwLock::new((Vec::new(), 0)));
    if let Ok(mut guard) = cache.write() {
        *guard = (filtered, now_epoch_secs());
    }
}

pub fn live_model_ids() -> Vec<String> {
    if let Some(cache) = LIVE_MODELS_CACHE.get() {
        if let Ok(guard) = cache.read() {
            let (ref models, ts) = *guard;
            if !models.is_empty() && now_epoch_secs().saturating_sub(ts) < LIVE_MODELS_TTL_SECS {
                return models.clone();
            }
        }
    }
    DEFAULT_MODELS.iter().map(|s| (*s).to_string()).collect()
}

fn next_request_id() -> String {
    let seq = REQ_COUNTER.fetch_add(1, Ordering::Relaxed);
    let ts = Utc::now().timestamp_millis();
    format!("agent-{ts}-{seq}")
}

pub fn default_model_ids() -> &'static [&'static str] {
    DEFAULT_MODELS
}

pub fn is_claude_model(model: &str) -> bool {
    let lower = model.to_ascii_lowercase();
    lower.contains("claude") || lower.contains("opus") || lower.contains("sonnet") || lower.contains("haiku")
}

pub fn resolve_model_alias(requested: &str, custom_aliases: &HashMap<String, String>) -> String {
    let trimmed = requested.trim();
    if trimmed.is_empty() {
        return "gemini-3-flash".to_string();
    }
    let lower = trimmed.to_ascii_lowercase();

    for (k, v) in custom_aliases {
        if k.trim().eq_ignore_ascii_case(trimmed) && !v.trim().is_empty() {
            return v.trim().to_string();
        }
    }

    if lower == "claude-sonnet-4-6" || lower.starts_with("claude-sonnet-4-6-") {
        return "claude-sonnet-4-6-thinking".to_string();
    }
    if lower == "claude-opus-4-6"
        || lower == "claude-opus-4.6"
        || lower == "claude-opus-4.6-thinking"
        || lower.starts_with("claude-opus-4-6-")
        || lower.starts_with("claude-opus-4.6-")
    {
        return "claude-opus-4-6-thinking".to_string();
    }
    if lower == "gemini-4-argon" {
        return "gemini-4-argon-high".to_string();
    }
    if lower == "gemini-3-pro" {
        return "gemini-3-pro-preview".to_string();
    }
    if lower.starts_with("gpt-4") || lower.starts_with("gpt-3.5") {
        return "gemini-3-flash".to_string();
    }

    trimmed.to_string()
}

fn count_json_bytes(val: &Value) -> u64 {
    match val {
        Value::Null => 4,
        Value::Bool(b) => {
            if *b {
                4
            } else {
                5
            }
        }
        Value::Number(n) => {
            let mut buf = [0u8; 32];
            use std::io::Write;
            let mut cursor = &mut buf[..];
            let _ = write!(cursor, "{n}");
            (32 - cursor.len()) as u64
        }
        Value::String(s) => s.len() as u64 + 2,
        Value::Array(arr) => {
            let mut total = 2u64;
            for (idx, item) in arr.iter().enumerate() {
                if idx > 0 {
                    total += 1;
                }
                total += count_json_bytes(item);
            }
            total
        }
        Value::Object(map) => {
            let mut total = 2u64;
            for (idx, (k, v)) in map.iter().enumerate() {
                if idx > 0 {
                    total += 1;
                }
                total += k.len() as u64 + 3 + count_json_bytes(v);
            }
            total
        }
    }
}

pub fn estimate_tokens_from_json(body: &Value) -> u64 {
    let bytes = count_json_bytes(body);
    (bytes / 4).max(1)
}

fn default_safety_settings() -> Value {
    json!([
        {"category": "HARM_CATEGORY_HARASSMENT", "threshold": "OFF"},
        {"category": "HARM_CATEGORY_HATE_SPEECH", "threshold": "OFF"},
        {"category": "HARM_CATEGORY_SEXUALLY_EXPLICIT", "threshold": "OFF"},
        {"category": "HARM_CATEGORY_DANGEROUS_CONTENT", "threshold": "OFF"},
        {"category": "HARM_CATEGORY_CIVIC_INTEGRITY", "threshold": "OFF"}
    ])
}

fn strip_unsupported_schema_keys(val: &Value) -> Value {
    match val {
        Value::Object(map) => {
            let mut out = Map::new();
            for (k, v) in map {
                if matches!(
                    k.as_str(),
                    "$schema"
                        | "additionalProperties"
                        | "$defs"
                        | "definitions"
                        | "$id"
                        | "$ref"
                        | "anyOf"
                        | "oneOf"
                        | "allOf"
                        | "default"
                        | "const"
                        | "patternProperties"
                        | "exclusiveMinimum"
                        | "exclusiveMaximum"
                ) {
                    continue;
                }
                if k == "properties" {
                    if let Value::Object(props) = v {
                        let mut clean_props = Map::new();
                        for (prop_name, prop_schema) in props {
                            clean_props
                                .insert(prop_name.clone(), strip_unsupported_schema_keys(prop_schema));
                        }
                        out.insert(k.clone(), Value::Object(clean_props));
                        continue;
                    }
                }
                out.insert(k.clone(), strip_unsupported_schema_keys(v));
            }
            if !out.contains_key("type") {
                if let Some(branches) = map
                    .get("anyOf")
                    .or_else(|| map.get("oneOf"))
                    .and_then(|v| v.as_array())
                {
                    for branch in branches {
                        let Some(bo) = branch.as_object() else {
                            continue;
                        };
                        if bo.get("type").and_then(|v| v.as_str()) == Some("null") {
                            continue;
                        }
                        let sanitized = strip_unsupported_schema_keys(branch);
                        if let Value::Object(so) = sanitized {
                            let has_schema_shape = so.contains_key("type")
                                || so.contains_key("properties")
                                || so.contains_key("items")
                                || so.contains_key("enum");
                            if has_schema_shape {
                                for (bk, bv) in so {
                                    out.entry(bk).or_insert(bv);
                                }
                                break;
                            }
                        }
                    }
                }
            }
            Value::Object(out)
        }
        Value::Array(arr) => Value::Array(arr.iter().map(strip_unsupported_schema_keys).collect()),
        other => other.clone(),
    }
}

fn push_content(contents: &mut Vec<Value>, role: &str, mut parts: Vec<Value>) {
    if parts.is_empty() {
        return;
    }
    if let Some(last) = contents.last_mut() {
        if last.get("role").and_then(|v| v.as_str()) == Some(role) {
            if let Some(existing) = last.get_mut("parts").and_then(|v| v.as_array_mut()) {
                existing.append(&mut parts);
                return;
            }
        }
    }
    contents.push(json!({ "role": role, "parts": parts }));
}

fn extract_inline_data_markdown(part: &Value) -> Option<String> {
    let inline = part
        .get("inlineData")
        .or_else(|| part.get("inline_data"))
        .and_then(|v| v.as_object())?;
    let data = inline.get("data").and_then(|v| v.as_str())?.trim();
    if data.is_empty() {
        return None;
    }
    let mime = inline
        .get("mimeType")
        .or_else(|| inline.get("mime_type"))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("image/png");
    Some(format!("![image](data:{mime};base64,{data})"))
}

fn wrap_cloudcode_envelope(
    inner_request: Value,
    project_id: &str,
    model: &str,
    has_tools: bool,
) -> Value {
    let mut envelope = Map::new();
    if !project_id.trim().is_empty() {
        envelope.insert("project".to_string(), Value::String(project_id.trim().to_string()));
    }
    envelope.insert("model".to_string(), Value::String(model.to_string()));
    envelope.insert("userAgent".to_string(), Value::String(USER_AGENT.to_string()));
    envelope.insert("requestId".to_string(), Value::String(next_request_id()));
    if has_tools {
        envelope.insert("requestType".to_string(), Value::String("agent".to_string()));
    }
    envelope.insert("request".to_string(), inner_request);
    Value::Object(envelope)
}

fn is_image_model(model: &str) -> bool {
    let lower = model.to_ascii_lowercase();
    lower.contains("nano-banana") || lower.contains("image")
}

pub fn gemini_to_cloudcode_envelope(req: &Value, project_id: &str, model: &str) -> Value {
    let mut inner = req.as_object().cloned().unwrap_or_default();
    // Never forward sessionId to v1internal CloudCode.
    inner.remove("sessionId");
    if is_image_model(model) {
        if let Some(Value::Object(cfg)) = inner.get_mut("generationConfig") {
            cfg.remove("maxOutputTokens");
        }
    }
    if !inner.contains_key("safetySettings") {
        inner.insert("safetySettings".to_string(), default_safety_settings());
    }
    let has_tools = inner
        .get("tools")
        .and_then(|v| v.as_array())
        .map(|a| !a.is_empty())
        .unwrap_or(false);
    wrap_cloudcode_envelope(Value::Object(inner), project_id, model, has_tools)
}

pub fn unwrap_cloudcode_response(resp: &Value) -> Value {
    resp.get("response").cloned().unwrap_or_else(|| resp.clone())
}

fn borrow_cloudcode_response(resp: &Value) -> &Value {
    resp.get("response").unwrap_or(resp)
}

fn parse_data_url(url: &str) -> Option<(String, String)> {
    let rest = url.strip_prefix("data:")?;
    let (meta, data) = rest.split_once(',')?;
    let mime = meta.split(';').next().unwrap_or("image/png").trim();
    if meta.contains(";base64") {
        Some((mime.to_string(), data.trim().to_string()))
    } else {
        None
    }
}

fn openai_content_to_parts(content: &Value) -> Vec<Value> {
    let mut parts = Vec::new();
    match content {
        Value::String(s) => {
            if !s.is_empty() {
                parts.push(json!({ "text": s }));
            }
        }
        Value::Array(items) => {
            for item in items {
                let Some(obj) = item.as_object() else {
                    continue;
                };
                match obj.get("type").and_then(|v| v.as_str()).unwrap_or("") {
                    "text" | "input_text" => {
                        if let Some(t) = obj.get("text").and_then(|v| v.as_str()) {
                            if !t.is_empty() {
                                parts.push(json!({ "text": t }));
                            }
                        }
                    }
                    "image_url" => {
                        let url = obj
                            .get("image_url")
                            .and_then(|u| u.get("url").or(Some(u)))
                            .and_then(|v| v.as_str())
                            .unwrap_or("");
                        if let Some((mime, data)) = parse_data_url(url) {
                            parts.push(json!({
                                "inlineData": {
                                    "mimeType": mime,
                                    "data": data
                                }
                            }));
                        }
                    }
                    _ => {}
                }
            }
        }
        _ => {}
    }
    parts
}

pub fn openai_to_cloudcode(req: &Value, project_id: &str, model: &str) -> Result<Value> {
    let obj = req
        .as_object()
        .ok_or_else(|| anyhow!("OpenAI request must be a JSON object"))?;
    let messages = obj
        .get("messages")
        .and_then(|v| v.as_array())
        .ok_or_else(|| anyhow!("missing 'messages' array"))?;

    let mut system_parts: Vec<Value> = Vec::new();
    let mut contents: Vec<Value> = Vec::new();
    let mut tool_id_to_name: HashMap<String, String> = HashMap::new();

    for msg in messages {
        let Some(m) = msg.as_object() else {
            continue;
        };
        let role = m.get("role").and_then(|v| v.as_str()).unwrap_or("user");
        match role {
            "system" | "developer" => {
                if let Some(c) = m.get("content") {
                    system_parts.extend(openai_content_to_parts(c));
                }
            }
            "user" => {
                let parts = m
                    .get("content")
                    .map(openai_content_to_parts)
                    .unwrap_or_default();
                push_content(&mut contents, "user", parts);
            }
            "assistant" => {
                let mut parts = Vec::new();
                if let Some(rc) = m.get("reasoning_content").and_then(|v| v.as_str()) {
                    if !rc.is_empty() {
                        parts.push(json!({ "text": rc, "thought": true }));
                    }
                }
                if let Some(c) = m.get("content") {
                    parts.extend(openai_content_to_parts(c));
                }
                if let Some(tcs) = m.get("tool_calls").and_then(|v| v.as_array()) {
                    for tc in tcs {
                        let id = tc.get("id").and_then(|v| v.as_str()).unwrap_or("");
                        let func = tc.get("function").and_then(|v| v.as_object());
                        let name = func
                            .and_then(|f| f.get("name"))
                            .and_then(|v| v.as_str())
                            .unwrap_or("");
                        let args_str = func
                            .and_then(|f| f.get("arguments"))
                            .and_then(|v| v.as_str())
                            .unwrap_or("{}");
                        let args: Value =
                            serde_json::from_str(args_str).unwrap_or_else(|_| json!({}));
                        if !id.is_empty() && !name.is_empty() {
                            tool_id_to_name.insert(id.to_string(), name.to_string());
                        }
                        let mut fc = Map::new();
                        if !id.is_empty() {
                            fc.insert("id".to_string(), Value::String(id.to_string()));
                        }
                        fc.insert("name".to_string(), Value::String(name.to_string()));
                        fc.insert("args".to_string(), args);
                        parts.push(json!({ "functionCall": Value::Object(fc) }));
                    }
                }
                push_content(&mut contents, "model", parts);
            }
            "tool" => {
                let call_id = m.get("tool_call_id").and_then(|v| v.as_str()).unwrap_or("");
                let name = m
                    .get("name")
                    .and_then(|v| v.as_str())
                    .map(str::to_string)
                    .or_else(|| tool_id_to_name.get(call_id).cloned())
                    .unwrap_or_else(|| "tool".to_string());
                let raw_content = m.get("content").and_then(|v| v.as_str()).unwrap_or("");
                let parsed_resp: Value = serde_json::from_str(raw_content)
                    .unwrap_or_else(|_| json!({ "result": raw_content }));
                let mut fr = Map::new();
                if !call_id.is_empty() {
                    fr.insert("id".to_string(), Value::String(call_id.to_string()));
                }
                fr.insert("name".to_string(), Value::String(name));
                fr.insert("response".to_string(), parsed_resp);
                push_content(
                    &mut contents,
                    "user",
                    vec![json!({ "functionResponse": Value::Object(fr) })],
                );
            }
            _ => {}
        }
    }

    let mut inner = Map::new();
    if !system_parts.is_empty() {
        inner.insert(
            "systemInstruction".to_string(),
            json!({ "parts": system_parts }),
        );
    }
    inner.insert("contents".to_string(), Value::Array(contents));

    let mut has_tools = false;
    if let Some(tools) = obj.get("tools").and_then(|v| v.as_array()) {
        let mut decls = Vec::new();
        for t in tools {
            let func = t.get("function").unwrap_or(t);
            let Some(fo) = func.as_object() else {
                continue;
            };
            let Some(name) = fo.get("name").and_then(|v| v.as_str()) else {
                continue;
            };
            let mut decl = Map::new();
            decl.insert("name".to_string(), Value::String(name.to_string()));
            if let Some(desc) = fo.get("description").and_then(|v| v.as_str()) {
                decl.insert("description".to_string(), Value::String(desc.to_string()));
            }
            if let Some(params) = fo.get("parameters") {
                decl.insert(
                    "parameters".to_string(),
                    strip_unsupported_schema_keys(params),
                );
            }
            decls.push(Value::Object(decl));
        }
        if !decls.is_empty() {
            has_tools = true;
            inner.insert(
                "tools".to_string(),
                json!([{ "functionDeclarations": decls }]),
            );
        }
    }

    let mut gen_cfg = Map::new();
    if !is_image_model(model) {
        if let Some(max_tok) = obj
            .get("max_completion_tokens")
            .or_else(|| obj.get("max_tokens"))
            .and_then(|v| v.as_u64())
        {
            gen_cfg.insert("maxOutputTokens".to_string(), json!(max_tok));
        }
    }
    if let Some(temp) = obj.get("temperature").and_then(|v| v.as_f64()) {
        gen_cfg.insert("temperature".to_string(), json!(temp));
    }
    if let Some(top_p) = obj.get("top_p").and_then(|v| v.as_f64()) {
        gen_cfg.insert("topP".to_string(), json!(top_p));
    }
    if let Some(stop) = obj.get("stop") {
        let stops: Vec<Value> = match stop {
            Value::String(s) => vec![Value::String(s.clone())],
            Value::Array(arr) => arr.iter().filter(|v| v.is_string()).cloned().collect(),
            _ => Vec::new(),
        };
        if !stops.is_empty() {
            gen_cfg.insert("stopSequences".to_string(), Value::Array(stops));
        }
    }
    if !gen_cfg.is_empty() {
        inner.insert("generationConfig".to_string(), Value::Object(gen_cfg));
    }
    inner.insert("safetySettings".to_string(), default_safety_settings());

    Ok(wrap_cloudcode_envelope(
        Value::Object(inner),
        project_id,
        model,
        has_tools,
    ))
}

fn extract_usage(unwrapped: &Value) -> (u64, u64, u64, u64) {
    let meta = unwrapped.get("usageMetadata");
    let prompt = meta
        .and_then(|m| m.get("promptTokenCount"))
        .and_then(|v| v.as_u64())
        .unwrap_or(0);
    let candidates = meta
        .and_then(|m| m.get("candidatesTokenCount"))
        .and_then(|v| v.as_u64())
        .unwrap_or(0);
    let cached = meta
        .and_then(|m| m.get("cachedContentTokenCount"))
        .and_then(|v| v.as_u64())
        .unwrap_or(0);
    let thoughts = meta
        .and_then(|m| m.get("thoughtsTokenCount"))
        .and_then(|v| v.as_u64())
        .unwrap_or(0);
    (prompt, candidates, cached, thoughts)
}

fn map_finish_reason_openai(reason: Option<&str>, has_tools: bool) -> &'static str {
    if has_tools {
        return "tool_calls";
    }
    match reason.unwrap_or("STOP") {
        "MAX_TOKENS" => "length",
        "SAFETY" | "RECITATION" | "PROHIBITED_CONTENT" => "content_filter",
        _ => "stop",
    }
}

pub fn cloudcode_to_openai(resp: &Value, model: &str, req_id: &str) -> Value {
    let unwrapped = borrow_cloudcode_response(resp);
    let cand = unwrapped
        .get("candidates")
        .and_then(|v| v.as_array())
        .and_then(|a| a.first());

    let mut text = String::new();
    let mut reasoning = String::new();
    let mut tool_calls = Vec::new();

    if let Some(parts) = cand
        .and_then(|c| c.get("content"))
        .and_then(|c| c.get("parts"))
        .and_then(|p| p.as_array())
    {
        for (idx, part) in parts.iter().enumerate() {
            if part.get("thought").and_then(|v| v.as_bool()).unwrap_or(false) {
                if let Some(t) = part.get("text").and_then(|v| v.as_str()) {
                    reasoning.push_str(t);
                }
            } else if let Some(fc) = part.get("functionCall").and_then(|v| v.as_object()) {
                let id = fc
                    .get("id")
                    .and_then(|v| v.as_str())
                    .map(str::to_string)
                    .unwrap_or_else(|| format!("call_{req_id}_{idx}"));
                let name = fc.get("name").and_then(|v| v.as_str()).unwrap_or("");
                let args = fc.get("args").cloned().unwrap_or_else(|| json!({}));
                tool_calls.push(json!({
                    "id": id,
                    "type": "function",
                    "function": {
                        "name": name,
                        "arguments": serde_json::to_string(&args).unwrap_or_else(|_| "{}".to_string())
                    }
                }));
            } else if let Some(md) = extract_inline_data_markdown(part) {
                if !text.is_empty() && !text.ends_with('\n') {
                    text.push_str("\n\n");
                }
                text.push_str(&md);
            } else if let Some(t) = part.get("text").and_then(|v| v.as_str()) {
                text.push_str(t);
            }
        }
    }

    let finish_raw = cand.and_then(|c| c.get("finishReason")).and_then(|v| v.as_str());
    let finish_reason = map_finish_reason_openai(finish_raw, !tool_calls.is_empty());
    let (prompt_tokens, completion_tokens, cached_tokens, thoughts_tokens) =
        extract_usage(unwrapped);

    let mut message = Map::new();
    message.insert("role".to_string(), Value::String("assistant".to_string()));
    if text.is_empty() && !tool_calls.is_empty() {
        message.insert("content".to_string(), Value::Null);
    } else {
        message.insert("content".to_string(), Value::String(text));
    }
    if !reasoning.is_empty() {
        message.insert("reasoning_content".to_string(), Value::String(reasoning));
    }
    if !tool_calls.is_empty() {
        message.insert("tool_calls".to_string(), Value::Array(tool_calls));
    }

    let mut usage = Map::new();
    usage.insert("prompt_tokens".to_string(), json!(prompt_tokens));
    usage.insert("completion_tokens".to_string(), json!(completion_tokens));
    usage.insert("total_tokens".to_string(), json!(prompt_tokens + completion_tokens));
    if cached_tokens > 0 {
        usage.insert("prompt_tokens_details".to_string(), json!({ "cached_tokens": cached_tokens }));
    }
    if thoughts_tokens > 0 {
        usage.insert(
            "completion_tokens_details".to_string(),
            json!({ "reasoning_tokens": thoughts_tokens }),
        );
    }

    json!({
        "id": format!("chatcmpl-{req_id}"),
        "object": "chat.completion",
        "created": Utc::now().timestamp(),
        "model": model,
        "choices": [{
            "index": 0,
            "message": Value::Object(message),
            "finish_reason": finish_reason
        }],
        "usage": Value::Object(usage)
    })
}

pub struct OpenAiStreamState {
    pub req_id: String,
    pub model: String,
    pub sent_role: bool,
    pub tool_index: usize,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cached_tokens: u64,
}

impl OpenAiStreamState {
    pub fn new(req_id: String, model: String) -> Self {
        Self {
            req_id,
            model,
            sent_role: false,
            tool_index: 0,
            input_tokens: 0,
            output_tokens: 0,
            cached_tokens: 0,
        }
    }
}

pub fn cloudcode_sse_frame_to_openai_chunks(
    frame: &Value,
    state: &mut OpenAiStreamState,
) -> Vec<Value> {
    let unwrapped = borrow_cloudcode_response(frame);
    let (in_tok, out_tok, cached_tok, _) = extract_usage(unwrapped);
    if in_tok > 0 {
        state.input_tokens = in_tok;
    }
    if out_tok > 0 {
        state.output_tokens = out_tok;
    }
    if cached_tok > 0 {
        state.cached_tokens = cached_tok;
    }

    let mut chunks = Vec::new();
    let created = Utc::now().timestamp();
    let cand = unwrapped
        .get("candidates")
        .and_then(|v| v.as_array())
        .and_then(|a| a.first());

    let mut saw_tool = false;
    if let Some(parts) = cand
        .and_then(|c| c.get("content"))
        .and_then(|c| c.get("parts"))
        .and_then(|p| p.as_array())
    {
        for part in parts {
            let mut delta = Map::new();
            if !state.sent_role {
                delta.insert("role".to_string(), Value::String("assistant".to_string()));
                state.sent_role = true;
            }
            if part.get("thought").and_then(|v| v.as_bool()).unwrap_or(false) {
                if let Some(t) = part.get("text").and_then(|v| v.as_str()) {
                    if !t.is_empty() {
                        delta.insert("reasoning_content".to_string(), Value::String(t.to_string()));
                    }
                }
            } else if let Some(fc) = part.get("functionCall").and_then(|v| v.as_object()) {
                saw_tool = true;
                let idx = state.tool_index;
                state.tool_index += 1;
                let id = fc
                    .get("id")
                    .and_then(|v| v.as_str())
                    .map(str::to_string)
                    .unwrap_or_else(|| format!("call_{}_{}", state.req_id, idx));
                let name = fc.get("name").and_then(|v| v.as_str()).unwrap_or("");
                let args = fc.get("args").cloned().unwrap_or_else(|| json!({}));
                delta.insert(
                    "tool_calls".to_string(),
                    json!([{
                        "index": idx,
                        "id": id,
                        "type": "function",
                        "function": {
                            "name": name,
                            "arguments": serde_json::to_string(&args).unwrap_or_else(|_| "{}".to_string())
                        }
                    }]),
                );
            } else if let Some(md) = extract_inline_data_markdown(part) {
                delta.insert("content".to_string(), Value::String(md));
            } else if let Some(t) = part.get("text").and_then(|v| v.as_str()) {
                if !t.is_empty() {
                    delta.insert("content".to_string(), Value::String(t.to_string()));
                }
            }

            if delta.len() > 1 || (!delta.contains_key("role") && !delta.is_empty()) || (delta.contains_key("role") && parts.len() == 1) {
                chunks.push(json!({
                    "id": format!("chatcmpl-{}", state.req_id),
                    "object": "chat.completion.chunk",
                    "created": created,
                    "model": state.model,
                    "choices": [{
                        "index": 0,
                        "delta": Value::Object(delta),
                        "finish_reason": Value::Null
                    }]
                }));
            }
        }
    }

    if let Some(fr) = cand.and_then(|c| c.get("finishReason")).and_then(|v| v.as_str()) {
        let mapped = map_finish_reason_openai(Some(fr), saw_tool || state.tool_index > 0);
        chunks.push(json!({
            "id": format!("chatcmpl-{}", state.req_id),
            "object": "chat.completion.chunk",
            "created": created,
            "model": state.model,
            "choices": [{
                "index": 0,
                "delta": {},
                "finish_reason": mapped
            }]
        }));
    }

    chunks
}

pub fn openai_done_chunk(state: &OpenAiStreamState) -> Value {
    let finish = if state.tool_index > 0 { "tool_calls" } else { "stop" };
    json!({
        "id": format!("chatcmpl-{}", state.req_id),
        "object": "chat.completion.chunk",
        "created": Utc::now().timestamp(),
        "model": state.model,
        "choices": [{
            "index": 0,
            "delta": {},
            "finish_reason": finish
        }],
        "usage": {
            "prompt_tokens": state.input_tokens,
            "completion_tokens": state.output_tokens,
            "total_tokens": state.input_tokens + state.output_tokens
        }
    })
}

fn anthropic_system_to_parts(sys: &Value) -> Vec<Value> {
    match sys {
        Value::String(s) if !s.is_empty() => vec![json!({ "text": s })],
        Value::Array(arr) => arr
            .iter()
            .filter_map(|item| item.get("text").and_then(|v| v.as_str()))
            .filter(|s| !s.is_empty())
            .map(|s| json!({ "text": s }))
            .collect(),
        _ => Vec::new(),
    }
}

fn anthropic_content_to_parts(content: &Value, tool_id_to_name: &mut HashMap<String, String>) -> Vec<Value> {
    let mut parts = Vec::new();
    match content {
        Value::String(s) => {
            if !s.is_empty() {
                parts.push(json!({ "text": s }));
            }
        }
        Value::Array(blocks) => {
            for b in blocks {
                let Some(bo) = b.as_object() else {
                    continue;
                };
                match bo.get("type").and_then(|v| v.as_str()).unwrap_or("") {
                    "text" => {
                        if let Some(t) = bo.get("text").and_then(|v| v.as_str()) {
                            if !t.is_empty() {
                                parts.push(json!({ "text": t }));
                            }
                        }
                    }
                    "thinking" => {
                        let mut p = Map::new();
                        p.insert(
                            "text".to_string(),
                            Value::String(
                                bo.get("thinking")
                                    .and_then(|v| v.as_str())
                                    .unwrap_or("")
                                    .to_string(),
                            ),
                        );
                        p.insert("thought".to_string(), Value::Bool(true));
                        if let Some(sig) = bo.get("signature").and_then(|v| v.as_str()) {
                            if !sig.is_empty() {
                                p.insert("thoughtSignature".to_string(), Value::String(sig.to_string()));
                            }
                        }
                        parts.push(Value::Object(p));
                    }
                    "image" => {
                        if let Some(src) = bo.get("source").and_then(|v| v.as_object()) {
                            if src.get("type").and_then(|v| v.as_str()) == Some("base64") {
                                let mime = src
                                    .get("media_type")
                                    .and_then(|v| v.as_str())
                                    .unwrap_or("image/png");
                                let data = src.get("data").and_then(|v| v.as_str()).unwrap_or("");
                                parts.push(json!({
                                    "inlineData": { "mimeType": mime, "data": data }
                                }));
                            }
                        }
                    }
                    "tool_use" => {
                        let id = bo.get("id").and_then(|v| v.as_str()).unwrap_or("");
                        let name = bo.get("name").and_then(|v| v.as_str()).unwrap_or("");
                        let input = bo.get("input").cloned().unwrap_or_else(|| json!({}));
                        if !id.is_empty() && !name.is_empty() {
                            tool_id_to_name.insert(id.to_string(), name.to_string());
                        }
                        let mut fc = Map::new();
                        if !id.is_empty() {
                            fc.insert("id".to_string(), Value::String(id.to_string()));
                        }
                        fc.insert("name".to_string(), Value::String(name.to_string()));
                        fc.insert("args".to_string(), input);
                        let mut p = Map::new();
                        p.insert("functionCall".to_string(), Value::Object(fc));
                        if let Some(sig) = bo
                            .get("signature")
                            .or_else(|| bo.get("thought_signature"))
                            .and_then(|v| v.as_str())
                        {
                            if !sig.is_empty() {
                                p.insert("thoughtSignature".to_string(), Value::String(sig.to_string()));
                            }
                        }
                        parts.push(Value::Object(p));
                    }
                    "tool_result" => {
                        let tool_use_id = bo.get("tool_use_id").and_then(|v| v.as_str()).unwrap_or("");
                        let name = tool_id_to_name
                            .get(tool_use_id)
                            .cloned()
                            .unwrap_or_else(|| "tool".to_string());
                        let result_val = match bo.get("content") {
                            Some(Value::String(s)) => json!({ "result": s }),
                            Some(Value::Array(arr)) => {
                                let joined: Vec<&str> = arr
                                    .iter()
                                    .filter_map(|x| x.get("text").and_then(|v| v.as_str()))
                                    .collect();
                                json!({ "result": joined.join("\n") })
                            }
                            Some(other) => json!({ "result": other }),
                            None => json!({ "result": "" }),
                        };
                        let mut fr = Map::new();
                        if !tool_use_id.is_empty() {
                            fr.insert("id".to_string(), Value::String(tool_use_id.to_string()));
                        }
                        fr.insert("name".to_string(), Value::String(name));
                        fr.insert("response".to_string(), result_val);
                        parts.push(json!({ "functionResponse": Value::Object(fr) }));
                    }
                    _ => {}
                }
            }
        }
        _ => {}
    }
    parts
}

pub fn anthropic_to_cloudcode(req: &Value, project_id: &str, model: &str) -> Result<Value> {
    let obj = req
        .as_object()
        .ok_or_else(|| anyhow!("Anthropic request must be a JSON object"))?;
    let messages = obj
        .get("messages")
        .and_then(|v| v.as_array())
        .ok_or_else(|| anyhow!("missing 'messages' array"))?;

    let mut inner = Map::new();
    if let Some(sys) = obj.get("system") {
        let sys_parts = anthropic_system_to_parts(sys);
        if !sys_parts.is_empty() {
            inner.insert(
                "systemInstruction".to_string(),
                json!({ "parts": sys_parts }),
            );
        }
    }

    let mut tool_id_to_name = HashMap::new();
    let mut contents = Vec::new();
    for msg in messages {
        let Some(m) = msg.as_object() else {
            continue;
        };
        let role = match m.get("role").and_then(|v| v.as_str()).unwrap_or("user") {
            "assistant" => "model",
            _ => "user",
        };
        let parts = m
            .get("content")
            .map(|c| anthropic_content_to_parts(c, &mut tool_id_to_name))
            .unwrap_or_default();
        push_content(&mut contents, role, parts);
    }
    inner.insert("contents".to_string(), Value::Array(contents));

    let mut has_tools = false;
    if let Some(tools) = obj.get("tools").and_then(|v| v.as_array()) {
        let mut decls = Vec::new();
        for t in tools {
            let Some(to) = t.as_object() else {
                continue;
            };
            let Some(name) = to.get("name").and_then(|v| v.as_str()) else {
                continue;
            };
            let mut decl = Map::new();
            decl.insert("name".to_string(), Value::String(name.to_string()));
            if let Some(desc) = to.get("description").and_then(|v| v.as_str()) {
                decl.insert("description".to_string(), Value::String(desc.to_string()));
            }
            if let Some(schema) = to.get("input_schema") {
                decl.insert(
                    "parameters".to_string(),
                    strip_unsupported_schema_keys(schema),
                );
            }
            decls.push(Value::Object(decl));
        }
        if !decls.is_empty() {
            has_tools = true;
            inner.insert(
                "tools".to_string(),
                json!([{ "functionDeclarations": decls }]),
            );
        }
    }

    let mut gen_cfg = Map::new();
    if !is_image_model(model) {
        if let Some(max_tok) = obj.get("max_tokens").and_then(|v| v.as_u64()) {
            gen_cfg.insert("maxOutputTokens".to_string(), json!(max_tok));
        }
    }
    if let Some(temp) = obj.get("temperature").and_then(|v| v.as_f64()) {
        gen_cfg.insert("temperature".to_string(), json!(temp));
    }
    if let Some(top_p) = obj.get("top_p").and_then(|v| v.as_f64()) {
        gen_cfg.insert("topP".to_string(), json!(top_p));
    }
    if let Some(top_k) = obj.get("top_k").and_then(|v| v.as_u64()) {
        gen_cfg.insert("topK".to_string(), json!(top_k));
    }
    if let Some(stops) = obj.get("stop_sequences").and_then(|v| v.as_array()) {
        let filtered: Vec<Value> = stops.iter().filter(|v| v.is_string()).cloned().collect();
        if !filtered.is_empty() {
            gen_cfg.insert("stopSequences".to_string(), Value::Array(filtered));
        }
    }
    if let Some(thinking) = obj.get("thinking").and_then(|v| v.as_object()) {
        let t_type = thinking.get("type").and_then(|v| v.as_str()).unwrap_or("");
        let mut tc = Map::new();
        tc.insert(
            "includeThoughts".to_string(),
            Value::Bool(t_type != "disabled"),
        );
        if let Some(budget) = thinking.get("budget_tokens").and_then(|v| v.as_u64()) {
            tc.insert("thinkingBudget".to_string(), json!(budget));
        }
        gen_cfg.insert("thinkingConfig".to_string(), Value::Object(tc));
    }
    if !gen_cfg.is_empty() {
        inner.insert("generationConfig".to_string(), Value::Object(gen_cfg));
    }
    inner.insert("safetySettings".to_string(), default_safety_settings());

    Ok(wrap_cloudcode_envelope(
        Value::Object(inner),
        project_id,
        model,
        has_tools,
    ))
}

fn map_finish_reason_anthropic(reason: Option<&str>, has_tools: bool) -> &'static str {
    if has_tools {
        return "tool_use";
    }
    match reason.unwrap_or("STOP") {
        "MAX_TOKENS" => "max_tokens",
        _ => "end_turn",
    }
}

pub fn cloudcode_to_anthropic(resp: &Value, model: &str, req_id: &str) -> Value {
    let unwrapped = borrow_cloudcode_response(resp);
    let cand = unwrapped
        .get("candidates")
        .and_then(|v| v.as_array())
        .and_then(|a| a.first());

    let mut content_blocks = Vec::new();
    let mut has_tools = false;

    if let Some(parts) = cand
        .and_then(|c| c.get("content"))
        .and_then(|c| c.get("parts"))
        .and_then(|p| p.as_array())
    {
        for (idx, part) in parts.iter().enumerate() {
            let sig = part
                .get("thoughtSignature")
                .or_else(|| part.get("thought_signature"))
                .and_then(|v| v.as_str());

            if part.get("thought").and_then(|v| v.as_bool()).unwrap_or(false) {
                let mut blk = Map::new();
                blk.insert("type".to_string(), Value::String("thinking".to_string()));
                blk.insert(
                    "thinking".to_string(),
                    Value::String(part.get("text").and_then(|v| v.as_str()).unwrap_or("").to_string()),
                );
                if let Some(s) = sig {
                    blk.insert("signature".to_string(), Value::String(s.to_string()));
                }
                content_blocks.push(Value::Object(blk));
            } else if let Some(fc) = part.get("functionCall").and_then(|v| v.as_object()) {
                has_tools = true;
                let id = fc
                    .get("id")
                    .and_then(|v| v.as_str())
                    .map(str::to_string)
                    .unwrap_or_else(|| format!("toolu_{req_id}_{idx}"));
                let name = fc.get("name").and_then(|v| v.as_str()).unwrap_or("");
                let args = fc.get("args").cloned().unwrap_or_else(|| json!({}));
                let mut blk = Map::new();
                blk.insert("type".to_string(), Value::String("tool_use".to_string()));
                blk.insert("id".to_string(), Value::String(id));
                blk.insert("name".to_string(), Value::String(name.to_string()));
                blk.insert("input".to_string(), args);
                if let Some(s) = sig {
                    blk.insert("signature".to_string(), Value::String(s.to_string()));
                }
                content_blocks.push(Value::Object(blk));
            } else if let Some(md) = extract_inline_data_markdown(part) {
                content_blocks.push(json!({ "type": "text", "text": md }));
            } else if let Some(t) = part.get("text").and_then(|v| v.as_str()) {
                if !t.is_empty() {
                    content_blocks.push(json!({ "type": "text", "text": t }));
                }
            }
        }
    }

    let finish_raw = cand.and_then(|c| c.get("finishReason")).and_then(|v| v.as_str());
    let stop_reason = map_finish_reason_anthropic(finish_raw, has_tools);
    let (input_tokens, output_tokens, cached_tokens, _) = extract_usage(unwrapped);

    let mut usage = Map::new();
    usage.insert("input_tokens".to_string(), json!(input_tokens));
    usage.insert("output_tokens".to_string(), json!(output_tokens));
    if cached_tokens > 0 {
        usage.insert("cache_read_input_tokens".to_string(), json!(cached_tokens));
    }

    json!({
        "id": format!("msg_{req_id}"),
        "type": "message",
        "role": "assistant",
        "model": model,
        "content": content_blocks,
        "stop_reason": stop_reason,
        "stop_sequence": Value::Null,
        "usage": Value::Object(usage)
    })
}

pub struct AnthropicStreamState {
    pub req_id: String,
    pub model: String,
    pub started: bool,
    pub next_block_idx: usize,
    pub open_block_kind: Option<String>,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cached_tokens: u64,
    pub stop_reason: String,
}

impl AnthropicStreamState {
    pub fn new(req_id: String, model: String) -> Self {
        Self {
            req_id,
            model,
            started: false,
            next_block_idx: 0,
            open_block_kind: None,
            input_tokens: 0,
            output_tokens: 0,
            cached_tokens: 0,
            stop_reason: "end_turn".to_string(),
        }
    }
}

fn close_open_anthropic_block(
    state: &mut AnthropicStreamState,
    events: &mut Vec<(String, Value)>,
) {
    if state.open_block_kind.take().is_some() {
        let idx = state.next_block_idx;
        state.next_block_idx += 1;
        events.push((
            "content_block_stop".to_string(),
            json!({ "type": "content_block_stop", "index": idx }),
        ));
    }
}

pub fn cloudcode_sse_frame_to_anthropic_events(
    frame: &Value,
    state: &mut AnthropicStreamState,
) -> Vec<(String, Value)> {
    let unwrapped = borrow_cloudcode_response(frame);
    let (in_tok, out_tok, cached_tok, _) = extract_usage(unwrapped);
    if in_tok > 0 {
        state.input_tokens = in_tok;
    }
    if out_tok > 0 {
        state.output_tokens = out_tok;
    }
    if cached_tok > 0 {
        state.cached_tokens = cached_tok;
    }

    let mut events = Vec::new();
    if !state.started {
        state.started = true;
        events.push((
            "message_start".to_string(),
            json!({
                "type": "message_start",
                "message": {
                    "id": format!("msg_{}", state.req_id),
                    "type": "message",
                    "role": "assistant",
                    "content": [],
                    "model": state.model,
                    "stop_reason": Value::Null,
                    "stop_sequence": Value::Null,
                    "usage": {
                        "input_tokens": state.input_tokens,
                        "output_tokens": 0
                    }
                }
            }),
        ));
    }

    let cand = unwrapped
        .get("candidates")
        .and_then(|v| v.as_array())
        .and_then(|a| a.first());

    let mut saw_tool = false;
    if let Some(parts) = cand
        .and_then(|c| c.get("content"))
        .and_then(|c| c.get("parts"))
        .and_then(|p| p.as_array())
    {
        for part in parts {
            let sig = part
                .get("thoughtSignature")
                .or_else(|| part.get("thought_signature"))
                .and_then(|v| v.as_str());

            if part.get("thought").and_then(|v| v.as_bool()).unwrap_or(false) {
                if state.open_block_kind.as_deref() != Some("thinking") {
                    close_open_anthropic_block(state, &mut events);
                    let idx = state.next_block_idx;
                    state.open_block_kind = Some("thinking".to_string());
                    events.push((
                        "content_block_start".to_string(),
                        json!({
                            "type": "content_block_start",
                            "index": idx,
                            "content_block": { "type": "thinking", "thinking": "" }
                        }),
                    ));
                }
                let idx = state.next_block_idx;
                if let Some(t) = part.get("text").and_then(|v| v.as_str()) {
                    if !t.is_empty() {
                        events.push((
                            "content_block_delta".to_string(),
                            json!({
                                "type": "content_block_delta",
                                "index": idx,
                                "delta": { "type": "thinking_delta", "thinking": t }
                            }),
                        ));
                    }
                }
                if let Some(s) = sig {
                    if !s.is_empty() {
                        events.push((
                            "content_block_delta".to_string(),
                            json!({
                                "type": "content_block_delta",
                                "index": idx,
                                "delta": { "type": "signature_delta", "signature": s }
                            }),
                        ));
                    }
                }
            } else if let Some(fc) = part.get("functionCall").and_then(|v| v.as_object()) {
                saw_tool = true;
                close_open_anthropic_block(state, &mut events);
                let idx = state.next_block_idx;
                let id = fc
                    .get("id")
                    .and_then(|v| v.as_str())
                    .map(str::to_string)
                    .unwrap_or_else(|| format!("toolu_{}_{}", state.req_id, idx));
                let name = fc.get("name").and_then(|v| v.as_str()).unwrap_or("");
                let args = fc.get("args").cloned().unwrap_or_else(|| json!({}));
                let args_json = serde_json::to_string(&args).unwrap_or_else(|_| "{}".to_string());

                let mut cb = Map::new();
                cb.insert("type".to_string(), Value::String("tool_use".to_string()));
                cb.insert("id".to_string(), Value::String(id));
                cb.insert("name".to_string(), Value::String(name.to_string()));
                cb.insert("input".to_string(), json!({}));
                if let Some(s) = sig {
                    cb.insert("signature".to_string(), Value::String(s.to_string()));
                }

                state.open_block_kind = Some("tool_use".to_string());
                events.push((
                    "content_block_start".to_string(),
                    json!({
                        "type": "content_block_start",
                        "index": idx,
                        "content_block": Value::Object(cb)
                    }),
                ));
                events.push((
                    "content_block_delta".to_string(),
                    json!({
                        "type": "content_block_delta",
                        "index": idx,
                        "delta": { "type": "input_json_delta", "partial_json": args_json }
                    }),
                ));
                close_open_anthropic_block(state, &mut events);
            } else if let Some(md) = extract_inline_data_markdown(part) {
                if state.open_block_kind.as_deref() != Some("text") {
                    close_open_anthropic_block(state, &mut events);
                    let idx = state.next_block_idx;
                    state.open_block_kind = Some("text".to_string());
                    events.push((
                        "content_block_start".to_string(),
                        json!({
                            "type": "content_block_start",
                            "index": idx,
                            "content_block": { "type": "text", "text": "" }
                        }),
                    ));
                }
                let idx = state.next_block_idx;
                events.push((
                    "content_block_delta".to_string(),
                    json!({
                        "type": "content_block_delta",
                        "index": idx,
                        "delta": { "type": "text_delta", "text": md }
                    }),
                ));
            } else if let Some(t) = part.get("text").and_then(|v| v.as_str()) {
                if !t.is_empty() {
                    if state.open_block_kind.as_deref() != Some("text") {
                        close_open_anthropic_block(state, &mut events);
                        let idx = state.next_block_idx;
                        state.open_block_kind = Some("text".to_string());
                        events.push((
                            "content_block_start".to_string(),
                            json!({
                                "type": "content_block_start",
                                "index": idx,
                                "content_block": { "type": "text", "text": "" }
                            }),
                        ));
                    }
                    let idx = state.next_block_idx;
                    events.push((
                        "content_block_delta".to_string(),
                        json!({
                            "type": "content_block_delta",
                            "index": idx,
                            "delta": { "type": "text_delta", "text": t }
                        }),
                    ));
                }
            }
        }
    }

    if let Some(fr) = cand.and_then(|c| c.get("finishReason")).and_then(|v| v.as_str()) {
        state.stop_reason = map_finish_reason_anthropic(Some(fr), saw_tool).to_string();
    } else if saw_tool {
        state.stop_reason = "tool_use".to_string();
    }

    events
}

pub fn anthropic_final_events(state: &mut AnthropicStreamState) -> Vec<(String, Value)> {
    let mut events = Vec::new();
    if !state.started {
        state.started = true;
        events.push((
            "message_start".to_string(),
            json!({
                "type": "message_start",
                "message": {
                    "id": format!("msg_{}", state.req_id),
                    "type": "message",
                    "role": "assistant",
                    "content": [],
                    "model": state.model,
                    "stop_reason": Value::Null,
                    "stop_sequence": Value::Null,
                    "usage": { "input_tokens": state.input_tokens, "output_tokens": 0 }
                }
            }),
        ));
    }
    close_open_anthropic_block(state, &mut events);

    let mut usage = Map::new();
    usage.insert("output_tokens".to_string(), json!(state.output_tokens));
    if state.cached_tokens > 0 {
        usage.insert("cache_read_input_tokens".to_string(), json!(state.cached_tokens));
    }
    events.push((
        "message_delta".to_string(),
        json!({
            "type": "message_delta",
            "delta": { "stop_reason": state.stop_reason, "stop_sequence": Value::Null },
            "usage": Value::Object(usage)
        }),
    ));
    events.push((
        "message_stop".to_string(),
        json!({ "type": "message_stop" }),
    ));
    events
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_custom_and_builtin_model_aliases() {
        let mut custom = HashMap::new();
        custom.insert("My-Fast".to_string(), "gemini-4-hydrogen-low".to_string());

        assert_eq!(resolve_model_alias("my-fast", &custom), "gemini-4-hydrogen-low");
        assert_eq!(
            resolve_model_alias("claude-sonnet-4-6-20260219", &custom),
            "claude-sonnet-4-6-thinking"
        );
        assert_eq!(
            resolve_model_alias("claude-opus-4.6", &custom),
            "claude-opus-4-6-thinking"
        );
        assert_eq!(resolve_model_alias("gemini-4-argon", &custom), "gemini-4-argon-high");
        assert_eq!(resolve_model_alias("gemini-3-pro", &custom), "gemini-3-pro-preview");
        assert_eq!(resolve_model_alias("gpt-4o-mini", &custom), "gemini-3-flash");
        assert!(is_claude_model("claude-opus-4-6-thinking"));
        assert!(!is_claude_model("gemini-4-hydrogen-high"));
        assert!(!default_model_ids().is_empty());
    }

    #[test]
    fn openai_request_and_response_with_tools_and_reasoning() {
        let req = json!({
            "model": "gpt-4o",
            "max_tokens": 2048,
            "temperature": 0.2,
            "stop": ["END"],
            "messages": [
                {"role": "system", "content": "Be concise."},
                {"role": "user", "content": [
                    {"type": "text", "text": "Look at this"},
                    {"type": "image_url", "image_url": {"url": "data:image/png;base64,AAAA"}}
                ]},
                {"role": "assistant", "reasoning_content": "hmm", "tool_calls": [
                    {"id": "call_1", "type": "function", "function": {"name": "get_weather", "arguments": "{\"city\":\"NYC\"}"}}
                ]},
                {"role": "tool", "tool_call_id": "call_1", "content": "{\"temp\":72}"}
            ],
            "tools": [{
                "type": "function",
                "function": {
                    "name": "get_weather",
                    "description": "Get weather",
                    "parameters": {
                        "$schema": "http://json-schema.org/draft-07/schema#",
                        "type": "object",
                        "additionalProperties": false,
                        "properties": {"city": {"type": "string"}}
                    }
                }
            }]
        });

        let env = openai_to_cloudcode(&req, "proj-1", "gemini-3-flash").unwrap();
        assert_eq!(env["project"], "proj-1");
        assert_eq!(env["model"], "gemini-3-flash");
        assert_eq!(env["userAgent"], USER_AGENT);
        assert_eq!(env["requestType"], "agent");
        assert_eq!(env["request"]["systemInstruction"]["parts"][0]["text"], "Be concise.");
        assert_eq!(
            env["request"]["contents"][0]["parts"][1]["inlineData"]["mimeType"],
            "image/png"
        );
        assert_eq!(
            env["request"]["contents"][1]["parts"][0]["thought"],
            true
        );
        assert_eq!(
            env["request"]["contents"][2]["parts"][0]["functionResponse"]["name"],
            "get_weather"
        );
        let params = &env["request"]["tools"][0]["functionDeclarations"][0]["parameters"];
        assert!(params.get("$schema").is_none());
        assert!(params.get("additionalProperties").is_none());

        let cc_resp = json!({
            "response": {
                "candidates": [{
                    "content": {
                        "parts": [
                            {"text": "thinking...", "thought": true},
                            {"functionCall": {"id": "call_2", "name": "get_weather", "args": {"city": "LA"}}}
                        ]
                    },
                    "finishReason": "STOP"
                }],
                "usageMetadata": {
                    "promptTokenCount": 100,
                    "candidatesTokenCount": 25,
                    "cachedContentTokenCount": 40,
                    "thoughtsTokenCount": 10
                }
            }
        });
        let oa = cloudcode_to_openai(&cc_resp, "gpt-4o", "r1");
        assert_eq!(oa["choices"][0]["finish_reason"], "tool_calls");
        assert_eq!(oa["choices"][0]["message"]["reasoning_content"], "thinking...");
        assert_eq!(oa["choices"][0]["message"]["tool_calls"][0]["id"], "call_2");
        assert_eq!(oa["usage"]["prompt_tokens"], 100);
        assert_eq!(oa["usage"]["prompt_tokens_details"]["cached_tokens"], 40);
    }

    #[test]
    fn openai_streaming_chunks_and_done() {
        let mut st = OpenAiStreamState::new("r2".to_string(), "gemini-3-flash".to_string());
        let frame1 = json!({
            "response": {
                "candidates": [{"content": {"parts": [{"text": "Hello"}]}}],
                "usageMetadata": {"promptTokenCount": 12, "candidatesTokenCount": 1}
            }
        });
        let c1 = cloudcode_sse_frame_to_openai_chunks(&frame1, &mut st);
        assert_eq!(c1.len(), 1);
        assert_eq!(c1[0]["choices"][0]["delta"]["role"], "assistant");
        assert_eq!(c1[0]["choices"][0]["delta"]["content"], "Hello");

        let frame2 = json!({
            "response": {
                "candidates": [{"content": {"parts": [{"text": " world"}]}, "finishReason": "STOP"}],
                "usageMetadata": {"promptTokenCount": 12, "candidatesTokenCount": 2}
            }
        });
        let c2 = cloudcode_sse_frame_to_openai_chunks(&frame2, &mut st);
        assert_eq!(c2.len(), 2);
        assert_eq!(c2[1]["choices"][0]["finish_reason"], "stop");

        let done = openai_done_chunk(&st);
        assert_eq!(done["usage"]["total_tokens"], 14);
    }

    #[test]
    fn anthropic_request_response_and_streaming_with_signatures() {
        let req = json!({
            "model": "claude-sonnet-4-6",
            "max_tokens": 4096,
            "system": [{"type": "text", "text": "System prompt"}],
            "thinking": {"type": "enabled", "budget_tokens": 2048},
            "messages": [
                {"role": "user", "content": "Hi"},
                {"role": "assistant", "content": [
                    {"type": "thinking", "thinking": "plan", "signature": "sig_1"},
                    {"type": "tool_use", "id": "tu_1", "name": "search", "input": {"q": "rust"}, "signature": "sig_2"}
                ]},
                {"role": "user", "content": [
                    {"type": "tool_result", "tool_use_id": "tu_1", "content": "ok"}
                ]}
            ]
        });

        let env = anthropic_to_cloudcode(&req, "proj-2", "claude-sonnet-4-6-thinking").unwrap();
        assert_eq!(
            env["request"]["generationConfig"]["thinkingConfig"]["thinkingBudget"],
            2048
        );
        assert_eq!(
            env["request"]["contents"][1]["parts"][0]["thoughtSignature"],
            "sig_1"
        );
        assert_eq!(
            env["request"]["contents"][1]["parts"][1]["thoughtSignature"],
            "sig_2"
        );
        assert_eq!(
            env["request"]["contents"][2]["parts"][0]["functionResponse"]["name"],
            "search"
        );

        let cc_resp = json!({
            "response": {
                "candidates": [{
                    "content": {
                        "parts": [
                            {"text": "deep thought", "thought": true, "thoughtSignature": "sig_out"},
                            {"text": "Final answer"}
                        ]
                    },
                    "finishReason": "STOP"
                }],
                "usageMetadata": {"promptTokenCount": 50, "candidatesTokenCount": 20}
            }
        });
        let ant = cloudcode_to_anthropic(&cc_resp, "claude-sonnet-4-6", "r3");
        assert_eq!(ant["content"][0]["type"], "thinking");
        assert_eq!(ant["content"][0]["signature"], "sig_out");
        assert_eq!(ant["content"][1]["text"], "Final answer");
        assert_eq!(ant["stop_reason"], "end_turn");

        let mut st = AnthropicStreamState::new("r4".to_string(), "claude-sonnet-4-6".to_string());
        let ev1 = cloudcode_sse_frame_to_anthropic_events(&cc_resp, &mut st);
        assert_eq!(ev1[0].0, "message_start");
        assert!(ev1.iter().any(|(e, _)| e == "content_block_delta"));
        let fin = anthropic_final_events(&mut st);
        assert_eq!(fin.last().unwrap().0, "message_stop");
    }

    #[test]
    fn gemini_envelope_strips_session_id_and_unwraps_and_estimates_tokens() {
        let req = json!({
            "sessionId": "should-be-removed",
            "contents": [{"role": "user", "parts": [{"text": "hello world"}]}]
        });
        let env = gemini_to_cloudcode_envelope(&req, "proj-g", "gemini-3-flash");
        assert!(env["request"].get("sessionId").is_none());
        assert_eq!(env["project"], "proj-g");

        let wrapped = json!({ "response": { "candidates": [] }, "traceId": "t1" });
        let unwrapped = unwrap_cloudcode_response(&wrapped);
        assert!(unwrapped.get("candidates").is_some());
        assert!(unwrapped.get("traceId").is_none());

        assert!(estimate_tokens_from_json(&req) >= 1);
    }

    #[test]
    fn estimate_tokens_zero_alloc_and_live_models_and_nano_banana_strip() {
        let v = json!({"a": "hello world", "b": [1, true, null]});
        let expected = (serde_json::to_string(&v).unwrap().len() as u64 / 4).max(1);
        assert_eq!(estimate_tokens_from_json(&v), expected);

        let oa_img = json!({
            "model": "gemini-nano-banana-3",
            "max_tokens": 512,
            "messages": [{"role": "user", "content": "draw a cat"}]
        });
        let oa_env = openai_to_cloudcode(&oa_img, "p1", "gemini-nano-banana-3").unwrap();
        assert!(
            oa_env["request"]
                .get("generationConfig")
                .and_then(|g| g.get("maxOutputTokens"))
                .is_none()
        );

        let gem_img = json!({
            "contents": [{"role": "user", "parts": [{"text": "draw"}]}],
            "generationConfig": {"maxOutputTokens": 1024, "temperature": 0.7}
        });
        let gem_env = gemini_to_cloudcode_envelope(&gem_img, "p1", "gemini-3.1-flash-image");
        assert!(gem_env["request"]["generationConfig"].get("maxOutputTokens").is_none());
        assert_eq!(gem_env["request"]["generationConfig"]["temperature"], 0.7);

        update_live_models(vec![
            "gemini-3-flash".to_string(),
            "gemini-2.5-pro-disabled".to_string(),
            "gemini-nano-banana-3".to_string(),
        ]);
        let live = live_model_ids();
        assert!(live.contains(&"gemini-3-flash".to_string()));
        assert!(live.contains(&"gemini-nano-banana-3".to_string()));
        assert!(!live.iter().any(|m| m.contains("disabled")));
    }

    #[test]
    fn merges_consecutive_same_role_and_parallel_tool_responses() {
        assert_eq!(default_model_ids().len(), 12);

        let oa_req = json!({
            "model": "gemini-3-flash",
            "messages": [
                {"role": "user", "content": "first"},
                {"role": "user", "content": "second"},
                {"role": "assistant", "content": "checking"},
                {"role": "assistant", "tool_calls": [
                    {"id": "c1", "type": "function", "function": {"name": "a", "arguments": "{\"x\":1}"}},
                    {"id": "c2", "type": "function", "function": {"name": "b", "arguments": "{\"y\":2}"}}
                ]},
                {"role": "tool", "tool_call_id": "c1", "content": "{\"ok\":1}"},
                {"role": "tool", "tool_call_id": "c2", "content": "{\"ok\":2}"},
                {"role": "user", "content": "thanks"}
            ]
        });
        let oa_env = openai_to_cloudcode(&oa_req, "p1", "gemini-3-flash").unwrap();
        let oa_contents = oa_env["request"]["contents"].as_array().unwrap();
        assert_eq!(oa_contents.len(), 3);
        assert_eq!(oa_contents[0]["role"], "user");
        assert_eq!(oa_contents[0]["parts"].as_array().unwrap().len(), 2);
        assert_eq!(oa_contents[1]["role"], "model");
        assert_eq!(oa_contents[1]["parts"].as_array().unwrap().len(), 3);
        assert_eq!(oa_contents[2]["role"], "user");
        assert_eq!(oa_contents[2]["parts"].as_array().unwrap().len(), 3);
        assert_eq!(oa_contents[2]["parts"][0]["functionResponse"]["name"], "a");
        assert_eq!(oa_contents[2]["parts"][1]["functionResponse"]["name"], "b");
        assert_eq!(oa_contents[2]["parts"][2]["text"], "thanks");

        for pair in oa_contents.windows(2) {
            assert_ne!(pair[0]["role"], pair[1]["role"]);
        }

        let ant_req = json!({
            "model": "claude-sonnet-4-6",
            "max_tokens": 256,
            "messages": [
                {"role": "user", "content": "u1"},
                {"role": "user", "content": "u2"},
                {"role": "assistant", "content": [{"type": "text", "text": "a1"}]},
                {"role": "assistant", "content": [
                    {"type": "tool_use", "id": "tu1", "name": "lookup", "input": {"k": "v"}}
                ]},
                {"role": "user", "content": [
                    {"type": "tool_result", "tool_use_id": "tu1", "content": "res1"}
                ]},
                {"role": "user", "content": "follow up"}
            ]
        });
        let ant_env = anthropic_to_cloudcode(&ant_req, "p2", "claude-sonnet-4-6-thinking").unwrap();
        let ant_contents = ant_env["request"]["contents"].as_array().unwrap();
        assert_eq!(ant_contents.len(), 3);
        assert_eq!(ant_contents[0]["role"], "user");
        assert_eq!(ant_contents[0]["parts"].as_array().unwrap().len(), 2);
        assert_eq!(ant_contents[1]["role"], "model");
        assert_eq!(ant_contents[1]["parts"].as_array().unwrap().len(), 2);
        assert_eq!(ant_contents[2]["role"], "user");
        assert_eq!(ant_contents[2]["parts"].as_array().unwrap().len(), 2);
        assert_eq!(ant_contents[2]["parts"][0]["functionResponse"]["name"], "lookup");
        assert_eq!(ant_contents[2]["parts"][1]["text"], "follow up");
    }

    #[test]
    fn converts_inline_data_images_to_markdown_for_openai_and_anthropic() {
        let standalone = json!({
            "response": {
                "candidates": [{
                    "content": {
                        "parts": [
                            {"inlineData": {"mimeType": "image/jpeg", "data": "QUJD"}}
                        ]
                    },
                    "finishReason": "STOP"
                }],
                "usageMetadata": {"promptTokenCount": 5, "candidatesTokenCount": 10}
            }
        });
        let oa = cloudcode_to_openai(&standalone, "gemini-nano-banana-3", "img1");
        assert_eq!(
            oa["choices"][0]["message"]["content"],
            "![image](data:image/jpeg;base64,QUJD)"
        );

        let mixed = json!({
            "response": {
                "candidates": [{
                    "content": {
                        "parts": [
                            {"text": "Here is your cat:"},
                            {"inline_data": {"mime_type": "image/png", "data": "iVBORw=="}},
                            {"inlineData": {"mimeType": "image/png", "data": "   "}}
                        ]
                    },
                    "finishReason": "STOP"
                }]
            }
        });
        let oa_mixed = cloudcode_to_openai(&mixed, "gemini-3.1-flash-image", "img2");
        assert_eq!(
            oa_mixed["choices"][0]["message"]["content"],
            "Here is your cat:\n\n![image](data:image/png;base64,iVBORw==)"
        );

        let mut oa_st = OpenAiStreamState::new("img3".to_string(), "gemini-nano-banana-3".to_string());
        let chunks = cloudcode_sse_frame_to_openai_chunks(&standalone, &mut oa_st);
        assert_eq!(chunks.len(), 2);
        assert_eq!(chunks[0]["choices"][0]["delta"]["role"], "assistant");
        assert_eq!(
            chunks[0]["choices"][0]["delta"]["content"],
            "![image](data:image/jpeg;base64,QUJD)"
        );
        assert_eq!(chunks[1]["choices"][0]["finish_reason"], "stop");

        let ant = cloudcode_to_anthropic(&standalone, "gemini-nano-banana-3", "img4");
        assert_eq!(ant["content"][0]["type"], "text");
        assert_eq!(ant["content"][0]["text"], "![image](data:image/jpeg;base64,QUJD)");

        let mut ant_st =
            AnthropicStreamState::new("img5".to_string(), "gemini-nano-banana-3".to_string());
        let evs = cloudcode_sse_frame_to_anthropic_events(&standalone, &mut ant_st);
        assert!(evs.iter().any(|(kind, payload)| {
            kind == "content_block_delta"
                && payload["delta"]["text"] == "![image](data:image/jpeg;base64,QUJD)"
        }));
    }

    #[test]
    fn strips_extended_schema_keys_and_unwraps_any_of_one_of() {
        let schema = json!({
            "$schema": "https://json-schema.org/draft/2020-12/schema",
            "$defs": {"Foo": {"type": "string"}},
            "definitions": {"Bar": {"type": "number"}},
            "$id": "tool-schema",
            "additionalProperties": false,
            "patternProperties": {"^x-": {"type": "string"}},
            "allOf": [{"type": "object"}],
            "type": "object",
            "properties": {
                "count": {
                    "description": "Item count",
                    "anyOf": [
                        {"type": "null"},
                        {"type": "integer", "exclusiveMinimum": 0, "exclusiveMaximum": 100, "default": 5}
                    ]
                },
                "payload": {
                    "oneOf": [
                        {"$ref": "#/$defs/Foo"},
                        {"type": "null"},
                        {
                            "type": "object",
                            "additionalProperties": false,
                            "properties": {
                                "mode": {"type": "string", "const": "fast"}
                            }
                        }
                    ]
                },
                "only_null_or_ref": {
                    "anyOf": [{"$ref": "#/$defs/Foo"}, {"type": "null"}]
                },
                "default": {
                    "type": "string",
                    "default": "fallback"
                },
                "const": {
                    "type": "string",
                    "const": "fixed"
                }
            }
        });

        let cleaned = strip_unsupported_schema_keys(&schema);
        for banned in [
            "$schema",
            "$defs",
            "definitions",
            "$id",
            "additionalProperties",
            "patternProperties",
            "allOf",
        ] {
            assert!(cleaned.get(banned).is_none(), "expected {banned} stripped");
        }

        let count = &cleaned["properties"]["count"];
        assert_eq!(count["description"], "Item count");
        assert_eq!(count["type"], "integer");
        assert!(count.get("anyOf").is_none());
        assert!(count.get("exclusiveMinimum").is_none());
        assert!(count.get("exclusiveMaximum").is_none());
        assert!(count.get("default").is_none());

        let payload = &cleaned["properties"]["payload"];
        assert_eq!(payload["type"], "object");
        assert!(payload.get("oneOf").is_none());
        assert!(payload.get("additionalProperties").is_none());
        assert_eq!(payload["properties"]["mode"]["type"], "string");
        assert!(payload["properties"]["mode"].get("const").is_none());

        let only_null_or_ref = &cleaned["properties"]["only_null_or_ref"];
        assert!(only_null_or_ref.get("anyOf").is_none());
        assert!(only_null_or_ref.get("type").is_none());

        // Real property names "default" and "const" stay intact; their keyword values are stripped.
        assert_eq!(cleaned["properties"]["default"]["type"], "string");
        assert!(cleaned["properties"]["default"].get("default").is_none());
        assert_eq!(cleaned["properties"]["const"]["type"], "string");
        assert!(cleaned["properties"]["const"].get("const").is_none());
    }
}
