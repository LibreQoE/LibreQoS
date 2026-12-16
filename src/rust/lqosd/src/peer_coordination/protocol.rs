//! Authenticated peer-snapshot wire protocol.
//!
//! Each one-way TCP stream starts with the receiving node sending a fresh
//! 32-byte challenge in a framed, HMAC-signed challenge message. The dialing
//! node verifies the challenge, then sends length-prefixed snapshot frames.
//! Every snapshot frame authenticates the message kind, the connection
//! challenge, and the exact CBOR payload bytes with HMAC-SHA256 under the
//! shared cluster key. The tag is verified before any CBOR decoding.
//!
//! All wire bounds are enforced strictly on both encode and decode: frame
//! bytes, row count, and circuit-id length. The sender may additionally fit a
//! snapshot by trimming its sorted row suffix through
//! [`encode_snapshot_fitted`]; the strict encoder never emits an oversized
//! frame. No secret material is ever included in an error value.

use hmac::{Hmac, Mac};
use rand::RngCore;
use serde::{Deserialize, Serialize};
use sha2::Sha256;
use std::collections::HashSet;
use std::net::IpAddr;
use std::time::SystemTime;
use thiserror::Error;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

/// Wire schema version carried by every snapshot.
pub(crate) const PROTOCOL_VERSION: u16 = 1;
/// Length of the per-connection challenge in bytes.
pub(crate) const CHALLENGE_BYTES: usize = 32;
/// Length of an HMAC-SHA256 authentication tag in bytes.
pub(crate) const TAG_BYTES: usize = 32;
/// Maximum framed message body size in bytes.
pub(crate) const MAX_FRAME_BYTES: usize = 1 << 20;
/// Maximum snapshot rows accepted in one snapshot.
pub(crate) const MAX_SNAPSHOT_ROWS: usize = 16_384;
/// Maximum `circuit_id` length in bytes.
pub(crate) const MAX_CIRCUIT_ID_LEN: usize = 256;
/// Length of the big-endian u32 frame length prefix.
pub(crate) const FRAME_HEADER_BYTES: usize = 4;

const KIND_CHALLENGE: u8 = 1;
const KIND_SNAPSHOT: u8 = 2;
const DOMAIN_CHALLENGE: &[u8] = b"libreqos-peer-coordination/v1/challenge";
const DOMAIN_SNAPSHOT: &[u8] = b"libreqos-peer-coordination/v1/snapshot";

type HmacSha256 = Hmac<Sha256>;

/// Errors produced by peer protocol encoding, decoding, and framing.
#[derive(Debug, Error)]
pub(crate) enum ProtocolError {
    /// Underlying stream I/O failed.
    #[error("peer protocol I/O error: {0}")]
    Io(#[from] std::io::Error),
    /// A frame body was empty.
    #[error("peer frame is empty")]
    EmptyFrame,
    /// A frame body exceeds [`MAX_FRAME_BYTES`].
    #[error("peer frame body length {length} exceeds maximum {max}")]
    FrameTooLarge { length: usize, max: usize },
    /// A frame ended before its declared length.
    #[error("peer frame is truncated: expected {expected} bytes, got {actual}")]
    Truncated { expected: usize, actual: usize },
    /// A frame carried a kind this version does not understand.
    #[error("unexpected peer frame kind {0}")]
    UnexpectedKind(u8),
    /// A frame body did not have the fixed layout for its kind.
    #[error("invalid peer frame layout: {0}")]
    MalformedFrame(&'static str),
    /// HMAC verification failed.
    #[error("peer frame authentication failed")]
    AuthenticationFailed,
    /// The frame was authenticated for a different connection challenge.
    #[error("peer frame challenge does not match this connection")]
    ChallengeMismatch,
    /// HMAC initialization failed.
    #[error("peer frame authentication setup failed: {0}")]
    Crypto(String),
    /// CBOR snapshot encoding failed.
    #[error("peer snapshot encoding failed: {0}")]
    Encode(String),
    /// CBOR snapshot decoding failed.
    #[error("peer snapshot decoding failed: {0}")]
    Decode(String),
    /// Snapshot version is not [`PROTOCOL_VERSION`].
    #[error("unsupported peer snapshot version {0}")]
    UnsupportedVersion(u16),
    /// Snapshot carries more rows than [`MAX_SNAPSHOT_ROWS`].
    #[error("peer snapshot has {rows} rows, maximum is {max}")]
    TooManyRows { rows: usize, max: usize },
    /// Snapshot row has an empty circuit id.
    #[error("peer snapshot circuit id is empty")]
    EmptyCircuitId,
    /// Snapshot row circuit id exceeds [`MAX_CIRCUIT_ID_LEN`].
    #[error("peer snapshot circuit id length {len} exceeds maximum {max}")]
    CircuitIdTooLong { len: usize, max: usize },
    /// The authenticated sender IP disagrees with the transport remote IP.
    #[error("peer snapshot sender {sender} does not match remote {remote}")]
    SenderMismatch { sender: IpAddr, remote: IpAddr },
    /// The remote IP is not a configured peer address.
    #[error("peer snapshot sender {0} is not a configured peer")]
    UnconfiguredPeer(IpAddr),
    /// A snapshot sequence number did not strictly increase.
    #[error("peer snapshot sequence {received} is not greater than previous {previous}")]
    SequenceNotIncreasing { previous: u64, received: u64 },
}

/// One active circuit row in a snapshot.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct SnapshotRow {
    /// Exact product circuit id.
    pub circuit_id: String,
    /// Offered downstream rate in kilobits per second (0 when inactive).
    pub down_kbps: u64,
    /// Offered upstream rate in kilobits per second (0 when inactive).
    pub up_kbps: u64,
}

/// A node's active-circuit snapshot.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Snapshot {
    /// Wire schema version ([`PROTOCOL_VERSION`]).
    pub version: u16,
    /// Sender address as seen by the sender's outbound socket.
    #[serde(with = "ip_as_string")]
    pub sender_ip: IpAddr,
    /// Random per-process boot identity.
    pub boot_id: u64,
    /// Monotonically increasing send sequence number.
    pub seq: u64,
    /// Sender wall-clock timestamp in Unix milliseconds.
    pub timestamp_ms: u64,
    /// Active rows only (a heartbeat has an empty vector).
    pub rows: Vec<SnapshotRow>,
}

mod ip_as_string {
    use serde::{Deserialize, Deserializer, Serializer};
    use std::net::IpAddr;

    pub(super) fn serialize<S: Serializer>(
        ip: &IpAddr,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&ip.to_string())
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<IpAddr, D::Error> {
        let text = String::deserialize(deserializer)?;
        text.parse().map_err(serde::de::Error::custom)
    }
}

/// Strict per-connection sequence gate: every accepted snapshot must carry a
/// strictly greater `seq` than the previous one on that connection.
pub(crate) struct SequenceGuard {
    last: Option<u64>,
}

impl SequenceGuard {
    /// Creates an empty guard whose first accepted sequence is unconstrained.
    pub(crate) fn new() -> Self {
        Self { last: None }
    }

    /// Records `seq` or rejects a duplicate/decreasing sequence.
    pub(crate) fn accept(&mut self, seq: u64) -> Result<(), ProtocolError> {
        if let Some(previous) = self.last
            && seq <= previous
        {
            return Err(ProtocolError::SequenceNotIncreasing {
                previous,
                received: seq,
            });
        }
        self.last = Some(seq);
        Ok(())
    }
}

/// Normalizes an IPv4-mapped IPv6 address to plain IPv4 and leaves every other
/// address unchanged.
pub(crate) fn normalize_ip(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V4(_) => ip,
        IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => IpAddr::V4(v4),
            None => IpAddr::V6(v6),
        },
    }
}

/// Validates the authenticated sender IP against the transport remote IP and
/// the configured peer set. Returns the normalized remote peer address.
pub(crate) fn validate_sender(
    sender_ip: IpAddr,
    remote_ip: IpAddr,
    configured_peers: &HashSet<IpAddr>,
) -> Result<IpAddr, ProtocolError> {
    let sender = normalize_ip(sender_ip);
    let remote = normalize_ip(remote_ip);
    if sender != remote {
        return Err(ProtocolError::SenderMismatch { sender, remote });
    }
    if !configured_peers.contains(&remote) {
        return Err(ProtocolError::UnconfiguredPeer(remote));
    }
    Ok(remote)
}

/// Returns true when `circuit_id` satisfies the non-empty and length bounds.
pub(crate) fn is_valid_circuit_id(circuit_id: &str) -> bool {
    !circuit_id.is_empty() && circuit_id.len() <= MAX_CIRCUIT_ID_LEN
}

/// Validates a snapshot's version, row count, and every circuit id.
pub(crate) fn validate_snapshot(snapshot: &Snapshot) -> Result<(), ProtocolError> {
    if snapshot.version != PROTOCOL_VERSION {
        return Err(ProtocolError::UnsupportedVersion(snapshot.version));
    }
    if snapshot.rows.len() > MAX_SNAPSHOT_ROWS {
        return Err(ProtocolError::TooManyRows {
            rows: snapshot.rows.len(),
            max: MAX_SNAPSHOT_ROWS,
        });
    }
    for row in &snapshot.rows {
        if row.circuit_id.is_empty() {
            return Err(ProtocolError::EmptyCircuitId);
        }
        if row.circuit_id.len() > MAX_CIRCUIT_ID_LEN {
            return Err(ProtocolError::CircuitIdTooLong {
                len: row.circuit_id.len(),
                max: MAX_CIRCUIT_ID_LEN,
            });
        }
    }
    Ok(())
}

/// Generates a fresh 32-byte challenge from the OS CSPRNG.
pub(crate) fn random_challenge() -> [u8; CHALLENGE_BYTES] {
    let mut challenge = [0u8; CHALLENGE_BYTES];
    rand::rngs::OsRng.fill_bytes(&mut challenge);
    challenge
}

/// Generates a random per-process boot id from the OS CSPRNG.
pub(crate) fn random_boot_id() -> u64 {
    rand::rngs::OsRng.next_u64()
}

/// Current Unix time in milliseconds (0 if the host clock predates the epoch).
pub(crate) fn now_unix_millis() -> u64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map(|elapsed| u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

fn authentication_tag(key: &[u8], parts: &[&[u8]]) -> Result<[u8; TAG_BYTES], ProtocolError> {
    let mut mac = HmacSha256::new_from_slice(key)
        .map_err(|error| ProtocolError::Crypto(error.to_string()))?;
    for part in parts {
        mac.update(part);
    }
    Ok(mac.finalize().into_bytes().into())
}

fn verify_authentication_tag(
    key: &[u8],
    parts: &[&[u8]],
    expected: &[u8],
) -> Result<(), ProtocolError> {
    let mut mac = HmacSha256::new_from_slice(key)
        .map_err(|error| ProtocolError::Crypto(error.to_string()))?;
    for part in parts {
        mac.update(part);
    }
    mac.verify_slice(expected)
        .map_err(|_| ProtocolError::AuthenticationFailed)
}

fn split_kind(body: &[u8]) -> Result<(u8, &[u8]), ProtocolError> {
    let Some((&kind, rest)) = body.split_first() else {
        return Err(ProtocolError::EmptyFrame);
    };
    Ok((kind, rest))
}

/// Encodes a signed challenge frame body (without the length prefix).
pub(crate) fn encode_challenge(
    key: &[u8],
    challenge: &[u8; CHALLENGE_BYTES],
) -> Result<Vec<u8>, ProtocolError> {
    let kind = [KIND_CHALLENGE];
    let tag = authentication_tag(key, &[DOMAIN_CHALLENGE, &kind, challenge])?;
    let mut body = Vec::with_capacity(1 + CHALLENGE_BYTES + TAG_BYTES);
    body.push(KIND_CHALLENGE);
    body.extend_from_slice(challenge);
    body.extend_from_slice(&tag);
    Ok(body)
}

/// Verifies and decodes a challenge frame body.
pub(crate) fn decode_challenge(
    key: &[u8],
    body: &[u8],
) -> Result<[u8; CHALLENGE_BYTES], ProtocolError> {
    let (kind, rest) = split_kind(body)?;
    if kind != KIND_CHALLENGE {
        return Err(ProtocolError::UnexpectedKind(kind));
    }
    if rest.len() != CHALLENGE_BYTES + TAG_BYTES {
        return Err(ProtocolError::MalformedFrame(
            "challenge frame must carry a 32-byte challenge and 32-byte tag",
        ));
    }
    let (challenge_bytes, tag) = rest.split_at(CHALLENGE_BYTES);
    let mut challenge = [0u8; CHALLENGE_BYTES];
    challenge.copy_from_slice(challenge_bytes);
    verify_authentication_tag(key, &[DOMAIN_CHALLENGE, &[kind], &challenge], tag)?;
    Ok(challenge)
}

/// Encodes and authenticates a snapshot frame body (without the length prefix).
///
/// Validates the snapshot bounds before encoding and rejects a body that would
/// exceed [`MAX_FRAME_BYTES`]. The HMAC covers the snapshot domain, the message
/// kind byte, the connection challenge, and the exact CBOR payload bytes; the
/// length prefix is implicitly bound because the authenticated payload length
/// determines it.
pub(crate) fn encode_snapshot(
    key: &[u8],
    challenge: &[u8; CHALLENGE_BYTES],
    snapshot: &Snapshot,
) -> Result<Vec<u8>, ProtocolError> {
    validate_snapshot(snapshot)?;
    let payload =
        serde_cbor::to_vec(snapshot).map_err(|error| ProtocolError::Encode(error.to_string()))?;
    let fixed = 1 + CHALLENGE_BYTES + TAG_BYTES;
    let body_len = fixed
        .checked_add(payload.len())
        .ok_or(ProtocolError::FrameTooLarge {
            length: usize::MAX,
            max: MAX_FRAME_BYTES,
        })?;
    if body_len > MAX_FRAME_BYTES {
        return Err(ProtocolError::FrameTooLarge {
            length: body_len,
            max: MAX_FRAME_BYTES,
        });
    }
    let kind = [KIND_SNAPSHOT];
    let tag = authentication_tag(
        key,
        &[DOMAIN_SNAPSHOT, &kind, challenge.as_slice(), payload.as_slice()],
    )?;
    let mut body = Vec::with_capacity(body_len);
    body.push(KIND_SNAPSHOT);
    body.extend_from_slice(challenge);
    body.extend_from_slice(&tag);
    body.extend_from_slice(&payload);
    Ok(body)
}

/// Encodes and authenticates a snapshot frame body, fitting the row list into
/// [`MAX_FRAME_BYTES`] by dropping the longest suffix of rows.
///
/// The full snapshot is attempted first with [`encode_snapshot`]. If (and only
/// if) that fails with [`ProtocolError::FrameTooLarge`], the longest row prefix
/// that fits is found by binary search; zero rows is always tried so an empty
/// heartbeat still encodes. Every other error is preserved. Callers must sort
/// and row-count-truncate the rows first.
pub(crate) fn encode_snapshot_fitted(
    key: &[u8],
    challenge: &[u8; CHALLENGE_BYTES],
    snapshot: &Snapshot,
) -> Result<Vec<u8>, ProtocolError> {
    match encode_snapshot(key, challenge, snapshot) {
        Ok(body) => Ok(body),
        Err(ProtocolError::FrameTooLarge { length, max }) => {
            if snapshot.rows.is_empty() {
                return Err(ProtocolError::FrameTooLarge { length, max });
            }
            let mut fitted = Snapshot {
                version: snapshot.version,
                sender_ip: snapshot.sender_ip,
                boot_id: snapshot.boot_id,
                seq: snapshot.seq,
                timestamp_ms: snapshot.timestamp_ms,
                rows: Vec::new(),
            };
            let empty_body = encode_snapshot(key, challenge, &fitted)?;
            let mut best = empty_body;
            let mut fitting = 0usize;
            let mut overflowing = snapshot.rows.len();
            while fitting + 1 < overflowing {
                let mid = fitting + (overflowing - fitting) / 2;
                fitted.rows.clear();
                fitted.rows.extend_from_slice(&snapshot.rows[..mid]);
                match encode_snapshot(key, challenge, &fitted) {
                    Ok(body) => {
                        fitting = mid;
                        best = body;
                    }
                    Err(ProtocolError::FrameTooLarge { .. }) => overflowing = mid,
                    Err(other) => return Err(other),
                }
            }
            Ok(best)
        }
        Err(other) => Err(other),
    }
}

/// Decodes a snapshot frame body after verifying its challenge and HMAC tag.
///
/// The HMAC tag covers the domain, message kind, connection challenge, and the
/// exact CBOR payload bytes; it is verified before CBOR decoding so malformed
/// or tampered payloads never reach the decoder.
pub(crate) fn decode_snapshot(
    key: &[u8],
    challenge: &[u8; CHALLENGE_BYTES],
    body: &[u8],
) -> Result<Snapshot, ProtocolError> {
    let (kind, rest) = split_kind(body)?;
    if kind != KIND_SNAPSHOT {
        return Err(ProtocolError::UnexpectedKind(kind));
    }
    let fixed = CHALLENGE_BYTES + TAG_BYTES;
    if rest.len() < fixed {
        return Err(ProtocolError::MalformedFrame(
            "snapshot frame must carry a challenge and tag before its payload",
        ));
    }
    let (frame_challenge_bytes, remainder) = rest.split_at(CHALLENGE_BYTES);
    let (tag, payload) = remainder.split_at(TAG_BYTES);
    if frame_challenge_bytes != challenge.as_slice() {
        return Err(ProtocolError::ChallengeMismatch);
    }
    let kind_bytes = [kind];
    verify_authentication_tag(
        key,
        &[DOMAIN_SNAPSHOT, &kind_bytes, challenge.as_slice(), payload],
        tag,
    )?;
    let snapshot: Snapshot =
        serde_cbor::from_slice(payload).map_err(|error| ProtocolError::Decode(error.to_string()))?;
    validate_snapshot(&snapshot)?;
    Ok(snapshot)
}

async fn read_exact_counted<R: AsyncRead + Unpin>(
    reader: &mut R,
    buffer: &mut [u8],
) -> Result<(), ProtocolError> {
    let mut filled = 0usize;
    while filled < buffer.len() {
        let read = reader.read(&mut buffer[filled..]).await?;
        if read == 0 {
            return Err(ProtocolError::Truncated {
                expected: buffer.len(),
                actual: filled,
            });
        }
        filled += read;
    }
    Ok(())
}

/// Writes one length-prefixed frame body, enforcing [`MAX_FRAME_BYTES`].
pub(crate) async fn write_framed<W: AsyncWrite + Unpin>(
    writer: &mut W,
    body: &[u8],
) -> Result<(), ProtocolError> {
    if body.is_empty() {
        return Err(ProtocolError::EmptyFrame);
    }
    if body.len() > MAX_FRAME_BYTES {
        return Err(ProtocolError::FrameTooLarge {
            length: body.len(),
            max: MAX_FRAME_BYTES,
        });
    }
    let length = u32::try_from(body.len()).map_err(|_| ProtocolError::FrameTooLarge {
        length: body.len(),
        max: MAX_FRAME_BYTES,
    })?;
    writer.write_all(&length.to_be_bytes()).await?;
    writer.write_all(body).await?;
    writer.flush().await?;
    Ok(())
}

/// Reads one length-prefixed frame body, rejecting oversized or truncated
/// frames without allocating an unbounded buffer.
pub(crate) async fn read_framed<R: AsyncRead + Unpin>(
    reader: &mut R,
) -> Result<Vec<u8>, ProtocolError> {
    let mut header = [0u8; FRAME_HEADER_BYTES];
    read_exact_counted(reader, &mut header).await?;
    let length = u32::from_be_bytes(header) as usize;
    if length == 0 {
        return Err(ProtocolError::EmptyFrame);
    }
    if length > MAX_FRAME_BYTES {
        return Err(ProtocolError::FrameTooLarge {
            length,
            max: MAX_FRAME_BYTES,
        });
    }
    let mut body = vec![0u8; length];
    read_exact_counted(reader, &mut body).await?;
    Ok(body)
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY: &[u8] = b"0123456789abcdef0123456789abcdef";
    const OTHER_KEY: &[u8] = b"fedcba9876543210fedcba9876543210";

    fn sample_snapshot() -> Snapshot {
        Snapshot {
            version: PROTOCOL_VERSION,
            sender_ip: "192.0.2.10".parse().expect("test sender ip"),
            boot_id: 0x1122_3344_5566_7788,
            seq: 7,
            timestamp_ms: 1_700_000_000_123,
            rows: vec![
                SnapshotRow {
                    circuit_id: "c1".to_string(),
                    down_kbps: 10_000,
                    up_kbps: 2_500,
                },
                SnapshotRow {
                    circuit_id: "c2".to_string(),
                    down_kbps: 0,
                    up_kbps: 750,
                },
            ],
        }
    }

    fn challenge(seed: u8) -> [u8; CHALLENGE_BYTES] {
        [seed; CHALLENGE_BYTES]
    }

    #[test]
    fn challenge_frame_round_trips_and_rejects_the_wrong_key() {
        let challenge = challenge(0x5a);
        let body = encode_challenge(KEY, &challenge).expect("encode challenge");
        assert_eq!(decode_challenge(KEY, &body).expect("decode"), challenge);
        assert!(matches!(
            decode_challenge(OTHER_KEY, &body),
            Err(ProtocolError::AuthenticationFailed)
        ));
        let mut tampered = body.clone();
        tampered[3] ^= 0x01;
        assert!(matches!(
            decode_challenge(KEY, &tampered),
            Err(ProtocolError::AuthenticationFailed)
        ));
    }

    #[derive(Clone, Copy, Debug)]
    enum ExpectedError {
        EmptyFrame,
        UnexpectedKind(u8),
        MalformedFrame,
    }

    fn assert_protocol_error<T: std::fmt::Debug>(
        name: &str,
        result: Result<T, ProtocolError>,
        expected: ExpectedError,
    ) {
        match (result, expected) {
            (Err(ProtocolError::EmptyFrame), ExpectedError::EmptyFrame) => {}
            (Err(ProtocolError::UnexpectedKind(actual)), ExpectedError::UnexpectedKind(kind)) => {
                assert_eq!(actual, kind, "{name}: unexpected frame kind");
            }
            (Err(ProtocolError::MalformedFrame(_)), ExpectedError::MalformedFrame) => {}
            (other, expected) => {
                panic!("{name}: expected {expected:?}, got {other:?}");
            }
        }
    }

    #[test]
    fn decoders_reject_empty_opposite_kind_and_short_fixed_bodies() {
        let challenge = challenge(0x33);
        let snapshot_body =
            encode_snapshot(KEY, &challenge, &sample_snapshot()).expect("snapshot body");
        let challenge_body = encode_challenge(KEY, &challenge).expect("challenge body");

        let mut short_challenge = Vec::with_capacity(1 + CHALLENGE_BYTES + TAG_BYTES - 1);
        short_challenge.push(KIND_CHALLENGE);
        short_challenge.extend_from_slice(&[0u8; CHALLENGE_BYTES + TAG_BYTES - 1]);
        let challenge_cases = [
            ("empty challenge", Vec::new(), ExpectedError::EmptyFrame),
            (
                "snapshot kind passed to challenge decoder",
                snapshot_body.clone(),
                ExpectedError::UnexpectedKind(KIND_SNAPSHOT),
            ),
            (
                "challenge one byte below fixed minimum",
                short_challenge,
                ExpectedError::MalformedFrame,
            ),
        ];
        for (name, body, expected) in challenge_cases {
            assert_protocol_error(name, decode_challenge(KEY, &body), expected);
        }

        let short_snapshot = snapshot_body[..1 + CHALLENGE_BYTES + TAG_BYTES - 1].to_vec();
        let snapshot_cases = [
            ("empty snapshot", Vec::new(), ExpectedError::EmptyFrame),
            (
                "challenge kind passed to snapshot decoder",
                challenge_body.clone(),
                ExpectedError::UnexpectedKind(KIND_CHALLENGE),
            ),
            (
                "snapshot one byte below challenge+tag minimum",
                short_snapshot,
                ExpectedError::MalformedFrame,
            ),
        ];
        for (name, body, expected) in snapshot_cases {
            assert_protocol_error(name, decode_snapshot(KEY, &challenge, &body), expected);
        }
    }

    #[test]
    fn snapshot_frame_round_trips() {
        let snapshot = sample_snapshot();
        let body = encode_snapshot(KEY, &challenge(1), &snapshot).expect("encode snapshot");
        let decoded = decode_snapshot(KEY, &challenge(1), &body).expect("decode snapshot");
        assert_eq!(decoded, snapshot);
    }

    #[test]
    fn snapshot_rejects_the_wrong_key_before_any_decode() {
        let snapshot = sample_snapshot();
        let body = encode_snapshot(KEY, &challenge(1), &snapshot).expect("encode snapshot");
        assert!(matches!(
            decode_snapshot(OTHER_KEY, &challenge(1), &body),
            Err(ProtocolError::AuthenticationFailed)
        ));
    }

    #[test]
    fn signature_is_verified_before_cbor_decode() {
        let challenge = challenge(2);
        // Valid layout, invalid CBOR, WRONG key: the tag check must fail first.
        let invalid_payload = vec![0xff, 0x00, 0x13, 0x37];
        let mut bad_tag_body = Vec::new();
        bad_tag_body.push(KIND_SNAPSHOT);
        bad_tag_body.extend_from_slice(&challenge);
        bad_tag_body.extend_from_slice(&[0u8; TAG_BYTES]);
        bad_tag_body.extend_from_slice(&invalid_payload);
        assert!(matches!(
            decode_snapshot(KEY, &challenge, &bad_tag_body),
            Err(ProtocolError::AuthenticationFailed)
        ));

        // Same invalid CBOR with a VALID tag: now the decoder is reached.
        let tag = authentication_tag(
            KEY,
            &[
                DOMAIN_SNAPSHOT,
                &[KIND_SNAPSHOT],
                challenge.as_slice(),
                invalid_payload.as_slice(),
            ],
        )
        .expect("tag");
        let mut valid_tag_body = Vec::new();
        valid_tag_body.push(KIND_SNAPSHOT);
        valid_tag_body.extend_from_slice(&challenge);
        valid_tag_body.extend_from_slice(&tag);
        valid_tag_body.extend_from_slice(&invalid_payload);
        assert!(matches!(
            decode_snapshot(KEY, &challenge, &valid_tag_body),
            Err(ProtocolError::Decode(_))
        ));
    }

    #[test]
    fn a_tampered_payload_fails_authentication_before_decode() {
        let snapshot = sample_snapshot();
        let mut body = encode_snapshot(KEY, &challenge(3), &snapshot).expect("encode");
        let last = body.len() - 1;
        body[last] ^= 0x01;
        assert!(matches!(
            decode_snapshot(KEY, &challenge(3), &body),
            Err(ProtocolError::AuthenticationFailed)
        ));
    }

    #[test]
    fn recorded_snapshot_frame_cannot_be_replayed_on_another_challenge() {
        let snapshot = sample_snapshot();
        let recorded = encode_snapshot(KEY, &challenge(4), &snapshot).expect("encode");
        assert!(matches!(
            decode_snapshot(KEY, &challenge(5), &recorded),
            Err(ProtocolError::ChallengeMismatch)
        ));
        // Even if the frame's challenge bytes are swapped to the new one, the
        // HMAC was bound to the old challenge.
        let mut swapped = recorded.clone();
        swapped[1..1 + CHALLENGE_BYTES].copy_from_slice(&challenge(5));
        assert!(matches!(
            decode_snapshot(KEY, &challenge(5), &swapped),
            Err(ProtocolError::AuthenticationFailed)
        ));
    }

    #[test]
    fn sender_matching_normalizes_ipv4_mapped_addresses() {
        let configured: HashSet<IpAddr> = ["192.0.2.10".parse().expect("peer")]
            .into_iter()
            .collect();
        let mapped: IpAddr = "::ffff:192.0.2.10".parse().expect("mapped peer");
        let remote: IpAddr = "192.0.2.10".parse().expect("remote");
        assert_eq!(
            validate_sender(mapped, remote, &configured).expect("normalized sender matches"),
            remote
        );
        assert!(matches!(
            validate_sender("192.0.2.11".parse().expect("sender"), remote, &configured),
            Err(ProtocolError::SenderMismatch { .. })
        ));
        assert!(matches!(
            validate_sender("192.0.2.10".parse().expect("sender"), "192.0.2.99".parse().expect("remote"), &configured),
            Err(ProtocolError::SenderMismatch { .. })
        ));
        let other_remote: IpAddr = "198.51.100.4".parse().expect("remote");
        assert!(matches!(
            validate_sender(other_remote, other_remote, &configured),
            Err(ProtocolError::UnconfiguredPeer(_))
        ));
    }

    #[test]
    fn sequence_guard_rejects_duplicate_and_decreasing_sequences() {
        let mut guard = SequenceGuard::new();
        guard.accept(10).expect("first sequence");
        guard.accept(11).expect("strictly increasing");
        assert!(matches!(
            guard.accept(11),
            Err(ProtocolError::SequenceNotIncreasing {
                previous: 11,
                received: 11
            })
        ));
        assert!(matches!(
            guard.accept(9),
            Err(ProtocolError::SequenceNotIncreasing {
                previous: 11,
                received: 9
            })
        ));
        guard.accept(12).expect("still accepts forward progress");
    }

    #[test]
    fn snapshot_validation_enforces_version_rows_and_circuit_id_bounds() {
        let mut snapshot = sample_snapshot();
        snapshot.version = PROTOCOL_VERSION + 1;
        assert!(matches!(
            validate_snapshot(&snapshot),
            Err(ProtocolError::UnsupportedVersion(_))
        ));

        let mut snapshot = sample_snapshot();
        snapshot.rows = (0..=MAX_SNAPSHOT_ROWS)
            .map(|index| SnapshotRow {
                circuit_id: format!("c{index}"),
                down_kbps: 1,
                up_kbps: 0,
            })
            .collect();
        assert!(matches!(
            validate_snapshot(&snapshot),
            Err(ProtocolError::TooManyRows { .. })
        ));

        let mut snapshot = sample_snapshot();
        snapshot.rows[0].circuit_id.clear();
        assert!(matches!(
            validate_snapshot(&snapshot),
            Err(ProtocolError::EmptyCircuitId)
        ));

        let mut snapshot = sample_snapshot();
        snapshot.rows[0].circuit_id = "x".repeat(MAX_CIRCUIT_ID_LEN + 1);
        assert!(matches!(
            validate_snapshot(&snapshot),
            Err(ProtocolError::CircuitIdTooLong { .. })
        ));
    }

    #[test]
    fn encoding_rejects_oversized_snapshots_instead_of_emitting_them() {
        let mut snapshot = sample_snapshot();
        snapshot.rows = (0..=MAX_SNAPSHOT_ROWS)
            .map(|index| SnapshotRow {
                circuit_id: format!("c{index}"),
                down_kbps: 1,
                up_kbps: 0,
            })
            .collect();
        assert!(matches!(
            encode_snapshot(KEY, &challenge(6), &snapshot),
            Err(ProtocolError::TooManyRows { .. })
        ));
    }

    #[test]
    fn fitted_encoding_byte_trims_max_length_ids_to_a_decodable_prefix() {
        let mut snapshot = sample_snapshot();
        snapshot.rows = (0..8_000)
            .map(|index| SnapshotRow {
                circuit_id: format!("c{index:0>255}"),
                down_kbps: 1_000,
                up_kbps: 0,
            })
            .collect();
        assert_eq!(snapshot.rows[0].circuit_id.len(), MAX_CIRCUIT_ID_LEN);
        assert!(matches!(
            encode_snapshot(KEY, &challenge(7), &snapshot),
            Err(ProtocolError::FrameTooLarge { .. })
        ));

        let body = encode_snapshot_fitted(KEY, &challenge(7), &snapshot).expect("fitted encode");
        assert!(body.len() <= MAX_FRAME_BYTES);
        let decoded = decode_snapshot(KEY, &challenge(7), &body).expect("decode fitted");
        assert_eq!(decoded.version, snapshot.version);
        assert_eq!(decoded.sender_ip, snapshot.sender_ip);
        assert_eq!(decoded.boot_id, snapshot.boot_id);
        assert_eq!(decoded.seq, snapshot.seq);
        assert_eq!(decoded.timestamp_ms, snapshot.timestamp_ms);
        assert!(!decoded.rows.is_empty(), "a non-empty prefix must be kept");
        assert!(decoded.rows.len() < snapshot.rows.len());
        assert_eq!(decoded.rows, snapshot.rows[..decoded.rows.len()]);
        assert_eq!(
            snapshot.rows[decoded.rows.len()].circuit_id.len(),
            MAX_CIRCUIT_ID_LEN
        );

        let mut one_more = Snapshot {
            version: snapshot.version,
            sender_ip: snapshot.sender_ip,
            boot_id: snapshot.boot_id,
            seq: snapshot.seq,
            timestamp_ms: snapshot.timestamp_ms,
            rows: snapshot.rows[..decoded.rows.len() + 1].to_vec(),
        };
        assert!(
            matches!(
                encode_snapshot(KEY, &challenge(7), &one_more),
                Err(ProtocolError::FrameTooLarge { .. })
            ),
            "the retained prefix must be the longest that fits"
        );
        one_more.rows.clear();
        assert!(encode_snapshot(KEY, &challenge(7), &one_more).is_ok());
    }

    #[test]
    fn fitted_encoding_keeps_empty_heartbeats_and_preserves_other_errors() {
        let mut heartbeat = sample_snapshot();
        heartbeat.rows.clear();
        let body = encode_snapshot_fitted(KEY, &challenge(8), &heartbeat)
            .expect("empty heartbeat always fits");
        assert!(body.len() <= MAX_FRAME_BYTES);
        assert_eq!(
            decode_snapshot(KEY, &challenge(8), &body).expect("decode heartbeat"),
            heartbeat
        );

        let mut too_many = sample_snapshot();
        too_many.rows = (0..=MAX_SNAPSHOT_ROWS)
            .map(|index| SnapshotRow {
                circuit_id: format!("c{index}"),
                down_kbps: 1,
                up_kbps: 0,
            })
            .collect();
        assert!(matches!(
            encode_snapshot_fitted(KEY, &challenge(8), &too_many),
            Err(ProtocolError::TooManyRows { .. })
        ));

        let mut wrong_version = sample_snapshot();
        wrong_version.version = PROTOCOL_VERSION + 1;
        assert!(matches!(
            encode_snapshot_fitted(KEY, &challenge(8), &wrong_version),
            Err(ProtocolError::UnsupportedVersion(_))
        ));
    }

    #[tokio::test]
    async fn framed_io_round_trips_and_rejects_truncated_or_oversized_frames() {
        let mut bytes = Vec::new();
        write_framed(&mut bytes, b"hello").await.expect("write framed");
        assert_eq!(&bytes[..4], &5u32.to_be_bytes());
        let mut reader: &[u8] = &bytes;
        let decoded = read_framed(&mut reader).await.expect("read framed");
        assert_eq!(decoded, b"hello");

        // Truncated body: declare 10 bytes, provide 3.
        let truncated = [0u8, 0, 0, 10, 1, 2, 3];
        let mut reader: &[u8] = &truncated;
        assert!(matches!(
            read_framed(&mut reader).await,
            Err(ProtocolError::Truncated {
                expected: 10,
                actual: 3
            })
        ));

        // Truncated header.
        let mut reader: &[u8] = &[0u8, 0];
        assert!(matches!(
            read_framed(&mut reader).await,
            Err(ProtocolError::Truncated {
                expected: FRAME_HEADER_BYTES,
                actual: 2
            })
        ));

        // Oversized declaration: rejected before allocating a body buffer.
        let oversized = ((MAX_FRAME_BYTES + 1) as u32).to_be_bytes();
        let mut reader: &[u8] = &oversized;
        assert!(matches!(
            read_framed(&mut reader).await,
            Err(ProtocolError::FrameTooLarge { .. })
        ));

        // Zero-length frame header is an empty frame.
        let empty_header = 0u32.to_be_bytes();
        let mut reader: &[u8] = &empty_header;
        assert!(matches!(
            read_framed(&mut reader).await,
            Err(ProtocolError::EmptyFrame)
        ));

        // Empty frame body write is refused without writing a header.
        let mut sink: Vec<u8> = Vec::new();
        assert!(matches!(
            write_framed(&mut sink, &[]).await,
            Err(ProtocolError::EmptyFrame)
        ));
        assert!(sink.is_empty(), "an empty body must not emit a length prefix");

        // Oversized write is refused.
        let body = vec![0u8; MAX_FRAME_BYTES + 1];
        let mut sink: Vec<u8> = Vec::new();
        assert!(matches!(
            write_framed(&mut sink, &body).await,
            Err(ProtocolError::FrameTooLarge { .. })
        ));
    }
}
