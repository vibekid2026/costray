use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use serde::{Deserialize, Serialize};

use crate::events::{Bucket, Zone};
use crate::pricing::ModelPricing;

const MIN_PREFIX_FOR_BREAK: u64 = 2_000;
const MIN_EVICTED_TOKENS: u64 = 2_000;
const MIN_EVICTED_RATIO: f64 = 0.25;
const TTL_5M_SECS: f64 = 300.0;
const LINGERING_MIN_TOKENS: f64 = 3_000.0;
const LINGERING_MIN_TURNS: usize = 3;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CacheBreakKind {
    ModelSwitched,
    SystemPromptChanged,
    ToolSchemaChanged,
    HistoryMutated,
    CacheTtlExpired,
    ProviderCacheEviction,
    IntentionalCompaction,
}

impl CacheBreakKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::ModelSwitched => "model_switched",
            Self::SystemPromptChanged => "system_prompt_changed",
            Self::ToolSchemaChanged => "tool_schema_changed",
            Self::HistoryMutated => "history_mutated",
            Self::CacheTtlExpired => "cache_ttl_expired",
            Self::ProviderCacheEviction => "provider_cache_eviction",
            Self::IntentionalCompaction => "intentional_compaction",
        }
    }

    pub fn from_db_str(s: &str) -> Option<Self> {
        match s {
            "model_switched" => Some(Self::ModelSwitched),
            "system_prompt_changed" => Some(Self::SystemPromptChanged),
            "tool_schema_changed" => Some(Self::ToolSchemaChanged),
            "history_mutated" => Some(Self::HistoryMutated),
            "cache_ttl_expired" => Some(Self::CacheTtlExpired),
            "provider_cache_eviction" => Some(Self::ProviderCacheEviction),
            "intentional_compaction" => Some(Self::IntentionalCompaction),
            _ => None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct TurnFingerprint {
    pub turn_idx: i64,
    pub ts: f64,
    pub model: String,
    pub is_main: bool,
    pub compacted: bool,
    pub wire_cached: u64,
    pub wire_rewrote: u64,
    pub wire_fresh: u64,
    pub system_hash: String,
    pub tools_hash: String,
    pub msg_hashes: Vec<String>,
    pub tool_names: Vec<String>,
}

impl TurnFingerprint {
    pub fn total_input(&self) -> u64 {
        self.wire_cached
            .saturating_add(self.wire_rewrote)
            .saturating_add(self.wire_fresh)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CacheBreak {
    pub turn_idx: i64,
    pub kind: CacheBreakKind,
    pub evicted_tokens: u64,
    pub extra_usd: f64,
    pub detail: String,
}

#[derive(Debug, Clone)]
pub struct EventRowForDiag {
    pub turn_idx: i64,
    pub zone: Zone,
    pub bucket: Bucket,
    pub tool: Option<String>,
    pub mcp_server: Option<String>,
    pub block_hash: Option<String>,
    pub cal_tokens: f64,
    pub usd: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UnusedMcpFinding {
    pub server: String,
    pub n_tools: usize,
    pub avg_schema_tokens: f64,
    pub turns_present: usize,
    pub wasted_usd: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LingeringToolFinding {
    pub tool: String,
    pub block_hash: String,
    pub avg_tokens: f64,
    pub turns_seen: usize,
    pub cumulative_usd: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CostDriverFinding {
    pub label: String,
    pub usd: f64,
    pub tokens: f64,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct SessionDiagnostics {
    pub cache_breaks: Vec<CacheBreak>,
    pub unused_mcp_servers: Vec<UnusedMcpFinding>,
    pub lingering_tool_results: Vec<LingeringToolFinding>,
    pub top_cost_drivers: Vec<CostDriverFinding>,
    pub total_reclaimable_usd: f64,
}

pub fn detect_cache_break(
    prev_main: &TurnFingerprint,
    cur: &TurnFingerprint,
    rates: &ModelPricing,
    blended_write_rate: f64,
) -> Option<CacheBreak> {
    if !prev_main.is_main || !cur.is_main {
        return None;
    }
    let prev_prefix = prev_main.total_input();
    if prev_prefix < MIN_PREFIX_FOR_BREAK {
        return None;
    }

    let evicted = prev_prefix.saturating_sub(cur.wire_cached);

    if cur.compacted {
        return Some(CacheBreak {
            turn_idx: cur.turn_idx,
            kind: CacheBreakKind::IntentionalCompaction,
            evicted_tokens: evicted,
            extra_usd: 0.0,
            detail: "Intentional context compaction reset carried history".to_string(),
        });
    }

    if evicted < MIN_EVICTED_TOKENS || (evicted as f64 / prev_prefix as f64) < MIN_EVICTED_RATIO {
        return None;
    }

    let (kind, detail) = classify_root_cause(prev_main, cur);

    let evicted_rewrote = evicted.min(cur.wire_rewrote);
    let evicted_fresh = evicted
        .saturating_sub(evicted_rewrote)
        .min(cur.wire_fresh);
    let write_delta = (blended_write_rate - rates.cache_read).max(0.0);
    let fresh_delta = (rates.input - rates.cache_read).max(0.0);
    let extra_usd = ((evicted_rewrote as f64 * write_delta)
        + (evicted_fresh as f64 * fresh_delta))
        .max(0.0)
        / 1_000_000.0;

    Some(CacheBreak {
        turn_idx: cur.turn_idx,
        kind,
        evicted_tokens: evicted,
        extra_usd,
        detail,
    })
}

fn classify_root_cause(
    prev: &TurnFingerprint,
    cur: &TurnFingerprint,
) -> (CacheBreakKind, String) {
    if !prev.model.is_empty() && !cur.model.is_empty() && prev.model != cur.model {
        return (
            CacheBreakKind::ModelSwitched,
            format!("Model switched from {} to {}", prev.model, cur.model),
        );
    }
    if prev.system_hash != cur.system_hash {
        return (
            CacheBreakKind::SystemPromptChanged,
            "System prompt content changed between turns".to_string(),
        );
    }
    if prev.tools_hash != cur.tools_hash {
        let prev_set: BTreeSet<&str> = prev.tool_names.iter().map(String::as_str).collect();
        let cur_set: BTreeSet<&str> = cur.tool_names.iter().map(String::as_str).collect();
        let added: Vec<&str> = cur_set.difference(&prev_set).copied().take(5).collect();
        let removed: Vec<&str> = prev_set.difference(&cur_set).copied().take(5).collect();
        let mut parts = Vec::new();
        if !added.is_empty() {
            parts.push(format!("added: {}", added.join(", ")));
        }
        if !removed.is_empty() {
            parts.push(format!("removed: {}", removed.join(", ")));
        }
        let detail = if parts.is_empty() {
            "Tool schema definitions modified".to_string()
        } else {
            format!("Tool schema changed ({})", parts.join("; "))
        };
        return (CacheBreakKind::ToolSchemaChanged, detail);
    }

    let check_len = prev.msg_hashes.len().min(cur.msg_hashes.len());
    for i in 0..check_len {
        if prev.msg_hashes[i] != cur.msg_hashes[i] {
            return (
                CacheBreakKind::HistoryMutated,
                format!("Earlier message prefix diverged at index {i}"),
            );
        }
    }
    if cur.msg_hashes.len() < prev.msg_hashes.len() {
        return (
            CacheBreakKind::HistoryMutated,
            format!(
                "Message history truncated from {} to {} items",
                prev.msg_hashes.len(),
                cur.msg_hashes.len()
            ),
        );
    }

    let dt = cur.ts - prev.ts;
    if dt >= TTL_5M_SECS {
        return (
            CacheBreakKind::CacheTtlExpired,
            format!("Prompt cache TTL expired after {:.0}s idle gap", dt),
        );
    }

    (
        CacheBreakKind::ProviderCacheEviction,
        format!(
            "Prefix unchanged ({:.0}s gap) — provider evicted cache entry",
            dt.max(0.0)
        ),
    )
}

#[derive(Default)]
struct McpSchemaAgg {
    tools: HashSet<String>,
    turns: HashSet<i64>,
    tokens_sum: f64,
    usd_sum: f64,
}

#[derive(Default)]
struct LingeringAgg {
    tool: String,
    turns: HashSet<i64>,
    tokens_sum: f64,
    usd_sum: f64,
    count: usize,
}

pub fn analyze_session_bloat(events: &[EventRowForDiag]) -> SessionDiagnostics {
    let mut mcp_schemas: BTreeMap<String, McpSchemaAgg> = BTreeMap::new();
    let mut used_mcp_servers: HashSet<String> = HashSet::new();
    let mut lingering: HashMap<String, LingeringAgg> = HashMap::new();
    let mut driver_totals: BTreeMap<String, (f64, f64)> = BTreeMap::new();

    for ev in events {
        // Track top cost drivers by tool or bucket label
        let driver_key = ev
            .mcp_server
            .as_ref()
            .map(|s| format!("mcp:{s}"))
            .or_else(|| ev.tool.clone())
            .unwrap_or_else(|| ev.bucket.as_str().to_string());
        let drv = driver_totals.entry(driver_key).or_insert((0.0, 0.0));
        drv.0 += ev.usd;
        drv.1 += ev.cal_tokens;

        if let Some(ref srv) = ev.mcp_server {
            if ev.bucket == Bucket::Schema && ev.zone == Zone::Input {
                let agg = mcp_schemas.entry(srv.clone()).or_default();
                if let Some(ref t) = ev.tool {
                    agg.tools.insert(t.clone());
                }
                agg.turns.insert(ev.turn_idx);
                agg.tokens_sum += ev.cal_tokens;
                agg.usd_sum += ev.usd;
            } else if matches!(ev.bucket, Bucket::ToolUse | Bucket::ToolResult) {
                used_mcp_servers.insert(srv.clone());
            }
        }

        if ev.zone == Zone::Input
            && ev.bucket == Bucket::ToolResult
            && ev.cal_tokens >= LINGERING_MIN_TOKENS
        {
            if let Some(ref bh) = ev.block_hash {
                let agg = lingering.entry(bh.clone()).or_default();
                if agg.tool.is_empty() {
                    agg.tool = ev.tool.clone().unwrap_or_else(|| "tool_result".to_string());
                }
                agg.turns.insert(ev.turn_idx);
                agg.tokens_sum += ev.cal_tokens;
                agg.usd_sum += ev.usd;
                agg.count += 1;
            }
        }
    }

    let mut unused_mcp_servers: Vec<UnusedMcpFinding> = mcp_schemas
        .into_iter()
        .filter(|(srv, _)| !used_mcp_servers.contains(srv))
        .map(|(server, agg)| {
            let turns = agg.turns.len().max(1);
            UnusedMcpFinding {
                server,
                n_tools: agg.tools.len(),
                avg_schema_tokens: agg.tokens_sum / (turns as f64),
                turns_present: agg.turns.len(),
                wasted_usd: agg.usd_sum,
            }
        })
        .collect();
    unused_mcp_servers.sort_by(|a, b| b.wasted_usd.total_cmp(&a.wasted_usd));

    let mut lingering_tool_results: Vec<LingeringToolFinding> = lingering
        .into_iter()
        .filter(|(_, agg)| agg.turns.len() >= LINGERING_MIN_TURNS)
        .map(|(block_hash, agg)| LingeringToolFinding {
            tool: agg.tool,
            block_hash,
            avg_tokens: agg.tokens_sum / (agg.count.max(1) as f64),
            turns_seen: agg.turns.len(),
            cumulative_usd: agg.usd_sum,
        })
        .collect();
    lingering_tool_results.sort_by(|a, b| b.cumulative_usd.total_cmp(&a.cumulative_usd));

    let mut top_cost_drivers: Vec<CostDriverFinding> = driver_totals
        .into_iter()
        .map(|(label, (usd, tokens))| CostDriverFinding { label, usd, tokens })
        .collect();
    top_cost_drivers.sort_by(|a, b| b.usd.total_cmp(&a.usd));
    top_cost_drivers.truncate(5);

    let total_reclaimable_usd = unused_mcp_servers.iter().map(|u| u.wasted_usd).sum::<f64>()
        + lingering_tool_results
            .iter()
            .map(|l| l.cumulative_usd)
            .sum::<f64>();

    SessionDiagnostics {
        cache_breaks: Vec::new(),
        unused_mcp_servers,
        lingering_tool_results,
        top_cost_drivers,
        total_reclaimable_usd,
    }
}
