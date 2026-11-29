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
