//! Wire-level compression acceptance: with MUR_MODEL_GATEWAY_COMPRESS on, a fat
//! tool_result reaches the upstream compressed for all three providers;
//! with the flag off the body is forwarded byte-identical.
//!
//! All scenarios run in a single test to avoid parallel MUR_HOME env races.

use httpmock::prelude::*;
use mur_model_gateway::{AppState, TokenSource, build_router};
use std::time::Duration;

async fn spawn_proxy(upstream: String, compress: bool) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let mut state = AppState::new(&upstream, &upstream, &upstream, TokenSource::Disabled).unwrap();
    state.compress = compress;
    let app = build_router(state);
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    tokio::time::sleep(Duration::from_millis(20)).await;
    addr.to_string()
}

fn fat_log() -> String {
    (0..2000)
        .map(|i| {
            format!(
                "2026-07-03 12:{:02}:{:02} INFO worker-{}: request {} completed in {}ms status OK",
                (i / 60) % 60,
                i % 60,
                i % 8,
                100_000 + i,
                10 + (i % 90)
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn fat_anthropic_body() -> serde_json::Value {
    serde_json::json!({
        "model": "claude-sonnet-5",
        "max_tokens": 16,
        "messages": [
            {"role": "user", "content": [
                {"type": "tool_result", "tool_use_id": "toolu_1",
                 "cache_control": {"type": "ephemeral"},
                 "content": fat_log()}
            ]}
        ]
    })
}

fn fat_openai_body() -> serde_json::Value {
    serde_json::json!({
        "model": "gpt-4o",
        "messages": [
            {"role": "assistant", "tool_calls": [
                {"id": "call_1", "type": "function", "function": {"name": "bash", "arguments": "{}"}}
            ]},
            {"role": "tool", "tool_call_id": "call_1", "content": fat_log()}
        ]
    })
}

fn fat_gemini_body() -> serde_json::Value {
    serde_json::json!({
        "contents": [
            {"role": "model", "parts": [
                {"functionCall": {"name": "bash", "args": {}}}
            ]},
            {"role": "user", "parts": [
                {"functionResponse": {"name": "bash", "response": {"result": fat_log()}}}
            ]}
        ]
    })
}

#[tokio::test]
async fn all_providers_compress_and_disabled_passthrough() {
    let mur_home = tempfile::tempdir().unwrap();
    unsafe { std::env::set_var("MUR_HOME", mur_home.path()) };

    // ── Anthropic: enabled ──
    let body_a = fat_anthropic_body();
    let upstream = MockServer::start_async().await;
    let mock = upstream
        .mock_async(|when, then| {
            when.method(POST)
                .path("/v1/messages")
                .body_contains("mur_retrieve");
            then.status(200).body("{}");
        })
        .await;
    let addr = spawn_proxy(upstream.base_url(), true).await;
    let resp = reqwest::Client::new()
        .post(format!("http://{addr}/v1/messages"))
        .json(&body_a)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    mock.assert_async().await;

    // ── Anthropic: disabled (byte-identical passthrough) ──
    let upstream2 = MockServer::start_async().await;
    let mock2 = upstream2
        .mock_async(|when, then| {
            when.method(POST)
                .path("/v1/messages")
                .json_body(body_a.clone());
            then.status(200).body("{}");
        })
        .await;
    let addr2 = spawn_proxy(upstream2.base_url(), false).await;
    let resp2 = reqwest::Client::new()
        .post(format!("http://{addr2}/v1/messages"))
        .json(&body_a)
        .send()
        .await
        .unwrap();
    assert_eq!(resp2.status(), 200);
    mock2.assert_async().await;

    // ── OpenAI: enabled ──
    let body_oa = fat_openai_body();
    let upstream_oa = MockServer::start_async().await;
    let mock_oa = upstream_oa
        .mock_async(|when, then| {
            when.method(POST)
                .path("/v1/chat/completions")
                .body_contains("mur_retrieve");
            then.status(200).body("{}");
        })
        .await;
    let addr_oa = spawn_proxy(upstream_oa.base_url(), true).await;
    let resp_oa = reqwest::Client::new()
        .post(format!("http://{addr_oa}/v1/chat/completions"))
        .json(&body_oa)
        .send()
        .await
        .unwrap();
    assert_eq!(resp_oa.status(), 200);
    mock_oa.assert_async().await;

    // ── Gemini: enabled ──
    let body_gm = fat_gemini_body();
    let upstream_gm = MockServer::start_async().await;
    let mock_gm = upstream_gm
        .mock_async(|when, then| {
            when.method(POST)
                .path_contains("generateContent")
                .body_contains("mur_retrieve");
            then.status(200).body("{}");
        })
        .await;
    let addr_gm = spawn_proxy(upstream_gm.base_url(), true).await;
    let resp_gm = reqwest::Client::new()
        .post(format!(
            "http://{addr_gm}/v1beta/models/gemini-2.5-flash:generateContent"
        ))
        .json(&body_gm)
        .send()
        .await
        .unwrap();
    assert_eq!(resp_gm.status(), 200);
    mock_gm.assert_async().await;

    // ── x-mur-agent: offloads land in that agent's store, header stays local ──
    let agent_header = mur_compress::store_path::AGENT_HEADER;
    let agent_store = mur_home.path().join("compress-agents/coder");
    // The agent exists (its home), its store not yet: the gateway creates it.
    std::fs::create_dir_all(mur_home.path().join("agents/coder")).unwrap();
    let upstream_ag = MockServer::start_async().await;
    let leaked = upstream_ag
        .mock_async(|when, then| {
            when.method(POST)
                .path("/v1/messages")
                .header_exists(agent_header);
            then.status(500).body("{}");
        })
        .await;
    let mock_ag = upstream_ag
        .mock_async(|when, then| {
            when.method(POST)
                .path("/v1/messages")
                .body_contains("mur_retrieve");
            then.status(200).body("{}");
        })
        .await;
    let addr_ag = spawn_proxy(upstream_ag.base_url(), true).await;
    // A different log than the earlier scenarios, so the memo cannot replay a
    // stub the shared store already holds.
    let mut body_ag = fat_anthropic_body();
    body_ag["messages"][0]["content"][0]["content"] =
        serde_json::Value::String(fat_log().replace("worker", "agent-worker"));
    let resp_ag = reqwest::Client::new()
        .post(format!("http://{addr_ag}/v1/messages"))
        .header(agent_header, "coder")
        .json(&body_ag)
        .send()
        .await
        .unwrap();
    assert_eq!(resp_ag.status(), 200);
    mock_ag.assert_async().await;
    assert_eq!(
        leaked.hits_async().await,
        0,
        "x-mur-agent forwarded upstream"
    );
    assert!(
        has_entries(&agent_store),
        "offload did not land in {}",
        agent_store.display()
    );

    // ── x-mur-agent naming no existing agent: shared store, no home conjured ──
    let resp_ghost = reqwest::Client::new()
        .post(format!("http://{addr_ag}/v1/messages"))
        .header(agent_header, "ghost")
        .json(&body_a)
        .send()
        .await
        .unwrap();
    assert_eq!(resp_ghost.status(), 200);
    assert!(!mur_home.path().join("agents/ghost").exists());
    assert!(!mur_home.path().join("compress-agents/ghost").exists());

    // ── x-mur-retrievable: 0 (#2951): full tool output, header stays local ──
    let retr_header = mur_compress::store_path::RETRIEVABLE_HEADER;
    // Fresh content again, so a hit can only come from forwarding in full.
    let mut body_nr = fat_anthropic_body();
    body_nr["messages"][0]["content"][0]["content"] =
        serde_json::Value::String(fat_log().replace("worker", "noretr-worker"));
    let upstream_nr = MockServer::start_async().await;
    let leaked_nr = upstream_nr
        .mock_async(|when, then| {
            when.method(POST)
                .path("/v1/messages")
                .header_exists(retr_header);
            then.status(500).body("{}");
        })
        .await;
    let mock_nr = upstream_nr
        .mock_async(|when, then| {
            // Reject a leak here too: otherwise a leaked header with a full
            // body matches both mocks and the outcome hinges on which one
            // httpmock picks. (httpmock 0.7 has no `header_missing`.)
            when.method(POST)
                .path("/v1/messages")
                .matches(|req| {
                    !req.headers.iter().flatten().any(|(k, _)| {
                        k.eq_ignore_ascii_case(mur_compress::store_path::RETRIEVABLE_HEADER)
                    })
                })
                .json_body(body_nr.clone());
            then.status(200).body("{}");
        })
        .await;
    let addr_nr = spawn_proxy(upstream_nr.base_url(), true).await;
    let resp_nr = reqwest::Client::new()
        .post(format!("http://{addr_nr}/v1/messages"))
        .header(retr_header, mur_compress::store_path::RETRIEVABLE_NO)
        .json(&body_nr)
        .send()
        .await
        .unwrap();
    // Leak first: a leaked header also fails the status check below, and
    // that message would blame the body.
    assert_eq!(
        leaked_nr.hits_async().await,
        0,
        "x-mur-retrievable forwarded upstream"
    );
    assert_eq!(
        resp_nr.status(),
        200,
        "tool output was not forwarded in full"
    );
    mock_nr.assert_async().await;

    // ── x-mur-retrievable not valid UTF-8: unreadable means compress ──
    let mut body_bad = fat_anthropic_body();
    body_bad["messages"][0]["content"][0]["content"] =
        serde_json::Value::String(fat_log().replace("worker", "badhdr-worker"));
    let upstream_bad = MockServer::start_async().await;
    let mock_bad = upstream_bad
        .mock_async(|when, then| {
            when.method(POST)
                .path("/v1/messages")
                .body_contains("mur_retrieve");
            then.status(200).body("{}");
        })
        .await;
    let addr_bad = spawn_proxy(upstream_bad.base_url(), true).await;
    let resp_bad = reqwest::Client::new()
        .post(format!("http://{addr_bad}/v1/messages"))
        .header(
            retr_header,
            reqwest::header::HeaderValue::from_bytes(&[0xff, b'0']).unwrap(),
        )
        .json(&body_bad)
        .send()
        .await
        .unwrap();
    assert_eq!(resp_bad.status(), 200, "unreadable header did not compress");
    mock_bad.assert_async().await;
}

/// True when `dir` holds at least one stored entry (anything but `stats.json`).
fn has_entries(dir: &std::path::Path) -> bool {
    std::fs::read_dir(dir).is_ok_and(|rd| {
        rd.filter_map(Result::ok)
            .any(|e| e.file_name() != "stats.json")
    })
}
