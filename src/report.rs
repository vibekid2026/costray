use std::fmt::Write;

use chrono::{DateTime, Utc};
use clap::ValueEnum;

use crate::store::{SessionDetail, SessionSummary};

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum ReportFormat {
    Table,
    #[value(alias = "md")]
    Markdown,
    Json,
    Csv,
}

pub fn format_tokens(n: f64) -> String {
    if n >= 1_000_000.0 {
        format!("{:.1}M", n / 1_000_000.0)
    } else if n >= 1_000.0 {
        format!("{:.1}k", n / 1_000.0)
    } else {
        format!("{:.0}", n)
    }
}

pub fn format_usd(u: f64) -> String {
    if u >= 1.0 {
        format!("${u:.2}")
    } else if u >= 0.01 {
        format!("${u:.3}")
    } else {
        format!("${u:.4}")
    }
}

pub fn format_ts(ts: f64) -> String {
    let secs = ts as i64;
    DateTime::<Utc>::from_timestamp(secs, 0)
        .map(|dt| dt.format("%Y-%m-%d %H:%M").to_string())
        .unwrap_or_else(|| "—".to_string())
}

fn csv_escape(s: &str) -> String {
    if s.contains([',', '"', '\n', '\r']) {
        format!("\"{}\"", s.replace('"', "\"\""))
    } else {
        s.to_string()
    }
}

pub fn render_global_report(sessions: &[SessionSummary], format: ReportFormat) -> String {
    match format {
        ReportFormat::Json => {
            serde_json::to_string_pretty(sessions).unwrap_or_else(|_| "[]".into())
        }
        ReportFormat::Csv => {
            let mut out = String::from(
                "session_id,agent,project,name,model,turns,cache_hit_pct,tokens,total_usd,last_seen\n",
            );
            for s in sessions {
                let _ = writeln!(
                    out,
                    "{},{},{},{},{},{},{:.1},{:.0},{:.6},{}",
                    csv_escape(&s.id),
                    csv_escape(&s.agent),
                    csv_escape(&s.project),
                    csv_escape(&s.name),
                    csv_escape(&s.model),
                    s.n_turns,
                    s.cache_hit_pct(),
                    s.total_tokens(),
                    s.total_usd,
                    csv_escape(&format_ts(s.last_seen)),
                );
            }
            out
        }
        ReportFormat::Markdown => {
            let mut out = String::new();
            let total_usd: f64 = sessions.iter().map(|s| s.total_usd).sum();
            let total_turns: i64 = sessions.iter().map(|s| s.n_turns).sum();
            let _ = writeln!(
                out,
                "## costray Summary — {} sessions · {} turns · **{}**\n",
                sessions.len(),
                total_turns,
                format_usd(total_usd)
            );
            out.push_str(
                "| Agent | Project | Session | Model | Turns | Cache % | Tokens | Cost |\n",
            );
            out.push_str(
                "|-------|---------|---------|-------|------:|--------:|-------:|-----:|\n",
            );
            for s in sessions {
                let label = if s.name.is_empty() { &s.id } else { &s.name };
                let _ = writeln!(
                    out,
                    "| {} | {} | {} | {} | {} | {:.1}% | {} | {} |",
                    s.agent,
                    s.project,
                    label.replace('|', "\\|"),
                    s.model,
                    s.n_turns,
                    s.cache_hit_pct(),
                    format_tokens(s.total_tokens()),
                    format_usd(s.total_usd),
                );
            }
            out
        }
        ReportFormat::Table => {
            let mut out = String::new();
            let total_usd: f64 = sessions.iter().map(|s| s.total_usd).sum();
            let _ = writeln!(
                out,
                "costray — {} sessions | Total: {}\n",
                sessions.len(),
                format_usd(total_usd)
            );
            let _ = writeln!(
                out,
                "{:<10} {:<24} {:<28} {:>5} {:>7} {:>8} {:>9}",
                "AGENT", "PROJECT", "SESSION", "TURNS", "CACHE", "TOKENS", "COST"
            );
            let _ = writeln!(out, "{}", "─".repeat(97));
            for s in sessions {
                let label = if s.name.is_empty() { &s.id } else { &s.name };
                let _ = writeln!(
                    out,
                    "{:<10} {:<24} {:<28} {:>5} {:>6.1}% {:>8} {:>9}",
                    truncate(&s.agent, 10),
                    truncate(&s.project, 24),
                    truncate(label, 28),
                    s.n_turns,
                    s.cache_hit_pct(),
                    format_tokens(s.total_tokens()),
                    format_usd(s.total_usd),
                );
            }
            out
        }
    }
}

pub fn render_session_report(
    detail: &SessionDetail,
    format: ReportFormat,
    include_diagnostics: bool,
) -> String {
    match format {
        ReportFormat::Json => serde_json::to_string_pretty(detail).unwrap_or_else(|_| "{}".into()),
        ReportFormat::Csv => {
            let mut out = String::from(
                "group,category,tokens,cached_usd,rewrote_usd,fresh_usd,output_usd,total_usd\n",
            );
            for c in &detail.categories {
                let _ = writeln!(
                    out,
                    "{},{},{:.1},{:.6},{:.6},{:.6},{:.6},{:.6}",
                    csv_escape(&c.group),
                    csv_escape(&c.label),
                    c.tokens,
                    c.cached_usd,
                    c.rewrote_usd,
                    c.fresh_usd,
                    c.output_usd,
                    c.usd
                );
            }
            out
        }
        ReportFormat::Markdown => {
            let s = &detail.summary;
            let mut out = String::new();
            let title = if s.name.is_empty() { &s.id } else { &s.name };
            let _ = writeln!(out, "## costray Report — `{title}`\n");
            let _ = writeln!(
                out,
                "- **Agent:** `{}` · **Model:** `{}` · **Project:** `{}`",
                s.agent, s.model, s.project
            );
            let _ = writeln!(
                out,
                "- **Turns:** {} · **Tokens:** {} · **Cache Hit:** {:.1}% · **Total Cost:** **{}**\n",
                s.n_turns,
                format_tokens(s.total_tokens()),
                s.cache_hit_pct(),
                format_usd(s.total_usd)
            );

            if let Some(ref occ) = detail.latest_main_occupancy {
                let pct = (occ.total_used / occ.window_size as f64) * 100.0;
                let _ = writeln!(
                    out,
                    "### Context Window (Turn #{}: {} / {} — {:.1}%)\n",
                    occ.turn_idx,
                    format_tokens(occ.total_used),
                    format_tokens(occ.window_size as f64),
                    pct
                );
                let _ = writeln!(
                    out,
                    "System `{}` · MCP Tools `{}` · Sys Tools `{}` · Messages `{}` · Thinking `{}` · Output `{}`\n",
                    format_tokens(occ.system_tokens),
                    format_tokens(occ.mcp_tools_tokens),
                    format_tokens(occ.system_tools_tokens),
                    format_tokens(occ.messages_tokens),
                    format_tokens(occ.thinking_tokens),
                    format_tokens(occ.output_tokens),
                );
            }

            out.push_str("### Cost Breakdown\n\n");
            out.push_str(
                "| Group | Category | Tokens | Cached | Write | Fresh | Output | Total |\n",
            );
            out.push_str(
                "|-------|----------|-------:|-------:|------:|------:|-------:|------:|\n",
            );
            for c in &detail.categories {
                let _ = writeln!(
                    out,
                    "| {} | {} | {} | {} | {} | {} | {} | **{}** |",
                    c.group,
                    c.label,
                    format_tokens(c.tokens),
                    format_usd(c.cached_usd),
                    format_usd(c.rewrote_usd),
                    format_usd(c.fresh_usd),
                    format_usd(c.output_usd),
                    format_usd(c.usd)
                );
            }

            if include_diagnostics {
                out.push_str("\n### Diagnostics & Savings\n\n");
                let d = &detail.diagnostics;
                if d.cache_breaks.is_empty() {
                    out.push_str("- **Prompt Cache Breaks:** None detected.\n");
                } else {
                    out.push_str("#### Prompt Cache Breaks\n");
                    for cb in &d.cache_breaks {
                        let _ = writeln!(
                            out,
                            "- **Turn #{}** (`{}`): evicted {} tokens (+{} extra) — {}",
                            cb.turn_idx,
                            cb.kind.as_str(),
                            format_tokens(cb.evicted_tokens as f64),
                            format_usd(cb.extra_usd),
                            cb.detail
                        );
                    }
                }
                if !d.unused_mcp_servers.is_empty() {
                    out.push_str("\n#### Unused MCP Servers\n");
                    for u in &d.unused_mcp_servers {
                        let _ = writeln!(
                            out,
                            "- **`{}`** ({} tools, ~{} tok/turn × {} turns, 0 calls) — wasted **{}**",
                            u.server,
                            u.n_tools,
                            format_tokens(u.avg_schema_tokens),
                            u.turns_present,
                            format_usd(u.wasted_usd)
                        );
                    }
                }
                if !d.lingering_tool_results.is_empty() {
                    out.push_str("\n#### Heavy Lingering Tool Results\n");
                    for l in &d.lingering_tool_results {
                        let _ = writeln!(
                            out,
                            "- **`{}`** (~{} tokens re-sent across {} turns) — cumulative **{}**",
                            l.tool,
                            format_tokens(l.avg_tokens),
                            l.turns_seen,
                            format_usd(l.cumulative_usd)
                        );
                    }
                }
                if d.total_reclaimable_usd > 0.0 {
                    let _ = writeln!(
                        out,
                        "\n> **Estimated Reclaimable Waste:** {}",
                        format_usd(d.total_reclaimable_usd)
                    );
                }
            }
            out
        }
        ReportFormat::Table => {
            let s = &detail.summary;
            let mut out = String::new();
            let title = if s.name.is_empty() { &s.id } else { &s.name };
            let _ = writeln!(
                out,
                "Session: {title} ({}) | Agent: {} | Model: {}",
                s.id, s.agent, s.model
            );
            let _ = writeln!(
                out,
                "Project: {} | Turns: {} | Cache Hit: {:.1}% | Total: {}\n",
                s.project,
                s.n_turns,
                s.cache_hit_pct(),
                format_usd(s.total_usd)
            );
            let _ = writeln!(
                out,
                "{:<10} {:<24} {:>8} {:>9} {:>9} {:>9} {:>9} {:>10}",
                "GROUP", "CATEGORY", "TOKENS", "CACHED", "WRITE", "FRESH", "OUTPUT", "TOTAL"
            );
            let _ = writeln!(out, "{}", "─".repeat(96));
            for c in &detail.categories {
                let _ = writeln!(
                    out,
                    "{:<10} {:<24} {:>8} {:>9} {:>9} {:>9} {:>9} {:>10}",
                    truncate(&c.group, 10),
                    truncate(&c.label, 24),
                    format_tokens(c.tokens),
                    format_usd(c.cached_usd),
                    format_usd(c.rewrote_usd),
                    format_usd(c.fresh_usd),
                    format_usd(c.output_usd),
                    format_usd(c.usd),
                );
            }
            if include_diagnostics {
                let d = &detail.diagnostics;
                out.push_str("\nDiagnostics & Savings:\n");
                for cb in &d.cache_breaks {
                    let _ = writeln!(
                        out,
                        "  [CACHE BREAK] Turn #{}: {} — evicted {} (+{}) — {}",
                        cb.turn_idx,
                        cb.kind.as_str(),
                        format_tokens(cb.evicted_tokens as f64),
                        format_usd(cb.extra_usd),
                        cb.detail
                    );
                }
                for u in &d.unused_mcp_servers {
                    let _ = writeln!(
                        out,
                        "  [UNUSED MCP]  {} ({} tools, {} turns, 0 calls) -> wasted {}",
                        u.server,
                        u.n_tools,
                        u.turns_present,
                        format_usd(u.wasted_usd)
                    );
                }
                for l in &d.lingering_tool_results {
                    let _ = writeln!(
                        out,
                        "  [BLOAT]       {} (~{} tok x {} turns) -> {}",
                        l.tool,
                        format_tokens(l.avg_tokens),
                        l.turns_seen,
                        format_usd(l.cumulative_usd)
                    );
                }
            }
            out
        }
    }
}

fn truncate(s: &str, max_chars: usize) -> String {
    let mut chars = s.chars();
    let taken: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() && max_chars > 1 {
        let mut t: String = s.chars().take(max_chars - 1).collect();
        t.push('…');
        t
    } else {
        taken
    }
}
