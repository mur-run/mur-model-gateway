# Changelog

Notable changes per release, newest first. Versions are the git tags that
`release.yml` publishes signed, notarized binaries for.

**Upgrading:** re-run `scripts/install-release.sh` (or `scripts/setup.sh` from a
checkout). The gateway is a long-lived background service — a new binary does
nothing until the service restarts, which both scripts do for you.

The **Upgrade** line on each release says who actually needs it. Not every
release is worth interrupting a working install for; the ones that are say so.

## Unreleased

### Fixed

- The Windows `.sha256` file ends in LF instead of CRLF, so `shasum -c` and
  `sha256sum -c` accept it on macOS and Linux. Earlier zips are fine; only the
  checksum file's line ending was wrong.
- Translated Codex replies (`/codex/v1/chat/completions`) report token usage.
  Streaming replies dropped it, so clients recorded 0 tokens; they now end with
  a usage chunk when the client sends `stream_options.include_usage`. Both
  streaming and non-streaming replies include cached and reasoning token counts
  when the upstream sends them.

## v0.6.8 — 2026-12-26

**Upgrade: yes** — credentials could be sent to the wrong provider, written to
the log, or carried along a redirect. If you set
`MUR_MODEL_GATEWAY_TOKEN_SOURCE=codex`, remove it first: the gateway now
refuses to start with it.
With `compress` on, shortened merge-conflict diffs could also hide one side of
the conflict and call it "unchanged lines".

### Security

- Paths containing `.` or `..` segments (plain or percent-encoded) are answered
  with 400. `/v1/responses/../../conversations` used to reach other ChatGPT
  backend endpoints with your stored token attached.
- Paths the gateway does not recognise now follow the credential on the request
  instead of always going to Anthropic. `/v1/models`, `/v1/audio/*`,
  `/v1/batches` and others with an OpenAI key, and `/v1beta/files` with a Gemini
  key, used to hand that key to Anthropic. Everything under `/v1beta` and
  `/upload/v1beta` now goes to Gemini.
- An Anthropic key (`sk-ant-…`) or an `x-goog-api-key` header on another
  provider's path is answered with 400 instead of being forwarded there.
- Upstream redirects are returned to the client, not followed. A redirect to
  another host used to be followed with `x-api-key` and the request body.
- Query strings are no longer written to the log or to 502 error bodies. A
  Gemini `?key=` used to appear in both.
- `MUR_MODEL_GATEWAY_TOKEN_SOURCE=codex` is rejected at startup and at install
  time. It sent your ChatGPT token to Anthropic. The Codex route is unaffected:
  it reads `~/.codex/auth.json` by default.
- `install --system` run through `sudo` now writes a unit that runs as the
  account that invoked `sudo`. It used to run the gateway as root.

### Fixed

- Builds without the private hook, which includes every released binary, no
  longer remove the client's own `Authorization` and `anthropic-beta` headers
  from `/v1/messages` requests. Claude Code through such a build used to reach
  Anthropic with no credential.
- `install-release.sh` no longer reports "Claude credential resolved" for a
  build that does not attach it; it says what the build does instead.
- The README and the staff install guide now say that released binaries are
  the public build and do not attach a subscription credential.
- `mur-compress` now tracks MUR v2.114.0 (was v2.113.0). Changed lines in a diff
  are kept, including both sides of a merge conflict, and text that only
  mentions `diff --git` is no longer treated as a diff
  (mur-run/mur#3085, mur-run/mur#3100, mur-run/mur#3111).
- Shortened plain output keeps its first and last lines plus errors, test
  results and exit codes, instead of only the first three lines
  (mur-run/mur#3075).
- `scripts/install-release.sh` stops before downloading when the running gateway
  was built with private hooks. Releases do not include them, so installing one
  over such a build made every subscription request fail with 401. Use
  `scripts/setup.sh` there, or `--force` to replace it anyway.

### Changed

- A GitHub Actions build stops if a private impl file is present. The private
  hooks are for internal builds from source and are never built or published
  by CI.
- Translated Codex route (`/codex/v1/chat/completions`):
  - A multi-byte character split across two network chunks no longer arrives
    as `�` when streaming.
  - A stream that ends before the upstream says it is complete now ends with
    an error frame instead of `finish_reason: "stop"`. Without streaming it is
    a 502 instead of a 200 with empty content, and so is `response.failed`.
  - A reply cut off by the output limit reports `finish_reason: "length"` when
    streaming, as it already did without.
  - An upstream error on a streaming request (a 429 "usage limit reached", for
    example) keeps its message and `retry-after` instead of arriving as an
    empty stream.

## v0.6.7 — 2026-12-24

**Upgrade: optional** — only adds a field to the `cache trace` debug log and a
breakdown to its report. Requests are forwarded exactly as before.

### Added

- `cache trace` lines end with `resume=tool|user`: whether the client had been
  waiting for a tool or for a new turn (`-` when there are no messages).
  `scripts/cache-trace-report.sh` breaks cache writes down by it and by idle
  time; older logs show as `unknown`.

## v0.6.6 — 2026-12-23

**Upgrade: yes** — the gateway now rejects requests that did not come from this
machine's own clients, so a web page can no longer reach your subscription
credential through it. If you bind to a non-loopback address on purpose, set
`MUR_MODEL_GATEWAY_ALLOW_REMOTE=1` first or the gateway will not start. Re-run
`setup.sh` / `install-release.sh`.

### Security

- Requests whose `Host` or `Origin` header is not loopback are now rejected
  with 403. This blocks DNS-rebinding and cross-origin browser requests that
  would otherwise have had your subscription credential attached. CLI clients
  (Claude Code, curl, SDKs) send no `Origin` and are unaffected.
- A non-loopback `MUR_MODEL_GATEWAY_BIND` now refuses to start unless
  `MUR_MODEL_GATEWAY_ALLOW_REMOTE=1` is set.

### Changed

- Locked dependencies refreshed with `cargo update` to clear RustSec advisories (quinn-proto, quinn-udp, rustls, rustls-webpki, serde_json, url, webpki-roots) and yanked serde / pin-project-lite versions.
- `Cargo.lock` is now committed and every CI/release/`setup.sh` build uses `--locked`, so shipped binaries match the reviewed dependency set. CI gains a `cargo audit` job.
- `keyring` is now a non-macOS-only dependency (macOS reads the keychain via `security(1)`), dropping its unused `apple-native` backend from macOS builds.
- Credential resolution (keychain / credentials file / Codex) now runs on the blocking pool too, so a cache miss that shells out to `security` or waits on another request's refresh no longer stalls an async worker.
- Request compression now runs on the blocking thread pool (`spawn_blocking`) so tree-sitter/tokenizer work no longer stalls other streaming responses. A failed compression task forwards the original body.

## v0.6.5 — 2026-12-23

**Upgrade: yes, if you run with `compress` on** — a request that carries
`x-mur-retrievable: 0` (the agent has no way to fetch offloaded content back)
now keeps its tool output in full instead of having it offloaded
(mur-run/mur#2951). The header is never forwarded upstream. `mur-compress` now
tracks MUR v2.113.0.

## v0.6.3 — 2026-12-04

**Upgrade: optional** — `mur-compress` now tracks MUR v2.108.0 (was v2.91.9), which
clears the `mur update` warning about stale mur-compress writers. No behavior
change in the gateway itself. CI/release macOS runner moved to `macos-15`.

## v0.6.2 — 2026-10-18

**Upgrade: yes** — if Claude Code rotates its OAuth token while a request is
in flight, the gateway now picks up the new token and retries instead of
passing a 401 to the client. Re-run `setup.sh` / `install-release.sh`.

### Fixed

- After an Anthropic 401, the gateway waits up to 500 ms for the credential
  owner (Claude Code, via the keychain or `credentials.json`) to publish a
  replacement token, then retries once with it (#46). Before, it checked the
  store only once, right away, and often still saw the rejected token, so the
  401 went to the client. It still never refreshes credentials itself and never
  resends the rejected token. The keychain cache is invalidated between polls
  so a rotated item is actually seen.
- `scripts/setup.sh` waits for the old service to drain before registering the
  new one. `launchctl bootout` returns while the gateway is still finishing its
  in-flight requests, so an immediate `bootstrap` failed with
  `Bootstrap failed: 5: Input/output error` and the script stopped before its
  post-install check (#45). The wait is bounded by `DRAIN_TIMEOUT` (default
  300 s) and prints one line while it waits. `scripts/install-release.sh` had
  the same back-to-back `bootout` / `bootstrap` and gets the same wait.

## v0.6.1 — 2026-10-14

**Upgrade: yes** — any client that reads files in slices (Claude Code's `Read`
with `offset`/`limit`, the MUR runtime's `read_file`) was losing the earlier
slices and re-reading them. Re-run `setup.sh` / `install-release.sh`.

### Fixed

- Reading a file in slices no longer collapses the earlier slices. The stale
  pass treated any later read of the same path as superseding, so reading
  lines 101-200 turned lines 1-100 into a `superseded` stub and the model went
  back to re-read them, slice after slice. A later read now supersedes an
  earlier one only when it is the same view: same tool and identical input
  (path plus `offset`/`limit`). An edit of the file still supersedes every
  read of it. Applies to Claude Code's `Read` and the MUR runtime's
  `read_file` on the Anthropic, OpenAI/Codex and Gemini paths.

## v0.6.0 — 2026-10-14

**Upgrade: yes** — the MUR agent runtime's `read_file` results reach the model
intact again, compression is much cheaper per turn, and the proxy log can now
say who sent a request and why a prompt-cache write happened. Re-run
`setup.sh` / `install-release.sh`.

### Added

- **Cache trace** (DEBUG, Anthropic `/v1/messages` only): one line per request
  pairing request-side fingerprints and breakpoint layout with the response's
  prompt-cache usage. Hashes and sizes only, never block content.
  `scripts/cache-trace-report.sh` aggregates it into first / concurrent /
  sequential / expired / no-breakpoint writes and the avoidable share.
  Definitions: `docs/specs/2026-10-13-cache-trace-design.md`.
- `client=` on the `proxied`, `upstream usage` and `compress summary` lines:
  the first user-agent token (`claude-cli` for Claude Code, `none` for a
  client that sends no user-agent, such as the MUR agent runtime).
- One `upstream usage` line per Anthropic 2xx response (input / cache read /
  cache creation tokens).
- One `compress summary` line per request: memo hit/miss, exempt and stale
  counts, bytes before/after, body composition (`system_bytes` /
  `tools_bytes` / `messages_bytes`) and the request model.
  `scripts/compress-summary-report.sh` aggregates it.
- `MUR_REPORT_CLIENT=<x>` restricts either report script to one client.
- `MUR_MODEL_GATEWAY_COMPRESS_BODY_TOKENS=1` (with DEBUG) logs whole-body token
  counts, off the request path. Off by default: about 150 ms CPU per MB.

### Changed

- The compression engine is built once and shared across requests, and
  per-block verdicts and stale stubs are memoised. Claude Code resends the
  whole transcript every turn; a 20-block request used to cost ~440 ms of CPU
  per turn, and requests collapsing stale results ran ~60x slower than ones
  that did not.
- `accept-encoding` is no longer forwarded upstream, so responses come back
  uncompressed and the usage tap can read them. The `proxied` line records the
  response `content-encoding`.
- `mur-compress` bumped from v2.86.0 to v2.91.9.
- `scripts/install-with-omlx.sh`: asks for UV or APP mode when `oMLX.app` is
  installed (`MUR_OMLX_MODE=uv|app` to skip; required without a TTY), shares
  `~/.omlx/models` between both, moves the app to port 8001 in UV mode, and
  upgrades oMLX to the newest stable, digest-verified release
  (`MUR_OMLX_VERSION` pins one). A dirty gateway clone is skipped with a
  warning instead of aborting the install.

### Fixed

- Read-tool results are never compressed, on the Anthropic, OpenAI/Codex and
  Gemini paths. Only Claude Code's `Read` was exempt, so the MUR runtime's
  `read_file` came back as a hash stub past ~30 lines.
- OAuth keepalive: a failed refresh logs the tail of `claude`'s output, and a
  zeroed expiry (Claude Code's own refresh failed) warns once that an
  interactive re-login is needed instead of respawning every 30 minutes.
- `scripts/compress-summary-report.sh` no longer aborts when a section matches
  nothing in the log.

## v0.5.0 — 2026-09-27

**Upgrade: yes** — stopping or reinstalling the service no longer kills
requests in flight, the OAuth keepalive is now on by default, and large
compressed sessions can read their files again. Re-run `setup.sh` /
`install-release.sh` so the service file picks up the new shutdown grace.

### Added

- `MUR_MODEL_GATEWAY_MAX_CONCURRENCY` caps simultaneous upstream calls per
  provider (unset = unlimited, as before). A call that cannot get a slot within
  `MUR_MODEL_GATEWAY_QUEUE_TIMEOUT_SECS` (default 30) gets a local `429` with
  `retry-after: 5` and a JSON body naming the provider and cap, instead of
  hanging until the caller's own timeout. A slot is held for the whole
  upstream stream, not just until headers. `0` or garbage in either variable
  is logged and treated as unset; both values appear in the `listening` line.
- `/__mur/health` reports `claudeHook` beside `codexHook`, so MUR Hub can tell
  a build without the Anthropic disguise hook from an unreachable gateway.
- `scripts/install-with-omlx.sh`: one-shot Apple Silicon setup that builds the
  gateway from source with compression on and sets up a local oMLX embedding
  server beside it. `--check` runs only the preflight.

### Fixed

- Stopping or restarting the service no longer cuts requests in flight. launchd
  (`launchctl kickstart -k`, `bootout`, a `setup.sh` reinstall) and systemd stop
  the gateway with SIGTERM, which it used to ignore, so the process died on
  the spot. SIGTERM now goes through the same graceful shutdown as Ctrl-C:
  requests already in flight finish, and the log shows
  `shutdown signal signal="SIGTERM"` before the process exits.
- The service manager now waits longer for that drain before it force-kills
  the gateway: 300 s on systemd (`TimeoutStopSec` in both units), 60 s on
  macOS. The launchd plist asks for 300 s too (`ExitTimeOut`), but launchd
  caps `ExitTimeOut` at 60 s: throwaway agents set to 59 and 60 keep their
  value, while 61 and 120 both come back as `exit timeout = 60` in
  `launchctl print`. Without the key, launchd
  typically allows only a few seconds (5 s for most agents), and systemd
  90 s, which cut long streaming responses mid-generation. On macOS a stream
  still running 60 s after the stop is still cut. An idle gateway exits
  immediately; the limit only matters while requests are in flight.
  **Upgrade:** takes effect on the next `setup.sh` / `install`, which
  rewrites the service file.
- With `MUR_MODEL_GATEWAY_COMPRESS=1`, the gateway no longer compresses the
  output of `Read`, `mur_retrieve`, or a Bash `mur retrieve`. It used to
  compress every tool result, so a retrieval came back under a new hash and
  could never be read in full, and file reads turned into stubs. Anthropic
  wire format only.
- OpenAI-style vision requests on the Codex route no longer arrive empty.
  Array `content` (`text` + `image_url`) was read as a plain string, so both
  the text and the image vanished and the model answered a blank turn. Parts
  now map to `input_text` / `input_image`; string content is unchanged.
- The 401 Fix line for a rejected Claude OAuth credential now says to run
  `claude auth logout` before `claude auth login`. On its own, `login` reports
  "already authenticated" and keeps the stale token.
- A client that hangs up before the response starts now leaves one WARN line,
  `client went away before a response`, with `method`, `path` (without the
  query string), `provider` and `waited_ms`. Until now such a request left no
  line at all, and "the client left" could only be reached by ruling out
  everything else. It does not fire for a client that leaves mid-stream (that
  request already logged `proxied`), or for a process stopped by SIGTERM or
  SIGKILL.
  **Upgrade:** optional — only changes what the log says.
- The install scripts no longer report a healthy service as failed. Both
  checked the port in `MUR_MODEL_GATEWAY_BIND_PORT` (default 8088), a variable
  the gateway never reads, so `setup.sh -- --bind 127.0.0.1:9099` — the bind
  from the script's own usage example — started the service on 9099, waited
  on 8088, and gave up. `setup.sh` now takes the port from `--bind`, rejecting
  a malformed one before it builds; `install-release.sh`, which never passes
  `--bind`, checks `127.0.0.1:8088`. Setting `MUR_MODEL_GATEWAY_BIND_PORT` now
  prints a note and is otherwise ignored. On Linux the `ss` check also stopped
  counting a listener on `:8088` as one on `:80`.
  **Upgrade:** nothing to install — the fix is in the scripts, not the binary.
  If a run with `--bind` said the service never came up, check
  `/__mur/health` on that address; it was likely running all along.

### Changed

- The OAuth keepalive is now **on by default**. With no Claude Code session
  open for 8 hours the stored token aged out and every agent request 401'd
  until someone next ran `claude`; the gateway now runs one small haiku
  `claude -p` just before expiry (about three a day) so Claude Code renews it.
  `MUR_MODEL_GATEWAY_OAUTH_KEEPALIVE=0` turns it off, and an install run with
  that set keeps it off in the service definition.
  **Upgrade:** yes, if your agents greet you with a 401 each morning.

## v0.4.1 — 2026-09-15

### Fixed

- Requests larger than 10 MiB no longer fail with `502 read incoming body`. A
  conversation carrying a few screenshots crosses that line easily, and the
  gateway — not the upstream, which takes 32 MB — was the one refusing it. The
  buffer the gateway needs to disguise, compress, or translate a body is now
  capped at 32 MiB, above the upstream's own ceiling, so the upstream decides.
  **Upgrade:** yes, if you paste images or share long sessions — the failure
  looked transient and the client retried it ten times, all in vain.
- `proxy error` log lines now carry the whole error chain
  (`read incoming body: length limit exceeded`), not just the outermost step.

### Changed

- An Anthropic 401 on a credential the gateway attached is now retried when —
  and only when — the credential store has since come to hold a *different*
  token. Previously the retry was gated on a delegated-refresh probe that
  spawned `claude auth status` and compared `expiresAt` before and after.
  `claude auth status` does not rewrite the credential (verified against the
  keychain item's modification date) and `claude auth` has no refresh
  subcommand, so the probe could only ever report no change, arm a 15-minute
  cooldown, and suppress the retry. Comparing the token directly also fixes
  the opposite gap: a credential the user had just re-authenticated was
  previously read as "revoked, not aged out" and never retried.
- The 401 body says what the request actually did. It used to claim "an
  automatic refresh did not resolve it" in every case, including the ones
  where nothing was attempted.

### Removed

- `MUR_MODEL_GATEWAY_NO_AUTH_PROBE`, and the probe it opted out of. Nothing is
  spawned on a 401 any more, so there is nothing to disable. Setting the
  variable is now inert rather than an error.

**Upgrade:** worth it if you have ever seen `auth refused (401)` from a client
and re-authenticated a credential that turned out to be fine. Otherwise
routine — the retry that actually worked is unchanged in effect, only in what
gates it.

## v0.4.0 — 2026-09-07

**Upgrade: yes, on macOS — this contains the fix for the repeated keychain
password prompts, and `v0.3.0` does not.**

- **Resolve `claude` outside `PATH` (#25).** launchd hands a service
  `/usr/bin:/bin:/usr/sbin:/sbin`, which holds no user-installed binary, so
  `claude` in `~/.local/bin` was invisible. Two features had therefore never
  run on a service install: delegated refresh, and `cc_version` detection —
  which meant every disguised request carried the hardcoded fallback version
  rather than the installed one. `which_claude` now searches `PATH` first, then
  the locations the CLI installs to.
- **Drop the cached credential when upstream rejects it (#26).** A token
  revoked while its stored expiry was still in the future never left the cache,
  so `claude auth login` changed nothing until the service was restarted by
  hand. Rate-limited to once a minute.

- **Read the keychain through `/usr/bin/security` (#23).** Claude Code resets
  the credential item's ACL partition list to `apple-tool:` on every token
  rotation, dropping the gateway's team. securityd then refused the gateway and
  put a password dialog on screen — measured at 73s and 178s of a request
  stalling while it waited to be clicked. `/usr/bin/security` is Apple-signed
  and so sits in the one partition that survives the reset. The gateway's own
  code signature no longer participates in the read at all, which also stops a
  debug build from prompting.
- **Serve a stale-but-valid credential during a refresh (#22).** The cache lock
  was held across the keychain read, so every concurrent request waited for it.
  The refresher now absorbs the wait alone; callers with nothing valid to serve
  still wait rather than answer wrongly.
- **`scripts/setup.sh` no longer refuses to install without a Developer ID
  certificate (#24).** That check existed because the keychain grant was scoped
  to the signing team. After #23 it is not, so the check was blocking installs
  for a reason that had stopped being true.

## v0.3.0 — 2026-09-06

**Upgrade: superseded. Go straight to the next release** — this one still
prompts for the keychain password at every token rotation on macOS.

- Cache the Claude credential until its own `expiresAt` instead of a flat 60s
  (#14), cutting keychain authorizations from ~1440/day to ~3.
- Skip the macOS keychain read whose result is discarded when naming the
  credential store in a 401 body (#15). Also stops `cargo test` prompting.
- Report the build version in `/__mur/health` (#18), so a bug report can say
  which binary produced it.
- Install from a published release without a Rust toolchain or a signing
  certificate: `scripts/install-release.sh`, plus `docs/staff-testing.md` (#19).
- **Fix the release signing identifier (#19).** `v0.1.0` and `v0.2.0` were
  signed as `mur-model-gateway` rather than `com.mur-model-gateway`, so a
  release-installed gateway could not use the keychain grant a source-installed
  one held.
- Instrument the keychain read and the cache wait (#20) — the measurements that
  located the real cause, fixed in the next release.
- `scripts/setup.sh` signing fixes: prefer Developer ID (#16), and stop a
  `grep -q` SIGPIPE from failing the identifier check under `pipefail` (#21).

## v0.2.0 — 2026-08-30

- **Delegated refresh on an expired Anthropic 401 (#5):** ask the owning
  `claude` CLI to refresh, then retry once. Single-flight, with a cooldown.
  Says so when the probe cannot be armed (#6).
- **Codex route:** `/codex/v1/chat/completions` translated to the Responses API,
  streaming and non-streaming, tool definitions and tool-call history; API-key
  mode (#4).
- `/__mur/health` reports Codex readiness (#11) and the Claude credential kind
  (#12) — a kind, never a token.
- Resolve `claude` through `PATHEXT` on Windows (#8), where delegated refresh
  had been unreachable.
- Prefer the Developer ID Application signing identity rather than whatever
  `security find-identity` printed first (#7).

## v0.1.0 — 2026-08-04

First public release.

- Multi-provider reverse proxy: Anthropic, OpenAI, Gemini, Codex.
- Claude Code disguise layer with auto-detected `cc_version`.
- Wire-level `tool_result` compression via mur-compress.
- Service install across macOS (launchd), Linux (systemd, user or system) and
  Windows (Task Scheduler).
- Signed macOS builds with a stable identifier, so the keychain grant survives
  a rebuild (#1).
