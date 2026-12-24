use std::collections::{BTreeMap, HashSet};
use std::net::SocketAddr;
use std::sync::Arc;

use crossterm::event::{KeyCode, KeyEvent};

use crate::report::{render_session_report, ReportFormat};
use crate::store::{CallRow, CategoryRow, SessionDetail, SessionSummary, Store};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Screen {
    Home,
    Detail,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DetailTab {
    CostBreakdown,
    Diagnostics,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SortOrder {
    Recent,
    CostDesc,
    CacheAsc,
}

impl SortOrder {
    pub fn next(self) -> Self {
        match self {
            Self::Recent => Self::CostDesc,
            Self::CostDesc => Self::CacheAsc,
            Self::CacheAsc => Self::Recent,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Recent => "Recent",
            Self::CostDesc => "Cost ↓",
            Self::CacheAsc => "Cache ↑",
        }
    }
}

#[derive(Debug, Clone)]
pub enum HomeRowKind {
    Agent(String),
    Project(String, String),
    Session(String),
}

#[derive(Debug, Clone)]
pub struct HomeRow {
    pub kind: HomeRowKind,
    pub depth: usize,
    pub expanded: bool,
    pub expandable: bool,
    pub label: String,
    pub turns: i64,
    pub cache_pct: f64,
    pub tokens: f64,
    pub usd: f64,
    pub updated: f64,
}

#[derive(Debug, Clone)]
pub enum DrillRowKind {
    Category {
        group: String,
        label: String,
    },
    McpServer {
        group: String,
        label: String,
        server: String,
    },
    Tool {
        group: String,
        label: String,
        tool: String,
    },
    Call {
        turn_idx: i64,
        tool: String,
        block_hash: Option<String>,
    },
}

#[derive(Debug, Clone)]
pub struct DrillRow {
    pub key: String,
    pub kind: DrillRowKind,
    pub depth: usize,
    pub expanded: bool,
    pub expandable: bool,
    pub label: String,
    pub tokens: f64,
    pub cached_usd: f64,
    pub rewrote_usd: f64,
    pub fresh_usd: f64,
    pub output_usd: f64,
    pub usd: f64,
}

#[derive(Debug, Clone)]
pub struct InspectorModal {
    pub title: String,
    pub content: String,
    pub scroll: u16,
}

pub struct AppState {
    pub store: Arc<Store>,
    pub budget_usd: Option<f64>,
    pub live_proxy_addr: Option<SocketAddr>,
    pub screen: Screen,
    pub detail_tab: DetailTab,
    pub sort_order: SortOrder,
    pub search_active: bool,
    pub search_query: String,
    pub show_help: bool,
    pub status_toast: Option<String>,

    // Home state
    pub sessions: Vec<SessionSummary>,
    pub home_collapsed: HashSet<String>,
    pub home_rows: Vec<HomeRow>,
    pub home_cursor: usize,

    // Detail state
    pub active_session_id: Option<String>,
    pub detail: Option<SessionDetail>,
    pub drill_expanded: HashSet<String>,
    pub drill_calls_cache: BTreeMap<String, Vec<CallRow>>,
    pub drill_rows: Vec<DrillRow>,
    pub drill_cursor: usize,
    pub diag_scroll: u16,
    pub inspector: Option<InspectorModal>,

    pub last_data_version: (u64, i64),
}

impl AppState {
    pub fn new(
        store: Arc<Store>,
        budget_usd: Option<f64>,
        live_proxy_addr: Option<SocketAddr>,
    ) -> anyhow::Result<Self> {
        let ver = store.data_version().unwrap_or((0, 0));
        let mut app = Self {
            store,
            budget_usd,
            live_proxy_addr,
            screen: Screen::Home,
            detail_tab: DetailTab::CostBreakdown,
            sort_order: SortOrder::Recent,
            search_active: false,
            search_query: String::new(),
            show_help: false,
            status_toast: None,
            sessions: Vec::new(),
            home_collapsed: HashSet::new(),
            home_rows: Vec::new(),
            home_cursor: 0,
            active_session_id: None,
            detail: None,
            drill_expanded: HashSet::new(),
            drill_calls_cache: BTreeMap::new(),
            drill_rows: Vec::new(),
            drill_cursor: 0,
            diag_scroll: 0,
            inspector: None,
            last_data_version: ver,
        };
        app.refresh()?;
        Ok(app)
    }

    pub fn refresh(&mut self) -> anyhow::Result<()> {
        self.sessions = self.store.list_sessions()?;
        self.rebuild_home_rows();
        if let Some(ref sid) = self.active_session_id.clone() {
            self.detail = self.store.get_session_detail(sid)?;
            self.drill_calls_cache.clear();
            self.rebuild_drill_rows();
        }
        self.last_data_version = self.store.data_version().unwrap_or(self.last_data_version);
        Ok(())
    }

    pub fn poll_if_changed(&mut self) {
        if let Ok(v) = self.store.data_version() {
            if v != self.last_data_version {
                let _ = self.refresh();
            }
        }
    }

    pub fn total_spend_usd(&self) -> f64 {
        self.sessions.iter().map(|s| s.total_usd).sum()
    }

    pub fn overall_cache_hit_pct(&self) -> f64 {
        let cached: f64 = self.sessions.iter().map(|s| s.total_cached).sum();
        let inp: f64 = self.sessions.iter().map(SessionSummary::total_input).sum();
        if inp > 0.0 {
            (cached / inp) * 100.0
        } else {
            0.0
        }
    }

    pub fn rebuild_home_rows(&mut self) {
        let q = self.search_query.to_ascii_lowercase();
        let mut filtered: Vec<&SessionSummary> = self
            .sessions
            .iter()
            .filter(|s| {
                q.is_empty()
                    || s.agent.to_ascii_lowercase().contains(&q)
                    || s.project.to_ascii_lowercase().contains(&q)
                    || s.name.to_ascii_lowercase().contains(&q)
                    || s.id.to_ascii_lowercase().contains(&q)
                    || s.model.to_ascii_lowercase().contains(&q)
            })
            .collect();

        match self.sort_order {
            SortOrder::Recent => filtered.sort_by(|a, b| b.last_seen.total_cmp(&a.last_seen)),
            SortOrder::CostDesc => filtered.sort_by(|a, b| b.total_usd.total_cmp(&a.total_usd)),
            SortOrder::CacheAsc => {
                filtered.sort_by(|a, b| a.cache_hit_pct().total_cmp(&b.cache_hit_pct()))
            }
        }

        // Group Agent -> Project -> Sessions
        let mut by_agent: BTreeMap<String, BTreeMap<String, Vec<&SessionSummary>>> =
            BTreeMap::new();
        for s in filtered {
            by_agent
                .entry(s.agent.clone())
                .or_default()
                .entry(s.project.clone())
                .or_default()
                .push(s);
        }

        let mut rows = Vec::new();
        for (agent, projects) in by_agent {
            let mut a_turns = 0;
            let mut a_usd = 0.0;
            let mut a_tokens = 0.0;
            let mut a_cached = 0.0;
            let mut a_inp = 0.0;
            let mut a_upd = 0.0f64;
            for list in projects.values() {
                for s in list {
                    a_turns += s.n_turns;
                    a_usd += s.total_usd;
                    a_tokens += s.total_tokens();
                    a_cached += s.total_cached;
                    a_inp += s.total_input();
                    a_upd = a_upd.max(s.last_seen);
                }
            }
            let a_key = format!("agent:{agent}");
            let a_expanded = !self.home_collapsed.contains(&a_key);
            rows.push(HomeRow {
                kind: HomeRowKind::Agent(agent.clone()),
                depth: 0,
                expanded: a_expanded,
                expandable: true,
                label: agent.clone(),
                turns: a_turns,
                cache_pct: if a_inp > 0.0 {
                    (a_cached / a_inp) * 100.0
                } else {
                    0.0
                },
                tokens: a_tokens,
                usd: a_usd,
                updated: a_upd,
            });
            if !a_expanded {
                continue;
            }
            for (proj, list) in projects {
                let p_turns: i64 = list.iter().map(|s| s.n_turns).sum();
                let p_usd: f64 = list.iter().map(|s| s.total_usd).sum();
                let p_tokens: f64 = list.iter().map(|s| s.total_tokens()).sum();
                let p_cached: f64 = list.iter().map(|s| s.total_cached).sum();
                let p_inp: f64 = list.iter().map(|s| s.total_input()).sum();
                let p_upd: f64 = list.iter().map(|s| s.last_seen).fold(0.0, f64::max);
                let p_key = format!("proj:{agent}|{proj}");
                let p_expanded = !self.home_collapsed.contains(&p_key);
                rows.push(HomeRow {
                    kind: HomeRowKind::Project(agent.clone(), proj.clone()),
                    depth: 1,
                    expanded: p_expanded,
                    expandable: true,
                    label: proj.clone(),
                    turns: p_turns,
                    cache_pct: if p_inp > 0.0 {
                        (p_cached / p_inp) * 100.0
                    } else {
                        0.0
                    },
                    tokens: p_tokens,
                    usd: p_usd,
                    updated: p_upd,
                });
                if !p_expanded {
                    continue;
                }
                for s in list {
                    let lbl = if s.name.is_empty() {
                        s.id.clone()
                    } else {
                        format!("{} ({})", s.name, s.model)
                    };
                    rows.push(HomeRow {
                        kind: HomeRowKind::Session(s.id.clone()),
                        depth: 2,
                        expanded: false,
                        expandable: false,
                        label: lbl,
                        turns: s.n_turns,
                        cache_pct: s.cache_hit_pct(),
                        tokens: s.total_tokens(),
                        usd: s.total_usd,
                        updated: s.last_seen,
                    });
                }
            }
        }
        self.home_rows = rows;
        if !self.home_rows.is_empty() {
            self.home_cursor = self.home_cursor.min(self.home_rows.len() - 1);
        } else {
            self.home_cursor = 0;
        }
    }

    pub fn open_session(&mut self, session_id: &str) -> anyhow::Result<()> {
        self.active_session_id = Some(session_id.to_string());
        self.detail = self.store.get_session_detail(session_id)?;
        self.drill_expanded.clear();
        self.drill_calls_cache.clear();
        self.drill_cursor = 0;
        self.diag_scroll = 0;
        self.detail_tab = DetailTab::CostBreakdown;
        self.inspector = None;
        self.screen = Screen::Detail;
        self.rebuild_drill_rows();
        Ok(())
    }

    pub fn rebuild_drill_rows(&mut self) {
        let Some(ref detail) = self.detail else {
            self.drill_rows.clear();
            return;
        };
        let sid = detail.summary.id.clone();
        let mut rows = Vec::new();
        for cat in &detail.categories {
            let cat_key = format!("cat:{}|{}", cat.group, cat.label);
            let cat_exp = self.drill_expanded.contains(&cat_key);
            rows.push(category_to_drill_row(cat, cat_key.clone(), cat_exp));
            if !cat_exp {
                continue;
            }

            let matching_tools: Vec<_> = detail
                .tools
                .iter()
                .filter(|t| t.group == cat.group && t.label == cat.label)
                .collect();

            let has_mcp_servers = matching_tools.iter().any(|t| t.mcp_server.is_some());
            if has_mcp_servers {
                let mut by_srv: BTreeMap<String, Vec<_>> = BTreeMap::new();
                for t in matching_tools {
                    let srv = t.mcp_server.clone().unwrap_or_else(|| "—".to_string());
                    by_srv.entry(srv).or_default().push(t);
                }
                let mut srv_entries: Vec<(String, f64, Vec<_>)> = by_srv
                    .into_iter()
                    .map(|(srv, list)| {
                        let usd: f64 = list.iter().map(|t| t.usd).sum();
                        (srv, usd, list)
                    })
                    .collect();
                srv_entries.sort_by(|a, b| b.1.total_cmp(&a.1));

                for (srv, _, list) in srv_entries {
                    let srv_key = format!("srv:{}|{}|{}", cat.group, cat.label, srv);
                    let srv_exp = self.drill_expanded.contains(&srv_key);
                    rows.push(DrillRow {
                        key: srv_key.clone(),
                        kind: DrillRowKind::McpServer {
                            group: cat.group.clone(),
                            label: cat.label.clone(),
                            server: srv.clone(),
                        },
                        depth: 1,
                        expanded: srv_exp,
                        expandable: true,
                        label: format!("mcp:{srv}"),
                        tokens: list.iter().map(|t| t.tokens).sum(),
                        cached_usd: list.iter().map(|t| t.cached_usd).sum(),
                        rewrote_usd: list.iter().map(|t| t.rewrote_usd).sum(),
                        fresh_usd: list.iter().map(|t| t.fresh_usd).sum(),
                        output_usd: list.iter().map(|t| t.output_usd).sum(),
                        usd: list.iter().map(|t| t.usd).sum(),
                    });
                    if !srv_exp {
                        continue;
                    }
                    for t in list {
                        push_tool_and_calls(
                            &self.store,
                            &self.drill_expanded,
                            &mut self.drill_calls_cache,
                            &mut rows,
                            &sid,
                            cat,
                            t,
                            2,
                        );
                    }
                }
            } else {
                for t in matching_tools {
                    push_tool_and_calls(
                        &self.store,
                        &self.drill_expanded,
                        &mut self.drill_calls_cache,
                        &mut rows,
                        &sid,
                        cat,
                        t,
                        1,
                    );
                }
            }
        }
        self.drill_rows = rows;
        if !self.drill_rows.is_empty() {
            self.drill_cursor = self.drill_cursor.min(self.drill_rows.len() - 1);
        } else {
            self.drill_cursor = 0;
        }
    }

    /// Returns `true` if the application should quit.
    pub fn handle_key(&mut self, key: KeyEvent) -> bool {
        self.status_toast = None;

        // Help overlay intercepts Esc / ? / q
        if self.show_help {
            if matches!(
                key.code,
                KeyCode::Esc | KeyCode::Char('?') | KeyCode::Char('q')
            ) {
                self.show_help = false;
            }
            return false;
        }

        // Inspector modal intercepts scrolling & Esc
        if let Some(ref mut modal) = self.inspector {
            match key.code {
                KeyCode::Esc | KeyCode::Enter | KeyCode::Char('q') => {
                    self.inspector = None;
                }
                KeyCode::Down | KeyCode::Char('j') => {
                    modal.scroll = modal.scroll.saturating_add(1);
                }
                KeyCode::Up | KeyCode::Char('k') => {
                    modal.scroll = modal.scroll.saturating_sub(1);
                }
                KeyCode::PageDown => {
                    modal.scroll = modal.scroll.saturating_add(10);
                }
                KeyCode::PageUp => {
                    modal.scroll = modal.scroll.saturating_sub(10);
                }
                _ => {}
            }
            return false;
        }

        // Search input mode on Home
        if self.search_active {
            match key.code {
                KeyCode::Esc => {
                    self.search_active = false;
                    self.search_query.clear();
                    self.rebuild_home_rows();
                }
                KeyCode::Enter => {
                    self.search_active = false;
                }
                KeyCode::Backspace => {
                    self.search_query.pop();
                    self.rebuild_home_rows();
                }
                KeyCode::Char(c) => {
                    self.search_query.push(c);
                    self.rebuild_home_rows();
                }
                _ => {}
            }
            return false;
        }

        match key.code {
            KeyCode::Char('q') => return true,
            KeyCode::Char('?') => {
                self.show_help = true;
                return false;
            }
            KeyCode::Char('r') => {
                let _ = self.refresh();
                self.status_toast = Some("Refreshed".to_string());
                return false;
            }
            _ => {}
        }

        match self.screen {
            Screen::Home => self.handle_home_key(key),
            Screen::Detail => self.handle_detail_key(key),
        }
        false
    }

    fn handle_home_key(&mut self, key: KeyEvent) {
        match key.code {
            KeyCode::Down | KeyCode::Char('j') => {
                if !self.home_rows.is_empty() {
                    self.home_cursor = (self.home_cursor + 1).min(self.home_rows.len() - 1);
                }
            }
            KeyCode::Up | KeyCode::Char('k') => {
                self.home_cursor = self.home_cursor.saturating_sub(1);
            }
            KeyCode::Home => self.home_cursor = 0,
            KeyCode::End => {
                if !self.home_rows.is_empty() {
                    self.home_cursor = self.home_rows.len() - 1;
                }
            }
            KeyCode::Char('/') => {
                self.search_active = true;
            }
            KeyCode::Char('s') => {
                self.sort_order = self.sort_order.next();
                self.rebuild_home_rows();
                self.status_toast = Some(format!("Sort: {}", self.sort_order.label()));
            }
            KeyCode::Enter | KeyCode::Right => {
                if let Some(row) = self.home_rows.get(self.home_cursor).cloned() {
                    match row.kind {
                        HomeRowKind::Agent(a) => {
                            let k = format!("agent:{a}");
                            if !self.home_collapsed.remove(&k) {
                                self.home_collapsed.insert(k);
                            }
                            self.rebuild_home_rows();
                        }
                        HomeRowKind::Project(a, p) => {
                            let k = format!("proj:{a}|{p}");
                            if !self.home_collapsed.remove(&k) {
                                self.home_collapsed.insert(k);
                            }
                            self.rebuild_home_rows();
                        }
                        HomeRowKind::Session(sid) => {
                            let _ = self.open_session(&sid);
                        }
                    }
                }
            }
            KeyCode::Left => {
                if let Some(row) = self.home_rows.get(self.home_cursor).cloned() {
                    match row.kind {
                        HomeRowKind::Agent(a) => {
                            self.home_collapsed.insert(format!("agent:{a}"));
                            self.rebuild_home_rows();
                        }
                        HomeRowKind::Project(a, p) => {
                            self.home_collapsed.insert(format!("proj:{a}|{p}"));
                            self.rebuild_home_rows();
                        }
                        HomeRowKind::Session(_) => {}
                    }
                }
            }
            _ => {}
        }
    }

    fn handle_detail_key(&mut self, key: KeyEvent) {
        match key.code {
            KeyCode::Esc => {
                self.screen = Screen::Home;
                return;
            }
            KeyCode::Tab => {
                self.detail_tab = match self.detail_tab {
                    DetailTab::CostBreakdown => DetailTab::Diagnostics,
                    DetailTab::Diagnostics => DetailTab::CostBreakdown,
                };
                return;
            }
            KeyCode::Char('1') => {
                self.detail_tab = DetailTab::CostBreakdown;
                return;
            }
            KeyCode::Char('2') => {
                self.detail_tab = DetailTab::Diagnostics;
                return;
            }
            KeyCode::Char('e') => {
                if let Some(ref detail) = self.detail {
                    let md = render_session_report(detail, ReportFormat::Markdown, true);
                    let safe_id: String = detail
                        .summary
                        .id
                        .chars()
                        .map(|c| {
                            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                                c
                            } else {
                                '_'
                            }
                        })
                        .collect();
                    let fname = format!("costray-{safe_id}.md");
                    match std::fs::write(&fname, md) {
                        Ok(()) => self.status_toast = Some(format!("Exported {fname}")),
                        Err(e) => self.status_toast = Some(format!("Export failed: {e}")),
                    }
                }
                return;
            }
            _ => {}
        }

        match self.detail_tab {
            DetailTab::Diagnostics => match key.code {
                KeyCode::Down | KeyCode::Char('j') => {
                    self.diag_scroll = self.diag_scroll.saturating_add(1);
                }
                KeyCode::Up | KeyCode::Char('k') => {
                    self.diag_scroll = self.diag_scroll.saturating_sub(1);
                }
                _ => {}
            },
            DetailTab::CostBreakdown => match key.code {
                KeyCode::Down | KeyCode::Char('j') => {
                    if !self.drill_rows.is_empty() {
                        self.drill_cursor = (self.drill_cursor + 1).min(self.drill_rows.len() - 1);
                    }
                }
                KeyCode::Up | KeyCode::Char('k') => {
                    self.drill_cursor = self.drill_cursor.saturating_sub(1);
                }
                KeyCode::Home => self.drill_cursor = 0,
                KeyCode::End => {
                    if !self.drill_rows.is_empty() {
                        self.drill_cursor = self.drill_rows.len() - 1;
                    }
                }
                KeyCode::Enter | KeyCode::Right => {
                    if let Some(row) = self.drill_rows.get(self.drill_cursor).cloned() {
                        match row.kind {
                            DrillRowKind::Call {
                                turn_idx,
                                tool,
                                block_hash,
                            } => {
                                let content = block_hash
                                    .as_deref()
                                    .and_then(|h| self.store.get_block(h).ok().flatten())
                                    .unwrap_or_else(|| {
                                        "(synthetic / contentless block — e.g. hidden reasoning or unseen prior)".to_string()
                                    });
                                let content = sanitize_terminal_text(&content);
                                self.inspector = Some(InspectorModal {
                                    title: format!("Turn #{turn_idx} · {tool}"),
                                    content,
                                    scroll: 0,
                                });
                            }
                            _ => {
                                if !self.drill_expanded.remove(&row.key) {
                                    self.drill_expanded.insert(row.key);
                                }
                                self.rebuild_drill_rows();
                            }
                        }
                    }
                }
                KeyCode::Left => {
                    if let Some(row) = self.drill_rows.get(self.drill_cursor).cloned() {
                        if self.drill_expanded.remove(&row.key) {
                            self.rebuild_drill_rows();
                        } else {
                            self.screen = Screen::Home;
                        }
                    } else {
                        self.screen = Screen::Home;
                    }
                }
                _ => {}
            },
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn push_tool_and_calls(
    store: &Store,
    drill_expanded: &HashSet<String>,
    drill_calls_cache: &mut BTreeMap<String, Vec<CallRow>>,
    rows: &mut Vec<DrillRow>,
    sid: &str,
    cat: &CategoryRow,
    t: &crate::store::ToolRow,
    depth: usize,
) {
    let tool_key = format!("tool:{}|{}|{}", cat.group, cat.label, t.tool);
    let tool_exp = drill_expanded.contains(&tool_key);
    rows.push(DrillRow {
        key: tool_key.clone(),
        kind: DrillRowKind::Tool {
            group: cat.group.clone(),
            label: cat.label.clone(),
            tool: t.tool.clone(),
        },
        depth,
        expanded: tool_exp,
        expandable: true,
        label: t.tool.clone(),
        tokens: t.tokens,
        cached_usd: t.cached_usd,
        rewrote_usd: t.rewrote_usd,
        fresh_usd: t.fresh_usd,
        output_usd: t.output_usd,
        usd: t.usd,
    });
    if !tool_exp {
        return;
    }
    let calls = drill_calls_cache
        .entry(tool_key.clone())
        .or_insert_with(|| {
            store
                .drill_calls(sid, &cat.group, &cat.label, Some(&t.tool))
                .unwrap_or_default()
        });
    for (i, c) in calls.iter().enumerate() {
        rows.push(DrillRow {
            key: format!("{tool_key}|call:{i}"),
            kind: DrillRowKind::Call {
                turn_idx: c.turn_idx,
                tool: c.tool.clone(),
                block_hash: c.block_hash.clone(),
            },
            depth: depth + 1,
            expanded: false,
            expandable: false,
            label: format!("Turn #{} · {}", c.turn_idx, c.wire_type),
            tokens: c.tokens,
            cached_usd: c.cached_usd,
            rewrote_usd: c.rewrote_usd,
            fresh_usd: c.fresh_usd,
            output_usd: c.output_usd,
            usd: c.usd,
        });
    }
}

fn category_to_drill_row(cat: &CategoryRow, key: String, expanded: bool) -> DrillRow {
    DrillRow {
        key,
        kind: DrillRowKind::Category {
            group: cat.group.clone(),
            label: cat.label.clone(),
        },
        depth: 0,
        expanded,
        expandable: true,
        label: format!("{} · {}", cat.group, cat.label),
        tokens: cat.tokens,
        cached_usd: cat.cached_usd,
        rewrote_usd: cat.rewrote_usd,
        fresh_usd: cat.fresh_usd,
        output_usd: cat.output_usd,
        usd: cat.usd,
    }
}

/// Strips ANSI CSI (`\x1b[...`), OSC (`\x1b]...BEL/ST`), standalone ESC sequences,
/// and raw C0/C1 control characters (preserving `\n` and `\t`) to prevent terminal
/// escape injection when displaying captured tool output in the TUI modal.
fn sanitize_terminal_text(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\x1b' {
            match chars.peek().copied() {
                Some('[') => {
                    // CSI sequence: ESC [ <params/intermediates> <final 0x40..=0x7E>
                    chars.next();
                    for c in chars.by_ref() {
                        if ('@'..='~').contains(&c) {
                            break;
                        }
                    }
                }
                Some(']') => {
                    // OSC sequence: ESC ] ... terminated by BEL (\x07) or ST (ESC \)
                    chars.next();
                    while let Some(c) = chars.next() {
                        if c == '\x07' {
                            break;
                        }
                        if c == '\x1b' && chars.peek() == Some(&'\\') {
                            chars.next();
                            break;
                        }
                    }
                }
                Some(_) => {
                    // Two-byte escape sequence
                    chars.next();
                }
                None => {}
            }
        } else if ch == '\n' || ch == '\t' || !ch.is_control() {
            out.push(ch);
        }
    }
    out
}
