use std::collections::BTreeMap;

use serde_json::{json, Value};

#[derive(Default)]
pub struct SseBuffer {
    buf: Vec<u8>,
}

fn extract_block_data(block: &[u8]) -> Option<String> {
    let text = String::from_utf8_lossy(block);
    let mut data_lines: Vec<String> = Vec::new();
    for raw_line in text.lines() {
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        if let Some(rest) = line.strip_prefix("data:") {
            data_lines.push(rest.strip_prefix(' ').unwrap_or(rest).to_string());
        }
    }
    if data_lines.is_empty() {
        None
    } else {
        Some(data_lines.join("\n"))
    }
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    haystack.windows(needle.len()).position(|w| w == needle)
}

impl SseBuffer {
    pub fn feed(&mut self, chunk: &[u8]) -> Vec<String> {
        self.buf.extend_from_slice(chunk);
        let mut out = Vec::new();
        loop {
            let p_lf = find_subslice(&self.buf, b"\n\n");
            let p_crlf = find_subslice(&self.buf, b"\r\n\r\n");
            let found = match (p_lf, p_crlf) {
                (Some(a), Some(b)) => {
                    if a <= b {
                        Some((a, 2))
                    } else {
                        Some((b, 4))
                    }
                }
                (Some(a), None) => Some((a, 2)),
                (None, Some(b)) => Some((b, 4)),
                (None, None) => None,
            };
            let Some((pos, len)) = found else {
                break;
            };
            let block: Vec<u8> = self.buf.drain(..pos + len).collect();
            if let Some(data) = extract_block_data(&block[..pos]) {
                out.push(data);
            }
        }
        out
    }

    pub fn flush(&mut self) -> Vec<String> {
        if self.buf.is_empty() {
            return Vec::new();
        }
        let block = std::mem::take(&mut self.buf);
        extract_block_data(&block).into_iter().collect()
    }
}

#[derive(Default)]
struct ToolAcc {
    id: String,
    name: String,
    arguments: String,
}

pub fn aggregate_openai_chunks(chunks: &[Value], fallback_model: &str) -> Value {
    let id = chunks
        .iter()
        .filter_map(|c| c.get("id").and_then(Value::as_str))
        .find(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| format!("chatcmpl-{}", uuid::Uuid::new_v4().simple()));
    let created = chunks
        .iter()
        .filter_map(|c| c.get("created").and_then(Value::as_u64))
        .next()
        .unwrap_or(0);
    let model = chunks
        .iter()
        .filter_map(|c| c.get("model").and_then(Value::as_str))
        .find(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| fallback_model.to_string());

    let mut content = String::new();
    let mut reasoning = String::new();
    let mut tools: BTreeMap<u64, ToolAcc> = BTreeMap::new();
    let mut finish_reason = "stop".to_string();
    let mut usage: Option<Value> = None;

    for chunk in chunks {
        if let Some(u) = chunk.get("usage").filter(|v| v.is_object()) {
            usage = Some(u.clone());
        }
        if let Some(fr) = chunk.pointer("/choices/0/finish_reason").and_then(Value::as_str) {
            finish_reason = fr.to_string();
        }
        let Some(delta) = chunk.pointer("/choices/0/delta") else {
            continue;
        };
        match delta.get("content") {
            Some(Value::String(s)) => content.push_str(s),
            Some(Value::Array(parts)) => {
                for p in parts {
                    if let Some(t) = p.get("text").and_then(Value::as_str) {
                        content.push_str(t);
                    }
                }
            }
            _ => {}
        }
        if let Some(r) = delta
            .get("reasoning_content")
            .and_then(Value::as_str)
            .or_else(|| delta.get("reasoning").and_then(Value::as_str))
        {
            reasoning.push_str(r);
        }
        if let Some(Value::Array(tcs)) = delta.get("tool_calls") {
            for tc in tcs {
                let idx = tc.get("index").and_then(Value::as_u64).unwrap_or(0);
                let acc = tools.entry(idx).or_default();
                if acc.id.is_empty() {
                    if let Some(tc_id) = tc.get("id").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                        acc.id = tc_id.to_string();
                    }
                }
                if let Some(name) = tc.pointer("/function/name").and_then(Value::as_str) {
                    acc.name.push_str(name);
                }
                if let Some(args) = tc.pointer("/function/arguments").and_then(Value::as_str) {
                    acc.arguments.push_str(args);
                }
            }
        }
    }

    let tool_calls: Vec<Value> = tools
        .into_iter()
        .map(|(idx, acc)| {
            let id = if acc.id.is_empty() {
                format!("call_{idx}")
            } else {
                acc.id
            };
            json!({
                "id": id,
                "type": "function",
                "function": {"name": acc.name, "arguments": acc.arguments}
            })
        })
        .collect();

    let mut message = json!({"role": "assistant", "content": content});
    if !reasoning.is_empty() {
        message["reasoning_content"] = Value::String(reasoning);
    }
    if !tool_calls.is_empty() {
        message["tool_calls"] = Value::Array(tool_calls);
    }

    let mut out = json!({
        "id": id,
        "object": "chat.completion",
        "created": created,
        "model": model,
        "choices": [{"index": 0, "message": message, "finish_reason": finish_reason}],
    });
    if let Some(u) = usage {
        out["usage"] = u;
    }
    out
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OpenKind {
    Thinking,
    Text,
}

struct ToolCallBuf {
    id: String,
    name: String,
    arguments: String,
}

pub struct AnthropicSseState {
    model: String,
    input_tokens: u64,
    started: bool,
    finished: bool,
    open_kind: Option<OpenKind>,
    open_index: usize,
    next_index: usize,
    tool_bufs: BTreeMap<u64, ToolCallBuf>,
    stop_reason: Option<String>,
    output_tokens: u64,
    message_id: String,
}

fn map_stop_reason(fr: &str) -> String {
    match fr {
        "length" => "max_tokens",
        "tool_calls" | "function_call" => "tool_use",
        _ => "end_turn",
    }
    .to_string()
}

impl AnthropicSseState {
    pub fn new(model: String, input_tokens: u64) -> Self {
        Self {
            model,
            input_tokens,
            started: false,
            finished: false,
            open_kind: None,
            open_index: 0,
            next_index: 0,
            tool_bufs: BTreeMap::new(),
            stop_reason: None,
            output_tokens: 0,
            message_id: format!("msg_{}", uuid::Uuid::new_v4().simple()),
        }
    }

    fn message_start_event(&self, input_tokens: u64) -> (String, Value) {
        (
            "message_start".to_string(),
            json!({
                "type": "message_start",
                "message": {
                    "id": self.message_id,
                    "type": "message",
                    "role": "assistant",
                    "model": self.model,
                    "content": [],
                    "stop_reason": null,
                    "stop_sequence": null,
                    "usage": {"input_tokens": input_tokens, "output_tokens": 0}
                }
            }),
        )
    }

    fn close_open(&mut self, events: &mut Vec<(String, Value)>) {
        if self.open_kind.is_some() {
            events.push((
                "content_block_stop".to_string(),
                json!({"type": "content_block_stop", "index": self.open_index}),
            ));
            self.open_kind = None;
        }
    }

    fn ensure_open(
        &mut self,
        kind: OpenKind,
        skeleton: Value,
        events: &mut Vec<(String, Value)>,
    ) {
        if self.open_kind == Some(kind) {
            return;
        }
        self.close_open(events);
        self.open_index = self.next_index;
        self.next_index += 1;
        events.push((
            "content_block_start".to_string(),
            json!({
                "type": "content_block_start",
                "index": self.open_index,
                "content_block": skeleton
            }),
        ));
        self.open_kind = Some(kind);
    }

    pub fn feed(&mut self, chunk: &Value) -> Vec<(String, Value)> {
        if self.finished {
            return Vec::new();
        }
        let mut events = Vec::new();
        if !self.started {
            self.started = true;
            let start_tokens = chunk
                .pointer("/usage/prompt_tokens")
                .and_then(Value::as_u64)
                .filter(|n| *n > 0)
                .unwrap_or(self.input_tokens);
            events.push(self.message_start_event(start_tokens));
        }
        if let Some(ct) = chunk
            .get("usage")
            .and_then(|u| u.get("completion_tokens"))
            .and_then(Value::as_u64)
        {
            self.output_tokens = ct;
        }

        if let Some(delta) = chunk.pointer("/choices/0/delta") {
            let reasoning = delta
                .get("reasoning_content")
                .and_then(Value::as_str)
                .or_else(|| delta.get("reasoning").and_then(Value::as_str))
                .unwrap_or("");
            if !reasoning.is_empty() {
                self.ensure_open(
                    OpenKind::Thinking,
                    json!({"type": "thinking", "thinking": "", "signature": ""}),
                    &mut events,
                );
                events.push((
                    "content_block_delta".to_string(),
                    json!({
                        "type": "content_block_delta",
                        "index": self.open_index,
                        "delta": {"type": "thinking_delta", "thinking": reasoning}
                    }),
                ));
            }

            let text = match delta.get("content") {
                Some(Value::String(s)) => s.clone(),
                Some(Value::Array(parts)) => parts
                    .iter()
                    .filter_map(|p| p.get("text").and_then(Value::as_str))
                    .collect::<Vec<_>>()
                    .concat(),
                _ => String::new(),
            };
            if !text.is_empty() {
                self.ensure_open(
                    OpenKind::Text,
                    json!({"type": "text", "text": ""}),
                    &mut events,
                );
                events.push((
                    "content_block_delta".to_string(),
                    json!({
                        "type": "content_block_delta",
                        "index": self.open_index,
                        "delta": {"type": "text_delta", "text": text}
                    }),
                ));
            }

            if let Some(Value::Array(tcs)) = delta.get("tool_calls") {
                for tc in tcs {
                    let tidx = tc.get("index").and_then(Value::as_u64).unwrap_or(0);
                    let entry = self.tool_bufs.entry(tidx).or_insert_with(|| ToolCallBuf {
                        id: String::new(),
                        name: String::new(),
                        arguments: String::new(),
                    });
                    if entry.id.is_empty() {
                        if let Some(id) = tc.get("id").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                            entry.id = id.to_string();
                        }
                    }
                    if let Some(fname) = tc
                        .pointer("/function/name")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                    {
                        entry.name.push_str(fname);
                    }
                    if let Some(args) = tc
                        .pointer("/function/arguments")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                    {
                        entry.arguments.push_str(args);
                    }
                }
            }
        }

        if let Some(fr) = chunk
            .pointer("/choices/0/finish_reason")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            self.stop_reason = Some(map_stop_reason(fr));
        }
        events
    }

    pub fn finish(&mut self) -> Vec<(String, Value)> {
        if self.finished {
            return Vec::new();
        }
        let mut events = Vec::new();
        if !self.started {
            self.started = true;
            events.push(self.message_start_event(self.input_tokens));
        }
        self.close_open(&mut events);
        for (_tidx, buf) in std::mem::take(&mut self.tool_bufs) {
            self.open_index = self.next_index;
            self.next_index += 1;
            let id = if buf.id.is_empty() {
                format!("toolu_{}", uuid::Uuid::new_v4().simple())
            } else {
                buf.id
            };
            let args_json = if buf.arguments.trim().is_empty() {
                "{}".to_string()
            } else {
                buf.arguments
            };
            events.push((
                "content_block_start".to_string(),
                json!({
                    "type": "content_block_start",
                    "index": self.open_index,
                    "content_block": {"type": "tool_use", "id": id, "name": buf.name, "input": {}}
                }),
            ));
            events.push((
                "content_block_delta".to_string(),
                json!({
                    "type": "content_block_delta",
                    "index": self.open_index,
                    "delta": {"type": "input_json_delta", "partial_json": args_json}
                }),
            ));
            events.push((
                "content_block_stop".to_string(),
                json!({"type": "content_block_stop", "index": self.open_index}),
            ));
        }
        let stop_reason = self
            .stop_reason
            .clone()
            .unwrap_or_else(|| "end_turn".to_string());
        events.push((
            "message_delta".to_string(),
            json!({
                "type": "message_delta",
                "delta": {"stop_reason": stop_reason, "stop_sequence": null},
                "usage": {"output_tokens": self.output_tokens}
            }),
        ));
        events.push((
            "message_stop".to_string(),
            json!({"type": "message_stop"}),
        ));
        self.finished = true;
        events
    }
}
