pub mod http;
pub mod ws;

use std::net::SocketAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};

use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper_rustls::HttpsConnectorBuilder;
use hyper_util::client::legacy::connect::HttpConnector;
use hyper_util::client::legacy::Client;
use hyper_util::rt::{TokioExecutor, TokioIo};
use tokio::net::TcpListener;
use tokio::sync::{mpsc, watch, OwnedSemaphorePermit, Semaphore};
use tokio::task::JoinHandle;
use tracing::{info, warn};

use crate::adapters::{parse_capture, RawCapture, WrapHint};
use crate::config::UpstreamConfig;
use crate::pricing::PricingTable;
use crate::redact::Redactor;
use crate::store::Store;
use crate::tokenizer::TokenCounter;

pub const LOOP_GUARD_HEADER: &str = "x-costray-loop-guard";
const INGEST_QUEUE_CAP: usize = 32;
/// 64 MB total queued tap memory budget (tracked in 1 KiB units).
const INGEST_BUDGET_KIB: usize = 64 * 1024;

pub(crate) type HttpClient = Client<hyper_rustls::HttpsConnector<HttpConnector>, http::ProxyBody>;

#[derive(Debug, Clone)]
pub struct ProxyConfig {
    pub bind_addr: SocketAddr,
    pub upstreams: UpstreamConfig,
    pub tap_max_bytes: usize,
    pub budget_usd: Option<f64>,
    pub redact: bool,
    pub wrap_hint: Option<WrapHint>,
}

pub struct ProxyHandle {
    pub addr: SocketAddr,
    shutdown_tx: Option<watch::Sender<bool>>,
    server_task: JoinHandle<()>,
    worker_task: JoinHandle<()>,
}

impl ProxyHandle {
    pub async fn shutdown(mut self) {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(true);
        }
        let _ = self.server_task.await;
        let _ = self.worker_task.await;
    }
}

pub(crate) struct QueuedCapture {
    pub capture: RawCapture,
    pub _permit: OwnedSemaphorePermit,
}

pub(crate) struct ProxyState {
    pub local_addr: SocketAddr,
    pub upstreams: UpstreamConfig,
    pub tap_max_bytes: usize,
    pub client: HttpClient,
    pub ingest_tx: mpsc::Sender<QueuedCapture>,
    pub ingest_budget: Arc<Semaphore>,
    pub next_conn_id: AtomicU64,
}

impl ProxyState {
    pub(crate) fn try_enqueue(&self, cap: RawCapture, approx_bytes: usize) {
        let kib = approx_bytes.div_ceil(1024).clamp(1, INGEST_BUDGET_KIB) as u32;
        let Ok(permit) = Arc::clone(&self.ingest_budget).try_acquire_many_owned(kib) else {
            warn!("dropping captured turn: ingestion memory budget (64 MB) saturated");
            return;
        };
        if self
            .ingest_tx
            .try_send(QueuedCapture {
                capture: cap,
                _permit: permit,
            })
            .is_err()
        {
            warn!("dropping captured turn: ingestion queue full or closed");
        }
    }
}

#[allow(deprecated)]
fn ring_provider() -> rustls::crypto::CryptoProvider {
    rustls::crypto::ring::default_provider()
}

fn ensure_crypto_provider() {
    static INIT: OnceLock<()> = OnceLock::new();
    INIT.get_or_init(|| {
        let _ = ring_provider().install_default();
    });
}

/// Resolves an incoming request path+query into `(upstream_base_url, forwarded_path_and_query)`.
pub fn resolve_upstream(path: &str, upstreams: &UpstreamConfig) -> Option<(String, String)> {
    let strip_prefix_route = |prefix: &str, base: &str| -> Option<(String, String)> {
        if let Some(rest) = path.strip_prefix(prefix) {
            let forwarded = if rest.is_empty() {
                "/".to_string()
            } else if rest.starts_with('/') || rest.starts_with('?') {
                rest.to_string()
            } else {
                return None;
            };
            Some((base.trim_end_matches('/').to_string(), forwarded))
        } else {
            None
        }
    };

    if let Some(r) = strip_prefix_route("/anthropic", &upstreams.anthropic) {
        return Some(r);
    }
    if let Some(r) = strip_prefix_route("/openai", &upstreams.openai) {
        return Some(r);
    }
    if let Some(r) = strip_prefix_route("/gemini-internal", &upstreams.gemini_internal) {
        return Some(r);
    }
    if let Some(r) = strip_prefix_route("/gemini", &upstreams.gemini) {
        return Some(r);
    }
    if let Some(r) = strip_prefix_route("/openrouter", &upstreams.openrouter) {
        return Some(r);
    }

    // Unprefixed fallback routing for drop-in tools
    if path.starts_with("/v1/messages") {
        return Some((
            upstreams.anthropic.trim_end_matches('/').to_string(),
            path.to_string(),
        ));
    }
    if path.starts_with("/backend-api/codex") {
        return Some((
            upstreams.codex.trim_end_matches('/').to_string(),
            path.to_string(),
        ));
    }
    if path.starts_with("/v1/chat/completions")
        || path.starts_with("/v1/responses")
        || path.starts_with("/responses")
    {
        return Some((
            upstreams.openai.trim_end_matches('/').to_string(),
            path.to_string(),
        ));
    }
    if path.starts_with("/v1internal:") {
        return Some((
            upstreams.gemini_internal.trim_end_matches('/').to_string(),
            path.to_string(),
        ));
    }
    if path.contains(":generateContent") || path.contains(":streamGenerateContent") {
        return Some((
            upstreams.gemini.trim_end_matches('/').to_string(),
            path.to_string(),
        ));
    }

    None
}

pub async fn start_proxy(
    cfg: ProxyConfig,
    store: Arc<Store>,
    pricing: Arc<PricingTable>,
) -> anyhow::Result<ProxyHandle> {
    ensure_crypto_provider();

    if !cfg.redact {
        eprintln!("[costray] WARNING: secret redaction is DISABLED (--no-redact). Captured payloads may contain live credentials.");
    }

    let listener = TcpListener::bind(cfg.bind_addr).await?;
    let local_addr = listener.local_addr()?;

    let mut http_connector = HttpConnector::new();
    http_connector.enforce_http(false);
    http_connector.set_nodelay(true);
    http_connector.set_connect_timeout(Some(std::time::Duration::from_secs(10)));
    let https = HttpsConnectorBuilder::new()
        .with_provider_and_webpki_roots(ring_provider())?
        .https_or_http()
        .enable_http1()
        .enable_http2()
        .wrap_connector(http_connector);
    let client: HttpClient = Client::builder(TokioExecutor::new()).build(https);

    let (ingest_tx, mut ingest_rx) = mpsc::channel::<QueuedCapture>(INGEST_QUEUE_CAP);
    let ingest_budget = Arc::new(Semaphore::new(INGEST_BUDGET_KIB));
    let (shutdown_tx, mut shutdown_rx) = watch::channel(false);

    // Background ingestion worker
    let worker_store = Arc::clone(&store);
    let worker_pricing = Arc::clone(&pricing);
    let worker_budget = cfg.budget_usd;
    let worker_redact = cfg.redact;
    let worker_hint = cfg.wrap_hint.clone();

    let worker_task = tokio::spawn(async move {
        let redactor = Redactor::new(worker_redact);
        let tokenizer = Arc::new(TokenCounter::new());
        let warm_tc = Arc::clone(&tokenizer);
        tokio::task::spawn_blocking(move || warm_tc.warm());
        while let Some(queued) = ingest_rx.recv().await {
            let store_c = Arc::clone(&worker_store);
            let pricing_c = Arc::clone(&worker_pricing);
            let tokenizer_c = Arc::clone(&tokenizer);
            let redactor_c = redactor.clone();
            let hint_c = worker_hint.clone();
            // Run CPU tokenization + SQLite commit on blocking pool so async runtime stays responsive.
            // `_permit` stays held until `queued` drops at the end of the blocking task.
            let res = tokio::task::spawn_blocking(move || {
                let parsed = parse_capture(
                    &queued.capture,
                    hint_c.as_ref(),
                    store_c.as_ref(),
                    &redactor_c,
                    &tokenizer_c,
                )?;
                Some(store_c.ingest_turn(&parsed, &pricing_c))
            })
            .await;

            match res {
                Ok(Some(Ok(outcome))) => {
                    if let Some(limit) = worker_budget {
                        if outcome.session_total_usd >= limit {
                            eprintln!(
                                "[costray] BUDGET ALERT: session {} spent ${:.4} (limit ${:.2})",
                                outcome.session_id, outcome.session_total_usd, limit
                            );
                        }
                    }
                    if let Some(ref cb) = outcome.cache_break {
                        if cb.extra_usd > 0.005 {
                            info!(
                                session = %outcome.session_id,
                                turn = cb.turn_idx,
                                kind = cb.kind.as_str(),
                                extra_usd = cb.extra_usd,
                                "prompt cache break detected"
                            );
                        }
                    }
                }
                Ok(Some(Err(e))) => warn!("failed to ingest captured turn: {e:#}"),
                Ok(None) => {}
                Err(e) => warn!("ingestion worker join error: {e:#}"),
            }
        }
    });

    let state = Arc::new(ProxyState {
        local_addr,
        upstreams: cfg.upstreams,
        tap_max_bytes: cfg.tap_max_bytes,
        client,
        ingest_tx,
        ingest_budget,
        next_conn_id: AtomicU64::new(1),
    });

    let server_task = tokio::spawn(async move {
        let mut conn_tasks = tokio::task::JoinSet::new();
        loop {
            tokio::select! {
                _ = shutdown_rx.changed() => {
                    if *shutdown_rx.borrow() {
                        break;
                    }
                }
                accepted = listener.accept() => {
                    match accepted {
                        Ok((stream, _peer)) => {
                            let _ = stream.set_nodelay(true);
                            let st = Arc::clone(&state);
                            let mut conn_shutdown = shutdown_rx.clone();
                            let conn_id = st.next_conn_id.fetch_add(1, Ordering::Relaxed).to_string();
                            conn_tasks.spawn(async move {
                                let io = TokioIo::new(stream);
                                let svc = service_fn(move |req| {
                                    let st = Arc::clone(&st);
                                    let cid = conn_id.clone();
                                    async move {
                                        Ok::<_, std::convert::Infallible>(
                                            http::handle_request(req, st, cid).await
                                        )
                                    }
                                });
                                let mut conn = std::pin::pin!(
                                    http1::Builder::new()
                                        .preserve_header_case(true)
                                        .serve_connection(io, svc)
                                        .with_upgrades()
                                );
                                tokio::select! {
                                    res = conn.as_mut() => {
                                        if let Err(e) = res {
                                            let msg = e.to_string();
                                            if !msg.contains("connection closed") && !msg.contains("incomplete message") {
                                                warn!("http connection error: {msg}");
                                            }
                                        }
                                    }
                                    _ = conn_shutdown.changed() => {
                                        conn.as_mut().graceful_shutdown();
                                        let _ = tokio::time::timeout(
                                            std::time::Duration::from_millis(250),
                                            conn.as_mut(),
                                        ).await;
                                    }
                                }
                            });
                        }
                        Err(e) => {
                            warn!("accept error: {e}");
                        }
                    }
                }
            }
        }
        // Drop state (and its ingest_tx clone) and wait briefly for active connections to flush taps
        drop(state);
        while conn_tasks.join_next().await.is_some() {}
    });

    Ok(ProxyHandle {
        addr: local_addr,
        shutdown_tx: Some(shutdown_tx),
        server_task,
        worker_task,
    })
}
