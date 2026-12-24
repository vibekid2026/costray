use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::bail;
use tokio::process::Command;
use uuid::Uuid;

use crate::adapters::WrapHint;
use crate::config::{UpstreamConfig, DEFAULT_TAP_MAX_BYTES};
use crate::pricing::PricingTable;
use crate::proxy::{start_proxy, ProxyConfig};
use crate::store::Store;

#[derive(Debug, Clone)]
pub struct WrapOptions {
    pub command: Vec<String>,
    pub db_path: PathBuf,
    pub prices_path: Option<PathBuf>,
    pub budget_usd: Option<f64>,
    pub quiet: bool,
    pub redact: bool,
}

fn looks_like_costray_loopback(
    url: &str,
    costray_active: bool,
    costray_proxy_addr: Option<&str>,
) -> bool {
    let lower = url.to_ascii_lowercase();
    let is_loop = lower.starts_with("http://127.0.0.1:")
        || lower.starts_with("http://localhost:")
        || lower.starts_with("http://[::1]:");
    if !is_loop {
        return false;
    }
    if costray_active {
        return true;
    }
    if let Some(addr) = costray_proxy_addr {
        let trimmed_addr = addr.trim().to_ascii_lowercase();
        if !trimmed_addr.is_empty() && lower.contains(&trimmed_addr) {
            return true;
        }
    }
    false
}

fn clean_upstream(
    raw: &str,
    strip_v1: bool,
    costray_active: bool,
    costray_proxy_addr: Option<&str>,
) -> Option<String> {
    let trimmed = raw.trim().trim_end_matches('/');
    if trimmed.is_empty()
        || looks_like_costray_loopback(trimmed, costray_active, costray_proxy_addr)
    {
        return None;
    }
    if !trimmed.starts_with("http://") && !trimmed.starts_with("https://") {
        return None;
    }
    if strip_v1 {
        Some(trimmed.strip_suffix("/v1").unwrap_or(trimmed).to_string())
    } else {
        Some(trimmed.to_string())
    }
}

/// Computes chained upstreams and injected child environment variables for `costray wrap`.
pub fn build_wrap_env(
    port: u16,
    parent_env: &[(String, String)],
) -> (UpstreamConfig, Vec<(String, String)>) {
    let map: HashMap<&str, &str> = parent_env
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();
    let active = map.get("COSTRAY_ACTIVE").copied() == Some("1");
    let proxy_addr = map.get("COSTRAY_PROXY_ADDR").copied();

    let mut upstreams = UpstreamConfig::default();
    if let Some(v) = map
        .get("ANTHROPIC_BASE_URL")
        .and_then(|s| clean_upstream(s, false, active, proxy_addr))
    {
        upstreams.anthropic = v;
    }
    if let Some(v) = map
        .get("OPENAI_BASE_URL")
        .and_then(|s| clean_upstream(s, true, active, proxy_addr))
    {
        upstreams.openai = v;
    }
    if let Some(v) = map
        .get("GEMINI_API_BASE")
        .or_else(|| map.get("GOOGLE_GEMINI_BASE_URL"))
        .and_then(|s| clean_upstream(s, false, active, proxy_addr))
    {
        upstreams.gemini = v;
    }
    if let Some(v) = map
        .get("CODE_ASSIST_ENDPOINT")
        .and_then(|s| clean_upstream(s, false, active, proxy_addr))
    {
        upstreams.gemini_internal = v;
    }
    if let Some(v) = map
        .get("OPENROUTER_BASE_URL")
        .and_then(|s| clean_upstream(s, true, active, proxy_addr))
    {
        upstreams.openrouter = v;
    }

    let injected = vec![
        (
            "ANTHROPIC_BASE_URL".to_string(),
            format!("http://127.0.0.1:{port}/anthropic"),
        ),
        (
            "OPENAI_BASE_URL".to_string(),
            format!("http://127.0.0.1:{port}/openai/v1"),
        ),
        (
            "GEMINI_API_BASE".to_string(),
            format!("http://127.0.0.1:{port}/gemini"),
        ),
        (
            "GOOGLE_GEMINI_BASE_URL".to_string(),
            format!("http://127.0.0.1:{port}/gemini"),
        ),
        (
            "CODE_ASSIST_ENDPOINT".to_string(),
            format!("http://127.0.0.1:{port}/gemini-internal"),
        ),
        (
            "OPENROUTER_BASE_URL".to_string(),
            format!("http://127.0.0.1:{port}/openrouter/v1"),
        ),
        ("COSTRAY_ACTIVE".to_string(), "1".to_string()),
        (
            "COSTRAY_PROXY_ADDR".to_string(),
            format!("127.0.0.1:{port}"),
        ),
    ];

    (upstreams, injected)
}

#[cfg(unix)]
async fn wait_child_forwarding_signals(
    child: &mut tokio::process::Child,
) -> std::io::Result<std::process::ExitStatus> {
    use tokio::signal::unix::{signal, SignalKind};

    let mut sigint = signal(SignalKind::interrupt())?;
    let mut sigterm = signal(SignalKind::terminate())?;
    loop {
        tokio::select! {
            st = child.wait() => return st,
            Some(()) = sigint.recv() => {
                // Forward SIGINT cleanly (do NOT SIGKILL: interactive agents like Claude Code
                // use Ctrl-C to cancel the current generation while staying alive).
                if let Some(pid) = child.id() {
                    if let Ok(pid_i32) = i32::try_from(pid) {
                        // SAFETY: pid belongs to our live child process; SIGINT is standard POSIX.
                        unsafe {
                            libc::kill(pid_i32, libc::SIGINT);
                        }
                    }
                }
            }
            Some(()) = sigterm.recv() => {
                if let Some(pid) = child.id() {
                    if let Ok(pid_i32) = i32::try_from(pid) {
                        // SAFETY: pid belongs to our live child process; SIGTERM is standard POSIX.
                        unsafe {
                            libc::kill(pid_i32, libc::SIGTERM);
                        }
                    }
                }
            }
        }
    }
}

#[cfg(not(unix))]
async fn wait_child_forwarding_signals(
    child: &mut tokio::process::Child,
) -> std::io::Result<std::process::ExitStatus> {
    loop {
        tokio::select! {
            st = child.wait() => return st,
            _ = tokio::signal::ctrl_c() => {}
        }
    }
}

pub async fn run_wrap(opts: WrapOptions) -> anyhow::Result<i32> {
    if opts.command.is_empty() {
        bail!("costray wrap requires a command after `--`, e.g. `costray wrap -- claude`");
    }

    let store = Arc::new(Store::open(&opts.db_path)?);
    let pricing = Arc::new(PricingTable::load_with_overrides(
        opts.prices_path.as_deref(),
    ));

    let parent_env: Vec<(String, String)> = std::env::vars().collect();
    let (upstreams, _) = build_wrap_env(0, &parent_env);

    let default_sid = format!("wrap-{}", Uuid::new_v4().simple());
    let cwd = std::env::current_dir()
        .ok()
        .map(|p| p.to_string_lossy().to_string());
    let hint = WrapHint {
        cmd_name: Some(opts.command[0].clone()),
        cwd,
        default_session_id: Some(default_sid.clone()),
    };

    let handle = start_proxy(
        ProxyConfig {
            bind_addr: "127.0.0.1:0".parse().expect("valid loopback addr"),
            upstreams,
            tap_max_bytes: DEFAULT_TAP_MAX_BYTES,
            budget_usd: opts.budget_usd,
            redact: opts.redact,
            wrap_hint: Some(hint),
        },
        Arc::clone(&store),
        pricing,
    )
    .await?;

    let (_, injected_env) = build_wrap_env(handle.addr.port(), &parent_env);

    let mut cmd = Command::new(&opts.command[0]);
    if opts.command.len() > 1 {
        cmd.args(&opts.command[1..]);
    }
    for (k, v) in injected_env {
        cmd.env(k, v);
    }

    let before_sessions: HashMap<String, (i64, f64)> = store
        .list_sessions()
        .unwrap_or_default()
        .into_iter()
        .map(|s| (s.id, (s.n_turns, s.total_usd)))
        .collect();

    let mut child = cmd.spawn()?;
    let status = wait_child_forwarding_signals(&mut child).await?;

    handle.shutdown().await;

    if !opts.quiet {
        let after = store.list_sessions().unwrap_or_default();
        let mut new_turns = 0i64;
        let mut new_usd = 0.0f64;
        let mut touched_ids = Vec::new();
        for s in after {
            let (prev_t, prev_u) = before_sessions.get(&s.id).copied().unwrap_or((0, 0.0));
            if s.n_turns > prev_t {
                new_turns += s.n_turns - prev_t;
                new_usd += (s.total_usd - prev_u).max(0.0);
                touched_ids.push((s.id.clone(), s.cache_hit_pct()));
            }
        }
        if new_turns > 0 {
            eprintln!("\n─── costray session summary ───");
            eprintln!("  Turns captured : {new_turns}");
            eprintln!("  Session spend  : ${new_usd:.4}");
            if let Some((sid, hit)) = touched_ids.first() {
                eprintln!("  Cache hit rate : {hit:.1}%");
                if let Ok(Some(detail)) = store.get_session_detail(sid) {
                    if !detail.diagnostics.cache_breaks.is_empty() {
                        let extra: f64 = detail
                            .diagnostics
                            .cache_breaks
                            .iter()
                            .map(|b| b.extra_usd)
                            .sum();
                        eprintln!(
                            "  Cache breaks   : {} (+${extra:.4} extra)",
                            detail.diagnostics.cache_breaks.len()
                        );
                    }
                    if detail.diagnostics.total_reclaimable_usd > 0.001 {
                        eprintln!(
                            "  Reclaimable    : ~${:.4} (run `costray report {sid} --diagnostics`)",
                            detail.diagnostics.total_reclaimable_usd
                        );
                    }
                }
            }
            eprintln!("  Inspect TUI    : costray");
        }
    }

    Ok(status.code().unwrap_or(1))
}
