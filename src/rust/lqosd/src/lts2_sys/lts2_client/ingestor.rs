pub(crate) mod commands;
mod message_queue;
mod v3;

use crate::lts2_sys::control_channel::WireProtocolSnapshot;
use crate::lts2_sys::lts2_client::ingestor::message_queue::MessageQueue;
use crate::lts2_sys::protocol_v3::{DeviceTelemetry, WIRE_VERSION_V3};
use crate::lts2_sys::{
    control_channel::ControlChannelCommand, lts2_client::ingestor::commands::IngestorCommand,
};
use parking_lot::Mutex;
use std::sync::Arc;
use std::sync::mpsc::Sender;
use std::time::{Duration, Instant};
use tracing::{debug, info, warn};
use uuid::Uuid;

/// Device telemetry heartbeat interval for unchanged snapshots.
pub(crate) const TELEMETRY_HEARTBEAT_INTERVAL: Duration = Duration::from_secs(1800);

/// `.2.2` Shape A: the blackboard split size (bytes), owned by the message
/// queue (it knows the session budget and the ≤2× field overhead).
pub(crate) fn blackboard_fragment_max_bytes() -> usize {
    message_queue::BLACKBOARD_FRAGMENT_MAX_BYTES
}

/// Node/license identity that scopes the telemetry emission gate.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct TelemetryScope {
    license_uuid: Uuid,
    node_id: String,
    node_name: String,
}

impl TelemetryScope {
    pub(crate) fn new(license_uuid: Uuid, node_id: &str, node_name: &str) -> Self {
        Self {
            license_uuid,
            node_id: node_id.to_string(),
            node_name: node_name.to_string(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TelemetryPlan {
    Disabled,
    NotDue,
    Due { content_hash: u64 },
}

struct PendingSubmission {
    scope: TelemetryScope,
    content_hash: u64,
    queued_at: Instant,
}

/// Device-telemetry emission state kept in the ingestor loop outside the
/// per-window `MessageQueue`: latest complete poll snapshot, last successfully
/// queued content hash/time, negotiation and node/license scope.
pub(crate) struct TelemetryGate {
    latest: Option<Vec<DeviceTelemetry>>,
    pending_poll: bool,
    force_refresh: bool,
    last_scope: Option<TelemetryScope>,
    last_hash: Option<u64>,
    last_queued_at: Option<Instant>,
    last_negotiation: Option<WireProtocolSnapshot>,
    pending_submission: Option<PendingSubmission>,
}

impl TelemetryGate {
    pub(crate) fn new() -> Self {
        Self {
            latest: None,
            pending_poll: false,
            force_refresh: false,
            last_scope: None,
            last_hash: None,
            last_queued_at: None,
            last_negotiation: None,
            pending_submission: None,
        }
    }

    pub(crate) fn reset_all(&mut self) {
        *self = Self::new();
    }

    pub(crate) fn record_snapshot(&mut self, snapshot: Vec<DeviceTelemetry>) {
        self.latest = Some(snapshot);
        self.pending_poll = true;
    }

    pub(crate) fn latest_snapshot(&self) -> Option<&[DeviceTelemetry]> {
        self.latest.as_deref()
    }

    pub(crate) fn has_work(&self) -> bool {
        self.latest.is_some()
    }

    fn reset_gate(&mut self) {
        self.last_scope = None;
        self.last_hash = None;
        self.last_queued_at = None;
    }

    pub(crate) fn plan(
        &mut self,
        scope: &TelemetryScope,
        now: Instant,
        negotiation: WireProtocolSnapshot,
    ) -> TelemetryPlan {
        self.pending_submission = None;
        let eligible = negotiation.protocol == Some(WIRE_VERSION_V3);

        if self
            .last_negotiation
            .is_some_and(|previous| previous != negotiation)
        {
            self.reset_gate();
            if self.latest.is_some() {
                self.force_refresh = true;
            }
        }
        self.last_negotiation = Some(negotiation);

        if self
            .last_scope
            .as_ref()
            .is_some_and(|previous| previous != scope)
        {
            self.reset_gate();
            if self.latest.is_some() {
                self.force_refresh = true;
            }
        }

        if !eligible {
            if self.last_hash.is_some()
                || self.last_queued_at.is_some()
                || self.last_scope.is_some()
            {
                self.reset_gate();
            }
            if self.latest.is_some() {
                self.force_refresh = true;
            }
            return TelemetryPlan::Disabled;
        }

        let Some(snapshot) = self.latest.as_ref() else {
            return TelemetryPlan::NotDue;
        };
        if !self.pending_poll && !self.force_refresh {
            return TelemetryPlan::NotDue;
        }

        let content_hash = telemetry_content_hash(snapshot);
        let scope_matches = self.last_scope.as_ref() == Some(scope);
        let unchanged = scope_matches && self.last_hash == Some(content_hash);
        let heartbeat_due = unchanged
            && self
                .last_queued_at
                .is_some_and(|at| now.saturating_duration_since(at) >= TELEMETRY_HEARTBEAT_INTERVAL);
        let due = !scope_matches
            || self.last_hash.is_none()
            || self.last_queued_at.is_none()
            || !unchanged
            || self.force_refresh
            || heartbeat_due;
        if !due {
            // A successful unchanged poll was observed before the heartbeat
            // interval. Clear it so later failed polls cannot produce a
            // heartbeat without a fresh successful poll.
            self.pending_poll = false;
            return TelemetryPlan::NotDue;
        }
        self.pending_submission = Some(PendingSubmission {
            scope: scope.clone(),
            content_hash,
            queued_at: now,
        });
        TelemetryPlan::Due { content_hash }
    }

    /// Advance the emission gate after the telemetry session's permit.send
    /// succeeds. Returns false if no submission was planned.
    pub(crate) fn mark_queued(&mut self) -> bool {
        let Some(pending) = self.pending_submission.take() else {
            return false;
        };
        self.last_scope = Some(pending.scope);
        self.last_hash = Some(pending.content_hash);
        self.last_queued_at = Some(pending.queued_at);
        self.pending_poll = false;
        self.force_refresh = false;
        true
    }
}

fn telemetry_content_hash(snapshot: &[DeviceTelemetry]) -> u64 {
    let bytes = serde_cbor::to_vec(&snapshot).unwrap_or_default();
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in bytes {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

/// Convert one built ingest session into the control-channel submission
/// command, preserving its serial, chunks, and wire encoding tag.
pub(crate) fn submit_chunks_command(
    session: v3::EncodedSession,
    serial: usize,
) -> ControlChannelCommand {
    ControlChannelCommand::SubmitChunks {
        serial,
        chunks: session.chunks,
        encoding: session.encoding,
    }
}

fn dispatch_sessions(
    sessions: Vec<v3::EncodedSession>,
    submit: &tokio::sync::mpsc::Sender<ControlChannelCommand>,
    telemetry: &mut TelemetryGate,
    serial: &mut usize,
) {
    // `lqos-74t.2.1` STEP 3: each session gets its own `serial`
    // (the server reassembles per `unique_id`); the guardrail keeps
    // every session within the byte budget.
    for session in sessions {
        if session.chunks.is_empty() {
            continue;
        }
        let is_telemetry = session.is_telemetry;
        match submit.try_reserve() {
            Ok(permit) => {
                permit.send(submit_chunks_command(session, *serial));
                *serial += 1;
                if is_telemetry && !telemetry.mark_queued() {
                    warn!("LTS2 telemetry gate had no pending submission after queueing");
                }
            }
            Err(error) => {
                warn!("LTS2 session DROPPED (submit channel full): {error}; serial={}", *serial);
            }
        }
    }
}

pub fn start_ingestor() -> Sender<IngestorCommand> {
    println!("Starting ingestor");
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || ingestor_loop(rx));
    println!("Ingestor started");
    tx
}

fn ingestor_loop(rx: std::sync::mpsc::Receiver<IngestorCommand>) {
    let message_queue = Arc::new(Mutex::new(MessageQueue::new()));
    let mut telemetry_state = TelemetryGate::new();
    //let my_message_queue = message_queue.clone();
    //std::thread::spawn(move || ticker_timer(my_message_queue));

    info!("Starting ingestor loop");
    let mut serial = 0;
    while let Ok(msg) = rx.recv() {
        match msg {
            IngestorCommand::IngestBatchComplete { submit } => {
                debug!("Ingestor received batch complete command");
                let mut session_data: MessageQueue = {
                    let mut message_queue_lock = message_queue.lock();
                    std::mem::replace(&mut *message_queue_lock, MessageQueue::new())
                };
                // `lqos-74t.2.1` instrument: the per-window EMITTED flow count,
                // logged even when the box cannot submit (no license) so the
                // export volume is measurable on any box. Removal gate 2026-12-31
                // (DRIVER-owned).
                let (pending_one_way, pending_two_way) = session_data.pending_flow_counts();
                if pending_one_way + pending_two_way > 0 {
                    info!(target: "lqos_lts_volume",
                        "LTS2 ingest flush window: pending one_way_flows={pending_one_way} \
                         two_way_flows={pending_two_way} flows_total={}",
                        pending_one_way + pending_two_way
                    );
                }
                if !session_data.is_empty() || telemetry_state.has_work() {
                    let now = Instant::now();
                    let sessions = match session_data
                        .build_sessions(&mut telemetry_state, now)
                    {
                        Ok(sessions) => sessions,
                        Err(err) => {
                            tracing::error!("Failed to build chunks: {err:#}");
                            continue;
                        }
                    };
                    dispatch_sessions(
                        sessions,
                        &submit,
                        &mut telemetry_state,
                        &mut serial,
                    );
                }
            }
            IngestorCommand::DeviceTelemetry(snapshot) => {
                if !crate::lts2_sys::can_submit_long_term_stats() {
                    telemetry_state.reset_all();
                    continue;
                }
                telemetry_state.record_snapshot(snapshot);
            }
            other => {
                if !crate::lts2_sys::can_submit_long_term_stats() {
                    continue;
                }
                let mut message_queue_lock = message_queue.lock();
                message_queue_lock.ingest(other);
            }
        }
    }
    warn!("Ingestor loop exited");
}

#[cfg(test)]
mod tests {
    use super::submit_chunks_command;
    use super::v3::EncodedSession;
    use super::{
        TelemetryGate, TelemetryPlan, TelemetryScope, dispatch_sessions,
        TELEMETRY_HEARTBEAT_INTERVAL,
    };
    use crate::lts2_sys::control_channel::{
        ConnectionCommand, WireEncoding, WireProtocolSnapshot, submit_chunks_to_connection,
    };
    use crate::lts2_sys::protocol_v3::DeviceTelemetry;
    use std::time::Instant;
    use uuid::Uuid;

    #[test]
    fn encoded_session_maps_through_control_channel_to_connection_command() {
        for (encoding, serial, chunks, is_telemetry) in [
            (
                WireEncoding::V2,
                7usize,
                vec![vec![0x02, 0x01], vec![0xAA, 0xBB, 0xCC]],
                false,
            ),
            (
                WireEncoding::V3,
                41usize,
                vec![vec![0x03], vec![0x10, 0x20], vec![0x30, 0x40, 0x50]],
                true,
            ),
        ] {
            let command = submit_chunks_command(
                EncodedSession {
                    encoding,
                    chunks: chunks.clone(),
                    is_telemetry,
                },
                serial,
            );
            let mapped = submit_chunks_to_connection(command)
                .expect("ControlChannelCommand::SubmitChunks must map to ConnectionCommand");
            match mapped {
                ConnectionCommand::SubmitChunks {
                    serial: mapped_serial,
                    chunks: mapped_chunks,
                    encoding: mapped_encoding,
                } => {
                    assert_eq!(mapped_serial, serial, "serial survives the chain");
                    assert_eq!(mapped_encoding, encoding, "encoding tag survives the chain");
                    assert_eq!(
                        mapped_chunks, chunks,
                        "multi-chunk payload survives the chain"
                    );
                }
                _ => panic!("expected ConnectionCommand::SubmitChunks"),
            }
        }
    }

    fn v3_snapshot() -> WireProtocolSnapshot {
        WireProtocolSnapshot { protocol: Some(3) }
    }

    fn v2_snapshot() -> WireProtocolSnapshot {
        WireProtocolSnapshot { protocol: Some(2) }
    }

    fn sample_snapshot(id: &str, cpu: f32) -> Vec<DeviceTelemetry> {
        vec![DeviceTelemetry {
            device_id: id.to_string(),
            cpu_percent: Some(cpu),
            ..DeviceTelemetry::default()
        }]
    }

    #[test]
    fn telemetry_gate_sends_first_eligible_change_and_heartbeat_with_injected_time() {
        let scope = TelemetryScope::new(Uuid::nil(), "node", "Node");
        let base = Instant::now();
        let mut gate = TelemetryGate::new();
        assert_eq!(
            gate.plan(&scope, base, v3_snapshot()),
            TelemetryPlan::NotDue
        );

        gate.record_snapshot(sample_snapshot("dev-a", 1.0));
        assert!(matches!(
            gate.plan(&scope, base, v3_snapshot()),
            TelemetryPlan::Due { .. }
        ));
        assert!(gate.mark_queued());

        // Unchanged poll before 1800s is observed but not resent.
        gate.record_snapshot(sample_snapshot("dev-a", 1.0));
        assert_eq!(
            gate.plan(
                &scope,
                base + std::time::Duration::from_secs(1799),
                v3_snapshot()
            ),
            TelemetryPlan::NotDue
        );
        // After that successful poll was consumed, a failed poll (no
        // DeviceTelemetry command) cannot produce a heartbeat.
        assert_eq!(
            gate.plan(&scope, base + TELEMETRY_HEARTBEAT_INTERVAL, v3_snapshot()),
            TelemetryPlan::NotDue
        );
        // The next successful unchanged poll at exactly 1800s heartbeats.
        gate.record_snapshot(sample_snapshot("dev-a", 1.0));
        assert!(matches!(
            gate.plan(&scope, base + TELEMETRY_HEARTBEAT_INTERVAL, v3_snapshot()),
            TelemetryPlan::Due { .. }
        ));
        assert!(gate.mark_queued());

        // A changed successful poll sends immediately.
        gate.record_snapshot(sample_snapshot("dev-a", 2.0));
        assert!(matches!(
            gate.plan(
                &scope,
                base + TELEMETRY_HEARTBEAT_INTERVAL + std::time::Duration::from_secs(1),
                v3_snapshot()
            ),
            TelemetryPlan::Due { .. }
        ));
        assert!(gate.mark_queued());
        assert_eq!(
            gate.plan(
                &scope,
                base + TELEMETRY_HEARTBEAT_INTERVAL + std::time::Duration::from_secs(3600),
                v3_snapshot()
            ),
            TelemetryPlan::NotDue,
            "no successful poll means no heartbeat even after an hour"
        );
    }

    #[test]
    fn telemetry_gate_gates_fallback_loses_resets_and_renegotiates() {
        let scope = TelemetryScope::new(Uuid::nil(), "node", "Node");
        let other_scope = TelemetryScope::new(Uuid::nil(), "node-2", "Node 2");
        let base = Instant::now();
        let mut gate = TelemetryGate::new();
        gate.record_snapshot(sample_snapshot("dev-a", 1.0));

        assert_eq!(
            gate.plan(&scope, base, v2_snapshot()),
            TelemetryPlan::Disabled
        );
        assert_eq!(
            gate.plan(&scope, base, WireProtocolSnapshot::FRESH),
            TelemetryPlan::Disabled
        );
        assert!(matches!(
            gate.plan(&scope, base, v3_snapshot()),
            TelemetryPlan::Due { .. }
        ));
        assert!(gate.mark_queued());

        // v3 -> v2 fallback resets the gate; returning to v3 forces a refresh
        // even without a new poll.
        assert_eq!(
            gate.plan(
                &scope,
                base + std::time::Duration::from_secs(10),
                v2_snapshot()
            ),
            TelemetryPlan::Disabled
        );
        assert!(matches!(
            gate.plan(
                &scope,
                base + std::time::Duration::from_secs(20),
                v3_snapshot()
            ),
            TelemetryPlan::Due { .. }
        ));
        assert!(gate.mark_queued());

        // Node/license scope change resets the last-queued hash/time.
        assert!(matches!(
            gate.plan(&other_scope, base, v3_snapshot()),
            TelemetryPlan::Due { .. }
        ));
        assert!(gate.mark_queued());
        assert_eq!(
            gate.plan(&other_scope, base, v3_snapshot()),
            TelemetryPlan::NotDue
        );
    }

    #[test]
    fn telemetry_gate_advances_only_after_successful_permit_send() {
        let scope = TelemetryScope::new(Uuid::nil(), "node", "Node");
        let now = Instant::now();
        let mut gate = TelemetryGate::new();
        gate.record_snapshot(sample_snapshot("dev-a", 1.0));
        assert!(matches!(
            gate.plan(&scope, now, v3_snapshot()),
            TelemetryPlan::Due { .. }
        ));
        let session = || EncodedSession {
            encoding: WireEncoding::V3,
            chunks: vec![vec![0x03, 0x00]],
            is_telemetry: true,
        };

        let (tx, _rx) = tokio::sync::mpsc::channel(1);
        let held = tx.try_reserve().expect("fill the submit channel");
        let mut serial = 0usize;
        dispatch_sessions(vec![session()], &tx, &mut gate, &mut serial);
        assert_eq!(serial, 0, "refused submit must not consume a serial");
        assert!(
            matches!(
                gate.plan(&scope, now, v3_snapshot()),
                TelemetryPlan::Due { .. }
            ),
            "refusal/queue-full keeps the snapshot due for retry"
        );

        drop(held);
        dispatch_sessions(vec![session()], &tx, &mut gate, &mut serial);
        assert_eq!(serial, 1);
        assert_eq!(gate.plan(&scope, now, v3_snapshot()), TelemetryPlan::NotDue);
    }
}
