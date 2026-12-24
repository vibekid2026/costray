use std::fs;
use std::sync::Arc;
use std::thread;

use costray::adapters::{parse_capture, EmptyPriorLookup, RawCapture};
use costray::pricing::PricingTable;
use costray::redact::Redactor;
use costray::store::import_cost_xray::{decode_d1_file, import_sessions_dir};
use costray::store::Store;
use costray::tokenizer::TokenCounter;
use serde_json::json;

#[test]
fn test_d1_codec_decodes_s_t_m_mk_md_references() {
    let tmp = tempfile::tempdir().unwrap();
    let sdir = tmp.path().join("sess-d1");
    fs::create_dir_all(&sdir).unwrap();

    let blocks_lines = [
        json!(["hs", "System prompt text"]).to_string(),
        json!(["ht", [{"name": "Read"}]]).to_string(),
        json!(["m0", {"role": "user", "content": "Hello"}]).to_string(),
        json!(["m1", {"role": "assistant", "content": "Hi"}]).to_string(),
        json!(["m2", {"role": "user", "content": "Next"}]).to_string(),
        json!(["kf0", ["m0", "m1"]]).to_string(),
    ];
    fs::write(sdir.join("blocks.jsonl"), blocks_lines.join("\n") + "\n").unwrap();

    let raw_lines = [
        json!({
            "_fmt": "d1",
            "ts": 100.0,
            "path": "/v1/messages",
            "status": 200,
            "model": "claude-sonnet-4-6",
            "request": {
                "model": "claude-sonnet-4-6",
                "system": {"$s": "hs"},
                "tools": {"$t": "ht"},
                "messages": {"$mk": "kf0"}
            },
            "response": {"streaming": false, "body": {"content": [{"type": "text", "text": "ok"}]}},
            "usage": {"input_tokens": 100, "output_tokens": 20}
        })
        .to_string(),
        json!({
            "_fmt": "d1",
            "ts": 105.0,
            "path": "/v1/messages",
            "status": 200,
            "model": "claude-sonnet-4-6",
            "request": {
                "model": "claude-sonnet-4-6",
                "system": {"$s": "hs"},
                "tools": {"$t": "ht"},
                "messages": {"$md": ["kf0", 2, ["m2"]]}
            },
            "response": {"streaming": false, "body": {"content": [{"type": "text", "text": "ok2"}]}},
            "usage": {"input_tokens": 120, "output_tokens": 25}
        })
        .to_string(),
    ];
    fs::write(sdir.join("raw.jsonl"), raw_lines.join("\n") + "\n").unwrap();

    let decoded = decode_d1_file(&sdir).unwrap();
    assert_eq!(decoded.len(), 2);
    assert_eq!(decoded[0]["request"]["system"], "System prompt text");
    assert_eq!(decoded[0]["request"]["tools"][0]["name"], "Read");
    assert_eq!(
        decoded[0]["request"]["messages"].as_array().unwrap().len(),
        2
    );
    assert_eq!(
        decoded[1]["request"]["messages"].as_array().unwrap().len(),
        3
    );
    assert_eq!(decoded[1]["request"]["messages"][2]["content"], "Next");
}

#[test]
fn test_import_cost_xray_parity_and_o1_block_lookup() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("sessions");

    // 1. Anthropic cost-xray session
    let anth_dir = root.join("claude").join("sess-claude-1");
    fs::create_dir_all(&anth_dir).unwrap();
    let anth_raw = [
        json!({
            "ts": 1000.0,
            "host": "api.anthropic.com",
            "path": "/v1/messages",
            "status": 200,
            "model": "claude-sonnet-4-6",
            "request_headers": {"user-agent": "claude-cli/2.1"},
            "request": {
                "model": "claude-sonnet-4-6",
                "system": "You are Claude. Primary working directory: /app/demo",
                "tools": [{"name": "mcp__db__query", "input_schema": {"type": "object"}}],
                "messages": [{"role": "user", "content": format!("Query users with key {}", ["sk-", "ant-", "api03-1234567890abcdefghijkl"].concat())}]
            },
            "response": {"streaming": false, "body": {"content": [{"type": "text", "text": "Done"}]}},
            "usage": {"input_tokens": 200, "cache_read_input_tokens": 1000, "cache_creation_input_tokens": 300, "output_tokens": 100}
        })
        .to_string(),
    ];
    fs::write(anth_dir.join("raw.jsonl"), anth_raw.join("\n") + "\n").unwrap();

    // 2. Codex WS cost-xray session
    let codex_dir = root.join("codex").join("sess-codex-1");
    fs::create_dir_all(&codex_dir).unwrap();
    let codex_raw = [
        json!({
            "ts": 2000.0,
            "transport": "websocket",
            "host": "chatgpt.com",
            "path": "/backend-api/codex/responses",
            "from_client": true,
            "type": "response.create",
            "frame": {
                "type": "response.create",
                "model": "gpt-5",
                "instructions": "Codex helper",
                "input": [{"type": "message", "role": "user", "content": [{"type": "input_text", "text": "Fix bug"}]}]
            }
        })
        .to_string(),
        json!({
            "ts": 2001.0,
            "transport": "websocket",
            "host": "chatgpt.com",
            "path": "/backend-api/codex/responses",
            "from_client": false,
            "type": "response.completed",
            "frame": {
                "type": "response.completed",
                "response": {
                    "id": "r_ws_1",
                    "model": "gpt-5",
                    "output": [{"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "Fixed"}]}],
                    "usage": {"input_tokens": 1000, "output_tokens": 200, "input_tokens_details": {"cached_tokens": 600}}
                }
            }
        })
        .to_string(),
    ];
    fs::write(codex_dir.join("raw.jsonl"), codex_raw.join("\n") + "\n").unwrap();

    let store = Store::open_in_memory().unwrap();
    let pricing = PricingTable::default_embedded();
    let redactor = Redactor::new(true);
    let tc = TokenCounter::new();

    let st1 = import_sessions_dir(&root, &store, &pricing, &redactor, &tc).unwrap();
    assert_eq!(st1.sessions_scanned, 2);
    assert_eq!(st1.turns_imported, 2);
    assert_eq!(st1.turns_skipped, 0);

    // Verify exact USD parity for Claude Sonnet 4.6 (3/15/0.3/3.75 per 1M):
    // 200*3 + 1000*0.3 + 300*3.75 + 100*15 = (600 + 300 + 1125 + 1500) / 1e6 = 0.003525
    let detail = store.get_session_detail("sess-claude-1").unwrap().unwrap();
    assert!((detail.summary.total_usd - 0.003525).abs() < 1e-9);
    let cat_sum: f64 = detail.categories.iter().map(|c| c.usd).sum();
    assert!((cat_sum - detail.summary.total_usd).abs() < 1e-9);

    // O(1) block lookup returns redacted content
    let calls = store
        .drill_calls("sess-claude-1", "Messages", "user text", None)
        .unwrap();
    assert_eq!(calls.len(), 1);
    let bh = calls[0].block_hash.as_deref().unwrap();
    let text = store.get_block(bh).unwrap().unwrap();
    assert!(!text.contains("sk-ant-api03-12345"));
    assert!(text.contains("<redacted:anthropic_key>"));

    // Verify Codex WS parity (gpt-5: 1.25 in / 10 out / 0.125 cached):
    // 400*1.25 + 600*0.125 + 200*10 = (500 + 75 + 2000) / 1e6 = 0.002575
    let cdetail = store.get_session_detail("sess-codex-1").unwrap().unwrap();
    assert!((cdetail.summary.total_usd - 0.002575).abs() < 1e-9);

    // Idempotent second import skips already-imported turns
    let st2 = import_sessions_dir(&root, &store, &pricing, &redactor, &tc).unwrap();
    assert_eq!(st2.turns_imported, 0);
    assert_eq!(st2.turns_skipped, 2);
}

#[test]
fn test_concurrent_sqlite_writers_and_readers() {
    let tmp = tempfile::tempdir().unwrap();
    let db_path = tmp.path().join("concurrent.db");
    let _init = Store::open(&db_path).unwrap();

    let pricing = Arc::new(PricingTable::default_embedded());
    let redactor = Arc::new(Redactor::new(true));
    let tc = Arc::new(TokenCounter::new());

    let mut handles = Vec::new();
    for w in 0..4 {
        let p = db_path.clone();
        let pricing = Arc::clone(&pricing);
        let redactor = Arc::clone(&redactor);
        let tc = Arc::clone(&tc);
        handles.push(thread::spawn(move || {
            let store = Store::open(&p).unwrap();
            for i in 0..10 {
                let req = json!({
                    "model": "claude-sonnet-4-6",
                    "system": "System prompt",
                    "messages": [{"role": "user", "content": format!("Writer {w} turn {i}")}]
                });
                let resp = json!({
                    "content": [{"type": "text", "text": "Reply"}],
                    "usage": {"input_tokens": 1000, "output_tokens": 100}
                });
                let cap = RawCapture {
                    ts: 1000.0 + (w * 100 + i) as f64,
                    host: "api.anthropic.com".into(),
                    path: "/v1/messages".into(),
                    status: 200,
                    request_headers: vec![("x-session-id".into(), format!("sess-{w}"))],
                    response_content_type: "application/json".into(),
                    request_body: serde_json::to_vec(&req).unwrap(),
                    response_body: serde_json::to_vec(&resp).unwrap(),
                    connection_id: None,
                    ws_frames: None,
                };
                let parsed = parse_capture(&cap, None, &EmptyPriorLookup, &redactor, &tc).unwrap();
                store.ingest_turn(&parsed, &pricing).unwrap();
            }
        }));
    }

    for _ in 0..2 {
        let p = db_path.clone();
        handles.push(thread::spawn(move || {
            let store = Store::open(&p).unwrap();
            for _ in 0..20 {
                let sessions = store.list_sessions().unwrap();
                for s in &sessions {
                    let _ = store.get_session_detail(&s.id).unwrap();
                }
            }
        }));
    }

    for h in handles {
        h.join().unwrap();
    }

    let store = Store::open(&db_path).unwrap();
    let sessions = store.list_sessions().unwrap();
    assert_eq!(sessions.len(), 4);
    let total_turns: i64 = sessions.iter().map(|s| s.n_turns).sum();
    assert_eq!(total_turns, 40);
    // Each turn: (1000*3 + 100*15)/1e6 = 0.0045 -> 40 turns = 0.18
    let total_usd: f64 = sessions.iter().map(|s| s.total_usd).sum();
    assert!((total_usd - 0.18).abs() < 1e-6);
}

#[test]
fn test_retroactive_aux_demotion_does_not_emit_false_turn1_cache_break() {
    let store = Store::open_in_memory().unwrap();
    let pricing = PricingTable::default_embedded();
    let redactor = Redactor::new(true);
    let tc = TokenCounter::new();

    // Turn 0: lightweight aux Haiku title call with tiny static prompt (but wire input >= 2000)
    let aux_req = json!({
        "model": "claude-haiku-4-5",
        "system": "Title helper",
        "messages": [{"role": "user", "content": "Summarize thread"}]
    });
    let aux_resp = json!({
        "content": [{"type": "text", "text": "Thread title"}],
        "usage": {"input_tokens": 3_000, "cache_read_input_tokens": 0, "cache_creation_input_tokens": 0, "output_tokens": 12}
    });
    let cap0 = RawCapture {
        ts: 100.0,
        host: "api.anthropic.com".into(),
        path: "/v1/messages".into(),
        status: 200,
        request_headers: vec![("x-claude-code-session-id".into(), "retro-aux-sess".into())],
        response_content_type: "application/json".into(),
        request_body: serde_json::to_vec(&aux_req).unwrap(),
        response_body: serde_json::to_vec(&aux_resp).unwrap(),
        connection_id: None,
        ws_frames: None,
    };
    let p0 = parse_capture(&cap0, None, &EmptyPriorLookup, &redactor, &tc).unwrap();
    store.ingest_turn(&p0, &pricing).unwrap();

    // Turn 1: real main Opus call with large static scaffold (>10x larger than Turn 0)
    let big_sys = "You are Claude Code.\n".repeat(400);
    let main_req = json!({
        "model": "claude-opus-4-6",
        "system": big_sys,
        "messages": [{"role": "user", "content": "Fix auth bug"}]
    });
    let main_resp = json!({
        "content": [{"type": "text", "text": "Checking auth.rs"}],
        "usage": {"input_tokens": 500, "cache_read_input_tokens": 0, "cache_creation_input_tokens": 12_000, "output_tokens": 100}
    });
    let cap1 = RawCapture {
        ts: 105.0,
        host: "api.anthropic.com".into(),
        path: "/v1/messages".into(),
        status: 200,
        request_headers: vec![("x-claude-code-session-id".into(), "retro-aux-sess".into())],
        response_content_type: "application/json".into(),
        request_body: serde_json::to_vec(&main_req).unwrap(),
        response_body: serde_json::to_vec(&main_resp).unwrap(),
        connection_id: None,
        ws_frames: None,
    };
    let p1 = parse_capture(&cap1, None, &EmptyPriorLookup, &redactor, &tc).unwrap();
    let out1 = store.ingest_turn(&p1, &pricing).unwrap();
    assert!(
        out1.cache_break.is_none(),
        "Turn 1 falsely triggered cache break against retroactively demoted Turn 0 aux: {:?}",
        out1.cache_break
    );

    let detail = store.get_session_detail("retro-aux-sess").unwrap().unwrap();
    assert!(
        detail.diagnostics.cache_breaks.is_empty(),
        "expected no false cache breaks, got {:?}",
        detail.diagnostics.cache_breaks
    );
}
