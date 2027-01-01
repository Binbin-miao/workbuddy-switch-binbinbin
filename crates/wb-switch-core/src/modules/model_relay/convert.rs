use serde_json::{json, Value};

fn flatten_tool_result_text(content: Option<&Value>) -> String {
    match content {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(blocks)) => {
            let texts: Vec<&str> = blocks
                .iter()
                .filter_map(|b| {
                    let ty = b.get("type").and_then(Value::as_str);
                    if ty == Some("text") || ty.is_none() {
                        b.get("text").and_then(Value::as_str)
                    } else {
                        None
                    }
                })
                .collect();
            if !texts.is_empty() {
                texts.join("\n")
            } else if !blocks.is_empty() {
                serde_json::to_string(content.unwrap_or(&Value::Null)).unwrap_or_default()
            } else {
                String::new()
            }
        }
        Some(other) => other.as_str().map(str::to_string).unwrap_or_default(),
        None => String::new(),
    }
}

/// 合法思考档位归一化：统一小写并去空白；`minimal` 归到 `low`，关闭类取值返回 None。
fn normalize_effort_value(raw: &str) -> Option<String> {
    let v = raw.trim().to_ascii_lowercase();
    match v.as_str() {
        "low" | "medium" | "high" | "xhigh" | "max" => Some(v),
        "minimal" => Some("low".to_string()),
        _ => None,
    }
}

/// Anthropic `thinking.budget_tokens` → 五档 reasoning_effort：
/// ≤1024 low / ≤4096 medium / ≤12288 high / ≤24576 xhigh / >24576 max。
pub fn effort_from_thinking_budget(budget_tokens: u64) -> &'static str {
    if budget_tokens <= 1024 {
        "low"
    } else if budget_tokens <= 4096 {
        "medium"
    } else if budget_tokens <= 12_288 {
        "high"
    } else if budget_tokens <= 24_576 {
        "xhigh"
    } else {
        "max"
    }
}

/// 从 Anthropic 请求提取思考强度：`output_config.effort` 优先，其次 `thinking.effort`，
/// 再按 `thinking.budget_tokens` 折算；`thinking.type=disabled` 或无任何思考配置返回 None。
pub fn anthropic_reasoning_effort(body: &Value) -> Option<String> {
    if let Some(effort) = body
        .pointer("/output_config/effort")
        .and_then(Value::as_str)
        .and_then(normalize_effort_value)
    {
        return Some(effort);
    }
    let thinking = body.get("thinking")?;
    if thinking
        .as_str()
        .is_some_and(|s| s.trim().eq_ignore_ascii_case("disabled"))
    {
        return None;
    }
    let ty = thinking
        .get("type")
        .and_then(Value::as_str)
        .map(|s| s.trim().to_ascii_lowercase());
    if matches!(ty.as_deref(), Some("disabled")) {
        return None;
    }
    if let Some(effort) = thinking
        .get("effort")
        .and_then(Value::as_str)
        .and_then(normalize_effort_value)
    {
        return Some(effort);
    }
    let budget = thinking.get("budget_tokens").and_then(|v| {
        v.as_u64().or_else(|| {
            v.as_f64()
                .filter(|f| f.is_finite() && *f > 0.0)
                .map(|f| f as u64)
        })
    });
    match budget {
        Some(b) if b > 0 => Some(effort_from_thinking_budget(b).to_string()),
        _ => match ty.as_deref() {
            // adaptive / enabled 但没带具体档位：按中档发给上游，避免客户端开了思考却完全不发档位。
            Some("adaptive") | Some("enabled") => Some("medium".to_string()),
            _ => None,
        },
    }
}

pub fn anthropic_request_to_openai(body: &Value, cfg: &super::config::RelayConfig) -> Result<Value, String> {
    if !body.is_object() {
        return Err("messages 必须是非空数组".to_string());
    }
    let messages = body
        .get("messages")
        .and_then(Value::as_array)
        .filter(|arr| !arr.is_empty())
        .ok_or_else(|| "messages 必须是非空数组".to_string())?;

    let requested_model = body.get("model").and_then(Value::as_str).unwrap_or("");
    let resolved_model = super::config::resolve_model(requested_model, cfg);
    let mut out_messages: Vec<Value> = Vec::new();

    match body.get("system") {
        Some(Value::String(s)) if !s.is_empty() => {
            out_messages.push(json!({"role": "system", "content": s}));
        }
        Some(Value::Array(blocks)) => {
            let texts: Vec<&str> = blocks
                .iter()
                .filter_map(|b| {
                    let ty = b.get("type").and_then(Value::as_str);
                    if ty == Some("text") || ty.is_none() {
                        b.get("text").and_then(Value::as_str)
                    } else {
                        None
                    }
                })
                .collect();
            let joined = texts.join("\n");
            if !joined.is_empty() {
                out_messages.push(json!({"role": "system", "content": joined}));
            }
        }
        _ => {}
    }

    for msg in messages {
        let role = msg.get("role").and_then(Value::as_str).unwrap_or("user");
        match msg.get("content") {
            Some(Value::String(s)) => {
                out_messages.push(json!({"role": role, "content": s}));
            }
            Some(Value::Array(blocks)) => {
                let mut text_parts: Vec<String> = Vec::new();
                let mut image_parts: Vec<Value> = Vec::new();
                let mut tool_uses: Vec<&Value> = Vec::new();
                let mut tool_results: Vec<&Value> = Vec::new();
                let mut thinking_texts: Vec<String> = Vec::new();
                for b in blocks {
                    match b.get("type").and_then(Value::as_str) {
                        Some("tool_use") => tool_uses.push(b),
                        Some("tool_result") => tool_results.push(b),
                        Some("thinking") => {
                            if let Some(t) = b.get("thinking").and_then(Value::as_str) {
                                thinking_texts.push(t.to_string());
                            }
                        }
                        Some("image") => {
                            let src = b.get("source");
                            let src_ty = src.and_then(|s| s.get("type")).and_then(Value::as_str);
                            let data = src.and_then(|s| s.get("data")).and_then(Value::as_str);
                            if src_ty == Some("base64") {
                                if let Some(data) = data.filter(|d| !d.is_empty()) {
                                    let media_type = src
                                        .and_then(|s| s.get("media_type"))
                                        .and_then(Value::as_str)
                                        .unwrap_or("image/png");
                                    image_parts.push(json!({
                                        "type": "image_url",
                                        "image_url": {"url": format!("data:{media_type};base64,{data}")}
                                    }));
                                }
                            }
                        }
                        _ => {
                            if let Some(t) = b.get("text").and_then(Value::as_str) {
                                text_parts.push(t.to_string());
                            }
                        }
                    }
                }
                if role == "assistant" {
                    let mut m = json!({
                        "role": "assistant",
                        "content": text_parts.concat(),
                    });
                    if !tool_uses.is_empty() {
                        let calls: Vec<Value> = tool_uses
                            .iter()
                            .map(|b| {
                                let id = b
                                    .get("id")
                                    .and_then(Value::as_str)
                                    .filter(|s| !s.is_empty())
                                    .map(str::to_string)
                                    .unwrap_or_else(|| {
                                        format!("call_{}", uuid::Uuid::new_v4().simple())
                                    });
                                let name = b.get("name").and_then(Value::as_str).unwrap_or("");
                                let input = b.get("input").cloned().unwrap_or_else(|| json!({}));
                                let args = serde_json::to_string(&input)
                                    .unwrap_or_else(|_| "{}".to_string());
                                json!({
                                    "id": id,
                                    "type": "function",
                                    "function": {"name": name, "arguments": args}
                                })
                            })
                            .collect();
                        if let Some(obj) = m.as_object_mut() {
                            obj.insert("tool_calls".to_string(), Value::Array(calls));
                        }
                    }
                    if !thinking_texts.is_empty() {
                        if let Some(obj) = m.as_object_mut() {
                            obj.insert(
                                "reasoning_content".to_string(),
                                Value::String(thinking_texts.join("\n")),
                            );
                        }
                    }
                    out_messages.push(m);
                } else {
                    for b in &tool_results {
                        let id = b
                            .get("tool_use_id")
                            .and_then(Value::as_str)
                            .unwrap_or("");
                        let content = flatten_tool_result_text(b.get("content"));
                        out_messages.push(json!({
                            "role": "tool",
                            "tool_call_id": id,
                            "content": content,
                        }));
                    }
                    let joined_text = text_parts.concat();
                    if !joined_text.is_empty() || !image_parts.is_empty() {
                        if image_parts.is_empty() {
                            out_messages.push(json!({"role": role, "content": joined_text}));
                        } else {
                            let mut content = Vec::new();
                            if !joined_text.is_empty() {
                                content.push(json!({"type": "text", "text": joined_text}));
                            }
                            content.extend(image_parts);
                            out_messages.push(json!({"role": role, "content": content}));
                        }
                    }
                }
            }
            _ => {}
        }
    }

    let mut out = json!({
        "model": resolved_model,
        "messages": out_messages,
    });

    if let Some(Value::Array(tools)) = body.get("tools") {
        let mapped: Vec<Value> = tools
            .iter()
            .filter_map(|t| {
                let name = t.get("name").and_then(Value::as_str).filter(|s| !s.is_empty())?;
                let desc = t.get("description").and_then(Value::as_str).unwrap_or("");
                let params = t
                    .get("input_schema")
                    .cloned()
                    .unwrap_or_else(|| json!({"type": "object", "properties": {}}));
                Some(json!({
                    "type": "function",
                    "function": {"name": name, "description": desc, "parameters": params}
                }))
            })
            .collect();
        out["tools"] = Value::Array(mapped);
    }

    if let Some(tc) = body.get("tool_choice").filter(|v| !v.is_null()) {
        let mapped = match tc {
            Value::String(s) => Some(Value::String(s.clone())),
            Value::Object(_) => match tc.get("type").and_then(Value::as_str) {
                Some("auto") => Some(json!("auto")),
                Some("any") => Some(json!("required")),
                Some("none") => Some(json!("none")),
                Some("tool") => {
                    let name = tc.get("name").and_then(Value::as_str).unwrap_or("");
                    Some(json!({"type": "function", "function": {"name": name}}))
                }
                _ => None,
            },
            _ => None,
        };
        if let Some(m) = mapped {
            out["tool_choice"] = m;
        }
    }

    for key in ["temperature", "top_p", "max_tokens"] {
        if let Some(v) = body.get(key).filter(|v| v.is_number()) {
            out[key] = v.clone();
        }
    }
    if let Some(v) = body.get("stop_sequences").filter(|v| v.is_array()) {
        out["stop"] = v.clone();
    }
    // Anthropic `thinking` / `output_config.effort` → 上游 `reasoning_effort`（档位不生效的根因）。
    if let Some(effort) = anthropic_reasoning_effort(body) {
        out["reasoning_effort"] = json!(effort);
    }

    Ok(out)
}

pub fn estimate_input_tokens(body: &Value) -> u64 {
    let mut chars: u64 = 0;
    for key in ["system", "messages", "tools"] {
        if let Some(v) = body.get(key) {
            chars += serde_json::to_string(v)
                .unwrap_or_default()
                .chars()
                .count() as u64;
        }
    }
    ((chars + 3) / 4).max(1)
}

pub fn openai_to_anthropic_message(agg: &Value, requested_model: &str) -> Value {
    let empty = json!({});
    let msg = agg.pointer("/choices/0/message").unwrap_or(&empty);
    let mut content: Vec<Value> = Vec::new();

    let reasoning = msg
        .get("reasoning_content")
        .and_then(Value::as_str)
        .or_else(|| msg.get("reasoning").and_then(Value::as_str))
        .unwrap_or("");
    if !reasoning.is_empty() {
        content.push(json!({
            "type": "thinking",
            "thinking": reasoning,
            "signature": "sig_relay_local"
        }));
    }

    let text = match msg.get("content") {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(parts)) => parts
            .iter()
            .filter_map(|p| p.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .concat(),
        _ => String::new(),
    };
    if !text.is_empty() {
        content.push(json!({"type": "text", "text": text}));
    }

    let mut has_tool_use = false;
    if let Some(Value::Array(calls)) = msg.get("tool_calls") {
        for item in calls {
            has_tool_use = true;
            let id = item
                .get("id")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .unwrap_or_else(|| format!("toolu_{}", uuid::Uuid::new_v4().simple()));
            let name = item
                .pointer("/function/name")
                .and_then(Value::as_str)
                .unwrap_or("");
            let input = match item.pointer("/function/arguments") {
                Some(Value::String(s)) => {
                    serde_json::from_str(s).unwrap_or_else(|_| json!({}))
                }
                Some(v) if !v.is_null() => v.clone(),
                _ => json!({}),
            };
            content.push(json!({"type": "tool_use", "id": id, "name": name, "input": input}));
        }
    }

    let finish_reason = agg.pointer("/choices/0/finish_reason").and_then(Value::as_str);
    let stop_reason = match finish_reason {
        Some("length") => "max_tokens",
        Some("tool_calls" | "function_call") => "tool_use",
        Some(_) => "end_turn",
        None => {
            if has_tool_use {
                "tool_use"
            } else {
                "end_turn"
            }
        }
    };

    let model = agg
        .get("model")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or(requested_model);
    let id = match agg.get("id").and_then(Value::as_str).filter(|s| !s.is_empty()) {
        Some(s) if s.starts_with("msg_") => s.to_string(),
        Some(s) => format!("msg_{s}"),
        None => format!("msg_{}", uuid::Uuid::new_v4().simple()),
    };
    let input_tokens = agg
        .pointer("/usage/prompt_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let output_tokens = agg
        .pointer("/usage/completion_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);

    json!({
        "id": id,
        "type": "message",
        "role": "assistant",
        "model": model,
        "content": content,
        "stop_reason": stop_reason,
        "stop_sequence": null,
        "usage": {
            "input_tokens": input_tokens,
            "output_tokens": output_tokens,
        }
    })
}
