# Known limitations

**Version: LibreQoS v3.** The operator-visible limits of the current release.

- **Leaf queues: configured SQM, static CAKE, and dynamic allocation are
  separate.**
  - **Configured SQM.** Each circuit's queue comes from its `sqm_override`, or
    else `[queues] default_sqm` in `lqos.conf` (default `cake diffserv4`). A
    `cake…` value gives a CAKE leaf. `fq_codel` has no v3 dataplane
    implementation: a per-circuit `sqm_override` of `fq_codel` is rewritten to
    `cake` before compile, and a v2 `default_sqm = "fq_codel"` is migrated to
    `cake` (with a backup). `none` or any other non-CAKE value gives a FIFO
    leaf.
  - **Static CAKE (CakeCore).** When every circuit resolves to CAKE, every leaf
    runs CAKE all the time. This is the default.
  - **Mixed or empty trees.** If circuits resolve to different kinds, the
    bridge uses one queue for all of them, set by `LIBREQOS_DPDK_LEAF_QDISC`
    (default CoDel), and logs a warning. Per-circuit queue kinds are not yet
    supported.
  - **Dynamic CAKE allocation is off by default** (`LIBREQOS_DPDK_DYNAMIC_CAKE=1`
    to opt in). It applies only to an all-CAKE tree booted from a transaction:
    idle circuits then hold a FIFO leaf and switch to CAKE when they carry
    traffic. Otherwise the bridge keeps static CAKE and logs a warning.
- **LibreQoS v3 is DPDK-only (AF_XDP is not supported).** The v3 dataplane
  requires DPDK on a supported PCI NIC or modern virtio (`net_virtio`). If a
  NIC has no DPDK PMD, `lqos_setup` may warn about an unfinished compatibility
  fallback (`AF_XDP` / `af_packet`); that path is unsupported and must not be
  used for production.
- **Worker count.** For links above 1070 Mbps, setup picks
  `workers = min(cores − 2, NIC queues, max(shaped ceiling, ceil(link / 250)))`,
  where `link` is the larger of the download and upload rates in Mbps. Core or
  queue limits can hold it below the target; setup warns when they do. Override
  it with `[queues] workers` in `lqos.conf` before first activation.
- **Changing the worker count after activation.** Edit `[queues] workers` in
  `lqos.conf` and restart `libreqos-bridge`. The `libreqos-ports-plan.service`
  oneshot re-renders `/etc/libreqos/bridge.env.d/50-ports.conf` from the
  persisted NIC queue/BDF facts before systemd reads the bridge environment, so
  a bound NIC no longer requires `lqos_setup ports-plan --queues N`. Do not
  hand-edit `50-ports.conf`; use a `60-*.conf` drop-in for a last-resort
  operator override.
- **`bridge.env` is transitional.** Settings are moving into `lqos.conf` and
  `bridge.conf`; `50-*.conf` files under `bridge.env.d/` are generated (custom
  operator drop-ins belong in `60-*.conf`).
- **Throughput depends on the number of active circuits.** Quote throughput
  together with the circuit count and hardware.
- **Rolling back to v2 needs the v2 repository.** Keep `repo.libreqos.com` and
  `libreqos-archive-keyring.gpg` until you no longer need the rollback.
- **On-a-stick trunks** use one dataplane NIC; an inline box needs two supported
  NICs.
- **Unknown-IP tracking:** hosts stay listed for 300 s after they were last
  seen. `clear` does nothing on v3, and the rate column always reads 0 because
  unmatched traffic carries no per-flow counters.
- **NetFlow v9:** the `TCP_FLAGS` and `DST_TOS` fields are always zero, and very
  small flows may be missed.
- **Circuits above 4 Gbps split across workers:** the top-level counters in
  `bridge_leaf_stats_*.json` show one worker's share. Sum
  `worker_stats[].tx_bytes` for the circuit total.
- **IDs above 2^53** need the current WebUI; older links with such IDs do not
  resolve.
