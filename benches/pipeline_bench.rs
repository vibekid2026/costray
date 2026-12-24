use std::convert::Infallible;
use std::sync::Arc;
use std::time::Instant;

use bytes::Bytes;
use costray::adapters::{parse_capture, EmptyPriorLookup, RawCapture};
use costray::config::UpstreamConfig;
use costray::pricing::PricingTable;
use costray::proxy::{start_proxy, ProxyConfig};
use costray::redact::Redactor;
use costray::store::Store;
use costray::tokenizer::TokenCounter;
use http_body_util::{BodyExt, Full};
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{Request, Response, StatusCode};
use hyper_util::rt::TokioIo;
use serde_json::json;
use tokio::net::TcpListener;

fn percentile(sorted: &[f64], p: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let idx = ((sorted.len() as f64 - 1.0) * p).round() as usize;
    sorted[idx.min(sorted.len() - 1)]
}

fn bench_pipeline(turns: usize) {
    let store = Store::open_in_memory().unwrap();
    let pricing = PricingTable::default_embedded();
    let redactor = Redactor::new(true);
    let tc = TokenCounter::new();
    tc.warm();

    let tools = json!([
        {"name": "Read", "description": "Read a file", "input_schema": {"type": "object"}},
        {"name": "mcp__github__search", "description": "Search GitHub code", "input_schema": {"type": "object"}},
        {"name": "mcp__postgres__query", "description": "Query database", "input_schema": {"type": "object"}},
        {"name": "mcp__playwright__navigate", "description": "Unused browser MCP", "input_schema": {"type": "object"}}
    ]);
    let sys = "You are Claude Code. Primary working directory: /workspace/bench";

    let t0 = Instant::now();
    for i in 0..turns {
        let req = json!({
            "model": "claude-sonnet-4-6",
            "system": sys,
            "tools": tools,
            "messages": [
                {"role": "user", "content": format!("Inspect handler #{i} and verify invariants")}
            ]
        });
        let resp = json!({
            "content": [{"type": "text", "text": format!("Handler #{i} verified.")}],
            "usage": {"input_tokens": 500, "cache_read_input_tokens": 18_000, "cache_creation_input_tokens": 350, "output_tokens": 120}
        });
        let cap = RawCapture {
            ts: 1700000000.0 + i as f64,
            host: "api.anthropic.com".into(),
            path: "/v1/messages".into(),
            status: 200,
            request_headers: vec![("x-claude-code-session-id".into(), format!("s-{}", i % 10))],
            response_content_type: "application/json".into(),
            request_body: serde_json::to_vec(&req).unwrap(),
            response_body: serde_json::to_vec(&resp).unwrap(),
            connection_id: None,
            ws_frames: None,
        };
        if let Some(parsed) = parse_capture(&cap, None, &EmptyPriorLookup, &redactor, &tc) {
            let _ = store.ingest_turn(&parsed, &pricing).unwrap();
        }
    }
    let dt = t0.elapsed();
    let ms = dt.as_secs_f64() * 1000.0;
    println!(
        "pipeline_500_turns: total={:.2}ms avg={:.3}ms/turn throughput={:.0} turns/s blocks={}",
        ms,
        ms / turns as f64,
        turns as f64 / dt.as_secs_f64(),
        store.block_count().unwrap()
    );
}

fn bench_proxy_latency(n_reqs: usize) {
    let rt = tokio::runtime::Runtime::new().unwrap();
    rt.block_on(async move {
        let payload = Bytes::from(
            serde_json::to_vec(&json!({
                "id": "m1",
                "model": "claude-sonnet-4-6",
                "content": [{"type": "text", "text": "pong"}],
                "usage": {"input_tokens": 100, "cache_read_input_tokens": 1000, "output_tokens": 10}
            }))
            .unwrap(),
        );
        let p_clone = payload.clone();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mock_addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let body_bytes = p_clone.clone();
                tokio::spawn(async move {
                    let io = TokioIo::new(stream);
                    let _ = http1::Builder::new()
                        .serve_connection(
                            io,
                            service_fn(move |_req| {
                                let b = body_bytes.clone();
                                async move {
                                    Ok::<_, Infallible>(
                                        Response::builder()
                                            .status(StatusCode::OK)
                                            .header("content-type", "application/json")
                                            .body(Full::new(b))
                                            .unwrap(),
                                    )
                                }
                            }),
                        )
                        .await;
                });
            }
        });

        let store = Arc::new(Store::open_in_memory().unwrap());
        let pricing = Arc::new(PricingTable::default_embedded());
        let upstreams = UpstreamConfig {
            anthropic: format!("http://{mock_addr}"),
            ..Default::default()
        };
        let handle = start_proxy(
            ProxyConfig {
                bind_addr: "127.0.0.1:0".parse().unwrap(),
                upstreams,
                tap_max_bytes: 1024 * 1024,
                budget_usd: None,
                redact: true,
                wrap_hint: None,
            },
            store,
            pricing,
        )
        .await
        .unwrap();

        let req_bytes = Bytes::from(
            serde_json::to_vec(&json!({
                "model": "claude-sonnet-4-6",
                "messages": [{"role": "user", "content": "ping"}]
            }))
            .unwrap(),
        );

        let stream = tokio::net::TcpStream::connect(handle.addr).await.unwrap();
        let (mut sender, conn) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
            .await
            .unwrap();
        tokio::spawn(async move {
            let _ = conn.await;
        });

        // Warmup 10 requests
        for _ in 0..10 {
            sender.ready().await.unwrap();
            let req = Request::builder()
                .method("POST")
                .uri("/anthropic/v1/messages")
                .header("host", handle.addr.to_string())
                .body(Full::new(req_bytes.clone()))
                .unwrap();
            let resp = sender.send_request(req).await.unwrap();
            let _ = resp.into_body().collect().await.unwrap();
        }

        let mut samples_ms = Vec::with_capacity(n_reqs);
        for _ in 0..n_reqs {
            sender.ready().await.unwrap();
            let t0 = Instant::now();
            let req = Request::builder()
                .method("POST")
                .uri("/anthropic/v1/messages")
                .header("host", handle.addr.to_string())
                .body(Full::new(req_bytes.clone()))
                .unwrap();
            let resp = sender.send_request(req).await.unwrap();
            let _ = resp.into_body().collect().await.unwrap();
            samples_ms.push(t0.elapsed().as_secs_f64() * 1000.0);
        }
        samples_ms.sort_by(|a, b| a.total_cmp(b));
        println!(
            "proxy_loopback_latency ({n_reqs} reqs): p50={:.3}ms p95={:.3}ms p99={:.3}ms",
            percentile(&samples_ms, 0.50),
            percentile(&samples_ms, 0.95),
            percentile(&samples_ms, 0.99)
        );
        handle.shutdown().await;
    });
}

fn main() {
    bench_pipeline(500);
    bench_proxy_latency(200);
}
