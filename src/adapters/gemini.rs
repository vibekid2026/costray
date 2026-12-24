use serde_json::Value;

use crate::adapters::{
    carve_text_with_skills, detect_agent, extract_project_cwd, human_session_name, json_u64,
    parse_sse_events, resolve_session_id, store_block, ParsedTurn, ProviderKind, RawCapture,
    WrapHint,
};
use crate::events::{content_hash, Bucket, RawEvent, Section, Usage, Zone};
use crate::redact::Redactor;
use crate::tokenizer::TokenCounter;

pub fn parse(
    capture: &RawCapture,
    wrap_hint: Option<&WrapHint>,
    is_internal: bool,
    redactor: &Redactor,
    tokenizer: &TokenCounter,
) -> Option<ParsedTurn> {
    let raw_req: Value = serde_json::from_slice(&capture.request_body).ok()?;
    let redacted_outer = redactor.redact_json(&raw_req);

    // v1internal wraps the inner GenerateContentRequest under "request" and puts "model" at top level.
    let (req, envelope_model) = if is_internal {
        let inner = redacted_outer.get("request").unwrap_or(&redacted_outer);
        let m = redacted_outer
            .get("model")
            .and_then(Value::as_str)
            .map(str::to_string);
        (inner.clone(), m)
    } else {
        (redacted_outer.clone(), None)
    };

    let model = envelope_model
        .or_else(|| extract_model_from_path(&capture.path))
        .unwrap_or_else(|| "gemini-2.5-pro".to_string());

    let is_sse = capture
        .response_content_type
        .to_ascii_lowercase()
        .contains("text/event-stream");

    let chunks: Vec<Value> = if is_sse {
        parse_sse_events(&capture.response_body)
            .into_iter()
            .map(|c| {
                let r = redactor.redact_json(&c);
                if is_internal {
                    r.get("response").cloned().unwrap_or(r)
                } else {
                    r
                }
            })
            .collect()
    } else {
        let raw_resp: Value = serde_json::from_slice(&capture.response_body).ok()?;
        let r = redactor.redact_json(&raw_resp);
        match r {
            Value::Array(arr) => arr
                .into_iter()
                .map(|item| {
                    if is_internal {
                        item.get("response").cloned().unwrap_or(item)
                    } else {
                        item
                    }
                })
                .collect(),
            other => {
                if is_internal {
                    vec![other.get("response").cloned().unwrap_or(other)]
                } else {
                    vec![other]
                }
            }
        }
    };

    let mut usage_meta: Option<Value> = None;
    let mut out_parts: Vec<Value> = Vec::new();
    for ch in &chunks {
        if let Some(um) = ch.get("usageMetadata").filter(|v| v.is_object()) {
            usage_meta = Some(um.clone());
        }
        if let Some(parts) = ch
            .pointer("/candidates/0/content/parts")
            .and_then(Value::as_array)
        {
            out_parts.extend(parts.iter().cloned());
        }
    }

    let um = usage_meta.as_ref()?;
    let prompt_tokens = json_u64(um.get("promptTokenCount"));
    let cached = json_u64(um.get("cachedContentTokenCount"));
    let cand_tokens = json_u64(um.get("candidatesTokenCount"));
    let thoughts_tokens = json_u64(um.get("thoughtsTokenCount"));
    let output_total = cand_tokens.saturating_add(thoughts_tokens);
    let usage = Usage {
        fresh: prompt_tokens.saturating_sub(cached),
        cached,
        rewrote: 0,
        rewrote_1h: 0,
        write_1h: false,
        output: output_total,
        output_reasoning: thoughts_tokens,
        wire_cost_usd: None,
    };
    if usage.total_input() == 0 && usage.output == 0 {
        return None;
    }

    let provider = if is_internal {
        ProviderKind::GeminiInternal
    } else {
        ProviderKind::Gemini
    };
    let session_id = resolve_session_id(
        &capture.request_headers,
        Some(&redacted_outer),
        None,
        wrap_hint,
        capture.connection_id.as_deref(),
    );
    let agent = detect_agent(
        &capture.request_headers,
        &capture.host,
        &capture.path,
        provider,
        wrap_hint,
    );
    let req_dump = serde_json::to_string(&req).unwrap_or_default();
    let project = extract_project_cwd(&req_dump, wrap_hint);

    let mut blocks = Vec::new();
    let mut events = Vec::new();

    // systemInstruction
    let sys_text = req
        .get("systemInstruction")
        .or_else(|| req.get("system_instruction"))
        .and_then(|s| s.get("parts"))
        .and_then(Value::as_array)
        .map(|parts| {
            parts
                .iter()
                .filter_map(|p| p.get("text").and_then(Value::as_str))
                .collect::<Vec<_>>()
                .join("\n")
        })
        .unwrap_or_default();
    let system_hash = content_hash(&sys_text);
    if !sys_text.is_empty() {
        events.extend(carve_text_with_skills(
            &sys_text,
            Zone::Input,
            Section::Static,
            Bucket::System,
            None,
            Some("system".to_string()),
            &mut blocks,
            tokenizer,
        ));
    }

    // tools[].functionDeclarations
    let mut all_decls = Vec::new();
    let mut tool_names = Vec::new();
    if let Some(tools) = req.get("tools").and_then(Value::as_array) {
        for t in tools {
            if let Some(decls) = t
                .get("functionDeclarations")
                .or_else(|| t.get("function_declarations"))
                .and_then(Value::as_array)
            {
                for d in decls {
                    all_decls.push(d.clone());
                    let name = d
                        .get("name")
                        .and_then(Value::as_str)
                        .unwrap_or("unknown")
                        .to_string();
                    tool_names.push(name.clone());
                    let txt = serde_json::to_string(d).unwrap_or_default();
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
            }
        }
    }
    let tools_hash = content_hash(&serde_json::to_string(&all_decls).unwrap_or_default());

    // contents[]
    let contents = req
        .get("contents")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut msg_hashes = Vec::with_capacity(contents.len());
    let mut user_texts = Vec::new();
    for msg in &contents {
        msg_hashes.push(content_hash(
            &serde_json::to_string(msg).unwrap_or_default(),
        ));
        let raw_role = msg.get("role").and_then(Value::as_str).unwrap_or("user");
        let role = if raw_role == "model" {
            "assistant"
        } else {
            raw_role
        };
        if let Some(parts) = msg.get("parts").and_then(Value::as_array) {
            for part in parts {
                if role == "user"
                    && !part
                        .get("thought")
                        .and_then(Value::as_bool)
                        .unwrap_or(false)
                {
                    if let Some(t) = part.get("text").and_then(Value::as_str) {
                        user_texts.push(t.to_string());
                    }
                }
                events.extend(parse_gemini_part(
                    part,
                    Zone::Input,
                    Some(Section::Messages),
                    role,
                    &mut blocks,
                    tokenizer,
                ));
            }
        }
    }

    // Output parts (coalesce streamed text & thought chunks cleanly)
    let mut out_thought_buf = String::new();
    let mut out_text_buf = String::new();
    for part in &out_parts {
        if let Some(t) = part.get("text").and_then(Value::as_str) {
            if part
                .get("thought")
                .and_then(Value::as_bool)
                .unwrap_or(false)
            {
                out_thought_buf.push_str(t);
            } else {
                out_text_buf.push_str(t);
            }
        } else {
            events.extend(parse_gemini_part(
                part,
                Zone::Output,
                None,
                "assistant",
                &mut blocks,
                tokenizer,
            ));
        }
    }
    if !out_thought_buf.is_empty() {
        let tok = tokenizer.count_str(&out_thought_buf);
        let h = store_block(&mut blocks, out_thought_buf);
        events.push(RawEvent {
            zone: Zone::Output,
            section: None,
            bucket: Bucket::Thinking,
            tool: None,
            skill: None,
            role: Some("assistant".to_string()),
            wire_type: Some("thinking".to_string()),
            call_id: None,
            block_hash: Some(h),
            raw_tokens: tok,
            custom_label: None,
        });
    }
    if !out_text_buf.is_empty() {
        let tok = tokenizer.count_str(&out_text_buf);
        let h = store_block(&mut blocks, out_text_buf);
        events.push(RawEvent {
            zone: Zone::Output,
            section: None,
            bucket: Bucket::Text,
            tool: None,
            skill: None,
            role: Some("assistant".to_string()),
            wire_type: Some("text".to_string()),
            call_id: None,
            block_hash: Some(h),
            raw_tokens: tok,
            custom_label: None,
        });
    }

    let session_name = human_session_name(user_texts.iter().map(String::as_str));

    Some(ParsedTurn {
        session_id,
        agent,
        project,
        session_name,
        model,
        window_size: 1_048_576,
        status: if capture.status == 0 {
            200
        } else {
            capture.status
        },
        ts: capture.ts,
        provider,
        thinking_r: 1.0,
        compacted: false,
        usage_estimated: false,
        response_id: None,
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

fn extract_model_from_path(path: &str) -> Option<String> {
    let idx = path.find("/models/")?;
    let rest = &path[idx + "/models/".len()..];
    let model = rest.split([':', '?', '/']).next()?;
    if model.is_empty() {
        None
    } else {
        Some(model.to_string())
    }
}

fn parse_gemini_part(
    part: &Value,
    zone: Zone,
    section: Option<Section>,
    role: &str,
    blocks: &mut Vec<(String, String)>,
    tokenizer: &TokenCounter,
) -> Vec<RawEvent> {
    if let Some(fc) = part
        .get("functionCall")
        .or_else(|| part.get("function_call"))
    {
        let name = fc
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("unknown")
            .to_string();
        let txt = serde_json::to_string(fc).unwrap_or_default();
        let tok = tokenizer.count_str(&txt);
        let h = store_block(blocks, txt);
        return vec![RawEvent {
            zone,
            section,
            bucket: Bucket::ToolUse,
            tool: Some(name),
            skill: None,
            role: Some(role.to_string()),
            wire_type: Some("function_call".to_string()),
            call_id: fc.get("id").and_then(Value::as_str).map(str::to_string),
            block_hash: Some(h),
            raw_tokens: tok,
            custom_label: None,
        }];
    }
    if let Some(fr) = part
        .get("functionResponse")
        .or_else(|| part.get("function_response"))
    {
        let name = fr
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("unknown")
            .to_string();
        let txt = serde_json::to_string(fr.get("response").unwrap_or(fr)).unwrap_or_default();
        let tok = tokenizer.count_str(&txt);
        let h = store_block(blocks, txt);
        return vec![RawEvent {
            zone,
            section,
            bucket: Bucket::ToolResult,
            tool: Some(name),
            skill: None,
            role: Some(role.to_string()),
            wire_type: Some("function_call_output".to_string()),
            call_id: fr.get("id").and_then(Value::as_str).map(str::to_string),
            block_hash: Some(h),
            raw_tokens: tok,
            custom_label: None,
        }];
    }
    if let Some(t) = part.get("text").and_then(Value::as_str) {
        if part
            .get("thought")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        {
            let tok = tokenizer.count_str(t);
            let h = store_block(blocks, t.to_string());
            return vec![RawEvent {
                zone,
                section,
                bucket: Bucket::Thinking,
                tool: None,
                skill: None,
                role: Some(role.to_string()),
                wire_type: Some("thinking".to_string()),
                call_id: None,
                block_hash: Some(h),
                raw_tokens: tok,
                custom_label: None,
            }];
        }
        if zone == Zone::Input && section == Some(Section::Messages) {
            return carve_text_with_skills(
                t,
                Zone::Input,
                Section::Messages,
                Bucket::Text,
                Some(role.to_string()),
                Some("text".to_string()),
                blocks,
                tokenizer,
            );
        }
        let tok = tokenizer.count_str(t);
        let h = store_block(blocks, t.to_string());
        return vec![RawEvent {
            zone,
            section,
            bucket: Bucket::Text,
            tool: None,
            skill: None,
            role: Some(role.to_string()),
            wire_type: Some("text".to_string()),
            call_id: None,
            block_hash: Some(h),
            raw_tokens: tok,
            custom_label: None,
        }];
    }
    Vec::new()
}
