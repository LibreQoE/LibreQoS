# Operating LibreQoS v3

**Version: LibreQoS v3.** How to check, change and support a running v3
host.

## The services

| Unit | Role | Starts |
|---|---|---|
| `libreqos-hugepages-numa` | reserves 2 MiB hugepages on the dataplane NIC's NUMA node (and zeroes others), scaling from 6 GiB up with circuit count | at boot |
| `libreqos-setup` | one-shot hugepage/NIC check | first |
| `libreqos-lqosd` | control plane, local API, WebUI | after setup |
| `libreqos-bridge` | DPDK dataplane (shaping) | after lqosd |
| `libreqos-scheduler` | integrations (including UISP) | after lqosd |
| `libreqos-power` | applies the configured CPU power profile | at boot |

The `libreqos` package provides all of these except `libreqos-bridge`, which
comes from `libreqos-dataplane`. The node API at `/api/v3` is part of `lqosd`.

```bash
systemctl status libreqos-hugepages-numa libreqos-setup libreqos-lqosd libreqos-bridge libreqos-scheduler libreqos-power
```

Stopping `lqosd` does not stop shaping: the bridge keeps the last applied
configuration. If the bridge crashes, systemd restarts it and it comes back
shaping from its last-known-good file.

## Bridge connection health

```bash
lqosd --print-seam-state
```

A healthy result shows the bridge attached and the control and analytics
channels live. The same data is in `/run/libreqos/seam_state.json`.

In **transparent multi-wire** deployments (`[[bridge.wires]]`), the WebUI
**Dataplane ports** panel displays each wire port's wire/side role, link
carrier state, and `wire_down_drops` counter, and the bridge health / API
payload also exposes `wire_index` and `partner_port_id`. Non-zero
`wire_down_drops` deltas are also logged in `journalctl -u libreqos-bridge`
whenever one side of a wire loses link while traffic arrives on its partner.

## Files you may edit

- **`/etc/libreqos/lqos.conf`**: the main config (integrations, queues,
  `[dataplane]` rates, `[flows] do_not_track_subnets`, license).
- **`/etc/libreqos/bridge.env`**: the bridge's environment. Edit this file,
  never the systemd unit.
- **`/etc/libreqos/bridge.conf`**: typed JSON bridge config. An unknown key
  stops the bridge from starting.

Do not edit the generated `50-*.conf` files under `/etc/libreqos/bridge.env.d/`
(such as `50-ports.conf`). It is re-rendered at every bridge start from the
current `lqos.conf` and persisted NIC facts. You may place custom operator
drop-ins under `/etc/libreqos/bridge.env.d/60-*.conf`; those still win over the
generated plan.

Changing `[queues] workers`, `[queues] queue_mode` or `[bridge] mtu` in
`lqos.conf` now takes effect on the next
`sudo systemctl restart libreqos-bridge` (the ports-plan oneshot renders the
managed `50-ports.conf` before the bridge environment is loaded). No port
re-bind or separate `lqos_setup` run is required.

Switching the bridge between `shape` and `observe` mode is controlled by
`lqos.conf [queues] queue_mode`, which the ports-plan oneshot renders as
`LIBREQOS_DPDK_QUEUE_MODE` in the managed `50-ports.conf`, and requires a manual
`sudo systemctl restart libreqos-bridge` (the mode is latched at bridge launch,
and the control-plane reload path never restarts the bridge). The WebUI toggle
only saves the configured value and shows configured vs running; it does not
apply it. The typed `bridge.conf.queue_mode` is deprecated — a stale value is
warned and overridden. Plan for a brief dataplane interruption when switching
modes, and
remember that `observe` mode is single-FIFO pass-through with no shaping or
AQM protection. See [Queue modes, SQM, and CakeCore](queue-modes-and-sqm.md).

## CPU autobalancing

The bridge spreads sites and APs across its workers when the configuration is
published, and that placement keeps most hosts evenly loaded. Automatic
rebalancing while running ("autobalancing") is **off by default**.

Turn it on only if one worker stays well above the others for long periods.
Check this in the WebUI's CPU & Workers view. Add this line to
`/etc/libreqos/bridge.env` and restart `libreqos-bridge`:

```bash
LIBREQOS_DPDK_PLACEMENT_AUTOBALANCE=1
```

Each rebalancing move briefly pauses the workers, so do not turn it on to fix
a host whose workers are all busy; that host needs more CPU. To turn it off
again, remove the line (or set it to `0`) and restart the bridge.

## WebUI and API

`lqosd` serves the dashboard on port 9123 and the local API. The dashboard frame
can be shown in English, Spanish, or Brazilian Portuguese; see
[Web UI language](node-manager-i18n.md).
If the dashboard is blank while traffic flows, see
[Troubleshooting](troubleshooting.md).

## Support bundle

```bash
sudo libreqos-support-bundle [outdir]
```

This collects service and journal state, the bridge log and stats, the LKG
metadata, the configs, hugepages, links, `lspci` and `dpdk-devbind` output. It
is read-only and restarts nothing.

## Updating

Always install `libreqos`, `libreqos-preflight` and `libreqos-dataplane` at the
same version, through apt; see the
{ref}`upgrade <v3-beta-upgrade>`. Mixing a new control
plane with an older dataplane can stop shaping.
