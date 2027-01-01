//! The translated Codex path: what actually reaches the upstream, and what
//! comes back to the client.

use httpmock::prelude::*;
use mur_model_gateway::{AppState, TokenSource, build_router};
use serde_json::{Value, json};
use std::sync::Arc;

/// Start a gateway whose Codex upstream is `upstream`. Mirrors `spawn_proxy`
/// in tests/passthrough.rs. `compress` toggles the wire-level rewriter that
/// Task 10 exercises.
async fn spawn_gateway(upstream: &str, compress: bool) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let mut state = AppState::new(upstream, upstream, upstream, TokenSource::Disabled)
        .unwrap()
        .with_upstream_codex(upstream)
        .with_token_source_codex(TokenSource::Static(Arc::new("codex-tok".to_string())));
    state.compress = compress;
    let app = build_router(state);
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    addr.to_string()
}

/// Start a gateway whose Codex route runs in API-key mode: the credential
/// comes from a temp `auth.json` whose `auth_mode` is "apikey", and the
/// API-key upstream is pointed at the mock (the production default is the
/// hard-coded api.openai.com — see the plan's deviation note). Returns the
/// address and the TempDir; the TempDir must stay alive for the test body,
/// because the gateway re-reads auth.json on every request.
async fn spawn_apikey_gateway(upstream: &str, auth_json: &str) -> (String, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("auth.json"), auth_json).unwrap();
    let path = dir.path().join("auth.json");

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let mut state = AppState::new(upstream, upstream, upstream, TokenSource::Disabled)
        .unwrap()
        .with_upstream_codex_apikey(upstream)
        .with_token_source_codex(TokenSource::Codex(path));
    state.compress = false;
    let app = build_router(state);
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (addr.to_string(), dir)
}

async fn post(gw: &str, path: &str, body: Value) -> reqwest::Response {
    reqwest::Client::new()
        .post(format!("http://{gw}{path}"))
        .header("content-type", "application/json")
        .json(&body)
        .send()
        .await
        .expect("gateway request")
}

/// httpmock's `matches` takes a plain fn pointer (`MockMatcherFunction`),
/// not a closure — hence the free function.
fn is_translated_responses_body(req: &HttpMockRequest) -> bool {
    let Some(body) = req.body.as_ref() else {
        return false;
    };
    let Ok(v) = serde_json::from_slice::<Value>(body) else {
        return false;
    };
    // `stream` is always true: the upstream has no non-streaming mode.
    v.get("input").is_some()
        && v.get("messages").is_none()
        && v["store"] == json!(false)
        && v["stream"] == json!(true)
}

/// True only if the body is still in Chat Completions shape.
fn is_untranslated_chat_body(req: &HttpMockRequest) -> bool {
    let Some(body) = req.body.as_ref() else {
        return false;
    };
    let Ok(v) = serde_json::from_slice::<Value>(body) else {
        return false;
    };
    v.get("messages").is_some() && v.get("input").is_none()
}

/// True only if the request carries none of the ChatGPT client headers the
/// OAuth `apply_codex_headers` hook would set. API-key mode sends the key
/// and nothing else.
///
/// httpmock 0.7 exposes headers as `Option<Vec<(String, String)>>` — a list,
/// not a map — so this scans it. Absent headers (`None`) trivially satisfy
/// the absence check.
fn has_no_chatgpt_account_id(req: &HttpMockRequest) -> bool {
    req.headers.as_ref().is_none_or(|hs| {
        !hs.iter()
            .any(|(k, _)| k.eq_ignore_ascii_case("chatgpt-account-id"))
    })
}

/// The upstream body must be translated AND smaller than the fat input.
/// If compression ever ran after translation the rewriter would see a
/// Responses body it does not understand and silently do nothing.
fn is_translated_and_compressed(req: &HttpMockRequest) -> bool {
    let Some(body) = req.body.as_ref() else {
        return false;
    };
    let Ok(v) = serde_json::from_slice::<Value>(body) else {
        return false;
    };
    v.get("input").is_some() && body.len() < 50_000
}

/// A minimal reply in the shape the real backend sends: SSE, with the output
/// items on `response.output_item.done` and an EMPTY `output` on
/// `response.completed`.
const SSE_REPLY: &str = concat!(
    "event: response.created\n",
    r#"data: {"type":"response.created","response":{"id":"resp_1","created_at":1,"model":"gpt-5.4","status":"in_progress"}}"#,
    "\n\n",
    "event: response.output_text.delta\n",
    r#"data: {"type":"response.output_text.delta","delta":"hi back"}"#,
    "\n\n",
    "event: response.output_item.done\n",
    r#"data: {"type":"response.output_item.done","item":{"type":"message","content":[{"type":"output_text","text":"hi back"}]}}"#,
    "\n\n",
    "event: response.completed\n",
    r#"data: {"type":"response.completed","response":{"id":"resp_1","created_at":1,"model":"gpt-5.4","status":"completed","incomplete_details":null,"output":[],"usage":{"input_tokens":3,"output_tokens":2,"total_tokens":5}}}"#,
    "\n\n",
);

const APICKEY_AUTH: &str = r#"{"auth_mode":"apikey","OPENAI_API_KEY":"sk-test-key","tokens":null}"#;

#[tokio::test]
async fn translates_request_and_aggregates_the_sse_reply() {
    let upstream = MockServer::start_async().await;
    let m = upstream
        .mock_async(|when, then| {
            // The mock matches ONLY a translated body, so a hit proves
            // translation happened.
            when.method(POST)
                .path("/responses")
                .matches(is_translated_responses_body);
            then.status(200)
                .header("content-type", "text/event-stream")
                .body(SSE_REPLY);
        })
        .await;

    let gw = spawn_gateway(&upstream.base_url(), false).await;
    // stream is absent, so the client wants a single JSON reply — even
    // though the upstream can only answer with SSE.
    let resp = post(
        &gw,
        "/codex/v1/chat/completions",
        json!({"model": "gpt-5.4", "messages": [{"role": "user", "content": "hi"}]}),
    )
    .await;

    assert_eq!(resp.status(), 200);
    assert_eq!(
        resp.headers()["content-type"],
        "application/json",
        "the upstream's text/event-stream must not leak to the client"
    );
    let out: Value = resp.json().await.unwrap();
    assert_eq!(out["object"], json!("chat.completion"));
    assert_eq!(out["model"], json!("gpt-5.4"));
    assert_eq!(out["choices"][0]["message"]["content"], json!("hi back"));
    assert_eq!(out["choices"][0]["finish_reason"], json!("stop"));
    assert_eq!(out["usage"]["prompt_tokens"], json!(3));
    m.assert_async().await;
}

#[tokio::test]
async fn client_stream_false_still_asks_the_upstream_to_stream() {
    let upstream = MockServer::start_async().await;
    let m = upstream
        .mock_async(|when, then| {
            when.method(POST)
                .path("/responses")
                .matches(is_translated_responses_body);
            then.status(200)
                .header("content-type", "text/event-stream")
                .body(SSE_REPLY);
        })
        .await;

    let gw = spawn_gateway(&upstream.base_url(), false).await;
    let resp = post(
        &gw,
        "/codex/v1/chat/completions",
        json!({"model": "gpt-5.4", "stream": false,
               "messages": [{"role": "user", "content": "hi"}]}),
    )
    .await;

    assert_eq!(resp.status(), 200);
    let out: Value = resp.json().await.unwrap();
    assert_eq!(out["object"], json!("chat.completion"));
    m.assert_async().await;
}

#[tokio::test]
async fn rejected_parameter_is_a_400_before_any_upstream_call() {
    let upstream = MockServer::start_async().await;
    let m = upstream
        .mock_async(|when, then| {
            when.method(POST).path("/responses");
            then.status(200).body("{}");
        })
        .await;

    let gw = spawn_gateway(&upstream.base_url(), false).await;
    let resp = post(
        &gw,
        "/codex/v1/chat/completions",
        json!({"model": "m", "messages": [], "seed": 42}),
    )
    .await;

    assert_eq!(resp.status(), 400);
    let body: Value = resp.json().await.unwrap();
    assert!(body["error"]["message"].as_str().unwrap().contains("seed"));
    m.assert_hits_async(0).await;
}

#[tokio::test]
async fn plain_openai_path_is_still_untranslated() {
    let upstream = MockServer::start_async().await;
    let m = upstream
        .mock_async(|when, then| {
            when.method(POST)
                .path("/v1/chat/completions")
                .matches(is_untranslated_chat_body);
            then.status(200)
                .header("content-type", "application/json")
                .body(r#"{"ok":true}"#);
        })
        .await;

    let gw = spawn_gateway(&upstream.base_url(), false).await;
    let resp = post(
        &gw,
        "/v1/chat/completions",
        json!({"model": "gpt-4o", "messages": [{"role": "user", "content": "hi"}]}),
    )
    .await;

    assert_eq!(resp.status(), 200);
    m.assert_async().await;
}

/// Collect the `data:` payloads of an SSE response, in order.
async fn post_sse(gw: &str, path: &str, body: Value) -> Vec<String> {
    let resp = reqwest::Client::new()
        .post(format!("http://{gw}{path}"))
        .header("content-type", "application/json")
        .header("accept", "text/event-stream")
        .json(&body)
        .send()
        .await
        .expect("gateway request");
    assert_eq!(resp.status(), 200);
    let text = resp.text().await.unwrap();
    text.lines()
        .filter_map(|l| l.strip_prefix("data:"))
        .map(|d| d.trim().to_string())
        .collect()
}

fn fixture_sse(name: &str) -> String {
    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/codex/");
    std::fs::read_to_string(format!("{path}{name}")).expect("run Task 1 first")
}

#[tokio::test]
async fn translates_a_streaming_response() {
    let upstream = MockServer::start_async().await;
    let _m = upstream
        .mock_async(|when, then| {
            when.method(POST).path("/responses");
            then.status(200)
                .header("content-type", "text/event-stream")
                .body(fixture_sse("streaming.sse"));
        })
        .await;

    let gw = spawn_gateway(&upstream.base_url(), false).await;
    let frames = post_sse(
        &gw,
        "/codex/v1/chat/completions",
        json!({
            "model": "gpt-5-codex",
            "messages": [{"role": "user", "content": "count"}],
            "stream": true
        }),
    )
    .await;

    assert!(!frames.is_empty());
    let first: Value = serde_json::from_str(&frames[0]).unwrap();
    assert_eq!(first["object"], json!("chat.completion.chunk"));
    assert_eq!(first["choices"][0]["delta"]["role"], json!("assistant"));

    let text: String = frames
        .iter()
        .filter_map(|f| serde_json::from_str::<Value>(f).ok())
        .filter_map(|c| {
            c["choices"][0]["delta"]["content"]
                .as_str()
                .map(str::to_string)
        })
        .collect();
    assert!(!text.is_empty(), "content must survive translation");

    assert_eq!(frames.last().unwrap(), "[DONE]");
}

/// A CRLF stream must translate identically: git checks the fixtures out with
/// CRLF on Windows, and CR is legal in SSE.
#[tokio::test]
async fn translates_a_crlf_streaming_response() {
    let upstream = MockServer::start_async().await;
    let _m = upstream
        .mock_async(|when, then| {
            when.method(POST).path("/responses");
            then.status(200)
                .header("content-type", "text/event-stream")
                .body(fixture_sse("streaming.sse").replace('\n', "\r\n"));
        })
        .await;

    let gw = spawn_gateway(&upstream.base_url(), false).await;
    let frames = post_sse(
        &gw,
        "/codex/v1/chat/completions",
        json!({
            "model": "gpt-5-codex",
            "messages": [{"role": "user", "content": "count"}],
            "stream": true
        }),
    )
    .await;

    let first: Value = serde_json::from_str(&frames[0]).unwrap();
    assert_eq!(first["choices"][0]["delta"]["role"], json!("assistant"));
    let text: String = frames
        .iter()
        .filter(|f| *f != "[DONE]")
        .filter_map(|f| serde_json::from_str::<Value>(f).ok())
        .filter_map(|c| {
            c["choices"][0]["delta"]["content"]
                .as_str()
                .map(str::to_string)
        })
        .collect();
    assert!(!text.is_empty(), "CRLF stream produced no content");
}

#[tokio::test]
async fn streams_tool_calls() {
    let upstream = MockServer::start_async().await;
    let _m = upstream
        .mock_async(|when, then| {
            when.method(POST).path("/responses");
            then.status(200)
                .header("content-type", "text/event-stream")
                .body(fixture_sse("toolcall-streaming.sse"));
        })
        .await;

    let gw = spawn_gateway(&upstream.base_url(), false).await;
    let frames = post_sse(
        &gw,
        "/codex/v1/chat/completions",
        json!({"model": "m", "messages": [], "stream": true}),
    )
    .await;

    let args: String = frames
        .iter()
        .filter_map(|f| serde_json::from_str::<Value>(f).ok())
        .filter_map(|c| {
            c["choices"][0]["delta"]["tool_calls"][0]["function"]["arguments"]
                .as_str()
                .map(str::to_string)
        })
        .collect();
    serde_json::from_str::<Value>(&args).expect("arguments must reassemble into JSON");
}

/// Log-shaped text large enough that mur-compress reliably fires. A pure run
/// of repeated characters (`"x".repeat(50_000)`) is deliberately NOT used:
/// mur-compress's payoff logic refuses to compress degenerate input
/// (`tokens_saved == 0`), so the body would never shrink below the matcher's
/// 50_000-byte bar and the ordering claim would be untestable.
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

#[tokio::test]
async fn compression_runs_before_translation_on_the_codex_path() {
    // Point the wire rewriter at a fresh store so the test does not depend on
    // the developer's ~/.mur config (same isolation as compress_e2e).
    let mur_home = tempfile::tempdir().unwrap();
    unsafe { std::env::set_var("MUR_HOME", mur_home.path()) };
    let fat = fat_log();
    let upstream = MockServer::start_async().await;
    let m = upstream
        .mock_async(|when, then| {
            when.method(POST)
                .path("/responses")
                .matches(is_translated_and_compressed);
            // The upstream is streaming-only, and the client asked for a plain
            // reply — the gateway aggregates (Task 8).
            then.status(200)
                .header("content-type", "text/event-stream")
                .body(SSE_REPLY);
        })
        .await;

    let gw = spawn_gateway(&upstream.base_url(), true).await;
    let resp = post(
        &gw,
        "/codex/v1/chat/completions",
        json!({
            "model": "m",
            "messages": [
                {"role": "assistant", "tool_calls": [
                    {"id": "c1", "function": {"name": "f", "arguments": "{}"}}
                ]},
                {"role": "tool", "tool_call_id": "c1", "content": fat}
            ]
        }),
    )
    .await;

    assert_eq!(resp.status(), 200);
    m.assert_async().await;
}

#[tokio::test]
async fn apikey_mode_keeps_v1_and_sends_bearer_key() {
    let upstream = MockServer::start_async().await;
    let m = upstream
        .mock_async(|when, then| {
            when.method(POST)
                .path("/v1/responses")
                .header("authorization", "Bearer sk-test-key")
                .matches(has_no_chatgpt_account_id);
            then.status(200)
                .header("content-type", "application/json")
                .body(r#"{"ok":true}"#);
        })
        .await;

    let (gw, _dir) = spawn_apikey_gateway(&upstream.base_url(), APICKEY_AUTH).await;
    let resp = post(&gw, "/v1/responses", json!({"model": "m", "input": "hi"})).await;

    assert_eq!(resp.status(), 200);
    // The mock matches ONLY `/v1/responses` carrying `Bearer sk-test-key`
    // and no `chatgpt-account-id` header. OAuth mode would hit `/responses`,
    // never this key, and would attach the account-id header — so a hit
    // proves all three API-key facts at once.
    m.assert_async().await;
}

#[tokio::test]
async fn apikey_401_is_returned_unchanged_with_no_retry() {
    let upstream = MockServer::start_async().await;
    let m = upstream
        .mock_async(|when, then| {
            when.method(POST).path("/v1/responses");
            then.status(401).body(r#"{"error":"invalid api key"}"#);
        })
        .await;

    let (gw, _dir) = spawn_apikey_gateway(&upstream.base_url(), APICKEY_AUTH).await;
    let resp = post(&gw, "/v1/responses", json!({"model": "m", "input": "hi"})).await;

    assert_eq!(resp.status(), 401);
    // Exactly one upstream hit: API-key mode has no refresh token to redeem,
    // so a 401 must not trigger the OAuth refresh-and-retry path.
    m.assert_hits_async(1).await;
}

#[tokio::test]
async fn apikey_mode_translates_chat_completions_to_v1_responses() {
    let upstream = MockServer::start_async().await;
    let m = upstream
        .mock_async(|when, then| {
            when.method(POST)
                .path("/v1/responses")
                .matches(is_translated_responses_body);
            then.status(200)
                .header("content-type", "text/event-stream")
                .body(SSE_REPLY);
        })
        .await;

    let (gw, _dir) = spawn_apikey_gateway(&upstream.base_url(), APICKEY_AUTH).await;
    // stream is absent, so the client wants a single JSON reply — the gateway
    // translates, asks the upstream to stream, and aggregates.
    let resp = post(
        &gw,
        "/codex/v1/chat/completions",
        json!({"model": "gpt-5.4", "messages": [{"role": "user", "content": "hi"}]}),
    )
    .await;

    assert_eq!(resp.status(), 200);
    assert_eq!(
        resp.headers()["content-type"],
        "application/json",
        "the upstream's text/event-stream must not leak to the client"
    );
    let out: Value = resp.json().await.unwrap();
    assert_eq!(out["object"], json!("chat.completion"));
    assert_eq!(out["choices"][0]["message"]["content"], json!("hi back"));
    // The upstream saw a translated Responses body at /v1/responses — the
    // OAuth translate route targets /responses instead, so this proves the
    // mode-aware path.
    m.assert_async().await;
}

/// One SSE frame, as bytes.
fn ev(v: Value) -> Vec<u8> {
    format!("event: {}\ndata: {v}\n\n", v["type"].as_str().unwrap()).into_bytes()
}

fn completed() -> Vec<u8> {
    ev(json!({"type": "response.completed", "response": {"status": "completed"}}))
}

/// An upstream that answers with `status` and writes each chunk separately,
/// so the gateway sees the chunk boundaries the test chose.
async fn chunked_upstream(status: u16, chunks: Vec<Vec<u8>>) -> String {
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    let app = axum::Router::new().fallback(move || {
        let chunks = chunks.clone();
        async move {
            let body = futures_util::stream::unfold(chunks.into_iter(), |mut it| async move {
                let c = it.next()?;
                tokio::time::sleep(std::time::Duration::from_millis(120)).await;
                Some((Ok::<_, std::io::Error>(axum::body::Bytes::from(c)), it))
            });
            axum::http::Response::builder()
                .status(status)
                .header("content-type", "text/event-stream")
                .header("retry-after", "7")
                .body(axum::body::Body::from_stream(body))
                .unwrap()
        }
    });
    tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
    format!("http://{addr}")
}

fn chat(stream: bool) -> Value {
    json!({"model": "m", "stream": stream, "messages": [{"role": "user", "content": "hi"}]})
}

fn parsed(frames: &[String]) -> Vec<Value> {
    frames
        .iter()
        .filter_map(|f| serde_json::from_str(f).ok())
        .collect()
}

fn finish_reasons(frames: &[String]) -> Vec<String> {
    parsed(frames)
        .iter()
        .filter_map(|c| {
            c["choices"][0]["finish_reason"]
                .as_str()
                .map(str::to_string)
        })
        .collect()
}

/// A multi-byte character cut by a chunk boundary used to arrive as U+FFFD.
#[tokio::test]
async fn a_character_split_across_chunks_survives_streaming() {
    let frame = ev(json!({"type": "response.output_text.delta", "delta": "中文測試"}));
    let cut = frame.windows(3).position(|w| w == "文".as_bytes()).unwrap() + 1;
    let up = chunked_upstream(
        200,
        vec![frame[..cut].to_vec(), frame[cut..].to_vec(), completed()],
    )
    .await;
    let gw = spawn_gateway(&up, false).await;
    let frames = post_sse(&gw, "/codex/v1/chat/completions", chat(true)).await;
    let text: String = parsed(&frames)
        .iter()
        .filter_map(|c| {
            c["choices"][0]["delta"]["content"]
                .as_str()
                .map(str::to_string)
        })
        .collect();
    assert_eq!(text, "中文測試");
    assert_eq!(finish_reasons(&frames), ["stop"]);
}

/// A stream that ends with no terminal event was cut short. Saying `stop`
/// told the agent the reply was complete.
#[tokio::test]
async fn a_stream_cut_short_is_an_error_not_a_stop() {
    let delta = ev(json!({"type": "response.output_text.delta", "delta": "half"}));
    let up = chunked_upstream(200, vec![delta]).await;
    let gw = spawn_gateway(&up, false).await;
    let frames = post_sse(&gw, "/codex/v1/chat/completions", chat(true)).await;
    assert!(finish_reasons(&frames).is_empty(), "{frames:?}");
    assert!(
        parsed(&frames)
            .iter()
            .any(|c| c["error"]["message"].is_string()),
        "{frames:?}"
    );
    assert_eq!(frames.last().unwrap(), "[DONE]");

    // Not streaming: the same cut used to be a 200 with empty content.
    let resp = post(&gw, "/codex/v1/chat/completions", chat(false)).await;
    assert_eq!(resp.status(), 502);
    let body: Value = resp.json().await.unwrap();
    assert!(
        body["error"]["message"]
            .as_str()
            .unwrap()
            .contains("ended before"),
        "{body}"
    );
}

#[tokio::test]
async fn a_truncated_stream_reports_length() {
    let up = chunked_upstream(
        200,
        vec![
            ev(json!({"type": "response.output_text.delta", "delta": "half"})),
            ev(
                json!({"type": "response.incomplete", "response": {"status": "incomplete",
                "incomplete_details": {"reason": "max_output_tokens"}}}),
            ),
        ],
    )
    .await;
    let gw = spawn_gateway(&up, false).await;
    let frames = post_sse(&gw, "/codex/v1/chat/completions", chat(true)).await;
    assert_eq!(finish_reasons(&frames), ["length"]);
}

/// A streaming request that the upstream refuses used to come back as an
/// empty 429 stream: the reason (and `retry-after`) never reached the client.
#[tokio::test]
async fn an_upstream_error_keeps_its_message_when_streaming() {
    let body = br#"{"error":{"message":"usage limit reached"}}"#.to_vec();
    let up = chunked_upstream(429, vec![body]).await;
    let gw = spawn_gateway(&up, false).await;
    for stream in [true, false] {
        let resp = post(&gw, "/codex/v1/chat/completions", chat(stream)).await;
        assert_eq!(resp.status(), 429);
        assert_eq!(resp.headers()["retry-after"], "7");
        assert_eq!(resp.headers()["content-type"], "application/json");
        let body: Value = resp.json().await.unwrap();
        assert_eq!(
            body["error"]["message"],
            json!("usage limit reached"),
            "stream={stream}"
        );
    }
}

fn usage_chunks(frames: &[String]) -> Vec<Value> {
    parsed(frames)
        .into_iter()
        .filter(|c| c["usage"].is_object())
        .collect()
}

fn terminal_with_usage(kind: &str, status: &str) -> Vec<u8> {
    ev(json!({"type": kind, "response": {"status": status,
        "usage": {"input_tokens": 1500, "input_tokens_details": {"cached_tokens": 1024},
            "output_tokens": 20, "output_tokens_details": {"reasoning_tokens": 8},
            "total_tokens": 1520}}}))
}

fn expected_usage() -> Value {
    json!({"prompt_tokens": 1500, "completion_tokens": 20, "total_tokens": 1520,
        "prompt_tokens_details": {"cached_tokens": 1024},
        "completion_tokens_details": {"reasoning_tokens": 8}})
}

/// The stream used to end without any usage, so clients recorded 0 tokens.
#[tokio::test]
async fn a_stream_reports_usage_when_the_client_asks() {
    for (kind, status, reason) in [
        ("response.completed", "completed", "stop"),
        ("response.incomplete", "incomplete", "length"),
    ] {
        let up = chunked_upstream(200, vec![terminal_with_usage(kind, status)]).await;
        let gw = spawn_gateway(&up, false).await;
        let mut body = chat(true);
        body["stream_options"] = json!({"include_usage": true});
        let frames = post_sse(&gw, "/codex/v1/chat/completions", body).await;

        assert_eq!(finish_reasons(&frames), [reason]);
        let usage = usage_chunks(&frames);
        assert_eq!(usage.len(), 1, "{frames:?}");
        assert_eq!(usage[0]["usage"], expected_usage());
        assert_eq!(usage[0]["choices"], json!([]));
        // Order on the wire: finish_reason, usage, [DONE].
        assert!(frames[frames.len() - 2].contains("prompt_tokens"));
        assert_eq!(frames.last().unwrap(), "[DONE]");
    }
}

/// A chunk with empty `choices` breaks clients that index `choices[0]`, so
/// it is only sent to those that opted in.
#[tokio::test]
async fn a_stream_sends_no_usage_chunk_unasked() {
    let up = chunked_upstream(
        200,
        vec![terminal_with_usage("response.completed", "completed")],
    )
    .await;
    let gw = spawn_gateway(&up, false).await;
    let frames = post_sse(&gw, "/codex/v1/chat/completions", chat(true)).await;
    assert_eq!(finish_reasons(&frames), ["stop"]);
    assert!(usage_chunks(&frames).is_empty(), "{frames:?}");
}

/// No usage from the upstream means unknown, which must not become 0.
#[tokio::test]
async fn a_stream_does_not_invent_usage() {
    let up = chunked_upstream(200, vec![completed()]).await;
    let gw = spawn_gateway(&up, false).await;
    let mut body = chat(true);
    body["stream_options"] = json!({"include_usage": true});
    let frames = post_sse(&gw, "/codex/v1/chat/completions", body).await;
    assert_eq!(finish_reasons(&frames), ["stop"]);
    assert!(usage_chunks(&frames).is_empty(), "{frames:?}");
}

#[tokio::test]
async fn a_non_streaming_reply_reports_cached_tokens() {
    let up = chunked_upstream(
        200,
        vec![terminal_with_usage("response.completed", "completed")],
    )
    .await;
    let gw = spawn_gateway(&up, false).await;
    let resp = post(&gw, "/codex/v1/chat/completions", chat(false)).await;
    assert_eq!(resp.status(), 200);
    let body: Value = resp.json().await.unwrap();
    assert_eq!(body["usage"], expected_usage());
}

/// `response.failed` with a 200 status used to become a 200 with empty content.
#[tokio::test]
async fn a_failed_response_is_not_an_empty_success() {
    let failed = ev(json!({"type": "response.failed",
        "response": {"status": "failed", "error": {"message": "boom"}}}));
    let up = chunked_upstream(200, vec![failed]).await;
    let gw = spawn_gateway(&up, false).await;
    let resp = post(&gw, "/codex/v1/chat/completions", chat(false)).await;
    assert_eq!(resp.status(), 502);
    let body: Value = resp.json().await.unwrap();
    assert_eq!(body["error"]["message"], json!("boom"));
    assert_eq!(body["error"]["type"], json!("upstream_error"));
}
