# ISPBox Integration

**Version: LibreQoS v3.**

ISPBox exposes sites, access points, routers, and subscriber circuits via a single REST export endpoint secured with a Bearer API key (`network.read` scope).

## Configuration

Configure `/etc/libreqos/lqos.conf` (or use **Configuration → ISPBox** in the WebUI):

```toml
[topology]
source = "ispbox"

[ispbox_integration]
enable_ispbox = true
api_key = "your-ispbox-api-key"
api_url = "https://<workspace>.ispbox.net/api/v1/libreqos"
timeout_secs = 60
```

- `enable_ispbox` toggles automated imports by `libreqos-scheduler` (kept in sync with `[topology].source = "ispbox"`).
- `api_key` is a Bearer API key with the `network.read` scope generated in ISPBox.
- `api_url` is the full ISPBox LibreQoS export URL (`https://<workspace>.ispbox.net/api/v1/libreqos`).
- `timeout_secs` overrides the default HTTP timeout (60 seconds) when the API is slow.

## Expected Export Format

`GET <api_url>` with `Authorization: Bearer <api_key>` returns JSON with `nodes` and `circuits` arrays:

```json
{
  "nodes": [
    {
      "id": "ispbox:site:1",
      "name": "Hill Site",
      "type": "site",
      "parent_id": null,
      "download_mbps": 1000,
      "upload_mbps": 1000,
      "latitude": 37.1,
      "longitude": -95.5
    },
    {
      "id": "ispbox:ap:2",
      "name": "Hill AP North",
      "type": "ap",
      "parent_id": "ispbox:site:1",
      "download_mbps": 300,
      "upload_mbps": 300,
      "latitude": 37.1,
      "longitude": -95.5,
      "mgmt_ip": "10.20.30.40",
      "vendor": "Ubiquiti",
      "model": "LTU Rocket"
    }
  ],
  "circuits": [
    {
      "circuit_id": "10",
      "name": "Ann Lee - Home 100",
      "client_name": "Ann Lee",
      "address": "1 Main St",
      "parent_node_id": "ispbox:ap:2",
      "download_mbps": 100,
      "upload_mbps": 20,
      "ipv4": ["100.64.0.10"],
      "ipv6": ["2001:db8:10::/56"],
      "mac": "AA:BB:CC:DD:EE:FF"
    }
  ]
}
```

- `nodes` with `"type": "ap"` map to AP nodes; `"type": "site"` (including router fallback nodes such as `ispbox:router:<id>`) map to site nodes.
- Leaving `download_mbps` / `upload_mbps` as `null` on a node uses LibreQoS’s default generated capacity and marks the rate as `integration_default` so AP polling can replace it.
- Optional `mgmt_ip`, `vendor`, and `model` fields on every AP/site node attach a `DeviceRef` for LibreQoS v3 AP polling when present. Each field may be `null` or omitted when unknown; `mgmt_ip` is the device's management IP and is omitted if it is not a valid IP address.
- Circuits without a positive plan rate or without any IPv4/IPv6 address (for example, offline dynamic-pool subscribers) are skipped.

## Manual Test Import

Run a manual import with:

```bash
sudo /opt/libreqos/venv/bin/python /opt/libreqos/src/integrationISPBox.py
```

For integration-driven workflows, validate the import in the WebUI rather than editing `network.json` directly.

## Related Pages

- [CRM/NMS Integrations](integrations.md)
- [Operating LibreQoS v3](operate.md)
- [Troubleshooting](troubleshooting.md)
