pub mod anthropic;
pub mod gemini;
pub mod openai;

use std::sync::OnceLock;

use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

use crate::events::{
    content_hash, detect_skill_ads, detect_skill_load, Bucket, RawEvent, Section, Usage, Zone,
};
use crate::redact::Redactor;
use crate::tokenizer::TokenCounter;

const MAIN_STATIC_FRAC: f64 = 0.5;
const SESSION_NAME_MAX: usize = 40;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderKind {
    Anthropic,
    OpenAiChat,
    OpenAiResponses,
    Gemini,
    GeminiInternal,
}

impl ProviderKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Anthropic => "anthropic",
            Self::OpenAiChat => "openai_chat",
            Self::OpenAiResponses => "openai_responses",
            Self::Gemini => "gemini",
            Self::GeminiInternal => "gemini_internal",
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct WrapHint {
    pub cmd_name: Option<String>,
    pub cwd: Option<String>,
    pub default_session_id: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct RawCapture {
    pub ts: f64,
    pub host: String,
    pub path: String,
    pub status: u16,
    pub request_headers: Vec<(String, String)>,
    pub response_content_type: String,
    pub request_body: Vec<u8>,
    pub response_body: Vec<u8>,
    pub connection_id: Option<String>,
    pub ws_frames: Option<Vec<Value>>,
}

#[derive(Debug, Clone)]
pub struct PriorTurnState {
    pub session_id: String,
    pub carried_messages: Vec<Value>,
}

pub trait PriorHistoryLookup {
    fn find_prior_turn(&self, response_id: &str) -> Option<PriorTurnState>;
}

pub struct EmptyPriorLookup;

impl PriorHistoryLookup for EmptyPriorLookup {
    fn find_prior_turn(&self, _response_id: &str) -> Option<PriorTurnState> {
        None
    }
}

#[derive(Debug, Clone)]
pub struct ParsedTurn {
    pub session_id: String,
    pub agent: String,
    pub project: Option<String>,
    pub session_name: Option<String>,
    pub model: String,
    pub window_size: u64,
    pub status: u16,
    pub ts: f64,
    pub provider: ProviderKind,
    pub thinking_r: f64,
    pub compacted: bool,
    pub usage_estimated: bool,
    pub response_id: Option<String>,
    pub previous_response_id: Option<String>,
    pub usage: Usage,
    pub events: Vec<RawEvent>,
    pub blocks: Vec<(String, String)>,
    pub system_hash: String,
    pub tools_hash: String,
    pub msg_hashes: Vec<String>,
    pub tool_names: Vec<String>,
    pub carried_messages_json: Option<String>,
}

pub fn is_main_turn(static_tokens: f64, session_max_static: f64) -> bool {
    if session_max_static <= 0.0 {
        return true;
    }
    static_tokens >= MAIN_STATIC_FRAC * session_max_static
}

pub fn is_matched_path(path: &str) -> bool {
    if path.contains("/count_tokens") {
        return false;
    }
    path.contains("/v1/messages")
        || path.contains("/chat/completions")
        || path.contains("/responses")
        || path.contains(":generateContent")
        || path.contains(":streamGenerateContent")
        || path.contains("/v1internal:")
}

pub fn detect_provider(capture: &RawCapture) -> Option<ProviderKind> {
    let p = capture.path.as_str();
    if p.contains("/count_tokens") {
        return None;
    }
    if p.contains("/v1internal:") {
        return Some(ProviderKind::GeminiInternal);
    }
    if p.contains(":generateContent") || p.contains(":streamGenerateContent") {
        return Some(ProviderKind::Gemini);
    }
    if p.contains("/v1/messages") {
        return Some(ProviderKind::Anthropic);
    }
    if p.contains("/responses") || capture.ws_frames.is_some() {
        return Some(ProviderKind::OpenAiResponses);
    }
    if p.contains("/chat/completions") {
        return Some(ProviderKind::OpenAiChat);
    }
    None
}

pub fn parse_capture(
    capture: &RawCapture,
    wrap_hint: Option<&WrapHint>,
    prior: &dyn PriorHistoryLookup,
    redactor: &Redactor,
    tokenizer: &TokenCounter,
) -> Option<ParsedTurn> {
    if capture.status != 0 && capture.status != 200 {
        return None;
    }
    let provider = detect_provider(capture)?;
    match provider {
        ProviderKind::Anthropic => anthropic::parse(capture, wrap_hint, redactor, tokenizer),
        ProviderKind::OpenAiChat => openai::parse_chat(capture, wrap_hint, redactor, tokenizer),
        ProviderKind::OpenAiResponses => {
            openai::parse_responses(capture, wrap_hint, prior, redactor, tokenizer)
        }
        ProviderKind::Gemini => gemini::parse(capture, wrap_hint, false, redactor, tokenizer),
        ProviderKind::GeminiInternal => {
            gemini::parse(capture, wrap_hint, true, redactor, tokenizer)
        }
    }
}

pub(crate) fn header_ci<'a>(headers: &'a [(String, String)], name: &str) -> Option<&'a str> {
    headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(name))
        .map(|(_, v)| v.as_str())
}

pub(crate) fn detect_agent(
    headers: &[(String, String)],
    host: &str,
    path: &str,
    provider: ProviderKind,
    wrap_hint: Option<&WrapHint>,
) -> String {
    let ua = header_ci(headers, "user-agent")
        .unwrap_or("")
        .to_ascii_lowercase();
    if ua.contains("claude") {
        return "claude".to_string();
    }
    if ua.contains("codex") {
        return "codex".to_string();
    }
    if ua.contains("gemini") {
        return "gemini".to_string();
    }
    if ua.contains("cursor") {
        return "cursor".to_string();
    }
    if ua.contains("opencode") {
        return "opencode".to_string();
    }
    if ua.contains("aider") {
        return "aider".to_string();
    }
    if ua.contains("cline") {
        return "cline".to_string();
    }
    if path.contains("/backend-api/codex") || host.to_ascii_lowercase().contains("chatgpt.com") {
        return "codex".to_string();
    }
    if host.to_ascii_lowercase().contains("openrouter.ai") {
        return "openrouter".to_string();
    }
    if let Some(cmd) = wrap_hint.and_then(|h| h.cmd_name.as_deref()) {
        let base = cmd
            .rsplit(['/', '\\'])
            .next()
            .unwrap_or(cmd)
            .to_ascii_lowercase();
        if !base.is_empty() {
            return base;
        }
    }
    match provider {
        ProviderKind::Anthropic => "claude".to_string(),
        ProviderKind::OpenAiChat => "openai".to_string(),
        ProviderKind::OpenAiResponses => "codex".to_string(),
        ProviderKind::Gemini | ProviderKind::GeminiInternal => "gemini".to_string(),
    }
}

pub(crate) fn resolve_session_id(
    headers: &[(String, String)],
    body: Option<&Value>,
    inherited_session: Option<&str>,
    wrap_hint: Option<&WrapHint>,
    connection_id: Option<&str>,
) -> String {
    for h in [
        "x-claude-code-session-id",
        "x-session-id",
        "x-costray-session-id",
    ] {
        if let Some(v) = header_ci(headers, h) {
            let trimmed = v.trim();
            if !trimmed.is_empty() {
                return trimmed.to_string();
            }
        }
    }
    if let Some(b) = body {
        if let Some(uid) = b.pointer("/metadata/user_id").and_then(Value::as_str) {
            if let Ok(parsed) = serde_json::from_str::<Value>(uid) {
                if let Some(sid) = parsed.get("session_id").and_then(Value::as_str) {
                    if !sid.is_empty() {
                        return sid.to_string();
                    }
                }
            }
        }
        if let Some(pck) = b.get("prompt_cache_key").and_then(Value::as_str) {
            if !pck.is_empty() {
                return pck.to_string();
            }
        }
        if let Some(cm) = b
            .pointer("/client_metadata/x-codex-turn-metadata")
            .and_then(Value::as_str)
        {
            if let Ok(parsed) = serde_json::from_str::<Value>(cm) {
                if let Some(sid) = parsed.get("session_id").and_then(Value::as_str) {
                    if !sid.is_empty() {
                        return sid.to_string();
                    }
                }
            }
        }
    }
    if let Some(sid) = inherited_session {
        if !sid.is_empty() {
            return sid.to_string();
        }
    }
    if let Some(sid) = wrap_hint.and_then(|h| h.default_session_id.as_deref()) {
        if !sid.is_empty() {
            return sid.to_string();
        }
    }
    if let Some(cid) = connection_id {
        if !cid.is_empty() {
            return format!("conn-{cid}");
        }
    }
    format!("flow-{}", Uuid::new_v4().simple())
}

pub(crate) fn extract_project_cwd(text: &str, wrap_hint: Option<&WrapHint>) -> Option<String> {
    static CWD_RE: OnceLock<Regex> = OnceLock::new();
    let re = CWD_RE.get_or_init(|| {
        Regex::new(
            r#"(?i)(?:primary working directory:|working directory:|<cwd>)\s*([A-Za-z]:(?:\\\\|/)(?:[^"'<,\n\r\\]|\\\\)+|/[^"'<,\n\r\\]+)"#,
        )
        .expect("valid cwd regex")
    });
    if let Some(caps) = re.captures(text) {
        let unescaped = caps[1].replace("\\\\", "\\");
        let p = unescaped.trim().trim_end_matches(['/', '\\']);
        if !p.is_empty() {
            return Some(p.to_string());
        }
    }
    wrap_hint
        .and_then(|h| h.cwd.as_deref())
        .map(|s| s.trim_end_matches(['/', '\\']).to_string())
        .filter(|s| !s.is_empty())
}

pub(crate) fn human_session_name<'a>(texts: impl IntoIterator<Item = &'a str>) -> Option<String> {
    for raw in texts {
        let collapsed = raw.split_whitespace().collect::<Vec<_>>().join(" ");
        if collapsed.is_empty()
            || collapsed.starts_with('<')
            || collapsed.eq_ignore_ascii_case("quota")
        {
            continue;
        }
        let mut chars = collapsed.chars();
        let taken: String = chars.by_ref().take(SESSION_NAME_MAX).collect();
        if chars.next().is_some() {
            return Some(format!("{taken}…"));
        }
        return Some(taken);
    }
    None
}

pub(crate) fn parse_sse_events(bytes: &[u8]) -> Vec<Value> {
    let text = String::from_utf8_lossy(bytes);
    let normalized = text.replace("\r\n", "\n").replace('\r', "\n");
    let mut events = Vec::new();
    let mut data_lines: Vec<&str> = Vec::new();

    for line in normalized.split('\n').chain(std::iter::once("")) {
        if line.is_empty() {
            if !data_lines.is_empty() {
                let payload = data_lines.join("\n");
                data_lines.clear();
                let trimmed = payload.trim();
                if trimmed.is_empty() || trimmed == "[DONE]" {
                    continue;
                }
                if let Ok(val) = serde_json::from_str::<Value>(trimmed) {
                    if val.is_object() {
                        events.push(val);
                    }
                }
            }
        } else if let Some(rest) = line.strip_prefix("data:") {
            data_lines.push(rest.strip_prefix(' ').unwrap_or(rest));
        }
    }
    events
}

pub(crate) fn store_block(blocks: &mut Vec<(String, String)>, content: String) -> String {
    let hash = content_hash(&content);
    blocks.push((hash.clone(), content));
    hash
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn carve_text_with_skills(
    text: &str,
    zone: Zone,
    section: Section,
    bucket: Bucket,
    role: Option<String>,
    wire_type: Option<String>,
    blocks: &mut Vec<(String, String)>,
    tokenizer: &TokenCounter,
) -> Vec<RawEvent> {
    let ads = detect_skill_ads(text);
    if !ads.is_empty() {
        let mut remainder = text.to_string();
        for ad in &ads {
            remainder = remainder.replacen(&ad.span, "", 1);
        }
        let rem_tokens = tokenizer.count_str(&remainder);
        let rem_hash = store_block(blocks, remainder);
        let mut out = vec![RawEvent {
            zone,
            section: Some(section),
            bucket,
            tool: None,
            skill: None,
            role,
            wire_type,
            call_id: None,
            block_hash: Some(rem_hash),
            raw_tokens: rem_tokens,
            custom_label: None,
        }];
        for ad in ads {
            let tok = tokenizer.count_str(&ad.span);
            let h = store_block(blocks, ad.span);
            out.push(RawEvent {
                zone: Zone::Input,
                section: Some(Section::Static),
                bucket: Bucket::Schema,
                tool: Some("Skill".to_string()),
                skill: Some(ad.name),
                role: None,
                wire_type: Some("skill_ad".to_string()),
                call_id: None,
                block_hash: Some(h),
                raw_tokens: tok,
                custom_label: None,
            });
        }
        return out;
    }

    let skill_load = if section == Section::Messages && bucket == Bucket::Text {
        detect_skill_load(text)
    } else {
        None
    };
    let tok = tokenizer.count_str(text);
    let h = store_block(blocks, text.to_string());
    vec![RawEvent {
        zone,
        section: Some(section),
        bucket,
        tool: skill_load.as_ref().map(|_| "Skill".to_string()),
        skill: skill_load,
        role,
        wire_type,
        call_id: None,
        block_hash: Some(h),
        raw_tokens: tok,
        custom_label: None,
    }]
}

pub(crate) fn json_u64(v: Option<&Value>) -> u64 {
    match v {
        Some(Value::Number(n)) => n
            .as_u64()
            .or_else(|| {
                n.as_f64()
                    .filter(|f| f.is_finite() && *f >= 0.0)
                    .map(|f| f as u64)
            })
            .unwrap_or(0),
        _ => 0,
    }
}

pub(crate) fn json_f64(v: Option<&Value>) -> Option<f64> {
    v.and_then(Value::as_f64)
        .filter(|f| f.is_finite() && *f >= 0.0)
}
