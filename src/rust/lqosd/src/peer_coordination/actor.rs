//! Peer coordination network actor.
//!
//! When enabled outside the observe posture, each node binds one TCP listener
//! on the configured port and dials one persistent outbound connection per
//! configured peer. Outbound
//! connections only send snapshots; accepted inbound connections only receive
//! them. One shared cadence producer samples and prepares the active rows once
//! per interval, publishing the latest snapshot through a watch channel shared
//! by every sender; senders send a complete snapshot on each cadence tick,
//! including an empty heartbeat.
//!
//! Connections reconnect with capped exponential backoff. Every connection
//! begins with a fresh signed challenge, every snapshot is authenticated before
//! CBOR decoding, and all frame/row/session/connection bounds are enforced.

use super::allocation::{PeerActivity, ReceiveRejection};
use super::protocol::{
    self, ProtocolError, SequenceGuard, Snapshot, SnapshotRow, PROTOCOL_VERSION,
};
use lqos_config::PeerCoordinationConfig;
use std::collections::HashSet;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};
use thiserror::Error;
use tokio::io::AsyncWrite;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Semaphore, watch};
use tracing::{debug, warn};

/// Maximum concurrent accepted inbound connections handled at once.
const MAX_CONCURRENT_INBOUND: usize = 64;
/// Default interval between snapshot sends.
const DEFAULT_SEND_INTERVAL: Duration = Duration::from_secs(1);
/// Default TCP connect timeout.
const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
/// Default handshake (challenge) timeout.
const DEFAULT_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);
/// Default inbound snapshot read timeout (several missed send intervals).
const DEFAULT_READ_TIMEOUT: Duration = Duration::from_secs(5);
/// Default outbound frame write timeout.
const DEFAULT_WRITE_TIMEOUT: Duration = Duration::from_secs(5);
/// Initial reconnection backoff.
const DEFAULT_BACKOFF_INITIAL: Duration = Duration::from_millis(500);
/// Maximum reconnection backoff.
const DEFAULT_BACKOFF_MAX: Duration = Duration::from_secs(30);

/// Errors from constructing or binding the peer coordination runtime.
#[derive(Debug, Error)]
pub(crate) enum PeerCoordinationError {
    /// The configuration failed semantic validation.
    #[error("invalid peer coordination configuration: {0}")]
    InvalidConfig(String),
    /// Binding the listener socket failed.
    #[error("unable to bind peer coordination listener at {addr}: {source}")]
    Bind {
        /// Address the listener attempted to bind.
        addr: SocketAddr,
        /// Underlying bind error.
        #[source]
        source: std::io::Error,
    },
    /// Reading the bound listener address failed.
    #[error("unable to read peer coordination listener address: {0}")]
    LocalAddr(#[source] std::io::Error),
}

/// Network timings for the peer actor (overridable in tests).
#[derive(Clone, Debug)]
pub(crate) struct PeerTimings {
    /// Interval between full snapshot sends.
    pub send_interval: Duration,
    /// TCP connect timeout.
    pub connect_timeout: Duration,
    /// Challenge handshake timeout.
    pub handshake_timeout: Duration,
    /// Inbound read timeout between snapshots.
    pub read_timeout: Duration,
    /// Outbound write timeout.
    pub write_timeout: Duration,
    /// Initial reconnect backoff.
    pub backoff_initial: Duration,
    /// Capped reconnect backoff.
    pub backoff_max: Duration,
}

impl Default for PeerTimings {
    fn default() -> Self {
        Self {
            send_interval: DEFAULT_SEND_INTERVAL,
            connect_timeout: DEFAULT_CONNECT_TIMEOUT,
            handshake_timeout: DEFAULT_HANDSHAKE_TIMEOUT,
            read_timeout: DEFAULT_READ_TIMEOUT,
            write_timeout: DEFAULT_WRITE_TIMEOUT,
            backoff_initial: DEFAULT_BACKOFF_INITIAL,
            backoff_max: DEFAULT_BACKOFF_MAX,
        }
    }
}

/// Supplies the already prepared active rows for one outgoing snapshot tick.
///
/// The producer calls this once per cadence and shares the prepared rows across
/// every sender; implementations must return rows sorted and bounded for the
/// wire (the production source runs `allocation::prepare_snapshot_rows`).
pub(crate) type RowSource = Arc<dyn Fn() -> Vec<SnapshotRow> + Send + Sync>;

/// The latest prepared snapshot rows shared by the cadence producer and every
/// sender task.
type SharedRows = Arc<Vec<SnapshotRow>>;

/// Settings shared by the listener and per-peer sender tasks.
pub(crate) struct PeerSettings {
    /// Listener bind address.
    pub bind_addr: SocketAddr,
    /// Outbound peer addresses.
    pub peers: Vec<SocketAddr>,
    /// Shared cluster key bytes.
    pub shared_key: Arc<[u8]>,
    /// Network timing overrides.
    pub timings: PeerTimings,
    /// Maximum concurrent inbound connections.
    pub max_concurrent_inbound: usize,
    /// Active-row source sampled each send tick.
    pub row_source: RowSource,
    /// Random per-process boot identity.
    pub boot_id: u64,
}

/// Built peer coordination state: shared activity view plus unscheduled
/// network settings. Constructed before the broker, spawned inside the tokio
/// runtime.
pub(crate) struct PeerCoordinationRuntime {
    settings: PeerSettings,
    activity: Arc<PeerActivity>,
}

impl PeerCoordinationRuntime {
    /// Validates `config` and builds the runtime state without opening sockets,
    /// spawning tasks, or sampling analytics.
    pub(crate) fn from_config(config: &PeerCoordinationConfig) -> Result<Self, PeerCoordinationError> {
        config
            .validate()
            .map_err(PeerCoordinationError::InvalidConfig)?;
        let normalized_peers: Vec<IpAddr> = config
            .peers
            .iter()
            .map(|peer| protocol::normalize_ip(*peer))
            .collect();
        let bind_ip = if normalized_peers.iter().any(|peer| peer.is_ipv6()) {
            IpAddr::V6(Ipv6Addr::UNSPECIFIED)
        } else {
            IpAddr::V4(Ipv4Addr::UNSPECIFIED)
        };
        let bind_addr = SocketAddr::new(bind_ip, config.port);
        let peers = normalized_peers
            .into_iter()
            .map(|peer| SocketAddr::new(peer, config.port))
            .collect();
        let settings = PeerSettings {
            bind_addr,
            peers,
            shared_key: Arc::from(config.shared_key.as_bytes()),
            timings: PeerTimings::default(),
            max_concurrent_inbound: MAX_CONCURRENT_INBOUND,
            row_source: Arc::new(|| super::allocation::sample_local_rows(Instant::now())),
            boot_id: protocol::random_boot_id(),
        };
        Ok(Self {
            settings,
            activity: Arc::new(PeerActivity::new()),
        })
    }

    /// Returns the shared activity view the broker reads.
    pub(crate) fn activity(&self) -> Arc<PeerActivity> {
        Arc::clone(&self.activity)
    }
}

/// Handles for the spawned peer actor tasks.
pub(crate) struct PeerTasks {
    listener_addr: SocketAddr,
    tasks: Vec<tokio::task::JoinHandle<()>>,
}

impl PeerTasks {
    /// Local address the listener bound.
    pub(crate) fn listener_addr(&self) -> SocketAddr {
        self.listener_addr
    }

    /// Aborts every listener and sender task.
    pub(crate) fn abort(&self) {
        for task in &self.tasks {
            task.abort();
        }
    }

    /// Number of spawned tasks (listener, shared row producer, and one sender
    /// per configured peer).
    #[cfg(test)]
    pub(crate) fn task_count(&self) -> usize {
        self.tasks.len()
    }
}

/// Binds the configured listener on the current Tokio runtime and spawns the
/// listener plus one sender task per configured peer.
///
/// Side effects: binds a TCP socket and spawns background Tokio tasks.
pub(crate) async fn spawn_tasks(
    runtime: PeerCoordinationRuntime,
) -> Result<PeerTasks, PeerCoordinationError> {
    let bind_addr = runtime.settings.bind_addr;
    let listener = TcpListener::bind(bind_addr)
        .await
        .map_err(|source| PeerCoordinationError::Bind { addr: bind_addr, source })?;
    spawn_with_listener(listener, runtime.settings, runtime.activity)
}

/// Spawns the actor around an already-bound listener (used by tests to bind
/// ephemeral ports before building peer addresses).
///
/// The shared row producer is seeded immediately with one sampled snapshot,
/// then publishes a fresh snapshot every `send_interval`; senders share the
/// latest value through a Tokio watch channel (latest wins, no queued history).
///
/// Side effects: samples the row source once, then spawns the listener, row
/// producer, and per-peer sender tasks on the current runtime.
pub(crate) fn spawn_with_listener(
    listener: TcpListener,
    settings: PeerSettings,
    activity: Arc<PeerActivity>,
) -> Result<PeerTasks, PeerCoordinationError> {
    let listener_addr = listener.local_addr().map_err(PeerCoordinationError::LocalAddr)?;
    let settings = Arc::new(settings);
    let peer_ips: Arc<HashSet<IpAddr>> = Arc::new(
        settings
            .peers
            .iter()
            .map(|peer| protocol::normalize_ip(peer.ip()))
            .collect(),
    );
    let initial_rows = sample_rows(&settings);
    let (rows_tx, rows_rx) = watch::channel(initial_rows);
    let mut tasks = Vec::with_capacity(settings.peers.len() + 2);
    tasks.push(tokio::spawn(listener_loop(
        listener,
        Arc::clone(&settings),
        Arc::clone(&activity),
        Arc::clone(&peer_ips),
    )));
    tasks.push(tokio::spawn(row_producer_loop(
        Arc::clone(&settings),
        rows_tx,
    )));
    for peer_addr in settings.peers.clone() {
        let settings = Arc::clone(&settings);
        tasks.push(tokio::spawn(sender_loop(
            peer_addr,
            settings,
            rows_rx.clone(),
        )));
    }
    Ok(PeerTasks {
        listener_addr,
        tasks,
    })
}

/// Samples and prepares one outgoing snapshot's active rows.
fn sample_rows(settings: &PeerSettings) -> SharedRows {
    Arc::new((settings.row_source)())
}

/// Publishes a fresh prepared row snapshot every `send_interval`.
///
/// The watch channel retains only the latest value, so a slower sender reads
/// the newest snapshot instead of replaying queued older ones.
///
/// Side effects: calls the configured row source and updates the shared watch
/// channel until the task is aborted with its [`PeerTasks`] owner.
async fn row_producer_loop(settings: Arc<PeerSettings>, rows_tx: watch::Sender<SharedRows>) {
    let period = settings.timings.send_interval;
    let mut ticker = tokio::time::interval_at(tokio::time::Instant::now() + period, period);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        ticker.tick().await;
        rows_tx.send_replace(sample_rows(&settings));
    }
}

async fn listener_loop(
    listener: TcpListener,
    settings: Arc<PeerSettings>,
    activity: Arc<PeerActivity>,
    peer_ips: Arc<HashSet<IpAddr>>,
) {
    let permits = Arc::new(Semaphore::new(settings.max_concurrent_inbound.max(1)));
    let next_session_id = AtomicU64::new(1);
    loop {
        let (stream, remote_addr) = match listener.accept().await {
            Ok(accepted) => accepted,
            Err(error) => {
                warn!(error = %error, "peer coordination listener accept failed");
                tokio::time::sleep(Duration::from_millis(100)).await;
                continue;
            }
        };
        let remote_ip = protocol::normalize_ip(remote_addr.ip());
        if !peer_ips.contains(&remote_ip) {
            warn!(
                peer = %remote_ip,
                "peer coordination dropped inbound connection from unconfigured source"
            );
            drop(stream);
            continue;
        }
        let Ok(permit) = Arc::clone(&permits).try_acquire_owned() else {
            warn!(
                peer = %remote_ip,
                "peer coordination dropped inbound connection: concurrency limit reached"
            );
            drop(stream);
            continue;
        };
        let session_id = next_session_id.fetch_add(1, Ordering::Relaxed);
        let connection_settings = Arc::clone(&settings);
        let connection_activity = Arc::clone(&activity);
        let connection_peers = Arc::clone(&peer_ips);
        tokio::spawn(async move {
            let _permit = permit;
            handle_inbound(
                stream,
                remote_ip,
                session_id,
                connection_settings,
                connection_activity,
                connection_peers,
            )
            .await;
        });
    }
}

async fn handle_inbound(
    mut stream: TcpStream,
    remote_ip: IpAddr,
    session_id: u64,
    settings: Arc<PeerSettings>,
    activity: Arc<PeerActivity>,
    peer_ips: Arc<HashSet<IpAddr>>,
) {
    let challenge = protocol::random_challenge();
    let challenge_body = match protocol::encode_challenge(&settings.shared_key, &challenge) {
        Ok(body) => body,
        Err(error) => {
            warn!(peer = %remote_ip, error = %error, "peer coordination could not encode challenge");
            return;
        }
    };
    if let Err(error) = write_framed_timed(
        &mut stream,
        &challenge_body,
        settings.timings.write_timeout,
        "challenge write",
    )
    .await
    {
        debug!(peer = %remote_ip, error = %error, "peer coordination challenge write failed");
        return;
    }
    let mut sequences = SequenceGuard::new();
    let mut first_frame = true;
    loop {
        let read_timeout = if first_frame {
            settings.timings.handshake_timeout
        } else {
            settings.timings.read_timeout
        };
        let body = match tokio::time::timeout(
            read_timeout,
            protocol::read_framed(&mut stream),
        )
        .await
        {
            Ok(Ok(body)) => body,
            Ok(Err(error)) => {
                debug!(peer = %remote_ip, error = %error, "peer coordination inbound connection closed");
                return;
            }
            Err(_) => {
                debug!(peer = %remote_ip, "peer coordination inbound read timed out");
                return;
            }
        };
        first_frame = false;
        let snapshot = match protocol::decode_snapshot(&settings.shared_key, &challenge, &body) {
            Ok(snapshot) => snapshot,
            Err(error) => {
                warn!(
                    peer = %remote_ip,
                    error = %error,
                    "peer coordination dropped inbound frame that failed validation"
                );
                return;
            }
        };
        if let Err(error) = protocol::validate_sender(snapshot.sender_ip, remote_ip, &peer_ips) {
            warn!(
                peer = %remote_ip,
                error = %error,
                "peer coordination dropped inbound snapshot with mismatched source"
            );
            return;
        }
        if let Err(error) = sequences.accept(snapshot.seq) {
            warn!(
                peer = %remote_ip,
                error = %error,
                "peer coordination dropped inbound snapshot with non-increasing sequence"
            );
            return;
        }
        let now = Instant::now();
        // Session promotion happens under the receiver write lock only after
        // HMAC, sender, version, and per-stream sequence validation.
        if let Err(error) = activity.apply_report(remote_ip, session_id, &snapshot, now) {
            match error {
                ReceiveRejection::StaleSession => debug!(
                    peer = %remote_ip,
                    "peer coordination closed superseded inbound session"
                ),
                other => warn!(
                    peer = %remote_ip,
                    error = %other,
                    "peer coordination rejected inbound snapshot"
                ),
            }
            return;
        }
    }
}

async fn sender_loop(
    peer_addr: SocketAddr,
    settings: Arc<PeerSettings>,
    mut rows_rx: watch::Receiver<SharedRows>,
) {
    let mut sequence = 0u64;
    let mut backoff = settings.timings.backoff_initial;
    loop {
        let mut sent_any = false;
        if let Err(error) = run_outbound_connection(
            peer_addr,
            &settings,
            &mut rows_rx,
            &mut sequence,
            &mut sent_any,
        )
        .await
        {
            if matches!(error, ProtocolError::Io(_)) {
                debug!(peer = %peer_addr, error = %error, "peer coordination outbound connection ended");
            } else {
                warn!(
                    peer = %peer_addr,
                    error = %error,
                    "peer coordination outbound connection rejected"
                );
            }
        }
        backoff = next_backoff(backoff, sent_any, &settings.timings);
        tokio::time::sleep(backoff).await;
    }
}

/// Returns the next reconnect delay after an outbound connection attempt.
///
/// A connection that sent a snapshot resets the delay to the configured
/// initial backoff; a failure doubles the current delay up to the cap.
fn next_backoff(backoff: Duration, sent_any: bool, timings: &PeerTimings) -> Duration {
    if sent_any {
        timings.backoff_initial
    } else {
        backoff
            .saturating_mul(2)
            .min(timings.backoff_max)
    }
}

fn timeout_error(operation: &'static str) -> ProtocolError {
    ProtocolError::Io(std::io::Error::new(
        std::io::ErrorKind::TimedOut,
        format!("peer coordination {operation} timed out"),
    ))
}

/// Writes one framed body with a bounded timeout and operation label.
async fn write_framed_timed<W: AsyncWrite + Unpin>(
    writer: &mut W,
    body: &[u8],
    timeout: Duration,
    operation: &'static str,
) -> Result<(), ProtocolError> {
    tokio::time::timeout(timeout, protocol::write_framed(writer, body))
        .await
        .map_err(|_| timeout_error(operation))?
}

async fn run_outbound_connection(
    peer_addr: SocketAddr,
    settings: &PeerSettings,
    rows_rx: &mut watch::Receiver<SharedRows>,
    sequence: &mut u64,
    sent_any: &mut bool,
) -> Result<(), ProtocolError> {
    let mut stream = tokio::time::timeout(
        settings.timings.connect_timeout,
        TcpStream::connect(peer_addr),
    )
    .await
    .map_err(|_| timeout_error("connect"))??;
    let challenge_body = tokio::time::timeout(
        settings.timings.handshake_timeout,
        protocol::read_framed(&mut stream),
    )
    .await
    .map_err(|_| timeout_error("challenge read"))??;
    let challenge = protocol::decode_challenge(&settings.shared_key, &challenge_body)?;
    let sender_ip = protocol::normalize_ip(stream.local_addr()?.ip());
    loop {
        let rows = {
            let latest = rows_rx.borrow_and_update();
            Arc::clone(&latest)
        };
        *sequence = sequence.wrapping_add(1);
        let snapshot = Snapshot {
            version: PROTOCOL_VERSION,
            sender_ip,
            boot_id: settings.boot_id,
            seq: *sequence,
            timestamp_ms: protocol::now_unix_millis(),
            rows: (*rows).clone(),
        };
        let body = protocol::encode_snapshot_fitted(&settings.shared_key, &challenge, &snapshot)?;
        write_framed_timed(
            &mut stream,
            &body,
            settings.timings.write_timeout,
            "snapshot write",
        )
        .await?;
        *sent_any = true;
        if rows_rx.changed().await.is_err() {
            return Err(ProtocolError::Io(std::io::Error::new(
                std::io::ErrorKind::BrokenPipe,
                "peer coordination row producer stopped",
            )));
        }
    }
}

impl Drop for PeerTasks {
    fn drop(&mut self) {
        self.abort();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::peer_coordination::allocation::Direction;
    use std::sync::atomic::AtomicUsize;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    const KEY_A: &[u8] = b"0123456789abcdef0123456789abcdef";
    const KEY_B: &[u8] = b"fedcba9876543210fedcba9876543210";

    fn test_timings() -> PeerTimings {
        PeerTimings {
            send_interval: Duration::from_millis(20),
            connect_timeout: Duration::from_millis(150),
            handshake_timeout: Duration::from_millis(150),
            read_timeout: Duration::from_millis(400),
            write_timeout: Duration::from_millis(200),
            backoff_initial: Duration::from_millis(20),
            backoff_max: Duration::from_millis(80),
        }
    }

    fn test_settings(
        peers: Vec<SocketAddr>,
        key: &[u8],
        rows: RowSource,
        boot_id: u64,
    ) -> PeerSettings {
        PeerSettings {
            bind_addr: "127.0.0.1:0".parse().expect("test bind addr"),
            peers,
            shared_key: Arc::from(key),
            timings: test_timings(),
            max_concurrent_inbound: 16,
            row_source: rows,
            boot_id,
        }
    }

    fn empty_rows() -> RowSource {
        Arc::new(Vec::new)
    }

    fn static_rows(rows: Vec<SnapshotRow>) -> RowSource {
        Arc::new(move || rows.clone())
    }

    async fn wait_until(mut condition: impl FnMut() -> bool, timeout: Duration) -> bool {
        let deadline = std::time::Instant::now() + timeout;
        while std::time::Instant::now() < deadline {
            if condition() {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        condition()
    }

    async fn read_challenge(stream: &mut TcpStream, key: &[u8]) -> [u8; 32] {
        let body = tokio::time::timeout(Duration::from_secs(1), protocol::read_framed(stream))
            .await
            .expect("challenge read timeout")
            .expect("challenge frame");
        protocol::decode_challenge(key, &body).expect("challenge decode")
    }

    fn snapshot(
        seq: u64,
        sender_ip: &str,
        rows: Vec<SnapshotRow>,
    ) -> Snapshot {
        Snapshot {
            version: PROTOCOL_VERSION,
            sender_ip: sender_ip.parse().expect("test sender ip"),
            boot_id: 7,
            seq,
            timestamp_ms: 1,
            rows,
        }
    }

    async fn send_snapshot(
        stream: &mut TcpStream,
        key: &[u8],
        challenge: &[u8; 32],
        snapshot: &Snapshot,
    ) -> Result<(), ProtocolError> {
        let body = protocol::encode_snapshot(key, challenge, snapshot)?;
        protocol::write_framed(stream, &body).await
    }

    async fn accept_and_read_snapshot(
        listener: TcpListener,
        key: &[u8],
        challenge_seed: u8,
    ) -> Snapshot {
        let (mut stream, _) = tokio::time::timeout(Duration::from_secs(2), listener.accept())
            .await
            .expect("accept bounded")
            .expect("accept");
        let challenge = [challenge_seed; 32];
        let challenge_body =
            protocol::encode_challenge(key, &challenge).expect("encode challenge");
        tokio::time::timeout(
            Duration::from_secs(2),
            protocol::write_framed(&mut stream, &challenge_body),
        )
        .await
        .expect("challenge write bounded")
        .expect("challenge write");
        let frame = tokio::time::timeout(Duration::from_secs(2), protocol::read_framed(&mut stream))
            .await
            .expect("snapshot read bounded")
            .expect("snapshot frame");
        protocol::decode_snapshot(key, &challenge, &frame).expect("decode snapshot")
    }

    async fn expect_closed(stream: &mut TcpStream) {
        let mut byte = [0u8; 1];
        let read_result = tokio::time::timeout(Duration::from_secs(2), stream.read(&mut byte)).await;
        assert!(
            matches!(read_result, Ok(Ok(0)) | Ok(Err(_))),
            "listener should close the rejected connection, got {read_result:?}"
        );
    }

    #[test]
    fn runtime_gate_skips_disabled_and_observe_and_normalizes_mapped_peers() {
        let disabled = PeerCoordinationConfig::default();
        assert!(
            super::super::runtime_from_optional_config(&disabled, false)
                .expect("disabled config is inert")
                .is_none(),
            "a disabled config allocates no runtime state"
        );
        let enabled = PeerCoordinationConfig {
            enabled: true,
            shared_key: String::from_utf8(KEY_A.to_vec()).expect("utf8 key"),
            peers: vec![
                "192.0.2.10".parse().expect("v4 peer"),
                "2001:db8::10".parse().expect("v6 peer"),
            ],
            port: 9736,
        };
        assert!(
            super::super::runtime_from_optional_config(&enabled, true)
                .expect("observe posture is inert")
                .is_none(),
            "queue_mode=observe builds no runtime matching the inert broker"
        );
        let invalid_enabled = PeerCoordinationConfig {
            enabled: true,
            shared_key: "short".to_string(),
            peers: Vec::new(),
            port: 0,
        };
        assert!(
            super::super::runtime_from_optional_config(&invalid_enabled, true)
                .expect("observe skips construction and validation")
                .is_none()
        );
        assert!(matches!(
            PeerCoordinationRuntime::from_config(&invalid_enabled),
            Err(PeerCoordinationError::InvalidConfig(_))
        ));

        let runtime = super::super::runtime_from_optional_config(&enabled, false)
            .expect("active runtime builds")
            .expect("enabled active config yields a runtime");
        assert_eq!(
            runtime.settings.bind_addr,
            "[::]:9736".parse::<SocketAddr>().expect("v6 unspecified address"),
            "an IPv6 peer selects the IPv6 wildcard listener"
        );
        assert_eq!(
            runtime.settings.peers,
            vec![
                "192.0.2.10:9736".parse::<SocketAddr>().expect("v4 peer addr"),
                "[2001:db8::10]:9736".parse::<SocketAddr>().expect("v6 peer addr"),
            ]
        );
        assert_eq!(runtime.settings.timings.send_interval, Duration::from_secs(1));

        let mapped = PeerCoordinationConfig {
            peers: vec!["::ffff:192.0.2.10".parse().expect("mapped peer")],
            port: 9737,
            ..enabled
        };
        let runtime = super::super::runtime_from_optional_config(&mapped, false)
            .expect("mapped runtime builds")
            .expect("mapped-only config yields a runtime");
        assert_eq!(
            runtime.settings.bind_addr,
            "0.0.0.0:9737".parse::<SocketAddr>().expect("v4 unspecified address"),
            "a mapped IPv4 peer selects the IPv4 wildcard listener"
        );
        assert_eq!(
            runtime.settings.peers,
            vec!["192.0.2.10:9737".parse::<SocketAddr>().expect("normalized v4 dial addr")],
            "dial addresses are normalized before bind-family selection"
        );
    }

    #[tokio::test]
    async fn loopback_two_nodes_exchange_authenticated_snapshots() {
        let listener_a = TcpListener::bind("127.0.0.1:0").await.expect("bind a");
        let addr_a = listener_a.local_addr().expect("addr a");
        let listener_b = TcpListener::bind("127.0.0.1:0").await.expect("bind b");
        let addr_b = listener_b.local_addr().expect("addr b");
        let activity_a = Arc::new(PeerActivity::new());
        let activity_b = Arc::new(PeerActivity::new());
        let rows_a = static_rows(vec![SnapshotRow {
            circuit_id: "circuit-a".to_string(),
            down_kbps: 12_500,
            up_kbps: 0,
        }]);
        let rows_b = static_rows(vec![SnapshotRow {
            circuit_id: "circuit-b".to_string(),
            down_kbps: 0,
            up_kbps: 8_000,
        }]);
        let tasks_a = spawn_with_listener(
            listener_a,
            test_settings(vec![addr_b], KEY_A, rows_a, 101),
            Arc::clone(&activity_a),
        )
        .expect("spawn a");
        let tasks_b = spawn_with_listener(
            listener_b,
            test_settings(vec![addr_a], KEY_A, rows_b, 202),
            Arc::clone(&activity_b),
        )
        .expect("spawn b");
        assert_eq!(tasks_a.task_count(), 3);
        let exchanged = wait_until(
            || {
                let now = Instant::now();
                activity_a.active_peer_count("circuit-b", Direction::Up, now) == 1
                    && activity_b.active_peer_count("circuit-a", Direction::Down, now) == 1
            },
            Duration::from_secs(3),
        )
        .await;
        assert!(exchanged, "both nodes should receive the peer's active snapshot");
        let now = Instant::now();
        assert_eq!(
            activity_a.active_peer_count("circuit-a", Direction::Down, now),
            0,
            "a node does not receive its own outbound snapshot"
        );
        assert_eq!(
            activity_b.active_peer_count("circuit-b", Direction::Up, now),
            0
        );
        tasks_a.abort();
        tasks_b.abort();
    }

    #[tokio::test]
    async fn loopback_wrong_key_never_exchanges_activity() {
        let listener_a = TcpListener::bind("127.0.0.1:0").await.expect("bind a");
        let addr_a = listener_a.local_addr().expect("addr a");
        let listener_b = TcpListener::bind("127.0.0.1:0").await.expect("bind b");
        let addr_b = listener_b.local_addr().expect("addr b");
        let activity_a = Arc::new(PeerActivity::new());
        let activity_b = Arc::new(PeerActivity::new());
        let rows_a = static_rows(vec![SnapshotRow {
            circuit_id: "c1".to_string(),
            down_kbps: 1_000,
            up_kbps: 0,
        }]);
        let rows_b = static_rows(vec![SnapshotRow {
            circuit_id: "c1".to_string(),
            down_kbps: 1_000,
            up_kbps: 0,
        }]);
        let tasks_a = spawn_with_listener(
            listener_a,
            test_settings(vec![addr_b], KEY_A, rows_a, 1),
            Arc::clone(&activity_a),
        )
        .expect("spawn a");
        let tasks_b = spawn_with_listener(
            listener_b,
            test_settings(vec![addr_a], KEY_B, rows_b, 2),
            Arc::clone(&activity_b),
        )
        .expect("spawn b");
        tokio::time::sleep(Duration::from_millis(250)).await;
        let now = Instant::now();
        assert_eq!(activity_a.active_peer_count("c1", Direction::Down, now), 0);
        assert_eq!(activity_b.active_peer_count("c1", Direction::Down, now), 0);
        tasks_a.abort();
        tasks_b.abort();
    }

    #[tokio::test]
    async fn loopback_listener_rejects_bad_frames_sources_sequences_and_stale_sessions() {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        // A peer address with the loopback IP keeps 127.0.0.1 configured for
        // inbound validation; the unrelated port absorbs the node's own sender
        // (which is irrelevant to this inbound-only test).
        let dummy = TcpListener::bind("127.0.0.1:0").await.expect("bind dummy");
        let dummy_addr = dummy.local_addr().expect("dummy addr");
        let activity = Arc::new(PeerActivity::new());
        let tasks = spawn_with_listener(
            listener,
            test_settings(vec![dummy_addr], KEY_A, empty_rows(), 9),
            Arc::clone(&activity),
        )
        .expect("spawn");
        let timings = test_timings();

        // Valid snapshot is accepted.
        let mut valid = TcpStream::connect(addr).await.expect("connect valid");
        let challenge = read_challenge(&mut valid, KEY_A).await;
        send_snapshot(
            &mut valid,
            KEY_A,
            &challenge,
            &snapshot(
                1,
                "127.0.0.1",
                vec![SnapshotRow {
                    circuit_id: "c-valid".to_string(),
                    down_kbps: 1_000,
                    up_kbps: 0,
                }],
            ),
        )
        .await
        .expect("send valid");
        assert!(
            wait_until(
                || activity.active_peer_count("c-valid", Direction::Down, Instant::now()) == 1,
                Duration::from_secs(2),
            )
            .await,
            "valid snapshot should be applied"
        );

        // Wrong sender IP on the authenticated payload drops the connection.
        let mut wrong_sender = TcpStream::connect(addr).await.expect("connect wrong sender");
        let challenge = read_challenge(&mut wrong_sender, KEY_A).await;
        send_snapshot(
            &mut wrong_sender,
            KEY_A,
            &challenge,
            &snapshot(
                1,
                "127.0.0.2",
                vec![SnapshotRow {
                    circuit_id: "c-wrong-source".to_string(),
                    down_kbps: 1_000,
                    up_kbps: 0,
                }],
            ),
        )
        .await
        .expect("send wrong sender");
        expect_closed(&mut wrong_sender).await;
        assert_eq!(
            activity.active_peer_count("c-wrong-source", Direction::Down, Instant::now()),
            0
        );

        // Wrong key fails authentication before decode and closes the stream.
        let mut wrong_key = TcpStream::connect(addr).await.expect("connect wrong key");
        let challenge = read_challenge(&mut wrong_key, KEY_A).await;
        send_snapshot(
            &mut wrong_key,
            KEY_B,
            &challenge,
            &snapshot(
                1,
                "127.0.0.1",
                vec![SnapshotRow {
                    circuit_id: "c-wrong-key".to_string(),
                    down_kbps: 1_000,
                    up_kbps: 0,
                }],
            ),
        )
        .await
        .expect("send wrong key");
        expect_closed(&mut wrong_key).await;
        assert_eq!(
            activity.active_peer_count("c-wrong-key", Direction::Down, Instant::now()),
            0
        );

        // Duplicate/decreasing sequence is rejected and closes the stream.
        let mut seq_stream = TcpStream::connect(addr).await.expect("connect seq");
        let challenge = read_challenge(&mut seq_stream, KEY_A).await;
        send_snapshot(
            &mut seq_stream,
            KEY_A,
            &challenge,
            &snapshot(
                5,
                "127.0.0.1",
                vec![SnapshotRow {
                    circuit_id: "c-seq-five".to_string(),
                    down_kbps: 1_000,
                    up_kbps: 0,
                }],
            ),
        )
        .await
        .expect("send seq five");
        assert!(
            wait_until(
                || activity.active_peer_count("c-seq-five", Direction::Down, Instant::now()) == 1,
                Duration::from_secs(2),
            )
            .await
        );
        send_snapshot(
            &mut seq_stream,
            KEY_A,
            &challenge,
            &snapshot(
                5,
                "127.0.0.1",
                vec![SnapshotRow {
                    circuit_id: "c-seq-duplicate".to_string(),
                    down_kbps: 1_000,
                    up_kbps: 0,
                }],
            ),
        )
        .await
        .expect("send duplicate seq");
        expect_closed(&mut seq_stream).await;
        assert_eq!(
            activity.active_peer_count("c-seq-duplicate", Direction::Down, Instant::now()),
            0
        );

        // Oversized frame declaration is rejected without a body.
        let mut oversized = TcpStream::connect(addr).await.expect("connect oversized");
        let _challenge = read_challenge(&mut oversized, KEY_A).await;
        let length = u32::try_from(protocol::MAX_FRAME_BYTES + 1).expect("fits u32");
        oversized
            .write_all(&length.to_be_bytes())
            .await
            .expect("write oversized header");
        oversized.flush().await.expect("flush oversized");
        expect_closed(&mut oversized).await;

        // Accept-order session ids gate supersession, but only after the report
        // authenticates: the newer stream promotes first; the older stream is
        // then rejected and closed.
        let mut older = TcpStream::connect(addr).await.expect("connect older");
        let older_challenge = read_challenge(&mut older, KEY_A).await;
        let mut newer = TcpStream::connect(addr).await.expect("connect newer");
        let newer_challenge = read_challenge(&mut newer, KEY_A).await;
        send_snapshot(
            &mut newer,
            KEY_A,
            &newer_challenge,
            &snapshot(
                6,
                "127.0.0.1",
                vec![SnapshotRow {
                    circuit_id: "c-new-session".to_string(),
                    down_kbps: 1_000,
                    up_kbps: 0,
                }],
            ),
        )
        .await
        .expect("send newer session");
        assert!(
            wait_until(
                || activity.active_peer_count("c-new-session", Direction::Down, Instant::now()) == 1,
                Duration::from_secs(2),
            )
            .await,
            "the latest authenticated session applies snapshots"
        );
        send_snapshot(
            &mut older,
            KEY_A,
            &older_challenge,
            &snapshot(
                7,
                "127.0.0.1",
                vec![SnapshotRow {
                    circuit_id: "c-stale-session".to_string(),
                    down_kbps: 1_000,
                    up_kbps: 0,
                }],
            ),
        )
        .await
        .expect("send older session");
        expect_closed(&mut older).await;
        assert_eq!(
            activity.active_peer_count("c-stale-session", Direction::Down, Instant::now()),
            0,
            "a superseded session cannot mutate receiver state"
        );

        // Keep the timing variable referenced so test timing changes stay local.
        assert!(timings.read_timeout > Duration::ZERO);
        tasks.abort();
    }

    async fn spawn_inbound_node() -> (SocketAddr, Arc<PeerActivity>, PeerTasks, TcpListener) {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind listener");
        let addr = listener.local_addr().expect("listener addr");
        let dummy = TcpListener::bind("127.0.0.1:0").await.expect("bind dummy peer");
        let dummy_addr = dummy.local_addr().expect("dummy peer addr");
        let activity = Arc::new(PeerActivity::new());
        let tasks = spawn_with_listener(
            listener,
            test_settings(vec![dummy_addr], KEY_A, empty_rows(), 9),
            Arc::clone(&activity),
        )
        .expect("spawn inbound node");
        (addr, activity, tasks, dummy)
    }

    async fn establish_live_session(
        addr: SocketAddr,
        activity: &PeerActivity,
    ) -> (TcpStream, [u8; 32]) {
        let mut live = TcpStream::connect(addr).await.expect("connect live");
        let live_challenge = read_challenge(&mut live, KEY_A).await;
        send_snapshot(
            &mut live,
            KEY_A,
            &live_challenge,
            &snapshot(
                1,
                "127.0.0.1",
                vec![SnapshotRow {
                    circuit_id: "c-live".to_string(),
                    down_kbps: 1_000,
                    up_kbps: 0,
                }],
            ),
        )
        .await
        .expect("send live");
        assert!(
            wait_until(
                || activity.active_peer_count("c-live", Direction::Down, Instant::now()) == 1,
                Duration::from_secs(2),
            )
            .await
        );
        (live, live_challenge)
    }

    #[tokio::test]
    async fn unauthenticated_contender_cannot_supersede_a_live_session() {
        let (addr, activity, tasks, _dummy) = spawn_inbound_node().await;
        let (mut live, live_challenge) = establish_live_session(addr, &activity).await;

        // The contender gets a higher accept-order session id but fails HMAC,
        // so it must not promote or supersede the live session.
        let mut contender = TcpStream::connect(addr).await.expect("connect contender");
        let contender_challenge = read_challenge(&mut contender, KEY_A).await;
        send_snapshot(
            &mut contender,
            KEY_B,
            &contender_challenge,
            &snapshot(
                1,
                "127.0.0.1",
                vec![SnapshotRow {
                    circuit_id: "c-contender".to_string(),
                    down_kbps: 1_000,
                    up_kbps: 0,
                }],
            ),
        )
        .await
        .expect("send unauthenticated contender");
        expect_closed(&mut contender).await;
        assert_eq!(
            activity.active_peer_count("c-contender", Direction::Down, Instant::now()),
            0
        );

        send_snapshot(
            &mut live,
            KEY_A,
            &live_challenge,
            &snapshot(
                2,
                "127.0.0.1",
                vec![SnapshotRow {
                    circuit_id: "c-live-next".to_string(),
                    down_kbps: 1_000,
                    up_kbps: 0,
                }],
            ),
        )
        .await
        .expect("send live next");
        assert!(
            wait_until(
                || activity.active_peer_count("c-live-next", Direction::Down, Instant::now()) == 1,
                Duration::from_secs(2),
            )
            .await,
            "an unauthenticated contender must not supersede the live session"
        );
        tasks.abort();
    }

    #[tokio::test]
    async fn authenticated_takeover_supersedes_and_closes_the_old_stream() {
        let (addr, activity, tasks, _dummy) = spawn_inbound_node().await;
        let (mut live, live_challenge) = establish_live_session(addr, &activity).await;

        let mut takeover = TcpStream::connect(addr).await.expect("connect takeover");
        let takeover_challenge = read_challenge(&mut takeover, KEY_A).await;
        send_snapshot(
            &mut takeover,
            KEY_A,
            &takeover_challenge,
            &snapshot(
                2,
                "127.0.0.1",
                vec![SnapshotRow {
                    circuit_id: "c-takeover".to_string(),
                    down_kbps: 1_000,
                    up_kbps: 0,
                }],
            ),
        )
        .await
        .expect("send takeover");
        assert!(
            wait_until(
                || activity.active_peer_count("c-takeover", Direction::Down, Instant::now()) == 1,
                Duration::from_secs(2),
            )
            .await,
            "a newer authenticated session takes over"
        );

        send_snapshot(
            &mut live,
            KEY_A,
            &live_challenge,
            &snapshot(
                3,
                "127.0.0.1",
                vec![SnapshotRow {
                    circuit_id: "c-superseded".to_string(),
                    down_kbps: 1_000,
                    up_kbps: 0,
                }],
            ),
        )
        .await
        .expect("send superseded stream");
        expect_closed(&mut live).await;
        assert_eq!(
            activity.active_peer_count("c-superseded", Direction::Down, Instant::now()),
            0,
            "the superseded stream cannot mutate state"
        );
        assert_eq!(
            activity.active_peer_count("c-takeover", Direction::Down, Instant::now()),
            1
        );

        send_snapshot(
            &mut takeover,
            KEY_A,
            &takeover_challenge,
            &snapshot(
                3,
                "127.0.0.1",
                vec![SnapshotRow {
                    circuit_id: "c-takeover-next".to_string(),
                    down_kbps: 1_000,
                    up_kbps: 0,
                }],
            ),
        )
        .await
        .expect("send takeover forward");
        assert!(
            wait_until(
                || {
                    activity.active_peer_count("c-takeover-next", Direction::Down, Instant::now())
                        == 1
                },
                Duration::from_secs(2),
            )
            .await,
            "the takeover session keeps advancing"
        );
        tasks.abort();
    }

    #[tokio::test]
    async fn outbound_sender_retries_a_closed_port_until_the_listener_starts() {
        let probe = TcpListener::bind("127.0.0.1:0").await.expect("reserve port");
        let target_addr = probe.local_addr().expect("target addr");
        drop(probe);

        let sender_listener = TcpListener::bind("127.0.0.1:0").await.expect("bind sender");
        let sender_tasks = spawn_with_listener(
            sender_listener,
            test_settings(
                vec![target_addr],
                KEY_A,
                static_rows(vec![SnapshotRow {
                    circuit_id: "c-retry".to_string(),
                    down_kbps: 1_000,
                    up_kbps: 0,
                }]),
                51,
            ),
            Arc::new(PeerActivity::new()),
        )
        .expect("spawn sender");

        tokio::time::sleep(test_timings().backoff_initial).await;
        let late_listener = TcpListener::bind(target_addr).await.expect("bind late listener");
        let receiver_activity = Arc::new(PeerActivity::new());
        let receiver_tasks = spawn_with_listener(
            late_listener,
            test_settings(
                vec!["127.0.0.1:9".parse().expect("dummy peer")],
                KEY_A,
                empty_rows(),
                52,
            ),
            Arc::clone(&receiver_activity),
        )
        .expect("spawn late receiver");
        let delivered = wait_until(
            || {
                receiver_activity.active_peer_count("c-retry", Direction::Down, Instant::now()) == 1
            },
            Duration::from_secs(3),
        )
        .await;
        assert!(
            delivered,
            "the sender must retry the closed port and deliver once the listener is up"
        );
        sender_tasks.abort();
        receiver_tasks.abort();
    }

    #[tokio::test]
    async fn established_socket_loss_reconnects_with_a_fresh_challenge() {
        let sender_listener = TcpListener::bind("127.0.0.1:0").await.expect("bind sender");
        let peer_listener = TcpListener::bind("127.0.0.1:0").await.expect("bind peer");
        let peer_addr = peer_listener.local_addr().expect("peer addr");
        let sender_tasks = spawn_with_listener(
            sender_listener,
            test_settings(
                vec![peer_addr],
                KEY_A,
                static_rows(vec![SnapshotRow {
                    circuit_id: "c-reconnect".to_string(),
                    down_kbps: 1_000,
                    up_kbps: 0,
                }]),
                51,
            ),
            Arc::new(PeerActivity::new()),
        )
        .expect("spawn sender");

        let (mut first_stream, _) = tokio::time::timeout(Duration::from_secs(2), peer_listener.accept())
            .await
            .expect("first accept bounded")
            .expect("first accept");
        let first_challenge = [0x11u8; 32];
        let first_challenge_frame = protocol::encode_challenge(KEY_A, &first_challenge)
            .expect("encode first challenge");
        protocol::write_framed(&mut first_stream, &first_challenge_frame)
            .await
            .expect("write first challenge");
        let first_frame = tokio::time::timeout(Duration::from_secs(2), protocol::read_framed(&mut first_stream))
            .await
            .expect("first snapshot bounded")
            .expect("first snapshot frame");
        let first_snapshot = protocol::decode_snapshot(KEY_A, &first_challenge, &first_frame)
            .expect("decode first snapshot");
        assert_eq!(first_snapshot.boot_id, 51);
        assert_eq!(first_snapshot.rows.len(), 1);

        drop(first_stream);
        let (mut second_stream, _) = tokio::time::timeout(Duration::from_secs(3), peer_listener.accept())
            .await
            .expect("reconnect accept bounded")
            .expect("reconnect accept");
        let second_challenge = [0x22u8; 32];
        let second_challenge_frame = protocol::encode_challenge(KEY_A, &second_challenge)
            .expect("encode second challenge");
        protocol::write_framed(&mut second_stream, &second_challenge_frame)
            .await
            .expect("write second challenge");
        let second_frame = tokio::time::timeout(Duration::from_secs(2), protocol::read_framed(&mut second_stream))
            .await
            .expect("second snapshot bounded")
            .expect("second snapshot frame");
        let second_snapshot = protocol::decode_snapshot(KEY_A, &second_challenge, &second_frame)
            .expect("decode second snapshot");
        assert_eq!(second_snapshot.boot_id, 51);
        assert_eq!(second_snapshot.rows, first_snapshot.rows);
        assert!(
            second_snapshot.seq > first_snapshot.seq,
            "the sender keeps its sequence across reconnects"
        );
        sender_tasks.abort();
    }

    #[test]
    fn sender_backoff_grows_caps_and_resets() {
        let timings = test_timings();
        let initial = timings.backoff_initial;
        let grown = next_backoff(initial, false, &timings);
        assert_eq!(grown, initial.saturating_mul(2));
        let capped = next_backoff(grown, false, &timings);
        assert_eq!(capped, timings.backoff_max);
        assert_eq!(next_backoff(capped, false, &timings), timings.backoff_max);
        assert_eq!(
            next_backoff(capped, true, &timings),
            initial,
            "a connection that sent a snapshot resets the backoff"
        );
    }

    #[tokio::test]
    async fn stalled_handshake_times_out_without_sending() {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let holder = tokio::spawn(async move {
            if let Ok((stream, _)) = listener.accept().await {
                tokio::time::sleep(Duration::from_secs(10)).await;
                drop(stream);
            }
        });
        let settings = test_settings(vec![addr], KEY_A, empty_rows(), 1);
        let (_rows_tx, mut rows_rx) = watch::channel(Arc::new(Vec::new()));
        let mut sequence = 0u64;
        let mut sent_any = false;
        let result = tokio::time::timeout(
            Duration::from_secs(2),
            run_outbound_connection(
                addr,
                &settings,
                &mut rows_rx,
                &mut sequence,
                &mut sent_any,
            ),
        )
        .await
        .expect("bounded handshake wait");
        assert!(!sent_any, "no snapshot may be sent before a challenge");
        assert_eq!(sequence, 0);
        match result {
            Err(ProtocolError::Io(error)) => {
                assert_eq!(error.kind(), std::io::ErrorKind::TimedOut)
            }
            other => panic!("expected stalled handshake timeout, got {other:?}"),
        }
        holder.abort();
    }

    #[tokio::test]
    async fn idle_inbound_reads_close_at_their_timeouts() {
        let (addr, activity, tasks, _dummy) = spawn_inbound_node().await;
        let timings = test_timings();

        let mut silent = TcpStream::connect(addr).await.expect("connect silent");
        let _ = read_challenge(&mut silent, KEY_A).await;
        let started = Instant::now();
        expect_closed(&mut silent).await;
        assert!(
            started.elapsed()
                >= timings
                    .handshake_timeout
                    .saturating_sub(Duration::from_millis(50)),
            "the handshake timeout closes an idle pre-frame connection: {:?}",
            started.elapsed()
        );

        let mut idle = TcpStream::connect(addr).await.expect("connect idle");
        let challenge = read_challenge(&mut idle, KEY_A).await;
        send_snapshot(
            &mut idle,
            KEY_A,
            &challenge,
            &snapshot(
                1,
                "127.0.0.1",
                vec![SnapshotRow {
                    circuit_id: "c-idle".to_string(),
                    down_kbps: 1_000,
                    up_kbps: 0,
                }],
            ),
        )
        .await
        .expect("send idle snapshot");
        assert!(
            wait_until(
                || activity.active_peer_count("c-idle", Direction::Down, Instant::now()) == 1,
                Duration::from_secs(2),
            )
            .await
        );
        let started = Instant::now();
        expect_closed(&mut idle).await;
        let elapsed = started.elapsed();
        assert!(
            elapsed
                >= timings
                    .read_timeout
                    .saturating_sub(Duration::from_millis(50)),
            "the post-snapshot read timeout closes the idle connection: {elapsed:?}"
        );
        tasks.abort();
    }

    #[tokio::test]
    async fn timed_write_times_out_on_a_blocked_duplex() {
        let (mut writer, _reader) = tokio::io::duplex(8);
        let body = vec![0u8; 64];
        let result = tokio::time::timeout(
            Duration::from_secs(1),
            write_framed_timed(
                &mut writer,
                &body,
                Duration::from_millis(20),
                "snapshot write",
            ),
        )
        .await
        .expect("bounded write timeout");
        match result {
            Err(ProtocolError::Io(error)) => {
                assert_eq!(error.kind(), std::io::ErrorKind::TimedOut);
                assert!(error.to_string().contains("snapshot write"), "{error}");
            }
            other => panic!("expected blocked write timeout, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn unconfigured_source_closes_before_challenge_without_activity_change() {
        let (addr, activity, tasks, _dummy) = spawn_inbound_node().await;
        let revision = activity.revision();
        let socket = tokio::net::TcpSocket::new_v4().expect("v4 socket");
        socket
            .bind("127.0.0.2:0".parse().expect("loopback alias"))
            .expect("bind loopback alias");
        let mut stream = socket.connect(addr).await.expect("connect");
        let mut byte = [0u8; 1];
        let read_result = tokio::time::timeout(Duration::from_secs(2), stream.read(&mut byte))
            .await
            .expect("bounded read");
        assert!(
            matches!(read_result, Ok(0) | Err(_)),
            "the listener must close without sending a challenge, got {read_result:?}"
        );
        assert_eq!(activity.revision(), revision);
        assert_eq!(activity.tracked_peer_count(), 0);
        assert_eq!(
            activity.active_peer_count("c-anything", Direction::Down, Instant::now()),
            0
        );
        tasks.abort();
    }

    #[tokio::test]
    async fn shared_producer_delivers_one_initial_sample_to_two_senders() {
        let calls = Arc::new(AtomicUsize::new(0));
        let row_source: RowSource = {
            let calls = Arc::clone(&calls);
            Arc::new(move || {
                calls.fetch_add(1, Ordering::SeqCst);
                vec![SnapshotRow {
                    circuit_id: "c-shared".to_string(),
                    down_kbps: 1_000,
                    up_kbps: 0,
                }]
            })
        };
        let listener_a = TcpListener::bind("127.0.0.1:0").await.expect("bind peer a");
        let addr_a = listener_a.local_addr().expect("peer a addr");
        let listener_b = TcpListener::bind("127.0.0.1:0").await.expect("bind peer b");
        let addr_b = listener_b.local_addr().expect("peer b addr");
        let node_listener = TcpListener::bind("127.0.0.1:0").await.expect("bind node");
        let mut settings = test_settings(vec![addr_a, addr_b], KEY_A, row_source, 77);
        settings.timings.send_interval = Duration::from_secs(30);
        let tasks = spawn_with_listener(node_listener, settings, Arc::new(PeerActivity::new()))
            .expect("spawn node");
        assert_eq!(tasks.task_count(), 4, "listener + producer + two senders");
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "the initial seed samples the row source once"
        );
        let (snapshot_a, snapshot_b) = tokio::join!(
            accept_and_read_snapshot(listener_a, KEY_A, 0x11),
            accept_and_read_snapshot(listener_b, KEY_A, 0x22),
        );
        let expected = vec![SnapshotRow {
            circuit_id: "c-shared".to_string(),
            down_kbps: 1_000,
            up_kbps: 0,
        }];
        assert_eq!(snapshot_a.rows, expected);
        assert_eq!(snapshot_b.rows, expected);
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "both senders share the single seeded sample without resampling"
        );
        tasks.abort();
    }

    #[tokio::test(start_paused = true)]
    async fn row_producer_samples_once_per_cadence_and_keeps_the_latest_snapshot() {
        let calls = Arc::new(AtomicUsize::new(0));
        let row_source: RowSource = {
            let calls = Arc::clone(&calls);
            Arc::new(move || {
                let call = calls.fetch_add(1, Ordering::SeqCst) + 1;
                vec![SnapshotRow {
                    circuit_id: format!("c{call}"),
                    down_kbps: 1_000,
                    up_kbps: 0,
                }]
            })
        };
        let mut settings = test_settings(Vec::new(), KEY_A, row_source, 1);
        settings.timings.send_interval = Duration::from_secs(1);
        let initial = sample_rows(&settings);
        assert_eq!(calls.load(Ordering::SeqCst), 1, "seed is the first sample");
        let (rows_tx, mut first_rx) = watch::channel(initial);
        let second_rx = first_rx.clone();
        let producer = tokio::spawn(row_producer_loop(Arc::new(settings), rows_tx));
        tokio::task::yield_now().await;
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "no extra sample before the first cadence"
        );
        tokio::time::advance(Duration::from_secs(1)).await;
        first_rx.changed().await.expect("first cadence publishes");
        assert_eq!(first_rx.borrow_and_update()[0].circuit_id, "c2");
        assert_eq!(
            calls.load(Ordering::SeqCst),
            2,
            "one source call per cadence"
        );
        {
            let first = first_rx.borrow();
            let second = second_rx.borrow();
            assert!(
                Arc::ptr_eq(&first, &second),
                "senders share the same Arc snapshot"
            );
        }
        // Missed cadences are skipped rather than replayed as queued snapshots.
        tokio::time::advance(Duration::from_secs(3)).await;
        first_rx.changed().await.expect("skipped cadence publishes latest");
        assert_eq!(calls.load(Ordering::SeqCst), 3);
        assert_eq!(first_rx.borrow_and_update()[0].circuit_id, "c3");
        assert!(
            !first_rx.has_changed().expect("producer alive"),
            "no queued older snapshot remains"
        );
        producer.abort();
    }

    #[tokio::test]
    async fn spawn_tasks_reports_bind_failure_for_an_occupied_port() {
        let occupied = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind occupied port");
        let addr = occupied.local_addr().expect("occupied addr");
        let mut settings = test_settings(
            vec!["127.0.0.1:9".parse().expect("dummy peer")],
            KEY_A,
            empty_rows(),
            1,
        );
        settings.bind_addr = addr;
        let runtime = PeerCoordinationRuntime {
            settings,
            activity: Arc::new(PeerActivity::new()),
        };
        match spawn_tasks(runtime).await {
            Err(PeerCoordinationError::Bind {
                addr: bound,
                source,
            }) => {
                assert_eq!(bound, addr);
                assert_eq!(source.kind(), std::io::ErrorKind::AddrInUse);
            }
            Ok(_) => panic!("binding an occupied port must fail"),
            Err(other) => panic!("expected Bind error, got {other}"),
        }
    }

    #[tokio::test]
    async fn inbound_concurrency_limit_closes_excess_connection_and_reclaims_permit() {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind listener");
        let addr = listener.local_addr().expect("listener addr");
        let dummy = TcpListener::bind("127.0.0.1:0").await.expect("bind dummy peer");
        let dummy_addr = dummy.local_addr().expect("dummy peer addr");
        let activity = Arc::new(PeerActivity::new());
        let mut settings = test_settings(vec![dummy_addr], KEY_A, empty_rows(), 9);
        settings.max_concurrent_inbound = 1;
        settings.timings.handshake_timeout = Duration::from_secs(2);
        settings.timings.read_timeout = Duration::from_secs(2);
        let tasks = spawn_with_listener(listener, settings, Arc::clone(&activity))
            .expect("spawn inbound node");

        let mut first = TcpStream::connect(addr).await.expect("connect first");
        let _first_challenge = read_challenge(&mut first, KEY_A).await;

        let mut second = TcpStream::connect(addr).await.expect("connect second");
        expect_closed(&mut second).await;
        assert_eq!(activity.tracked_peer_count(), 0);

        drop(first);
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        loop {
            let connected = tokio::time::timeout(Duration::from_secs(1), TcpStream::connect(addr))
                .await
                .ok()
                .and_then(Result::ok);
            if let Some(mut stream) = connected {
                let frame = tokio::time::timeout(
                    Duration::from_millis(500),
                    protocol::read_framed(&mut stream),
                )
                .await
                .ok()
                .and_then(Result::ok);
                if let Some(frame) = frame
                    && protocol::decode_challenge(KEY_A, &frame).is_ok()
                {
                    tasks.abort();
                    return;
                }
            }
            assert!(
                std::time::Instant::now() < deadline,
                "permit was not reclaimed after releasing the first connection"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }
}
