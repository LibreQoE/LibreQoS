# Glossary

**Version: LibreQoS v3.** Canonical definitions for the terms used across
LibreQoS v3 documentation, configuration, and the Node Manager UI.

## Network and Topology Terms

- **Circuit:** A subscriber service unit (typically one customer premises or
  account) with download/upload commit (`min`) and ceiling (`max`) rates, a
  parent node in the hierarchy, and one or more IPv4/IPv6 addresses, CIDRs, or
  VXLAN `(VNI, prefix)` match rules.
- **Device:** An endpoint entry inside a circuit (for example, a CPE router or
  static IP block) listed in `ShapedDevices.csv` or imported from a CRM.
- **Site / AP (Parent Node):** A node in `network.json` or
  `libreqos_network.json` that aggregates child sites, access points, or
  circuits under a shared capacity limit (for example, a tower, sector AP,
  backhaul, or distribution switch). Unlike v2.0, v3 shapes deep trees
  natively — there are no "virtual" nodes.
- **Anchor Node:** A fallback parent node used by RADIUS dynamic circuits when
  a session's preferred parent is not present.
- **On-a-Stick (Single-Interface Trunk):** A deployment where a single DPDK
  NIC carries both the Internet-facing and subscriber-facing VLANs over a
  trunk to a switch or router, rather than using two separate physical NICs.
- **Unknown IP / Unmapped Traffic:** Traffic traversing the bridge whose
  source/destination IP does not match any shaped circuit (and is not excluded
  by `do_not_track_subnets`). Unmapped traffic is forwarded unshaped and
  tracked on a best-effort basis for 300 seconds after it was last seen.

## Shaping and Dataplane Terms

- **DPDK (Data Plane Development Kit):** The userspace packet-processing
  framework used by `bridge_rs` to bypass the Linux kernel network stack for
  high-throughput, low-latency shaping.
- **Worker (DPDK Worker Core):** A dedicated CPU core running a `bridge_rs`
  packet-processing loop. Setup reserves 2 cores for the OS/control plane and
  sizes workers from available cores, NIC hardware queues, and link rate.
- **Queue Mode (`shape` vs `observe`):** Resolved by `bridge_rs` from
  `LIBREQOS_DPDK_QUEUE_MODE`, rendered by `lqos_setup` from
  `lqos.conf [queues] queue_mode` (the typed `bridge.conf.queue_mode` is a
  deprecated, warned fallback; latched at bridge launch and requires restarting
  `libreqos-bridge`). `shape` runs full
  hierarchical HTB/DRR + CakeCore shaping; `observe` forwards packets through
  a single-FIFO pass-through with per-circuit counters and **no** shaping or
  AQM protection.
- **SQM (Smart Queue Management):** Active queue management plus fair
  queueing applied per subscriber circuit to prevent bufferbloat.
- **CakeCore:** LibreQoS v3's native userspace CAKE leaf qdisc implementation
  (default `cake diffserv4`, providing 4 DiffServ tins and per-flow fairness).
- **Dynamic CAKE:** An opt-in mode (`LIBREQOS_DPDK_DYNAMIC_CAKE=1` on all-CAKE
  trees) where idle circuits hold a lightweight FIFO leaf and switch to
  CakeCore automatically when active.
- **Commit / Ceil (Min / Max):** The guaranteed (`min`) rate and maximum
  (`max`) burst/borrow ceiling for a site, AP, or circuit, in Mbps.

## Operations and Control-Plane Terms

- **Last-Known-Good (LKG):** The persisted shaping transaction at
  `/var/lib/libreqos-bridge/bridge_lkg.json` that allows `libreqos-bridge` to
  resume shaping immediately on reboot or restart before `lqosd` reconnects.
- **Seam State:** The live health of the control and analytics channels
  between `lqosd` and `bridge_rs`, inspected via `lqosd --print-seam-state` or
  `/run/libreqos/seam_state.json`.
- **Preflight (`libreqos-v3-preflight`):** The host-readiness check that
  reports `PASS`, `WARN`, or `BLOCK` for OS version, NICs, hugepages, topology
  compilation, and license posture before installation or upgrade.
- **StormGuard:** The built-in adaptive capacity controller inside `lqosd`
  that adjusts site/AP rate limits dynamically when variable-capacity links
  (such as wireless backhauls) experience congestion.
- **TCP RTT (Round-Trip Time):** Passive latency measured from live TCP
  traffic traversing the bridge (separate download and upload directions),
  avoiding synthetic ICMP ping distortion.
- **TCP Retransmits:** The percentage of TCP packets retransmitted in a
  direction, used alongside RTT to distinguish congestion or RF/last-mile
  packet loss from clean links.
- **LibreQoS Insight:** The optional cloud/multi-node analytics platform that
  ingests long-term telemetry from one or more LibreQoS nodes.

---

*Verified at `origin/develop` `90f5d45ac`.*
