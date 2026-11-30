# Network Deployment

**Version: LibreQoS v3.** Where to place LibreQoS v3 in an ISP network, how to
wire it inline or on-a-stick, and what traffic encapsulations v3 handles.

## Where LibreQoS v3 Sits

Place LibreQoS v3 **inline at Layer 2** between your core/border router (or
CGNAT/BNG) and your subscriber distribution network — **at a point where
individual subscriber IP addresses are visible**.

```{mermaid}
flowchart LR
    ISP["Upstream Transit / Peering"] --> EDGE["Border Router / CGNAT"]
    EDGE -- "Pre-NAT subscriber IPs" --> LQOS["LibreQoS v3\n(Transparent L2 DPDK Bridge)"]
    LQOS --> DIST["Distribution Switch / Core"]
    DIST --> WISP["Towers / APs / OLTs"]
    WISP --> SUB["Subscribers"]
```

**Critical placement rule:** Put LibreQoS v3 **inside (on the subscriber side
of) CGNAT** whenever possible. If LibreQoS only sees post-NAT public pool IPs,
all subscribers sharing a NAT IP collapse into a single unmapped or shared
flow instead of individual subscriber circuits.

## Deployment Topologies

### 1. Inline Two-Port Bridge (Recommended)

Two dedicated DPDK dataplane NIC ports (`to_internet` and `to_network`) plus a
**third, separate management NIC** for SSH, WebUI (`:9123` / Caddy `:443`),
CRM polling, and Insight.

- The two dataplane NICs are bound directly to DPDK by `lqos_setup` and
  disappear from standard Linux `ip link` output.
- Neither dataplane NIC may carry a management IP address, Linux bridge, bond,
  VLAN subinterface, or macvlan.
- Keep management traffic completely out-of-band on the management NIC so a
  dataplane restart or misconfiguration never locks you out.

### 2. On-a-Stick (Single-Interface VLAN Trunk)

When only one high-speed DPDK NIC is available (or in a switch-fabric /
router-on-a-stick design), a single DPDK port carries **two separate VLANs**
(one for the Internet-facing leg, one for the subscriber-facing leg) over an
802.1Q trunk to your switch or router.

```{mermaid}
flowchart LR
    RTR["Core Router"] -- "VLAN 100 (Internet leg)" --> SW["L2 Switch"]
    SW -- "802.1Q Trunk\n(VLAN 100 + VLAN 200)" --> LQOS["LibreQoS v3\n(1 DPDK NIC, On-a-Stick)"]
    SW -- "VLAN 200 (Subscriber leg)" --> DIST["Distribution / Access"]
```

- Requires **one** supported DPDK NIC (plus a separate management NIC).
- Effective throughput on the single physical port is halved compared to a
  two-port bridge because every packet traverses the same physical wire twice
  (ingress on one VLAN, egress on the other).
- Configure on-a-stick mode and its two VLAN IDs during `sudo lqos_setup tui`.

### 3. Transparent Multi-Wire Bridge (LAG / LACP Pass-Through)

When your border router and distribution switch are connected by a multi-link
LAG (2 to 8 links, for example `2×10G`, `4×10G`, or `2×100G`), LibreQoS v3 can
sit inline as **1 to 8 transparent wires** (`[bridge] wires` in `lqos.conf`).

```{mermaid}
flowchart LR
    RTR["Border Router\n(LACP LAG)"] -- "Wire 0 (WAN)" --> LQOS["LibreQoS v3\n(Transparent Multi-Wire Bridge\n1 Shared Scheduler / Dir)"]
    RTR -- "Wire 1 (WAN)" --> LQOS
    LQOS -- "Wire 0 (LAN)" --> SW["Distribution Switch\n(LACP LAG)"]
    LQOS -- "Wire 1 (LAN)" --> SW
```

Each physical WAN port is paired 1:1 with its LAN partner: every frame arriving
on a wire leaves only on that wire's partner, exactly like a patch cable. Your
router and switch run LACP (802.3ad) end-to-end **through** LibreQoS — LibreQoS
does not terminate LACP or create Linux bonds, while a single shared scheduler
per direction shapes every subscriber circuit across all wires.

**Multi-wire operator rules:**

- **Symmetry:** Pass **every** active member of a LAG or ECMP group through
  LibreQoS. If you have direct router-to-router bypass links around LibreQoS,
  keep them as **standby / higher-metric** (higher OSPF cost, lower BGP
  local-pref, or standby LACP) so 100% of normal subscriber traffic flows
  through LibreQoS and bypass links activate only on failure or maintenance.
- **Fast failure detection (BFD / fast LACP):** Configure **BFD** (on routed
  OSPF/BGP wires) or **LACP rate fast** (1 second, on L2 LAGs) end-to-end
  across each wire rather than relying on physical carrier drop alone. If one
  side of a wire loses link, LibreQoS drops frames destined for the down partner
  (counted in `wire_down_drops`) and never misroutes them onto another wire.
- **Uniform MTU:** Every wire port on both sides must share the same MTU.
- **Single NUMA node (v1) & BIOS:** All `2×N` dataplane NIC ports must sit on
  the **same NUMA node** (`lqos_preflight`, `lqos_setup`, and `bridge_rs`
  refuse cross-NUMA multi-wire layouts in v1). On single-socket AMD EPYC /
  Intel Xeon servers, set BIOS **`NPS=1`** / **`Sub-NUMA Clustering = Disabled`**
  so all PCIe slots share NUMA node 0; on dual-socket servers, install the
  dataplane NICs in PCIe slots wired to the same CPU socket.
- **Worker & hardware-queue sizing:** Each worker polls all `N` wire ports per
  direction (1 burst per lap) and active workers are capped by the **minimum**
  per-port hardware RX queue count (`rx_queue_count`). Size `[queues] workers`
  and NIC queue counts for total aggregate multi-wire throughput.
- **Allmulticast & VM / lab bridge caveat:** On bare-metal DPDK NICs, multi-wire
  mode (`2..=8` wires) enables `allmulticast` automatically so LACP PDUs
  (`01:80:c2:00:00:02`) pass through; single-wire (legacy 2-port) mode keeps
  promiscuous-only RX filtering and relies on the NIC PMD delivering slow
  protocols under promiscuous mode. In virtual labs where virtio NICs sit behind
  Linux host bridges, ensure the hypervisor bridge forwards 802.3ad /
  group-address frames rather than absorbing them.

## Traffic Encapsulation and Protocol Behavior

| Protocol / Feature | v3 Behavior | Operational Notes |
|---|---|---|
| **IPv4 & IPv6 (dual-stack)** | **Supported** | Longest-prefix match (LPM) classifies both IPv4 and IPv6 prefixes into the same subscriber circuit. |
| **802.1Q VLANs** | **Supported** | Transparently bridged in two-port / multi-wire mode; used to separate legs in on-a-stick mode. |
| **PPPoE (with RADIUS)** | **Supported** | Place LibreQoS where subscriber IPs are visible (or see [RADIUS accounting and dynamic circuits](radius.md) for PPPoE BNG placement and MTU notes). |
| **VXLAN (UDP 4789) / Geneve (UDP 6081)** | **Supported (opt-in)** | Classifies by `(VNI, inner subscriber IP)` via `libreqos_network.json` (`vxlan+ip`) when `LIBREQOS_DPDK_TUNNEL_CLASSIFICATION=1`. See [Tunnel circuits](tunnel-circuits.md). |
| **CGNAT** | **Place pre-NAT** | LibreQoS must see the subscriber's pre-NAT address (for example `100.64.0.0/10`) to map traffic to individual circuits. |
| **802.1ad QinQ (double-tagged)** | **Pass-through by default; classifiable via `libreqos_network`** | The packet dissector parses VLAN/QinQ stacks and `libreqos_network` supports `vlan` match modes; otherwise double-tagged frames pass through transparently. |
| **MPLS** | **Pass-through by default; classifiable via `libreqos_network`** | The packet dissector parses MPLS labels and `libreqos_network` supports `mpls` match modes; for standard IP LPM shaping without MPLS match rules, place LibreQoS outside the MPLS label-switched core. |
| **Link Aggregation (LACP / LAG)** | **Transparent pass-through via Multi-Wire (`1..=8` wires); Linux bonds refused** | Do not create Linux `bond0` interfaces on DPDK ports. Configure `[bridge] wires` in `lqos.conf` so each LAG member traverses its own WAN↔LAN wire transparently while LACP runs end-to-end between your router and switch. |

## MTU and Physical Wiring Checklist

- **Consistent MTU:** Ensure the switch/router ports on both sides of
  LibreQoS match the MTU required by your access network (for example, 1500
  standard, or 1508–1600+ if carrying PPPoE or VXLAN overhead).
- **Disable conflicting L2 features on the bridge transit VLANs:** Do not bind
  Linux `bond0` interfaces to DPDK (use Transparent Multi-Wire above for LAGs).
  If you use STP for a bypass path around the box, see
  [High Availability and Bypass Paths](high-availability.md).
- **Separate management plane:** Put SSH, WebUI, NTP, DNS, and CRM/RADIUS
  traffic on the dedicated management NIC.
- **Verify before shaping:** For first-time cutovers, you can validate link
  bring-up and IP mapping before enabling shaping — see
  [Queue modes, SQM, and CakeCore](queue-modes-and-sqm.md) (noting that
  `observe` mode provides no latency/AQM protection while active).

---

*Verified at `origin/develop` `90f5d45ac`.*
