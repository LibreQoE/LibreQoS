# Powercode Integration

**Version: LibreQoS v3.**

First, set the relevant parameters for Powercode (powercode_api_key, powercode_api_url, etc.) in `/etc/libreqos/lqos.conf`.

To test the Powercode Integration, use

```shell
sudo /opt/libreqos/venv/bin/python integrationPowercode.py
```

On the first successful run, it will create a ShapedDevices.csv file.
When the Powercode REST API is reachable, the integration also imports the site and access-point hierarchy (see below). Site and AP rates are still placeholders until AP polling or an operator override supplies a measured capacity.
ShapedDevices.csv will be overwritten every time the Powercode integration is run.
You have the option to run integrationPowercode.py automatically on boot and every X minutes (set by the parameter `queue_refresh_interval_mins`), which is highly recommended. This can be enabled by setting ```enable_powercode = true``` in `/etc/libreqos/lqos.conf`.

## AP and site topology (REST API)

When the Powercode REST API is reachable with the same API key, the integration also builds site and access-point nodes:

- `GET /uapi/equipment/Equipments` supplies each CPE's `parent_equipment_id` and each access point's `site_id`.
- `GET /uapi/network/Sites` supplies site names and coordinates.

Each subscriber is parented to the access point that serves its CPE, and each access point is parented to its site. Subscribers whose CPE has no parent equipment are attached to `Unassigned / Root` rather than being dropped.

Powercode does not expose per-AP or per-site bandwidth in these endpoints. Imported site and access-point nodes therefore carry an `integration_default` rate source, so AP polling can replace the placeholder with a measured capacity. An operator override still wins over polling.

If the REST calls are unavailable (the API key lacks REST access, a network error, or an older Powercode release), the integration logs a warning and imports the flat customer/device topology as before.

## Related Pages

- [CRM/NMS Integrations](integrations.md)
- [Operating LibreQoS v3](operate.md)
- [Troubleshooting](troubleshooting.md)
