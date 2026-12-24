use std::collections::BTreeMap;
use std::path::Path;

use serde::{Deserialize, Serialize};

const MAX_RATE_PER_MILLION: f64 = 1_000_000.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PricingStatus {
    Matched,
    FamilyFallback,
    WireOverride,
    Unpriced,
}

impl PricingStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Matched => "matched",
            Self::FamilyFallback => "family_fallback",
            Self::WireOverride => "wire_override",
            Self::Unpriced => "unpriced",
        }
    }
}

/// USD per 1,000,000 tokens.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct ModelPricing {
    pub input: f64,
    pub output: f64,
    pub cache_read: f64,
    pub cache_write_5m: f64,
    pub window: u64,
    pub long_context_threshold: Option<u64>,
    pub long_context_input_mult: f64,
    pub long_context_output_mult: f64,
}

impl ModelPricing {
    pub const ZERO: Self = Self {
        input: 0.0,
        output: 0.0,
        cache_read: 0.0,
        cache_write_5m: 0.0,
        window: 200_000,
        long_context_threshold: None,
        long_context_input_mult: 1.0,
        long_context_output_mult: 1.0,
    };

    const fn anthropic(input: f64, output: f64, window: u64, long_ctx: bool) -> Self {
        Self {
            input,
            output,
            cache_read: input * 0.1,
            cache_write_5m: input * 1.25,
            window,
            long_context_threshold: if long_ctx { Some(200_000) } else { None },
            long_context_input_mult: if long_ctx { 2.0 } else { 1.0 },
            long_context_output_mult: if long_ctx { 1.5 } else { 1.0 },
        }
    }

    const fn openai(input: f64, output: f64, cache_read: f64, window: u64) -> Self {
        Self {
            input,
            output,
            cache_read,
            cache_write_5m: 0.0,
            window,
            long_context_threshold: None,
            long_context_input_mult: 1.0,
            long_context_output_mult: 1.0,
        }
    }

    const fn gemini(input: f64, output: f64, cache_read: f64, window: u64, long_ctx: bool) -> Self {
        Self {
            input,
            output,
            cache_read,
            cache_write_5m: 0.0,
            window,
            long_context_threshold: if long_ctx { Some(200_000) } else { None },
            long_context_input_mult: if long_ctx { 2.0 } else { 1.0 },
            long_context_output_mult: if long_ctx { 1.5 } else { 1.0 },
        }
    }

    fn apply_long_context(mut self, total_input_tokens: u64) -> Self {
        if let Some(thresh) = self.long_context_threshold {
            if total_input_tokens > thresh {
                self.input *= self.long_context_input_mult;
                self.cache_read *= self.long_context_input_mult;
                self.cache_write_5m *= self.long_context_input_mult;
                self.output *= self.long_context_output_mult;
            }
        }
        self
    }
}

#[derive(Debug, Deserialize)]
struct PricesToml {
    #[serde(default)]
    models: BTreeMap<String, TomlModelOverride>,
}

#[derive(Debug, Deserialize)]
struct TomlModelOverride {
    input: f64,
    output: f64,
    cache_read: Option<f64>,
    cache_write_5m: Option<f64>,
    window: Option<u64>,
    long_context_threshold: Option<u64>,
    long_context_input_mult: Option<f64>,
    long_context_output_mult: Option<f64>,
}

fn valid_rate(v: f64) -> Option<f64> {
    if v.is_finite() && (0.0..=MAX_RATE_PER_MILLION).contains(&v) {
        Some(v)
    } else {
        None
    }
}

fn valid_mult(v: f64) -> Option<f64> {
    if v.is_finite() && (0.0..=100.0).contains(&v) {
        Some(v)
    } else {
        None
    }
}

fn default_cache_mults(model: &str) -> (f64, f64) {
    let m = model.to_ascii_lowercase();
    if m.starts_with("gpt-")
        || m.starts_with("o1")
        || m.starts_with("o3")
        || m.starts_with("o4")
        || m.starts_with("chatgpt")
        || m.starts_with("codex")
        || m.contains("/gpt-")
    {
        (0.5, 0.0)
    } else if m.starts_with("gemini") || m.starts_with("deepseek") {
        (0.1, 0.0)
    } else {
        (0.1, 1.25)
    }
}

#[derive(Debug, Clone)]
pub struct PricingTable {
    models: BTreeMap<String, ModelPricing>,
}

impl PricingTable {
    pub fn default_embedded() -> Self {
        let entries: &[(&str, ModelPricing)] = &[
            // Anthropic Claude 4.x family (2025-2026)
            (
                "claude-opus-4-8",
                ModelPricing::anthropic(5.0, 25.0, 1_000_000, true),
            ),
            (
                "claude-opus-4-7",
                ModelPricing::anthropic(5.0, 25.0, 1_000_000, true),
            ),
            (
                "claude-opus-4-6",
                ModelPricing::anthropic(5.0, 25.0, 1_000_000, true),
            ),
            (
                "claude-opus-4-5",
                ModelPricing::anthropic(5.0, 25.0, 200_000, true),
            ),
            (
                "claude-opus-4-1",
                ModelPricing::anthropic(15.0, 75.0, 200_000, false),
            ),
            (
                "claude-opus-4",
                ModelPricing::anthropic(15.0, 75.0, 200_000, false),
            ),
            (
                "claude-4-opus",
                ModelPricing::anthropic(15.0, 75.0, 200_000, false),
            ),
            (
                "claude-sonnet-4-6",
                ModelPricing::anthropic(3.0, 15.0, 1_000_000, true),
            ),
            (
                "claude-sonnet-4-5",
                ModelPricing::anthropic(3.0, 15.0, 200_000, true),
            ),
            (
                "claude-sonnet-4",
                ModelPricing::anthropic(3.0, 15.0, 1_000_000, true),
            ),
            (
                "claude-4-sonnet",
                ModelPricing::anthropic(3.0, 15.0, 1_000_000, true),
            ),
            (
                "claude-haiku-4-5",
                ModelPricing::anthropic(1.0, 5.0, 200_000, false),
            ),
            (
                "claude-haiku-4",
                ModelPricing::anthropic(1.0, 5.0, 200_000, false),
            ),
            (
                "claude-fable-5",
                ModelPricing::anthropic(10.0, 50.0, 1_000_000, true),
            ),
            // Anthropic Claude 3.x family
            (
                "claude-3-7-sonnet",
                ModelPricing::anthropic(3.0, 15.0, 200_000, false),
            ),
            (
                "claude-3-5-sonnet",
                ModelPricing::anthropic(3.0, 15.0, 200_000, false),
            ),
            (
                "claude-3-5-haiku",
                ModelPricing::anthropic(0.8, 4.0, 200_000, false),
            ),
            (
                "claude-3-opus",
                ModelPricing::anthropic(15.0, 75.0, 200_000, false),
            ),
            (
                "claude-3-haiku",
                ModelPricing::anthropic(0.25, 1.25, 200_000, false),
            ),
            // OpenAI GPT-5 / Codex / o-series / GPT-4 family
            (
                "gpt-5.5-pro",
                ModelPricing::openai(30.0, 180.0, 3.0, 1_050_000),
            ),
            ("gpt-5.5", ModelPricing::openai(5.0, 30.0, 0.5, 1_050_000)),
            (
                "gpt-5.4-pro",
                ModelPricing::openai(30.0, 180.0, 3.0, 1_050_000),
            ),
            (
                "gpt-5.4-mini",
                ModelPricing::openai(0.75, 4.5, 0.075, 272_000),
            ),
            (
                "gpt-5.4-nano",
                ModelPricing::openai(0.2, 1.25, 0.02, 272_000),
            ),
            ("gpt-5.4", ModelPricing::openai(2.5, 15.0, 0.25, 1_050_000)),
            (
                "gpt-5.3-chat-latest",
                ModelPricing::openai(1.75, 14.0, 0.175, 128_000),
            ),
            (
                "gpt-5.2-pro",
                ModelPricing::openai(21.0, 168.0, 10.5, 272_000),
            ),
            ("gpt-5.2", ModelPricing::openai(1.75, 14.0, 0.175, 272_000)),
            ("gpt-5.1", ModelPricing::openai(1.25, 10.0, 0.125, 272_000)),
            ("gpt-5-pro", ModelPricing::openai(15.0, 120.0, 7.5, 128_000)),
            (
                "gpt-5-mini",
                ModelPricing::openai(0.25, 2.0, 0.025, 272_000),
            ),
            (
                "gpt-5-nano",
                ModelPricing::openai(0.05, 0.4, 0.005, 272_000),
            ),
            (
                "gpt-5-codex",
                ModelPricing::openai(1.25, 10.0, 0.125, 1_000_000),
            ),
            ("gpt-5", ModelPricing::openai(1.25, 10.0, 0.125, 272_000)),
            (
                "codex-mini-latest",
                ModelPricing::openai(1.5, 6.0, 0.375, 200_000),
            ),
            (
                "gpt-4.1-nano",
                ModelPricing::openai(0.1, 0.4, 0.025, 1_047_576),
            ),
            (
                "gpt-4.1-mini",
                ModelPricing::openai(0.4, 1.6, 0.1, 1_047_576),
            ),
            ("gpt-4.1", ModelPricing::openai(2.0, 8.0, 0.5, 1_047_576)),
            (
                "gpt-4o-mini",
                ModelPricing::openai(0.15, 0.6, 0.075, 128_000),
            ),
            ("gpt-4o", ModelPricing::openai(2.5, 10.0, 1.25, 128_000)),
            ("o4-mini", ModelPricing::openai(1.1, 4.4, 0.275, 200_000)),
            ("o3-mini", ModelPricing::openai(1.1, 4.4, 0.55, 200_000)),
            ("o3", ModelPricing::openai(2.0, 8.0, 0.5, 200_000)),
            ("o1", ModelPricing::openai(15.0, 60.0, 7.5, 200_000)),
            // Google Gemini 2.0 / 2.5 / 3.x family
            (
                "gemini-3.1-pro-preview",
                ModelPricing::gemini(2.0, 12.0, 0.2, 1_048_576, true),
            ),
            (
                "gemini-3.1-pro",
                ModelPricing::gemini(2.0, 12.0, 0.2, 1_048_576, true),
            ),
            (
                "gemini-3.1-flash-lite",
                ModelPricing::gemini(0.25, 1.5, 0.025, 1_048_576, false),
            ),
            (
                "gemini-3-pro-preview",
                ModelPricing::gemini(2.0, 12.0, 0.2, 1_048_576, true),
            ),
            (
                "gemini-3-pro",
                ModelPricing::gemini(2.0, 12.0, 0.2, 1_048_576, true),
            ),
            (
                "gemini-3-flash",
                ModelPricing::gemini(0.5, 3.0, 0.05, 1_048_576, false),
            ),
            (
                "gemini-2.5-pro",
                ModelPricing::gemini(1.25, 10.0, 0.125, 1_048_576, true),
            ),
            (
                "gemini-2.5-flash-lite",
                ModelPricing::gemini(0.1, 0.4, 0.01, 1_048_576, false),
            ),
            (
                "gemini-2.5-flash",
                ModelPricing::gemini(0.3, 2.5, 0.03, 1_048_576, false),
            ),
            (
                "gemini-2.0-flash-lite",
                ModelPricing::gemini(0.075, 0.3, 0.01875, 1_048_576, false),
            ),
            (
                "gemini-2.0-flash",
                ModelPricing::gemini(0.1, 0.4, 0.025, 1_048_576, false),
            ),
            // DeepSeek / Qwen / Kimi / Llama (common coding agents & OpenRouter)
            (
                "deepseek-chat",
                ModelPricing::openai(0.28, 0.42, 0.028, 131_072),
            ),
            (
                "deepseek-reasoner",
                ModelPricing::openai(0.28, 0.42, 0.028, 131_072),
            ),
            (
                "deepseek-r1",
                ModelPricing::openai(0.55, 2.19, 0.14, 131_072),
            ),
            (
                "deepseek-v3",
                ModelPricing::openai(0.28, 0.42, 0.028, 131_072),
            ),
            ("qwen3-coder", ModelPricing::openai(0.2, 0.8, 0.02, 262_144)),
            ("kimi-k2", ModelPricing::openai(0.6, 2.5, 0.15, 262_144)),
        ];

        let mut models = BTreeMap::new();
        for &(k, v) in entries {
            models.insert(k.to_string(), v);
        }
        Self { models }
    }

    pub fn load_with_overrides(path: Option<&Path>) -> Self {
        let mut table = Self::default_embedded();
        let Some(p) = path else {
            return table;
        };
        let Ok(content) = std::fs::read_to_string(p) else {
            return table;
        };
        let parsed = match toml::from_str::<PricesToml>(&content) {
            Ok(p) => p,
            Err(e) => {
                tracing::warn!("ignoring invalid prices.toml at {}: {e}", p.display());
                return table;
            }
        };
        for (name, ov) in parsed.models {
            let (Some(input), Some(output)) = (valid_rate(ov.input), valid_rate(ov.output)) else {
                tracing::warn!(
                    "ignoring prices.toml model '{name}' with invalid input/output rate"
                );
                continue;
            };
            let (def_cr, def_cw) = default_cache_mults(&name);
            let cache_read = match ov.cache_read {
                Some(v) => match valid_rate(v) {
                    Some(ok) => ok,
                    None => {
                        tracing::warn!(
                            "ignoring prices.toml model '{name}' with invalid cache_read"
                        );
                        continue;
                    }
                },
                None => input * def_cr,
            };
            let cache_write_5m = match ov.cache_write_5m {
                Some(v) => match valid_rate(v) {
                    Some(ok) => ok,
                    None => {
                        tracing::warn!(
                            "ignoring prices.toml model '{name}' with invalid cache_write_5m"
                        );
                        continue;
                    }
                },
                None => input * def_cw,
            };
            let in_mult = match ov.long_context_input_mult {
                Some(v) => match valid_mult(v) {
                    Some(ok) => ok,
                    None => {
                        tracing::warn!("ignoring prices.toml model '{name}' with invalid long_context_input_mult");
                        continue;
                    }
                },
                None => 1.0,
            };
            let out_mult = match ov.long_context_output_mult {
                Some(v) => match valid_mult(v) {
                    Some(ok) => ok,
                    None => {
                        tracing::warn!("ignoring prices.toml model '{name}' with invalid long_context_output_mult");
                        continue;
                    }
                },
                None => 1.0,
            };
            table.models.insert(
                name.to_ascii_lowercase(),
                ModelPricing {
                    input,
                    output,
                    cache_read,
                    cache_write_5m,
                    window: ov.window.unwrap_or(200_000),
                    long_context_threshold: ov.long_context_threshold,
                    long_context_input_mult: in_mult,
                    long_context_output_mult: out_mult,
                },
            );
        }
        table
    }

    pub fn resolve(&self, model: &str, total_input_tokens: u64) -> (ModelPricing, PricingStatus) {
        let raw = model.trim();
        if raw.is_empty() {
            return (ModelPricing::ZERO, PricingStatus::Unpriced);
        }

        let lower = raw.to_ascii_lowercase();
        // Exact candidates: full lower, stripped [1m] bracket, stripped provider/ prefix, stripped both.
        let no_bracket = lower.split('[').next().unwrap_or(&lower);
        let no_provider = lower.rsplit('/').next().unwrap_or(&lower);
        let core = no_bracket.rsplit('/').next().unwrap_or(no_bracket);
        let no_colon = core.split(':').next().unwrap_or(core);

        for candidate in [lower.as_str(), no_bracket, no_provider, core, no_colon] {
            if let Some(&p) = self.models.get(candidate) {
                return (
                    p.apply_long_context(total_input_tokens),
                    PricingStatus::Matched,
                );
            }
        }

        // Longest family prefix match (must align on a boundary '-' or '.' or exact prefix followed by '-').
        let mut best: Option<(&str, ModelPricing)> = None;
        for (k, &v) in &self.models {
            if no_colon.starts_with(k.as_str()) {
                let rest = &no_colon[k.len()..];
                if (rest.is_empty() || rest.starts_with('-') || rest.starts_with('.'))
                    && best.is_none_or(|(bk, _)| k.len() > bk.len())
                {
                    best = Some((k.as_str(), v));
                }
            }
        }
        if let Some((_, p)) = best {
            return (
                p.apply_long_context(total_input_tokens),
                PricingStatus::FamilyFallback,
            );
        }

        (ModelPricing::ZERO, PricingStatus::Unpriced)
    }

    pub fn list_models(&self) -> Vec<(&str, &ModelPricing)> {
        self.models.iter().map(|(k, v)| (k.as_str(), v)).collect()
    }
}

/// Blends Anthropic's 5m cache write rate (1.25x base) with its 1h write subset (2.0x base = 1.6x of 5m).
pub fn blended_cache_write_rate(
    cache_write_5m: f64,
    rewrote_total: u64,
    rewrote_1h: u64,
    write_1h_flag: bool,
) -> f64 {
    if !cache_write_5m.is_finite() || cache_write_5m <= 0.0 {
        return 0.0;
    }
    let fraction = if rewrote_1h > 0 && rewrote_total > 0 {
        (rewrote_1h.min(rewrote_total) as f64) / (rewrote_total as f64)
    } else if write_1h_flag {
        1.0
    } else {
        0.0
    };
    cache_write_5m * (1.0 + 0.6 * fraction)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn approx(a: f64, b: f64) -> bool {
        (a - b).abs() < 1e-9
    }

    #[test]
    fn test_embedded_model_exact_lookup() {
        let table = PricingTable::default_embedded();

        let (opus, st) = table.resolve("claude-opus-4-6", 50_000);
        assert_eq!(st, PricingStatus::Matched);
        assert!(approx(opus.input, 5.0));
        assert!(approx(opus.output, 25.0));
        assert!(approx(opus.cache_read, 0.5));
        assert!(approx(opus.cache_write_5m, 6.25));
        assert_eq!(opus.window, 1_000_000);

        let (sonnet, st) = table.resolve("claude-sonnet-4-6", 50_000);
        assert_eq!(st, PricingStatus::Matched);
        assert!(approx(sonnet.input, 3.0));
        assert!(approx(sonnet.output, 15.0));
        assert!(approx(sonnet.cache_read, 0.3));
        assert!(approx(sonnet.cache_write_5m, 3.75));

        let (gem, st) = table.resolve("gemini-2.5-pro", 50_000);
        assert_eq!(st, PricingStatus::Matched);
        assert!(approx(gem.input, 1.25));
        assert!(approx(gem.output, 10.0));
        assert!(approx(gem.cache_read, 0.125));
        assert!(approx(gem.cache_write_5m, 0.0));

        let (ds, st) = table.resolve("deepseek-chat", 50_000);
        assert_eq!(st, PricingStatus::Matched);
        assert!(approx(ds.input, 0.28));
        assert!(approx(ds.output, 0.42));
        assert!(approx(ds.cache_read, 0.028));
        assert!(approx(ds.cache_write_5m, 0.0));

        let (gpt5, st) = table.resolve("gpt-5", 50_000);
        assert_eq!(st, PricingStatus::Matched);
        assert!(approx(gpt5.input, 1.25));
        assert!(approx(gpt5.output, 10.0));
        assert!(approx(gpt5.cache_read, 0.125));
        assert!(approx(gpt5.cache_write_5m, 0.0));

        let (codex, st) = table.resolve("codex-mini-latest", 50_000);
        assert_eq!(st, PricingStatus::Matched);
        assert!(approx(codex.input, 1.5));
        assert!(approx(codex.output, 6.0));
        assert!(approx(codex.cache_read, 0.375));
        assert!(approx(codex.cache_write_5m, 0.0));

        let (gpt4o, st) = table.resolve("gpt-4o", 50_000);
        assert_eq!(st, PricingStatus::Matched);
        assert!(approx(gpt4o.cache_read, gpt4o.input * 0.5));
        assert!(approx(gpt4o.cache_write_5m, 0.0));
    }

    #[test]
    fn test_prefix_and_provider_strip_fallback() {
        let table = PricingTable::default_embedded();

        let (s1, st1) = table.resolve("anthropic/claude-sonnet-4-6[1m]", 50_000);
        assert!(matches!(
            st1,
            PricingStatus::Matched | PricingStatus::FamilyFallback
        ));
        assert!(approx(s1.input, 3.0));
        assert!(approx(s1.output, 15.0));

        let (s2, st2) = table.resolve("claude-opus-4-7-20260416", 50_000);
        assert!(matches!(
            st2,
            PricingStatus::Matched | PricingStatus::FamilyFallback
        ));
        assert!(approx(s2.input, 5.0));
        assert!(approx(s2.output, 25.0));

        let (unk, st3) = table.resolve("acme-mystery-9b", 50_000);
        assert_eq!(st3, PricingStatus::Unpriced);
        assert!(approx(unk.input, 0.0));
        assert!(approx(unk.output, 0.0));
        assert!(approx(unk.cache_read, 0.0));
        assert!(approx(unk.cache_write_5m, 0.0));
    }

    #[test]
    fn test_long_context_tier_above_200k() {
        let table = PricingTable::default_embedded();
        let (below, _) = table.resolve("claude-sonnet-4-6", 150_000);
        assert!(approx(below.input, 3.0));
        assert!(approx(below.output, 15.0));

        let (above, _) = table.resolve("claude-sonnet-4-6", 250_000);
        assert!(approx(above.input, 6.0));
        assert!(approx(above.output, 22.5));
        assert!(approx(above.cache_read, 0.6));
        assert!(approx(above.cache_write_5m, 7.5));
    }

    #[test]
    fn test_blended_1h_cache_write() {
        assert!(approx(
            blended_cache_write_rate(3.75, 1000, 500, false),
            3.75 * 1.3
        ));
        assert!(approx(
            blended_cache_write_rate(3.75, 1000, 2500, false),
            3.75 * 1.6
        ));
        assert!(approx(blended_cache_write_rate(3.75, 0, 0, false), 3.75));
        assert!(approx(
            blended_cache_write_rate(3.75, 1000, 0, true),
            3.75 * 1.6
        ));
    }

    #[test]
    fn test_toml_override_and_nan_rejection() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("prices.toml");
        std::fs::write(
            &path,
            r#"
[models."custom-fast-1"]
input = 0.5
output = 2.0
cache_read = 0.05
cache_write_5m = 0.0
window = 128000

[models."bad-negative"]
input = -1.0
output = 5.0

[models."bad-nan"]
input = nan
output = 5.0

[models."bad-inf"]
input = inf
output = 5.0
"#,
        )
        .unwrap();

        let table = PricingTable::load_with_overrides(Some(&path));
        let (custom, st) = table.resolve("custom-fast-1", 10_000);
        assert_eq!(st, PricingStatus::Matched);
        assert!(approx(custom.input, 0.5));
        assert!(approx(custom.output, 2.0));

        for bad in ["bad-negative", "bad-nan", "bad-inf"] {
            let (p, status) = table.resolve(bad, 10_000);
            assert_eq!(
                status,
                PricingStatus::Unpriced,
                "expected {bad} to be rejected"
            );
            assert!(!p.input.is_nan() && p.input >= 0.0 && p.input.is_finite());
        }
    }
}
