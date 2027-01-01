//! mur-model-gateway — multi-provider LLM API reverse proxy (Anthropic, OpenAI, Gemini, Codex).
//!
//! Path-based routing: `/v1/messages*` → Anthropic, `/v1/chat/completions*` → OpenAI,
//! `/v1beta/*` → Gemini, `/v1/responses*` → Codex (ChatGPT backend). A path that names
//! no provider follows the request's credential ([`detect_provider_for`]). A disguise
//! layer applies to Anthropic traffic only: when the inbound request carries no auth,
//! the proxy resolves an OAuth token from the configured [`TokenSource`], adds
//! `Authorization: Bearer …`, the claude-code-* `anthropic-beta` header, and prepends a
//! billing-header text block to the request's `system` field. The Codex route attaches
//! credentials under its own, simpler rule instead — see [`codex`] — and is
//! deliberately excluded from wire compression. Wire-level CCR compression (opt-in via
//! `MUR_MODEL_GATEWAY_COMPRESS=1`) applies to tool_result blocks for the other three
//! providers.

mod anthropic_retry;
pub mod cache_trace;
pub mod cc_version;
pub mod codex;
pub mod compress;
pub mod disguise;
pub mod host_guard;
pub mod install;
pub mod keychain;
pub mod oauth_keepalive;
pub mod translate;

use anyhow::Context;
use axum::{
    Router,
    body::Body,
    extract::{Request, State},
    http::{HeaderMap, HeaderName, Response, StatusCode, Uri, header},
    response::IntoResponse,
    routing::any,
};
use std::pin::Pin;
use std::sync::Arc;
use std::task::Poll;
use std::time::Duration;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

pub const DEFAULT_BIND: &str = "127.0.0.1:8088";

/// How long `forward()` waits for a provider permit before answering with a
/// local 429 (spec §2). Matches mur-core's retry `max_delay`; anything longer
/// and the fleet step has already timed out somewhere else.
pub const DEFAULT_QUEUE_TIMEOUT: Duration = Duration::from_secs(30);

/// `retry-after` value on the local 429. Fixed, not measured: a permit
/// usually frees within seconds and mur's full-jitter backoff spreads the
/// retries on its own (spec §2).
const CONCURRENCY_RETRY_AFTER_SECS: u64 = 5;
pub const DEFAULT_UPSTREAM_ANTHROPIC: &str = "https://api.anthropic.com";
pub const DEFAULT_UPSTREAM_OPENAI: &str = "https://api.openai.com";
pub const DEFAULT_UPSTREAM_GEMINI: &str = "https://generativelanguage.googleapis.com";
pub const DEFAULT_UPSTREAM_CODEX: &str = "https://chatgpt.com/backend-api/codex";
/// API-key mode targets the public Responses API. Deliberately the same
/// value as `DEFAULT_UPSTREAM_OPENAI` but named for its role — Codex in
/// API-key mode is a different credential mode, not the OpenAI route. Not
/// env-configurable (spec: stage 3).
pub const DEFAULT_UPSTREAM_CODEX_APIKEY: &str = "https://api.openai.com";
/// Backward-compatible alias — points to Anthropic.
pub const DEFAULT_UPSTREAM: &str = DEFAULT_UPSTREAM_ANTHROPIC;
/// Silence bound on the upstream connection: no bytes for this long and the
/// request fails. Deliberately NOT a total-request timeout — reqwest's
/// `.timeout()` runs until the body finishes, so a long non-streaming Opus
/// answer (25k+ output tokens, several minutes of writing) was cut off at
/// 600s with nothing wrong. A read timeout resets on every read, so a stream
/// that keeps producing never trips it.
pub const UPSTREAM_TIMEOUT: Duration = Duration::from_secs(600);
/// Bound on establishing the TCP+TLS connection to the upstream.
pub const UPSTREAM_CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
/// Cap on the request body the gateway buffers before disguising,
/// compressing, or translating it. Sized off the upstream's own ceiling —
/// the Messages API takes 32 MB — so the gateway is never the component
/// that rejects a request the upstream would have accepted. At 10 MiB it
/// was: a conversation carrying a few screenshots sailed past that, and
/// the refusal surfaced as a 502 the client retried ten times in vain.
pub const MAX_BODY_BYTES: usize = 32 * 1024 * 1024; // 32 MiB

/// Which LLM API provider a request targets, derived from its path.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[non_exhaustive]
pub enum Provider {
    Anthropic,
    OpenAI,
    Gemini,
    Codex,
}

impl Provider {
    /// Lower-case wire name, used in the local 429 body and logs.
    pub fn name(self) -> &'static str {
        match self {
            Provider::Anthropic => "anthropic",
            Provider::OpenAI => "openai",
            Provider::Gemini => "gemini",
            Provider::Codex => "codex",
        }
    }
}

/// One semaphore per provider, each sized to the same cap. Per-provider
/// (not one shared semaphore) so a burst against Anthropic can't starve a
/// concurrent Codex call of its own headroom — the whole point of the cap
/// is per-provider fairness, not a single global gate.
struct ProviderSemaphores {
    cap: usize,
    anthropic: Arc<Semaphore>,
    openai: Arc<Semaphore>,
    gemini: Arc<Semaphore>,
    codex: Arc<Semaphore>,
}

impl ProviderSemaphores {
    fn new(max_concurrency: usize) -> Self {
        Self {
            cap: max_concurrency,
            anthropic: Arc::new(Semaphore::new(max_concurrency)),
            openai: Arc::new(Semaphore::new(max_concurrency)),
            gemini: Arc::new(Semaphore::new(max_concurrency)),
            codex: Arc::new(Semaphore::new(max_concurrency)),
        }
    }

    /// Cloned `Arc`, not a borrow: permits are acquired owned so they can be
    /// moved into a response stream and outlive `forward()`.
    fn for_provider(&self, provider: Provider) -> Arc<Semaphore> {
        match provider {
            Provider::Anthropic => Arc::clone(&self.anthropic),
            Provider::OpenAI => Arc::clone(&self.openai),
            Provider::Gemini => Arc::clone(&self.gemini),
            Provider::Codex => Arc::clone(&self.codex),
        }
    }
}

/// `path` is `base` itself or something under it (`base/…`, `base?…`).
fn under(path: &str, base: &str) -> bool {
    path.strip_prefix(base)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with('/') || rest.starts_with('?'))
}

/// OpenAI endpoints no other provider serves. `/v1/files` and `/v1/models` are
/// absent on purpose: Anthropic serves both too, so the credential decides.
const OPENAI_ONLY: &[&str] = &[
    "/v1/chat/completions",
    "/v1/completions",
    "/v1/embeddings",
    "/v1/images",
    "/v1/audio",
    "/v1/moderations",
    "/v1/batches",
    "/v1/threads",
    "/v1/assistants",
    "/v1/vector_stores",
    "/v1/fine_tuning",
    "/v1/uploads",
    "/v1/realtime",
];

/// The provider a path names on its own, if it names one.
fn provider_by_path(path: &str) -> Option<Provider> {
    if under(path, "/v1/messages") {
        return Some(Provider::Anthropic);
    }
    if OPENAI_ONLY.iter().any(|base| under(path, base)) {
        return Some(Provider::OpenAI);
    }
    // `v1beta` is Gemini's own version segment; uploads live under `/upload`.
    if under(path, "/v1beta") || under(path, "/upload/v1beta") {
        return Some(Provider::Gemini);
    }
    if codex::should_route(path) {
        return Some(Provider::Codex);
    }
    None
}

/// The value of `Authorization: Bearer …`, if there is one.
fn bearer(headers: &HeaderMap) -> Option<&str> {
    let v = headers.get(header::AUTHORIZATION)?.to_str().ok()?;
    v.strip_prefix("Bearer ")
        .or_else(|| v.strip_prefix("bearer "))
        .map(str::trim)
}

fn header_set(headers: &HeaderMap, name: &str) -> bool {
    headers
        .get(name)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|s| !s.trim().is_empty())
}

/// The provider a credential names beyond doubt: `x-goog-api-key` is Gemini's
/// header and `sk-ant-` is Anthropic's key prefix. A plain `sk-` key is not
/// listed: other OpenAI-compatible services issue those too.
fn credential_owner(headers: &HeaderMap) -> Option<Provider> {
    if header_set(headers, "x-goog-api-key") {
        return Some(Provider::Gemini);
    }
    let x_api_key = headers.get("x-api-key").and_then(|v| v.to_str().ok());
    if [x_api_key, bearer(headers)]
        .into_iter()
        .flatten()
        .any(|v| v.trim().starts_with("sk-ant-"))
    {
        return Some(Provider::Anthropic);
    }
    None
}

/// Best guess at who a request is for, used only where the path does not say.
/// Weaker than [`credential_owner`]: it also reads the header names each
/// provider's clients send.
fn credential_hint(headers: &HeaderMap) -> Option<Provider> {
    if let Some(owner) = credential_owner(headers) {
        return Some(owner);
    }
    if header_set(headers, "x-api-key") || header_set(headers, "anthropic-version") {
        return Some(Provider::Anthropic);
    }
    bearer(headers)
        .is_some_and(|b| b.starts_with("sk-"))
        .then_some(Provider::OpenAI)
}

/// Map a request path to its provider, with no credential to go on.
/// See [`detect_provider_for`].
pub fn detect_provider(path: &str) -> Provider {
    detect_provider_for(path, &HeaderMap::new())
}

/// Map a request to its provider. The path decides when it names one; where
/// it does not (`/v1/models`, `/v1/files`, anything unlisted) the credential
/// does, so an OpenAI or Gemini key is not sent to Anthropic by default.
/// With no credential either, `/v1/files` goes to OpenAI and the rest to
/// Anthropic, as before.
pub fn detect_provider_for(path: &str, headers: &HeaderMap) -> Provider {
    if let Some(provider) = provider_by_path(path) {
        return provider;
    }
    if let Some(provider) = credential_hint(headers) {
        return provider;
    }
    if under(path, "/v1/files") {
        return Provider::OpenAI;
    }
    tracing::debug!(path = %path, "unrecognised path, falling back to Anthropic");
    Provider::Anthropic
}

/// True if `path` has a `.` or `..` segment, written plainly or
/// percent-encoded. The gateway joins the path onto an upstream base URL, so
/// such a segment would let a caller leave that base (`/backend-api/codex`)
/// with the stored credential attached. No provider API uses one.
fn has_dot_segment(path: &str) -> bool {
    let raw = path.as_bytes();
    let mut decoded = Vec::with_capacity(raw.len());
    let mut i = 0;
    while i < raw.len() {
        let hex = |b: u8| (b as char).to_digit(16);
        if raw[i] == b'%'
            && i + 2 < raw.len()
            && let (Some(hi), Some(lo)) = (hex(raw[i + 1]), hex(raw[i + 2]))
        {
            decoded.push((hi * 16 + lo) as u8);
            i += 3;
        } else {
            decoded.push(raw[i]);
            i += 1;
        }
    }
    decoded
        .split(|b| *b == b'/' || *b == b'\\')
        .any(|seg| seg == b"." || seg == b"..")
}

/// A 400 made by the gateway itself, in the error shape every provider's
/// clients already parse.
fn gateway_refusal(kind: &str, message: String) -> Response<Body> {
    let body = serde_json::json!({"error": {"type": kind, "message": message}});
    (
        StatusCode::BAD_REQUEST,
        [("content-type", "application/json")],
        body.to_string(),
    )
        .into_response()
}

/// A URL without its query string: Gemini clients may pass the key as `?key=`.
fn without_query(url: &str) -> &str {
    url.split('?').next().unwrap_or(url)
}

/// Send to the upstream. Errors name the URL without its query string, and
/// reqwest's own copy of the URL is dropped for the same reason.
async fn send_upstream(
    req: reqwest::RequestBuilder,
    what: &str,
    target_url: &str,
) -> anyhow::Result<reqwest::Response> {
    req.send()
        .await
        .map_err(reqwest::Error::without_url)
        .with_context(|| format!("{what} {}", without_query(target_url)))
}

/// ChatGPT's Codex backend is rooted at `<base>/responses`, but callers use the
/// OpenAI-style `/v1/responses`. Strip the `/v1` so the two line up. Every other
/// provider concatenates the incoming path unchanged.
pub fn codex_target_path(path_and_query: &str) -> String {
    // A translated Chat Completions request always becomes a Responses call.
    // Its inbound query string describes the chat request, not the Responses
    // one, so it is deliberately dropped — `stream` travels in the body.
    let path_only = path_and_query.split('?').next().unwrap_or(path_and_query);
    if codex::should_translate(path_only) {
        return "/responses".to_string();
    }
    match path_and_query.strip_prefix("/v1") {
        Some(rest) => rest.to_string(),
        None => path_and_query.to_string(),
    }
}

/// Pluggable OAuth token source.
///
/// Production default is [`TokenSource::Keychain`] which reads via the
/// `keyring` crate (macOS Security framework / Linux libsecret / Windows
/// Credential Manager). [`TokenSource::EnvVar`] reads from a process env
/// var for platforms where Claude Code's keychain layout isn't supported.
/// [`TokenSource::Static`] is a test injection point.
///
/// No `#[derive(Debug)]`: `Static` carries a raw token, and a derived impl
/// would put it in any `{:?}`, tracing capture, or panic message. "Test
/// injection point" is a doc comment, not an invariant the type system
/// enforces — nothing stops production code from constructing this variant
/// — so it gets the same hand-written, redacting `Debug` the crate already
/// gives `CodexAuth`/`CodexCredential` (see `src/codex.rs`).
#[derive(Clone)]
pub enum TokenSource {
    /// Read from the OS keychain (Claude Code's `Claude Code-credentials`).
    Keychain,
    /// Read from the named environment variable on every request. `Ok(None)`
    /// if unset.
    EnvVar(String),
    /// Read `claudeAiOauth.accessToken` from a Claude Code credentials JSON
    /// file (Linux/Windows installs write `~/.claude/.credentials.json`
    /// instead of the OS keychain). Re-read on every request.
    CredentialsFile(std::path::PathBuf),
    /// Read `~/.codex/auth.json` and dispatch on `auth_mode`. Re-read on
    /// every request. Yields the OAuth access token in `chatgpt` mode;
    /// yields nothing in `apikey` mode, since this generic resolver feeds
    /// the Anthropic disguise path and an OpenAI API key must never be
    /// offered there.
    Codex(std::path::PathBuf),
    /// Always return this token. Used by integration tests.
    Static(Arc<String>),
    /// Never disguise; act as a pure passthrough proxy.
    Disabled,
}

impl std::fmt::Debug for TokenSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            TokenSource::Keychain => write!(f, "Keychain"),
            TokenSource::EnvVar(name) => f.debug_tuple("EnvVar").field(name).finish(),
            TokenSource::CredentialsFile(path) => {
                f.debug_tuple("CredentialsFile").field(path).finish()
            }
            TokenSource::Codex(path) => f.debug_tuple("Codex").field(path).finish(),
            // The one variant that carries a raw secret.
            TokenSource::Static(_) => f.debug_tuple("Static").field(&"<redacted>").finish(),
            TokenSource::Disabled => write!(f, "Disabled"),
        }
    }
}

impl TokenSource {
    /// Resolve this source's underlying OAuth credential — access token plus
    /// its expiry, when the source can supply one. The single shared
    /// fallback path: `resolve()` below and `anthropic_credential_expiry`
    /// both go through this rather than each re-deriving the
    /// Keychain→credentials-file fallback in its own way.
    ///
    /// Fix round 1, CRITICAL 1: before this method existed, that fallback
    /// was implemented once here (inline in `resolve()`) and independently
    /// reimplemented — Keychain-only, no fallback — at two other call sites.
    /// `TokenSource::Keychain` is the *production default*, so on every
    /// default Linux/Windows install (no OS keychain backend, credential
    /// lives in `~/.claude/.credentials.json`) both of those call sites
    /// silently saw `None` and the delegated-refresh probe never fired — on
    /// exactly the platform pairing the feature exists to fix. Routing every
    /// caller through one method is what stops a fourth instance of the same
    /// bug: there is now nowhere else to reimplement it.
    ///
    /// `Ok(Some)` for `Keychain`/`CredentialsFile` when a credential blob is
    /// found; `Ok(None)` for every other variant — they have no stored
    /// expiry to report (a raw token/key has none).
    pub fn resolve_credential(
        &self,
    ) -> Result<Option<keychain::OauthCredential>, keychain::KeychainError> {
        match self {
            TokenSource::Keychain => keychain_fallback(
                cfg!(target_os = "macos"),
                keychain::read_claude_code_credential(),
                keychain::default_credentials_path(),
            ),
            TokenSource::CredentialsFile(path) => keychain::read_credentials_file_credential(path),
            TokenSource::Codex(_) | TokenSource::EnvVar(_) | TokenSource::Static(_) => Ok(None),
            TokenSource::Disabled => Ok(None),
        }
    }

    /// [`resolve`](Self::resolve) off the async workers. A cache miss can run
    /// `security` (or wait on another caller's refresh behind a
    /// `std::sync::Mutex`); doing that on a tokio worker stalls every stream
    /// scheduled there. A panicked task surfaces as a backend error, which
    /// callers already treat as "pass through".
    pub async fn resolve_async(&self) -> Result<Option<String>, keychain::KeychainError> {
        let this = self.clone();
        tokio::task::spawn_blocking(move || this.resolve())
            .await
            .unwrap_or_else(|e| {
                Err(keychain::KeychainError::Backend(format!(
                    "resolve task failed: {e}"
                )))
            })
    }

    /// [`resolve_credential`](Self::resolve_credential) off the async workers;
    /// see [`resolve_async`](Self::resolve_async).
    pub async fn resolve_credential_async(
        &self,
    ) -> Result<Option<keychain::OauthCredential>, keychain::KeychainError> {
        let this = self.clone();
        tokio::task::spawn_blocking(move || this.resolve_credential())
            .await
            .unwrap_or_else(|e| {
                Err(keychain::KeychainError::Backend(format!(
                    "resolve task failed: {e}"
                )))
            })
    }

    /// `Ok(Some)` → token available, disguise applies.
    /// `Ok(None)` → no token, passthrough.
    /// `Err` → backend error, passthrough with a warning logged by the caller.
    pub fn resolve(&self) -> Result<Option<String>, keychain::KeychainError> {
        match self {
            TokenSource::Keychain | TokenSource::CredentialsFile(_) => {
                Ok(self.resolve_credential()?.map(|c| c.access_token))
            }
            TokenSource::Codex(path) => Ok(codex::read_credential(path).and_then(|c| match c {
                // This generic resolver also feeds the Anthropic disguise
                // path (global `MUR_MODEL_GATEWAY_TOKEN_SOURCE=codex`); an
                // OpenAI API key must never be offered as an Anthropic
                // credential, so ApiKey mode resolves to no token here.
                codex::CodexCredential::OAuth { access_token, .. } => Some(access_token),
                codex::CodexCredential::ApiKey { .. } => None,
            })),
            TokenSource::EnvVar(name) => Ok(std::env::var(name).ok()),
            TokenSource::Static(s) => Ok(Some(s.as_ref().clone())),
            TokenSource::Disabled => Ok(None),
        }
    }
}

/// Applies the Keychain→credentials-file fallback policy to an
/// already-attempted keychain read. Non-macOS Claude Code installs usually
/// skip the OS keychain and write `~/.claude/.credentials.json` instead;
/// on macOS the keychain result is authoritative, full stop.
///
/// Takes `is_macos` as a parameter rather than reading `cfg!(target_os =
/// "macos")` internally so the non-macOS branch is unit-testable from any
/// dev machine. `cfg!(...)` (unlike `#[cfg(...)]`) is not conditional
/// compilation — it bakes a fixed bool into the binary for whichever
/// platform it's built on, but both branches of code around it are always
/// compiled in, on every platform. Without this parameter, only the host
/// platform's branch could ever execute under `cargo test` here.
fn keychain_fallback(
    is_macos: bool,
    from_keychain: Result<Option<keychain::OauthCredential>, keychain::KeychainError>,
    fallback_path: Option<std::path::PathBuf>,
) -> Result<Option<keychain::OauthCredential>, keychain::KeychainError> {
    if is_macos {
        return from_keychain;
    }
    match from_keychain {
        Ok(Some(c)) => Ok(Some(c)),
        keychain_miss => match fallback_path {
            Some(p) if p.exists() => keychain::read_credentials_file_credential(&p),
            _ => keychain_miss,
        },
    }
}

#[derive(Clone)]
pub struct AppState {
    pub upstream_anthropic: String,
    pub upstream_openai: String,
    pub upstream_gemini: String,
    pub upstream_codex: String,
    /// Upstream for Codex in API-key mode. Defaults to
    /// `DEFAULT_UPSTREAM_CODEX_APIKEY`; a test-only seam (`with_upstream_codex_apikey`)
    /// lets integration tests point it at httpmock. Deliberately NOT wired to
    /// any env var — the production host is hard-coded by design.
    pub upstream_codex_apikey: String,
    pub client: reqwest::Client,
    pub token_source: TokenSource,
    /// Credential source for `Provider::Codex`. `token_source` stays the
    /// fallback for every other provider.
    ///
    /// Fix round 1, finding 6: defaults to `Disabled`, deliberately — NOT
    /// the user's real `~/.codex/auth.json`. Every constructor here
    /// (`new`/`with_version`) leaves it `Disabled` unless
    /// [`AppState::with_default_codex_source`] is called explicitly; only
    /// `main.rs` calls it. This makes a test-side `AppState` that forgets
    /// to override this field structurally unable to resolve, read, or
    /// refresh-and-rewrite the real file — even if it accidentally
    /// exercises the Codex route — rather than merely unlikely to.
    pub token_source_codex: TokenSource,
    pub version_cache: Arc<cc_version::VersionCache>,
    /// Wire-level tool_result compression (spec: docs/specs/2026-07-03).
    /// Env-gated: MUR_MODEL_GATEWAY_COMPRESS=1. Tests flip the field directly.
    pub compress: bool,
    /// Log whole-body token counts for every compressed request
    /// (`compress body tokens` debug line). Env-gated separately
    /// (MUR_MODEL_GATEWAY_COMPRESS_BODY_TOKENS=1) because it tokenises the
    /// full body off the request path: ~150 ms of background CPU per MB,
    /// a tax that must not ride along with the DEBUG log level forever.
    pub compress_body_tokens: bool,
    /// Prompt-cache diagnostics tables (spec: docs/specs/2026-10-13). Always
    /// on at DEBUG for Anthropic `/v1/messages`; `Arc` because `AppState` is
    /// cloned per request and the tables must be shared.
    pub cache_trace: Arc<cache_trace::Tracker>,
    /// Cross-process upstream concurrency cap (see module docs on
    /// `ProviderSemaphores`). `None` (the default) is unlimited — today's
    /// behaviour for every deployment that never calls
    /// `with_max_concurrency`. `Arc` because `AppState` is `Clone` (one
    /// instance per request) but the semaphore state must be shared.
    concurrency: Option<Arc<ProviderSemaphores>>,

    /// Bounded wait for a permit before the local 429 (spec §1).
    /// Only consulted when `concurrency` is `Some`.
    queue_timeout: Duration,
}

impl AppState {
    pub fn new(
        upstream_anthropic: impl Into<String>,
        upstream_openai: impl Into<String>,
        upstream_gemini: impl Into<String>,
        token_source: TokenSource,
    ) -> anyhow::Result<Self> {
        Self::with_version(
            upstream_anthropic,
            upstream_openai,
            upstream_gemini,
            token_source,
            Arc::new(cc_version::VersionCache::detect_or_fallback()),
        )
    }

    pub fn with_version(
        upstream_anthropic: impl Into<String>,
        upstream_openai: impl Into<String>,
        upstream_gemini: impl Into<String>,
        token_source: TokenSource,
        version_cache: Arc<cc_version::VersionCache>,
    ) -> anyhow::Result<Self> {
        Ok(Self {
            upstream_anthropic: upstream_anthropic.into().trim_end_matches('/').to_string(),
            upstream_openai: upstream_openai.into().trim_end_matches('/').to_string(),
            upstream_gemini: upstream_gemini.into().trim_end_matches('/').to_string(),
            upstream_codex: DEFAULT_UPSTREAM_CODEX.to_string(),
            upstream_codex_apikey: DEFAULT_UPSTREAM_CODEX_APIKEY.to_string(),
            client: reqwest::Client::builder()
                .connect_timeout(UPSTREAM_CONNECT_TIMEOUT)
                .read_timeout(UPSTREAM_TIMEOUT)
                // Never follow a redirect: reqwest would resend the request,
                // `x-api-key` and the prompt included, to whatever host the
                // upstream named. The client gets the 3xx and decides.
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .context("reqwest client")?,
            token_source,
            // Fix round 1, finding 6: safe by default. See the field doc on
            // `token_source_codex` and `with_default_codex_source` below.
            token_source_codex: TokenSource::Disabled,
            version_cache,
            compress: std::env::var("MUR_MODEL_GATEWAY_COMPRESS").is_ok_and(|v| v == "1"),
            compress_body_tokens: std::env::var("MUR_MODEL_GATEWAY_COMPRESS_BODY_TOKENS")
                .is_ok_and(|v| v == "1"),
            cache_trace: Arc::new(cache_trace::Tracker::new()),
            concurrency: None,
            queue_timeout: DEFAULT_QUEUE_TIMEOUT,
        })
    }

    /// Point the Codex token source at the user's real `~/.codex/auth.json`
    /// (or leave it `Disabled` if the home directory can't be resolved).
    /// This is what gives an unconfigured production gateway a working
    /// Codex credential — call it from `main.rs` only. Every test-side
    /// `AppState` should instead either leave the constructor default
    /// (`Disabled`) alone or call `with_token_source_codex` with a fixture
    /// path/mock token, never this method (fix round 1, finding 6).
    pub fn with_default_codex_source(mut self) -> Self {
        self.token_source_codex = match codex::default_auth_path() {
            Some(p) => TokenSource::Codex(p),
            None => TokenSource::Disabled,
        };
        self
    }

    /// Override the Codex upstream. Used by tests to point at httpmock.
    pub fn with_upstream_codex(mut self, url: impl Into<String>) -> Self {
        self.upstream_codex = url.into();
        self
    }

    /// Override the API-key-mode upstream. Test-only seam: the production
    /// default is the hard-coded `DEFAULT_UPSTREAM_CODEX_APIKEY`.
    pub fn with_upstream_codex_apikey(mut self, url: impl Into<String>) -> Self {
        self.upstream_codex_apikey = url.into();
        self
    }

    /// Override the Codex token source. Used by tests.
    pub fn with_token_source_codex(mut self, ts: TokenSource) -> Self {
        self.token_source_codex = ts;
        self
    }

    /// Cap simultaneous upstream calls per provider at `max_concurrency`,
    /// process-wide, across every caller sharing this `AppState`/router.
    /// See module docs on `ProviderSemaphores` for why this is per-provider
    /// rather than one shared gate, and why it lives here rather than in
    /// mur-core's per-process rate limiter.
    pub fn with_max_concurrency(mut self, max_concurrency: usize) -> Self {
        self.concurrency = Some(Arc::new(ProviderSemaphores::new(max_concurrency)));
        self
    }

    /// Override the bounded wait for a provider permit. Ignored while the
    /// cap is unset. Production reads this from
    /// `MUR_MODEL_GATEWAY_QUEUE_TIMEOUT_SECS`; tests set it directly.
    pub fn with_queue_timeout(mut self, queue_timeout: Duration) -> Self {
        self.queue_timeout = queue_timeout;
        self
    }

    /// Return the upstream URL for the given provider.
    pub fn upstream_for(&self, provider: Provider) -> &str {
        match provider {
            Provider::Anthropic => &self.upstream_anthropic,
            Provider::OpenAI => &self.upstream_openai,
            Provider::Gemini => &self.upstream_gemini,
            Provider::Codex => &self.upstream_codex,
        }
    }

    /// Credential source for a provider. Only Codex has its own; everything
    /// else uses the global source, so existing installs are unaffected.
    pub fn token_source_for(&self, provider: Provider) -> &TokenSource {
        match provider {
            Provider::Codex => &self.token_source_codex,
            _ => &self.token_source,
        }
    }
}

/// Resolve `claude` on PATH to an absolute path. Deliberately not `which`:
/// one small lookup does not earn a dependency.
///
/// I2: checks more than `.is_file()` — see [`is_executable_file`]. A stale
/// or permission-stripped `claude` left on PATH would otherwise arm the
/// probe with a binary that can never run, turning every Anthropic 401 into
/// one guaranteed-failing spawn before the real error body.
pub(crate) fn which_claude() -> Option<std::path::PathBuf> {
    let home = directories::BaseDirs::new().map(|d| d.home_dir().to_path_buf());
    which_claude_in(
        std::env::var_os("PATH"),
        &claude_fallback_dirs(home.as_deref()),
    )
}

/// Where to look after PATH: the user-level locations the Claude Code CLI
/// actually installs to.
///
/// A launchd LaunchAgent does not inherit the login shell's PATH — it is
/// handed `/usr/bin:/bin:/usr/sbin:/sbin`, which contains no user-installed
/// binary, so `claude` in `~/.local/bin` is invisible to a PATH-only lookup.
/// A systemd user unit has the same shape. `cc_version` detection degraded
/// silently in production for exactly that reason: the disguise shipped with
/// a fallback version string and nothing said why.
///
/// Takes `home` as a parameter rather than reading it internally, the same
/// reason `claude_names` takes `pathext`: it is what makes the list assertable
/// without depending on whoever runs the tests.
fn claude_fallback_dirs(home: Option<&std::path::Path>) -> Vec<std::path::PathBuf> {
    let mut dirs = Vec::new();
    if let Some(h) = home {
        dirs.push(h.join(".local/bin"));
        // Claude Code's own local-install location (`claude migrate-installer`).
        dirs.push(h.join(".claude/local"));
    }
    dirs.push(std::path::PathBuf::from("/opt/homebrew/bin"));
    dirs.push(std::path::PathBuf::from("/usr/local/bin"));
    dirs
}

/// PATH first, then `fallbacks`. Split out so both halves are testable without
/// touching the machine's real PATH or home directory.
///
/// PATH keeps priority: an operator who put a specific `claude` on the
/// service's PATH means that one, and a fallback silently overriding it would
/// be worse than the bug this fixes.
fn which_claude_in(
    path: Option<std::ffi::OsString>,
    fallbacks: &[std::path::PathBuf],
) -> Option<std::path::PathBuf> {
    // Windows resolves a bare command name through PATHEXT; unix does not.
    let pathext = if cfg!(windows) {
        Some(std::env::var("PATHEXT").unwrap_or_else(|_| DEFAULT_PATHEXT.to_string()))
    } else {
        None
    };
    let names = claude_names(pathext.as_deref());
    let path_dirs: Vec<std::path::PathBuf> = match &path {
        Some(p) => std::env::split_paths(p).collect(),
        None => Vec::new(),
    };
    path_dirs
        .into_iter()
        .chain(fallbacks.iter().cloned())
        .flat_map(|dir| names.iter().map(move |n| dir.join(n)))
        .find(|c| is_executable_file(c))
}

/// The PATHEXT Windows itself falls back to when the variable is unset.
const DEFAULT_PATHEXT: &str = ".COM;.EXE;.BAT;.CMD";

/// Candidate file names for the CLI within one PATH directory, in search
/// order. `None` means "no extension search" (unix).
///
/// Without this the Windows lookup could never succeed: npm installs the CLI
/// as `claude.cmd`, a native build is `claude.exe`, and neither matches a
/// bare `claude` join. Delegated refresh was inert on every Windows install —
/// visible only as the "`claude` not found on PATH" warning.
///
/// Takes `pathext` as a parameter rather than reading the env internally,
/// mirroring [`anthropic_auth_error_body`]'s `is_macos`, so the Windows
/// branch is provable by a unit test on any dev machine and not only on CI's
/// Windows leg.
///
/// The extension-less name goes last: npm also drops a `claude` shell script
/// beside the shim, which `CreateProcess` cannot run, so it must not shadow
/// the `.cmd` in the same directory.
fn claude_names(pathext: Option<&str>) -> Vec<String> {
    let Some(pathext) = pathext else {
        return vec!["claude".to_string()];
    };
    pathext
        .split(';')
        .filter(|e| e.starts_with('.'))
        .map(|e| format!("claude{}", e.to_ascii_lowercase()))
        .chain(std::iter::once("claude".to_string()))
        .collect()
}

/// `.is_file()` plus, on unix, the executable bit (`mode & 0o111`). A file
/// that exists but isn't executable (`644`, or stripped by a broken
/// install) would fail every spawn attempt — plain `.is_file()` can't tell
/// that apart from a real, runnable binary.
#[cfg(unix)]
fn is_executable_file(path: &std::path::Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

#[cfg(not(unix))]
fn is_executable_file(path: &std::path::Path) -> bool {
    path.is_file()
}

/// The gateway router with the loopback `Host`/`Origin` guard on (see
/// [`host_guard`]). This is what every caller wants unless the operator has
/// explicitly opted into serving non-loopback hosts.
pub fn build_router(state: AppState) -> Router {
    build_router_with_guard(state, true)
}

/// Like [`build_router`], with the guard switchable. `guard = false` is only for
/// a deliberate non-loopback bind (`MUR_MODEL_GATEWAY_ALLOW_REMOTE=1`).
pub fn build_router_with_guard(state: AppState, guard: bool) -> Router {
    let router = Router::new()
        .route("/__mur/health", axum::routing::get(health))
        .route("/", any(proxy))
        .route("/{*tail}", any(proxy))
        .with_state(state);
    if guard {
        router.layer(axum::middleware::from_fn(host_guard::guard))
    } else {
        router
    }
}

/// Loopback readiness for MUR Hub. `codexCredential` is exactly `chatgpt` /
/// `apikey` / `missing`, `claudeCredential` exactly `oauth` / `missing` —
/// kinds, never ids, tokens, or expiries. Only a `TokenSource::Codex` source
/// is inspected for the former; every other source is `missing`.
async fn health(State(state): State<AppState>) -> axum::Json<serde_json::Value> {
    let codex = match &state.token_source_codex {
        TokenSource::Codex(path) => match codex::read_credential(path) {
            Some(codex::CodexCredential::OAuth { .. }) => "chatgpt",
            Some(codex::CodexCredential::ApiKey { .. }) => "apikey",
            None => "missing",
        },
        _ => "missing",
    };
    // Same memoised read `forward()` uses (keychain::CACHE_TTL), so polling
    // health adds no keychain traffic. A kind, never a token or expiry.
    let claude = match state.token_source.resolve_credential_async().await {
        Ok(Some(_)) => "oauth",
        _ => "missing",
    };
    // ponytail: serde_json::json! instead of a derive — the crate has no `serde` dep.
    axum::Json(serde_json::json!({
        "status": "ok",
        // Compile-time constant, so this costs nothing at runtime. It exists
        // for triage: when a tester reports odd behaviour, "which build are
        // you on?" has to be answerable from the same one-line curl that
        // reports credential state, not from asking them to remember how they
        // installed it. Non-secret by construction.
        "version": env!("CARGO_PKG_VERSION"),
        "codexHook": codex::hook_compiled(),
        "claudeHook": disguise::hook_compiled(),
        "codexCredential": codex,
        "claudeCredential": claude,
        "compression": state.compress,
    }))
}

/// Logs one line if the handler future is dropped before `forward` returns.
///
/// hyper drops the future when the client hangs up, so without this an
/// abandoned request leaves nothing — no `proxied`, no `proxy error` — and
/// "the client left" can only be reached by ruling out everything else.
/// Covers the permit queue, credential lookup and the wait for upstream
/// headers. It does not cover a client leaving mid-stream: by then
/// `proxied` has already been logged.
///
/// Ctrl-C and SIGTERM (a launchd/systemd stop) go through graceful shutdown
/// (`main.rs`), which lets in-flight requests finish, so they do not trip
/// this. SIGKILL ends the process without running destructors, so it leaves
/// no line either — a restart shows up as a fresh `listening` instead.
struct InFlight {
    method: axum::http::Method,
    /// Path only: a query string can carry a key.
    path: String,
    provider: Provider,
    started: std::time::Instant,
    answered: bool,
}

impl Drop for InFlight {
    fn drop(&mut self) {
        if self.answered {
            return;
        }
        tracing::warn!(
            method = %self.method,
            path = %self.path,
            provider = %self.provider.name(),
            waited_ms = u64::try_from(self.started.elapsed().as_millis()).unwrap_or(u64::MAX),
            "client went away before a response"
        );
    }
}

async fn proxy(State(state): State<AppState>, req: Request) -> Response<Body> {
    let mut in_flight = InFlight {
        method: req.method().clone(),
        path: req.uri().path().to_owned(),
        provider: detect_provider_for(req.uri().path(), req.headers()),
        started: std::time::Instant::now(),
        answered: false,
    };
    let result = forward(state, req).await;
    in_flight.answered = true;
    match result {
        Ok(resp) => resp,
        Err(err) => {
            // `{err:#}` — anyhow's whole chain on one line. Plain Display
            // prints only the outermost context ("read incoming body"),
            // which names the step but never the cause.
            let chain = format!("{err:#}");
            tracing::warn!(error = %chain, "proxy error");
            (StatusCode::BAD_GATEWAY, format!("mur-model-gateway: {err}")).into_response()
        }
    }
}

async fn forward(state: AppState, req: Request) -> anyhow::Result<Response<Body>> {
    let (parts, body) = req.into_parts();
    let path_and_query = parts
        .uri
        .path_and_query()
        .map(|p| p.as_str())
        .unwrap_or("/");
    let path_only = parts.uri.path();
    if has_dot_segment(path_only) {
        tracing::warn!(path = %path_only, "refused a path with a dot segment");
        return Ok(gateway_refusal(
            "gateway_invalid_path",
            "mur-model-gateway: `.` and `..` path segments are not forwarded".to_string(),
        ));
    }
    let provider = detect_provider_for(path_only, &parts.headers);

    // Acquire before anything else so every exit path — success, error
    // returns via `?`, and the retry branches further down — happens while
    // still holding it.
    //
    // Owned, not borrowed: on streaming paths the permit is moved into the
    // response body below and released when the stream ends, not when this
    // function returns. Headers arrive long before the last token, and the
    // upstream connection is open for all of it — that is the thing the
    // cap is counting.
    //
    // The wait is bounded: past `queue_timeout` we answer with a local 429
    // rather than leave the caller hanging until *its* timeout. The runtime
    // parses our `retry-after` into `LlmError::RateLimit(Some(delay))`, clamps
    // it at 120s (`llm::RETRY_AFTER_MAX`), and sleeps exactly that before
    // retrying, up to `MAX_RATE_LIMIT_RETRIES` (3) attempts — so the existing
    // caller chain handles this without changes.
    //
    // True as of mur-agent-runtime 2.88.0. Before that the header was dropped
    // on the floor and the runtime used its own exponential backoff, so the
    // arithmetic below does not hold against an older runtime.
    let permit: Option<OwnedSemaphorePermit> = match &state.concurrency {
        Some(sems) => {
            let sem = sems.for_provider(provider);
            match tokio::time::timeout(state.queue_timeout, sem.acquire_owned()).await {
                Ok(permit) => Some(permit.context("provider concurrency semaphore closed")?),
                Err(_elapsed) => {
                    tracing::warn!(
                        provider = provider.name(),
                        cap = sems.cap,
                        waited_secs = state.queue_timeout.as_secs(),
                        "concurrency cap: permit not free in time, answering 429"
                    );
                    return Ok(concurrency_cap_response(
                        provider,
                        sems.cap,
                        state.queue_timeout,
                    ));
                }
            }
        }
        None => None,
    };

    let translating = codex::should_translate(path_only);

    // Codex: callers with no real credential of their own get the stored
    // Codex credential plus the client headers; callers that already carry
    // one pass through untouched. Same INTENT as the Anthropic path's mode
    // 3 (don't second-guess a client that authenticates itself) but not the
    // same rule: unlike Anthropic's plain `contains_key` check,
    // `has_client_credential` treats a present-but-empty auth header as "no
    // credential" — see that function's doc for why.
    //
    // Resolved before the upstream URL is built: the credential's mode
    // decides the upstream host, path prefix, and headers.
    let codex_cred: Option<codex::CodexCredential> =
        if provider == Provider::Codex && !has_client_credential(&parts.headers) {
            match state.token_source_for(Provider::Codex) {
                TokenSource::Codex(path) => {
                    let cred = codex::read_credential(path);
                    if cred.is_none() {
                        tracing::warn!(
                            path = %path.display(),
                            "codex credential file unreadable or invalid, passing through"
                        );
                    }
                    cred
                }
                other => match other.resolve_async().await {
                    Ok(Some(tok)) => Some(codex::CodexCredential::OAuth {
                        access_token: tok,
                        account_id: None,
                    }),
                    Ok(None) => None,
                    Err(e) => {
                        tracing::warn!(error = %e, "codex token source failed, passing through");
                        None
                    }
                },
            }
        } else {
            None
        };
    let codex_apikey = matches!(codex_cred, Some(codex::CodexCredential::ApiKey { .. }));
    let (target_path, upstream) = match provider {
        // API-key mode keeps /v1 on the public Responses endpoint.
        Provider::Codex if codex_apikey && translating => (
            "/v1/responses".to_string(),
            state.upstream_codex_apikey.as_str(),
        ),
        Provider::Codex if codex_apikey => (
            path_and_query.to_string(),
            state.upstream_codex_apikey.as_str(),
        ),
        // OAuth (and passthrough) keep the stage-1/2 behaviour: strip /v1,
        // chatgpt.com upstream.
        Provider::Codex => (
            codex_target_path(path_and_query),
            state.upstream_for(provider),
        ),
        _ => (path_and_query.to_string(), state.upstream_for(provider)),
    };
    // A key that names its provider goes to that provider's upstream only.
    // Compared by upstream rather than by route, so pointing two routes at one
    // host (an OpenAI-compatible endpoint on the Anthropic host, say) works.
    if let Some(owner) = credential_owner(&parts.headers)
        && state.upstream_for(owner) != upstream
    {
        tracing::warn!(
            path = %path_only,
            credential = owner.name(),
            route = provider.name(),
            "refused to forward a credential to another provider"
        );
        return Ok(gateway_refusal(
            "gateway_credential_mismatch",
            format!(
                "mur-model-gateway: refusing to forward a {} credential to the {} route \
                 ({path_only}). Use that provider's own path, or remove the credential.",
                owner.name(),
                provider.name()
            ),
        ));
    }
    let target_url = format!("{upstream}{target_path}");
    let _: Uri = target_url.parse().context("target uri parse")?;

    let body_bytes = axum::body::to_bytes(body, MAX_BODY_BYTES)
        .await
        .context("read incoming body")?;

    // Wire-level compression (opt-in): rewrite fat tool_result blocks
    // before disguise. Fail-open — None means forward the original.
    // Attribution for the log lines below: Claude Code identifies itself
    // (`claude-cli/...`), the MUR agent runtime sends no user-agent at all.
    let client = client_label(&parts.headers);
    let agent = agent_label(&parts.headers);
    // One decision, read twice: the rewrite below and the cache trace's
    // `compress_on` must agree on whether this request was compressed.
    let compress_on = state.compress
        && compress::should_compress(path_only, provider)
        && may_offload(&parts.headers);
    let body_bytes = if compress_on {
        // CPU-bound (tree-sitter, tokenizer, CCR store writes): run it on
        // the blocking pool so it never stalls streaming responses on the
        // async workers. A panicked/cancelled task fails open to the original.
        let rewrite = {
            let body = body_bytes.clone();
            let (client, agent) = (client.clone(), agent.clone());
            match tokio::task::spawn_blocking(move || {
                compress::rewrite_request_body(&body, provider, &client, agent.as_deref())
            })
            .await
            {
                Ok(r) => r,
                Err(e) => {
                    tracing::warn!(error = %e, "compress task failed; forwarding original");
                    compress::Rewrite {
                        body: None,
                        tokens_saved: 0,
                    }
                }
            }
        };
        // Whole-body token count, the denominator the summary line lacks.
        // Tokenising ~1 MB costs ~150 ms of CPU, so it runs off the request
        // path and only under its own flag, never implicitly with DEBUG.
        // It is spawned, not awaited: the line may land after the summary
        // or be lost on restart, and the report script tolerates both.
        if state.compress_body_tokens && tracing::enabled!(tracing::Level::DEBUG) {
            let original = body_bytes.clone();
            let saved = rewrite.tokens_saved;
            tokio::task::spawn_blocking(move || {
                if let Some(before) = compress::count_body_tokens(&original) {
                    tracing::debug!(
                        body_tokens_before = before,
                        body_tokens_after = before.saturating_sub(saved),
                        "compress body tokens"
                    );
                }
            });
        }
        match rewrite.body {
            Some(rewritten) => {
                tracing::debug!(
                    before = body_bytes.len(),
                    after = rewritten.len(),
                    "compressed tool_result blocks"
                );
                axum::body::Bytes::from(rewritten)
            }
            None => body_bytes,
        }
    } else {
        body_bytes
    };

    // Stage 2: the Codex chat path arrives as Chat Completions and must
    // leave as a Responses request. Assigning into `body_bytes` (not
    // `final_body`) is load-bearing: the 401 retry below re-sends
    // `body_bytes`, and an untranslated retry would be rejected upstream.
    let (client_model, client_wants_stream, client_wants_usage) = if translating {
        let chat = serde_json::from_slice::<serde_json::Value>(&body_bytes).unwrap_or_default();
        (
            chat.get("model")
                .and_then(|m| m.as_str().map(str::to_string)),
            chat.get("stream").and_then(serde_json::Value::as_bool) == Some(true),
            chat.pointer("/stream_options/include_usage")
                .and_then(serde_json::Value::as_bool)
                == Some(true),
        )
    } else {
        (None, false, false)
    };
    let body_bytes = if translating {
        let chat: serde_json::Value = serde_json::from_slice(&body_bytes)
            .map_err(|_| anyhow::anyhow!("codex chat body is not JSON"))?;
        match translate::chat_to_responses(&chat) {
            Ok(v) => axum::body::Bytes::from(serde_json::to_vec(&v)?),
            Err(translate::TranslateError::Rejected { param }) => {
                return Ok(openai_error_response(
                    StatusCode::BAD_REQUEST,
                    &format!("`{param}` is not supported on the Codex route"),
                ));
            }
            Err(translate::TranslateError::NotAnObject) => {
                return Ok(openai_error_response(
                    StatusCode::BAD_REQUEST,
                    "request body must be a JSON object",
                ));
            }
        }
    } else {
        body_bytes
    };

    // Disguise gate. Three modes on Messages-shape paths (when the
    // configured TokenSource is NOT Disabled):
    //
    //   1. Client supplied an OAuth-shape token (sk-ant-oat*) via x-api-key
    //      or Bearer Authorization → upgrade THAT token to Bearer + disguise.
    //      This is the new-mur path: the public client doesn't know how to
    //      disguise, so it just forwards whatever key it has.
    //   2. Client supplied no auth at all → resolve a token from the
    //      configured TokenSource (Keychain / EnvVar / Static) and disguise.
    //   3. Client supplied a non-OAuth key → passthrough untouched. Don't
    //      second-guess clients that authenticate themselves.
    //
    // TokenSource::Disabled or non-Messages paths → pure passthrough.
    // `Codex` holds a ChatGPT token: never a credential for this route, even
    // if a caller builds an `AppState` with it as the global source.
    let disguise_enabled = !matches!(
        state.token_source,
        TokenSource::Disabled | TokenSource::Codex(_)
    );
    let on_messages_path = disguise::should_disguise(path_only);

    let override_token: Option<String> =
        if !disguise_enabled || !on_messages_path || provider != Provider::Anthropic {
            None
        } else if extract_oauth_shape_token(&parts.headers).is_some() && !disguise::hook_compiled()
        {
            // A build without the hook attaches nothing, so taking the
            // client's own token and betas away would send the request
            // upstream with no auth at all. Forward it as mode 3 does.
            None
        } else if extract_oauth_shape_token(&parts.headers).is_some() {
            // Mode 1: client signals OAuth intent (sk-ant-oat*) — use the fresh
            // Keychain token instead of the client's copy, which may be stale.
            match state.token_source.resolve_async().await {
                Ok(token) => token,
                Err(e) => {
                    tracing::warn!(error = %e, "token source failed, passing through");
                    None
                }
            }
        } else if !parts.headers.contains_key("authorization")
            && !parts.headers.contains_key("x-api-key")
        {
            // Mode 2: no auth on inbound, resolve from TokenSource.
            match state.token_source.resolve_async().await {
                Ok(token) => token,
                Err(e) => {
                    tracing::warn!(error = %e, "token source failed, passing through");
                    None
                }
            }
        } else {
            // Mode 3: pure passthrough.
            None
        };

    let cc_version = if override_token.is_some() {
        Some(state.version_cache.get())
    } else {
        None
    };
    let final_body: Vec<u8> = if let Some(ver) = cc_version.as_deref() {
        tracing::debug!(path = %path_only, cc_version = %ver, "applying disguise");
        disguise::inject_billing_prefix(&body_bytes, ver)?
    } else {
        body_bytes.to_vec()
    };

    // Prompt-cache diagnostics (spec: docs/specs/2026-10-13-cache-trace-design.md).
    // Reads the exact bytes reqwest sends: nothing between here and
    // `upstream_req.body(final_body)` touches the body, only headers. The
    // guard is the only writer of the `cache trace` line; this handler and
    // `UsageTap` only call it. Runs once per request: the 401 retry below
    // re-sends byte-identical bytes and reuses this guard.
    let mut cache_guard: Option<cache_trace::InflightGuard> = if provider == Provider::Anthropic
        && cache_trace::applies(path_only)
        && tracing::enabled!(tracing::Level::DEBUG)
    {
        cache_trace::on_send(
            &state.cache_trace,
            &client,
            &final_body,
            compress_on,
            std::time::Instant::now(),
        )
    } else {
        None
    };

    let mut upstream_req = state.client.request(parts.method.clone(), &target_url);

    let mut client_betas: Vec<String> = Vec::new();
    for (name, value) in parts.headers.iter() {
        if never_forwarded(name) {
            continue;
        }
        // When disguising we own auth headers — drop client copies — and
        // capture client-supplied `anthropic-beta` values so we can merge
        // them with OAUTH_BETAS rather than overwriting (Claude Code 4.7+
        // sends betas like `clear-thinking-2025-10-15` that the upstream
        // needs to accept the request body).
        if (override_token.is_some() || codex_cred.is_some())
            && (name == "authorization" || name == "x-api-key")
        {
            continue;
        }
        if override_token.is_some() && name == "anthropic-beta" {
            if let Ok(s) = value.to_str() {
                client_betas.push(s.to_string());
            }
            continue;
        }
        upstream_req = upstream_req.header(name, value);
    }

    if let Some(tok) = override_token.as_deref() {
        let has_anthropic_version = parts.headers.contains_key("anthropic-version");
        upstream_req = disguise::apply_disguise_headers(
            upstream_req,
            tok,
            &client_betas,
            has_anthropic_version,
        )?;
    }
    match codex_cred.as_ref() {
        Some(codex::CodexCredential::OAuth {
            access_token,
            account_id,
        }) => {
            upstream_req =
                codex::apply_codex_headers(upstream_req, access_token, account_id.as_deref());
        }
        Some(codex::CodexCredential::ApiKey { key }) => {
            upstream_req = upstream_req.bearer_auth(key);
        }
        None => {}
    }
    upstream_req = upstream_req.body(final_body);

    let mut upstream_resp = send_upstream(upstream_req, "upstream", &target_url).await?;

    // One retry only. A second 401 goes back to the caller unchanged.
    //
    // Known limitation (explicitly out of scope): ChatGPT may return 403,
    // not just 401, for some expired-token cases. That's unverified, and
    // refreshing on a genuine permission error would be worse than not
    // retrying at all, so only 401 is ever treated as "possibly an expired
    // token" here.
    if codex_retry_eligible(provider, upstream_resp.status(), codex_cred.as_ref())
        && let TokenSource::Codex(path) = state.token_source_for(Provider::Codex)
        && let Some(fresh) = codex::refreshed_access_token(path).await
    {
        // Fix round 3, finding I2: reuse the account id captured on the
        // first pass (`codex_cred`) instead of re-reading auth.json here.
        // A transient read failure on this second read would otherwise
        // silently drop the account header from the retried request, and a
        // real backend rejects requests that are missing it.
        let account_id = codex_cred
            .as_ref()
            .and_then(codex::CodexCredential::account_id)
            .map(str::to_string);
        let mut retry = state.client.request(parts.method.clone(), &target_url);
        // Fix round 1, finding 4: forward the same client headers as the
        // first attempt (content-type, accept — including
        // text/event-stream for streaming calls — plus anything else the
        // client sent), minus hop-by-hop/host/content-length and the auth
        // headers we're about to replace with the freshly refreshed token.
        // `apply_codex_headers` only ever sets Authorization, `originator`,
        // and the account-id header — never content-type or accept — so
        // without this a real upstream can reject the retry outright. Kept
        // as its own loop rather than reusing the one above so the
        // Anthropic disguise path stays untouched by this fix.
        for (name, value) in parts.headers.iter() {
            if never_forwarded(name) || name == "authorization" || name == "x-api-key" {
                continue;
            }
            retry = retry.header(name, value);
        }
        let retry = codex::apply_codex_headers(retry, &fresh, account_id.as_deref());
        upstream_resp = send_upstream(
            retry.body(body_bytes.clone()),
            "upstream retry",
            &target_url,
        )
        .await?;
    }

    // Anthropic: the owner CLI holds the refresh token, so ask it to refresh
    // rather than redeeming the token here. One retry only, same as Codex.
    //
    // `override_token.is_some()` is an extra guard beyond
    // `anthropic_retry_eligible`: the predicate only inspects the
    // *configured* token source, not whether this request actually used it.
    // Mode 3 (a client-supplied, non-OAuth-shape credential) leaves
    // `override_token` `None` even when a claude-owned TokenSource is
    // configured. Same principle as `codex_cred.as_ref()` being `Some`
    // above — eligibility requires proof *this gateway* attached the
    // credential that got rejected, so a third party's bad key can never
    // trigger a probe or spend the user's real refresh token.
    let anthropic_source = state.token_source_for(Provider::Anthropic);
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        // Fail-safe, not a silently-swallowed bug: this only underflows if
        // the host clock reads before the Unix epoch, which no supported
        // deployment target allows. Falling back to 0 makes the eligibility
        // comparison in `anthropic_retry_eligible` fail closed (an
        // impossibly-old "now" can't be past any stored expiry, so the
        // credential reads as "not yet expired") instead of panicking the
        // request.
        .unwrap_or(0);
    // Fix round 1, IMPORTANT 4: `anthropic_credential_expiry` below can hit
    // the OS keychain or the filesystem, so — unlike `now_ms` above, a plain
    // clock read — it must not run on every proxied request. Cheap conjuncts
    // first: `override_token.is_some()` already implies `provider ==
    // Provider::Anthropic` (see the disguise-gate comment further up —
    // override_token is only ever set on that path), so it doubles as the
    // cheap provider check; `claude_owned` is a plain `matches!` on a
    // reference already in hand. Only once both hold — plus the status code,
    // also free — does `anthropic_expiry` run the actual credential-store
    // read.
    //
    // Task 5: hoisted out of the retry `if`'s own conjunct chain (it used to
    // be an inline `&& let anthropic_expiry = …` there) so the SAME read
    // backs both the retry-eligibility check below and the client-facing
    // error wording further down if the 401 survives the retry. A second,
    // independent read at the error site would repeat the exact mistake
    // `anthropic_credential_expiry`'s own doc comment describes — this plan
    // has already hardcoded or reimplemented that read wrongly three times.
    // `Option<Option<i64>>`: the outer `None` means the cheap conjuncts
    // below didn't hold (this 401 isn't for a credential this gateway
    // attached, so there's nothing here for the error path to explain
    // either); `Some` means they did, and the inner `Option<i64>` is the
    // stored expiry, or `None` if the blob doesn't carry one.
    let claude_owned = matches!(
        anthropic_source,
        TokenSource::Keychain | TokenSource::CredentialsFile(_)
    );
    let anthropic_expiry: Option<Option<i64>> = if override_token.is_some()
        && claude_owned
        && upstream_resp.status() == reqwest::StatusCode::UNAUTHORIZED
    {
        // Drop the memoised credential *before* reading the expiry below, so
        // both that read and any retry see whatever is in the store now.
        //
        // The eligibility check further down only fires for a credential that
        // has aged out, which is correct for deciding whether a *refresh*
        // could help — nothing repairs a revoked token. But it also meant a
        // token upstream rejects while its stored expiry is still in the
        // future never left the cache, and that cache entry's TTL was derived
        // from the dead token's own expiry, so the gateway kept presenting it
        // for hours. A `claude auth login` in another terminal changed nothing
        // until the service was restarted by hand.
        //
        // Rate-limited inside, so a client retry loop against a credential
        // nobody re-logs in does not buy a keychain read per attempt.
        if keychain::invalidate_after_rejection() {
            tracing::warn!(
                "upstream rejected the credential this gateway attached; \
                 dropped the cached copy so the next request re-reads it"
            );
        }
        Some(anthropic_credential_expiry(anthropic_source).await)
    } else {
        None
    };
    // What the store holds *now*, after the invalidation above. A 401 on a
    // credential this gateway attached is worth one retry exactly when the
    // store no longer holds the credential that was just rejected: an
    // ordinary `claude` session refreshing it in another terminal is what
    // produces that, and in practice it is the only thing that ever
    // repaired one of these outages.
    //
    // Comparing the token rather than its `expiresAt` is the point of this
    // arm. The expiry was a proxy for "would a retry send something
    // different", and a lossy one in both directions: it declined to retry a
    // credential the user had just re-authenticated (a fresh token has not
    // aged out, so the old code read it as revoked and gave up), and it
    // green-lit a retry that would resend the identical dead token whenever
    // the clock said expired. The direct question has neither gap and needs
    // no clock at all.
    //
    // What used to sit here was a delegated-refresh probe: spawn
    // `claude auth status` and see whether the stored expiry moved. It never
    // moved. `claude auth status` does not rewrite the credential — verified
    // against the keychain item's modification date — and `claude auth` has
    // no refresh subcommand to switch to, so the probe could only ever
    // report NoChange, arm a 15-minute cooldown, and make the client-facing
    // 401 claim a refresh had been tried. The retry itself was the half that
    // worked; it was gated behind the half that could not.
    let refreshed: Option<String> = match (anthropic_expiry, override_token.as_deref()) {
        (Some(_), Some(rejected)) => {
            anthropic_retry::wait_for_rotation(anthropic_source, rejected).await
        }
        _ => None,
    };
    if let Some(fresh) = refreshed.as_deref() {
        tracing::info!("the credential store changed under a rejected request; retrying once");
        let has_anthropic_version = parts.headers.contains_key("anthropic-version");
        let retry_body: Vec<u8> = if let Some(ver) = cc_version.as_deref() {
            disguise::inject_billing_prefix(&body_bytes, ver)?
        } else {
            body_bytes.to_vec()
        };
        let mut retry = state.client.request(parts.method.clone(), &target_url);
        // Mirrors the Codex retry arm above: forward the same client headers
        // as the first attempt, minus hop-by-hop/host/content-length and the
        // auth headers we are about to replace. `anthropic-beta` is skipped
        // for the same reason it was captured-and-skipped on the first
        // attempt: `apply_disguise_headers` re-adds the merged value, and
        // forwarding the client's raw header too would send upstream two.
        for (name, value) in parts.headers.iter() {
            if never_forwarded(name)
                || name == "authorization"
                || name == "x-api-key"
                || name == "anthropic-beta"
            {
                continue;
            }
            retry = retry.header(name, value);
        }
        retry =
            disguise::apply_disguise_headers(retry, fresh, &client_betas, has_anthropic_version)?;
        upstream_resp =
            send_upstream(retry.body(retry_body), "upstream retry", &target_url).await?;
    }

    let status = upstream_resp.status();
    let mut response_headers = HeaderMap::new();
    for (name, value) in upstream_resp.headers().iter() {
        if is_hop_by_hop(name) {
            continue;
        }
        response_headers.insert(name.clone(), value.clone());
    }

    // Task 5: the retry arm above tried what it could. If the client is
    // still looking at a 401 for a credential *this gateway* attached
    // (`anthropic_expiry` is `Some` only when the cheap conjuncts held for
    // the first attempt — see the comment where it's computed above), swap
    // upstream's opaque "re-authenticate" body for one that names the
    // credential and where it lives, instead of leaving the reader to guess.
    //
    // Rechecking `status` here, rather than reusing `anthropic_retry_eligible`'s
    // verdict, is what makes this fire for the revoked-but-not-expired case
    // too: eligibility was false there and no retry was ever attempted, but
    // the client is still owed an explanation. It's also what makes this
    // skip cleanly once a retry actually repairs the credential: `status` is
    // the final response's status (the retry's, if one was sent), so it is
    // no longer 401 by this point.
    //
    // `expired` reads the expiry captured before the retry ran — the
    // question it answers is "did the original 401 look like an expiry
    // problem", which is what decided whether a refresh was even attempted,
    // not a fresh re-read (the probe above may just have rewritten it).
    if let Some(expiry) = anthropic_expiry
        && status == StatusCode::UNAUTHORIZED
    {
        let expired = expiry.is_none_or(|exp| exp <= now_ms);
        let retried = refreshed.is_some();
        // This return is taken before the `proxied` debug line below, so
        // until now a 401 produced here left no record of its own status at
        // all: `grep status=401` over a log covering two real outages matched
        // nothing.
        tracing::warn!(
            expired,
            retried,
            "returning 401: the credential this gateway attached was rejected"
        );
        if let Some(g) = cache_guard.as_mut() {
            g.set_status(status.as_u16(), false);
            g.complete(None);
        }
        return Ok(anthropic_auth_error_response(
            anthropic_source,
            expired,
            retried,
        ));
    }

    // A refused translated request is answered the same way whether or not
    // the client asked to stream: the upstream's status and headers
    // (`retry-after` on a 429) with its message in the shape an OpenAI client
    // parses. Streaming used to pipe the error body through the SSE
    // translator, which matched no event and so dropped it.
    if translating && !status.is_success() {
        let raw = upstream_resp.bytes().await.context("read upstream body")?;
        let parsed = serde_json::from_slice::<serde_json::Value>(&raw).ok();
        let message = parsed
            .as_ref()
            .and_then(|v| {
                v.pointer("/error/message")
                    .or_else(|| v.get("detail"))
                    .or_else(|| v.get("message"))
            })
            .and_then(serde_json::Value::as_str)
            .map(str::to_string)
            .unwrap_or_else(|| String::from_utf8_lossy(&raw).into_owned());
        let kind = parsed
            .as_ref()
            .and_then(|v| v.pointer("/error/type"))
            .and_then(serde_json::Value::as_str)
            .unwrap_or("upstream_error");
        return Ok(translated_error_response(
            status,
            response_headers,
            &message,
            kind,
        ));
    }

    if translating && client_wants_stream {
        use futures_util::StreamExt;

        let model = client_model.clone().unwrap_or_default();
        let state = (
            upstream_resp.bytes_stream(),
            (Vec::new(), String::new()), // partial character, partial frame
            translate::SseTranslator::new(model).include_usage(client_wants_usage),
            false, // upstream exhausted?
        );

        let stream = futures_util::stream::unfold(
            state,
            |(mut src, (mut pending, mut buf), mut translator, drained)| async move {
                if drained {
                    return None;
                }
                loop {
                    match src.next().await {
                        Some(Ok(chunk)) => {
                            translate::push_utf8(&mut pending, &mut buf, &chunk);
                            let mut out = Vec::new();
                            // Same splitter the non-streaming path uses: it
                            // tolerates CRLF, which a hand-rolled `find("\n\n")`
                            // does not.
                            for (event, data) in translate::split_sse_frames(&mut buf) {
                                for c in translator.push(&event, &data) {
                                    out.push(format!("data: {c}\n\n"));
                                }
                            }
                            // A chunk can arrive mid-frame and yield nothing;
                            // keep pulling rather than emitting an empty item.
                            if !out.is_empty() {
                                let bytes = axum::body::Bytes::from(out.concat());
                                return Some((
                                    Ok::<_, std::io::Error>(bytes),
                                    (src, (pending, buf), translator, false),
                                ));
                            }
                        }
                        // End of stream, or a transport error. Headers are
                        // already sent, so the status can no longer change;
                        // `end()` adds an error frame unless the upstream
                        // had already said how the reply ended.
                        _ => {
                            let mut tail: Vec<String> = translator
                                .end()
                                .iter()
                                .map(|c| format!("data: {c}\n\n"))
                                .collect();
                            tail.push("data: [DONE]\n\n".to_string());
                            let bytes = axum::body::Bytes::from(tail.concat());
                            return Some((Ok(bytes), (src, (pending, buf), translator, true)));
                        }
                    }
                }
            },
        );

        response_headers.remove("content-length");
        let mut builder = Response::builder().status(status);
        for (name, value) in response_headers.iter() {
            builder = builder.header(name, value);
        }
        return builder
            .body(Body::from_stream(hold_permit_through(stream, permit)))
            .context("build translated stream");
    }

    if translating && !client_wants_stream {
        // A transport error mid-body is the same thing to the client as a
        // stream that stops early: keep what arrived and let the check
        // below report it.
        let raw = upstream_resp.bytes().await.unwrap_or_default();
        let mut buf = String::from_utf8_lossy(&raw).into_owned();
        let mut agg = translate::ResponseAggregator::new();
        for (event, data) in translate::split_sse_frames(&mut buf) {
            agg.push(&event, &data);
        }
        // The upstream answered 200 and then failed, or stopped part-way.
        // Either used to reach the client as a 200 with empty content.
        if let Some(message) = agg.failure() {
            tracing::warn!(error = message, "codex reply was not completed");
            return Ok(translated_error_response(
                StatusCode::BAD_GATEWAY,
                HeaderMap::new(),
                message,
                "upstream_error",
            ));
        }
        let model = client_model.as_deref().unwrap_or("");
        let chat = translate::responses_to_chat(&agg.finish(), model);
        let out = serde_json::to_vec(&chat)?;
        // The upstream said text/event-stream; the client is getting JSON.
        response_headers.remove("content-length");
        response_headers.remove("content-type");
        let mut builder = Response::builder()
            .status(status)
            .header("content-type", "application/json");
        for (name, value) in response_headers.iter() {
            builder = builder.header(name, value);
        }
        return builder
            .body(Body::from(out))
            .context("build translated response");
    }

    tracing::debug!(
        method = %parts.method,
        // Path only: a query string can carry a key (`?key=` on Gemini).
        path = %path_only,
        status = %status,
        provider = ?provider,
        disguise = override_token.is_some(),
        client = %client,
        content_encoding = response_headers
            .get("content-encoding")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("identity"),
        "proxied"
    );

    // Anthropic reports prompt-cache reads/writes in `usage`; one debug line
    // per response makes "did the rewrite bust the cache?" answerable from
    // proxy.log instead of the client's own transcripts.
    let streaming = response_headers
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|ct| ct.starts_with("text/event-stream"));
    let tap = matches!(provider, Provider::Anthropic) && status.is_success();
    // Non-2xx: the guard writes its line now (usage `-`) and is dropped
    // here. 2xx: it rides inside the tap, which reports the first chunk
    // and the usage.
    if let Some(g) = cache_guard.as_mut() {
        g.set_status(status.as_u16(), streaming);
        if !status.is_success() {
            g.complete(None);
        }
    }
    let cache_guard = cache_guard.filter(|_| status.is_success());
    let stream = UsageTap::new(
        upstream_resp.bytes_stream(),
        tap,
        streaming,
        client,
        cache_guard,
    );
    let body = Body::from_stream(hold_permit_through(stream, permit));

    let mut builder = Response::builder().status(status.as_u16());
    if let Some(h) = builder.headers_mut() {
        *h = response_headers;
    }
    builder.body(body).context("build response")
}

/// Prompt-cache accounting from an Anthropic response's `usage` block, plus
/// the response's `id` and `model` and the 5m/1h split of the write, which
/// only the `cache trace` line prints.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct UpstreamUsage {
    pub(crate) input_tokens: u64,
    pub(crate) cache_read_input_tokens: u64,
    pub(crate) cache_creation_input_tokens: u64,
    pub(crate) id: Option<String>,
    pub(crate) model: Option<String>,
    /// `usage.cache_creation.ephemeral_5m_input_tokens`; `None` when the
    /// `cache_creation` object is absent (a field missing inside it is 0).
    pub(crate) ephemeral_5m: Option<u64>,
    pub(crate) ephemeral_1h: Option<u64>,
}

impl UpstreamUsage {
    /// `container` is the object holding `usage`: the response root for a
    /// JSON body, `message` inside the `message_start` frame for SSE.
    fn from_container(container: &serde_json::Value) -> Option<Self> {
        let u = container.get("usage")?.as_object()?;
        let n = |k: &str| u.get(k).and_then(|x| x.as_u64()).unwrap_or(0);
        let s = |k: &str| {
            container
                .get(k)
                .and_then(|x| x.as_str())
                .map(str::to_string)
        };
        let cc = u.get("cache_creation").and_then(|x| x.as_object());
        let split = |k: &str| cc.map(|c| c.get(k).and_then(|x| x.as_u64()).unwrap_or(0));
        Some(Self {
            input_tokens: n("input_tokens"),
            cache_read_input_tokens: n("cache_read_input_tokens"),
            cache_creation_input_tokens: n("cache_creation_input_tokens"),
            id: s("id"),
            model: s("model"),
            ephemeral_5m: split("ephemeral_5m_input_tokens"),
            ephemeral_1h: split("ephemeral_1h_input_tokens"),
        })
    }

    fn log(&self, streaming: bool, client: &str) {
        tracing::debug!(
            client,
            input_tokens = self.input_tokens,
            cache_read_input_tokens = self.cache_read_input_tokens,
            cache_creation_input_tokens = self.cache_creation_input_tokens,
            streaming,
            "upstream usage"
        );
    }
}

enum SseScan {
    /// No complete `data:` line yet; keep buffering.
    Pending,
    Found(UpstreamUsage),
    /// The first complete frame was not a parseable `message_start`.
    Absent,
}

/// Scan the SSE bytes seen so far for the `message_start` frame, which is
/// always the first event of an Anthropic stream and carries the input-side
/// usage. Only lines terminated by `\n` are considered, so a frame split
/// across chunks is retried rather than misparsed.
fn usage_from_sse(buf: &[u8]) -> SseScan {
    let Some(end) = buf.iter().rposition(|&b| b == b'\n') else {
        return SseScan::Pending;
    };
    let text = String::from_utf8_lossy(&buf[..end]);
    for line in text.lines() {
        let Some(data) = line.strip_prefix("data:") else {
            continue;
        };
        let parsed: Option<serde_json::Value> = serde_json::from_str(data.trim()).ok();
        return match parsed
            .filter(|v| v.get("type").and_then(|t| t.as_str()) == Some("message_start"))
            .and_then(|v| v.get("message").and_then(UpstreamUsage::from_container))
        {
            Some(u) => SseScan::Found(u),
            None => SseScan::Absent,
        };
    }
    SseScan::Pending
}

/// Bytes of an SSE body to buffer while waiting for `message_start` (it is
/// the first frame and well under 1 KB; the cap only bounds a pathological
/// upstream).
const USAGE_TAP_SSE_CAP: usize = 64 * 1024;
/// Bytes of a JSON body to buffer for its trailing `usage` object.
const USAGE_TAP_JSON_CAP: usize = 4 * 1024 * 1024;

/// Pass-through body stream that peeks at an Anthropic response for its
/// `usage` and logs it once. Disabled (`done` from the start) for other
/// providers and non-2xx responses, so it costs nothing there. Never alters
/// or delays the bytes: a chunk is handed on in the same poll it arrived.
struct UsageTap<S> {
    inner: Pin<Box<S>>,
    buf: Vec<u8>,
    streaming: bool,
    done: bool,
    client: String,
    /// Owner of the `cache trace` line; `None` outside Anthropic
    /// `/v1/messages` or below DEBUG. Dropped with the tap, which is when
    /// the body finishes or the client goes away.
    guard: Option<cache_trace::InflightGuard>,
}

impl<S> UsageTap<S> {
    fn new(
        inner: S,
        enabled: bool,
        streaming: bool,
        client: String,
        guard: Option<cache_trace::InflightGuard>,
    ) -> Self {
        Self {
            inner: Box::pin(inner),
            buf: Vec::new(),
            streaming,
            done: !enabled,
            client,
            guard,
        }
    }

    fn finish(&mut self) {
        self.done = true;
        self.buf = Vec::new();
    }

    fn observe(&mut self, chunk: &[u8]) {
        // The first chunk is the response beginning: the cache entry this
        // request wrote (or read) is readable from here on. Idempotent.
        if let Some(g) = self.guard.as_mut() {
            g.begun();
        }
        let cap = if self.streaming {
            USAGE_TAP_SSE_CAP
        } else {
            USAGE_TAP_JSON_CAP
        };
        if self.buf.len() + chunk.len() > cap {
            self.finish();
            return;
        }
        self.buf.extend_from_slice(chunk);
        if self.streaming {
            match usage_from_sse(&self.buf) {
                SseScan::Pending => {}
                SseScan::Found(u) => {
                    if let Some(g) = self.guard.as_mut() {
                        g.complete(Some(&u));
                    }
                    u.log(true, &self.client);
                    self.finish();
                }
                SseScan::Absent => self.finish(),
            }
        }
    }

    fn eof(&mut self) {
        if !self.streaming
            && let Some(u) = serde_json::from_slice::<serde_json::Value>(&self.buf)
                .ok()
                .and_then(|v| UpstreamUsage::from_container(&v))
        {
            if let Some(g) = self.guard.as_mut() {
                g.complete(Some(&u));
            }
            u.log(false, &self.client);
        }
        self.finish();
    }
}

impl<S> futures_util::Stream for UsageTap<S>
where
    S: futures_util::Stream<Item = Result<axum::body::Bytes, reqwest::Error>>,
{
    type Item = S::Item;

    fn poll_next(
        self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        let polled = this.inner.as_mut().poll_next(cx);
        if !this.done {
            match &polled {
                Poll::Ready(Some(Ok(chunk))) => this.observe(chunk),
                Poll::Ready(Some(Err(_))) => this.finish(),
                Poll::Ready(None) => this.eof(),
                Poll::Pending => {}
            }
        }
        polled
    }
}

/// Tie a provider permit to a response stream so the slot frees when the
/// body finishes (EOF, error, or client drop), not when headers go out.
/// `None` (cap disabled) is a no-op wrapper.
fn hold_permit_through<S>(
    stream: S,
    permit: Option<OwnedSemaphorePermit>,
) -> impl futures_util::Stream<Item = S::Item>
where
    S: futures_util::Stream,
{
    use futures_util::StreamExt;
    stream.map(move |item| {
        let _held = &permit;
        item
    })
}

/// The gateway-made overflow response (spec §3). Distinguishable from an
/// upstream 429 by `error.type`, and self-describing in the message so a
/// human reading a fleet log does not go looking at the provider's quota.
fn concurrency_cap_response(provider: Provider, cap: usize, waited: Duration) -> Response<Body> {
    let waited_secs = waited.as_secs();
    let body = serde_json::json!({
        "error": {
            "type": "gateway_concurrency_cap",
            "message": format!(
                "mur-model-gateway: {} concurrency cap ({cap}) held for {waited_secs}s; not an upstream rate limit",
                provider.name()
            ),
            "provider": provider.name(),
            "cap": cap,
            "waited_secs": waited_secs,
        }
    });
    (
        StatusCode::TOO_MANY_REQUESTS,
        [
            ("retry-after", CONCURRENCY_RETRY_AFTER_SECS.to_string()),
            ("content-type", "application/json".to_string()),
        ],
        body.to_string(),
    )
        .into_response()
}

/// Whether the Codex 401 fallback is allowed to attempt a refresh at all.
/// Split out of `forward`'s retry `if` (fix round 3, finding C1) so the
/// credential-ownership rule is unit-testable on its own, without the
/// network and file-system machinery — or the gitignored Codex OAuth
/// implementation — the rest of the retry path needs.
///
/// `codex_cred` must be `Some` of an OAuth credential: it reflects whether
/// *this gateway* attached the credential that got rejected, and only OAuth
/// carries a refresh token to redeem. Without the presence check, a client
/// posting its own bad key to the Codex route would get a 401 here, and the
/// gateway would redeem — and rotate — the user's real, stored refresh
/// token to retry a request that never used the user's credential in the
/// first place. A third party's bad key must never be able to spend or
/// rotate the user's credential. API-key credentials are never eligible
/// either way: there is no refresh token to redeem, so resending the same
/// key cannot succeed.
fn codex_retry_eligible(
    provider: Provider,
    status: reqwest::StatusCode,
    codex_cred: Option<&codex::CodexCredential>,
) -> bool {
    match codex_cred {
        Some(codex::CodexCredential::OAuth { .. }) => {
            provider == Provider::Codex && status == reqwest::StatusCode::UNAUTHORIZED
        }
        // API-key 401 means the key itself is rejected: there is no refresh
        // token to redeem, and resending the same key cannot succeed, so the
        // upstream 401 is returned unchanged. `None` (no gateway-supplied
        // credential) is likewise never eligible, as before.
        Some(codex::CodexCredential::ApiKey { .. }) | None => false,
    }
}

/// The stored expiry for Anthropic, read from **the same source the token came
/// from**, via [`TokenSource::resolve_credential`] — the single shared
/// fallback path (fix round 1, CRITICAL 1; see that method's doc for why a
/// second, independent implementation here was the bug). Reading the
/// keychain unconditionally, with no fallback, would be wrong on every Linux
/// and Windows install, where Claude Code writes
/// `~/.claude/.credentials.json` and there may be no keychain backend to
/// read — the expiry would come back unknown on every request and the probe
/// would fire on every 401.
async fn anthropic_credential_expiry(source: &TokenSource) -> Option<i64> {
    source
        .resolve_credential_async()
        .await
        .ok()
        .flatten()
        .and_then(|c| c.expires_at_ms)
}

/// A 401 the caller can act on. The upstream body names no location, which is
/// what left users guessing which credential had gone stale.
///
/// The store is derived from the source the token actually came from — NOT a
/// hardcoded keychain string. On a Linux or Windows install the credential
/// lives in a file, and an error that confidently names the wrong store sends
/// the reader to a place that does not exist. This is the same mistake the
/// expiry read made in three separate places earlier in this plan; do not
/// reintroduce it here.
pub fn anthropic_auth_error_body(source: &TokenSource, expired: bool, retried: bool) -> String {
    // `retried` outranks `expired`: if the store had moved on and the newer
    // credential was rejected too, the age of the one that started this is no
    // longer the interesting fact, and blaming expiry would send the reader
    // to re-authenticate something they just re-authenticated.
    //
    // The old wording said "an automatic refresh did not resolve it" for
    // every one of these, including the ones where nothing was attempted.
    // Each sentence here is now something the request actually did.
    let what = if retried {
        "Anthropic OAuth was rejected, and a newer stored credential was tried and rejected too"
    } else if expired {
        "Anthropic OAuth expired and the credential store still holds the same token"
    } else {
        "Anthropic OAuth was revoked (the stored credential has not aged out)"
    };
    let is_macos = cfg!(target_os = "macos");
    // I1: only read the keychain when `source` is actually `Keychain` — for
    // `CredentialsFile`/`Codex`/etc. this would be a pointless read of a
    // store the credential never came from.
    //
    // And not on macOS either, where the result is provably discarded:
    // `describe_credential_store`'s Keychain branch short-circuits on
    // `is_macos` and never inspects `from_keychain`. Reading anyway re-ran
    // the item's ACL authorization on the 401 path — the worst possible
    // moment to risk a permission dialog — and, because this function is
    // `pub` and called directly from `tests/anthropic_auth_401.rs`, made plain
    // `cargo test` prompt the developer for their login keychain password,
    // accreting a stale trusted-app entry on the item per rebuilt test
    // binary.
    //
    // The skip is sound only while that short-circuit holds;
    // `describe_credential_store_on_macos_ignores_the_keychain_read` locks
    // the invariant, so widening the branch fails a test instead of silently
    // naming the wrong store on macOS.
    //
    // Off macOS the read stays: there it genuinely changes the answer (a
    // working non-macOS keychain backend must be named rather than the
    // fallback file — see the I1 test below), and it is cache-backed
    // (`keychain::CACHE_TTL`) — `forward()` called
    // `anthropic_credential_expiry` moments earlier on this same request, so
    // it is a cache hit, not a second live round trip.
    let from_keychain = if matches!(source, TokenSource::Keychain) && !is_macos {
        keychain::read_claude_code_credential()
    } else {
        Ok(None)
    };
    // A plain expiry is the routine 8-hour one, and any Claude Code request
    // refreshes it — cheaper than a relogin. Not said for the other two
    // cases: a refresh cannot rescue a revoked or already-retried credential.
    //
    // "the gateway does this by itself" is accurate for every `source` that
    // reaches this function, not just some of them: the only caller
    // (`anthropic_auth_error_response`, via `forward()`) fires exclusively
    // when `claude_owned` held — `Keychain` or `CredentialsFile` — which is
    // the exact same set `oauth_keepalive::spawn_if_enabled` acts on. A
    // `Codex`/`EnvVar`/`Static`/`Disabled` source never has a stored expiry
    // to begin with, so `expired` can't be true for one and this branch
    // can't be reached for one either. If that conjunct in `forward()` ever
    // widens, this claim needs re-checking against the new set.
    let refresh_hint = if expired && !retried {
        format!(
            "This is the routine expiry: run any `claude` request once and \
             Claude Code renews the token (the gateway does this by itself \
             unless {}=0 is set on it). If that does not help: ",
            oauth_keepalive::ENV_VAR
        )
    } else {
        String::new()
    };
    format!(
        "{what} — credential: {}. \
         {refresh_hint}Fix: run `/login anthropic` in murmur, or `claude auth logout` \
         then `claude auth login` — on a CLI that still thinks it is signed \
         in, `login` alone reports \"already authenticated\" and leaves the \
         stale credential in place.",
        describe_credential_store(source, is_macos, &from_keychain)
    )
}

/// Where a reader should go to look at the credential, in words. Never prints
/// the credential itself — `TokenSource`'s own `Debug` redacts, and this must
/// not become a way around that.
///
/// `is_macos` is a parameter rather than a `cfg!(target_os = "macos")` read
/// inside this function, same reason `keychain_fallback` above takes one (see
/// its doc comment): it makes the non-macOS branch unit-testable from a
/// macOS dev machine. Naming the keychain for an install that has none is
/// this plan's most-repeated mistake — the fourth occurrence, per the Task 5
/// brief — and without the parameter that branch could only ever be proven
/// by CI's Linux/Windows runners, never locally.
///
/// I1: `from_keychain` is the caller's own keychain read for this same
/// request (`Ok(None)` when `source` isn't `Keychain` at all). Before this
/// parameter existed, the `TokenSource::Keychain` branch named the file on
/// every non-macOS host unconditionally — but `keychain_fallback` (what
/// `resolve_credential` actually calls) prefers the keychain result whenever
/// it resolved to `Ok(Some(_))`, platform aside. So a non-macOS install with
/// a working keychain backend got a *wrong* answer: told to look at a file
/// that isn't where its token came from. This does not fully re-run
/// `keychain_fallback`'s policy (it still doesn't check whether the fallback
/// file exists before naming it) — just enough to fix the one case where the
/// two disagreed. A full provenance refactor is an explicitly out-of-scope
/// follow-up.
fn describe_credential_store(
    source: &TokenSource,
    is_macos: bool,
    from_keychain: &Result<Option<keychain::OauthCredential>, keychain::KeychainError>,
) -> String {
    match source {
        TokenSource::Keychain => {
            if is_macos || matches!(from_keychain, Ok(Some(_))) {
                "keychain \"Claude Code-credentials\"".to_string()
            } else {
                // The non-macOS fallback `resolve_credential` uses.
                keychain::default_credentials_path()
                    .map(|p| p.display().to_string())
                    .unwrap_or_else(|| "~/.claude/.credentials.json".to_string())
            }
        }
        TokenSource::CredentialsFile(p) => p.display().to_string(),
        other => format!("{other:?}"),
    }
}

/// The 401 returned to the client when the retry arm above did not repair an
/// Anthropic credential this gateway attached. A fresh response, not
/// upstream's headers with a swapped body — same shape as
/// [`openai_error_response`] below: the message is plain text, not
/// upstream's original content-type, and nothing else about the upstream
/// response is worth preserving (its body doesn't survive either).
fn anthropic_auth_error_response(
    source: &TokenSource,
    expired: bool,
    retried: bool,
) -> Response<Body> {
    Response::builder()
        .status(StatusCode::UNAUTHORIZED)
        .header("content-type", "text/plain; charset=utf-8")
        .body(Body::from(anthropic_auth_error_body(
            source, expired, retried,
        )))
        .expect("static error response builds")
}

/// If the inbound request supplies an Anthropic OAuth subscription token
/// (sk-ant-oat*) via either `x-api-key` or `Authorization: Bearer`, return
/// it so the proxy can upgrade it to a fully-disguised Bearer request.
/// Returns None if the inbound auth is a regular API key (sk-ant-api03-*)
/// or absent entirely — pure passthrough in those cases.
fn extract_oauth_shape_token(headers: &HeaderMap) -> Option<String> {
    if let Some(v) = headers.get("x-api-key").and_then(|v| v.to_str().ok())
        && v.contains("sk-ant-oat")
    {
        return Some(v.to_string());
    }
    if let Some(v) = headers.get("authorization").and_then(|v| v.to_str().ok())
        && let Some(rest) = v
            .strip_prefix("Bearer ")
            .or_else(|| v.strip_prefix("bearer "))
        && rest.contains("sk-ant-oat")
    {
        return Some(rest.to_string());
    }
    None
}

/// True if the inbound request already carries a non-empty client
/// credential via `Authorization` or `x-api-key`. Mirrors the Anthropic
/// path's mode-3 rule (any auth header present → passthrough, don't
/// second-guess a client that authenticates itself) rather than inventing a
/// new notion of "already authenticated" for Codex. Unlike `contains_key`,
/// an empty or whitespace-only header value does not count as a credential.
fn has_client_credential(headers: &HeaderMap) -> bool {
    fn non_empty(v: Option<&axum::http::HeaderValue>) -> bool {
        v.and_then(|v| v.to_str().ok())
            .is_some_and(|s| !s.trim().is_empty())
    }
    non_empty(headers.get(header::AUTHORIZATION)) || non_empty(headers.get("x-api-key"))
}

/// Which client sent a request: the first product token of its
/// `user-agent` (`claude-cli/2.1.296 (external, cli)` → `claude-cli`), or
/// `none` when the header is absent — the MUR agent runtime uses a bare
/// reqwest client and sends none. Attribution for the log only; it never
/// changes what is forwarded.
fn client_label(headers: &HeaderMap) -> String {
    let ua = headers
        .get(header::USER_AGENT)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .unwrap_or("");
    let token: String = ua
        .split(|c: char| c == '/' || c.is_whitespace())
        .next()
        .unwrap_or("")
        .chars()
        .take(32)
        .collect();
    if token.is_empty() {
        "none".to_string()
    } else {
        token
    }
}

/// Which MUR agent sent a request: the `x-mur-agent` header the agent runtime
/// adds on loopback calls. Selects the CCR store that request's offloads go
/// to; validated as an agent name before it touches a path
/// (`store_path::agent_store_dir`), so a bad value only means the shared store.
fn agent_label(headers: &HeaderMap) -> Option<String> {
    headers
        .get(mur_compress::store_path::AGENT_HEADER)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

/// Whether this request's tool output may be offloaded: `false` only when the
/// agent runtime said `x-mur-retrievable: 0` — the agent has no way to read an
/// offloaded hash back (#2951), so its tool output is forwarded in full. An
/// absent or unreadable header keeps compression on (Claude Code, older runtimes).
fn may_offload(headers: &HeaderMap) -> bool {
    mur_compress::store_path::may_offload(
        headers
            .get(mur_compress::store_path::RETRIEVABLE_HEADER)
            .and_then(|v| v.to_str().ok()),
    )
}

/// Request headers the gateway never copies upstream: hop-by-hop ones, the
/// two the HTTP client sets itself, `accept-encoding`, `x-mur-agent` and
/// `x-mur-retrievable`.
/// `accept-encoding` is deliberate: reqwest is built without response
/// decompression, so an encoded upstream body would reach the usage tap and
/// the Codex translate path as opaque bytes. Not advertising an encoding
/// makes the upstream send identity, which every client accepts. Responses
/// here are token streams of a few KB; the bandwidth is not worth the blind
/// spot. `x-mur-agent` is for this gateway only — forwarding it would leak
/// the user's agent names to the provider.
fn never_forwarded(name: &HeaderName) -> bool {
    is_hop_by_hop(name)
        || name == "host"
        || name == "content-length"
        || name == header::ACCEPT_ENCODING
        || name == mur_compress::store_path::AGENT_HEADER
        || name == mur_compress::store_path::RETRIEVABLE_HEADER
}

fn is_hop_by_hop(name: &HeaderName) -> bool {
    matches!(
        name.as_str(),
        "connection"
            | "keep-alive"
            | "proxy-authenticate"
            | "proxy-authorization"
            | "te"
            | "trailers"
            | "transfer-encoding"
            | "upgrade"
    )
}

/// An OpenAI-shaped error body. The Codex route's clients are OpenAI
/// clients, so they parse this shape and nothing else.
fn openai_error_response(status: StatusCode, message: &str) -> Response<Body> {
    let body = serde_json::json!({
        "error": {"message": message, "type": "invalid_request_error"}
    });
    Response::builder()
        .status(status)
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .expect("static error response builds")
}

/// An upstream failure on the translated route: `status` and the upstream's
/// own headers (`retry-after` matters on a 429), with an OpenAI-shaped body.
fn translated_error_response(
    status: StatusCode,
    mut headers: HeaderMap,
    message: &str,
    kind: &str,
) -> Response<Body> {
    headers.remove(header::CONTENT_LENGTH);
    headers.remove(header::CONTENT_ENCODING);
    headers.insert(
        header::CONTENT_TYPE,
        axum::http::HeaderValue::from_static("application/json"),
    );
    let body = serde_json::json!({"error": {"message": message, "type": kind}});
    let mut resp = Response::new(Body::from(body.to_string()));
    *resp.status_mut() = status;
    *resp.headers_mut() = headers;
    resp
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hop_by_hop_filter_lowercase() {
        let n = HeaderName::from_static("connection");
        assert!(is_hop_by_hop(&n));
    }

    #[test]
    fn client_label_takes_the_user_agent_product_token() {
        let mut h = HeaderMap::new();
        assert_eq!(client_label(&h), "none");
        h.insert(
            header::USER_AGENT,
            "claude-cli/2.1.296 (external, cli)".parse().unwrap(),
        );
        assert_eq!(client_label(&h), "claude-cli");
        h.insert(header::USER_AGENT, "Mozilla/5.0 (X11)".parse().unwrap());
        assert_eq!(client_label(&h), "Mozilla");
        h.insert(header::USER_AGENT, "   ".parse().unwrap());
        assert_eq!(client_label(&h), "none");
    }

    #[test]
    fn accept_encoding_is_never_forwarded() {
        assert!(never_forwarded(&header::ACCEPT_ENCODING));
        assert!(never_forwarded(&HeaderName::from_static("host")));
        assert!(!never_forwarded(&HeaderName::from_static(
            "anthropic-version"
        )));
        assert!(!never_forwarded(&HeaderName::from_static("accept")));
    }

    #[test]
    fn agent_header_is_never_forwarded() {
        assert!(never_forwarded(&HeaderName::from_static(
            mur_compress::store_path::AGENT_HEADER
        )));
    }

    #[test]
    fn retrievable_header_is_never_forwarded() {
        assert!(never_forwarded(&HeaderName::from_static(
            mur_compress::store_path::RETRIEVABLE_HEADER
        )));
    }

    /// #2951: only an explicit "no route" turns offload off for a request.
    #[test]
    fn only_retrievable_no_skips_offload() {
        let with = |v: &'static str| {
            let mut h = HeaderMap::new();
            h.insert(
                mur_compress::store_path::RETRIEVABLE_HEADER,
                axum::http::HeaderValue::from_static(v),
            );
            h
        };
        assert!(!may_offload(&with(
            mur_compress::store_path::RETRIEVABLE_NO
        )));
        assert!(may_offload(&with(
            mur_compress::store_path::RETRIEVABLE_YES
        )));
        assert!(may_offload(&with("maybe")));
        assert!(may_offload(&HeaderMap::new()));
    }

    #[test]
    fn agent_label_reads_the_trimmed_header() {
        let mut h = HeaderMap::new();
        assert_eq!(agent_label(&h), None);
        h.insert(
            mur_compress::store_path::AGENT_HEADER,
            "  ".parse().unwrap(),
        );
        assert_eq!(agent_label(&h), None);
        h.insert(
            mur_compress::store_path::AGENT_HEADER,
            " coder ".parse().unwrap(),
        );
        assert_eq!(agent_label(&h).as_deref(), Some("coder"));
    }

    #[test]
    fn hop_by_hop_filter_passes_normal() {
        let n = HeaderName::from_static("authorization");
        assert!(!is_hop_by_hop(&n));
        let n = HeaderName::from_static("anthropic-beta");
        assert!(!is_hop_by_hop(&n));
    }

    #[test]
    fn appstate_strips_trailing_slash() {
        let s = AppState::new(
            "https://api.anthropic.com/",
            "https://api.openai.com/",
            "https://generativelanguage.googleapis.com/",
            TokenSource::Disabled,
        )
        .unwrap();
        assert_eq!(s.upstream_anthropic, "https://api.anthropic.com");
        assert_eq!(s.upstream_openai, "https://api.openai.com");
        assert_eq!(
            s.upstream_gemini,
            "https://generativelanguage.googleapis.com"
        );
    }

    #[test]
    fn token_source_static_resolves() {
        let ts = TokenSource::Static(Arc::new("abc".to_string()));
        assert_eq!(ts.resolve().unwrap().as_deref(), Some("abc"));
    }

    #[test]
    fn token_source_disabled_returns_none() {
        let ts = TokenSource::Disabled;
        assert_eq!(ts.resolve().unwrap(), None);
    }

    /// Fix round 1, IMPORTANT 3: `TokenSource::Static` carries a raw token —
    /// the hand-written `Debug` impl above must redact it, matching
    /// `CodexAuth`/`CodexCredential`'s existing redaction tests in
    /// `src/codex.rs` (`debug_redacts_tokens`,
    /// `codex_credential_debug_redacts_secrets`). Non-secret variants are
    /// asserted the other way: `Static`'s payload is the only thing this
    /// type must never leak, not a blanket "hide everything."
    #[test]
    fn token_source_debug_redacts_only_the_secret_variant() {
        let static_dbg = format!(
            "{:?}",
            TokenSource::Static(Arc::new("sk-ant-oat01-realsecret".to_string()))
        );
        assert!(
            !static_dbg.contains("sk-ant-oat01-realsecret"),
            "Static's raw token must never appear in Debug output: {static_dbg}"
        );
        assert!(static_dbg.contains("<redacted>"));

        // Non-secret variants keep showing their payload — an env-var name
        // is not a credential, and losing it from logs/panics would make
        // this type harder to debug for no security benefit.
        let env_dbg = format!("{:?}", TokenSource::EnvVar("ANTHROPIC_API_KEY".to_string()));
        assert!(env_dbg.contains("ANTHROPIC_API_KEY"));

        assert_eq!(format!("{:?}", TokenSource::Keychain), "Keychain");
        assert_eq!(format!("{:?}", TokenSource::Disabled), "Disabled");
    }

    /// Fix round 1, CRITICAL 1 (pure half): pins
    /// `keychain_fallback`'s contract in isolation. On a non-macOS host, a
    /// keychain miss — `Ok(None)` (no entry) or `Err` (no backend at all)
    /// alike — falls back to the credentials-file path when one exists
    /// there, instead of propagating the miss the way the pre-fix,
    /// independently-reimplemented reads at the two call sites did.
    #[test]
    fn keychain_fallback_uses_the_credentials_file_when_keychain_is_unavailable() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("creds.json");
        std::fs::write(
            &path,
            r#"{"claudeAiOauth":{"accessToken":"from-file","expiresAt":42}}"#,
        )
        .unwrap();

        let err = keychain::KeychainError::Backend("no keychain backend available".into());
        let result = keychain_fallback(false, Err(err), Some(path)).unwrap();
        assert_eq!(
            result.map(|c| c.access_token),
            Some("from-file".to_string())
        );
    }

    /// The macOS-branch counterpart: the keychain result is authoritative
    /// and the fallback path is never consulted, even when a fixture file
    /// exists at it — a stale leftover file must not shadow a live macOS
    /// keychain answer of `Ok(None)` (Claude Code genuinely never logged in
    /// on this machine).
    #[test]
    fn keychain_fallback_does_not_consult_the_file_on_macos() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("creds.json");
        std::fs::write(
            &path,
            r#"{"claudeAiOauth":{"accessToken":"must-not-be-used","expiresAt":42}}"#,
        )
        .unwrap();

        let result = keychain_fallback(true, Ok(None), Some(path)).unwrap();
        assert_eq!(result, None);
    }

    /// Task 5, the plan's fourth brush with this exact bug (per the brief):
    /// an error that confidently names the keychain on an install that has
    /// none sends the reader somewhere that doesn't exist. `is_macos` is
    /// explicit (see `describe_credential_store`'s own doc comment)
    /// precisely so both branches are provable here, on whatever OS happens
    /// to run `cargo test`, rather than only by CI's Linux/Windows legs.
    #[test]
    fn describe_credential_store_names_the_keychain_only_on_macos() {
        let macos = describe_credential_store(&TokenSource::Keychain, true, &Ok(None));
        assert!(
            macos.contains("Claude Code-credentials"),
            "macOS install: {macos}"
        );

        // `Err`, not `Ok(None)`: a non-macOS host with no keychain backend at
        // all — the case this test is named for. `Ok(Some(_))` is covered
        // separately below (I1: that case must name the keychain even here).
        let no_backend = Err(keychain::KeychainError::Backend(
            "no keychain backend available".into(),
        ));
        let other = describe_credential_store(&TokenSource::Keychain, false, &no_backend);
        assert!(
            !other.contains("Claude Code-credentials"),
            "non-macOS install must not name a keychain it doesn't have: {other}"
        );
        assert!(
            other.contains(".claude") && other.contains("credentials"),
            "non-macOS install must name the credentials-file path instead: {other}"
        );
    }

    /// I1: `describe_credential_store` must mirror `keychain_fallback`'s
    /// actual decision, not just platform. `keychain_fallback` prefers the
    /// keychain result whenever it resolved to `Ok(Some(_))`, regardless of
    /// `is_macos` — so a non-macOS install with a *working* keychain backend
    /// must be told to look at the keychain, not unconditionally pointed at
    /// the fallback file it never used. Would fail against the old
    /// `is_macos`-only branch, which named the file here unconditionally.
    #[test]
    fn describe_credential_store_prefers_a_resolved_keychain_even_off_macos() {
        let from_keychain = Ok(Some(keychain::OauthCredential {
            access_token: "sk-ant-oat01-test".to_string(),
            expires_at_ms: Some(1_000),
        }));
        let d = describe_credential_store(&TokenSource::Keychain, false, &from_keychain);
        assert!(
            d.contains("Claude Code-credentials"),
            "a resolved non-macOS keychain read must be named, not the fallback file: {d}"
        );
    }

    /// Guards the keychain-read skip in `anthropic_auth_error_body`: on macOS
    /// that function deliberately does NOT read the keychain, because this
    /// branch ignores `from_keychain` there. If the short-circuit is ever
    /// widened so macOS does consult the read, this fails — and the skip has
    /// to go in the same change, or macOS 401s start naming the wrong store.
    #[test]
    fn describe_credential_store_on_macos_ignores_the_keychain_read() {
        let resolved = Ok(Some(keychain::OauthCredential {
            access_token: "sk-ant-oat01-test".to_string(),
            expires_at_ms: Some(1_000),
        }));
        let missing = Ok(None);
        let no_backend = Err(keychain::KeychainError::Backend("no backend".into()));
        let a = describe_credential_store(&TokenSource::Keychain, true, &resolved);
        let b = describe_credential_store(&TokenSource::Keychain, true, &missing);
        let c = describe_credential_store(&TokenSource::Keychain, true, &no_backend);
        assert_eq!(a, b, "macOS answer must not depend on the keychain read");
        assert_eq!(b, c, "macOS answer must not depend on the keychain read");
    }

    #[test]
    fn describe_credential_store_names_the_configured_file_path() {
        let d = describe_credential_store(
            &TokenSource::CredentialsFile("/home/u/.claude/.credentials.json".into()),
            true,      // even a macOS host must defer to the configured file, not the keychain
            &Ok(None), // irrelevant: the CredentialsFile branch never reads it
        );
        assert_eq!(d, "/home/u/.claude/.credentials.json");
    }

    #[test]
    fn codex_token_source_resolves_access_token() {
        let dir = std::env::temp_dir().join("mmg-codex-test");
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("auth.json");
        std::fs::write(
            &p,
            r#"{"auth_mode":"chatgpt","tokens":{"access_token":"fake-access-token","refresh_token":"fake-refresh-token","account_id":"acct-fake"}}"#,
        )
        .unwrap();
        let ts = TokenSource::Codex(p.clone());
        assert_eq!(ts.resolve().unwrap().as_deref(), Some("fake-access-token"));
        // API-key mode must resolve to no token: this generic resolver also
        // feeds the Anthropic disguise path (global
        // MUR_MODEL_GATEWAY_TOKEN_SOURCE=codex), and an OpenAI API key must
        // never be sent to api.anthropic.com as a Claude credential.
        std::fs::write(
            &p,
            r#"{"auth_mode":"apikey","OPENAI_API_KEY":"sk-fake","tokens":null}"#,
        )
        .unwrap();
        assert_eq!(ts.resolve().unwrap(), None);
        std::fs::remove_file(&p).ok();
    }

    #[test]
    fn apikey_upstream_defaults_to_const_and_is_overridable() {
        let s = AppState::new("a", "o", "g", TokenSource::Disabled).unwrap();
        assert_eq!(s.upstream_codex_apikey, DEFAULT_UPSTREAM_CODEX_APIKEY);
        let s2 = s.with_upstream_codex_apikey("http://127.0.0.1:9");
        assert_eq!(s2.upstream_codex_apikey, "http://127.0.0.1:9");
    }

    /// Fix round 3, finding C1 (red against pre-fix code): a client's own
    /// credential getting a 401 on the Codex route must never be eligible
    /// for the refresh-and-retry path. Only a 401 on a credential *this
    /// gateway* attached may trigger it — otherwise a third party's bad key
    /// spends and rotates the user's stored refresh token. This is the pure
    /// guard logic only; the full end-to-end regression (asserting the
    /// token endpoint sees zero hits and auth.json is untouched) lives in
    /// tests/codex.rs, which needs the real Codex OAuth implementation to
    /// be meaningful and so does not run on CI — see that file's
    /// `client_credential_401_does_not_trigger_refresh`.
    #[test]
    fn codex_retry_requires_gateway_supplied_credential() {
        let oauth = codex::CodexCredential::OAuth {
            access_token: "t".into(),
            account_id: None,
        };
        let apikey = codex::CodexCredential::ApiKey { key: "sk".into() };
        assert!(!codex_retry_eligible(
            Provider::Codex,
            reqwest::StatusCode::UNAUTHORIZED,
            None
        ));
        assert!(codex_retry_eligible(
            Provider::Codex,
            reqwest::StatusCode::UNAUTHORIZED,
            Some(&oauth)
        ));
        // API-key 401 is a rejected key — no refresh token to redeem, never retried.
        assert!(!codex_retry_eligible(
            Provider::Codex,
            reqwest::StatusCode::UNAUTHORIZED,
            Some(&apikey)
        ));
        // Sanity: the other conjuncts still matter on their own.
        assert!(!codex_retry_eligible(
            Provider::Anthropic,
            reqwest::StatusCode::UNAUTHORIZED,
            Some(&oauth)
        ));
        assert!(!codex_retry_eligible(
            Provider::Codex,
            reqwest::StatusCode::OK,
            Some(&oauth)
        ));
    }

    #[test]
    fn detect_provider_anthropic() {
        assert_eq!(detect_provider("/v1/messages"), Provider::Anthropic);
        assert_eq!(
            detect_provider("/v1/messages?beta=true"),
            Provider::Anthropic
        );
        assert_eq!(
            detect_provider("/v1/messages/count_tokens"),
            Provider::Anthropic
        );
    }

    #[test]
    fn detect_provider_openai() {
        assert_eq!(detect_provider("/v1/chat/completions"), Provider::OpenAI);
        assert_eq!(
            detect_provider("/v1/chat/completions?stream=true"),
            Provider::OpenAI
        );
        assert_eq!(detect_provider("/v1/embeddings"), Provider::OpenAI);
        assert_eq!(detect_provider("/v1/images/generations"), Provider::OpenAI);
    }

    #[test]
    fn detect_provider_gemini() {
        assert_eq!(
            detect_provider("/v1beta/models/gemini-2.5-flash:generateContent"),
            Provider::Gemini
        );
        assert_eq!(
            detect_provider("/v1beta/models/gemini-2.5-flash:streamGenerateContent"),
            Provider::Gemini
        );
    }

    #[test]
    fn dot_segments_are_detected_plain_and_encoded() {
        for p in [
            "/v1/responses/../x",
            "/v1/responses/..",
            "/v1/./messages",
            "/v1/responses/%2e%2e/me",
            "/v1/responses/%2E./me",
            "/v1/responses/..%2fme",
            "/v1/responses/..\\me",
        ] {
            assert!(has_dot_segment(p), "{p}");
        }
        for p in [
            "/v1/messages",
            "/v1beta/models/gemini-2.5-flash:generateContent",
            "/v1/files/a..b",
            "/v1/files/.hidden",
            "/v1/files/100%",
        ] {
            assert!(!has_dot_segment(p), "{p}");
        }
    }

    #[test]
    fn unlisted_paths_follow_the_credential() {
        let with = |name: &'static str, value: &'static str| {
            let mut h = HeaderMap::new();
            h.insert(name, value.parse().unwrap());
            h
        };
        let openai = with("authorization", "Bearer sk-proj-abc");
        let anthropic = with("x-api-key", "sk-ant-api03-abc");
        let gemini = with("x-goog-api-key", "abc");
        for path in ["/v1/models", "/v1/files", "/v1/unknown"] {
            assert_eq!(detect_provider_for(path, &openai), Provider::OpenAI);
            assert_eq!(detect_provider_for(path, &anthropic), Provider::Anthropic);
            assert_eq!(detect_provider_for(path, &gemini), Provider::Gemini);
        }
        // A path that names its provider is not overridden by the credential.
        assert_eq!(
            detect_provider_for("/v1/messages", &openai),
            Provider::Anthropic
        );
        assert_eq!(
            credential_owner(&openai),
            None,
            "a bare sk- key names nobody"
        );
        assert_eq!(credential_owner(&anthropic), Some(Provider::Anthropic));
        assert_eq!(credential_owner(&gemini), Some(Provider::Gemini));
    }

    #[test]
    fn detect_provider_fallback() {
        assert_eq!(detect_provider("/"), Provider::Anthropic);
        assert_eq!(detect_provider("/v1/unknown"), Provider::Anthropic);
        // /v1/models is ambiguous (both Anthropic and OpenAI expose it);
        // deliberate fallback to Anthropic default.
        assert_eq!(detect_provider("/v1/models"), Provider::Anthropic);
    }

    #[test]
    fn detect_provider_boundary_prefixes() {
        // Paths that look like OpenAI prefixes but aren't must not match.
        assert_eq!(detect_provider("/v1/images-tools"), Provider::Anthropic);
        assert_eq!(detect_provider("/v1/files-legacy"), Provider::Anthropic);
        assert_eq!(detect_provider("/v1/threads-v2"), Provider::Anthropic);
        assert_eq!(detect_provider("/v1/assistants-old"), Provider::Anthropic);
        assert_eq!(
            detect_provider("/v1/embeddings-legacy"),
            Provider::Anthropic
        );
        // Everything under Gemini's own `v1beta` segment is Gemini's, but
        // the segment itself must match whole.
        assert_eq!(detect_provider("/v1beta/models-config"), Provider::Gemini);
        assert_eq!(detect_provider("/v1beta/files"), Provider::Gemini);
        assert_eq!(detect_provider("/upload/v1beta/files"), Provider::Gemini);
        assert_eq!(detect_provider("/v1betaX/models"), Provider::Anthropic);
    }

    #[test]
    fn upstream_for_resolves_correctly() {
        let s = AppState::new(
            "https://api.anthropic.com",
            "https://api.openai.com",
            "https://generativelanguage.googleapis.com",
            TokenSource::Disabled,
        )
        .unwrap();
        assert_eq!(
            s.upstream_for(Provider::Anthropic),
            "https://api.anthropic.com"
        );
        assert_eq!(s.upstream_for(Provider::OpenAI), "https://api.openai.com");
        assert_eq!(
            s.upstream_for(Provider::Gemini),
            "https://generativelanguage.googleapis.com"
        );
    }

    #[test]
    fn detects_codex_provider() {
        assert_eq!(detect_provider("/v1/responses"), Provider::Codex);
        assert_eq!(
            detect_provider("/v1/responses?stream=true"),
            Provider::Codex
        );
        assert_eq!(detect_provider("/v1/messages"), Provider::Anthropic);
        // Unrecognised paths still fall back to Anthropic.
        assert_eq!(detect_provider("/v1/responsesX"), Provider::Anthropic);
    }

    #[test]
    fn codex_target_path_strips_v1() {
        assert_eq!(codex_target_path("/v1/responses"), "/responses");
        assert_eq!(
            codex_target_path("/v1/responses?stream=true"),
            "/responses?stream=true"
        );
        // Defensive: a path that somehow lacks the prefix is passed through.
        assert_eq!(codex_target_path("/responses"), "/responses");
    }

    #[test]
    fn codex_translate_path_targets_responses() {
        // A translated request goes to /responses regardless of its inbound path.
        assert_eq!(
            codex_target_path("/codex/v1/chat/completions"),
            "/responses"
        );
        assert_eq!(
            codex_target_path("/codex/v1/chat/completions?stream=true"),
            "/responses"
        );
        // Stage 1's behaviour is unchanged.
        assert_eq!(codex_target_path("/v1/responses"), "/responses");
        assert_eq!(
            codex_target_path("/v1/responses?stream=true"),
            "/responses?stream=true"
        );
    }

    #[test]
    fn upstream_for_resolves_codex() {
        let s = AppState::new(
            "https://a.test",
            "https://o.test",
            "https://g.test",
            TokenSource::Disabled,
        )
        .unwrap();
        assert_eq!(s.upstream_for(Provider::Codex), DEFAULT_UPSTREAM_CODEX);
    }

    #[test]
    fn token_source_for_picks_per_provider() {
        let s = AppState::new(
            "https://a.test",
            "https://o.test",
            "https://g.test",
            TokenSource::Disabled,
        )
        .unwrap()
        .with_token_source_codex(TokenSource::Static(Arc::new("codex-tok".to_string())));
        // Anthropic keeps the global source; Codex gets its own.
        assert!(matches!(
            s.token_source_for(Provider::Anthropic),
            TokenSource::Disabled
        ));
        assert_eq!(
            s.token_source_for(Provider::Codex)
                .resolve()
                .unwrap()
                .as_deref(),
            Some("codex-tok")
        );
    }

    /// I2: `which_claude` used to accept any `is_file()` match regardless of
    /// permissions — a stale or permission-stripped `claude` left earlier on
    /// PATH would shadow a perfectly good one later on PATH, so `cc_version`
    /// would fall back to a stub version string on every request. Two PATH
    /// entries, in order: a non-executable `claude` first, an executable one
    /// second — proving this is a skip-and-continue past the bad entry, not
    /// merely "reject a lone bad file" (which a stricter-but-still-wrong
    /// early return could also satisfy).
    #[cfg(unix)]
    #[test]
    fn which_claude_skips_a_non_executable_file_in_favor_of_an_executable_one() {
        use std::os::unix::fs::PermissionsExt;

        let dir_a = tempfile::tempdir().unwrap();
        let unusable = dir_a.path().join("claude");
        std::fs::write(&unusable, "").unwrap();
        std::fs::set_permissions(&unusable, std::fs::Permissions::from_mode(0o644)).unwrap();

        let dir_b = tempfile::tempdir().unwrap();
        let usable = dir_b.path().join("claude");
        std::fs::write(&usable, "").unwrap();
        std::fs::set_permissions(&usable, std::fs::Permissions::from_mode(0o755)).unwrap();

        let path = std::env::join_paths([dir_a.path(), dir_b.path()]).unwrap();
        temp_env::with_var("PATH", Some(path), || {
            assert_eq!(
                which_claude(),
                Some(usable.clone()),
                "a non-executable claude earlier on PATH must be skipped in \
                 favor of an executable one later on PATH — not returned, and \
                 not treated as though PATH had no claude at all"
            );
        });
    }

    /// The production bug: launchd hands a service
    /// `/usr/bin:/bin:/usr/sbin:/sbin`, so a `claude` in `~/.local/bin` is
    /// invisible to a PATH-only lookup. Delegated refresh and cc_version
    /// detection were both inert on every service install because of it.
    #[cfg(unix)]
    #[test]
    fn which_claude_finds_a_binary_that_is_not_on_path_at_all() {
        use std::os::unix::fs::PermissionsExt;
        let fallback = tempfile::tempdir().unwrap();
        let bin = fallback.path().join("claude");
        std::fs::write(&bin, "").unwrap();
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();

        // A PATH with no claude on it — the launchd shape.
        let empty = tempfile::tempdir().unwrap();
        let path = std::env::join_paths([empty.path()]).unwrap();

        assert_eq!(
            which_claude_in(Some(path), &[fallback.path().to_path_buf()]),
            Some(bin),
            "a claude outside PATH must still be found — this is the whole bug"
        );
    }

    /// PATH keeps priority. An operator who put a specific `claude` on the
    /// service's PATH means that one; a fallback silently overriding it would
    /// be a worse bug than the one being fixed.
    #[cfg(unix)]
    #[test]
    fn which_claude_prefers_path_over_the_fallback_directories() {
        use std::os::unix::fs::PermissionsExt;
        let on_path = tempfile::tempdir().unwrap();
        let wanted = on_path.path().join("claude");
        std::fs::write(&wanted, "").unwrap();
        std::fs::set_permissions(&wanted, std::fs::Permissions::from_mode(0o755)).unwrap();

        let fallback = tempfile::tempdir().unwrap();
        let other = fallback.path().join("claude");
        std::fs::write(&other, "").unwrap();
        std::fs::set_permissions(&other, std::fs::Permissions::from_mode(0o755)).unwrap();

        let path = std::env::join_paths([on_path.path()]).unwrap();
        assert_eq!(
            which_claude_in(Some(path), &[fallback.path().to_path_buf()]),
            Some(wanted)
        );
    }

    /// An unset PATH must not abort the search. The old code started with
    /// `std::env::var_os("PATH")?`, so a service with no PATH at all found
    /// nothing even when claude sat in a standard location.
    #[cfg(unix)]
    #[test]
    fn which_claude_still_searches_fallbacks_when_path_is_unset() {
        use std::os::unix::fs::PermissionsExt;
        let fallback = tempfile::tempdir().unwrap();
        let bin = fallback.path().join("claude");
        std::fs::write(&bin, "").unwrap();
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();

        assert_eq!(
            which_claude_in(None, &[fallback.path().to_path_buf()]),
            Some(bin)
        );
    }

    #[test]
    fn claude_fallback_dirs_covers_the_real_install_locations() {
        let home = std::path::Path::new("/home/u");
        let dirs = claude_fallback_dirs(Some(home));
        assert!(dirs.contains(&home.join(".local/bin")), "{dirs:?}");
        assert!(dirs.contains(&home.join(".claude/local")), "{dirs:?}");
        assert!(
            dirs.contains(&std::path::PathBuf::from("/opt/homebrew/bin")),
            "{dirs:?}"
        );
        // Must not panic or produce home-relative junk when there is no home.
        assert!(!claude_fallback_dirs(None).is_empty());
    }

    /// The Windows lookup used to be impossible to satisfy: `which_claude`
    /// joined a bare `claude`, but npm installs the CLI as `claude.cmd` and a
    /// native build is `claude.exe`. Delegated refresh was inert on every
    /// Windows install. Runs on every platform because `claude_names` takes
    /// PATHEXT as an argument.
    #[test]
    fn claude_names_searches_pathext_on_windows_and_nothing_on_unix() {
        assert_eq!(
            claude_names(None),
            ["claude"],
            "unix resolves a bare command name with no extension search"
        );

        assert_eq!(
            claude_names(Some(DEFAULT_PATHEXT)),
            [
                "claude.com",
                "claude.exe",
                "claude.bat",
                "claude.cmd",
                "claude"
            ],
            "PATHEXT order is the resolution order, lowercased to match the \
             installed shim; the extension-less name goes LAST so npm's \
             unrunnable `claude` shell script cannot shadow `claude.cmd` in \
             the same directory"
        );

        assert_eq!(
            claude_names(Some(".EXE;;junk;.CMD")),
            ["claude.exe", "claude.cmd", "claude"],
            "empty and non-dot PATHEXT entries are skipped rather than \
             producing a `claudejunk` candidate"
        );
    }
}

#[cfg(test)]
mod usage_tap_tests {
    use super::*;

    const START: &str = r#"event: message_start
data: {"type":"message_start","message":{"id":"m","model":"claude-sonnet-5-5","usage":{"input_tokens":12,"cache_creation_input_tokens":300,"cache_read_input_tokens":45000,"cache_creation":{"ephemeral_5m_input_tokens":100,"ephemeral_1h_input_tokens":200},"output_tokens":1}}}

"#;

    #[test]
    fn sse_message_start_yields_usage() {
        match usage_from_sse(START.as_bytes()) {
            SseScan::Found(u) => assert_eq!(
                u,
                UpstreamUsage {
                    input_tokens: 12,
                    cache_read_input_tokens: 45000,
                    cache_creation_input_tokens: 300,
                    id: Some("m".into()),
                    model: Some("claude-sonnet-5-5".into()),
                    ephemeral_5m: Some(100),
                    ephemeral_1h: Some(200),
                }
            ),
            _ => panic!("expected usage"),
        }
    }

    #[test]
    fn sse_frame_split_across_chunks_is_pending_until_terminated() {
        let cut = START.find("cache_read").unwrap();
        assert!(matches!(
            usage_from_sse(&START.as_bytes()[..cut]),
            SseScan::Pending
        ));
        // Terminated but truncated JSON: not retried forever, reported absent.
        let mut broken = START.as_bytes()[..cut].to_vec();
        broken.push(b'\n');
        assert!(matches!(usage_from_sse(&broken), SseScan::Absent));
    }

    #[test]
    fn sse_first_frame_not_message_start_is_absent() {
        let err = b"event: error\ndata: {\"type\":\"error\",\"error\":{}}\n\n";
        assert!(matches!(usage_from_sse(err), SseScan::Absent));
    }

    #[test]
    fn json_body_usage_is_read_from_root() {
        let v: serde_json::Value = serde_json::from_str(
            r#"{"id":"m","content":[],"usage":{"input_tokens":5,"cache_read_input_tokens":7}}"#,
        )
        .unwrap();
        assert_eq!(
            UpstreamUsage::from_container(&v).unwrap(),
            UpstreamUsage {
                input_tokens: 5,
                cache_read_input_tokens: 7,
                cache_creation_input_tokens: 0,
                id: Some("m".into()),
                ..Default::default()
            }
        );
        assert!(UpstreamUsage::from_container(&serde_json::json!({"id": "m"})).is_none());
        // the split object present but a side missing: that side is 0, not absent
        let v: serde_json::Value = serde_json::from_str(
            r#"{"usage":{"input_tokens":1,"cache_creation":{"ephemeral_1h_input_tokens":9}}}"#,
        )
        .unwrap();
        let u = UpstreamUsage::from_container(&v).unwrap();
        assert_eq!((u.ephemeral_5m, u.ephemeral_1h), (Some(0), Some(9)));
    }

    const TRACE_BODY: &[u8] = br#"{"model":"m","tools":[{"name":"t","input_schema":{"type":"object"}}],"system":[{"type":"text","text":"s","cache_control":{"type":"ephemeral"}}],"messages":[]}"#;

    #[tokio::test]
    async fn tap_marks_the_entry_readable_on_the_first_chunk_and_hands_over_usage() {
        use futures_util::StreamExt;
        let tracker = Arc::new(cache_trace::Tracker::new());
        let now = std::time::Instant::now();
        let mut guard = cache_trace::on_send(&tracker, "t", TRACE_BODY, false, now).unwrap();
        guard.set_status(200, true);
        // before any chunk: a second send sees a pending writer, nothing readable
        let peek = cache_trace::on_send(&tracker, "t", TRACE_BODY, false, now).unwrap();
        let p = peek.trace().clone();
        assert_eq!((p.inflight_same_prefix, p.prefix_ttl_left_ms), (1, None));
        drop(peek);
        let chunks: Vec<Result<axum::body::Bytes, reqwest::Error>> =
            vec![Ok(axum::body::Bytes::from(START))];
        let mut tap = UsageTap::new(
            futures_util::stream::iter(chunks),
            true,
            true,
            "t".into(),
            Some(guard),
        );
        assert!(tap.next().await.is_some());
        let after = cache_trace::on_send(&tracker, "t", TRACE_BODY, false, now).unwrap();
        let a = after.trace().clone();
        assert_eq!(
            a.inflight_same_prefix, 0,
            "begun released the pending count"
        );
        assert!(
            a.prefix_ttl_left_ms.is_some_and(|ms| ms > 299_000),
            "readable for the writer's 5m: {:?}",
            a.prefix_ttl_left_ms
        );
        assert!(tap.next().await.is_none());
    }

    #[tokio::test]
    async fn a_tap_dropped_before_its_first_chunk_abandons_without_readability() {
        let tracker = Arc::new(cache_trace::Tracker::new());
        let now = std::time::Instant::now();
        let mut guard = cache_trace::on_send(&tracker, "t", TRACE_BODY, false, now).unwrap();
        guard.set_status(200, true);
        let chunks: Vec<Result<axum::body::Bytes, reqwest::Error>> = Vec::new();
        let tap = UsageTap::new(
            futures_util::stream::iter(chunks),
            true,
            true,
            "t".into(),
            Some(guard),
        );
        drop(tap);
        let next = cache_trace::on_send(&tracker, "t", TRACE_BODY, false, now).unwrap();
        let n = next.trace().clone();
        assert_eq!(
            (
                n.inflight_same_prefix,
                n.prefix_ttl_left_ms,
                n.prefix_seen_ago_ms
            ),
            (0, None, None),
            "the only send never began and was abandoned, so its key is gone"
        );
    }
}
