use std::collections::{BTreeMap, HashMap};

use serde_json::{json, Value};

use crate::adapters::{
    carve_text_with_skills, detect_agent, extract_project_cwd, human_session_name, json_f64,
    json_u64, parse_sse_events, resolve_session_id, store_block, ParsedTurn, PriorHistoryLookup,
    ProviderKind, RawCapture, WrapHint,
};
use crate::events::{content_hash, Bucket, RawEvent, Section, Usage, Zone};
use crate::redact::Redactor;
use crate::tokenizer::TokenCounter;

fn openai_window(model: &str) -> u64 {
    let m = model.to_ascii_lowercase();
    if m.contains("gpt-5.5")
        || m.contains("gpt-5.4")
        || m.contains("gpt-4.1")
        || m.contains("codex")
    {
        1_000_000
    } else if m.contains("gpt-5") {
        272_000
    } else if m.contains("o3") || m.contains("o4") || m.contains("o1") {
        200_000
    } else {
        128_000
    }
}

fn parse_openai_usage(u: &Value) -> Usage {
    let prompt = json_u64(u.get("input_tokens").or_else(|| u.get("prompt_tokens")));
    let cached = json_u64(
        u.get("cached_tokens")
            .or_else(|| u.pointer("/input_tokens_details/cached_tokens"))
            .or_else(|| u.pointer("/prompt_tokens_details/cached_tokens")),
    );
    let output = json_u64(
        u.get("output_tokens")
            .or_else(|| u.get("completion_tokens")),
    );
    let reasoning = json_u64(
        u.pointer("/output_tokens_details/reasoning_tokens")
            .or_else(|| u.pointer("/completion_tokens_details/reasoning_tokens")),
    );
    let wire_cost_usd = json_f64(u.get("cost"));
    Usage {
        fresh: prompt.saturating_sub(cached),
        cached,
        rewrote: 0,
        rewrote_1h: 0,
        write_1h: false,
        output,
        output_reasoning: reasoning,
        wire_cost_usd,
    }
}

/// Parses OpenAI-compatible HTTP `/v1/chat/completions` (JSON or SSE).
pub fn parse_chat(
    capture: &RawCapture,
    wrap_hint: Option<&WrapHint>,
    redactor: &Redactor,
    tokenizer: &TokenCounter,
) -> Option<ParsedTurn> {
    let raw_req: Value = serde_json::from_slice(&capture.request_body).ok()?;
    if !raw_req.is_object() {
        return None;
    }
    let req = redactor.redact_json(&raw_req);

    let is_sse = capture
        .response_content_type
        .to_ascii_lowercase()
        .contains("text/event-stream");

    let (resp_model, resp_id, out_text, out_reasoning, out_tool_calls, wire_usage) = if is_sse {
        let chunks = parse_sse_events(&capture.response_body);
        reconstruct_chat_sse(&chunks, redactor)
    } else {
        let raw_resp: Value = serde_json::from_slice(&capture.response_body).ok()?;
        let resp = redactor.redact_json(&raw_resp);
        let msg = resp.pointer("/choices/0/message");
        let text = msg
            .and_then(|m| m.get("content"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let reasoning = msg
            .and_then(|m| m.get("reasoning_content").or_else(|| m.get("reasoning")))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let tcs = msg
            .and_then(|m| m.get("tool_calls"))
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let m = resp
            .get("model")
            .and_then(Value::as_str)
            .map(str::to_string);
        let id = resp.get("id").and_then(Value::as_str).map(str::to_string);
        let u = resp.get("usage").cloned();
        (m, id, text, reasoning, tcs, u)
    };

    let model = resp_model
        .or_else(|| req.get("model").and_then(Value::as_str).map(str::to_string))
        .unwrap_or_default();
    let window_size = openai_window(&model);
    let session_id = resolve_session_id(
        &capture.request_headers,
        Some(&req),
        None,
        wrap_hint,
        capture.connection_id.as_deref(),
    );
    let agent = detect_agent(
        &capture.request_headers,
        &capture.host,
        &capture.path,
        ProviderKind::OpenAiChat,
        wrap_hint,
    );

    let req_dump = serde_json::to_string(&req).unwrap_or_default();
    let project = extract_project_cwd(&req_dump, wrap_hint);

    let mut blocks = Vec::new();
    let mut events = Vec::new();
    let mut system_parts = Vec::new();
    let mut msg_hashes = Vec::new();
    let mut user_texts = Vec::new();

    // Tools schemas
    let tools_arr = req
        .get("tools")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let tools_hash = content_hash(&serde_json::to_string(&tools_arr).unwrap_or_default());
    let mut tool_names = Vec::with_capacity(tools_arr.len());
    for t in &tools_arr {
        if !t.is_object() {
            continue;
        }
        let name = t
            .pointer("/function/name")
            .and_then(Value::as_str)
            .or_else(|| t.get("name").and_then(Value::as_str))
            .unwrap_or("unknown")
            .to_string();
        tool_names.push(name.clone());
        let txt = serde_json::to_string(t).unwrap_or_default();
        let tok = tokenizer.count_str(&txt);
        let h = store_block(&mut blocks, txt);
        events.push(RawEvent {
            zone: Zone::Input,
            section: Some(Section::Static),
            bucket: Bucket::Schema,
            tool: Some(name),
            skill: None,
            role: None,
            wire_type: Some("schema".to_string()),
            call_id: None,
            block_hash: Some(h),
            raw_tokens: tok,
            custom_label: None,
        });
    }

    // Build tool_call_id -> name map across messages
    let messages = req
        .get("messages")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut call_map: HashMap<String, String> = HashMap::new();
    for m in &messages {
        if let Some(tcs) = m.get("tool_calls").and_then(Value::as_array) {
            for tc in tcs {
                if let (Some(id), Some(name)) = (
                    tc.get("id").and_then(Value::as_str),
                    tc.pointer("/function/name").and_then(Value::as_str),
                ) {
                    call_map.insert(id.to_string(), name.to_string());
                }
            }
        }
    }

    for m in &messages {
        let role = m.get("role").and_then(Value::as_str).unwrap_or("user");
        let content_str = chat_content_text(m.get("content"));
        if role == "system" || role == "developer" {
            system_parts.push(content_str.clone());
            if !content_str.is_empty() {
                events.extend(carve_text_with_skills(
                    &content_str,
                    Zone::Input,
                    Section::Static,
                    Bucket::System,
                    None,
                    Some("system".to_string()),
                    &mut blocks,
                    tokenizer,
                ));
            }
            continue;
        }
        msg_hashes.push(content_hash(&serde_json::to_string(m).unwrap_or_default()));
        if role == "tool" {
            let cid = m
                .get("tool_call_id")
                .and_then(Value::as_str)
                .map(str::to_string);
            let tool = cid
                .as_deref()
                .and_then(|id| call_map.get(id).cloned())
                .or_else(|| m.get("name").and_then(Value::as_str).map(str::to_string));
            let tok = tokenizer.count_str(&content_str);
            let h = store_block(&mut blocks, content_str);
            events.push(RawEvent {
                zone: Zone::Input,
                section: Some(Section::Messages),
                bucket: Bucket::ToolResult,
                tool,
                skill: None,
                role: Some("user".to_string()),
                wire_type: Some("tool_result".to_string()),
                call_id: cid,
                block_hash: Some(h),
                raw_tokens: tok,
                custom_label: None,
            });
            continue;
        }
        if role == "user" && !content_str.is_empty() {
            user_texts.push(content_str.clone());
        }
        if !content_str.is_empty() {
            events.extend(carve_text_with_skills(
                &content_str,
                Zone::Input,
                Section::Messages,
                Bucket::Text,
                Some(role.to_string()),
                Some("text".to_string()),
                &mut blocks,
                tokenizer,
            ));
        }
        if let Some(tcs) = m.get("tool_calls").and_then(Value::as_array) {
            for tc in tcs {
                let name = tc
                    .pointer("/function/name")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown")
                    .to_string();
                let args = tc
                    .pointer("/function/arguments")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let cid = tc.get("id").and_then(Value::as_str).map(str::to_string);
                let txt = format!("{name} {args}");
                let tok = tokenizer.count_str(&txt);
                let h = store_block(&mut blocks, txt);
                events.push(RawEvent {
                    zone: Zone::Input,
                    section: Some(Section::Messages),
                    bucket: Bucket::ToolUse,
                    tool: Some(name),
                    skill: None,
                    role: Some("assistant".to_string()),
                    wire_type: Some("function_call".to_string()),
                    call_id: cid,
                    block_hash: Some(h),
                    raw_tokens: tok,
                    custom_label: None,
                });
            }
        }
    }

    // Output events
    if !out_reasoning.is_empty() {
        let tok = tokenizer.count_str(&out_reasoning);
        let h = store_block(&mut blocks, out_reasoning);
        events.push(RawEvent {
            zone: Zone::Output,
            section: None,
            bucket: Bucket::Thinking,
            tool: None,
            skill: None,
            role: Some("assistant".to_string()),
            wire_type: Some("reasoning".to_string()),
            call_id: None,
            block_hash: Some(h),
            raw_tokens: tok,
            custom_label: None,
        });
    }
    if !out_text.is_empty() {
        let tok = tokenizer.count_str(&out_text);
        let h = store_block(&mut blocks, out_text);
        events.push(RawEvent {
            zone: Zone::Output,
            section: None,
            bucket: Bucket::Text,
            tool: None,
            skill: None,
            role: Some("assistant".to_string()),
            wire_type: Some("output_text".to_string()),
            call_id: None,
            block_hash: Some(h),
            raw_tokens: tok,
            custom_label: None,
        });
    }
    for tc in &out_tool_calls {
        let name = tc
            .pointer("/function/name")
            .and_then(Value::as_str)
            .unwrap_or("unknown")
            .to_string();
        let args = tc
            .pointer("/function/arguments")
            .and_then(Value::as_str)
            .unwrap_or("");
        let cid = tc.get("id").and_then(Value::as_str).map(str::to_string);
        let txt = format!("{name} {args}");
        let tok = tokenizer.count_str(&txt);
        let h = store_block(&mut blocks, txt);
        events.push(RawEvent {
            zone: Zone::Output,
            section: None,
            bucket: Bucket::ToolUse,
            tool: Some(name),
            skill: None,
            role: Some("assistant".to_string()),
            wire_type: Some("function_call".to_string()),
            call_id: cid,
            block_hash: Some(h),
            raw_tokens: tok,
            custom_label: None,
        });
    }

    let (usage, usage_estimated) = match wire_usage.as_ref() {
        Some(u) => {
            let parsed = parse_openai_usage(u);
            if parsed.total_input() == 0 && parsed.output == 0 {
                (estimate_usage(&events), true)
            } else {
                (parsed, false)
            }
        }
        None => (estimate_usage(&events), true),
    };

    if usage.total_input() == 0 && usage.output == 0 {
        return None;
    }

    let system_hash = content_hash(&system_parts.join("\n"));
    let session_name = human_session_name(user_texts.iter().map(String::as_str));

    Some(ParsedTurn {
        session_id,
        agent,
        project,
        session_name,
        model,
        window_size,
        status: if capture.status == 0 {
            200
        } else {
            capture.status
        },
        ts: capture.ts,
        provider: ProviderKind::OpenAiChat,
        thinking_r: 1.0,
        compacted: false,
        usage_estimated,
        response_id: resp_id,
        previous_response_id: None,
        usage,
        events,
        blocks,
        system_hash,
        tools_hash,
        msg_hashes,
        tool_names,
        carried_messages_json: None,
    })
}

/// Parses OpenAI `/v1/responses` (HTTP JSON/SSE) AND Codex WebSocket frame turns.
pub fn parse_responses(
    capture: &RawCapture,
    wrap_hint: Option<&WrapHint>,
    prior: &dyn PriorHistoryLookup,
    redactor: &Redactor,
    tokenizer: &TokenCounter,
) -> Option<ParsedTurn> {
    let (req_obj, out_items, resp_id, resp_model, usage_val) =
        if let Some(ref frames) = capture.ws_frames {
            extract_ws_responses_turn(frames, redactor)?
        } else {
            let raw_req: Value = serde_json::from_slice(&capture.request_body).ok()?;
            if !raw_req.is_object() {
                return None;
            }
            let req = redactor.redact_json(&raw_req);
            let is_sse = capture
                .response_content_type
                .to_ascii_lowercase()
                .contains("text/event-stream");
            if is_sse {
                let events = parse_sse_events(&capture.response_body);
                let (out, id, m, u) = extract_responses_sse(&events, redactor);
                (req, out, id, m, u)
            } else {
                let raw_resp: Value = serde_json::from_slice(&capture.response_body).ok()?;
                let resp = redactor.redact_json(&raw_resp);
                let out = resp
                    .get("output")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                let id = resp.get("id").and_then(Value::as_str).map(str::to_string);
                let m = resp
                    .get("model")
                    .and_then(Value::as_str)
                    .map(str::to_string);
                let u = resp.get("usage").cloned();
                (req, out, id, m, u)
            }
        };

    let previous_response_id = req_obj
        .get("previous_response_id")
        .and_then(Value::as_str)
        .map(str::to_string);

    let new_input: Vec<Value> = match req_obj.get("input") {
        Some(Value::Array(arr)) => arr.clone(),
        Some(Value::String(s)) => {
            vec![
                json!({"type": "message", "role": "user", "content": [{"type": "input_text", "text": s}]}),
            ]
        }
        _ => Vec::new(),
    };

    let compacted = new_input
        .iter()
        .any(|it| it.get("type").and_then(Value::as_str) == Some("compaction"));

    let prior_state = previous_response_id
        .as_deref()
        .and_then(|pid| prior.find_prior_turn(pid));

    let inherited_session = prior_state.as_ref().map(|s| s.session_id.as_str());
    let mut full_input: Vec<Value> = if compacted {
        Vec::new()
    } else {
        prior_state
            .as_ref()
            .map(|s| s.carried_messages.clone())
            .unwrap_or_default()
    };
    full_input.extend(new_input.iter().cloned());

    let model = resp_model
        .or_else(|| {
            req_obj
                .get("model")
                .and_then(Value::as_str)
                .map(str::to_string)
        })
        .unwrap_or_default();
    let window_size = openai_window(&model);
    let session_id = resolve_session_id(
        &capture.request_headers,
        Some(&req_obj),
        inherited_session,
        wrap_hint,
        capture.connection_id.as_deref(),
    );
    let agent = detect_agent(
        &capture.request_headers,
        &capture.host,
        &capture.path,
        ProviderKind::OpenAiResponses,
        wrap_hint,
    );

    let req_dump = serde_json::to_string(&req_obj).unwrap_or_default();
    let project = extract_project_cwd(&req_dump, wrap_hint);

    let mut blocks = Vec::new();
    let mut events = Vec::new();

    // Instructions (system prompt)
    let instr = req_obj
        .get("instructions")
        .and_then(Value::as_str)
        .unwrap_or("");
    let system_hash = content_hash(instr);
    if !instr.is_empty() {
        events.extend(carve_text_with_skills(
            instr,
            Zone::Input,
            Section::Static,
            Bucket::System,
            None,
            Some("instructions".to_string()),
            &mut blocks,
            tokenizer,
        ));
    }

    // Tools
    let tools_arr = req_obj
        .get("tools")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let tools_hash = content_hash(&serde_json::to_string(&tools_arr).unwrap_or_default());
    let mut tool_names = Vec::with_capacity(tools_arr.len());
    for t in &tools_arr {
        if !t.is_object() {
            continue;
        }
        let name = t
            .get("name")
            .and_then(Value::as_str)
            .or_else(|| t.get("type").and_then(Value::as_str))
            .unwrap_or("unknown")
            .to_string();
        tool_names.push(name.clone());
        let txt = serde_json::to_string(t).unwrap_or_default();
        let tok = tokenizer.count_str(&txt);
        let h = store_block(&mut blocks, txt);
        events.push(RawEvent {
            zone: Zone::Input,
            section: Some(Section::Static),
            bucket: Bucket::Schema,
            tool: Some(name),
            skill: None,
            role: None,
            wire_type: Some("schema".to_string()),
            call_id: None,
            block_hash: Some(h),
            raw_tokens: tok,
            custom_label: None,
        });
    }

    // Call index across full_input + out_items
    let mut call_map = HashMap::new();
    for item in full_input.iter().chain(out_items.iter()) {
        let it = item.get("type").and_then(Value::as_str).unwrap_or("");
        if matches!(it, "function_call" | "custom_tool_call") {
            if let (Some(cid), Some(name)) = (
                item.get("call_id").and_then(Value::as_str),
                item.get("name").and_then(Value::as_str),
            ) {
                call_map.insert(cid.to_string(), name.to_string());
            }
        }
    }

    // Parse input items
    let mut msg_hashes = Vec::with_capacity(full_input.len());
    let mut user_texts = Vec::new();
    for item in &full_input {
        msg_hashes.push(content_hash(
            &serde_json::to_string(item).unwrap_or_default(),
        ));
        collect_user_texts_from_item(item, &mut user_texts);
        events.extend(parse_responses_item(
            item,
            Zone::Input,
            Some(Section::Messages),
            None,
            &call_map,
            &mut blocks,
            tokenizer,
        ));
    }

    // Parse output items
    for item in &out_items {
        events.extend(parse_responses_item(
            item,
            Zone::Output,
            None,
            Some("assistant"),
            &call_map,
            &mut blocks,
            tokenizer,
        ));
    }

    let (usage, usage_estimated) = match usage_val.as_ref() {
        Some(u) => {
            let parsed = parse_openai_usage(u);
            if parsed.total_input() == 0 && parsed.output == 0 {
                (estimate_usage(&events), true)
            } else {
                (parsed, false)
            }
        }
        None => (estimate_usage(&events), true),
    };
    if usage.total_input() == 0 && usage.output == 0 {
        return None;
    }

    // If previous_response_id was unseen (mid-session attach), synthesize prior_unseen placeholder so local input aligns.
    if previous_response_id.is_some() && prior_state.is_none() && !compacted {
        let local_in: u64 = events
            .iter()
            .filter(|e| e.zone == Zone::Input)
            .map(|e| e.raw_tokens)
            .sum();
        let gap = usage.total_input().saturating_sub(local_in);
        if gap > 0 {
            let insert_idx = events
                .iter()
                .position(|e| e.zone == Zone::Input && e.section == Some(Section::Messages))
                .unwrap_or(events.len());
            events.insert(
                insert_idx,
                RawEvent {
                    zone: Zone::Input,
                    section: Some(Section::Messages),
                    bucket: Bucket::Text,
                    tool: None,
                    skill: None,
                    role: None,
                    wire_type: Some("prior_unseen".to_string()),
                    call_id: None,
                    block_hash: None,
                    raw_tokens: gap,
                    custom_label: Some("prior_unseen".to_string()),
                },
            );
        }
    }

    // Build carried history for subsequent incremental turns (exclude reasoning items).
    let mut carried = full_input;
    for item in &out_items {
        if item.get("type").and_then(Value::as_str) != Some("reasoning") {
            carried.push(item.clone());
        }
    }
    let carried_messages_json = serde_json::to_string(&carried).ok();

    let session_name = human_session_name(user_texts.iter().map(String::as_str));

    Some(ParsedTurn {
        session_id,
        agent,
        project,
        session_name,
        model,
        window_size,
        status: if capture.status == 0 {
            200
        } else {
            capture.status
        },
        ts: capture.ts,
        provider: ProviderKind::OpenAiResponses,
        thinking_r: 1.0,
        compacted,
        usage_estimated,
        response_id: resp_id,
        previous_response_id,
        usage,
        events,
        blocks,
        system_hash,
        tools_hash,
        msg_hashes,
        tool_names,
        carried_messages_json,
    })
}

type WsTurnParts = (
    Value,
    Vec<Value>,
    Option<String>,
    Option<String>,
    Option<Value>,
);

fn extract_ws_responses_turn(frames: &[Value], redactor: &Redactor) -> Option<WsTurnParts> {
    let mut req: Option<Value> = None;
    let mut out_items: Vec<Value> = Vec::new();
    let mut resp_id: Option<String> = None;
    let mut resp_model: Option<String> = None;
    let mut usage: Option<Value> = None;

    for raw_frame in frames {
        let frame = redactor.redact_json(raw_frame);
        let ftype = frame.get("type").and_then(Value::as_str).unwrap_or("");
        match ftype {
            "response.create" => {
                req = Some(frame);
            }
            "response.output_item.done" => {
                if let Some(item) = frame.get("item").filter(|v| v.is_object()) {
                    out_items.push(item.clone());
                }
            }
            "response.completed" => {
                if let Some(resp) = frame.get("response") {
                    if let Some(id) = resp.get("id").and_then(Value::as_str) {
                        resp_id = Some(id.to_string());
                    }
                    if let Some(m) = resp.get("model").and_then(Value::as_str) {
                        resp_model = Some(m.to_string());
                    }
                    if let Some(arr) = resp.get("output").and_then(Value::as_array) {
                        out_items = arr.clone();
                    }
                    if let Some(u) = resp.get("usage") {
                        usage = Some(u.clone());
                    }
                }
            }
            _ => {}
        }
    }
    let req = req?;
    Some((req, out_items, resp_id, resp_model, usage))
}

fn extract_responses_sse(
    events: &[Value],
    redactor: &Redactor,
) -> (Vec<Value>, Option<String>, Option<String>, Option<Value>) {
    let mut out_items: Vec<Value> = Vec::new();
    let mut resp_id = None;
    let mut resp_model = None;
    let mut usage = None;
    for raw in events {
        let ev = redactor.redact_json(raw);
        match ev.get("type").and_then(Value::as_str).unwrap_or("") {
            "response.output_item.done" => {
                if let Some(item) = ev.get("item").filter(|v| v.is_object()) {
                    out_items.push(item.clone());
                }
            }
            "response.completed" => {
                if let Some(resp) = ev.get("response") {
                    resp_id = resp.get("id").and_then(Value::as_str).map(str::to_string);
                    resp_model = resp
                        .get("model")
                        .and_then(Value::as_str)
                        .map(str::to_string);
                    if let Some(arr) = resp.get("output").and_then(Value::as_array) {
                        out_items = arr.clone();
                    }
                    usage = resp.get("usage").cloned();
                }
            }
            _ => {}
        }
    }
    (out_items, resp_id, resp_model, usage)
}

fn collect_user_texts_from_item(item: &Value, out: &mut Vec<String>) {
    if item.get("role").and_then(Value::as_str) != Some("user") {
        return;
    }
    match item.get("content") {
        Some(Value::String(s)) => out.push(s.clone()),
        Some(Value::Array(arr)) => {
            for b in arr {
                if let Some(t) = b.get("text").and_then(Value::as_str) {
                    out.push(t.to_string());
                }
            }
        }
        _ => {}
    }
}

fn parse_responses_item(
    item: &Value,
    zone: Zone,
    section: Option<Section>,
    role_override: Option<&str>,
    call_map: &HashMap<String, String>,
    blocks: &mut Vec<(String, String)>,
    tokenizer: &TokenCounter,
) -> Vec<RawEvent> {
    let Some(obj) = item.as_object() else {
        return Vec::new();
    };
    let itype = obj.get("type").and_then(Value::as_str).unwrap_or("message");
    let role = role_override
        .map(str::to_string)
        .or_else(|| obj.get("role").and_then(Value::as_str).map(str::to_string));

    match itype {
        "compaction" => {
            let txt = serde_json::to_string(item).unwrap_or_default();
            let tok = tokenizer.count_str(&txt);
            let h = store_block(blocks, txt);
            vec![RawEvent {
                zone,
                section,
                bucket: Bucket::Text,
                tool: None,
                skill: None,
                role,
                wire_type: Some("compaction".to_string()),
                call_id: None,
                block_hash: Some(h),
                raw_tokens: tok,
                custom_label: Some("compaction".to_string()),
            }]
        }
        "function_call" | "custom_tool_call" => {
            let name = obj
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("unknown")
                .to_string();
            let args = match obj.get("arguments").or_else(|| obj.get("input")) {
                Some(Value::String(s)) => s.clone(),
                Some(other) => serde_json::to_string(other).unwrap_or_default(),
                None => String::new(),
            };
            let cid = obj
                .get("call_id")
                .and_then(Value::as_str)
                .map(str::to_string);
            let txt = format!("{name} {args}");
            let tok = tokenizer.count_str(&txt);
            let h = store_block(blocks, txt);
            vec![RawEvent {
                zone,
                section,
                bucket: Bucket::ToolUse,
                tool: Some(name),
                skill: None,
                role,
                wire_type: Some(itype.to_string()),
                call_id: cid,
                block_hash: Some(h),
                raw_tokens: tok,
                custom_label: None,
            }]
        }
        "function_call_output" | "custom_tool_call_output" => {
            let cid = obj
                .get("call_id")
                .and_then(Value::as_str)
                .map(str::to_string);
            let tool = cid.as_deref().and_then(|id| call_map.get(id).cloned());
            let txt = match obj.get("output") {
                Some(Value::String(s)) => s.clone(),
                Some(other) => serde_json::to_string(other).unwrap_or_default(),
                None => String::new(),
            };
            let tok = tokenizer.count_str(&txt);
            let h = store_block(blocks, txt);
            vec![RawEvent {
                zone,
                section,
                bucket: Bucket::ToolResult,
                tool,
                skill: None,
                role,
                wire_type: Some(itype.to_string()),
                call_id: cid,
                block_hash: Some(h),
                raw_tokens: tok,
                custom_label: None,
            }]
        }
        "reasoning" => {
            let txt = extract_reasoning_text(item);
            let tok = tokenizer.count_str(&txt);
            let h = store_block(blocks, txt);
            vec![RawEvent {
                zone,
                section,
                bucket: Bucket::Thinking,
                tool: None,
                skill: None,
                role,
                wire_type: Some("reasoning".to_string()),
                call_id: None,
                block_hash: Some(h),
                raw_tokens: tok,
                custom_label: None,
            }]
        }
        _ => {
            let txt = chat_content_text(obj.get("content"));
            if txt.is_empty() {
                return Vec::new();
            }
            if zone == Zone::Input && section == Some(Section::Messages) {
                carve_text_with_skills(
                    &txt,
                    Zone::Input,
                    Section::Messages,
                    Bucket::Text,
                    role,
                    Some("input_text".to_string()),
                    blocks,
                    tokenizer,
                )
            } else {
                let tok = tokenizer.count_str(&txt);
                let h = store_block(blocks, txt);
                vec![RawEvent {
                    zone,
                    section,
                    bucket: Bucket::Text,
                    tool: None,
                    skill: None,
                    role,
                    wire_type: Some(itype.to_string()),
                    call_id: None,
                    block_hash: Some(h),
                    raw_tokens: tok,
                    custom_label: None,
                }]
            }
        }
    }
}

fn extract_reasoning_text(item: &Value) -> String {
    let parts = item.get("summary").or_else(|| item.get("content"));
    match parts {
        Some(Value::Array(arr)) => arr
            .iter()
            .filter_map(|p| p.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join("\n"),
        Some(Value::String(s)) => s.clone(),
        _ => String::new(),
    }
}

fn chat_content_text(content: Option<&Value>) -> String {
    match content {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(arr)) => arr
            .iter()
            .filter_map(|b| {
                b.get("text")
                    .or_else(|| b.get("refusal"))
                    .and_then(Value::as_str)
            })
            .collect::<Vec<_>>()
            .join("\n"),
        Some(Value::Object(o)) => o
            .get("text")
            .or_else(|| o.get("refusal"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        _ => String::new(),
    }
}

fn reconstruct_chat_sse(
    chunks: &[Value],
    redactor: &Redactor,
) -> (
    Option<String>,
    Option<String>,
    String,
    String,
    Vec<Value>,
    Option<Value>,
) {
    let mut model = None;
    let mut id = None;
    let mut content = String::new();
    let mut reasoning = String::new();
    let mut usage = None;
    let mut tool_calls: BTreeMap<usize, (String, String, String)> = BTreeMap::new();

    for chunk in chunks {
        if model.is_none() {
            model = chunk
                .get("model")
                .and_then(Value::as_str)
                .map(str::to_string);
        }
        if id.is_none() {
            id = chunk.get("id").and_then(Value::as_str).map(str::to_string);
        }
        if let Some(u) = chunk.get("usage").filter(|v| v.is_object()) {
            usage = Some(u.clone());
        }
        if let Some(delta) = chunk.pointer("/choices/0/delta") {
            if let Some(c) = delta.get("content").and_then(Value::as_str) {
                content.push_str(c);
            }
            if let Some(r) = delta
                .get("reasoning_content")
                .or_else(|| delta.get("reasoning"))
                .and_then(Value::as_str)
            {
                reasoning.push_str(r);
            }
            if let Some(tcs) = delta.get("tool_calls").and_then(Value::as_array) {
                for tc in tcs {
                    let idx = tc.get("index").and_then(Value::as_u64).unwrap_or(0) as usize;
                    let entry = tool_calls.entry(idx).or_default();
                    if let Some(tid) = tc.get("id").and_then(Value::as_str) {
                        entry.0.push_str(tid);
                    }
                    if let Some(name) = tc.pointer("/function/name").and_then(Value::as_str) {
                        entry.1.push_str(name);
                    }
                    if let Some(args) = tc.pointer("/function/arguments").and_then(Value::as_str) {
                        entry.2.push_str(args);
                    }
                }
            }
        }
    }

    // Redact AFTER assembling streaming deltas so secrets split across chunk boundaries are caught.
    let content = redactor.redact_str(&content);
    let reasoning = redactor.redact_str(&reasoning);
    let tcs_val = tool_calls
        .into_values()
        .map(|(tid, name, args)| {
            // If assembled arguments parse as JSON, also redact sensitive JSON keys inside them
            let redacted_args = if let Ok(parsed_args) = serde_json::from_str::<Value>(&args) {
                serde_json::to_string(&redactor.redact_json(&parsed_args))
                    .unwrap_or_else(|_| redactor.redact_str(&args))
            } else {
                redactor.redact_str(&args)
            };
            redactor.redact_json(&json!({
                "id": tid,
                "type": "function",
                "function": {"name": name, "arguments": redacted_args}
            }))
        })
        .collect();
    (model, id, content, reasoning, tcs_val, usage)
}

fn estimate_usage(events: &[RawEvent]) -> Usage {
    let fresh: u64 = events
        .iter()
        .filter(|e| e.zone == Zone::Input)
        .map(|e| e.raw_tokens)
        .sum();
    let output: u64 = events
        .iter()
        .filter(|e| e.zone == Zone::Output)
        .map(|e| e.raw_tokens)
        .sum();
    let output_reasoning: u64 = events
        .iter()
        .filter(|e| e.zone == Zone::Output && e.bucket == Bucket::Thinking)
        .map(|e| e.raw_tokens)
        .sum();
    Usage {
        fresh,
        cached: 0,
        rewrote: 0,
        rewrote_1h: 0,
        write_1h: false,
        output,
        output_reasoning,
        wire_cost_usd: None,
    }
}
