//! Proxy plumbing kept separate from the HTTP handler so it can be unit-tested.
//!
//! Step 1 is a pure pass-through: the sidecar sits on the port clients already use (`:8090`) and
//! forwards every request to the engine (`:18090`) without changing bytes. Guard rails
//! (SSE sanitizer, tool-call validation, budgets) are layered on top in later steps.

use axum::http::{header, HeaderMap, HeaderName, Uri};

/// Headers that belong to a single hop and must never be forwarded (RFC 9110 §7.6.1).
const HOP_BY_HOP: [&str; 8] = [
    "connection",
    "keep-alive",
    "proxy-authenticate",
    "proxy-authorization",
    "te",
    "trailer",
    "transfer-encoding",
    "upgrade",
];

pub fn is_hop_by_hop(name: &HeaderName) -> bool {
    HOP_BY_HOP
        .iter()
        .any(|h| name.as_str().eq_ignore_ascii_case(h))
}

/// Request headers to send upstream.
///
/// `host` is set by the client for the sidecar and must be replaced, `content-length` is
/// recomputed from the buffered body, and every hop-by-hop header is dropped.
pub fn request_headers(headers: &HeaderMap) -> HeaderMap {
    let mut out = HeaderMap::new();
    for (name, value) in headers {
        if name == header::HOST || name == header::CONTENT_LENGTH || is_hop_by_hop(name) {
            continue;
        }
        out.append(name.clone(), value.clone());
    }
    out
}

/// Response headers to send back to the client. `content-length` is kept when the upstream sent
/// one: the body is forwarded untouched, so the length still matches.
pub fn response_headers(headers: &HeaderMap) -> HeaderMap {
    let mut out = HeaderMap::new();
    for (name, value) in headers {
        if name == header::TRANSFER_ENCODING || is_hop_by_hop(name) {
            continue;
        }
        out.append(name.clone(), value.clone());
    }
    out
}

/// Full upstream URL for an incoming request URI (path + query are forwarded verbatim).
pub fn upstream_url(base: &str, uri: &Uri) -> String {
    let path = uri.path_and_query().map(|p| p.as_str()).unwrap_or("/");
    format!("{}{}", base.trim_end_matches('/'), path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderValue;

    fn map(pairs: &[(&str, &str)]) -> HeaderMap {
        let mut m = HeaderMap::new();
        for (k, v) in pairs {
            m.append(
                HeaderName::from_bytes(k.as_bytes()).unwrap(),
                HeaderValue::from_str(v).unwrap(),
            );
        }
        m
    }

    #[test]
    fn request_headers_drop_hop_by_hop_and_host() {
        let h = map(&[
            ("host", "127.0.0.1:8090"),
            ("connection", "keep-alive"),
            ("transfer-encoding", "chunked"),
            ("content-length", "42"),
            ("authorization", "Bearer local"),
            ("content-type", "application/json"),
        ]);
        let out = request_headers(&h);
        assert!(out.get("host").is_none());
        assert!(out.get("connection").is_none());
        assert!(out.get("transfer-encoding").is_none());
        assert!(out.get("content-length").is_none());
        assert_eq!(out.get("authorization").unwrap(), "Bearer local");
        assert_eq!(out.get("content-type").unwrap(), "application/json");
    }

    #[test]
    fn response_headers_keep_content_length_but_drop_chunking() {
        let h = map(&[
            ("transfer-encoding", "chunked"),
            ("connection", "close"),
            ("content-length", "17"),
            ("content-type", "application/json"),
        ]);
        let out = response_headers(&h);
        assert_eq!(out.get("content-length").unwrap(), "17");
        assert_eq!(out.get("content-type").unwrap(), "application/json");
        assert!(out.get("transfer-encoding").is_none());
        assert!(out.get("connection").is_none());
    }

    #[test]
    fn repeated_headers_are_all_kept() {
        let h = map(&[("set-cookie", "a=1"), ("set-cookie", "b=2")]);
        assert_eq!(response_headers(&h).get_all("set-cookie").iter().count(), 2);
    }

    #[test]
    fn urls_keep_path_and_query() {
        let uri: Uri = "/v1/chat/completions?stream=true".parse().unwrap();
        assert_eq!(
            upstream_url("http://127.0.0.1:18090/", &uri),
            "http://127.0.0.1:18090/v1/chat/completions?stream=true"
        );
    }

    #[test]
    fn bare_path_works() {
        let uri: Uri = "/health".parse().unwrap();
        assert_eq!(
            upstream_url("http://127.0.0.1:18090", &uri),
            "http://127.0.0.1:18090/health"
        );
    }
}

pub mod app;
pub mod budget;
pub mod obs;
pub mod sse;
pub mod tools;
