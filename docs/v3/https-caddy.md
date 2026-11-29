# Optional HTTPS with Caddy

**Version: LibreQoS v3.**

LibreQoS can put the WebUI and the API behind Caddy so operators reach it over
HTTPS. This is optional; LibreQoS works without it.

## Turn it on

Open **Configuration → SSL Setup** in the WebUI and choose **Setup SSL**.
LibreQoS installs Caddy and writes its configuration for you.

## Two certificate modes

- **Enter an external hostname** such as `libreqos.example.com`. Caddy requests
  a public certificate from Let's Encrypt. Browsers trust it automatically once
  DNS and inbound access to the host are correct.
- **Leave the hostname blank.** Caddy secures LibreQoS by its management IP
  address, using Caddy's local certificate authority. Traffic is still
  encrypted, but each operator computer must trust Caddy's local root
  certificate before browser warnings stop.

## What changes

- Operators use `https://your-hostname/` or `https://your-management-ip/`
  instead of `http://your_shaper_ip:9123`.
- The WebUI listener moves to `127.0.0.1:9123`, and Caddy proxies to it.
- The API at `/api/v3`, with its documentation at `/api/v3/docs`, is part of
  `lqosd` and is served on the same HTTPS address. There is no second upstream
  to configure. All `/api/v3` data routes require a local API key in the
  `x-bearer` header (`/api/v3/docs` and `/api/v3/openapi.json` are
  intentionally public on the management listener); create keys under
  **Configuration → License & Services → Local API Keys**.

HTTPS covers only the management interface. The DPDK dataplane ports are not
affected.

## Local certificate mode

With the hostname left blank, Caddy's local root certificate is at:

```text
/var/lib/caddy/.local/share/caddy/pki/authorities/local/root.crt
```

Trust that certificate on each operator workstation that opens the WebUI.

## Turn it off

Open **Configuration → SSL Setup** and choose **Disable SSL**. LibreQoS then:

- removes the Caddy configuration it manages;
- restores the WebUI listener that was set before HTTPS was turned on, or, if
  none was set, the default (port `9123` on all IPv4 addresses);
- returns operators to plain HTTP on the management IP and port `9123`.

On hosts that turned HTTPS on with a beta before beta20.23, turning it off can leave
the WebUI on `127.0.0.1:9123`, which only the host itself can reach. To fix
that, remove the `webserver_listen` line from `/etc/libreqos/lqos.conf` (or set
it to `"0.0.0.0:9123"`) and run `sudo systemctl restart libreqos-lqosd`.

## Security-Hardening Baseline

HTTPS is one layer of host security. For production ISP deployments, also apply
this baseline:

- **Isolate the management plane:** Keep SSH, WebUI (`:443` / `:9123`), and
  `/api/v3` on a dedicated out-of-band management NIC and firewall those ports
  to trusted NOC/operator subnets only.
- **Default listener awareness:** Without Caddy, `lqosd` listens in plaintext
  on `0.0.0.0:9123` (IPv6-only hosts must set `webserver_listen = "[::]:9123"`).
  With Caddy enabled, Caddy terminates TLS on port `443` and proxies to
  `127.0.0.1:9123`.
- **Service privilege posture:** `libreqos-lqosd` and `libreqos-bridge` run as
  `root` (required for DPDK/hugepages/NIC access). Restrict SSH access, use
  SSH keys, and never log in interactively as a LibreQoS service account
  (also avoids `systemd-logind` `RemoveIPC` issues).
- **Least-privilege WebUI accounts:** Create read-only accounts for L1 support
  staff and reserve admin accounts for network engineers.
- **Local API key hygiene:** `/api/v3` data routes require an `x-bearer` key,
  while `/api/v3/docs` and `/api/v3/openapi.json` are intentionally public on
  the management listener. Local API keys **do not expire automatically** —
  issue one key per integration and rotate/revoke keys immediately if exposed.
- **Keep time synchronized (NTP):** Accurate system time is required for TLS
  certificates, licence validation, and RTT/Insight timestamps.
