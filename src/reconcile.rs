use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::events::{mcp_server, Bucket, Category, RawEvent, Section, Usage, Zone};
use crate::pricing::{blended_cache_write_rate, ModelPricing, PricingStatus, PricingTable};

#[derive(Debug, Clone)]
pub struct ReconcileInput {
    pub model: String,
    pub usage: Usage,
    pub events: Vec<RawEvent>,
    pub thinking_r: f64,
    pub use_output_reasoning_anchor: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ReconciledEvent {
    pub raw: RawEvent,
    pub category: Category,
    pub mcp_server: Option<String>,
    pub cal_tokens: f64,
    pub cached: f64,
    pub rewrote: f64,
    pub fresh: f64,
    pub output: f64,
    pub cached_usd: f64,
    pub rewrote_usd: f64,
    pub fresh_usd: f64,
    pub output_usd: f64,
    pub usd: f64,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct RollupBucket {
    pub tokens: f64,
    pub usd: f64,
    pub cached: f64,
    pub rewrote: f64,
    pub fresh: f64,
    pub output: f64,
    pub cached_usd: f64,
    pub rewrote_usd: f64,
    pub fresh_usd: f64,
    pub output_usd: f64,
}

impl RollupBucket {
    fn add(&mut self, ev: &ReconciledEvent) {
        self.tokens += ev.cal_tokens;
        self.usd += ev.usd;
        self.cached += ev.cached;
        self.rewrote += ev.rewrote;
        self.fresh += ev.fresh;
        self.output += ev.output;
        self.cached_usd += ev.cached_usd;
        self.rewrote_usd += ev.rewrote_usd;
        self.fresh_usd += ev.fresh_usd;
        self.output_usd += ev.output_usd;
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ReconciledTurn {
    pub events: Vec<ReconciledEvent>,
    pub by_category: BTreeMap<Category, RollupBucket>,
    pub by_cat_tool: BTreeMap<(Category, String), RollupBucket>,
    pub by_mcp: BTreeMap<String, RollupBucket>,
    pub bill_usd: f64,
    pub rates: ModelPricing,
    pub blended_write_rate: f64,
    pub pricing_status: PricingStatus,
    pub static_input_tokens: f64,
}

fn calibrate(
    events: &[RawEvent],
    wire_total: u64,
    thinking_anchor: Option<f64>,
    thinking_r: f64,
) -> Vec<f64> {
    let n = events.len();
    if n == 0 || wire_total == 0 {
        return vec![0.0; n];
    }
    let total = wire_total as f64;
    let r = if thinking_r.is_finite() && thinking_r >= 0.0 {
        thinking_r
    } else {
        1.0
    };

    let is_think: Vec<bool> = events
        .iter()
        .map(|e| e.bucket == Bucket::Thinking)
        .collect();
    let think_count = is_think.iter().filter(|&&b| b).count();
    let non_think_count = n - think_count;
    let raw_think: u64 = events
        .iter()
        .zip(&is_think)
        .filter(|(_, &t)| t)
        .map(|(e, _)| e.raw_tokens)
        .sum();

    let think_total = if think_count == 0 {
        0.0
    } else if non_think_count == 0 {
        total
    } else {
        let base = match thinking_anchor {
            Some(a) if a.is_finite() && a >= 0.0 => a,
            _ => (raw_think as f64) * r,
        };
        if raw_think == 0 && thinking_anchor.is_none() {
            0.0
        } else {
            base.clamp(0.0, total)
        }
    };

    let remaining = (total - think_total).max(0.0);
    let raw_non_think: u64 = events
        .iter()
        .zip(&is_think)
        .filter(|(_, &t)| !t)
        .map(|(e, _)| e.raw_tokens)
        .sum();

    events
        .iter()
        .zip(&is_think)
        .map(|(e, &t)| {
            if t {
                if raw_think > 0 {
                    (e.raw_tokens as f64 / raw_think as f64) * think_total
                } else if think_count > 0 {
                    think_total / (think_count as f64)
                } else {
                    0.0
                }
            } else if raw_non_think > 0 {
                (e.raw_tokens as f64 / raw_non_think as f64) * remaining
            } else if non_think_count > 0 {
                remaining / (non_think_count as f64)
            } else {
                0.0
            }
        })
        .collect()
}

fn prefix_cache_cut(sizes: &[f64], cached: u64, rewrote: u64) -> Vec<(f64, f64, f64)> {
    let c_end = cached as f64;
    let w_end = (cached.saturating_add(rewrote)) as f64;
    let mut off = 0.0;
    let mut out = Vec::with_capacity(sizes.len());
    for &tok in sizes {
        let s = off;
        let e = off + tok;
        let c = (e.min(c_end) - s).max(0.0);
        let w = (e.min(w_end) - s.max(c_end)).max(0.0);
        let f = (e - s.max(w_end)).max(0.0);
        out.push((c, w, f));
        off = e;
    }
    out
}

pub fn reconcile_turn(input: &ReconcileInput, pricing: &PricingTable) -> ReconciledTurn {
    let mut inp: Vec<RawEvent> = Vec::new();
    let mut outp: Vec<RawEvent> = Vec::new();
    for ev in &input.events {
        match ev.zone {
            Zone::Input => inp.push(ev.clone()),
            Zone::Output => outp.push(ev.clone()),
        }
    }

    // Synthesize hidden reasoning event when provider bills reasoning tokens without visible thinking blocks.
    if input.usage.output_reasoning > 0 && !outp.iter().any(|e| e.bucket == Bucket::Thinking) {
        outp.insert(
            0,
            RawEvent {
                zone: Zone::Output,
                section: None,
                bucket: Bucket::Thinking,
                tool: None,
                skill: None,
                role: Some("assistant".to_string()),
                wire_type: Some("hidden_reasoning".to_string()),
                call_id: None,
                block_hash: None,
                raw_tokens: input.usage.output_reasoning,
                custom_label: None,
            },
        );
    }

    let total_in = input.usage.total_input();
    let cal_in = calibrate(&inp, total_in, None, input.thinking_r);
    let out_anchor = if input.use_output_reasoning_anchor && input.usage.output_reasoning > 0 {
        Some(input.usage.output_reasoning as f64)
    } else {
        None
    };
    let cal_out = calibrate(&outp, input.usage.output, out_anchor, input.thinking_r);
    let cut = prefix_cache_cut(&cal_in, input.usage.cached, input.usage.rewrote);

    let (rates, mut pricing_status) = pricing.resolve(&input.model, total_in);
    let blended_write = blended_cache_write_rate(
        rates.cache_write_5m,
        input.usage.rewrote,
        input.usage.rewrote_1h,
        input.usage.write_1h,
    );

    let r_in = rates.input / 1_000_000.0;
    let r_out = rates.output / 1_000_000.0;
    let r_cr = rates.cache_read / 1_000_000.0;
    let r_cw = blended_write / 1_000_000.0;

    let mut reconciled: Vec<ReconciledEvent> = Vec::with_capacity(inp.len() + outp.len());
    for ((raw, cal), (c, w, f)) in inp.into_iter().zip(cal_in).zip(cut) {
        let cu = c * r_cr;
        let wu = w * r_cw;
        let fu = f * r_in;
        let category = raw.category();
        let srv = mcp_server(raw.tool.as_deref());
        reconciled.push(ReconciledEvent {
            raw,
            category,
            mcp_server: srv,
            cal_tokens: cal,
            cached: c,
            rewrote: w,
            fresh: f,
            output: 0.0,
            cached_usd: cu,
            rewrote_usd: wu,
            fresh_usd: fu,
            output_usd: 0.0,
            usd: cu + wu + fu,
        });
    }

    for (raw, cal) in outp.into_iter().zip(cal_out) {
        let ou = cal * r_out;
        let category = raw.category();
        let srv = mcp_server(raw.tool.as_deref());
        reconciled.push(ReconciledEvent {
            raw,
            category,
            mcp_server: srv,
            cal_tokens: cal,
            cached: 0.0,
            rewrote: 0.0,
            fresh: 0.0,
            output: cal,
            cached_usd: 0.0,
            rewrote_usd: 0.0,
            fresh_usd: 0.0,
            output_usd: ou,
            usd: ou,
        });
    }

    // OpenRouter / provider exact wire cost override
    if let Some(wire_cost) = input.usage.wire_cost_usd {
        if wire_cost.is_finite() && wire_cost >= 0.0 {
            pricing_status = PricingStatus::WireOverride;
            let raw_sum: f64 = reconciled.iter().map(|e| e.usd).sum();
            if raw_sum > 0.0 {
                let scale = wire_cost / raw_sum;
                for e in &mut reconciled {
                    e.cached_usd *= scale;
                    e.rewrote_usd *= scale;
                    e.fresh_usd *= scale;
                    e.output_usd *= scale;
                    e.usd = e.cached_usd + e.rewrote_usd + e.fresh_usd + e.output_usd;
                }
            } else {
                let total_cal: f64 = reconciled.iter().map(|e| e.cal_tokens).sum();
                if total_cal > 0.0 {
                    for e in &mut reconciled {
                        let share = wire_cost * (e.cal_tokens / total_cal);
                        if e.raw.zone == Zone::Output {
                            e.output_usd = share;
                        } else if e.cal_tokens > 0.0 {
                            e.cached_usd = share * (e.cached / e.cal_tokens);
                            e.rewrote_usd = share * (e.rewrote / e.cal_tokens);
                            e.fresh_usd = share * (e.fresh / e.cal_tokens);
                        }
                        e.usd = share;
                    }
                }
            }
        }
    }

    let mut by_category: BTreeMap<Category, RollupBucket> = BTreeMap::new();
    let mut by_cat_tool: BTreeMap<(Category, String), RollupBucket> = BTreeMap::new();
    let mut by_mcp: BTreeMap<String, RollupBucket> = BTreeMap::new();
    let mut bill_usd = 0.0;
    let mut static_input_tokens = 0.0;

    for e in &reconciled {
        bill_usd += e.usd;
        if e.raw.zone == Zone::Input && e.raw.section == Some(Section::Static) {
            static_input_tokens += e.raw.raw_tokens as f64;
        }
        by_category.entry(e.category.clone()).or_default().add(e);
        let leaf = e
            .raw
            .skill
            .clone()
            .or_else(|| e.raw.tool.clone())
            .unwrap_or_else(|| "—".to_string());
        by_cat_tool
            .entry((e.category.clone(), leaf))
            .or_default()
            .add(e);
        if let Some(ref srv) = e.mcp_server {
            by_mcp.entry(srv.clone()).or_default().add(e);
        }
    }

    ReconciledTurn {
        events: reconciled,
        by_category,
        by_cat_tool,
        by_mcp,
        bill_usd,
        rates,
        blended_write_rate: blended_write,
        pricing_status,
        static_input_tokens,
    }
}
