# Queue Modes, SQM, and CakeCore

**Version: LibreQoS v3.** Canonical reference for `shape` vs `observe` mode,
CakeCore leaf queues, per-circuit SQM overrides, and Dynamic CAKE.

## 1. Queue Mode: `shape` vs. `observe`

### What it does
The bridge queue mode controls whether the DPDK bridge (`bridge_rs`) enforces
your shaping hierarchy and AQM (`shape`) or acts as a monitoring-only
pass-through (`observe`).

| Mode | Hierarchical HTB/DRR | CakeCore AQM / Latency Protection | Per-Circuit Telemetry |
|---|---|---|---|
| **`shape` (default)** | **Active** | **Active** | Active |
| **`observe`** | **Off** (single-FIFO pass-through) | **Off** | Active |

### Default
`shape`.

### Configuration
**`lqos.conf [queues] queue_mode` is the canonical operator surface.** The
`libreqos-ports-plan.service` oneshot renders it into the managed
`/etc/libreqos/bridge.env.d/50-ports.conf` as `LIBREQOS_DPDK_QUEUE_MODE` before
the bridge's environment is loaded:

```toml
[queues]
queue_mode = "observe"
```

The **typed `bridge.conf.queue_mode` key is DEPRECATED**: it is still read as a
warned fallback only when no environment value exists, and the rendered
environment value wins. Remove it from existing `bridge.conf` files.

An advanced operator may override the rendered value from a later
`/etc/libreqos/bridge.env.d/60-*.conf` drop-in (a later `EnvironmentFile` wins):

```bash
LIBREQOS_DPDK_QUEUE_MODE=observe
```

Then restart the bridge to apply the change:

```bash
sudo systemctl restart libreqos-bridge
```

```{warning}
The **Queue Mode** toggle in the WebUI is status-only: it saves
`[queues] queue_mode` to `lqos.conf` and shows configured vs running, but the
control-plane reload path **never restarts `libreqos-bridge`** and cannot apply
the boot-resolved mode. To actually switch the running bridge between `shape`
and `observe`, restart `libreqos-bridge` after saving (the ports-plan oneshot
re-renders the managed block first).
```

### Safe Rollout Advice & Caveats
- **Time-box `observe` mode:** Use `observe` only briefly during initial
  deployment to verify that links pass traffic and subscriber IPs map to the
  expected circuits. While in `observe` mode, subscribers receive **no rate
  enforcement and no bufferbloat/AQM protection**.
- **Manual restart required:** The queue mode is latched when
  `libreqos-bridge` launches, not hot-toggled inside the dataplane. Switching
  between `shape` and `observe` requires restarting `libreqos-bridge` and
  causes a brief dataplane interruption. Plan mode switches during a
  maintenance window or after draining traffic onto your bypass path.
- **Topology/import changes also need a bridge restart in `observe`:** the
  control-plane publisher does not emit classifier changes to a bridge running
  `observe` (the bridge is boot-frozen by design). After an integration import
  or topology change, restart `libreqos-bridge` to load the current classifier.
  When the bridge detects that the current transaction is newer than its
  applied generation, it raises the urgent
  **`CLASSIFIER_STALE_RESTART_REQUIRED`**; restart the bridge to clear it.

### Verify
```bash
lqosd --print-seam-state
journalctl -u libreqos-bridge -n 30 --no-pager
```

---

## 2. Configured SQM and CakeCore

### What it does
In `shape` mode, LibreQoS v3 shapes every circuit through its hierarchical
HTB/DRR tree and attaches a userspace leaf queue (**CakeCore**) for per-flow
fairness and active queue management.

### Default
`[queues] default_sqm = "cake diffserv4"` — 4 DiffServ priority tins
(Bulk, Best Effort, Video, Voice) with per-flow fairness.

### How Each Circuit's Leaf Queue Is Chosen

1. **Circuit override or global default:** Each circuit uses its `sqm_override`
   (the `sqm` column in `ShapedDevices.csv`, accepting `cake`, `fq_codel`,
   `none`, or directional pairs such as `cake/none`), falling back to
   `[queues] default_sqm` in `/etc/libreqos/lqos.conf` (where `cake diffserv4`
   is set).
2. **CAKE values (`cake…`):** Any `cake` value (such as `cake diffserv4`)
   selects a CakeCore leaf.
3. **`fq_codel` handling:** `fq_codel` has no v3 dataplane implementation.
   - A per-circuit `sqm_override` of `fq_codel` is automatically rewritten to
     `cake` before compile (`shaped_device.rs`).
   - A v2 `[queues] default_sqm = "fq_codel"` is migrated to `cake` with a
     config backup.
4. **Non-CAKE values (`none` or other):** Resolve to a FIFO leaf.
5. **Mixed or empty trees:** Per-circuit mixed queue kinds are not yet
   supported. If circuits in a tree resolve to different queue kinds (for
   example, some `cake` and some `none`), the bridge applies one uniform leaf
   qdisc across all circuits — controlled by `LIBREQOS_DPDK_LEAF_QDISC`
   (default `codel`) — and logs a warning.

---

## 3. Static CAKE vs. Dynamic CAKE

### What it does
- **Static CAKE (default):** When every circuit resolves to CAKE, every leaf
  holds an active CakeCore instance at all times.
- **Dynamic CAKE (opt-in):** Idle circuits hold a lightweight FIFO leaf and
  automatically promote to CakeCore when they carry traffic. Capacity then
  scales with the number of **simultaneously active** circuits rather than
  total provisioned subscribers.

### Default
**Off** (`LIBREQOS_DPDK_DYNAMIC_CAKE=0`).

### Configuration (Opt-In)
Add to `/etc/libreqos/bridge.env` (or a drop-in under
`/etc/libreqos/bridge.env.d/`) and restart `libreqos-bridge`:

```bash
LIBREQOS_DPDK_DYNAMIC_CAKE=1
```

### Caveats
- Dynamic CAKE applies **only** to an all-CAKE tree booted from a transaction.
  On a mixed tree or non-transaction boot, the bridge keeps static CAKE and
  logs a warning.
- See [Known limitations](known-limitations.md) for current leaf-queue limits.

### Verify
```bash
journalctl -u libreqos-bridge -n 50 --no-pager | grep -iE "cake|qdisc|queue_mode"
```
Confirm active shaping and low loaded TCP RTT in Node Manager's live circuit
and heatmap views.

---

*Verified at `origin/develop` `90f5d45ac`.*
