use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{
    Block, Borders, Cell, Clear, Paragraph, Row, Table, TableState, Tabs, Wrap,
};
use ratatui::Frame;

use crate::report::{format_tokens, format_ts, format_usd};
use crate::tui::app::{AppState, DetailTab, Screen};

pub fn draw(frame: &mut Frame, app: &mut AppState) {
    let area = frame.area();
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(3),
            Constraint::Min(8),
            Constraint::Length(1),
        ])
        .split(area);

    draw_header(frame, app, chunks[0]);
    match app.screen {
        Screen::Home => draw_home(frame, app, chunks[1]),
        Screen::Detail => draw_detail(frame, app, chunks[1]),
    }
    draw_footer(frame, app, chunks[2]);

    if let Some(ref modal) = app.inspector {
        draw_inspector_modal(frame, modal, area);
    }
    if app.show_help {
        draw_help_modal(frame, area);
    }
}

fn draw_header(frame: &mut Frame, app: &AppState, area: Rect) {
    let total_usd = app.total_spend_usd();
    let cache_pct = app.overall_cache_hit_pct();
    let mut spans = vec![
        Span::styled(
            " costray ",
            Style::default()
                .fg(Color::Black)
                .bg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        ),
        Span::raw(format!(
            "  Spend: {}  │  Sessions: {}  │  Cache Hit: {:.1}%",
            format_usd(total_usd),
            app.sessions.len(),
            cache_pct
        )),
    ];
    if let Some(limit) = app.budget_usd {
        let over = total_usd >= limit;
        spans.push(Span::raw("  │  "));
        spans.push(Span::styled(
            format!("Budget: {} / {}", format_usd(total_usd), format_usd(limit)),
            Style::default()
                .fg(if over { Color::Red } else { Color::Green })
                .add_modifier(Modifier::BOLD),
        ));
    }
    if let Some(addr) = app.live_proxy_addr {
        spans.push(Span::raw("  │  "));
        spans.push(Span::styled(
            format!("LIVE :{port}", port = addr.port()),
            Style::default()
                .fg(Color::LightGreen)
                .add_modifier(Modifier::BOLD),
        ));
    }

    let header = Paragraph::new(Line::from(spans)).block(
        Block::default()
            .borders(Borders::ALL)
            .border_style(Style::default().fg(Color::DarkGray)),
    );
    frame.render_widget(header, area);
}

fn draw_home(frame: &mut Frame, app: &mut AppState, area: Rect) {
    if app.sessions.is_empty() {
        let empty = Paragraph::new(vec![
            Line::from(""),
            Line::from(Span::styled(
                "No AI coding agent sessions captured yet.",
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            )),
            Line::from(""),
            Line::from("  1. Preview immediately with realistic demo sessions:"),
            Line::from(Span::styled(
                "       costray demo && costray",
                Style::default().fg(Color::Yellow),
            )),
            Line::from(""),
            Line::from("  2. Wrap any agent with zero-CA reverse proxy:"),
            Line::from(Span::styled(
                "       costray wrap -- claude",
                Style::default().fg(Color::Green),
            )),
            Line::from(Span::styled(
                "       costray wrap -- gemini",
                Style::default().fg(Color::Green),
            )),
            Line::from(""),
            Line::from("  3. Import existing tigerless-labs/cost-xray captures:"),
            Line::from(Span::styled(
                "       costray import",
                Style::default().fg(Color::Magenta),
            )),
        ])
        .block(
            Block::default()
                .title(" Getting Started ")
                .borders(Borders::ALL)
                .border_style(Style::default().fg(Color::Cyan)),
        );
        frame.render_widget(empty, area);
        return;
    }

    let mut title = format!(" Sessions · Sort: {} ", app.sort_order.label());
    if app.search_active || !app.search_query.is_empty() {
        title.push_str(&format!("│ Filter: /{}_ ", app.search_query));
    }

    let header = Row::new([
        "Agent / Project / Session",
        "Turns",
        "Cache%",
        "Tokens",
        "Cost",
        "Updated",
    ])
    .style(
        Style::default()
            .fg(Color::DarkGray)
            .add_modifier(Modifier::BOLD),
    );

    let rows: Vec<Row> = app
        .home_rows
        .iter()
        .map(|r| {
            let indent = "  ".repeat(r.depth);
            let arrow = if r.expandable {
                if r.expanded {
                    "▾ "
                } else {
                    "▸ "
                }
            } else {
                "• "
            };
            let label_style = match r.depth {
                0 => Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
                1 => Style::default().fg(Color::Yellow),
                _ => Style::default().fg(Color::White),
            };
            Row::new(vec![
                Cell::from(format!("{indent}{arrow}{}", r.label)).style(label_style),
                Cell::from(format!("{:>5}", r.turns)),
                Cell::from(format!("{:>5.1}%", r.cache_pct)),
                Cell::from(format!("{:>8}", format_tokens(r.tokens))),
                Cell::from(format!("{:>9}", format_usd(r.usd)))
                    .style(Style::default().fg(Color::LightGreen)),
                Cell::from(format_ts(r.updated)).style(Style::default().fg(Color::DarkGray)),
            ])
        })
        .collect();

    let widths = [
        Constraint::Min(26),
        Constraint::Length(6),
        Constraint::Length(7),
        Constraint::Length(9),
        Constraint::Length(10),
        Constraint::Length(16),
    ];

    let table = Table::new(rows, widths)
        .header(header)
        .block(
            Block::default()
                .title(title)
                .borders(Borders::ALL)
                .border_style(Style::default().fg(Color::Cyan)),
        )
        .row_highlight_style(
            Style::default()
                .bg(Color::DarkGray)
                .add_modifier(Modifier::BOLD),
        );

    let mut state = TableState::default();
    if !app.home_rows.is_empty() {
        state.select(Some(app.home_cursor));
    }
    frame.render_stateful_widget(table, area, &mut state);
}

fn draw_detail(frame: &mut Frame, app: &mut AppState, area: Rect) {
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(6),
            Constraint::Length(3),
            Constraint::Min(6),
        ])
        .split(area);

    // 1. Top Context Window Occupancy Bar
    if let Some(ref detail) = app.detail {
        let s = &detail.summary;
        let title = if let Some(ref occ) = detail.latest_main_occupancy {
            let pct = (occ.total_used / occ.window_size as f64) * 100.0;
            format!(
                " Context Window · {} · Turn #{} ({} / {} — {:.1}%) ",
                s.model,
                occ.turn_idx,
                format_tokens(occ.total_used),
                format_tokens(occ.window_size as f64),
                pct
            )
        } else {
            format!(" Context Window · {} ", s.model)
        };

        let bar_width = area.width.saturating_sub(6) as usize;
        let lines = if let Some(ref occ) = detail.latest_main_occupancy {
            let win = occ.window_size.max(1) as f64;
            let segments: &[(&str, f64, Color)] = &[
                ("Sys", occ.system_tokens, Color::Cyan),
                ("MCP", occ.mcp_tools_tokens, Color::Magenta),
                (
                    "Tools",
                    occ.system_tools_tokens + occ.skills_tokens,
                    Color::Blue,
                ),
                ("Msgs", occ.messages_tokens, Color::Green),
                ("Think", occ.thinking_tokens, Color::Yellow),
                ("Out", occ.output_tokens, Color::White),
            ];
            let mut bar_spans = Vec::new();
            let mut used_cells = 0usize;
            for &(_, tok, color) in segments {
                let cells = ((tok / win) * bar_width as f64).round() as usize;
                let clamped = cells.min(bar_width.saturating_sub(used_cells));
                if clamped > 0 {
                    bar_spans.push(Span::styled(
                        "█".repeat(clamped),
                        Style::default().fg(color),
                    ));
                    used_cells += clamped;
                }
            }
            let free_cells = bar_width.saturating_sub(used_cells);
            if free_cells > 0 {
                bar_spans.push(Span::styled(
                    "·".repeat(free_cells),
                    Style::default().fg(Color::DarkGray),
                ));
            }
            let mut legend = Vec::new();
            for &(name, tok, color) in segments {
                legend.push(Span::styled("■ ", Style::default().fg(color)));
                legend.push(Span::raw(format!("{name} {}  ", format_tokens(tok))));
            }
            vec![
                Line::from(bar_spans),
                Line::from(legend),
                Line::from(Span::styled(
                    format!(
                        "Session: {} │ Turns: {} │ Cache Hit: {:.1}% │ Bill: {}",
                        if s.name.is_empty() { &s.id } else { &s.name },
                        s.n_turns,
                        s.cache_hit_pct(),
                        format_usd(s.total_usd)
                    ),
                    Style::default().fg(Color::Gray),
                )),
            ]
        } else {
            vec![Line::from("No main turns recorded yet.")]
        };

        let p = Paragraph::new(lines).block(
            Block::default()
                .title(title)
                .borders(Borders::ALL)
                .border_style(Style::default().fg(Color::Magenta)),
        );
        frame.render_widget(p, chunks[0]);
    }

    // 2. Tab Selector
    let diag_badge = app
        .detail
        .as_ref()
        .map(|d| {
            let n = d.diagnostics.cache_breaks.len()
                + d.diagnostics.unused_mcp_servers.len()
                + d.diagnostics.lingering_tool_results.len();
            if n > 0 {
                format!("2: Diagnostics & Savings ({n})")
            } else {
                "2: Diagnostics & Savings".to_string()
            }
        })
        .unwrap_or_else(|| "2: Diagnostics & Savings".to_string());

    let tabs = Tabs::new(vec!["1: Cost Breakdown".to_string(), diag_badge])
        .select(match app.detail_tab {
            DetailTab::CostBreakdown => 0,
            DetailTab::Diagnostics => 1,
        })
        .block(Block::default().borders(Borders::ALL))
        .highlight_style(
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        );
    frame.render_widget(tabs, chunks[1]);

    // 3. Active Tab Content
    match app.detail_tab {
        DetailTab::CostBreakdown => draw_cost_drilldown(frame, app, chunks[2]),
        DetailTab::Diagnostics => draw_diagnostics(frame, app, chunks[2]),
    }
}

fn draw_cost_drilldown(frame: &mut Frame, app: &mut AppState, area: Rect) {
    let header = Row::new([
        "Source", "Tokens", "Cached", "Write", "Fresh", "Output", "Total",
    ])
    .style(
        Style::default()
            .fg(Color::DarkGray)
            .add_modifier(Modifier::BOLD),
    );

    let rows: Vec<Row> = app
        .drill_rows
        .iter()
        .map(|r| {
            let indent = "  ".repeat(r.depth);
            let arrow = if r.expandable {
                if r.expanded {
                    "▾ "
                } else {
                    "▸ "
                }
            } else {
                "  "
            };
            let style = match r.depth {
                0 => Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
                1 => Style::default().fg(Color::Magenta),
                2 => Style::default().fg(Color::Yellow),
                _ => Style::default().fg(Color::White),
            };
            Row::new(vec![
                Cell::from(format!("{indent}{arrow}{}", r.label)).style(style),
                Cell::from(format!("{:>8}", format_tokens(r.tokens))),
                Cell::from(format!("{:>8}", format_usd(r.cached_usd))),
                Cell::from(format!("{:>8}", format_usd(r.rewrote_usd))),
                Cell::from(format!("{:>8}", format_usd(r.fresh_usd))),
                Cell::from(format!("{:>8}", format_usd(r.output_usd))),
                Cell::from(format!("{:>9}", format_usd(r.usd)))
                    .style(Style::default().fg(Color::LightGreen)),
            ])
        })
        .collect();

    let widths = [
        Constraint::Min(24),
        Constraint::Length(9),
        Constraint::Length(9),
        Constraint::Length(9),
        Constraint::Length(9),
        Constraint::Length(9),
        Constraint::Length(10),
    ];

    let table = Table::new(rows, widths)
        .header(header)
        .block(
            Block::default()
                .title(" Cost Breakdown (Enter to expand / inspect raw block) ")
                .borders(Borders::ALL)
                .border_style(Style::default().fg(Color::Cyan)),
        )
        .row_highlight_style(
            Style::default()
                .bg(Color::DarkGray)
                .add_modifier(Modifier::BOLD),
        );

    let mut state = TableState::default();
    if !app.drill_rows.is_empty() {
        state.select(Some(app.drill_cursor));
    }
    frame.render_stateful_widget(table, area, &mut state);
}

fn draw_diagnostics(frame: &mut Frame, app: &AppState, area: Rect) {
    let mut lines: Vec<Line> = Vec::new();
    if let Some(ref detail) = app.detail {
        let d = &detail.diagnostics;

        lines.push(Line::from(Span::styled(
            "Prompt Cache Breaks",
            Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
        )));
        if d.cache_breaks.is_empty() {
            lines.push(Line::from("  ✓ No prompt cache invalidations detected."));
        } else {
            for cb in &d.cache_breaks {
                lines.push(Line::from(vec![
                    Span::styled(
                        format!("  • Turn #{} [{}] ", cb.turn_idx, cb.kind.as_str()),
                        Style::default().fg(Color::Yellow),
                    ),
                    Span::raw(format!(
                        "evicted {} tokens (+{} extra) — {}",
                        format_tokens(cb.evicted_tokens as f64),
                        format_usd(cb.extra_usd),
                        cb.detail
                    )),
                ]));
            }
        }

        lines.push(Line::from(""));
        lines.push(Line::from(Span::styled(
            "Unused MCP Servers (Schema Bloat)",
            Style::default()
                .fg(Color::Magenta)
                .add_modifier(Modifier::BOLD),
        )));
        if d.unused_mcp_servers.is_empty() {
            lines.push(Line::from("  ✓ All configured MCP servers were invoked."));
        } else {
            for u in &d.unused_mcp_servers {
                lines.push(Line::from(format!(
                    "  • mcp:{} ({} tools, ~{} tok/turn × {} turns, 0 calls) — wasted {}",
                    u.server,
                    u.n_tools,
                    format_tokens(u.avg_schema_tokens),
                    u.turns_present,
                    format_usd(u.wasted_usd)
                )));
            }
        }

        lines.push(Line::from(""));
        lines.push(Line::from(Span::styled(
            "Heavy Lingering Tool Results",
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        )));
        if d.lingering_tool_results.is_empty() {
            lines.push(Line::from("  ✓ No oversized lingering tool outputs."));
        } else {
            for l in &d.lingering_tool_results {
                lines.push(Line::from(format!(
                    "  • {} (~{} tok re-sent across {} turns) — cumulative {}",
                    l.tool,
                    format_tokens(l.avg_tokens),
                    l.turns_seen,
                    format_usd(l.cumulative_usd)
                )));
            }
        }

        lines.push(Line::from(""));
        lines.push(Line::from(Span::styled(
            format!(
                "Estimated Reclaimable Waste: {}",
                format_usd(d.total_reclaimable_usd)
            ),
            Style::default()
                .fg(Color::LightGreen)
                .add_modifier(Modifier::BOLD),
        )));
    }

    let p = Paragraph::new(lines)
        .scroll((app.diag_scroll, 0))
        .wrap(Wrap { trim: false })
        .block(
            Block::default()
                .title(" Diagnostics & Savings Advisor ")
                .borders(Borders::ALL)
                .border_style(Style::default().fg(Color::Yellow)),
        );
    frame.render_widget(p, area);
}

fn draw_footer(frame: &mut Frame, app: &AppState, area: Rect) {
    let text = if let Some(ref toast) = app.status_toast {
        format!(" {toast}")
    } else if app.search_active {
        " Type to filter · Enter apply · Esc clear ".to_string()
    } else {
        match app.screen {
            Screen::Home => {
                " ↑↓/jk move · Enter open/toggle · / filter · s sort · r refresh · ? help · q quit "
                    .to_string()
            }
            Screen::Detail => {
                " ↑↓/jk move · Enter expand/inspect · Tab switch tab · e export MD · Esc back · ? help · q quit "
                    .to_string()
            }
        }
    };
    let footer = Paragraph::new(text).style(Style::default().fg(Color::DarkGray));
    frame.render_widget(footer, area);
}

fn draw_inspector_modal(frame: &mut Frame, modal: &crate::tui::app::InspectorModal, area: Rect) {
    let popup = centered_rect(86, 80, area);
    frame.render_widget(Clear, popup);
    let p = Paragraph::new(modal.content.as_str())
        .scroll((modal.scroll, 0))
        .wrap(Wrap { trim: false })
        .block(
            Block::default()
                .title(format!(
                    " Block Inspector · {} (↑↓ scroll, Esc close) ",
                    modal.title
                ))
                .borders(Borders::ALL)
                .border_style(Style::default().fg(Color::LightCyan)),
        );
    frame.render_widget(p, popup);
}

fn draw_help_modal(frame: &mut Frame, area: Rect) {
    let popup = centered_rect(64, 60, area);
    frame.render_widget(Clear, popup);
    let lines = vec![
        Line::from(Span::styled(
            "costray Keybindings",
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        )),
        Line::from(""),
        Line::from("  ↑/↓ or j/k    Move selection / scroll"),
        Line::from("  Enter / →     Open session, expand node, or inspect block"),
        Line::from("  ← / Esc       Collapse node, close modal, or return Home"),
        Line::from("  Tab / 1 / 2   Switch Cost Breakdown / Diagnostics tabs"),
        Line::from("  /             Filter sessions on Home screen"),
        Line::from("  s             Cycle sort (Recent / Cost / Cache %)"),
        Line::from("  e             Export active session report to Markdown"),
        Line::from("  r             Force refresh from SQLite"),
        Line::from("  ?             Toggle this help overlay"),
        Line::from("  q             Quit"),
    ];
    let p = Paragraph::new(lines).block(
        Block::default()
            .title(" Help (Esc to close) ")
            .borders(Borders::ALL)
            .border_style(Style::default().fg(Color::Cyan)),
    );
    frame.render_widget(p, popup);
}

fn centered_rect(percent_x: u16, percent_y: u16, r: Rect) -> Rect {
    let vert = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Percentage((100 - percent_y) / 2),
            Constraint::Percentage(percent_y),
            Constraint::Percentage((100 - percent_y) / 2),
        ])
        .split(r);
    Layout::default()
        .direction(Direction::Horizontal)
        .constraints([
            Constraint::Percentage((100 - percent_x) / 2),
            Constraint::Percentage(percent_x),
            Constraint::Percentage((100 - percent_x) / 2),
        ])
        .split(vert[1])[1]
}
