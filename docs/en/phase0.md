# Phase-0 Microsoft test

Goal: prove what Windows Update and driver downloads actually request on the
current network before changing router steering.

## Safe setup

1. Install Cache-Meshy on the VM and reserve a fixed IP.
2. Confirm `curl http://<cache-vm>:8080/healthz` from a test PC.
3. On one test PC only, set the HTTP proxy to `<cache-vm>` port `80`.
   Do not set an HTTPS proxy. Do not change DNS or gateway.
4. Keep `unknown_host_policy = "passthrough"` for the first test.
5. Note the current time and, if possible, start with a PC that still needs a
   Windows cumulative update or a driver from Windows Update.

## Trigger downloads

- Windows Settings -> Windows Update -> Check for updates -> download/install.
- Or Device Manager -> update a driver through Windows Update.
- Browse a few normal HTTPS websites afterwards to confirm they still work.

Watch logs on the VM:

```bash
journalctl -u cache-meshy -f
sudo tail -f /var/log/cache-meshy/observations.jsonl
curl http://127.0.0.1:8080/status
```

Then repeat the same download from a second PC using the same explicit proxy
setting, or reinstall the same update/driver where practical.

## Success criteria

- Observation log shows Microsoft hosts, methods, redacted paths, ranges,
  status and bytes.
- At least one eligible payload logs `MISS-STORED`.
- The second request for the same payload logs `HIT`.
- Normal websites and HTTPS remain unaffected.
- Removing the test proxy setting returns the PC to normal immediately.

## Failure criteria and what to send back

Send back:

- `/var/log/cache-meshy/observations.jsonl` for the test window.
- `curl http://127.0.0.1:8080/status` output.
- Windows version, update KB/driver name, and approximate download size.
- Whether the first and second downloads completed, and any Windows error code.
- Router/modem model and whether clients use it for DNS and DHCP.

If everything is HTTPS or no Microsoft HTTP payload appears, that is a real
result: transparent caching coverage is smaller than hoped and the design must
be adjusted before router work.
