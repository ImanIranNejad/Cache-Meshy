# Software repository

The repository stores selected installers locally so WinSetly or a shop script
can download them over the LAN and run the recorded silent-install arguments.

## What works now

- Catalog schema for `winget`, `chocolatey` and `manual` sources.
- Version records with filename, size, SHA-256, release date and optional
  source URL.
- Hash/size verification with `cache-meshy verify-catalog`.
- Current+previous retention logic and dry-run pruning.
- LAN serving with Range support:

```text
http://<cache-vm>:8080/software/<app-id>/<version>/<filename>
```

Live discovery/downloading from winget or Chocolatey is not implemented yet.
For now, place a verified installer at:

```text
/var/lib/cache-meshy/software/<app-id>/<version>/<filename>
```

and add its real size and SHA-256 to `/etc/cache-meshy/software.toml`.
See `examples/software.toml` in the repository.

## Verify and prune

```bash
sudo cache-meshy verify-catalog
sudo cache-meshy prune-software          # dry run
sudo cache-meshy prune-software --apply  # remove older than current+previous
```

Retention orders versions by `released_at`, then catalog order for equal
dates. Keep dates accurate.

## Client behavior

No MITM or custom CA is used. Therefore a customer manually running
`winget install` or `choco install` does not automatically use this
repository. The supported path is WinSetly or the shop installer script
downloading the exact catalog file from the LAN and verifying it before use.
