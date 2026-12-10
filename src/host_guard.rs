//! Loopback guard: refuse requests that a browser could be tricked into sending.
//!
//! The gateway attaches the user's own subscription credential to any request
//! that arrives without auth, so "who can reach the port" is the whole security
//! boundary. Binding to `127.0.0.1` keeps other machines out, but a web page can
//! still reach it through **DNS rebinding** (the attacker's hostname resolves to
//! 127.0.0.1, the browser happily sends the request, and the `Host` header is the
//! attacker's name) or by a plain cross-origin `fetch`. Both are cut off here:
//!
//! * `Host` must be a loopback name or address (`localhost`, `127.0.0.0/8`, `::1`).
//! * `Origin`, when present, must also be loopback. Non-browser clients (Claude
//!   Code, curl, the SDKs) send no `Origin`, so they are unaffected.
//!
//! A missing `Host` is allowed: browsers always send one, and HTTP/1.0 tooling may not.

use axum::{
    body::Body,
    extract::Request,
    http::{HeaderMap, StatusCode, Uri, header},
    middleware::Next,
    response::{IntoResponse, Response},
};
use std::net::{IpAddr, SocketAddr};
use std::str::FromStr;

/// Is `host` (no port; IPv6 may still carry brackets) a loopback name or address?
fn is_loopback_host(host: &str) -> bool {
    let host = host.trim_end_matches('.');
    let bare = host
        .strip_prefix('[')
        .and_then(|h| h.strip_suffix(']'))
        .unwrap_or(host);
    if bare.eq_ignore_ascii_case("localhost") {
        return true;
    }
    bare.parse::<IpAddr>().is_ok_and(|ip| match ip {
        IpAddr::V4(v4) => v4.is_loopback(),
        // `::ffff:127.0.0.1` is loopback too, and `is_loopback` alone misses it.
        IpAddr::V6(v6) => {
            v6.is_loopback() || v6.to_ipv4_mapped().is_some_and(|v4| v4.is_loopback())
        }
    })
}

fn host_header_ok(headers: &HeaderMap, uri: &Uri) -> bool {
    let raw = match headers.get(header::HOST) {
        Some(v) => match v.to_str() {
            Ok(s) => s,
            Err(_) => return false,
        },
        // HTTP/2 carries the authority in the request URI instead of `Host`.
        None => match uri.authority() {
            Some(a) => return is_loopback_host(a.host()),
            None => return true,
        },
    };
    match http_authority_host(raw) {
        Some(h) => is_loopback_host(&h),
        None => false,
    }
}

fn http_authority_host(raw: &str) -> Option<String> {
    axum::http::uri::Authority::from_str(raw)
        .ok()
        .map(|a| a.host().to_string())
}

fn origin_ok(headers: &HeaderMap) -> bool {
    let Some(v) = headers.get(header::ORIGIN) else {
        return true;
    };
    // `Origin: null` (sandboxed iframes, file://) never names the loopback.
    let Ok(s) = v.to_str() else { return false };
    Uri::from_str(s)
        .ok()
        .and_then(|u| u.host().map(is_loopback_host))
        .unwrap_or(false)
}

/// `axum::middleware::from_fn` handler.
pub async fn guard(req: Request<Body>, next: Next) -> Response {
    if host_header_ok(req.headers(), req.uri()) && origin_ok(req.headers()) {
        return next.run(req).await;
    }
    tracing::warn!(
        host = ?req.headers().get(header::HOST),
        origin = ?req.headers().get(header::ORIGIN),
        "rejected non-loopback Host/Origin"
    );
    (
        StatusCode::FORBIDDEN,
        "mur-model-gateway only serves loopback Host/Origin; \
         set MUR_MODEL_GATEWAY_ALLOW_REMOTE=1 to serve other hosts\n",
    )
        .into_response()
}

/// Is binding `addr` reachable only from this machine?
pub fn is_loopback_bind(addr: &SocketAddr) -> bool {
    match addr.ip() {
        IpAddr::V4(v4) => v4.is_loopback(),
        IpAddr::V6(v6) => {
            v6.is_loopback() || v6.to_ipv4_mapped().is_some_and(|v4| v4.is_loopback())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loopback_hosts() {
        for h in [
            "localhost",
            "LOCALHOST",
            "localhost.",
            "127.0.0.1",
            "127.1.2.3",
            "[::1]",
            "::1",
            "[::ffff:127.0.0.1]",
        ] {
            assert!(is_loopback_host(h), "{h}");
        }
        for h in [
            "evil.com",
            "localhost.evil.com",
            "127.0.0.1.evil.com",
            "192.168.1.5",
            "0.0.0.0",
            "[::]",
            "10.0.0.1",
        ] {
            assert!(!is_loopback_host(h), "{h}");
        }
    }

    #[test]
    fn host_header_variants() {
        let mk = |h: &str| {
            let mut m = HeaderMap::new();
            m.insert(header::HOST, h.parse().unwrap());
            m
        };
        let u = Uri::from_static("/v1/messages");
        assert!(host_header_ok(&mk("127.0.0.1:8088"), &u));
        assert!(host_header_ok(&mk("localhost:8088"), &u));
        assert!(host_header_ok(&mk("[::1]:8088"), &u));
        assert!(!host_header_ok(&mk("attacker.example:8088"), &u));
        assert!(!host_header_ok(&mk("127.0.0.1@evil.com"), &u));
        assert!(host_header_ok(&HeaderMap::new(), &u));
    }

    #[test]
    fn origin_variants() {
        let mk = |o: &str| {
            let mut m = HeaderMap::new();
            m.insert(header::ORIGIN, o.parse().unwrap());
            m
        };
        assert!(origin_ok(&HeaderMap::new()));
        assert!(origin_ok(&mk("http://localhost:3000")));
        assert!(origin_ok(&mk("http://127.0.0.1:8088")));
        assert!(!origin_ok(&mk("https://evil.com")));
        assert!(!origin_ok(&mk("null")));
    }

    #[test]
    fn bind_classification() {
        for (s, want) in [
            ("127.0.0.1:1", true),
            ("[::1]:1", true),
            ("0.0.0.0:1", false),
            ("192.168.1.2:1", false),
            ("[::]:1", false),
        ] {
            assert_eq!(is_loopback_bind(&s.parse().unwrap()), want, "{s}");
        }
    }
}
