use std::process::Command;
use std::sync::Arc;

use costray::demo::seed_demo_sessions;
use costray::pricing::PricingTable;
use costray::store::Store;
use costray::tui::app::AppState;
use costray::tui::render::draw;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::backend::TestBackend;
use ratatui::Terminal;
use serde_json::json;

fn key(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, KeyModifiers::NONE)
}

fn buffer_text(terminal: &Terminal<TestBackend>) -> String {
    let buf = terminal.backend().buffer();
    let mut s = String::new();
    for y in 0..buf.area.height {
        for x in 0..buf.area.width {
            s.push_str(buf[(x, y)].symbol());
        }
        s.push('\n');
    }
    s
}

#[test]
fn test_cli_demo_status_report_prices_inspect_flow() {
    let bin = env!("CARGO_BIN_EXE_costray");
    let tmp = tempfile::tempdir().unwrap();
    let db = tmp.path().join("test.db");

    // 1. costray demo
    let out = Command::new(bin)
        .args(["demo", "--db", db.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "demo failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    // 2. costray status
    let st = Command::new(bin)
        .args(["status", "--db", db.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(st.status.success());
    let st_txt = String::from_utf8_lossy(&st.stdout);
    assert!(st_txt.contains("Sessions"), "status output:\n{st_txt}");

    // 3. costray report --all --format md|json|csv
    let md = Command::new(bin)
        .args([
            "report",
            "--all",
            "--format",
            "md",
            "--db",
            db.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(md.status.success());
    let md_txt = String::from_utf8_lossy(&md.stdout);
    assert!(md_txt.contains("| Agent |"), "md output:\n{md_txt}");

    let js = Command::new(bin)
        .args([
            "report",
            "--all",
            "--format",
            "json",
            "--db",
            db.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(js.status.success());
    let parsed: serde_json::Value = serde_json::from_slice(&js.stdout).unwrap();
    let first_sid = parsed[0]["id"].as_str().unwrap().to_string();

    let csv = Command::new(bin)
        .args([
            "report",
            "--all",
            "--format",
            "csv",
            "--db",
            db.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(csv.status.success());
    let csv_txt = String::from_utf8_lossy(&csv.stdout);
    assert!(csv_txt.starts_with("session_id,agent,"));

    // 4. costray report <sid> --diagnostics --format md
    let diag = Command::new(bin)
        .args([
            "report",
            &first_sid,
            "--diagnostics",
            "--format",
            "md",
            "--db",
            db.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(diag.status.success());
    let diag_txt = String::from_utf8_lossy(&diag.stdout);
    assert!(diag_txt.contains("Diagnostics") || diag_txt.contains("Cache"));

    // 5. costray prices --model claude-opus-4-6
    let pr = Command::new(bin)
        .args(["prices", "--model", "claude-opus-4-6"])
        .output()
        .unwrap();
    assert!(pr.status.success());
    let pr_txt = String::from_utf8_lossy(&pr.stdout);
    assert!(pr_txt.contains("claude-opus-4-6") && pr_txt.contains("5.00"));

    // 6. costray inspect <cost-xray-fixture-dir> --format json
    let fx_dir = tmp.path().join("fx").join("claude").join("fx-sess-1");
    std::fs::create_dir_all(&fx_dir).unwrap();
    std::fs::write(
        fx_dir.join("raw.jsonl"),
        json!({
            "ts": 100.0,
            "path": "/v1/messages",
            "status": 200,
            "model": "claude-sonnet-4-6",
            "request": {"model": "claude-sonnet-4-6", "system": "Sys", "messages": [{"role": "user", "content": "Hi"}]},
            "response": {"streaming": false, "body": {"content": [{"type": "text", "text": "Hello"}]}},
            "usage": {"input_tokens": 500, "output_tokens": 50}
        })
        .to_string()
            + "\n",
    )
    .unwrap();
    let insp = Command::new(bin)
        .args(["inspect", fx_dir.to_str().unwrap(), "--format", "json"])
        .output()
        .unwrap();
    assert!(
        insp.status.success(),
        "inspect failed: {}",
        String::from_utf8_lossy(&insp.stderr)
    );
    let insp_val: serde_json::Value = serde_json::from_slice(&insp.stdout).unwrap();
    assert_eq!(insp_val["summary"]["id"], "fx-sess-1");
}

#[test]
fn test_tui_home_detail_drilldown_inspector_and_diagnostics_render() {
    let store = Arc::new(Store::open_in_memory().unwrap());
    let pricing = PricingTable::default_embedded();
    let count = seed_demo_sessions(&store, &pricing).unwrap();
    assert!(count >= 3);

    // Verify demo Claude session tracks Turn #4 as main (ignoring auxiliary Haiku Turn #2)
    // and detects the dynamic playwright tool addition as a ToolSchemaChanged cache break.
    let claude_detail = store
        .get_session_detail("demo-claude-payments")
        .unwrap()
        .expect("demo-claude-payments present");
    assert_eq!(
        claude_detail
            .latest_main_occupancy
            .as_ref()
            .map(|o| o.turn_idx),
        Some(4),
        "latest main turn should be Turn #4, not Turn #0"
    );
    assert_eq!(
        claude_detail.diagnostics.cache_breaks.len(),
        1,
        "expected 1 ToolSchemaChanged cache break in demo session, got {:?}",
        claude_detail.diagnostics.cache_breaks
    );
    assert_eq!(
        claude_detail.diagnostics.cache_breaks[0].kind,
        costray::diagnostics::CacheBreakKind::ToolSchemaChanged
    );

    let mut app = AppState::new(Arc::clone(&store), Some(5.0), None).unwrap();

    for (w, h) in [(80, 24), (140, 42)] {
        let backend = TestBackend::new(w, h);
        let mut terminal = Terminal::new(backend).unwrap();

        // Home screen render
        terminal.draw(|f| draw(f, &mut app)).unwrap();
        let home_txt = buffer_text(&terminal);
        assert!(home_txt.contains("costray"), "missing title on {w}x{h}");
        assert!(home_txt.contains('$'), "missing dollar amounts on {w}x{h}");

        // Sort toggle & search filter & clear
        app.handle_key(key(KeyCode::Char('s')));
        app.handle_key(key(KeyCode::Char('/')));
        app.handle_key(key(KeyCode::Char('c')));
        app.handle_key(key(KeyCode::Esc));
        terminal.draw(|f| draw(f, &mut app)).unwrap();

        // Row 0 = Agent (claude), Row 1 = Project (/workspace/payments-api), Row 2 = Session
        for _ in 0..2 {
            app.handle_key(key(KeyCode::Down));
        }
        app.handle_key(key(KeyCode::Enter));
        terminal.draw(|f| draw(f, &mut app)).unwrap();
        let detail_txt = buffer_text(&terminal);
        assert!(
            detail_txt.contains("Context Window") && detail_txt.contains("Cost Breakdown"),
            "expected detail screen on {w}x{h}, got:\n{detail_txt}"
        );

        // Expand category -> tool -> call and open Content Inspector modal
        app.handle_key(key(KeyCode::Enter));
        app.handle_key(key(KeyCode::Down));
        app.handle_key(key(KeyCode::Enter));
        app.handle_key(key(KeyCode::Down));
        app.handle_key(key(KeyCode::Enter));
        terminal.draw(|f| draw(f, &mut app)).unwrap();
        // Close inspector modal if open
        app.handle_key(key(KeyCode::Esc));

        // Switch to Diagnostics tab
        app.handle_key(key(KeyCode::Tab));
        terminal.draw(|f| draw(f, &mut app)).unwrap();
        let diag_txt = buffer_text(&terminal);
        assert!(
            diag_txt.contains("Cache")
                || diag_txt.contains("Savings")
                || diag_txt.contains("Diagnostics"),
            "expected diagnostics tab on {w}x{h}, got:\n{diag_txt}"
        );

        // Help overlay toggle
        app.handle_key(key(KeyCode::Char('?')));
        terminal.draw(|f| draw(f, &mut app)).unwrap();
        app.handle_key(key(KeyCode::Esc));

        // Return to Home for next terminal size iteration
        app.handle_key(key(KeyCode::Esc));
        app.handle_key(key(KeyCode::Home));
    }
}

#[test]
fn test_tui_poll_if_changed_same_store_and_ansi_sanitization() {
    use costray::adapters::{parse_capture, EmptyPriorLookup, RawCapture};
    use costray::redact::Redactor;
    use costray::tokenizer::TokenCounter;

    let store = Arc::new(Store::open_in_memory().unwrap());
    let pricing = PricingTable::default_embedded();
    let redactor = Redactor::new(true);
    let tc = TokenCounter::new();

    let mut app = AppState::new(Arc::clone(&store), None, None).unwrap();
    assert_eq!(app.sessions.len(), 0);
    app.poll_if_changed();
    assert_eq!(app.sessions.len(), 0);

    // Ingest a turn on the EXACT SAME Arc<Store> (simulating `costray proxy --tui`),
    // containing ANSI CSI and OSC terminal escape sequences in a tool result!
    let req = json!({
        "model": "claude-sonnet-4-6",
        "system": "System",
        "messages": [
            {"role": "user", "content": "Run test"},
            {"role": "assistant", "content": [{"type": "tool_use", "id": "t1", "name": "Bash", "input": {"cmd": "ls"}}]},
            {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "t1", "content": "\u{1b}[31mRED ALERT\u{1b}[0m \u{1b}]0;evil-title\u{07}safe text"}]}
        ]
    });
    let resp = json!({
        "content": [{"type": "text", "text": "Done"}],
        "usage": {"input_tokens": 500, "output_tokens": 50}
    });
    let cap = RawCapture {
        ts: 1700000000.0,
        host: "api.anthropic.com".into(),
        path: "/v1/messages".into(),
        status: 200,
        request_headers: vec![("x-session-id".into(), "live-tui-sess".into())],
        response_content_type: "application/json".into(),
        request_body: serde_json::to_vec(&req).unwrap(),
        response_body: serde_json::to_vec(&resp).unwrap(),
        connection_id: None,
        ws_frames: None,
    };
    let parsed = parse_capture(&cap, None, &EmptyPriorLookup, &redactor, &tc).unwrap();
    store.ingest_turn(&parsed, &pricing).unwrap();

    // Important #1: poll_if_changed MUST detect same-connection commit!
    app.poll_if_changed();
    assert_eq!(
        app.sessions.len(),
        1,
        "poll_if_changed failed to detect commit on shared Arc<Store>"
    );

    // Open session -> expand first category (Messages / system tool use+output) -> tool -> call -> Inspector modal
    app.handle_key(key(KeyCode::Down));
    app.handle_key(key(KeyCode::Down));
    app.handle_key(key(KeyCode::Enter));
    // Expand rows until inspector modal opens on the Bash tool_result call
    for _ in 0..8 {
        if app.inspector.is_some() {
            break;
        }
        app.handle_key(key(KeyCode::Enter));
        if app.inspector.is_none() {
            app.handle_key(key(KeyCode::Down));
        }
    }
    let modal = app.inspector.as_ref().expect("inspector modal should open");
    assert!(
        !modal.content.contains('\u{1b}'),
        "raw ESC byte leaked into TUI inspector modal: {:?}",
        modal.content
    );
    assert!(
        !modal.content.contains("evil-title"),
        "OSC sequence body leaked into TUI inspector modal: {:?}",
        modal.content
    );
}
