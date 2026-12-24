use costray::diagnostics::{
    analyze_session_bloat, detect_cache_break, CacheBreakKind, EventRowForDiag, TurnFingerprint,
};
use costray::events::{Bucket, Zone};
use costray::pricing::PricingTable;

fn fp(turn_idx: i64, ts: f64, cached: u64, rewrote: u64, fresh: u64) -> TurnFingerprint {
    TurnFingerprint {
        turn_idx,
        ts,
        model: "claude-sonnet-4-6".into(),
        is_main: true,
        compacted: false,
        wire_cached: cached,
        wire_rewrote: rewrote,
        wire_fresh: fresh,
        system_hash: "sys-a".into(),
        tools_hash: "tools-a".into(),
        msg_hashes: vec!["m0".into(), "m1".into()],
        tool_names: vec!["Read".into(), "Bash".into()],
    }
}

#[test]
fn test_normal_anthropic_tail_growth_never_triggers_cache_break() {
    let pricing = PricingTable::default_embedded();
    let (rates, _) = pricing.resolve("claude-sonnet-4-6", 92_000);
    let prev = fp(1, 100.0, 75_000, 5_000, 0); // prev_prefix = 80_000
    let mut cur = fp(2, 110.0, 80_000, 12_000, 0); // 100% prior prefix hit + 12k new tail
    cur.msg_hashes.push("m2".into());

    assert!(detect_cache_break(&prev, &cur, &rates, rates.cache_write_5m).is_none());
}

#[test]
fn test_auxiliary_turn_never_triggers_cache_break() {
    let pricing = PricingTable::default_embedded();
    let (rates, _) = pricing.resolve("claude-haiku-4-5", 200);
    let prev = fp(1, 100.0, 75_000, 5_000, 0);
    let mut aux = fp(2, 105.0, 0, 0, 200);
    aux.is_main = false;
    aux.model = "claude-haiku-4-5".into();
    aux.system_hash = "sys-haiku-title".into();

    assert!(detect_cache_break(&prev, &aux, &rates, rates.cache_write_5m).is_none());
}

#[test]
fn test_tool_schema_change_pinpoints_exact_mcp_tool_and_extra_usd() {
    let pricing = PricingTable::default_embedded();
    let (rates, _) = pricing.resolve("claude-sonnet-4-6", 50_000);
    let prev = fp(3, 100.0, 45_000, 5_000, 0); // prev_prefix = 50_000
    let mut cur = fp(4, 120.0, 10_000, 40_000, 0);
    cur.tools_hash = "tools-b".into();
    cur.tool_names.push("mcp__playwright__click".into());

    let cb = detect_cache_break(&prev, &cur, &rates, rates.cache_write_5m)
        .expect("tool schema cache break detected");
    assert_eq!(cb.kind, CacheBreakKind::ToolSchemaChanged);
    assert_eq!(cb.evicted_tokens, 40_000);
    assert!(cb.detail.contains("mcp__playwright__click"));
    let expected_usd = 40_000.0 * (rates.cache_write_5m - rates.cache_read) / 1_000_000.0;
    assert!((cb.extra_usd - expected_usd).abs() < 1e-9);
}

#[test]
fn test_all_other_root_causes_and_compaction() {
    let pricing = PricingTable::default_embedded();
    let (rates, _) = pricing.resolve("claude-sonnet-4-6", 50_000);
    let prev = fp(1, 100.0, 40_000, 10_000, 0); // prev_prefix = 50_000

    // ModelSwitched
    let mut c_model = fp(2, 110.0, 0, 50_000, 0);
    c_model.model = "claude-opus-4-6".into();
    assert_eq!(
        detect_cache_break(&prev, &c_model, &rates, rates.cache_write_5m)
            .unwrap()
            .kind,
        CacheBreakKind::ModelSwitched
    );

    // SystemPromptChanged
    let mut c_sys = fp(2, 110.0, 0, 50_000, 0);
    c_sys.system_hash = "sys-mutated".into();
    assert_eq!(
        detect_cache_break(&prev, &c_sys, &rates, rates.cache_write_5m)
            .unwrap()
            .kind,
        CacheBreakKind::SystemPromptChanged
    );

    // HistoryMutated
    let mut c_hist = fp(2, 110.0, 10_000, 40_000, 0);
    c_hist.msg_hashes[1] = "m1-edited".into();
    let cb_hist = detect_cache_break(&prev, &c_hist, &rates, rates.cache_write_5m).unwrap();
    assert_eq!(cb_hist.kind, CacheBreakKind::HistoryMutated);
    assert!(cb_hist.detail.contains("1"));

    // CacheTtlExpired (dt = 360s)
    let c_ttl = fp(2, 460.0, 0, 50_000, 0);
    assert_eq!(
        detect_cache_break(&prev, &c_ttl, &rates, rates.cache_write_5m)
            .unwrap()
            .kind,
        CacheBreakKind::CacheTtlExpired
    );

    // ProviderCacheEviction (dt = 30s, hashes identical)
    let c_evict = fp(2, 130.0, 0, 50_000, 0);
    assert_eq!(
        detect_cache_break(&prev, &c_evict, &rates, rates.cache_write_5m)
            .unwrap()
            .kind,
        CacheBreakKind::ProviderCacheEviction
    );

    // IntentionalCompaction
    let mut c_comp = fp(2, 130.0, 0, 15_000, 0);
    c_comp.compacted = true;
    let cb_comp = detect_cache_break(&prev, &c_comp, &rates, rates.cache_write_5m).unwrap();
    assert_eq!(cb_comp.kind, CacheBreakKind::IntentionalCompaction);
    assert_eq!(cb_comp.extra_usd, 0.0);
}

#[test]
fn test_unused_mcp_and_lingering_tool_result_advisor() {
    let mut rows = Vec::new();
    for turn in 0..5 {
        // Unused MCP server "unused" present every turn
        rows.push(EventRowForDiag {
            turn_idx: turn,
            zone: Zone::Input,
            bucket: Bucket::Schema,
            tool: Some("mcp__unused__foo".into()),
            mcp_server: Some("unused".into()),
            block_hash: Some("h-unused".into()),
            cal_tokens: 4_000.0,
            usd: 0.02,
        });
        // Used MCP server "used" present every turn
        rows.push(EventRowForDiag {
            turn_idx: turn,
            zone: Zone::Input,
            bucket: Bucket::Schema,
            tool: Some("mcp__used__bar".into()),
            mcp_server: Some("used".into()),
            block_hash: Some("h-used".into()),
            cal_tokens: 2_000.0,
            usd: 0.01,
        });
    }
    // Call mcp__used__bar once
    rows.push(EventRowForDiag {
        turn_idx: 1,
        zone: Zone::Output,
        bucket: Bucket::ToolUse,
        tool: Some("mcp__used__bar".into()),
        mcp_server: Some("used".into()),
        block_hash: Some("h-call".into()),
        cal_tokens: 50.0,
        usd: 0.001,
    });
    // Heavy lingering Read tool_result repeated across 4 turns
    for turn in 1..5 {
        rows.push(EventRowForDiag {
            turn_idx: turn,
            zone: Zone::Input,
            bucket: Bucket::ToolResult,
            tool: Some("Read".into()),
            mcp_server: None,
            block_hash: Some("h-big-read".into()),
            cal_tokens: 5_000.0,
            usd: 0.015,
        });
    }

    let diag = analyze_session_bloat(&rows);
    assert_eq!(diag.unused_mcp_servers.len(), 1);
    assert_eq!(diag.unused_mcp_servers[0].server, "unused");
    assert_eq!(diag.unused_mcp_servers[0].turns_present, 5);
    assert!((diag.unused_mcp_servers[0].wasted_usd - 0.10).abs() < 1e-9);

    assert_eq!(diag.lingering_tool_results.len(), 1);
    assert_eq!(diag.lingering_tool_results[0].tool, "Read");
    assert_eq!(diag.lingering_tool_results[0].turns_seen, 4);
    assert!((diag.lingering_tool_results[0].cumulative_usd - 0.06).abs() < 1e-9);
    assert!((diag.total_reclaimable_usd - 0.16).abs() < 1e-9);
}
