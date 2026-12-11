# Bridge Runtime Configuration: `bridge.conf` and `bridge.env`

**Version: LibreQoS v3.** How to configure the DPDK bridge (`bridge_rs`)
safely, which files you may edit, and which files are managed automatically.

## File Ownership Map

| Path | Editable by Operator? | Purpose |
|---|---|---|
| `/etc/libreqos/bridge.conf` | **Yes (strict JSON)** | Typed runtime config (`RuntimeConfig`, `bridge_rs/src/config.rs`). Unknown keys **refuse startup** (`deny_unknown_fields`). |
| `/etc/libreqos/bridge.env` | **Yes** | Operator environment overrides for `libreqos-bridge`. Edit this file — never edit the systemd unit file directly. |
| `/etc/libreqos/bridge.env.d/50-ports.conf` | **No (generated)** | The managed bridge runtime plan, derived at every bridge start by `libreqos-ports-plan.service` from persisted NIC facts + the current `lqos.conf` (NIC PCI BDFs, worker/queue counts, `queue_mode`, MTU). Do not hand-edit. |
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
| `queue_mode` | `"shape"` \| `"observe"` | **Deprecated.** The operator surface is `lqos.conf [queues] queue_mode`, rendered into `50-ports.conf` as `LIBREQOS_DPDK_QUEUE_MODE`, which now WINS. A typed value is still read as a warned fallback only when no env value exists; remove it. Requires `systemctl restart libreqos-bridge`. |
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
| `LIBREQOS_DPDK_QUEUE_MODE` | `shape` | Bridge queue mode (`shape` or `observe`), rendered by `lqos_setup` from `lqos.conf [queues] queue_mode`. Authoritative over the deprecated typed `bridge.conf.queue_mode`; requires restarting `libreqos-bridge`. |
| `LIBREQOS_DPDK_MTU` | `1500` | IP-layer MTU for the dataplane ports (valid `576..=9000`), rendered by `lqos_setup` from `lqos.conf [bridge] mtu`. Requires restarting `libreqos-bridge`. |
| `LIBREQOS_DPDK_DYNAMIC_CAKE` | `0` (off) | Set to `1` on an all-CAKE tree to allocate CakeCore only to active circuits (idle circuits use FIFO). |
| `LIBREQOS_DPDK_ACM_V2` | `0` (off) | Optional boot-time Virtual Lanes default (`1` enables all circuits at boot before `lqosd` pushes live `[tuning] virtual_lanes_enabled` state). Normally controlled live in the WebUI; see [Virtual Lanes](virtual-lanes.md). |
| `LIBREQOS_DPDK_ACM_V2_MAX_LANES_PER_WORKER` | `256` | Maximum simultaneously active Virtual Lanes per DPDK worker thread. |
| `LIBREQOS_DPDK_PLACEMENT_AUTOBALANCE` | `0` (off) | Set to `1` only if one worker stays heavily skewed for long periods; moves briefly pause workers. |
| `LIBREQOS_DPDK_TUNNEL_CLASSIFICATION` | `0` (off) | Set to `1` to enable `vxlan+ip` classification from `libreqos_network.json`. |
| `LIBREQOS_DPDK_LEAF_QDISC` | `codel` | Fallback uniform leaf qdisc used when a tree has mixed circuit SQM types. |
| `LQOS_DPDK_WIRE_BDFS` | Generated (`50-ports.conf`) | Multi-wire PCI BDF pairs (`wan0/lan0,wan1/lan1,...`) written by `lqos_setup` for multi-wire bind, restore, EAL attach, and status reporting. Do not hand-edit. |

## Applying Changes and Verifying

Changes to `bridge.conf` or `bridge.env` take effect on a bridge restart
(drain traffic to your bypass path first if possible). Changes to
`[queues] workers`, `[queues] queue_mode` and `[bridge] mtu` in `lqos.conf` are
applied by the same restart: the `libreqos-ports-plan.service` oneshot
re-renders the one managed `50-ports.conf` block (workers/RX/TX, queue mode,
MTU) before systemd loads the bridge environment. No separate `lqos_setup` run
is needed. The WebUI's queue-mode toggle is status-only: it saves to `lqos.conf`
and shows configured vs running, but never applies the boot-resolved mode.
A later `bridge.env.d/60-*.conf` still wins over the generated plan:

```bash
sudo systemctl restart libreqos-bridge
systemctl is-active libreqos-bridge
journalctl -u libreqos-bridge -n 50 --no-pager | grep -E "FATAL|ACTIVE|Placement"
lqosd --print-seam-state
```

---

*Verified at `origin/develop` `90f5d45ac`.*
