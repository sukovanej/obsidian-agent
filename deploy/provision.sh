#!/usr/bin/env bash
# Runs on the server as root. Idempotent: run it again to upgrade pinned
# tools or reinstall config. `mise run server:provision` uploads this folder
# and the obsidian-agent binary to $STAGE, then runs this script.
#
# Two modes, picked automatically:
# - standalone: no Caddy yet. Installs mise (pinned by checksum), the Caddy
#   pinned in mise.toml, and a Caddy unit and main Caddyfile of our own.
# - shared: a Caddy we didn't install already runs here. Leaves its binary,
#   unit and main Caddyfile alone, adds one site file under
#   /etc/caddy/sites/, validates the whole config and reloads gracefully.
#
# Usage: provision.sh <public-host>
set -euo pipefail

PUBLIC_HOST="${1:?usage: provision.sh <public-host>}"
STAGE="$(cd "$(dirname "$0")" && pwd)"

# mise itself is pinned by version and checksum.
MISE_VERSION="2026.12.11"
MISE_SHA256_X64="9105493d99e68a8ac45f3214cce33876b619e7d77f6686806068235f30208b12"
MISE_SHA256_ARM64="64f7fbc5056b588bd3cd02ec2cd4088db38e595141b12f97daf5842a354d3d5f"

export MISE_DATA_DIR=/opt/mise
export MISE_CACHE_DIR=/var/cache/mise
export MISE_YES=1
TOOLS_DIR=/etc/obsidian-agent/tools
CADDY_MARKER="Managed by obsidian-agent"
SITE_FILE=/etc/caddy/sites/obsidian-agent.caddy

log() { printf '==> %s\n' "$*"; }
die() { printf 'error: %s\n' "$*" >&2; exit 1; }

[[ $EUID -eq 0 ]] || die "run as root"

if systemctl cat caddy.service >/dev/null 2>&1 && ! systemctl cat caddy.service | grep -q "$CADDY_MARKER"; then
  mode=shared
  grep -qE '^\s*import\s+/etc/caddy/sites/\*(\.caddy)?\s*$' /etc/caddy/Caddyfile \
    || die "the existing /etc/caddy/Caddyfile doesn't import /etc/caddy/sites/*.caddy; add that line, then run this again"
else
  mode=standalone
fi
log "mode: $mode"

log "base packages"
if ! command -v curl >/dev/null; then
  export DEBIAN_FRONTEND=noninteractive
  apt-get update -qq
  apt-get install -y -qq ca-certificates curl >/dev/null
fi

if [[ $mode == standalone ]]; then
  log "mise ${MISE_VERSION}"
  case "$(uname -m)" in
    x86_64) mise_arch=x64; mise_sha=$MISE_SHA256_X64 ;;
    aarch64) mise_arch=arm64; mise_sha=$MISE_SHA256_ARM64 ;;
    *) die "unsupported architecture $(uname -m)" ;;
  esac
  if [[ "$(/usr/local/bin/mise --version 2>/dev/null | cut -d' ' -f1)" != "$MISE_VERSION" ]]; then
    tmp="$(mktemp)"
    curl -fsSL -o "$tmp" \
      "https://github.com/jdx/mise/releases/download/v${MISE_VERSION}/mise-v${MISE_VERSION}-linux-${mise_arch}-musl"
    echo "${mise_sha}  ${tmp}" | sha256sum --check --quiet
    install -m 0755 "$tmp" /usr/local/bin/mise
    rm -f "$tmp"
  fi

  log "pinned tools"
  install -d -m 0755 /etc/obsidian-agent "$TOOLS_DIR"
  install -m 0644 "$STAGE/mise.toml" "$TOOLS_DIR/mise.toml"
  (
    cd "$TOOLS_DIR"
    mise trust --quiet mise.toml
    mise install
    ln -sf "$(mise which caddy)" /usr/local/bin/caddy
  )
else
  log "using the existing Caddy: $(command -v caddy)"
fi
caddy version

log "users and folders"
users=(obsidian-agent)
[[ $mode == standalone ]] && users+=(caddy)
for user in "${users[@]}"; do
  id "$user" >/dev/null 2>&1 || useradd --system --home-dir "/var/lib/$user" --shell /usr/sbin/nologin "$user"
done
install -d -m 0750 -o obsidian-agent -g obsidian-agent /var/lib/obsidian-agent
install -d -m 0755 /etc/obsidian-agent /etc/caddy /etc/caddy/sites
[[ $mode == standalone ]] && install -d -m 0750 -o caddy -g caddy /var/lib/caddy

log "obsidian-agent binary"
install -m 0755 "$STAGE/obsidian-agent" /usr/local/bin/obsidian-agent
obsidian-agent --version

log "obsidian-agent config"
env_file=/etc/obsidian-agent/obsidian-agent.env
new_keys=false
if [[ ! -f $env_file ]]; then
  (
    umask 077
    echo "OA_SYNC_API_KEY=$(obsidian-agent gen-key)"
    echo "OA_MCP_API_KEY=$(obsidian-agent gen-key)"
  ) >"$env_file"
  new_keys=true
fi
# Rewrite the host line, keep the keys.
sed -i '/^OA_PUBLIC_HOSTS=/d' "$env_file"
echo "OA_PUBLIC_HOSTS=${PUBLIC_HOST}" >>"$env_file"
chown root:obsidian-agent "$env_file"
chmod 0640 "$env_file"

log "obsidian-agent service"
install -m 0644 "$STAGE/obsidian-agent.service" /etc/systemd/system/obsidian-agent.service
systemctl daemon-reload
systemctl enable --quiet obsidian-agent
systemctl restart obsidian-agent
for _ in $(seq 1 20); do
  curl -fsS http://127.0.0.1:8787/health >/dev/null 2>&1 && break
  sleep 0.5
done
curl -fsS http://127.0.0.1:8787/health >/dev/null || die "obsidian-agent did not come up; see journalctl -u obsidian-agent"

log "caddy site ${PUBLIC_HOST}"
previous_site="$(mktemp)"
had_site=false
if [[ -f $SITE_FILE ]]; then
  cp "$SITE_FILE" "$previous_site"
  had_site=true
fi
sed "s/__PUBLIC_HOST__/${PUBLIC_HOST}/g" "$STAGE/site.caddy" >"$SITE_FILE"
chmod 0644 "$SITE_FILE"
if [[ $mode == standalone ]]; then
  install -m 0644 "$STAGE/Caddyfile" /etc/caddy/Caddyfile
fi
# Validate the whole config, other sites included, before touching Caddy.
if ! out="$(caddy validate --config /etc/caddy/Caddyfile --adapter caddyfile 2>&1)"; then
  if $had_site; then cp "$previous_site" "$SITE_FILE"; else rm -f "$SITE_FILE"; fi
  echo "$out" | tail -20 >&2
  die "Caddy config is invalid; the site file was rolled back and Caddy left untouched"
fi
rm -f "$previous_site"

if [[ $mode == standalone ]]; then
  install -m 0644 "$STAGE/caddy.service" /etc/systemd/system/caddy.service
  systemctl daemon-reload
  systemctl enable --quiet caddy
  systemctl restart caddy
else
  # Graceful: other sites keep serving.
  systemctl reload caddy
fi
systemctl is-active --quiet caddy || die "caddy is not running; see journalctl -u caddy"

log "done: https://${PUBLIC_HOST}/mcp"
if $new_keys; then
  echo "New API keys were generated. Read them with: mise run server:keys"
fi
