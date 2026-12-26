use anyhow::Context;
use clap::{Parser, Subcommand};
use mur_model_gateway::{
    AppState, DEFAULT_BIND, DEFAULT_QUEUE_TIMEOUT, DEFAULT_UPSTREAM_ANTHROPIC,
    DEFAULT_UPSTREAM_CODEX, DEFAULT_UPSTREAM_GEMINI, DEFAULT_UPSTREAM_OPENAI, TokenSource,
    build_router_with_guard, host_guard, install,
};
use std::net::SocketAddr;
use std::time::Duration;

#[derive(Parser)]
#[command(
    name = "mur-model-gateway",
    about = "Multi-provider LLM API reverse proxy (Anthropic / OpenAI / Gemini / Codex) with Claude Code disguise layer",
    version
)]
struct Cli {
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    /// Run the proxy in the foreground (default).
    Serve,
    /// Write the platform-specific service descriptor.
    Install {
        /// Bake MUR_MODEL_GATEWAY_COMPRESS=1 into the service (wire-level tool_result compression).
        #[arg(long, conflicts_with = "no_compress")]
        compress: bool,
        /// Force compression off, even if MUR_MODEL_GATEWAY_COMPRESS=1 is set in the environment.
        #[arg(long)]
        no_compress: bool,
        /// Bake MUR_MODEL_GATEWAY_TOKEN_SOURCE into the service
        /// (keychain | off | env:VAR | file | file:/path/to/credentials.json).
        #[arg(long)]
        token_source: Option<String>,
        /// Bake MUR_MODEL_GATEWAY_TOKEN_SOURCE_CODEX into the service — credential
        /// source for the `/v1/responses` route (codex | off | env:VAR). Defaults
        /// to `codex` (reads `~/.codex/auth.json`) at runtime when unset.
        #[arg(long)]
        token_source_codex: Option<String>,
        /// Bake MUR_MODEL_GATEWAY_BIND into the service (e.g. 127.0.0.1:9099).
        #[arg(long)]
        bind: Option<String>,
        /// Bake MUR_MODEL_GATEWAY_UPSTREAM into the service.
        #[arg(long)]
        upstream: Option<String>,
        /// Linux only: install a system-level unit (/etc/systemd/system) with
        /// EnvironmentFile=/etc/mur-model-gateway.env — starts at boot without a login
        /// session. Requires root for the /etc writes.
        #[arg(long)]
        system: bool,
    },
    /// Remove the platform-specific service descriptor.
    Uninstall,
    /// Print install paths and presence status.
    Status,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    init_tracing();

    let cli = Cli::parse();
    match cli.command.unwrap_or(Command::Serve) {
        Command::Serve => serve().await,
        Command::Install {
            compress,
            no_compress,
            token_source,
            token_source_codex,
            bind,
            upstream,
            system,
        } => {
            if let Some(spec) = &token_source {
                // Fail at install time, not first service start.
                parse_token_source(spec)
                    .with_context(|| format!("invalid --token-source {spec}"))?;
            }
            if let Some(spec) = &token_source_codex {
                parse_token_source_codex(spec)
                    .with_context(|| format!("invalid --token-source-codex {spec}"))?;
            }
            install::install(install::InstallOpts {
                compress: if compress {
                    Some(true)
                } else if no_compress {
                    Some(false)
                } else {
                    None // fall back to MUR_MODEL_GATEWAY_COMPRESS env sniff
                },
                token_source,
                token_source_codex,
                bind,
                upstream,
                system,
            })
        }
        Command::Uninstall => install::uninstall(),
        Command::Status => install::status(),
    }
}

/// `MUR_MODEL_GATEWAY_MAX_CONCURRENCY` → per-provider cap. `None` means
/// unlimited (today's behaviour). `0` and unparsable values also mean
/// unlimited — never "some default cap" — but say so, because a silently
/// ignored knob is how the 2026-09-09 fleet pile-up went unexplained.
fn parse_max_concurrency(raw: Option<&str>) -> Option<usize> {
    let raw = raw?;
    match raw.trim().parse::<usize>() {
        Ok(n) if n > 0 => Some(n),
        _ => {
            tracing::warn!(
                value = raw,
                "MUR_MODEL_GATEWAY_MAX_CONCURRENCY must be a positive integer; leaving the cap unlimited"
            );
            None
        }
    }
}

/// `MUR_MODEL_GATEWAY_QUEUE_TIMEOUT_SECS` → bounded permit wait. Unset,
/// `0`, or unparsable → `DEFAULT_QUEUE_TIMEOUT` (30s), with a warning for
/// the latter two.
fn parse_queue_timeout(raw: Option<&str>) -> Duration {
    let Some(raw) = raw else {
        return DEFAULT_QUEUE_TIMEOUT;
    };
    match raw.trim().parse::<u64>() {
        Ok(secs) if secs > 0 => Duration::from_secs(secs),
        _ => {
            tracing::warn!(
                value = raw,
                default_secs = DEFAULT_QUEUE_TIMEOUT.as_secs(),
                "MUR_MODEL_GATEWAY_QUEUE_TIMEOUT_SECS must be a positive integer; using the default"
            );
            DEFAULT_QUEUE_TIMEOUT
        }
    }
}

fn init_tracing() {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| {
                tracing_subscriber::EnvFilter::new("info,mur_model_gateway=debug")
            }),
        )
        .init();
}

async fn serve() -> anyhow::Result<()> {
    let bind: SocketAddr = std::env::var("MUR_MODEL_GATEWAY_BIND")
        .unwrap_or_else(|_| DEFAULT_BIND.to_string())
        .parse()
        .context("invalid MUR_MODEL_GATEWAY_BIND")?;
    let upstream_anthropic = resolve_upstream(
        "MUR_MODEL_GATEWAY_UPSTREAM_ANTHROPIC",
        DEFAULT_UPSTREAM_ANTHROPIC,
    );
    let upstream_openai =
        resolve_upstream("MUR_MODEL_GATEWAY_UPSTREAM_OPENAI", DEFAULT_UPSTREAM_OPENAI);
    let upstream_gemini =
        resolve_upstream("MUR_MODEL_GATEWAY_UPSTREAM_GEMINI", DEFAULT_UPSTREAM_GEMINI);
    let upstream_codex =
        resolve_upstream("MUR_MODEL_GATEWAY_UPSTREAM_CODEX", DEFAULT_UPSTREAM_CODEX);

    let token_source = parse_token_source(
        &std::env::var("MUR_MODEL_GATEWAY_TOKEN_SOURCE").unwrap_or_else(|_| "keychain".to_string()),
    )
    .context("invalid MUR_MODEL_GATEWAY_TOKEN_SOURCE")?;
    mur_model_gateway::oauth_keepalive::spawn_if_enabled(token_source.clone());

    let mut state = AppState::new(
        &upstream_anthropic,
        &upstream_openai,
        &upstream_gemini,
        token_source,
    )?
    // Fix round 1, finding 6: `AppState::new`/`with_version` default
    // `token_source_codex` to `Disabled`. This explicit call is what wires
    // an unconfigured gateway to the user's real `~/.codex/auth.json` —
    // production-only, deliberately not part of the constructor itself.
    .with_default_codex_source()
    .with_upstream_codex(&upstream_codex);
    if let Ok(spec) = std::env::var("MUR_MODEL_GATEWAY_TOKEN_SOURCE_CODEX") {
        state.token_source_codex = parse_token_source_codex(&spec)
            .context("invalid MUR_MODEL_GATEWAY_TOKEN_SOURCE_CODEX")?;
    }
    let max_concurrency_raw = std::env::var("MUR_MODEL_GATEWAY_MAX_CONCURRENCY").ok();
    let queue_timeout_raw = std::env::var("MUR_MODEL_GATEWAY_QUEUE_TIMEOUT_SECS").ok();
    let max_concurrency = parse_max_concurrency(max_concurrency_raw.as_deref());
    let queue_timeout = parse_queue_timeout(queue_timeout_raw.as_deref());
    state = state.with_queue_timeout(queue_timeout);
    if let Some(n) = max_concurrency {
        state = state.with_max_concurrency(n);
    }
    // The gateway injects the user's own subscription credential into any
    // request that arrives without auth, so a non-loopback bind hands that
    // credential to the whole network. Refuse unless the operator says so.
    let loopback = host_guard::is_loopback_bind(&bind);
    let allow_remote = std::env::var("MUR_MODEL_GATEWAY_ALLOW_REMOTE")
        .is_ok_and(|v| matches!(v.trim(), "1" | "true" | "yes"));
    if !loopback && !allow_remote {
        anyhow::bail!(
            "MUR_MODEL_GATEWAY_BIND={bind} is not a loopback address: anyone who can reach it \
             could spend your Claude/Codex subscription. Bind 127.0.0.1, or set \
             MUR_MODEL_GATEWAY_ALLOW_REMOTE=1 if you really mean it."
        );
    }
    if !loopback {
        tracing::warn!(addr = %bind, "non-loopback bind: Host/Origin guard disabled, credentials are exposed to the network");
    }
    let app = build_router_with_guard(state, loopback);

    let listener = tokio::net::TcpListener::bind(bind)
        .await
        .with_context(|| format!("bind {bind}"))?;
    tracing::info!(
        addr = %bind,
        upstream_anthropic = %upstream_anthropic,
        upstream_openai = %upstream_openai,
        upstream_gemini = %upstream_gemini,
        upstream_codex = %upstream_codex,
        max_concurrency = ?max_concurrency,
        queue_timeout_secs = queue_timeout.as_secs(),
        "mur-model-gateway listening"
    );

    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown_signal())
        .await
        .context("axum serve")?;
    Ok(())
}

/// Parse a token-source spec for the Anthropic route:
/// `keychain` (default) | `off`/`disabled` | `env:VAR` | `file` | `file:/path`.
///
/// `codex` is refused: it reads the ChatGPT token Codex CLI stores, and as
/// this route's source that token was sent to Anthropic.
fn parse_token_source(spec: &str) -> anyhow::Result<TokenSource> {
    match spec {
        "off" | "disabled" => Ok(TokenSource::Disabled),
        "keychain" => Ok(TokenSource::Keychain),
        "file" => mur_model_gateway::keychain::default_credentials_path()
            .map(TokenSource::CredentialsFile)
            .ok_or_else(|| anyhow::anyhow!("cannot resolve home dir for default credentials path")),
        "codex" => anyhow::bail!(
            "`codex` reads a ChatGPT credential, which must not be sent to Anthropic; \
             set it with MUR_MODEL_GATEWAY_TOKEN_SOURCE_CODEX / --token-source-codex instead \
             (it is already the default there)"
        ),
        _ => {
            if let Some(var) = spec.strip_prefix("env:") {
                Ok(TokenSource::EnvVar(var.to_string()))
            } else if let Some(path) = spec.strip_prefix("file:") {
                Ok(TokenSource::CredentialsFile(path.into()))
            } else {
                anyhow::bail!(
                    "invalid token source {spec} (expected: keychain | off | env:VAR | file | file:/path)"
                )
            }
        }
    }
}

/// Parse a token-source spec for the Codex route: `codex` (default) |
/// `off`/`disabled` | `env:VAR`. `keychain` and `file`/`file:` are refused:
/// they read Claude Code's Anthropic credential, which would be sent to
/// chatgpt.com.
fn parse_token_source_codex(spec: &str) -> anyhow::Result<TokenSource> {
    if spec == "codex" {
        return mur_model_gateway::codex::default_auth_path()
            .map(TokenSource::Codex)
            .ok_or_else(|| anyhow::anyhow!("cannot resolve home dir for default codex auth path"));
    }
    match parse_token_source(spec) {
        Ok(ts @ (TokenSource::Disabled | TokenSource::EnvVar(_))) => Ok(ts),
        _ => anyhow::bail!(
            "invalid Codex token source {spec} (expected: codex | off | env:VAR — \
             keychain/file read Claude Code's Anthropic credential, not a Codex one)"
        ),
    }
}

/// Resolve an upstream URL: provider-specific var → generic MUR_MODEL_GATEWAY_UPSTREAM → default.
fn resolve_upstream(provider_var: &str, default: &str) -> String {
    std::env::var(provider_var)
        .or_else(|_| std::env::var("MUR_MODEL_GATEWAY_UPSTREAM"))
        .unwrap_or_else(|_| default.to_string())
}

/// Resolves on Ctrl-C or, on Unix, SIGTERM — the signal launchd
/// (`kickstart -k`, `bootout`) and systemd send to stop the service. Without
/// the SIGTERM arm the default action killed the process mid-request.
async fn shutdown_signal() {
    #[cfg(unix)]
    let term = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut s) => {
                s.recv().await;
                "SIGTERM"
            }
            Err(e) => {
                tracing::warn!(error = %e, "cannot listen for SIGTERM; Ctrl-C only");
                std::future::pending().await
            }
        }
    };
    #[cfg(not(unix))]
    let term = std::future::pending::<&str>();

    let which = tokio::select! {
        _ = tokio::signal::ctrl_c() => "SIGINT",
        s = term => s,
    };
    tracing::info!(signal = which, "shutdown signal");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn token_source_parses_all_specs() {
        assert!(matches!(
            parse_token_source("keychain").unwrap(),
            TokenSource::Keychain
        ));
        assert!(matches!(
            parse_token_source("off").unwrap(),
            TokenSource::Disabled
        ));
        assert!(matches!(
            parse_token_source("disabled").unwrap(),
            TokenSource::Disabled
        ));
        match parse_token_source("env:MY_TOKEN").unwrap() {
            TokenSource::EnvVar(v) => assert_eq!(v, "MY_TOKEN"),
            _ => panic!("expected EnvVar"),
        }
        match parse_token_source("file:/opt/creds.json").unwrap() {
            TokenSource::CredentialsFile(p) => {
                assert_eq!(p, std::path::PathBuf::from("/opt/creds.json"))
            }
            _ => panic!("expected CredentialsFile"),
        }
        match parse_token_source("file").unwrap() {
            TokenSource::CredentialsFile(p) => {
                assert!(p.ends_with(".claude/.credentials.json"))
            }
            _ => panic!("expected CredentialsFile"),
        }
    }

    /// `codex` as the Anthropic route's source sent the ChatGPT token to
    /// Anthropic. It is a startup (and install-time) error now.
    #[test]
    fn token_source_rejects_codex_on_the_anthropic_route() {
        let err = parse_token_source("codex").unwrap_err().to_string();
        assert!(err.contains("TOKEN_SOURCE_CODEX"), "{err}");
        match parse_token_source_codex("codex").unwrap() {
            TokenSource::Codex(p) => assert!(p.ends_with(".codex/auth.json")),
            _ => panic!("expected Codex"),
        }
        assert!(parse_token_source_codex("vault").is_err());
    }

    #[test]
    fn token_source_rejects_unknown() {
        assert!(parse_token_source("vault").is_err());
        assert!(parse_token_source("").is_err());
    }

    /// Fix round 3, finding I1: `keychain` and `file`/`file:` resolve to
    /// Claude Code's Anthropic OAuth credential, which is meaningless (and
    /// dangerous — it would be sent to chatgpt.com) as a Codex credential.
    /// The Codex-specific parser must reject them even though the generic
    /// one accepts them.
    #[test]
    fn token_source_codex_rejects_anthropic_only_specs() {
        assert!(parse_token_source_codex("keychain").is_err());
        assert!(parse_token_source_codex("file").is_err());
        assert!(parse_token_source_codex("file:/opt/creds.json").is_err());
    }

    #[test]
    fn token_source_codex_accepts_documented_specs() {
        assert!(matches!(
            parse_token_source_codex("codex").unwrap(),
            TokenSource::Codex(_)
        ));
        assert!(matches!(
            parse_token_source_codex("off").unwrap(),
            TokenSource::Disabled
        ));
        assert!(matches!(
            parse_token_source_codex("disabled").unwrap(),
            TokenSource::Disabled
        ));
        match parse_token_source_codex("env:MY_TOKEN").unwrap() {
            TokenSource::EnvVar(v) => assert_eq!(v, "MY_TOKEN"),
            _ => panic!("expected EnvVar"),
        }
    }
}

#[cfg(test)]
mod concurrency_env_tests {
    use super::*;

    #[test]
    fn max_concurrency_unset_is_none() {
        assert_eq!(parse_max_concurrency(None), None);
    }

    #[test]
    fn max_concurrency_positive_parses() {
        assert_eq!(parse_max_concurrency(Some("3")), Some(3));
    }

    #[test]
    fn max_concurrency_zero_is_none() {
        assert_eq!(parse_max_concurrency(Some("0")), None);
    }

    #[test]
    fn max_concurrency_garbage_is_none() {
        assert_eq!(parse_max_concurrency(Some("lots")), None);
        assert_eq!(parse_max_concurrency(Some("")), None);
        assert_eq!(parse_max_concurrency(Some("-2")), None);
    }

    #[test]
    fn queue_timeout_unset_is_default() {
        assert_eq!(parse_queue_timeout(None), DEFAULT_QUEUE_TIMEOUT);
    }

    #[test]
    fn queue_timeout_positive_parses() {
        assert_eq!(parse_queue_timeout(Some("7")), Duration::from_secs(7));
    }

    #[test]
    fn queue_timeout_zero_and_garbage_fall_back() {
        assert_eq!(parse_queue_timeout(Some("0")), DEFAULT_QUEUE_TIMEOUT);
        assert_eq!(parse_queue_timeout(Some("soon")), DEFAULT_QUEUE_TIMEOUT);
    }
}
