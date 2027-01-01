#!/usr/bin/env bash
set -Eeuo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
TMP="$(mktemp -d)"
trap 'rm -rf "$TMP"' EXIT

cat >"$TMP/os-release" <<'EOF'
ID=ubuntu
PRETTY_NAME="Ubuntu test"
EOF

# A tiny stand-in binary is enough to test file placement and preservation.
cp /bin/true "$TMP/cache-meshy"

export CACHE_MESHY_OS_RELEASE="$TMP/os-release"
"$ROOT/install.sh" --prefix "$TMP/root" --binary "$TMP/cache-meshy" >/dev/null

test -x "$TMP/root/var/lib/cache-meshy/bin/cache-meshy"
test -L "$TMP/root/usr/local/bin/cache-meshy"
test -x "$TMP/root/usr/local/bin/cache-meshy"
grep -q "ExecStart=$TMP/root/var/lib/cache-meshy/bin/cache-meshy serve" "$TMP/root/etc/systemd/system/cache-meshy.service"
grep -q '^check_on_panel_load = true$' "$TMP/root/etc/cache-meshy/config.toml"
test -f "$TMP/root/etc/cache-meshy/config.toml"
test -f "$TMP/root/etc/cache-meshy/software.toml"
test -f "$TMP/root/etc/systemd/system/cache-meshy.service"
grep -q '^setup_completed = false$' "$TMP/root/etc/cache-meshy/config.toml"
grep -q '^Restart=always$' "$TMP/root/etc/systemd/system/cache-meshy.service"
grep -q '^UMask=0077$' "$TMP/root/etc/systemd/system/cache-meshy.service"

printf '\n# operator change\n' >>"$TMP/root/etc/cache-meshy/config.toml"
printf '\n# operator catalog\n' >>"$TMP/root/etc/cache-meshy/software.toml"
mkdir -p "$TMP/root/var/lib/cache-meshy/cache/objects"
printf 'keep me' >"$TMP/root/var/lib/cache-meshy/cache/objects/keep"

"$ROOT/install.sh" --prefix "$TMP/root" --binary "$TMP/cache-meshy" --update >/dev/null
grep -q 'operator change' "$TMP/root/etc/cache-meshy/config.toml"
grep -q 'operator catalog' "$TMP/root/etc/cache-meshy/software.toml"
grep -q 'keep me' "$TMP/root/var/lib/cache-meshy/cache/objects/keep"

"$ROOT/install.sh" --prefix "$TMP/root" --uninstall >/dev/null
test ! -e "$TMP/root/usr/local/bin/cache-meshy"
test ! -e "$TMP/root/var/lib/cache-meshy/bin/cache-meshy"
test -f "$TMP/root/etc/cache-meshy/config.toml"
test -f "$TMP/root/var/lib/cache-meshy/cache/objects/keep"

cat >"$TMP/os-release" <<'EOF'
ID=fedora
PRETTY_NAME="Fedora test"
EOF
if "$ROOT/install.sh" --dry-run >/dev/null 2>&1; then
  echo "unsupported distro was not rejected" >&2
  exit 1
fi

echo "installer tests passed"
