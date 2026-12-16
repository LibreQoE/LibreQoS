use anyhow::{Result, bail};
use futures_util::{StreamExt, sink::SinkExt, stream::SplitSink};
use serde::{Deserialize, Serialize};
use std::{collections::HashMap, time::Duration};
use tokio::net::TcpStream;
use tokio::sync::mpsc::error::TrySendError;
use tokio::sync::oneshot;
use tokio::time::timeout;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};
use tracing::{debug, error, info, warn};
use tungstenite::Message;

use crate::bridge_analytics::lts2_flow_export::{circuit_hash_for_flow, median_us};
use crate::lts2_sys::capabilities;
use crate::lts2_sys::license_grant;
use crate::lts2_sys::lts2_client::{LicenseStatus, set_license_status};
use crate::lts2_sys::protocol_v3::WIRE_VERSION_V3;
use lqos_probe::ProbeClass;
use lqos_utils::units::DownUpOrder;
use once_cell::sync::Lazy;
use parking_lot::Mutex;

mod messages;
use crate::throughput_tracker::{
    THROUGHPUT_TRACKER, flow_data::for_each_active_flow_for_circuit, retire_check,
};
pub use messages::{RemoteInsightRequest, SupportTicket, SupportTicketSummary};

const SHAPER_VERSION_STRING: &str = include_str!("../../../../VERSION_STRING");
const CONTROL_CHANNEL_QUEUE_DEPTH: usize = 256;
const CONNECTION_COMMAND_QUEUE_DEPTH: usize = 1024;
const SOCKET_SENDER_QUEUE_DEPTH: usize = 32;
const STREAMING_CIRCUIT_FLOW_WINDOW: Duration = Duration::from_secs(300);

type ControlSocketWriter = SplitSink<WebSocketStream<MaybeTlsStream<TcpStream>>, Message>;

/// The negotiated ingest wire protocol snapshot.
///
/// `protocol == None` is the initial state and serializes v2 before the first
/// Welcome. `Some(2)` is the sticky fallback for this process; `Some(3)` is
/// negotiated v3 (cleared on disconnect) and enables every populated family.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WireProtocolSnapshot {
    pub protocol: Option<u8>,
}

impl WireProtocolSnapshot {
    pub const FRESH: Self = Self { protocol: None };

    /// The wire protocol actually used for a session: unnegotiated state and
    /// the sticky fallback both use v2.
    pub fn effective_protocol(self) -> u8 {
        self.protocol.unwrap_or(2)
    }
}

impl Default for WireProtocolSnapshot {
    fn default() -> Self {
        Self::FRESH
    }
}

/// Local encoding tag carried with queued ingest chunks so a stale v3 queue
/// can never be transmitted on a connection that negotiated v2.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum WireEncoding {
    V2,
    V3,
}

impl WireEncoding {
    pub(crate) fn protocol(self) -> u8 {
        match self {
            Self::V2 => 2,
            Self::V3 => WIRE_VERSION_V3,
        }
    }
}

/// Result of applying one Welcome to the protocol state machine.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum WelcomeTransition {
    /// An invalid Welcome never authorizes or changes negotiation state.
    Ignored,
    NegotiatedV3,
    StayedV3,
    /// The first transition into sticky v2 fallback.
    FallbackV2,
    StayedV2,
}

/// Pure protocol negotiation state (isolated per test; one global instance in
/// production).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub(crate) struct ProtocolNegotiation {
    snapshot: WireProtocolSnapshot,
}

impl ProtocolNegotiation {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) fn snapshot(&self) -> WireProtocolSnapshot {
        self.snapshot
    }

    pub(crate) fn apply_welcome(&mut self, valid: bool, protocol: Option<u8>) -> WelcomeTransition {
        if !valid {
            return WelcomeTransition::Ignored;
        }
        if self.snapshot.protocol == Some(2) {
            return WelcomeTransition::StayedV2;
        }
        if protocol == Some(WIRE_VERSION_V3) {
            let transition = if self.snapshot.protocol == Some(3) {
                WelcomeTransition::StayedV3
            } else {
                WelcomeTransition::NegotiatedV3
            };
            self.snapshot = WireProtocolSnapshot { protocol: Some(3) };
            transition
        } else {
            self.snapshot = WireProtocolSnapshot { protocol: Some(2) };
            WelcomeTransition::FallbackV2
        }
    }

    /// Clear a transient v3 selection before reconnecting, preserving sticky
    /// v2 and the initial `None` state.
    pub(crate) fn on_disconnect(&mut self) {
        if self.snapshot.protocol == Some(3) {
            self.snapshot = WireProtocolSnapshot::FRESH;
        }
    }
}

static WIRE_PROTOCOL: Lazy<Mutex<ProtocolNegotiation>> =
    Lazy::new(|| Mutex::new(ProtocolNegotiation::new()));

#[cfg(test)]
thread_local! {
    /// Per-thread test override; `None` means "read the global state".
    static TEST_WIRE_PROTOCOL_OVERRIDE: std::cell::Cell<Option<WireProtocolSnapshot>> =
        const { std::cell::Cell::new(None) };
}

/// Test-only RAII guard restoring the thread-local snapshot override on drop
/// (including panic unwind).
#[cfg(test)]
pub(crate) struct WireProtocolSnapshotOverride {
    previous: Option<WireProtocolSnapshot>,
}

#[cfg(test)]
impl Drop for WireProtocolSnapshotOverride {
    fn drop(&mut self) {
        TEST_WIRE_PROTOCOL_OVERRIDE.with(|slot| slot.set(self.previous));
    }
}

/// Override the protocol snapshot for the current test thread until the
/// returned guard drops. Other threads (and the global negotiation state) are
/// unaffected.
#[cfg(test)]
pub(crate) fn override_wire_protocol_snapshot_for_test(
    snapshot: WireProtocolSnapshot,
) -> WireProtocolSnapshotOverride {
    let previous = TEST_WIRE_PROTOCOL_OVERRIDE.with(|slot| slot.replace(Some(snapshot)));
    WireProtocolSnapshotOverride { previous }
}

/// The current negotiated protocol snapshot for logging and capabilities.
pub(crate) fn wire_protocol_snapshot() -> WireProtocolSnapshot {
    #[cfg(test)]
    if let Some(snapshot) = TEST_WIRE_PROTOCOL_OVERRIDE.with(|slot| slot.get()) {
        return snapshot;
    }
    WIRE_PROTOCOL.lock().snapshot()
}

fn apply_welcome(
    negotiation: &Mutex<ProtocolNegotiation>,
    valid: bool,
    protocol: Option<u8>,
) -> bool {
    let transition = negotiation.lock().apply_welcome(valid, protocol);
    match transition {
        WelcomeTransition::Ignored => {}
        WelcomeTransition::NegotiatedV3 | WelcomeTransition::StayedV3 => {
            info!(
                target: "lqos_lts_volume",
                "LTS2 wire protocol negotiated: protocol={}",
                WIRE_VERSION_V3
            );
        }
        WelcomeTransition::FallbackV2 => {
            warn!(
                target: "lqos_lts_volume",
                "LTS2 wire protocol fallback: server did not advertise protocol 3; using protocol=2 for this process"
            );
        }
        WelcomeTransition::StayedV2 => {
            debug!(target: "lqos_lts_volume", "LTS2 wire protocol stays at protocol=2 (sticky)");
        }
    }
    valid
}

fn on_control_channel_disconnect(negotiation: &Mutex<ProtocolNegotiation>) {
    negotiation.lock().on_disconnect();
}

/// Whether a queued session may be sent on a connection with this snapshot.
/// Queued v2 stays compatible with every connection; a v3 payload is only
/// valid on a connection that negotiated v3.
pub(crate) fn chunks_permitted_on_connection(
    encoding: WireEncoding,
    snapshot: WireProtocolSnapshot,
) -> bool {
    match encoding {
        WireEncoding::V2 => true,
        WireEncoding::V3 => snapshot.protocol == Some(WIRE_VERSION_V3),
    }
}

/// Map a control-channel `SubmitChunks` command to the connection-channel
/// command handed to `persistent_connection`; every other command returns
/// `None` so the remaining arms stay unchanged.
pub(crate) fn submit_chunks_to_connection(
    command: ControlChannelCommand,
) -> Option<ConnectionCommand> {
    match command {
        ControlChannelCommand::SubmitChunks {
            serial,
            chunks,
            encoding,
        } => Some(ConnectionCommand::SubmitChunks {
            serial,
            chunks,
            encoding,
        }),
        _ => None,
    }
}

/// Decide whether one queued ingest session may be transmitted on the
/// connection snapshot. Permitted chunks are returned unchanged for
/// `send_ingest_batch`; a stale payload returns a warning diagnostic.
fn prepare_chunks_for_send(
    chunks: Vec<Vec<u8>>,
    serial: usize,
    encoding: WireEncoding,
    snapshot: WireProtocolSnapshot,
) -> std::result::Result<Vec<Vec<u8>>, String> {
    if !chunks_permitted_on_connection(encoding, snapshot) {
        return Err(format!(
            "LTS2 ingest session DROPPED: stale protocol={} payload on a protocol={} connection (serial={serial})",
            encoding.protocol(),
            snapshot.effective_protocol()
        ));
    }
    Ok(chunks)
}

/// The shaper's build version, shared by the `License` message and the
/// Insight sign-up start request so both report the same string.
pub(crate) fn current_shaper_version() -> Option<String> {
    let version = SHAPER_VERSION_STRING.trim();
    (!version.is_empty()).then(|| version.to_string())
}

/// Builds the connect-time and periodic `License` message from one config.
///
/// Both senders share this so a new License field cannot drift between them;
/// transport stays at the call sites.
fn license_message(config: &lqos_config::Config) -> anyhow::Result<messages::WsMessage> {
    let Some(license) = &config.long_term_stats.license_key else {
        bail!("No license key found");
    };
    let Ok(license) = license.replace("-", "").parse::<uuid::Uuid>() else {
        bail!("Invalid license key format");
    };

    let (hardware_id, provenance) = match lqos_config::hardware_fingerprint()
        .map(lqos_config::HardwareFingerprint::wire_parts)
    {
        Some((id, provenance)) => (Some(id), Some(provenance)),
        None => (None, None),
    };

    Ok(messages::WsMessage::License {
        license,
        node_id: config.node_id.clone(),
        node_name: config.node_name.clone(),
        shaper_version: current_shaper_version(),
        hardware_id,
        provenance,
    })
}

#[derive(Debug)]
pub struct HistoryQueryResultPayload {
    pub tag: String,
    pub seconds: i32,
    pub data: Option<Vec<u8>>,
}

pub enum ControlChannelCommand {
    SubmitChunks {
        serial: usize,
        chunks: Vec<Vec<u8>>,
        encoding: WireEncoding,
    },
    FetchHistory {
        request: messages::RemoteInsightRequest,
        responder: oneshot::Sender<Result<HistoryQueryResultPayload, ()>>,
    },
    StartChat {
        request_id: u64,
        browser_ts_ms: Option<i64>,
        browser_language: Option<String>,
        stream: tokio::sync::mpsc::Sender<Vec<u8>>,
    },
    ChatSend {
        request_id: u64,
        text: String,
    },
    SupportTicketList {
        responder: oneshot::Sender<Result<Vec<messages::SupportTicketSummary>, ()>>,
    },
    SupportTicketGet {
        ticket_id: i64,
        responder: oneshot::Sender<Result<Option<messages::SupportTicket>, ()>>,
    },
    SupportTicketCreate {
        subject: String,
        priority: u8,
        body: String,
        commentor: String,
        responder: oneshot::Sender<Result<messages::SupportTicket, ()>>,
    },
    SupportTicketAddComment {
        ticket_id: i64,
        commentor: String,
        body: String,
        date: i64,
        responder: oneshot::Sender<Result<(), ()>>,
    },
}

pub enum ConnectionCommand {
    SubmitChunks {
        serial: usize,
        chunks: Vec<Vec<u8>>,
        encoding: WireEncoding,
    },
    FetchHistory {
        request: messages::RemoteInsightRequest,
        responder: oneshot::Sender<Result<HistoryQueryResultPayload, ()>>,
    },
    StartChat {
        request_id: u64,
        browser_ts_ms: Option<i64>,
        browser_language: Option<String>,
        stream: tokio::sync::mpsc::Sender<Vec<u8>>,
    },
    ChatSend {
        request_id: u64,
        text: String,
    },
    SupportTicketList {
        responder: oneshot::Sender<Result<Vec<messages::SupportTicketSummary>, ()>>,
    },
    SupportTicketGet {
        ticket_id: i64,
        responder: oneshot::Sender<Result<Option<messages::SupportTicket>, ()>>,
    },
    SupportTicketCreate {
        subject: String,
        priority: u8,
        body: String,
        commentor: String,
        responder: oneshot::Sender<Result<messages::SupportTicket, ()>>,
    },
    SupportTicketAddComment {
        ticket_id: i64,
        commentor: String,
        body: String,
        date: i64,
        responder: oneshot::Sender<Result<(), ()>>,
    },
}

pub struct ControlChannelBuilder {
    pub tx: tokio::sync::mpsc::Sender<ControlChannelCommand>,
    rx: tokio::sync::mpsc::Receiver<ControlChannelCommand>,
}

pub fn init_control_channel() -> Result<ControlChannelBuilder> {
    // Doing this two-step: make the channel here and then spawn the task
    let (tx, rx) = tokio::sync::mpsc::channel(CONTROL_CHANNEL_QUEUE_DEPTH);
    Ok(ControlChannelBuilder { tx, rx })
}

pub async fn start_control_channel(builder: ControlChannelBuilder) -> Result<()> {
    tokio::spawn(async move {
        if let Err(e) = control_channel_loop(builder).await {
            tracing::error!("Control channel loop failed: {:?}", e);
        }
    });
    Ok(())
}

async fn control_channel_loop(mut builder: ControlChannelBuilder) -> Result<()> {
    // Handle the persistent channel to Insight here
    let (tx, rx) = tokio::sync::mpsc::channel::<ConnectionCommand>(CONNECTION_COMMAND_QUEUE_DEPTH);
    tokio::spawn(persistent_connection(rx));

    while let Some(cmd) = builder.rx.recv().await {
        match cmd {
            command @ ControlChannelCommand::SubmitChunks { .. } => {
                if let Some(command) = submit_chunks_to_connection(command) {
                    let _ = tx.try_send(command);
                }
            }
            ControlChannelCommand::FetchHistory { request, responder } => {
                if let Err(err) =
                    tx.try_send(ConnectionCommand::FetchHistory { request, responder })
                    && let tokio::sync::mpsc::error::TrySendError::Full(
                        ConnectionCommand::FetchHistory { responder, .. },
                    )
                    | tokio::sync::mpsc::error::TrySendError::Closed(
                        ConnectionCommand::FetchHistory { responder, .. },
                    ) = err
                {
                    let _ = responder.send(Err(()));
                }
            }
            ControlChannelCommand::StartChat {
                request_id,
                browser_ts_ms,
                browser_language,
                stream,
            } => {
                let _ = tx.try_send(ConnectionCommand::StartChat {
                    request_id,
                    browser_ts_ms,
                    browser_language,
                    stream,
                });
            }
            ControlChannelCommand::ChatSend { request_id, text } => {
                let _ = tx.try_send(ConnectionCommand::ChatSend { request_id, text });
            }
            ControlChannelCommand::SupportTicketList { responder } => {
                if let Err(err) = tx.try_send(ConnectionCommand::SupportTicketList { responder })
                    && let tokio::sync::mpsc::error::TrySendError::Full(
                        ConnectionCommand::SupportTicketList { responder },
                    )
                    | tokio::sync::mpsc::error::TrySendError::Closed(
                        ConnectionCommand::SupportTicketList { responder },
                    ) = err
                {
                    let _ = responder.send(Err(()));
                }
            }
            ControlChannelCommand::SupportTicketGet {
                ticket_id,
                responder,
            } => {
                if let Err(err) = tx.try_send(ConnectionCommand::SupportTicketGet {
                    ticket_id,
                    responder,
                }) && let tokio::sync::mpsc::error::TrySendError::Full(
                    ConnectionCommand::SupportTicketGet { responder, .. },
                )
                | tokio::sync::mpsc::error::TrySendError::Closed(
                    ConnectionCommand::SupportTicketGet { responder, .. },
                ) = err
                {
                    let _ = responder.send(Err(()));
                }
            }
            ControlChannelCommand::SupportTicketCreate {
                subject,
                priority,
                body,
                commentor,
                responder,
            } => {
                if let Err(err) = tx.try_send(ConnectionCommand::SupportTicketCreate {
                    subject,
                    priority,
                    body,
                    commentor,
                    responder,
                }) && let tokio::sync::mpsc::error::TrySendError::Full(
                    ConnectionCommand::SupportTicketCreate { responder, .. },
                )
                | tokio::sync::mpsc::error::TrySendError::Closed(
                    ConnectionCommand::SupportTicketCreate { responder, .. },
                ) = err
                {
                    let _ = responder.send(Err(()));
                }
            }
            ControlChannelCommand::SupportTicketAddComment {
                ticket_id,
                commentor,
                body,
                date,
                responder,
            } => {
                if let Err(err) = tx.try_send(ConnectionCommand::SupportTicketAddComment {
                    ticket_id,
                    commentor,
                    body,
                    date,
                    responder,
                }) && let tokio::sync::mpsc::error::TrySendError::Full(
                    ConnectionCommand::SupportTicketAddComment { responder, .. },
                )
                | tokio::sync::mpsc::error::TrySendError::Closed(
                    ConnectionCommand::SupportTicketAddComment { responder, .. },
                ) = err
                {
                    let _ = responder.send(Err(()));
                }
            }
        }
    }
    warn!("Control channel loop exiting");
    Ok(())
}

const TCP_TIMEOUT: Duration = Duration::from_secs(30);
// Prevent unbounded growth while waiting for Welcome
const MAX_PENDING_CHATBOT_MESSAGES: usize = 256;

fn encode_ws_binary(
    message: &messages::WsMessage,
    label: &'static str,
) -> std::result::Result<Message, ()> {
    let Ok((_, _, bytes)) = message.to_bytes() else {
        error!("Failed to serialize {label} message");
        return Err(());
    };
    Ok(Message::Binary(bytes))
}

async fn send_ws_message_now(
    write: &mut ControlSocketWriter,
    message: Message,
    label: &'static str,
) -> std::result::Result<(), ()> {
    let Ok(Ok(_)) = timeout(TCP_TIMEOUT, write.send(message)).await else {
        error!("Failed to send {label} message");
        return Err(());
    };
    Ok(())
}

async fn send_ingest_batch(
    write: &mut ControlSocketWriter,
    serial: usize,
    chunks: Vec<Vec<u8>>,
) -> std::result::Result<usize, ()> {
    let n_chunks = chunks.len();
    let byte_count = chunks.iter().map(|chunk| chunk.len()).sum::<usize>();

    let begin = messages::WsMessage::BeginIngest {
        unique_id: serial as u64,
        n_chunks: n_chunks as u64,
    };
    send_ws_message_now(
        write,
        encode_ws_binary(&begin, "BeginIngest")?,
        "BeginIngest",
    )
    .await?;

    for (chunk_index, chunk) in chunks.into_iter().enumerate() {
        let ingest_chunk = messages::WsMessage::IngestChunk {
            unique_id: serial as u64,
            chunk: chunk_index as u64,
            n_chunks: n_chunks as u64,
            data: chunk,
        };
        send_ws_message_now(
            write,
            encode_ws_binary(&ingest_chunk, "IngestChunk")?,
            "IngestChunk",
        )
        .await?;
    }

    let end = messages::WsMessage::EndIngest {
        unique_id: serial as u64,
        n_chunks: n_chunks as u64,
    };
    send_ws_message_now(write, encode_ws_binary(&end, "EndIngest")?, "EndIngest").await?;

    Ok(byte_count)
}

async fn persistent_connection(
    mut rx: tokio::sync::mpsc::Receiver<ConnectionCommand>,
) -> std::result::Result<(), String> {
    let mut sleep_seconds = 60;
    'reconnect: loop {
        if !capabilities::can_open_control_channel() {
            capabilities::set_control_service_reachable(false);
            capabilities::wait_for_control_channel_retry(Duration::from_secs(sleep_seconds)).await;
            continue 'reconnect;
        }

        if let Ok(mut socket) = connect().await {
            let mut permitted = false;
            // Preamble - get connected
            if let Err(e) = send_magic_number(&mut socket).await {
                warn!("Failed to send magic number: {}", e);
                capabilities::set_control_service_reachable(false);
                tokio::time::sleep(Duration::from_secs(sleep_seconds)).await;
                continue 'reconnect;
            }
            if let Err(e) = send_license(&mut socket).await {
                warn!("Failed to send license info: {}", e);
                capabilities::set_control_service_reachable(false);
                tokio::time::sleep(Duration::from_secs(sleep_seconds)).await;
                continue 'reconnect;
            }

            // Split the socket
            let (mut write, mut read) = socket.split();
            let (socket_sender_tx, mut socket_sender_rx) =
                tokio::sync::mpsc::channel::<Message>(SOCKET_SENDER_QUEUE_DEPTH);
            let mut ping_interval = tokio::time::interval(Duration::from_secs(10));
            let mut license_interval = tokio::time::interval(Duration::from_secs(60 * 15)); // 15 minutes
            let mut pending_history: HashMap<
                u64,
                oneshot::Sender<Result<HistoryQueryResultPayload, ()>>,
            > = HashMap::new();
            enum PendingSupportTicket {
                List(oneshot::Sender<Result<Vec<messages::SupportTicketSummary>, ()>>),
                Get(oneshot::Sender<Result<Option<messages::SupportTicket>, ()>>),
                Create(oneshot::Sender<Result<messages::SupportTicket, ()>>),
                AddComment(oneshot::Sender<Result<(), ()>>),
            }
            let mut pending_support: HashMap<u64, PendingSupportTicket> = HashMap::new();
            let mut chatbot_streams: HashMap<u64, tokio::sync::mpsc::Sender<Vec<u8>>> =
                HashMap::new();
            // Queue chatbot control messages until the connection is permitted (Welcome received)
            let mut pending_chatbot_messages: Vec<Vec<u8>> = Vec::new();
            let mut next_history_request_id: u64 = 1;
            let mut next_support_request_id: u64 = 1;
            let queue_license_grant_request = |socket_sender_tx: &tokio::sync::mpsc::Sender<
                Message,
            >| {
                let Some(public_key) = license_grant::local_public_key_bytes() else {
                    warn!("No local Insight keypair available for license grant request");
                    return;
                };
                let message = messages::WsMessage::LicenseGrantRequest { public_key };
                let Ok((_, _, bytes)) = message.to_bytes() else {
                    error!("Failed to serialize LicenseGrantRequest");
                    return;
                };
                if let Err(e) = socket_sender_tx.try_send(Message::Binary(bytes)) {
                    match e {
                        TrySendError::Full(_) => {
                            warn!(
                                "Send unavailable: license grant request queue full; dropping message"
                            );
                        }
                        TrySendError::Closed(_) => {
                            error!("Failed to send license grant request: channel closed");
                        }
                    }
                }
            };
            // Request the current grant as soon as the connection is established.
            queue_license_grant_request(&socket_sender_tx);

            // Message pump
            'message_pump: loop {
                // Inbound Message
                tokio::select! {
                    command = rx.recv() => {
                        debug!("Got command");
                        match command {
                            Some(ConnectionCommand::SubmitChunks {
                                serial,
                                chunks,
                                encoding,
                            }) => {
                                if !permitted {
                                    debug!("Not permitted to send chunks yet");
                                    continue 'message_pump;
                                }
                                let snapshot = wire_protocol_snapshot();
                                match prepare_chunks_for_send(chunks, serial, encoding, snapshot) {
                                    Ok(chunks) => {
                                        let Ok(byte_count) =
                                            send_ingest_batch(&mut write, serial, chunks).await
                                        else {
                                            break 'message_pump;
                                        };
                                        debug!("Submitted {} bytes for ingestion", byte_count);
                                    }
                                    Err(diagnostic) => {
                                        warn!(target: "lqos_lts_volume", "{diagnostic}");
                                    }
                                }
                            }
                            Some(ConnectionCommand::FetchHistory { request, responder }) => {
                                if !permitted {
                                    warn!("Not permitted to request history yet");
                                    let _ = responder.send(Err(()));
                                    continue 'message_pump;
                                }
                                // Guard: avoid unbounded growth if Insight doesn't reply
                                const MAX_PENDING_HISTORY: usize = 256;
                                if pending_history.len() >= MAX_PENDING_HISTORY {
                                    warn!("Too many pending history requests ({}); dropping newest", MAX_PENDING_HISTORY);
                                    let _ = responder.send(Err(()));
                                    continue 'message_pump;
                                }

                                let request_id = next_history_request_id;
                                next_history_request_id = next_history_request_id.wrapping_add(1);
                                if pending_history.insert(request_id, responder).is_some() {
                                    warn!("Duplicate pending history request id {request_id}");
                                }

                                let message = messages::WsMessage::HistoryQuery {
                                    request_id,
                                    query: request,
                                };
                                let Ok((_, _, bytes)) = message.to_bytes() else {
                                    error!("Failed to serialize history query");
                                    if let Some(responder) = pending_history.remove(&request_id) {
                                        let _ = responder.send(Err(()));
                                    }
                                    continue 'message_pump;
                                };
                                if let Err(e) = socket_sender_tx.try_send(Message::Binary(bytes)) {
                                    match e {
                                        TrySendError::Full(_) => {
                                            warn!("Send unavailable: history query queue full; dropping request");
                                            if let Some(responder) = pending_history.remove(&request_id) {
                                                let _ = responder.send(Err(()));
                                            }
                                        }
                                        TrySendError::Closed(_) => {
                                            error!("Failed to queue history query: channel closed");
                                            if let Some(responder) = pending_history.remove(&request_id) {
                                                let _ = responder.send(Err(()));
                                            }
                                            break 'message_pump;
                                        }
                                    }
                                }
                            }
                            Some(ConnectionCommand::SupportTicketList { responder }) => {
                                if !permitted {
                                    warn!("Not permitted to request support tickets yet");
                                    let _ = responder.send(Err(()));
                                    continue 'message_pump;
                                }
                                const MAX_PENDING_SUPPORT: usize = 256;
                                if pending_support.len() >= MAX_PENDING_SUPPORT {
                                    warn!(
                                        "Too many pending support ticket requests ({}); dropping newest",
                                        MAX_PENDING_SUPPORT
                                    );
                                    let _ = responder.send(Err(()));
                                    continue 'message_pump;
                                }
                                let request_id = next_support_request_id;
                                next_support_request_id = next_support_request_id.wrapping_add(1);
                                if pending_support
                                    .insert(request_id, PendingSupportTicket::List(responder))
                                    .is_some()
                                {
                                    warn!("Duplicate pending support ticket request id {request_id}");
                                }
                                let message = messages::WsMessage::SupportTicketList { request_id };
                                let Ok((_, _, bytes)) = message.to_bytes() else {
                                    error!("Failed to serialize SupportTicketList");
                                    if let Some(PendingSupportTicket::List(responder)) =
                                        pending_support.remove(&request_id)
                                    {
                                        let _ = responder.send(Err(()));
                                    }
                                    continue 'message_pump;
                                };
                                if let Err(e) =
                                    socket_sender_tx.try_send(Message::Binary(bytes))
                                {
                                    match e {
                                        TrySendError::Full(_) => {
                                            warn!("Send unavailable: support ticket list queue full; dropping request");
                                            if let Some(PendingSupportTicket::List(responder)) =
                                                pending_support.remove(&request_id)
                                            {
                                                let _ = responder.send(Err(()));
                                            }
                                        }
                                        TrySendError::Closed(_) => {
                                            error!("Failed to queue support ticket list: channel closed");
                                            if let Some(PendingSupportTicket::List(responder)) =
                                                pending_support.remove(&request_id)
                                            {
                                                let _ = responder.send(Err(()));
                                            }
                                            break 'message_pump;
                                        }
                                    }
                                }
                            }
                            Some(ConnectionCommand::SupportTicketGet { ticket_id, responder }) => {
                                if !permitted {
                                    warn!("Not permitted to request support tickets yet");
                                    let _ = responder.send(Err(()));
                                    continue 'message_pump;
                                }
                                const MAX_PENDING_SUPPORT: usize = 256;
                                if pending_support.len() >= MAX_PENDING_SUPPORT {
                                    warn!(
                                        "Too many pending support ticket requests ({}); dropping newest",
                                        MAX_PENDING_SUPPORT
                                    );
                                    let _ = responder.send(Err(()));
                                    continue 'message_pump;
                                }
                                let request_id = next_support_request_id;
                                next_support_request_id = next_support_request_id.wrapping_add(1);
                                if pending_support
                                    .insert(request_id, PendingSupportTicket::Get(responder))
                                    .is_some()
                                {
                                    warn!("Duplicate pending support ticket request id {request_id}");
                                }
                                let message = messages::WsMessage::SupportTicketGet {
                                    request_id,
                                    ticket_id,
                                };
                                let Ok((_, _, bytes)) = message.to_bytes() else {
                                    error!("Failed to serialize SupportTicketGet");
                                    if let Some(PendingSupportTicket::Get(responder)) =
                                        pending_support.remove(&request_id)
                                    {
                                        let _ = responder.send(Err(()));
                                    }
                                    continue 'message_pump;
                                };
                                if let Err(e) =
                                    socket_sender_tx.try_send(Message::Binary(bytes))
                                {
                                    match e {
                                        TrySendError::Full(_) => {
                                            warn!("Send unavailable: support ticket get queue full; dropping request");
                                            if let Some(PendingSupportTicket::Get(responder)) =
                                                pending_support.remove(&request_id)
                                            {
                                                let _ = responder.send(Err(()));
                                            }
                                        }
                                        TrySendError::Closed(_) => {
                                            error!("Failed to queue support ticket get: channel closed");
                                            if let Some(PendingSupportTicket::Get(responder)) =
                                                pending_support.remove(&request_id)
                                            {
                                                let _ = responder.send(Err(()));
                                            }
                                            break 'message_pump;
                                        }
                                    }
                                }
                            }
                            Some(ConnectionCommand::SupportTicketCreate {
                                subject,
                                priority,
                                body,
                                commentor,
                                responder,
                            }) => {
                                if !permitted {
                                    warn!("Not permitted to request support tickets yet");
                                    let _ = responder.send(Err(()));
                                    continue 'message_pump;
                                }
                                const MAX_PENDING_SUPPORT: usize = 256;
                                if pending_support.len() >= MAX_PENDING_SUPPORT {
                                    warn!(
                                        "Too many pending support ticket requests ({}); dropping newest",
                                        MAX_PENDING_SUPPORT
                                    );
                                    let _ = responder.send(Err(()));
                                    continue 'message_pump;
                                }
                                let request_id = next_support_request_id;
                                next_support_request_id = next_support_request_id.wrapping_add(1);
                                if pending_support
                                    .insert(request_id, PendingSupportTicket::Create(responder))
                                    .is_some()
                                {
                                    warn!("Duplicate pending support ticket request id {request_id}");
                                }
                                let message = messages::WsMessage::SupportTicketCreate {
                                    request_id,
                                    subject,
                                    priority,
                                    body,
                                    commentor,
                                };
                                let Ok((_, _, bytes)) = message.to_bytes() else {
                                    error!("Failed to serialize SupportTicketCreate");
                                    if let Some(PendingSupportTicket::Create(responder)) =
                                        pending_support.remove(&request_id)
                                    {
                                        let _ = responder.send(Err(()));
                                    }
                                    continue 'message_pump;
                                };
                                if let Err(e) =
                                    socket_sender_tx.try_send(Message::Binary(bytes))
                                {
                                    match e {
                                        TrySendError::Full(_) => {
                                            warn!("Send unavailable: support ticket create queue full; dropping request");
                                            if let Some(PendingSupportTicket::Create(responder)) =
                                                pending_support.remove(&request_id)
                                            {
                                                let _ = responder.send(Err(()));
                                            }
                                        }
                                        TrySendError::Closed(_) => {
                                            error!("Failed to queue support ticket create: channel closed");
                                            if let Some(PendingSupportTicket::Create(responder)) =
                                                pending_support.remove(&request_id)
                                            {
                                                let _ = responder.send(Err(()));
                                            }
                                            break 'message_pump;
                                        }
                                    }
                                }
                            }
                            Some(ConnectionCommand::SupportTicketAddComment {
                                ticket_id,
                                commentor,
                                body,
                                date,
                                responder,
                            }) => {
                                if !permitted {
                                    warn!("Not permitted to request support tickets yet");
                                    let _ = responder.send(Err(()));
                                    continue 'message_pump;
                                }
                                const MAX_PENDING_SUPPORT: usize = 256;
                                if pending_support.len() >= MAX_PENDING_SUPPORT {
                                    warn!(
                                        "Too many pending support ticket requests ({}); dropping newest",
                                        MAX_PENDING_SUPPORT
                                    );
                                    let _ = responder.send(Err(()));
                                    continue 'message_pump;
                                }
                                let request_id = next_support_request_id;
                                next_support_request_id = next_support_request_id.wrapping_add(1);
                                if pending_support
                                    .insert(request_id, PendingSupportTicket::AddComment(responder))
                                    .is_some()
                                {
                                    warn!("Duplicate pending support ticket request id {request_id}");
                                }
                                let message = messages::WsMessage::SupportTicketAddComment {
                                    request_id,
                                    ticket_id,
                                    commentor,
                                    date,
                                    body,
                                };
                                let Ok((_, _, bytes)) = message.to_bytes() else {
                                    error!("Failed to serialize SupportTicketAddComment");
                                    if let Some(PendingSupportTicket::AddComment(responder)) =
                                        pending_support.remove(&request_id)
                                    {
                                        let _ = responder.send(Err(()));
                                    }
                                    continue 'message_pump;
                                };
                                if let Err(e) =
                                    socket_sender_tx.try_send(Message::Binary(bytes))
                                {
                                    match e {
                                        TrySendError::Full(_) => {
                                            warn!("Send unavailable: support ticket add comment queue full; dropping request");
                                            if let Some(PendingSupportTicket::AddComment(responder)) =
                                                pending_support.remove(&request_id)
                                            {
                                                let _ = responder.send(Err(()));
                                            }
                                        }
                                        TrySendError::Closed(_) => {
                                            error!("Failed to queue support ticket add comment: channel closed");
                                            if let Some(PendingSupportTicket::AddComment(responder)) =
                                                pending_support.remove(&request_id)
                                            {
                                                let _ = responder.send(Err(()));
                                            }
                                            break 'message_pump;
                                        }
                                    }
                                }
                            }
                            Some(ConnectionCommand::StartChat { request_id, browser_ts_ms, browser_language, stream }) => {
                                chatbot_streams.insert(request_id, stream);
                                let message = messages::WsMessage::ChatbotStart { request_id, browser_ts_ms, browser_language };
                                let Ok((_, _, bytes)) = message.to_bytes() else {
                                    error!("Failed to serialize ChatbotStart");
                                    break 'message_pump;
                                };
                                if permitted {
                                    let _ = socket_sender_tx.try_send(Message::Binary(bytes.clone()));
                                } else {
                                    debug!("Queuing ChatbotStart until connection permitted (request_id={})", request_id);
                                    if pending_chatbot_messages.len() >= MAX_PENDING_CHATBOT_MESSAGES {
                                        warn!("Pending chatbot queue full ({}); dropping oldest", MAX_PENDING_CHATBOT_MESSAGES);
                                        let _ = pending_chatbot_messages.drain(..1);
                                    }
                                    pending_chatbot_messages.push(bytes);
                                }
                            }
                            Some(ConnectionCommand::ChatSend { request_id, text }) => {
                                let message = messages::WsMessage::ChatbotUserInput { request_id, text };
                                if let Ok((_, _, bytes)) = message.to_bytes() {
                                    if permitted {
                                        let _ = socket_sender_tx.try_send(Message::Binary(bytes.clone()));
                                    } else {
                                        debug!("Queuing ChatbotUserInput until connection permitted (request_id={})", request_id);
                                        if pending_chatbot_messages.len() >= MAX_PENDING_CHATBOT_MESSAGES {
                                            warn!("Pending chatbot queue full ({}); dropping oldest", MAX_PENDING_CHATBOT_MESSAGES);
                                            let _ = pending_chatbot_messages.drain(..1);
                                        }
                                        pending_chatbot_messages.push(bytes);
                                    }
                                }
                            }
                            None => {
                                // Channel closed
                                error!("Command channel closed");
                                break 'message_pump;
                            }
                        }
                    }
                    message = timeout(TCP_TIMEOUT, read.next()) => {
                        let Ok(Some(Ok(message))) = message else {
                            // Timeout hit
                            debug!("Timeout or read error on WSS read");
                            break 'message_pump;
                        };
                        match message {
                            Message::Binary(bytes) => {
                                // Actual message
                                let Ok(msg) = messages::WsMessage::from_bytes(&bytes) else {
                                    error!("Failed to parse incoming message");
                                    break 'message_pump;
                                };
                                // TODO: Handle incoming messages here
                                match msg {
                                    messages::WsMessage::Welcome { valid, license_state, expiration_date, protocol } => {
                                        info!("Control channel connected. License valid={valid}, state={license_state}, expires_unix={expiration_date}");
                                        permitted = apply_welcome(
                                            &WIRE_PROTOCOL,
                                            valid,
                                            protocol,
                                        );
                                        if permitted {
                                            set_license_status(LicenseStatus {
                                                license_type: license_state,
                                                trial_expires: expiration_date as i32,
                                            });
                                            capabilities::clear_bootstrap_suppression();
                                            capabilities::set_control_service_reachable(true);
                                            sleep_seconds = 60;
                                            // Flush any pending chatbot messages now that we're permitted
                                            if !pending_chatbot_messages.is_empty() {
                                                debug!(
                                                    "Flushing {} queued chatbot message(s)",
                                                    pending_chatbot_messages.len()
                                                );
                                                for bytes in pending_chatbot_messages.drain(..) {
                                                    if let Err(e) = socket_sender_tx
                                                        .try_send(Message::Binary(bytes))
                                                    {
                                                        match e {
                                                            TrySendError::Full(_) => warn!(
                                                                "Send unavailable: chatbot queue full; dropping queued message"
                                                            ),
                                                            TrySendError::Closed(_) => {
                                                                error!(
                                                                    "Failed to send queued chatbot message: channel closed"
                                                                );
                                                                break 'message_pump;
                                                            }
                                                        }
                                                    }
                                                }
                                            }
                                            queue_license_grant_request(&socket_sender_tx);
                                        } else {
                                            set_license_status(LicenseStatus {
                                                license_type: 0,
                                                trial_expires: -1,
                                            });
                                            capabilities::set_control_service_reachable(false);
                                            if let Ok(config) = lqos_config::load_config()
                                                && let Some(license_key) =
                                                    config.long_term_stats.license_key.as_deref()
                                            {
                                                capabilities::suppress_bootstrap_for_license_key(
                                                    license_key,
                                                );
                                            }
                                            if let Err(e) = license_grant::invalidate_license_grant() {
                                                warn!("Failed to invalidate stored license grant: {e:?}");
                                            }
                                            break 'message_pump;
                                        }
                                    }
                                    messages::WsMessage::InsightPublicKey { public_key } => {
                                        if let Err(e) =
                                            license_grant::update_insight_public_key_bytes(public_key)
                                        {
                                            warn!("Failed to store Insight public key: {e:?}");
                                        }
                                    }
                                    messages::WsMessage::LicenseGrant { payload, signature } => {
                                        if let Err(e) =
                                            license_grant::handle_license_grant(payload, signature)
                                        {
                                            warn!("Failed to handle license grant: {e:?}");
                                            if let Err(err) = license_grant::purge_license_grant_file() {
                                                warn!("Failed to delete license grant file: {err:?}");
                                            }
                                        }
                                    }
                                    messages::WsMessage::Heartbeat { timestamp } => {
                                        // Send a heartbeat reply
                                        debug!("Received heartbeat, sending reply");
                                        let message = messages::WsMessage::HeartbeatReply { insight_time: timestamp };
                                        let Ok((_, _, bytes)) = message.to_bytes() else {
                                            error!("Failed to serialize heartbeat reply");
                                            break 'message_pump;
                                        };
                                        if let Err(e) = socket_sender_tx.try_send(Message::Binary(bytes)) {
                                            match e {
                                                TrySendError::Full(_) => {
                                                    warn!("Send unavailable: heartbeat reply queue full; dropping reply");
                                                }
                                                TrySendError::Closed(_) => {
                                                    error!("Failed to send heartbeat reply: channel closed");
                                                    break 'message_pump;
                                                }
                                            }
                                        }
                                    }
                                    messages::WsMessage::RemoteCommands { commands } => {
                                        if crate::lts2_sys::current_capabilities()
                                            .can_receive_remote_commands
                                        {
                                            crate::lts2_sys::lts2_client::enqueue(commands);
                                        } else {
                                            warn!(
                                                "Ignoring remote commands because the current license tier does not permit them"
                                            );
                                        }
                                    }
                                    messages::WsMessage::ChatbotChunk { request_id, data } => {
                                        if let Some(tx) = chatbot_streams.get(&request_id) {
                                            let _ = tx.try_send(data);
                                        }
                                    }
                                    messages::WsMessage::ChatbotError { request_id, message } => {
                                        if let Some(tx) = chatbot_streams.get(&request_id) {
                                            let _ = tx.try_send(format!("[error] {}", message).into_bytes());
                                        }
                                    }
                                    messages::WsMessage::HistoryQueryResult { request_id, tag, seconds, data } => {
                                        if let Some(responder) = pending_history.remove(&request_id) {
                                            let payload = HistoryQueryResultPayload { tag, seconds, data };
                                            let _ = responder.send(Ok(payload));
                                        } else {
                                            warn!("History query result for unknown request id {request_id}");
                                        }
                                    }
                                    messages::WsMessage::SupportTicketListResult {
                                        request_id,
                                        tickets,
                                    } => {
                                        if let Some(PendingSupportTicket::List(responder)) =
                                            pending_support.remove(&request_id)
                                        {
                                            let _ = responder.send(Ok(tickets));
                                        } else {
                                            warn!(
                                                "Support ticket list result for unknown request id {request_id}"
                                            );
                                        }
                                    }
                                    messages::WsMessage::SupportTicketGetResult {
                                        request_id,
                                        ticket,
                                    } => {
                                        if let Some(PendingSupportTicket::Get(responder)) =
                                            pending_support.remove(&request_id)
                                        {
                                            let _ = responder.send(Ok(ticket));
                                        } else {
                                            warn!(
                                                "Support ticket get result for unknown request id {request_id}"
                                            );
                                        }
                                    }
                                    messages::WsMessage::SupportTicketCreateResult {
                                        request_id,
                                        ticket,
                                    } => {
                                        if let Some(PendingSupportTicket::Create(responder)) =
                                            pending_support.remove(&request_id)
                                        {
                                            let _ = responder.send(Ok(ticket));
                                        } else {
                                            warn!(
                                                "Support ticket create result for unknown request id {request_id}"
                                            );
                                        }
                                    }
                                    messages::WsMessage::SupportTicketAddCommentResult {
                                        request_id,
                                    } => {
                                        if let Some(PendingSupportTicket::AddComment(responder)) =
                                            pending_support.remove(&request_id)
                                        {
                                            let _ = responder.send(Ok(()));
                                        } else {
                                            warn!(
                                                "Support ticket add comment result for unknown request id {request_id}"
                                            );
                                        }
                                    }
                                    messages::WsMessage::SupportTicketError { request_id, message } => {
                                        warn!("Support ticket request {request_id} failed: {message}");
                                        if let Some(pending) = pending_support.remove(&request_id) {
                                            match pending {
                                                PendingSupportTicket::List(responder) => {
                                                    let _ = responder.send(Err(()));
                                                }
                                                PendingSupportTicket::Get(responder) => {
                                                    let _ = responder.send(Err(()));
                                                }
                                                PendingSupportTicket::Create(responder) => {
                                                    let _ = responder.send(Err(()));
                                                }
                                                PendingSupportTicket::AddComment(responder) => {
                                                    let _ = responder.send(Err(()));
                                                }
                                            }
                                        }
                                    }
                                    messages::WsMessage::MakeApiRequest { request_id, method, url_suffix, body } => {
                                        let socket_sender_tx = socket_sender_tx.clone();
                                        tokio::spawn(async move {
                                            let Ok(()) = api_request(request_id, method, url_suffix, body, socket_sender_tx).await else {
                                                error!("API request handling failed");
                                                return;
                                            };
                                        });
                                    }
                                    messages::WsMessage::StartStreaming { request_id, circuit_hash } => {
                                        let socket_sender_tx = socket_sender_tx.clone();
                                        tokio::spawn(async move {
                                            let Ok(()) = circuit_snapshot_streaming(request_id, circuit_hash, socket_sender_tx).await else {
                                                error!("Circuit snapshot streaming failed");
                                                return;
                                            };
                                        });
                                    }
                                    messages::WsMessage::StartShaperStreaming { request_id } => {
                                        let socket_sender_tx = socket_sender_tx.clone();
                                        tokio::spawn(async move {
                                            let Ok(()) = shaper_snapshot_streaming(request_id, socket_sender_tx).await else {
                                                error!("Circuit snapshot streaming failed");
                                                return;
                                            };
                                        });
                                    }
                                    messages::WsMessage::StartShaperTreeStreaming { request_id } => {
                                        let socket_sender_tx = socket_sender_tx.clone();
                                        tokio::spawn(async move {
                                            let Ok(()) = tree_snapshot_streaming(request_id, socket_sender_tx).await else {
                                                error!("Tree snapshot streaming failed");
                                                return;
                                            };
                                        });
                                    }
                                    _ => {}
                                }
                            }
                            Message::Text(..) => {
                                error!("We shouldn't receive a text message");
                                break 'message_pump;
                            }
                            Message::Ping(payload) => {
                                // Actual message - good
                                if let Err(e) = socket_sender_tx.try_send(Message::Pong(payload)) {
                                    match e {
                                        TrySendError::Full(_) => {
                                            warn!("Send unavailable: pong queue full; dropping pong");
                                        }
                                        TrySendError::Closed(_) => {
                                            error!("Failed to send Pong message: channel closed");
                                            break 'message_pump;
                                        }
                                    }
                                }
                            }
                            Message::Pong(..) => {
                                // Actual message - good
                            }
                            Message::Close(..) => {
                                debug!("WebSocket closed by remote");
                                break 'message_pump;
                            }
                            Message::Frame(..) => {} // Shouldn't happen
                        }
                    }
                    outbound = socket_sender_rx.recv() => {
                        let Some(outbound) = outbound else {
                            error!("Outbound message pump stopped");
                            break 'message_pump;
                        };
                        let Ok(Ok(_)) = timeout(TCP_TIMEOUT, write.send(outbound)).await else {
                            // Outbound sending is failing
                            error!("Failed to send outbound message");
                            break 'message_pump;
                        };
                    }
                    _ = ping_interval.tick() => {
                        // Send a WsMessage::Ping
                        debug!("Sending Ping message");
                        let bytes = vec![1u8; 4];
                        if let Err(e) = socket_sender_tx.try_send(Message::Ping(bytes)) {
                            match e {
                                TrySendError::Full(_) => {
                                    warn!("Send unavailable: ping queue full; dropping ping");
                                }
                                TrySendError::Closed(_) => {
                                    error!("Failed to send Ping message: channel closed");
                                    break 'message_pump;
                                }
                            }
                        }
                    }
                    _ = license_interval.tick() => {
                        let Ok(config) = lqos_config::load_config() else {
                            break 'message_pump;
                        };
                        let Ok(message) = license_message(config.as_ref()) else {
                            break 'message_pump;
                        };
                        let Ok((_, _, bytes)) = message.to_bytes() else {
                            error!("Failed to serialize license message");
                            break 'message_pump;
                        };
                        if let Err(e) = socket_sender_tx.try_send(Message::Binary(bytes)) {
                            match e {
                                TrySendError::Full(_) => {
                                    warn!("Send unavailable: license message queue full; dropping message");
                                }
                                TrySendError::Closed(_) => {
                                    error!("Failed to send license message: channel closed");
                                    break 'message_pump;
                                }
                            }
                        }
                        queue_license_grant_request(&socket_sender_tx);
                    }
                }
            } // End of message pump
            for (_, responder) in pending_history.drain() {
                let _ = responder.send(Err(()));
            }
            for (_, pending) in pending_support.drain() {
                match pending {
                    PendingSupportTicket::List(responder) => {
                        let _ = responder.send(Err(()));
                    }
                    PendingSupportTicket::Get(responder) => {
                        let _ = responder.send(Err(()));
                    }
                    PendingSupportTicket::Create(responder) => {
                        let _ = responder.send(Err(()));
                    }
                    PendingSupportTicket::AddComment(responder) => {
                        let _ = responder.send(Err(()));
                    }
                }
            }
        }
        on_control_channel_disconnect(&WIRE_PROTOCOL);
        capabilities::set_control_service_reachable(false);
        debug!("Sleeping before reconnecting the persistent channel");
        capabilities::wait_for_control_channel_retry(Duration::from_secs(sleep_seconds)).await;
        sleep_seconds = 60;
    }
}

async fn connect() -> anyhow::Result<WebSocketStream<MaybeTlsStream<TcpStream>>> {
    let remote_host = crate::lts2_sys::lts2_client::get_remote_host();
    let target = format!("wss://{}:443/shaper_gateway/ws", &remote_host);
    debug!("Connecting to shaper gateway: {target}");

    // DNS resolution with timeout
    let lookup = timeout(
        TCP_TIMEOUT,
        tokio::net::lookup_host((remote_host.as_str(), 443)),
    )
    .await;
    let Ok(Ok(mut addresses)) = lookup else {
        warn!("DNS resolution failed or timed out for host: {remote_host}");
        bail!("DNS Error");
    };
    let Some(addr) = addresses.next() else {
        bail!("DNS Error");
    };

    // TCP Stream
    let Ok(Ok(stream)) = timeout(TCP_TIMEOUT, TcpStream::connect(&addr)).await else {
        warn!("Failed to connect to shaper gateway server: {remote_host}");
        bail!("Failed to connect to shaper gateway server".to_string());
    };

    // Native TLS
    debug!("Control channel TCP connected: {remote_host}");
    let Ok(connector) = native_tls::TlsConnector::builder()
        .danger_accept_invalid_certs(true)
        .danger_accept_invalid_hostnames(true)
        .build()
    else {
        warn!("Failed to create TLS connector");
        bail!("Failed to create TLS connector");
    };
    let t_connector = tokio_tungstenite::Connector::NativeTls(connector);

    // Tungstenite Client
    debug!("Connecting tungstenite client to shaper gateway server: {target}");
    let result = timeout(
        TCP_TIMEOUT,
        tokio_tungstenite::client_async_tls_with_config(
            target.clone(),
            stream,
            None,
            Some(t_connector),
        ),
    )
    .await;
    if result.is_err() {
        bail!("Failed to connect to shaper gateway server. {result:?}");
    }
    let Ok(Ok((socket, _response))) = result else {
        warn!("Failed to connect to shaper gateway server {target}: {result:?}");
        bail!("Failed to connect to shaper gateway server. {result:?}");
    };
    debug!("Control channel WSS established: {target}");

    Ok(socket)
}

async fn send_magic_number(
    socket: &mut WebSocketStream<MaybeTlsStream<TcpStream>>,
) -> anyhow::Result<()> {
    const MAGIC_NUMBER: u32 = 0x8123a;
    let message = messages::WsMessage::Hello {
        magic: MAGIC_NUMBER,
    };
    let (_raw_size, _compressed_size, bytes) = message.to_bytes()?;
    timeout(
        TCP_TIMEOUT,
        socket.send(tokio_tungstenite::tungstenite::Message::Binary(bytes)),
    )
    .await??;
    Ok(())
}

async fn send_license(
    socket: &mut WebSocketStream<MaybeTlsStream<TcpStream>>,
) -> anyhow::Result<()> {
    let Ok(config) = lqos_config::load_config() else {
        bail!("Failed to load config");
    };
    let message = license_message(config.as_ref())?;
    let (_, _, bytes) = message.to_bytes()?;
    timeout(
        TCP_TIMEOUT,
        socket.send(tokio_tungstenite::tungstenite::Message::Binary(bytes)),
    )
    .await??;

    Ok(())
}

async fn api_request(
    request_id: u64,
    method: messages::ApiRequestType,
    url_suffix: String,
    body: Option<String>,
    reply: tokio::sync::mpsc::Sender<Message>,
) -> anyhow::Result<()> {
    // Make a request to http://127.0.0.1:9122/{url_suffix} using the specified method and body (if present),
    // and return the result (status, headers, body) to Insight as an ApiReply.
    let client = reqwest::Client::builder()
        .connect_timeout(TCP_TIMEOUT)
        .timeout(TCP_TIMEOUT)
        .build()?;

    let path = url_suffix.trim_start_matches('/');
    let url = format!("http://127.0.0.1:9122/{}", path);

    // Load license key for x-bearer header
    let bearer = match lqos_config::load_config() {
        Ok(cfg) => {
            if let Some(key) = cfg.long_term_stats.license_key.as_ref() {
                key.replace('-', "")
            } else {
                warn!("No license key found for API pass-through; x-bearer not set");
                String::new()
            }
        }
        Err(e) => {
            warn!("Failed to load config for API pass-through: {}", e);
            String::new()
        }
    };

    let mut req = match method {
        messages::ApiRequestType::Get => client.get(&url),
        messages::ApiRequestType::Post => client.post(&url),
        messages::ApiRequestType::Delete => client.delete(&url),
    };

    if !bearer.is_empty() {
        req = req.header("x-bearer", bearer);
    }

    if let Some(b) = body {
        req = req.body(b);
    }

    let (status, headers, bytes) = match req.send().await {
        Ok(resp) => {
            let status = resp.status().as_u16();
            let headers: Vec<(String, String)> = resp
                .headers()
                .iter()
                .filter_map(|(k, v)| match v.to_str() {
                    Ok(val) => Some((k.as_str().to_string(), val.to_string())),
                    Err(_) => None,
                })
                .collect();
            match resp.bytes().await {
                Ok(b) => (status, headers, b.to_vec()),
                Err(e) => {
                    warn!("API daemon response read failed: {}", e);
                    (status, headers, Vec::new())
                }
            }
        }
        Err(e) => {
            warn!("API daemon request failed: {}", e);
            (0u16, Vec::new(), Vec::new())
        }
    };

    let message = messages::WsMessage::ApiReply {
        request_id,
        status,
        headers,
        data: bytes,
    };
    let Ok((_, _, ws_bytes)) = message.to_bytes() else {
        error!("Failed to serialize ApiReply");
        return Ok(());
    };

    if let Err(e) = reply.try_send(Message::Binary(ws_bytes)) {
        match e {
            TrySendError::Full(_) => {
                warn!("Send unavailable: ApiReply queue full; dropping reply");
            }
            TrySendError::Closed(_) => {
                error!("Failed to send ApiReply: channel closed");
            }
        }
    }

    Ok(())
}

async fn shaper_snapshot_streaming(
    request_id: u64,
    reply: tokio::sync::mpsc::Sender<Message>,
) -> anyhow::Result<()> {
    // 3b (rev 857): the fourth K3-orphan — this live responder read the KERNEL
    // globals, which a bridge box never feeds, so the gateway timed out. On a
    // bridge box read the actor snapshot (the same source the batch path uses);
    // the kernel path is the inactive fallback. Field names are historical;
    // values are bits per second, and the headline is the DELIVERED (shaped)
    // rate per the display semantics.
    let (bits_per_second, shaped_bits_per_second, packets_per_second) =
        if crate::bridge_analytics::is_active() {
            crate::bridge_analytics::live_shaper_rates(&crate::bridge_analytics::snapshot())
        } else {
            (
                THROUGHPUT_TRACKER.actual_bits_per_second(),
                THROUGHPUT_TRACKER.shaped_actual_bits_per_second(),
                THROUGHPUT_TRACKER.packets_per_second.as_down_up(),
            )
        };

    // Mirror node_manager ticker throughput: send compact tuple data.
    {
        let message = messages::WsMessage::StreamingShaper {
            request_id,
            bytes_down: bits_per_second.down,
            bytes_up: bits_per_second.up,
            shaped_bytes_down: shaped_bits_per_second.down,
            shaped_bytes_up: shaped_bits_per_second.up,
            packets_down: packets_per_second.down,
            packets_up: packets_per_second.up,
        };
        let Ok((_, _, ws_bytes)) = message.to_bytes() else {
            error!("Failed to serialize StreamingShaper message");
            return Ok(());
        };
        if let Err(e) = reply.try_send(Message::Binary(ws_bytes)) {
            match e {
                TrySendError::Full(_) => {
                    warn!("Send unavailable: StreamingShaper queue full; dropping reply")
                }
                TrySendError::Closed(_) => error!("Failed to send StreamingShaper: channel closed"),
            }
        }
    }
    Ok(())
}

#[derive(Serialize, Deserialize)]
struct DeviceSnapshot {
    device_id: String,
    device_name: String,
    addresses: Vec<(std::net::IpAddr, u8)>,
    last_ping_ms: Option<f32>,
    bits_per_second: (u64, u64),
    median_tcp_rtt_ms: Option<f32>,
    tcp_retransmit_pct: (f64, f64),
}

#[derive(Serialize, Deserialize)]
struct FlowSnapshot {
    remote_ip: std::net::IpAddr,
    local_ip: std::net::IpAddr,
    src_port: u16,
    dst_port: u16,
    ip_protocol: u8,
    // Legacy Insight field name; payload value is the flow age at snapshot time.
    #[serde(rename = "last_seen_nanos")]
    age_nanos_wire: u64,
    rate_bps: (u32, u32),
    bytes_sent: (u64, u64),
    packets_sent: (u64, u64),
    tcp_retransmits: (u16, u16),
    rtt_ms: (f32, f32),
}

#[derive(Serialize, Deserialize)]
struct StreamingCircuitPayload {
    devices: Vec<DeviceSnapshot>,
    flows: Vec<FlowSnapshot>,
}

/// `insight-g11`: build the streaming-circuit flow list from the BRIDGE's active
/// flow rows.
///
/// CLOCK: the age is `now_nanos - last_seen_millis * 1e6`, i.e. the caller's
/// BOOT-CLOCK nanoseconds against the row's boot-millisecond stamp — ONE domain,
/// the same one the kernel walk uses. The snapshot's `captured_at_millis` is a
/// RAW-TSC stamp (`docs/insight_completion_feed_boot_tsc_card.md`) and is
/// deliberately NOT used here: mixing the two clocks would distort every age. A
/// flow is included when its age is within [`STREAMING_CIRCUIT_FLOW_WINDOW`],
/// inclusive at the boundary, matching the kernel walk's `>= five_minutes_ago`.
///
/// ATTRIBUTION: a row belongs to the circuit of its SUBSCRIBER ip, resolved by
/// the same [`circuit_hash_for`] the completed-flow exporter uses, so the
/// on-demand stream and the export cannot disagree.
///
/// RATE: `flow_bytes_per_second_directional` is BYTES/s of the DELIVERED
/// (shaped) series; the wire wants bits/s, so the value is multiplied by 8
/// BEFORE the u32 clamp — the `flow_row_to_summary` convention (a clamp first
/// would report 1/8 of a saturated rate on any u32-width cast).
///
/// BYTES: `bytes_sent` is the DELIVERED class (`row.shaped`), pairing with the
/// DELIVERED rate and with `packets_sent` (sent) under the rev-866 naming parity;
/// `row.actual` is the ENQUEUED/demand series and must not be reported as sent.
///
/// WIRE LIMITS: the per-flow rate map only carries flows whose first interval
/// has completed, and `FlowSnapshot::rate_bps` has no Option — an absent entry
/// reports `(0, 0)`. `rtt_ms` is the median of the direction's sample ring in
/// milliseconds, and an empty ring reports `0.0` for the same reason (the wire
/// type has no absent leg).
///
/// PURE: reads its arguments plus the shaped-devices catalog (attribution).
fn bridge_flow_snapshots(
    rows: &[analytics_ipc::FlowRow],
    rates: &fxhash::FxHashMap<analytics_ipc::FlowId, DownUpOrder<u64>>,
    now_nanos: u64,
    circuit_hash: i64,
) -> Vec<FlowSnapshot> {
    let window_nanos = STREAMING_CIRCUIT_FLOW_WINDOW.as_nanos() as u64;
    rows.iter()
        .filter_map(|row| {
            let age_nanos =
                now_nanos.saturating_sub(row.last_seen_millis.saturating_mul(1_000_000));
            if age_nanos > window_nanos {
                return None;
            }
            if circuit_hash_for_flow(row) != circuit_hash {
                return None;
            }
            let rate = rates.get(&row.id).copied().unwrap_or_default();
            Some(FlowSnapshot {
                remote_ip: row.id.remote_ip,
                local_ip: row.id.subscriber_ip,
                src_port: row.id.subscriber_port,
                dst_port: row.id.remote_port,
                ip_protocol: row.id.protocol,
                age_nanos_wire: age_nanos,
                rate_bps: (
                    clamp_u64_to_u32(rate.down.saturating_mul(8)),
                    clamp_u64_to_u32(rate.up.saturating_mul(8)),
                ),
                bytes_sent: (row.shaped.download_bytes, row.shaped.upload_bytes),
                packets_sent: (row.sent_pkts_down, row.sent_pkts_up),
                tcp_retransmits: (
                    clamp_u64_to_u16(row.tcp_retransmits_down),
                    clamp_u64_to_u16(row.tcp_retransmits_up),
                ),
                rtt_ms: (
                    median_us(&row.rtt_samples_down_us).map_or(0.0, |micros| micros / 1000.0),
                    median_us(&row.rtt_samples_up_us).map_or(0.0, |micros| micros / 1000.0),
                ),
            })
        })
        .collect()
}

/// `insight-g11`: the bridge-side streaming-circuit flow list.
///
/// A STALE snapshot is LAST-GOOD and its rows were captured on an older poll, so
/// it yields NO rows rather than freshness nobody can date. An absent/empty
/// cache is the same empty answer (its snapshot has no rows). Otherwise the rows
/// go through [`bridge_flow_snapshots`], aged against the caller's boot-clock
/// `now_nanos` (never the snapshot's raw-TSC `captured_at_millis`).
fn bridge_stream_snapshots(
    snapshot: &crate::bridge_analytics::BridgeStatsSnapshot,
    now_nanos: u64,
    circuit_hash: i64,
) -> Vec<FlowSnapshot> {
    if snapshot.stale {
        return Vec::new();
    }
    bridge_flow_snapshots(
        &snapshot.active_flows,
        &snapshot.flow_bytes_per_second_directional,
        now_nanos,
        circuit_hash,
    )
}

/// Saturating `u64` -> `u32` for a wire field with no wider representation.
fn clamp_u64_to_u32(value: u64) -> u32 {
    u32::try_from(value).unwrap_or(u32::MAX)
}

/// Saturating `u64` -> `u16` for a wire field with no wider representation.
fn clamp_u64_to_u16(value: u64) -> u16 {
    u16::try_from(value).unwrap_or(u16::MAX)
}

fn streaming_circuit_flow_snapshots(circuit_hash: i64, now_nanos: u64) -> Vec<FlowSnapshot> {
    // `insight-g11`: on a bridge box the kernel active-flow store is empty (the
    // bridge owns the flows), so the stream reads the bridge snapshot through the
    // tested bridge-side builder. The kernel walk below stays untouched for the
    // kernel case.
    if crate::bridge_analytics::is_active() {
        let snapshot = crate::bridge_analytics::snapshot();
        return bridge_stream_snapshots(&snapshot, now_nanos, circuit_hash);
    }

    let five_minutes_ago =
        now_nanos.saturating_sub(STREAMING_CIRCUIT_FLOW_WINDOW.as_nanos() as u64);
    let mut flows_out = Vec::new();

    // `.65` kernel path: the kernel active-flow snapshot (unchanged).
    for_each_active_flow_for_circuit(circuit_hash, five_minutes_ago, |flow| {
        let rtt_ms = (
            flow.rtt_nanos.down as f32 / 1_000_000.0,
            flow.rtt_nanos.up as f32 / 1_000_000.0,
        );
        flows_out.push(FlowSnapshot {
            remote_ip: flow.key.remote_ip.as_ip(),
            local_ip: flow.key.local_ip.as_ip(),
            src_port: flow.key.src_port,
            dst_port: flow.key.dst_port,
            ip_protocol: flow.key.ip_protocol,
            age_nanos_wire: flow.age_nanos(now_nanos),
            rate_bps: (flow.rate_estimate_bps.down, flow.rate_estimate_bps.up),
            bytes_sent: (flow.bytes_sent.down, flow.bytes_sent.up),
            packets_sent: (flow.packets_sent.down, flow.packets_sent.up),
            tcp_retransmits: (flow.tcp_retransmits.down, flow.tcp_retransmits.up),
            rtt_ms,
        });
    });

    flows_out
}

async fn circuit_snapshot_streaming(
    request_id: u64,
    circuit_hash: i64,
    reply: tokio::sync::mpsc::Sender<Message>,
) -> anyhow::Result<()> {
    // Helper: choose a host IP for ping (only /32 or /128)
    fn choose_host_ip(
        v4: &[(std::net::Ipv4Addr, u32)],
        v6: &[(std::net::Ipv6Addr, u32)],
    ) -> Option<std::net::IpAddr> {
        if let Some((ip, ..)) = v4.iter().find(|(_, p)| *p == 32) {
            return Some(std::net::IpAddr::V4(*ip));
        }
        if let Some((ip, ..)) = v6.iter().find(|(_, p)| *p == 128) {
            return Some(std::net::IpAddr::V6(*ip));
        }
        None
    }

    // Helper: run one ping with 1s timeout; respects disable_icmp_ping
    async fn one_ping(ip: std::net::IpAddr) -> Option<f32> {
        match crate::probe_provider::probe_round_trip_time(
            ip.to_string(),
            ProbeClass::Diagnostic,
            Duration::from_secs(1),
            Duration::from_millis(250),
        )
        .await
        {
            Ok(observation) if observation.reachable => observation.rtt_ms.map(|rtt| rtt as f32),
            Ok(_) => None,
            Err(err) => {
                debug!("Unable to sample shared RTT probe for {ip}: {err}");
                None
            }
        }
    }

    // Load network devices catalog and pick devices in the target circuit.
    // This includes dynamic circuits so circuit streaming works consistently for runtime overlays.
    let catalog = lqos_network_devices::network_devices_catalog();
    let circuit_devices = catalog
        .iter_all_devices()
        .filter(|dev| dev.circuit_hash == circuit_hash)
        .cloned()
        .collect::<Vec<_>>();

    // Aggregation holders per device hash
    use lqos_utils::units::{DownUpOrder, down_up_divide};
    #[derive(Default)]
    struct DeviceTrafficAggregate {
        bps_bytes: DownUpOrder<u64>,
        tcp_packets: DownUpOrder<u64>,
        tcp_retries: DownUpOrder<u64>,
        rtts: Vec<f32>,
    }
    let mut aggregates: std::collections::HashMap<i64, DeviceTrafficAggregate> =
        std::collections::HashMap::new();

    // 3b (rev 871): the fifth orphan-class repoint — on a bridge box the
    // per-circuit live view folds the ACTOR's per-IP rows (the DELIVERED
    // shaped series per ruling 2); the kernel raw table is the inactive
    // fallback and is never written post-K3 (the gateway `circuit_live`
    // responder previously timed out/returned nothing on a bridge box).
    if crate::bridge_analytics::is_active() {
        let snapshot = crate::bridge_analytics::snapshot();
        for (device_hash, rates) in crate::bridge_analytics::circuit_device_delivered_rates(
            &snapshot.by_ip,
            &snapshot.by_circuit_id,
            &catalog,
            circuit_hash,
        ) {
            aggregates.insert(
                device_hash,
                DeviceTrafficAggregate {
                    bps_bytes: rates.bytes,
                    tcp_packets: rates.tcp_packets,
                    tcp_retries: rates.tcp_retries,
                    rtts: rates.rtts,
                },
            );
        }
    } else {
        // Walk raw throughput data and fold into devices of this circuit
        let raw_cycle = THROUGHPUT_TRACKER
            .cycle
            .load(std::sync::atomic::Ordering::Relaxed);
        let raw = THROUGHPUT_TRACKER.raw_data.lock();
        for (xdp_ip, te) in raw.iter() {
            if !retire_check(raw_cycle, te.most_recent_cycle) {
                continue;
            }
            let device = catalog
                .device_by_hashes(te.device_hash, te.circuit_hash)
                .or_else(|| {
                    catalog
                        .device_longest_match_for_ip(xdp_ip)
                        .map(|(_, device)| device)
                });
            let matches_desired = te.circuit_hash == Some(circuit_hash)
                || device.is_some_and(|device| device.circuit_hash == circuit_hash);
            if !matches_desired {
                continue;
            }
            let Some(device_hash) = device.map(|device| device.device_hash) else {
                continue;
            };
            let agg = aggregates.entry(device_hash).or_default();
            // bytes_per_second -> later convert to bits
            agg.bps_bytes += te.bytes_per_second;
            agg.tcp_packets += te.tcp_packets;
            agg.tcp_retries += te.tcp_retransmits;
            if let Some(rtt) = te.median_latency() {
                agg.rtts.push(rtt);
            }
        }
        // raw lock dropped here
    }

    // Build device snapshots
    let mut devices_out: Vec<DeviceSnapshot> = Vec::new();
    for dev in circuit_devices {
        let agg = aggregates.remove(&dev.device_hash).unwrap_or_default();
        // Compact addresses into a single list
        let mut addresses: Vec<(std::net::IpAddr, u8)> = Vec::new();
        addresses.extend(
            dev.ipv4
                .iter()
                .map(|(ip, p)| (std::net::IpAddr::V4(*ip), *p as u8)),
        );
        addresses.extend(
            dev.ipv6
                .iter()
                .map(|(ip, p)| (std::net::IpAddr::V6(*ip), *p as u8)),
        );
        // Prepare values BEFORE await to avoid holding references across .await
        let device_id = dev.device_id.clone();
        let device_name = dev.device_name.clone();
        // Ping selection
        let ping_ip = choose_host_ip(&dev.ipv4, &dev.ipv6);
        let last_ping_ms = if let Some(ip) = ping_ip {
            one_ping(ip).await
        } else {
            None
        };
        // Compute RTT median across collected medians
        let median_tcp_rtt_ms = if agg.rtts.is_empty() {
            None
        } else {
            let mut r = agg.rtts.clone();
            r.sort_by(|a, b| a.total_cmp(b));
            Some(r[r.len() / 2])
        };
        // Compute retransmit percentage
        let tcp_retransmit_pct = if agg.tcp_packets.down == 0 && agg.tcp_packets.up == 0 {
            (0.0, 0.0)
        } else {
            down_up_divide(agg.tcp_retries, agg.tcp_packets)
        };
        // Bits per second (down, up)
        let bits_per_second = (
            agg.bps_bytes.down.saturating_mul(8),
            agg.bps_bytes.up.saturating_mul(8),
        );

        devices_out.push(DeviceSnapshot {
            device_id,
            device_name,
            addresses,
            last_ping_ms,
            bits_per_second,
            median_tcp_rtt_ms,
            tcp_retransmit_pct,
        });
    }

    let flows_out = lqos_utils::unix_time::time_since_boot()
        .map(|now_ts| {
            let now_nanos = std::time::Duration::from(now_ts).as_nanos() as u64;
            streaming_circuit_flow_snapshots(circuit_hash, now_nanos)
        })
        .unwrap_or_default();

    let payload = StreamingCircuitPayload {
        devices: devices_out,
        flows: flows_out,
    };
    let Ok(bytes) = serde_cbor::to_vec(&payload) else {
        error!("Failed to serialize StreamingCircuitPayload");
        return Ok(());
    };

    let message = messages::WsMessage::StreamingCircuit {
        request_id,
        circuit_hash,
        data: bytes,
    };
    let Ok((_, _, ws_bytes)) = message.to_bytes() else {
        error!("Failed to serialize StreamingCircuit message");
        return Ok(());
    };
    if let Err(e) = reply.try_send(Message::Binary(ws_bytes)) {
        match e {
            TrySendError::Full(_) => {
                warn!("Send unavailable: StreamingCircuit queue full; dropping reply")
            }
            TrySendError::Closed(_) => error!("Failed to send StreamingCircuit: channel closed"),
        }
    }
    Ok(())
}

async fn tree_snapshot_streaming(
    request_id: u64,
    reply: tokio::sync::mpsc::Sender<Message>,
) -> anyhow::Result<()> {
    #[derive(Serialize, Deserialize)]
    struct LiveNetworkTransport {
        name: String,
        max_throughput: (f64, f64),
        current_throughput: (u64, u64),
        current_packets: (u64, u64),
        current_tcp_packets: (u64, u64),
        current_udp_packets: (u64, u64),
        current_icmp_packets: (u64, u64),
        current_retransmits: (u64, u64),
        current_marks: (u64, u64),
        current_drops: (u64, u64),
        rtts: Vec<f32>,
        parents: Vec<usize>,
        immediate_parent: Option<usize>,
        #[serde(rename = "type")]
        node_type: Option<String>,
    }

    // Use the same data source as local_api::network_tree
    let result: Vec<(usize, LiveNetworkTransport)> =
        lqos_network_devices::with_network_json_read(|net_json| {
            net_json
                .get_nodes_when_ready()
                .iter()
                .enumerate()
                .map(|(i, n)| {
                    let t = n.clone_to_transit();
                    let mapped = LiveNetworkTransport {
                        name: t.name,
                        max_throughput: t.max_throughput,
                        current_throughput: t.current_throughput,
                        current_packets: t.current_packets,
                        current_tcp_packets: t.current_tcp_packets,
                        current_udp_packets: t.current_udp_packets,
                        current_icmp_packets: t.current_icmp_packets,
                        current_retransmits: t.current_retransmits,
                        current_marks: t.current_marks,
                        current_drops: t.current_drops,
                        rtts: t.rtts,
                        parents: t.parents,
                        immediate_parent: t.immediate_parent,
                        node_type: t.node_type,
                    };
                    (i, mapped)
                })
                .collect()
        });

    let Ok(bytes) = serde_cbor::to_vec(&result) else {
        error!("Failed to serialize LiveNetworkTransport payload");
        return Ok(());
    };

    let message = messages::WsMessage::StreamingShaperTree {
        request_id,
        data: bytes,
    };
    let Ok((_, _, ws_bytes)) = message.to_bytes() else {
        error!("Failed to serialize StreamingShaperTree message");
        return Ok(());
    };
    if let Err(e) = reply.try_send(Message::Binary(ws_bytes)) {
        match e {
            TrySendError::Full(_) => {
                warn!("Send unavailable: StreamingShaperTree queue full; dropping reply")
            }
            TrySendError::Closed(_) => error!("Failed to send StreamingShaperTree: channel closed"),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{ActiveFlowSnapshotTestContext, active_flow_entry};
    use crate::throughput_tracker::flow_data::{
        FlowbeeEffectiveDirection, RttBuffer, RttData, replace_active_flows_for_test,
        replace_active_flows_live_for_test,
    };
    use crate::throughput_tracker::{RawThroughputTestEntry, replace_raw_throughput_for_test};
    use lqos_config::ShapedDevice;
    use lqos_utils::hash_to_i64;
    use lqos_utils::units::DownUpOrder;
    use std::net::Ipv4Addr;

    #[test]
    fn encode_ws_binary_round_trips_begin_ingest() {
        let encoded = encode_ws_binary(
            &messages::WsMessage::BeginIngest {
                unique_id: 42,
                n_chunks: 7,
            },
            "BeginIngest",
        )
        .expect("BeginIngest should encode");

        let Message::Binary(bytes) = encoded else {
            panic!("BeginIngest should encode to a binary websocket frame");
        };

        match messages::WsMessage::from_bytes(&bytes).expect("BeginIngest should decode") {
            messages::WsMessage::BeginIngest {
                unique_id,
                n_chunks,
            } => {
                assert_eq!(unique_id, 42);
                assert_eq!(n_chunks, 7);
            }
            other => panic!("unexpected decoded message: {other:?}"),
        }
    }

    #[test]
    fn streaming_circuit_flow_snapshots_filter_snapshot_by_age_and_circuit() {
        let _ctx = ActiveFlowSnapshotTestContext::with_shaped_devices(
            "streaming-circuit-test",
            vec![ShapedDevice {
                circuit_id: "insight-circuit".to_string(),
                circuit_name: "Insight Circuit".to_string(),
                device_id: "insight-device".to_string(),
                device_name: "Insight Device".to_string(),
                parent_node: "Parent".to_string(),
                ipv4: vec![(Ipv4Addr::new(192, 0, 2, 52), 32)],
                ..Default::default()
            }],
        );
        let circuit_hash = hash_to_i64("insight-circuit");
        let now_nanos = 1_000_000_000_000;
        let mut hash_matched = active_flow_entry(
            [192, 0, 2, 99],
            [198, 51, 100, 62],
            50_002,
            now_nanos - 10_000_000_000,
            DownUpOrder::new(30_000, 40_000),
            DownUpOrder::new(1_000, 2_000),
            DownUpOrder::new(10, 20),
        );
        hash_matched.1.0.circuit_hash = Some(circuit_hash);
        let mut ip_matched = active_flow_entry(
            [192, 0, 2, 52],
            [198, 51, 100, 60],
            50_000,
            now_nanos - 1_000_000_000,
            DownUpOrder::new(30_000, 40_000),
            DownUpOrder::new(1_000, 2_000),
            DownUpOrder::new(10, 20),
        );
        let mut rtt = RttBuffer::new(
            RttData::from_nanos(12_000_000),
            FlowbeeEffectiveDirection::Download,
            now_nanos,
        );
        rtt.push(
            RttData::from_nanos(12_000_000),
            FlowbeeEffectiveDirection::Download,
            now_nanos,
        );
        rtt.push(
            RttData::from_nanos(34_000_000),
            FlowbeeEffectiveDirection::Upload,
            now_nanos,
        );
        rtt.push(
            RttData::from_nanos(34_000_000),
            FlowbeeEffectiveDirection::Upload,
            now_nanos,
        );
        ip_matched.1.0.set_rtt_buffer(rtt);

        replace_active_flows_for_test(vec![
            ip_matched,
            active_flow_entry(
                [192, 0, 2, 52],
                [198, 51, 100, 61],
                50_001,
                now_nanos - 301_000_000_000,
                DownUpOrder::new(30_000, 40_000),
                DownUpOrder::new(1_000, 2_000),
                DownUpOrder::new(10, 20),
            ),
            active_flow_entry(
                [192, 0, 2, 52],
                [198, 51, 100, 64],
                50_004,
                now_nanos - STREAMING_CIRCUIT_FLOW_WINDOW.as_nanos() as u64,
                DownUpOrder::new(30_000, 40_000),
                DownUpOrder::new(1_000, 2_000),
                DownUpOrder::new(10, 20),
            ),
            hash_matched,
            active_flow_entry(
                [192, 0, 2, 53],
                [198, 51, 100, 63],
                50_003,
                now_nanos - 1_000_000_000,
                DownUpOrder::new(30_000, 40_000),
                DownUpOrder::new(1_000, 2_000),
                DownUpOrder::new(10, 20),
            ),
        ]);

        let flows = streaming_circuit_flow_snapshots(circuit_hash, now_nanos);

        assert_eq!(flows.len(), 3);
        let mut remote_ips = flows
            .iter()
            .map(|flow| flow.remote_ip.to_string())
            .collect::<Vec<_>>();
        remote_ips.sort();
        assert_eq!(
            remote_ips,
            vec!["198.51.100.60", "198.51.100.62", "198.51.100.64"]
        );
        let ip_matched = flows
            .iter()
            .find(|flow| flow.remote_ip.to_string() == "198.51.100.60")
            .expect("IP-matched flow should be included");
        assert_eq!(ip_matched.age_nanos_wire, 1_000_000_000);
        let wire_flow = serde_json::to_value(ip_matched).expect("flow should serialize");
        assert_eq!(wire_flow["last_seen_nanos"], 1_000_000_000);
        assert!(wire_flow.get("age_nanos").is_none());
        assert_eq!(ip_matched.rate_bps, (30_000, 40_000));
        assert_eq!(ip_matched.bytes_sent, (1_000, 2_000));
        assert_eq!(ip_matched.packets_sent, (10, 20));
        assert_eq!(ip_matched.tcp_retransmits, (1, 2));
        assert_eq!(ip_matched.rtt_ms, (14.0, 35.0));

        replace_active_flows_live_for_test(Vec::new());
        assert_eq!(
            streaming_circuit_flow_snapshots(circuit_hash, now_nanos).len(),
            3
        );
    }

    /// `insight-g11`: a bridge row maps field-for-field into the streaming wire
    /// shape — boot-clock age, DELIVERED bytes, bytes/s→bits/s (×8) with the
    /// clamp applied after the multiply, µs→ms medians, and the documented `0.0`
    /// for an empty RTT ring.
    #[test]
    fn bridge_flow_snapshots_map_a_row_to_the_streaming_wire_shape() {
        let _ctx = ActiveFlowSnapshotTestContext::with_shaped_devices(
            "g11-streaming-bridge-map",
            vec![ShapedDevice {
                circuit_id: "g11-circuit".to_string(),
                circuit_name: "G11 Circuit".to_string(),
                device_id: "g11-device".to_string(),
                device_name: "G11 Device".to_string(),
                parent_node: "Parent".to_string(),
                ipv4: vec![(Ipv4Addr::new(192, 0, 2, 52), 32)],
                ..Default::default()
            }],
        );
        let circuit_hash = hash_to_i64("g11-circuit");
        let row = analytics_ipc::FlowRow {
            id: analytics_ipc::FlowId {
                circuit_id: 7,
                flow_hash: 9,
                subscriber_ip: std::net::IpAddr::V4(Ipv4Addr::new(192, 0, 2, 52)),
                remote_ip: std::net::IpAddr::V4(Ipv4Addr::new(198, 51, 100, 62)),
                subscriber_port: 50_002,
                remote_port: 443,
                protocol: 6,
            },
            actual: analytics_ipc::DirectionalCounters {
                download_bytes: 1_000,
                upload_bytes: 2_000,
            },
            // rev 866 parity: `actual` is ENQUEUED/demand, `shaped` is
            // DELIVERED/sent — the stream must report the shaped pair.
            shaped: analytics_ipc::DirectionalCounters {
                download_bytes: 700,
                upload_bytes: 900,
            },
            sent_pkts_down: 10,
            sent_pkts_up: 20,
            tcp_retransmits_down: u64::from(u16::MAX) + 1,
            tcp_retransmits_up: 2,
            rtt_samples_down_us: vec![12_000, 34_000],
            rtt_samples_up_us: Vec::new(),
            last_seen_millis: 4_000,
            ..Default::default()
        };
        let mut rates = fxhash::FxHashMap::default();
        rates.insert(
            row.id.clone(),
            // BYTES/s: 1_250 -> 10_000 bits/s; the other direction is far beyond
            // the wire's u32 bits/s width, so the multiply-then-clamp saturates.
            DownUpOrder::new(1_250, u64::from(u32::MAX) + 5),
        );

        let flows = bridge_flow_snapshots(&[row], &rates, 10_000_000_000, circuit_hash);

        assert_eq!(flows.len(), 1, "the one matching flow is reported");
        let flow = &flows[0];
        assert_eq!(
            (flow.local_ip.to_string(), flow.remote_ip.to_string()),
            ("192.0.2.52".to_string(), "198.51.100.62".to_string()),
            "local = subscriber, remote = remote peer"
        );
        assert_eq!(
            (flow.src_port, flow.dst_port, flow.ip_protocol),
            (50_002, 443, 6),
            "ports and protocol map straight across"
        );
        assert_eq!(
            flow.age_nanos_wire,
            6_000 * 1_000_000,
            "age is now_nanos - last_seen_millis*1e6, both boot-clock nanoseconds"
        );
        assert_eq!(
            flow.rate_bps,
            (10_000, u32::MAX),
            "bytes/s is multiplied by 8 BEFORE the u32 clamp (1_250 B/s -> 10_000 bps; an over-range rate saturates)"
        );
        assert_eq!(
            flow.bytes_sent,
            (700, 900),
            "bytes_sent is the DELIVERED (shaped) class, never the enqueued demand"
        );
        assert_eq!(flow.packets_sent, (10, 20));
        assert_eq!(
            flow.tcp_retransmits,
            (u16::MAX, 2),
            "an over-range retransmit count clamps to u16"
        );
        assert_eq!(
            flow.rtt_ms,
            (34.0, 0.0),
            "the direction's median sample in ms (upper median, as the exporter does); the empty up ring reports 0.0"
        );
    }

    /// `insight-g11`: only rows of the requested CIRCUIT and only inside the
    /// window are reported; a flow with no rate entry reports zeros (its first
    /// interval has not completed), and a flow with no catalog owner is dropped.
    #[test]
    fn bridge_flow_snapshots_select_the_circuit_and_the_window() {
        let _ctx = ActiveFlowSnapshotTestContext::with_shaped_devices(
            "g11-streaming-bridge-select",
            vec![
                ShapedDevice {
                    circuit_id: "g11-circuit".to_string(),
                    circuit_name: "G11 Circuit".to_string(),
                    device_id: "g11-device".to_string(),
                    device_name: "G11 Device".to_string(),
                    parent_node: "Parent".to_string(),
                    ipv4: vec![(Ipv4Addr::new(192, 0, 2, 52), 32)],
                    ..Default::default()
                },
                ShapedDevice {
                    circuit_id: "g11-sibling".to_string(),
                    circuit_name: "G11 Sibling".to_string(),
                    device_id: "g11-sibling-device".to_string(),
                    device_name: "G11 Sibling Device".to_string(),
                    parent_node: "Parent".to_string(),
                    ipv4: vec![(Ipv4Addr::new(192, 0, 2, 53), 32)],
                    ..Default::default()
                },
            ],
        );
        let circuit_hash = hash_to_i64("g11-circuit");
        let row = |octets: [u8; 4], last_seen_millis: u64, flow_hash: u64| analytics_ipc::FlowRow {
            id: analytics_ipc::FlowId {
                circuit_id: 1,
                flow_hash,
                subscriber_ip: std::net::IpAddr::V4(Ipv4Addr::from(octets)),
                remote_ip: std::net::IpAddr::V4(Ipv4Addr::new(198, 51, 100, 1)),
                subscriber_port: 50_000,
                remote_port: 443,
                protocol: 6,
            },
            last_seen_millis,
            ..Default::default()
        };
        // now = 400_000 boot-ms in nanoseconds; window 300 s ⇒ the boundary row
        // (last seen exactly 300_000 ms ago) is INCLUSIVE.
        let now_nanos = 400_000 * 1_000_000;
        let rows = [
            row([192, 0, 2, 52], 399_000, 1),  // target, fresh, no rate entry
            row([192, 0, 2, 52], 100_000, 2),  // target, exactly at the boundary
            row([192, 0, 2, 52], 99_999, 3),   // target, one ms too old
            row([192, 0, 2, 53], 399_000, 4),  // sibling circuit
            row([203, 0, 113, 7], 399_000, 5), // no catalog owner
        ];

        let flows = bridge_flow_snapshots(
            &rows,
            &fxhash::FxHashMap::default(),
            now_nanos,
            circuit_hash,
        );

        let mut ages_ms: Vec<u64> = flows
            .iter()
            .map(|flow| flow.age_nanos_wire / 1_000_000)
            .collect();
        ages_ms.sort_unstable();
        assert_eq!(
            ages_ms,
            vec![1_000, 300_000],
            "only the fresh target rows survive the window and the circuit filter"
        );
        assert!(
            flows.iter().all(|flow| flow.rate_bps == (0, 0)),
            "a flow with no rate entry reports zeros, never a fabricated rate"
        );
    }

    /// `insight-g11`: a stale (last-good) snapshot and an absent one both yield
    /// an empty list — never rows nobody can date.
    #[test]
    fn bridge_stream_snapshots_refuse_a_stale_or_empty_snapshot() {
        let _ctx = ActiveFlowSnapshotTestContext::with_shaped_devices(
            "g11-streaming-bridge-stale",
            vec![ShapedDevice {
                circuit_id: "g11-stale-circuit".to_string(),
                circuit_name: "G11 Stale Circuit".to_string(),
                device_id: "g11-stale-device".to_string(),
                device_name: "G11 Stale Device".to_string(),
                parent_node: "Parent".to_string(),
                ipv4: vec![(Ipv4Addr::new(192, 0, 2, 52), 32)],
                ..Default::default()
            }],
        );
        let circuit_hash = hash_to_i64("g11-stale-circuit");
        let now_nanos = 500_000 * 1_000_000;
        let row = analytics_ipc::FlowRow {
            id: analytics_ipc::FlowId {
                subscriber_ip: std::net::IpAddr::V4(Ipv4Addr::new(192, 0, 2, 52)),
                ..Default::default()
            },
            last_seen_millis: 499_000,
            ..Default::default()
        };
        let row_id = row.id.clone();
        let stale = crate::bridge_analytics::BridgeStatsSnapshot {
            stale: true,
            captured_at_millis: 500_000,
            active_flows: vec![row.clone()],
            ..Default::default()
        };
        assert!(
            bridge_stream_snapshots(&stale, now_nanos, circuit_hash).is_empty(),
            "a stale snapshot must not be reported as live flows"
        );

        // REV-T1: the rate must survive the GATE — feed it through the snapshot's
        // directional BYTES/s map and assert the emitted bits/s on the resulting
        // row (`bridge_flow_snapshots` alone is already covered separately).
        let mut rates = fxhash::FxHashMap::default();
        rates.insert(row_id, DownUpOrder::new(1_250, 2_000));
        let fresh = crate::bridge_analytics::BridgeStatsSnapshot {
            stale: false,
            captured_at_millis: 500_000,
            active_flows: vec![row],
            flow_bytes_per_second_directional: rates,
            ..Default::default()
        };
        let flows = bridge_stream_snapshots(&fresh, now_nanos, circuit_hash);
        assert_eq!(
            flows.len(),
            1,
            "the same row IS reported by a fresh snapshot (the stale gate is the only difference)"
        );
        assert_eq!(
            flows[0].rate_bps,
            (10_000, 16_000),
            "the gated emit carries the ×8 bits/s rate from the snapshot's bytes/s map"
        );

        let absent = crate::bridge_analytics::BridgeStatsSnapshot::default();
        assert!(
            bridge_stream_snapshots(&absent, now_nanos, circuit_hash).is_empty(),
            "an absent (pre-first-poll) cache yields no rows"
        );
    }

    /// `insight-g11` REV-C2: the age and the window live in the BOOT clock. The
    /// snapshot's `captured_at_millis` is a raw-TSC stamp; the fixture sets it to
    /// an absurd value so any implementation that ages rows against it would
    /// pick the wrong row here.
    #[test]
    fn bridge_stream_snapshots_age_rows_on_the_boot_clock_not_the_tsc_capture() {
        let _ctx = ActiveFlowSnapshotTestContext::with_shaped_devices(
            "g11-streaming-bridge-clock",
            vec![ShapedDevice {
                circuit_id: "g11-clock-circuit".to_string(),
                circuit_name: "G11 Clock Circuit".to_string(),
                device_id: "g11-clock-device".to_string(),
                device_name: "G11 Clock Device".to_string(),
                parent_node: "Parent".to_string(),
                ipv4: vec![(Ipv4Addr::new(192, 0, 2, 52), 32)],
                ..Default::default()
            }],
        );
        let circuit_hash = hash_to_i64("g11-clock-circuit");
        let row = |last_seen_millis: u64| analytics_ipc::FlowRow {
            id: analytics_ipc::FlowId {
                subscriber_ip: std::net::IpAddr::V4(Ipv4Addr::new(192, 0, 2, 52)),
                ..Default::default()
            },
            last_seen_millis,
            ..Default::default()
        };
        let snapshot = crate::bridge_analytics::BridgeStatsSnapshot {
            stale: false,
            // Raw-TSC noise, unrelated to the boot clock on purpose.
            captured_at_millis: 7,
            active_flows: vec![
                row(299_999), // 2 ms old against the injected now
                row(0),       // 300_001 ms old: one ms beyond the 300 s window
            ],
            ..Default::default()
        };

        let flows = bridge_stream_snapshots(&snapshot, 300_001 * 1_000_000, circuit_hash);

        assert_eq!(
            flows.len(),
            1,
            "the boot-clock window selects the fresh row even though captured_at_millis is 7"
        );
        assert_eq!(
            flows[0].age_nanos_wire, 2_000_000,
            "age is measured from the caller's boot-clock now, not the snapshot stamp"
        );
    }

    /// `insight-g11` (the review pattern that bounced the last three units): the
    /// production dispatch must CALL the tested bridge builder from inside the
    /// bridge branch. The dispatch needs process-global bridge mode and a cached
    /// snapshot, so a source-position/content guard is the only cheap pin (the
    /// same call the g5/g10 guards make for their emit sites).
    #[test]
    fn streaming_dispatch_calls_the_tested_bridge_builder() {
        /// The brace-matched body of the block starting at `start`.
        fn block_body(source: &str, start: usize) -> &str {
            let mut depth = 0usize;
            for (offset, ch) in source[start..].char_indices() {
                match ch {
                    '{' => depth += 1,
                    '}' => {
                        depth -= 1;
                        if depth == 0 {
                            return &source[start..start + offset];
                        }
                    }
                    _ => {}
                }
            }
            panic!("unbalanced braces around the bridge dispatch");
        }

        let source = include_str!("control_channel.rs");
        let production = &source[..source.find("\nmod tests {").expect("test module present")];
        let function = production
            .find("fn streaming_circuit_flow_snapshots(")
            .expect("the streaming flow builder is present");
        let rest = &production[function..];
        let end = rest.find("\nfn ").unwrap_or(rest.len());
        let function = &rest[..end];
        let dispatch = function
            .find("if crate::bridge_analytics::is_active() {")
            .expect("the bridge dispatch is present");
        let body = block_body(function, dispatch);
        assert!(
            body.contains("return bridge_stream_snapshots(&snapshot, now_nanos, circuit_hash)"),
            "the bridge branch must RETURN the tested builder's result (never a mirrored expression)"
        );
        assert!(
            !body.contains("for_each_active_flow_for_circuit"),
            "the bridge branch must not fall back to the kernel's dead store"
        );
    }

    #[tokio::test]
    async fn circuit_snapshot_streaming_aggregates_only_fresh_raw_device_rows() {
        // The bridge snapshot wins when the actor is live; this test covers the
        // raw-throughput fallback, so it pins the fallback side of that split.
        let _mode = crate::bridge_analytics::with_bridge_mode(false);
        let _ctx = ActiveFlowSnapshotTestContext::with_shaped_devices(
            "streaming-circuit-raw-test",
            vec![ShapedDevice {
                circuit_id: "raw-circuit".to_string(),
                circuit_name: "Raw Circuit".to_string(),
                device_id: "raw-device".to_string(),
                device_name: "Raw Device".to_string(),
                parent_node: "Parent".to_string(),
                ipv4: vec![(Ipv4Addr::new(192, 0, 2, 0), 24)],
                ..Default::default()
            }],
        );
        let circuit_hash = hash_to_i64("raw-circuit");
        let device_hash = hash_to_i64("raw-device");
        let _raw_guard = replace_raw_throughput_for_test(
            100,
            vec![
                RawThroughputTestEntry {
                    ip: lqos_utils::XdpIpAddress::from_ip(Ipv4Addr::new(192, 0, 2, 10).into()),
                    circuit_hash: Some(circuit_hash),
                    device_hash: Some(device_hash),
                    most_recent_cycle: 99,
                    bytes_per_second: DownUpOrder::new(1_000, 2_000),
                    tcp_packets: DownUpOrder::new(100, 200),
                    tcp_retransmits: DownUpOrder::new(10, 20),
                },
                RawThroughputTestEntry {
                    ip: lqos_utils::XdpIpAddress::from_ip(Ipv4Addr::new(192, 0, 2, 11).into()),
                    circuit_hash: Some(circuit_hash),
                    device_hash: Some(device_hash),
                    most_recent_cycle: 60,
                    bytes_per_second: DownUpOrder::new(9_000, 9_000),
                    tcp_packets: DownUpOrder::new(900, 900),
                    tcp_retransmits: DownUpOrder::new(90, 90),
                },
                RawThroughputTestEntry {
                    ip: lqos_utils::XdpIpAddress::from_ip(Ipv4Addr::new(192, 0, 2, 12).into()),
                    circuit_hash: Some(circuit_hash),
                    device_hash: Some(device_hash),
                    most_recent_cycle: 70,
                    bytes_per_second: DownUpOrder::new(100, 200),
                    tcp_packets: DownUpOrder::new(10, 20),
                    tcp_retransmits: DownUpOrder::new(1, 2),
                },
            ],
        );
        let now_nanos = std::time::Duration::from(
            lqos_utils::unix_time::time_since_boot()
                .expect("test system clock should report time since boot"),
        )
        .as_nanos() as u64;
        replace_active_flows_for_test(vec![
            active_flow_entry(
                [192, 0, 2, 10],
                [198, 51, 100, 70],
                50_010,
                now_nanos.saturating_sub(1_000_000_000),
                DownUpOrder::new(30_000, 40_000),
                DownUpOrder::new(1_000, 2_000),
                DownUpOrder::new(10, 20),
            ),
            active_flow_entry(
                [192, 0, 2, 12],
                [198, 51, 100, 72],
                50_012,
                now_nanos.saturating_sub(1_000_000_000),
                DownUpOrder::new(30_000, 40_000),
                DownUpOrder::new(1_000, 2_000),
                DownUpOrder::new(10, 20),
            ),
        ]);
        let (tx, mut rx) = tokio::sync::mpsc::channel(1);

        circuit_snapshot_streaming(77, circuit_hash, tx)
            .await
            .expect("streaming circuit snapshot should send");

        let Some(Message::Binary(bytes)) = rx.recv().await else {
            panic!("streaming circuit should emit one binary frame");
        };
        let messages::WsMessage::StreamingCircuit {
            request_id,
            circuit_hash: payload_circuit_hash,
            data,
        } = messages::WsMessage::from_bytes(&bytes).expect("streaming circuit should decode")
        else {
            panic!("unexpected websocket message");
        };
        assert_eq!(request_id, 77);
        assert_eq!(payload_circuit_hash, circuit_hash);
        let payload: StreamingCircuitPayload =
            serde_cbor::from_slice(&data).expect("streaming circuit payload should decode");

        assert_eq!(payload.devices.len(), 1);
        assert_eq!(payload.devices[0].device_id, "raw-device");
        assert_eq!(payload.devices[0].bits_per_second, (8_000, 16_000));
        assert_eq!(payload.devices[0].tcp_retransmit_pct, (0.1, 0.1));
        let mut flow_ips = payload
            .flows
            .iter()
            .map(|flow| flow.remote_ip.to_string())
            .collect::<Vec<_>>();
        flow_ips.sort();
        assert_eq!(flow_ips, vec!["198.51.100.70", "198.51.100.72"]);
    }

    #[test]
    fn streaming_flow_snapshot_decodes_legacy_last_seen_nanos_wire_field() {
        let decoded: FlowSnapshot = serde_json::from_value(serde_json::json!({
            "remote_ip": "198.51.100.62",
            "local_ip": "192.0.2.99",
            "src_port": 443,
            "dst_port": 50002,
            "ip_protocol": 6,
            "last_seen_nanos": 1_000_000_000_u64,
            "rate_bps": [30_000, 40_000],
            "bytes_sent": [1_000, 2_000],
            "packets_sent": [10, 20],
            "tcp_retransmits": [1, 2],
            "rtt_ms": [12.0, 34.0]
        }))
        .expect("legacy flow snapshot should deserialize");

        assert_eq!(decoded.age_nanos_wire, 1_000_000_000);
    }

    #[test]
    fn license_message_reports_the_host_hardware_pair() {
        let mut config = lqos_config::Config::default();
        config.long_term_stats.license_key =
            Some("11111111-2222-3333-4444-555555555555".to_string());
        let expected =
            lqos_config::hardware_fingerprint().map(lqos_config::HardwareFingerprint::wire_parts);

        match license_message(&config).expect("a valid license key must build a License message") {
            messages::WsMessage::License {
                hardware_id,
                provenance,
                ..
            } => {
                match expected {
                    Some((id, source)) => {
                        assert_eq!(hardware_id.as_deref(), Some(id.as_str()));
                        assert_eq!(provenance.as_deref(), Some(source.as_str()));
                    }
                    None => {
                        assert_eq!(hardware_id, None, "a host with no fingerprint sends no id");
                        assert_eq!(
                            provenance, None,
                            "a host with no fingerprint sends no source"
                        );
                    }
                }
                // The builder must never split the pair: id and provenance are
                // both present or both absent.
                assert_eq!(
                    hardware_id.is_some(),
                    provenance.is_some(),
                    "hardware_id and provenance must be produced together"
                );
            }
            other => panic!("unexpected license message: {other:?}"),
        }
    }

    #[test]
    fn license_message_reports_the_build_shaper_version() {
        let mut config = lqos_config::Config::default();
        config.long_term_stats.license_key =
            Some("11111111-2222-3333-4444-555555555555".to_string());

        match license_message(&config).expect("a valid license key must build a License message") {
            messages::WsMessage::License { shaper_version, .. } => {
                // The sign-up start request reuses this same helper; keep the
                // one source of truth for what version the shaper claims.
                assert_eq!(shaper_version, current_shaper_version());
            }
            other => panic!("unexpected license message: {other:?}"),
        }
    }

    #[test]
    fn license_message_rejects_missing_and_malformed_keys() {
        let mut config = lqos_config::Config::default();
        config.long_term_stats.license_key = None;
        assert!(
            license_message(&config).is_err(),
            "a missing license key must not build a License message"
        );

        for malformed in ["", "   ", "not-a-uuid", "1111111122223333444455555555555"] {
            config.long_term_stats.license_key = Some(malformed.to_string());
            assert!(
                license_message(&config).is_err(),
                "license key {malformed:?} must be rejected"
            );
        }
    }

    #[test]
    fn fresh_protocol_state_serializes_v2() {
        let state = ProtocolNegotiation::new();
        assert_eq!(state.snapshot(), WireProtocolSnapshot::FRESH);
        assert_eq!(state.snapshot().protocol, None);
        assert_eq!(state.snapshot().effective_protocol(), 2);
    }

    #[test]
    fn valid_welcome_without_protocol_falls_back_to_sticky_v2_once() {
        let mut state = ProtocolNegotiation::new();
        assert_eq!(
            state.apply_welcome(true, None),
            WelcomeTransition::FallbackV2
        );
        assert_eq!(state.snapshot(), WireProtocolSnapshot { protocol: Some(2) });
        // A second legacy reconnect must not log another fallback transition.
        assert_eq!(state.apply_welcome(true, None), WelcomeTransition::StayedV2);
    }

    #[test]
    fn invalid_welcome_cannot_authorize_or_negotiate_v3() {
        let mut state = ProtocolNegotiation::new();
        assert_eq!(
            state.apply_welcome(false, Some(3)),
            WelcomeTransition::Ignored
        );
        assert_eq!(state.snapshot(), WireProtocolSnapshot::FRESH);
        assert_ne!(state.snapshot().protocol, Some(3));
    }

    #[test]
    fn protocol_three_alone_negotiates_v3() {
        let mut state = ProtocolNegotiation::new();
        assert_eq!(
            state.apply_welcome(true, Some(3)),
            WelcomeTransition::NegotiatedV3
        );
        assert_eq!(state.snapshot().protocol, Some(3));
        assert_eq!(state.snapshot().effective_protocol(), 3);
        assert_eq!(
            state.apply_welcome(true, Some(3)),
            WelcomeTransition::StayedV3
        );
    }

    #[test]
    fn other_protocol_values_fall_back_to_sticky_v2() {
        for other in [Some(0u8), Some(2), Some(4), Some(255)] {
            let mut state = ProtocolNegotiation::new();
            assert_eq!(
                state.apply_welcome(true, other),
                WelcomeTransition::FallbackV2,
                "protocol {other:?} must fall back"
            );
            assert_eq!(state.snapshot().protocol, Some(2));
        }
    }

    #[test]
    fn v3_disconnect_clears_transient_state_then_legacy_locks_v2() {
        let mut state = ProtocolNegotiation::new();
        assert_eq!(
            state.apply_welcome(true, Some(3)),
            WelcomeTransition::NegotiatedV3
        );
        state.on_disconnect();
        assert_eq!(
            state.snapshot(),
            WireProtocolSnapshot::FRESH,
            "transient v3 is cleared on disconnect"
        );

        assert_eq!(
            state.apply_welcome(true, None),
            WelcomeTransition::FallbackV2
        );
        state.on_disconnect();
        assert_eq!(
            state.snapshot().protocol,
            Some(2),
            "sticky v2 survives disconnect"
        );
        assert_eq!(
            state.apply_welcome(true, Some(3)),
            WelcomeTransition::StayedV2,
            "a later v3 server cannot upgrade a sticky v2 process"
        );
        assert_eq!(state.snapshot().protocol, Some(2));
    }

    #[test]
    fn legacy_then_v3_stays_v2() {
        let mut state = ProtocolNegotiation::new();
        assert_eq!(
            state.apply_welcome(true, Some(2)),
            WelcomeTransition::FallbackV2
        );
        assert_eq!(
            state.apply_welcome(true, Some(3)),
            WelcomeTransition::StayedV2
        );
        assert_eq!(state.snapshot().protocol, Some(2));
        assert_eq!(state.snapshot().effective_protocol(), 2);
    }

    #[test]
    fn v3_reconnect_reaches_v3_again_without_sticky_v2() {
        let mut state = ProtocolNegotiation::new();
        state.apply_welcome(true, Some(3));
        state.on_disconnect();
        assert_eq!(
            state.apply_welcome(true, Some(3)),
            WelcomeTransition::NegotiatedV3
        );
        assert_eq!(state.snapshot().protocol, Some(3));
    }

    #[test]
    fn reconnect_downgrade_drops_queued_v3_and_same_protocol_reconnect_allows_it() {
        let chunks = vec![vec![0x03, 0xaa]];
        let mut state = ProtocolNegotiation::new();
        assert_eq!(
            state.apply_welcome(true, Some(3)),
            WelcomeTransition::NegotiatedV3
        );
        assert!(chunks_permitted_on_connection(
            WireEncoding::V3,
            state.snapshot()
        ));

        // A transient disconnect clears v3, so queued v3 is not permitted.
        state.on_disconnect();
        assert!(!chunks_permitted_on_connection(
            WireEncoding::V3,
            state.snapshot()
        ));

        // Same-protocol reconnect re-enables the queued v3 payload.
        assert_eq!(
            state.apply_welcome(true, Some(3)),
            WelcomeTransition::NegotiatedV3
        );
        assert!(chunks_permitted_on_connection(
            WireEncoding::V3,
            state.snapshot()
        ));

        // A reconnect that negotiates v2 locks sticky v2 and drops queued v3.
        state.on_disconnect();
        assert_eq!(
            state.apply_welcome(true, Some(2)),
            WelcomeTransition::FallbackV2
        );
        assert!(!chunks_permitted_on_connection(
            WireEncoding::V3,
            state.snapshot()
        ));
        assert!(chunks_permitted_on_connection(
            WireEncoding::V2,
            state.snapshot()
        ));
        let diagnostic = prepare_chunks_for_send(chunks, 9, WireEncoding::V3, state.snapshot())
            .expect_err("queued v3 must be dropped on a non-v3 connection");
        assert!(diagnostic.to_lowercase().contains("stale"), "{diagnostic}");
    }

    #[test]
    fn queued_encoding_guard_rejects_stale_v3_on_v2_and_keeps_v2_compatible() {
        let v3 = WireProtocolSnapshot { protocol: Some(3) };
        let v2 = WireProtocolSnapshot { protocol: Some(2) };
        assert!(chunks_permitted_on_connection(WireEncoding::V3, v3));
        assert!(!chunks_permitted_on_connection(WireEncoding::V3, v2));
        assert!(!chunks_permitted_on_connection(
            WireEncoding::V3,
            WireProtocolSnapshot::FRESH
        ));
        for snapshot in [WireProtocolSnapshot::FRESH, v2, v3] {
            assert!(
                chunks_permitted_on_connection(WireEncoding::V2, snapshot),
                "queued v2 stays compatible with protocol {:?}",
                snapshot.protocol
            );
        }
    }

    #[test]
    fn send_guard_keeps_permitted_chunks_unchanged_and_diagnoses_stale_drops() {
        let chunks = vec![vec![1u8, 2, 3], vec![4, 5]];
        let v3 = WireProtocolSnapshot { protocol: Some(3) };
        let v2 = WireProtocolSnapshot { protocol: Some(2) };

        for (encoding, snapshot) in [
            (WireEncoding::V3, v3),
            (WireEncoding::V2, v2),
            (WireEncoding::V2, v3),
        ] {
            let prepared = prepare_chunks_for_send(chunks.clone(), 17, encoding, snapshot)
                .expect("permitted payload should be sendable");
            assert_eq!(
                prepared, chunks,
                "permitted chunks must pass through unchanged ({encoding:?}/{:?})",
                snapshot.protocol
            );
        }

        for snapshot in [v2, WireProtocolSnapshot::FRESH] {
            let diagnostic =
                prepare_chunks_for_send(chunks.clone(), 17, WireEncoding::V3, snapshot)
                    .expect_err("stale v3 payload must not be sent");
            let lowered = diagnostic.to_lowercase();
            assert!(
                lowered.contains("stale"),
                "diagnostic must say stale: {diagnostic}"
            );
            assert!(
                lowered.contains("drop"),
                "diagnostic must say dropped: {diagnostic}"
            );
            assert!(
                diagnostic.contains("protocol=3"),
                "diagnostic must name the payload protocol: {diagnostic}"
            );
            assert!(
                diagnostic.contains("protocol=2"),
                "diagnostic must name the effective connection protocol: {diagnostic}"
            );
            assert!(
                diagnostic.contains("serial=17"),
                "diagnostic must include the serial: {diagnostic}"
            );
        }
    }

    #[test]
    fn welcome_permission_and_disconnect() {
        let negotiation = Mutex::new(ProtocolNegotiation::new());

        // Invalid Welcome advertising v3 returns false and leaves fresh state.
        assert!(!apply_welcome(&negotiation, false, Some(3)));
        assert_eq!(negotiation.lock().snapshot(), WireProtocolSnapshot::FRESH);

        // Valid Welcome advertising v3 permits and negotiates v3.
        assert!(apply_welcome(&negotiation, true, Some(3)));
        assert_eq!(
            negotiation.lock().snapshot(),
            WireProtocolSnapshot { protocol: Some(3) }
        );

        // A repeated invalid Welcome still returns false and is ignored.
        assert!(!apply_welcome(&negotiation, false, Some(3)));
        assert_eq!(negotiation.lock().snapshot().protocol, Some(3));

        // Disconnect clears the transient v3 protocol.
        on_control_channel_disconnect(&negotiation);
        assert_eq!(negotiation.lock().snapshot(), WireProtocolSnapshot::FRESH);

        // Disconnect directly after a valid v3 Welcome also clears it.
        let direct = Mutex::new(ProtocolNegotiation::new());
        assert!(apply_welcome(&direct, true, Some(3)));
        assert_eq!(direct.lock().snapshot().protocol, Some(3));
        on_control_channel_disconnect(&direct);
        assert_eq!(direct.lock().snapshot(), WireProtocolSnapshot::FRESH);

        // Sticky v2 survives disconnect.
        let sticky = Mutex::new(ProtocolNegotiation::new());
        assert!(apply_welcome(&sticky, true, None));
        assert_eq!(sticky.lock().snapshot().protocol, Some(2));
        on_control_channel_disconnect(&sticky);
        assert_eq!(
            sticky.lock().snapshot(),
            WireProtocolSnapshot { protocol: Some(2) }
        );
    }

    #[test]
    fn non_submit_command_maps_to_none() {
        let command = ControlChannelCommand::ChatSend {
            request_id: 7,
            text: "hello".to_string(),
        };
        assert!(
            submit_chunks_to_connection(command).is_none(),
            "non-SubmitChunks commands must not map to a connection command"
        );
    }

    /// Decode one raw Welcome CBOR map, optionally carrying the removed
    /// `features` key as a legacy compatibility input.
    fn decode_welcome_protocol(
        protocol: Option<serde_cbor::Value>,
        legacy_features: Option<serde_cbor::Value>,
    ) -> Option<u8> {
        use serde_cbor::Value;
        use std::collections::BTreeMap;
        let mut fields = BTreeMap::from([
            (Value::Text("valid".to_string()), Value::Bool(true)),
            (Value::Text("license_state".to_string()), Value::Integer(5)),
            (
                Value::Text("expiration_date".to_string()),
                Value::Integer(1_800_000_000),
            ),
        ]);
        if let Some(protocol) = protocol {
            fields.insert(Value::Text("protocol".to_string()), protocol);
        }
        if let Some(features) = legacy_features {
            fields.insert(Value::Text("features".to_string()), features);
        }
        let outer = Value::Map(BTreeMap::from([(
            Value::Text("Welcome".to_string()),
            Value::Map(fields),
        )]));
        let raw_bytes = serde_cbor::to_vec(&outer).expect("Welcome map encodes");
        let bytes = miniz_oxide::deflate::compress_to_vec(&raw_bytes, 1);
        match messages::WsMessage::from_bytes(&bytes).expect("Welcome map decodes") {
            messages::WsMessage::Welcome { protocol, .. } => protocol,
            other => panic!("unexpected decoded message: {other:?}"),
        }
    }

    #[test]
    fn protocol_only_and_legacy_features_welcome_both_enable_v3() {
        use serde_cbor::Value;
        for legacy_features in [
            None,
            Some(Value::Integer(0)),
            Some(Value::Text("ignored".to_string())),
            Some(Value::Integer(0xdead_beef_cafe_f0ff_i128)),
        ] {
            let mut state = ProtocolNegotiation::new();
            let protocol =
                decode_welcome_protocol(Some(Value::Integer(3)), legacy_features.clone());
            assert_eq!(protocol, Some(3));
            assert_eq!(
                state.apply_welcome(true, protocol),
                WelcomeTransition::NegotiatedV3,
                "legacy features {legacy_features:?} must not gate v3"
            );
            assert_eq!(state.snapshot().protocol, Some(3));
        }
        assert_eq!(decode_welcome_protocol(None, None), None);
        assert_eq!(
            decode_welcome_protocol(Some(Value::Integer(3)), None),
            Some(3)
        );
    }

    #[test]
    fn decoded_welcome_fields_drive_protocol_transitions() {
        use serde_cbor::Value;
        let mut state = ProtocolNegotiation::new();
        let protocol = decode_welcome_protocol(Some(Value::Integer(3)), None);
        assert_eq!(protocol, Some(3));
        assert_eq!(
            state.apply_welcome(true, protocol),
            WelcomeTransition::NegotiatedV3
        );
        assert_eq!(state.snapshot().protocol, Some(3));

        // Malformed protocol decodes as None and downgrades negotiated v3 to
        // sticky v2, which then resists a later valid protocol 3.
        let protocol = decode_welcome_protocol(Some(Value::Integer(256)), Some(Value::Integer(0)));
        assert_eq!(protocol, None);
        assert_eq!(
            state.apply_welcome(true, protocol),
            WelcomeTransition::FallbackV2
        );
        assert_eq!(state.snapshot().protocol, Some(2));
        let protocol = decode_welcome_protocol(Some(Value::Integer(3)), Some(Value::Integer(0)));
        assert_eq!(protocol, Some(3));
        assert_eq!(
            state.apply_welcome(true, protocol),
            WelcomeTransition::StayedV2
        );
        assert_eq!(state.snapshot().protocol, Some(2));

        // Legacy missing protocol decodes as None and also falls back.
        let mut fresh = ProtocolNegotiation::new();
        let protocol = decode_welcome_protocol(None, Some(Value::Integer(0)));
        assert_eq!(protocol, None);
        assert_eq!(
            fresh.apply_welcome(true, protocol),
            WelcomeTransition::FallbackV2
        );
        assert_eq!(fresh.snapshot().protocol, Some(2));
    }
}
