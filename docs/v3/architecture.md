# LibreQoS v3 Architecture

**Version: LibreQoS v3.** How the v3 dataplane, control plane, and scheduler fit
together.

LibreQoS v3 replaces the v2.0 Linux kernel (`tc` HTB/CAKE + eBPF/XDP) stack
with a clean split between a **userspace DPDK dataplane** (`bridge_rs`) and a
**control plane** (`lqosd` + `libreqos-scheduler`).

```{mermaid}
flowchart LR
    subgraph ControlPlane["Control Plane (lqosd + libreqos-scheduler)"]
        CRM["CRM / NMS / RADIUS\nor local topology files"] --> SCHED["libreqos-scheduler"]
        SCHED --> COMP["lqosd built-in compiler"]
        COMP --> UI["WebUI (:9123) &\nLocal API (/api/v3)"]
        COMP --> INS["LibreQoS Insight /\nNetFlow v5 & v9"]
    end

    subgraph Dataplane["DPDK Dataplane (bridge_rs)"]
        WAN["Internet-facing NIC\n(DPDK port)"] <--> WK["DPDK Workers\n(HTB/DRR + CakeCore)"]
        WK <--> LAN["Subscriber-facing NIC\n(DPDK port)"]
        LKG[("Last-Known-Good\nbridge_lkg.json")] -. "boot / restart" .-> WK
    end

    COMP -- "Control channel\n(shaping transactions)" --> WK
    WK -- "Analytics socket\n(per-direction RTT, rates, drops)" --> COMP
```

## Core Components

| Component | Package | Role |
|---|---|---|
| `bridge_rs` (`libreqos-bridge`) | `libreqos-dataplane` | Userspace DPDK Layer-2 bridge, packet classifier, hierarchical HTB/DRR scheduler, and CakeCore AQM. |
| `lqosd` (`libreqos-lqosd`) | `libreqos` | Control plane, topology compiler, Node Manager WebUI (`:9123`), local API (`/api/v3`), RADIUS accounting listener, StormGuard, NetFlow v5/v9 exporter, and Insight uplink. |
| `libreqos-scheduler` | `libreqos` | Runs CRM/NMS integration jobs (including UISP) on schedule and hands normalized topology imports to `lqosd`. |
| `lqos_setup` | `libreqos` | Interactive TUI and CLI helper for NIC binding, port planning, hugepages, and initial config. |
| `libreqos-power` | `libreqos` | Applies the configured CPU frequency/power profile at boot. |

## Dataplane-Control Plane Separation

A key design goal of v3 is that **traffic forwarding and shaping do not depend
on the control plane being alive**:

- **Control-plane outage survival:** If `libreqos-lqosd` stops, crashes, or
  restarts, `libreqos-bridge` keeps forwarding and shaping with the last
  applied configuration.
- **Last-Known-Good (LKG) boot:** Every accepted shaping transaction is
  persisted to `/var/lib/libreqos-bridge/bridge_lkg.json`. After a reboot or
  bridge restart, `libreqos-bridge` comes up shaping immediately from LKG
  without waiting for `lqosd` or CRM integrations to sync.
- **Version matching:** `libreqos`, `libreqos-preflight`, and
  `libreqos-dataplane` must always be installed at the exact same version so
  the control and analytics channels stay compatible.

## Hierarchical Shaping and CakeCore

- **Native deep trees (no virtual nodes):** Unlike v2.0, `bridge_rs` executes
  deep site → tower → AP → circuit hierarchies natively across DPDK workers.
  Nodes marked `virtual` in v2 `network.json` are shaped as real sites in v3.
- **Hierarchical DRR / HTB:** Enforces commit (guaranteed) and ceil (maximum)
  rates at every level of the tree while preserving fair borrowing across
  siblings.
- **CakeCore AQM:** Each shaped subscriber circuit runs LibreQoS's userspace
  CAKE implementation (default `cake diffserv4`) for low-latency flow
  isolation and active queue management. See
  [Queue modes, SQM, and CakeCore](queue-modes-and-sqm.md) for static vs
  dynamic CAKE and `observe` mode.
- **Worker placement:** When a shaping plan is published, the bridge places
  sites and APs across its DPDK worker cores. By default, live CPU
  autobalancing is **off** (see [Operating LibreQoS v3](operate.md)).

## Telemetry and Observability

- **Per-direction measurement:** The bridge measures live TCP RTT,
  retransmits, throughput, and drops in both download and upload directions
  and streams snapshots over the analytics socket to `lqosd`.
- **Rolling 15-minute heatmaps:** Node Manager displays exact per-minute
  values over a rolling 15-minute window rather than medians.
- **Unmapped (Unknown IP) visibility:** Traffic that does not match any
  configured circuit is forwarded unshaped (best-effort) and surfaced in the
  Unknown IP view so operators can spot missing CRM/IP mappings.

---

*Verified at `origin/develop` `90f5d45ac`.*
