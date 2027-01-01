#!/usr/bin/env bash
set -Eeuo pipefail

# Cache-Meshy installer for Debian and Ubuntu.
# Safe to rerun: existing config, catalog and cache data are preserved.
#
# Binary layout:
#   /var/lib/cache-meshy/bin/cache-meshy  service binary, owned by the
#       cache-meshy service user so the panel can self-update it.
#   /usr/local/bin/cache-meshy            root-owned CLI copy, updated
#       only by this installer (never a symlink to the service binary,
#       so `sudo cache-meshy ...` never executes a file the service
#       user can replace). After a panel update the CLI may lag one
#       version behind until the installer is rerun.

REPO_URL="https://github.com/ImanIranNejad/Cache-Meshy.git"
REF=""
REF_SET=0
REPO_SET=0
UPDATE_SET=0
PREFIX="${CACHE_MESHY_PREFIX:-}"
OS_RELEASE_FILE="${CACHE_MESHY_OS_RELEASE:-/etc/os-release}"
SOURCE_DIR=""
BINARY_PATH=""
BINARY_VERSION=""
DRY_RUN=0
UNINSTALL=0
PURGE=0
OPEN_FIREWALL=0
ALLOW_DOWNGRADE=0
TMP_DIR=""

usage() {
  cat <<'EOF'
Usage: install.sh [options]

Options:
  --update              Reinstall/update the binary and service (default action)
  --uninstall           Remove the binaries and service; keep config and data
  --purge               With --uninstall only: also remove config, data and logs
  --allow-downgrade     Permit installing an older version than the installed one
  --dry-run             Print the plan without changing the system
  --ref REF             Release tag/branch: release assets are fetched from
                        this ref, and the source-build fallback clones it.
                        Default: latest release (source fallback is pinned
                        to that release tag, not a moving branch)
  --repo URL            Git repository URL. GitHub repos also provide the
                        release-binary download; other repos build from source
  --source-dir PATH     Build from an existing local checkout
  --binary PATH         Install an existing local binary (testing/offline use)
  --open-firewall       Allow the configured proxy/management ports in UFW
                        when UFW is active
  --prefix PATH         Install under a prefix (testing only; skips systemd/user)
  -h, --help            Show this help
EOF
}

while [[ $# -gt 0 ]]; do
  case "$1" in
    --update) UPDATE_SET=1; shift ;;
    --uninstall) UNINSTALL=1; shift ;;
    --purge) PURGE=1; shift ;;
    --allow-downgrade) ALLOW_DOWNGRADE=1; shift ;;
    --dry-run) DRY_RUN=1; shift ;;
    --ref) REF="${2:?--ref needs a value}"; REF_SET=1; shift 2 ;;
    --repo) REPO_URL="${2:?--repo needs a value}"; REPO_SET=1; shift 2 ;;
    --source-dir) SOURCE_DIR="${2:?--source-dir needs a value}"; shift 2 ;;
    --binary) BINARY_PATH="${2:?--binary needs a value}"; shift 2 ;;
    --open-firewall) OPEN_FIREWALL=1; shift ;;
    --prefix) PREFIX="${2:?--prefix needs a value}"; shift 2 ;;
    -h|--help) usage; exit 0 ;;
    *) echo "Unknown option: $1" >&2; usage >&2; exit 2 ;;
  esac
done

log() { printf '%s\n' "$*"; }
warn() { printf 'Warning: %s\n' "$*" >&2; }
die() { printf 'Error: %s\n' "$*" >&2; exit 1; }

# Flag conflicts are rejected up front, before anything is touched.
if [[ "$PURGE" == 1 && "$UNINSTALL" == 0 ]]; then
  die "--purge only works together with --uninstall; refusing to install or purge anything"
fi
if [[ "$UNINSTALL" == 1 && "$UPDATE_SET" == 1 ]]; then
  die "--update and --uninstall conflict"
fi
if [[ "$UNINSTALL" == 1 && ( -n "$BINARY_PATH" || -n "$SOURCE_DIR" || "$OPEN_FIREWALL" == 1 || "$REF_SET" == 1 || "$REPO_SET" == 1 ) ]]; then
  die "--binary/--source-dir/--open-firewall/--ref/--repo do not apply to --uninstall"
fi
if [[ -n "$BINARY_PATH" && -n "$SOURCE_DIR" ]]; then
  die "--binary and --source-dir conflict"
fi
if [[ -n "$PREFIX" && "$OPEN_FIREWALL" == 1 ]]; then
  die "--open-firewall does not apply to --prefix (testing) installs"
fi

BIN_PATH="${PREFIX}/usr/local/bin/cache-meshy"
DATA_DIR="${PREFIX}/var/lib/cache-meshy"
RUN_BIN="${DATA_DIR}/bin/cache-meshy"
CONFIG_DIR="${PREFIX}/etc/cache-meshy"
CONFIG_PATH="${CONFIG_DIR}/config.toml"
LOG_DIR="${PREFIX}/var/log/cache-meshy"
UNIT_PATH="${PREFIX}/etc/systemd/system/cache-meshy.service"

# Config-derived paths/ports, filled by load_config_settings. Defaults
# match the generated config; an existing config overrides them and
# the installer honors the custom values in the unit, firewall,
# health check and purge.
CFG_CACHE_DIR="/var/lib/cache-meshy/cache"
CFG_SOFTWARE_DIR="/var/lib/cache-meshy/software"
CFG_CATALOG_PATH="/etc/cache-meshy/software.toml"
CFG_OBSERVATION_LOG="/var/log/cache-meshy/observations.jsonl"
CFG_METRICS_PATH="/var/lib/cache-meshy/metrics.json"
CFG_BINARY_PATH="/var/lib/cache-meshy/bin/cache-meshy"
CFG_PROXY_PORT="80"
CFG_MANAGEMENT_PORT="8080"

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

# A managed path must never be a symlink: chown/chmod/write through a
# planted link would modify files outside the install layout.
refuse_symlink() {
  if [[ -L "$1" ]]; then
    die "refusing to follow symlink at managed path: $1 (remove it and rerun)"
  fi
}

# Map a config path into the prefix for testing installs.
effective_path() {
  local path="$1"
  if [[ -n "$PREFIX" && "$path" != "$PREFIX"/* ]]; then
    printf '%s%s' "$PREFIX" "$path"
  else
    printf '%s' "$path"
  fi
}

config_value() {
  # config_value KEY DEFAULT -- read a simple key = "value" from config.
  local key="$1" default="$2" value=""
  if [[ -r "$CONFIG_PATH" ]]; then
    value="$(sed -n "s/^[[:space:]]*${key}[[:space:]]*=[[:space:]]*\"\\([^\"]*\\)\".*/\\1/p" "$CONFIG_PATH" | head -n 1)"
  fi
  printf '%s' "${value:-$default}"
}

config_port() {
  local key="$1" default="$2" value port
  value="$(config_value "$key" "")"
  port="${value##*:}"
  if [[ "$port" =~ ^[0-9]+$ ]] && (( port >= 1 && port <= 65535 )); then
    printf '%s' "$port"
  else
    printf '%s' "$default"
  fi
}

load_config_settings() {
  if [[ -e "$CONFIG_PATH" ]]; then
    refuse_symlink "$CONFIG_PATH"
  fi
  CFG_CACHE_DIR="$(config_value cache_dir "$CFG_CACHE_DIR")"
  CFG_SOFTWARE_DIR="$(config_value software_dir "$CFG_SOFTWARE_DIR")"
  CFG_CATALOG_PATH="$(config_value catalog_path "$CFG_CATALOG_PATH")"
  CFG_OBSERVATION_LOG="$(config_value observation_log "$CFG_OBSERVATION_LOG")"
  CFG_METRICS_PATH="$(config_value metrics_path "$CFG_METRICS_PATH")"
  CFG_BINARY_PATH="$(config_value binary_path "$CFG_BINARY_PATH")"
  CFG_PROXY_PORT="$(config_port proxy_listen 80)"
  CFG_MANAGEMENT_PORT="$(config_port management_listen 8080)"
  # The service binary lives where the config says (panel updates
  # replace exactly that file); default is under the data dir.
  RUN_BIN="$(effective_path "$CFG_BINARY_PATH")"
  local path
  for path in "$CFG_CACHE_DIR" "$CFG_SOFTWARE_DIR" "$CFG_CATALOG_PATH" \
      "$CFG_OBSERVATION_LOG" "$CFG_METRICS_PATH" "$CFG_BINARY_PATH"; do
    case "$path" in
      /*) ;;
      *) die "config paths must be absolute: $path" ;;
    esac
    if [[ "$path" == *[[:space:]\"\']* ]]; then
      die "config paths must not contain whitespace or quotes: $path"
    fi
  done
  if [[ "$RUN_BIN" == "$BIN_PATH" ]]; then
    warn "binary_path points at the CLI path ($BIN_PATH): the service user will own the file sudo executes. Set binary_path to /var/lib/cache-meshy/bin/cache-meshy to separate them."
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

# Create a directory only when missing; an existing directory keeps
# its mode (the operator may have tightened it deliberately).
ensure_dir() {
  local path="$1" mode="${2:-0755}"
  refuse_symlink "$path"
  if [[ -d "$path" ]]; then
    return
  fi
  if [[ -e "$path" ]]; then
    die "expected a directory but found a file: $path"
  fi
  run install -d -m "$mode" "$path"
}

chown_tree_no_follow() {
  # Recursive ownership fix that never follows symlinks inside the
  # tree (find does not follow by default; chown -h changes the link
  # itself, not its target).
  local path="$1"
  refuse_symlink "$path"
  if [[ -d "$path" ]]; then
    find "$path" -xdev -exec chown -h cache-meshy:cache-meshy {} +
  fi
}

ensure_dirs() {
  local cache_dir software_dir catalog_dir log_dir metrics_dir bin_dir
  cache_dir="$(effective_path "$CFG_CACHE_DIR")"
  software_dir="$(effective_path "$CFG_SOFTWARE_DIR")"
  catalog_dir="$(dirname "$(effective_path "$CFG_CATALOG_PATH")")"
  log_dir="$(dirname "$(effective_path "$CFG_OBSERVATION_LOG")")"
  metrics_dir="$(dirname "$(effective_path "$CFG_METRICS_PATH")")"
  bin_dir="$(dirname "$RUN_BIN")"
  ensure_dir "$(dirname "$BIN_PATH")"
  ensure_dir "$CONFIG_DIR" 0700
  ensure_dir "$DATA_DIR"
  ensure_dir "$bin_dir"
  ensure_dir "$cache_dir"
  ensure_dir "$software_dir"
  ensure_dir "$catalog_dir"
  ensure_dir "$log_dir"
  ensure_dir "$metrics_dir"
  ensure_dir "$LOG_DIR"
  ensure_dir "$(dirname "$UNIT_PATH")"
  if [[ -z "$PREFIX" && "$DRY_RUN" == 0 ]]; then
    chown_tree_no_follow "$DATA_DIR"
    chown_tree_no_follow "$LOG_DIR"
    # Custom locations outside the default trees.
    local dir
    for dir in "$cache_dir" "$software_dir" "$log_dir" "$metrics_dir" "$bin_dir"; do
      case "$dir" in
        "$DATA_DIR"|"$DATA_DIR"/*|"$LOG_DIR"|"$LOG_DIR"/*) ;;
        *) chown_tree_no_follow "$dir" ;;
      esac
    done
    # The panel writes settings back to config.toml, so the service
    # user owns the config directory/file (0700/0600: it may hold a
    # token). Symlinks are refused, never followed.
    refuse_symlink "$CONFIG_DIR"
    chown cache-meshy:cache-meshy "$CONFIG_DIR"
    chmod 0700 "$CONFIG_DIR"
    if [[ -e "$CONFIG_PATH" ]]; then
      refuse_symlink "$CONFIG_PATH"
      chown cache-meshy:cache-meshy "$CONFIG_PATH"
      chmod 0600 "$CONFIG_PATH"
    fi
    local catalog_path
    catalog_path="$(effective_path "$CFG_CATALOG_PATH")"
    if [[ -e "$catalog_path" ]]; then
      refuse_symlink "$catalog_path"
      chown root:cache-meshy "$catalog_path"
      chmod 0640 "$catalog_path"
    fi
  fi
}

print_default_config() {
  cat <<'EOF'
proxy_listen = "0.0.0.0:80"
management_listen = "0.0.0.0:8080"
cache_dir = "/var/lib/cache-meshy/cache"
software_dir = "/var/lib/cache-meshy/software"
catalog_path = "/etc/cache-meshy/software.toml"
observation_log = "/var/log/cache-meshy/observations.jsonl"
metrics_path = "/var/lib/cache-meshy/metrics.json"
binary_path = "/var/lib/cache-meshy/bin/cache-meshy"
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
}

write_default_config() {
  refuse_symlink "$CONFIG_PATH"
  if [[ -e "$CONFIG_PATH" ]]; then
    log "Keeping existing config: $CONFIG_PATH"
    return
  fi
  if [[ "$DRY_RUN" == 1 ]]; then
    log "DRY-RUN: write default config to $CONFIG_PATH"
    return
  fi
  local tmp="$TMP_DIR/config.toml.new"
  print_default_config >"$tmp"
  install -m 0600 "$tmp" "$CONFIG_PATH"
  if [[ -z "$PREFIX" ]]; then
    chown cache-meshy:cache-meshy "$CONFIG_PATH"
  fi
}

write_default_catalog() {
  local catalog_path
  catalog_path="$(effective_path "$CFG_CATALOG_PATH")"
  refuse_symlink "$catalog_path"
  if [[ -e "$catalog_path" ]]; then
    log "Keeping existing software catalog: $catalog_path"
    return
  fi
  if [[ "$DRY_RUN" == 1 ]]; then
    log "DRY-RUN: write example software catalog to $catalog_path"
    return
  fi
  local tmp="$TMP_DIR/software.toml.new"
  cat >"$tmp" <<'EOF'
# Add selected applications here. See docs/en/software-repository.md or
# docs/fa/software-repository.md in the Cache-Meshy repository.
apps = []
EOF
  install -m 0640 "$tmp" "$catalog_path"
  if [[ -z "$PREFIX" ]]; then
    chown root:cache-meshy "$catalog_path"
  fi
}

write_unit() {
  refuse_symlink "$UNIT_PATH"
  if [[ "$DRY_RUN" == 1 ]]; then
    log "DRY-RUN: write systemd unit to $UNIT_PATH"
    return
  fi
  # ReadWritePaths honors custom config locations (ProtectSystem=
  # strict makes everything else read-only for the service).
  local rw_paths=()
  local dir
  for dir in \
    "$(effective_path "$CFG_CACHE_DIR")" \
    "$(effective_path "$CFG_SOFTWARE_DIR")" \
    "$(dirname "$(effective_path "$CFG_OBSERVATION_LOG")")" \
    "$(dirname "$(effective_path "$CFG_METRICS_PATH")")" \
    "$(dirname "$RUN_BIN")" \
    "$CONFIG_DIR" \
    "$(dirname "$(effective_path "$CFG_CATALOG_PATH")")"; do
    case " ${rw_paths[*]} " in
      *" $dir "*) ;;
      *) rw_paths+=("$dir") ;;
    esac
  done
  local tmp="$TMP_DIR/cache-meshy.service.new"
  cat >"$tmp" <<EOF
[Unit]
Description=Cache-Meshy LAN cache
After=network-online.target
Wants=network-online.target

[Service]
Type=simple
User=cache-meshy
Group=cache-meshy
UMask=0077
ExecStart=${RUN_BIN} serve --config ${CONFIG_PATH}
Restart=always
RestartSec=3
AmbientCapabilities=CAP_NET_BIND_SERVICE
CapabilityBoundingSet=CAP_NET_BIND_SERVICE
NoNewPrivileges=true
PrivateTmp=true
ProtectSystem=strict
ProtectHome=true
ReadWritePaths=${rw_paths[*]}

[Install]
WantedBy=multi-user.target
EOF
  install -m 0644 "$tmp" "$UNIT_PATH"
}

release_asset() {
  case "$(uname -m)" in
    x86_64|amd64) echo "cache-meshy-linux-x86_64" ;;
    aarch64|arm64) echo "cache-meshy-linux-aarch64" ;;
    *) return 1 ;;
  esac
}

# owner/repo when REPO_URL is a GitHub URL, empty otherwise.
github_slug() {
  local url="$REPO_URL"
  url="${url%.git}"
  case "$url" in
    https://github.com/*) printf '%s' "${url#https://github.com/}" ;;
    http://github.com/*) printf '%s' "${url#http://github.com/}" ;;
    git@github.com:*) printf '%s' "${url#git@github.com:}" ;;
    ssh://git@github.com/*) printf '%s' "${url#ssh://git@github.com/}" ;;
    *) printf '' ;;
  esac
}

# Download URL base for release assets, honoring --repo and --ref.
release_base() {
  local slug
  slug="$(github_slug)"
  [[ -n "$slug" ]] || return 1
  if [[ "$REF_SET" == 1 ]]; then
    printf 'https://github.com/%s/releases/download/%s' "$slug" "$REF"
  else
    printf 'https://github.com/%s/releases/latest/download' "$slug"
  fi
}

# curl download that reports the HTTP status. Echoes the status code;
# returns non-zero only on transport failure.
download_with_status() {
  local url="$1" dest="$2" code
  code="$(curl -sSL --connect-timeout 10 --max-time 300 \
    -o "$dest" -w '%{http_code}' "$url")" || return 1
  printf '%s' "$code"
}

# Retry transport failures and 5xx; 404 and other statuses return at once.
download_retry() {
  local url="$1" dest="$2" code attempt
  for attempt in 1 2 3; do
    if code="$(download_with_status "$url" "$dest")"; then
      case "$code" in
        5*) ;;
        *) printf '%s' "$code"; return 0 ;;
      esac
    fi
    [[ "$attempt" == 3 ]] || sleep 2
  done
  return 1
}

# Returns: 0 = verified binary ready in BINARY_PATH
#          1 = no release asset (404): caller may build from source
# Hard failures (checksum mismatch, missing sums, other HTTP errors)
# die immediately: a tampered or broken release must never silently
# fall back to something else.
try_release_binary() {
  local asset base
  asset="$(release_asset)" || return 1
  base="$(release_base)" || return 1
  local binary="$TMP_DIR/$asset"
  local sums="$TMP_DIR/SHA256SUMS"
  log "Checking for a verified release binary..."
  local code
  code="$(download_retry "$base/$asset" "$binary")" \
    || die "release download failed (network error): $base/$asset"
  if [[ "$code" == 404 ]]; then
    log "No release binary asset at $base/$asset (404)."
    return 1
  fi
  [[ "$code" == 200 ]] || die "release download failed with HTTP $code: $base/$asset"
  code="$(download_retry "$base/SHA256SUMS" "$sums")" \
    || die "checksum download failed (network error): $base/SHA256SUMS"
  [[ "$code" == 200 ]] \
    || die "release binary exists but SHA256SUMS is unavailable (HTTP $code); refusing the unverified binary"
  if ! grep -q "  $asset\$" "$sums"; then
    die "SHA256SUMS does not list $asset; refusing the unverified binary"
  fi
  if ! (cd "$TMP_DIR" && grep "  $asset\$" SHA256SUMS | sha256sum -c - >/dev/null); then
    die "release checksum verification FAILED for $asset; refusing the binary and not falling back"
  fi
  chmod 0755 "$binary"
  BINARY_PATH="$binary"
  log "Release binary checksum verified."
}

# Latest release tag for the GitHub repo, for pinning the source
# fallback. Empty when it cannot be determined.
latest_release_tag() {
  local slug json tag
  slug="$(github_slug)"
  [[ -n "$slug" ]] || return 0
  json="$(curl -fsSL --connect-timeout 10 --max-time 30 \
    -H 'Accept: application/vnd.github+json' \
    "https://api.github.com/repos/$slug/releases/latest" 2>/dev/null)" || return 0
  tag="$(printf '%s' "$json" | sed -n 's/.*"tag_name"[[:space:]]*:[[:space:]]*"\([^"]*\)".*/\1/p' | head -n 1)"
  printf '%s' "$tag"
}

rust_is_new_enough() {
  command -v cargo >/dev/null 2>&1 || return 1
  local version major minor
  version="$(cargo --version | awk '{print $2}')"
  major="${version%%.*}"
  minor="${version#*.}"; minor="${minor%%.*}"
  [[ "$major" -gt 1 || ( "$major" == 1 && "$minor" -ge 85 ) ]]
}

build_from_source() {
  apt_install ca-certificates curl tzdata git build-essential pkg-config
  local source="$TMP_DIR/source"
  if [[ -n "$SOURCE_DIR" ]]; then
    [[ -f "$SOURCE_DIR/Cargo.toml" ]] || die "--source-dir does not contain Cargo.toml: $SOURCE_DIR"
    mkdir -p "$source"
    # Copy source without build output or local repository metadata.
    (cd "$SOURCE_DIR" && tar --exclude='./target' --exclude='./.git' -cf - .) \
      | (cd "$source" && tar -xf -)
  else
    local ref="$REF"
    if [[ "$REF_SET" == 0 ]]; then
      # Pin the fallback to the latest release tag, never a moving
      # branch: what gets built is exactly a published release.
      ref="$(latest_release_tag)"
      [[ -n "$ref" ]] || die "cannot determine the latest release tag of $REPO_URL to pin the source build; pass --ref TAG explicitly"
    fi
    log "Building from source: $REPO_URL ($ref)."
    git clone --depth 1 --branch "$ref" "$REPO_URL" "$source" \
      || die "git clone failed for $REPO_URL at ref $ref"
  fi

  if ! rust_is_new_enough; then
    log "Installing a pinned Rust toolchain (1.85.0) for the source build..."
    export RUSTUP_HOME="$TMP_DIR/rustup"
    export CARGO_HOME="$TMP_DIR/cargo"
    curl -fsSL https://sh.rustup.rs | sh -s -- -y --profile minimal \
      --default-toolchain 1.85.0 --no-modify-path
    export PATH="$CARGO_HOME/bin:$PATH"
    rust_is_new_enough || die "Rust >= 1.85 is required for the source build"
  fi
  (cd "$source" && cargo build --release --locked)
  BINARY_PATH="$source/target/release/cache-meshy"
  [[ -x "$BINARY_PATH" ]] || die "source build did not produce cache-meshy"
}

# Exact "cache-meshy X.Y.Z" version of a binary, empty when it does
# not report one.
binary_version() {
  local output
  output="$("$1" --version 2>/dev/null)" || return 0
  if [[ "$output" =~ ^cache-meshy\ ([0-9]+\.[0-9]+\.[0-9]+)$ ]]; then
    printf '%s' "${BASH_REMATCH[1]}"
  fi
}

# version_lt A B: true when A < B (numeric X.Y.Z compare).
version_lt() {
  local IFS=.
  # shellcheck disable=SC2206
  local a=($1) b=($2)
  local i
  for i in 0 1 2; do
    if (( a[i] < b[i] )); then return 0; fi
    if (( a[i] > b[i] )); then return 1; fi
  done
  return 1
}

# Validate the candidate binary and the config it will run with,
# before anything on the system is changed. Refuses downgrades.
validate_candidate() {
  [[ -f "$BINARY_PATH" ]] || die "binary not found: $BINARY_PATH"
  [[ -x "$BINARY_PATH" ]] || chmod 0755 "$BINARY_PATH"
  BINARY_VERSION="$(binary_version "$BINARY_PATH")"
  [[ -n "$BINARY_VERSION" ]] \
    || die "candidate binary does not report an exact 'cache-meshy X.Y.Z' version: $BINARY_PATH"
  log "Candidate binary version: $BINARY_VERSION"

  # Config validation with the new binary: the existing config when
  # there is one, otherwise the default that is about to be written.
  local check_config="$CONFIG_PATH"
  if [[ ! -e "$CONFIG_PATH" ]]; then
    check_config="$TMP_DIR/default-config.toml"
    print_default_config >"$check_config"
  else
    refuse_symlink "$CONFIG_PATH"
  fi
  if ! "$BINARY_PATH" check-config --config "$check_config" >/dev/null; then
    die "candidate binary rejects the config ($check_config); nothing was changed. Fix the config or use a matching version."
  fi

  # Downgrade refusal against both installed copies.
  if [[ "$ALLOW_DOWNGRADE" == 0 ]]; then
    local installed_path installed_version
    for installed_path in "$RUN_BIN" "$BIN_PATH"; do
      if [[ -x "$installed_path" && ! -L "$installed_path" ]]; then
        # Never execute the service-user-owned binary as root just to
        # read its version; drop to the service user when possible.
        if [[ -z "$PREFIX" && "$(id -u)" == 0 ]] && id cache-meshy >/dev/null 2>&1 \
            && command -v runuser >/dev/null 2>&1; then
          installed_version="$(runuser -u cache-meshy -- "$installed_path" --version 2>/dev/null | sed -n 's/^cache-meshy \([0-9][0-9]*\.[0-9][0-9]*\.[0-9][0-9]*\)$/\1/p')"
        else
          installed_version="$(binary_version "$installed_path")"
        fi
        if [[ -n "$installed_version" ]] && version_lt "$BINARY_VERSION" "$installed_version"; then
          die "refusing to downgrade Cache-Meshy $installed_version -> $BINARY_VERSION (pass --allow-downgrade if this is intentional)"
        fi
      fi
    done
  fi
}

prepare_binary() {
  if [[ -n "$BINARY_PATH" ]]; then
    validate_candidate
    return
  fi
  if [[ "$DRY_RUN" == 1 ]]; then
    if [[ -n "$SOURCE_DIR" ]]; then
      log "DRY-RUN: build from local source dir $SOURCE_DIR (Rust >= 1.85 required)"
    else
      log "DRY-RUN: download a verified release binary (404 falls back to a source build pinned to the release tag; checksum mismatch is a hard failure)"
    fi
    return
  fi
  if [[ -n "$SOURCE_DIR" ]]; then
    build_from_source
  else
    apt_install ca-certificates curl tzdata
    if ! try_release_binary; then
      build_from_source
    fi
  fi
  validate_candidate
}

# Atomically install SRC as DEST with MODE and OWNER (empty owner =
# keep current user, prefix mode). The previous DEST is kept as
# DEST.prev (unless KEEP_PREV=0, used by rollback itself). Staging in
# the destination directory + rename means a running binary is never
# written in place (no ETXTBSY, no half-written binary).
install_atomic() {
  local src="$1" dest="$2" mode="$3" owner="$4" keep_prev="${5:-1}"
  refuse_symlink "$dest"
  local dir stage
  dir="$(dirname "$dest")"
  stage="$dir/.cache-meshy-stage-$$"
  rm -f "$stage"
  install -m "$mode" "$src" "$stage"
  if [[ -n "$owner" ]]; then
    chown "$owner" "$stage"
  fi
  sync "$stage" 2>/dev/null || true
  if [[ "$keep_prev" == 1 && -f "$dest" ]]; then
    local prev_stage="$dir/.cache-meshy-prev-stage-$$"
    rm -f "$prev_stage"
    install -m "$mode" "$dest" "$prev_stage"
    if [[ -n "$owner" ]]; then
      chown "$owner" "$prev_stage"
    fi
    sync "$prev_stage" 2>/dev/null || true
    mv -f "$prev_stage" "${dest}.prev"
  fi
  mv -f "$stage" "$dest"
  sync "$dir" 2>/dev/null || true
}

install_binaries() {
  if [[ "$DRY_RUN" == 1 ]]; then
    log "DRY-RUN: atomically install service binary to $RUN_BIN and root-owned CLI copy to $BIN_PATH (previous kept as .prev)"
    return
  fi
  local service_owner="" cli_owner=""
  if [[ -z "$PREFIX" ]]; then
    service_owner="cache-meshy:cache-meshy"
    cli_owner="root:root"
  fi
  install_atomic "$BINARY_PATH" "$RUN_BIN" 0755 "$service_owner"
  # Root-owned CLI copy (see layout note at the top). In prefix mode
  # both are plain files owned by the invoking user.
  if [[ "$BIN_PATH" != "$RUN_BIN" ]]; then
    install_atomic "$BINARY_PATH" "$BIN_PATH" 0755 "$cli_owner"
  fi
}

configure_firewall() {
  if [[ "$OPEN_FIREWALL" == 0 ]]; then
    log "Firewall unchanged. If UFW is active, allow TCP $CFG_PROXY_PORT from the LAN and restrict TCP $CFG_MANAGEMENT_PORT to trusted LAN addresses."
    return
  fi
  if command -v ufw >/dev/null 2>&1 && ufw status | grep -q '^Status: active'; then
    run ufw allow "$CFG_PROXY_PORT/tcp" comment 'Cache-Meshy proxy'
    run ufw allow "$CFG_MANAGEMENT_PORT/tcp" comment 'Cache-Meshy management'
    warn "UFW now allows TCP $CFG_MANAGEMENT_PORT. Restrict it to trusted LAN addresses if this VM is reachable from untrusted networks."
  else
    log "UFW is not active; no firewall rules were changed."
  fi
}

health_check() {
  # Bounded per-attempt timeout; ~20 attempts total.
  local attempt
  for attempt in $(seq 1 20); do
    if curl -fsS --connect-timeout 1 --max-time 2 \
        "http://127.0.0.1:${CFG_MANAGEMENT_PORT}/healthz" >/dev/null 2>&1; then
      return 0
    fi
    sleep 1
  done
  return 1
}

start_service() {
  if [[ -n "$PREFIX" ]]; then
    log "Prefix mode: systemd service was written but not started."
    return 0
  fi
  run systemctl daemon-reload
  run systemctl enable cache-meshy.service
  run systemctl restart cache-meshy.service
  if [[ "$DRY_RUN" == 1 ]]; then
    return 0
  fi
  if health_check; then
    log "Health check passed: http://127.0.0.1:${CFG_MANAGEMENT_PORT}/healthz"
    return 0
  fi
  return 1
}

# Health-check failure after an update: restore the previous binary
# (both copies) and restart, so a bad release does not leave the shop
# without a working cache.
rollback_binaries() {
  local restored=0
  if [[ -f "${RUN_BIN}.prev" ]]; then
    install_atomic "${RUN_BIN}.prev" "$RUN_BIN" 0755 "cache-meshy:cache-meshy" 0
    restored=1
  fi
  if [[ "$BIN_PATH" != "$RUN_BIN" && -f "${BIN_PATH}.prev" ]]; then
    install_atomic "${BIN_PATH}.prev" "$BIN_PATH" 0755 "root:root" 0
    restored=1
  fi
  [[ "$restored" == 1 ]]
}

purge_path() {
  # Remove one purge target, refusing obviously dangerous roots.
  local path="$1"
  case "$path" in
    /|/etc|/usr|/usr/local|/var|/var/lib|/var/log|/home|/root|"")
      die "refusing to purge unsafe path from config: '$path'"
      ;;
  esac
  refuse_symlink "$path"
  run rm -rf "$path"
}

uninstall() {
  require_root
  load_config_settings
  if [[ -z "$PREFIX" && "$DRY_RUN" == 0 ]]; then
    systemctl disable --now cache-meshy.service || true
  elif [[ -z "$PREFIX" ]]; then
    run systemctl disable --now cache-meshy.service
  fi
  run rm -f "$BIN_PATH" "${BIN_PATH}.prev" "$UNIT_PATH" \
    "$RUN_BIN" "${RUN_BIN}.prev" "${RUN_BIN}.update-pending"
  if [[ -z "$PREFIX" ]]; then
    run systemctl daemon-reload || true
  fi
  if [[ "$PURGE" == 1 ]]; then
    # Default trees plus every custom location from the config.
    purge_path "$CONFIG_DIR"
    purge_path "$DATA_DIR"
    purge_path "$LOG_DIR"
    local custom
    for custom in \
      "$(effective_path "$CFG_CACHE_DIR")" \
      "$(effective_path "$CFG_SOFTWARE_DIR")"; do
      case "$custom" in
        "$CONFIG_DIR"|"$DATA_DIR"|"$LOG_DIR"|"$CONFIG_DIR"/*|"$DATA_DIR"/*|"$LOG_DIR"/*) ;;
        *) purge_path "$custom" ;;
      esac
    done
    run rm -f "$(effective_path "$CFG_METRICS_PATH")" \
      "$(dirname "$(effective_path "$CFG_METRICS_PATH")")/service-state.json" \
      "$(effective_path "$CFG_OBSERVATION_LOG")" \
      "$(effective_path "$CFG_CATALOG_PATH")"
    log "Cache-Meshy removed, including config, data and logs."
  else
    log "Cache-Meshy binaries and service removed. Config and data were kept:"
    log "  Config: $CONFIG_PATH"
    log "  Data:   $DATA_DIR"
  fi
}

main() {
  detect_distro
  TMP_DIR="$(mktemp -d)"
  if [[ "$UNINSTALL" == 1 ]]; then
    uninstall
    return
  fi
  require_root
  load_config_settings
  # Obtain and validate the binary before changing anything.
  prepare_binary
  ensure_user
  ensure_dirs
  write_default_config
  write_default_catalog
  install_binaries
  write_unit
  configure_firewall
  if ! start_service; then
    systemctl status cache-meshy.service --no-pager || true
    if [[ -z "$PREFIX" ]] && rollback_binaries; then
      warn "health check failed for the new binary; rolled back to the previous binary and restarting"
      systemctl restart cache-meshy.service || true
      if health_check; then
        die "update failed its health check and was rolled back; the previous version is running again. Inspect: journalctl -u cache-meshy -n 100"
      fi
      die "update failed its health check, rollback was restored but health still fails; inspect: journalctl -u cache-meshy -n 100"
    fi
    die "service installed but health check failed on port $CFG_MANAGEMENT_PORT; inspect: journalctl -u cache-meshy -n 100"
  fi

  log ""
  if [[ "$DRY_RUN" == 1 ]]; then log "Dry run complete; nothing was installed."; else log "Cache-Meshy is installed."; fi
  log "  Service: systemctl status cache-meshy"
  log "  Config:  $CONFIG_PATH"
  log "  Catalog: $(effective_path "$CFG_CATALOG_PATH")"
  log "  Data:    $DATA_DIR"
  log "  Logs:    journalctl -u cache-meshy -f"
  log "  Health:  curl http://127.0.0.1:${CFG_MANAGEMENT_PORT}/healthz"
  log "  Binary:  $RUN_BIN (service binary; panel self-update replaces this)"
  log "  CLI:     $BIN_PATH (root-owned copy; rerun the installer to refresh it after a panel update)"
  log "  Panel:   http://<cache-vm-ip>:${CFG_MANAGEMENT_PORT}/"
  log "           (on this VM: http://127.0.0.1:${CFG_MANAGEMENT_PORT}/)"
  log "  Metrics: curl http://127.0.0.1:${CFG_MANAGEMENT_PORT}/api/metrics"
  log "  Keep TCP ${CFG_MANAGEMENT_PORT} on a trusted LAN only; do not expose it to the internet."
  log ""
  log "Next router step: reserve a fixed IP for this VM. Transparent Microsoft"
  log "caching also needs a capable router to steer only selected Microsoft"
  log "TCP/80 traffic here; see docs/en/router.md or docs/fa/router.md."
}

main "$@"
