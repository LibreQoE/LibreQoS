//! Hardware fingerprint derivation and shared capacity-licence grant policy.
//!
//! The fingerprint is a stable, non-reversible identifier built from read-only
//! DMI data, with `/etc/machine-id` as a fallback. It is not an authentication
//! secret: it binds a capacity licence to a machine, and a patched host can
//! still forge it.
//!
//! Only a successful derivation is cached: the identifiers cannot change while
//! the process runs, but a failed read (empty file during early boot, transient
//! sysfs error) is retried, at most once per [`FAILED_DERIVATION_RETRY_INTERVAL`],
//! so an early-boot read can recover without a restart while a host with no
//! usable identifier does not pay a sysfs read on every licence check.
//!
//! `hardware_id` is the wire and UI name for this fingerprint. It is not the
//! same identity as `Config::calculate_node_id`: `node_id` hashes the raw,
//! untrimmed `/etc/machine-id` with no DMI input and keeps the full digest,
//! while this fingerprint trims, filters placeholders, prefers DMI and keeps 32
//! hex characters. Never substitute one for the other, and never "align" the
//! two derivations: changing either rebinds every capacity licence.
//!
//! ## Effective placeholder ruleset
//!
//! Both consumers (`lqos_config` through its re-exports, and `bridge_rs`) must
//! hash exactly the same inputs, so the ruleset is stated here rather than in a
//! review packet. A DMI field is discarded when, after trimming:
//!
//! - it is empty, or compacts to nothing;
//! - its compact form (lowercased, separators `-`, `:`, `.` and whitespace
//!   removed) equals `defaultstring`, `tobefilledbyoem`, `notspecified`,
//!   `notapplicable` or `systemserialnumber`;
//! - every character of its compact form is `0`, or every character is `f`;
//! - its compact form is the AMI UUID
//!   `03000200040005000006000700080009`.
//!
//! The last three word-list entries are an intentional superset of Appendix B
//! (`LICENSE_SYSTEM_PLAN.md`), which names only "Default string" and "To be
//! filled by O.E.M." explicitly: the white-box vendors that ship
//! "Not Specified", "Not Applicable" and "System Serial Number" are the same
//! population the AMI/zero rules target. `/etc/machine-id` is rejected when its
//! compact form is all zero (the cloned-image default) or all `f`.
//!
//! [`policy`] holds the entitlement rules that follow signature verification;
//! it lives here so the two independent verifiers cannot drift. [`rate_cap`]
//! applies a verified grant's capacity to a circuit's runtime rates.

#![deny(clippy::unwrap_used)]
#![warn(missing_docs)]

use sha2::{Digest, Sha256};
use std::path::Path;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

pub mod fixtures;
pub mod policy;
pub mod rate_cap;

/// Provenance reported when the fingerprint comes from DMI fields.
pub const HARDWARE_FINGERPRINT_PROVENANCE_DMI: &str = "dmi";
/// Provenance reported when the fingerprint falls back to `/etc/machine-id`.
pub const HARDWARE_FINGERPRINT_PROVENANCE_MACHINE_ID: &str = "machine-id";

/// Domain separator and first line of the hashed input.
///
/// The `v1` tag is load-bearing: changing the field set or its order changes
/// every derived ID and is a planned mass-rebind event.
const HARDWARE_FINGERPRINT_HASH_DOMAIN: &str = "lqos-hw-v1\n";

/// Hex characters retained from the SHA-256 digest (the first 16 bytes).
const FINGERPRINT_HEX_CHARS: usize = 32;

/// Identifier files, relative to the read root: `/` on a real host, a temp
/// directory in tests.
const PRODUCT_UUID_RELATIVE_PATH: &str = "sys/class/dmi/id/product_uuid";
const BOARD_SERIAL_RELATIVE_PATH: &str = "sys/class/dmi/id/board_serial";
const PRODUCT_SERIAL_RELATIVE_PATH: &str = "sys/class/dmi/id/product_serial";
const MACHINE_ID_RELATIVE_PATH: &str = "etc/machine-id";

/// Minimum interval between retries after a failed derivation.
///
/// The identifiers cannot change while the process runs, so a failure only
/// matters when a file was empty during early boot. Remembering the failure for
/// one second keeps that recovery while leaving the read path cheap.
const FAILED_DERIVATION_RETRY_INTERVAL: Duration = Duration::from_secs(1);

/// Documented placeholder strings, in compact (lowercase, separator-free) form.
const PLACEHOLDER_VALUES_COMPACT: [&str; 5] = [
    "defaultstring",
    "tobefilledbyoem",
    "notspecified",
    "notapplicable",
    "systemserialnumber",
];

/// The AMI UUID seen on many white-box boards, in separator-free lowercase form.
const AMI_UUID_COMPACT: &str = "03000200040005000006000700080009";

/// The source that supplied a fingerprint.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Provenance {
    Dmi,
    MachineId,
}

impl Provenance {
    fn as_str(self) -> &'static str {
        match self {
            Self::Dmi => HARDWARE_FINGERPRINT_PROVENANCE_DMI,
            Self::MachineId => HARDWARE_FINGERPRINT_PROVENANCE_MACHINE_ID,
        }
    }
}

/// A derived hardware fingerprint and the source that supplied it.
///
/// The fields are private so an id and its provenance can only be produced
/// together, by [`hardware_fingerprint`] or [`HardwareFingerprint::wire_parts`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct HardwareFingerprint {
    id: String,
    provenance: Provenance,
}

impl HardwareFingerprint {
    /// The 32-character lowercase hexadecimal identifier.
    pub fn id(&self) -> &str {
        &self.id
    }

    /// The id and its provenance literal as the flat wire pair.
    ///
    /// The two values are always produced together; the wire keeps them flat
    /// for the optional, backward-compatible `License` fields.
    pub fn wire_parts(&self) -> (String, String) {
        (self.id.clone(), self.provenance.as_str().to_string())
    }
}

/// Raw identifiers read from the host, before placeholder filtering.
///
/// Values are trimmed by the derivation, so callers may pass them as read.
#[derive(Clone, Copy, Debug, Default)]
struct HardwareFingerprintInputs<'a> {
    /// Contents of `/sys/class/dmi/id/product_uuid`.
    pub product_uuid: Option<&'a str>,
    /// Contents of `/sys/class/dmi/id/board_serial`.
    pub board_serial: Option<&'a str>,
    /// Contents of `/sys/class/dmi/id/product_serial`.
    pub product_serial: Option<&'a str>,
    /// Contents of `/etc/machine-id`; fallback only.
    pub machine_id: Option<&'a str>,
}

/// Caches a successful fingerprint and rate-limits retries after a failure.
struct FingerprintCache {
    fingerprint: OnceLock<HardwareFingerprint>,
    /// When the last derivation failed; `None` until one does.
    last_failure: Mutex<Option<Instant>>,
}

impl FingerprintCache {
    const fn new() -> Self {
        Self {
            fingerprint: OnceLock::new(),
            last_failure: Mutex::new(None),
        }
    }

    /// The cached fingerprint, or one derived now.
    ///
    /// A derivation that fails is remembered for
    /// [`FAILED_DERIVATION_RETRY_INTERVAL`] so a host with no usable identifier
    /// does not re-read sysfs on every check; after that the probe runs again.
    fn get(
        &self,
        now: Instant,
        derive: impl FnOnce() -> Option<HardwareFingerprint>,
    ) -> Option<&HardwareFingerprint> {
        if let Some(fingerprint) = self.fingerprint.get() {
            return Some(fingerprint);
        }
        if self.failed_recently(now) {
            return None;
        }
        match derive() {
            Some(fingerprint) => Some(self.fingerprint.get_or_init(|| fingerprint)),
            None => {
                self.record_failure(now);
                None
            }
        }
    }

    fn failed_recently(&self, now: Instant) -> bool {
        let Ok(guard) = self.last_failure.lock() else {
            // A poisoned lock means a previous holder panicked; retry rather
            // than wedge the fingerprint for the life of the process.
            return false;
        };
        guard.is_some_and(|last| {
            now.saturating_duration_since(last) < FAILED_DERIVATION_RETRY_INTERVAL
        })
    }

    fn record_failure(&self, now: Instant) {
        match self.last_failure.lock() {
            Ok(mut guard) => *guard = Some(now),
            Err(mut poisoned) => **poisoned.get_mut() = Some(now),
        }
    }
}

static HOST_FINGERPRINT: FingerprintCache = FingerprintCache::new();

/// Derives the fingerprint for this machine.
///
/// A successful derivation is cached for the rest of the process. A failure is
/// retried after [`FAILED_DERIVATION_RETRY_INTERVAL`], not on every call.
/// Returns `None` when no usable identifier survives placeholder filtering.
pub fn hardware_fingerprint() -> Option<&'static HardwareFingerprint> {
    HOST_FINGERPRINT.get(Instant::now(), || hardware_fingerprint_at(Path::new("/")))
}

/// Derives the fingerprint from the identifier files under `root`.
///
/// The entry point passes `/`; tests pass a temporary directory holding the
/// same `sys/class/dmi/id/` and `etc/machine-id` layout. Nothing is cached here:
/// a miss must be retried by the caller.
fn hardware_fingerprint_at(root: &Path) -> Option<HardwareFingerprint> {
    let product_uuid = read_identifier(&root.join(PRODUCT_UUID_RELATIVE_PATH));
    let board_serial = read_identifier(&root.join(BOARD_SERIAL_RELATIVE_PATH));
    let product_serial = read_identifier(&root.join(PRODUCT_SERIAL_RELATIVE_PATH));
    let machine_id = read_identifier(&root.join(MACHINE_ID_RELATIVE_PATH));
    derive_hardware_fingerprint(&HardwareFingerprintInputs {
        product_uuid: product_uuid.as_deref(),
        board_serial: board_serial.as_deref(),
        product_serial: product_serial.as_deref(),
        machine_id: machine_id.as_deref(),
    })
}

/// Derives a fingerprint from injected identifier values.
///
/// DMI fields win when at least one survives placeholder filtering; otherwise
/// a non-default `/etc/machine-id` is used; otherwise the result is `None`.
fn derive_hardware_fingerprint(
    inputs: &HardwareFingerprintInputs<'_>,
) -> Option<HardwareFingerprint> {
    let (hash_input, provenance) = hash_input_for(inputs)?;
    let digest = Sha256::digest(hash_input.as_bytes());
    let id = encode_hex_lower(&digest[..FINGERPRINT_HEX_CHARS / 2]);
    Some(HardwareFingerprint { id, provenance })
}

/// Builds the exact hashed input and names its provenance.
fn hash_input_for(inputs: &HardwareFingerprintInputs<'_>) -> Option<(String, Provenance)> {
    // Fixed order: product_uuid, board_serial, product_serial. Only surviving
    // fields are written, each as "<field>=<value>\n", after the domain line.
    let dmi_fields = [
        ("product_uuid", inputs.product_uuid),
        ("board_serial", inputs.board_serial),
        ("product_serial", inputs.product_serial),
    ];
    let mut body = String::new();
    for (name, value) in dmi_fields {
        let Some(value) = value.map(str::trim).filter(|value| !is_placeholder(value)) else {
            continue;
        };
        body.push_str(name);
        body.push('=');
        body.push_str(value);
        body.push('\n');
    }

    if !body.is_empty() {
        return Some((
            format!("{HARDWARE_FINGERPRINT_HASH_DOMAIN}{body}"),
            Provenance::Dmi,
        ));
    }

    let machine_id = inputs
        .machine_id
        .map(str::trim)
        .filter(|value| !is_rejected_machine_id(value))?;
    Some((
        format!("{HARDWARE_FINGERPRINT_HASH_DOMAIN}machine_id={machine_id}\n"),
        Provenance::MachineId,
    ))
}

/// Whether a value is an empty or documented placeholder DMI field.
fn is_placeholder(value: &str) -> bool {
    if value.is_empty() {
        return true;
    }

    // The word list, the all-zero/all-f forms and the AMI UUID all compare in
    // the same compact form, so whitespace, punctuation and case near-misses
    // ("Default  String", "Not&nbsp;Specified", a missing final period) are
    // filtered instead of being hashed.
    let compact = compact_identifier(value);
    if compact.is_empty() || PLACEHOLDER_VALUES_COMPACT.contains(&compact.as_str()) {
        return true;
    }
    if compact.bytes().all(|byte| byte == b'0') || compact.bytes().all(|byte| byte == b'f') {
        return true;
    }
    compact == AMI_UUID_COMPACT
}

/// The recognised cloned-image defaults for `/etc/machine-id`.
///
/// A fresh image may ship an all-zero machine-id; a virtualised host can ship
/// all `f`. Any other value is treated as real: systemd has no other installed
/// default, and guessing further would reject legitimate hosts.
fn is_rejected_machine_id(value: &str) -> bool {
    let compact = compact_identifier(value);
    compact.bytes().all(|byte| byte == b'0') || compact.bytes().all(|byte| byte == b'f')
}

/// Lowercases and drops the separators DMI values use
/// (`-`, `:`, `.`, and any whitespace, including a non-breaking space).
fn compact_identifier(value: &str) -> String {
    value
        .chars()
        .filter(|ch| !matches!(ch, '-' | ':' | '.') && !ch.is_whitespace())
        .map(|ch| ch.to_ascii_lowercase())
        .collect()
}

/// Reads one identifier file, returning its trimmed contents when non-empty.
///
/// Missing, unreadable, empty and whitespace-only files all return `None`.
fn read_identifier(path: &Path) -> Option<String> {
    let value = std::fs::read_to_string(path).ok()?;
    let value = value.trim();
    (!value.is_empty()).then(|| value.to_owned())
}

/// Encodes bytes as lowercase hexadecimal (the fingerprint keeps 32 chars).
fn encode_hex_lower(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut encoded = String::with_capacity(bytes.len().saturating_mul(2));
    for &byte in bytes {
        encoded.push(HEX[(byte >> 4) as usize] as char);
        encoded.push(HEX[(byte & 0x0f) as usize] as char);
    }
    encoded
}

#[cfg(test)]
mod tests {
    use super::{
        AMI_UUID_COMPACT, FAILED_DERIVATION_RETRY_INTERVAL, FingerprintCache,
        HARDWARE_FINGERPRINT_HASH_DOMAIN, HARDWARE_FINGERPRINT_PROVENANCE_DMI,
        HARDWARE_FINGERPRINT_PROVENANCE_MACHINE_ID, HardwareFingerprintInputs, Provenance,
        derive_hardware_fingerprint, hardware_fingerprint_at, hash_input_for, read_identifier,
    };
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Instant;

    const VALID_UUID: &str = "11111111-2222-3333-4444-555555555555";
    const VALID_MACHINE_ID: &str = "0123456789abcdef0123456789abcdef";
    const PINNED_ID_ALL_DMI: &str = "ecaf0908fdd4357fb6fc4d009aa43d1d";

    fn temp_identifier_path(name: &str) -> PathBuf {
        let path =
            std::env::temp_dir().join(format!("lqos-hardware-id-{}-{name}", std::process::id()));
        let _ = std::fs::remove_file(&path);
        path
    }

    fn temp_root(name: &str) -> PathBuf {
        let root =
            std::env::temp_dir().join(format!("lqos-hardware-root-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        root
    }

    fn dmi_fingerprint(
        product_uuid: Option<&str>,
        board_serial: Option<&str>,
        product_serial: Option<&str>,
    ) -> Option<super::HardwareFingerprint> {
        derive_hardware_fingerprint(&HardwareFingerprintInputs {
            product_uuid,
            board_serial,
            product_serial,
            machine_id: None,
        })
    }

    #[test]
    fn documented_placeholders_are_rejected() {
        let placeholders = [
            "",
            "   ",
            "Default string",
            "default STRING",
            "To be filled by O.E.M.",
            "to be filled by o.e.m.",
            "Not Specified",
            "Not Applicable",
            "System Serial Number",
            "00000000-0000-0000-0000-000000000000",
            "00000000000000000000000000000000",
            "FFFFFFFF-FFFF-FFFF-FFFF-FFFFFFFFFFFF",
            "ffffffffffffffffffffffffffffffff",
        ];
        for placeholder in placeholders {
            assert!(
                dmi_fingerprint(Some(placeholder), None, None).is_none(),
                "placeholder {placeholder:?} should not produce a fingerprint"
            );
        }
    }

    #[test]
    fn near_miss_placeholders_are_normalised_before_matching() {
        let placeholders = [
            "Default  String",
            "default\tstring",
            "Not\u{a0}Specified",
            "NOT  SPECIFIED",
            "Not Applicable.",
            "To be filled by O.E.M",
            "To  be filled  by O.E.M.",
            "System   Serial Number.",
            "system-serial-number",
            "not:specified",
        ];
        for placeholder in placeholders {
            assert!(
                dmi_fingerprint(Some(placeholder), None, None).is_none(),
                "near-miss placeholder {placeholder:?} should be filtered"
            );
        }
    }

    #[test]
    fn near_miss_placeholder_is_filtered_inside_a_mixed_field_set() {
        // The filtered field must not appear in the hash input, and the
        // surviving fields must keep their order and original spelling.
        let (hash_input, provenance) = hash_input_for(&HardwareFingerprintInputs {
            product_uuid: Some("Default  String"),
            board_serial: Some("BOARD123"),
            product_serial: Some("PROD456"),
            machine_id: None,
        })
        .expect("the surviving serials must hash");
        assert_eq!(provenance, Provenance::Dmi);
        assert_eq!(
            hash_input,
            "lqos-hw-v1\nboard_serial=BOARD123\nproduct_serial=PROD456\n"
        );

        let only_placeholder = dmi_fingerprint(Some("Not\u{a0}Specified"), None, None);
        assert!(only_placeholder.is_none());
    }

    #[test]
    fn a_near_miss_placeholder_produces_a_new_pinned_id() {
        // Planner decision on REV-C1 (lts2-ujc): the compact placeholder rules
        // stay, and this pin makes their effect on the ID explicit. A field that
        // BASE hashed in full ("Default  String" is not "default string") is now
        // filtered, so a host carrying it derives a DIFFERENT id than the
        // phase-1a build reported: BASE hashed
        // "lqos-hw-v1\nproduct_uuid=Default  String\nboard_serial=BOARD123\n..."
        // and would have produced e3923bb307c7f2c68248c70d8bcc64e7. This is an
        // intentional one-time rebind, not a move.
        let fingerprint =
            dmi_fingerprint(Some("Default  String"), Some("BOARD123"), Some("PROD456"))
                .expect("the surviving serials must hash");
        assert_eq!(fingerprint.provenance, Provenance::Dmi);
        assert_eq!(fingerprint.id(), "31589f46b33e06c732faafe805c6306c");
    }

    #[test]
    fn ami_uuid_is_rejected_in_any_form() {
        let ami = "03000200-0400-0500-0006-000700080009";
        assert_eq!(
            super::compact_identifier(ami),
            AMI_UUID_COMPACT,
            "the compact form must match the pinned constant"
        );
        let upper = ami.to_uppercase();
        for variant in [ami, "03000200040005000006000700080009", upper.as_str()] {
            assert!(
                dmi_fingerprint(Some(variant), None, None).is_none(),
                "AMI UUID {variant:?} should be treated as absent"
            );
        }
    }

    #[test]
    fn dmi_wins_over_machine_id() {
        let fingerprint = derive_hardware_fingerprint(&HardwareFingerprintInputs {
            product_uuid: Some(VALID_UUID),
            board_serial: None,
            product_serial: None,
            machine_id: Some(VALID_MACHINE_ID),
        })
        .expect("a valid DMI UUID must produce a fingerprint");
        assert_eq!(fingerprint.provenance, Provenance::Dmi);
        assert_eq!(fingerprint.id(), "9a1bec2b8c8b44f6d09ead73a307a308");
    }

    #[test]
    fn surviving_dmi_fields_are_hashed_in_fixed_order() {
        let inputs = HardwareFingerprintInputs {
            product_uuid: Some(" 11111111-2222-3333-4444-555555555555 "),
            board_serial: Some("Default string"),
            product_serial: Some("PROD456"),
            machine_id: Some(VALID_MACHINE_ID),
        };
        let (hash_input, provenance) =
            hash_input_for(&inputs).expect("one surviving DMI field is enough");
        assert_eq!(provenance, Provenance::Dmi);
        assert_eq!(
            hash_input,
            "lqos-hw-v1\nproduct_uuid=11111111-2222-3333-4444-555555555555\nproduct_serial=PROD456\n"
        );
        assert_eq!(
            derive_hardware_fingerprint(&inputs)
                .expect("derivation should succeed")
                .id(),
            "5f3a67e554520812930f522d4d5e7cd8"
        );
    }

    #[test]
    fn all_three_dmi_fields_have_a_pinned_hash() {
        let (hash_input, _) = hash_input_for(&HardwareFingerprintInputs {
            product_uuid: Some(VALID_UUID),
            board_serial: Some("BOARD123"),
            product_serial: Some("PROD456"),
            machine_id: None,
        })
        .expect("three valid DMI fields must hash");
        assert_eq!(
            hash_input,
            "lqos-hw-v1\nproduct_uuid=11111111-2222-3333-4444-555555555555\nboard_serial=BOARD123\nproduct_serial=PROD456\n"
        );
        assert!(hash_input.starts_with(HARDWARE_FINGERPRINT_HASH_DOMAIN));
        assert_eq!(
            dmi_fingerprint(Some(VALID_UUID), Some("BOARD123"), Some("PROD456"))
                .expect("derivation should succeed")
                .id(),
            PINNED_ID_ALL_DMI
        );
    }

    #[test]
    fn machine_id_is_the_fallback() {
        let fingerprint = derive_hardware_fingerprint(&HardwareFingerprintInputs {
            product_uuid: Some("Default string"),
            board_serial: Some(""),
            product_serial: None,
            machine_id: Some(VALID_MACHINE_ID),
        })
        .expect("a valid machine-id must produce a fingerprint");
        assert_eq!(fingerprint.provenance, Provenance::MachineId);
        assert_eq!(fingerprint.id(), "ba7e88d77c198eca8bd3764d7f306f49");
    }

    #[test]
    fn cloned_image_machine_id_is_rejected() {
        for machine_id in [
            "00000000000000000000000000000000",
            "00000000-0000-0000-0000-000000000000",
            "0000000000000000000000000000000",
            "",
            "   ",
        ] {
            let fingerprint = derive_hardware_fingerprint(&HardwareFingerprintInputs {
                product_uuid: None,
                board_serial: None,
                product_serial: None,
                machine_id: Some(machine_id),
            });
            assert!(
                fingerprint.is_none(),
                "machine-id {machine_id:?} is a cloned-image default and must be rejected"
            );
        }
    }

    #[test]
    fn all_f_machine_id_is_rejected_as_well() {
        for machine_id in [
            "ffffffffffffffffffffffffffffffff",
            "FFFF-FFFF-FFFF-FFFF-FFFFFFFFFFFF",
            "FFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFF",
        ] {
            assert!(
                machine_id_fingerprint(machine_id).is_none(),
                "all-f machine-id {machine_id:?} must be rejected like all-zero"
            );
        }
        // A real id that merely contains f characters is still usable.
        assert!(machine_id_fingerprint(VALID_MACHINE_ID).is_some());
    }

    #[test]
    fn nothing_usable_yields_none() {
        assert!(derive_hardware_fingerprint(&HardwareFingerprintInputs::default()).is_none());
        assert!(dmi_fingerprint(Some("Default string"), None, None).is_none());
    }

    #[test]
    fn derived_ids_are_32_lowercase_hex_characters() {
        let fingerprint = dmi_fingerprint(Some(VALID_UUID), Some("BOARD123"), Some("PROD456"))
            .expect("derivation should succeed");
        assert_eq!(fingerprint.id().len(), 32);
        assert!(
            fingerprint
                .id()
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        );
    }

    #[test]
    fn provenance_constants_match_the_wire_literals() {
        assert_eq!(HARDWARE_FINGERPRINT_PROVENANCE_DMI, "dmi");
        assert_eq!(HARDWARE_FINGERPRINT_PROVENANCE_MACHINE_ID, "machine-id");
    }

    #[test]
    fn wire_parts_emit_the_id_and_provenance_together() {
        let all_dmi = all_dmi_fingerprint();
        assert_eq!(
            all_dmi.wire_parts(),
            (PINNED_ID_ALL_DMI.to_string(), "dmi".to_string())
        );

        let machine_id = derive_hardware_fingerprint(&HardwareFingerprintInputs {
            machine_id: Some(VALID_MACHINE_ID),
            ..HardwareFingerprintInputs::default()
        })
        .expect("a valid machine-id must derive");
        assert_eq!(
            machine_id.wire_parts(),
            (
                "ba7e88d77c198eca8bd3764d7f306f49".to_string(),
                "machine-id".to_string()
            )
        );
    }

    #[test]
    fn read_identifier_rejects_missing_empty_and_whitespace_files() {
        let missing = temp_identifier_path("missing");
        assert!(read_identifier(&missing).is_none());

        for (name, contents) in [("empty", ""), ("whitespace", " \n\t\n")] {
            let path = temp_identifier_path(name);
            std::fs::write(&path, contents).expect("write temp identifier file");
            assert!(
                read_identifier(&path).is_none(),
                "{name} must read as absent"
            );
            let _ = std::fs::remove_file(&path);
        }
    }

    #[test]
    fn read_identifier_trims_newline_padding() {
        let path = temp_identifier_path("padded");
        std::fs::write(&path, format!("  {}  \n", VALID_UUID)).expect("write temp identifier file");
        assert_eq!(read_identifier(&path).as_deref(), Some(VALID_UUID));
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn a_successful_fingerprint_is_cached_once() {
        let cache = FingerprintCache::new();
        let derivations = AtomicUsize::new(0);
        let start = Instant::now();

        let first = cache
            .get(start, || {
                derivations.fetch_add(1, Ordering::SeqCst);
                Some(all_dmi_fingerprint())
            })
            .expect("the first derivation succeeds");
        let second = cache
            .get(start, || panic!("a cached success must not be re-derived"))
            .expect("the cached value is returned");

        assert_eq!(derivations.load(Ordering::SeqCst), 1);
        assert!(std::ptr::eq(first, second));
        assert_eq!(first.id(), PINNED_ID_ALL_DMI);
    }

    #[test]
    fn a_failed_derivation_is_retried_only_after_the_interval() {
        let cache = FingerprintCache::new();
        let attempts = AtomicUsize::new(0);
        let start = Instant::now();

        let failed = cache.get(start, || {
            attempts.fetch_add(1, Ordering::SeqCst);
            None
        });
        assert!(failed.is_none());
        assert_eq!(attempts.load(Ordering::SeqCst), 1);

        // Inside the interval the miss is remembered: no second host read.
        let inside = start + FAILED_DERIVATION_RETRY_INTERVAL / 2;
        assert!(
            cache
                .get(inside, || panic!(
                    "a recent failure must not re-read the host"
                ))
                .is_none()
        );
        assert_eq!(attempts.load(Ordering::SeqCst), 1);

        // At the interval the probe runs again and can recover.
        let after = start + FAILED_DERIVATION_RETRY_INTERVAL;
        let recovered = cache.get(after, || {
            attempts.fetch_add(1, Ordering::SeqCst);
            Some(all_dmi_fingerprint())
        });
        assert!(recovered.is_some());
        assert_eq!(attempts.load(Ordering::SeqCst), 2);

        let cached = cache.get(after, || panic!("a recovered fingerprint must be cached"));
        assert!(cached.is_some());
        assert_eq!(attempts.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn the_entry_point_derives_from_a_dmi_root() {
        let root = temp_root("dmi");
        let dmi = root.join("sys/class/dmi/id");
        std::fs::create_dir_all(&dmi).expect("create the DMI fixture directories");
        std::fs::write(dmi.join("product_uuid"), format!("{VALID_UUID}\n"))
            .expect("write the fixture product_uuid");

        let fingerprint = hardware_fingerprint_at(&root).expect("a DMI root must derive");
        assert_eq!(fingerprint.provenance, Provenance::Dmi);
        assert_eq!(fingerprint.id(), "9a1bec2b8c8b44f6d09ead73a307a308");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn the_entry_point_falls_back_to_a_machine_id_root() {
        let root = temp_root("machine-id");
        std::fs::create_dir_all(root.join("etc")).expect("create the fixture directories");
        std::fs::write(root.join("etc/machine-id"), format!("{VALID_MACHINE_ID}\n"))
            .expect("write the fixture machine-id");

        let fingerprint = hardware_fingerprint_at(&root).expect("a machine-id root must derive");
        assert_eq!(fingerprint.provenance, Provenance::MachineId);
        assert_eq!(fingerprint.id(), "ba7e88d77c198eca8bd3764d7f306f49");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn the_entry_point_returns_none_for_an_empty_root_and_retries() {
        let root = temp_root("empty");
        std::fs::create_dir_all(&root).expect("create the empty fixture root");
        assert!(
            hardware_fingerprint_at(&root).is_none(),
            "a root with no identifier files must not derive"
        );

        // The miss is not cached: once an identifier appears the same root
        // derives, which is the early-boot recovery path.
        std::fs::create_dir_all(root.join("etc")).expect("create the fixture directories");
        std::fs::write(root.join("etc/machine-id"), VALID_MACHINE_ID)
            .expect("write the fixture machine-id");
        assert!(hardware_fingerprint_at(&root).is_some());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn the_host_entry_point_derives_and_caches() {
        // Exercises the real sysfs/machine-id reads. This host may have no
        // usable identifier; either way the two calls must agree, and a success
        // must be the cached value.
        let first = super::hardware_fingerprint();
        let second = super::hardware_fingerprint();
        assert!(
            match (first, second) {
                (Some(first), Some(second)) => std::ptr::eq(first, second),
                (None, None) => true,
                (Some(_), None) | (None, Some(_)) => false,
            },
            "the entry point must not change its answer between calls"
        );
    }

    fn machine_id_fingerprint(machine_id: &str) -> Option<super::HardwareFingerprint> {
        derive_hardware_fingerprint(&HardwareFingerprintInputs {
            machine_id: Some(machine_id),
            ..HardwareFingerprintInputs::default()
        })
    }

    fn all_dmi_fingerprint() -> super::HardwareFingerprint {
        dmi_fingerprint(Some(VALID_UUID), Some("BOARD123"), Some("PROD456"))
            .expect("the shared DMI fixture derives")
    }
}
