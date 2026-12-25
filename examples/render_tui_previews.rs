use std::fmt::Write as _;
use std::fs;
use std::path::Path;
use std::sync::Arc;

use costray::demo::seed_demo_sessions;
use costray::pricing::PricingTable;
use costray::store::Store;
use costray::tui::app::AppState;
use costray::tui::render::draw;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::backend::TestBackend;
use ratatui::buffer::Buffer;
use ratatui::style::{Color, Modifier};
use ratatui::Terminal;

fn key(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, KeyModifiers::NONE)
}

fn color_to_hex(color: Color, is_bg: bool) -> &'static str {
    match color {
        Color::Reset => {
            if is_bg {
                "#0d1117"
            } else {
                "#e6edf3"
            }
        }
        Color::Black => "#0d1117",
        Color::Red => "#ff7b72",
        Color::Green => "#3fb950",
        Color::Yellow => "#e3b341",
        Color::Blue => "#58a6ff",
        Color::Magenta => "#d2a8ff",
        Color::Cyan => "#39c5cf",
        Color::Gray => "#8b949e",
        Color::DarkGray => "#30363d",
        Color::LightRed => "#ffa198",
        Color::LightGreen => "#56d364",
        Color::LightYellow => "#f2cc60",
        Color::LightBlue => "#79c0ff",
        Color::LightMagenta => "#e2c5ff",
        Color::LightCyan => "#56d4dd",
        Color::White => "#f0f6fc",
        _ => {
            if is_bg {
                "#0d1117"
            } else {
                "#e6edf3"
            }
        }
    }
}

fn xml_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            c => out.push(c),
        }
    }
    out
}

fn is_box_char(sym: &str) -> bool {
    matches!(
        sym,
        "─" | "│" | "┌" | "┐" | "└" | "┘" | "├" | "┤" | "┬" | "┴" | "┼"
    )
}

fn draw_box_glyph(svg: &mut String, sym: &str, x: f64, y: f64, w: f64, h: f64, stroke: &str) {
    let cx = x + w * 0.5;
    let cy = y + h * 0.5;
    let x2 = x + w;
    let y2 = y + h;
    let _ = match sym {
        "─" => writeln!(
            svg,
            r##"  <line x1="{x:.2}" y1="{cy:.2}" x2="{x2:.2}" y2="{cy:.2}" stroke="{stroke}" stroke-width="1.2"/>"##
        ),
        "│" => writeln!(
            svg,
            r##"  <line x1="{cx:.2}" y1="{y:.2}" x2="{cx:.2}" y2="{y2:.2}" stroke="{stroke}" stroke-width="1.2"/>"##
        ),
        "┌" => writeln!(
            svg,
            r##"  <path d="M {cx:.2} {y2:.2} L {cx:.2} {cy:.2} L {x2:.2} {cy:.2}" fill="none" stroke="{stroke}" stroke-width="1.2"/>"##
        ),
        "┐" => writeln!(
            svg,
            r##"  <path d="M {x:.2} {cy:.2} L {cx:.2} {cy:.2} L {cx:.2} {y2:.2}" fill="none" stroke="{stroke}" stroke-width="1.2"/>"##
        ),
        "└" => writeln!(
            svg,
            r##"  <path d="M {cx:.2} {y:.2} L {cx:.2} {cy:.2} L {x2:.2} {cy:.2}" fill="none" stroke="{stroke}" stroke-width="1.2"/>"##
        ),
        "┘" => writeln!(
            svg,
            r##"  <path d="M {x:.2} {cy:.2} L {cx:.2} {cy:.2} L {cx:.2} {y:.2}" fill="none" stroke="{stroke}" stroke-width="1.2"/>"##
        ),
        _ => Ok(()),
    };
}

fn buffer_to_svg(buf: &Buffer, title: &str) -> String {
    let cols = buf.area.width as usize;
    let rows = buf.area.height as usize;

    // 13.5px monospace advance is ~8.13px across DejaVu Sans Mono / JetBrains Mono / SF Mono / Menlo
    let char_w: f64 = 8.13;
    let line_h: f64 = 18.0;
    let pad_x: f64 = 18.0;
    let title_h: f64 = 36.0;
    let pad_top: f64 = 10.0;
    let pad_bottom: f64 = 16.0;

    let width = (pad_x * 2.0 + cols as f64 * char_w).ceil() as usize;
    let height = (title_h + pad_top + rows as f64 * line_h + pad_bottom).ceil() as usize;

    let mut svg = String::with_capacity(64 * 1024);
    let _ = writeln!(
        svg,
        r##"<svg xmlns="http://www.w3.org/2000/svg" width="{width}" height="{height}" viewBox="0 0 {width} {height}">"##
    );
    let _ = writeln!(
        svg,
        r##"  <defs>
    <style>
      .t {{ font-family: 'JetBrains Mono', 'SF Mono', Menlo, Consolas, 'DejaVu Sans Mono', monospace; font-size: 13.5px; white-space: pre; }}
      .b {{ font-weight: 700; }}
      .title {{ font-family: -apple-system, BlinkMacSystemFont, 'Segoe UI', Helvetica, Arial, sans-serif; font-size: 12.5px; font-weight: 600; fill: #8b949e; }}
    </style>
  </defs>"##
    );
    // Outer terminal window with macOS title bar
    let _ = writeln!(
        svg,
        r##"  <rect x="0.5" y="0.5" width="{}" height="{}" rx="12" fill="#0d1117" stroke="#30363d" stroke-width="1"/>"##,
        width - 1,
        height - 1
    );
    let _ = writeln!(
        svg,
        r##"  <path d="M 1 12 Q 1 1 12 1 L {} 1 Q {} 1 {} 12 L {} 36 L 1 36 Z" fill="#161b22"/>"##,
        width - 12,
        width - 1,
        width - 1,
        width - 1
    );
    let _ = writeln!(
        svg,
        r##"  <line x1="1" y1="36" x2="{}" y2="36" stroke="#30363d" stroke-width="1"/>"##,
        width - 1
    );
    // Window control dots
    svg.push_str(
        r##"  <circle cx="20" cy="18.5" r="5.5" fill="#ff5f56"/>
  <circle cx="38" cy="18.5" r="5.5" fill="#ffbd2e"/>
  <circle cx="56" cy="18.5" r="5.5" fill="#27c93f"/>
"##,
    );
    let _ = writeln!(
        svg,
        r##"  <text x="{}" y="23" text-anchor="middle" class="title">{}</text>"##,
        width / 2,
        xml_escape(title)
    );

    // 1. Background highlight rectangles
    for y in 0..rows {
        let py = title_h + pad_top + y as f64 * line_h;
        let mut x = 0usize;
        while x < cols {
            let cell = &buf[(x as u16, y as u16)];
            let bg = cell.bg;
            if bg != Color::Reset && bg != Color::Black {
                let start = x;
                while x < cols && buf[(x as u16, y as u16)].bg == bg {
                    x += 1;
                }
                let rx = pad_x + start as f64 * char_w;
                let rw = (x - start) as f64 * char_w;
                let fill = if bg == Color::DarkGray {
                    "#1f2937"
                } else {
                    color_to_hex(bg, true)
                };
                let _ = writeln!(
                    svg,
                    r##"  <rect x="{rx:.2}" y="{py:.2}" width="{rw:.2}" height="{line_h:.2}" fill="{fill}"/>"##
                );
            } else {
                x += 1;
            }
        }
    }

    // 2. Render crisp box-drawing lines, solid bar segments, and aligned text spans
    for y in 0..rows {
        let py = title_h + pad_top + y as f64 * line_h;
        let baseline = py + 13.5;
        let mut x = 0usize;
        while x < cols {
            let cell = &buf[(x as u16, y as u16)];
            let sym = cell.symbol();

            // Contiguous horizontal border segment ─ drawn as one smooth SVG line
            if sym == "─" {
                let fg = cell.fg;
                let start = x;
                while x < cols
                    && buf[(x as u16, y as u16)].symbol() == "─"
                    && buf[(x as u16, y as u16)].fg == fg
                {
                    x += 1;
                }
                let x1 = pad_x + start as f64 * char_w;
                let x2 = pad_x + x as f64 * char_w;
                let cy = py + line_h * 0.5;
                let stroke = if fg == Color::DarkGray {
                    "#484f58"
                } else {
                    color_to_hex(fg, false)
                };
                let _ = writeln!(
                    svg,
                    r##"  <line x1="{x1:.2}" y1="{cy:.2}" x2="{x2:.2}" y2="{cy:.2}" stroke="{stroke}" stroke-width="1.2"/>"##
                );
                continue;
            }

            if is_box_char(sym) {
                let stroke = if cell.fg == Color::DarkGray {
                    "#484f58"
                } else {
                    color_to_hex(cell.fg, false)
                };
                draw_box_glyph(
                    &mut svg,
                    sym,
                    pad_x + x as f64 * char_w,
                    py,
                    char_w,
                    line_h,
                    stroke,
                );
                x += 1;
                continue;
            }

            // Solid Context Window bar blocks █ and empty track ·
            if sym == "█" || sym == "·" {
                let fg = cell.fg;
                let target = sym;
                let start = x;
                while x < cols
                    && buf[(x as u16, y as u16)].symbol() == target
                    && buf[(x as u16, y as u16)].fg == fg
                {
                    x += 1;
                }
                if target == "█" {
                    let rx = pad_x + start as f64 * char_w;
                    let rw = (x - start) as f64 * char_w + 0.3;
                    let fill = color_to_hex(fg, false);
                    let _ = writeln!(
                        svg,
                        r##"  <rect x="{rx:.2}" y="{:.2}" width="{rw:.2}" height="12.0" rx="1.5" fill="{fill}"/>"##,
                        py + 3.0
                    );
                } else if x - start >= 6 {
                    // Track background for free context window space
                    let rx = pad_x + start as f64 * char_w;
                    let rw = (x - start) as f64 * char_w;
                    let _ = writeln!(
                        svg,
                        r##"  <rect x="{rx:.2}" y="{:.2}" width="{rw:.2}" height="12.0" rx="1.5" fill="#21262d"/>"##,
                        py + 3.0
                    );
                } else {
                    // Normal separator middle dot '·'
                    let tx = pad_x + start as f64 * char_w;
                    let fill = if fg == Color::DarkGray {
                        "#6e7681"
                    } else {
                        color_to_hex(fg, false)
                    };
                    let dots = "·".repeat(x - start);
                    let _ = writeln!(
                        svg,
                        r##"  <text x="{tx:.2}" y="{baseline:.2}" fill="{fill}" class="t" xml:space="preserve">{dots}</text>"##
                    );
                }
                continue;
            }

            if sym.is_empty() || sym == " " {
                x += 1;
                continue;
            }

            let fg = cell.fg;
            let bold = cell.modifier.contains(Modifier::BOLD);
            let start = x;
            let mut run = String::new();
            while x < cols {
                let c = &buf[(x as u16, y as u16)];
                let cs = c.symbol();
                if cs == "█" || cs == "·" || is_box_char(cs) {
                    break;
                }
                if cs == " " {
                    let mut look = x;
                    while look < cols && buf[(look as u16, y as u16)].symbol() == " " {
                        look += 1;
                    }
                    if look < cols
                        && !is_box_char(buf[(look as u16, y as u16)].symbol())
                        && buf[(look as u16, y as u16)].symbol() != "█"
                        && buf[(look as u16, y as u16)].symbol() != "·"
                        && buf[(look as u16, y as u16)].fg == fg
                        && buf[(look as u16, y as u16)]
                            .modifier
                            .contains(Modifier::BOLD)
                            == bold
                        && look - x <= 3
                    {
                        for _ in x..look {
                            run.push(' ');
                        }
                        x = look;
                        continue;
                    } else {
                        break;
                    }
                }
                if c.fg != fg || c.modifier.contains(Modifier::BOLD) != bold {
                    break;
                }
                run.push_str(cs);
                x += 1;
            }
            if !run.trim().is_empty() {
                let tx = pad_x + start as f64 * char_w;
                let fill = if fg == Color::DarkGray {
                    "#6e7681"
                } else {
                    color_to_hex(fg, false)
                };
                let cls = if bold { "t b" } else { "t" };
                let _ = writeln!(
                    svg,
                    r##"  <text x="{tx:.2}" y="{baseline:.2}" fill="{fill}" class="{cls}" xml:space="preserve">{}</text>"##,
                    xml_escape(&run)
                );
            }
        }
    }

    svg.push_str("</svg>\n");
    svg
}

fn main() -> anyhow::Result<()> {
    let out_dir = Path::new("assets");
    fs::create_dir_all(out_dir)?;

    let store = Arc::new(Store::open_in_memory()?);
    let pricing = PricingTable::default_embedded();
    seed_demo_sessions(&store, &pricing)?;

    let mut app = AppState::new(
        Arc::clone(&store),
        Some(5.00),
        Some("127.0.0.1:18080".parse()?),
    )?;

    let width = 108;
    let height = 27;

    // 1. Home view
    {
        let mut terminal = Terminal::new(TestBackend::new(width, height))?;
        app.handle_key(key(KeyCode::Down));
        app.handle_key(key(KeyCode::Down));
        terminal.draw(|f| draw(f, &mut app))?;
        let svg = buffer_to_svg(
            terminal.backend().buffer(),
            "costray proxy --tui  ·  Home (Multi-Agent Sessions)",
        );
        fs::write(out_dir.join("costray-home.svg"), svg)?;
    }

    // 2. Detail view (Claude Opus 4.6 session, expanded MCP tools -> playwright)
    {
        app.handle_key(key(KeyCode::Enter)); // open demo-claude-payments
                                             // Expand Row 0 (Messages · system tool use+output) and Row 1 (Static · MCP tools)
        app.handle_key(key(KeyCode::Down)); // move to Static · MCP tools
        app.handle_key(key(KeyCode::Enter)); // expand Static · MCP tools -> shows github, postgres, playwright
        app.handle_key(key(KeyCode::Down)); // move to playwright MCP server
        app.handle_key(key(KeyCode::Enter)); // expand playwright -> shows 3 tools

        let mut terminal = Terminal::new(TestBackend::new(width, height))?;
        terminal.draw(|f| draw(f, &mut app))?;
        let svg = buffer_to_svg(
            terminal.backend().buffer(),
            "costray  ·  Detail: Context Window & 4-Level Cost Drilldown",
        );
        fs::write(out_dir.join("costray-detail.svg"), svg)?;
    }

    // 3. Diagnostics & Savings Tab
    {
        app.handle_key(key(KeyCode::Tab));
        let mut terminal = Terminal::new(TestBackend::new(width, height))?;
        terminal.draw(|f| draw(f, &mut app))?;
        let svg = buffer_to_svg(
            terminal.backend().buffer(),
            "costray  ·  Diagnostics & Savings Advisor (Cache Breaks + Unused MCP + Bloat)",
        );
        fs::write(out_dir.join("costray-diagnostics.svg"), svg)?;
    }

    println!("Generated assets/costray-home.svg, assets/costray-detail.svg, assets/costray-diagnostics.svg");
    Ok(())
}
