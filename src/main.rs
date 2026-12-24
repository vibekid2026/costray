use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

use anyhow::bail;
use clap::{Parser, Subcommand};
use serde_json::json;

use costray::adapters::{parse_capture, EmptyPriorLookup, RawCapture};
use costray::config::{default_data_dir, Config, UpstreamConfig};
use costray::demo::seed_demo_sessions;
use costray::pricing::PricingTable;
use costray::proxy::{start_proxy, ProxyConfig};
use costray::redact::Redactor;
use costray::report::{
    format_tokens, format_usd, render_global_report, render_session_report, ReportFormat,
};
use costray::store::import_cost_xray::{import_sessions_dir, import_single_session_dir};
use costray::store::Store;
use costray::tokenizer::TokenCounter;
use costray::tui::run_tui;
use costray::wrap::{run_wrap, WrapOptions};

#[derive(Parser, Debug)]
#[command(
    name = "costray",
    version,
    about = "Blazing-fast Rust context-window & cost X-ray for AI coding agents"
)]
struct Cli {
    /// Override SQLite database path (default ~/.costray/costray.db)
    #[arg(long, global = true)]
    db: Option<PathBuf>,

    /// Override pricing TOML file path (default ~/.costray/prices.toml)
    #[arg(long, global = true)]
    prices: Option<PathBuf>,

    #[command(subcommand)]
    command: Option<Commands>,
}

#[derive(Subcommand, Debug)]
enum Commands {
    /// Launch interactive ratatui TUI (default when no subcommand given)
    Tui {
        /// Optional spend alert threshold shown in TUI header
        #[arg(long)]
        budget: Option<f64>,
    },
    /// Run standalone multi-upstream reverse proxy on 127.0.0.1
    Proxy {
        #[arg(long)]
        port: Option<u16>,
        #[arg(long)]
        anthropic_upstream: Option<String>,
        #[arg(long)]
        openai_upstream: Option<String>,
        #[arg(long)]
        gemini_upstream: Option<String>,
        #[arg(long)]
        budget: Option<f64>,
        #[arg(long)]
        no_redact: bool,
        /// Run proxy and interactive TUI together in one terminal
        #[arg(long)]
        tui: bool,
    },
    /// Run an AI coding agent behind an ephemeral zero-CA reverse proxy
    Wrap {
        #[arg(long)]
        budget: Option<f64>,
        #[arg(long)]
        quiet: bool,
        #[arg(long)]
        no_redact: bool,
        /// Command and arguments to run (after `--`)
        #[arg(last = true, required = true)]
        cmd: Vec<String>,
    },
    /// Show database stats, sessions, total spend, and cache-hit rate
    Status,
    /// Generate cost & diagnostics reports (table, md, json, csv)
    Report {
        /// Session ID (omit with --all to summarize all sessions)
        session_id: Option<String>,
        #[arg(long, value_enum, default_value_t = ReportFormat::Table)]
        format: ReportFormat,
        #[arg(long)]
        diagnostics: bool,
        #[arg(long)]
        all: bool,
    },
    /// One-shot offline analysis of a cost-xray session directory (does not modify DB)
    Inspect {
        path: PathBuf,
        #[arg(long, value_enum, default_value_t = ReportFormat::Table)]
        format: ReportFormat,
        #[arg(long)]
        diagnostics: bool,
    },
    /// Import existing tigerless-labs/cost-xray sessions into costray SQLite DB
    Import {
        /// Source directory (default ~/.cost-xray/sessions)
        #[arg(long)]
        from: Option<PathBuf>,
    },
    /// Inspect embedded model pricing table and local TOML overrides offline
    Prices {
        /// Filter or resolve a specific model name
        #[arg(long)]
        model: Option<String>,
    },
    /// Seed realistic multi-agent demo sessions (Claude, Codex, Gemini) for instant preview
    Demo,
    /// Built-in pipeline throughput & latency self-benchmark
    Bench {
        /// Number of synthetic turns to process
        #[arg(long, default_value_t = 500)]
        turns: usize,
    },
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("warn")),
        )
        .with_writer(std::io::stderr)
        .init();

    let cli = Cli::parse();
    let cfg = match Config::load() {
        Ok(c) => c,
        Err(e) => {
            tracing::warn!("failed to load config.toml, using defaults: {e:#}");
            Config::default()
        }
    };
    let db_path = cli.db.unwrap_or(cfg.db_path);
    let prices_path = cli.prices.or(Some(cfg.prices_path));

    match cli.command {
        None => {
            let store = Arc::new(Store::open(&db_path)?);
            run_tui(store, cfg.budget_usd, None)?;
        }
        Some(Commands::Tui { budget }) => {
            let store = Arc::new(Store::open(&db_path)?);
            run_tui(store, budget.or(cfg.budget_usd), None)?;
        }
        Some(Commands::Proxy {
            port,
            anthropic_upstream,
            openai_upstream,
            gemini_upstream,
            budget,
            no_redact,
            tui,
        }) => {
            let store = Arc::new(Store::open(&db_path)?);
            let pricing = Arc::new(PricingTable::load_with_overrides(prices_path.as_deref()));
            let mut upstreams: UpstreamConfig = cfg.upstreams;
            if let Some(u) = anthropic_upstream {
                upstreams.anthropic = u;
            }
            if let Some(u) = openai_upstream {
                upstreams.openai = u;
            }
            if let Some(u) = gemini_upstream {
                upstreams.gemini = u;
            }
            let port = port.unwrap_or(cfg.proxy_port);
            let bind_addr: SocketAddr = format!("127.0.0.1:{port}").parse()?;
            let budget_val = budget.or(cfg.budget_usd);
            let handle = start_proxy(
                ProxyConfig {
                    bind_addr,
                    upstreams,
                    tap_max_bytes: cfg.tap_max_bytes,
                    budget_usd: budget_val,
                    redact: !no_redact && cfg.redact,
                    wrap_hint: None,
                },
                Arc::clone(&store),
                pricing,
            )
            .await?;

            if tui {
                let addr = handle.addr;
                let tui_res =
                    tokio::task::spawn_blocking(move || run_tui(store, budget_val, Some(addr)))
                        .await?;
                handle.shutdown().await;
                tui_res?;
            } else {
                let p = handle.addr.port();
                eprintln!("costray proxy listening on http://127.0.0.1:{p}");
                eprintln!("  ANTHROPIC_BASE_URL=http://127.0.0.1:{p}/anthropic");
                eprintln!("  OPENAI_BASE_URL=http://127.0.0.1:{p}/openai/v1");
                eprintln!("  GEMINI_API_BASE=http://127.0.0.1:{p}/gemini");
                eprintln!("  CODE_ASSIST_ENDPOINT=http://127.0.0.1:{p}/gemini-internal");
                eprintln!("  OPENROUTER_BASE_URL=http://127.0.0.1:{p}/openrouter/v1");
                eprintln!("Press Ctrl+C to stop.");
                tokio::signal::ctrl_c().await?;
                handle.shutdown().await;
            }
        }
        Some(Commands::Wrap {
            budget,
            quiet,
            no_redact,
            cmd,
        }) => {
            let code = run_wrap(WrapOptions {
                command: cmd,
                db_path,
                prices_path,
                budget_usd: budget.or(cfg.budget_usd),
                quiet,
                redact: !no_redact && cfg.redact,
            })
            .await?;
            if code != 0 {
                std::process::exit(code);
            }
        }
        Some(Commands::Status) => {
            let store = Store::open(&db_path)?;
            let sessions = store.list_sessions()?;
            let blocks = store.block_count()?;
            let total_turns: i64 = sessions.iter().map(|s| s.n_turns).sum();
            let total_usd: f64 = sessions.iter().map(|s| s.total_usd).sum();
            let cached: f64 = sessions.iter().map(|s| s.total_cached).sum();
            let total_in: f64 = sessions.iter().map(|s| s.total_input()).sum();
            let hit_pct = if total_in > 0.0 {
                (cached / total_in) * 100.0
            } else {
                0.0
            };
            let db_bytes = std::fs::metadata(&db_path).map(|m| m.len()).unwrap_or(0);
            println!("costray status");
            println!(
                "  DB Path      : {} ({:.1} KB)",
                db_path.display(),
                db_bytes as f64 / 1024.0
            );
            println!("  Sessions     : {}", sessions.len());
            println!("  Turns        : {total_turns}");
            println!("  Dedup Blocks : {blocks}");
            println!("  Total Spend  : {}", format_usd(total_usd));
            println!("  Cache Hit    : {hit_pct:.1}%");
        }
        Some(Commands::Report {
            session_id,
            format,
            diagnostics,
            all,
        }) => {
            let store = Store::open(&db_path)?;
            if all || session_id.is_none() {
                let sessions = store.list_sessions()?;
                if sessions.is_empty() && format == ReportFormat::Table {
                    println!(
                        "No sessions recorded yet. Run `costray demo` or `costray wrap -- claude`."
                    );
                } else {
                    print!("{}", render_global_report(&sessions, format));
                }
            } else if let Some(sid) = session_id {
                let Some(detail) = store.get_session_detail(&sid)? else {
                    bail!("session '{sid}' not found in {}", db_path.display());
                };
                print!("{}", render_session_report(&detail, format, diagnostics));
            }
        }
        Some(Commands::Inspect {
            path,
            format,
            diagnostics,
        }) => {
            let store = Store::open_in_memory()?;
            let pricing = PricingTable::load_with_overrides(prices_path.as_deref());
            let redactor = Redactor::new(true);
            let tc = TokenCounter::new();
            let stats = if path.join("raw.jsonl").exists() {
                import_single_session_dir(&path, &store, &pricing, &redactor, &tc)?
            } else {
                import_sessions_dir(&path, &store, &pricing, &redactor, &tc)?
            };
            if stats.turns_imported == 0 {
                bail!("no completed turns found under {}", path.display());
            }
            let sessions = store.list_sessions()?;
            if sessions.len() == 1 {
                let detail = store
                    .get_session_detail(&sessions[0].id)?
                    .expect("imported session exists");
                print!("{}", render_session_report(&detail, format, diagnostics));
            } else {
                print!("{}", render_global_report(&sessions, format));
            }
        }
        Some(Commands::Import { from }) => {
            let src = from.unwrap_or_else(|| {
                dirs::home_dir()
                    .unwrap_or_else(|| PathBuf::from("."))
                    .join(".cost-xray")
                    .join("sessions")
            });
            let store = Store::open(&db_path)?;
            let pricing = PricingTable::load_with_overrides(prices_path.as_deref());
            let redactor = Redactor::new(true);
            let tc = TokenCounter::new();
            let t0 = Instant::now();
            let stats = import_sessions_dir(&src, &store, &pricing, &redactor, &tc)?;
            println!(
                "Imported {} turns ({} skipped duplicates) across {} sessions from {} in {:.1} ms",
                stats.turns_imported,
                stats.turns_skipped,
                stats.sessions_scanned,
                src.display(),
                t0.elapsed().as_secs_f64() * 1000.0
            );
        }
        Some(Commands::Prices { model }) => {
            let table = PricingTable::load_with_overrides(prices_path.as_deref());
            if let Some(m) = model {
                let (p, st) = table.resolve(&m, 50_000);
                println!("Model       : {m} ({})", st.as_str());
                println!("Input       : ${:.2} / 1M", p.input);
                println!("Output      : ${:.2} / 1M", p.output);
                println!("Cache Read  : ${:.3} / 1M", p.cache_read);
                println!("Cache Write : ${:.3} / 1M (5m)", p.cache_write_5m);
                println!("Window      : {} tokens", format_tokens(p.window as f64));
                if let Some(th) = p.long_context_threshold {
                    println!(
                        "Long Ctx    : >{} tokens ({:.1}x in / {:.1}x out)",
                        format_tokens(th as f64),
                        p.long_context_input_mult,
                        p.long_context_output_mult
                    );
                }
            } else {
                println!(
                    "{:<28} {:>8} {:>8} {:>9} {:>9} {:>8}",
                    "MODEL", "IN/1M", "OUT/1M", "C.READ", "C.WRITE", "WINDOW"
                );
                println!("{}", "─".repeat(76));
                for (name, p) in table.list_models() {
                    println!(
                        "{:<28} {:>7.2}$ {:>7.2}$ {:>8.3}$ {:>8.3}$ {:>8}",
                        name,
                        p.input,
                        p.output,
                        p.cache_read,
                        p.cache_write_5m,
                        format_tokens(p.window as f64)
                    );
                }
                println!(
                    "\nOverride rates locally in {}",
                    default_data_dir().join("prices.toml").display()
                );
            }
        }
        Some(Commands::Demo) => {
            let store = Store::open(&db_path)?;
            let pricing = PricingTable::load_with_overrides(prices_path.as_deref());
            let n = seed_demo_sessions(&store, &pricing)?;
            println!(
                "Seeded {n} demo sessions into {}. Run `costray` to explore the TUI or `costray report --all`.",
                db_path.display()
            );
        }
        Some(Commands::Bench { turns }) => {
            run_self_bench(turns)?;
        }
    }

    Ok(())
}

fn run_self_bench(turns: usize) -> anyhow::Result<()> {
    let store = Store::open_in_memory()?;
    let pricing = PricingTable::default_embedded();
    let redactor = Redactor::new(true);
    let tc = TokenCounter::new();
    tc.warm();

    let tools = json!([
        {"name": "Read", "description": "Read a file", "input_schema": {"type": "object"}},
        {"name": "mcp__github__search", "description": "Search GitHub code", "input_schema": {"type": "object"}},
        {"name": "mcp__playwright__click", "description": "Browser click", "input_schema": {"type": "object"}}
    ]);
    let sys = "You are a coding agent. Primary working directory: /workspace/bench";

    let t0 = Instant::now();
    for i in 0..turns {
        let sid = format!("bench-sess-{}", i % 10);
        let req = json!({
            "model": "claude-sonnet-4-6",
            "system": sys,
            "tools": tools,
            "messages": [
                {"role": "user", "content": format!("Analyze module #{i} and check tests")}
            ]
        });
        let resp = json!({
            "content": [{"type": "text", "text": format!("Checked module #{i}: all invariants pass.")}],
            "usage": {"input_tokens": 500, "cache_read_input_tokens": 12_000, "cache_creation_input_tokens": 400, "output_tokens": 150}
        });
        let cap = RawCapture {
            ts: 1700000000.0 + i as f64,
            host: "api.anthropic.com".into(),
            path: "/v1/messages".into(),
            status: 200,
            request_headers: vec![("x-claude-code-session-id".into(), sid)],
            response_content_type: "application/json".into(),
            request_body: serde_json::to_vec(&req)?,
            response_body: serde_json::to_vec(&resp)?,
            connection_id: None,
            ws_frames: None,
        };
        if let Some(parsed) = parse_capture(&cap, None, &EmptyPriorLookup, &redactor, &tc) {
            let _ = store.ingest_turn(&parsed, &pricing)?;
        }
    }
    let elapsed = t0.elapsed();
    let ms = elapsed.as_secs_f64() * 1000.0;
    let tps = (turns as f64) / elapsed.as_secs_f64().max(1e-9);
    println!("costray self-benchmark ({turns} turns across 10 sessions)");
    println!("  Total wall time : {ms:.1} ms");
    println!("  Throughput      : {tps:.0} turns/sec");
    println!(
        "  Per-turn avg    : {:.3} ms/turn",
        ms / turns.max(1) as f64
    );
    println!("  Dedup blocks    : {}", store.block_count()?);
    Ok(())
}
