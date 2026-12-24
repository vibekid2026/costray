use std::collections::HashMap;

use costray::adapters::{
    is_main_turn, parse_capture, EmptyPriorLookup, PriorHistoryLookup, PriorTurnState,
    ProviderKind, RawCapture, WrapHint,
};
use costray::events::{Bucket, Section, Zone};
use costray::redact::Redactor;
use costray::tokenizer::TokenCounter;
use serde_json::{json, Value};

struct MapPrior(HashMap<String, PriorTurnState>);

impl PriorHistoryLookup for MapPrior {
    fn find_prior_turn(&self, response_id: &str) -> Option<PriorTurnState> {
        self.0.get(response_id).cloned()
    }
}

#[test]
fn test_anthropic_sse_and_arbitrary_chunk_splits() {
    let redactor = Redactor::new(true);
    let tc = TokenCounter::new();

    let req = json!({
        "model": "claude-opus-4-6",
        "system": concat!(
            "You are Claude Code invoked in the following environment:\n",
            "Primary working directory: /workspace/my-rust-app\n",
            "The following skills are available:\n",
            "- brainstorming: Design before coding carefully\n",
            "# Rules\nBe concise."
        ),
        "tools": [
            {"name": "Read", "input_schema": {"type": "object"}},
            {"name": "mcp__github__search", "input_schema": {"type": "object"}}
        ],
        "messages": [
            {"role": "user", "content": "Phân tích repo này giúp tôi"},
            {
                "role": "assistant",
                "content": [
                    {"type": "thinking", "thinking": "Checking files", "signature": "sig123"},
                    {"type": "tool_use", "id": "tu_1", "name": "mcp__github__search", "input": {"q": "rust"}}
                ]
            },
            {
                "role": "user",
                "content": [
                    {"type": "tool_result", "tool_use_id": "tu_1", "content": format!("Found token {}", ["sk-", "ant-", "api03-1234567890abcdefghijkl"].concat())}
                ]
            }
        ]
    });

    // Simulate CRLF SSE with multi-byte UTF-8 and split JSON deltas
    let sse = concat!(
        "event: message_start\r\n",
        "data: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_1\",\"model\":\"claude-opus-4-6\",\"usage\":{\"input_tokens\":400,\"cache_read_input_tokens\":5000,\"cache_creation\":{\"ephemeral_5m_input_tokens\":600,\"ephemeral_1h_input_tokens\":400},\"output_tokens\":10}}}\r\n\r\n",
        "event: content_block_start\r\n",
        "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"thinking\",\"thinking\":\"\"}}\r\n\r\n",
        "event: content_block_delta\r\n",
        "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"thinking_delta\",\"thinking\":\"Suy luận \"}}\r\n\r\n",
        "event: content_block_delta\r\n",
        "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"thinking_delta\",\"thinking\":\"tiếng Việt 🚀\"}}\r\n\r\n",
        "event: content_block_delta\r\n",
        "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"signature_delta\",\"signature\":\"abc\"}}\r\n\r\n",
        "event: content_block_start\r\n",
        "data: {\"type\":\"content_block_start\",\"index\":1,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\r\n\r\n",
        "event: content_block_delta\r\n",
        "data: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"text_delta\",\"text\":\"Hoàn tất!\"}}\r\n\r\n",
        "event: content_block_start\r\n",
        "data: {\"type\":\"content_block_start\",\"index\":2,\"content_block\":{\"type\":\"tool_use\",\"id\":\"tu_2\",\"name\":\"Read\"}}\r\n\r\n",
        "event: content_block_delta\r\n",
        "data: {\"type\":\"content_block_delta\",\"index\":2,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"path\\\":\\\"\"}}\r\n\r\n",
        "event: content_block_delta\r\n",
        "data: {\"type\":\"content_block_delta\",\"index\":2,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"src/main.rs\\\"}\"}}\r\n\r\n",
        "event: message_delta\r\n",
        "data: {\"type\":\"message_delta\",\"usage\":{\"output_tokens\":250}}\r\n\r\n"
    );

    let capture = RawCapture {
        ts: 1700000000.0,
        host: "api.anthropic.com".into(),
        path: "/v1/messages".into(),
        status: 200,
        request_headers: vec![
            ("user-agent".into(), "claude-cli/2.1".into()),
            ("x-claude-code-session-id".into(), "sess-anth-1".into()),
            ("anthropic-beta".into(), "context-1m-2025-08-07".into()),
        ],
        response_content_type: "text/event-stream; charset=utf-8".into(),
        request_body: serde_json::to_vec(&req).unwrap(),
        response_body: sse.as_bytes().to_vec(),
        connection_id: None,
        ws_frames: None,
    };

    let parsed = parse_capture(&capture, None, &EmptyPriorLookup, &redactor, &tc)
        .expect("parsed anthropic SSE turn");

    assert_eq!(parsed.provider, ProviderKind::Anthropic);
    assert_eq!(parsed.session_id, "sess-anth-1");
    assert_eq!(parsed.agent, "claude");
    assert_eq!(parsed.project.as_deref(), Some("/workspace/my-rust-app"));
    assert_eq!(parsed.window_size, 1_000_000);
    assert_eq!(parsed.usage.fresh, 400);
    assert_eq!(parsed.usage.cached, 5000);
    assert_eq!(parsed.usage.rewrote, 1000);
    assert_eq!(parsed.usage.rewrote_1h, 400);
    assert_eq!(parsed.usage.output, 250);
    assert!((parsed.thinking_r - 0.39).abs() < 1e-9);

    // Skill ad carved into Static / Skills
    assert!(
        parsed
            .events
            .iter()
            .any(|e| e.section == Some(Section::Static)
                && e.skill.as_deref() == Some("brainstorming"))
    );
    // Output blocks reconstructed (thinking + text + tool_use)
    let out_events: Vec<_> = parsed
        .events
        .iter()
        .filter(|e| e.zone == Zone::Output)
        .collect();
    assert_eq!(out_events.len(), 3);
    assert_eq!(out_events[0].bucket, Bucket::Thinking);
    assert_eq!(out_events[1].bucket, Bucket::Text);
    assert_eq!(out_events[2].bucket, Bucket::ToolUse);
    assert_eq!(out_events[2].tool.as_deref(), Some("Read"));
    // Secret inside tool_result redacted before persisting in blocks
    assert!(parsed
        .blocks
        .iter()
        .all(|(_, text)| !text.contains("sk-ant-api03-12345")));
    assert!(parsed
        .blocks
        .iter()
        .any(|(_, text)| text.contains("<redacted:anthropic_key>")));
}

#[test]
fn test_openai_http_chat_completions_json_and_sse() {
    let redactor = Redactor::new(true);
    let tc = TokenCounter::new();

    // 1. Non-streaming JSON with cached_tokens + reasoning_tokens
    let req = json!({
        "model": "gpt-5",
        "tools": [{"type": "function", "function": {"name": "mcp__fs__read", "parameters": {}}}],
        "messages": [
            {"role": "system", "content": "You are a coding assistant."},
            {"role": "user", "content": "Explain Cargo.toml"}
        ]
    });
    let resp = json!({
        "id": "chatcmpl-1",
        "model": "gpt-5",
        "choices": [{
            "message": {
                "role": "assistant",
                "content": "Cargo.toml defines dependencies.",
                "tool_calls": [{"id": "call_1", "type": "function", "function": {"name": "mcp__fs__read", "arguments": "{\"path\":\"Cargo.toml\"}"}}]
            }
        }],
        "usage": {
            "prompt_tokens": 1000,
            "completion_tokens": 300,
            "prompt_tokens_details": {"cached_tokens": 700},
            "completion_tokens_details": {"reasoning_tokens": 120}
        }
    });
    let cap1 = RawCapture {
        ts: 100.0,
        host: "api.openai.com".into(),
        path: "/v1/chat/completions".into(),
        status: 200,
        request_headers: vec![("user-agent".into(), "opencode/1.0".into())],
        response_content_type: "application/json".into(),
        request_body: serde_json::to_vec(&req).unwrap(),
        response_body: serde_json::to_vec(&resp).unwrap(),
        connection_id: Some("c1".into()),
        ws_frames: None,
    };
    let p1 = parse_capture(&cap1, None, &EmptyPriorLookup, &redactor, &tc).unwrap();
    assert_eq!(p1.provider, ProviderKind::OpenAiChat);
    assert!(!p1.usage_estimated);
    assert_eq!(p1.usage.cached, 700);
    assert_eq!(p1.usage.fresh, 300);
    assert_eq!(p1.usage.output, 300);
    assert_eq!(p1.usage.output_reasoning, 120);

    // 2. Streaming SSE without stream_options.include_usage -> estimated usage, NOT dropped
    let sse = concat!(
        "data: {\"id\":\"chatcmpl-2\",\"model\":\"gpt-4o\",\"choices\":[{\"delta\":{\"role\":\"assistant\",\"content\":\"Hello \"}}]}\n\n",
        "data: {\"id\":\"chatcmpl-2\",\"model\":\"gpt-4o\",\"choices\":[{\"delta\":{\"content\":\"from SSE stream\"}}]}\n\n",
        "data: [DONE]\n\n"
    );
    let cap2 = RawCapture {
        ts: 101.0,
        host: "api.openai.com".into(),
        path: "/v1/chat/completions".into(),
        status: 200,
        request_headers: vec![],
        response_content_type: "text/event-stream".into(),
        request_body: serde_json::to_vec(&req).unwrap(),
        response_body: sse.as_bytes().to_vec(),
        connection_id: Some("c2".into()),
        ws_frames: None,
    };
    let p2 = parse_capture(&cap2, None, &EmptyPriorLookup, &redactor, &tc).unwrap();
    assert!(p2.usage_estimated);
    assert!(p2.usage.fresh > 0);
    assert!(p2.usage.output > 0);
}

#[test]
fn test_openai_responses_stateful_chaining_compaction_and_unseen_prior() {
    let redactor = Redactor::new(true);
    let tc = TokenCounter::new();

    // Turn 1 via WebSocket frames
    let frames_t1 = vec![
        json!({
            "type": "response.create",
            "model": "gpt-5-codex",
            "instructions": "You are Codex. working directory: /repo/codex-app",
            "tools": [{"type": "function", "name": "shell"}],
            "input": [{"type": "message", "role": "user", "content": [{"type": "input_text", "text": "List files"}]}]
        }),
        json!({
            "type": "response.completed",
            "response": {
                "id": "resp_1",
                "model": "gpt-5-codex",
                "output": [
                    {"type": "reasoning", "summary": [{"text": "thinking"}]},
                    {"type": "function_call", "call_id": "fc_1", "name": "shell", "arguments": "{\"cmd\":\"ls\"}"}
                ],
                "usage": {
                    "input_tokens": 500,
                    "output_tokens": 100,
                    "input_tokens_details": {"cached_tokens": 200},
                    "output_tokens_details": {"reasoning_tokens": 40}
                }
            }
        }),
    ];
    let cap1 = RawCapture {
        ts: 200.0,
        host: "chatgpt.com".into(),
        path: "/backend-api/codex/responses".into(),
        status: 200,
        request_headers: vec![("x-session-id".into(), "codex-sess-1".into())],
        response_content_type: "application/json".into(),
        request_body: vec![],
        response_body: vec![],
        connection_id: None,
        ws_frames: Some(frames_t1),
    };
    let p1 = parse_capture(&cap1, None, &EmptyPriorLookup, &redactor, &tc).unwrap();
    assert_eq!(p1.provider, ProviderKind::OpenAiResponses);
    assert_eq!(p1.agent, "codex");
    assert_eq!(p1.response_id.as_deref(), Some("resp_1"));
    assert_eq!(p1.project.as_deref(), Some("/repo/codex-app"));
    let carried: Vec<Value> =
        serde_json::from_str(p1.carried_messages_json.as_deref().unwrap()).unwrap();
    // Reasoning output excluded from carried history; user message + function_call retained
    assert_eq!(carried.len(), 2);

    // Turn 2 via HTTP /v1/responses referencing previous_response_id = "resp_1"
    let mut prior_map = HashMap::new();
    prior_map.insert(
        "resp_1".to_string(),
        PriorTurnState {
            session_id: "codex-sess-1".to_string(),
            carried_messages: carried,
        },
    );
    let prior = MapPrior(prior_map);

    let req_t2 = json!({
        "model": "gpt-5-codex",
        "previous_response_id": "resp_1",
        "instructions": "You are Codex.",
        "input": [{"type": "function_call_output", "call_id": "fc_1", "output": "Cargo.toml\nsrc/"}]
    });
    let resp_t2 = json!({
        "id": "resp_2",
        "model": "gpt-5-codex",
        "output": [{"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "Done"}]}],
        "usage": {"input_tokens": 700, "output_tokens": 50, "input_tokens_details": {"cached_tokens": 500}}
    });
    let cap2 = RawCapture {
        ts: 205.0,
        host: "api.openai.com".into(),
        path: "/v1/responses".into(),
        status: 200,
        request_headers: vec![],
        response_content_type: "application/json".into(),
        request_body: serde_json::to_vec(&req_t2).unwrap(),
        response_body: serde_json::to_vec(&resp_t2).unwrap(),
        connection_id: None,
        ws_frames: None,
    };
    let p2 = parse_capture(&cap2, None, &prior, &redactor, &tc).unwrap();
    // Inherited session_id from resp_1 + reconstructed prior messages (including tool call index -> tool = "shell")
    assert_eq!(p2.session_id, "codex-sess-1");
    assert!(p2
        .events
        .iter()
        .any(|e| e.bucket == Bucket::ToolResult && e.tool.as_deref() == Some("shell")));

    // Turn 3 with compaction resets history & sets compacted = true
    let req_compact = json!({
        "model": "gpt-5-codex",
        "previous_response_id": "resp_1",
        "input": [
            {"type": "compaction", "encrypted_content": "enc_blob_xyz"},
            {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "Continue"}]}
        ]
    });
    let cap3 = RawCapture {
        ts: 210.0,
        host: "api.openai.com".into(),
        path: "/v1/responses".into(),
        status: 200,
        request_headers: vec![],
        response_content_type: "application/json".into(),
        request_body: serde_json::to_vec(&req_compact).unwrap(),
        response_body: serde_json::to_vec(&resp_t2).unwrap(),
        connection_id: None,
        ws_frames: None,
    };
    let p3 = parse_capture(&cap3, None, &prior, &redactor, &tc).unwrap();
    assert!(p3.compacted);
    assert!(p3
        .events
        .iter()
        .any(|e| e.custom_label.as_deref() == Some("compaction")));

    // Turn 4 with unseen previous_response_id emits prior_unseen placeholder
    let req_unseen = json!({
        "model": "gpt-5-codex",
        "previous_response_id": "resp_never_seen",
        "input": [{"type": "message", "role": "user", "content": [{"type": "input_text", "text": "Hi"}]}]
    });
    let resp_big = json!({
        "id": "resp_4",
        "model": "gpt-5-codex",
        "output": [{"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "Hello"}]}],
        "usage": {"input_tokens": 50_000, "output_tokens": 20, "input_tokens_details": {"cached_tokens": 49_000}}
    });
    let cap4 = RawCapture {
        ts: 215.0,
        host: "api.openai.com".into(),
        path: "/v1/responses".into(),
        status: 200,
        request_headers: vec![],
        response_content_type: "application/json".into(),
        request_body: serde_json::to_vec(&req_unseen).unwrap(),
        response_body: serde_json::to_vec(&resp_big).unwrap(),
        connection_id: None,
        ws_frames: None,
    };
    let p4 = parse_capture(&cap4, None, &EmptyPriorLookup, &redactor, &tc).unwrap();
    let placeholder = p4
        .events
        .iter()
        .find(|e| e.custom_label.as_deref() == Some("prior_unseen"))
        .expect("unseen prior placeholder synthesized");
    assert!(placeholder.raw_tokens > 40_000);
}

#[test]
fn test_gemini_v1beta_and_v1internal_envelopes() {
    let redactor = Redactor::new(true);
    let tc = TokenCounter::new();

    let inner_req = json!({
        "systemInstruction": {"parts": [{"text": "You are Gemini CLI."}]},
        "tools": [{"functionDeclarations": [{"name": "mcp__git__status", "description": "git status"}]}],
        "contents": [
            {"role": "user", "parts": [{"text": "Check repo status"}]},
            {"role": "model", "parts": [{"functionCall": {"name": "mcp__git__status", "args": {}}}]},
            {"role": "user", "parts": [{"functionResponse": {"name": "mcp__git__status", "response": {"clean": true}}}]}
        ]
    });

    // 1. Standard v1beta SSE
    let sse_v1beta = concat!(
        "data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"thought\":true,\"text\":\"Let me inspect\"}]}}]}\n\n",
        "data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"Working tree clean.\"}]}}],\"usageMetadata\":{\"promptTokenCount\":2000,\"cachedContentTokenCount\":1500,\"candidatesTokenCount\":80,\"thoughtsTokenCount\":40}}\n\n"
    );
    let cap_beta = RawCapture {
        ts: 300.0,
        host: "generativelanguage.googleapis.com".into(),
        path: "/v1beta/models/gemini-2.5-pro:streamGenerateContent?alt=sse".into(),
        status: 200,
        request_headers: vec![],
        response_content_type: "text/event-stream".into(),
        request_body: serde_json::to_vec(&inner_req).unwrap(),
        response_body: sse_v1beta.as_bytes().to_vec(),
        connection_id: Some("g1".into()),
        ws_frames: None,
    };
    let pb = parse_capture(&cap_beta, None, &EmptyPriorLookup, &redactor, &tc).unwrap();
    assert_eq!(pb.provider, ProviderKind::Gemini);
    assert_eq!(pb.model, "gemini-2.5-pro");
    assert_eq!(pb.usage.cached, 1500);
    assert_eq!(pb.usage.fresh, 500);
    assert_eq!(pb.usage.output, 120);
    assert_eq!(pb.usage.output_reasoning, 40);
    assert!(pb.events.iter().any(|e| e.zone == Zone::Input
        && e.section == Some(Section::Static)
        && e.tool.as_deref() == Some("mcp__git__status")));

    // 2. Gemini CLI v1internal wrapped envelope
    let wrapped_req = json!({
        "model": "gemini-3-pro-preview",
        "project": "demo-gcp-proj",
        "request": inner_req
    });
    let wrapped_sse = "data: {\"response\":{\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"All good!\"}]}}],\"usageMetadata\":{\"promptTokenCount\":1000,\"cachedContentTokenCount\":600,\"candidatesTokenCount\":50,\"thoughtsTokenCount\":20}}}\n\n";
    let cap_int = RawCapture {
        ts: 301.0,
        host: "cloudcode-pa.googleapis.com".into(),
        path: "/v1internal:streamGenerateContent?alt=sse".into(),
        status: 200,
        request_headers: vec![("user-agent".into(), "gemini-cli/0.9".into())],
        response_content_type: "text/event-stream".into(),
        request_body: serde_json::to_vec(&wrapped_req).unwrap(),
        response_body: wrapped_sse.as_bytes().to_vec(),
        connection_id: Some("g2".into()),
        ws_frames: None,
    };
    let pi = parse_capture(&cap_int, None, &EmptyPriorLookup, &redactor, &tc).unwrap();
    assert_eq!(pi.provider, ProviderKind::GeminiInternal);
    assert_eq!(pi.agent, "gemini");
    assert_eq!(pi.model, "gemini-3-pro-preview");
    assert_eq!(pi.usage.cached, 600);
    assert_eq!(pi.usage.fresh, 400);
    assert_eq!(pi.usage.output, 70);
    assert_eq!(pi.usage.output_reasoning, 20);
}

#[test]
fn test_session_correlation_and_is_main_threshold() {
    let redactor = Redactor::new(true);
    let tc = TokenCounter::new();
    assert!(!is_main_turn(499.0, 1000.0));
    assert!(is_main_turn(500.0, 1000.0));
    assert!(is_main_turn(0.0, 0.0));

    let req = json!({
        "model": "claude-haiku-4-5",
        "metadata": {"user_id": "{\"session_id\":\"from-body-meta\"}"},
        "messages": [{"role": "user", "content": "Title this chat"}]
    });
    let resp = json!({
        "id": "msg_h",
        "content": [{"type": "text", "text": "Chat Title"}],
        "usage": {"input_tokens": 30, "output_tokens": 5}
    });

    // Body metadata wins over WrapHint when no header present
    let hint = WrapHint {
        cmd_name: Some("claude".into()),
        cwd: Some("/home/dev/proj".into()),
        default_session_id: Some("wrap-default".into()),
    };
    let cap = RawCapture {
        ts: 400.0,
        host: "api.anthropic.com".into(),
        path: "/v1/messages".into(),
        status: 200,
        request_headers: vec![],
        response_content_type: "application/json".into(),
        request_body: serde_json::to_vec(&req).unwrap(),
        response_body: serde_json::to_vec(&resp).unwrap(),
        connection_id: Some("conn-1".into()),
        ws_frames: None,
    };
    let parsed = parse_capture(&cap, Some(&hint), &EmptyPriorLookup, &redactor, &tc).unwrap();
    assert_eq!(parsed.session_id, "from-body-meta");
    assert_eq!(parsed.project.as_deref(), Some("/home/dev/proj"));

    // Without metadata or header, WrapHint default_session_id is used
    let req_plain = json!({
        "model": "claude-haiku-4-5",
        "messages": [{"role": "user", "content": "Hello"}]
    });
    let cap2 = RawCapture {
        request_body: serde_json::to_vec(&req_plain).unwrap(),
        ..cap.clone()
    };
    let p2 = parse_capture(&cap2, Some(&hint), &EmptyPriorLookup, &redactor, &tc).unwrap();
    assert_eq!(p2.session_id, "wrap-default");

    // Without WrapHint either, falls back to conn-<id> then flow-<uuid>
    let p3 = parse_capture(&cap2, None, &EmptyPriorLookup, &redactor, &tc).unwrap();
    assert_eq!(p3.session_id, "conn-conn-1");

    let cap4 = RawCapture {
        connection_id: None,
        ..cap2
    };
    let p4 = parse_capture(&cap4, None, &EmptyPriorLookup, &redactor, &tc).unwrap();
    assert!(p4.session_id.starts_with("flow-"));
}

#[test]
fn test_openai_chat_sse_redacts_secrets_split_across_deltas() {
    let redactor = Redactor::new(true);
    let tc = TokenCounter::new();
    let req = json!({
        "model": "gpt-4o",
        "messages": [{"role": "user", "content": "Print env"}]
    });
    // Secret split across two SSE content deltas AND across two tool_call argument deltas
    let sse = concat!(
        "data: {\"id\":\"c1\",\"model\":\"gpt-4o\",\"choices\":[{\"delta\":{\"role\":\"assistant\",\"content\":\"Key: sk-ant-\"}}]}\n\n",
        "data: {\"id\":\"c1\",\"model\":\"gpt-4o\",\"choices\":[{\"delta\":{\"content\":\"api03-ABCDEFGH1234567890abcdef\"}}]}\n\n",
        "data: {\"id\":\"c1\",\"model\":\"gpt-4o\",\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"tc1\",\"function\":{\"name\":\"Bash\",\"arguments\":\"{\\\"cmd\\\":\\\"export MY_API_KEY=\"}}]}}]}\n\n",
        "data: {\"id\":\"c1\",\"model\":\"gpt-4o\",\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"supersecret999\\\"}\"}}]}}]}\n\n",
        "data: [DONE]\n\n"
    );
    let cap = RawCapture {
        ts: 500.0,
        host: "api.openai.com".into(),
        path: "/v1/chat/completions".into(),
        status: 200,
        request_headers: vec![],
        response_content_type: "text/event-stream".into(),
        request_body: serde_json::to_vec(&req).unwrap(),
        response_body: sse.as_bytes().to_vec(),
        connection_id: Some("sse-split".into()),
        ws_frames: None,
    };
    let parsed = parse_capture(&cap, None, &EmptyPriorLookup, &redactor, &tc).unwrap();
    for (_, content) in &parsed.blocks {
        assert!(
            !content.contains("api03-ABCDEFGH1234567890abcdef"),
            "split Anthropic key leaked in SSE block: {content}"
        );
        assert!(
            !content.contains("supersecret999"),
            "split env secret leaked in tool_call arguments: {content}"
        );
    }
    assert!(
        parsed
            .blocks
            .iter()
            .any(|(_, c)| c.contains("<redacted:anthropic_key>")),
        "expected redacted anthropic key marker in blocks: {:?}",
        parsed.blocks
    );
}

#[test]
fn test_openai_responses_custom_tool_call_reads_input_field() {
    let redactor = Redactor::new(true);
    let tc = TokenCounter::new();
    let req = json!({
        "model": "gpt-5-codex",
        "instructions": "You are Codex. working directory: C:\\Users\\dev\\my-app",
        "input": [{"type": "message", "role": "user", "content": [{"type": "input_text", "text": "Patch main.rs"}]}]
    });
    let resp = json!({
        "id": "resp_custom_1",
        "model": "gpt-5-codex",
        "output": [
            {
                "type": "custom_tool_call",
                "call_id": "call_patch_1",
                "name": "apply_patch",
                "input": "*** Begin Patch\n*** Update File: src/main.rs\n+println!(\"hello\");\n*** End Patch"
            }
        ],
        "usage": {"input_tokens": 500, "output_tokens": 120}
    });
    let cap = RawCapture {
        ts: 510.0,
        host: "api.openai.com".into(),
        path: "/v1/responses".into(),
        status: 200,
        request_headers: vec![],
        response_content_type: "application/json".into(),
        request_body: serde_json::to_vec(&req).unwrap(),
        response_body: serde_json::to_vec(&resp).unwrap(),
        connection_id: None,
        ws_frames: None,
    };
    let parsed = parse_capture(&cap, None, &EmptyPriorLookup, &redactor, &tc).unwrap();
    // Important #9: Windows drive-letter CWD extracted cleanly
    assert_eq!(parsed.project.as_deref(), Some("C:\\Users\\dev\\my-app"));
    // Important #8: custom_tool_call reads `input` field so raw_tokens > 0 and block holds patch text
    let patch_ev = parsed
        .events
        .iter()
        .find(|e| e.tool.as_deref() == Some("apply_patch"))
        .expect("apply_patch event present");
    assert!(
        patch_ev.raw_tokens > 5,
        "custom_tool_call raw_tokens was {} (likely ignored `input` field)",
        patch_ev.raw_tokens
    );
    let bh = patch_ev.block_hash.as_deref().unwrap();
    let block_text = parsed
        .blocks
        .iter()
        .find(|(h, _)| h == bh)
        .map(|(_, c)| c.as_str())
        .unwrap_or("");
    assert!(
        block_text.contains("*** Begin Patch"),
        "custom_tool_call block missing input payload: {block_text}"
    );
}
