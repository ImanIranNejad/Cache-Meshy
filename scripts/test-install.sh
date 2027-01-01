#!/usr/bin/env bash
set -Eeuo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
TMP="$(mktemp -d)"
trap 'rm -rf "$TMP"' EXIT

cat >"$TMP/os-release" <<'EOF'
ID=ubuntu
PRETTY_NAME="Ubuntu test"
EOF
export CACHE_MESHY_OS_RELEASE="$TMP/os-release"

# A stand-in binary that reports an exact version and accepts
# check-config, like the real one.
make_binary() {
  local path="$1" version="$2"
  cat >"$path" <<EOF
#!/bin/sh
case "\$1" in
  --version) echo "cache-meshy $version" ;;
  check-config) echo "config ok" ;;
  *) echo "unknown" >&2; exit 1 ;;
esac
EOF
  chmod +x "$path"
}
make_binary "$TMP/cache-meshy" "0.5.6"
make_binary "$TMP/cache-meshy-old" "0.5.5"

"$ROOT/install.sh" --prefix "$TMP/root" --binary "$TMP/cache-meshy" >/dev/null

test -x "$TMP/root/var/lib/cache-meshy/bin/cache-meshy"
# CLI is a root-owned copy, not a symlink to the service binary.
test -f "$TMP/root/usr/local/bin/cache-meshy"
test ! -L "$TMP/root/usr/local/bin/cache-meshy"
test -x "$TMP/root/usr/local/bin/cache-meshy"
grep -q "ExecStart=$TMP/root/var/lib/cache-meshy/bin/cache-meshy serve" "$TMP/root/etc/systemd/system/cache-meshy.service"
grep -q '^check_on_panel_load = true$' "$TMP/root/etc/cache-meshy/config.toml"
grep -q '^binary_path = "/var/lib/cache-meshy/bin/cache-meshy"$' "$TMP/root/etc/cache-meshy/config.toml"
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
# An existing directory keeps its mode across reruns.
chmod 0750 "$TMP/root/var/lib/cache-meshy/cache"

"$ROOT/install.sh" --prefix "$TMP/root" --binary "$TMP/cache-meshy" --update >/dev/null
grep -q 'operator change' "$TMP/root/etc/cache-meshy/config.toml"
grep -q 'operator catalog' "$TMP/root/etc/cache-meshy/software.toml"
grep -q 'keep me' "$TMP/root/var/lib/cache-meshy/cache/objects/keep"
test "$(stat -c %a "$TMP/root/var/lib/cache-meshy/cache")" = "750"
# Previous binary kept for rollback.
test -x "$TMP/root/var/lib/cache-meshy/bin/cache-meshy.prev"
test -x "$TMP/root/usr/local/bin/cache-meshy.prev"

# Downgrade is refused by default, allowed only explicitly.
if "$ROOT/install.sh" --prefix "$TMP/root" --binary "$TMP/cache-meshy-old" >/dev/null 2>&1; then
  echo "downgrade was not refused" >&2
  exit 1
fi
"$ROOT/install.sh" --prefix "$TMP/root" --binary "$TMP/cache-meshy-old" --allow-downgrade >/dev/null
"$ROOT/install.sh" --prefix "$TMP/root" --binary "$TMP/cache-meshy" >/dev/null

# A binary that does not report an exact version is rejected.
cp /bin/true "$TMP/not-cache-meshy"
if "$ROOT/install.sh" --prefix "$TMP/root" --binary "$TMP/not-cache-meshy" >/dev/null 2>&1; then
  echo "unversioned binary was not rejected" >&2
  exit 1
fi

# Flag conflicts and --purge alone are rejected without installing.
for args in "--purge" "--update --uninstall" "--binary $TMP/cache-meshy --source-dir $ROOT" "--uninstall --open-firewall"; do
  # shellcheck disable=SC2086
  if "$ROOT/install.sh" --prefix "$TMP/root" $args >/dev/null 2>&1; then
    echo "conflicting flags were not rejected: $args" >&2
    exit 1
  fi
done
test -f "$TMP/root/etc/cache-meshy/config.toml"

# Custom paths/ports in the config are honored in the unit.
python3 - "$TMP/root/etc/cache-meshy/config.toml" <<'PY'
import pathlib, sys
path = pathlib.Path(sys.argv[1])
text = path.read_text()
text = text.replace('management_listen = "0.0.0.0:8080"', 'management_listen = "0.0.0.0:18080"')
text = text.replace('proxy_listen = "0.0.0.0:80"', 'proxy_listen = "0.0.0.0:18081"')
text = text.replace('cache_dir = "/var/lib/cache-meshy/cache"', 'cache_dir = "/srv/custom-cache"')
path.write_text(text)
PY
"$ROOT/install.sh" --prefix "$TMP/root" --binary "$TMP/cache-meshy" >/dev/null
grep -q "ReadWritePaths=.*$TMP/root/srv/custom-cache" "$TMP/root/etc/systemd/system/cache-meshy.service"
test -d "$TMP/root/srv/custom-cache"
printf 'custom data' >"$TMP/root/srv/custom-cache/keep"

"$ROOT/install.sh" --prefix "$TMP/root" --uninstall >/dev/null
test ! -e "$TMP/root/usr/local/bin/cache-meshy"
test ! -e "$TMP/root/var/lib/cache-meshy/bin/cache-meshy"
test -f "$TMP/root/etc/cache-meshy/config.toml"
test -f "$TMP/root/var/lib/cache-meshy/cache/objects/keep"
test -f "$TMP/root/srv/custom-cache/keep"

# Purge removes default and custom locations.
"$ROOT/install.sh" --prefix "$TMP/root" --uninstall --purge >/dev/null
test ! -e "$TMP/root/etc/cache-meshy"
test ! -e "$TMP/root/var/lib/cache-meshy"
test ! -e "$TMP/root/srv/custom-cache"

# A symlinked managed directory is refused, never followed.
mkdir -p "$TMP/elsewhere" "$TMP/root2/etc"
ln -s "$TMP/elsewhere" "$TMP/root2/etc/cache-meshy"
if "$ROOT/install.sh" --prefix "$TMP/root2" --binary "$TMP/cache-meshy" >/dev/null 2>&1; then
  echo "symlinked config dir was not refused" >&2
  exit 1
fi
test ! -e "$TMP/elsewhere/config.toml"

cat >"$TMP/os-release" <<'EOF'
ID=fedora
PRETTY_NAME="Fedora test"
EOF
if "$ROOT/install.sh" --dry-run >/dev/null 2>&1; then
  echo "unsupported distro was not rejected" >&2
  exit 1
fi

echo "installer tests passed"
