# Installation

## Requirements

- Debian or Ubuntu VM. Other distributions are rejected by the installer.
- Internet access for the first install/update.
- A fixed IP or DHCP reservation for the VM.
- Recommended starting point: 2 vCPU, 4 GB RAM, about 300 GB NVMe for cache data.
- LAN-only access to TCP 8080. TCP 80 is used by the proxy listener.

## One command

```bash
curl -fsSL https://raw.githubusercontent.com/ImanIranNejad/Cache-Meshy/main/install.sh | sudo bash
```

What it does:

1. Detects Debian/Ubuntu and CPU architecture.
2. Installs only missing prerequisites.
3. Tries the latest release binary and verifies it against `SHA256SUMS`.
   A checksum mismatch (or a missing `SHA256SUMS`) is a hard failure:
   the installer stops instead of silently using something else.
4. Only a `404` (no binary asset for this architecture/release) falls
   back to building from source, pinned to that release tag — never a
   moving branch. Rust >= 1.85 is required for the source build; a
   pinned toolchain is installed into a temp dir when the system Rust
   is older. Build packages are installed only for this fallback.
5. Creates the `cache-meshy` system user and group.
6. Creates `/etc/cache-meshy`, `/var/lib/cache-meshy` and
   `/var/log/cache-meshy`.
7. Validates the candidate binary (exact version) and the config it
   will run with before changing anything, refuses downgrades, then
   atomically installs the service binary and the root-owned CLI copy
   `/usr/local/bin/cache-meshy`, keeping the previous ones as `.prev`.
8. Writes config/catalog only when they do not already exist.
9. Installs, enables and restarts `cache-meshy.service`.
10. Waits for `GET /healthz` (on the configured management port) and
    prints the panel URL, paths and next router step. If the health
    check fails after an update, the previous binary is restored and
    the service restarted automatically.

Rerunning the same command updates the binary/service and preserves config,
catalog and cache data. Custom paths and ports in an existing config
(`cache_dir`, `software_dir`, `catalog_path`, `binary_path`, listen
ports, ...) are honored in the systemd unit, firewall option, health
check and `--purge`.

## Options

Download the script first if you want to inspect it or use options:

```bash
curl -fsSLO https://raw.githubusercontent.com/ImanIranNejad/Cache-Meshy/main/install.sh
chmod +x install.sh
sudo ./install.sh --dry-run
sudo ./install.sh --update
sudo ./install.sh --open-firewall
sudo ./install.sh --uninstall
sudo ./install.sh --uninstall --purge
```

`--open-firewall` only changes UFW when UFW is already active. It allows
the configured proxy and management ports (default TCP 80 and 8080);
restrict the management port to trusted LAN addresses afterwards if the
VM can be reached from untrusted networks. Without the flag, the
installer does not change firewall rules.

`--ref TAG` fetches release assets from that tag and clones that ref for
a source build; `--repo URL` changes the repository for both the
release download (GitHub repos) and the source clone. Conflicting flags
are rejected, and `--purge` without `--uninstall` refuses to do
anything. `--allow-downgrade` permits installing an older version.

## First checks

```bash
systemctl status cache-meshy
curl http://127.0.0.1:8080/healthz
curl http://127.0.0.1:8080/api/metrics
sudo cache-meshy check-config
sudo cache-meshy status
journalctl -u cache-meshy -n 100 --no-pager
```

Open `http://<cache-vm-ip>:8080/` for the monitoring panel. From another LAN
PC, replace `127.0.0.1` with the VM fixed IP. If health works
locally but not from the LAN, check the VM firewall and whether the PCs are on
the same LAN/VLAN.
Release assets are named `cache-meshy-linux-x86_64` and `cache-meshy-linux-aarch64`, published together with a `SHA256SUMS` file in standard `sha256sum` format (`<sha256>  <filename>` per line). The installer downloads the asset matching the machine architecture from the latest release (or `--ref`) and hard-fails if checksum verification fails.

## Panel self-update and the binary layout

The runnable service binary lives at `/var/lib/cache-meshy/bin/cache-meshy`
(or the config's `binary_path`), owned by the `cache-meshy` service user
so the panel can replace it. `/usr/local/bin/cache-meshy` is a separate
**root-owned CLI copy**, updated only by the installer — deliberately
not a symlink, so `sudo cache-meshy ...` never executes a file the
service user can replace. After a panel update the CLI may lag one
version behind (`cache-meshy --version` shows its version); rerun the
installer to refresh it.

**Check for updates** asks GitHub for the latest release, and **Update
now** downloads the architecture asset plus `SHA256SUMS`, verifies the
SHA-256, sanity-runs the new binary (`--version` must exactly match the
tag), validates it against the real config, keeps the previous one as
`cache-meshy.prev`, swaps atomically, drains in-flight proxy transfers,
and restarts the service. The new version health-checks itself after
the restart and rolls back automatically if it cannot serve. Cache,
config and catalog are untouched.

Existing installs need **one last installer rerun** to migrate from the
old layout; after that, updates happen from the panel. A release
without the binary/`SHA256SUMS` assets attached cannot be installed
from the panel (it says so instead of breaking); attach the assets to
the release first.
