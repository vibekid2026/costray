use std::convert::Infallible;
use std::io::Read;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use bytes::Bytes;
use flate2::read::{DeflateDecoder, GzDecoder, ZlibDecoder};
use http_body_util::combinators::BoxBody;
use http_body_util::{BodyExt, Full, StreamBody};
use hyper::body::{Frame, Incoming};
use hyper::header::{HeaderName, HeaderValue, CONNECTION, HOST, UPGRADE};
use hyper::{Request, Response, StatusCode, Uri};
use tokio_stream::wrappers::ReceiverStream;
use tracing::warn;

use crate::adapters::{is_matched_path, RawCapture};
use crate::proxy::{resolve_upstream, ws, ProxyState, LOOP_GUARD_HEADER};

pub type ProxyBody = BoxBody<Bytes, Infallible>;
const STREAM_CHANNEL_CAP: usize = 32;

fn plain_error(status: StatusCode, msg: impl Into<String>) -> Response<ProxyBody> {
    Response::builder()
        .status(status)
        .header("content-type", "text/plain; charset=utf-8")
        .body(Full::new(Bytes::from(msg.into())).boxed())
        .expect("valid error response")
}

fn now_unix_secs() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

fn is_hop_by_hop(name: &HeaderName) -> bool {
    matches!(
        name.as_str().to_ascii_lowercase().as_str(),
        "connection"
            | "keep-alive"
            | "proxy-authenticate"
            | "proxy-authorization"
            | "te"
            | "trailers"
            | "transfer-encoding"
            | "upgrade"
            | "host"
            | "content-length"
    )
}

pub(crate) fn is_loopback_host(host: &str) -> bool {
    let h = host.to_ascii_lowercase();
    if h == "localhost" {
        return true;
    }
    let bare = h.trim_start_matches('[').trim_end_matches(']');
    bare.parse::<std::net::IpAddr>()
        .is_ok_and(|ip| ip.is_loopback())
}

fn is_self_target(uri: &Uri, local_addr: std::net::SocketAddr) -> bool {
    let Some(host) = uri.host() else {
        return false;
    };
    if !is_loopback_host(host) {
        return false;
    }
    let port = uri.port_u16().unwrap_or_else(|| {
        if uri.scheme_str() == Some("https") {
            443
        } else {
            80
        }
    });
    port == local_addr.port()
}

fn read_bounded<R: Read>(reader: R, max_bytes: usize) -> Result<Vec<u8>, bool> {
    let limit = max_bytes.saturating_add(1) as u64;
    let mut out = Vec::new();
    if reader.take(limit).read_to_end(&mut out).is_err() {
        return Err(false);
    }
    if out.len() > max_bytes {
        return Err(true);
    }
    Ok(out)
}

/// Decompresses tap copies with a hard `max_bytes` output cap so gzip/deflate bombs
/// can never OOM the proxy. Returns `None` if decompression overflows `max_bytes` or
/// encounters an unsupported `Content-Encoding`.
fn decompress_bounded(bytes: Vec<u8>, content_encoding: &str, max_bytes: usize) -> Option<Vec<u8>> {
    let enc = content_encoding.trim().to_ascii_lowercase();
    if enc.is_empty() || enc == "identity" {
        return Some(bytes);
    }
    if enc.contains("gzip") {
        match read_bounded(GzDecoder::new(&bytes[..]), max_bytes) {
            Ok(out) => return Some(out),
            Err(true) => {
                warn!("skipping tap ingestion: gzip response expanded beyond {max_bytes} byte cap");
                return None;
            }
            Err(false) => {
                warn!("skipping tap ingestion: invalid gzip payload");
                return None;
            }
        }
    }
    if enc.contains("deflate") {
        // RFC 1950 zlib-wrapped deflate is standard HTTP `Content-Encoding: deflate`;
        // fall back to RFC 1951 raw deflate for non-conformant servers.
        match read_bounded(ZlibDecoder::new(&bytes[..]), max_bytes) {
            Ok(out) => return Some(out),
            Err(true) => {
                warn!(
                    "skipping tap ingestion: deflate response expanded beyond {max_bytes} byte cap"
                );
                return None;
            }
            Err(false) => match read_bounded(DeflateDecoder::new(&bytes[..]), max_bytes) {
                Ok(out) => return Some(out),
                Err(true) => {
                    warn!(
                        "skipping tap ingestion: raw deflate response expanded beyond {max_bytes} byte cap"
                    );
                    return None;
                }
                Err(false) => {
                    warn!("skipping tap ingestion: invalid deflate payload");
                    return None;
                }
            },
        }
    }
    warn!("skipping tap ingestion: unsupported content-encoding '{content_encoding}'");
    None
}

fn is_websocket_upgrade(req: &Request<Incoming>) -> bool {
    req.headers()
        .get(UPGRADE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.eq_ignore_ascii_case("websocket"))
        && req
            .headers()
            .get(CONNECTION)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| v.to_ascii_lowercase().contains("upgrade"))
}

pub(crate) async fn handle_request(
    req: Request<Incoming>,
    state: Arc<ProxyState>,
    conn_id: String,
) -> Response<ProxyBody> {
    // 1. Self-loop protection on ingress
    if req.headers().contains_key(LOOP_GUARD_HEADER) {
        return plain_error(
            StatusCode::BAD_GATEWAY,
            "costray: detected proxy self-loop (X-Costray-Loop-Guard already set)",
        );
    }

    let path_and_query = req
        .uri()
        .path_and_query()
        .map(|pq| pq.as_str())
        .unwrap_or("/");

    if path_and_query == "/_costray/health" {
        return Response::builder()
            .status(StatusCode::OK)
            .header("content-type", "application/json")
            .body(Full::new(Bytes::from_static(b"{\"status\":\"ok\"}")).boxed())
            .expect("health response");
    }

    let Some((base_url, forwarded_path)) = resolve_upstream(path_and_query, &state.upstreams)
    else {
        return plain_error(
            StatusCode::NOT_FOUND,
            format!("costray: no upstream route for path '{path_and_query}'"),
        );
    };

    let target_url = format!("{base_url}{forwarded_path}");
    let Ok(target_uri) = target_url.parse::<Uri>() else {
        return plain_error(
            StatusCode::BAD_GATEWAY,
            format!("costray: invalid upstream URI '{target_url}'"),
        );
    };

    if is_self_target(&target_uri, state.local_addr) {
        return plain_error(
            StatusCode::BAD_GATEWAY,
            "costray: upstream points to costray's own listener port (self-loop prevented)",
        );
    }

    // 2. WebSocket upgrade passthrough
    if is_websocket_upgrade(&req) {
        return ws::handle_ws_upgrade(req, target_uri, forwarded_path, state, conn_id).await;
    }

    let ts = now_unix_secs();
    let method = req.method().clone();
    let capture_headers: Vec<(String, String)> = req
        .headers()
        .iter()
        .filter_map(|(k, v)| {
            v.to_str()
                .ok()
                .map(|vs| (k.as_str().to_string(), vs.to_string()))
        })
        .collect();

    let upstream_host = target_uri.host().unwrap_or("").to_string();
    let host_header_val = match target_uri.port_u16() {
        Some(p) => format!("{upstream_host}:{p}"),
        None => upstream_host.clone(),
    };

    let mut out_builder = Request::builder().method(method).uri(&target_uri);
    for (k, v) in req.headers() {
        if !is_hop_by_hop(k) && !k.as_str().eq_ignore_ascii_case(LOOP_GUARD_HEADER) {
            out_builder = out_builder.header(k, v);
        }
    }
    if let Ok(hv) = HeaderValue::from_str(&host_header_val) {
        out_builder = out_builder.header(HOST, hv);
    }
    // Only attach loop-guard when forwarding to loopback so we never send internal headers to SaaS hosts
    if is_loopback_host(&upstream_host) {
        out_builder = out_builder.header(LOOP_GUARD_HEADER, "1");
    }

    let should_tap = is_matched_path(&forwarded_path);
    let tap_max = state.tap_max_bytes;

    // Stream request body downstream with bounded backpressure while tapping up to tap_max
    let (req_tx, req_rx) =
        tokio::sync::mpsc::channel::<Result<Frame<Bytes>, Infallible>>(STREAM_CHANNEL_CAP);
    let (req_tap_tx, req_tap_rx) = tokio::sync::oneshot::channel::<Option<Vec<u8>>>();
    let mut incoming_body = req.into_body();
    tokio::spawn(async move {
        let mut tap_buf = Vec::new();
        let mut overflowed = !should_tap;
        while let Some(frame_res) = incoming_body.frame().await {
            match frame_res {
                Ok(frame) => {
                    if !overflowed {
                        if let Some(data) = frame.data_ref() {
                            if data.len() <= tap_max.saturating_sub(tap_buf.len()) {
                                tap_buf.extend_from_slice(data);
                            } else {
                                overflowed = true;
                                tap_buf.clear();
                            }
                        }
                    }
                    if req_tx.send(Ok(frame)).await.is_err() {
                        break;
                    }
                }
                Err(_) => break,
            }
        }
        let _ = req_tap_tx.send(if overflowed { None } else { Some(tap_buf) });
    });

    let out_body: ProxyBody = BodyExt::boxed(StreamBody::new(ReceiverStream::new(req_rx)));
    let Ok(out_req) = out_builder.body(out_body) else {
        return plain_error(
            StatusCode::BAD_GATEWAY,
            "costray: failed to build upstream request",
        );
    };

    let upstream_resp = match state.client.request(out_req).await {
        Ok(r) => r,
        Err(e) => {
            warn!("upstream request to {target_uri} failed: {e}");
            return plain_error(
                StatusCode::BAD_GATEWAY,
                format!("costray: upstream request failed: {e}"),
            );
        }
    };

    let status = upstream_resp.status();
    let resp_headers = upstream_resp.headers().clone();
    let content_type = resp_headers
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    let content_encoding = resp_headers
        .get("content-encoding")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();

    let mut client_resp = Response::builder().status(status);
    for (k, v) in &resp_headers {
        if !is_hop_by_hop(k) {
            client_resp = client_resp.header(k, v);
        }
    }

    // Stream response chunks immediately to client with bounded backpressure while teeing into tap
    let (resp_tx, resp_rx) =
        tokio::sync::mpsc::channel::<Result<Frame<Bytes>, Infallible>>(STREAM_CHANNEL_CAP);
    let mut up_body = upstream_resp.into_body();
    let state_for_tap = Arc::clone(&state);
    let status_u16 = status.as_u16();
    let should_ingest = should_tap && status_u16 == 200;

    tokio::spawn(async move {
        let mut resp_tap = Vec::new();
        let mut resp_overflowed = !should_ingest;

        while let Some(frame_res) = up_body.frame().await {
            match frame_res {
                Ok(frame) => {
                    if !resp_overflowed {
                        if let Some(data) = frame.data_ref() {
                            if data.len() <= tap_max.saturating_sub(resp_tap.len()) {
                                resp_tap.extend_from_slice(data);
                            } else {
                                resp_overflowed = true;
                                resp_tap.clear();
                            }
                        }
                    }
                    if resp_tx.send(Ok(frame)).await.is_err() {
                        break;
                    }
                }
                Err(_) => break,
            }
        }

        if should_ingest && !resp_overflowed {
            if let Ok(Some(req_bytes)) = req_tap_rx.await {
                let decoded_opt = tokio::task::spawn_blocking(move || {
                    decompress_bounded(resp_tap, &content_encoding, tap_max)
                })
                .await
                .ok()
                .flatten();
                if let Some(decoded_resp) = decoded_opt {
                    let approx = req_bytes.len().saturating_add(decoded_resp.len());
                    let cap = RawCapture {
                        ts,
                        host: upstream_host,
                        path: forwarded_path,
                        status: status_u16,
                        request_headers: capture_headers,
                        response_content_type: content_type,
                        request_body: req_bytes,
                        response_body: decoded_resp,
                        connection_id: Some(conn_id),
                        ws_frames: None,
                    };
                    state_for_tap.try_enqueue(cap, approx);
                }
            }
        }
    });

    let stream_body: ProxyBody = BodyExt::boxed(StreamBody::new(ReceiverStream::new(resp_rx)));
    client_resp
        .body(stream_body)
        .unwrap_or_else(|_| plain_error(StatusCode::BAD_GATEWAY, "costray: response build error"))
}
