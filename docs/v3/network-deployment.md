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

## Traffic Encapsulation and Protocol Behavior

| Protocol / Feature | v3 Behavior | Operational Notes |
|---|---|---|
| **IPv4 & IPv6 (dual-stack)** | **Supported** | Longest-prefix match (LPM) classifies both IPv4 and IPv6 prefixes into the same subscriber circuit. |
| **802.1Q VLANs** | **Supported** | Transparently bridged in two-port mode; used to separate legs in on-a-stick mode. |
| **PPPoE (with RADIUS)** | **Supported** | Place LibreQoS where subscriber IPs are visible (or see [RADIUS accounting and dynamic circuits](radius.md) for PPPoE BNG placement and MTU notes). |
| **VXLAN (UDP 4789) / Geneve (UDP 6081)** | **Supported (opt-in)** | Classifies by `(VNI, inner subscriber IP)` via `libreqos_network.json` (`vxlan+ip`) when `LIBREQOS_DPDK_TUNNEL_CLASSIFICATION=1`. See [Tunnel circuits](tunnel-circuits.md). |
| **CGNAT** | **Place pre-NAT** | LibreQoS must see the subscriber's pre-NAT address (for example `100.64.0.0/10`) to map traffic to individual circuits. |
| **802.1ad QinQ (double-tagged)** | **Pass-through by default; classifiable via `libreqos_network`** | The packet dissector parses VLAN/QinQ stacks and `libreqos_network` supports `vlan` match modes; otherwise double-tagged frames pass through transparently. |
| **MPLS** | **Pass-through by default; classifiable via `libreqos_network`** | The packet dissector parses MPLS labels and `libreqos_network` supports `mpls` match modes; for standard IP LPM shaping without MPLS match rules, place LibreQoS outside the MPLS label-switched core. |
| **Link Aggregation (LACP / Linux bonds)** | **Refused on dataplane ports** | `lqos_setup` refuses bonded interfaces on DPDK dataplane ports. Use a single higher-rate port (e.g., 25G/40G/100G) or route-level ECMP/HA across boxes. |

## MTU and Physical Wiring Checklist

- **Consistent MTU:** Ensure the switch/router ports on both sides of
  LibreQoS match the MTU required by your access network (for example, 1500
  standard, or 1508–1600+ if carrying PPPoE or VXLAN overhead).
- **Disable conflicting L2 features on the bridge transit VLANs:** Do not run
  LACP on the DPDK ports. If you use STP for a bypass path around the box, see
  [High Availability and Bypass Paths](high-availability.md).
- **Separate management plane:** Put SSH, WebUI, NTP, DNS, and CRM/RADIUS
  traffic on the dedicated management NIC.
- **Verify before shaping:** For first-time cutovers, you can validate link
  bring-up and IP mapping before enabling shaping — see
  [Queue modes, SQM, and CakeCore](queue-modes-and-sqm.md) (noting that
  `observe` mode provides no latency/AQM protection while active).

---

*Verified at `origin/develop` `90f5d45ac`.*
