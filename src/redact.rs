use std::sync::OnceLock;

use regex::Regex;
use serde_json::{Map, Value};

const HEADER_ALLOWLIST: &[&str] = &[
    "x-claude-code-session-id",
    "x-session-id",
    "x-costray-session-id",
    "anthropic-beta",
    "anthropic-version",
    "openai-beta",
    "user-agent",
];

const HEADER_SENSITIVE_SUBSTRS: &[&str] = &[
    "auth",
    "key",
    "token",
    "secret",
    "cookie",
    "credential",
    "session",
];

const JSON_KEY_ALLOWLIST: &[&str] = &[
    "input_tokens",
    "output_tokens",
    "cached_tokens",
    "max_tokens",
    "max_completion_tokens",
    "max_output_tokens",
    "prompt_cache_key",
    "reasoning_tokens",
    "cache_creation_input_tokens",
    "cache_read_input_tokens",
    "ephemeral_5m_input_tokens",
    "ephemeral_1h_input_tokens",
    "completion_tokens",
    "prompt_tokens",
    "total_tokens",
    "token_count",
    "prompttokencount",
    "candidatestokencount",
    "cachedcontenttokencount",
    "thoughtstokencount",
    "totaltokencount",
    "tooluseprompttokencount",
    "input_tokens_details",
    "output_tokens_details",
    "prompt_tokens_details",
    "completion_tokens_details",
];

const SENSITIVE_STEMS: &[&str] = &[
    "apikey",
    "secret",
    "password",
    "passwd",
    "token",
    "authorization",
    "credential",
    "credentials",
    "cookie",
];

enum Trigger {
    Literal(&'static str),
    BearerAsciiCi,
}

impl Trigger {
    #[inline]
    fn matches(&self, s: &str) -> bool {
        match self {
            Trigger::Literal(lit) => s.contains(lit),
            Trigger::BearerAsciiCi => {
                if s.len() < 27 {
                    return false;
                }
                s.as_bytes()
                    .windows(6)
                    .any(|w| w.eq_ignore_ascii_case(b"bearer"))
            }
        }
    }
}

struct ValuePatterns {
    rules: Vec<(Trigger, Regex, &'static str)>,
}

fn value_patterns() -> &'static ValuePatterns {
    static PATTERNS: OnceLock<ValuePatterns> = OnceLock::new();
    PATTERNS.get_or_init(|| {
        let defs: &[(Trigger, &str, &str)] = &[
            (
                Trigger::Literal("-----BEGIN "),
                r"-----BEGIN [A-Z0-9 ]*PRIVATE KEY-----[\s\S]*?-----END [A-Z0-9 ]*PRIVATE KEY-----",
                "<redacted:private_key>",
            ),
            (
                Trigger::Literal("sk-ant-"),
                r"sk-ant-[A-Za-z0-9_-]{20,}",
                "<redacted:anthropic_key>",
            ),
            (
                Trigger::Literal("sk-"),
                r"sk-(?:proj-|svcacct-)?[A-Za-z0-9_-]{20,}",
                "<redacted:openai_key>",
            ),
            (
                Trigger::Literal("AIza"),
                r"AIza[0-9A-Za-z_-]{30,}",
                "<redacted:google_key>",
            ),
            (
                Trigger::Literal("gh"),
                r"gh[pousr]_[A-Za-z0-9]{20,}",
                "<redacted:github_token>",
            ),
            (
                Trigger::Literal("github_pat_"),
                r"github_pat_[A-Za-z0-9_]{20,}",
                "<redacted:github_token>",
            ),
            (
                Trigger::Literal("AKIA"),
                r"AKIA[0-9A-Z]{16}",
                "<redacted:aws_key>",
            ),
            (
                Trigger::Literal("xox"),
                r"xox[baprs]-[A-Za-z0-9-]{10,}",
                "<redacted:slack_token>",
            ),
            (
                Trigger::BearerAsciiCi,
                r"(?i)Bearer\s+[A-Za-z0-9._~+/-]{20,}=*",
                "Bearer <redacted:bearer>",
            ),
            (
                Trigger::Literal("="),
                r"(?m)^((?:export\s+)?[A-Z0-9_]*(?:API_KEY|SECRET|TOKEN|PASSWORD|PRIVATE_KEY)[A-Z0-9_]*\s*=\s*)([^\s#<].*)$",
                "${1}<redacted:env>",
            ),
        ];
        let rules = defs
            .iter()
            .map(|(trig, pat, rep)| {
                let t = match trig {
                    Trigger::Literal(l) => Trigger::Literal(l),
                    Trigger::BearerAsciiCi => Trigger::BearerAsciiCi,
                };
                (t, Regex::new(pat).expect("valid static redaction regex"), *rep)
            })
            .collect();
        ValuePatterns { rules }
    })
}

fn is_sensitive_header(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    if HEADER_ALLOWLIST.contains(&lower.as_str()) {
        return false;
    }
    HEADER_SENSITIVE_SUBSTRS.iter().any(|s| lower.contains(s))
}

fn split_key_tokens(key: &str) -> Vec<String> {
    let mut parts = Vec::new();
    let mut cur = String::new();
    let mut prev_lower = false;

    for ch in key.chars() {
        if ch == '_' || ch == '-' || ch == '.' || ch.is_whitespace() {
            if !cur.is_empty() {
                parts.push(std::mem::take(&mut cur));
            }
            prev_lower = false;
        } else if ch.is_ascii_uppercase() && prev_lower {
            if !cur.is_empty() {
                parts.push(std::mem::take(&mut cur));
            }
            cur.push(ch.to_ascii_lowercase());
            prev_lower = false;
        } else {
            let lc = ch.to_ascii_lowercase();
            prev_lower = ch.is_ascii_lowercase() || ch.is_ascii_digit();
            cur.push(lc);
        }
    }
    if !cur.is_empty() {
        parts.push(cur);
    }
    parts
}

fn is_sensitive_json_key(key: &str) -> bool {
    // Fast-path common non-sensitive LLM wire keys without heap allocation
    if matches!(
        key,
        "role"
            | "content"
            | "type"
            | "text"
            | "id"
            | "name"
            | "input"
            | "thinking"
            | "signature"
            | "tool_use_id"
            | "model"
            | "system"
            | "tools"
            | "messages"
            | "usage"
            | "description"
            | "input_schema"
            | "properties"
            | "required"
            | "parts"
            | "candidates"
            | "output"
            | "arguments"
            | "call_id"
            | "status"
            | "input_tokens"
            | "output_tokens"
            | "cache_read_input_tokens"
            | "cache_creation_input_tokens"
    ) {
        return false;
    }
    let lower = key.to_ascii_lowercase();
    if JSON_KEY_ALLOWLIST.contains(&lower.as_str()) {
        return false;
    }
    let parts = split_key_tokens(key);
    if parts.iter().any(|p| SENSITIVE_STEMS.contains(&p.as_str())) {
        return true;
    }
    // Compound two-word pairs like api_key, access_key, private_key, signing_key
    for win in parts.windows(2) {
        if matches!(
            (win[0].as_str(), win[1].as_str()),
            (
                "api" | "access" | "private" | "signing" | "client" | "session" | "auth",
                "key"
            )
        ) {
            return true;
        }
    }
    false
}

#[derive(Debug, Clone)]
pub struct Redactor {
    enabled: bool,
}

impl Default for Redactor {
    fn default() -> Self {
        Self::new(true)
    }
}

impl Redactor {
    pub fn new(enabled: bool) -> Self {
        Self { enabled }
    }

    pub fn is_enabled(&self) -> bool {
        self.enabled
    }

    pub fn redact_headers(&self, headers: &[(String, String)]) -> Vec<(String, String)> {
        if !self.enabled {
            return headers.to_vec();
        }
        headers
            .iter()
            .map(|(k, v)| {
                if is_sensitive_header(k) {
                    (k.clone(), "<redacted>".to_string())
                } else {
                    (k.clone(), self.redact_str(v))
                }
            })
            .collect()
    }

    pub fn redact_json(&self, value: &Value) -> Value {
        if !self.enabled {
            return value.clone();
        }
        match value {
            Value::Object(map) => {
                let mut out = Map::with_capacity(map.len());
                for (k, v) in map {
                    if is_sensitive_json_key(k) {
                        out.insert(k.clone(), Value::String("<redacted>".to_string()));
                    } else {
                        out.insert(k.clone(), self.redact_json(v));
                    }
                }
                Value::Object(out)
            }
            Value::Array(arr) => Value::Array(arr.iter().map(|v| self.redact_json(v)).collect()),
            Value::String(s) => Value::String(self.redact_str(s)),
            other => other.clone(),
        }
    }

    pub fn redact_str(&self, input: &str) -> String {
        if !self.enabled || input.len() < 7 {
            return input.to_string();
        }
        let mut current: Option<String> = None;
        for (trig, re, replacement) in &value_patterns().rules {
            let slice = current.as_deref().unwrap_or(input);
            if !trig.matches(slice) {
                continue;
            }
            if let std::borrow::Cow::Owned(updated) = re.replace_all(slice, *replacement) {
                current = Some(updated);
            }
        }
        current.unwrap_or_else(|| input.to_string())
    }
}
