# Configuration Reference: `lqos.conf`

**Version: LibreQoS v3.** Complete operator reference for
`/etc/libreqos/lqos.conf`. Every section below is verified against
`src/src/rust/lqos_config/src/etc/v15/` at `origin/develop` `90f5d45ac`.

```{note}
In v3, the main config file is **`/etc/libreqos/lqos.conf`**. The control plane
ignores any leftover v2 `/etc/lqos.conf`, but `bridge_rs` still consults
`/etc/lqos.conf` as a fallback for root rates and `[tuning]` if the canonical
file does not provide them. Remove `/etc/lqos.conf` after migrating so stale
values cannot take effect.
```

## Parsing Rules: Strict vs. Tolerated Sections

- **`[dataplane]` is strict (`deny_unknown_fields`):** An unknown or typo'd
  key in `[dataplane]` is a hard parse error and stops startup loudly.
- **All other sections in `lqos.conf` are tolerant:** Retired v2 keys are
  ignored so upgraded configs continue to load cleanly.

## Top-Level Keys (`etc/v15/top_config.rs`)

| Key | Purpose | Default / Notes |
|---|---|---|
| `version` | Config schema version | `"1.5"` (managed by LibreQoS) |
| `lqos_directory` | Directory containing `network.json`, `ShapedDevices.csv`, `libreqos_network.json`, and `.keys/` | `"/opt/libreqos/src"` |
| `state_directory` | Optional override for persistent state | Defaults to `/opt/libreqos/state` |
| `node_id` / `node_name` | Node identifier and display name | Set during setup; used by Insight |
| `webserver_listen` | WebUI / `/api/v3` bind address | `"0.0.0.0:9123"` (plaintext HTTP); use `"[::]:9123"` on IPv6-only hosts; Caddy moves this to `"127.0.0.1:9123"` |
| `ui_language` | Node-wide default WebUI frame language | `"en"`, `"es"`, or `"pt-BR"` (optional; falls back to browser header, then `"en"`) |
| `qoo_profile_id` | Quality of Outcome profile selector | Optional |
| `rtt_thresholds` | `{ green_ms, yellow_ms, red_ms }` | Optional custom RTT color bands |
| `packet_capture_time` | Default packet capture duration (seconds) | Required field (no serde default; omitting it is a parse error) |

## `[dataplane]` — Root Link Rates (`etc/v15/dataplane.rs`, **strict**)

| Key | Type | Purpose |
|---|---|---|
| `download_mbps` | float (Mbps) | Root download link capacity (decimals accepted, e.g. `12.5`). Single source read by both `lqosd` and `bridge_rs`. |
| `upload_mbps` | float (Mbps) | Root upload link capacity (decimals accepted). |

```toml
[dataplane]
download_mbps = 10000
upload_mbps = 10000
```

```{warning}
**Worker-sizing note:** While `bridge_rs` reads root rates from `[dataplane]`,
`lqos_setup ports-plan` currently derives its worker count from
`[queues] downlink_bandwidth_mbps` / `uplink_bandwidth_mbps`. Keep `[dataplane]`
and `[queues]` bandwidth values aligned when changing link capacity.
```

## `[queues]` — Shaping Mode, SQM, and Workers (`etc/v15/queues.rs`)

| Key | Purpose | Default / Notes |
|---|---|---|
| `default_sqm` | Default leaf SQM for circuits without `sqm_override` | `"cake diffserv4"` |
| `queue_mode` | `"shape"` or `"observe"` — the canonical operator surface for the bridge | `"shape"` — `lqos_setup` renders it into the managed `50-ports.conf` as `LIBREQOS_DPDK_QUEUE_MODE`; restart `libreqos-bridge` to apply (the mode is boot-resolved). The typed `bridge.conf.queue_mode` is deprecated and loses to this value (see [Queue modes, SQM, and CakeCore](queue-modes-and-sqm.md)) |
| `downlink_bandwidth_mbps` / `uplink_bandwidth_mbps` | Fallback root rates (also read by `ports-plan`) | Keep aligned with `[dataplane]` |
| `generated_pn_download_mbps` / `generated_pn_upload_mbps` | Default rates for auto-generated parent nodes | Used by integrations |
| `workers` | Optional fixed DPDK worker core count. Applied on the next `libreqos-bridge` restart (the ports-plan oneshot re-renders `50-ports.conf`) | Unset = auto-sized from the link/cores/NIC queues |
| `override_available_queues` | Optional CAKE/placement queue-build count override (not NIC hardware queues) | Leave unset unless instructed |
| `use_binpacking` | Placement packing preference | Optional |

## `[bridge]` — Two-Port and Transparent Multi-Wire Bridge (`etc/v15/bridge.rs`)

For standard two-port bridges, `[bridge]` sets `to_internet` and `to_network`.

| Key | Purpose | Default / Notes |
|---|---|---|
| `mtu` | Optional IP MTU for the DPDK dataplane ports | `1500` — valid `576..=9000`; `lqos_setup` renders it into the managed `50-ports.conf` as `LIBREQOS_DPDK_MTU`; restart `libreqos-bridge` to apply |

For LAG / LACP pass-through deployments (`1..=8` transparent WAN↔LAN pairs on
one NUMA node), define `[[bridge.wires]]` instead:

```toml
[bridge]
# Standard single-wire fields remain valid; for multi-wire use [[bridge.wires]]:
[[bridge.wires]]
to_internet = "ens1f0"
to_network = "ens1f1"

[[bridge.wires]]
to_internet = "ens2f0"
to_network = "ens2f1"
```

Each entry may name a kernel netdev (resolved to its PCI BDF by `lqos_setup`
before DPDK bind) or a PCI BDF directly (for example `"0000:01:00.0"`). Every
interface across all wires must be distinct and on the same NUMA node. When
`[[bridge.wires]]` is present, it takes precedence over top-level
`to_internet`/`to_network` (and `lqos_setup tui` preserves the existing
`[[bridge.wires]]` list, so edits to single-pair interface fields in the TUI
do not take effect while `[[bridge.wires]]` is configured). See
[Network Deployment](network-deployment.md) for multi-wire wiring, NUMA,
worker sizing, and LACP/BFD rules.

## Other Live Sections in `lqos.conf`

| Section | Source (`etc/v15/`) | Purpose |
|---|---|---|
| `[bridge]` / `[dataplane_bridge]` / `[single_interface]` | `bridge.rs`, `dataplane_bridge.rs` | Two-port bridge, transparent multi-wire (`[[bridge.wires]]`), or on-a-stick VLAN configuration (managed by `lqos_setup`). |
| `[power]` | `power.rs` | CPU power profile (`balanced`, `performance`, `eco`) applied by `libreqos-power` at boot. See [CPU power profile](power.md). |
| `[ip_ranges]` | `ip_ranges.rs` | `ignore_subnets` and `allow_subnets` controlling which traffic is tracked/shaped. |
| `[flows]` | `flows.rs` | `do_not_track_subnets` and NetFlow v5/v9 exporter settings (`flow_timeout_seconds` is retired/ignored). |
| `[local_api]` | `local_api.rs` | Local `/api/v3` settings and key configuration. |
| `[long_term_stats]` | `long_term_stats.rs` | LibreQoS Insight uplink and license key. |
| `[radius_accounting]` / `[dynamic_circuits]` | `radius_accounting.rs`, `dynamic_circuits.rs` | RADIUS accounting listener and dynamic PPPoE/DHCP circuits. See [RADIUS](radius.md). |
| `[stormguard]` | `stormguard.rs` | Adaptive capacity controller inside `lqosd` (default `enabled = false`, `dry_run = true`). |
| `[topology]` | `topology.rs` | Active topology source (`ShapedDevices` vs `LibreQoS network` vs CRM integration). |
| `[integration_common]` + vendor blocks | `integration_common.rs`, `*_integration.rs` | Shared refresh cadence (`queue_refresh_interval_mins`) and UISP/Splynx/Sonar/Powercode/VISP/Netzur/ISPBox/WISPGate settings. See [Integrations](integrations.md). |
| `[maintenance_window]` / `[ap_polling]` / `[mikrotik_ipv6]` | `maintenance_window.rs`, `ap_polling.rs`, `mikrotik_ipv6.rs` | Scheduled maintenance windows, SNMP AP capacity polling, and MikroTik IPv6 prefix sync. |
| `[tuning]` | `tuning.rs` | Linux management-NIC tuning plus `worker_capacity_mbps` and `virtual_lanes_enabled` (default `false`; live fleet-wide toggle for [Virtual Lanes](virtual-lanes.md)). |
| `[peer_coordination]` | `peer_coordination.rs` | Optional peer coordination group: enable flag, shared key, peer addresses, and TCP port (default `9736`). Read at startup; see [Peer Coordination](peer-coordination.md). |

## Retired v2 Keys and Aliases

| Key | Status in v3 |
|---|---|
| `fast_queues_fq_codel`, `queue_check_period_ms`, `circuit_fallback_persist` | **Retired (ignored)** |
| `[treeguard]` block | **Retired (ignored)** |
| `queue_auto_virtualize_threshold_mbps`, `queue_visibility_policy` | **Retired (ignored)** — deep trees are native in v3 |
| `monitor_only` | **Alias** → `[queues] queue_mode` |
| `placement_budget_mbps` | **Alias** → `worker_capacity_mbps` |
| `compile_mode = "full2"` | **Alias** → `"full"` |
| `uisp_reporting_interval_seconds` | Migrated automatically to `integration_common.queue_refresh_interval_mins` |

## Verify Your Configuration

```bash
sudo lqosd --print-seam-state
journalctl -u libreqos-lqosd -n 50 --no-pager
```

---

*Verified at `origin/develop` `90f5d45ac`.*
