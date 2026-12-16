//! Ordered bus receiver for `BusRequest::DeviceTelemetryBlob` chunks.
//!
//! Chunks are accumulated until all parts of one snapshot id are present in
//! order, then the CBOR `Vec<DeviceTelemetry>` payload is decoded once and
//! routed to the dedicated ingestor command. Stale or incomplete data is
//! discarded and never decoded.

use crate::lts2_sys::protocol_v3::DeviceTelemetry;
use lqos_bus::{
    DEVICE_TELEMETRY_BLOB_CHUNK_BYTES, DEVICE_TELEMETRY_BLOB_MAX_BYTES,
    DEVICE_TELEMETRY_BLOB_MAX_PARTS,
};
use once_cell::sync::Lazy;
use parking_lot::Mutex;

struct PartialSnapshot {
    snapshot_id: u64,
    total_parts: usize,
    next_part: usize,
    bytes: Vec<u8>,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum BlobAcceptOutcome {
    Incomplete,
    Complete(Vec<u8>),
    Rejected(String),
}

#[derive(Default)]
pub(crate) struct TelemetryBlobAssembler {
    current: Option<PartialSnapshot>,
    last_completed_snapshot_id: Option<u64>,
}

impl TelemetryBlobAssembler {
    #[cfg(test)]
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) fn accept(
        &mut self,
        snapshot_id: u64,
        part: u32,
        total_parts: u32,
        blob: Vec<u8>,
    ) -> BlobAcceptOutcome {
        let total_parts = total_parts as usize;
        let part = part as usize;
        if total_parts == 0 || total_parts > DEVICE_TELEMETRY_BLOB_MAX_PARTS {
            return BlobAcceptOutcome::Rejected(format!(
                "device telemetry snapshot {snapshot_id} total_parts={total_parts} exceeds bounds 1..={DEVICE_TELEMETRY_BLOB_MAX_PARTS}"
            ));
        }
        if part >= total_parts {
            return BlobAcceptOutcome::Rejected(format!(
                "device telemetry snapshot {snapshot_id} part={part} is not below total_parts={total_parts}"
            ));
        }
        if blob.is_empty() || blob.len() > DEVICE_TELEMETRY_BLOB_CHUNK_BYTES {
            return BlobAcceptOutcome::Rejected(format!(
                "device telemetry snapshot {snapshot_id} part={part} chunk bytes={} outside 1..={DEVICE_TELEMETRY_BLOB_CHUNK_BYTES}",
                blob.len()
            ));
        }

        if let Some(last_completed) = self.last_completed_snapshot_id
            && snapshot_id <= last_completed
        {
            return BlobAcceptOutcome::Rejected(format!(
                "stale device telemetry snapshot {snapshot_id} (last completed {last_completed})"
            ));
        }

        if let Some(current) = &self.current {
            if snapshot_id < current.snapshot_id {
                return BlobAcceptOutcome::Rejected(format!(
                    "stale device telemetry chunk for snapshot {snapshot_id} (active snapshot {})",
                    current.snapshot_id
                ));
            }
            if snapshot_id > current.snapshot_id {
                // A newer snapshot supersedes the incomplete partial one.
                self.current = None;
            }
        }

        if self.current.is_none() {
            if part != 0 {
                return BlobAcceptOutcome::Rejected(format!(
                    "incomplete device telemetry snapshot {snapshot_id}: expected part 0, got {part}"
                ));
            }
            self.current = Some(PartialSnapshot {
                snapshot_id,
                total_parts,
                next_part: 1,
                bytes: blob,
            });
        } else {
            let current = self
                .current
                .as_mut()
                .expect("current snapshot checked above");
            if current.snapshot_id != snapshot_id || current.total_parts != total_parts {
                self.current = None;
                return BlobAcceptOutcome::Rejected(format!(
                    "device telemetry assembly mismatch for snapshot {snapshot_id} part={part}"
                ));
            }
            if part != current.next_part {
                let expected = current.next_part;
                self.current = None;
                return BlobAcceptOutcome::Rejected(format!(
                    "incomplete device telemetry snapshot {snapshot_id}: expected part {expected}, got {part}"
                ));
            }
            if current.bytes.len().saturating_add(blob.len()) > DEVICE_TELEMETRY_BLOB_MAX_BYTES {
                self.current = None;
                return BlobAcceptOutcome::Rejected(format!(
                    "device telemetry snapshot {snapshot_id} exceeds the {DEVICE_TELEMETRY_BLOB_MAX_BYTES}-byte bus limit"
                ));
            }
            current.bytes.extend_from_slice(&blob);
            current.next_part += 1;
        }

        let current = self
            .current
            .as_mut()
            .expect("current snapshot initialized above");
        if current.next_part == current.total_parts {
            let completed = self.current.take().expect("current snapshot present");
            self.last_completed_snapshot_id = Some(completed.snapshot_id);
            BlobAcceptOutcome::Complete(completed.bytes)
        } else {
            BlobAcceptOutcome::Incomplete
        }
    }
}

static ASSEMBLER: Lazy<Mutex<TelemetryBlobAssembler>> =
    Lazy::new(|| Mutex::new(TelemetryBlobAssembler::default()));

fn decode_device_telemetry_snapshot(bytes: &[u8]) -> Result<Vec<DeviceTelemetry>, String> {
    serde_cbor::from_slice::<Vec<DeviceTelemetry>>(bytes).map_err(|error| {
        format!("Unable to decode device_telemetry CBOR snapshot: {error}")
    })
}

/// Accept one bus chunk; when a complete snapshot assembles, decode it once
/// and route the typed snapshot through the dedicated ingestor command.
pub fn accept_device_telemetry_blob(
    snapshot_id: u64,
    part: u32,
    total_parts: u32,
    blob: Vec<u8>,
) -> Result<(), String> {
    let outcome = ASSEMBLER
        .lock()
        .accept(snapshot_id, part, total_parts, blob);
    match outcome {
        BlobAcceptOutcome::Incomplete => Ok(()),
        BlobAcceptOutcome::Rejected(reason) => Err(reason),
        BlobAcceptOutcome::Complete(bytes) => {
            let snapshot = decode_device_telemetry_snapshot(&bytes)?;
            crate::lts2_sys::lts2_client::submit_device_telemetry(snapshot)
                .map_err(|error| format!("Failed to route device_telemetry snapshot: {error}"))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn snapshot_bytes(value: &[DeviceTelemetry]) -> Vec<u8> {
        serde_cbor::to_vec(&value).expect("snapshot encodes")
    }

    #[test]
    fn assembles_ordered_chunks_and_decodes_complete_snapshot() {
        let snapshot = vec![DeviceTelemetry {
            device_id: "dev-1".to_string(),
            cpu_percent: Some(12.5),
            ..DeviceTelemetry::default()
        }];
        let bytes = snapshot_bytes(&snapshot);
        let split = bytes.len() / 2;
        let mut assembler = TelemetryBlobAssembler::new();
        assert_eq!(
            assembler.accept(10, 0, 2, bytes[..split].to_vec()),
            BlobAcceptOutcome::Incomplete
        );
        let BlobAcceptOutcome::Complete(assembled) =
            assembler.accept(10, 1, 2, bytes[split..].to_vec())
        else {
            panic!("second part must complete snapshot");
        };
        assert_eq!(assembled, bytes);
        let decoded = decode_device_telemetry_snapshot(&assembled).expect("decodes");
        assert_eq!(decoded, snapshot);
    }

    #[test]
    fn stale_completed_and_older_snapshot_chunks_are_discarded() {
        let bytes = snapshot_bytes(&[DeviceTelemetry {
            device_id: "dev-1".to_string(),
            ..DeviceTelemetry::default()
        }]);
        let mut assembler = TelemetryBlobAssembler::new();
        assert!(matches!(
            assembler.accept(5, 0, 1, bytes.clone()),
            BlobAcceptOutcome::Complete(_)
        ));
        match assembler.accept(5, 0, 1, bytes.clone()) {
            BlobAcceptOutcome::Rejected(reason) => assert!(reason.contains("stale")),
            other => panic!("duplicate completed snapshot must be stale, got {other:?}"),
        }
        match assembler.accept(4, 0, 1, bytes.clone()) {
            BlobAcceptOutcome::Rejected(reason) => assert!(reason.contains("stale")),
            other => panic!("older snapshot must be stale, got {other:?}"),
        }

        // A newer snapshot starts while 5 is active? Start 7 partial, then a
        // stale chunk for 6 is rejected without destroying 7.
        assert_eq!(
            assembler.accept(7, 0, 2, b"aa".to_vec()),
            BlobAcceptOutcome::Incomplete
        );
        match assembler.accept(6, 1, 2, b"bb".to_vec()) {
            BlobAcceptOutcome::Rejected(reason) => assert!(reason.contains("stale")),
            other => panic!("older active chunk must be stale, got {other:?}"),
        }
        assert_eq!(
            assembler.accept(7, 1, 2, b"bb".to_vec()),
            BlobAcceptOutcome::Complete(b"aabb".to_vec())
        );
    }

    #[test]
    fn incomplete_out_of_order_and_truncated_assemblies_are_discarded() {
        let mut assembler = TelemetryBlobAssembler::new();
        // Part 1 without part 0 can never complete.
        match assembler.accept(11, 1, 2, b"tail".to_vec()) {
            BlobAcceptOutcome::Rejected(reason) => assert!(reason.contains("incomplete")),
            other => panic!("orphan part must be rejected, got {other:?}"),
        }
        // Gap: part 0 then part 2 of 3 is out of order and clears the partial.
        assert_eq!(
            assembler.accept(11, 0, 3, b"a".to_vec()),
            BlobAcceptOutcome::Incomplete
        );
        match assembler.accept(11, 2, 3, b"c".to_vec()) {
            BlobAcceptOutcome::Rejected(reason) => assert!(reason.contains("incomplete")),
            other => panic!("gap must be rejected, got {other:?}"),
        }
        // The cleared partial cannot be completed by the missing part alone.
        match assembler.accept(11, 1, 3, b"b".to_vec()) {
            BlobAcceptOutcome::Rejected(reason) => assert!(reason.contains("incomplete")),
            other => panic!("stale continuation must be rejected, got {other:?}"),
        }
        // Completing a fresh snapshot after the discard still works.
        assert_eq!(
            assembler.accept(12, 0, 2, b"new".to_vec()),
            BlobAcceptOutcome::Incomplete
        );
        assert_eq!(
            assembler.accept(12, 1, 2, b"-done".to_vec()),
            BlobAcceptOutcome::Complete(b"new-done".to_vec())
        );
    }

    #[test]
    fn newer_snapshot_supersedes_incomplete_partial() {
        let mut assembler = TelemetryBlobAssembler::new();
        assert_eq!(
            assembler.accept(20, 0, 2, b"old".to_vec()),
            BlobAcceptOutcome::Incomplete
        );
        assert_eq!(
            assembler.accept(21, 0, 2, b"new".to_vec()),
            BlobAcceptOutcome::Incomplete
        );
        // The old snapshot's final part is stale now.
        match assembler.accept(20, 1, 2, b"-tail".to_vec()) {
            BlobAcceptOutcome::Rejected(reason) => assert!(reason.contains("stale")),
            other => panic!("superseded old snapshot must be rejected, got {other:?}"),
        }
        // The active snapshot 21 was not corrupted by the stale 20 chunk.
        assert_eq!(
            assembler.accept(21, 1, 2, b"-done".to_vec()),
            BlobAcceptOutcome::Complete(b"new-done".to_vec())
        );
        // A fresh newer snapshot starts cleanly after the sequence.
        assert_eq!(
            assembler.accept(22, 0, 1, b"one".to_vec()),
            BlobAcceptOutcome::Complete(b"one".to_vec())
        );
    }

    #[test]
    fn rejects_unbounded_chunk_and_part_counts_and_bad_cbor() {
        let mut assembler = TelemetryBlobAssembler::new();
        match assembler.accept(30, 0, 0, b"a".to_vec()) {
            BlobAcceptOutcome::Rejected(reason) => assert!(reason.contains("total_parts")),
            other => panic!("zero parts must be rejected, got {other:?}"),
        }
        match assembler.accept(30, 0, 65, b"a".to_vec()) {
            BlobAcceptOutcome::Rejected(reason) => assert!(reason.contains("total_parts")),
            other => panic!("too many parts must be rejected, got {other:?}"),
        }
        match assembler.accept(30, 1, 1, b"a".to_vec()) {
            BlobAcceptOutcome::Rejected(reason) => assert!(reason.contains("part")),
            other => panic!("part beyond total must be rejected, got {other:?}"),
        }
        match assembler.accept(30, 0, 1, vec![0u8; DEVICE_TELEMETRY_BLOB_CHUNK_BYTES + 1]) {
            BlobAcceptOutcome::Rejected(reason) => assert!(reason.contains("chunk bytes")),
            other => panic!("oversized chunk must be rejected, got {other:?}"),
        }
        match assembler.accept(30, 0, 1, Vec::new()) {
            BlobAcceptOutcome::Rejected(reason) => assert!(reason.contains("chunk bytes")),
            other => panic!("empty chunk must be rejected, got {other:?}"),
        }
        let bad = assembler.accept(31, 0, 1, b"not cbor".to_vec());
        let BlobAcceptOutcome::Complete(bytes) = bad else {
            panic!("raw bytes are only rejected at CBOR decode");
        };
        assert!(decode_device_telemetry_snapshot(&bytes).is_err());
    }

    #[test]
    fn total_size_bound_is_enforced_across_chunks() {
        let mut assembler = TelemetryBlobAssembler::new();
        let chunk = vec![0u8; DEVICE_TELEMETRY_BLOB_CHUNK_BYTES];
        let max_parts_for_size = DEVICE_TELEMETRY_BLOB_MAX_BYTES / DEVICE_TELEMETRY_BLOB_CHUNK_BYTES;
        let total_parts = (max_parts_for_size + 1) as u32;
        assert!(total_parts as usize <= DEVICE_TELEMETRY_BLOB_MAX_PARTS);
        let mut last = BlobAcceptOutcome::Incomplete;
        for part in 0..total_parts {
            last = assembler.accept(40, part, total_parts, chunk.clone());
            if part + 1 < total_parts {
                assert_eq!(last, BlobAcceptOutcome::Incomplete);
            }
        }
        match last {
            BlobAcceptOutcome::Rejected(reason) => assert!(reason.contains("bus limit")),
            other => panic!("total bytes must be rejected, got {other:?}"),
        }
    }
}
