pub mod import_cost_xray;

use std::collections::HashSet;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

use anyhow::Context;
use rusqlite::{params, Connection, OptionalExtension, Transaction, TransactionBehavior};
use serde::{Deserialize, Serialize};

use crate::adapters::{is_main_turn, ParsedTurn, PriorHistoryLookup, PriorTurnState, ProviderKind};
use crate::diagnostics::{
    analyze_session_bloat, detect_cache_break, CacheBreak, CacheBreakKind, EventRowForDiag,
    SessionDiagnostics, TurnFingerprint,
};
use crate::events::{Bucket, Zone};
use crate::pricing::PricingTable;
use crate::reconcile::{reconcile_turn, ReconcileInput};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IngestOutcome {
    pub session_id: String,
    pub turn_idx: i64,
    pub turn_bill_usd: f64,
    pub session_total_usd: f64,
    pub cache_break: Option<CacheBreak>,
    pub skipped_duplicate: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionSummary {
    pub id: String,
    pub agent: String,
    pub project: String,
    pub name: String,
    pub model: String,
    pub first_seen: f64,
    pub last_seen: f64,
    pub n_turns: i64,
    pub total_usd: f64,
    pub total_cached: f64,
    pub total_rewrote: f64,
    pub total_fresh: f64,
    pub total_output: f64,
}

impl SessionSummary {
    pub fn total_input(&self) -> f64 {
        self.total_cached + self.total_rewrote + self.total_fresh
    }

    pub fn total_tokens(&self) -> f64 {
        self.total_input() + self.total_output
    }

    pub fn cache_hit_pct(&self) -> f64 {
        let inp = self.total_input();
        if inp > 0.0 {
            (self.total_cached / inp) * 100.0
        } else {
            0.0
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CategoryRow {
    pub group: String,
    pub label: String,
    pub tokens: f64,
    pub cached_usd: f64,
    pub rewrote_usd: f64,
    pub fresh_usd: f64,
    pub output_usd: f64,
    pub usd: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolRow {
    pub group: String,
    pub label: String,
    pub mcp_server: Option<String>,
    pub tool: String,
    pub tokens: f64,
    pub cached_usd: f64,
    pub rewrote_usd: f64,
    pub fresh_usd: f64,
    pub output_usd: f64,
    pub usd: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CallRow {
    pub turn_idx: i64,
    pub tool: String,
    pub wire_type: String,
    pub tokens: f64,
    pub cached_usd: f64,
    pub rewrote_usd: f64,
    pub fresh_usd: f64,
    pub output_usd: f64,
    pub usd: f64,
    pub block_hash: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WindowOccupancy {
    pub turn_idx: i64,
    pub model: String,
    pub window_size: u64,
    pub system_tokens: f64,
    pub mcp_tools_tokens: f64,
    pub system_tools_tokens: f64,
    pub skills_tokens: f64,
    pub messages_tokens: f64,
    pub thinking_tokens: f64,
    pub output_tokens: f64,
    pub total_used: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionDetail {
    pub summary: SessionSummary,
    pub latest_main_occupancy: Option<WindowOccupancy>,
    pub categories: Vec<CategoryRow>,
    pub tools: Vec<ToolRow>,
    pub diagnostics: SessionDiagnostics,
}

const SCHEMA_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS sessions (
    id TEXT PRIMARY KEY,
    agent TEXT NOT NULL,
    project TEXT NOT NULL DEFAULT '—',
    name TEXT NOT NULL DEFAULT '',
    model TEXT NOT NULL DEFAULT '',
    first_seen REAL NOT NULL,
    last_seen REAL NOT NULL,
    n_turns INTEGER NOT NULL DEFAULT 0,
    max_static_tokens REAL NOT NULL DEFAULT 0.0,
    total_usd REAL NOT NULL DEFAULT 0.0,
    total_cached REAL NOT NULL DEFAULT 0.0,
    total_rewrote REAL NOT NULL DEFAULT 0.0,
    total_fresh REAL NOT NULL DEFAULT 0.0,
    total_output REAL NOT NULL DEFAULT 0.0
);

CREATE TABLE IF NOT EXISTS turns (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    session_id TEXT NOT NULL,
    turn_idx INTEGER NOT NULL,
    ts REAL NOT NULL,
    model TEXT NOT NULL,
    window_size INTEGER NOT NULL,
    status INTEGER NOT NULL,
    is_main INTEGER NOT NULL DEFAULT 1,
    static_tokens REAL NOT NULL DEFAULT 0.0,
    compacted INTEGER NOT NULL DEFAULT 0,
    usage_estimated INTEGER NOT NULL DEFAULT 0,
    pricing_status TEXT NOT NULL DEFAULT 'matched',
    response_id TEXT,
    previous_response_id TEXT,
    carried_messages_json TEXT,
    wire_fresh INTEGER NOT NULL,
    wire_cached INTEGER NOT NULL,
    wire_rewrote INTEGER NOT NULL,
    wire_rewrote_1h INTEGER NOT NULL,
    wire_output INTEGER NOT NULL,
    wire_reasoning INTEGER NOT NULL,
    bill_usd REAL NOT NULL,
    system_hash TEXT NOT NULL,
    tools_hash TEXT NOT NULL,
    msg_hashes_json TEXT NOT NULL,
    tool_names_json TEXT NOT NULL,
    cache_break_kind TEXT,
    cache_break_detail TEXT,
    cache_break_evicted INTEGER NOT NULL DEFAULT 0,
    cache_break_extra_usd REAL NOT NULL DEFAULT 0.0,
    UNIQUE(session_id, turn_idx),
    FOREIGN KEY(session_id) REFERENCES sessions(id) ON DELETE CASCADE
);

CREATE TABLE IF NOT EXISTS events (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    turn_id INTEGER NOT NULL,
    turn_idx INTEGER NOT NULL,
    session_id TEXT NOT NULL,
    zone TEXT NOT NULL,
    section TEXT,
    bucket TEXT NOT NULL,
    category_group TEXT NOT NULL,
    category_label TEXT NOT NULL,
    tool TEXT,
    mcp_server TEXT,
    skill TEXT,
    role TEXT,
    wire_type TEXT,
    call_id TEXT,
    block_hash TEXT,
    raw_tokens INTEGER NOT NULL,
    cal_tokens REAL NOT NULL,
    cached REAL NOT NULL,
    rewrote REAL NOT NULL,
    fresh REAL NOT NULL,
    output REAL NOT NULL,
    cached_usd REAL NOT NULL,
    rewrote_usd REAL NOT NULL,
    fresh_usd REAL NOT NULL,
    output_usd REAL NOT NULL,
    usd REAL NOT NULL,
    FOREIGN KEY(turn_id) REFERENCES turns(id) ON DELETE CASCADE
);

CREATE TABLE IF NOT EXISTS blocks (
    hash TEXT PRIMARY KEY,
    content TEXT NOT NULL,
    byte_len INTEGER NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_turns_session ON turns(session_id, turn_idx);
CREATE INDEX IF NOT EXISTS idx_turns_response_id ON turns(response_id);
CREATE INDEX IF NOT EXISTS idx_events_turn ON events(turn_id);
CREATE INDEX IF NOT EXISTS idx_events_session_cat ON events(session_id, category_group, category_label);
CREATE INDEX IF NOT EXISTS idx_events_mcp ON events(session_id, mcp_server);
"#;

pub struct Store {
    conn: Mutex<Connection>,
    write_gen: AtomicU64,
}

impl Store {
    pub fn open(path: &Path) -> anyhow::Result<Self> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)
                    .with_context(|| format!("failed to create dir {}", parent.display()))?;
            }
        }
        let conn = Connection::open(path)
            .with_context(|| format!("failed to open SQLite DB {}", path.display()))?;
        Self::init_conn(conn, true)
    }

    pub fn open_in_memory() -> anyhow::Result<Self> {
        let conn = Connection::open_in_memory()?;
        Self::init_conn(conn, false)
    }

    fn init_conn(conn: Connection, enable_wal: bool) -> anyhow::Result<Self> {
        conn.busy_timeout(std::time::Duration::from_millis(5000))?;
        if enable_wal {
            let _: String = conn
                .pragma_query_value(None, "journal_mode", |r| r.get(0))
                .unwrap_or_default();
            let _ = conn.pragma_update(None, "journal_mode", "WAL");
            let _ = conn.pragma_update(None, "synchronous", "NORMAL");
        }
        conn.pragma_update(None, "foreign_keys", "ON")?;
        conn.execute_batch(SCHEMA_SQL)?;
        Ok(Self {
            conn: Mutex::new(conn),
            write_gen: AtomicU64::new(0),
        })
    }

    pub fn ingest_turn(
        &self,
        parsed: &ParsedTurn,
        pricing: &PricingTable,
    ) -> anyhow::Result<IngestOutcome> {
        self.ingest_turn_with_idx(parsed, pricing, None)
    }

    pub fn ingest_turn_with_idx(
        &self,
        parsed: &ParsedTurn,
        pricing: &PricingTable,
        explicit_turn_idx: Option<i64>,
    ) -> anyhow::Result<IngestOutcome> {
        let mut guard = self.conn.lock().expect("store mutex poisoned");
        let tx = guard.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut seen_blocks = HashSet::new();
        let outcome =
            Self::ingest_turn_in_tx(&tx, parsed, pricing, explicit_turn_idx, &mut seen_blocks)?;
        tx.commit()?;
        if !outcome.skipped_duplicate {
            self.write_gen.fetch_add(1, Ordering::Release);
        }
        Ok(outcome)
    }

    pub fn ingest_turns_batch(
        &self,
        turns: &[(ParsedTurn, Option<i64>)],
        pricing: &PricingTable,
    ) -> anyhow::Result<Vec<IngestOutcome>> {
        if turns.is_empty() {
            return Ok(Vec::new());
        }
        let mut guard = self.conn.lock().expect("store mutex poisoned");
        let tx = guard.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut seen_blocks = HashSet::new();
        let mut outcomes = Vec::with_capacity(turns.len());
        let mut any_written = false;
        for (parsed, explicit_idx) in turns {
            let out =
                Self::ingest_turn_in_tx(&tx, parsed, pricing, *explicit_idx, &mut seen_blocks)?;
            if !out.skipped_duplicate {
                any_written = true;
            }
            outcomes.push(out);
        }
        tx.commit()?;
        if any_written {
            self.write_gen.fetch_add(1, Ordering::Release);
        }
        Ok(outcomes)
    }

    fn ingest_turn_in_tx(
        tx: &Transaction<'_>,
        parsed: &ParsedTurn,
        pricing: &PricingTable,
        explicit_turn_idx: Option<i64>,
        seen_blocks: &mut HashSet<String>,
    ) -> anyhow::Result<IngestOutcome> {
        let use_output_reasoning_anchor = !matches!(parsed.provider, ProviderKind::Anthropic);
        let rec = reconcile_turn(
            &ReconcileInput {
                model: parsed.model.clone(),
                usage: parsed.usage.clone(),
                events: parsed.events.clone(),
                thinking_r: parsed.thinking_r,
                use_output_reasoning_anchor,
            },
            pricing,
        );

        // Check existing session metadata
        let existing_sess: Option<(i64, f64, f64, String, String)> = tx
            .query_row(
                "SELECT n_turns, max_static_tokens, total_usd, project, name FROM sessions WHERE id = ?1",
                params![parsed.session_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
            )
            .optional()?;

        let next_idx = match explicit_turn_idx {
            Some(idx) => {
                let exists: Option<i64> = tx
                    .query_row(
                        "SELECT id FROM turns WHERE session_id = ?1 AND turn_idx = ?2",
                        params![parsed.session_id, idx],
                        |r| r.get(0),
                    )
                    .optional()?;
                if exists.is_some() {
                    let total_usd = existing_sess.map(|s| s.2).unwrap_or(0.0);
                    return Ok(IngestOutcome {
                        session_id: parsed.session_id.clone(),
                        turn_idx: idx,
                        turn_bill_usd: 0.0,
                        session_total_usd: total_usd,
                        cache_break: None,
                        skipped_duplicate: true,
                    });
                }
                idx
            }
            None => {
                let max_idx: Option<i64> = tx
                    .query_row(
                        "SELECT MAX(turn_idx) FROM turns WHERE session_id = ?1",
                        params![parsed.session_id],
                        |r| r.get(0),
                    )
                    .optional()?
                    .flatten();
                max_idx.map(|m| m + 1).unwrap_or(0)
            }
        };

        let prev_max_static = existing_sess.as_ref().map(|s| s.1).unwrap_or(0.0);
        let new_max_static = prev_max_static.max(rec.static_input_tokens);
        let cur_is_main = is_main_turn(rec.static_input_tokens, new_max_static);
        let main_threshold = 0.5 * new_max_static;

        // Fetch previous main turn fingerprint BEFORE inserting current turn,
        // excluding any earlier low-scaffold turns about to be retroactively demoted.
        let prev_main_fp: Option<TurnFingerprint> = tx
            .query_row(
                "SELECT turn_idx, ts, model, is_main, compacted, wire_cached, wire_rewrote, wire_fresh,
                        system_hash, tools_hash, msg_hashes_json, tool_names_json
                 FROM turns
                 WHERE session_id = ?1 AND is_main = 1 AND static_tokens >= ?2
                 ORDER BY turn_idx DESC LIMIT 1",
                params![parsed.session_id, main_threshold],
                |r| {
                    let msg_json: String = r.get(10)?;
                    let tools_json: String = r.get(11)?;
                    Ok(TurnFingerprint {
                        turn_idx: r.get(0)?,
                        ts: r.get(1)?,
                        model: r.get(2)?,
                        is_main: r.get::<_, i64>(3)? != 0,
                        compacted: r.get::<_, i64>(4)? != 0,
                        wire_cached: r.get::<_, i64>(5)?.max(0) as u64,
                        wire_rewrote: r.get::<_, i64>(6)?.max(0) as u64,
                        wire_fresh: r.get::<_, i64>(7)?.max(0) as u64,
                        system_hash: r.get(8)?,
                        tools_hash: r.get(9)?,
                        msg_hashes: serde_json::from_str(&msg_json).unwrap_or_default(),
                        tool_names: serde_json::from_str(&tools_json).unwrap_or_default(),
                    })
                },
            )
            .optional()?;

        let cur_fp = TurnFingerprint {
            turn_idx: next_idx,
            ts: parsed.ts,
            model: parsed.model.clone(),
            is_main: cur_is_main,
            compacted: parsed.compacted,
            wire_cached: parsed.usage.cached,
            wire_rewrote: parsed.usage.rewrote,
            wire_fresh: parsed.usage.fresh,
            system_hash: parsed.system_hash.clone(),
            tools_hash: parsed.tools_hash.clone(),
            msg_hashes: parsed.msg_hashes.clone(),
            tool_names: parsed.tool_names.clone(),
        };

        let cache_break = prev_main_fp
            .as_ref()
            .and_then(|prev| detect_cache_break(prev, &cur_fp, &rec.rates, rec.blended_write_rate));

        // Upsert session row first (FK target)
        let turn_cached: f64 = rec.events.iter().map(|e| e.cached).sum();
        let turn_rewrote: f64 = rec.events.iter().map(|e| e.rewrote).sum();
        let turn_fresh: f64 = rec.events.iter().map(|e| e.fresh).sum();
        let turn_output: f64 = rec.events.iter().map(|e| e.output).sum();

        let new_session_total_usd = if let Some((_, _, old_usd, old_proj, old_name)) = existing_sess
        {
            let proj = if old_proj == "—" {
                parsed.project.as_deref().unwrap_or("—")
            } else {
                old_proj.as_str()
            };
            let name = if old_name.is_empty() {
                parsed.session_name.as_deref().unwrap_or("")
            } else {
                old_name.as_str()
            };
            let updated_usd = old_usd + rec.bill_usd;
            tx.execute(
                "UPDATE sessions
                 SET last_seen = MAX(last_seen, ?2),
                     first_seen = MIN(first_seen, ?2),
                     model = CASE WHEN ?3 != '' THEN ?3 ELSE model END,
                     project = ?4,
                     name = ?5,
                     n_turns = n_turns + 1,
                     max_static_tokens = ?6,
                     total_usd = total_usd + ?7,
                     total_cached = total_cached + ?8,
                     total_rewrote = total_rewrote + ?9,
                     total_fresh = total_fresh + ?10,
                     total_output = total_output + ?11
                 WHERE id = ?1",
                params![
                    parsed.session_id,
                    parsed.ts,
                    parsed.model,
                    proj,
                    name,
                    new_max_static,
                    rec.bill_usd,
                    turn_cached,
                    turn_rewrote,
                    turn_fresh,
                    turn_output
                ],
            )?;
            updated_usd
        } else {
            tx.execute(
                "INSERT INTO sessions
                 (id, agent, project, name, model, first_seen, last_seen, n_turns, max_static_tokens,
                  total_usd, total_cached, total_rewrote, total_fresh, total_output)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?6, 1, ?7, ?8, ?9, ?10, ?11, ?12)",
                params![
                    parsed.session_id,
                    parsed.agent,
                    parsed.project.as_deref().unwrap_or("—"),
                    parsed.session_name.as_deref().unwrap_or(""),
                    parsed.model,
                    parsed.ts,
                    new_max_static,
                    rec.bill_usd,
                    turn_cached,
                    turn_rewrote,
                    turn_fresh,
                    turn_output
                ],
            )?;
            rec.bill_usd
        };

        // Retroactively demote earlier low-scaffold turns if max_static_tokens grew
        if new_max_static > prev_max_static && prev_max_static > 0.0 {
            tx.execute(
                "UPDATE turns SET is_main = 0 WHERE session_id = ?1 AND static_tokens < ?2",
                params![parsed.session_id, 0.5 * new_max_static],
            )?;
        }

        // Insert deduplicated blocks (skip hashes already written in this transaction)
        {
            let mut stmt = tx.prepare_cached(
                "INSERT OR IGNORE INTO blocks (hash, content, byte_len) VALUES (?1, ?2, ?3)",
            )?;
            for (h, content) in &parsed.blocks {
                if seen_blocks.insert(h.clone()) {
                    stmt.execute(params![h, content, content.len() as i64])?;
                }
            }
        }

        // Insert turn row
        let msg_hashes_json = serde_json::to_string(&parsed.msg_hashes)?;
        let tool_names_json = serde_json::to_string(&parsed.tool_names)?;
        tx.execute(
            "INSERT INTO turns
             (session_id, turn_idx, ts, model, window_size, status, is_main, static_tokens,
              compacted, usage_estimated, pricing_status, response_id, previous_response_id,
              carried_messages_json, wire_fresh, wire_cached, wire_rewrote, wire_rewrote_1h,
              wire_output, wire_reasoning, bill_usd, system_hash, tools_hash, msg_hashes_json,
              tool_names_json, cache_break_kind, cache_break_detail, cache_break_evicted,
              cache_break_extra_usd)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19,?20,?21,?22,?23,?24,?25,?26,?27,?28,?29)",
            params![
                parsed.session_id,
                next_idx,
                parsed.ts,
                parsed.model,
                parsed.window_size as i64,
                parsed.status as i64,
                i64::from(cur_is_main),
                rec.static_input_tokens,
                i64::from(parsed.compacted),
                i64::from(parsed.usage_estimated),
                rec.pricing_status.as_str(),
                parsed.response_id,
                parsed.previous_response_id,
                parsed.carried_messages_json,
                parsed.usage.fresh as i64,
                parsed.usage.cached as i64,
                parsed.usage.rewrote as i64,
                parsed.usage.rewrote_1h as i64,
                parsed.usage.output as i64,
                parsed.usage.output_reasoning as i64,
                rec.bill_usd,
                parsed.system_hash,
                parsed.tools_hash,
                msg_hashes_json,
                tool_names_json,
                cache_break.as_ref().map(|c| c.kind.as_str()),
                cache_break.as_ref().map(|c| c.detail.as_str()),
                cache_break.as_ref().map(|c| c.evicted_tokens as i64).unwrap_or(0),
                cache_break.as_ref().map(|c| c.extra_usd).unwrap_or(0.0),
            ],
        )?;
        let turn_id = tx.last_insert_rowid();

        // Insert reconciled events
        {
            let mut stmt = tx.prepare_cached(
                "INSERT INTO events
                 (turn_id, turn_idx, session_id, zone, section, bucket, category_group,
                  category_label, tool, mcp_server, skill, role, wire_type, call_id, block_hash,
                  raw_tokens, cal_tokens, cached, rewrote, fresh, output,
                  cached_usd, rewrote_usd, fresh_usd, output_usd, usd)
                 VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19,?20,?21,?22,?23,?24,?25,?26)",
            )?;
            for ev in &rec.events {
                stmt.execute(params![
                    turn_id,
                    next_idx,
                    parsed.session_id,
                    ev.raw.zone.as_str(),
                    ev.raw.section.map(|s| s.as_str()),
                    ev.raw.bucket.as_str(),
                    ev.category.group,
                    ev.category.label,
                    ev.raw.tool,
                    ev.mcp_server,
                    ev.raw.skill,
                    ev.raw.role,
                    ev.raw.wire_type,
                    ev.raw.call_id,
                    ev.raw.block_hash,
                    ev.raw.raw_tokens as i64,
                    ev.cal_tokens,
                    ev.cached,
                    ev.rewrote,
                    ev.fresh,
                    ev.output,
                    ev.cached_usd,
                    ev.rewrote_usd,
                    ev.fresh_usd,
                    ev.output_usd,
                    ev.usd,
                ])?;
            }
        }

        Ok(IngestOutcome {
            session_id: parsed.session_id.clone(),
            turn_idx: next_idx,
            turn_bill_usd: rec.bill_usd,
            session_total_usd: new_session_total_usd,
            cache_break,
            skipped_duplicate: false,
        })
    }

    pub fn get_block(&self, hash: &str) -> anyhow::Result<Option<String>> {
        let guard = self.conn.lock().expect("store mutex poisoned");
        let res = guard
            .query_row(
                "SELECT content FROM blocks WHERE hash = ?1",
                params![hash],
                |r| r.get(0),
            )
            .optional()?;
        Ok(res)
    }

    pub fn list_sessions(&self) -> anyhow::Result<Vec<SessionSummary>> {
        let guard = self.conn.lock().expect("store mutex poisoned");
        let mut stmt = guard.prepare(
            "SELECT id, agent, project, name, model, first_seen, last_seen, n_turns,
                    total_usd, total_cached, total_rewrote, total_fresh, total_output
             FROM sessions
             ORDER BY last_seen DESC",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok(SessionSummary {
                id: r.get(0)?,
                agent: r.get(1)?,
                project: r.get(2)?,
                name: r.get(3)?,
                model: r.get(4)?,
                first_seen: r.get(5)?,
                last_seen: r.get(6)?,
                n_turns: r.get(7)?,
                total_usd: r.get(8)?,
                total_cached: r.get(9)?,
                total_rewrote: r.get(10)?,
                total_fresh: r.get(11)?,
                total_output: r.get(12)?,
            })
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    pub fn get_session_detail(&self, session_id: &str) -> anyhow::Result<Option<SessionDetail>> {
        let guard = self.conn.lock().expect("store mutex poisoned");
        let summary: Option<SessionSummary> = guard
            .query_row(
                "SELECT id, agent, project, name, model, first_seen, last_seen, n_turns,
                        total_usd, total_cached, total_rewrote, total_fresh, total_output
                 FROM sessions WHERE id = ?1",
                params![session_id],
                |r| {
                    Ok(SessionSummary {
                        id: r.get(0)?,
                        agent: r.get(1)?,
                        project: r.get(2)?,
                        name: r.get(3)?,
                        model: r.get(4)?,
                        first_seen: r.get(5)?,
                        last_seen: r.get(6)?,
                        n_turns: r.get(7)?,
                        total_usd: r.get(8)?,
                        total_cached: r.get(9)?,
                        total_rewrote: r.get(10)?,
                        total_fresh: r.get(11)?,
                        total_output: r.get(12)?,
                    })
                },
            )
            .optional()?;
        let Some(summary) = summary else {
            return Ok(None);
        };

        // Latest main turn window occupancy
        let latest_turn: Option<(i64, i64, String, i64)> = guard
            .query_row(
                "SELECT id, turn_idx, model, window_size FROM turns
                 WHERE session_id = ?1 AND is_main = 1
                 ORDER BY turn_idx DESC LIMIT 1",
                params![session_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .optional()?;

        let latest_main_occupancy = if let Some((tid, tidx, model, win)) = latest_turn {
            let mut occ = WindowOccupancy {
                turn_idx: tidx,
                model,
                window_size: win.max(1) as u64,
                system_tokens: 0.0,
                mcp_tools_tokens: 0.0,
                system_tools_tokens: 0.0,
                skills_tokens: 0.0,
                messages_tokens: 0.0,
                thinking_tokens: 0.0,
                output_tokens: 0.0,
                total_used: 0.0,
            };
            let mut stmt = guard.prepare(
                "SELECT category_group, category_label, SUM(cal_tokens)
                 FROM events WHERE turn_id = ?1
                 GROUP BY category_group, category_label",
            )?;
            let rows = stmt.query_map(params![tid], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, f64>(2)?,
                ))
            })?;
            for r in rows {
                let (grp, lbl, tok) = r?;
                occ.total_used += tok;
                match (grp.as_str(), lbl.as_str()) {
                    ("Static", "System prompt") => occ.system_tokens += tok,
                    ("Static", "MCP tools") => occ.mcp_tools_tokens += tok,
                    ("Static", "System tools") => occ.system_tools_tokens += tok,
                    ("Static", "Skills") => occ.skills_tokens += tok,
                    ("Messages", "thinking") => occ.thinking_tokens += tok,
                    ("Output", _) => occ.output_tokens += tok,
                    _ => occ.messages_tokens += tok,
                }
            }
            Some(occ)
        } else {
            None
        };

        // Category breakdown
        let mut categories = Vec::new();
        {
            let mut stmt = guard.prepare(
                "SELECT category_group, category_label,
                        SUM(cal_tokens), SUM(cached_usd), SUM(rewrote_usd),
                        SUM(fresh_usd), SUM(output_usd), SUM(usd)
                 FROM events
                 WHERE session_id = ?1
                 GROUP BY category_group, category_label
                 ORDER BY SUM(usd) DESC",
            )?;
            let rows = stmt.query_map(params![session_id], |r| {
                Ok(CategoryRow {
                    group: r.get(0)?,
                    label: r.get(1)?,
                    tokens: r.get(2)?,
                    cached_usd: r.get(3)?,
                    rewrote_usd: r.get(4)?,
                    fresh_usd: r.get(5)?,
                    output_usd: r.get(6)?,
                    usd: r.get(7)?,
                })
            })?;
            for r in rows {
                categories.push(r?);
            }
        }

        // Per-tool / skill breakdown
        let mut tools = Vec::new();
        {
            let mut stmt = guard.prepare(
                "SELECT category_group, category_label, mcp_server,
                        COALESCE(skill, tool, '—') as leaf,
                        SUM(cal_tokens), SUM(cached_usd), SUM(rewrote_usd),
                        SUM(fresh_usd), SUM(output_usd), SUM(usd)
                 FROM events
                 WHERE session_id = ?1
                 GROUP BY category_group, category_label, mcp_server, leaf
                 ORDER BY SUM(usd) DESC",
            )?;
            let rows = stmt.query_map(params![session_id], |r| {
                Ok(ToolRow {
                    group: r.get(0)?,
                    label: r.get(1)?,
                    mcp_server: r.get(2)?,
                    tool: r.get(3)?,
                    tokens: r.get(4)?,
                    cached_usd: r.get(5)?,
                    rewrote_usd: r.get(6)?,
                    fresh_usd: r.get(7)?,
                    output_usd: r.get(8)?,
                    usd: r.get(9)?,
                })
            })?;
            for r in rows {
                tools.push(r?);
            }
        }

        // Cache breaks stored on turns
        let mut cache_breaks = Vec::new();
        {
            let mut stmt = guard.prepare(
                "SELECT turn_idx, cache_break_kind, cache_break_evicted, cache_break_extra_usd, cache_break_detail
                 FROM turns
                 WHERE session_id = ?1 AND cache_break_kind IS NOT NULL
                 ORDER BY turn_idx ASC",
            )?;
            let rows = stmt.query_map(params![session_id], |r| {
                let kind_str: String = r.get(1)?;
                Ok((
                    r.get::<_, i64>(0)?,
                    kind_str,
                    r.get::<_, i64>(2)?.max(0) as u64,
                    r.get::<_, f64>(3)?,
                    r.get::<_, Option<String>>(4)?.unwrap_or_default(),
                ))
            })?;
            for r in rows {
                let (turn_idx, kind_str, evicted_tokens, extra_usd, detail) = r?;
                if let Some(kind) = CacheBreakKind::from_db_str(&kind_str) {
                    cache_breaks.push(CacheBreak {
                        turn_idx,
                        kind,
                        evicted_tokens,
                        extra_usd,
                        detail,
                    });
                }
            }
        }

        // Bloat advisor from events
        let mut diag_rows = Vec::new();
        {
            let mut stmt = guard.prepare(
                "SELECT turn_idx, zone, bucket, tool, mcp_server, block_hash, cal_tokens, usd
                 FROM events WHERE session_id = ?1",
            )?;
            let rows = stmt.query_map(params![session_id], |r| {
                let z_str: String = r.get(1)?;
                let b_str: String = r.get(2)?;
                Ok(EventRowForDiag {
                    turn_idx: r.get(0)?,
                    zone: if z_str == "output" {
                        Zone::Output
                    } else {
                        Zone::Input
                    },
                    bucket: match b_str.as_str() {
                        "system" => Bucket::System,
                        "schema" => Bucket::Schema,
                        "thinking" => Bucket::Thinking,
                        "tool_use" => Bucket::ToolUse,
                        "tool_result" => Bucket::ToolResult,
                        _ => Bucket::Text,
                    },
                    tool: r.get(3)?,
                    mcp_server: r.get(4)?,
                    block_hash: r.get(5)?,
                    cal_tokens: r.get(6)?,
                    usd: r.get(7)?,
                })
            })?;
            for r in rows {
                diag_rows.push(r?);
            }
        }

        let mut diagnostics = analyze_session_bloat(&diag_rows);
        diagnostics.cache_breaks = cache_breaks;

        Ok(Some(SessionDetail {
            summary,
            latest_main_occupancy,
            categories,
            tools,
            diagnostics,
        }))
    }

    pub fn drill_calls(
        &self,
        session_id: &str,
        group: &str,
        label: &str,
        tool: Option<&str>,
    ) -> anyhow::Result<Vec<CallRow>> {
        let guard = self.conn.lock().expect("store mutex poisoned");
        let mut out = Vec::new();
        if let Some(tool_name) = tool {
            let mut stmt = guard.prepare(
                "SELECT turn_idx, COALESCE(skill, tool, '—'), COALESCE(wire_type, bucket),
                        cal_tokens, cached_usd, rewrote_usd, fresh_usd, output_usd, usd, block_hash
                 FROM events
                 WHERE session_id = ?1 AND category_group = ?2 AND category_label = ?3
                   AND COALESCE(skill, tool, '—') = ?4
                 ORDER BY usd DESC
                 LIMIT 200",
            )?;
            let rows =
                stmt.query_map(params![session_id, group, label, tool_name], map_call_row)?;
            for r in rows {
                out.push(r?);
            }
        } else {
            let mut stmt = guard.prepare(
                "SELECT turn_idx, COALESCE(skill, tool, '—'), COALESCE(wire_type, bucket),
                        cal_tokens, cached_usd, rewrote_usd, fresh_usd, output_usd, usd, block_hash
                 FROM events
                 WHERE session_id = ?1 AND category_group = ?2 AND category_label = ?3
                 ORDER BY usd DESC
                 LIMIT 200",
            )?;
            let rows = stmt.query_map(params![session_id, group, label], map_call_row)?;
            for r in rows {
                out.push(r?);
            }
        }
        Ok(out)
    }

    pub fn data_version(&self) -> anyhow::Result<(u64, i64)> {
        let gen = self.write_gen.load(Ordering::Acquire);
        let guard = self.conn.lock().expect("store mutex poisoned");
        let v: i64 = guard.pragma_query_value(None, "data_version", |r| r.get(0))?;
        Ok((gen, v))
    }

    pub fn block_count(&self) -> anyhow::Result<i64> {
        let guard = self.conn.lock().expect("store mutex poisoned");
        let n: i64 = guard.query_row("SELECT COUNT(*) FROM blocks", [], |r| r.get(0))?;
        Ok(n)
    }
}

fn map_call_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<CallRow> {
    Ok(CallRow {
        turn_idx: r.get(0)?,
        tool: r.get(1)?,
        wire_type: r.get(2)?,
        tokens: r.get(3)?,
        cached_usd: r.get(4)?,
        rewrote_usd: r.get(5)?,
        fresh_usd: r.get(6)?,
        output_usd: r.get(7)?,
        usd: r.get(8)?,
        block_hash: r.get(9)?,
    })
}

impl PriorHistoryLookup for Store {
    fn find_prior_turn(&self, response_id: &str) -> Option<PriorTurnState> {
        let guard = self.conn.lock().ok()?;
        let row: Option<(String, Option<String>)> = guard
            .query_row(
                "SELECT session_id, carried_messages_json FROM turns WHERE response_id = ?1 LIMIT 1",
                params![response_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()
            .ok()?;
        let (session_id, json_opt) = row?;
        let carried_messages = json_opt
            .as_deref()
            .and_then(|s| serde_json::from_str(s).ok())
            .unwrap_or_default();
        Some(PriorTurnState {
            session_id,
            carried_messages,
        })
    }
}
