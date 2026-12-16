use anyhow::anyhow;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::lts2_sys::RemoteCommand;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum RemoteInsightRequest {
    ShaperThroughput { seconds: i32 },
    ShaperPackets { seconds: i32 },
    ShaperPercent { seconds: i32 },
    ShaperFlows { seconds: i32 },
    ShaperRttHistogram { seconds: i32 },
    ShaperTopDownloaders { seconds: i32 },
    ShaperWorstRtt { seconds: i32 },
    ShaperWorstRxmit { seconds: i32 },
    ShaperTopFlows { seconds: i32 },
    ShaperRecentMedians,
    CakeStatsTotals { seconds: i32 },
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub enum SupportTicketStatus {
    #[serde(rename = "NEW")]
    New,
    #[serde(rename = "OPEN")]
    Open,
    #[serde(rename = "CLOSED")]
    Closed,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SupportTicketComment {
    pub commentor: String,
    /// Unix timestamp (seconds).
    pub date: i64,
    pub body: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SupportTicketSummary {
    pub id: i64,
    pub subject: String,
    pub priority: u8,
    pub status: SupportTicketStatus,
    /// Unix timestamp (seconds).
    pub updated_at: i64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SupportTicket {
    pub id: i64,
    pub license: Uuid,
    pub subject: String,
    pub priority: u8,
    pub body: String,
    pub comments: Vec<SupportTicketComment>,
    pub status: SupportTicketStatus,
    /// Unix timestamp (seconds).
    pub created_at: i64,
    /// Unix timestamp (seconds).
    pub updated_at: i64,
}

pub const MAX_DECOMPRESSED_WS_MSG_BYTES: usize = 16 * 1024 * 1024; // 16 MiB

/// Lenient CBOR decode for the additive Welcome `protocol` field: only a
/// checked unsigned integer in `u8` range is `Some`; omitted, null, text, or
/// out-of-range values decode as `None` without failing the whole Welcome.
fn deserialize_lenient_protocol<'de, D>(deserializer: D) -> Result<Option<u8>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = serde_cbor::Value::deserialize(deserializer)?;
    Ok(match value {
        serde_cbor::Value::Integer(value) => u8::try_from(value).ok(),
        _ => None,
    })
}

#[derive(Debug, Serialize, Deserialize)]
pub enum WsMessage {
    // Messages FROM the Shaper
    Hello {
        magic: u32,
    },
    License {
        license: Uuid,
        node_id: String,
        node_name: String,
        #[serde(default)]
        shaper_version: Option<String>,
        /// Derived hardware fingerprint used for capacity-licence binding.
        ///
        /// Always produced as a pair with [`Self::License::provenance`]: both
        /// are `Some` or both are `None`. Absence is `None` (CBOR `null`, JSON
        /// `null`), never the string `"none"`.
        #[serde(default)]
        hardware_id: Option<String>,
        /// Fingerprint source: `"dmi"` or `"machine-id"`.
        ///
        /// Meaningless without [`Self::License::hardware_id`]: this field is
        /// preserved in lockstep with it and is never set alone.
        #[serde(default)]
        provenance: Option<String>,
    },
    LicenseGrantRequest {
        public_key: Vec<u8>,
    },
    HeartbeatReply {
        insight_time: i64,
    },
    BeginIngest {
        unique_id: u64,
        n_chunks: u64,
    },
    IngestChunk {
        unique_id: u64,
        chunk: u64,
        n_chunks: u64,
        data: Vec<u8>,
    },
    EndIngest {
        unique_id: u64,
        n_chunks: u64,
    },
    RequestTopology {
        network_hash: i64,
        devices_hash: i64,
    },
    ApiReply {
        request_id: u64,
        status: u16,
        headers: Vec<(String, String)>,
        data: Vec<u8>,
    },

    // Heartbeats (from Insight)
    Heartbeat {
        timestamp: i64,
    },

    // Replies TO the Shaper
    Welcome {
        valid: bool,
        license_state: i32,
        expiration_date: i64,
        /// Server-advertised ingest wire protocol (`Some(3)` for protocol v3).
        /// Old servers omit the field, so absence or a malformed value decodes
        /// as `None` (sticky v2). `Some(3)` enables every populated family.
        #[serde(default, deserialize_with = "deserialize_lenient_protocol")]
        protocol: Option<u8>,
    },
    InsightPublicKey {
        public_key: Vec<u8>,
    },
    LicenseGrant {
        payload: Vec<u8>,
        signature: Vec<u8>,
    },
    YouMaySubmit {
        ingestion_id: u64,
    },
    RemoteCommands {
        commands: Vec<RemoteCommand>,
    },
    HereIsTopology {
        new_network_hash: i64,
        new_devices_hash: i64,
        chunk: u64,
        n_chunks: u64,
        data: Vec<u8>,
    },
    StartStreaming {
        request_id: u64,
        circuit_hash: i64,
    },
    StartShaperStreaming {
        request_id: u64,
    },
    // Request a one-shot shaper tree snapshot
    StartShaperTreeStreaming {
        request_id: u64,
    },
    StreamingCircuit {
        request_id: u64,
        circuit_hash: i64,
        data: Vec<u8>,
    },
    StreamingShaper {
        request_id: u64,
        bytes_down: u64,
        bytes_up: u64,
        shaped_bytes_down: u64,
        shaped_bytes_up: u64,
        packets_down: u64,
        packets_up: u64,
    },
    // Reply containing a one-shot shaper tree snapshot (CBOR encoded payload)
    StreamingShaperTree {
        request_id: u64,
        data: Vec<u8>,
    },
    HistoryQuery {
        request_id: u64,
        query: RemoteInsightRequest,
    },
    HistoryQueryResult {
        request_id: u64,
        tag: String,
        seconds: i32,
        data: Option<Vec<u8>>,
    },
    MakeApiRequest {
        request_id: u64,
        method: ApiRequestType,
        url_suffix: String,
        body: Option<String>,
    },
    // Chatbot (Ask Libby) streaming via Insight chatbot service
    // From Shaper -> Insight
    ChatbotStart {
        request_id: u64,
        browser_ts_ms: Option<i64>,
        browser_language: Option<String>,
    },
    ChatbotUserInput {
        request_id: u64,
        text: String,
    },
    ChatbotStop {
        request_id: u64,
    },

    // Support tickets (customer support system)
    // From Shaper -> Insight
    SupportTicketList {
        request_id: u64,
    },
    SupportTicketGet {
        request_id: u64,
        ticket_id: i64,
    },
    SupportTicketCreate {
        request_id: u64,
        subject: String,
        priority: u8,
        body: String,
        commentor: String,
    },
    SupportTicketAddComment {
        request_id: u64,
        ticket_id: i64,
        commentor: String,
        date: i64,
        body: String,
    },

    // From Insight -> Shaper (streaming chunks or errors)
    ChatbotChunk {
        request_id: u64,
        data: Vec<u8>,
    },
    ChatbotError {
        request_id: u64,
        message: String,
    },

    // From Insight -> Shaper
    SupportTicketListResult {
        request_id: u64,
        tickets: Vec<SupportTicketSummary>,
    },
    SupportTicketGetResult {
        request_id: u64,
        ticket: Option<SupportTicket>,
    },
    SupportTicketCreateResult {
        request_id: u64,
        ticket: SupportTicket,
    },
    SupportTicketAddCommentResult {
        request_id: u64,
    },
    SupportTicketError {
        request_id: u64,
        message: String,
    },
}

#[derive(Debug, Serialize, Deserialize)]
pub enum ApiRequestType {
    Get,
    Post,
    Delete,
}

impl WsMessage {
    pub fn to_bytes(&self) -> anyhow::Result<(usize, usize, Vec<u8>)> {
        let raw_bytes = serde_cbor::to_vec(self)?;
        let compressed_bytes = miniz_oxide::deflate::compress_to_vec(&raw_bytes, 10);
        Ok((raw_bytes.len(), compressed_bytes.len(), compressed_bytes))
    }

    pub fn from_bytes(bytes: &[u8]) -> anyhow::Result<Self> {
        let decompressed_bytes = miniz_oxide::inflate::decompress_to_vec_with_limit(
            bytes,
            MAX_DECOMPRESSED_WS_MSG_BYTES,
        )
        .map_err(|_e| anyhow!("Decompression error or size limit exceeded"))?;
        Ok(serde_cbor::from_slice(&decompressed_bytes)?)
    }
}

#[cfg(test)]
mod tests {
    use super::WsMessage;
    use serde::{Deserialize, Serialize};
    use uuid::Uuid;

    /// The pre-`shaper_version`/pre-hardware shape: an old shaper or Insight
    /// must keep decoding payloads that carry the newer optional keys.
    #[derive(Deserialize, Serialize)]
    enum LegacyWsMessage {
        License {
            license: Uuid,
            node_id: String,
            node_name: String,
        },
    }

    fn license_message(hardware_id: Option<&str>, provenance: Option<&str>) -> WsMessage {
        WsMessage::License {
            license: Uuid::nil(),
            node_id: "node-1".to_string(),
            node_name: "Node 1".to_string(),
            shaper_version: Some("2.1.0".to_string()),
            hardware_id: hardware_id.map(str::to_string),
            provenance: provenance.map(str::to_string),
        }
    }

    #[test]
    fn license_round_trips_with_version() {
        let message = license_message(Some("0123456789abcdef0123456789abcdef"), Some("dmi"));
        let (_, _, bytes) = message
            .to_bytes()
            .expect("license message should serialize for round-trip test");

        match WsMessage::from_bytes(&bytes)
            .expect("license message should decode for round-trip test")
        {
            WsMessage::License {
                shaper_version,
                hardware_id,
                provenance,
                node_id,
                node_name,
                ..
            } => {
                assert_eq!(node_id, "node-1");
                assert_eq!(node_name, "Node 1");
                assert_eq!(shaper_version.as_deref(), Some("2.1.0"));
                assert_eq!(
                    hardware_id.as_deref(),
                    Some("0123456789abcdef0123456789abcdef")
                );
                assert_eq!(provenance.as_deref(), Some("dmi"));
            }
            other => panic!("unexpected decoded message: {other:?}"),
        }
    }

    #[test]
    fn license_round_trips_both_provenance_literals() {
        for provenance in ["dmi", "machine-id"] {
            let message =
                license_message(Some("0123456789abcdef0123456789abcdef"), Some(provenance));
            let (_, _, bytes) = message
                .to_bytes()
                .expect("license message should serialize for round-trip test");

            match WsMessage::from_bytes(&bytes)
                .expect("license message should decode for round-trip test")
            {
                WsMessage::License {
                    provenance: decoded,
                    ..
                } => {
                    assert_eq!(decoded.as_deref(), Some(provenance));
                }
                other => panic!("unexpected decoded message: {other:?}"),
            }
        }
    }

    #[test]
    fn legacy_license_payload_without_optional_fields_decodes_to_none() {
        let legacy = LegacyWsMessage::License {
            license: Uuid::nil(),
            node_id: "legacy-node".to_string(),
            node_name: "Legacy Node".to_string(),
        };
        let raw_bytes =
            serde_cbor::to_vec(&legacy).expect("legacy license payload should encode to CBOR");
        let bytes = miniz_oxide::deflate::compress_to_vec(&raw_bytes, 1);

        match WsMessage::from_bytes(&bytes)
            .expect("legacy license payload should decode without optional fields")
        {
            WsMessage::License {
                shaper_version,
                hardware_id,
                provenance,
                node_id,
                node_name,
                ..
            } => {
                assert_eq!(node_id, "legacy-node");
                assert_eq!(node_name, "Legacy Node");
                assert_eq!(shaper_version, None);
                assert_eq!(hardware_id, None);
                assert_eq!(provenance, None);
            }
            other => panic!("unexpected decoded message: {other:?}"),
        }
    }

    #[test]
    fn license_round_trips_the_absent_hardware_pair() {
        // The realistic white-box shape: no usable fingerprint at all.
        let message = license_message(None, None);
        let (_, _, bytes) = message
            .to_bytes()
            .expect("license message should serialize for round-trip test");

        match WsMessage::from_bytes(&bytes)
            .expect("license message should decode for round-trip test")
        {
            WsMessage::License {
                hardware_id,
                provenance,
                ..
            } => {
                assert_eq!(hardware_id, None);
                assert_eq!(provenance, None);
            }
            other => panic!("unexpected decoded message: {other:?}"),
        }
    }

    #[test]
    fn old_decoder_ignores_new_hardware_fields() {
        let message = license_message(Some("0123456789abcdef0123456789abcdef"), Some("machine-id"));
        let raw_bytes =
            serde_cbor::to_vec(&message).expect("license message should encode to CBOR");

        match serde_cbor::from_slice::<LegacyWsMessage>(&raw_bytes)
            .expect("old decoder should ignore unknown optional keys")
        {
            LegacyWsMessage::License {
                node_id, node_name, ..
            } => {
                assert_eq!(node_id, "node-1");
                assert_eq!(node_name, "Node 1");
            }
        }
    }

    /// The decoded CBOR field map of one `WsMessage` variant: variant name
    /// checked, keys flattened to strings so the wire names can be pinned
    /// exactly.
    fn enum_cbor_fields(
        message: &WsMessage,
        expected_variant: &str,
    ) -> Vec<(String, serde_cbor::Value)> {
        let raw = serde_cbor::to_vec(message).expect("message should encode to CBOR");
        let value: serde_cbor::Value =
            serde_cbor::from_slice(&raw).expect("message should be CBOR");
        let serde_cbor::Value::Map(outer) = value else {
            panic!("the enum must encode as a CBOR map");
        };
        let mut outer = outer.into_iter();
        let (serde_cbor::Value::Text(variant), serde_cbor::Value::Map(fields)) =
            outer.next().expect("the enum map must carry one variant")
        else {
            panic!("the variant must encode as a CBOR map");
        };
        assert_eq!(
            variant, expected_variant,
            "the wire variant name is load-bearing"
        );
        assert!(
            outer.next().is_none(),
            "the enum map must carry exactly one variant"
        );
        fields
            .into_iter()
            .map(|(key, value)| match key {
                serde_cbor::Value::Text(key) => (key, value),
                other => panic!("CBOR map keys must be text, got {other:?}"),
            })
            .collect()
    }

    fn license_cbor_fields(message: &WsMessage) -> Vec<(String, serde_cbor::Value)> {
        enum_cbor_fields(message, "License")
    }

    #[test]
    fn license_cbor_map_uses_the_exact_hardware_key_names() {
        let mut names = license_cbor_fields(&license_message(
            Some("0123456789abcdef0123456789abcdef"),
            Some("dmi"),
        ))
        .into_iter()
        .map(|(key, _)| key)
        .collect::<Vec<_>>();
        names.sort();
        assert_eq!(
            names,
            [
                "hardware_id",
                "license",
                "node_id",
                "node_name",
                "provenance",
                "shaper_version",
            ],
            "the License map must carry exactly these field names"
        );
    }

    #[test]
    fn license_cbor_map_keeps_both_hardware_keys_when_absent() {
        // Options have `#[serde(default)]` but no `skip_serializing_if`, so the
        // absent pair is serialized as explicit nulls, not omitted keys. This
        // documents the current encoding: a future `skip_serializing_if` would
        // change the map's key set, and this test must be updated deliberately.
        let fields = license_cbor_fields(&license_message(None, None));
        let value_of = |wanted: &str| {
            fields
                .iter()
                .find(|(key, _)| key == wanted)
                .map(|(_, value)| value)
        };
        assert!(
            matches!(value_of("hardware_id"), Some(serde_cbor::Value::Null)),
            "an absent hardware_id is a present key with a null value"
        );
        assert!(
            matches!(value_of("provenance"), Some(serde_cbor::Value::Null)),
            "an absent provenance is a present key with a null value"
        );
    }

    /// A Welcome from a pre-v3 server carries no optional keys.
    #[derive(Serialize)]
    enum LegacyWelcome {
        Welcome {
            valid: bool,
            license_state: i32,
            expiration_date: i64,
        },
    }

    #[test]
    fn protocol_only_welcome_round_trips_and_omits_features_on_wire() {
        let message = WsMessage::Welcome {
            valid: true,
            license_state: 5,
            expiration_date: 1_800_000_000,
            protocol: Some(3),
        };
        let mut names = enum_cbor_fields(&message, "Welcome")
            .into_iter()
            .map(|(key, _)| key)
            .collect::<Vec<_>>();
        names.sort();
        assert_eq!(
            names,
            ["expiration_date", "license_state", "protocol", "valid"],
            "Welcome must carry protocol and omit the removed features key"
        );
        let (_, _, bytes) = message
            .to_bytes()
            .expect("Welcome should serialize for round-trip test");
        match WsMessage::from_bytes(&bytes).expect("protocol-only Welcome should decode") {
            WsMessage::Welcome {
                valid,
                license_state,
                expiration_date,
                protocol,
            } => {
                assert!(valid);
                assert_eq!(license_state, 5);
                assert_eq!(expiration_date, 1_800_000_000);
                assert_eq!(protocol, Some(3));
            }
            other => panic!("unexpected decoded message: {other:?}"),
        }
    }

    #[test]
    fn legacy_welcome_without_protocol_decodes_to_none() {
        let legacy = LegacyWelcome::Welcome {
            valid: true,
            license_state: 1,
            expiration_date: 1_700_000_000,
        };
        let raw_bytes =
            serde_cbor::to_vec(&legacy).expect("legacy Welcome should encode to CBOR");
        let bytes = miniz_oxide::deflate::compress_to_vec(&raw_bytes, 1);

        match WsMessage::from_bytes(&bytes)
            .expect("legacy Welcome should decode with protocol defaulted")
        {
            WsMessage::Welcome {
                valid,
                license_state,
                expiration_date,
                protocol,
            } => {
                assert!(valid);
                assert_eq!(license_state, 1);
                assert_eq!(expiration_date, 1_700_000_000);
                assert_eq!(protocol, None);
            }
            other => panic!("unexpected decoded message: {other:?}"),
        }
    }

    fn welcome_base_fields() -> std::collections::BTreeMap<serde_cbor::Value, serde_cbor::Value> {
        use serde_cbor::Value;
        std::collections::BTreeMap::from([
            (Value::Text("valid".to_string()), Value::Bool(true)),
            (Value::Text("license_state".to_string()), Value::Integer(5)),
            (
                Value::Text("expiration_date".to_string()),
                Value::Integer(1_800_000_000),
            ),
        ])
    }

    fn compressed_welcome_map(
        fields: std::collections::BTreeMap<serde_cbor::Value, serde_cbor::Value>,
    ) -> Vec<u8> {
        use serde_cbor::Value;
        let outer = Value::Map(std::collections::BTreeMap::from([(
            Value::Text("Welcome".to_string()),
            Value::Map(fields),
        )]));
        let raw_bytes = serde_cbor::to_vec(&outer).expect("Welcome map encodes");
        miniz_oxide::deflate::compress_to_vec(&raw_bytes, 1)
    }

    fn decode_welcome_protocol(
        protocol: Option<serde_cbor::Value>,
        legacy_features: Option<serde_cbor::Value>,
    ) -> Option<u8> {
        use serde_cbor::Value;
        let mut fields = welcome_base_fields();
        if let Some(protocol) = protocol {
            fields.insert(Value::Text("protocol".to_string()), protocol);
        }
        if let Some(features) = legacy_features {
            fields.insert(Value::Text("features".to_string()), features);
        }
        match WsMessage::from_bytes(&compressed_welcome_map(fields))
            .expect("lenient Welcome map decodes")
        {
            WsMessage::Welcome { protocol, .. } => protocol,
            other => panic!("unexpected decoded message: {other:?}"),
        }
    }

    #[test]
    fn welcome_lenient_protocol_decodes_through_actual_cbor_maps() {
        use serde_cbor::Value;
        let cases: Vec<(Option<Value>, Option<u8>)> = vec![
            (None, None),
            (Some(Value::Null), None),
            (Some(Value::Text("3".to_string())), None),
            (Some(Value::Integer(-1)), None),
            (Some(Value::Integer(256)), None),
            (Some(Value::Integer(3)), Some(3)),
            (Some(Value::Integer(0)), Some(0)),
        ];
        for (protocol, expected) in cases {
            assert_eq!(
                decode_welcome_protocol(protocol.clone(), None),
                expected,
                "protocol={protocol:?}"
            );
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
            assert_eq!(
                decode_welcome_protocol(Some(Value::Integer(3)), legacy_features.clone()),
                Some(3),
                "legacy features {legacy_features:?} must not gate protocol v3"
            );
        }
    }

    #[test]
    fn welcome_malformed_required_fields_still_fail() {
        use serde_cbor::Value;
        let mut missing_license_state = welcome_base_fields();
        missing_license_state.remove(&Value::Text("license_state".to_string()));
        assert!(
            WsMessage::from_bytes(&compressed_welcome_map(missing_license_state)).is_err(),
            "missing required license_state must still fail"
        );

        let mut wrong_valid_type = welcome_base_fields();
        wrong_valid_type.insert(
            Value::Text("valid".to_string()),
            Value::Text("yes".to_string()),
        );
        assert!(
            WsMessage::from_bytes(&compressed_welcome_map(wrong_valid_type)).is_err(),
            "wrong-type required valid must still fail"
        );

        let mut malformed_optional_with_missing_required = welcome_base_fields();
        malformed_optional_with_missing_required
            .remove(&Value::Text("expiration_date".to_string()));
        malformed_optional_with_missing_required
            .insert(Value::Text("protocol".to_string()), Value::Text("3".to_string()));
        malformed_optional_with_missing_required
            .insert(Value::Text("features".to_string()), Value::Integer(-5));
        assert!(
            WsMessage::from_bytes(&compressed_welcome_map(
                malformed_optional_with_missing_required
            ))
            .is_err(),
            "lenient optional fields must not hide a missing required field"
        );
    }
}
