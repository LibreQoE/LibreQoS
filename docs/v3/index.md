# LibreQoS v3 Documentation

**Version: LibreQoS v3.** These pages cover v3 only. For the previous
release, see the [LibreQoS v2.0 documentation](../v2.0/index.md).

In v3 the Linux `tc`/eBPF datapath of v2.0 is gone. A userspace DPDK bridge
(`bridge_rs`) does the shaping, and `lqosd` provides the control plane, the
local API (`/api/v3`), and the Node Manager dashboard.

- **New ISP deployment?** Start with [Hardware and system requirements](requirements.md), [Network deployment](network-deployment.md), and [Installing LibreQoS v3](install.md).
- **Upgrading from v2.0?** Follow [Upgrading from LibreQoS v2.0 to v3](upgrade-from-v2.md).
- **Running a live node?** See [Operating LibreQoS v3](operate.md), [Licensing, Backup, and Disaster Recovery](backup-restore-licensing.md), and [Troubleshooting](troubleshooting.md).

```{warning}
**v2.0 instructions do not apply to v3.** Pages that describe the kernel
datapath (`tc`, eBPF, XDP), the `lqos_bakery` scheduler, the Python refresh
engine, or the Flask `lqos_api` are v2.0-only. Do not follow them on a v3 host.
```

## Overview and Architecture

```{toctree}
:maxdepth: 1

whats-new
architecture
glossary
```

## Planning and Deployment

```{toctree}
:maxdepth: 1

requirements
ubuntu-server
network-deployment
high-availability
install
upgrade-from-v2
```

## Configuration and Shaping

```{toctree}
:maxdepth: 1

configuration-lqos-conf
topology-inputs
bridge-conf-env
queue-modes-and-sqm
virtual-lanes
peer-coordination
power
tunnel-circuits
```

## Integrations and APIs

```{toctree}
:maxdepth: 1

integrations
radius
```

## Using LibreQoS v3

```{toctree}
:maxdepth: 1

node-manager-i18n
```

## Operations, Security, and Troubleshooting

```{toctree}
:maxdepth: 1

operate
https-caddy
backup-restore-licensing
troubleshooting
known-limitations
```
