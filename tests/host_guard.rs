//! DNS-rebinding / cross-origin guard: a browser-driven request must never reach
//! the proxy (which would attach the user's subscription credential to it).

use mur_model_gateway::{AppState, TokenSource, build_router, build_router_with_guard};

async fn spawn(guard: bool) -> std::net::SocketAddr {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let dead = "http://127.0.0.1:9";
    let state = AppState::new(dead, dead, dead, TokenSource::Disabled).unwrap();
    let app = if guard {
        build_router(state)
    } else {
        build_router_with_guard(state, false)
    };
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    addr
}

async fn get(addr: std::net::SocketAddr, host: Option<&str>, origin: Option<&str>) -> u16 {
    let mut req = reqwest::Client::new().get(format!("http://{addr}/__mur/health"));
    if let Some(h) = host {
        req = req.header("host", h);
    }
    if let Some(o) = origin {
        req = req.header("origin", o);
    }
    req.send().await.unwrap().status().as_u16()
}

#[tokio::test]
async fn loopback_clients_pass() {
    let addr = spawn(true).await;
    assert_eq!(get(addr, None, None).await, 200);
    assert_eq!(get(addr, Some("localhost:8088"), None).await, 200);
    assert_eq!(get(addr, None, Some("http://localhost:3000")).await, 200);
}

#[tokio::test]
async fn rebinding_host_is_rejected() {
    let addr = spawn(true).await;
    assert_eq!(get(addr, Some("attacker.example:8088"), None).await, 403);
    assert_eq!(get(addr, Some("192.168.1.5:8088"), None).await, 403);
}

#[tokio::test]
async fn cross_origin_is_rejected() {
    let addr = spawn(true).await;
    assert_eq!(get(addr, None, Some("https://evil.com")).await, 403);
    assert_eq!(get(addr, None, Some("null")).await, 403);
}

#[tokio::test]
async fn guard_can_be_disabled_for_explicit_remote_bind() {
    let addr = spawn(false).await;
    assert_eq!(
        get(addr, Some("gw.lan:8088"), Some("https://app.lan")).await,
        200
    );
}
