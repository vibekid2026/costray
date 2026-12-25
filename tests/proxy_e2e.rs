use std::convert::Infallible;
use std::io::Write;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use bytes::Bytes;
use costray::config::UpstreamConfig;
use costray::pricing::PricingTable;
use costray::proxy::{start_proxy, ProxyConfig, LOOP_GUARD_HEADER};
use costray::store::Store;
use costray::wrap::build_wrap_env;
use flate2::write::GzEncoder;
use flate2::Compression;
use futures_util::{SinkExt, StreamExt};
use http_body_util::{BodyExt, Full, StreamBody};
use hyper::body::{Frame, Incoming};
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{Request, Response, StatusCode};
use hyper_util::rt::TokioIo;
use serde_json::json;
use tokio::net::TcpListener;
use tokio_stream::wrappers::UnboundedReceiverStream;
use tokio_tungstenite::tungstenite::Message;

type BoxBody = http_body_util::combinators::BoxBody<Bytes, std::convert::Infallible>;

async fn spawn_mock_http<F, Fut>(handler: F) -> SocketAddr
where
    F: Fn(Request<Incoming>) -> Fut + Send + Sync + 'static,
    Fut: std::future::Future<Output = Response<BoxBody>> + Send + 'static,
{
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let handler = Arc::new(handler);
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let h = Arc::clone(&handler);
            tokio::spawn(async move {
                let io = TokioIo::new(stream);
                let _ = http1::Builder::new()
                    .serve_connection(
                        io,
                        service_fn(move |req| {
                            let h = Arc::clone(&h);
                            async move { Ok::<_, std::convert::Infallible>(h(req).await) }
                        }),
                    )
                    .await;
            });
        }
    });
    addr
}

async fn http_post(
    addr: SocketAddr,
    path: &str,
    headers: &[(&str, &str)],
    body: Bytes,
) -> Response<Incoming> {
    let stream = tokio::net::TcpStream::connect(addr).await.unwrap();
    let io = TokioIo::new(stream);
    let (mut sender, conn) = hyper::client::conn::http1::handshake(io).await.unwrap();
    tokio::spawn(async move {
        let _ = conn.await;
    });
    let mut builder = Request::builder()
        .method("POST")
        .uri(path)
        .header("host", addr.to_string())
        .header("content-type", "application/json");
    for &(k, v) in headers {
        builder = builder.header(k, v);
    }
    let req = builder.body(Full::new(body)).unwrap();
    sender.send_request(req).await.unwrap()
}

#[tokio::test]
async fn test_http_sse_streaming_passthrough_and_sqlite_ingest() {
    let chunk1 = Bytes::from_static(
        b"event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"m1\",\"model\":\"claude-sonnet-4-6\",\"usage\":{\"input_tokens\":500,\"cache_read_input_tokens\":2000,\"cache_creation_input_tokens\":0,\"output_tokens\":5}}}\n\n",
    );
    let chunk2 = Bytes::from_static(
        b"event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\nevent: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"Streamed!\"}}\n\nevent: message_delta\ndata: {\"type\":\"message_delta\",\"usage\":{\"output_tokens\":100}}\n\n",
    );
    let c1 = chunk1.clone();
    let c2 = chunk2.clone();

    let mock_addr = spawn_mock_http(move |_req| {
        let c1 = c1.clone();
        let c2 = c2.clone();
        async move {
            let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
            tokio::spawn(async move {
                let _ = tx.send(Ok::<Frame<Bytes>, std::convert::Infallible>(Frame::data(
                    c1,
                )));
                tokio::time::sleep(Duration::from_millis(120)).await;
                let _ = tx.send(Ok(Frame::data(c2)));
            });
            let stream = UnboundedReceiverStream::new(rx);
            Response::builder()
                .status(StatusCode::OK)
                .header("content-type", "text/event-stream")
                .body(BodyExt::boxed(StreamBody::new(stream)))
                .unwrap()
        }
    })
    .await;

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
        Arc::clone(&store),
        pricing,
    )
    .await
    .unwrap();

    let req_body = serde_json::to_vec(&json!({
        "model": "claude-sonnet-4-6",
        "system": "System instructions",
        "messages": [{"role": "user", "content": "Hello SSE"}]
    }))
    .unwrap();

    let t0 = Instant::now();
    let mut resp = http_post(
        handle.addr,
        "/anthropic/v1/messages",
        &[("x-claude-code-session-id", "sse-sess-1")],
        Bytes::from(req_body),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::OK);

    // First chunk must arrive immediately (< 90ms), BEFORE the 120ms delay for chunk 2!
    let mut received = Vec::new();
    let first = resp.body_mut().frame().await.unwrap().unwrap();
    let first_elapsed = t0.elapsed();
    assert!(
        first_elapsed < Duration::from_millis(95),
        "proxy buffered SSE! first chunk took {first_elapsed:?}"
    );
    received.extend_from_slice(first.data_ref().unwrap());
    while let Some(frame) = resp.body_mut().frame().await {
        if let Some(d) = frame.unwrap().data_ref() {
            received.extend_from_slice(d);
        }
    }
    let mut expected = Vec::new();
    expected.extend_from_slice(&chunk1);
    expected.extend_from_slice(&chunk2);
    assert_eq!(received, expected);

    handle.shutdown().await;

    let detail = store.get_session_detail("sse-sess-1").unwrap().unwrap();
    assert_eq!(detail.summary.n_turns, 1);
    // 500*3 + 2000*0.3 + 100*15 = (1500 + 600 + 1500) / 1e6 = 0.0036
    assert!((detail.summary.total_usd - 0.0036).abs() < 1e-9);
}

#[tokio::test]
async fn test_gzip_response_oversized_tap_cap_and_500_passthrough() {
    let mock_addr = spawn_mock_http(move |req| async move {
        match req.uri().path() {
            "/v1/messages" => {
                let json_bytes = serde_json::to_vec(&json!({
                    "id": "msg_gz",
                    "model": "claude-sonnet-4-6",
                    "content": [{"type": "text", "text": "Compressed reply"}],
                    "usage": {"input_tokens": 1000, "output_tokens": 200}
                }))
                .unwrap();
                let mut enc = GzEncoder::new(Vec::new(), Compression::default());
                enc.write_all(&json_bytes).unwrap();
                let gz = enc.finish().unwrap();
                Response::builder()
                    .status(StatusCode::OK)
                    .header("content-type", "application/json")
                    .header("content-encoding", "gzip")
                    .body(Full::new(Bytes::from(gz)).boxed())
                    .unwrap()
            }
            "/v1/chat/completions" => {
                // 16 KB response exceeding 4 KB tap cap
                let big = "x".repeat(16 * 1024);
                Response::builder()
                    .status(StatusCode::OK)
                    .header("content-type", "application/json")
                    .body(Full::new(Bytes::from(big)).boxed())
                    .unwrap()
            }
            _ => Response::builder()
                .status(StatusCode::TOO_MANY_REQUESTS)
                .header("content-type", "text/plain")
                .body(Full::new(Bytes::from_static(b"rate limited upstream")).boxed())
                .unwrap(),
        }
    })
    .await;

    let store = Arc::new(Store::open_in_memory().unwrap());
    let pricing = Arc::new(PricingTable::default_embedded());
    let upstreams = UpstreamConfig {
        anthropic: format!("http://{mock_addr}"),
        openai: format!("http://{mock_addr}"),
        ..Default::default()
    };

    let handle = start_proxy(
        ProxyConfig {
            bind_addr: "127.0.0.1:0".parse().unwrap(),
            upstreams,
            tap_max_bytes: 4 * 1024,
            budget_usd: None,
            redact: true,
            wrap_hint: None,
        },
        Arc::clone(&store),
        pricing,
    )
    .await
    .unwrap();

    // (a) Gzip response reaches client compressed intact while tap decompresses & ingests
    let req_body = serde_json::to_vec(&json!({
        "model": "claude-sonnet-4-6",
        "messages": [{"role": "user", "content": "gz test"}]
    }))
    .unwrap();
    let resp_gz = http_post(
        handle.addr,
        "/anthropic/v1/messages",
        &[("x-session-id", "gz-sess")],
        Bytes::from(req_body),
    )
    .await;
    assert_eq!(resp_gz.status(), StatusCode::OK);
    assert_eq!(
        resp_gz
            .headers()
            .get("content-encoding")
            .and_then(|v| v.to_str().ok()),
        Some("gzip")
    );
    let raw_gz = resp_gz.into_body().collect().await.unwrap().to_bytes();
    assert!(raw_gz.starts_with(&[0x1f, 0x8b]));

    // (b) 16 KB body exceeding 4 KB tap cap streams cleanly to client
    let resp_big = http_post(
        handle.addr,
        "/openai/v1/chat/completions",
        &[],
        Bytes::from_static(b"{\"model\":\"gpt-5\",\"messages\":[]}"),
    )
    .await;
    assert_eq!(resp_big.status(), StatusCode::OK);
    let big_bytes = resp_big.into_body().collect().await.unwrap().to_bytes();
    assert_eq!(big_bytes.len(), 16 * 1024);

    // (c) HTTP 429 non-JSON error passes through untouched
    let resp_err = http_post(
        handle.addr,
        "/anthropic/v1/other",
        &[],
        Bytes::from_static(b"{}"),
    )
    .await;
    assert_eq!(resp_err.status(), StatusCode::TOO_MANY_REQUESTS);
    let err_bytes = resp_err.into_body().collect().await.unwrap().to_bytes();
    assert_eq!(&err_bytes[..], b"rate limited upstream");

    handle.shutdown().await;

    let detail = store.get_session_detail("gz-sess").unwrap().unwrap();
    assert_eq!(detail.summary.n_turns, 1);
}

#[tokio::test]
async fn test_openai_and_gemini_v1internal_routing() {
    let mock_addr = spawn_mock_http(move |req| async move {
        let p = req.uri().path().to_string();
        if p.contains("/chat/completions") {
            let body = serde_json::to_vec(&json!({
                "id": "cmpl_1",
                "model": "gpt-5",
                "choices": [{"message": {"role": "assistant", "content": "ok"}}],
                "usage": {"prompt_tokens": 500, "completion_tokens": 100}
            }))
            .unwrap();
            Response::builder()
                .status(StatusCode::OK)
                .header("content-type", "application/json")
                .body(Full::new(Bytes::from(body)).boxed())
                .unwrap()
        } else if p.contains("v1internal") {
            let body = serde_json::to_vec(&json!({
                "response": {
                    "candidates": [{"content": {"role": "model", "parts": [{"text": "internal ok"}]}}],
                    "usageMetadata": {"promptTokenCount": 800, "cachedContentTokenCount": 400, "candidatesTokenCount": 50}
                }
            }))
            .unwrap();
            Response::builder()
                .status(StatusCode::OK)
                .header("content-type", "application/json")
                .body(Full::new(Bytes::from(body)).boxed())
                .unwrap()
        } else {
            let body = serde_json::to_vec(&json!({
                "candidates": [{"content": {"role": "model", "parts": [{"text": "beta ok"}]}}],
                "usageMetadata": {"promptTokenCount": 600, "candidatesTokenCount": 60}
            }))
            .unwrap();
            Response::builder()
                .status(StatusCode::OK)
                .header("content-type", "application/json")
                .body(Full::new(Bytes::from(body)).boxed())
                .unwrap()
        }
    })
    .await;

    let store = Arc::new(Store::open_in_memory().unwrap());
    let pricing = Arc::new(PricingTable::default_embedded());
    let upstreams = UpstreamConfig {
        openai: format!("http://{mock_addr}"),
        gemini: format!("http://{mock_addr}"),
        gemini_internal: format!("http://{mock_addr}"),
        ..UpstreamConfig::default()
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
        Arc::clone(&store),
        pricing,
    )
    .await
    .unwrap();

    let r1 = http_post(
        handle.addr,
        "/openai/v1/chat/completions",
        &[("x-session-id", "s-openai")],
        Bytes::from(
            serde_json::to_vec(
                &json!({"model": "gpt-5", "messages": [{"role": "user", "content": "hi"}]}),
            )
            .unwrap(),
        ),
    )
    .await;
    assert_eq!(r1.status(), StatusCode::OK);
    let _ = r1.into_body().collect().await.unwrap();

    let r2 = http_post(
        handle.addr,
        "/gemini/v1beta/models/gemini-2.5-pro:generateContent",
        &[("x-session-id", "s-gem-beta")],
        Bytes::from(
            serde_json::to_vec(&json!({"contents": [{"role": "user", "parts": [{"text": "hi"}]}]}))
                .unwrap(),
        ),
    )
    .await;
    assert_eq!(r2.status(), StatusCode::OK);
    let _ = r2.into_body().collect().await.unwrap();

    let r3 = http_post(
        handle.addr,
        "/gemini-internal/v1internal:generateContent",
        &[("x-session-id", "s-gem-int")],
        Bytes::from(serde_json::to_vec(&json!({"model": "gemini-3-pro-preview", "request": {"contents": [{"role": "user", "parts": [{"text": "hi"}]}]}})).unwrap()),
    )
    .await;
    assert_eq!(r3.status(), StatusCode::OK);
    let _ = r3.into_body().collect().await.unwrap();

    handle.shutdown().await;

    assert!(store.get_session_detail("s-openai").unwrap().is_some());
    assert!(store.get_session_detail("s-gem-beta").unwrap().is_some());
    assert!(store.get_session_detail("s-gem-int").unwrap().is_some());
}

#[tokio::test]
async fn test_websocket_codex_live_turn_capture() {
    // Mock WS server that receives response.create and replies with response.completed while staying open
    let ws_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let ws_addr = ws_listener.local_addr().unwrap();
    tokio::spawn(async move {
        if let Ok((stream, _)) = ws_listener.accept().await {
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            if let Some(Ok(Message::Text(_))) = ws.next().await {
                let completed = json!({
                    "type": "response.completed",
                    "response": {
                        "id": "ws_resp_1",
                        "model": "gpt-5-codex",
                        "output": [{"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "WS live"}]}],
                        "usage": {"input_tokens": 800, "output_tokens": 100, "input_tokens_details": {"cached_tokens": 400}}
                    }
                });
                ws.send(Message::Text(completed.to_string().into()))
                    .await
                    .unwrap();
                // Keep socket open well beyond poll window so we prove ingestion happens BEFORE socket closes
                tokio::time::sleep(Duration::from_secs(5)).await;
            }
        }
    });

    let store = Arc::new(Store::open_in_memory().unwrap());
    let pricing = Arc::new(PricingTable::default_embedded());
    let upstreams = UpstreamConfig {
        openai: format!("http://{ws_addr}"),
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
        Arc::clone(&store),
        pricing,
    )
    .await
    .unwrap();

    let url = format!("ws://{}/openai/responses", handle.addr);
    let req = tokio_tungstenite::tungstenite::http::Request::builder()
        .uri(&url)
        .header("host", handle.addr.to_string())
        .header("x-session-id", "ws-live-sess")
        .header("upgrade", "websocket")
        .header("connection", "Upgrade")
        .header("sec-websocket-version", "13")
        .header("sec-websocket-key", "dGhlIHNhbXBsZSBub25jZQ==")
        .body(())
        .unwrap();
    let (mut client_ws, _) = tokio_tungstenite::connect_async(req).await.unwrap();

    let create = json!({
        "type": "response.create",
        "model": "gpt-5-codex",
        "instructions": "Codex WS test",
        "input": [{"type": "message", "role": "user", "content": [{"type": "input_text", "text": "Hello WS"}]}]
    });
    client_ws
        .send(Message::Text(create.to_string().into()))
        .await
        .unwrap();
    let reply = client_ws.next().await.unwrap().unwrap();
    assert!(reply.into_text().unwrap().contains("response.completed"));

    // Poll while socket is STILL OPEN — turn must already be in SQLite!
    let mut found = false;
    for _ in 0..120 {
        if store.get_session_detail("ws-live-sess").unwrap().is_some() {
            found = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(found, "WS turn was not ingested live before socket closed");

    let _ = client_ws.close(None).await;
    handle.shutdown().await;
}

#[tokio::test]
async fn test_self_loop_prevention_and_unreachable_upstream() {
    let store = Arc::new(Store::open_in_memory().unwrap());
    let pricing = Arc::new(PricingTable::default_embedded());

    // Bind a port and drop it immediately so it is guaranteed unreachable
    let closed_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let closed_addr = closed_listener.local_addr().unwrap();
    drop(closed_listener);

    let upstreams = UpstreamConfig {
        openai: format!("http://{closed_addr}"),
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
        Arc::clone(&store),
        pricing,
    )
    .await
    .unwrap();

    // 1. Incoming request carrying LOOP_GUARD_HEADER is rejected immediately with 502
    let resp_loop = http_post(
        handle.addr,
        "/anthropic/v1/messages",
        &[(LOOP_GUARD_HEADER, "1")],
        Bytes::from_static(b"{}"),
    )
    .await;
    assert_eq!(resp_loop.status(), StatusCode::BAD_GATEWAY);

    // 2. Unreachable upstream returns clean 502 Bad Gateway quickly
    let t0 = Instant::now();
    let resp_down = http_post(
        handle.addr,
        "/openai/v1/chat/completions",
        &[],
        Bytes::from_static(b"{}"),
    )
    .await;
    assert_eq!(resp_down.status(), StatusCode::BAD_GATEWAY);
    // Windows TCP loopback retries SYN for ~2.0s before returning WSAECONNREFUSED
    assert!(t0.elapsed() < Duration::from_secs(5));

    handle.shutdown().await;
}

#[test]
fn test_wrap_env_injection_and_upstream_chaining() {
    // 1. Chains a custom upstream cleanly
    let parent = vec![
        (
            "ANTHROPIC_BASE_URL".into(),
            "https://proxy.corp.example/claude".into(),
        ),
        (
            "OPENAI_BASE_URL".into(),
            "https://llm.corp.example/v1".into(),
        ),
    ];
    let (upstreams, env) = build_wrap_env(19999, &parent);
    assert_eq!(upstreams.anthropic, "https://proxy.corp.example/claude");
    assert_eq!(upstreams.openai, "https://llm.corp.example");

    let env_map: std::collections::HashMap<String, String> = env.into_iter().collect();
    assert_eq!(
        env_map["ANTHROPIC_BASE_URL"],
        "http://127.0.0.1:19999/anthropic"
    );
    assert_eq!(
        env_map["OPENAI_BASE_URL"],
        "http://127.0.0.1:19999/openai/v1"
    );
    assert_eq!(env_map["GEMINI_API_BASE"], "http://127.0.0.1:19999/gemini");
    assert_eq!(
        env_map["GOOGLE_GEMINI_BASE_URL"],
        "http://127.0.0.1:19999/gemini"
    );
    assert_eq!(
        env_map["CODE_ASSIST_ENDPOINT"],
        "http://127.0.0.1:19999/gemini-internal"
    );
    assert_eq!(
        env_map["OPENROUTER_BASE_URL"],
        "http://127.0.0.1:19999/openrouter/v1"
    );
    assert_eq!(env_map["COSTRAY_ACTIVE"], "1");

    // 2. Ignores self-looping costray localhost URLs when COSTRAY_ACTIVE=1
    let nested_parent = vec![
        ("COSTRAY_ACTIVE".into(), "1".into()),
        (
            "ANTHROPIC_BASE_URL".into(),
            "http://127.0.0.1:18080/anthropic".into(),
        ),
    ];
    let (nested_upstreams, _) = build_wrap_env(20000, &nested_parent);
    assert_eq!(nested_upstreams.anthropic, "https://api.anthropic.com");

    // 3. Important #4: Preserves legitimate local loopback proxy (e.g. LiteLLM/vLLM/Ollama)
    //    when COSTRAY_ACTIVE is NOT set!
    let local_llm_parent = vec![(
        "OPENAI_BASE_URL".into(),
        "http://127.0.0.1:4000/openai/v1".into(),
    )];
    let (local_upstreams, _) = build_wrap_env(20001, &local_llm_parent);
    assert_eq!(local_upstreams.openai, "http://127.0.0.1:4000/openai");
}

#[tokio::test]
async fn test_zlib_deflate_response_and_gzip_bomb_tap_cap() {
    use flate2::write::{GzEncoder, ZlibEncoder};
    use flate2::Compression;
    use std::io::Write;

    let store = Arc::new(Store::open_in_memory().unwrap());
    let pricing = Arc::new(PricingTable::default_embedded());

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mock_addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            tokio::spawn(async move {
                let io = TokioIo::new(stream);
                let _ = http1::Builder::new()
                    .serve_connection(
                        io,
                        service_fn(|req: Request<Incoming>| async move {
                            let path = req.uri().path().to_string();
                            let _ = req.into_body().collect().await;
                            if path == "/v1/messages" {
                                // Standard HTTP Content-Encoding: deflate (RFC 1950 zlib-wrapped)
                                let body = json!({
                                    "id": "msg_zlib",
                                    "model": "claude-sonnet-4-6",
                                    "content": [{"type": "text", "text": "Zlib decoded ok"}],
                                    "usage": {"input_tokens": 500, "output_tokens": 40}
                                });
                                let mut enc = ZlibEncoder::new(Vec::new(), Compression::default());
                                enc.write_all(&serde_json::to_vec(&body).unwrap()).unwrap();
                                let compressed = enc.finish().unwrap();
                                Ok::<_, Infallible>(
                                    Response::builder()
                                        .status(StatusCode::OK)
                                        .header("content-type", "application/json")
                                        .header("content-encoding", "deflate")
                                        .body(Full::new(Bytes::from(compressed)))
                                        .unwrap(),
                                )
                            } else {
                                // Gzip bomb: 256 KB zeros compresses to ~300 bytes (< 4 KB tap cap),
                                // but decompresses far beyond the 4 KB tap cap!
                                let mut enc = GzEncoder::new(Vec::new(), Compression::best());
                                enc.write_all(&vec![b'A'; 256 * 1024]).unwrap();
                                let bomb = enc.finish().unwrap();
                                Ok::<_, Infallible>(
                                    Response::builder()
                                        .status(StatusCode::OK)
                                        .header("content-type", "application/json")
                                        .header("content-encoding", "gzip")
                                        .body(Full::new(Bytes::from(bomb)))
                                        .unwrap(),
                                )
                            }
                        }),
                    )
                    .await;
            });
        }
    });

    let upstreams = UpstreamConfig {
        anthropic: format!("http://{mock_addr}"),
        openai: format!("http://{mock_addr}"),
        ..Default::default()
    };
    let handle = start_proxy(
        ProxyConfig {
            bind_addr: "127.0.0.1:0".parse().unwrap(),
            upstreams,
            tap_max_bytes: 4096,
            budget_usd: None,
            redact: true,
            wrap_hint: None,
        },
        Arc::clone(&store),
        pricing,
    )
    .await
    .unwrap();

    // 1. RFC 1950 zlib deflate MUST decode & ingest
    let req = serde_json::to_vec(&json!({
        "model": "claude-sonnet-4-6",
        "messages": [{"role": "user", "content": "deflate test"}]
    }))
    .unwrap();
    let resp = http_post(
        handle.addr,
        "/anthropic/v1/messages",
        &[("x-session-id", "zlib-sess")],
        Bytes::from(req),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::OK);
    let _ = resp.into_body().collect().await.unwrap();

    // 2. Gzip bomb relays untouched to client, does NOT OOM, and skips ingestion
    let bomb_resp = http_post(
        handle.addr,
        "/openai/v1/chat/completions",
        &[("x-session-id", "bomb-sess")],
        Bytes::from_static(b"{\"model\":\"gpt-4o\",\"messages\":[]}"),
    )
    .await;
    assert_eq!(bomb_resp.status(), StatusCode::OK);
    let bomb_bytes = bomb_resp.into_body().collect().await.unwrap().to_bytes();
    assert!(!bomb_bytes.is_empty());

    handle.shutdown().await;

    assert!(
        store.get_session_detail("zlib-sess").unwrap().is_some(),
        "RFC 1950 zlib Content-Encoding: deflate was not decoded and ingested"
    );
    assert!(
        store.get_session_detail("bomb-sess").unwrap().is_none(),
        "decompressed payload exceeding tap_max_bytes should be dropped from tap"
    );
}

#[tokio::test]
async fn test_mid_utf8_and_mid_sse_line_crlf_chunk_splits() {
    let store = Arc::new(Store::open_in_memory().unwrap());
    let pricing = Arc::new(PricingTable::default_embedded());

    // Build CRLF SSE stream containing 4-byte emoji + Vietnamese UTF-8, split right in the middle
    // of a multibyte UTF-8 character AND in the middle of a `data:` JSON line!
    let full_sse = concat!(
        "event: message_start\r\n",
        "data: {\"type\":\"message_start\",\"message\":{\"model\":\"claude-sonnet-4-6\",\"usage\":{\"input_tokens\":300,\"cache_read_input_tokens\":700}}}\r\n\r\n",
        "event: content_block_start\r\n",
        "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\r\n\r\n",
        "event: content_block_delta\r\n",
        "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"Xin chào 🚀 Việt Nam\"}}\r\n\r\n",
        "event: message_delta\r\n",
        "data: {\"type\":\"message_delta\",\"usage\":{\"output_tokens\":88}}\r\n\r\n"
    )
    .as_bytes()
    .to_vec();

    // Slice into arbitrary 17-byte chunks so multibyte UTF-8 & CRLF frames are guaranteed split!
    let chunks: Vec<Bytes> = full_sse.chunks(17).map(Bytes::copy_from_slice).collect();
    let expected = full_sse.clone();

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mock_addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        if let Ok((stream, _)) = listener.accept().await {
            let io = TokioIo::new(stream);
            let _ = http1::Builder::new()
                .serve_connection(
                    io,
                    service_fn(move |req: Request<Incoming>| {
                        let c = chunks.clone();
                        async move {
                            let _ = req.into_body().collect().await;
                            let (tx, rx) =
                                tokio::sync::mpsc::channel::<Result<Frame<Bytes>, Infallible>>(16);
                            tokio::spawn(async move {
                                for part in c {
                                    let _ = tx.send(Ok(Frame::data(part))).await;
                                }
                            });
                            let body = BodyExt::boxed(StreamBody::new(
                                tokio_stream::wrappers::ReceiverStream::new(rx),
                            ));
                            Ok::<_, Infallible>(
                                Response::builder()
                                    .status(StatusCode::OK)
                                    .header("content-type", "text/event-stream")
                                    .body(body)
                                    .unwrap(),
                            )
                        }
                    }),
                )
                .await;
        }
    });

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
        Arc::clone(&store),
        pricing,
    )
    .await
    .unwrap();

    let req = serde_json::to_vec(&json!({
        "model": "claude-sonnet-4-6",
        "messages": [{"role": "user", "content": "UTF-8 split test"}]
    }))
    .unwrap();
    let resp = http_post(
        handle.addr,
        "/anthropic/v1/messages",
        &[("x-session-id", "utf8-split-sess")],
        Bytes::from(req),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::OK);
    let relayed = resp.into_body().collect().await.unwrap().to_bytes();
    assert_eq!(relayed.as_ref(), expected.as_slice());

    handle.shutdown().await;
    let detail = store
        .get_session_detail("utf8-split-sess")
        .unwrap()
        .expect("split UTF-8 CRLF SSE ingested");
    assert_eq!(detail.summary.n_turns, 1);
    assert!((detail.summary.total_output - 88.0).abs() < 1e-6);
}

#[tokio::test]
async fn test_self_target_port_without_header_and_ws_loop_guard_tap_cap() {
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::Message;

    let store = Arc::new(Store::open_in_memory().unwrap());
    let pricing = Arc::new(PricingTable::default_embedded());

    // 1. Upstream WS server that records whether LOOP_GUARD_HEADER arrived on loopback
    let ws_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let ws_addr = ws_listener.local_addr().unwrap();
    let saw_loop_guard = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let saw_clone = Arc::clone(&saw_loop_guard);
    tokio::spawn(async move {
        if let Ok((stream, _)) = ws_listener.accept().await {
            let mut ws = tokio_tungstenite::accept_hdr_async(
                stream,
                move |req: &tokio_tungstenite::tungstenite::handshake::server::Request, resp| {
                    if req.headers().contains_key(LOOP_GUARD_HEADER) {
                        saw_clone.store(true, std::sync::atomic::Ordering::SeqCst);
                    }
                    Ok(resp)
                },
            )
            .await
            .unwrap();
            if let Some(Ok(Message::Text(_))) = ws.next().await {
                let huge_output = "X".repeat(8192);
                let completed = json!({
                    "type": "response.completed",
                    "response": {
                        "id": "ws_huge_1",
                        "model": "gpt-5-codex",
                        "output": [{"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": huge_output}]}],
                        "usage": {"input_tokens": 100, "output_tokens": 500}
                    }
                });
                let _ = ws.send(Message::Text(completed.to_string().into())).await;
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
        }
    });

    // Reserve a fixed port so we can point `anthropic` directly at our OWN bound port (no header!)
    let probe = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let self_addr = probe.local_addr().unwrap();
    drop(probe);

    let upstreams = UpstreamConfig {
        anthropic: format!("http://{self_addr}"),
        openai: format!("http://{ws_addr}"),
        ..Default::default()
    };
    let handle = start_proxy(
        ProxyConfig {
            bind_addr: self_addr,
            upstreams,
            tap_max_bytes: 2048,
            budget_usd: None,
            redact: true,
            wrap_hint: None,
        },
        Arc::clone(&store),
        pricing,
    )
    .await
    .unwrap();

    // Direct self-target port WITHOUT LOOP_GUARD_HEADER must return 502 immediately
    let self_resp = http_post(
        handle.addr,
        "/anthropic/v1/messages",
        &[],
        Bytes::from_static(b"{}"),
    )
    .await;
    assert_eq!(self_resp.status(), StatusCode::BAD_GATEWAY);

    // WS connect must attach LOOP_GUARD_HEADER to loopback upstream AND cap tap at 2048 bytes
    let ws_req = tokio_tungstenite::tungstenite::http::Request::builder()
        .uri(format!("ws://{}/openai/v1/responses", handle.addr))
        .header("host", handle.addr.to_string())
        .header("upgrade", "websocket")
        .header("connection", "Upgrade")
        .header("sec-websocket-version", "13")
        .header("sec-websocket-key", "dGhlIHNhbXBsZSBub25jZQ==")
        .header("x-session-id", "ws-cap-sess")
        .body(())
        .unwrap();
    let (mut client_ws, _) = tokio_tungstenite::connect_async(ws_req).await.unwrap();
    client_ws
        .send(Message::Text(
            json!({"type": "response.create", "model": "gpt-5-codex", "input": []})
                .to_string()
                .into(),
        ))
        .await
        .unwrap();
    let reply = client_ws
        .next()
        .await
        .unwrap()
        .unwrap()
        .into_text()
        .unwrap();
    assert!(
        reply.len() > 8000,
        "oversized WS frame must still relay untouched"
    );
    let _ = client_ws.close(None).await;
    handle.shutdown().await;

    assert!(
        saw_loop_guard.load(std::sync::atomic::Ordering::SeqCst),
        "WS loopback connect did not attach X-Costray-Loop-Guard"
    );
    assert!(
        store.get_session_detail("ws-cap-sess").unwrap().is_none(),
        "oversized WS turn exceeding tap_max_bytes should not be stored"
    );
}
