use serde_json::json;

use crate::adapters::{parse_capture, EmptyPriorLookup, RawCapture};
use crate::pricing::PricingTable;
use crate::redact::Redactor;
use crate::store::Store;
use crate::tokenizer::TokenCounter;

/// Seeds 3 realistic multi-agent demo sessions (Claude Code, Codex, Gemini CLI)
/// showcasing MCP tool schemas, an unused MCP server, a lingering heavy Read output,
/// an interleaved auxiliary Haiku turn, and a ToolSchemaChanged prompt cache break.
pub fn seed_demo_sessions(store: &Store, pricing: &PricingTable) -> anyhow::Result<usize> {
    let redactor = Redactor::new(true);
    let tc = TokenCounter::new();
    let now = chrono::Utc::now().timestamp() as f64;
    let mut imported_sessions = 0usize;

    // 1. Claude Code session (5 turns + 1 auxiliary Haiku call, cache break on turn 3, unused playwright MCP)
    let big_file_content = (0..180)
        .map(|i| format!("pub fn handler_{i}(req: Request) -> Response {{ /* router logic line {i} */ Response::ok() }}"))
        .collect::<Vec<_>>()
        .join("\n");

    let base_sys = concat!(
        "You are Claude Code invoked in the following environment:\n",
        "Primary working directory: /workspace/payments-api\n",
        "The following skills are available:\n",
        "- systematic-debugging: Find root cause before attempting fixes\n",
        "- test-driven-development: Write failing test first then minimal code\n",
        "# Guidelines\nBe concise and verify all tests."
    );
    let base_tools = vec![
        json!({"name": "Read", "description": "Read a file from disk", "input_schema": {"type": "object", "properties": {"path": {"type": "string"}}}}),
        json!({"name": "Edit", "description": "Edit a file on disk", "input_schema": {"type": "object", "properties": {"path": {"type": "string"}}}}),
        json!({"name": "mcp__github__search_code", "description": "Search GitHub repositories for code matches across organizations", "input_schema": {"type": "object", "properties": {"q": {"type": "string"}}}}),
        json!({"name": "mcp__postgres__query", "description": "Run read-only SQL queries against staging database schemas", "input_schema": {"type": "object", "properties": {"sql": {"type": "string"}}}}),
        json!({"name": "mcp__playwright__navigate", "description": "Launch headless browser and navigate to URL with full DOM snapshot and network tracing options", "input_schema": {"type": "object", "properties": {"url": {"type": "string"}}}}),
        json!({"name": "mcp__playwright__screenshot", "description": "Capture full page PNG screenshot with viewport configuration and element locator masks", "input_schema": {"type": "object", "properties": {"selector": {"type": "string"}}}}),
    ];

    let mut expanded_tools = base_tools.clone();
    expanded_tools.push(json!({
        "name": "mcp__playwright__click",
        "description": "Dynamically registered browser click action invalidating static tool prefix",
        "input_schema": {"type": "object", "properties": {"selector": {"type": "string"}}}
    }));

    type DemoTurn<'a> = (
        i64,
        f64,
        &'a str,
        &'a [serde_json::Value],
        serde_json::Value,
        serde_json::Value,
    );
    let empty_tools: Vec<serde_json::Value> = Vec::new();
    let claude_turns: Vec<DemoTurn<'_>> = vec![
        (
            0,
            now - 420.0,
            "claude-opus-4-6",
            &base_tools,
            json!([
                {"role": "user", "content": "Refactor retry backoff in payments-api and add idempotency tests"}
            ]),
            json!({
                "content": [
                    {"type": "thinking", "thinking": "Let me inspect the router file first.", "signature": "sig_t0"},
                    {"type": "tool_use", "id": "tu_read_1", "name": "Read", "input": {"path": "src/router.rs"}}
                ],
                "usage": {"input_tokens": 1_200, "cache_read_input_tokens": 0, "cache_creation_input_tokens": 42_000, "output_tokens": 420}
            }),
        ),
        (
            1,
            now - 390.0,
            "claude-opus-4-6",
            &base_tools,
            json!([
                {"role": "user", "content": "Refactor retry backoff in payments-api and add idempotency tests"},
                {"role": "assistant", "content": [{"type": "tool_use", "id": "tu_read_1", "name": "Read", "input": {"path": "src/router.rs"}}]},
                {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "tu_read_1", "content": big_file_content}]}
            ]),
            json!({
                "content": [
                    {"type": "tool_use", "id": "tu_gh_1", "name": "mcp__github__search_code", "input": {"q": "idempotency_key"}}
                ],
                "usage": {"input_tokens": 800, "cache_read_input_tokens": 43_000, "cache_creation_input_tokens": 6_200, "output_tokens": 310}
            }),
        ),
        // Auxiliary Haiku title-gen call (must NOT trigger false cache break!)
        (
            2,
            now - 385.0,
            "claude-haiku-4-5",
            &empty_tools,
            json!([{"role": "user", "content": "Summarize this conversation in 5 words"}]),
            json!({
                "content": [{"type": "text", "text": "Payments retry backoff refactor"}],
                "usage": {"input_tokens": 120, "cache_read_input_tokens": 0, "cache_creation_input_tokens": 0, "output_tokens": 12}
            }),
        ),
        (
            3,
            now - 340.0,
            "claude-opus-4-6",
            &base_tools,
            json!([
                {"role": "user", "content": "Refactor retry backoff in payments-api and add idempotency tests"},
                {"role": "assistant", "content": [{"type": "tool_use", "id": "tu_read_1", "name": "Read", "input": {"path": "src/router.rs"}}]},
                {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "tu_read_1", "content": big_file_content}]},
                {"role": "assistant", "content": [{"type": "tool_use", "id": "tu_gh_1", "name": "mcp__github__search_code", "input": {"q": "idempotency_key"}}]},
                {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "tu_gh_1", "content": "Found 3 matches in payments-sdk"}]}
            ]),
            json!({
                "content": [
                    {"type": "tool_use", "id": "tu_pg_1", "name": "mcp__postgres__query", "input": {"sql": "SELECT count(*) FROM idempotency_keys"}}
                ],
                "usage": {"input_tokens": 500, "cache_read_input_tokens": 49_800, "cache_creation_input_tokens": 1_800, "output_tokens": 280}
            }),
        ),
        // Turn 4: MCP playwright dynamically added a tool -> ToolSchemaChanged cache break!
        (
            4,
            now - 280.0,
            "claude-opus-4-6",
            &expanded_tools,
            json!([
                {"role": "user", "content": "Refactor retry backoff in payments-api and add idempotency tests"},
                {"role": "assistant", "content": [{"type": "tool_use", "id": "tu_read_1", "name": "Read", "input": {"path": "src/router.rs"}}]},
                {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "tu_read_1", "content": big_file_content}]},
                {"role": "assistant", "content": [{"type": "tool_use", "id": "tu_gh_1", "name": "mcp__github__search_code", "input": {"q": "idempotency_key"}}]},
                {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "tu_gh_1", "content": "Found 3 matches in payments-sdk"}]},
                {"role": "assistant", "content": [{"type": "tool_use", "id": "tu_pg_1", "name": "mcp__postgres__query", "input": {"sql": "SELECT count(*) FROM idempotency_keys"}}]},
                {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "tu_pg_1", "content": "count=14280"}]}
            ]),
            json!({
                "content": [
                    {"type": "text", "text": "Implemented exponential backoff with jitter and added 8 idempotency tests — all passing."}
                ],
                "usage": {"input_tokens": 900, "cache_read_input_tokens": 11_000, "cache_creation_input_tokens": 42_500, "output_tokens": 1_150}
            }),
        ),
    ];

    for (idx, ts, model, tools, msgs, resp) in claude_turns {
        let sys_val = if tools.is_empty() {
            "Title helper"
        } else {
            base_sys
        };
        let req = json!({
            "model": model,
            "system": sys_val,
            "tools": tools,
            "messages": msgs
        });
        let cap = RawCapture {
            ts,
            host: "api.anthropic.com".into(),
            path: "/v1/messages".into(),
            status: 200,
            request_headers: vec![
                ("user-agent".into(), "claude-cli/2.1".into()),
                (
                    "x-claude-code-session-id".into(),
                    "demo-claude-payments".into(),
                ),
            ],
            response_content_type: "application/json".into(),
            request_body: serde_json::to_vec(&req)?,
            response_body: serde_json::to_vec(&resp)?,
            connection_id: None,
            ws_frames: None,
        };
        if let Some(parsed) = parse_capture(&cap, None, &EmptyPriorLookup, &redactor, &tc) {
            let out = store.ingest_turn_with_idx(&parsed, pricing, Some(idx))?;
            if !out.skipped_duplicate && idx == 0 {
                imported_sessions += 1;
            }
        }
    }

    // 2. Codex GPT-5 session (2 turns via Responses API)
    let codex_t0 = RawCapture {
        ts: now - 200.0,
        host: "api.openai.com".into(),
        path: "/v1/responses".into(),
        status: 200,
        request_headers: vec![
            ("user-agent".into(), "codex-cli/1.8".into()),
            ("x-session-id".into(), "demo-codex-search".into()),
        ],
        response_content_type: "application/json".into(),
        request_body: serde_json::to_vec(&json!({
            "model": "gpt-5-codex",
            "instructions": "You are Codex. working directory: /workspace/search-index",
            "tools": [{"type": "function", "name": "shell"}, {"type": "function", "name": "mcp__docs__lookup"}],
            "input": [{"type": "message", "role": "user", "content": [{"type": "input_text", "text": "Optimize BM25 posting list SIMD intersection"}]}]
        }))?,
        response_body: serde_json::to_vec(&json!({
            "id": "demo_resp_1",
            "model": "gpt-5-codex",
            "output": [
                {"type": "function_call", "call_id": "c1", "name": "shell", "arguments": "{\"cmd\":\"cargo bench\"}"}
            ],
            "usage": {"input_tokens": 24_000, "output_tokens": 1_800, "input_tokens_details": {"cached_tokens": 18_000}, "output_tokens_details": {"reasoning_tokens": 1_200}}
        }))?,
        connection_id: None,
        ws_frames: None,
    };
    if let Some(p) = parse_capture(&codex_t0, None, store, &redactor, &tc) {
        let out = store.ingest_turn_with_idx(&p, pricing, Some(0))?;
        if !out.skipped_duplicate {
            imported_sessions += 1;
        }
    }

    let codex_t1 = RawCapture {
        ts: now - 160.0,
        host: "api.openai.com".into(),
        path: "/v1/responses".into(),
        status: 200,
        request_headers: vec![
            ("user-agent".into(), "codex-cli/1.8".into()),
            ("x-session-id".into(), "demo-codex-search".into()),
        ],
        response_content_type: "application/json".into(),
        request_body: serde_json::to_vec(&json!({
            "model": "gpt-5-codex",
            "previous_response_id": "demo_resp_1",
            "instructions": "You are Codex. working directory: /workspace/search-index",
            "tools": [{"type": "function", "name": "shell"}, {"type": "function", "name": "mcp__docs__lookup"}],
            "input": [{"type": "function_call_output", "call_id": "c1", "output": "bench intersect_simd ... 142 ns/iter (-68%)"}]
        }))?,
        response_body: serde_json::to_vec(&json!({
            "id": "demo_resp_2",
            "model": "gpt-5-codex",
            "output": [{"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "SIMD intersection is 3.1x faster with zero regressions."}]}],
            "usage": {"input_tokens": 28_500, "output_tokens": 950, "input_tokens_details": {"cached_tokens": 24_000}, "output_tokens_details": {"reasoning_tokens": 500}}
        }))?,
        connection_id: None,
        ws_frames: None,
    };
    if let Some(p) = parse_capture(&codex_t1, None, store, &redactor, &tc) {
        let _ = store.ingest_turn_with_idx(&p, pricing, Some(1))?;
    }

    // 3. Gemini CLI session (v1internal Google OAuth envelope)
    let gem_cap = RawCapture {
        ts: now - 60.0,
        host: "cloudcode-pa.googleapis.com".into(),
        path: "/v1internal:generateContent".into(),
        status: 200,
        request_headers: vec![
            ("user-agent".into(), "gemini-cli/0.9".into()),
            ("x-session-id".into(), "demo-gemini-frontend".into()),
        ],
        response_content_type: "application/json".into(),
        request_body: serde_json::to_vec(&json!({
            "model": "gemini-2.5-pro",
            "request": {
                "systemInstruction": {"parts": [{"text": "You are Gemini CLI. working directory: /workspace/design-system"}]},
                "tools": [{"functionDeclarations": [{"name": "read_file", "description": "Read file"}, {"name": "mcp__figma__inspect", "description": "Inspect Figma frame tokens"}]}],
                "contents": [
                    {"role": "user", "parts": [{"text": "Audit Tailwind v4 theme tokens for dark mode contrast"}]}
                ]
            }
        }))?,
        response_body: serde_json::to_vec(&json!({
            "response": {
                "candidates": [{"content": {"role": "model", "parts": [
                    {"thought": true, "text": "Checking WCAG AA contrast ratios across semantic variables."},
                    {"text": "All 14 foreground/background token pairs pass WCAG AA (>= 4.5:1)."}
                ]}}],
                "usageMetadata": {"promptTokenCount": 36_000, "cachedContentTokenCount": 28_000, "candidatesTokenCount": 620, "thoughtsTokenCount": 480}
            }
        }))?,
        connection_id: None,
        ws_frames: None,
    };
    if let Some(p) = parse_capture(&gem_cap, None, &EmptyPriorLookup, &redactor, &tc) {
        let out = store.ingest_turn_with_idx(&p, pricing, Some(0))?;
        if !out.skipped_duplicate {
            imported_sessions += 1;
        }
    }

    Ok(imported_sessions.max(store.list_sessions()?.len()))
}
