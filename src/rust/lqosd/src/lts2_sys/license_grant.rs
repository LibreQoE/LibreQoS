use anyhow::{Context, Result, bail};
use dryoc::sign::{PublicKey, SecretKey, Signature, SignedMessage, SigningKeyPair};
use dryoc::types::Bytes;
use once_cell::sync::OnceCell;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use tracing::{debug, info, warn};
use uuid::Uuid;

use crate::lts2_sys::lts2_client::{LicenseStatus, set_license_status};
use crate::lts2_sys::shared_types::LtsStatus;
use libreqos_hardware::policy::{self, GrantDecision, GrantPolicyInput};
use lqos_utils::unix_time::unix_now;

#[cfg(unix)]
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};

const KEY_DIR: &str = ".keys";
const KEYPAIR_FILE: &str = "keypair";
const LICENSE_GRANT_FILE: &str = "insight_license";

#[derive(Clone, Serialize, Deserialize)]
pub struct StoredKeypair {
    pub local_keypair: SigningKeyPair<PublicKey, SecretKey>,
    pub insight_public_key: Option<PublicKey>,
}

#[derive(Clone, Serialize, Deserialize, Debug)]
pub struct LicenseGrant {
    pub license_state: i32,
    pub trial_expiration: i64,
    pub grant_expires: i64,
    pub issued_at: i64,
    pub license_uuid: Option<Uuid>,
    pub node_id: Option<String>,
    pub max_circuits: Option<u64>,
    pub lqosd_public_key: Vec<u8>,
    /// Per-direction capacity in Mbps; absent means unlimited.
    ///
    /// The issuer never mints `0`: `NULL`/absent is the wire's uncapped and `0`
    /// is not a valid wire value (a decoded `0` is a defensive no-cap, logged
    /// once by the verifier — never a zero-capacity licence).
    #[serde(default)]
    pub max_mbps: Option<u32>,
    /// Freshness deadline: past it the grant floors, but it is not expired.
    #[serde(default)]
    pub refresh_by: Option<i64>,
    /// Hardware fingerprints the licence is bound to; absent is legacy.
    #[serde(default)]
    pub hardware_ids: Option<Vec<String>>,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct LicenseGrantEnvelope {
    pub payload: Vec<u8>,
    pub signature: Vec<u8>,
}

static KEYPAIR_STATE: OnceCell<Mutex<StoredKeypair>> = OnceCell::new();
static KEYPAIR_PATH: OnceCell<PathBuf> = OnceCell::new();
static GRANT_PATH: OnceCell<PathBuf> = OnceCell::new();
static GRANT_STATE: OnceCell<Mutex<Option<LicenseGrant>>> = OnceCell::new();

pub fn init_license_storage(config: &lqos_config::Config) -> Result<()> {
    let key_dir = Path::new(&config.lqos_directory).join(KEY_DIR);
    let key_path = key_dir.join(KEYPAIR_FILE);
    let grant_path = key_dir.join(LICENSE_GRANT_FILE);

    KEYPAIR_PATH.get_or_init(|| key_path.clone());
    GRANT_PATH.get_or_init(|| grant_path.clone());
    GRANT_STATE.get_or_init(|| Mutex::new(None));

    let keypair = load_or_create_keypair(&key_path)?;
    KEYPAIR_STATE.get_or_init(|| Mutex::new(keypair));

    load_offline_grant()?;
    Ok(())
}

pub fn local_public_key_bytes() -> Option<Vec<u8>> {
    KEYPAIR_STATE
        .get()
        .map(|state| state.lock().local_keypair.public_key.as_slice().to_vec())
}

pub fn update_insight_public_key_bytes(public_key: Vec<u8>) -> Result<()> {
    let key =
        PublicKey::try_from(public_key.as_slice()).context("Insight public key size mismatch")?;
    update_insight_public_key(key)
}

pub fn handle_license_grant(payload: Vec<u8>, signature: Vec<u8>) -> Result<()> {
    let envelope = LicenseGrantEnvelope { payload, signature };
    let now = unix_now().unwrap_or(0) as i64;
    let grant = verify_grant_with_time(&envelope, now)?;
    save_license_grant(&envelope)?;
    store_grant_state(Some(grant.clone()));
    apply_license_status(&grant);
    info!(
        "Insight license grant stored (expires={}, license_state={})",
        grant.grant_expires, grant.license_state
    );
    Ok(())
}

pub fn invalidate_license_grant() -> Result<()> {
    let grant_path = GRANT_PATH
        .get()
        .context("License grant path not initialized")?;
    if grant_path.exists() {
        match fs::remove_file(grant_path) {
            Ok(()) => info!("Deleted stale Insight license grant"),
            Err(err) => warn!(
                "Unable to delete the stale Insight license grant file {}: {err}",
                grant_path.display()
            ),
        }
    }
    store_grant_state(None);
    set_license_status(LicenseStatus {
        license_type: 0,
        trial_expires: -1,
    });
    Ok(())
}

pub fn purge_license_grant_file() -> Result<()> {
    let grant_path = GRANT_PATH
        .get()
        .context("License grant path not initialized")?;
    if grant_path.exists() {
        match fs::remove_file(grant_path) {
            Ok(()) => info!("Deleted Insight license grant"),
            Err(err) => warn!(
                "Failed to delete the Insight license grant file {}: {err}",
                grant_path.display()
            ),
        }
    }
    store_grant_state(None);
    Ok(())
}

fn apply_license_status(grant: &LicenseGrant) {
    set_license_status(LicenseStatus {
        license_type: grant.license_state,
        trial_expires: grant.trial_expiration as i32,
    });
}

/// Keeps the trial expiry for display while leaving entitlement at the floor.
///
/// Used for a grant that is kept on disk but not licensed: the grant's own
/// `license_state` must not feed the live-authority path, which would lift the
/// mapped-circuit cap from a grant the policy rejects.
fn apply_floor_license_status(grant: &LicenseGrant) {
    set_license_status(LicenseStatus {
        license_type: LtsStatus::Invalid as i32,
        trial_expires: grant.trial_expiration as i32,
    });
}

fn load_or_create_keypair(path: &Path) -> Result<StoredKeypair> {
    if path.exists() {
        let bytes = fs::read(path).context("Failed to read Insight keypair")?;
        let keypair = serde_cbor::from_slice(&bytes).context("Failed to decode Insight keypair")?;
        debug!("Loaded Insight keypair from {}", path.display());
        return Ok(keypair);
    }

    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).context("Failed to create key directory")?;
    }

    let keypair = StoredKeypair {
        local_keypair: SigningKeyPair::gen_with_defaults(),
        insight_public_key: None,
    };
    save_keypair(path, &keypair)?;
    debug!("Generated Insight keypair at {}", path.display());
    Ok(keypair)
}

fn save_keypair(path: &Path, keypair: &StoredKeypair) -> Result<()> {
    let bytes = serde_cbor::to_vec(keypair).context("Failed to encode Insight keypair")?;
    write_atomic(path, &bytes)
}

fn update_insight_public_key(key: PublicKey) -> Result<()> {
    let state = KEYPAIR_STATE
        .get()
        .context("Keypair state not initialized")?;
    let mut stored = state.lock();
    let matches = stored
        .insight_public_key
        .as_ref()
        .map(|existing| existing.as_slice() == key.as_slice())
        .unwrap_or(false);
    if matches {
        return Ok(());
    }
    stored.insight_public_key = Some(key);
    let path = KEYPAIR_PATH.get().context("Keypair path not initialized")?;
    save_keypair(path, &stored)?;
    info!("Stored Insight public key");
    Ok(())
}

fn load_offline_grant() -> Result<()> {
    let grant_path = GRANT_PATH
        .get()
        .context("License grant path not initialized")?;
    if !grant_path.exists() {
        return Ok(());
    }
    let bytes = fs::read(grant_path).context("Failed to read license grant")?;
    let envelope: LicenseGrantEnvelope =
        serde_cbor::from_slice(&bytes).context("Failed to decode license grant")?;
    let now = unix_now().unwrap_or(0) as i64;
    let grant = match authenticate_grant_with_time(&envelope) {
        Ok(grant) => grant,
        Err(err) => {
            // Nothing authentic to keep: signature, payload or keypair binding
            // failed, so the file can only mislead.
            warn!("Offline license grant is not authentic: {}", err);
            invalidate_license_grant().ok();
            return Ok(());
        }
    };
    let decision = grant_decision_at(&grant, now, local_hardware_id_if_bound(&grant));
    match restore_action(decision) {
        RestoreAction::Apply => {
            info!(
                "Loaded offline license grant (expires={}, license_state={})",
                grant.grant_expires, grant.license_state
            );
            store_grant_state(Some(grant.clone()));
            apply_license_status(&grant);
        }
        RestoreAction::Remove => {
            warn!("Offline license grant removed: {decision}");
            invalidate_license_grant().ok();
        }
        RestoreAction::KeepFloored => {
            // Not entitled, but not a reason to destroy the only copy on an
            // offline box: keep the grant so its `grant_expires` survives for
            // display and a later refresh can replace it in place. Enforcement
            // is unchanged because `current_valid_grant` floors the same
            // decision on every read, and the licence status stays at the floor
            // so the live authority cannot lift the cap from a grant the policy
            // rejects.
            warn!("Offline license grant kept but not usable: {decision}");
            store_grant_state(Some(grant.clone()));
            apply_floor_license_status(&grant);
        }
    }
    Ok(())
}

/// What boot restore does with an authenticated grant.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum RestoreAction {
    /// Store the grant and apply its licence status.
    Apply,
    /// Store the grant but keep the licence status at the floor.
    KeepFloored,
    /// Genuinely expired: delete the file.
    Remove,
}

fn restore_action(decision: GrantDecision) -> RestoreAction {
    match decision {
        GrantDecision::Licensed => RestoreAction::Apply,
        GrantDecision::Expired { .. } => RestoreAction::Remove,
        GrantDecision::Stale { .. } | GrantDecision::HardwareMismatch | GrantDecision::Floor(_) => {
            RestoreAction::KeepFloored
        }
    }
}

pub fn current_valid_grant() -> Option<LicenseGrant> {
    // Resolve the clock and, only for a hardware-bound grant, the fingerprint
    // before taking the state lock: the probe reads sysfs and must not nest
    // under the grant mutex.
    let now = unix_now().unwrap_or(0) as i64;
    let local_hardware_id = if cached_grant_needs_binding() {
        local_hardware_id()
    } else {
        None
    };
    current_valid_grant_at(now, local_hardware_id)
}

/// The §3.1 gate over the cached grant at `now`.
fn current_valid_grant_at(now: i64, local_hardware_id: Option<&str>) -> Option<LicenseGrant> {
    let state = GRANT_STATE.get()?;
    let guard = state.lock();
    let grant = guard.as_ref()?;
    let decision = grant_decision_at(grant, now, local_hardware_id);
    if !decision.is_licensed() {
        debug!("Cached Insight license grant is not usable: {decision}");
        return None;
    }
    Some(grant.clone())
}

/// Whether the cached grant binds to hardware, so the fingerprint is needed.
fn cached_grant_needs_binding() -> bool {
    let Some(state) = GRANT_STATE.get() else {
        return false;
    };
    let guard = state.lock();
    guard
        .as_ref()
        .is_some_and(|grant| policy::requires_hardware_binding(grant.hardware_ids.as_deref()))
}

pub fn current_license_limits() -> (bool, Option<u64>) {
    let caps = crate::lts2_sys::capabilities::current_capabilities();
    let status = LtsStatus::from_i32(caps.license_state);
    let licensed = !matches!(status, LtsStatus::Invalid | LtsStatus::NotChecked);
    (
        licensed,
        licensed.then_some(caps.mapped_circuit_limit).flatten(),
    )
}

fn store_grant_state(grant: Option<LicenseGrant>) {
    let state = GRANT_STATE.get_or_init(|| Mutex::new(None));
    *state.lock() = grant;
}

fn save_license_grant(envelope: &LicenseGrantEnvelope) -> Result<()> {
    let grant_path = GRANT_PATH
        .get()
        .context("License grant path not initialized")?;
    let bytes = serde_cbor::to_vec(envelope).context("Failed to encode license grant")?;
    write_atomic(grant_path, &bytes)
}

fn write_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    let Some(parent) = path.parent() else {
        bail!("Invalid path for atomic write");
    };
    fs::create_dir_all(parent).context("Failed to create parent directory")?;
    let tmp_path = path.with_extension("tmp");

    let mut options = fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        options.mode(0o600);
    }
    let mut file = options
        .open(&tmp_path)
        .context("Failed to open temp file for write")?;
    file.write_all(bytes).context("Failed to write temp file")?;
    file.sync_all().ok();
    #[cfg(unix)]
    fs::set_permissions(&tmp_path, fs::Permissions::from_mode(0o600)).ok();
    fs::rename(&tmp_path, path).context("Failed to rename temp file")?;
    Ok(())
}

fn verify_grant_with_time(envelope: &LicenseGrantEnvelope, now: i64) -> Result<LicenseGrant> {
    let grant = authenticate_grant_with_time(envelope)?;
    ensure_licensed_at(&grant, now, local_hardware_id_if_bound(&grant))?;
    Ok(grant)
}

/// The verifier's keys: the issuer public key and this box's local public key.
fn verifier_keys() -> Result<(PublicKey, Vec<u8>)> {
    let state = KEYPAIR_STATE
        .get()
        .context("Keypair state not initialized")?;
    let stored = state.lock();
    let insight_key = stored
        .insight_public_key
        .as_ref()
        .context("Insight public key not available")?
        .clone();
    let local_pub = stored.local_keypair.public_key.as_slice().to_vec();
    Ok((insight_key, local_pub))
}

/// Authenticates the envelope (signature, payload, local keypair binding)
/// without applying the §3.1 policy.
fn authenticate_grant_with_time(envelope: &LicenseGrantEnvelope) -> Result<LicenseGrant> {
    let (insight_key, local_pub) = verifier_keys()?;
    authenticate_grant(envelope, &insight_key, &local_pub)
}

fn authenticate_grant(
    envelope: &LicenseGrantEnvelope,
    insight_key: &PublicKey,
    local_pub: &[u8],
) -> Result<LicenseGrant> {
    let signature = Signature::try_from(envelope.signature.as_slice())
        .context("License grant signature size mismatch")?;
    let signed = SignedMessage::from_parts(signature, envelope.payload.clone());
    signed
        .verify(insight_key)
        .context("License grant signature invalid")?;
    let grant: LicenseGrant =
        serde_cbor::from_slice(&envelope.payload).context("License grant payload invalid")?;

    if grant.lqosd_public_key != local_pub {
        bail!("License grant bound to a different keypair");
    }
    Ok(grant)
}

/// Applies the shared §3.1 policy to an authenticated grant at `now`.
fn ensure_licensed_at(
    grant: &LicenseGrant,
    now: i64,
    local_hardware_id: Option<&str>,
) -> Result<()> {
    let decision = grant_decision_at(grant, now, local_hardware_id);
    if !decision.is_licensed() {
        bail!("License grant rejected: {decision}");
    }
    Ok(())
}

/// The receipt and boot-restore verifier with caller-supplied keys.
#[cfg(test)]
fn verify_grant_with_time_and_keys(
    envelope: &LicenseGrantEnvelope,
    now: i64,
    insight_key: &PublicKey,
    local_pub: &[u8],
) -> Result<LicenseGrant> {
    let grant = authenticate_grant(envelope, insight_key, local_pub)?;
    ensure_licensed_at(&grant, now, local_hardware_id_if_bound(&grant))?;
    Ok(grant)
}

/// The verifier with an injected host id, for tests whose grants carry a
/// binding: the real probe would make them depend on the test host.
#[cfg(test)]
fn verify_grant_with_time_and_keys_at(
    envelope: &LicenseGrantEnvelope,
    now: i64,
    insight_key: &PublicKey,
    local_pub: &[u8],
    local_hardware_id: Option<&str>,
) -> Result<LicenseGrant> {
    let grant = authenticate_grant(envelope, insight_key, local_pub)?;
    ensure_licensed_at(&grant, now, local_hardware_id)?;
    Ok(grant)
}

/// This host's fingerprint id, or `None` when it cannot be derived.
fn local_hardware_id() -> Option<&'static str> {
    lqos_config::hardware_fingerprint().map(|fingerprint| fingerprint.id())
}

/// This host's fingerprint id, probed only when the grant binds to hardware.
fn local_hardware_id_if_bound(grant: &LicenseGrant) -> Option<&'static str> {
    if policy::requires_hardware_binding(grant.hardware_ids.as_deref()) {
        local_hardware_id()
    } else {
        None
    }
}

/// Applies the shared §3.1 policy to a decoded grant at `now`.
///
/// lqosd requests no legacy node binding: its grant binding is
/// `lqosd_public_key`, checked before this runs. Capacity grants are bound by
/// `hardware_ids`, which are checked here.
fn grant_decision_at(
    grant: &LicenseGrant,
    now: i64,
    local_hardware_id: Option<&str>,
) -> GrantDecision {
    policy::decide(&GrantPolicyInput {
        grant_expires: grant.grant_expires,
        refresh_by: grant.refresh_by,
        hardware_ids: grant.hardware_ids.as_deref(),
        node_id: grant.node_id.as_deref(),
        expected_node_id: None,
        license_state: grant.license_state,
        trial_expiration: grant.trial_expiration,
        local_hardware_id,
        now,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use libreqos_hardware::policy::FloorReason;

    #[test]
    fn license_grant_roundtrip() {
        let signer = SigningKeyPair::gen_with_defaults();
        let lqosd = SigningKeyPair::gen_with_defaults();
        let now = 1_700_000_000i64;
        let grant = LicenseGrant {
            license_state: 3,
            trial_expiration: 0,
            grant_expires: now + 3600,
            issued_at: now,
            license_uuid: Some(Uuid::new_v4()),
            node_id: Some("node-1".to_string()),
            max_circuits: Some(1500),
            lqosd_public_key: lqosd.public_key.as_slice().to_vec(),
            max_mbps: None,
            refresh_by: None,
            hardware_ids: None,
        };
        let envelope = {
            let payload = serde_cbor::to_vec(&grant).expect("grant should serialize");
            let signed = signer
                .sign_with_defaults(payload.clone())
                .expect("grant should sign");
            let (signature, _message) = signed.into_parts();
            LicenseGrantEnvelope {
                payload,
                signature: signature.as_slice().to_vec(),
            }
        };
        let verified = verify_grant_with_time_and_keys(
            &envelope,
            now,
            &signer.public_key,
            lqosd.public_key.as_slice(),
        )
        .expect("signed grant should verify");
        assert_eq!(verified.license_state, grant.license_state);
    }

    #[test]
    fn license_grant_tamper_rejected() {
        let signer = SigningKeyPair::gen_with_defaults();
        let lqosd = SigningKeyPair::gen_with_defaults();
        let now = 1_700_000_000i64;
        let grant = LicenseGrant {
            license_state: 3,
            trial_expiration: 0,
            grant_expires: now + 3600,
            issued_at: now,
            license_uuid: None,
            node_id: None,
            max_circuits: None,
            lqosd_public_key: lqosd.public_key.as_slice().to_vec(),
            max_mbps: None,
            refresh_by: None,
            hardware_ids: None,
        };
        let payload = serde_cbor::to_vec(&grant).expect("grant should serialize");
        let signed = signer
            .sign_with_defaults(payload.clone())
            .expect("grant should sign");
        let (signature, _message) = signed.into_parts();
        let mut tampered = payload.clone();
        tampered[0] ^= 0x01;
        let envelope = LicenseGrantEnvelope {
            payload: tampered,
            signature: signature.as_slice().to_vec(),
        };
        assert!(
            verify_grant_with_time_and_keys(
                &envelope,
                now,
                &signer.public_key,
                lqosd.public_key.as_slice(),
            )
            .is_err()
        );
    }

    #[test]
    fn license_grant_wrong_key_rejected() {
        let signer = SigningKeyPair::gen_with_defaults();
        let wrong_signer = SigningKeyPair::gen_with_defaults();
        let lqosd = SigningKeyPair::gen_with_defaults();
        let now = 1_700_000_000i64;
        let grant = LicenseGrant {
            license_state: 3,
            trial_expiration: 0,
            grant_expires: now + 3600,
            issued_at: now,
            license_uuid: None,
            node_id: None,
            max_circuits: None,
            lqosd_public_key: lqosd.public_key.as_slice().to_vec(),
            max_mbps: None,
            refresh_by: None,
            hardware_ids: None,
        };
        let payload = serde_cbor::to_vec(&grant).expect("grant should serialize");
        let signed = signer
            .sign_with_defaults(payload.clone())
            .expect("grant should sign");
        let (signature, _message) = signed.into_parts();
        let envelope = LicenseGrantEnvelope {
            payload,
            signature: signature.as_slice().to_vec(),
        };
        assert!(
            verify_grant_with_time_and_keys(
                &envelope,
                now,
                &wrong_signer.public_key,
                lqosd.public_key.as_slice(),
            )
            .is_err()
        );
    }

    #[test]
    fn expired_license_grant_is_rejected() {
        let signer = SigningKeyPair::gen_with_defaults();
        let lqosd = SigningKeyPair::gen_with_defaults();
        let now = 1_700_000_000i64;
        let grant = LicenseGrant {
            license_state: LtsStatus::ForeverFreeApi as i32,
            trial_expiration: 0,
            grant_expires: now,
            issued_at: now - 3600,
            license_uuid: Some(Uuid::new_v4()),
            node_id: Some("node-1".to_string()),
            max_circuits: Some(1_500),
            lqosd_public_key: lqosd.public_key.as_slice().to_vec(),
            max_mbps: None,
            refresh_by: None,
            hardware_ids: None,
        };
        let payload = serde_cbor::to_vec(&grant).expect("grant should serialize");
        let signed = signer
            .sign_with_defaults(payload.clone())
            .expect("grant should sign");
        let (signature, _message) = signed.into_parts();
        let envelope = LicenseGrantEnvelope {
            payload,
            signature: signature.as_slice().to_vec(),
        };

        assert!(
            verify_grant_with_time_and_keys(
                &envelope,
                now,
                &signer.public_key,
                lqosd.public_key.as_slice(),
            )
            .is_err()
        );
    }

    const TEST_LOCAL_ID: &str = "0123456789abcdef0123456789abcdef";

    fn base_grant(local_pub: &[u8]) -> LicenseGrant {
        LicenseGrant {
            license_state: LtsStatus::SelfHosted as i32,
            trial_expiration: 0,
            grant_expires: 1_800_003_600,
            issued_at: 1_800_000_000,
            license_uuid: Some(Uuid::new_v4()),
            node_id: Some("node-1".to_string()),
            max_circuits: Some(1_500),
            lqosd_public_key: local_pub.to_vec(),
            max_mbps: None,
            refresh_by: None,
            hardware_ids: None,
        }
    }

    fn sign_grant(
        signer: &SigningKeyPair<PublicKey, SecretKey>,
        grant: &LicenseGrant,
    ) -> LicenseGrantEnvelope {
        let payload = serde_cbor::to_vec(grant).expect("grant should serialize");
        let signed = signer
            .sign_with_defaults(payload.clone())
            .expect("grant should sign");
        let (signature, _message) = signed.into_parts();
        LicenseGrantEnvelope {
            payload,
            signature: signature.as_slice().to_vec(),
        }
    }

    #[test]
    fn the_shared_capacity_grant_fixture_decodes_the_capacity_fields() {
        // The same fixture the bridge decodes, so the two DTOs cannot drift.
        let grant: LicenseGrant =
            serde_cbor::from_slice(libreqos_hardware::fixtures::CAPACITY_GRANT_CBOR)
                .expect("the shared capacity-grant fixture must decode");
        assert_eq!(grant.license_state, LtsStatus::SelfHosted as i32);
        assert_eq!(grant.grant_expires, 1_900_000_000);
        assert_eq!(grant.max_circuits, Some(1500));
        assert!(grant.license_uuid.is_some());
        assert_eq!(grant.max_mbps, Some(2_500));
        assert_eq!(grant.refresh_by, Some(1_900_100_000));
        assert_eq!(
            grant.hardware_ids,
            Some(vec![
                "0123456789abcdef0123456789abcdef".to_string(),
                "fedcba9876543210fedcba9876543210".to_string(),
            ])
        );
    }

    #[test]
    fn the_shared_legacy_grant_fixture_decodes_the_capacity_fields_as_none() {
        // A grant minted before the capacity fields existed must still decode
        // as a legacy grant: absent binding, absent deadline.
        let grant: LicenseGrant =
            serde_cbor::from_slice(libreqos_hardware::fixtures::LEGACY_GRANT_CBOR)
                .expect("the shared legacy-grant fixture must decode");
        assert_eq!(grant.max_mbps, None);
        assert_eq!(grant.refresh_by, None);
        assert_eq!(grant.hardware_ids, None);
    }

    #[test]
    fn new_grant_fields_roundtrip_through_cbor() {
        let mut grant = base_grant(&[7u8; 32]);
        grant.max_mbps = Some(2_500);
        grant.refresh_by = Some(1_800_100_000);
        grant.hardware_ids = Some(vec![TEST_LOCAL_ID.to_string(), "second-id".to_string()]);
        let payload = serde_cbor::to_vec(&grant).expect("grant should serialize");
        let decoded: LicenseGrant = serde_cbor::from_slice(&payload).expect("grant should decode");
        assert_eq!(decoded.max_mbps, Some(2_500));
        assert_eq!(decoded.refresh_by, Some(1_800_100_000));
        assert_eq!(
            decoded.hardware_ids,
            Some(vec![TEST_LOCAL_ID.to_string(), "second-id".to_string()])
        );
    }

    #[test]
    fn grant_expires_fires_while_the_process_runs() {
        let signer = SigningKeyPair::gen_with_defaults();
        let local = SigningKeyPair::gen_with_defaults();
        let mut grant = base_grant(local.public_key.as_slice());
        grant.grant_expires = 1_800_000_000;
        let envelope = sign_grant(&signer, &grant);

        assert_eq!(
            grant_decision_at(&grant, 1_799_999_999, None),
            GrantDecision::Licensed
        );
        assert_eq!(
            grant_decision_at(&grant, 1_800_000_000, None),
            GrantDecision::Expired {
                expires: 1_800_000_000
            }
        );
        // The receipt path reads the same rule: the same grant is accepted one
        // second before the deadline and rejected at it.
        assert!(
            verify_grant_with_time_and_keys_at(
                &envelope,
                1_799_999_999,
                &signer.public_key,
                local.public_key.as_slice(),
                None,
            )
            .is_ok()
        );
        assert!(
            verify_grant_with_time_and_keys_at(
                &envelope,
                1_800_000_000,
                &signer.public_key,
                local.public_key.as_slice(),
                None,
            )
            .is_err()
        );
    }

    #[test]
    fn refresh_by_absent_is_licensed_and_past_refresh_is_stale_while_running() {
        let mut grant = base_grant(&[]);
        assert_eq!(
            grant_decision_at(&grant, 1_800_000_100, None),
            GrantDecision::Licensed,
            "an absent refresh_by has no freshness requirement"
        );

        grant.refresh_by = Some(1_800_000_100);
        let signer = SigningKeyPair::gen_with_defaults();
        let envelope = sign_grant(&signer, &grant);
        assert_eq!(
            grant_decision_at(&grant, 1_800_000_099, None),
            GrantDecision::Licensed
        );
        assert_eq!(
            grant_decision_at(&grant, 1_800_000_100, None),
            GrantDecision::Stale {
                refresh_by: 1_800_000_100
            }
        );
        assert!(
            verify_grant_with_time_and_keys_at(
                &envelope,
                1_800_000_100,
                &signer.public_key,
                &grant.lqosd_public_key,
                None,
            )
            .is_err()
        );
    }

    #[test]
    fn hardware_ids_binding_uses_the_local_fingerprint() {
        let mut grant = base_grant(&[1u8; 32]);
        grant.hardware_ids = Some(vec![
            "other-hardware".to_string(),
            TEST_LOCAL_ID.to_string(),
        ]);
        assert_eq!(
            grant_decision_at(&grant, 1_800_000_000, Some(TEST_LOCAL_ID)),
            GrantDecision::Licensed
        );
        assert_eq!(
            grant_decision_at(&grant, 1_800_000_000, Some("different-host")),
            GrantDecision::HardwareMismatch
        );
        assert_eq!(
            grant_decision_at(&grant, 1_800_000_000, None),
            GrantDecision::HardwareMismatch,
            "an underivable local id must not satisfy a binding"
        );

        // Empty or absent hardware_ids fall back to the legacy rule; lqosd
        // does not request a node binding, so a mismatched node_id is licensed.
        grant.hardware_ids = Some(Vec::new());
        assert_eq!(
            grant_decision_at(&grant, 1_800_000_000, Some("different-host")),
            GrantDecision::Licensed
        );
        grant.hardware_ids = None;
        grant.node_id = Some("renamed-node".to_string());
        assert_eq!(
            grant_decision_at(&grant, 1_800_000_000, None),
            GrantDecision::Licensed
        );
    }

    #[test]
    fn a_trial_floors_after_trial_expiration_while_running() {
        let mut grant = base_grant(&[]);
        grant.license_state = libreqos_hardware::policy::LICENSE_STATE_FREE_TRIAL;
        grant.trial_expiration = 1_800_000_000;
        assert_eq!(
            grant_decision_at(&grant, 1_800_000_000, None),
            GrantDecision::Licensed
        );
        assert_eq!(
            grant_decision_at(&grant, 1_800_000_001, None),
            GrantDecision::Floor(FloorReason::TrialExpired)
        );
    }

    #[test]
    fn the_shared_trial_state_matches_lts_status() {
        assert_eq!(
            libreqos_hardware::policy::LICENSE_STATE_FREE_TRIAL,
            LtsStatus::FreeTrial as i32
        );
    }

    /// The grant state is process-wide; the tests that seed it take turns.
    static GRANT_STATE_LOCK: Mutex<()> = Mutex::new(());

    #[test]
    fn current_valid_grant_floors_each_deadline_without_dropping_the_grant() {
        let _serial = GRANT_STATE_LOCK.lock();

        let mut expiring = base_grant(&[]);
        expiring.grant_expires = 1_800_000_000;
        store_grant_state(Some(expiring));
        assert!(current_valid_grant_at(1_799_999_999, None).is_some());
        assert!(current_valid_grant_at(1_800_000_000, None).is_none());
        assert!(
            current_valid_grant_at(1_799_999_999, None).is_some(),
            "the deadline is re-evaluated on every read, not baked in"
        );

        let mut stale = base_grant(&[]);
        stale.refresh_by = Some(1_800_000_100);
        store_grant_state(Some(stale));
        assert!(current_valid_grant_at(1_800_000_099, None).is_some());
        assert!(current_valid_grant_at(1_800_000_100, None).is_none());

        let mut trial = base_grant(&[]);
        trial.license_state = libreqos_hardware::policy::LICENSE_STATE_FREE_TRIAL;
        trial.trial_expiration = 1_800_000_000;
        store_grant_state(Some(trial));
        assert!(current_valid_grant_at(1_800_000_000, None).is_some());
        assert!(current_valid_grant_at(1_800_000_001, None).is_none());

        let mut bound = base_grant(&[]);
        bound.hardware_ids = Some(vec![TEST_LOCAL_ID.to_string()]);
        store_grant_state(Some(bound));
        assert!(current_valid_grant_at(1_800_000_000, Some(TEST_LOCAL_ID)).is_some());
        assert!(current_valid_grant_at(1_800_000_000, Some("other-host")).is_none());
        assert!(
            cached_grant_needs_binding(),
            "a floored grant stays stored, so a refresh can still recover it"
        );

        store_grant_state(None);
    }

    #[test]
    fn boot_restore_keeps_every_non_expired_rejection() {
        assert_eq!(
            restore_action(GrantDecision::Licensed),
            RestoreAction::Apply
        );
        assert_eq!(
            restore_action(GrantDecision::Expired { expires: 1 }),
            RestoreAction::Remove,
            "only a genuine expiry removes the file"
        );
        for kept in [
            GrantDecision::Stale { refresh_by: 1 },
            GrantDecision::HardwareMismatch,
            GrantDecision::Floor(FloorReason::NodeMismatch),
            GrantDecision::Floor(FloorReason::TrialExpired),
        ] {
            assert_eq!(
                restore_action(kept),
                RestoreAction::KeepFloored,
                "{kept} must keep the grant"
            );
        }
    }

    #[test]
    fn only_a_bound_grant_asks_for_the_local_fingerprint() {
        let _serial = GRANT_STATE_LOCK.lock();

        store_grant_state(Some(base_grant(&[])));
        assert!(
            !cached_grant_needs_binding(),
            "a legacy grant must not probe the fingerprint"
        );

        let mut empty = base_grant(&[]);
        empty.hardware_ids = Some(Vec::new());
        store_grant_state(Some(empty));
        assert!(!cached_grant_needs_binding(), "an empty binding is legacy");

        let mut bound = base_grant(&[]);
        bound.hardware_ids = Some(vec![TEST_LOCAL_ID.to_string()]);
        store_grant_state(Some(bound));
        assert!(cached_grant_needs_binding());

        store_grant_state(None);
    }
}
