# System Requirements

**Version: LibreQoS v3.** What a v3 host needs, and how to prepare it.
`libreqos-v3-preflight` checks most of this for you; see
[Installing LibreQoS v3](install.md).

LibreQoS v3 runs on a dedicated physical server or in a VM.

## Operating system

- Ubuntu Server 26.04 LTS (recommended). 24.04 LTS is still supported; the
  preflight blocks anything older. See
  [Install Ubuntu Server](ubuntu-server.md).
- Root or sudo access.
- About 50 GB of disk.

## CPU

The DPDK bridge runs one worker per available physical CPU core on the
dataplane NIC's NUMA node after reserving two cores for the OS, `lqosd`, and
the bridge's control threads, and each worker polls its NIC queues
continuously:

`workers = min(NIC-node physical cores − 2, NIC queues, target for the link rate)`
(above 1,070 Mbps the link target uses `ceil(link / 250)`).

- **More physical cores on the NIC's NUMA node mean more workers** and more
  capacity. Setup counts physical cores on the dataplane NIC's local NUMA node
  only (`topology/thread_siblings_list`); hyper-threads (SMT) are not counted
  for auto-sizing and are avoided automatically by worker placement up to the
  node's available dedicated physical cores.
- **Single-thread performance matters.** Each worker shapes the circuits placed
  on it, so a faster core carries more traffic per worker.
- **Disable Hyper-Threading / SMT** in the BIOS/UEFI (recommended). Even though
  v3 avoids placing two dataplane workers on sibling threads up to the NIC
  node's available dedicated physical cores, disabling SMT/HT eliminates
  OS/control-thread contention on a polling core's sibling thread and maximizes
  per-worker headroom.
  - AMD: usually `Advanced → AMD CBS → CPU Common Options → Thread Enablement →
    SMT Control`, set to `Disabled`.
  - Intel: the "Hyper-Threading" option, for example on HP servers under
    `System Configuration → BIOS/Platform Configuration (RBSU) → Processor
    Options`.

Throughput depends on the number of active circuits as well as the hardware;
quote the two together. See [Known limitations](known-limitations.md).

### Multi-socket, NUMA, and AMD EPYC BIOS settings

LibreQoS v3 automatically pins the dataplane's hugepages, mbuf pool, and
polling workers to the **dataplane NIC's local NUMA node** (choosing distinct
physical cores first and avoiding `main_lcore`'s core/HT sibling when it shares
that node). On a dual-socket server with a single dataplane NIC pair, the NIC's
socket runs the DPDK dataplane and the second socket remains available for
Linux, `lqosd`, and the WebUI.

Verify the BIOS/UEFI settings below on multi-socket Intel Xeon and AMD EPYC
servers (`libreqos-v3-preflight` flags the most common misconfigurations):

- **Disable Node / Memory Interleaving (required on multi-socket servers).**
  Leaving BIOS Node Interleaving or Memory Interleaving enabled collapses
  multiple sockets into a single NUMA node in Linux, hiding locality from DPDK
  and causing silent cross-socket memory traffic and packet drops. Confirm
  `numactl --hardware` (or `lscpu`) reports one NUMA node per socket.
- **Disable Hyper-Threading / SMT (recommended).** See the CPU section above.
  If you cannot reboot to disable SMT/HT immediately, do not set
  `[queues] workers` higher than `NIC-node physical cores − 2`: v3 places
  polling workers on distinct physical cores on the NIC's NUMA node (avoiding
  `main_lcore`'s core and HT sibling), leaving sibling threads idle.
- **Keep both ports of a dataplane pair on the same NUMA node.** Install the
  WAN and LAN ports (or all ports of a multi-wire deployment) on a dual-port
  NIC or PCIe slots wired to the same CPU socket. Check with
  `cat /sys/bus/pci/devices/<BDF>/numa_node`.
- **AMD EPYC NUMA Per Socket (NPS):**
  - Use **`NPS1`** on single-socket EPYC servers with ≤ 32 cores (or a single
    dataplane NIC pair that needs all local cores on one node).
  - Use **`NPS2`** on high-core-count EPYC servers (> 32 cores) or when
    splitting memory channels between two PCIe risers.
  - Avoid **`NPS4`** (and Intel **Sub-NUMA Clustering**) when a single
    dataplane NIC needs more workers than one sub-node's physical core count
    can supply.
- **CPU power profile:** disable deep C-states and run the performance governor
  (see [CPU power profile](power.md)) so polling cores never stall waking from
  idle.

## Memory

- The bridge needs at least **3072 × 2 MiB hugepages (6 GiB)**. At boot,
  `libreqos-hugepages-numa` reserves hugepages on the dataplane NIC's NUMA node
  (scaling up with circuit count: `min(75% RAM, max(6 GiB, circuits × 256 KiB))`)
  and zeroes other nodes. If the initial reservation cannot succeed, add
  `default_hugepagesz=2M hugepages=3072` to the kernel command line and reboot.
  Preflight blocks when the pages are neither reserved nor free to reserve.
- Add memory for the OS, `lqosd` and the WebUI on top of the hugepages.

## Network interfaces

- **A management interface**, separate from the dataplane, usually the
  on-board Ethernet port. The WebUI and SSH use it.
- **Two dataplane ports** for an inline box, or one for an on-a-stick trunk.
  Setup hands them to DPDK. They must have no IP address and no bridge, bond
  or VLAN on top of them.
- **Bonded dataplane interfaces are not supported.**
- **AF_XDP is not supported.** v3 uses DPDK on the NICs below.

Supported dataplane NIC tiers (`lqos_setup` / `port_class.rs`):

| Tier | Drivers | NIC families / Examples |
|---|---|---|
| **Tier 1 (officially supported)** | `mlx5_core`, `i40e`, `ixgbe`, `virtio_net` | NVIDIA/Mellanox ConnectX-4 Lx / 5 / 6 / 7; Intel 700 series (X710, XL710, XXV710); Intel 10G (X520, X540, X550); modern virtio (`1af4:1041`) |
| **Tier 2 (community DPDK PMD)** | `ice`, `igb`, `e1000e`, `vmxnet3`, `mlx4_core`, `ena`, `bnxt_en`, `qede`, `sfc` | Intel 800 series (E810), Intel 1G (I350), and other DPDK PCI PMDs — detected with a community-class notice |

LibreQoS v3 is **DPDK-only**; NICs without a DPDK PMD are not supported for
production.

Intel often vendor-locks SFP+ modules; check module compatibility before you
buy. Mellanox cards do not have this problem.

The NIC needs at least as many RX/TX queues as the workers you want; a NIC with
fewer queues limits the worker count.

Other NICs may work but are not supported. If you test one successfully, please
tell us at support [at] libreqos.io.

## Virtual machines

- Use the modern virtio NIC (`1af4:1041`) with `disable-legacy=on` on both
  dataplane NICs, or pass a supported NIC through to the VM with PCI
  passthrough.
- Give the VM enough vCPUs for the workers plus the two reserved cores, and
  memory for the hugepages.
- **Proxmox:** enable [Multiqueue](https://forum.proxmox.com/threads/where-is-multiqueue.146783/)
  on the dataplane NICs, set to the number of vCPUs.

## Measured capacity

One reference host, measured in the LibreQoS lab with a TRex traffic generator.
These are single 30-second runs per rate, not a guarantee; use them as a
starting point and leave headroom.

**Host:** AMD Ryzen 9 7950X (16 cores), 14 workers, NVIDIA ConnectX (`mlx5`)
dataplane NIC, the default `balanced` power profile (turbo off, 4.5 GHz),
1,000 circuits, CAKE on every circuit.

**Production-like traffic.** The packet sizes and the upload/download mix
come from a production ISP network: download frames of 1,291 bytes, upload
frames of 386 bytes, and about 0.4 upload packets per download packet.

| Download offered | Total delivered (both directions) | Packets/s (total) | Download loss | Upload loss |
|---:|---:|---:|---:|---:|
| 25 Gbps | 28.0 Gbps | 3.4 M | 0.007 % | 0.001 % |
| 40 Gbps | 44.8 Gbps | 5.4 M | 0.03 % | < 0.001 % |
| 50 Gbps¹ | 53.4 Gbps | 6.8 M | 4.9 % | 2.6 % |

¹ 15-second run. At this rate the host is past capacity.

So this host carries about **45 Gbps of production-like traffic with
negligible loss**, about **3.2 Gbps per worker**.

**Packet rate sets the limit, not bit rate.** This host is clean at 5.4
million packets per second and past capacity at 6.8 million. If your average
packet is smaller than this mix, expect fewer Gbps: estimate your peak packet
rate (total bits per second ÷ 8 ÷ average packet size) and compare that.

**The power profile matters.** With the `eco` profile (frequency capped at
65 %), the same host lost 16.6 % of download traffic at 40 Gbps where
`balanced` lost 0.03 %. See [CPU power profile](power.md).

## Capacity and scale planning

Use these rules of thumb when sizing a new host:

- **Core budget:** `workers = max(1, min(physical cores − 2, NIC queues, link target))`.
  Reserve 2 physical cores for Linux, `lqosd`, and control threads, and plan
  for **~2.5–3.2 Gbps per fast modern core** (or ~380k–400k pps/worker) under
  production-like ISP traffic with CakeCore enabled.
- **NIC queue ceiling:** A NIC with fewer RX/TX queues than your target worker
  count caps the number of active workers regardless of CPU cores.
- **Circuit headroom:** Memory and CPU scale with active shaped circuits.
  Always leave at least 25–30 % peak-hour headroom for traffic growth, and
  remember the fail-closed 1,000-circuit cap on unlicensed hosts (see
  [Licensing, Backup, and Disaster Recovery](backup-restore-licensing.md)).
- **Quote throughput with circuit count:** Always evaluate hardware specs
  together with peak packet rate and active circuit count.

## Example hardware

These servers use NICs from the supported list. Per-model v3 throughput has
not been measured; the figures above are from the reference host only.

| Class | Model | CPU | NIC |
|---|---|---|---|
| Small form factor | Minisforum MS-01 | i9-12900H | built-in Intel X710 (2 × SFP+) |
| 1U | Supermicro SYS-511R-M | Xeon E-2488 | Intel X710-BM2 (2 × SFP+) |
| 1U | Dell PowerEdge R260 | Xeon E-2456 | Intel X710-T2L (2 × 10G RJ45) |
| 1U | Supermicro AS-1115S-FWTRT | EPYC 8534P | Mellanox (2 × SFP28) |
| 1U | Supermicro AS-1015SV-WTNRT | EPYC 8534P | Mellanox (2 × QSFP56) |
| 2U | Supermicro AS-2015CS-TNR | EPYC 9745 | Mellanox MCX653106A-HDAT |

On the MS-01, replacing the thermal paste lowers CPU temperatures noticeably
(this may void the warranty). A used server from a reputable vendor is also a
cost-effective option.
