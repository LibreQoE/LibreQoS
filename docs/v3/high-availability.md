# High Availability and Bypass Paths

**Version: LibreQoS v3.** How to design a resilient network bypass or
active/backup failover path around a LibreQoS v3 box, and how v3 behaves
during service restarts and planned maintenance.

```{important}
**No hardware or optical bypass:** LibreQoS v3 does **not** support external
optical bypass switches or hardware bypass NICs. For resilience against box
failure, power loss, or maintenance reboots, build a **network-level bypass
path around the LibreQoS host** using OSPF, BGP, or STP.
```

## What Survives Locally vs. What Needs a Network Bypass

| Event | What LibreQoS v3 does locally | Network bypass needed? |
|---|---|---|
| `libreqos-lqosd` restarts or stops | `libreqos-bridge` keeps forwarding and shaping with the last applied plan. | No |
| `libreqos-bridge` crashes | `systemd` restarts the bridge and it resumes shaping from `bridge_lkg.json` (brief drop during restart). | Optional (limits impact to failover time) |
| Kernel upgrade, reboot, power supply or server failure | Dataplane links go down while the host is offline. | **Yes** — OSPF/BGP/STP shifts traffic around the box |
| Planned `queue_mode` switch or DPDK NIC change | Supervised bridge restart / port rebind interrupts dataplane traffic. | **Yes** — drain traffic to bypass/backup path first |

## Recommended Architecture: Active / Backup Network Bypass

Place LibreQoS v3 on the **preferred (lower-cost) path** between your routers
or switches, and maintain a **parallel standby path** — either a direct
unshaped bypass link or a second LibreQoS v3 standby box — controlled by
dynamic routing (OSPF or BGP) or Layer-2 Spanning Tree (STP/RSTP).

```{mermaid}
flowchart LR
    R1["Core / Border Router"]
    R2["Distribution Router / Switch"]
    LQOS["Primary LibreQoS v3\n(Preferred: OSPF cost 1)"]
    BK["Standby Path\n(Direct Bypass or Backup LibreQoS v3\nOSPF cost 100)"]

    R1 --- LQOS --- R2
    R1 -. "Failover / Maintenance" .- BK -. "Failover / Maintenance" .- R2
```

### Option A: OSPF Active / Backup (Recommended for Routed Cores)

Run OSPF (ideally with **BFD** for sub-second failure detection) across both
paths between the core router and distribution router:

- **Primary path (through LibreQoS v3):** `ip ospf cost 1` (preferred).
- **Backup path (direct bypass or second LibreQoS v3):** `ip ospf cost 100`.

Behavior:
1. **Normal operation:** All subscriber traffic traverses the primary LibreQoS
   v3 host.
2. **Failure:** If the LibreQoS v3 box loses power, reboots, or stops
   forwarding, BFD/OSPF drops the adjacency and reconverges traffic onto the
   cost-100 backup path automatically.
3. **Recovery:** Once the primary LibreQoS v3 host is back up and verified
   shaping, OSPF restores the cost-1 path (or you can manually lower the cost
   back after validation).

### Option B: BGP Active / Backup

If your border-to-distribution links use eBGP or iBGP instead of OSPF, enforce
the same deterministic primary/backup preference using **Local Preference**
(outbound) and **AS-path prepending / MED** (inbound), paired with BFD for
fast failover.

### Option C: Layer-2 Bypass with RSTP / MSTP

In purely Layer-2 deployments where routers sit further out, you can place a
direct bypass link between the upstream and downstream switches with a higher
STP port cost so RSTP blocks the bypass link during normal operation and
unblocks it if the LibreQoS transit path fails.

- Always test STP convergence time and verify that the DPDK bridge forwards
  your switch's BPDU/keepalive scheme as expected in a lab window before
  relying on L2 failover in production.
- Where possible, prefer **routed OSPF/BGP + BFD** over STP for faster,
  more deterministic failover and easier maintenance draining.

## Planned Maintenance Runbook

Use this procedure for OS kernel updates, major upgrades, or NIC changes:

1. **Verify the backup/bypass path** is up, routable, and has enough capacity
   for current traffic.
2. **Drain traffic off LibreQoS v3** by raising the primary path's OSPF cost
   (e.g., `1 → 500`) or shifting BGP preference, and confirm traffic has moved
   to the backup path.
3. **Perform maintenance** (package upgrade, reboot, `lqos_setup`, etc.).
4. **Validate LibreQoS v3 before returning traffic:**
   ```bash
   systemctl is-active libreqos-lqosd libreqos-scheduler libreqos-bridge
   lqosd --print-seam-state
   ```
5. **Restore route preference** (`cost 1`) and verify live throughput, RTT,
   and shaping in Node Manager.

## Management-Path Survival

Always place the LibreQoS management interface on an **out-of-band or
separately routed management VLAN** that does not depend on traffic crossing
the LibreQoS DPDK bridge. If management traffic traverses the bridge, a
bridge stop will sever your SSH/WebUI access and require physical or IPMI/iLO
console recovery.

## HA Readiness Checklist

- [ ] Network bypass or standby path (OSPF/BGP/STP) is configured and documented.
- [ ] BFD (for OSPF/BGP) is tuned and tested during a maintenance window.
- [ ] Backup path capacity has been validated for peak-hour traffic.
- [ ] Management access (SSH/WebUI/IPMI) survives a full dataplane outage.
- [ ] Failover and failback are drilled periodically (e.g., quarterly).

---

*Verified at `origin/develop` `90f5d45ac`.*
