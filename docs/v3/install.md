# Installing LibreQoS v3

LibreQoS v3 is the DPDK dataplane plus the `lqosd` control plane. Pick the path
that matches your host:

- **Fresh install**: a new Ubuntu Server 26.04 host (below).
- **Upgrade**: a host already running v3 (below).
- **v2.0 to v3**: a production v2 host. See
  [Upgrading from v2.0](upgrade-from-v2.md).

## Before you start

See [System Requirements](requirements.md) for the hardware. In short:

- Ubuntu Server 26.04 LTS (recommended) with root/sudo. 24.04 LTS is still
  supported.
- Two supported dataplane NICs, or one for an on-a-stick trunk. The dataplane
  NICs must have no management address and no bridge/bond/VLAN on top of them.
- Hugepages: the installer reserves 3072 × 2M pages. If that fails, add
  `default_hugepagesz=2M hugepages=3072` to the kernel command line and reboot.
- Proxmox/VM: use the modern virtio device `1af4:1041` with
  `disable-legacy=on` on both dataplane NICs.
- If this host once ran v2, an old `/etc/lqos.conf` may still exist. v3 ignores
  it and reads `/etc/libreqos/lqos.conf`.
- The install needs no internet access beyond the LibreQoS apt repository:
  Python dependencies ship inside the `libreqos` package.

## Release channels

The LibreQoS v3 repository has three channels (apt suites). Use `stable`
unless LibreQoS support asks you to test a release candidate.

| Channel | What it carries | Who should use it |
|---|---|---|
| `stable` | Released versions | Production hosts |
| `beta` | Release candidates, before they reach `stable` | Test and canary hosts |
| `nightly` | The current development tree, built daily | LibreQoS developers only; expect breakage |

The channel is the word after the URL in
`/etc/apt/sources.list.d/libreqos.list`. A host stays on its channel until you
change that line.

**Moving a v3 beta host to `stable`:**

```bash
sudo sed -i 's# beta main# stable main#' /etc/apt/sources.list.d/libreqos.list
sudo apt-get update && sudo apt-get upgrade
```

Every `stable` build is newer than the betas before it, so this is an ordinary
upgrade.

## Fresh install

```bash
# 1. Add the LibreQoS v3 repository
curl -fsSL https://packages.libreqos.com/keys/libreqos-packages-keyring.gpg \
  | sudo tee /usr/share/keyrings/libreqos-packages-keyring.gpg >/dev/null
echo "deb [signed-by=/usr/share/keyrings/libreqos-packages-keyring.gpg] https://packages.libreqos.com stable main" \
  | sudo tee /etc/apt/sources.list.d/libreqos.list
sudo apt-get update

# 2. Check the host (PASS / WARN / BLOCK; stop on BLOCK)
sudo apt-get install -y libreqos-preflight && libreqos-v3-preflight

# 3. Install
sudo apt-get install -y libreqos libreqos-dataplane

# 4. First-run setup: NICs, rates, users, activate
sudo lqos_setup tui
```

`libreqos-dataplane` requires the exactly matching `libreqos` version, so apt
always installs a matched set.

The setup wizard picks the NIC pair, writes the rates to
`/etc/libreqos/lqos.conf`, and starts the services. Then
{ref}`verify the install <v3-verify>`.

### First-run `lqos_setup` walkthrough

Inside `sudo lqos_setup tui`, complete these screens in order before saving:

1. **Bridge / Network Mode:** Choose two-port inline bridge or single-interface
   on-a-stick trunk (with `lan_vlan` / `wan_vlan`).
2. **Interfaces:** Pick the Internet-facing (`to_internet`) and
   subscriber-facing (`to_network`) DPDK ports. Never select the management NIC.
3. **Link Rates:** Enter your root download and upload capacity in Mbps.
4. **Allowed IP Ranges:** Confirm the subscriber IPv4/IPv6 prefixes to shape.
5. **Users:** Create your initial Node Manager admin account. (Optional Caddy
   HTTPS is configured afterward in the WebUI under **Configuration → SSL
   Setup**.)
6. **Save & Activate:** Writes `/etc/libreqos/lqos.conf`, generates the first
   `/etc/libreqos/bridge.env.d/50-ports.conf`, binds the dataplane NICs to DPDK,
   and starts the v3 services. On every later bridge start the
   `libreqos-ports-plan.service` oneshot re-renders that plan from the current
   `lqos.conf` and persisted NIC facts.

Useful non-TUI subcommands for inspection and automation:

- `sudo lqos_setup ports-plan --wan <WAN_BDF> --lan <LAN_BDF> --dry-run` —
  preview worker count and port plan (for example `0000:01:00.0`).
- `sudo lqos_setup bind-nics --unbind` — release bound DPDK ports back to their
  original kernel drivers (stops shaping).
- `sudo lqos_setup power-apply --dry-run` — inspect the CPU power profile plan.
- `sudo lqos_setup render-ports-plan --queues <N>` — re-render the managed
  plan when the VF/netdev is already bound and the live queue count is gone.

#### VM / SR-IOV VF ports (`iavf`)

The dataplane package ships the DPDK `net_iavf` PMD. LibreQoS 3.0.12 and later
classify an Intel `iavf` VF as a Tier-2 Intel port: `vfio` when the guest has
usable IOMMU groups, otherwise `vfio-noiommu`; it never writes `BIND_MODE=none`
for a VF. On 3.0.11 the class is not in the setup table — use the explicit pin
and the 60-drop-in below until 3.0.12 is installed.

- Put `LIBREQOS_SETUP_NIC_DRIVER=iavf` in **`/etc/libreqos/bridge.env`** (the
  main file). The Rust preflight reads the main file; a pin that exists only in
  `bridge.env.d/*.conf` is seen by the shell gate but not by the preflight.
- Bind the VFs to `vfio-pci` (`vfio` with IOMMU, `vfio-noiommu` without).
  Never use `none` for an Intel VF; `none` is the mlx5 in-place class.
- For 3.0.11, keep the working override:
  `/etc/libreqos/bridge.env.d/60-bind.conf` with
  `LIBREQOS_DPDK_BIND_MODE=vfio-noiommu` (or `vfio`). It must sort after
  `50-ports.conf`. Do not run `ports-plan`/`render-ports-plan` for iavf on
  3.0.11: the unresolved-driver fallback writes `none`.
- Queues: the derived worker count is `min(target, physical_cores - 2,
  queues)`. On a 6-vCPU guest the reserve leaves one OS vCPU, not two; check
  the generated `cores=`/`queues=`/`topology_ok` line before assuming W=4.
  Verify the VF queue capability (`ethtool -l` or the sysfs queue count) before
  passing `--queues N`; an over-cap override can fail `rte_eth_dev_configure`.
- `render-ports-plan --queues N` is the recovery when the netdev is already
  bound and no `LQOS_DPDK_NIC_QUEUES` fact was recorded. It uses the managed
  `LIBREQOS_DPDK_RX_QUEUES`/`TX_QUEUES` fallback first; an explicit override is
  an operator recovery, not a hardware fact.

### Package lifecycle and updates

- Always upgrade `libreqos-preflight`, `libreqos`, and `libreqos-dataplane`
  together at the exact same version.
- Disable unattended automatic upgrades for `libreqos*` packages on production
  shapers (or pin versions) so dataplane restarts only happen during planned
  maintenance windows with traffic drained to your bypass path.

(v3-verify)=
## Verify

```bash
dpkg -l 'libreqos*' | grep ^ii
systemctl is-active libreqos-lqosd libreqos-scheduler libreqos-bridge
journalctl -u libreqos-bridge --since "-10 min" | grep FATAL
```

Expect the same version on all three packages, `active` three times, and no
`FATAL` lines. The bridge may restart once or twice during its first activation;
that is normal as long as it is `active` now. If it is `failed`, run
`sudo systemctl restart libreqos-bridge` once and check again. If it still
fails, see [Troubleshooting](troubleshooting.md).

(v3-beta-upgrade)=
## Upgrade

```bash
sudo apt-get update && sudo apt-get upgrade
```

The packages restart the services themselves. Keep your edited config files
if apt asks about them. Then run the {ref}`same checks <v3-verify>`.

If apt reports `libreqos` packages as "kept back", install them by name
(`libreqos-dataplane` must always match the `libreqos` version):

```bash
sudo apt-get install libreqos libreqos-dataplane libreqos-preflight
```

On the first start after an upgrade the bridge may log
`section_validation=rejected:placement_budget` followed by
`Placement ownership ACTIVE`. That is the bridge re-placing circuits across
workers, not a failure.
