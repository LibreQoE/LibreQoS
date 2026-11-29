# Tunnel circuits (VXLAN VNI + subscriber IP)

Use tunnel circuits when your subscribers sit behind VXLAN tunnels and their
addresses are reused between sites (MDUs), so the IP alone cannot identify a
circuit. LibreQoS matches each packet on its **VNI plus the subscriber's IP
inside the tunnel**:

- Several subscribers can share one VNI, each with their own IPs or CIDRs.
- A subscriber can have both IPv4 and IPv6 prefixes; they share one circuit
  and one plan.
- The same `/24` may appear in different VNIs.

Tunnel circuits are written in **`libreqos_network.json`** with the match mode
**`vxlan+ip`**. You can edit them in the web UI under
**Config → LibreQoS network**.

> `tunnel_circuits.json` (VNI + VLAN) is **retired** and no longer read. To
> move from it, see {ref}`Migrating from tunnel_circuits.json <v3-migrating-tunnel-circuits>`.

## What you need

- **The bridge sees the traffic while it is still encapsulated.** Put the
  shaper between the tunnel endpoints and your core, not after decapsulation.
- **Plain VXLAN on UDP 4789** (Geneve on 6081 also parses). VXLAN extension
  headers are not supported.
- **The subscriber IP is the first IP header inside the VXLAN payload.** That
  is the inner source address on upload and the inner destination on download.
  It must be the customer's own (pre-NAT) address.
- **One topology source:** "LibreQoS network". Selecting it locks the
  ShapedDevices and network.json editors.
- **A licence for the circuit count.** Without a licence the bridge shapes up
  to 1,000 circuits; the rest are forwarded unshaped.

## 1. Turn tunnel classification on

It is **off by default**. While it is off, the circuits load but shape nothing,
and lqosd raises a warning every time the file is accepted.

```bash
echo 'LIBREQOS_DPDK_TUNNEL_CLASSIFICATION=1' | sudo tee /etc/libreqos/bridge.env.d/60-tunnel.conf
sudo systemctl restart libreqos-bridge
```

Use your own drop-in name. Do not edit `50-ports.conf`; setup manages it.

## 2. Select the topology source

In the web UI, open **Config → Integration** and choose **LibreQoS network**
as the topology source.

## 3. Write the circuits

Use **Config → LibreQoS network** (tables plus a raw JSON tab), or write
`/opt/libreqos/src/libreqos_network.json` yourself:

```json
{
  "schema_version": 2,
  "match": { "mode": "vxlan+ip" },
  "topology": [ { "id": "demo-lab", "type": "site", "name": "Demo Lab" } ],
  "circuits": [
    { "id": "unit-1000", "parent": "demo-lab", "display_name": "Unit 1000",
      "plan": { "commit_down_mbps": 100, "commit_up_mbps": 20, "ceil_down_mbps": 100, "ceil_up_mbps": 20 },
      "match": { "vni": 14400, "prefixes": ["10.1.1.0/24", "2001:db8:100::/56"] } },
    { "id": "unit-1001", "parent": "demo-lab", "display_name": "Unit 1001",
      "plan": { "commit_down_mbps": 100, "commit_up_mbps": 20, "ceil_down_mbps": 100, "ceil_up_mbps": 20 },
      "match": { "vni": 14400, "prefixes": ["10.1.2.0/24"] } }
  ]
}
```

| Field | Rule |
|---|---|
| `match.mode` | `vxlan+ip` (applies to the whole file). |
| circuit `match.vni` | 1 to 16,777,214. |
| circuit `match.prefixes` | At least one IPv4 or IPv6 address or CIDR. A bare address is a single host (`/32` or `/128`). `/0` is refused. |
| Overlap | Two prefixes in the **same** VNI may not overlap. The same prefix in **different** VNIs is fine. |
| `devices` | Optional. Devices must not carry `ipv4`/`ipv6` in this mode: list addresses in `match.prefixes`. |
| `plan` | Commit (guaranteed) and ceil (maximum) per direction, in Mbps. |

The file may hold up to 65,536 prefixes and 8 MiB.

A packet whose VNI is not listed, or whose subscriber IP matches no prefix in
its VNI, is forwarded unshaped and counted. It is **never** matched against
another VNI's prefixes. A packet that carries the subscriber's own tunnel
(GRE, IP-in-IP, 6in4, VXLAN) inside the VXLAN payload is also counted as a miss
rather than guessed.

## 4. Deliver it safely (when writing the file yourself)

- **Write atomically:** write a temporary file in the same directory, then
  rename it over `libreqos_network.json`. Never edit it in place.
- **Use a regular file.** A symlink is rejected.
- **Send the complete set every time.** A circuit missing from a new file is
  removed.

The web editor does this for you. It also refuses to save over a file that
changed on disk since you opened the page.

## 5. Check it

- The editor shows **accepted** or the reason for a rejection. **A rejected
  file is refused whole** and the last good file stays in use.
- `journalctl -u libreqos-lqosd | grep -i libreqos_network` shows the same.
- A warning that tunnel classification is OFF means step 1 is missing.

(v3-migrating-tunnel-circuits)=
## Migrating from tunnel_circuits.json

1. Upgrade to the current beta.
2. Convert the old file:

   ```bash
   sudo /opt/libreqos/src/bin/lqos_convert_tunnel_circuits \
       /opt/libreqos/src/tunnel_circuits.json --out /tmp/libreqos_network.json
   ```

   Sites, circuits, plans and VNIs carry over. VLANs do not, because VLAN
   matching is retired. The tool exits with status 2 to remind you that every
   circuit still needs its prefixes.
3. Add each subscriber's IPs or CIDRs to `match.prefixes`, either by hand or
   after pasting the file into the editor's raw JSON tab.
4. Select **LibreQoS network** as the topology source, then save the file (or
   move it to `/opt/libreqos/src/libreqos_network.json`).
5. Remove `/opt/libreqos/src/tunnel_circuits.json`. While it is present,
   lqosd raises a notice that it is no longer read.
