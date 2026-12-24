use std::collections::{BTreeMap, HashMap};

use serde_json::{json, Value};

use crate::adapters::{
    carve_text_with_skills, detect_agent, extract_project_cwd, header_ci, human_session_name,
    json_f64, json_u64, parse_sse_events, resolve_session_id, store_block, ParsedTurn,
    ProviderKind, RawCapture, WrapHint,
};
use crate::events::{bucket_of, content_hash, Bucket, RawEvent, Section, Usage, Zone};
use crate::redact::Redactor;
use crate::tokenizer::TokenCounter;

const ANTHROPIC_THINKING_R: f64 = 0.39;

pub fn parse(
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

    let (out_blocks, usage_val, resp_model, resp_id) = if is_sse {
        let sse_events = parse_sse_events(&capture.response_body);
        reconstruct_sse(&sse_events, redactor)
    } else {
        let raw_resp: Value = serde_json::from_slice(&capture.response_body).ok()?;
        let resp = redactor.redact_json(&raw_resp);
        let blocks = resp
            .get("content")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let u = resp.get("usage").cloned();
        let m = resp
            .get("model")
            .and_then(Value::as_str)
            .map(str::to_string);
        let id = resp.get("id").and_then(Value::as_str).map(str::to_string);
        (blocks, u, m, id)
    };

    let usage_obj = usage_val.as_ref()?;
    let usage = parse_usage(usage_obj);
    if usage.total_input() == 0 && usage.output == 0 {
        return None;
    }

    let model = resp_model
        .or_else(|| req.get("model").and_then(Value::as_str).map(str::to_string))
        .unwrap_or_default();
    let window_size = detect_window(&model, &capture.request_headers);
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
        ProviderKind::Anthropic,
        wrap_hint,
    );

    let req_dump = serde_json::to_string(&req).unwrap_or_default();
    let project = extract_project_cwd(&req_dump, wrap_hint);

    let mut blocks = Vec::new();
    let mut events = Vec::new();

    // System prompt
    let system_val = req.get("system").or_else(|| req.get("instructions"));
    let system_text = match system_val {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(arr)) => arr
            .iter()
            .filter_map(|b| b.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    };
    let system_hash = content_hash(&system_text);
    if !system_text.is_empty() {
        events.extend(carve_text_with_skills(
            &system_text,
            Zone::Input,
            Section::Static,
            Bucket::System,
            None,
            Some("system".to_string()),
            &mut blocks,
            tokenizer,
        ));
    }

    // Tools schemas
    let tools_arr = req
        .get("tools")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let tools_json = serde_json::to_string(&tools_arr).unwrap_or_default();
    let tools_hash = content_hash(&tools_json);
    let mut tool_names = Vec::with_capacity(tools_arr.len());
    for t in &tools_arr {
        if !t.is_object() {
            continue;
        }
        let name = t
            .get("name")
            .and_then(Value::as_str)
            .or_else(|| t.pointer("/function/name").and_then(Value::as_str))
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

    // Messages
    let messages = req
        .get("messages")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let id2tool = build_tool_index(&messages);
    let mut user_texts: Vec<String> = Vec::new();
    let mut msg_hashes = Vec::with_capacity(messages.len());

    for msg in &messages {
        let msg_str = serde_json::to_string(msg).unwrap_or_default();
        msg_hashes.push(content_hash(&msg_str));
        let role = msg.get("role").and_then(Value::as_str).map(str::to_string);
        match msg.get("content") {
            Some(Value::String(s)) => {
                if role.as_deref() == Some("user") {
                    user_texts.push(s.clone());
                }
                events.extend(carve_text_with_skills(
                    s,
                    Zone::Input,
                    Section::Messages,
                    Bucket::Text,
                    role,
                    Some("text".to_string()),
                    &mut blocks,
                    tokenizer,
                ));
            }
            Some(Value::Array(arr)) => {
                for b in arr {
                    if role.as_deref() == Some("user")
                        && b.get("type").and_then(Value::as_str) == Some("text")
                    {
                        if let Some(t) = b.get("text").and_then(Value::as_str) {
                            user_texts.push(t.to_string());
                        }
                    }
                    events.extend(parse_block(
                        b,
                        Zone::Input,
                        Some(Section::Messages),
                        role.as_deref(),
                        &id2tool,
                        &mut blocks,
                        tokenizer,
                    ));
                }
            }
            _ => {}
        }
    }

    // Output blocks
    for b in &out_blocks {
        events.extend(parse_block(
            b,
            Zone::Output,
            None,
            Some("assistant"),
            &id2tool,
            &mut blocks,
            tokenizer,
        ));
    }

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
        provider: ProviderKind::Anthropic,
        thinking_r: ANTHROPIC_THINKING_R,
        compacted: false,
        usage_estimated: false,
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

fn detect_window(model: &str, headers: &[(String, String)]) -> u64 {
    let betas = header_ci(headers, "anthropic-beta")
        .unwrap_or("")
        .to_ascii_lowercase();
    let m = model.to_ascii_lowercase();
    if betas.contains("context-1m")
        || m.contains("[1m]")
        || m.contains("opus-4-6")
        || m.contains("opus-4-7")
        || m.contains("opus-4-8")
        || m.contains("sonnet-4-6")
    {
        1_000_000
    } else {
        200_000
    }
}

fn parse_usage(u: &Value) -> Usage {
    let fresh = json_u64(u.get("input_tokens"));
    let cached = json_u64(u.get("cache_read_input_tokens"));
    let cc_obj = u.get("cache_creation").and_then(Value::as_object);
    let rewrote_1h = cc_obj
        .map(|o| json_u64(o.get("ephemeral_1h_input_tokens")))
        .unwrap_or(0);
    let rewrote_5m = cc_obj
        .map(|o| json_u64(o.get("ephemeral_5m_input_tokens")))
        .unwrap_or(0);
    let rewrote = u
        .get("cache_creation_input_tokens")
        .and_then(|v| v.as_u64().or_else(|| v.as_f64().map(|f| f as u64)))
        .unwrap_or_else(|| rewrote_1h.saturating_add(rewrote_5m));
    let output = json_u64(u.get("output_tokens"));
    let wire_cost_usd = json_f64(u.get("cost"));
    Usage {
        fresh,
        cached,
        rewrote,
        rewrote_1h: rewrote_1h.min(rewrote),
        write_1h: rewrote_1h > 0,
        output,
        output_reasoning: 0,
        wire_cost_usd,
    }
}

fn build_tool_index(messages: &[Value]) -> HashMap<String, String> {
    let mut idx = HashMap::new();
    for msg in messages {
        if let Some(arr) = msg.get("content").and_then(Value::as_array) {
            for b in arr {
                let bt = b.get("type").and_then(Value::as_str).unwrap_or("");
                if bucket_of(bt) == Bucket::ToolUse {
                    if let (Some(id), Some(name)) = (
                        b.get("id").and_then(Value::as_str),
                        b.get("name").and_then(Value::as_str),
                    ) {
                        idx.insert(id.to_string(), name.to_string());
                    }
                }
            }
        }
    }
    idx
}

fn block_display_and_count_text(block: &Value) -> String {
    if let Some(t) = block.get("text").and_then(Value::as_str) {
        return t.to_string();
    }
    if block.get("thinking").is_some() {
        let th = block.get("thinking").and_then(Value::as_str).unwrap_or("");
        let sig = block.get("signature").and_then(Value::as_str).unwrap_or("");
        return format!("{th}{sig}");
    }
    if let Some(c) = block.get("content") {
        return match c {
            Value::String(s) => s.clone(),
            Value::Array(arr) => arr
                .iter()
                .map(|x| {
                    x.get("text")
                        .and_then(Value::as_str)
                        .map(str::to_string)
                        .unwrap_or_else(|| serde_json::to_string(x).unwrap_or_default())
                })
                .collect::<Vec<_>>()
                .join("\n"),
            other => serde_json::to_string(other).unwrap_or_default(),
        };
    }
    if let Some(inp) = block.get("input") {
        let name = block.get("name").and_then(Value::as_str).unwrap_or("");
        let j = serde_json::to_string(inp).unwrap_or_default();
        return format!("{name} {j}");
    }
    serde_json::to_string(block).unwrap_or_default()
}

fn parse_block(
    block: &Value,
    zone: Zone,
    section: Option<Section>,
    role: Option<&str>,
    id2tool: &HashMap<String, String>,
    blocks: &mut Vec<(String, String)>,
    tokenizer: &TokenCounter,
) -> Vec<RawEvent> {
    let Some(obj) = block.as_object() else {
        return Vec::new();
    };
    let bt = obj.get("type").and_then(Value::as_str).unwrap_or("text");
    if bt == "text" && zone == Zone::Input && section == Some(Section::Messages) {
        let txt = obj.get("text").and_then(Value::as_str).unwrap_or("");
        return carve_text_with_skills(
            txt,
            Zone::Input,
            Section::Messages,
            Bucket::Text,
            role.map(str::to_string),
            Some("text".to_string()),
            blocks,
            tokenizer,
        );
    }

    let bucket = bucket_of(bt);
    let mut tool = None;
    let mut call_id = None;
    match bucket {
        Bucket::ToolUse => {
            tool = obj.get("name").and_then(Value::as_str).map(str::to_string);
            call_id = obj.get("id").and_then(Value::as_str).map(str::to_string);
        }
        Bucket::ToolResult => {
            call_id = obj
                .get("tool_use_id")
                .and_then(Value::as_str)
                .map(str::to_string);
            if let Some(ref cid) = call_id {
                tool = id2tool.get(cid).cloned();
            }
        }
        _ => {}
    }

    let text = block_display_and_count_text(block);
    let tok = tokenizer.count_str(&text);
    let h = store_block(blocks, text);
    vec![RawEvent {
        zone,
        section,
        bucket,
        tool,
        skill: None,
        role: role.map(str::to_string),
        wire_type: Some(bt.to_string()),
        call_id,
        block_hash: Some(h),
        raw_tokens: tok,
        custom_label: None,
    }]
}

#[derive(Default)]
struct SseBlockAccum {
    block_type: String,
    name: Option<String>,
    id: Option<String>,
    text: String,
    sig: String,
    json_buf: String,
}

fn reconstruct_sse(
    sse_events: &[Value],
    redactor: &Redactor,
) -> (Vec<Value>, Option<Value>, Option<String>, Option<String>) {
    let mut merged_usage = serde_json::Map::new();
    let mut model: Option<String> = None;
    let mut msg_id: Option<String> = None;
    let mut blocks: BTreeMap<usize, SseBlockAccum> = BTreeMap::new();

    for ev in sse_events {
        let et = ev.get("type").and_then(Value::as_str).unwrap_or("");
        if let Some(u) = ev
            .get("usage")
            .or_else(|| ev.pointer("/message/usage"))
            .and_then(Value::as_object)
        {
            for (k, v) in u {
                merged_usage.insert(k.clone(), v.clone());
            }
        }
        if et == "message_start" {
            if let Some(m) = ev.pointer("/message/model").and_then(Value::as_str) {
                model = Some(m.to_string());
            }
            if let Some(id) = ev.pointer("/message/id").and_then(Value::as_str) {
                msg_id = Some(id.to_string());
            }
        } else if et == "content_block_start" {
            let idx = ev.get("index").and_then(Value::as_u64).unwrap_or(0) as usize;
            let cb = ev.get("content_block");
            let bt = cb
                .and_then(|c| c.get("type"))
                .and_then(Value::as_str)
                .unwrap_or("text")
                .to_string();
            let init_text = cb
                .and_then(|c| c.get("text").or_else(|| c.get("thinking")))
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let init_sig = cb
                .and_then(|c| c.get("signature"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            blocks.insert(
                idx,
                SseBlockAccum {
                    block_type: bt,
                    name: cb
                        .and_then(|c| c.get("name"))
                        .and_then(Value::as_str)
                        .map(str::to_string),
                    id: cb
                        .and_then(|c| c.get("id"))
                        .and_then(Value::as_str)
                        .map(str::to_string),
                    text: init_text,
                    sig: init_sig,
                    json_buf: String::new(),
                },
            );
        } else if et == "content_block_delta" {
            let idx = ev.get("index").and_then(Value::as_u64).unwrap_or(0) as usize;
            if let Some(acc) = blocks.get_mut(&idx) {
                if let Some(delta) = ev.get("delta") {
                    match delta.get("type").and_then(Value::as_str).unwrap_or("") {
                        "text_delta" => {
                            if let Some(t) = delta.get("text").and_then(Value::as_str) {
                                acc.text.push_str(t);
                            }
                        }
                        "thinking_delta" => {
                            if let Some(t) = delta.get("thinking").and_then(Value::as_str) {
                                acc.text.push_str(t);
                            }
                        }
                        "signature_delta" => {
                            if let Some(s) = delta.get("signature").and_then(Value::as_str) {
                                acc.sig.push_str(s);
                            }
                        }
                        "input_json_delta" => {
                            if let Some(j) = delta.get("partial_json").and_then(Value::as_str) {
                                acc.json_buf.push_str(j);
                            }
                        }
                        _ => {}
                    }
                }
            }
        }
    }

    let out_blocks: Vec<Value> = blocks
        .into_values()
        .map(|acc| {
            let mut obj = serde_json::Map::new();
            obj.insert("type".to_string(), json!(acc.block_type));
            if let Some(name) = acc.name {
                obj.insert("name".to_string(), json!(name));
            }
            if let Some(id) = acc.id {
                obj.insert("id".to_string(), json!(id));
            }
            if acc.block_type == "thinking" || acc.block_type == "redacted_thinking" {
                if !acc.text.is_empty() {
                    obj.insert("thinking".to_string(), json!(acc.text));
                }
                if !acc.sig.is_empty() {
                    obj.insert("signature".to_string(), json!(acc.sig));
                }
            } else if !acc.text.is_empty() {
                obj.insert("text".to_string(), json!(acc.text));
            }
            if !acc.json_buf.is_empty() {
                let parsed = serde_json::from_str::<Value>(&acc.json_buf)
                    .unwrap_or(Value::String(acc.json_buf));
                obj.insert("input".to_string(), parsed);
            }
            redactor.redact_json(&Value::Object(obj))
        })
        .collect();

    let usage_val = if merged_usage.is_empty() {
        None
    } else {
        Some(Value::Object(merged_usage))
    };
    (out_blocks, usage_val, model, msg_id)
}
