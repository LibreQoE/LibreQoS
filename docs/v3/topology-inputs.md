# Topology and Subscriber Inputs

**Version: LibreQoS v3.** Where LibreQoS v3 reads your network hierarchy and
subscriber circuits, and how to choose between classic files, CRM integrations,
and `libreqos_network.json`.

```{important}
Topology and subscriber input files live in **`lqos_directory`** (default
**`/opt/libreqos/src`**), **not** `/etc/libreqos/`.
```

## Choosing a Topology Source

Configure the active source in the WebUI under **Configuration → Data Sources**
(or `[topology]` in `/etc/libreqos/lqos.conf`):

| Source | Input Files (`lqos_directory`) | Best For |
|---|---|---|
| **Built-in CRM/NMS Integration** | Generated `<state_directory>/topology/topology_import.json` via `libreqos-scheduler` | ISPs using UISP, Splynx, Sonar, Powercode, VISP, Netzur, or WISPGate. See [CRM/NMS Integrations](integrations.md). |
| **Classic Files (`network.json` + `ShapedDevices.csv`)** | `/opt/libreqos/src/network.json` + `/opt/libreqos/src/ShapedDevices.csv` | Custom billing/sync scripts or manual hierarchies using IPv4/IPv6 LPM classification. |
| **LibreQoS Network (`libreqos_network.json`)** | `/opt/libreqos/src/libreqos_network.json` | VXLAN/MDU deployments using `vxlan+ip` `(VNI, inner IP)` matching. See [Tunnel circuits](tunnel-circuits.md). |

Selecting **LibreQoS network** locks the `ShapedDevices.csv` and `network.json`
editors so two sources cannot overwrite each other.

## `network.json` (Hierarchy)

Defines your site, tower, backhaul, and AP tree with per-node download/upload
bandwidth ceilings in Mbps:

```json
{
  "Tower_North": {
    "downloadBandwidthMbps": 1000,
    "uploadBandwidthMbps": 1000,
    "children": {
      "AP_North_Sector1": {
        "downloadBandwidthMbps": 400,
        "uploadBandwidthMbps": 150
      }
    }
  }
}
```

- **No virtual nodes in v3:** Any node carrying `"virtual": true` from a v2.0
  file is shaped as a real site in v3. `bridge_rs` executes deep hierarchies
  natively.
- Keep site/AP names consistent with the `Parent Node` column in
  `ShapedDevices.csv`.

## `ShapedDevices.csv` (Subscribers)

Lists every shaped subscriber circuit, its parent node, IPv4/IPv6 addresses or
CIDRs, and min/max rates in Mbps:

```text
Circuit ID,Circuit Name,Device ID,Device Name,Parent Node,Parent Node ID,Anchor Node ID,MAC,IPv4,IPv6,Download Min Mbps,Upload Min Mbps,Download Max Mbps,Upload Max Mbps,Comment,sqm
cust-101,Jane Doe,cpe-101,CPE 101,AP_North_Sector1,,,00:11:22:33:44:55,100.64.1.10/32,2001:db8:1::/56,25,10,100,25,Residential 100M,
```

- **Dual-stack:** A circuit with both IPv4 and IPv6 prefixes shares one
  subscriber queue and plan.
- **Per-circuit SQM (`sqm`):** Leave blank to inherit `[queues] default_sqm`
  (default `cake diffserv4`), or set a per-circuit override (see
  [Queue modes, SQM, and CakeCore](queue-modes-and-sqm.md)).
- **RADIUS identity:** For PPPoE or DHCP-RADIUS circuits, place the username or
  MAC in the `MAC` column (see [RADIUS](radius.md)).

## `libreqos_network.json` (Tunnel Circuits)

Used for VXLAN/Geneve deployments where subscriber IPs overlap across MDUs or
VNIs:

- Match mode is `vxlan+ip` (`schema_version: 2`), matching `(VNI, inner IP)`.
- Requires `LIBREQOS_DPDK_TUNNEL_CLASSIFICATION=1` in a drop-in under
  `/etc/libreqos/bridge.env.d/` (off by default).
- **`tunnel_circuits.json` is retired** and no longer read. Use
  `/opt/libreqos/src/bin/lqos_convert_tunnel_circuits` to migrate; see
  [Tunnel circuits](tunnel-circuits.md) for the full schema and steps.

## Safe Atomic Updates (Custom Sync Scripts)

When writing `network.json`, `ShapedDevices.csv`, or `libreqos_network.json`
from your own automation:

1. Write to a temporary file in the **same directory** (`/opt/libreqos/src/`).
2. Atomically `mv` (rename) it over the target file. Never truncate or edit in
   place while `lqosd` is watching.
3. Verify acceptance in the logs:
   ```bash
   journalctl -u libreqos-lqosd -n 50 --no-pager
   ```
   A rejected file is refused whole and the last valid shaping plan stays
   active.

---

*Verified at `origin/develop` `90f5d45ac`.*
