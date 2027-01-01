#!/usr/bin/env bash
set -Eeuo pipefail

# Cache-Meshy installer for Debian and Ubuntu.
# Safe to rerun: existing config, catalog and cache data are preserved.

REPO_URL="https://github.com/ImanIranNejad/Cache-Meshy.git"
RELEASE_BASE="https://github.com/ImanIranNejad/Cache-Meshy/releases/latest/download"
REF="main"
PREFIX="${CACHE_MESHY_PREFIX:-}"
OS_RELEASE_FILE="${CACHE_MESHY_OS_RELEASE:-/etc/os-release}"
SOURCE_DIR=""
BINARY_PATH=""
DRY_RUN=0
UNINSTALL=0
PURGE=0
OPEN_FIREWALL=0
TMP_DIR=""

usage() {
  cat <<'EOF'
Usage: install.sh [options]

Options:
  --update              Reinstall/update the binary and service (default action)
  --uninstall           Remove the binary and service; keep config and data
  --purge               With --uninstall, also remove config, data and logs
  --dry-run             Print the plan without changing the system
  --ref REF             Git branch or tag for the source-build fallback
  --repo URL            Git repository URL for the source-build fallback
  --source-dir PATH     Build from an existing local checkout
  --binary PATH         Install an existing local binary (testing/offline use)
  --open-firewall       Allow TCP 80 and 8080 in UFW when UFW is active
  --prefix PATH         Install under a prefix (testing only; skips systemd/user)
  -h, --help            Show this help
EOF
}

while [[ $# -gt 0 ]]; do
  case "$1" in
    --update) shift ;;
    --uninstall) UNINSTALL=1; shift ;;
    --purge) PURGE=1; shift ;;
    --dry-run) DRY_RUN=1; shift ;;
    --ref) REF="${2:?--ref needs a value}"; shift 2 ;;
    --repo) REPO_URL="${2:?--repo needs a value}"; shift 2 ;;
    --source-dir) SOURCE_DIR="${2:?--source-dir needs a value}"; shift 2 ;;
    --binary) BINARY_PATH="${2:?--binary needs a value}"; shift 2 ;;
    --open-firewall) OPEN_FIREWALL=1; shift ;;
    --prefix) PREFIX="${2:?--prefix needs a value}"; shift 2 ;;
    -h|--help) usage; exit 0 ;;
    *) echo "Unknown option: $1" >&2; usage >&2; exit 2 ;;
  esac
done

BIN_PATH="${PREFIX}/usr/local/bin/cache-meshy"
# Runnable binary lives under the data dir, owned by the service user,
# so the panel can self-update it. /usr/local/bin/cache-meshy is a
# symlink to it for CLI use.
DATA_DIR="${PREFIX}/var/lib/cache-meshy"
RUN_BIN="${DATA_DIR}/bin/cache-meshy"
CONFIG_DIR="${PREFIX}/etc/cache-meshy"
CONFIG_PATH="${CONFIG_DIR}/config.toml"
CATALOG_PATH="${CONFIG_DIR}/software.toml"
LOG_DIR="${PREFIX}/var/log/cache-meshy"
UNIT_PATH="${PREFIX}/etc/systemd/system/cache-meshy.service"

log() { printf '%s\n' "$*"; }
warn() { printf 'Warning: %s\n' "$*" >&2; }
die() { printf 'Error: %s\n' "$*" >&2; exit 1; }

run() {
  if [[ "$DRY_RUN" == 1 ]]; then
    printf 'DRY-RUN:'
    printf ' %q' "$@"
    printf '\n'
  else
    "$@"
  fi
}

cleanup() {
  if [[ -n "$TMP_DIR" && -d "$TMP_DIR" ]]; then
    rm -rf "$TMP_DIR"
  fi
}
trap cleanup EXIT

detect_distro() {
  [[ -r "$OS_RELEASE_FILE" ]] || die "cannot read $OS_RELEASE_FILE"
  # shellcheck disable=SC1090
  . "$OS_RELEASE_FILE"
  case "${ID:-}" in
    debian|ubuntu) ;;
    *) die "unsupported distribution '${ID:-unknown}'. Cache-Meshy installer currently supports Debian and Ubuntu only." ;;
  esac
  log "Detected ${PRETTY_NAME:-$ID}"
}

require_root() {
  if [[ "$DRY_RUN" == 0 && -z "$PREFIX" && "$(id -u)" != 0 ]]; then
    die "run this installer with sudo"
  fi
}

apt_install() {
  if [[ -n "$PREFIX" ]]; then
    return
  fi
  local missing=()
  local package
  for package in "$@"; do
    if ! dpkg-query -W -f='${Status}' "$package" 2>/dev/null | grep -q 'install ok installed'; then
      missing+=("$package")
    fi
  done
  if [[ ${#missing[@]} -eq 0 ]]; then
    return
  fi
  log "Installing prerequisites: ${missing[*]}"
  run env DEBIAN_FRONTEND=noninteractive apt-get update
  run env DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends "${missing[@]}"
}

ensure_user() {
  if [[ -n "$PREFIX" ]]; then
    return
  fi
  if ! getent group cache-meshy >/dev/null; then
    run groupadd --system cache-meshy
  fi
  if ! id cache-meshy >/dev/null 2>&1; then
    run useradd --system --gid cache-meshy --home-dir /var/lib/cache-meshy \
      --shell /usr/sbin/nologin cache-meshy
  fi
}

ensure_dirs() {
  run install -d -m 0755 "$(dirname "$BIN_PATH")" "$CONFIG_DIR" \
    "$DATA_DIR/bin" "$DATA_DIR/cache" "$DATA_DIR/software" "$LOG_DIR" "$(dirname "$UNIT_PATH")"
  if [[ -z "$PREFIX" && "$DRY_RUN" == 0 ]]; then
    chown -R cache-meshy:cache-meshy "$DATA_DIR" "$LOG_DIR"
    # The panel writes settings back to config.toml, so the service user
    # owns the config directory/file (0600: it may hold a token).
    chown cache-meshy:cache-meshy "$CONFIG_DIR"
    chmod 0700 "$CONFIG_DIR"
    if [[ -e "$CONFIG_PATH" ]]; then
      chown cache-meshy:cache-meshy "$CONFIG_PATH"
      chmod 0600 "$CONFIG_PATH"
    fi
  fi
}

write_default_config() {
  if [[ -e "$CONFIG_PATH" ]]; then
    log "Keeping existing config: $CONFIG_PATH"
    return
  fi
  if [[ "$DRY_RUN" == 1 ]]; then
    log "DRY-RUN: write default config to $CONFIG_PATH"
    return
  fi
  cat >"$CONFIG_PATH" <<'EOF'
proxy_listen = "0.0.0.0:80"
management_listen = "0.0.0.0:8080"
cache_dir = "/var/lib/cache-meshy/cache"
software_dir = "/var/lib/cache-meshy/software"
catalog_path = "/etc/cache-meshy/software.toml"
observation_log = "/var/log/cache-meshy/observations.jsonl"
metrics_path = "/var/lib/cache-meshy/metrics.json"
# Brand-new installs open the web setup wizard on first panel visit.
setup_completed = false
microsoft_hosts = [
  "*.windowsupdate.com",
  "*.delivery.mp.microsoft.com",
  "dl.delivery.mp.microsoft.com",
]
unknown_host_policy = "passthrough"
upstream_timeout_seconds = 30

[quotas]
microsoft_bytes = 193273528320
software_bytes = 64424509440
total_bytes = 279172874240

[background_downloads]
max_concurrent = 2
max_bytes_per_second = 0

[nightly]
enabled = true
time = "03:00"
prefetch_urls = []
refresh_recent = true
refresh_limit = 20
verify_all = true
prune_to_quota = true
cleanup_tmp_after_hours = 24
cleanup_quarantine_after_days = 30

[updates]
# Check GitHub once when the panel loads; updating itself is always a
# manual button press in the panel.
check_on_panel_load = true
EOF
  chmod 0600 "$CONFIG_PATH"
  if [[ -z "$PREFIX" ]]; then
    chown cache-meshy:cache-meshy "$CONFIG_PATH"
  fi
}

write_default_catalog() {
  if [[ -e "$CATALOG_PATH" ]]; then
    log "Keeping existing software catalog: $CATALOG_PATH"
    return
  fi
  if [[ "$DRY_RUN" == 1 ]]; then
    log "DRY-RUN: write example software catalog to $CATALOG_PATH"
    return
  fi
  cat >"$CATALOG_PATH" <<'EOF'
# Add selected applications here. See docs/en/software-repository.md or
# docs/fa/software-repository.md in the Cache-Meshy repository.
apps = []
EOF
  chmod 0640 "$CATALOG_PATH"
  if [[ -z "$PREFIX" ]]; then
    chown root:cache-meshy "$CATALOG_PATH"
  fi
}

write_unit() {
  if [[ "$DRY_RUN" == 1 ]]; then
    log "DRY-RUN: write systemd unit to $UNIT_PATH"
    return
  fi
  cat >"$UNIT_PATH" <<EOF
[Unit]
Description=Cache-Meshy LAN cache
After=network-online.target
Wants=network-online.target

[Service]
Type=simple
User=cache-meshy
Group=cache-meshy
UMask=0077
ExecStart=${RUN_BIN} serve --config ${PREFIX}/etc/cache-meshy/config.toml
Restart=always
RestartSec=3
AmbientCapabilities=CAP_NET_BIND_SERVICE
CapabilityBoundingSet=CAP_NET_BIND_SERVICE
NoNewPrivileges=true
PrivateTmp=true
ProtectSystem=strict
ProtectHome=true
ReadWritePaths=${PREFIX}/var/lib/cache-meshy ${PREFIX}/var/log/cache-meshy ${PREFIX}/etc/cache-meshy

[Install]
WantedBy=multi-user.target
EOF
  chmod 0644 "$UNIT_PATH"
}

release_asset() {
  case "$(uname -m)" in
    x86_64|amd64) echo "cache-meshy-linux-x86_64" ;;
    aarch64|arm64) echo "cache-meshy-linux-aarch64" ;;
    *) return 1 ;;
  esac
}

try_release_binary() {
  local asset
  asset="$(release_asset)" || return 1
  local binary="$TMP_DIR/$asset"
  local sums="$TMP_DIR/SHA256SUMS"
  log "Checking for a verified release binary..."
  if ! curl -fsSL --retry 2 -o "$binary" "$RELEASE_BASE/$asset"; then
    return 1
  fi
  if ! curl -fsSL --retry 2 -o "$sums" "$RELEASE_BASE/SHA256SUMS"; then
    warn "release checksum file is unavailable; refusing the unverified binary"
    return 1
  fi
  if ! (cd "$TMP_DIR" && grep "  $asset\$" SHA256SUMS | sha256sum -c - >/dev/null); then
    warn "release checksum verification failed; refusing the binary"
    return 1
  fi
  chmod 0755 "$binary"
  BINARY_PATH="$binary"
  log "Release binary checksum verified."
}

rust_is_new_enough() {
  command -v cargo >/dev/null 2>&1 || return 1
  local version major minor
  version="$(cargo --version | awk '{print $2}')"
  major="${version%%.*}"
  minor="${version#*.}"; minor="${minor%%.*}"
  [[ "$major" -gt 1 || ( "$major" == 1 && "$minor" -ge 75 ) ]]
}

build_from_source() {
  apt_install ca-certificates curl git build-essential pkg-config
  local source="$TMP_DIR/source"
  if [[ -n "$SOURCE_DIR" ]]; then
    [[ -f "$SOURCE_DIR/Cargo.toml" ]] || die "--source-dir does not contain Cargo.toml: $SOURCE_DIR"
    mkdir -p "$source"
    # Copy source without build output or local repository metadata.
    (cd "$SOURCE_DIR" && tar --exclude='./target' --exclude='./.git' -cf - .) \
      | (cd "$source" && tar -xf -)
  else
    log "No usable release binary yet; building from $REPO_URL ($REF)."
    git clone --depth 1 --branch "$REF" "$REPO_URL" "$source"
  fi

  if ! rust_is_new_enough; then
    log "Installing a pinned Rust toolchain for the source build..."
    export RUSTUP_HOME="$TMP_DIR/rustup"
    export CARGO_HOME="$TMP_DIR/cargo"
    curl -fsSL https://sh.rustup.rs | sh -s -- -y --profile minimal \
      --default-toolchain 1.85.0 --no-modify-path
    export PATH="$CARGO_HOME/bin:$PATH"
  fi
  (cd "$source" && cargo build --release --locked)
  BINARY_PATH="$source/target/release/cache-meshy"
  [[ -x "$BINARY_PATH" ]] || die "source build did not produce cache-meshy"
}

install_binary() {
  if [[ -n "$BINARY_PATH" ]]; then
    [[ -f "$BINARY_PATH" ]] || die "binary not found: $BINARY_PATH"
  elif [[ "$DRY_RUN" == 1 ]]; then
    log "DRY-RUN: download a verified release binary, or build from source if none exists"
    return
  elif [[ -n "$SOURCE_DIR" ]]; then
    build_from_source
  else
    apt_install ca-certificates curl
    if ! try_release_binary; then
      build_from_source
    fi
  fi
  run install -m 0755 "$BINARY_PATH" "$RUN_BIN"
  if [[ -z "$PREFIX" && "$DRY_RUN" == 0 ]]; then
    chown cache-meshy:cache-meshy "$RUN_BIN"
    chmod 0755 "$RUN_BIN"
  fi
  # CLI entry point; replaces the old root-owned copy on migration.
  run ln -sfn "$RUN_BIN" "$BIN_PATH"
}

management_port() {
  local port=""
  if [[ -r "$CONFIG_PATH" ]]; then
    port="$(sed -n 's/^[[:space:]]*management_listen[[:space:]]*=[[:space:]]*"[^"]*:\([0-9][0-9]*\)".*/\1/p' "$CONFIG_PATH" | head -n 1)"
  fi
  echo "${port:-8080}"
}

configure_firewall() {
  if [[ "$OPEN_FIREWALL" == 0 ]]; then
    log "Firewall unchanged. If UFW is active, allow TCP 80 from the LAN and restrict TCP 8080 to trusted LAN addresses."
    return
  fi
  if command -v ufw >/dev/null 2>&1 && ufw status | grep -q '^Status: active'; then
    run ufw allow 80/tcp comment 'Cache-Meshy proxy'
    run ufw allow 8080/tcp comment 'Cache-Meshy management'
    warn "UFW now allows TCP 8080. Restrict it to trusted LAN addresses if this VM is reachable from untrusted networks."
  else
    log "UFW is not active; no firewall rules were changed."
  fi
}

start_service() {
  if [[ -n "$PREFIX" ]]; then
    log "Prefix mode: systemd service was written but not started."
    return
  fi
  run systemctl daemon-reload
  run systemctl enable cache-meshy.service
  run systemctl restart cache-meshy.service
  if [[ "$DRY_RUN" == 1 ]]; then
    return
  fi
  local port
  port="$(management_port)"
  local attempt
  for attempt in $(seq 1 20); do
    if curl -fsS "http://127.0.0.1:${port}/healthz" >/dev/null 2>&1; then
      log "Health check passed: http://127.0.0.1:${port}/healthz"
      return
    fi
    sleep 1
  done
  systemctl status cache-meshy.service --no-pager || true
  die "service installed but health check failed on port $port; inspect: journalctl -u cache-meshy -n 100"
}

uninstall() {
  require_root
  if [[ -z "$PREFIX" ]]; then
    run systemctl disable --now cache-meshy.service || true
  fi
  run rm -f "$BIN_PATH" "$UNIT_PATH" "$RUN_BIN" "${RUN_BIN}.prev"
  if [[ -z "$PREFIX" ]]; then
    run systemctl daemon-reload || true
  fi
  if [[ "$PURGE" == 1 ]]; then
    run rm -rf "$CONFIG_DIR" "$DATA_DIR" "$LOG_DIR"
    log "Cache-Meshy removed, including config, data and logs."
  else
    log "Cache-Meshy binary and service removed. Config and data were kept:"
    log "  Config: $CONFIG_PATH"
    log "  Data:   $DATA_DIR"
  fi
}

main() {
  detect_distro
  if [[ "$UNINSTALL" == 1 ]]; then
    uninstall
    return
  fi
  require_root
  TMP_DIR="$(mktemp -d)"
  ensure_user
  ensure_dirs
  write_default_config
  write_default_catalog
  install_binary
  write_unit
  configure_firewall
  start_service

  log ""
  if [[ "$DRY_RUN" == 1 ]]; then log "Dry run complete; nothing was installed."; else log "Cache-Meshy is installed."; fi
  log "  Service: systemctl status cache-meshy"
  log "  Config:  $CONFIG_PATH"
  log "  Catalog: $CATALOG_PATH"
  log "  Data:    $DATA_DIR"
  log "  Logs:    journalctl -u cache-meshy -f"
  log "  Health:  curl http://127.0.0.1:$(management_port)/healthz"
  log "  Binary:  $RUN_BIN (panel self-update replaces this; CLI: $BIN_PATH)"
  log "  Panel:   http://<cache-vm-ip>:$(management_port)/"
  log "           (on this VM: http://127.0.0.1:$(management_port)/)"
  log "  Metrics: curl http://127.0.0.1:$(management_port)/api/metrics"
  log "  Keep TCP $(management_port) on a trusted LAN only; do not expose it to the internet."
  log ""
  log "Next router step: reserve a fixed IP for this VM. Transparent Microsoft"
  log "caching also needs a capable router to steer only selected Microsoft"
  log "TCP/80 traffic here; see docs/en/router.md or docs/fa/router.md."
}

main "$@"
