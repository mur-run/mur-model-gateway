//! Regression tests for the 2026-12-25 audit, batch 1: credentials must only
//! reach the provider they belong to, and never a log line or a redirect.
//!
//! Requests are written to a raw socket: an HTTP client library normalises
//! `..` out of the URL before sending, which hides the traversal case.

use axum::http::{HeaderMap, StatusCode};
use mur_model_gateway::{AppState, TokenSource, build_router};
use std::io::{Read, Write};
use std::sync::{Arc, Mutex, OnceLock};

/// `(upstream name, "METHOD uri", request headers)` for every upstream hit.
type Seen = Arc<Mutex<Vec<(String, String, HeaderMap)>>>;

async fn upstream(
    name: &'static str,
    seen: Seen,
    status: StatusCode,
    location: Option<String>,
) -> String {
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    let app = axum::Router::new().fallback(move |req: axum::extract::Request| {
        let (seen, location) = (seen.clone(), location.clone());
        async move {
            seen.lock().unwrap().push((
                name.to_string(),
                format!("{} {}", req.method(), req.uri()),
                req.headers().clone(),
            ));
            let mut h = HeaderMap::new();
            if let Some(loc) = location {
                h.insert("location", loc.parse().unwrap());
            }
            (status, h, "{}")
        }
    });
    tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
    format!("http://{addr}")
}

async fn ok_upstream(name: &'static str, seen: &Seen) -> String {
    upstream(name, seen.clone(), StatusCode::OK, None).await
}

async fn serve(state: AppState) -> String {
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    let app = build_router(state);
    tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
    addr.to_string()
}

/// A gateway with one recording upstream per provider. The Codex source is a
/// static token, so an unauthenticated Codex request has one attached.
async fn gateway(seen: &Seen) -> String {
    let (a, o, g, c) = (
        ok_upstream("anthropic", seen).await,
        ok_upstream("openai", seen).await,
        ok_upstream("gemini", seen).await,
        ok_upstream("codex", seen).await,
    );
    serve(
        AppState::new(a, o, g, TokenSource::Disabled)
            .unwrap()
            .with_upstream_codex(format!("{c}/backend-api/codex"))
            .with_token_source_codex(TokenSource::Static(Arc::new("codex-tok".into()))),
    )
    .await
}

/// Send `target` byte for byte; returns the status and the whole response.
async fn raw(gw: &str, method: &str, target: &str, headers: &[(&str, &str)]) -> (u16, String) {
    let mut req = format!(
        "{method} {target} HTTP/1.1\r\nhost: {gw}\r\nconnection: close\r\ncontent-length: 2\r\n"
    );
    for (k, v) in headers {
        req.push_str(&format!("{k}: {v}\r\n"));
    }
    req.push_str("\r\n{}");
    let gw = gw.to_string();
    tokio::task::spawn_blocking(move || {
        let mut s = std::net::TcpStream::connect(&gw).unwrap();
        s.write_all(req.as_bytes()).unwrap();
        let mut out = String::new();
        s.read_to_string(&mut out).ok();
        let status = out
            .split(' ')
            .nth(1)
            .and_then(|c| c.parse().ok())
            .unwrap_or(0);
        (status, out)
    })
    .await
    .unwrap()
}

fn hits(seen: &Seen) -> Vec<(String, String)> {
    seen.lock()
        .unwrap()
        .iter()
        .map(|(n, r, _)| (n.clone(), r.clone()))
        .collect()
}

#[derive(Clone, Default)]
struct Captured(Arc<Mutex<Vec<u8>>>);
impl Write for Captured {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}
impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for Captured {
    type Writer = Captured;
    fn make_writer(&'a self) -> Self::Writer {
        self.clone()
    }
}
fn logs() -> &'static Captured {
    static LOGS: OnceLock<Captured> = OnceLock::new();
    LOGS.get_or_init(|| {
        let cap = Captured::default();
        let sub = tracing_subscriber::fmt()
            .with_writer(cap.clone())
            .with_ansi(false)
            .with_max_level(tracing::Level::DEBUG)
            .finish();
        tracing::subscriber::set_global_default(sub).expect("one global subscriber");
        cap
    })
}

/// `..` in a Codex path used to walk out of `/backend-api/codex` with the
/// stored ChatGPT token attached.
#[tokio::test]
async fn dot_segments_are_refused_before_any_upstream_call() {
    let seen = Seen::default();
    let gw = gateway(&seen).await;
    for target in [
        "/v1/responses/../../conversations",
        "/v1/responses/%2e%2e/%2E%2e/me",
        "/v1/responses/./x",
        "/v1/messages/../files",
    ] {
        let (status, body) = raw(&gw, "GET", target, &[]).await;
        assert_eq!(status, 400, "{target}: {body}");
    }
    assert!(hits(&seen).is_empty(), "{:?}", hits(&seen));
}

/// Paths missing from the route table used to fall back to Anthropic, which
/// handed it OpenAI and Gemini keys.
#[tokio::test]
async fn a_credential_only_reaches_the_provider_it_belongs_to() {
    let seen = Seen::default();
    let gw = gateway(&seen).await;
    let openai: &[(&str, &str)] = &[("authorization", "Bearer sk-OPENAIKEY")];
    let gemini: &[(&str, &str)] = &[("x-goog-api-key", "GEMINIKEY")];
    let anthropic: &[(&str, &str)] = &[("x-api-key", "sk-ant-api03-KEY")];
    for (target, headers, want) in [
        ("/v1/models", openai, "openai"),
        ("/v1/audio/speech", openai, "openai"),
        ("/v1/moderations", openai, "openai"),
        ("/v1/batches", openai, "openai"),
        ("/v1/completions", openai, "openai"),
        ("/v1/vector_stores", openai, "openai"),
        ("/v1/something/new", openai, "openai"),
        ("/v1beta/cachedContents", gemini, "gemini"),
        ("/v1beta/files", gemini, "gemini"),
        ("/upload/v1beta/files", gemini, "gemini"),
        ("/v1/files", anthropic, "anthropic"),
        ("/v1/models", anthropic, "anthropic"),
        ("/v1/something/new", anthropic, "anthropic"),
    ] {
        seen.lock().unwrap().clear();
        let (status, _) = raw(&gw, "GET", target, headers).await;
        assert_eq!(status, 200, "{target}");
        assert_eq!(hits(&seen).len(), 1, "{target}");
        assert_eq!(hits(&seen)[0].0, want, "{target} with {headers:?}");
    }
}

/// A key that names its owner is never forwarded to another provider's path.
#[tokio::test]
async fn a_self_identifying_key_on_another_providers_path_is_refused() {
    let seen = Seen::default();
    let gw = gateway(&seen).await;
    for (target, headers) in [
        ("/v1/chat/completions", [("x-api-key", "sk-ant-api03-KEY")]),
        (
            "/v1/responses",
            [("authorization", "Bearer sk-ant-oat01-TOK")],
        ),
        (
            "/v1beta/models/m:generateContent",
            [("x-api-key", "sk-ant-api03-KEY")],
        ),
        ("/v1/messages", [("x-goog-api-key", "GEMINIKEY")]),
    ] {
        let (status, body) = raw(&gw, "POST", target, &headers).await;
        assert_eq!(status, 400, "{target}: {body}");
        assert!(body.contains("refusing to forward"), "{body}");
        assert!(!body.contains("KEY") && !body.contains("TOK"), "{body}");
    }
    assert!(hits(&seen).is_empty(), "{:?}", hits(&seen));
}

/// Gemini clients may pass the key as `?key=`. It must not reach the log, nor
/// the 502 body when the upstream is unreachable.
#[tokio::test]
async fn a_query_string_key_never_reaches_the_log_or_an_error_body() {
    let cap = logs();
    let seen = Seen::default();
    let gw = gateway(&seen).await;
    let target = "/v1beta/models/x:generateContent?key=AIzaSECRETKEY";
    let (status, _) = raw(&gw, "POST", target, &[]).await;
    assert_eq!(status, 200);
    assert!(
        hits(&seen)[0].1.contains("key=AIzaSECRETKEY"),
        "the key must still go upstream"
    );

    let dead = "http://127.0.0.1:1";
    let gw = serve(AppState::new(dead, dead, dead, TokenSource::Disabled).unwrap()).await;
    let (status, body) = raw(&gw, "POST", target, &[]).await;
    assert_eq!(status, 502);
    assert!(!body.contains("AIzaSECRETKEY"), "{body}");

    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    let log = String::from_utf8_lossy(&cap.0.lock().unwrap()).into_owned();
    assert!(
        log.contains("x:generateContent"),
        "the request should be logged"
    );
    assert!(!log.contains("AIzaSECRETKEY"), "{log}");
}

/// A redirect from the upstream used to be followed with `x-api-key` and the
/// whole prompt attached. It is now handed back to the client.
#[tokio::test]
async fn an_upstream_redirect_is_returned_not_followed() {
    let seen = Seen::default();
    let other = ok_upstream("other", &seen).await;
    let a = upstream(
        "anthropic",
        seen.clone(),
        StatusCode::TEMPORARY_REDIRECT,
        Some(format!("{other}/stolen")),
    )
    .await;
    let gw = serve(AppState::new(&a, &a, &a, TokenSource::Disabled).unwrap()).await;
    let (status, body) = raw(
        &gw,
        "POST",
        "/v1/messages",
        &[("x-api-key", "sk-ant-api03-KEY")],
    )
    .await;
    assert_eq!(status, 307, "{body}");
    assert!(
        body.contains("/stolen"),
        "the Location header is passed through: {body}"
    );
    assert_eq!(hits(&seen).len(), 1, "{:?}", hits(&seen));
    assert_eq!(hits(&seen)[0].0, "anthropic");
}

/// `TokenSource::Codex` holds a ChatGPT token. As the global source it used to
/// be attached to Anthropic requests.
#[tokio::test]
async fn a_codex_token_source_is_never_used_on_the_anthropic_route() {
    let dir = tempfile::tempdir().unwrap();
    let auth = dir.path().join("auth.json");
    std::fs::write(
        &auth,
        r#"{"auth_mode":"chatgpt","tokens":{"access_token":"CHATGPT-OAUTH"}}"#,
    )
    .unwrap();
    let seen = Seen::default();
    let a = ok_upstream("anthropic", &seen).await;
    let gw = serve(AppState::new(&a, &a, &a, TokenSource::Codex(auth)).unwrap()).await;
    let (status, _) = raw(&gw, "POST", "/v1/messages", &[]).await;
    assert_eq!(status, 200);
    let headers = seen.lock().unwrap()[0].2.clone();
    assert!(
        !format!("{headers:?}").contains("CHATGPT-OAUTH"),
        "{headers:?}"
    );
}

/// A build without the private hook attaches nothing, so it must not take the
/// client's own credential and betas away either. Released binaries are such
/// builds: Claude Code through one used to arrive upstream with no auth.
#[cfg(not(has_beta_hook))]
#[tokio::test]
async fn a_build_without_the_hook_forwards_the_clients_own_credential() {
    let seen = Seen::default();
    let a = ok_upstream("anthropic", &seen).await;
    let source = TokenSource::Static(Arc::new("sk-ant-oat01-STORED".into()));
    let gw = serve(AppState::new(&a, &a, &a, source).unwrap()).await;
    let sent = [
        ("authorization", "Bearer sk-ant-oat01-CLIENT"),
        ("anthropic-beta", "client-beta"),
    ];
    let (status, _) = raw(&gw, "POST", "/v1/messages", &sent).await;
    assert_eq!(status, 200);
    let headers = seen.lock().unwrap()[0].2.clone();
    assert_eq!(headers["authorization"], "Bearer sk-ant-oat01-CLIENT");
    assert_eq!(headers["anthropic-beta"], "client-beta");
}
