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
4. If no usable release exists, clones the repository and builds from source.
   Rust/build packages are installed only for this fallback.
5. Creates the `cache-meshy` system user and group.
6. Creates `/etc/cache-meshy`, `/var/lib/cache-meshy` and
   `/var/log/cache-meshy`.
7. Installs `/usr/local/bin/cache-meshy`.
8. Writes config/catalog only when they do not already exist.
9. Installs, enables and restarts `cache-meshy.service`.
10. Waits for `GET /healthz` and prints the panel URL, paths and next router step.

Rerunning the same command updates the binary/service and preserves config,
catalog and cache data.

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

`--open-firewall` only changes UFW when UFW is already active. It allows TCP
80 and 8080; restrict 8080 to trusted LAN addresses afterwards if the VM can
be reached from untrusted networks. Without the flag, the installer does not
change firewall rules.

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
Release assets are named `cache-meshy-linux-x86_64` and `cache-meshy-linux-aarch64`, published together with a `SHA256SUMS` file in standard `sha256sum` format (`<sha256>  <filename>` per line). The installer downloads the asset matching the machine architecture from the latest release and refuses it if checksum verification fails.
