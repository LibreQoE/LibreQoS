# Peer Coordination

**Version: LibreQoS v3.** Coordinate a group of LibreQoS v3 nodes that can
carry the same circuits so active members divide a circuit's plan ceiling
instead of each shaping to the full plan at once.

## What Peer Coordination Solves

When two or more nodes can carry the same subscriber circuits, each shapes every
circuit to its full plan ceiling by default, so traffic active through more than
one node can exceed the plan. Peer Coordination lets members report active
circuits to each other: while another member is active for a circuit, a node
lowers its local ceiling to an equal share. This is best-effort aggregate
enforcement, not a hard cap. It assumes:

- **Exact circuit IDs:** members match circuits by the exact `circuit_id`
  string; different IDs are different circuits.
- **Compatible ceilings:** matching circuits need compatible plans; if they
  differ, each node divides its own ceiling by the active sender count.
- **Trees:** flat or matching-hierarchy topologies work. Only leaf rate pairs are
  capped; internal nodes, mappings, AQM, and structure stay untouched.
- **Subsets:** a member may carry only some of the group's circuits; a node caps
  only circuits it has and ignores remote rows for unknown circuit IDs.

## How It Works

- **Snapshots (1 s):** each enabled node samples local offered activity from
  bridge analytics (enqueued, not shaped) and sends a snapshot to every peer over
  a TCP full mesh each second; an empty snapshot is a heartbeat (no activity).
- **Authentication:** each accepted connection starts with a fresh HMAC-SHA256
  challenge. The dialer signs the challenge and every snapshot over it;
  wrong-key, tampered, or replayed frames are rejected before decoding.
- **Freshness:** a positive circuit direction is held 3 seconds after its last
  positive report; a peer's whole snapshot expires 4 seconds after its last
  valid report.
- **Broker overlay (2 s):** the bridge broker applies an ephemeral per-leaf
  ceiling cap in memory on its existing 2-second poll, without rewriting the
  topology artifact or override files. Per circuit direction, with local base
  ceiling `R` kbps and `P` fresh active remote peers:

  ```text
  cap = max(1, floor(R / (P + 1)))
  ```

  The local node counts as the `+ 1`, so `N` mutually visible active senders get
  about `R / N` (10,000 kbps becomes 5,000 with one active peer, 3,333 with
  two); with no active peer (`P = 0`) the circuit keeps its full plan. A `0/0`
  pair, the suspend pair `1024/1024`, or a zero ceiling is left untouched;
  download and upload are capped independently.

## Setup

Generate one shared key with `openssl rand -hex 32` and use the same value on
every member; when enabled it must be at least 32 UTF-8 bytes.

In Node Manager, open **Shaping → Peer Coordination**:

- **Enable Peer Coordination:** turn on.
- **Shared Key:** the shared key; stored masked, **Clear** removes it.
- **Peer Addresses:** one IPv4 or IPv6 address per line; list the **other**
  members only, never this node.
- **Port:** TCP port, default `9736`; use the same port on every member.

Then click **Save Changes**, or edit `/etc/libreqos/lqos.conf` directly (node A
`192.0.2.10`, node B `192.0.2.11`):

```toml
# Node A
[peer_coordination]
enabled = true
shared_key = "<same key on both nodes, at least 32 bytes>"
peers = ["192.0.2.11"]
port = 9736
```

```toml
# Node B
[peer_coordination]
enabled = true
shared_key = "<same key on both nodes, at least 32 bytes>"
peers = ["192.0.2.10"]
port = 9736
```

`peers` must be non-empty, duplicate-free, and contain no unspecified address
(`0.0.0.0` or `::`). Each address must be the peer's reachable source address.
`lqosd` reads the section at startup only, so restart it on each member after
changing the configuration:

```bash
sudo systemctl restart libreqos-lqosd
```

Allow inbound TCP on the configured port (default `9736`) from the peer
addresses through the host firewall.

```{important}
Run peer traffic on a private network or VPN. Snapshots are authenticated but
not encrypted. The TCP source IP of each peer must equal one of its configured
peer addresses; NAT, multi-homed source-address changes, or asymmetric routing
break the session.
```

## Circuit Page: "Reserved by peer"

On a circuit's **Queue Dynamics** graph, the red **Reserved by peer** line shows
the portion of this circuit's compiled plan ceiling currently withheld locally
because active peer nodes are carrying the circuit. It is the base ceiling
minus the effective capped ceiling, per direction.

The line appears only while a peer cap reduces the local ceiling and disappears
when no peer reservation remains. It reflects the broker's effective world, not
actual peer throughput, and lags peer activity by the 2-second broker poll plus
the 3- and 4-second hold and expiry windows. When it is visible, another box in
the group is active for that circuit and worth checking.

## Limits and Troubleshooting

- **Convergence:** roughly the 1-second report interval plus up to one
  2-second broker poll, plus normal bridge apply/ACK latency.
- **Join and restart transients:** a new or restarted sender is unknown to peers
  until its first report and the next poll; existing members can briefly use a
  larger cap while it starts sending (transient overshoot). A stopped sender is
  still counted for up to 3 seconds; its snapshot expires after 4 seconds.
- **Partitions:** there is no quorum or lease. If reports stop, peer expiry
  restores each member's full local ceiling, so isolated members can reach up to
  `N × R` in aggregate. Peer Coordination is not a hard aggregate cap.
- **Asymmetric demand:** every active sender keeps its `R / N` share even when
  its demand is lower; unused share is not redistributed.
- **Snapshot bounds:** at most 16,384 rows, 256-byte circuit IDs, and a 1 MiB
  frame budget; larger active sets are truncated after sorting by `circuit_id`.
- **No live reload:** enable, peers, key, and port changes require a
  `libreqos-lqosd` restart.
- **Observe mode:** with `queue_mode = "observe"` the peer runtime is disabled;
  no listener, peers, or caps are created.
- **No wire encryption:** HMAC-SHA256 authenticates members and protects
  integrity only; protect the shared key accordingly.

Troubleshooting commands on a member:

```bash
ss -tn state established '( sport = :9736 or dport = :9736 )'
# or: ss -tn | grep 9736
journalctl -u libreqos-lqosd -n 50 --no-pager
lqos_setup status
```

- **No established sessions:** check peer enablement, addresses, port, firewall,
  and that the peer's source address matches its configured address.
- **Sessions rejected or reset:** check for the same shared key on every member
  (no stray whitespace) and a key of at least 32 bytes.
- **Sessions up, no cap:** no peer has enqueued activity for that circuit,
  circuit IDs or directions differ, or the node runs `queue_mode = "observe"`.

Protocol rationale, bounds, and test inventory are in the repository design
record `docs/peer_coordination.md`.
