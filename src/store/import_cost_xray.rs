use std::collections::HashMap;
use std::fs::File;
use std::io::{BufRead, BufReader};
use std::path::Path;

use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

use crate::adapters::{
    parse_capture, ParsedTurn, PriorHistoryLookup, PriorTurnState, RawCapture, WrapHint,
};
use crate::pricing::PricingTable;
use crate::redact::Redactor;
use crate::store::Store;
use crate::tokenizer::TokenCounter;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ImportStats {
    pub sessions_scanned: usize,
    pub turns_imported: usize,
    pub turns_skipped: usize,
}

fn load_blocks_map(session_dir: &Path) -> HashMap<String, Value> {
    let mut map = HashMap::new();
    let path = session_dir.join("blocks.jsonl");
    let Ok(file) = File::open(path) else {
        return map;
    };
    let reader = BufReader::new(file);
    for line in reader.lines().map_while(Result::ok) {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Ok(Value::Array(mut arr)) = serde_json::from_str::<Value>(trimmed) {
            if arr.len() == 2 {
                if let Some(h) = arr[0].as_str().map(str::to_string) {
                    let val = arr.swap_remove(1);
                    map.insert(h, val);
                }
            }
        }
    }
    map
}

fn decode_messages_slot(
    slot: &Map<String, Value>,
    blocks: &HashMap<String, Value>,
) -> Option<Value> {
    let refs: Vec<String> = if let Some(arr) = slot.get("$m").and_then(Value::as_array) {
        arr.iter()
            .filter_map(|v| v.as_str().map(str::to_string))
            .collect()
    } else if let Some(kh) = slot.get("$mk").and_then(Value::as_str) {
        blocks
            .get(kh)?
            .as_array()?
            .iter()
            .filter_map(|v| v.as_str().map(str::to_string))
            .collect()
    } else {
        let delta = slot.get("$md").and_then(Value::as_array)?;
        if delta.len() != 3 {
            return None;
        }
        let kh = delta[0].as_str()?;
        let keep = delta[1].as_u64()? as usize;
        let add = delta[2].as_array()?;
        let base = blocks.get(kh)?.as_array()?;
        let mut refs: Vec<String> = base
            .iter()
            .take(keep)
            .filter_map(|v| v.as_str().map(str::to_string))
            .collect();
        for a in add {
            if let Some(s) = a.as_str() {
                refs.push(s.to_string());
            }
        }
        refs
    };

    let mut msgs = Vec::with_capacity(refs.len());
    for h in refs {
        let m = blocks.get(&h)?.clone();
        msgs.push(m);
    }
    Some(Value::Array(msgs))
}

fn decode_d1_record(rec: Value, blocks: &HashMap<String, Value>) -> Option<Value> {
    let Value::Object(mut obj) = rec else {
        return None;
    };
    let is_d1 = obj.get("_fmt").and_then(Value::as_str) == Some("d1");
    if !is_d1 {
        return Some(Value::Object(obj));
    }
    obj.remove("_fmt");
    if let Some(Value::Object(mut req)) = obj.remove("request") {
        if let Some(Value::Object(slot)) = req.get("messages").cloned() {
            let decoded = decode_messages_slot(&slot, blocks)?;
            req.insert("messages".to_string(), decoded);
        }
        if let Some(h) = req
            .get("tools")
            .and_then(|v| v.get("$t"))
            .and_then(Value::as_str)
            .map(str::to_string)
        {
            let tools = blocks.get(&h)?.clone();
            req.insert("tools".to_string(), tools);
        }
        if let Some(h) = req
            .get("system")
            .and_then(|v| v.get("$s"))
            .and_then(Value::as_str)
            .map(str::to_string)
        {
            let sys = blocks.get(&h)?.clone();
            req.insert("system".to_string(), sys);
        }
        obj.insert("request".to_string(), Value::Object(req));
    }
    Some(Value::Object(obj))
}

pub fn decode_d1_file(session_dir: &Path) -> anyhow::Result<Vec<Value>> {
    let raw_path = session_dir.join("raw.jsonl");
    if !raw_path.exists() {
        return Ok(Vec::new());
    }
    let blocks = load_blocks_map(session_dir);
    let file = File::open(&raw_path)?;
    let reader = BufReader::new(file);
    let mut out = Vec::new();
    for line in reader.lines().map_while(Result::ok) {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(val) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };
        if let Some(decoded) = decode_d1_record(val, &blocks) {
            out.push(decoded);
        }
    }
    Ok(out)
}

pub fn import_sessions_dir(
    dir: &Path,
    store: &Store,
    pricing: &PricingTable,
    redactor: &Redactor,
    tokenizer: &TokenCounter,
) -> anyhow::Result<ImportStats> {
    let mut stats = ImportStats::default();
    if !dir.exists() {
        return Ok(stats);
    }

    // Support both <dir>/<agent>/<session_id>/raw.jsonl and direct <dir>/raw.jsonl
    if dir.join("raw.jsonl").exists() {
        return import_single_session_dir(dir, store, pricing, redactor, tokenizer);
    }

    let mut session_dirs = Vec::new();
    for agent_entry in std::fs::read_dir(dir)? {
        let agent_entry = agent_entry?;
        if !agent_entry.path().is_dir() {
            continue;
        }
        if agent_entry.path().join("raw.jsonl").exists() {
            session_dirs.push(agent_entry.path());
            continue;
        }
        for sess_entry in std::fs::read_dir(agent_entry.path())? {
            let sess_entry = sess_entry?;
            let p = sess_entry.path();
            if p.is_dir() && p.join("raw.jsonl").exists() {
                session_dirs.push(p);
            }
        }
    }
    session_dirs.sort();

    for sdir in session_dirs {
        let sub = import_single_session_dir(&sdir, store, pricing, redactor, tokenizer)?;
        stats.sessions_scanned += sub.sessions_scanned;
        stats.turns_imported += sub.turns_imported;
        stats.turns_skipped += sub.turns_skipped;
    }
    Ok(stats)
}

pub fn import_single_session_dir(
    session_dir: &Path,
    store: &Store,
    pricing: &PricingTable,
    redactor: &Redactor,
    tokenizer: &TokenCounter,
) -> anyhow::Result<ImportStats> {
    let mut stats = ImportStats {
        sessions_scanned: 1,
        turns_imported: 0,
        turns_skipped: 0,
    };
    let records = decode_d1_file(session_dir)?;
    if records.is_empty() {
        return Ok(stats);
    }

    let session_id = session_dir
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("imported-session")
        .to_string();
    let agent_hint = session_dir
        .parent()
        .and_then(|p| p.file_name())
        .and_then(|s| s.to_str())
        .map(str::to_string);

    let is_ws = records.iter().any(|r| {
        r.get("transport").and_then(Value::as_str) == Some("websocket") || r.get("frame").is_some()
    });

    if is_ws {
        import_ws_records(
            &records,
            &session_id,
            agent_hint.as_deref(),
            store,
            pricing,
            redactor,
            tokenizer,
            &mut stats,
        )?;
    } else {
        import_http_records(
            &records,
            &session_id,
            agent_hint.as_deref(),
            store,
            pricing,
            redactor,
            tokenizer,
            &mut stats,
        )?;
    }
    Ok(stats)
}

struct BatchPriorLookup<'a> {
    store: &'a Store,
    in_flight: HashMap<String, PriorTurnState>,
}

impl<'a> BatchPriorLookup<'a> {
    fn new(store: &'a Store) -> Self {
        Self {
            store,
            in_flight: HashMap::new(),
        }
    }

    fn record(&mut self, parsed: &ParsedTurn) {
        if let Some(ref rid) = parsed.response_id {
            let carried: Vec<Value> = parsed
                .carried_messages_json
                .as_deref()
                .and_then(|s| serde_json::from_str(s).ok())
                .unwrap_or_default();
            self.in_flight.insert(
                rid.clone(),
                PriorTurnState {
                    session_id: parsed.session_id.clone(),
                    carried_messages: carried,
                },
            );
        }
    }
}

impl PriorHistoryLookup for BatchPriorLookup<'_> {
    fn find_prior_turn(&self, response_id: &str) -> Option<PriorTurnState> {
        self.in_flight
            .get(response_id)
            .cloned()
            .or_else(|| self.store.find_prior_turn(response_id))
    }
}

#[allow(clippy::too_many_arguments)]
fn import_http_records(
    records: &[Value],
    session_id: &str,
    agent_hint: Option<&str>,
    store: &Store,
    pricing: &PricingTable,
    redactor: &Redactor,
    tokenizer: &TokenCounter,
    stats: &mut ImportStats,
) -> anyhow::Result<()> {
    let hint = WrapHint {
        cmd_name: agent_hint.map(str::to_string),
        cwd: None,
        default_session_id: Some(session_id.to_string()),
    };

    let mut prior = BatchPriorLookup::new(store);
    let mut batch: Vec<(ParsedTurn, Option<i64>)> = Vec::with_capacity(records.len());
    let mut turn_idx: i64 = 0;
    for rec in records {
        let status = rec.get("status").and_then(Value::as_u64).unwrap_or(200) as u16;
        if status != 200 {
            continue;
        }
        let Some(req_val) = rec.get("request").filter(|v| v.is_object()) else {
            continue;
        };
        let path = rec
            .get("path")
            .and_then(Value::as_str)
            .unwrap_or("/v1/messages")
            .to_string();
        let host = rec
            .get("host")
            .and_then(Value::as_str)
            .unwrap_or("api.anthropic.com")
            .to_string();
        let ts = rec.get("ts").and_then(Value::as_f64).unwrap_or(0.0);

        let mut headers = Vec::new();
        headers.push(("x-costray-session-id".to_string(), session_id.to_string()));
        if let Some(hm) = rec.get("request_headers").and_then(Value::as_object) {
            for (k, v) in hm {
                if let Some(vs) = v.as_str() {
                    if !k.eq_ignore_ascii_case("x-claude-code-session-id")
                        && !k.eq_ignore_ascii_case("x-session-id")
                    {
                        headers.push((k.clone(), vs.to_string()));
                    }
                }
            }
        }

        let resp_val = rec.get("response");
        let is_streaming = resp_val
            .and_then(|r| r.get("streaming"))
            .and_then(Value::as_bool)
            .unwrap_or(false);

        let (ctype, resp_bytes) = if is_streaming {
            let mut buf = String::new();
            if let Some(evs) = resp_val
                .and_then(|r| r.get("events"))
                .and_then(Value::as_array)
            {
                for ev in evs {
                    buf.push_str("data: ");
                    buf.push_str(&serde_json::to_string(ev).unwrap_or_default());
                    buf.push_str("\n\n");
                }
            }
            if let Some(u) = rec.get("usage").filter(|v| v.is_object()) {
                buf.push_str("data: ");
                buf.push_str(
                    &serde_json::to_string(&json!({"type": "message_delta", "usage": u}))
                        .unwrap_or_default(),
                );
                buf.push_str("\n\n");
            }
            ("text/event-stream".to_string(), buf.into_bytes())
        } else {
            let mut body = resp_val
                .and_then(|r| r.get("body"))
                .cloned()
                .unwrap_or_else(|| json!({}));
            if let Some(obj) = body.as_object_mut() {
                if !obj.contains_key("usage") {
                    if let Some(u) = rec.get("usage") {
                        obj.insert("usage".to_string(), u.clone());
                    }
                }
                if !obj.contains_key("model") {
                    if let Some(m) = rec.get("model") {
                        obj.insert("model".to_string(), m.clone());
                    }
                }
            }
            (
                "application/json".to_string(),
                serde_json::to_vec(&body).unwrap_or_default(),
            )
        };

        let cap = RawCapture {
            ts,
            host,
            path,
            status,
            request_headers: headers,
            response_content_type: ctype,
            request_body: serde_json::to_vec(req_val).unwrap_or_default(),
            response_body: resp_bytes,
            connection_id: None,
            ws_frames: None,
        };
        if let Some(parsed) = parse_capture(&cap, Some(&hint), &prior, redactor, tokenizer) {
            prior.record(&parsed);
            batch.push((parsed, Some(turn_idx)));
            turn_idx += 1;
        }
    }
    for outcome in store.ingest_turns_batch(&batch, pricing)? {
        if outcome.skipped_duplicate {
            stats.turns_skipped += 1;
        } else {
            stats.turns_imported += 1;
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn import_ws_records(
    records: &[Value],
    session_id: &str,
    agent_hint: Option<&str>,
    store: &Store,
    pricing: &PricingTable,
    redactor: &Redactor,
    tokenizer: &TokenCounter,
    stats: &mut ImportStats,
) -> anyhow::Result<()> {
    let hint = WrapHint {
        cmd_name: agent_hint.map(str::to_string),
        cwd: None,
        default_session_id: Some(session_id.to_string()),
    };

    let mut prior = BatchPriorLookup::new(store);
    let mut batch: Vec<(ParsedTurn, Option<i64>)> = Vec::new();
    let mut cur_frames: Vec<Value> = Vec::new();
    let mut cur_ts = 0.0;
    let mut cur_host = "chatgpt.com".to_string();
    let mut cur_path = "/backend-api/codex/responses".to_string();
    let mut last_resp_id: Option<String> = None;
    let mut turn_idx: i64 = 0;

    for rec in records {
        let Some(raw_frame) = rec.get("frame") else {
            continue;
        };
        let frame: Value = match raw_frame {
            Value::String(s) => match serde_json::from_str(s) {
                Ok(v) => v,
                Err(_) => continue,
            },
            other => other.clone(),
        };
        let ftype = frame
            .get("type")
            .and_then(Value::as_str)
            .or_else(|| rec.get("type").and_then(Value::as_str))
            .unwrap_or("");
        if ftype == "response.create" {
            cur_frames.clear();
            cur_ts = rec.get("ts").and_then(Value::as_f64).unwrap_or(0.0);
            if let Some(h) = rec.get("host").and_then(Value::as_str) {
                cur_host = h.to_string();
            }
            if let Some(p) = rec.get("path").and_then(Value::as_str) {
                cur_path = p.to_string();
            }
            let mut f = frame;
            // Chain implicit WS connection history via previous_response_id
            if let Some(obj) = f.as_object_mut() {
                if !obj.contains_key("previous_response_id") {
                    if let Some(ref prev_id) = last_resp_id {
                        obj.insert("previous_response_id".to_string(), json!(prev_id));
                    }
                }
            }
            cur_frames.push(f);
        } else if !cur_frames.is_empty() {
            if ftype == "response.output_item.done" {
                cur_frames.push(frame);
            } else if ftype == "response.completed" {
                let completed_id = frame
                    .pointer("/response/id")
                    .and_then(Value::as_str)
                    .map(str::to_string)
                    .unwrap_or_else(|| format!("ws-{session_id}-{turn_idx}"));
                let mut f = frame;
                if let Some(resp) = f.get_mut("response").and_then(Value::as_object_mut) {
                    resp.entry("id".to_string())
                        .or_insert_with(|| json!(completed_id));
                }
                cur_frames.push(f);

                let cap = RawCapture {
                    ts: cur_ts,
                    host: cur_host.clone(),
                    path: cur_path.clone(),
                    status: 200,
                    request_headers: vec![(
                        "x-costray-session-id".to_string(),
                        session_id.to_string(),
                    )],
                    response_content_type: "application/json".to_string(),
                    request_body: vec![],
                    response_body: vec![],
                    connection_id: None,
                    ws_frames: Some(std::mem::take(&mut cur_frames)),
                };
                if let Some(parsed) = parse_capture(&cap, Some(&hint), &prior, redactor, tokenizer)
                {
                    prior.record(&parsed);
                    last_resp_id = parsed.response_id.clone().or(Some(completed_id));
                    batch.push((parsed, Some(turn_idx)));
                    turn_idx += 1;
                }
            }
        }
    }
    for outcome in store.ingest_turns_batch(&batch, pricing)? {
        if outcome.skipped_duplicate {
            stats.turns_skipped += 1;
        } else {
            stats.turns_imported += 1;
        }
    }
    Ok(())
}
