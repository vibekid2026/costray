use std::sync::OnceLock;

use regex::Regex;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Zone {
    Input,
    Output,
}

impl Zone {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Input => "input",
            Self::Output => "output",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Section {
    Static,
    Messages,
}

impl Section {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Static => "static",
            Self::Messages => "messages",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Bucket {
    System,
    Schema,
    Text,
    Thinking,
    ToolUse,
    ToolResult,
}

impl Bucket {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::System => "system",
            Self::Schema => "schema",
            Self::Text => "text",
            Self::Thinking => "thinking",
            Self::ToolUse => "tool_use",
            Self::ToolResult => "tool_result",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Category {
    pub group: String,
    pub label: String,
}

impl Category {
    pub fn new(group: impl Into<String>, label: impl Into<String>) -> Self {
        Self {
            group: group.into(),
            label: label.into(),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Usage {
    pub fresh: u64,
    pub cached: u64,
    pub rewrote: u64,
    pub rewrote_1h: u64,
    pub write_1h: bool,
    pub output: u64,
    pub output_reasoning: u64,
    pub wire_cost_usd: Option<f64>,
}

impl Usage {
    pub fn total_input(&self) -> u64 {
        self.fresh
            .saturating_add(self.cached)
            .saturating_add(self.rewrote)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkillAd {
    pub name: String,
    pub description: String,
    pub span: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RawEvent {
    pub zone: Zone,
    pub section: Option<Section>,
    pub bucket: Bucket,
    pub tool: Option<String>,
    pub skill: Option<String>,
    pub role: Option<String>,
    pub wire_type: Option<String>,
    pub call_id: Option<String>,
    pub block_hash: Option<String>,
    pub raw_tokens: u64,
    pub custom_label: Option<String>,
}

impl RawEvent {
    pub fn category(&self) -> Category {
        if let Some(ref custom) = self.custom_label {
            let group = match (self.zone, self.section) {
                (Zone::Output, _) => "Output",
                (_, Some(Section::Static)) => "Static",
                (_, Some(Section::Messages)) => "Messages",
                _ => "?",
            };
            return Category::new(group, custom.clone());
        }

        let is_mcp = mcp_server(self.tool.as_deref()).is_some();
        match self.zone {
            Zone::Output => match self.bucket {
                Bucket::ToolUse | Bucket::ToolResult => Category::new(
                    "Output",
                    if is_mcp {
                        "MCP tool use+output"
                    } else {
                        "system tool use+output"
                    },
                ),
                other => Category::new("Output", other.as_str()),
            },
            Zone::Input => match self.section {
                Some(Section::Static) => match self.bucket {
                    Bucket::System => Category::new("Static", "System prompt"),
                    Bucket::Schema => {
                        if self.skill.is_some() {
                            Category::new("Static", "Skills")
                        } else if is_mcp {
                            Category::new("Static", "MCP tools")
                        } else {
                            Category::new("Static", "System tools")
                        }
                    }
                    other => Category::new("Static", other.as_str()),
                },
                Some(Section::Messages) => match self.bucket {
                    Bucket::Text => {
                        if self.tool.as_deref() == Some("Skill") && self.skill.is_some() {
                            Category::new("Messages", "Skill loads")
                        } else if self.role.as_deref() == Some("user") {
                            Category::new("Messages", "user text")
                        } else {
                            Category::new("Messages", "assistant text")
                        }
                    }
                    Bucket::ToolUse | Bucket::ToolResult => Category::new(
                        "Messages",
                        if is_mcp {
                            "MCP tool use+output"
                        } else {
                            "system tool use+output"
                        },
                    ),
                    other => Category::new("Messages", other.as_str()),
                },
                None => Category::new("?", self.bucket.as_str()),
            },
        }
    }
}

pub fn mcp_server(tool: Option<&str>) -> Option<String> {
    let t = tool?;
    let rest = t.strip_prefix("mcp__")?;
    let server = rest.split("__").next().unwrap_or("unknown");
    if server.is_empty() {
        Some("unknown".to_string())
    } else {
        Some(server.to_string())
    }
}

fn skill_header_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)(following skills? are available|available[ -]skills?\s*:|user-invocable skills?\s*:)")
            .expect("valid skill header regex")
    })
}

fn skill_item_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^\s*[-*]\s+([A-Za-z0-9][\w:-]{1,63})\s*[:\-—]\s+(.{8,})$")
            .expect("valid skill item regex")
    })
}

fn skill_load_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^\s*Base directory for this skill:\s*(\S+)")
            .expect("valid skill load regex")
    })
}

pub fn detect_skill_ads(text: &str) -> Vec<SkillAd> {
    if !skill_header_re().is_match(text) {
        return Vec::new();
    }
    let mut out = Vec::new();
    let mut started = false;
    for line in text.lines() {
        if !started {
            if skill_header_re().is_match(line) {
                started = true;
            }
            continue;
        }
        if !out.is_empty() && line.trim_start().starts_with('#') {
            break;
        }
        if let Some(caps) = skill_item_re().captures(line) {
            let name = caps[1].trim().to_string();
            let description = caps[2].trim().to_string();
            out.push(SkillAd {
                name,
                description,
                span: line.to_string(),
            });
        }
    }
    out
}

pub fn detect_skill_load(text: &str) -> Option<String> {
    let caps = skill_load_re().captures(text)?;
    let raw_path = caps[1].trim_end_matches('/');
    let seg = raw_path.rsplit('/').next()?;
    if seg.is_empty() {
        None
    } else {
        Some(seg.to_string())
    }
}

pub fn content_hash(text: &str) -> String {
    let digest = Sha256::digest(text.as_bytes());
    let mut out = String::with_capacity(16);
    for b in &digest[..8] {
        use std::fmt::Write;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

pub fn bucket_of(wire_type: &str) -> Bucket {
    match wire_type {
        "system" => Bucket::System,
        "schema" => Bucket::Schema,
        "thinking" | "redacted_thinking" | "reasoning" | "hidden_reasoning" => Bucket::Thinking,
        "tool_use"
        | "server_tool_use"
        | "function_call"
        | "custom_tool_call"
        | "web_search_call" => Bucket::ToolUse,
        "tool_result"
        | "web_search_tool_result"
        | "function_call_output"
        | "custom_tool_call_output" => Bucket::ToolResult,
        _ => Bucket::Text,
    }
}
