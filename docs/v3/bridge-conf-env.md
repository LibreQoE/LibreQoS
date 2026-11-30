# Bridge Runtime Configuration: `bridge.conf` and `bridge.env`

**Version: LibreQoS v3.** How to configure the DPDK bridge (`bridge_rs`)
safely, which files you may edit, and which files are managed automatically.

## File Ownership Map

| Path | Editable by Operator? | Purpose |
|---|---|---|
| `/etc/libreqos/bridge.conf` | **Yes (strict JSON)** | Typed runtime config (`RuntimeConfig`, `bridge_rs/src/config.rs`). Unknown keys **refuse startup** (`deny_unknown_fields`). |
| `/etc/libreqos/bridge.env` | **Yes** | Operator environment overrides for `libreqos-bridge`. Edit this file — never edit the systemd unit file directly. |
| `/etc/libreqos/bridge.env.d/50-ports.conf` | **No (generated)** | Managed by `lqos_setup ports-plan` (NIC PCI BDFs, worker count, queues). Do not hand-edit. |
| `/etc/libreqos/bridge.env.d/60-*.conf` | **Yes (custom drop-ins)** | Optional operator drop-ins (for example `60-tunnel.conf` for `LIBREQOS_DPDK_TUNNEL_CLASSIFICATION=1`). |
| `/var/lib/libreqos-bridge/bridge_lkg.json` | **No (runtime state)** | Persisted Last-Known-Good shaping plan used on reboot/restart. Back up before upgrades. |

## `/etc/libreqos/bridge.conf` (Strict Typed JSON)

`bridge.conf` is parsed with `deny_unknown_fields` — any unknown or retired key
stops `libreqos-bridge` from starting with `invalid runtime config … unknown field`.

Key fields verified in `rust/libreqos_dpdk/bridge_rs/src/config.rs` (`RuntimeConfig`):

| Field | Type | Default / Notes |
|---|---|---|
| `schema_version` | integer | Required schema version. |
| `interface_topology` | object | Optional startup-only `groups`, `stick` (`lan_vlan` / `wan_vlan`), or `wires` (`{"mode": "wires", "wires": [{"wan": "<bdf>", "lan": "<bdf>"}, ...]}`) topology. Managed by `lqos_setup`. |
| `queue_mode` | `"shape"` \| `"observe"` | Defaults to `"shape"`. Authoritative typed setting read by `bridge_rs` (wins over `LIBREQOS_DPDK_QUEUE_MODE`); requires `systemctl restart libreqos-bridge`. |
| `tunnel_classification` | boolean | Default `false`. Enables `vxlan+ip` tunnel matching. |
| `worker_utilization_interval_ms` | integer | Per-worker utilization rollup interval in ms (`0` disables). |
| `circuit`, `circuit_commit`, `circuit_ceil`, `download_circuit`, `upload_circuit` | `{ bps \| kbps \| mbps }` | Optional typed rate caps (exactly one unit field must be set). |

```{warning}
**Retired `bridge.conf` keys:** Remove any legacy `circuit_capacity` key or
`bandwidth` block from `bridge.conf`. Root link rates belong in
`/etc/libreqos/lqos.conf` under `[dataplane]`.
```

## Common `/etc/libreqos/bridge.env` Variables

`bridge.env` is transitional while remaining operator knobs migrate into
`lqos.conf` and `bridge.conf`. Key variables operators may encounter:

| Variable | Default | Purpose |
|---|---|---|
| `LIBREQOS_LKG_FILE` | `/var/lib/libreqos-bridge/bridge_lkg.json` | Persistent LKG file path. **Must not** point to `/run` (cleared at boot). |
| `LIBREQOS_ANALYTICS_SOCKET` | Set by package | Unix socket path shared by `libreqos-bridge` and `libreqos-lqosd` for live telemetry. |
| `LIBREQOS_DPDK_QUEUE_MODE` | `shape` | Fallback bridge queue mode (`shape` or `observe`) when `bridge.conf.queue_mode` is unset; requires restarting `libreqos-bridge`. |
| `LIBREQOS_DPDK_DYNAMIC_CAKE` | `0` (off) | Set to `1` on an all-CAKE tree to allocate CakeCore only to active circuits (idle circuits use FIFO). |
| `LIBREQOS_DPDK_PLACEMENT_AUTOBALANCE` | `0` (off) | Set to `1` only if one worker stays heavily skewed for long periods; moves briefly pause workers. |
| `LIBREQOS_DPDK_TUNNEL_CLASSIFICATION` | `0` (off) | Set to `1` to enable `vxlan+ip` classification from `libreqos_network.json`. |
| `LIBREQOS_DPDK_LEAF_QDISC` | `codel` | Fallback uniform leaf qdisc used when a tree has mixed circuit SQM types. |
| `LQOS_DPDK_WIRE_BDFS` | Generated (`50-ports.conf`) | Multi-wire PCI BDF pairs (`wan0/lan0,wan1/lan1,...`) written by `lqos_setup` for multi-wire bind, restore, EAL attach, and status reporting. Do not hand-edit. |

## Applying Changes and Verifying

Changes to `bridge.conf` or `bridge.env` take effect on a bridge restart
(drain traffic to your bypass path first if possible):

```bash
sudo systemctl restart libreqos-bridge
systemctl is-active libreqos-bridge
journalctl -u libreqos-bridge -n 50 --no-pager | grep -E "FATAL|ACTIVE|Placement"
lqosd --print-seam-state
```

---

*Verified at `origin/develop` `90f5d45ac`.*
