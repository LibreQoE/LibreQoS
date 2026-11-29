# Licensing, Backup, and Disaster Recovery

**Version: LibreQoS v3.** How v3 circuit licensing works, what happens at the
unlicensed cap, and how to back up and restore a LibreQoS v3 host cleanly.

---

## 1. Licensing and Entitlements

LibreQoS v3 separates three distinct credentials/entitlements:

| Entitlement | Where Configured | What It Governs |
|---|---|---|
| **Dataplane Circuit Licence** | Installed via WebUI (**Configuration → License & Services**) / `LIBREQOS_DPDK_LICENSE_FILE` | Maximum number of shaped circuits in `bridge_rs`. |
| **LibreQoS Insight Licence** | `[long_term_stats]` in `/etc/libreqos/lqos.conf` (WebUI **Configuration → License & Services**) | Cloud/multi-node long-term telemetry upload to Insight. |
| **Local API Keys (`x-bearer`)** | WebUI **Configuration → License & Services → Local API Keys** | Authentication for `/api/v3` requests. Keys do not expire automatically; rotate them manually if exposed. |

### Fail-Closed 1,000-Circuit Cap (Unlicensed Posture)

`bridge_rs` verifies its signed circuit licence at startup (`bridge_rs/src/license.rs`):

- **Without a valid licence** (missing, expired, or unverifiable), the bridge
  fails closed to **1,000 shaped circuits**.
- **What happens beyond the cap:** Circuits beyond the 1,000-circuit floor are
  **forwarded unshaped** — traffic is not dropped, so subscribers stay online,
  but circuits past the cap do not receive rate limits or CakeCore AQM.
- **With a valid licence:** The bridge enforces either the explicit licensed
  circuit cap or unlimited circuits (per your grant).

### Verify Licence Posture

Check **Configuration → License & Services** in Node Manager, or inspect the
bridge startup logs:

```bash
journalctl -u libreqos-bridge -n 100 --no-pager | grep -i license
```

---

## 2. Backup Inventory

Back up these paths on a regular schedule (and before every upgrade or
hardware migration):

| Path | Contents |
|---|---|
| `/etc/libreqos/lqos.conf` | Main v3 configuration (rates, integrations, queues, Insight, RADIUS, StormGuard). |
| `/etc/libreqos/bridge.conf` | Typed JSON bridge runtime config. |
| `/etc/libreqos/bridge.env` | Operator bridge environment overrides (and any custom `bridge.env.d/60-*.conf` drop-ins; do not restore hardware-specific `50-ports.conf` onto different NICs). |
| `/var/lib/libreqos-bridge/bridge_lkg.json` | Last-Known-Good shaping transaction (allows immediate shaping on boot). |
| `/opt/libreqos/state/` | Persistent runtime state and compiled topology/shaping inputs. |
| `/opt/libreqos/src/network.json`, `ShapedDevices.csv`, `libreqos_network.json` | Topology and subscriber definitions (or your configured `lqos_directory`). |
| `/opt/libreqos/src/.keys/` | Node/API key material. |
| `/opt/libreqos/src/lqusers.toml` (`<lqos_directory>/lqusers.toml`) | Node Manager user accounts. |
| RADIUS secret files | Any external secret files referenced by `[radius_accounting]` in `lqos.conf`. |
| Licence grant file | Signed dataplane licence file (if stored outside `/etc/libreqos/`). |

### Example Backup Command

```bash
BK=/var/backups/libreqos-full-$(date +%Y%m%dT%H%M%S)
sudo install -d -m 0700 "$BK"
sudo tar -czf "$BK/libreqos-backup.tar.gz" \
  --ignore-failed-read \
  /etc/libreqos \
  /var/lib/libreqos-bridge/bridge_lkg.json \
  /opt/libreqos/state \
  /opt/libreqos/src/network.json \
  /opt/libreqos/src/ShapedDevices.csv \
  /opt/libreqos/src/libreqos_network.json \
  /opt/libreqos/src/lqusers.toml \
  /opt/libreqos/src/.keys
```

Copy the resulting archive off-box to secure backup storage (it contains
integration credentials, RADIUS secrets, and API keys).

---

## 3. Disaster Recovery / Bare-Metal Restore Order

When rebuilding a failed LibreQoS v3 server on replacement hardware:

1. **Prepare the OS and install matched v3 packages** (`libreqos-preflight`,
   `libreqos`, `libreqos-dataplane`) following
   [Installing LibreQoS v3](install.md).
2. **Stop services before restoring state:**
   ```bash
   sudo systemctl stop libreqos-bridge libreqos-scheduler libreqos-lqosd
   ```
3. **Restore configuration and state files** in this order:
   - `/etc/libreqos/lqos.conf`, `bridge.conf`, `bridge.env`, and any custom
     `60-*.conf` drop-ins. *(Remove any copied `50-ports.conf` if the
     replacement server has different PCI BDFs or NIC models.)*
   - `/opt/libreqos/src/` topology files (`network.json`, `ShapedDevices.csv`,
     `libreqos_network.json`, `.keys/`), `lqusers.toml`, RADIUS secrets, and
     licence file.
   - `/opt/libreqos/state/` and `/var/lib/libreqos-bridge/bridge_lkg.json`.
4. **Re-run NIC selection on the replacement hardware:**
   ```bash
   sudo lqos_setup tui
   ```
   Select the replacement server's dataplane NICs and save so `50-ports.conf`
   and DPDK bindings match the new PCI addresses.
5. **Verify health before returning production traffic:**
   ```bash
   systemctl is-active libreqos-lqosd libreqos-scheduler libreqos-bridge
   lqosd --print-seam-state
   journalctl -u libreqos-bridge --since "-5 min" | grep FATAL
   ```

---

*Verified at `origin/develop` `90f5d45ac`.*
