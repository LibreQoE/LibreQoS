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
| **Built-in CRM/NMS Integration** | Generated `<state_directory>/topology/topology_import.json` via `libreqos-scheduler` | ISPs using UISP, Splynx, Sonar, Powercode, VISP, Netzur, ISPBox, or WISPGate. See [CRM/NMS Integrations](integrations.md). |
| **LibreQoS Network (`libreqos_network.json`)** | `/opt/libreqos/src/libreqos_network.json` | **Preferred manual/DIY source** for IP, VLAN, VXLAN, and MPLS matching. See [Tunnel circuits](tunnel-circuits.md) and the WebUI **LibreQoS Network** editor. |
| **Classic Files (`network.json` + `ShapedDevices.csv`)** | `/opt/libreqos/src/network.json` + `/opt/libreqos/src/ShapedDevices.csv` | **Legacy ingest format** for existing DIY sync scripts. Supported for import, but read-only in the WebUI. |

The WebUI has one manual editing surface: the **LibreQoS Network** page. It is
editable only when the topology source is **LibreQoS Network**. The legacy
`network.json` + `ShapedDevices.csv` pair is an ingest-only format: keep writing
it from your integration/sync script if that is your workflow, but do not expect
the WebUI to edit it. The Network Layout page shows the effective topology
read-only so there is one answer to “which tree is live?”.

To move a classic deployment to the preferred format, run the optional guided
migration as root:

```bash
# Preview the generated document; changes nothing.
sudo lqos_setup migrate-classic-topology --dry-run

# Back up network.json + ShapedDevices.csv + lqos.conf, write
# libreqos_network.json, run the watcher's parser AND compiler, read it back,
# then switch the source.
sudo lqos_setup migrate-classic-topology
```

The command refuses unless the **active** source is the classic pair (a
conflict or another source is a named error). It also refuses a
missing/ambiguous parent name (for example a flat-mode `Generated_PN_*` value),
duplicate node names/ids, duplicate device ids, overlapping IPs across
circuits, empty circuit/device ids, a device with no IPs, a one-sided/invalid
node rate, a commit above ceil, or a per-device SQM override (schema 2 cannot
carry it).

Fidelity: classic node `id`, `type` (`site`/`ap`/`node`), and
`latitude`/`longitude` are preserved when present; a node without an `id` gets
a deterministic `legacy:site:<path>` id. The legacy node bandwidth maps to
commit=ceil — the current importer uses only the ceiling for the canonical node
rate, so the written commit is inert; `0/0` or absent becomes “no node rate”,
and a one-sided rate is refused rather than guessed. `ip` mode matches on the
**device** IPs; `match.prefixes` is a redundant editor field. Device comments
are preserved in the file but the current importer does not carry them into
runtime.

Use `--no-switch` to write/validate/back up but leave the topology source
unchanged; `--force` replaces an existing `libreqos_network.json` after backing
it up. It never runs automatically on upgrade. The default prompt switches the
live source; if `update_config` fails after the write, the new file exists but
is inactive. Rollback is the printed backups (including `lqos.conf`) plus
`[topology] source = "shaped_devices"` in `/etc/libreqos/lqos.conf`, then a
restart. The legacy files are not modified or removed.

If you prefer to author the file by hand, `libreqos_network.json`
(`schema_version: 2`, `match.mode = "ip"`) maps the `network.json` tree to
`topology` nodes and the `ShapedDevices.csv` rows to `circuits` (parent, plan,
devices, prefixes). The schema examples in
[Tunnel circuits](tunnel-circuits.md) are the reference.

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
