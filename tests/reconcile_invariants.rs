use costray::events::{
    bucket_of, content_hash, detect_skill_ads, detect_skill_load, mcp_server, Bucket, RawEvent,
    Section, Usage, Zone,
};
use costray::pricing::{PricingStatus, PricingTable};
use costray::reconcile::{reconcile_turn, ReconcileInput};

fn ev(
    zone: Zone,
    section: Option<Section>,
    bucket: Bucket,
    tokens: u64,
    tool: Option<&str>,
    skill: Option<&str>,
    role: Option<&str>,
) -> RawEvent {
    RawEvent {
        zone,
        section,
        bucket,
        tool: tool.map(str::to_string),
        skill: skill.map(str::to_string),
        role: role.map(str::to_string),
        wire_type: None,
        call_id: None,
        block_hash: Some(content_hash(&format!("{tokens}-{:?}", bucket))),
        raw_tokens: tokens,
        custom_label: None,
    }
}

#[test]
fn test_conservation_laws_anthropic_with_thinking_and_mixed_cache_ttls() {
    let pricing = PricingTable::default_embedded();
    let usage = Usage {
        fresh: 1_500,
        cached: 12_000,
        rewrote: 4_000,
        rewrote_1h: 2_000,
        write_1h: false,
        output: 2_000,
        output_reasoning: 0,
        wire_cost_usd: None,
    };

    let events = vec![
        ev(
            Zone::Input,
            Some(Section::Static),
            Bucket::System,
            3_000,
            None,
            None,
            None,
        ),
        ev(
            Zone::Input,
            Some(Section::Static),
            Bucket::Schema,
            5_000,
            Some("mcp__github__search"),
            None,
            None,
        ),
        ev(
            Zone::Input,
            Some(Section::Messages),
            Bucket::Text,
            1_000,
            None,
            None,
            Some("user"),
        ),
        ev(
            Zone::Input,
            Some(Section::Messages),
            Bucket::Thinking,
            4_000,
            None,
            None,
            Some("assistant"),
        ),
        ev(
            Zone::Input,
            Some(Section::Messages),
            Bucket::ToolUse,
            500,
            Some("mcp__github__search"),
            None,
            Some("assistant"),
        ),
        ev(
            Zone::Input,
            Some(Section::Messages),
            Bucket::ToolResult,
            6_000,
            Some("mcp__github__search"),
            None,
            Some("user"),
        ),
        ev(
            Zone::Output,
            None,
            Bucket::Thinking,
            1_500,
            None,
            None,
            Some("assistant"),
        ),
        ev(
            Zone::Output,
            None,
            Bucket::Text,
            1_400,
            None,
            None,
            Some("assistant"),
        ),
    ];

    let rec = reconcile_turn(
        &ReconcileInput {
            model: "claude-sonnet-4-6".into(),
            usage: usage.clone(),
            events,
            thinking_r: 0.39,
            use_output_reasoning_anchor: false,
        },
        &pricing,
    );

    assert_eq!(rec.pricing_status, PricingStatus::Matched);
    assert_eq!(
        mcp_server(Some("mcp__github__search")).as_deref(),
        Some("github")
    );
    assert_eq!(bucket_of("server_tool_use"), Bucket::ToolUse);

    let sum_in: f64 = rec
        .events
        .iter()
        .filter(|e| e.raw.zone == Zone::Input)
        .map(|e| e.cal_tokens)
        .sum();
    let sum_out: f64 = rec
        .events
        .iter()
        .filter(|e| e.raw.zone == Zone::Output)
        .map(|e| e.cal_tokens)
        .sum();
    let sum_cut: f64 = rec
        .events
        .iter()
        .filter(|e| e.raw.zone == Zone::Input)
        .map(|e| e.cached + e.rewrote + e.fresh)
        .sum();
    let sum_usd: f64 = rec.events.iter().map(|e| e.usd).sum();
    let sum_cat_usd: f64 = rec.by_category.values().map(|v| v.usd).sum();
    let sum_cat_tool_usd: f64 = rec.by_cat_tool.values().map(|v| v.usd).sum();

    assert!((sum_in - usage.total_input() as f64).abs() < 1e-6);
    assert!((sum_out - usage.output as f64).abs() < 1e-6);
    assert!((sum_cut - usage.total_input() as f64).abs() < 1e-6);
    assert!((sum_usd - rec.bill_usd).abs() < 1e-9);
    assert!((sum_cat_usd - rec.bill_usd).abs() < 1e-9);
    assert!((sum_cat_tool_usd - rec.bill_usd).abs() < 1e-9);
    assert!(rec.by_mcp.contains_key("github"));

    // Verify blended 1h write rate (50% 1h -> 3.75 * 1.3 = 4.875)
    assert!((rec.blended_write_rate - 3.75 * 1.3).abs() < 1e-9);
}

#[test]
fn test_hidden_reasoning_synthesis_openai_gemini() {
    let pricing = PricingTable::default_embedded();
    let usage = Usage {
        fresh: 500,
        cached: 1_000,
        rewrote: 0,
        rewrote_1h: 0,
        write_1h: false,
        output: 1_500,
        output_reasoning: 1_200,
        wire_cost_usd: None,
    };
    let events = vec![
        ev(
            Zone::Input,
            Some(Section::Static),
            Bucket::System,
            1_500,
            None,
            None,
            None,
        ),
        ev(
            Zone::Output,
            None,
            Bucket::Text,
            300,
            None,
            None,
            Some("assistant"),
        ),
    ];

    let rec = reconcile_turn(
        &ReconcileInput {
            model: "gpt-5".into(),
            usage,
            events,
            thinking_r: 1.0,
            use_output_reasoning_anchor: true,
        },
        &pricing,
    );

    let hidden = rec
        .events
        .iter()
        .find(|e| e.raw.wire_type.as_deref() == Some("hidden_reasoning"))
        .expect("hidden reasoning event synthesized");
    assert_eq!(hidden.raw.zone, Zone::Output);
    assert_eq!(hidden.raw.bucket, Bucket::Thinking);
    assert!(hidden.raw.block_hash.is_none());
    assert!((hidden.cal_tokens - 1_200.0).abs() < 1e-6);

    let visible = rec
        .events
        .iter()
        .find(|e| e.raw.zone == Zone::Output && e.raw.bucket == Bucket::Text)
        .unwrap();
    assert!((visible.cal_tokens - 300.0).abs() < 1e-6);
}

#[test]
fn test_openrouter_wire_cost_override() {
    let pricing = PricingTable::default_embedded();
    let usage = Usage {
        fresh: 2_000,
        cached: 0,
        rewrote: 0,
        rewrote_1h: 0,
        write_1h: false,
        output: 500,
        output_reasoning: 0,
        wire_cost_usd: Some(0.1234),
    };
    let events = vec![
        ev(
            Zone::Input,
            Some(Section::Static),
            Bucket::System,
            2_000,
            None,
            None,
            None,
        ),
        ev(
            Zone::Output,
            None,
            Bucket::Text,
            500,
            None,
            None,
            Some("assistant"),
        ),
    ];
    let rec = reconcile_turn(
        &ReconcileInput {
            model: "openrouter/unknown-vendor-model".into(),
            usage,
            events,
            thinking_r: 1.0,
            use_output_reasoning_anchor: false,
        },
        &pricing,
    );
    assert_eq!(rec.pricing_status, PricingStatus::WireOverride);
    assert!((rec.bill_usd - 0.1234).abs() < 1e-9);
    let sum: f64 = rec.events.iter().map(|e| e.usd).sum();
    assert!((sum - 0.1234).abs() < 1e-9);
}

#[test]
fn test_degenerate_edge_cases_no_nan_or_panic() {
    let pricing = PricingTable::default_embedded();
    // 1. Empty events + zero usage
    let r1 = reconcile_turn(
        &ReconcileInput {
            model: "claude-opus-4-6".into(),
            usage: Usage::default(),
            events: vec![],
            thinking_r: 0.39,
            use_output_reasoning_anchor: false,
        },
        &pricing,
    );
    assert_eq!(r1.bill_usd, 0.0);

    // 2. Thinking exceeds wire_total, rewrote_1h > rewrote, unknown model
    let r2 = reconcile_turn(
        &ReconcileInput {
            model: "totally-unknown-model".into(),
            usage: Usage {
                fresh: 10,
                cached: 5,
                rewrote: 5,
                rewrote_1h: 500,
                write_1h: true,
                output: 10,
                output_reasoning: 999,
                wire_cost_usd: Some(f64::NAN),
            },
            events: vec![
                ev(
                    Zone::Input,
                    Some(Section::Messages),
                    Bucket::Thinking,
                    50_000,
                    None,
                    None,
                    None,
                ),
                ev(
                    Zone::Input,
                    Some(Section::Messages),
                    Bucket::Text,
                    0,
                    None,
                    None,
                    Some("user"),
                ),
            ],
            thinking_r: 1.0,
            use_output_reasoning_anchor: true,
        },
        &pricing,
    );
    assert_eq!(r2.pricing_status, PricingStatus::Unpriced);
    assert!(r2.bill_usd.is_finite() && r2.bill_usd >= 0.0);
    for e in &r2.events {
        assert!(e.cal_tokens.is_finite() && e.cal_tokens >= 0.0);
        assert!(e.usd.is_finite() && e.usd >= 0.0);
    }
}

#[test]
fn test_skill_ad_and_skill_load_detection() {
    let sys = "\
You are a helpful coding agent.
The following skills are available:
- brainstorming: Explore requirements and design before coding
* systematic-debugging — Root-cause analysis before fixing bugs
# Next Section
- not-a-skill: Should not be parsed after heading
";
    let ads = detect_skill_ads(sys);
    assert_eq!(ads.len(), 2);
    assert_eq!(ads[0].name, "brainstorming");
    assert_eq!(ads[1].name, "systematic-debugging");

    let loaded =
        detect_skill_load("Base directory for this skill: /opt/skills/brainstorming/\n# Content");
    assert_eq!(loaded.as_deref(), Some("brainstorming"));

    let ad_ev = ev(
        Zone::Input,
        Some(Section::Static),
        Bucket::Schema,
        50,
        Some("Skill"),
        Some("brainstorming"),
        None,
    );
    let cat = ad_ev.category();
    assert_eq!(
        (cat.group.as_str(), cat.label.as_str()),
        ("Static", "Skills")
    );

    let load_ev = ev(
        Zone::Input,
        Some(Section::Messages),
        Bucket::Text,
        200,
        Some("Skill"),
        Some("brainstorming"),
        Some("user"),
    );
    let lcat = load_ev.category();
    assert_eq!(
        (lcat.group.as_str(), lcat.label.as_str()),
        ("Messages", "Skill loads")
    );
}
