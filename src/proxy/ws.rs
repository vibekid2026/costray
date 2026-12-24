use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use bytes::Bytes;
use futures_util::{SinkExt, StreamExt};
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use hyper::header::{CONNECTION, SEC_WEBSOCKET_ACCEPT, SEC_WEBSOCKET_KEY, UPGRADE};
use hyper::{Request, Response, StatusCode, Uri};
use hyper_util::rt::TokioIo;
use serde_json::{json, Value};
use tokio::sync::Mutex;
use tokio_tungstenite::tungstenite::handshake::derive_accept_key;
use tokio_tungstenite::tungstenite::protocol::Role;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::WebSocketStream;
use tracing::warn;

use crate::adapters::RawCapture;
use crate::proxy::http::ProxyBody;
use crate::proxy::ProxyState;

fn now_unix_secs() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

#[derive(Default)]
struct WsTurnTracker {
    cur_frames: Vec<Value>,
    cur_ts: f64,
    last_response_id: Option<String>,
}

pub(crate) async fn handle_ws_upgrade(
    mut req: Request<Incoming>,
    target_uri: Uri,
    forwarded_path: String,
    state: Arc<ProxyState>,
    conn_id: String,
) -> Response<ProxyBody> {
    let Some(ws_key) = req
        .headers()
        .get(SEC_WEBSOCKET_KEY)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string)
    else {
        return Response::builder()
            .status(StatusCode::BAD_REQUEST)
            .body(Full::new(Bytes::from_static(b"missing Sec-WebSocket-Key")).boxed())
            .expect("400 response");
    };

    let accept_key = derive_accept_key(ws_key.as_bytes());
    let capture_headers: Vec<(String, String)> = req
        .headers()
        .iter()
        .filter_map(|(k, v)| {
            v.to_str()
                .ok()
                .map(|vs| (k.as_str().to_string(), vs.to_string()))
        })
        .collect();

    let ws_scheme = if target_uri.scheme_str() == Some("https") {
        "wss"
    } else {
        "ws"
    };
    let authority = target_uri
        .authority()
        .map(|a| a.as_str())
        .unwrap_or("127.0.0.1");
    let pq = target_uri
        .path_and_query()
        .map(|p| p.as_str())
        .unwrap_or("/");
    let upstream_ws_url = format!("{ws_scheme}://{authority}{pq}");
    let upstream_host = target_uri.host().unwrap_or("").to_string();

    // Build upstream WS handshake preserving non-WS-handshake headers (e.g. Authorization, session IDs)
    let mut up_req_builder = tokio_tungstenite::tungstenite::http::Request::builder()
        .uri(&upstream_ws_url)
        .header("host", authority)
        .header("upgrade", "websocket")
        .header("connection", "Upgrade")
        .header("sec-websocket-version", "13")
        .header(
            "sec-websocket-key",
            tokio_tungstenite::tungstenite::handshake::client::generate_key(),
        );
    for (k, v) in &capture_headers {
        let lk = k.to_ascii_lowercase();
        if matches!(
            lk.as_str(),
            "host"
                | "upgrade"
                | "connection"
                | "sec-websocket-key"
                | "sec-websocket-version"
                | "sec-websocket-extensions"
                | "content-length"
        ) {
            continue;
        }
        up_req_builder = up_req_builder.header(k.as_str(), v.as_str());
    }

    let Ok(up_req) = up_req_builder.body(()) else {
        return Response::builder()
            .status(StatusCode::BAD_GATEWAY)
            .body(Full::new(Bytes::from_static(b"invalid upstream WS request")).boxed())
            .expect("502 response");
    };

    let (upstream_ws, _resp) = match tokio_tungstenite::connect_async(up_req).await {
        Ok(pair) => pair,
        Err(e) => {
            warn!("upstream WebSocket connect to {upstream_ws_url} failed: {e}");
            return Response::builder()
                .status(StatusCode::BAD_GATEWAY)
                .body(Full::new(Bytes::from(format!("upstream WS failed: {e}"))).boxed())
                .expect("502 response");
        }
    };

    tokio::spawn(async move {
        let Ok(upgraded) = hyper::upgrade::on(&mut req).await else {
            warn!("failed to complete hyper WS upgrade");
            return;
        };
        let client_ws =
            WebSocketStream::from_raw_socket(TokioIo::new(upgraded), Role::Server, None).await;
        let (mut c_sink, mut c_stream) = client_ws.split();
        let (mut u_sink, mut u_stream) = upstream_ws.split();

        let tracker = Arc::new(Mutex::new(WsTurnTracker::default()));

        let t_c2u = Arc::clone(&tracker);
        let c2u = async move {
            while let Some(Ok(msg)) = c_stream.next().await {
                if let Message::Text(ref txt) = msg {
                    if let Ok(mut val) = serde_json::from_str::<Value>(txt.as_str()) {
                        if val.get("type").and_then(Value::as_str) == Some("response.create") {
                            let mut tr = t_c2u.lock().await;
                            if let Some(obj) = val.as_object_mut() {
                                if !obj.contains_key("previous_response_id") {
                                    if let Some(ref prev) = tr.last_response_id {
                                        obj.insert("previous_response_id".to_string(), json!(prev));
                                    }
                                }
                            }
                            tr.cur_frames.clear();
                            tr.cur_ts = now_unix_secs();
                            tr.cur_frames.push(val);
                        }
                    }
                }
                if u_sink.send(msg).await.is_err() {
                    break;
                }
            }
        };

        let t_u2c = Arc::clone(&tracker);
        let ingest_tx = state.ingest_tx.clone();
        let u2c = async move {
            while let Some(Ok(msg)) = u_stream.next().await {
                let mut ready_capture: Option<RawCapture> = None;
                if let Message::Text(ref txt) = msg {
                    if let Ok(val) = serde_json::from_str::<Value>(txt.as_str()) {
                        let ftype = val.get("type").and_then(Value::as_str).unwrap_or("");
                        let mut tr = t_u2c.lock().await;
                        if !tr.cur_frames.is_empty() {
                            if ftype == "response.output_item.done" {
                                tr.cur_frames.push(val);
                            } else if ftype == "response.completed" {
                                if let Some(id) =
                                    val.pointer("/response/id").and_then(Value::as_str)
                                {
                                    tr.last_response_id = Some(id.to_string());
                                }
                                tr.cur_frames.push(val);
                                let frames = std::mem::take(&mut tr.cur_frames);
                                ready_capture = Some(RawCapture {
                                    ts: tr.cur_ts,
                                    host: upstream_host.clone(),
                                    path: forwarded_path.clone(),
                                    status: 200,
                                    request_headers: capture_headers.clone(),
                                    response_content_type: "application/json".to_string(),
                                    request_body: vec![],
                                    response_body: vec![],
                                    connection_id: Some(conn_id.clone()),
                                    ws_frames: Some(frames),
                                });
                            }
                        }
                    }
                }
                if c_sink.send(msg).await.is_err() {
                    break;
                }
                if let Some(cap) = ready_capture {
                    let _ = ingest_tx.send(cap).await;
                }
            }
        };

        tokio::select! {
            _ = c2u => {}
            _ = u2c => {}
        }
    });

    Response::builder()
        .status(StatusCode::SWITCHING_PROTOCOLS)
        .header(UPGRADE, "websocket")
        .header(CONNECTION, "Upgrade")
        .header(SEC_WEBSOCKET_ACCEPT, accept_key)
        .body(Full::new(Bytes::new()).boxed())
        .expect("101 response")
}
