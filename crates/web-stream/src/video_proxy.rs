use axum::body::Body;
use axum::extract::Query;
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use reqwest::Url;
use serde::Deserialize;
use std::sync::OnceLock;
use std::time::Duration;
use tracing::{debug, warn};

#[derive(Debug, Deserialize)]
pub struct VideoProxyQuery {
    pub url: String,
}

fn proxy_client() -> &'static reqwest::Client {
    static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
    CLIENT.get_or_init(|| {
        reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .redirect(reqwest::redirect::Policy::limited(8))
            .user_agent("AppleCoreMedia/1.0.0.23A341 (iPhone; U; CPU OS 26_0 like Mac OS X)")
            .build()
            .expect("build video proxy reqwest client")
    })
}

fn is_allowed_url(parsed: &Url) -> bool {
    if parsed.scheme() != "http" && parsed.scheme() != "https" {
        return false;
    }
    let Some(host) = parsed.host_str() else {
        return false;
    };
    let h = host.to_ascii_lowercase();
    if h == "localhost" || h == "127.0.0.1" || h == "::1" || h == "[::1]" || h == "0.0.0.0" {
        return false;
    }
    true
}

fn percent_encode_url(input: &str) -> String {
    let mut out = String::with_capacity(input.len() * 3 / 2);
    for b in input.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char);
            }
            _ => {
                out.push_str(&format!("%{b:02X}"));
            }
        }
    }
    out
}

fn rewrite_uri_to_proxy(base: &Url, raw_uri: &str) -> String {
    let trimmed = raw_uri.trim();
    if trimmed.is_empty() || trimmed.starts_with("skd://") || trimmed.starts_with("data:") {
        return trimmed.to_string();
    }
    match base.join(trimmed) {
        Ok(abs) if is_allowed_url(&abs) => {
            format!("/api/video/proxy?url={}", percent_encode_url(abs.as_str()))
        }
        _ => trimmed.to_string(),
    }
}

/// Rewrites relative/absolute segment and key URIs in an HLS `.m3u8` playlist to flow through `/api/video/proxy`.
pub fn rewrite_hls_playlist(playlist: &str, base: &Url) -> String {
    let mut out = String::with_capacity(playlist.len() + 256);
    for line in playlist.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            out.push('\n');
            continue;
        }
        if trimmed.starts_with('#') {
            if let Some(pos) = line.find("URI=\"") {
                let start = pos + 5;
                if let Some(rel_end) = line[start..].find('"') {
                    let end = start + rel_end;
                    let orig_uri = &line[start..end];
                    let proxied = rewrite_uri_to_proxy(base, orig_uri);
                    out.push_str(&line[..start]);
                    out.push_str(&proxied);
                    out.push_str(&line[end..]);
                    out.push('\n');
                    continue;
                }
            }
            out.push_str(line);
            out.push('\n');
        } else {
            out.push_str(&rewrite_uri_to_proxy(base, trimmed));
            out.push('\n');
        }
    }
    out
}

/// Zero-copy streaming HTTP/HTTPS proxy for CarPlay Video (`stream 130`) URLs.
/// Solves Mixed Content (http URL inside https CarPlay page) and third-party CORS for HLS/MP4.
pub async fn serve_video_proxy(
    Query(q): Query<VideoProxyQuery>,
    req_headers: HeaderMap,
) -> Response {
    let Ok(parsed) = Url::parse(&q.url) else {
        return (StatusCode::BAD_REQUEST, "invalid url").into_response();
    };
    if !is_allowed_url(&parsed) {
        return (StatusCode::FORBIDDEN, "disallowed url").into_response();
    }

    let mut upstream_req = proxy_client().get(parsed.clone());
    if let Some(range) = req_headers.get(header::RANGE) {
        if let Ok(r) = range.to_str() {
            upstream_req = upstream_req.header(reqwest::header::RANGE, r);
        }
    }

    let resp = match upstream_req.send().await {
        Ok(r) => r,
        Err(err) => {
            warn!(%err, url = %q.url, "video proxy upstream request failed");
            return (StatusCode::BAD_GATEWAY, format!("upstream error: {err}")).into_response();
        }
    };

    let final_url = resp.url().clone();
    let status = StatusCode::from_u16(resp.status().as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
    let content_type = resp
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("application/octet-stream")
        .to_string();

    let is_hls = content_type.to_ascii_lowercase().contains("mpegurl")
        || final_url
            .path()
            .to_ascii_lowercase()
            .ends_with(".m3u8");

    if is_hls && status.is_success() {
        let Ok(text) = resp.text().await else {
            return (StatusCode::BAD_GATEWAY, "failed reading HLS playlist").into_response();
        };
        let rewritten = rewrite_hls_playlist(&text, &final_url);
        debug!(url = %final_url, bytes = rewritten.len(), "proxied & rewrote HLS playlist");
        return Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, "application/vnd.apple.mpegurl")
            .header(header::ACCESS_CONTROL_ALLOW_ORIGIN, "*")
            .header(header::CACHE_CONTROL, "no-cache")
            .body(Body::from(rewritten))
            .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response());
    }

    let mut builder = Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, content_type)
        .header(header::ACCESS_CONTROL_ALLOW_ORIGIN, "*");

    for name in [
        reqwest::header::CONTENT_LENGTH,
        reqwest::header::CONTENT_RANGE,
        reqwest::header::ACCEPT_RANGES,
    ] {
        if let Some(val) = resp.headers().get(&name) {
            if let Ok(hv) = HeaderValue::from_bytes(val.as_bytes()) {
                builder = builder.header(name.as_str(), hv);
            }
        }
    }

    let stream = resp.bytes_stream();
    builder
        .body(Body::from_stream(stream))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rewrites_relative_hls_segments_and_key_uri() {
        let base = Url::parse("https://cdn.example.com/live/master.m3u8").unwrap();
        let src = "#EXTM3U\n#EXT-X-KEY:METHOD=AES-128,URI=\"key.bin\"\n#EXTINF:6.0,\nseg01.ts\nhttps://other.example.com/seg02.ts\n";
        let out = rewrite_hls_playlist(src, &base);
        assert!(out.contains("URI=\"/api/video/proxy?url=https%3A%2F%2Fcdn.example.com%2Flive%2Fkey.bin\""));
        assert!(out.contains("/api/video/proxy?url=https%3A%2F%2Fcdn.example.com%2Flive%2Fseg01.ts"));
        assert!(out.contains("/api/video/proxy?url=https%3A%2F%2Fother.example.com%2Fseg02.ts"));
    }
}
