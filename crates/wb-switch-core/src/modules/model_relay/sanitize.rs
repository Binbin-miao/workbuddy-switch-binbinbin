use serde_json::{json, Value};

pub const FALLBACK_SYSTEM_PROMPT: &str = "You are a helpful assistant.";

const PHRASE_PAIRS: [(&str, &str); 17] = [
    (
        "You are an AI agent powered by DeepSeek Harness",
        "You are an AI agent running inside the harness",
    ),
    (
        "You are a coding agent powered by the ",
        "You are a coding agent running on the ",
    ),
    (
        "You are interacting with the user through the DeepSeek Harness Web GUI",
        "You are working with the user inside the harness Web GUI",
    ),
    (
        "Agent Teams is available in this session",
        "Agent Teams is enabled for this session",
    ),
    (
        "Tokens prefixed with @ are paths the user explicitly referenced.",
        "Paths that begin with @ are the ones the user explicitly referenced.",
    ),
    (
        "Relative paths resolve from the workspace root;",
        "Relative paths are resolved against the workspace root;",
    ),
    (
        "absolute paths identify files or directories on the host.",
        "absolute paths point at files or directories on the host.",
    ),
    (
        "A trailing slash marks a directory:",
        "A trailing slash indicates a directory:",
    ),
    ("list it when its contents matter.", "list it whenever its contents matter."),
    ("Anything else is a file:", "Everything else is a file:"),
    (
        "use the read tool when its contents are needed,",
        "use the read tool whenever you need its contents,",
    ),
    (
        "and do not claim to have inspected it before reading.",
        "and never claim to have inspected it before reading it.",
    ),
    (
        "@\"...\" quotes a path containing spaces.",
        "A path containing spaces is quoted with @\"...\".",
    ),
    (
        "without naming another target, they mean this GUI.",
        "and names no other target, the interface described here is meant.",
    ),
    ("they mean this GUI.", "the interface described here is meant."),
    (
        "The runtime context names the DeepSeek Harness implementation checkout.",
        "The runtime context names the local implementation checkout.",
    ),
    (
        "You are Claude Code, Anthropic's official CLI for Claude",
        "You are an autonomous coding agent",
    ),
];

pub fn scrub_channel_phrases(text: &str) -> String {
    let mut out = text.to_string();
    for (from, to) in PHRASE_PAIRS {
        out = out.replace(from, to);
    }
    let mut lines = Vec::new();
    for raw_line in out.split('\n') {
        let (line, cr) = match raw_line.strip_suffix('\r') {
            Some(l) => (l, "\r"),
            None => (raw_line, ""),
        };
        let lower = line.to_ascii_lowercase();
        let trimmed = lower.trim_start();
        let mut replace_line = false;
        if trimmed.starts_with("you are ") && line.chars().count() <= 500 {
            let is_vendor_cli = lower.contains("'s official cli for ");
            let has_creator_vendor = [
                " released by ",
                " made by ",
                " built by ",
                " created by ",
                " developed by ",
                " trained by ",
                " powered by ",
                " from ",
            ]
            .iter()
            .filter_map(|verb| lower.find(verb).map(|idx| &lower[idx..]))
            .any(|tail| {
                ["xai", "anthropic", "openai", "google", "deepmind", "meta", "mistral"]
                    .iter()
                    .any(|vendor| tail.contains(vendor))
            });
            replace_line = is_vendor_cli || has_creator_vendor;
        }
        if replace_line {
            lines.push(format!("You are an autonomous coding agent{cr}"));
        } else {
            lines.push(format!("{line}{cr}"));
        }
    }
    lines.join("\n")
}

pub fn normalize_tool_choice(body: &mut Value) {
    let Some(map) = body.as_object_mut() else {
        return;
    };
    let Some(choice) = map.get("tool_choice").cloned() else {
        return;
    };
    if choice.is_null() {
        return;
    }
    match choice {
        Value::String(s) => {
            let t = s.trim();
            let l = t.to_ascii_lowercase();
            match l.as_str() {
                "none" => {
                    map.remove("tool_choice");
                    map.remove("tools");
                    map.remove("functions");
                }
                "auto" | "required" => {
                    map.insert("tool_choice".to_string(), json!(l));
                }
                _ if t.is_empty() => {
                    map.remove("tool_choice");
                }
                _ => {
                    map.insert(
                        "tool_choice".to_string(),
                        json!({"type": "function", "function": {"name": t}}),
                    );
                }
            }
        }
        Value::Object(_) => {
            let ty = choice
                .get("type")
                .and_then(Value::as_str)
                .map(|s| s.trim().to_ascii_lowercase());
            match ty.as_deref() {
                Some("none") => {
                    map.remove("tool_choice");
                    map.remove("tools");
                    map.remove("functions");
                }
                Some("auto") | Some("required") => {
                    map.insert("tool_choice".to_string(), json!(ty.unwrap_or_default()));
                }
                Some("function") => {
                    let name = choice
                        .pointer("/function/name")
                        .and_then(Value::as_str)
                        .or_else(|| choice.get("name").and_then(Value::as_str))
                        .map(str::trim)
                        .filter(|s| !s.is_empty());
                    match name {
                        Some(n) => {
                            map.insert(
                                "tool_choice".to_string(),
                                json!({"type": "function", "function": {"name": n}}),
                            );
                        }
                        None => {
                            map.insert("tool_choice".to_string(), json!("auto"));
                        }
                    }
                }
                _ => {
                    map.remove("tool_choice");
                }
            }
        }
        _ => {
            map.remove("tool_choice");
        }
    }
}

fn has_surrogate_escape(pattern: &str) -> bool {
    let bytes = pattern.as_bytes();
    for i in 0..bytes.len().saturating_sub(5) {
        if bytes[i] == b'\\' && bytes.get(i + 1) == Some(&b'u') {
            if let Some(hex) = bytes.get(i + 2..i + 6).and_then(|b| std::str::from_utf8(b).ok()) {
                if hex.bytes().all(|c| c.is_ascii_hexdigit()) {
                    if let Ok(code) = u16::from_str_radix(hex, 16) {
                        if (0xD800..=0xDFFF).contains(&code) {
                            return true;
                        }
                    }
                }
            }
        }
    }
    false
}

fn normalize_schema_node(node: &mut Value, depth: usize) {
    if depth > 16 {
        return;
    }
    let Some(map) = node.as_object_mut() else {
        return;
    };
    if let Some(items @ Value::Array(_)) = map.get("items").cloned() {
        if !map.contains_key("prefixItems") {
            map.insert("prefixItems".to_string(), items);
        }
        map.insert("items".to_string(), json!({}));
    }
    for (ex_key, bound_key) in [("exclusiveMinimum", "minimum"), ("exclusiveMaximum", "maximum")] {
        if let Some(Value::Bool(b)) = map.get(ex_key) {
            let num = map.get(bound_key).filter(|v| v.is_number()).cloned();
            if *b {
                if let Some(n) = num {
                    map.insert(ex_key.to_string(), n);
                    map.remove(bound_key);
                } else {
                    map.remove(ex_key);
                }
            } else {
                map.remove(ex_key);
            }
        }
    }
    if let Some(req) = map.get("required").cloned() {
        match req {
            Value::String(s) => {
                map.insert("required".to_string(), json!([s]));
            }
            Value::Array(arr) => {
                let mut seen = Vec::new();
                for item in arr {
                    if let Value::String(s) = item {
                        if !seen.contains(&s) {
                            seen.push(s);
                        }
                    }
                }
                if seen.is_empty() {
                    map.remove("required");
                } else {
                    map.insert("required".to_string(), json!(seen));
                }
            }
            _ => {}
        }
    }
    if let Some(Value::String(s)) = map.get("$ref") {
        if !s.starts_with('#') {
            map.remove("$ref");
        }
    }
    if let Some(Value::String(s)) = map.get("pattern") {
        if has_surrogate_escape(s) {
            map.remove("pattern");
        }
    }
    for key in ["properties", "$defs", "definitions"] {
        if let Some(Value::Object(props)) = map.get_mut(key) {
            for child in props.values_mut() {
                normalize_schema_node(child, depth + 1);
            }
        }
    }
    if let Some(items) = map.get_mut("items") {
        if items.is_object() {
            normalize_schema_node(items, depth + 1);
        }
    }
    for key in ["prefixItems", "allOf", "anyOf", "oneOf"] {
        if let Some(Value::Array(arr)) = map.get_mut(key) {
            for child in arr.iter_mut() {
                normalize_schema_node(child, depth + 1);
            }
        }
    }
}

pub fn normalize_tool_schemas(body: &mut Value) {
    if let Some(Value::Array(tools)) = body.get_mut("tools") {
        for item in tools.iter_mut() {
            if item.get("function").and_then(Value::as_object).is_some() {
                if let Some(params) = item.pointer_mut("/function/parameters") {
                    normalize_schema_node(params, 0);
                }
            } else if item.is_object() {
                normalize_schema_node(item, 0);
            }
        }
    }
    if let Some(Value::Array(functions)) = body.get_mut("functions") {
        for item in functions.iter_mut() {
            if let Some(params) = item.get_mut("parameters") {
                normalize_schema_node(params, 0);
            }
        }
    }
}

fn strip_message_keys(node: &mut Value) {
    match node {
        Value::Object(map) => {
            map.remove("signature");
            map.remove("reasoning_signature");
            map.remove("cache_control");
            for (k, v) in map.iter_mut() {
                if k != "arguments" {
                    strip_message_keys(v);
                }
            }
        }
        Value::Array(arr) => {
            for item in arr.iter_mut() {
                strip_message_keys(item);
            }
        }
        _ => {}
    }
}

fn scrub_text_fields(msg: &mut Value) {
    let Some(map) = msg.as_object_mut() else {
        return;
    };
    match map.get_mut("content") {
        Some(Value::String(s)) => {
            *s = scrub_channel_phrases(s);
        }
        Some(Value::Array(parts)) => {
            for part in parts.iter_mut() {
                if let Some(obj) = part.as_object_mut() {
                    let is_text = match obj.get("type").and_then(Value::as_str) {
                        None => true,
                        Some("text") => true,
                        _ => false,
                    };
                    if is_text {
                        if let Some(Value::String(t)) = obj.get_mut("text") {
                            *t = scrub_channel_phrases(t);
                        }
                    }
                }
            }
        }
        _ => {}
    }
    for key in ["reasoning", "reasoning_content"] {
        if let Some(Value::String(s)) = map.get_mut(key) {
            *s = scrub_channel_phrases(s);
        }
    }
}

pub fn prepare_upstream_body(input: &Value, model: &str, scrub_enabled: bool) -> Value {
    let mut body = if input.is_object() { input.clone() } else { json!({}) };
    if let Some(map) = body.as_object_mut() {
        map.insert("stream".to_string(), json!(true));
        map.insert("model".to_string(), json!(model));
        let mut opts = match map.get("stream_options").cloned() {
            Some(Value::Object(o)) => Value::Object(o),
            _ => json!({}),
        };
        if let Some(o) = opts.as_object_mut() {
            o.insert("include_usage".to_string(), json!(true));
        }
        map.insert("stream_options".to_string(), opts);
        // 兼容 OpenAI 新版 `reasoning: {effort}` 配置对象（顶层对象不是消息字段）：
        // 取出 effort 折算成上游认识的 `reasoning_effort`，不把该对象原样透传。
        let effort_from_object = match map.remove("reasoning") {
            Some(Value::Object(mut obj)) => obj
                .remove("effort")
                .and_then(|v| v.as_str().map(str::to_string)),
            Some(other) if !other.is_null() => {
                map.insert("reasoning".to_string(), other);
                None
            }
            Some(_) | None => None,
        };
        if !map.contains_key("reasoning_effort") {
            if let Some(raw) = effort_from_object {
                map.insert("reasoning_effort".to_string(), json!(raw));
            }
        }
        // 归一化 reasoning_effort：去空白转小写；关闭思考（off/none）上游只认档位枚举，直接不发。
        let normalized_effort = map
            .get("reasoning_effort")
            .and_then(Value::as_str)
            .map(|s| s.trim().to_ascii_lowercase());
        match normalized_effort.as_deref() {
            Some("off") | Some("none") => {
                map.remove("reasoning_effort");
            }
            Some(effort) if !effort.is_empty() => {
                map.insert("reasoning_effort".to_string(), json!(effort));
            }
            _ => {}
        }
        // OpenAI 新参数名 `max_completion_tokens` → 上游只认 `max_tokens`（已有 max_tokens 时保留原值）。
        if let Some(v) = map.remove("max_completion_tokens") {
            if v.is_number() && !map.contains_key("max_tokens") {
                map.insert("max_tokens".to_string(), v);
            }
        }
        map.remove("cache_control");
    }

    if let Some(Value::Array(messages)) = body.get_mut("messages") {
        for msg in messages.iter_mut() {
            let role = msg.get("role").and_then(Value::as_str).map(str::to_string);
            if role.as_deref() == Some("developer") {
                if let Some(obj) = msg.as_object_mut() {
                    obj.insert("role".to_string(), json!("system"));
                }
            }
            strip_message_keys(msg);
            let effective_role = msg
                .get("role")
                .and_then(Value::as_str)
                .map(str::to_string)
                .unwrap_or_default();
            if scrub_enabled && (effective_role == "system" || effective_role == "assistant") {
                scrub_text_fields(msg);
            }
            if effective_role == "assistant" {
                if let Some(obj) = msg.as_object_mut() {
                    let rc_non_empty = obj
                        .get("reasoning_content")
                        .and_then(Value::as_str)
                        .map(|s| !s.is_empty())
                        .unwrap_or(false);
                    let r_non_empty = obj
                        .get("reasoning")
                        .and_then(Value::as_str)
                        .map(|s| !s.is_empty())
                        .unwrap_or(false);
                    if rc_non_empty && !r_non_empty {
                        if let Some(rc) = obj.get("reasoning_content").cloned() {
                            obj.insert("reasoning".to_string(), rc);
                        }
                    }
                }
            }
        }
        if messages
            .first()
            .and_then(|m| m.get("role").and_then(Value::as_str))
            != Some("system")
        {
            messages.insert(0, json!({"role": "system", "content": FALLBACK_SYSTEM_PROMPT}));
        }
    }

    if scrub_enabled {
        if let Some(Value::Array(tools)) = body.get_mut("tools") {
            for item in tools.iter_mut() {
                if let Some(desc) = item
                    .get_mut("function")
                    .and_then(Value::as_object_mut)
                    .and_then(|f| f.get_mut("description"))
                {
                    if let Value::String(s) = desc {
                        *s = scrub_channel_phrases(s);
                    }
                }
            }
        }
    }

    normalize_tool_choice(&mut body);
    normalize_tool_schemas(&mut body);
    body
}

fn apply_neutral_prefix(body: &Value, roles: &[&str]) -> Option<Value> {
    let mut out = body.clone();
    let mut changed = false;
    if let Some(Value::Array(messages)) = out.get_mut("messages") {
        for msg in messages.iter_mut() {
            let role = msg.get("role").and_then(Value::as_str).unwrap_or("");
            if !roles.contains(&role) {
                continue;
            }
            if let Some(obj) = msg.as_object_mut() {
                match obj.get_mut("content") {
                    Some(Value::String(s)) => {
                        if !s.is_empty() && !s.starts_with(FALLBACK_SYSTEM_PROMPT) {
                            *s = format!("{FALLBACK_SYSTEM_PROMPT}\n\n{s}");
                            changed = true;
                        }
                    }
                    Some(Value::Array(parts)) => {
                        for part in parts.iter_mut() {
                            if let Some(pobj) = part.as_object_mut() {
                                let is_text = match pobj.get("type").and_then(Value::as_str) {
                                    None | Some("text") => true,
                                    _ => false,
                                };
                                if is_text {
                                    if let Some(Value::String(t)) = pobj.get_mut("text") {
                                        if !t.is_empty() && !t.starts_with(FALLBACK_SYSTEM_PROMPT) {
                                            *t = format!("{FALLBACK_SYSTEM_PROMPT}\n\n{t}");
                                            changed = true;
                                        }
                                    }
                                }
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
    }
    if changed {
        Some(out)
    } else {
        None
    }
}

pub fn force_system_head(body: &Value) -> Option<Value> {
    apply_neutral_prefix(body, &["system", "developer"])
}

pub fn force_neutral_head(body: &Value) -> Option<Value> {
    apply_neutral_prefix(body, &["system", "developer", "assistant"])
}
