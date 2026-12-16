# Virtual Lanes

**Version: LibreQoS v3.** Automatic, selective isolation for subscriber-local
access bottlenecks (such as saturated in-home 2.4 GHz Wi-Fi or degraded mesh
links) without slowing fast wired Ethernet, 5 GHz Wi-Fi, or neighboring
circuits.

## The Problem Virtual Lanes Solves

A subscriber has a 500 Mbps fiber or high-speed wireless plan. Wired Ethernet
and 5 GHz Wi-Fi devices run cleanly at plan speed, while one or more devices on
a saturated 2.4 GHz Wi-Fi radio (~35–40 Mbps real radio capacity) fill the home
router's unmanaged FIFO buffer to 150–300+ ms.

Standard plan-level shaping cannot prevent that delay on its own:

- Because 40 Mbps is far below the 500 Mbps plan, the ISP shaper's circuit queue
  stays empty while packets pile up inside the customer's router.
- Throttling the entire subscriber circuit down to 40 Mbps would punish healthy
  wired Ethernet and 5 GHz devices in the same home.

**Virtual Lanes** moves only the congested flows' queue out of the home router's
bloated FIFO and into a lightweight, on-demand low-latency queue inside
LibreQoS—while leaving healthy flows on the full plan lane.

![LibreQoS Virtual Lanes isolating a single congested flow into a 49.5 Mbps Virtual Lane while nine healthy flows remain on the full 200 Mbps Plan Lane](images/virtual-lanes-split.png)

## How It Works

1. **Multi-protocol subscriber-leg RTT measurement (no DPI, no TCP proxy):**
   The DPDK dataplane timestamps packets at wire egress (`observe_tx`) so local
   shaper sojourn never contaminates the measurement. For both **Download** and
   **Upload** directions, it evaluates strictly the subscriber-leg RTT
   (`Bridge -> Subscriber -> Bridge`, never remote WAN-leg RTT) across:
   - **TCP** (Cubic ECT and Not-ECT, BBR) using TCP Timestamps (`TSval`/`TSecr`)
     with a Seq/ACK backup on Download and pure-ACK `TSval` wire-stamping (with
     RFC 7323 burst-overwrite and app-idle guards) on Upload.
   - **QUIC v1** using RFC 9000 Spin-Bit transitions (with holdoff, phase-slip
     recovery, and grease detection) and handshake RTT, plus wire-verified QUIC
     co-membership.
   Payloads are never inspected and sender ECN compliance is not required.

2. **Shared-bottleneck detection and AP/OLT veto:**
   Flows showing correlated standing excess delay (RFC 8382-style SBD
   correlation plus cold-start detection) are grouped into a candidate lane.
   Before engaging, LibreQoS checks neighboring circuits under the same parent
   and grandparent AP/OLT nodes. If sibling circuits show correlated upstream
   congestion, **local virtual lanes are vetoed** so shared access or backhaul
   congestion is handled by the shaping hierarchy rather than per-home lanes.

3. **On-demand Virtual Lane shaper:**
   Only when sustained local bottleneck inflation is confirmed does the circuit
   allocate a compact virtual-lane queue (zero heap memory on healthy/idle
   circuits). Inside the lane:
   - Fair queueing separates competing flows and preserves sparse-flow priority
     for interactive traffic.
   - RTT-scaled **COBALT** AQM (CoDel + BLUE) plus a sojourn ceiling guard marks
     ECN-capable traffic and drops non-ECN TCP, BBR, and QUIC/UDP packets before
     a deep queue can form downstream.
   - A 100 ms closed-loop rate controller (`Drain`, `Hold`, `Probe`, `BlindHold`)
     paces the virtual lane slightly below the local radio's live capacity and
     includes an empty-queue floor guard to prevent rate spirals during roaming
     or radio changes.
   - Healthy flows bypass the virtual lane and continue through the main
     CakeCore **Plan Lane** at full plan speed without waiting on the paced
     lane.

4. **Automatic dissolution:**
   When the congested flows finish, go idle, or return to near-plan capacity,
   the virtual lane drains cleanly without packet reordering and releases its
   memory.

![LibreQoS Virtual Lanes isolating 18 congested download flows while the main Plan Lane remains free of marks and drops](images/virtual-lanes-multi-flow.png)

## Enabling and Controlling Virtual Lanes

Virtual Lanes is available in LibreQoS v3 and takes effect **live with zero
traffic pause**.

### Default Mode: Per-Subscriber Opt-In

By default (`[tuning] virtual_lanes_enabled = false`), Virtual Lanes starts in
**per-circuit opt-in mode**:

1. Open any subscriber's **Circuit** page in Node Manager.
2. Toggle **Virtual Lanes** ON in the circuit header card.
3. The override is saved in `lqos_overrides.json` and pushed live to the bridge.

### Fleet-Wide Mode (with Per-Circuit Exclusions)

To protect all subscribers automatically while retaining per-circuit kill
switches:

- **In the WebUI:** go to **Configuration → Tuning**, enable **Enable Virtual
  Lanes for All Subscribers (Live)**, and click **Save**.
- **In `/etc/libreqos/lqos.conf`:**

```toml
[tuning]
virtual_lanes_enabled = true
```

When fleet-wide mode is enabled, toggling **Virtual Lanes** OFF on an individual
Circuit page excludes that subscriber immediately.

### Optional Bridge Environment Knobs

For operators who manage runtime defaults through `/etc/libreqos/bridge.env` or
a drop-in under `/etc/libreqos/bridge.env.d/`:

| Variable | Default | Purpose |
|---|---|---|
| `LIBREQOS_DPDK_ACM_V2` | `0` | Optional boot-time enablement (`1`) before `lqosd` pushes live `[tuning] virtual_lanes_enabled` state. |
| `LIBREQOS_DPDK_ACM_V2_UPLOAD` | `1` | Upload Virtual Lanes enablement whenever Virtual Lanes is active (set `0` as a kill-switch to restrict Virtual Lanes to Download only). |
| `LIBREQOS_DPDK_ACM_V2_MAX_LANES_PER_WORKER` | `256` | Hard cap on simultaneously active virtual lanes per DPDK worker thread. |

```{note}
In normal operation you do not need to edit `bridge.env` or restart
`libreqos-bridge`. Both the global switch under **Configuration → Tuning** and
per-circuit toggles on each **Circuit** page sync live with zero traffic pause.
```

## Operator Visibility in the WebUI

Virtual Lanes exposes its full state across Node Manager—nothing runs as an
uninspectable black box:

- **Circuit page:** Header pill showing live lane rate and controller state
  (`Drain`, `Hold`, `Probe`, `BlindHold`), plus the **Virtual Lanes** view under
  Queue Stats showing the Plan Lane vs. Virtual Lane split, flow/ASN lane
  membership, Base RTT and ΔRTT, and COBALT marks/drops.
- **Dashboard (`Active Virtual Lanes` dashlet):** Live table of every active
  virtual lane across the node—circuit, parent AP/site, controller state, lane
  vs. plan rate, achieved throughput, Base/ΔRTT, flow count, and marks/drops—plus
  a banner whenever shared AP/OLT vetoes are active.
- **Network Tree:** Badges indicating the count of active virtual lanes under a
  node and icons flagging shared AP/OLT congestion vetoes.

## Lab Verification Summary

In controlled lab testing on a 500 Mbps subscriber plan with a saturated
~40 Mbps 2.4 GHz Wi-Fi bottleneck running alongside wired Ethernet, 5 GHz Wi-Fi,
and neighboring circuits (median of 3 × 30 s runs, steady-state `t >= 7 s`):

| Scenario | Congested Link Median RTT (OFF → ON) | Congested Link p99 RTT (OFF → ON) | Wired / 5 GHz / Sibling Throughput |
|---|---|---|---|
| TCP Cubic (Not-ECT) + wired sibling | `257.0 ms → 24.4 ms` (**−90.5%**) | `300.0 ms → 35.7 ms` (**−88.1%**) | **100.1%** (unchanged) |
| TCP BBR (6 streams) + wired sibling | `44.1 ms → 11.4 ms` (**−74.1%**) | `54.1 ms → 43.5 ms` | **100.2%** (unchanged) |
| 2.4 GHz + 5 GHz equal-rate split | `428.0 ms → 20.2 ms` (**−95.3%**) | `487.0 ms → 36.5 ms` (**−92.5%**) | **100.0%** (4.1 ms 5 GHz RTT) |
| QUIC v1 (Spin Bit) + wired sibling | `246.0 ms → 22.8 ms` (**−90.7%**) | `295.0 ms → 31.7 ms` (**−89.3%**) | **100.2%** (unchanged) |
| Two-circuit sibling neutrality | `258.0 ms → 25.5 ms` (**−90.1%**) | `300.0 ms → 32.6 ms` (**−89.1%**) | **1.000×** sibling (`466.4 Mbps`) |
| Shared AP congestion (2 circuits) | Vetoed (`ACM-SHARED`) | — | **0** false lanes |
| Controls (unloaded, 80 ms base RTT, power-save) | No trigger | — | **0** false lanes |

## Scope and Design Boundaries

- **Bidirectional (Download & Upload) with strict WAN-RTT isolation:** Virtual
  Lanes evaluates subscriber-leg RTT (`Bridge -> Subscriber -> Bridge`) in both
  directions so remote WAN-side delay never triggers local shaping. On Upload,
  LibreQoS sits downstream of the subscriber's Wi-Fi/router TX queue and uses
  upload-tuned cooldowns and COBALT parameters to guide TCP/QUIC congestion
  control without false Floor-Oracle re-anchoring. Upload telemetry requires
  RFC 7323 TCP Timestamps (default-on on Linux, macOS, iOS, Android) or
  non-greased QUIC Spin Bit / IPv6 host correlation; non-timestamp TCP upload
  clients behind IPv4 NAT (such as default Windows TCP uploads) remain on the
  Plan Lane to preserve IPv4 NAT safety.
- **IPv4 NAT safety:** On IPv4 NAT circuits, lane membership is strictly
  per-flow (never grouped by shared NAT IP) so one congested device behind NAT
  cannot pull unrelated wired flows into the virtual lane. On IPv6, confirmed
  congested `/128` hosts with zero healthy flows can enroll new flows on packet
  1.
- **Complements, never replaces, hierarchical shaping:** Shared AP, OLT/PON,
  site, and backhaul congestion belongs in your shaping hierarchy (and
  StormGuard for variable WAN/backhaul links). Virtual Lanes specifically
  handles bottlenecks downstream of LibreQoS inside the subscriber's access or
  home network.
