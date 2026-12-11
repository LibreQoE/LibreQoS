# Troubleshooting LibreQoS v3

**Version: LibreQoS v3.** Common v3 failures and where to look. The v2.0
troubleshooting steps do not apply to v3.

## First: collect the support bundle

```bash
sudo libreqos-support-bundle /tmp
```

Attach the resulting tarball to a support ticket. To read the logs yourself:

```bash
journalctl -u libreqos-bridge -n 200 --no-pager
journalctl -u libreqos-lqosd   -n 200 --no-pager
journalctl -u libreqos-setup   -n 200 --no-pager
```

## The install is blocked

- **Preflight BLOCK**: the host is unsupported (old OS, unsupported NIC pair, or
  your network config does not compile under v3). The output names the reason.
  Blocked hosts stay on v2. Fix the named reason and install again.
  If you have confirmed the reason does not apply to your host, you can
  override it. `sudo` drops exported variables, so set it on the same command:

  ```bash
  sudo env LQOS_PREFLIGHT_FORCE=1 apt-get install libreqos
  ```

  A forced install skips the check that would have stopped it; send the
  preflight output with any ticket.
- **Hugepages**: if the 2M page reservation failed, add
  `default_hugepagesz=2M hugepages=3072` to the kernel command line and reboot.
  Preflight blocks when the required pages are neither already reserved nor free
  to reserve; it warns only when enough free memory headroom exists.

## Setup never ran

The package installed, but nothing is shaping and `/etc/libreqos/lqos.conf`
does not exist. Run setup:

```bash
sudo lqos_setup tui
```

Finish it with **Save**. Setup writes the config and starts the services. If you
ran it outside systemd and the services stay stopped, start them:

```bash
sudo systemctl enable --now libreqos-lqosd libreqos-scheduler
```

## lqosd does not start

`journalctl -u libreqos-lqosd` shows `lqosd cannot start: no configuration at
/etc/libreqos/lqos.conf`. Run setup as above. After five failed starts in two
minutes, systemd stops retrying and the unit shows `failed`. Once the config
exists, start it again:

```bash
sudo systemctl reset-failed libreqos-lqosd
sudo systemctl start libreqos-lqosd
```

## The bridge waits at `tx=absent`

The bridge does not forward until LibreQoS has built a shaping plan. While it
waits, `journalctl -u libreqos-bridge` shows `BOOT-READY wait ... tx=absent`.
After 15 minutes it gives up with a `hint:` naming the likely cause:

- **No LibreQoS config:** run setup.
- **No shaping plan published yet:** check
  `journalctl -u libreqos-lqosd -u libreqos-scheduler`, and check that your
  topology inputs are loaded. Those are `ShapedDevices.csv`, `network.json`,
  `libreqos_network.json` (for tunnel circuits), or an integration.

Once the plan exists, the bridge starts by itself
(`libreqos-bridge-boot.path`). It also starts on a manual
`sudo systemctl restart libreqos-bridge`.

## Changing the dataplane ports

Setup binds the dataplane ports to DPDK, so they disappear from the normal
interface list. To choose different ports:

1. Run `sudo lqos_setup tui` and open **Interfaces**.
2. Choose **Release bound ports**. This stops the bridge and gives the ports
   back to their kernel drivers. **Traffic is not shaped until you save setup
   again.**
3. Select the new ports and save.

The WebUI's Bridge & Interface Mode page only shows the ports; it cannot
change them.

## The bridge refuses to start

- **"invalid runtime config … unknown field"**: `/etc/libreqos/bridge.conf`
  has a key v3 does not know. Setup removes the old `circuit_capacity` key
  automatically; if you edited the file by hand, remove the key the error
  names.
- **Port check fails**: a dataplane NIC still has an IP address, a
  bridge/bond/VLAN/macvlan on top of it, or is still in a netplan bridge. Move
  those off the dataplane ports (see step 4 of
  [Upgrading from v2.0](upgrade-from-v2.md)).
- **Anything else**: collect the support bundle and open a ticket.

## The bridge fails with `no LIBREQOS_DPDK_WORKERS`

The bridge did not get its managed plan, usually because the ports were not
bound. Check `/etc/libreqos/bridge.env.d/50-ports.conf`:

- `LIBREQOS_DPDK_BIND_MODE=none` is correct **only** for the mlx5 in-place
  class. For an Intel `i40e`/`ice`/`iavf` port it leaves the NIC on the kernel
  driver, so DPDK cannot open it. Use `vfio` (IOMMU) or `vfio-noiommu`.
- A later `bridge.env.d/60-*.conf` wins. If one sets the bind mode, it is
  mandatory until it is removed and the plan is re-rendered.
- Run `sudo lqos_setup bind-nics` once; it records the queue fact and derives
  the mode. If the netdev is already bound and the queue fact is missing, use
  `sudo lqos_setup render-ports-plan --queues <N>` (3.0.12+) or the documented
  60-drop-in workaround on 3.0.11.

## `lqos_setup` says “Existing Config Unreadable”

The TUI resolved `LQOS_CONFIG` to a file it cannot load. Check
`echo "$LQOS_CONFIG"`: `sudo -E` preserves it, plain `sudo` does not. Run
`sudo lqos_setup` or `sudo env -u LQOS_CONFIG lqos_setup`, or fix the path /
permissions if the override is intentional. 3.0.12+ shows the exact path and
the TOML/permission error, and warns at startup when `LQOS_CONFIG` is not the
canonical `/etc/libreqos/lqos.conf`.

## Network Layout / Parent Node lists `schema_version`, `nodes`, …

On 3.0.11 the Network Layout page reads the `topology_operator_view.json`
wrapper instead of the effective tree, so the four top-level keys look like
nodes. This is fixed in 3.0.12: the page renders the effective topology
read-only, converted from the operator view; the legacy `network.json` +
`ShapedDevices.csv` pair is an ingest-only source and is not edited in the
WebUI. Use your sync script for that pair, or run
`sudo lqos_setup migrate-classic-topology` to move to
`libreqos_network.json` (LibreQoS Network) for WebUI editing. Set a real
`network.json`/`libreqos_network.json` parent, not a flat-mode
`Generated_PN_*` bucket. The runtime topology itself is not affected.

## The dashboard is blank while traffic flows

`lqosd` is not receiving the bridge's statistics. Check that
`LIBREQOS_ANALYTICS_SOCKET` is set for both `libreqos-bridge` and
`libreqos-lqosd`. If the page itself fails to load, reinstall the `libreqos`
package to restore the WebUI files.

## The control channel drops when someone logs out

systemd's `RemoveIPC` deletes the control channel's shared memory when the last
login session of its owning user ends. The `libreqos-dataplane` package installs
`/etc/systemd/logind.conf.d/50-libreqos-ipc.conf` to prevent this. Check that the
file exists (restore it by reinstalling `libreqos-dataplane`, then restart
`systemd-logind`), and do not log in over SSH as the LibreQoS service user.

## Shaping did not come back after a reboot

The bridge restarts from `/var/lib/libreqos-bridge/bridge_lkg.json`. If that file
is missing or corrupt, the bridge can stop with a `FATAL` on its first boot
instead of shaping. Check that `LIBREQOS_LKG_FILE` in `bridge.env` points to
`/var/lib/libreqos-bridge/` and not to `/run`, which is cleared at boot.

## Dual-socket throughput ceiling or unexpected RX drops

On dual-socket servers, cross-NUMA worker placement or BIOS Node Interleaving
can cap per-circuit throughput well below line rate and cause NIC RX misses
(`imissed`) without visible CAKE drops:

1. Check `libreqos-v3-preflight` and `numactl --hardware` — a 2-socket host
   should show at least 2 NUMA nodes. If it shows only 1 node, disable
   **Node / Memory Interleaving** in BIOS.
2. Confirm both dataplane NICs are on the same NUMA node
   (`cat /sys/bus/pci/devices/<BDF>/numa_node`).
3. Confirm `[queues] workers` in `/etc/libreqos/lqos.conf` does not exceed
   `NIC-node physical cores − 2` (or leave `workers` unset so `lqos_setup`
   auto-sizes to the NIC's NUMA node), then regenerate the ports plan and
   restart the bridge:

   ```bash
   sudo lqos_setup render-ports-plan
   sudo systemctl restart libreqos-bridge
   ```

4. Verify startup worker placement and live NIC RX misses:

   ```bash
   journalctl -u libreqos-bridge -b --no-pager | grep -E 'NUMA worker placement|NUMA:' | tail -n 10
   cat /var/lib/libreqos-bridge/bridge_nic_stats.json
   ```

   Confirm every worker is pinned to the NIC's local NUMA node with no remote
   spill or HT-sibling sharing (`remote_spill=0`, `ht_siblings=0`) and that
   `imissed` is not climbing under load. See
   [Multi-socket, NUMA, and AMD EPYC BIOS settings](requirements.md#multi-socket-numa-and-amd-epyc-bios-settings).
