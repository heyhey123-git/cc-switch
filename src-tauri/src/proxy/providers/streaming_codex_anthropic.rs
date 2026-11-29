//! Anthropic Messages SSE → OpenAI Responses SSE conversion.
//!
//! The opposite direction of `streaming_responses.rs` (Responses SSE → Anthropic SSE):
//! here the Codex client speaks Responses, while the upstream gateway speaks the native
//! Anthropic Messages protocol. The Responses events emitted here have the same shape as
//! those in `streaming_codex_chat.rs` (Chat → Responses); the Codex client only recognizes
//! this set of events.

use super::codex_compaction;
use super::codex_responses_sse as sse;
use super::transform_codex_anthropic::{
    build_responses_usage_from_anthropic, map_anthropic_stop_reason_to_status,
    responses_reasoning_item_from_anthropic_block, tool_needs_anthropic_input_wrapper,
    unwrap_anthropic_tool_input,
};
#[cfg(test)]
use super::transform_codex_anthropic::{
    decode_anthropic_thinking_block, ANTHROPIC_THINKING_ENCRYPTED_PREFIX,
};
use super::transform_codex_chat::{
    response_message_item_id_indexed, response_tool_call_item_from_chat_name,
    response_tool_call_item_id_from_chat_name, CodexToolContext,
};
use super::transform_responses::sanitize_anthropic_tool_use_input_json;
use crate::proxy::json_canonical::canonicalize_tool_arguments_str;
use crate::proxy::sse::{strip_sse_field, SseBuffer};
use bytes::Bytes;
use futures::stream::{Stream, StreamExt};
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BlockKind {
    Text,
    Tool,
    Thinking,
}

#[derive(Debug)]
struct BlockState {
    kind: BlockKind,
    output_index: u32,
    item_id: String,
    call_id: String,
    name: String,
    accum: String,
    /// For `tool_use`: the `input` carried on `content_block_start` (compact JSON),
    /// used as a fallback when the gateway sends the full input in the start event and
    /// emits no `input_json_delta`. Empty otherwise.
    start_input: String,
    source_block: Value,
    has_visible_summary: bool,
    done: bool,
}

struct AnthropicToResponsesState {
    response_started: bool,
    completed: bool,
    response_id: String,
    model: String,
    next_output_index: u32,
    blocks: BTreeMap<u64, BlockState>,
    output_items: Vec<(u32, Value)>,
    anthropic_usage: Map<String, Value>,
    stop_reason: Option<String>,
    stream_truncated: bool,
    tool_context: CodexToolContext,
}

impl Default for AnthropicToResponsesState {
    fn default() -> Self {
        Self {
            response_started: false,
            completed: false,
            response_id: "resp_ccswitch".to_string(),
            model: String::new(),
            next_output_index: 0,
            blocks: BTreeMap::new(),
            output_items: Vec::new(),
            anthropic_usage: Map::new(),
            stop_reason: None,
            stream_truncated: false,
            tool_context: CodexToolContext::default(),
        }
    }
}

impl AnthropicToResponsesState {
    fn with_tool_context(tool_context: CodexToolContext) -> Self {
        Self {
            tool_context,
            ..Self::default()
        }
    }

    fn next_output_index(&mut self) -> u32 {
        let index = self.next_output_index;
        self.next_output_index += 1;
        index
    }

    fn responses_usage(&self) -> Value {
        if self.anthropic_usage.is_empty() {
            return json!({
                "input_tokens": 0,
                "output_tokens": 0,
                "total_tokens": 0,
                "output_tokens_details": { "reasoning_tokens": 0 }
            });
        }
        build_responses_usage_from_anthropic(Some(&Value::Object(self.anthropic_usage.clone())))
    }

    fn base_response(&self, status: &str, output: Vec<Value>) -> Value {
        json!({
            "id": self.response_id,
            "object": "response",
            "created_at": 0,
            "status": status,
            "model": self.model,
            "output": output,
            "usage": self.responses_usage()
        })
    }

    fn merge_usage(&mut self, usage: &Value) {
        if let Some(obj) = usage.as_object() {
            for (key, value) in obj {
                if value.is_null() {
                    continue;
                }
                self.anthropic_usage.insert(key.clone(), value.clone());
            }
        }
    }

    fn ensure_response_started(&mut self) -> Vec<Bytes> {
        if self.response_started {
            return Vec::new();
        }
        self.response_started = true;
        let response = self.base_response("in_progress", Vec::new());
        vec![
            sse::response_created(&response),
            sse::response_in_progress(&response),
        ]
    }

    fn handle_message_start(&mut self, data: &Value) -> Vec<Bytes> {
        if let Some(message) = data.get("message") {
            if let Some(id) = message.get("id").and_then(|v| v.as_str()) {
                self.response_id = if id.starts_with("resp_") {
                    id.to_string()
                } else {
                    format!("resp_{id}")
                };
            }
            if let Some(model) = message.get("model").and_then(|v| v.as_str()) {
                if !model.is_empty() {
                    self.model = model.to_string();
                }
            }
            if let Some(usage) = message.get("usage") {
                self.merge_usage(usage);
            }
        }
        self.ensure_response_started()
    }

    fn handle_content_block_start(&mut self, data: &Value) -> Vec<Bytes> {
        let mut events = self.ensure_response_started();
        let Some(index) = data.get("index").and_then(|v| v.as_u64()) else {
            return events;
        };
        let block = data.get("content_block").unwrap_or(&Value::Null);
        let block_type = block.get("type").and_then(|t| t.as_str()).unwrap_or("");

        match block_type {
            "text" => {
                let output_index = self.next_output_index();
                let item_id = response_message_item_id_indexed(&self.response_id, output_index);
                events.push(sse::message_item_added(output_index, &item_id));
                events.push(sse::message_content_part_added(output_index, &item_id));
                self.blocks.insert(
                    index,
                    BlockState {
                        kind: BlockKind::Text,
                        output_index,
                        item_id,
                        call_id: String::new(),
                        name: String::new(),
                        accum: block
                            .get("text")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string(),
                        start_input: String::new(),
                        source_block: block.clone(),
                        has_visible_summary: false,
                        done: false,
                    },
                );
            }
            "tool_use" => {
                let output_index = self.next_output_index();
                let call_id = block.get("id").and_then(|v| v.as_str()).unwrap_or("");
                let name = block.get("name").and_then(|v| v.as_str()).unwrap_or("");
                // Some gateways put the full tool input on content_block_start and emit
                // no input_json_delta; capture it as a fallback (see close_block).
                let start_input = block
                    .get("input")
                    .filter(|v| v.as_object().map(|o| !o.is_empty()).unwrap_or(false))
                    .map(|v| v.to_string())
                    .unwrap_or_default();
                let item_id =
                    response_tool_call_item_id_from_chat_name(call_id, name, &self.tool_context);
                let item = response_tool_call_item_from_chat_name(
                    &item_id,
                    "in_progress",
                    call_id,
                    name,
                    "",
                    None,
                    &self.tool_context,
                );
                events.push(sse::output_item_added(output_index, &item));
                self.blocks.insert(
                    index,
                    BlockState {
                        kind: BlockKind::Tool,
                        output_index,
                        item_id,
                        call_id: call_id.to_string(),
                        name: name.to_string(),
                        accum: String::new(),
                        start_input,
                        source_block: block.clone(),
                        has_visible_summary: false,
                        done: false,
                    },
                );
            }
            "thinking" | "redacted_thinking" => {
                let output_index = self.next_output_index();
                let item_id = format!("rs_{}_{output_index}", self.response_id);
                events.push(sse::reasoning_item_added(output_index, &item_id));
                let has_visible_summary = block_type == "thinking";
                if has_visible_summary {
                    events.push(sse::reasoning_summary_part_added(output_index, &item_id));
                }
                self.blocks.insert(
                    index,
                    BlockState {
                        kind: BlockKind::Thinking,
                        output_index,
                        item_id,
                        call_id: String::new(),
                        name: String::new(),
                        accum: block
                            .get("thinking")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string(),
                        start_input: String::new(),
                        source_block: block.clone(),
                        has_visible_summary,
                        done: false,
                    },
                );
            }
            _ => {}
        }

        events
    }

    fn handle_content_block_delta(&mut self, data: &Value) -> Vec<Bytes> {
        let Some(index) = data.get("index").and_then(|v| v.as_u64()) else {
            return Vec::new();
        };
        let delta = data.get("delta").unwrap_or(&Value::Null);
        let delta_type = delta.get("type").and_then(|t| t.as_str()).unwrap_or("");

        let Some(block) = self.blocks.get_mut(&index) else {
            return Vec::new();
        };
        let output_index = block.output_index;
        let item_id = block.item_id.clone();

        match delta_type {
            "text_delta" => {
                let text = delta.get("text").and_then(|t| t.as_str()).unwrap_or("");
                block.accum.push_str(text);
                vec![sse::output_text_delta(output_index, &item_id, text)]
            }
            "input_json_delta" => {
                let partial = delta
                    .get("partial_json")
                    .and_then(|t| t.as_str())
                    .unwrap_or("");
                block.accum.push_str(partial);
                // The Read tool needs to be sanitized at close time, to avoid emitting pages:"" deltas mid-stream
                if block.name == "Read"
                    || self.tool_context.is_custom_tool_chat_name(&block.name)
                    || tool_needs_anthropic_input_wrapper(&block.name, &self.tool_context)
                {
                    return Vec::new();
                }
                vec![sse::function_call_arguments_delta(
                    output_index,
                    &item_id,
                    partial,
                )]
            }
            "thinking_delta" => {
                let text = delta.get("thinking").and_then(|t| t.as_str()).unwrap_or("");
                block.accum.push_str(text);
                block.source_block["thinking"] = json!(block.accum);
                vec![sse::reasoning_summary_text_delta(
                    output_index,
                    &item_id,
                    text,
                )]
            }
            "signature_delta" => {
                if let Some(signature) = delta.get("signature").and_then(Value::as_str) {
                    block.source_block["signature"] = json!(signature);
                }
                Vec::new()
            }
            _ => Vec::new(),
        }
    }

    fn handle_content_block_stop(&mut self, data: &Value) -> Vec<Bytes> {
        let Some(index) = data.get("index").and_then(|v| v.as_u64()) else {
            return Vec::new();
        };
        self.close_block(index)
    }

    fn close_block(&mut self, index: u64) -> Vec<Bytes> {
        let Some(block) = self.blocks.get_mut(&index) else {
            return Vec::new();
        };
        if block.done {
            return Vec::new();
        }
        block.done = true;
        let output_index = block.output_index;
        let item_id = block.item_id.clone();
        let kind = block.kind;
        let text = block.accum.clone();
        let call_id = block.call_id.clone();
        let name = block.name.clone();
        let source_block = block.source_block.clone();
        let has_visible_summary = block.has_visible_summary;

        match kind {
            BlockKind::Text => {
                let (events, item) = sse::message_close(output_index, &item_id, &text);
                self.output_items.push((output_index, item));
                events
            }
            BlockKind::Tool => {
                // Prefer streamed input_json_delta; fall back to the input carried on
                // content_block_start when the gateway emitted no deltas (mirrors the
                // non-streaming aggregator's precedence in transform_codex_anthropic).
                let raw_input = if text.trim().is_empty() {
                    block.start_input.clone()
                } else {
                    text
                };
                let is_wrapped = tool_needs_anthropic_input_wrapper(&name, &self.tool_context);
                let raw_input = if is_wrapped {
                    let decoded = serde_json::from_str(&raw_input)
                        .map_err(|error| error.to_string())
                        .and_then(|input| {
                            unwrap_anthropic_tool_input(&name, input, &self.tool_context)
                                .map_err(|error| error.to_string())
                        });
                    match decoded {
                        Ok(input) => input.to_string(),
                        Err(error) => {
                            return self
                                .failed_event(error, Some("invalid_tool_arguments".to_string()))
                                .into_iter()
                                .collect();
                        }
                    }
                } else {
                    raw_input
                };
                let arguments = if raw_input.trim().is_empty() {
                    "{}".to_string()
                } else if name == "Read" {
                    sanitize_anthropic_tool_use_input_json("Read", &raw_input)
                } else {
                    canonicalize_tool_arguments_str(&raw_input)
                };
                let is_custom_tool = self.tool_context.is_custom_tool_chat_name(&name);
                let item = response_tool_call_item_from_chat_name(
                    &item_id,
                    if self.stream_truncated {
                        "incomplete"
                    } else {
                        "completed"
                    },
                    &call_id,
                    &name,
                    &arguments,
                    None,
                    &self.tool_context,
                );
                let mut events = Vec::new();
                if !self.stream_truncated {
                    if is_custom_tool {
                        let input = item.get("input").and_then(Value::as_str).unwrap_or("");
                        events.push(sse::custom_tool_call_input_done(
                            output_index,
                            &item_id,
                            input,
                        ));
                    } else {
                        if is_wrapped {
                            events.push(sse::function_call_arguments_delta(
                                output_index,
                                &item_id,
                                &arguments,
                            ));
                        }
                        events.push(sse::function_call_arguments_done(
                            output_index,
                            &item_id,
                            &arguments,
                        ));
                    }
                }
                events.push(sse::output_item_done(output_index, &item));
                self.output_items.push((output_index, item));
                events
            }
            BlockKind::Thinking => {
                let mut source_block = source_block;
                if source_block.get("type").and_then(Value::as_str) == Some("thinking") {
                    source_block["thinking"] = json!(text);
                }
                let Some(item) =
                    responses_reasoning_item_from_anthropic_block(&item_id, &source_block)
                else {
                    return Vec::new();
                };
                let events = sse::reasoning_close_with_item(
                    output_index,
                    &item_id,
                    &text,
                    &item,
                    has_visible_summary,
                );
                self.output_items.push((output_index, item));
                events
            }
        }
    }

    fn handle_message_delta(&mut self, data: &Value) -> Vec<Bytes> {
        if let Some(reason) = data.pointer("/delta/stop_reason").and_then(|v| v.as_str()) {
            self.stop_reason = Some(reason.to_string());
        }
        if let Some(usage) = data.get("usage") {
            self.merge_usage(usage);
        }
        Vec::new()
    }

    /// Content-free facts about an interrupted stream: how long it ran, how long the
    /// upstream had been silent, and what had already been delivered. Without this the
    /// cause of a mid-stream break (idle gateway timeout, upstream error, reset)
    /// cannot be told apart afterwards.
    fn interruption_summary(
        &self,
        started: std::time::Instant,
        last_chunk_at: std::time::Instant,
    ) -> String {
        let open_blocks = self.blocks.values().filter(|block| !block.done).count();
        format!(
            "model={} elapsed={}s silent_for={}s completed_items={} open_blocks={} stop_reason={}",
            self.model,
            started.elapsed().as_secs(),
            last_chunk_at.elapsed().as_secs(),
            self.output_items.len(),
            open_blocks,
            self.stop_reason.as_deref().unwrap_or("none")
        )
    }

    /// Whether any partial output was produced (completed items, buffered text, or a
    /// started tool call). Used to distinguish a truncated-with-output stream (report
    /// incomplete) from one that produced nothing (report failed).
    fn has_substantive_output(&self) -> bool {
        !self.output_items.is_empty()
            || self.blocks.values().any(|b| {
                !b.accum.trim().is_empty()
                    || !b.call_id.trim().is_empty()
                    || !b.name.trim().is_empty()
            })
    }

    /// Content-free evidence of what the upstream actually cached for this response,
    /// including the 5m/1h split when the gateway passes it through. A request's
    /// `ttl` field alone does not prove a 1h write happened.
    fn log_cache_usage(&self) {
        let number = |value: Option<&Value>| value.and_then(Value::as_u64);
        let read = number(self.anthropic_usage.get("cache_read_input_tokens")).unwrap_or(0);
        let write = number(self.anthropic_usage.get("cache_creation_input_tokens")).unwrap_or(0);
        let detail = self
            .anthropic_usage
            .get("cache_creation")
            .and_then(Value::as_object);
        let split = |key: &str| {
            detail
                .and_then(|object| number(object.get(key)))
                .map_or_else(|| "n/a".to_string(), |value| value.to_string())
        };
        if read == 0 && write == 0 && detail.is_none() {
            return;
        }
        log::info!(
            "[CACHE_USAGE] model={} read={read} write={write} write_5m={} write_1h={} input={} output={}",
            self.model,
            split("ephemeral_5m_input_tokens"),
            split("ephemeral_1h_input_tokens"),
            number(self.anthropic_usage.get("input_tokens")).unwrap_or(0),
            number(self.anthropic_usage.get("output_tokens")).unwrap_or(0),
        );
    }

    /// A turn that hits `max_tokens` while still thinking produces only a reasoning
    /// item. Codex then ends the turn with no message and no error, so the user sees
    /// nothing and every "continue" burns the whole output budget again. Add a visible
    /// explanation so the cause is never silent. Not used for network truncation,
    /// compaction turns, or turns that already produced an answer or tool call.
    fn truncated_thinking_notice(&mut self) -> Vec<Bytes> {
        if self.stop_reason.as_deref() != Some("max_tokens")
            || self.stream_truncated
            || self.tool_context.is_compaction_request()
        {
            return Vec::new();
        }
        let has_answer = self.output_items.iter().any(|(_, item)| {
            match item.get("type").and_then(Value::as_str) {
                Some("reasoning") | None => false,
                Some("message") => {
                    item.get("content")
                        .and_then(Value::as_array)
                        .is_some_and(|parts| {
                            parts.iter().any(|part| {
                                part.get("text")
                                    .and_then(Value::as_str)
                                    .is_some_and(|text| !text.trim().is_empty())
                            })
                        })
                }
                Some(_) => true,
            }
        });
        if has_answer {
            return Vec::new();
        }
        let used = self
            .anthropic_usage
            .get("output_tokens")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        log::warn!(
            "[Codex] Output limit reached while thinking (output_tokens={used}); no answer produced"
        );
        let text = format!(
            "[CC Switch] 本轮输出已达到上限（{used} tokens），全部用于推理，模型还没有给出回答或工具调用。\
             请提高该供应商的 maxOutputTokens，或降低推理强度后再发送“继续”。"
        );
        let output_index = self.next_output_index();
        let item_id = response_message_item_id_indexed(&self.response_id, output_index);
        let mut events = vec![
            sse::message_item_added(output_index, &item_id),
            sse::message_content_part_added(output_index, &item_id),
            sse::output_text_delta(output_index, &item_id, &text),
        ];
        let (close, item) = sse::message_close(output_index, &item_id, &text);
        events.extend(close);
        self.output_items.push((output_index, item));
        events
    }

    fn finalize(&mut self) -> Vec<Bytes> {
        if self.completed {
            return Vec::new();
        }
        self.log_cache_usage();
        let mut events = self.ensure_response_started();

        // Close out any blocks that are still open
        let open: Vec<u64> = self
            .blocks
            .iter()
            .filter(|(_, b)| !b.done)
            .map(|(index, _)| *index)
            .collect();
        for index in open {
            events.extend(self.close_block(index));
        }
        events.extend(self.truncated_thinking_notice());

        if self.tool_context.is_compaction_request() {
            return self.finish_compaction(events);
        }

        let (status, incomplete_reason) =
            map_anthropic_stop_reason_to_status(self.stop_reason.as_deref());

        let mut output = self.output_items.clone();
        output.sort_by_key(|(output_index, _)| *output_index);
        let output: Vec<Value> = output.into_iter().map(|(_, item)| item).collect();

        let mut response = self.base_response(status, output);
        if let Some(reason) = incomplete_reason {
            response["incomplete_details"] = json!({ "reason": reason });
        }

        events.push(sse::response_completed(&response));
        self.completed = true;
        events
    }

    fn sorted_output_items(&self) -> Vec<Value> {
        let mut output = self.output_items.clone();
        output.sort_by_key(|(output_index, _)| *output_index);
        output.into_iter().map(|(_, item)| item).collect()
    }

    /// Codex 远程压缩回合：在 completed 之前交回唯一一个 compaction 条目（见
    /// `codex_compaction`）。截断、拒答等非正常结束或没有摘要正文时报可重试的错误，
    /// 不能让 Codex 装上半截或空的摘要。
    fn finish_compaction(&mut self, mut events: Vec<Bytes>) -> Vec<Bytes> {
        if let Some(reason) =
            codex_compaction::compaction_incomplete_reason(self.stop_reason.as_deref())
        {
            let mut response = self.base_response("incomplete", self.sorted_output_items());
            response["incomplete_details"] = json!({ "reason": reason });
            events.push(sse::response_incomplete(&response));
            self.completed = true;
            return events;
        }
        let summary = codex_compaction::summary_from_output_items(&self.sorted_output_items());
        if summary.is_empty() {
            events.extend(self.failed_event(
                "Upstream returned no summary text for the compaction turn".to_string(),
                Some("compaction_summary_empty".to_string()),
            ));
            return events;
        }
        let item = codex_compaction::compaction_output_item(&summary);
        let output_index = self.next_output_index();
        events.push(sse::output_item_done(output_index, &item));
        self.output_items.push((output_index, item));
        let response = self.base_response("completed", self.sorted_output_items());
        events.push(sse::response_completed(&response));
        self.completed = true;
        events
    }

    fn failed_event(&mut self, message: String, error_type: Option<String>) -> Option<Bytes> {
        if self.completed {
            return None;
        }
        self.completed = true;
        let mut error = json!({ "message": message });
        if let Some(error_type) = error_type.filter(|value| !value.is_empty()) {
            error["type"] = json!(error_type);
        }
        let mut output = self.output_items.clone();
        output.sort_by_key(|(output_index, _)| *output_index);
        let output: Vec<Value> = output.into_iter().map(|(_, item)| item).collect();
        let mut response = self.base_response("failed", output);
        response["error"] = error;
        Some(sse::response_failed(&response))
    }
}

fn extract_anthropic_sse_error(value: &Value) -> (String, Option<String>) {
    let error = value.get("error").unwrap_or(value);
    let message = error
        .as_str()
        .map(ToString::to_string)
        .or_else(|| {
            error
                .get("message")
                .and_then(|v| v.as_str())
                .map(ToString::to_string)
        })
        .unwrap_or_else(|| error.to_string());
    let error_type = error
        .get("type")
        .and_then(|v| v.as_str())
        .map(ToString::to_string);
    (message, error_type)
}

fn process_anthropic_sse_block(
    state: &mut AnthropicToResponsesState,
    block: &str,
) -> (Vec<Bytes>, bool) {
    if block.trim().is_empty() {
        return (Vec::new(), false);
    }
    let mut event_name: Option<String> = None;
    let mut data_parts: Vec<String> = Vec::new();
    for line in block.lines() {
        if let Some(event) = strip_sse_field(line, "event") {
            event_name = Some(event.trim().to_string());
        }
        if let Some(data) = strip_sse_field(line, "data") {
            data_parts.push(data.to_string());
        }
    }
    if data_parts.is_empty() {
        return (Vec::new(), false);
    }
    let Ok(data) = serde_json::from_str::<Value>(&data_parts.join("\n")) else {
        return (Vec::new(), false);
    };
    let msg_type = data
        .get("type")
        .and_then(Value::as_str)
        .map(str::to_string)
        .or(event_name)
        .unwrap_or_default();

    let events = match msg_type.as_str() {
        "message_start" => state.handle_message_start(&data),
        "content_block_start" => state.handle_content_block_start(&data),
        "content_block_delta" => state.handle_content_block_delta(&data),
        "content_block_stop" => state.handle_content_block_stop(&data),
        "message_delta" => state.handle_message_delta(&data),
        "message_stop" => state.finalize(),
        "error" => {
            let (message, error_type) = extract_anthropic_sse_error(&data);
            return (
                state
                    .failed_event(message, error_type)
                    .into_iter()
                    .collect(),
                true,
            );
        }
        _ => Vec::new(),
    };
    (events, false)
}

fn json_document_candidate(input: &str) -> Option<&str> {
    let trimmed = input.trim_start_matches(|ch: char| ch.is_whitespace() || ch == '\u{feff}');
    matches!(trimmed.as_bytes().first(), Some(b'{') | Some(b'[')).then_some(trimmed)
}

/// Convert a complete non-streaming Anthropic message (or error envelope) into
/// the same Responses SSE lifecycle emitted by the live stream converter. Some
/// compatible gateways ignore `stream:true` and return JSON with HTTP 200.
pub(crate) fn responses_sse_events_from_anthropic_message(
    body: &Value,
    tool_context: CodexToolContext,
) -> Vec<Bytes> {
    let mut state = AnthropicToResponsesState::with_tool_context(tool_context);

    // The whole conversion below assumes `body` is an Anthropic message object.
    // A misbehaving gateway can return a top-level JSON array (or scalar) with
    // HTTP 200 despite `stream:true`; index-assigning `message_start["content"]`
    // on such a non-object would panic. Bail out gracefully instead.
    if !body.is_object() {
        return state
            .failed_event(
                "upstream returned a non-object Anthropic message body".to_string(),
                Some("invalid_response".to_string()),
            )
            .into_iter()
            .collect();
    }

    if body.get("type").and_then(Value::as_str) == Some("error") || body.get("error").is_some() {
        let (message, error_type) = extract_anthropic_sse_error(body);
        return state
            .failed_event(message, error_type)
            .into_iter()
            .collect();
    }

    let mut message_start = body.clone();
    message_start["content"] = json!([]);
    let mut events = state.handle_message_start(&json!({
        "type": "message_start",
        "message": message_start
    }));

    if let Some(content) = body.get("content").and_then(Value::as_array) {
        for (index, block) in content.iter().enumerate() {
            let block_type = block.get("type").and_then(Value::as_str).unwrap_or("");
            let mut start_block = block.clone();
            match block_type {
                "text" => start_block["text"] = json!(""),
                "thinking" => start_block["thinking"] = json!(""),
                _ => {}
            }
            events.extend(state.handle_content_block_start(&json!({
                "type": "content_block_start",
                "index": index,
                "content_block": start_block
            })));

            match block_type {
                "text" => {
                    if let Some(text) = block.get("text").and_then(Value::as_str) {
                        events.extend(state.handle_content_block_delta(&json!({
                            "type": "content_block_delta",
                            "index": index,
                            "delta": { "type": "text_delta", "text": text }
                        })));
                    }
                }
                "thinking" => {
                    if let Some(thinking) = block.get("thinking").and_then(Value::as_str) {
                        events.extend(state.handle_content_block_delta(&json!({
                            "type": "content_block_delta",
                            "index": index,
                            "delta": { "type": "thinking_delta", "thinking": thinking }
                        })));
                    }
                }
                _ => {}
            }

            events.extend(state.handle_content_block_stop(&json!({
                "type": "content_block_stop",
                "index": index
            })));
        }
    }

    events.extend(state.handle_message_delta(&json!({
        "type": "message_delta",
        "delta": { "stop_reason": body.get("stop_reason").cloned().unwrap_or(Value::Null) }
    })));
    events.extend(state.finalize());
    events
}

pub(crate) fn create_responses_sse_stream_from_anthropic_with_context<
    E: std::error::Error + Send + 'static,
>(
    stream: impl Stream<Item = Result<Bytes, E>> + Send + 'static,
    tool_context: CodexToolContext,
) -> impl Stream<Item = Result<Bytes, std::io::Error>> + Send {
    async_stream::stream! {
        let mut sse = SseBuffer::new();
        let mut state = AnthropicToResponsesState::with_tool_context(tool_context);
        let mut stream_failed = false;
        let stream_started = std::time::Instant::now();
        let mut last_chunk_at = stream_started;

        tokio::pin!(stream);

        while let Some(chunk) = stream.next().await {
            match chunk {
                Ok(bytes) => {
                    last_chunk_at = std::time::Instant::now();
                    sse.push_bytes(&bytes);

                    // A few compatible gateways ignore stream:true and return one
                    // JSON document. Hold that body intact (including pretty-printed
                    // blank lines) until EOF instead of discarding it as SSE blocks.
                    if json_document_candidate(sse.pending()).is_none() {
                        while let Some(block) = sse.next_block() {
                            let (events, failed) = process_anthropic_sse_block(&mut state, block);
                            for event in events {
                                yield Ok(event);
                            }
                            if failed {
                                stream_failed = true;
                                break;
                            }
                        }
                    }

                    if stream_failed {
                        break;
                    }
                }
                Err(e) => {
                    log::warn!(
                        "[Codex] Upstream Anthropic stream failed: {} ({})",
                        e,
                        state.interruption_summary(stream_started, last_chunk_at)
                    );
                    if let Some(event) = state.failed_event(
                        format!("Stream error: {e}"),
                        Some("stream_error".to_string()),
                    ) {
                        yield Ok(event);
                    }
                    stream_failed = true;
                    break;
                }
            }
        }

        // Process a final event even when the upstream omitted the trailing blank
        // line. This is common with buffering reverse proxies and must not discard
        // the last delta or terminal message_stop.
        if !stream_failed && !sse.pending().trim().is_empty() {
            if !state.response_started {
                if let Some(candidate) = json_document_candidate(sse.pending()) {
                    if let Ok(body) = serde_json::from_str::<Value>(candidate) {
                        for event in responses_sse_events_from_anthropic_message(
                            &body,
                            state.tool_context.clone(),
                        ) {
                            yield Ok(event);
                        }
                        state.completed = true;
                    }
                }
            }
            if !state.completed {
                let (events, failed) = process_anthropic_sse_block(&mut state, sse.pending());
                for event in events {
                    yield Ok(event);
                }
                stream_failed = failed;
            }
        }

        if !stream_failed && !state.completed {
            if state.stop_reason.is_some() {
                // message_delta (stop_reason + final usage) arrived but the stream ended
                // before message_stop; the turn is semantically complete, finalize normally.
                for event in state.finalize() {
                    yield Ok(event);
                }
            } else if state.has_substantive_output() {
                log::warn!(
                    "[Codex] Upstream Anthropic stream ended without message_stop ({})",
                    state.interruption_summary(stream_started, last_chunk_at)
                );
                // Upstream truncated mid-stream (e.g. a proxy closed the connection without
                // an I/O error) after emitting partial output. Report it as incomplete so
                // Codex does not accept the truncated output as a normal completion.
                state.stop_reason = Some("max_tokens".to_string());
                state.stream_truncated = true;
                for event in state.finalize() {
                    yield Ok(event);
                }
            } else {
                // Stream ended before any terminal signal or output: surface a failure.
                log::warn!(
                    "[Codex] Upstream Anthropic stream ended before any output ({})",
                    state.interruption_summary(stream_started, last_chunk_at)
                );
                if let Some(event) = state.failed_event(
                    "Upstream Anthropic stream ended before message_stop".to_string(),
                    Some("stream_truncated".to_string()),
                ) {
                    yield Ok(event);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::stream;

    async fn run(input: &str) -> String {
        let upstream = stream::iter(vec![Ok::<_, std::io::Error>(Bytes::from(
            input.as_bytes().to_vec(),
        ))]);
        let converted = create_responses_sse_stream_from_anthropic_with_context(
            upstream,
            CodexToolContext::default(),
        );
        let chunks: Vec<_> = converted.collect().await;
        chunks
            .into_iter()
            .map(|c| String::from_utf8_lossy(c.unwrap().as_ref()).to_string())
            .collect::<String>()
    }

    async fn run_with_context(input: &str, context: CodexToolContext) -> String {
        let upstream = stream::iter(vec![Ok::<_, std::io::Error>(Bytes::from(
            input.as_bytes().to_vec(),
        ))]);
        create_responses_sse_stream_from_anthropic_with_context(upstream, context)
            .collect::<Vec<_>>()
            .await
            .into_iter()
            .map(|chunk| String::from_utf8_lossy(chunk.unwrap().as_ref()).to_string())
            .collect()
    }

    fn union_tool_context() -> CodexToolContext {
        super::super::transform_codex_chat::build_codex_tool_context_from_request(&json!({
            "tools": [{
                "type": "namespace", "name": "fixture",
                "tools": [{
                    "type": "function", "name": "union",
                    "parameters": {
                        "anyOf": [
                            { "type": "object", "required": ["mode"] },
                            { "type": "object", "required": ["name"] }
                        ]
                    }
                }]
            }]
        }))
    }

    fn parsed_fixture_events(stream: &str) -> Vec<Value> {
        stream
            .lines()
            .filter_map(|line| line.strip_prefix("data: "))
            .filter_map(|line| serde_json::from_str(line).ok())
            .collect()
    }

    #[tokio::test]
    async fn wrapped_arguments_are_unwrapped_after_all_stream_fragments() {
        let upstream = [
            json!({"type":"message_start","message":{"id":"msg_union"}}),
            json!({"type":"content_block_start","index":0,"content_block":{
                "type":"tool_use","id":"call_union","name":"fixture__union","input":{}
            }}),
            json!({"type":"content_block_delta","index":0,"delta":{
                "type":"input_json_delta","partial_json":"{\"_ccs_in"
            }}),
            json!({"type":"content_block_delta","index":0,"delta":{
                "type":"input_json_delta","partial_json":"put\":{\"mode\":\"read\"}}"
            }}),
            json!({"type":"content_block_stop","index":0}),
            json!({"type":"message_delta","delta":{"stop_reason":"tool_use"}}),
            json!({"type":"message_stop"}),
        ]
        .into_iter()
        .map(|event| format!("data: {event}\n\n"))
        .collect::<String>();
        let result = run_with_context(&upstream, union_tool_context()).await;
        assert!(!result.contains("_ccs_input"));
        let events = parsed_fixture_events(&result);
        let deltas = events
            .iter()
            .filter(|event| event["type"] == "response.function_call_arguments.delta")
            .filter_map(|event| event["delta"].as_str())
            .collect::<String>();
        assert_eq!(
            serde_json::from_str::<Value>(&deltas).unwrap(),
            json!({"mode":"read"})
        );
        let done = events
            .iter()
            .find(|event| event["type"] == "response.function_call_arguments.done")
            .unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(done["arguments"].as_str().unwrap()).unwrap(),
            json!({"mode":"read"})
        );
        let completed = events
            .iter()
            .find(|event| event["type"] == "response.completed")
            .unwrap();
        let call = &completed["response"]["output"][0];
        assert_eq!(call["name"], "union");
        assert_eq!(call["namespace"], "fixture");
    }

    #[tokio::test]
    async fn wrapped_arguments_in_start_only_and_json_responses_are_unwrapped() {
        let message = json!({
            "id":"msg_union","type":"message","model":"claude-opus-5-5",
            "role":"assistant","stop_reason":"tool_use",
            "content":[{
                "type":"tool_use","id":"call_union","name":"fixture__union",
                "input":{"_ccs_input":{"name":"test"}}
            }]
        });
        for upstream in [
            message.to_string(),
            [
                json!({"type":"message_start","message":{"id":"msg_union"}}),
                json!({"type":"content_block_start","index":0,"content_block":message["content"][0]}),
                json!({"type":"content_block_stop","index":0}),
                json!({"type":"message_delta","delta":{"stop_reason":"tool_use"}}),
                json!({"type":"message_stop"})
            ].into_iter().map(|event| format!("data: {event}\n\n")).collect::<String>()
        ] {
            let result = run_with_context(&upstream, union_tool_context()).await;
            assert!(!result.contains("_ccs_input"));
            let events = parsed_fixture_events(&result);
            let completed = events.iter().find(|event|
                event["type"] == "response.completed").unwrap();
            let call = &completed["response"]["output"][0];
            assert_eq!(serde_json::from_str::<Value>(call["arguments"].as_str().unwrap()).unwrap(),
                       json!({"name":"test"}));
        }
    }

    #[tokio::test]
    async fn malformed_wrapped_stream_fails_without_publishing_tool_arguments() {
        let upstream = json!({
            "id":"msg_invalid","type":"message","model":"claude-opus-5-5",
            "role":"assistant","stop_reason":"tool_use",
            "content":[{
                "type":"tool_use","id":"call_union","name":"fixture__union",
                "input":{"wrong":"shape"}
            }]
        })
        .to_string();
        let result = run_with_context(&upstream, union_tool_context()).await;
        assert!(result.contains("event: response.failed"));
        assert!(!result.contains("event: response.completed"));
        assert!(!result.contains("response.function_call_arguments.done"));
    }

    fn render_message_events(body: &Value) -> String {
        responses_sse_events_from_anthropic_message(body, CodexToolContext::default())
            .into_iter()
            .map(|chunk| String::from_utf8_lossy(&chunk).to_string())
            .collect()
    }

    #[test]
    fn test_json_error_envelope_preserves_upstream_error() {
        let merged = render_message_events(&json!({
            "type": "error",
            "error": { "type": "authentication_error", "message": "bad key" }
        }));
        assert!(merged.contains("event: response.failed"));
        assert!(merged.contains("authentication_error"));
        assert!(merged.contains("bad key"));
        assert!(!merged.contains("stream_truncated"));
    }

    #[test]
    fn test_json_non_object_body_returns_failed_event_not_panic() {
        // A gateway that ignores `stream:true` and returns a top-level JSON array
        // would have panicked on `message_start["content"] = …` before the guard.
        let merged = render_message_events(&json!([1, 2, 3]));
        assert!(merged.contains("event: response.failed"));
        assert!(merged.contains("invalid_response"));
    }

    #[test]
    fn test_json_message_becomes_complete_responses_stream() {
        let merged = render_message_events(&json!({
            "id": "msg_json",
            "type": "message",
            "role": "assistant",
            "model": "claude",
            "content": [{ "type": "text", "text": "Hello" }],
            "stop_reason": "end_turn",
            "usage": { "input_tokens": 4, "output_tokens": 2 }
        }));
        assert!(merged.contains("event: response.created"));
        assert!(merged.contains("event: response.output_text.delta"));
        assert!(merged.contains("\"delta\":\"Hello\""));
        assert!(merged.contains("event: response.completed"));
        assert!(merged.contains("\"status\":\"completed\""));
        assert!(!merged.contains("event: response.failed"));
    }

    #[tokio::test]
    async fn test_raw_json_error_body_is_not_reported_as_truncated_sse() {
        let merged = run(concat!(
            "{\n",
            "  \"type\": \"error\",\n\n",
            "  \"error\": {\"type\":\"overloaded_error\",\"message\":\"busy\"}\n",
            "}"
        ))
        .await;
        assert!(merged.contains("event: response.failed"));
        assert!(merged.contains("overloaded_error"));
        assert!(merged.contains("busy"));
        assert!(!merged.contains("stream_truncated"));
    }

    #[tokio::test]
    async fn test_raw_json_message_body_becomes_responses_stream() {
        let merged = run(
            r#"{"id":"msg_json","type":"message","role":"assistant","model":"claude","content":[{"type":"text","text":"Hello"}],"stop_reason":"end_turn","usage":{"input_tokens":4,"output_tokens":2}}"#,
        )
        .await;
        assert!(merged.contains("event: response.output_text.delta"));
        assert!(merged.contains("\"delta\":\"Hello\""));
        assert!(merged.contains("event: response.completed"));
        assert!(!merged.contains("stream_truncated"));
    }

    #[tokio::test]
    async fn test_text_stream() {
        let input = concat!(
            "event: message_start\n",
            "data: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_1\",\"model\":\"claude\",\"usage\":{\"input_tokens\":12,\"output_tokens\":0}}}\n\n",
            "event: content_block_start\n",
            "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
            "event: content_block_delta\n",
            "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"Hello\"}}\n\n",
            "event: content_block_stop\n",
            "data: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
            "event: message_delta\n",
            "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":3}}\n\n",
            "event: message_stop\n",
            "data: {\"type\":\"message_stop\"}\n\n"
        );
        let merged = run(input).await;
        assert!(merged.contains("event: response.created"));
        assert!(merged.contains("\"id\":\"resp_msg_1\""));
        assert!(merged.contains("\"model\":\"claude\""));
        assert!(merged.contains("event: response.output_text.delta"));
        assert!(merged.contains("\"delta\":\"Hello\""));
        assert!(merged.contains("event: response.completed"));
        assert!(merged.contains("\"status\":\"completed\""));
        assert!(merged.contains("\"input_tokens\":12"));
        assert!(merged.contains("\"output_tokens\":3"));
    }

    #[tokio::test]
    async fn test_truncated_stream_with_output_reports_incomplete() {
        // Upstream closes after partial text but before message_delta/message_stop.
        // The partial output must be reported as incomplete, not a normal completion.
        let input = concat!(
            "event: message_start\n",
            "data: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_t1\",\"model\":\"claude\",\"usage\":{\"input_tokens\":4}}}\n\n",
            "event: content_block_start\n",
            "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
            "event: content_block_delta\n",
            "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"partial\"}}\n\n"
        );
        let merged = run(input).await;
        assert!(merged.contains("\"delta\":\"partial\""));
        assert!(merged.contains("event: response.completed"));
        // The top-level response is incomplete (message output items keep their own
        // "completed" status, but the response status must not be "completed").
        assert!(merged.contains("\"status\":\"incomplete\""));
        assert!(merged.contains("\"reason\":\"max_output_tokens\""));
    }

    /// The items Codex would record from this stream (`output_item.done` payloads),
    /// exactly as the converter emitted them.
    fn recorded_items(merged: &str) -> Vec<Value> {
        merged
            .lines()
            .filter_map(|line| line.strip_prefix("data: "))
            .filter_map(|data| serde_json::from_str::<Value>(data).ok())
            .filter(|event| event["type"] == "response.output_item.done")
            .map(|event| event["item"].clone())
            .collect()
    }

    fn replay_request(model: &str, recorded: Vec<Value>) -> Value {
        let mut input = vec![json!({ "role": "user", "content": "do the task" })];
        input.extend(recorded);
        super::super::transform_codex_anthropic::responses_request_to_anthropic(
            json!({ "model": model, "input": input }),
            4096,
        )
        .unwrap()
    }

    const THINKING_THEN_CUT: &str = concat!(
        "event: message_start\n",
        "data: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_c1\",\"model\":\"claude\",\"usage\":{\"input_tokens\":4}}}\n\n",
        "event: content_block_start\n",
        "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"thinking\",\"thinking\":\"\"}}\n\n",
        "event: content_block_delta\n",
        "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"thinking_delta\",\"thinking\":\"let me think\"}}\n\n",
        "event: content_block_delta\n",
        "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"signature_delta\",\"signature\":\"sig_real\"}}\n\n",
        "event: content_block_stop\n",
        "data: {\"type\":\"content_block_stop\",\"index\":0}\n\n"
    );

    #[tokio::test]
    async fn retry_after_a_stream_cut_following_thinking_replays_a_valid_request() {
        // Same shape as the 11-29 failure: the thinking block finished, nothing else
        // arrived. Codex keeps the reasoning item and retries with it as the last entry.
        let merged = run(THINKING_THEN_CUT).await;
        let items = recorded_items(&merged);
        assert_eq!(items.len(), 1, "{merged}");
        assert_eq!(items[0]["type"], "reasoning");
        assert!(items[0]["encrypted_content"].as_str().is_some_and(|s| !s.is_empty()));
        for model in ["claude-opus-5-5", "claude-sonnet-4-5"] {
            let request = replay_request(model, items.clone());
            let messages = request["messages"].as_array().unwrap();
            assert_eq!(messages.len(), 1, "{model}: {messages:?}");
            assert_eq!(messages[0]["role"], "user", "{model}");
        }
    }

    #[tokio::test]
    async fn retry_after_a_stream_cut_following_a_complete_paragraph_replays_a_valid_request() {
        // A full paragraph arrived (as it does before a tool call), then the stream
        // broke. The replay must not end with that paragraph on models without prefill.
        let input = format!(
            "{THINKING_THEN_CUT}{}",
            concat!(
                "event: content_block_start\n",
                "data: {\"type\":\"content_block_start\",\"index\":1,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
                "event: content_block_delta\n",
                "data: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"text_delta\",\"text\":\"I will now run the tests.\"}}\n\n",
                "event: content_block_stop\n",
                "data: {\"type\":\"content_block_stop\",\"index\":1}\n\n"
            )
        );
        let merged = run(&input).await;
        let items = recorded_items(&merged);
        let kinds: Vec<&str> = items.iter().filter_map(|i| i["type"].as_str()).collect();
        assert_eq!(kinds, ["reasoning", "message"], "{merged}");
        let strict = replay_request("claude-opus-5-5", items.clone());
        let messages = strict["messages"].as_array().unwrap();
        assert_eq!(messages.len(), 1, "{messages:?}");
        assert_eq!(messages[0]["role"], "user");
        // A model that still accepts prefill keeps the paragraph (and its thinking).
        let legacy = replay_request("claude-sonnet-4-5", items);
        let messages = legacy["messages"].as_array().unwrap();
        assert_eq!(messages.last().unwrap()["role"], "assistant");
        assert_eq!(messages.last().unwrap()["content"][1]["text"], "I will now run the tests.");
    }

    #[tokio::test]
    async fn test_truncated_tool_call_is_not_marked_completed() {
        let input = concat!(
            "event: message_start\n",
            "data: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_tool_truncated\",\"model\":\"claude\"}}\n\n",
            "event: content_block_start\n",
            "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"tool_use\",\"id\":\"toolu_1\",\"name\":\"exec\"}}\n\n",
            "event: content_block_delta\n",
            "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"cmd\\\":\"}}\n\n"
        );

        let merged = run(input).await;
        assert!(merged.contains("\"status\":\"incomplete\""));
        assert!(!merged.contains("event: response.function_call_arguments.done"));
        assert!(merged.contains("\"reason\":\"max_output_tokens\""));
    }

    #[tokio::test]
    async fn test_truncated_stream_without_output_reports_failed() {
        // Upstream closes before producing any output or terminal signal: report failed.
        let input = concat!(
            "event: message_start\n",
            "data: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_t2\",\"model\":\"claude\"}}\n\n"
        );
        let merged = run(input).await;
        assert!(merged.contains("event: response.failed"));
        assert!(merged.contains("stream_truncated"));
        assert!(!merged.contains("event: response.completed"));
    }

    #[tokio::test]
    async fn test_stop_reason_without_message_stop_completes() {
        // message_delta carried the stop_reason and final usage, but the stream ended
        // before message_stop; the turn is complete and should finalize normally.
        let input = concat!(
            "event: message_start\n",
            "data: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_t3\",\"model\":\"claude\",\"usage\":{\"input_tokens\":4}}}\n\n",
            "event: content_block_start\n",
            "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
            "event: content_block_delta\n",
            "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"done\"}}\n\n",
            "event: content_block_stop\n",
            "data: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
            "event: message_delta\n",
            "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":2}}\n\n"
        );
        let merged = run(input).await;
        assert!(merged.contains("event: response.completed"));
        assert!(merged.contains("\"status\":\"completed\""));
        assert!(!merged.contains("event: response.failed"));
    }

    #[tokio::test]
    async fn test_tool_use_stream() {
        let input = concat!(
            "event: message_start\n",
            "data: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_2\",\"model\":\"claude\",\"usage\":{\"input_tokens\":5}}}\n\n",
            "event: content_block_start\n",
            "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"tool_use\",\"id\":\"toolu_1\",\"name\":\"get_weather\"}}\n\n",
            "event: content_block_delta\n",
            "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"city\\\":\\\"Tokyo\\\"}\"}}\n\n",
            "event: content_block_stop\n",
            "data: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
            "event: message_delta\n",
            "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"tool_use\"},\"usage\":{\"output_tokens\":7}}\n\n",
            "event: message_stop\n",
            "data: {\"type\":\"message_stop\"}\n\n"
        );
        let merged = run(input).await;
        assert!(merged.contains("\"type\":\"function_call\""));
        assert!(merged.contains("\"call_id\":\"toolu_1\""));
        assert!(merged.contains("\"name\":\"get_weather\""));
        assert!(merged.contains("event: response.function_call_arguments.delta"));
        assert!(merged.contains("event: response.function_call_arguments.done"));
        assert!(merged.contains("\"status\":\"completed\""));
    }

    #[tokio::test]
    async fn test_tool_use_input_only_in_start_event() {
        // Some gateways carry the full tool input on content_block_start and emit no
        // input_json_delta. The arguments must still be populated (previously empty) —
        // matching the non-streaming aggregator's behavior.
        let input = concat!(
            "event: message_start\n",
            "data: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_si\",\"model\":\"claude\",\"usage\":{\"input_tokens\":5}}}\n\n",
            "event: content_block_start\n",
            "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"tool_use\",\"id\":\"toolu_i\",\"name\":\"get_weather\",\"input\":{\"city\":\"Tokyo\"}}}\n\n",
            "event: content_block_stop\n",
            "data: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
            "event: message_delta\n",
            "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"tool_use\"},\"usage\":{\"output_tokens\":3}}\n\n",
            "event: message_stop\n",
            "data: {\"type\":\"message_stop\"}\n\n"
        );
        let merged = run(input).await;
        assert!(merged.contains("\"name\":\"get_weather\""));
        assert!(merged.contains("event: response.function_call_arguments.done"));
        // The tool arguments came from the start event, not from any delta.
        assert!(merged.contains("Tokyo"));
        assert!(merged.contains("\"status\":\"completed\""));
    }

    #[tokio::test]
    async fn test_thinking_stream() {
        let input = concat!(
            "event: message_start\n",
            "data: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_3\",\"model\":\"claude\"}}\n\n",
            "event: content_block_start\n",
            "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"thinking\"}}\n\n",
            "event: content_block_delta\n",
            "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"thinking_delta\",\"thinking\":\"hmm\"}}\n\n",
            "event: content_block_delta\n",
            "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"signature_delta\",\"signature\":\"sig\"}}\n\n",
            "event: content_block_stop\n",
            "data: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
            "event: message_delta\n",
            "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"}}\n\n",
            "event: message_stop\n",
            "data: {\"type\":\"message_stop\"}\n\n"
        );
        let merged = run(input).await;
        assert!(merged.contains("\"type\":\"reasoning\""));
        assert!(merged.contains("event: response.reasoning_summary_text.delta"));
        assert!(merged.contains("\"delta\":\"hmm\""));
        assert!(merged.contains(ANTHROPIC_THINKING_ENCRYPTED_PREFIX));
    }

    #[tokio::test]
    async fn test_thinking_signature_is_preserved() {
        let input = concat!(
            "event: message_start\n",
            "data: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_sig\",\"model\":\"claude\"}}\n\n",
            "event: content_block_start\n",
            "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"thinking\",\"thinking\":\"\"}}\n\n",
            "event: content_block_delta\n",
            "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"thinking_delta\",\"thinking\":\"hmm\"}}\n\n",
            "event: content_block_delta\n",
            "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"signature_delta\",\"signature\":\"sig_abc\"}}\n\n",
            "event: content_block_stop\n",
            "data: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
            "event: message_stop\n",
            "data: {\"type\":\"message_stop\"}\n\n"
        );
        let merged = run(input).await;
        let encoded_start = merged.find(ANTHROPIC_THINKING_ENCRYPTED_PREFIX).unwrap();
        let encoded = merged[encoded_start..].split('"').next().unwrap();
        let block = decode_anthropic_thinking_block(encoded).unwrap();
        assert_eq!(block["signature"], "sig_abc");
        assert_eq!(block["thinking"], "hmm");
    }

    #[tokio::test]
    async fn test_max_tokens_incomplete() {
        let input = concat!(
            "event: message_start\n",
            "data: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_4\",\"model\":\"claude\"}}\n\n",
            "event: content_block_start\n",
            "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
            "event: content_block_delta\n",
            "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"partial\"}}\n\n",
            "event: content_block_stop\n",
            "data: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
            "event: message_delta\n",
            "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"max_tokens\"}}\n\n",
            "event: message_stop\n",
            "data: {\"type\":\"message_stop\"}\n\n"
        );
        let merged = run(input).await;
        assert!(merged.contains("\"status\":\"incomplete\""));
        assert!(merged.contains("\"reason\":\"max_output_tokens\""));
    }

    #[tokio::test]
    async fn test_thinking_only_max_tokens_adds_visible_notice() {
        let thinking = concat!(
            "event: message_start\n",
            "data: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_tk\",\"model\":\"claude\"}}\n\n",
            "event: content_block_start\n",
            "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"thinking\",\"thinking\":\"\"}}\n\n",
            "event: content_block_delta\n",
            "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"thinking_delta\",\"thinking\":\"hmm\"}}\n\n",
            "event: content_block_delta\n",
            "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"signature_delta\",\"signature\":\"sig\"}}\n\n",
            "event: content_block_stop\n",
            "data: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
            "event: message_delta\n",
            "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"max_tokens\"},\"usage\":{\"output_tokens\":16384}}\n\n",
            "event: message_stop\n",
            "data: {\"type\":\"message_stop\"}\n\n"
        );
        let merged = run(thinking).await;
        assert!(merged.contains("\"type\":\"reasoning\""));
        assert!(merged.contains("[CC Switch] 本轮输出已达到上限（16384 tokens）"));
        assert!(merged.contains("\"status\":\"incomplete\""));
        assert!(merged.contains("\"reason\":\"max_output_tokens\""));

        // A truncated answer, a tool call, or a normal end must not get the notice.
        let answer = thinking.replace(
            "event: message_delta",
            concat!(
                "event: content_block_start\n",
                "data: {\"type\":\"content_block_start\",\"index\":1,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
                "event: content_block_delta\n",
                "data: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"text_delta\",\"text\":\"real answer\"}}\n\n",
                "event: content_block_stop\n",
                "data: {\"type\":\"content_block_stop\",\"index\":1}\n\n",
                "event: message_delta"
            ),
        );
        let merged = run(&answer).await;
        assert!(merged.contains("real answer"));
        assert!(!merged.contains("[CC Switch]"));
        let normal = thinking.replace("max_tokens", "end_turn");
        assert!(!run(&normal).await.contains("[CC Switch]"));
    }

    #[tokio::test]
    async fn test_read_tool_drops_empty_pages() {
        let input = concat!(
            "event: message_start\n",
            "data: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_5\",\"model\":\"claude\"}}\n\n",
            "event: content_block_start\n",
            "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"tool_use\",\"id\":\"toolu_r\",\"name\":\"Read\"}}\n\n",
            "event: content_block_delta\n",
            "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"file_path\\\":\\\"/tmp/x\\\",\\\"pages\\\":\\\"\\\"}\"}}\n\n",
            "event: content_block_stop\n",
            "data: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
            "event: message_delta\n",
            "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"tool_use\"}}\n\n",
            "event: message_stop\n",
            "data: {\"type\":\"message_stop\"}\n\n"
        );
        let merged = run(input).await;
        assert!(merged.contains("/tmp/x"));
        assert!(!merged.contains("pages"));
    }

    #[tokio::test]
    async fn test_empty_read_input_finishes_as_empty_object() {
        let input = concat!(
            "event: message_start\n",
            "data: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_read\",\"model\":\"claude\"}}\n\n",
            "event: content_block_start\n",
            "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"tool_use\",\"id\":\"call_r\",\"name\":\"Read\",\"input\":{}}}\n\n",
            "event: content_block_stop\n",
            "data: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
            "event: message_stop\n",
            "data: {\"type\":\"message_stop\"}\n\n"
        );
        let merged = run(input).await;
        assert!(merged.contains("\"arguments\":\"{}\""));
    }

    #[tokio::test]
    async fn test_namespace_tool_stream_restores_namespace() {
        let context = super::super::transform_codex_chat::build_codex_tool_context_from_request(
            &json!({
                "tools": [{
                    "type": "namespace",
                    "name": "mcp_files",
                    "tools": [{"type": "function", "name": "read", "parameters": {"type": "object"}}]
                }]
            }),
        );
        let input = concat!(
            "event: message_start\n",
            "data: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_ns\",\"model\":\"claude\"}}\n\n",
            "event: content_block_start\n",
            "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"tool_use\",\"id\":\"call_1\",\"name\":\"mcp_files__read\",\"input\":{}}}\n\n",
            "event: content_block_stop\n",
            "data: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
            "event: message_stop\n",
            "data: {\"type\":\"message_stop\"}\n\n"
        );
        let merged = run_with_context(input, context).await;
        assert!(merged.contains("\"namespace\":\"mcp_files\""));
        assert!(merged.contains("\"name\":\"read\""));
    }

    #[tokio::test]
    async fn test_final_event_without_blank_line_is_processed() {
        let input = concat!(
            "event: message_start\n",
            "data: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_tail\"}}\n\n",
            "event: content_block_start\n",
            "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
            "event: content_block_delta\n",
            "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"tail\"}}"
        );
        let merged = run(input).await;
        assert!(merged.contains("\"delta\":\"tail\""));
        assert!(merged.contains("\"status\":\"incomplete\""));
    }

    #[tokio::test]
    async fn test_error_after_message_stop_does_not_emit_second_terminal_event() {
        let input = concat!(
            "event: message_start\n",
            "data: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_terminal\"}}\n\n",
            "event: message_stop\n",
            "data: {\"type\":\"message_stop\"}\n\n",
            "event: error\n",
            "data: {\"type\":\"error\",\"error\":{\"message\":\"late\"}}\n\n"
        );
        let merged = run(input).await;
        assert_eq!(merged.matches("event: response.completed").count(), 1);
        assert_eq!(merged.matches("event: response.failed").count(), 0);
    }

    #[tokio::test]
    async fn test_error_event_becomes_failed() {
        let input = concat!(
            "event: message_start\n",
            "data: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_6\",\"model\":\"claude\"}}\n\n",
            "event: error\n",
            "data: {\"type\":\"error\",\"error\":{\"type\":\"overloaded_error\",\"message\":\"boom\"}}\n\n"
        );
        let merged = run(input).await;
        assert!(merged.contains("event: response.failed"));
        assert!(merged.contains("boom"));
    }

    fn compaction_context() -> CodexToolContext {
        super::super::transform_codex_chat::build_codex_tool_context_from_request(&json!({
            "input": [{ "type": "compaction_trigger" }]
        }))
    }

    #[tokio::test]
    async fn test_compaction_turn_emits_single_compaction_item() {
        let input = concat!(
            "event: message_start\n",
            "data: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_c\",\"model\":\"claude\",\"usage\":{\"input_tokens\":9}}}\n\n",
            "event: content_block_start\n",
            "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
            "event: content_block_delta\n",
            "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"Summary body\"}}\n\n",
            "event: content_block_stop\n",
            "data: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
            "event: message_delta\n",
            "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":3}}\n\n",
            "event: message_stop\n",
            "data: {\"type\":\"message_stop\"}\n\n"
        );
        let merged = run_with_context(input, compaction_context()).await;
        assert_eq!(merged.matches("\"type\":\"compaction\"").count(), 2);
        let item_pos = merged.find("\"type\":\"compaction\"").unwrap();
        let completed_pos = merged.find("event: response.completed").unwrap();
        assert!(item_pos < completed_pos);
        let encoded = super::super::codex_compaction::encode_compaction_summary("Summary body");
        assert!(merged.contains(&encoded[..encoded.len().min(40)]));
    }

    #[tokio::test]
    async fn test_truncated_compaction_turn_reports_incomplete() {
        // 截断、拒答、半路要调工具：都不是写完的摘要，不能交回压缩条目。
        for (stop_reason, expected) in [
            ("max_tokens", "max_output_tokens"),
            ("refusal", "content_filter"),
            ("tool_use", "tool_use"),
        ] {
            let input = format!(
                concat!(
                    "event: message_start\n",
                    "data: {{\"type\":\"message_start\",\"message\":{{\"id\":\"msg_c\",\"model\":\"claude\"}}}}\n\n",
                    "event: content_block_start\n",
                    "data: {{\"type\":\"content_block_start\",\"index\":0,\"content_block\":{{\"type\":\"text\",\"text\":\"\"}}}}\n\n",
                    "event: content_block_delta\n",
                    "data: {{\"type\":\"content_block_delta\",\"index\":0,\"delta\":{{\"type\":\"text_delta\",\"text\":\"half\"}}}}\n\n",
                    "event: message_delta\n",
                    "data: {{\"type\":\"message_delta\",\"delta\":{{\"stop_reason\":\"{}\"}}}}\n\n"
                ),
                stop_reason
            );
            let merged = run_with_context(&input, compaction_context()).await;
            assert!(
                merged.contains("event: response.incomplete"),
                "{stop_reason}"
            );
            assert!(
                merged.contains(&format!("\"reason\":\"{expected}\"")),
                "{stop_reason}"
            );
            assert!(
                !merged.contains("event: response.completed"),
                "{stop_reason}"
            );
            assert!(!merged.contains("\"type\":\"compaction\""), "{stop_reason}");
        }
    }
}
