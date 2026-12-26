#!/usr/bin/env bash
# Install a *released* mur-model-gateway build and register it as a user service.
#
# For people who just want to run the gateway: no Rust toolchain, no signing
# certificate, no repository checkout. scripts/setup.sh builds from source and
# needs both — this does not.
#
# Usage:
#   ./install-release.sh              # latest release
#   ./install-release.sh 0.3.0        # a specific version
#   ./install-release.sh --no-service # install the binary only, don't register
#   ./install-release.sh --force      # replace a build that has private hooks
#   INSTALL_DIR=~/bin ./install-release.sh
#   DRAIN_TIMEOUT=600 ./install-release.sh  # wait longer for the old service to drain (default 300s)
set -euo pipefail

REPO=mur-run/mur-model-gateway
BIN=mur-model-gateway
INSTALL_DIR="${INSTALL_DIR:-$HOME/.local/bin}"
SERVICE_LABEL=run.mur-model-gateway
# Where the service listens. This script runs `install` without --bind, so no
# MUR_MODEL_GATEWAY_BIND is baked into the service and the gateway falls back
# to its own default (DEFAULT_BIND in src/lib.rs). The health check used to
# read MUR_MODEL_GATEWAY_BIND_PORT instead — a variable the gateway never
# reads — so setting it only aimed the check at a port nothing listened on.
BIND_ADDR=127.0.0.1:8088

VERSION=""
WITH_SERVICE=1
FORCE=0
# Seconds to wait for the old service to drain before re-registering (#45).
DRAIN_TIMEOUT="${DRAIN_TIMEOUT:-300}"
for arg in "$@"; do
  case "$arg" in
    --no-service) WITH_SERVICE=0 ;;
    --force) FORCE=1 ;;
    -h|--help) sed -n '2,14p' "$0"; exit 0 ;;
    -*) echo "unknown flag: $arg" >&2; exit 1 ;;
    *) VERSION="${arg#v}" ;;
  esac
done

log() { printf '\033[36m[install]\033[0m %s\n' "$*"; }
ok()  { printf '\033[32m✓\033[0m %s\n' "$*"; }
err() { printf '\033[31m✗\033[0m %s\n' "$*" >&2; }

if [ -n "${MUR_MODEL_GATEWAY_BIND_PORT:-}" ] && [ "$MUR_MODEL_GATEWAY_BIND_PORT" != "${BIND_ADDR##*:}" ]; then
  log "ignoring MUR_MODEL_GATEWAY_BIND_PORT=$MUR_MODEL_GATEWAY_BIND_PORT: a release install listens on $BIND_ADDR"
fi

# ─── private-hook guard ─────────────────────────────────────────────
# Releases are built without the gitignored private hooks. Replacing a build
# that has them leaves a gateway that starts, reports a healthy credential, and
# then gets 401 on every subscription request. Ask the running gateway before
# anything is downloaded. If none answers there is nothing to ask: carry on.
# --no-service into a directory without the binary replaces nothing: no check.
HEALTH="http://$BIND_ADDR/__mur/health"

# Addresses the current gateway may listen on: the default, plus any --bind
# baked into a service file (src/install.rs: plist, user unit, system env file).
current_addrs() {
  echo "$BIND_ADDR"
  {
    sed -n '/<key>MUR_MODEL_GATEWAY_BIND<\/key>/{n;s/.*<string>\(.*\)<\/string>.*/\1/p;}' \
      "$HOME/Library/LaunchAgents/$SERVICE_LABEL.plist" 2>/dev/null || true
    sed -n 's/^\(Environment=\)\{0,1\}MUR_MODEL_GATEWAY_BIND=//p' \
      "${XDG_CONFIG_HOME:-$HOME/.config}/systemd/user/$BIN.service" 2>/dev/null || true
    sed -n 's/^MUR_MODEL_GATEWAY_BIND=//p' "/etc/$BIN.env" 2>/dev/null || true
  } | sed -e 's/^0\.0\.0\.0:/127.0.0.1:/' -e 's/^\[::\]:/[::1]:/'  # wildcard → loopback
}

if [ "$FORCE" = 0 ] && { [ "$WITH_SERVICE" = 1 ] || [ -e "$INSTALL_DIR/$BIN" ]; }; then
  while IFS= read -r addr; do
    CURRENT=$(curl -gfsS --max-time 5 "http://$addr/__mur/health" 2>/dev/null </dev/null || true)
    case "$CURRENT" in
      *'"claudeHook":true'*|*'"codexHook":true'*)
        err "the gateway running on $addr was built with private hooks; releases do not include them."
        err "Installing this release would break subscription requests (401)."
        err "  - To update, run scripts/setup.sh from your source checkout."
        err "  - To replace it anyway, re-run with --force."
        exit 1 ;;
    esac
  done < <(current_addrs | sort -u)
fi

# ─── platform ───────────────────────────────────────────────────────
case "$(uname -s)" in
  Darwin) PLATFORM=macos;  ASSET_SUFFIX=macos-universal; SHACHECK=(shasum -a 256 -c) ;;
  Linux)  PLATFORM=linux;  SHACHECK=(sha256sum -c)
          [ "$(uname -m)" = x86_64 ] || { err "unsupported Linux arch: $(uname -m) (releases ship x86_64 only)"; exit 1; }
          ASSET_SUFFIX=linux-x86_64 ;;
  *) err "unsupported platform: $(uname -s). On Windows, download the .zip from the releases page."; exit 1 ;;
esac

# ─── resolve version ────────────────────────────────────────────────
if [ -z "$VERSION" ]; then
  log "looking up the latest release"
  VERSION=$(curl -fsSL "https://api.github.com/repos/$REPO/releases/latest" \
    | sed -n 's/.*"tag_name"[[:space:]]*:[[:space:]]*"v\{0,1\}\([^"]*\)".*/\1/p' | head -1)
  [ -n "$VERSION" ] || { err "could not determine the latest release"; exit 1; }
fi
NAME="$BIN-$VERSION-$ASSET_SUFFIX.tar.gz"
BASE="https://github.com/$REPO/releases/download/v$VERSION"
log "installing $BIN $VERSION ($ASSET_SUFFIX)"

# ─── download + verify ──────────────────────────────────────────────
# The checksum is the whole point of downloading the second file: the macOS
# builds are notarized, but a Linux tarball carries no signature at all, and
# on either platform a truncated download is otherwise silent.
TMP=$(mktemp -d)
trap 'rm -rf "$TMP"' EXIT
curl -fsSL -o "$TMP/$NAME" "$BASE/$NAME" || { err "download failed: $BASE/$NAME"; exit 1; }
curl -fsSL -o "$TMP/$NAME.sha256" "$BASE/$NAME.sha256" || { err "checksum download failed"; exit 1; }
( cd "$TMP" && "${SHACHECK[@]}" "$NAME.sha256" >/dev/null ) || { err "CHECKSUM MISMATCH — discarding $NAME, do not run it"; exit 1; }
ok "checksum verified"

tar -xzf "$TMP/$NAME" -C "$TMP"
mkdir -p "$INSTALL_DIR"
install -m 755 "$TMP/$BIN" "$INSTALL_DIR/$BIN"
ok "installed → $INSTALL_DIR/$BIN"

if [ "$WITH_SERVICE" = 0 ]; then ok "skipped service registration (--no-service)"; exit 0; fi

# ─── service ────────────────────────────────────────────────────────
log "registering the user service"
"$INSTALL_DIR/$BIN" install --compress >/dev/null

case "$PLATFORM" in
  macos)
    PLIST="$HOME/Library/LaunchAgents/$SERVICE_LABEL.plist"
    launchctl bootout "gui/$(id -u)/$SERVICE_LABEL" 2>/dev/null || true
    # bootout returns while the old gateway is still draining its in-flight
    # requests; the label stays registered until it exits, and a bootstrap in
    # that window fails with "Bootstrap failed: 5" (#45). Wait it out.
    waited=0
    while launchctl print "gui/$(id -u)/$SERVICE_LABEL" >/dev/null 2>&1; do
      [ "$waited" -eq 0 ] && log "waiting for the old service to finish its in-flight requests (up to ${DRAIN_TIMEOUT}s)"
      if [ "$waited" -ge "$DRAIN_TIMEOUT" ]; then
        err "old service still registered after ${DRAIN_TIMEOUT}s; bootstrap will likely fail"
        break
      fi
      sleep 1; waited=$((waited + 1))
    done
    launchctl bootstrap "gui/$(id -u)" "$PLIST"
    launchctl enable "gui/$(id -u)/$SERVICE_LABEL"
    ;;
  linux)
    systemctl --user daemon-reload 2>/dev/null || true
    systemctl --user enable --now mur-model-gateway.service
    ;;
esac

# ─── verify ─────────────────────────────────────────────────────────
for _ in 1 2 3 4 5; do
  BODY=$(curl -fsS --max-time 5 "$HEALTH" 2>/dev/null) && break
  sleep 1
done

if [ -z "${BODY:-}" ]; then
  err "the service did not answer on $BIND_ADDR"
  case "$PLATFORM" in
    macos) err "check: tail ~/Library/Logs/mur-model-gateway/proxy.log" ;;
    linux) err "check: journalctl --user -u mur-model-gateway.service" ;;
  esac
  exit 1
fi

ok "listening on $BIND_ADDR"
echo "  $BODY"
echo
case "$BODY" in
  *'"claudeHook":false'*)
    # Released binaries never include the private hook (CI must not build
    # it), so they attach no subscription credential. Reporting "Claude
    # credential resolved" here used to read as "subscription sharing works",
    # which it does not.
    log "this is the public build: it forwards the credential each client sends"
    log "  and does not attach your Claude subscription. Clients must bring an"
    log "  API key or their own login; a request without one is forwarded as it"
    log "  is and the provider answers 401." ;;
  *'"claudeCredential":"oauth"'*)
    ok "Claude credential resolved" ;;
  *)
    # Not an install failure: the binary is fine, the credential is not
    # readable *yet*. Most often the keychain prompt below has not been
    # answered, or Claude Code was never logged in on this machine.
    err "Claude credential NOT resolved (claudeCredential is not \"oauth\")."
    err "  - macOS may have shown a keychain password prompt. Answer it with"
    err "    \"Always Allow\" and re-run the health check below."
    err "  - If you have never signed in here, run: claude auth login"
    ;;
esac

case "$PLATFORM" in
  macos) LOGS_CMD='tail -f ~/Library/Logs/mur-model-gateway/proxy.log'
         REMOVE_CMD="launchctl bootout gui/\$(id -u)/$SERVICE_LABEL" ;;
  linux) LOGS_CMD='journalctl --user -u mur-model-gateway.service -f'
         REMOVE_CMD='systemctl --user disable --now mur-model-gateway.service' ;;
esac

cat <<EOF

Point your client at the gateway:
  export ANTHROPIC_BASE_URL="http://$BIND_ADDR"

Health : curl -s $HEALTH
Logs   : $LOGS_CMD
Remove : $REMOVE_CMD
EOF
